//! Execute a recorded plan mining step using the common belt and railway suppliers.
use super::mining_step::{prepare, route_order, MiningPort, MiningStep, RouteOrder};
use crate::core::{BoxI, Error, Json, JsonExt, Result, Tile};
use crate::geometry::{
    bus_layout::{BusManager, BusState},
    templates::{base::{add1, opposite}, production},
};
use crate::logistics::base::dist_i;
use crate::logistics::mining::{is_supply_err, Supplier, SupplyOpts, FUEL_ITEMS, SHORT_FIELD};
use crate::logistics::rail_direct::{RailOpts, RailSupplier};
use crate::logistics::LogisticsContext;
use crate::rules::gamedata::GameData;
use crate::world::Plan;
use serde_json::{json, Map};
use std::collections::{BTreeMap, HashSet};

fn known_failure(r: Result<Json>, id: &str) -> Result<Json> {
    match r {
        Err(e) if is_supply_err(&e) => Ok(json!({"ok":false,"id":id,"reason":e.to_string()})),
        other => other,
    }
}

fn reconcile_supply(id: &str, job: i64, state: &Json) -> Json {
    let state_name = state["state"].as_str().unwrap_or("unknown");
    let label = format!("supply:{id}");
    if state["label"] == label && state_name == "done" && state["id"].as_i64() == Some(job) {
        return json!({"ok":true,"id":id,"skipped":"已建过"});
    }
    json!({"ok":false,"id":id,"job":job,"state":state_name,
        "reason":format!("已有施工记录，但任务 {job} 未核实完工（{state_name}）；未重复下发")})
}

pub(super) fn distance(s: &Supplier, item: &str, at: Tile, limit: i64) -> Option<f64> {
    if !s
        .c
        .data()
        .raw_resources_for_surface(&s.c.surface())
        .contains(item)
    {
        return None;
    }
    s.clusters(item, at, limit.max(2048))
        .ok()?
        .into_iter()
        .filter_map(|c| {
            c["dist"]
                .as_f64()
                .or_else(|| {
                    Some(
                        (c["center"]["x"].as_f64()? - at.0 as f64)
                            .hypot(c["center"]["y"].as_f64()? - at.1 as f64),
                    )
                })
                .filter(|d| d.is_finite())
        })
        .min_by(f64::total_cmp)
}

fn keep_free(ctx: &LogisticsContext, s: &Supplier, at: Tile) -> HashSet<Tile> {
    let mut reserved = HashSet::new();
    let fed: HashSet<_> = s.recs.values().map(|r| r.target).collect();
    if let Some(bus) = ctx.bus_state(None) {
        for m in bus.modules.iter().chain(&bus.detached) {
            for p in &m.ports {
                let o = p.outside();
                if p.kind == "in"
                    && (p.external || m.external.contains(&p.name))
                    && o != at
                    && !fed.contains(&o)
                    && dist_i(o, at) <= 40.0
                {
                    reserved.extend([o, add1(o, (p.d + 4) % 16), add1(o, (p.d + 12) % 16)]);
                }
            }
        }
    }
    reserved
}

// The pending modules are placed after some of the plan's mine routes. Give
// those routes the same construction envelope before their first placement.
fn pending_bus_area_with_pad(
    bus: &BusState,
    next_x: i64,
    plan: &Plan,
    data: &GameData,
    pad_x: i64,
) -> Option<BoxI> {
    let mut width = 0;
    let mut height = 0;
    let mut new_lanes = HashSet::new();
    for step in plan.steps.iter().filter(|step| {
        matches!(step.status.as_str(), "pending" | "failed")
            && super::terrain::bus_step(&step.kind)
    }) {
        let Ok(layout) = production::layout(&step.kind, &json!(step.params), data) else {
            continue;
        };
        let (w, h) = layout.size();
        width += w + bus.slot_gap;
        height = height.max(h);
        new_lanes.extend(step.outputs.keys().filter(|item| {
            !data.is_fluid(item) && bus.lane_of(item).is_none()
        }));
    }
    if width == 0 {
        return None;
    }
    let geom = bus.geom();
    Some(BoxI::new(
        next_x,
        geom.north_edge(bus.rows() + new_lanes.len() as i64 + 1) - 1,
        next_x + width + pad_x,
        geom.slot_y() + height + 8,
    ))
}

fn pending_bus_area(bus: &BusState, next_x: i64, plan: &Plan, data: &GameData) -> Option<BoxI> {
    pending_bus_area_with_pad(bus, next_x, plan, data, super::placement::MAX_SLOT_OFFSET)
}

struct Executor<'a> {
    rail: RailSupplier,
    setup: &'a MiningStep,
    mode: &'a str,
    inserter: String,
    rail_available: bool,
    rail_limit: i64,
    tight_pending_bus_area: Option<BoxI>,
}

impl Executor<'_> {
    fn belt_once(&mut self, p: &MiningPort, lasting: bool) -> Result<Json> {
        // A recorded external inlet can sit just inside the protected lane
        // rows. Reserve only its own approach, facing out of the inlet.
        let outward = (!self.setup.power).then(|| opposite(p.direction));
        let opts = SupplyOpts {
            drill: self.setup.drill.clone(),
            inserter: self.inserter.clone(),
            reserve: p.reserve.clone(),
            share: !self.setup.power,
            tappable: !self.setup.power,
            keep_free: keep_free(&self.rail.c, &self.rail.sup, p.at),
            port_access: self.rail.c.district_port_access(p.at, outward),
            lasting,
            ..Default::default()
        };
        known_failure(
            self.rail.sup.supply(
                &p.supply_id,
                &p.items,
                p.at,
                p.direction,
                p.rate,
                Some(&p.split),
                &self.setup.anchors,
                self.mode,
                &self.setup.belt,
                &self.setup.pole,
                opts,
            ),
            &p.supply_id,
        )
    }

    fn belt(&mut self, p: &MiningPort, lasting: bool) -> Result<Json> {
        let first = self.belt_once(p, lasting)?;
        if first["ok"] == true {
            return Ok(first);
        }
        let reason = first["reason"].as_str().unwrap_or_default();
        let blocked_by_envelope = reason.contains("不连通")
            || reason.contains("放不下")
            || reason.starts_with(SHORT_FIELD)
            || reason.contains("找不到路线");
        if blocked_by_envelope
            && self.tight_pending_bus_area.is_some()
            && self.rail.sup.pending_bus_area != self.tight_pending_bus_area
        {
            // On island/peninsula maps (notably Fulgora), the speculative +MAX_SLOT_OFFSET
            // eastern detour pad can reach across a narrow dry neck and seal off the only
            // reachable mine. Retry once with the exact pending module width (+4 buffer).
            let saved = self.rail.sup.pending_bus_area;
            self.rail.sup.clear_cached_failure(&p.supply_id);
            self.rail.sup.pending_bus_area = self.tight_pending_bus_area;
            let retry = self.belt_once(p, lasting);
            self.rail.sup.pending_bus_area = saved;
            if let Ok(ref res) = retry {
                if res["ok"] == true {
                    return retry;
                }
            }
        }
        Ok(first)
    }

    fn train(&mut self, p: &MiningPort, force_ore: bool, lasting: bool) -> Result<Json> {
        let [item] = p.items.as_slice() else {
            return known_failure(
                super::mining_rail::supply(
                    &mut self.rail,
                    self.setup,
                    p,
                    self.mode,
                    &self.inserter,
                    self.rail_limit,
                    force_ore,
                ),
                &p.supply_id,
            );
        };
        let opts = RailOpts {
            drill: self.setup.drill.clone(),
            lasting,
            ..Default::default()
        };
        let mut out = known_failure(
            self.rail.supply(
                &p.supply_id,
                item,
                p.at,
                p.direction,
                p.rate,
                &self.setup.anchors,
                self.mode,
                &self.setup.belt,
                &opts,
            ),
            &p.supply_id,
        )?;
        // A railway left half-built would block the port for every other route.
        if out["ok"] == false && out["state"].is_null() && self.rail.abandon(&p.supply_id, self.mode)? {
            out["reason"] = json!(format!("{}；已拆除未完工的铁路", out["reason"].as_str().unwrap_or_default()));
        }
        Ok(out)
    }

    fn rail_started(&self, supply_id: &str) -> bool {
        self.rail.recs.contains_key(supply_id)
            || ["ore", "fuel"].iter().any(|tag| {
                let key = format!("{supply_id}:{tag}");
                self.rail.recs.contains_key(&key) || self.rail.sup.recs.contains_key(&key)
            })
    }

    fn port(&mut self, p: &MiningPort) -> Result<Json> {
        if self.rail.replaced(&p.supply_id) {
            return Ok(json!({"ok":true,"id":p.supply_id,"skipped":"已改由铁路供料"}));
        }
        if let Some(record) = self.rail.sup.recs.get(&p.supply_id) {
            let Some(job) = record.job else {
                return Ok(json!({"ok":false,"id":p.supply_id,"state":"unknown",
                    "reason":"已有送料账本记录但缺少施工任务号；未重复下发"}));
            };
            let state = self.rail.c.job_status(job)?;
            if self.mode == "instant"
                && state["state"] == "gone"
                && record.id == p.supply_id
                && record.target == p.at
                && record.d == p.direction
                && record.items == p.items
                && record.fluid.is_none()
                && !record.entities.is_empty()
                && super::repair::owned_layout_exists(&self.rail.c, &self.rail.c.to_specs(&record.entities))?
            {
                return Ok(json!({"ok":true,"id":p.supply_id,"state":"verified",
                    "skipped":"已核实原送料线","verified_job":job}));
            }
            if state["id"]==job && state["label"]==format!("supply:{}",p.supply_id)
                && matches!(state["state"].as_str(),Some("failed"|"cancelled"|"done_with_conflicts"))
            {
                let entities=self.rail.c.to_specs(&record.entities);
                let reply=self.rail.c.bridge().call("build",json!({"entities":entities,"mode":self.mode,
                    "label":state["label"],"surface":self.rail.c.surface(),"atomic":true}))?;
                if reply["accepted"]==true {
                    self.rail.sup.recs.get_mut(&p.supply_id).unwrap().job=reply["job"].as_i64();
                    self.rail.sup.save()?;
                    return Ok(json!({"ok":true,"job":reply["job"],"id":p.supply_id}));
                }
            }
            return Ok(reconcile_supply(&p.supply_id, job, &state));
        }
        let merge_pending = if let Some(store) = &self.rail.c.store {
            let journal = super::journal::StepJournal::new(
                &store.path_for(Some(&self.rail.c.surface())),
                &p.supply_id,
                "merge",
            );
            journal.pending()?.is_some()
        } else {
            false
        };
        if merge_pending || (self.rail_started(&p.supply_id) && !self.rail.abandon(&p.supply_id, self.mode)?) {
            // RailSupplier creates its final-state record when the first phase is submitted.
            // Neither a skip reported by that supplier nor a competing belt is safe here.
            return Ok(
                json!({"ok":false,"id":p.supply_id,"state":"needs_reconciliation",
                "reason":"已有铁路记录；必须核实轨道、矿场和列车的施工任务后才能继续"}),
            );
        }
        let candidate = if !self.rail_available {
            None
        } else if let [item] = p.items.as_slice() {
            distance(&self.rail.sup, item, p.at, self.rail_limit).map(|d| (item.as_str(), d))
        } else if let Some((ore, fuel)) = super::mining_rail::items(p) {
            let ore_d = distance(&self.rail.sup, ore, p.at, self.rail_limit)
                .filter(|d| *d > self.rail_limit as f64);
            if let Some(d) = ore_d {
                Some((ore, d))
            } else if !super::mining_rail::near_fuel(&self.rail, fuel, p.at, self.rail_limit) {
                distance(&self.rail.sup, fuel, p.at, self.rail_limit).map(|d| (fuel, d))
            } else {
                None
            }
        } else {
            None
        };
        let order = route_order(
            self.rail_available,
            candidate.map(|(_, d)| d),
            self.rail_limit,
        );
        if order == RouteOrder::RailThenBelt {
            let force_ore = p.items.len() == 1
                || candidate.is_some_and(|(item, _)| !FUEL_ITEMS.contains(&item));
            let mut r = self.train(p, force_ore, false)?;
            if r["ok"] == true {
                let (item, d) = candidate.unwrap();
                add_escalation(
                    &mut r,
                    &format!(
                        "最近 {item} 矿距 {d:.0} 格超过阈值 {} 格，自动升级 1-N-1 铁路",
                        self.rail_limit
                    ),
                );
                return Ok(r);
            }
            if self.rail_started(&p.supply_id) {
                return Ok(r);
            }
            let belt = self.belt(p, false)?;
            if belt["ok"] == true {
                return Ok(belt);
            }
            return Ok(json!({"ok":false,"id":p.supply_id,"reason":format!(
                "铁路：{}；传送带：{}",r["reason"].as_str().unwrap_or_default(),
                belt["reason"].as_str().unwrap_or_default())}));
        }
        // A train can fetch from a lasting field that belts cannot reach, across a sea for example.
        // The field that runs out early stays the last resort.
        let single = p.items.len() == 1;
        let mut r = self.belt(p, single && order == RouteOrder::BeltThenRail)?;
        let short = r["reason"].as_str().filter(|why| why.starts_with(SHORT_FIELD)).map(String::from);
        if let Some(why) = short {
            let mut rail = self.train(p, true, true)?;
            if rail["ok"] == true {
                add_escalation(&mut rail, &format!("{why}，改由铁路供应"));
                return Ok(rail);
            }
            if self.rail_started(&p.supply_id) {
                return Ok(rail);
            }
            self.rail.sup.clear_cached_failure(&p.supply_id);
            r = self.belt(p, false)?;
            if r["ok"] == true {
                r["rail_error"] = rail["reason"].clone();
            }
        }
        if r["ok"] == true || order == RouteOrder::BeltOnly {
            return Ok(r);
        }
        let belt_error = r["reason"].as_str().unwrap_or_default();
        let mut rail = self.train(p, true, false)?;
        if rail["ok"] == true {
            add_escalation(
                &mut rail,
                &format!(
                    "传送带送料受阻（{}），自动切换 1-N-1 铁路兜底",
                    belt_error.chars().take(80).collect::<String>()
                ),
            );
            return Ok(rail);
        }
        // Prefer the belt failure as the primary diagnosis and keep the railway failure for investigation.
        Ok(
            json!({"ok":false,"id":p.supply_id,"reason":format!("{belt_error}；火车兜底也失败：{}",rail["reason"].as_str().unwrap_or_default())}),
        )
    }
}

fn add_escalation(result: &mut Json, reason: &str) {
    result["escalated_to_rail"] = json!(true);
    result["escalation_reason"] = json!(reason);
    let mut warnings = result.list_of("warnings").to_vec();
    warnings.push(json!(reason));
    result["warnings"] = json!(warnings);
}

/// The isolated test caller owns plan persistence and reconciliation of
/// outstanding Factorio jobs. Do not invoke on a live production ledger.
pub fn execute(ctx: &LogisticsContext, plan: &mut Plan, step_id: &str, mode: &str) -> Result<Json> {
    let ctx = ctx.with_district(&plan.district_id);
    let store = ctx
        .store
        .as_ref()
        .ok_or_else(|| Error::Command("施工需要世界账本".into()))?;
    let _mutation_lock = store.lock_game_mutation(Some(&ctx.surface()))?;
    execute_locked(&ctx, plan, step_id, mode)
}

pub(super) fn execute_locked(
    ctx: &LogisticsContext,
    plan: &mut Plan,
    step_id: &str,
    mode: &str,
) -> Result<Json> {
    let step = plan
        .step(step_id)
        .ok_or_else(|| Error::Command(format!("找不到步骤 {step_id}")))?;
    if matches!(step.status.as_str(), "submitted" | "done") {
        return Err(Error::Command(format!(
            "步骤 {step_id} 已下发，应先核查已有任务"
        )));
    }
    if !matches!(mode, "ghost" | "instant" | "character") {
        return Err(Error::Command("未知施工模式".into()));
    }
    let game = ctx.data();
    let tech = ctx.tech();
    let mut rail = RailSupplier::new(ctx.clone(), None)?;
    let mut tight_pending_bus_area = None;
    if let Some(bus) = ctx.bus_state(None) {
        let next_x = BusManager::new(bus.clone(), game.clone()).next_slot_x(&bus, 0);
        rail.sup.pending_bus_area = pending_bus_area(&bus, next_x, plan, &game);
        tight_pending_bus_area = pending_bus_area_with_pad(&bus, next_x, plan, &game, 4);
    }
    let existing = rail.sup.recs.keys().cloned().collect();
    let default_belt = ctx
        .bus_state(None)
        .map(|b| b.belt_now())
        .unwrap_or_else(|| "transport-belt".into());
    let setup = prepare(
        plan,
        step,
        &existing,
        &default_belt,
        &tech.best("pole", &game, None),
    )?;
    if setup.power {
        rail.sup.coal_site = plan.step(&setup.target_id).and_then(|s| s.params.get("_coal_site"))
            .map(|v| serde_json::from_value(v.clone())).transpose()
            .map_err(|_| Error::Command("电厂煤田记录无效".into()))?;
    }
    if setup.ports.is_empty() {
        return Ok(
            json!({"ok":false,"reason":format!("{} 没有记录外部口坐标（是否已建成？）",setup.target_id)}),
        );
    }
    let settings = ctx.s.read().unwrap();
    let rail_available = !setup.power && settings.rail_fallback
        && tech.researched("railway")
        && tech.researched("automated-rail-transportation");
    let rail_limit = if settings.rail_escalation_dist == 0 {
        500
    } else {
        settings.rail_escalation_dist
    };
    drop(settings);
    let mut ex = Executor {
        rail,
        setup: &setup,
        mode,
        inserter: tech.best("inserter", &game, None),
        rail_available,
        rail_limit,
        tight_pending_bus_area,
    };
    let mut results = Vec::new();
    let mut jobs = Vec::new();
    let mut verified = Map::new();
    for port in &setup.ports {
        if !setup.power {
            ex.rail.sup.select_sources(Some(&port.supply_id),None);
        }
        let existing = ex.rail.sup.recs.keys().cloned().collect();
        let updated = prepare(
            plan,
            plan.step(step_id).unwrap(),
            &existing,
            &default_belt,
            &setup.pole,
        )?;
        let p = updated.ports.iter().find(|p| p.name == port.name).unwrap();
        let mut r = ex.port(p)?;
        jobs.extend(
            ["job", "job_infra", "job_train"]
                .into_iter()
                .filter_map(|k| r[k].as_i64()),
        );
        jobs.extend(r["mine"]["job"].as_i64());
        jobs.extend(r.list_of("_jobs").iter().filter_map(Json::as_i64));
        if let Some(job) = r["verified_job"].as_i64() {
            verified.insert(p.name.clone(), json!(job));
        }
        let notes = ex.rail.sup.pop_notes();
        let mut warnings: Vec<_> = r
            .list_of("warnings")
            .iter()
            .filter_map(Json::as_str)
            .map(str::to_owned)
            .collect();
        warnings.extend(notes);
        if !warnings.is_empty() {
            r["warnings"] = json!(warnings);
            plan.step_mut(step_id)
                .unwrap()
                .warnings
                .extend(warnings.iter().cloned());
            for note in warnings {
                if !plan.warnings.contains(&note) {
                    plan.warnings.push(note);
                }
            }
        }
        let keys = [
            "id",
            "ok",
            "job",
            "mines",
            "poles",
            "reason",
            "skipped",
            "state",
            "verified_job",
            "missing",
            "warnings",
            "transport",
            "load_station",
            "unload_station",
            "rail_length",
            "train_rate",
            "train",
            "escalated_to_rail",
            "escalation_reason",
            "rail_error",
            "cached",
            "note",
            "moved_poles",
        ];
        if let Some(o) = r.as_object_mut() {
            o.retain(|k, _| keys.contains(&k.as_str()));
        }
        let fail = r["ok"] != true;
        let reason = r["reason"].clone();
        results.push(r);
        if fail {
            plan.step_mut(step_id).unwrap().note =
                format!("{}：{}", p.name, reason.as_str().unwrap_or_default())
                    .chars()
                    .take(200)
                    .collect();
            return Ok(json!({"ok":false,"supply":results,"reason":reason}));
        }
    }
    let mut bom = BTreeMap::new();
    let mut fluid_ports = vec![];
    let mut anchors = vec![];
    for p in &setup.ports {
        let mut entities = Vec::new();
        if let Some(r) = ex.rail.sup.recs.get(&p.supply_id) {
            entities.extend(&r.entities);
            fluid_ports.extend(
                r.mines
                    .iter()
                    .filter_map(|m| m.get("fluid_port"))
                    .filter(|v| v.is_object())
                    .cloned(),
            );
        }
        if let Some(r) = ex.rail.recs.get(&p.supply_id) {
            entities.extend(&r.entities);
            fluid_ports.extend(r.fluid_ports.iter().cloned());
        }
        for e in entities {
            *bom.entry(e.name.clone()).or_default() += 1;
            if game.poles.contains_key(&e.name) {
                anchors.push((e.x, e.y));
            }
        }
    }
    let step = plan.step_mut(step_id).unwrap();
    step.status = if results.iter().all(|r| !r["skipped"].is_null()) {
        "done"
    } else {
        "submitted"
    }
    .into();
    jobs.sort_unstable();
    jobs.dedup();
    step.jobs = jobs;
    step.job = step.jobs.last().copied();
    if !verified.is_empty() {
        step.params.insert("_verified_supply_jobs".into(), Json::Object(verified));
        step.note.clear();
    }
    if !bom.is_empty() {
        step.bom = bom.into_iter().collect();
    }
    if !fluid_ports.is_empty() {
        step.params.insert("_ports".into(), json!(fluid_ports));
    }
    if !anchors.is_empty() {
        step.params.insert("_anchors".into(), json!(anchors));
    }
    Ok(json!({"ok":true,"supply":results,"bom":step.bom}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::PlanStep;

    #[test]
    fn mine_routes_reserve_the_unbuilt_bus_slots_and_their_new_lanes() {
        let data = crate::rules::gamedata::bundled_space_age();
        let bus = BusState::new(0, 83);
        let mut plan = Plan::new("p1", "coal", 1.0);
        let mut lane = PlanStep::new("s1", "raw_lane", "coal");
        lane.params = super::super::district::map(json!({
            "item":"coal","rate":1.0,"belt":"transport-belt","pole":"small-electric-pole"
        }));
        lane.outputs.insert("coal".into(), 1.0);
        plan.steps.push(lane);
        let area = pending_bus_area(&bus, 100, &plan, &data).unwrap();
        assert_eq!(area.x0, 100);
        assert!(area.x1 > 148);
        assert!(area.y0 < bus.geom().lane_row(0));
        assert!(area.y1 > bus.geom().slot_y());
        plan.steps[0].status = "done".into();
        assert!(pending_bus_area(&bus, 100, &plan, &data).is_none());
    }

    #[test]
    fn only_the_known_completed_job_can_be_skipped_as_success() {
        let id = "p9:s1:in_a";
        let job = 7;
        for state in [
            "running",
            "blocked",
            "cancelled",
            "failed",
            "done_with_conflicts",
            "gone",
        ] {
            let value = reconcile_supply(
                id,
                job,
                &json!({"state":state,"id":job,"label":format!("supply:{id}")}),
            );
            assert_eq!(value["ok"], false);
            assert_eq!(value["state"], state);
        }
        assert_eq!(
            reconcile_supply(
                id,
                job,
                &json!({"state":"done","id":job,"label":"different"})
            )["ok"],
            false
        );
        let value = reconcile_supply(
            id,
            job,
            &json!({"state":"done","id":job,"label":format!("supply:{id}")}),
        );
        assert_eq!(value["ok"], true);
        assert!(value["job"].is_null());
    }

    #[test]
    fn add_escalation_appends_warning_without_dropping_prior_notes() {
        let mut res = json!({"ok": true, "warnings": ["原有提醒"]});
        add_escalation(&mut res, "传送带受阻，自动升级铁路");
        assert_eq!(res["escalated_to_rail"], true);
        assert_eq!(res["escalation_reason"], "传送带受阻，自动升级铁路");
        assert_eq!(
            res["warnings"],
            json!(["原有提醒", "传送带受阻，自动升级铁路"])
        );
    }

    #[test]
    fn pending_bus_area_ignores_fluid_only_outputs_for_belt_rows() {
        let data = crate::rules::gamedata::bundled_space_age();
        let bus = BusState::new(0, 83);
        let mut plan = Plan::new("p2", "sulfuric-acid", 1.0);
        let mut step = PlanStep::new("s1", "raw_lane", "coal");
        step.status = "failed".into();
        step.params = super::super::district::map(json!({
            "item":"coal","rate":1.0,"belt":"transport-belt","pole":"small-electric-pole"
        }));
        step.outputs.insert("water".into(), 10.0);
        plan.steps.push(step);
        let area = pending_bus_area(&bus, 50, &plan, &data).unwrap();
        assert_eq!(area.x0, 50);
        assert_eq!(area.y0, bus.geom().north_edge(bus.rows() + 1) - 1);
        let tight = pending_bus_area_with_pad(&bus, 50, &plan, &data, 4).unwrap();
        assert_eq!(tight.x0, 50);
        assert_eq!(tight.y0, area.y0);
        assert_eq!(tight.y1, area.y1);
        assert_eq!(area.x1 - tight.x1, super::super::placement::MAX_SLOT_OFFSET - 4);
    }
}
