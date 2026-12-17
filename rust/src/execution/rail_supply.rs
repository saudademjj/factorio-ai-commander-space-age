use super::{district, plan_run, planning};
use crate::core::{BuildMode, Error, Json, Result, Tile};
use crate::logistics::{
    mining::is_supply_err,
    rail_direct::{missing_rail_techs, RailOpts, RailSupplier},
    LogisticsContext, Supplier,
};
use crate::world::{Plan, PlanStep, PlanRecord};
use indexmap::IndexMap;
use serde_json::json;

fn order_matches(saved: &Json, incoming: &Json) -> bool {
    incoming.as_object().is_some_and(|m| {
        m.iter().all(|(key, value)| {
            // Rate changes on an existing line must not create a duplicate line,
            // and internal keys are not part of the stable order identity.
            key == "build_mode" || key == "rate" || key == "reserve_packs" || key.starts_with('_') || saved.get(key) == Some(value)
        })
    })
}

fn collect_field_boxes(out: &mut Vec<[f64; 4]>, value: &Json) {
    let Some(rows) = value.as_array() else { return; };
    for row in rows {
        let Some(b) = row.as_array() else { continue; };
        if b.len() >= 4 {
            if let (Some(x0), Some(y0), Some(x1), Some(y1)) =
                (b[0].as_f64(), b[1].as_f64(), b[2].as_f64(), b[3].as_f64())
            {
                let box4 = [x0, y0, x1, y1];
                if !out.iter().any(|x| *x == box4) {
                    out.push(box4);
                }
            }
        }
    }
}

fn parse_boxes(value: &Json) -> Vec<[f64; 4]> {
    value
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let b = row.as_array()?;
                    if b.len() < 4 { return None; }
                    Some([b[0].as_f64()?, b[1].as_f64()?, b[2].as_f64()?, b[3].as_f64()?])
                })
                .collect()
        })
        .unwrap_or_default()
}

fn push_box(out: &mut Vec<[f64; 4]>, b: [f64; 4]) {
    if !out.iter().any(|x| *x == b) {
        out.push(b);
    }
}

/// Whether an already built direct rail line's mine is depleted or short-lived
/// (reserve below remaining need or actual rate below requested rate), so a new
/// line should be planned to replace/augment it instead of reusing the old plan.
fn rail_line_needs_successor(supplier: &RailSupplier, line_sid: &str, resource: &str, order: &Json) -> bool {
    let Some(rec) = supplier.recs.get(line_sid) else {
        return false;
    };
    if rec.mine_sid.is_empty() {
        return false;
    }
    let Some(mine_rec) = supplier.sup.recs.get(&rec.mine_sid) else {
        return false;
    };
    let is_mine = |row: &Json| {
        row["id"].as_str() == Some(rec.mine_sid.as_str())
            && row["item"].as_str() == Some(resource)
    };
    if let Ok(rows) = supplier.sup.depleted() {
        if rows.iter().any(is_mine) {
            return true;
        }
    }
    // Replace a rail field proactively before it empties when its remaining
    // reserve covers less than the remaining victory need and will be gone
    // within two game hours at the line's actual rate.
    if resource == "scrap" {
        let drills: Vec<crate::geometry::templates::base::Entity> = Supplier::legs(mine_rec)
            .into_iter()
            .filter(|(item, _)| item == resource)
            .flat_map(|(_, drills)| drills)
            .collect();
        let reserve = supplier.sup.ore_amount(&drills, resource).unwrap_or(0) as f64;
        let rate = mine_rec
            .feeds
            .get("scrap")
            .map(|f| if f.cap > 0.0 { f.load.min(f.cap) } else { f.load })
            .unwrap_or(0.0)
            .max(0.0);
        let required = supplier.required_reserve(
            resource,
            order["rate"].as_f64().unwrap_or(rate),
            order.get("reserve_packs").and_then(Json::as_f64),
        );
        if rate > 0.0 && reserve > 0.0 && reserve + 1e-6 < required && reserve / rate < 2.0 * 3600.0 {
            return true;
        }
    }
    // A line whose field still has ore and whose belt covers the district load
    // is healthy even when the remaining reserve is below the whole victory
    // path need: rotating it on reserve alone would create a duplicate line.
    // Only an exhausted field (or a genuine non-power rate shortfall) asks for
    // a successor line.
    if let Ok((_, shorts)) = supplier.sup.running_life_reports() {
        if shorts.iter().any(|row| {
            if !is_mine(row) || row["short_lived"] != true {
                return false;
            }
            let reason = row.get("short_lived_reason").and_then(|v| v.as_str()).unwrap_or("");
            if reason == "power" || row.get("power_state").and_then(|v| v.as_str()) == Some("needs_power") {
                return false;
            }
            let rate_short = row["rate_shortfall"].as_f64().unwrap_or(0.0) > 1e-6;
            rate_short && !reason.contains("power")
        }) {
            return true;
        }
    }
    false
}

/// Find the matching active-district plan to resume, or return field boxes to
/// exclude when the previous line's field is exhausted/short-lived.
pub(crate) fn select_previous_line(
    ctx: &LogisticsContext,
    existing: &IndexMap<String, PlanRecord>,
    active: &str,
    product: &str,
    resource: &str,
    order: &Json,
) -> Result<(Option<String>, Vec<[f64; 4]>)> {
    let supplier = RailSupplier::new(ctx.clone(), None)?;
    let mut excluded: Vec<[f64; 4]> = Vec::new();
    let mut previous: Option<String> = None;
    for record in existing.values() {
        if record.product != product || record.plan.district_id != active {
            continue;
        }
        let Some(step) = record.plan.step("rail") else { continue };
        let Some(saved) = step.params.get("order") else { continue };
        if record.status == "abandoned" {
            collect_field_boxes(&mut excluded, saved.get("exclude_fields").unwrap_or(&Json::Null));
            collect_field_boxes(&mut excluded, step.params.get("failed_fields").unwrap_or(&Json::Null));
            continue;
        }
        if !order_matches(saved, order) {
            continue;
        }
        let line_sid = format!("{}:rail", record.plan_id);
        let partial_rec = supplier.recs.get(&line_sid).is_some_and(|r| !r.fully_submitted());
        if step.status == "failed" && !partial_rec {
            let before = excluded.len();
            collect_field_boxes(&mut excluded, saved.get("exclude_fields").unwrap_or(&Json::Null));
            collect_field_boxes(&mut excluded, step.params.get("failed_fields").unwrap_or(&Json::Null));
            collect_field_boxes(
                &mut excluded,
                step.params.get("rail_result").and_then(|r| r.get("field_box")).unwrap_or(&Json::Null),
            );
            collect_field_boxes(
                &mut excluded,
                step.params.get("rail_result").and_then(|r| r.get("failed_fields")).unwrap_or(&Json::Null),
            );
            if excluded.len() == before && step.params.get("failed_fields").and_then(Json::as_array).is_none_or(Vec::is_empty) {
                // Failure before a field was selected (e.g. layout/join error):
                // retry this same plan instead of building a duplicate receiver/sink.
                previous = Some(record.plan_id.clone());
                break;
            }
            continue;
        }
        if step.status == "done" && rail_line_needs_successor(&supplier, &line_sid, resource, order) {
            if let Some(b) = supplier.recs.get(&line_sid).and_then(|r| r.field_box) {
                push_box(&mut excluded, b);
            }
            for b in parse_boxes(saved.get("exclude_fields").unwrap_or(&Json::Null)) {
                push_box(&mut excluded, b);
            }
            continue;
        }
        // Pending/submitted/incomplete rail steps reuse the same plan id (continue
        // the same plan); a healthy done line is also returned so no duplicate
        // line is ever created while it covers demand.
        previous = Some(record.plan_id.clone());
        break;
    }
    Ok((previous, excluded))
}

/// Scrap recycling capacity of a bus district's existing `sa_scrap_recycler`
/// modules (primary recyclers only; each scrap recycler consumes 2.5 scrap/s).
fn scrap_recycler_capacity(bus: &crate::geometry::bus_layout::BusState) -> f64 {
    bus.modules
        .iter()
        .filter(|m| {
            m.kind == "sa_scrap_recycler"
                && m.info.get("input").and_then(Json::as_str) == Some("scrap")
        })
        .filter_map(|m| m.info.get("recyclers").and_then(Json::as_i64))
        .sum::<i64>() as f64
        * 2.5
}

/// Recyclers needed by an added scrap sink module: cover the deficit past the
/// district's existing scrap recyclers. When the sink branch is full its belt
/// backs up into the receiver splitter, which then sends the remaining scrap
/// to the existing recycler feed; the sink only adds the missing capacity.
fn scrap_sink_recyclers(deficit: f64) -> i64 {
    ((deficit / 2.5) - 1e-9).ceil().max(1.0) as i64
}

/// When the requested scrap rate exceeds the district's recycler capacity, add
/// a normal `sa_scrap_recycler` sink module sized for the deficit (no bus
/// outputs, all recycled products go through its own void loop).
fn scrap_sink_step(
    ctx: &LogisticsContext,
    bus: &crate::geometry::bus_layout::BusState,
    rate: f64,
) -> Option<PlanStep> {
    let deficit = rate - scrap_recycler_capacity(bus);
    if deficit <= 1e-6 {
        return None;
    }
    let recyclers = scrap_sink_recyclers(deficit);
    let sink_rate = recyclers as f64 * 2.5;
    let void_recyclers = crate::geometry::templates::planetary::scrap_void_recyclers(sink_rate);
    let data = ctx.data();
    let spec = json!({
        "recyclers": recyclers,
        "input_item": "scrap",
        "in_rate": sink_rate,
        "outputs": [],
        "belt": bus.belt_now(),
        "inserter": ctx.tech().best("inserter", &data, None),
        "pole": bus.pole,
        "void_recyclers": void_recyclers,
        "modules": [],
        "aquilo_heat": false,
    });
    let mut step = PlanStep::new(
        "sink",
        "sa_scrap_recycler",
        &format!("扩建废料回收 {} 台（+{:.1}/s）", recyclers, sink_rate),
    );
    step.params = district::map(spec);
    step.outputs.insert("scrap".into(), sink_rate);
    Some(step)
}

/// Base-grid storage for the extra sink recyclers. Fulgora's connected
/// lightning grid recharges in storms and must bridge the dark gap; each new
/// sink recycler plus its fast inserters adds continuous load to the shared
/// bus network, so add a connected `fulgora_lightning_power` step sized for it
/// on the normal generator path (place_power + power::link).
/// Nameplate MW and spread-rod count for the base grid storage added with a
/// scrap sink. 1.5x the added sink load covers the shared district load plus
/// the island's existing night storage deficit; 50 kW/rod is the measured
/// long-run average of spread Fulgora lightning rods across a day/night cycle
/// (nominal 1.5 MW peak is reached only during storm strikes).
fn scrap_sink_power_sizing(recyclers: i64, void_recyclers: i64, chests: i64) -> (f64, i64) {
    let inserters = 2 * (recyclers + void_recyclers + chests);
    let load_kw = (recyclers + void_recyclers) as f64 * 180.0 + inserters as f64 * 46.0;
    let target_mw = (load_kw * 1.5 / 1000.0).max(0.1);
    let attractors = ((target_mw * 1000.0 / 50.0).ceil() as i64).max(1);
    (target_mw, attractors)
}

fn scrap_sink_power_step(
    ctx: &LogisticsContext,
    bus: &crate::geometry::bus_layout::BusState,
    recyclers: i64,
    sink_rate: f64,
) -> Option<PlanStep> {
    if crate::rules::surface_ctx::canonical_planet(&ctx.surface()) != "fulgora" {
        return None;
    }
    let data = ctx.data();
    let tech = ctx.tech();
    if !tech.recipe_enabled("lightning-rod") || !tech.recipe_enabled("accumulator") {
        return None;
    }
    let void_recyclers = crate::geometry::templates::planetary::scrap_void_recyclers(sink_rate);
    let chests = crate::geometry::templates::planetary::void_return_chests("scrap", sink_rate);
    let (target_mw, attractors) = scrap_sink_power_sizing(recyclers, void_recyclers, chests);
    let params = json!({
        "target_mw": target_mw,
        "attractors": attractors,
        "belt": bus.belt_now(),
        "inserter": tech.best("inserter", &data, None),
        "pole": bus.pole,
        "aquilo_heat": false,
        "use_collector": tech.recipe_enabled("lightning-collector"),
        "fuel_item": null,
        "long_inserter": null,
        "acid_steam_engine": false,
        "acid_startup_solar": false,
        "_land_link": true,
    });
    let mut step = PlanStep::new(
        "power",
        "fulgora_lightning_power",
        &format!("扩建雷电源 {:.2} MW（供给废料扩容回收）", target_mw),
    );
    step.params = district::map(params);
    Some(step)
}

pub(crate) fn run_locked(
    ctx: &LogisticsContext,
    spec: &Json,
    mode: &str,
    wait: bool,
) -> Result<Json> {
    ctx.perception.refresh_game_data()?;
    let data = ctx.data();
    let surface = ctx.surface();
    let resource = spec["resource"].as_str().unwrap();
    let rate = spec["rate"].as_f64().unwrap();
    let elevated = spec["elevated"].as_str().unwrap_or("auto");
    let missing = missing_rail_techs(&ctx.tech(), &data, resource, elevated, &surface);
    if !missing.is_empty() {
        return Ok(json!({
            "ok": false, "state": "needs_research", "rail_possible": true,
            "needs_research": missing,
            "reason": format!("还需要研究铁路科技：{}", missing.join(", ")),
            "resource": resource, "rate": rate,
        }));
    }
    let active = ctx.active_district_id();
    let bus = ctx
        .bus_state(None)
        .ok_or_else(|| Error::Command("请先初始化工业区总线".into()))?;
    let mut order = spec.clone();
    order["build_mode"] = json!(mode);
    let existing = district::store(ctx)?.plans(Some(&surface))?;
    let product = format!("rail:{resource}");
    let (previous_id, excluded) =
        select_previous_line(ctx, &existing, &active, &product, resource, &order)?;
    let id = if let Some(previous) = previous_id {
        let record = &existing[&previous];
        if record.plan.step("rail").unwrap().params["order"]["build_mode"] != mode {
            return Err(Error::Command("请用原施工模式继续这条铁路计划".into()));
        }
        previous
    } else {
        if !excluded.is_empty() {
            order["exclude_fields"] = json!(excluded);
        }
        RailSupplier::new(ctx.clone(), None)?
            .validate_supply(resource, elevated)
            .map_err(|error| {
                if is_supply_err(&error) {
                    Error::Command(error.to_string())
                } else {
                    error
                }
            })?;
        let kind = if data.is_fluid(resource) {
            "rail_tank"
        } else {
            "rail_inlet"
        };
        let mut plan = planning::new_plan(ctx, &product, rate, &existing);
        let mut receiver = PlanStep::new("receiver", kind, "建造铁路接收口");
        receiver.params = district::map(json!({
            "item":resource, "rate":rate, "belt":bus.belt_now(),
            "pole":ctx.tech().best("pole", &data, None),
        }));
        let sink = if resource == "scrap" {
            scrap_sink_step(ctx, &bus, rate)
        } else {
            None
        };
        let sink_power = sink.as_ref().and_then(|step| {
            let recyclers = step.params.get("recyclers").and_then(Json::as_i64)?;
            let sink_rate = step.params.get("in_rate").and_then(Json::as_f64)?;
            scrap_sink_power_step(ctx, &bus, recyclers, sink_rate)
        });
        let mut rail = PlanStep::new("rail", "rail_direct", "建设直达铁路");
        rail.params.insert("order".into(), order);
        rail.needs.push("receiver".into());
        if let Some(mut sink) = sink {
            sink.needs.push("receiver".into());
            rail.needs.push("sink".into());
            if let Some(mut power) = sink_power {
                // Build after the sink so the power site search avoids the
                // already placed sink expansion and keeps the receiver first.
                power.needs.push("receiver".into());
                rail.needs.push("power".into());
                plan.steps.extend([receiver, sink, power, rail]);
            } else {
                plan.steps.extend([receiver, sink, rail]);
            }
        } else {
            plan.steps.extend([receiver, rail]);
        }
        let id = plan.id.clone();
        planning::persist(ctx, plan)?;
        id
    };
    let record = plan_run::record(ctx, &id)?;
    let execution = if record
        .plan
        .step("rail")
        .is_some_and(|step| step.status == "done")
    {
        Json::Null
    } else {
        plan_run::run_locked(
            ctx,
            record,
            plan_run::Options {
                mode: BuildMode::parse(mode),
                max_steps: 4,
                wait,
                timeout: 600.0,
            },
        )?
    };
    let plan = plan_run::record(ctx, &id)?.plan;
    let receiver = plan.step("receiver").unwrap();
    let rail = plan.step("rail").unwrap();
    let x = receiver
        .module_id
        .as_deref()
        .and_then(|id| ctx.bus_state(None)?.module(id).map(|module| module.x));
    let rail_result = rail.params.get("rail_result").cloned().unwrap_or(Json::Null);
    let mut ok = execution["ok"] != false && rail.status != "failed";
    let mut blocked_reason: Option<Json> = None;
    let mut state: Option<Json> = None;
    let mut needs_research: Option<Json> = None;
    let mut rail_possible: Option<Json> = None;
    if rail_result.get("ok") == Some(&json!(false)) {
        ok = false;
        state = Some(rail_result.get("state").cloned().unwrap_or_else(|| json!("blocked")));
        rail_possible = Some(rail_result.get("rail_possible").cloned().unwrap_or(json!(false)));
        blocked_reason = rail_result.get("reason").cloned();
        needs_research = rail_result.get("needs_research").cloned();
    } else if !ok {
        state = Some(json!("blocked"));
        rail_possible = Some(json!(false));
        let note = rail.note.clone();
        blocked_reason = Some(if !note.is_empty() {
            json!(note)
        } else if !execution["error"].is_null() {
            execution["error"].clone()
        } else {
            json!("rail_direct 未完成施工")
        });
    }
    let mut response = json!({
        "ok":ok, "complete":rail.status == "done",
        "plan":id, "plan_id":id, "module":receiver.module_id, "x":x,
        "rail":rail_result,
        "status":rail.status,
    });
    if let Some(value) = state { response["state"] = value; }
    if let Some(value) = rail_possible { response["rail_possible"] = value; }
    if let Some(value) = blocked_reason { response["reason"] = value; }
    if let Some(value) = needs_research { response["needs_research"] = value; }
    for field in ["in_progress", "left", "results"] {
        if let Some(value) = execution.get(field) {
            response[field] = value.clone();
        }
    }
    Ok(response)
}

pub(crate) fn submit(
    ctx: &LogisticsContext,
    plan: &mut Plan,
    index: usize,
    mode: &str,
) -> Result<Json> {
    let receiver = plan
        .step("receiver")
        .ok_or_else(|| Error::Command("铁路计划缺少接收口".into()))?;
    let receiver_ports = receiver.params["_ports"]
        .as_array()
        .ok_or_else(|| Error::Command("铁路接收口尚未定位".into()))?;
    let port = receiver_ports
        .iter()
        .find(|p| p.get("port").and_then(Json::as_str) == Some("in") || p.get("kind").and_then(Json::as_str) == Some("in"))
        .or_else(|| receiver_ports.first())
        .ok_or_else(|| Error::Command("铁路接收口尚未定位".into()))?;
    let out_port = receiver_ports
        .iter()
        .find(|p| p.get("port").and_then(Json::as_str) == Some("out") || p.get("kind").and_then(Json::as_str) == Some("out"))
        .cloned();
    let out_sink_port = receiver_ports
        .iter()
        .find(|p| p.get("port").and_then(Json::as_str) == Some("out_sink"))
        .cloned();
    let at: Tile = serde_json::from_value(port["at"].clone())?;
    let anchors: Vec<Tile> = serde_json::from_value(receiver.params["_anchors"].clone())?;
    let belt = receiver.params["belt"].as_str().unwrap();
    let order = &plan.steps[index].params["order"];
    let rail_mode = order["build_mode"].as_str().unwrap_or(mode);
    let resource = order["resource"].as_str().unwrap();
    let elevated = order["elevated"].as_str().unwrap_or("auto");
    let failed_before: Vec<Json> = plan.steps[index]
        .params
        .get("failed_fields")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let missing = missing_rail_techs(&ctx.tech(), &ctx.data(), resource, elevated, &ctx.surface());
    if !missing.is_empty() {
        let reply = json!({
            "ok": false, "state": "needs_research", "rail_possible": true,
            "needs_research": missing,
            "reason": format!("还需要研究铁路科技：{}", missing.join(", ")),
        });
        let step = &mut plan.steps[index];
        step.params.insert("rail_result".into(), reply.clone());
        step.job = None;
        step.jobs = vec![];
        return Ok(reply);
    }
    let mut exclude_fields = parse_boxes(order.get("exclude_fields").unwrap_or(&Json::Null));
    for value in failed_before.iter().chain(
        order.get("exclude_fields").and_then(Json::as_array).into_iter().flatten(),
    ) {
        let Some(b) = value.as_array() else { continue; };
        if b.len() >= 4 {
            if let (Some(x0), Some(y0), Some(x1), Some(y1)) =
                (b[0].as_f64(), b[1].as_f64(), b[2].as_f64(), b[3].as_f64())
            {
                let box4 = [x0, y0, x1, y1];
                if !exclude_fields.iter().any(|x| *x == box4) {
                    exclude_fields.push(box4);
                }
            }
        }
    }
    let opts = RailOpts {
        wagons: order["wagons"].as_i64().unwrap(),
        max_radius: order["max_radius"].as_i64().unwrap(),
        min_dist: order["min_dist"].as_f64().unwrap(),
        elevated: elevated.into(),
        allow_foundation: order["allow_foundation"] == true,
        signals: order["signals"] == true,
        exclude_fields,
        reserve_packs: order.get("reserve_packs").and_then(Json::as_f64),
        ..Default::default()
    };
    let receiver_join = if resource == "scrap" {
        let sink = plan.step("sink").and_then(|s| {
            let port = s.params.get("_ports")?.as_array()?.first()?.clone();
            Some(json!({
                "port": port,
                "module": s.module_id.as_deref().map(|m| json!(m)).unwrap_or(Json::Null),
                "recyclers": s.outputs.get("scrap").copied().map(|v| json!(v)).unwrap_or(Json::Null),
            }))
        });
        out_port.map(|p| {
            let mut v = json!({
                "port": p,
                "receiver_module": receiver.params.get("module_id").cloned().unwrap_or(Json::Null),
                "plan_id": plan.id,
            });
            if let Some(sink) = sink {
                v["sink"] = sink;
            }
            if let Some(op) = &out_sink_port {
                v["out_sink"] = op.clone();
            }
            v
        })
    } else {
        None
    };
    let mut rail_supplier = RailSupplier::new(ctx.clone(), None)?;
    rail_supplier.receiver_join = receiver_join;
    let result = rail_supplier.supply(
        &format!("{}:rail", plan.id),
        resource,
        at,
        port["d"].as_i64().unwrap(),
        order["rate"].as_f64().unwrap(),
        &anchors,
        rail_mode,
        belt,
        &opts,
    );
    let mut reply = match result {
        Err(error) if is_supply_err(&error) => {
            let reason = error.to_string();
            let missing_now = missing_rail_techs(&ctx.tech(), &ctx.data(), resource, elevated, &ctx.surface());
            if !missing_now.is_empty() {
                json!({"ok":false,"state":"needs_research","rail_possible":true,
                       "needs_research":missing_now,"reason":reason})
            } else {
                json!({"ok":false,"state":"blocked","rail_possible":false,"reason":reason})
            }
        }
        result => result?,
    };
    if reply["ok"] == false && reply.get("state").is_none() {
        reply["state"] = json!("blocked");
        reply["rail_possible"] = json!(false);
    }
    let mut jobs: Vec<_> = [
        &reply["job_infra"],
        &reply["mine"]["job"],
        &reply["job"],
        &reply["job_train"],
    ]
    .into_iter()
    .filter_map(Json::as_i64)
    .collect();
    jobs.sort_unstable();
    jobs.dedup();
    if reply["ok"] == true && jobs.is_empty() {
        reply = json!({"ok":false,"state":"blocked","rail_possible":false,
                       "reason":"铁路施工缺少游戏任务号，需要核对"});
    }
    let step = &mut plan.steps[index];
    if reply["ok"] != true {
        if let Some(failed) = reply.get("failed_fields").and_then(Json::as_array) {
            let mut merged = step
                .params
                .get("failed_fields")
                .and_then(Json::as_array)
                .cloned()
                .unwrap_or_default();
            for row in failed {
                if !merged.contains(row) {
                    merged.push(row.clone());
                }
            }
            step.params.insert("failed_fields".into(), json!(merged));
        }
        if let Some(b) = reply.get("field_box").filter(|v| !v.is_null()) {
            let mut merged = step
                .params
                .get("failed_fields")
                .and_then(Json::as_array)
                .cloned()
                .unwrap_or_default();
            if !merged.iter().any(|row| row == b) {
                merged.push(b.clone());
            }
            step.params.insert("failed_fields".into(), json!(merged));
        }
    }
    step.params.insert("rail_result".into(), reply.clone());
    step.job = jobs.last().copied();
    step.jobs = jobs;
    Ok(reply)
}

#[cfg(test)]
mod scrap_sink_size_tests {
    use super::{scrap_sink_power_sizing, scrap_sink_recyclers};

    #[test]
    fn scrap_sink_power_covers_load_with_realistic_storage_and_rods() {
        // 3 sink + 4 void recyclers + 3 return chests = 20 inserters.
        let (mw, rods) = scrap_sink_power_sizing(3, 4, 3);
        let load_kw = 7.0 * 180.0 + 20.0 * 46.0;
        assert!((mw - load_kw * 1.5 / 1000.0).abs() < 1e-6);
        assert!(mw * 1000.0 / 40.0 > 80.0, "needs over 80 accumulators at 40kW each");
        assert_eq!(rods, (mw * 1000.0 / 50.0).ceil() as i64);
        assert!(rods >= 60, "rods sized for ~50kW average, got {rods}");
        // Larger district grows both storage and rod spread proportionally.
        let (big_mw, big_rods) = scrap_sink_power_sizing(4, 5, 4);
        assert!(big_mw > mw && big_rods > rods);
    }

    #[test]
    fn scrap_sink_covers_the_district_recycler_deficit() {
        // p2 capacity 20, line 30 -> deficit 10 -> 4 recyclers.
        assert_eq!(scrap_sink_recyclers(10.0), 4);
        // p3 capacity 7.5, line 15 -> deficit 7.5 -> 3 recyclers.
        assert_eq!(scrap_sink_recyclers(7.5), 3);
        // A small deficit still needs at least one recycler.
        assert_eq!(scrap_sink_recyclers(2.0), 1);
    }
}
