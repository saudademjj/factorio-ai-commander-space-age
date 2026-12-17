use crate::core::{Error, Json, JsonExt, Result, Tile};
use crate::geometry::{
    bus_layout::BusState,
    routers::belt_router::Router as BeltRouter,
    templates::{
        base::{add, dirv, make, opposite, Entity, Layout, E, N, S, W},
        bus_tap::GROUP_PITCH,
        production,
        sa_machines::{entity_heating_kw, HEATING_TOWER, HEAT_PIPE},
    },
    terrain_math::{is_liquid_char, is_meltable_char, planet_terrain_plan, CONCRETE_ITEM, FILL_MAX},
};
use crate::logistics::{
    base::{entlikes, is_tile_in_boxes, offshore_intake_tiles},
    fluid::FluidSupplier,
    mining::{is_supply_err, Supplier, SupplyRec},
    rail_direct::{RailOpts, RailSupplier},
    LogisticsContext,
};
use crate::perception::scanner::Grid;
use crate::rules::surface_ctx::canonical_planet;
use crate::world::{entities_to_asset_records, Plan, PlanStep, WorldTransaction};
use serde_json::json;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};

/// Use the ordinary cross-district water and oil network planner when a
/// platform depot cannot host a dedicated raw resource inside its lease.
pub(super) fn run_external_raw(
    ctx: &LogisticsContext, plan: &mut Plan, index: usize, mode: &str, recovering: bool,
) -> Result<Json> {
    let step = &plan.steps[index];
    let fluid = step.params["fluid"].as_str().filter(|name| matches!(*name, "water" | "crude-oil"))
        .ok_or_else(|| Error::Command("外部化工供料只支持原油和水".into()))?;
    let mut requests = Vec::new();
    for id in &step.needs {
        let target = plan.step(id).filter(|target| target.kind == "chemical_cell" && target.status == "done"
            && target.module_id.as_deref() == Some(format!("{}:{id}", plan.id).as_str()))
            .ok_or_else(|| Error::Command(format!("没有已施工的化工设备 {id}")))?;
        let stubs: Vec<super::chemical_network::PlacedStub> = serde_json::from_value(target.params["_chemical_stubs"].clone())?;
        let ports: Vec<_> = stubs.into_iter().filter(|p| p.fluid == fluid && p.kind == "in")
            .map(|p| p.port).collect();
        if ports.is_empty() {
            return Err(Error::Command(format!("{id} 没有 {fluid} 入口")));
        }
        requests.push((id.clone(), ports));
    }
    if requests.is_empty() {
        return Err(Error::Command("没有登记的外部流体入口".into()));
    }
    if recovering {
        let supplier = Supplier::new(ctx.clone())?;
        let list = ctx.bridge().call("job_status", json!({}))?;
        for (cell, ports) in &requests {
            for port in ports {
                let id = format!("{}:{cell}:{port}", plan.id);
                if !supplier.recs.contains_key(&id)
                    && crate::core::utils::lua_list(&list).iter().any(|j| j["label"] == format!("fluid:{id}"))
                {
                    return Err(Error::Command(format!("外部供料 {id} 已有未登记游戏任务，需要先核对")));
                }
            }
        }
    }
    let mut feed_plan = plan.clone();
    let mut jobs = Vec::new();
    let mut feeds = Vec::new();
    for (cell, ports) in requests {
        let params = json!({"for":cell,"ports":ports,"_external_raw":true});
        feed_plan.steps[index] = PlanStep::new(&step.id, "fluid", &step.title);
        feed_plan.steps[index].params = super::district::map(params);
        let mut result = run(ctx, &mut feed_plan, index, mode)?;
        feeds.extend(result.list_of("supply").iter().cloned());
        if result["ok"] != true {
            result["external_raw"] = json!(true);
            result["supply"] = json!(feeds);
            return Ok(result);
        }
        jobs.extend(feed_plan.steps[index].jobs.iter().copied());
    }
    jobs.sort_unstable();
    jobs.dedup();
    let step = &mut plan.steps[index];
    step.job = jobs.last().copied();
    step.jobs = jobs;
    step.params.insert("_external_raw_feed".into(), json!(true));
    Ok(json!({"ok":true,"supply":feeds,"external_raw":true}))
}

fn confirm_recorded_raw_feed(
    ctx: &LogisticsContext, plan: &Plan, cell: &PlanStep, port: &Json, record: &SupplyRec, job: i64,
) -> Result<()> {
    let fail = |why: &str| Error::Command(format!("外部供料 {}：{why}", record.id));
    let tile: Tile = serde_json::from_value(port["tile"].clone())?;
    let at: Tile = serde_json::from_value(port["at"].clone())?;
    let fluid = port["items"][0].as_str().ok_or_else(|| fail("流体入口缺少物料"))?;
    let name = port["port"].as_str().ok_or_else(|| fail("流体入口缺少名称"))?;
    let cell_job = cell.job.ok_or_else(|| fail("没有化工设备的原施工记录"))?;
    let entry = record.entities.iter().find(|e| e.tile() == at && matches!(e.name.as_str(), "pipe" | "pipe-to-ground"))
        .ok_or_else(|| fail("原施工布局缺少进料管"))?;
    if record.job != Some(job) || job <= 0 || record.target != at
        || record.fluid.as_ref().is_none_or(|net| net.fluid != fluid)
    {
        return Err(fail("原供料记录不匹配"));
    }
    let surface = ctx.surface();
    let physical = ctx.bridge().call("fluid_segments", json!({"surface":surface,"positions":[tile,at]}))?;
    let Some([stub, inlet]) = physical["rows"].as_array().map(Vec::as_slice) else {
        return Err(fail("缺少实际管口读数"));
    };
    let inlet_unit = inlet["unit"].as_u64().filter(|n| *n > 0).ok_or_else(|| fail("实际供料管缺失"))?;
    let aquilo_frozen = canonical_planet(&surface) == "aquilo"
        && inlet["status"] == "unknown_segment"
        && inlet["segment"].is_null();
    let segment = inlet["segment"].as_u64().filter(|n| *n > 0);
    if !aquilo_frozen && segment.is_none() {
        return Err(fail("实际供料管不可连通"));
    }
    let built = inlet["build_job"].as_i64().filter(|id| *id > 0);
    if physical["surface"] != surface || physical["tick"].as_u64().is_none()
        || inlet["x"] != at.0 || inlet["y"] != at.1
        || (inlet["status"] != "ok" && !aquilo_frozen)
        || inlet["name"] != entry.name
        || (entry.name == "pipe-to-ground" && inlet["direction"] != entry.d)
        || (built != Some(job) && (built.is_none() || inlet["original_build_job"] != job))
        || (!aquilo_frozen && stub["segment"].as_u64() != segment)
        || (!(aquilo_frozen && inlet["connections"].as_array().is_none_or(Vec::is_empty))
            && !inlet.list_of("connections").iter().any(|e| e["unit"] == stub["unit"]))
    {
        return Err(fail("原进料管与现存化工管口不连通或归属不符"));
    }
    if !(aquilo_frozen && stub["connections"].as_array().is_none_or(Vec::is_empty)) {
        let mut local = stub.clone();
        let contacts = local["connections"].as_array_mut().ok_or_else(|| fail("缺少管口连接"))?;
        let count = contacts.len();
        contacts.retain(|e| e["unit"] != inlet_unit);
        if contacts.len() + 1 != count {
            return Err(fail("原流体入口缺少双向连接"));
        }
        super::chemical_network::confirm_port_reading(ctx, &plan.district_id, cell, cell_job, name, "in", &local)?;
    } else {
        super::chemical_network::confirm_port_reading(ctx, &plan.district_id, cell, cell_job, name, "in", stub)?;
    }
    for entities in record.entities.chunks(256) {
        let probe = ctx.bridge().call("check_placement", json!({
            "surface":surface,"mode":"instant","entities":ctx.to_specs(entities)
        }))?;
        if probe["preflight"]["exists"].as_u64() != Some(entities.len() as u64) {
            return Err(fail("实际供料布局尚未完整恢复"));
        }
    }
    Ok(())
}

pub(super) fn confirm_expired_raw_job(ctx: &LogisticsContext, plan: &Plan, step: &PlanStep, job: i64) -> Result<()> {
    let supplier = Supplier::new(ctx.clone())?;
    for cell in step.needs.iter().filter_map(|id| plan.step(id)) {
        let expected_module = format!("{}:{}", plan.id, cell.id);
        if cell.kind != "chemical_cell" || cell.status != "done" || cell.module_id.as_deref() != Some(expected_module.as_str()) {
            continue;
        }
        for port in cell.params.get("_ports").and_then(Json::as_array).into_iter().flatten() {
            if port["kind"] != "in" || port["items"][0] != step.params["fluid"] {
                continue;
            }
            let Some(name) = port["port"].as_str() else { continue };
            let id = format!("{}:{}:{name}", plan.id, cell.id);
            if let Some(record) = supplier.recs.get(&id).filter(|r| r.job == Some(job)) {
                return confirm_recorded_raw_feed(ctx, plan, cell, port, record, job);
            }
        }
    }
    Err(Error::Command(format!("外部供料任务 {job} 已过期且没有对应的物理布局记录")))
}

pub(super) fn run(
    ctx: &LogisticsContext,
    plan: &mut Plan,
    index: usize,
    mode: &str,
) -> Result<Json> {
    if plan.steps[index].params.get("aquilo_heat") == Some(&json!(true)) {
        return run_aquilo_heat(ctx, plan, index, mode);
    }
    let step = &plan.steps[index];
    let id = step
        .params
        .get("for")
        .and_then(Json::as_str)
        .ok_or_else(|| Error::Command("流体步骤缺少来源产线".into()))?;
    let external_target: Option<PlanStep> = step
        .params
        .get("_for_plan")
        .and_then(Json::as_str)
        .filter(|pid| *pid != plan.id)
        .and_then(|pid| {
            super::district::store(ctx)
                .ok()?
                .plans(Some(&ctx.surface()))
                .ok()?
                .get(pid)
                .and_then(|rec| rec.plan.step(id).cloned())
        });
    let target = match external_target.as_ref() {
        Some(t) => t,
        None => plan
            .step(id)
            .ok_or_else(|| Error::Command(format!("没有步骤 {id}")))?,
    };
    if let Some(port) = step.params.get("defense_oil") {
        let result = super::defense::connect_oil(
            ctx,
            target,
            &format!("{}:{}", plan.id, step.id),
            port,
            mode,
        )?;
        if let Some(job) = result["job"].as_i64() {
            plan.steps[index].job = Some(job);
            plan.steps[index].jobs = vec![job];
        }
        return Ok(result);
    }
    let target_params = json!(target.params);
    let selection = step
        .params
        .get("ports")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let anchors: Vec<Tile> = target
        .params
        .get("_anchors")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    let data = ctx.data();
    let standalone = super::power::is_generator_step(&target.kind)
        || matches!(target.kind.as_str(), "steam_source" | "detached_factory");
    let target_layout = standalone.then(|| placed_layout(ctx, target)).transpose()?;
    let mut extra_world = Vec::new();
    if let Some(layout) = &target_layout {
        extra_world.extend(layout.entities.iter().cloned());
    }
    let tech = ctx.tech();
    let pole = step
        .params
        .get("pole")
        .and_then(Json::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| tech.best("pole", &data, None));
    let belt = ctx
        .bus_state(None)
        .map(|b| b.belt_now())
        .unwrap_or_else(|| tech.best("belt", &data, None));
    let mut supplier = Supplier::new(ctx.clone())?;
    struct ResolvedProducer {
        id: String,
        fluid: String,
        at: Tile,
        capacity: f64,
        take: Option<f64>,
    }
    let mut resolved_producers: Vec<ResolvedProducer> = Vec::new();
    for producer in step
        .params
        .get("from")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
    {
        let id = producer["step"]
            .as_str()
            .ok_or_else(|| Error::Command("流体来源步骤缺失".into()))?;
        let name = producer["port"]
            .as_str()
            .ok_or_else(|| Error::Command("流体来源端口缺失".into()))?;
        let capacity = producer["rate"]
            .as_f64()
            .filter(|rate| *rate > 0.0)
            .ok_or_else(|| Error::Command("流体来源产率无效".into()))?;
        let take = producer.get("take").and_then(Json::as_f64).filter(|r| *r > 0.0);
        let producer_id = format!("{}:{id}:{name}", plan.id);
        let prior = plan
            .step(id)
            .filter(|s| s.status == "done")
            .ok_or_else(|| Error::Command(format!("流体来源 {id} 未完成实体施工")))?;
        let port = prior
            .params
            .get("_ports")
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
            .find(|p| p["port"] == name)
            .ok_or_else(|| Error::Command(format!("{id} 的 {name} 口尚未定位")))?;
        let at: Tile = serde_json::from_value(port["at"].clone())?;
        let fluid = port["items"][0]
            .as_str()
            .filter(|fluid| data.is_fluid(fluid))
            .ok_or_else(|| Error::Command("没有指定流体品种".into()))?;
        let already_registered = supplier.recs.contains_key(&producer_id);
        match prior.kind.as_str() {
            "chemical_cell" if !already_registered => {
                let job = prior
                    .job
                    .ok_or_else(|| Error::Command(format!("流体来源 {id} 缺少施工记录")))?;
                super::chemical_network::confirm_port(ctx, &plan.district_id, prior, job, name, "out")?;
            }
            "chemical_cell" => {}
            "steam_source" => {
                let layout = placed_layout(ctx, prior)?;
                verify_pipe(ctx, prior, &layout, name, "out", at, fluid)?;
                extra_world.extend(layout.entities);
            }
            "sa_foundry" | "sa_emp" | "sa_biochamber" | "sa_cryo" | "sa_chem_fluid" => {
                verify_placed_port(ctx, prior, port, "out")?;
            }
            _ => return Err(Error::Command(format!("{id} 不是具有独立管口的流体来源"))),
        }
        resolved_producers.push(ResolvedProducer {
            id: producer_id,
            fluid: fluid.to_string(),
            at,
            capacity,
            take,
        });
    }
    let multi_source = resolved_producers.len() > 1;
    if multi_source {
        let first = &resolved_producers[0];
        if !supplier.recs.contains_key(&first.id) {
            FluidSupplier::new(ctx.clone(), &mut supplier).register_producer(
                &first.id,
                &first.fluid,
                first.at,
                first.capacity,
            )?;
        }
    } else {
        for p in &resolved_producers {
            if !supplier.recs.contains_key(&p.id) {
                FluidSupplier::new(ctx.clone(), &mut supplier).register_producer(
                    &p.id,
                    &p.fluid,
                    p.at,
                    p.capacity,
                )?;
            }
        }
    }
    let rail = ctx.settings().rail_fallback
        && tech.researched("railway")
        && tech.researched("fluid-wagon");
    let mut supply = Vec::new();
    let mut jobs = Vec::new();
    let mut names = BTreeMap::new();
    for port in target_params
        .list_of("_ports")
        .iter()
        .filter(|port| selection.contains(&port["port"]))
    {
        let name = port["port"].as_str().unwrap();
        let n = names.entry(name).or_insert(0);
        *n += 1;
        let base = format!("{}:{id}:{name}", plan.id);
        let supplier_id = if *n == 1 { base } else { format!("{base}-{n}") };
        let fluid = port["items"][0]
            .as_str()
            .ok_or_else(|| Error::Command(format!("{name} 没有指定流体")))?;
        let at: Tile = serde_json::from_value(port["at"].clone())?;
        if mode != "ghost" {
            if let Some(layout) = &target_layout {
                verify_pipe(ctx, target, layout, name, "in", at, fluid)?;
            }
            if matches!(
                target.kind.as_str(),
                "sa_foundry" | "sa_emp" | "sa_biochamber" | "sa_cryo" | "sa_chem_fluid"
            ) {
                verify_placed_port(ctx, target, port, "in")?;
            }
            if target.kind == "chemical_cell" && !supplier.recs.contains_key(&supplier_id) {
                let job = target
                    .job
                    .ok_or_else(|| Error::Command(format!("{id} 没有化工施工记录")))?;
                super::chemical_network::confirm_port(ctx, &plan.district_id, target, job, name, "in")?;
            }
        }
        let rate = port["rate"].as_f64().unwrap_or_default();
        let primary_rate = if multi_source {
            let p0 = &resolved_producers[0];
            p0.take.unwrap_or(p0.capacity).min(rate)
        } else {
            rate
        };
        let mut output = match FluidSupplier::new(ctx.clone(), &mut supplier).supply(
            &supplier_id,
            fluid,
            at,
            primary_rate,
            &anchors,
            mode,
            &pole,
            0.0,
            3,
            &extra_world,
            true,
        ) {
            Err(error) if is_supply_err(&error) => json!({"ok":false,"reason":error.to_string()}),
            result => result?,
        };
        if output["skipped"].is_string() {
            let matching = match output["job"].as_i64() {
                Some(job) => {
                    let status = ctx.job_status(job)?;
                    if status["state"] == "gone" && mode == "instant" && step.params.get("_external_raw") == Some(&json!(true)) {
                        let record = supplier.recs.get(&supplier_id)
                            .ok_or_else(|| Error::Command("原供料施工记录已缺失".into()))?;
                        confirm_recorded_raw_feed(ctx, plan, target, port, record, job)?;
                        true
                    } else {
                        status["label"] == format!("fluid:{supplier_id}")
                        && matches!(
                            status["state"].as_str(),
                            Some("queued" | "running" | "blocked" | "done")
                        )
                    }
                }
                None => false,
            };
            if !matching {
                return Ok(json!({"ok":false,"id":supplier_id,
                    "reason":"既有流体施工尚未核实，无法重用"}));
            }
        }
        if output["ok"] != true && rail && fluid != "steam" {
            let mut r = RailSupplier::new(ctx.clone(), None)?;
            match r.supply(
                &supplier_id,
                fluid,
                at,
                port["d"].as_i64().unwrap_or(0),
                rate,
                &anchors,
                mode,
                &belt,
                &RailOpts::default(),
            ) {
                Ok(value) => output = value,
                Err(error) if !is_supply_err(&error) => return Err(error),
                Err(error) => {
                    output["reason"] = json!(format!("{}；铁路兜底：{error}", output["reason"]))
                }
            }
        }
        if output["skipped"].is_string()
            && ["job", "job_infra", "job_train"]
                .iter()
                .all(|key| output[*key].is_null())
        {
            return Ok(json!({"ok":false,"id":supplier_id,"reason":"既有铁路缺少游戏任务记录"}));
        }
        for task in [
            &output["job"],
            &output["job_infra"],
            &output["job_train"],
            &output["mine"]["job"],
        ] {
            jobs.extend(task.as_i64());
        }
        if output["ok"] != true {
            let reason = output["reason"].clone();
            supply.push(output);
            return Ok(json!({"ok":false,"supply":supply,"reason":reason}));
        }
        let actual_root = output["root"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| {
                supplier
                    .recs
                    .get(&supplier_id)
                    .and_then(|r| r.fluid.as_ref().map(|f| f.root.clone()))
            })
            .unwrap_or_else(|| {
                resolved_producers
                    .first()
                    .map(|p| p.id.clone())
                    .unwrap_or_else(|| supplier_id.clone())
            });
        supply.push(output);
        if multi_source {
            for (j, extra_p) in resolved_producers.iter().enumerate().skip(1) {
                if extra_p.fluid != fluid {
                    continue;
                }
                let ret_id = format!("{supplier_id}:ret-{j}");
                let extra_take = extra_p.take.unwrap_or(extra_p.capacity);
                let ret = match FluidSupplier::new(ctx.clone(), &mut supplier).attach_producer(
                    &ret_id,
                    &actual_root,
                    fluid,
                    extra_p.at,
                    extra_p.capacity,
                    extra_take,
                    &anchors,
                    mode,
                    &pole,
                    3,
                    &extra_world,
                ) {
                    Err(error) if is_supply_err(&error) => json!({"ok":false,"reason":error.to_string()}),
                    result => result?,
                };
                if let Some(job) = ret["job"].as_i64() {
                    jobs.push(job);
                }
                if ret["ok"] != true {
                    let reason = ret["reason"].clone();
                    supply.push(ret);
                    return Ok(json!({"ok":false,"supply":supply,"reason":reason}));
                }
                supply.push(ret);
            }
        }
    }
    if supply.is_empty() {
        return Ok(json!({"ok":false,"reason":format!("{id} 没有已定位的外部流体口")}));
    }
    jobs.sort_unstable();
    jobs.dedup();
    let step = &mut plan.steps[index];
    step.job = jobs.last().copied();
    step.jobs = jobs;
    Ok(json!({"ok":true,"supply":supply}))
}

pub(super) fn local_source(surface: &str, fluid: &str, data: &crate::rules::GameData) -> bool {
    let profile = crate::rules::surface_ctx::planet_profile(surface);
    let local_vent = match fluid {
        "crude-oil" => matches!(profile.name.as_str(), "nauvis" | "aquilo"),
        "sulfuric-acid" => profile.name == "vulcanus",
        "lithium-brine" | "fluorine" => profile.name == "aquilo",
        _ => false,
    };
    profile.offshore_fluid.as_deref() == Some(fluid)
        || (local_vent && crate::logistics::fluid::vent_resource_of(fluid)
            .is_some_and(|resource| data.resources.contains_key(resource)))
}

struct FluidOutlet {
    owner: String,
    port: String,
    rate: f64,
    remaining: f64,
    from_sa: bool,
}

fn step_ports(step: &PlanStep, data: &crate::rules::GameData) -> Result<Option<Vec<crate::geometry::templates::base::Port>>> {
    use crate::geometry::templates::base::Port;
    if step.kind == "detached_factory" {
        return match step.params.get("_relative_ports") {
            Some(raw) => Ok(Some(serde_json::from_value::<Vec<Port>>(raw.clone())?)),
            None => Ok(None),
        };
    }
    if matches!(
        step.kind.as_str(),
        "sa_foundry"
            | "sa_emp"
            | "sa_biochamber"
            | "sa_cryo"
            | "sa_chem_fluid"
            | "chemical_cell"
            | "steam_source"
            | "heating_tower_power"
    ) {
        return Ok(Some(production::layout(&step.kind, &json!(step.params), data)?.ports));
    }
    Ok(None)
}

pub(crate) fn append_surface_feeds(
    plan: &mut Plan,
    surface: &str,
    data: &crate::rules::GameData,
    use_local: bool,
) -> Result<()> {
    let mut existing_inlets: HashSet<(String, String)> = HashSet::new();
    let mut existing_manifolds: HashSet<String> = HashSet::new();
    for step in &plan.steps {
        if step.kind == "fluid" {
            if let Some(target_id) = step.params.get("for").and_then(Json::as_str) {
                for port in step
                    .params
                    .get("ports")
                    .and_then(Json::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Json::as_str)
                {
                    existing_inlets.insert((target_id.to_string(), port.to_string()));
                }
            }
        } else if matches!(step.kind.as_str(), "chemical_manifold" | "chemical_raw") {
            if let Some(fluid) = step.params.get("fluid").and_then(Json::as_str) {
                existing_manifolds.insert(fluid.to_string());
            }
        }
    }

    // Pass 1: collect all external fluid outputs across the entire plan so closed loops
    // (such as Aquilo cryogenic-science-pack recycling fluoroketone-hot back into
    // fluoroketone-cooling) and downstream producers are visible when wiring inlets.
    let mut outputs = BTreeMap::<String, Vec<FluidOutlet>>::new();
    let mut cached_ports = Vec::with_capacity(plan.steps.len());
    for target in &plan.steps {
        let ports = step_ports(target, data)?;
        let from_sa = matches!(
            target.kind.as_str(),
            "sa_foundry" | "sa_emp" | "sa_biochamber" | "sa_cryo" | "sa_chem_fluid" | "detached_factory"
        );
        if let Some(ports) = &ports {
            for port in ports.iter().filter(|p| p.kind == "out" && p.external) {
                let [fluid] = port.items.as_slice() else {
                    continue;
                };
                if data.is_fluid(fluid) && port.rate > 0.0 {
                    outputs.entry(fluid.clone()).or_default().push(FluidOutlet {
                        owner: target.id.clone(),
                        port: port.name.clone(),
                        rate: port.rate,
                        remaining: port.rate,
                        from_sa,
                    });
                }
            }
        }
        cached_ports.push(ports);
    }

    // Pass 2: wire external fluid inlets using single-producer match first, then
    // multi-producer combined supply (for recycling loops), then local natural sources.
    let mut supply = Vec::new();
    for (target, ports) in plan.steps.iter().zip(cached_ports.into_iter()) {
        let Some(ports) = ports else { continue };
        let is_power = target.kind == "heating_tower_power";
        let is_chem_cell = target.kind == "chemical_cell";
        if !matches!(
            target.kind.as_str(),
            "detached_factory"
                | "sa_foundry"
                | "sa_emp"
                | "sa_biochamber"
                | "sa_cryo"
                | "sa_chem_fluid"
                | "heating_tower_power"
                | "chemical_cell"
        ) {
            continue;
        }
        for (i, port) in ports
            .iter()
            .enumerate()
            .filter(|(_, p)| p.kind == "in" && p.external)
        {
            let [fluid] = port.items.as_slice() else {
                continue;
            };
            if !data.is_fluid(fluid) {
                continue;
            }
            if existing_inlets.contains(&(target.id.clone(), port.name.clone())) {
                continue;
            }
            if is_chem_cell && existing_manifolds.contains(fluid) {
                continue;
            }
            let allow_local = use_local && !is_power && !is_chem_cell && local_source(surface, fluid, data);
            let mut chosen: Vec<Json> = Vec::new();
            let mut needs_owners: Vec<String> = Vec::new();
            if let Some(options) = outputs.get_mut(fluid) {
                if let Some(single) = options.iter_mut().find(|source| {
                    source.owner != target.id
                        && (!is_chem_cell || source.from_sa)
                        && source.remaining + 1e-6 >= port.rate
                }) {
                    chosen.push(json!({
                        "step": single.owner,
                        "port": single.port,
                        "rate": single.rate,
                        "take": port.rate,
                    }));
                    needs_owners.push(single.owner.clone());
                    single.remaining = (single.remaining - port.rate).max(0.0);
                } else {
                    let avail: f64 = options
                        .iter()
                        .filter(|s| s.owner != target.id && (!is_chem_cell || s.from_sa) && s.remaining > 1e-6)
                        .map(|s| s.remaining)
                        .sum();
                    if avail + 1e-6 >= port.rate || (is_power && avail > 1e-6) {
                        let mut left = port.rate;
                        for source in options.iter_mut().filter(|s| {
                            s.owner != target.id && (!is_chem_cell || s.from_sa) && s.remaining > 1e-6
                        }) {
                            if left <= 1e-6 {
                                break;
                            }
                            let take = source.remaining.min(left);
                            source.remaining = (source.remaining - take).max(0.0);
                            left = (left - take).max(0.0);
                            chosen.push(json!({
                                "step": source.owner,
                                "port": source.port,
                                "rate": source.rate,
                                "take": take,
                            }));
                            needs_owners.push(source.owner.clone());
                        }
                    }
                }
            }
            if chosen.is_empty() && !allow_local {
                continue;
            }
            let mut step = PlanStep::new(
                &format!("{}-fluid-{}", target.id, i + 1),
                "fluid",
                &format!("接入 {} 的 {fluid}", target.title),
            );
            step.needs.push(target.id.clone());
            step.params.insert("for".into(), json!(target.id));
            step.params.insert("ports".into(), json!([port.name]));
            if !chosen.is_empty() {
                step.params.insert("from".into(), json!(chosen));
                for owner in needs_owners {
                    if !step.needs.contains(&owner) {
                        step.needs.push(owner);
                    }
                }
            }
            step.rate = port.rate;
            supply.push(step);
        }
    }
    plan.steps.extend(supply);

    // Pass 3: on Aquilo, append a final thermal-spine connection step once all
    // buildings, belts, power plant, and fluid lines are placed.
    if canonical_planet(surface) == "aquilo"
        && !plan
            .steps
            .iter()
            .any(|s| s.kind == "fluid" && s.params.get("aquilo_heat") == Some(&json!(true)))
        && plan.steps.iter().any(|s| {
            matches!(
                s.kind.as_str(),
                "heating_tower_power"
                    | "sa_cryo"
                    | "sa_chem_fluid"
                    | "sa_emp"
                    | "sa_foundry"
                    | "sa_biochamber"
                    | "chemical_cell"
                    | "module"
                    | "smelting"
                    | "silo"
                    | "depot"
                    | "export_depot"
                    | "robonet"
                    | "pad_unloader"
            )
        })
    {
        let prior_ids: Vec<String> = plan
            .steps
            .iter()
            .filter(|s| !matches!(s.kind.as_str(), "research" | "terrain"))
            .map(|s| s.id.clone())
            .collect();
        if !prior_ids.is_empty() {
            let mut heat = PlanStep::new(
                &format!("s{}-aquilo-heat", plan.steps.len() + 1),
                "fluid",
                "连通 Aquilo 全区供热热管网",
            );
            heat.needs = prior_ids;
            heat.params.insert("aquilo_heat".into(), json!(true));
            plan.steps.push(heat);
        }
    }
    Ok(())
}

/// Pure-geometry Aquilo thermal network planner:
/// 1. Greedily covers every unheated freezing entity (`heating_radius = 1`, 3×3 halo).
/// 2. Bridges every heat-pipe component back to `heat_sources` (`heating-tower`) using
///    multi-source Dijkstra (preferring dry/meltable tiles over ammoniacal ocean).
#[cfg(test)]
pub(crate) fn plan_aquilo_heat_pipes(
    heat_sources: &HashSet<Tile>,
    existing_heat: &HashSet<Tile>,
    freezing: &[Vec<Tile>],
    occupied: &HashSet<Tile>,
    grid: &Grid,
    blocked_extra: &HashSet<Tile>,
    allow_ocean: bool,
) -> (Vec<Tile>, usize, usize) {
    plan_aquilo_heat_pipes_with_bus(
        heat_sources,
        existing_heat,
        freezing,
        occupied,
        grid,
        blocked_extra,
        allow_ocean,
        None,
        &HashSet::new(),
        true,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_aquilo_heat_pipes_with_bus(
    heat_sources: &HashSet<Tile>,
    existing_heat: &HashSet<Tile>,
    freezing: &[Vec<Tile>],
    occupied: &HashSet<Tile>,
    grid: &Grid,
    blocked_extra: &HashSet<Tile>,
    allow_ocean: bool,
    bus_lane_origin: Option<(i64, i64)>,
    penalized_tiles: &HashSet<Tile>,
    unify_islands: bool,
) -> (Vec<Tile>, usize, usize) {
    if heat_sources.is_empty() {
        return (vec![], freezing.len(), 0);
    }
    // On Aquilo (`aquilo_heat`), bus lanes occupy only rows `y = b - 1 - 6*g` (`g >= 0`),
    // leaving 5 inter-lane rows permanently free. Penalizing future bus-lane rows (and
    // unoccupied cargo-landing-pad unloader aprons) keeps transit heat-pipes off those tiles.
    let on_bus_lane = |t: Tile| -> bool {
        bus_lane_origin.is_some_and(|(bx0, bb)| {
            t.0 >= bx0 && t.1 < bb && (bb - 1 - t.1).rem_euclid(GROUP_PITCH) == 0
        })
    };
    let tile_cost = |t: Tile, placed: &HashSet<Tile>| -> Option<i64> {
        if occupied.contains(&t) || blocked_extra.contains(&t) || placed.contains(&t) {
            return None;
        }
        let base = match grid.at(t) {
            b'.' | b'R' | b'T' | b'M' => 1,
            b'I' if allow_ocean => 2,
            _ => return None,
        };
        let pen = if penalized_tiles.contains(&t) {
            50
        } else if on_bus_lane(t) {
            10
        } else {
            0
        };
        Some(base + pen)
    };
    let halo = |foot: &[Tile]| -> HashSet<Tile> {
        foot.iter()
            .flat_map(|&(tx, ty)| {
                (-1..=1).flat_map(move |dx| (-1..=1).map(move |dy| (tx + dx, ty + dy)))
            })
            .collect()
    };
    let mut placed: HashSet<Tile> = existing_heat.clone();
    placed.extend(heat_sources.iter().copied());
    let mut new_pipes: BTreeSet<Tile> = BTreeSet::new();

    // Compute the exact set of tiles reachable from `heat_sources` (through either existing
    // heat-pipes or valid open ground tiles). Restricting Phase 1 candidates to `reachable`
    // guarantees we never "cover" an entity from an unreachable dead-end pocket (e.g. a tile
    // walled off by power-plant heat keepout or belts) when a reachable halo tile exists.
    let mut reachable: HashSet<Tile> = HashSet::new();
    {
        let mut rq = VecDeque::new();
        for &s in heat_sources {
            if reachable.insert(s) {
                rq.push_back(s);
            }
        }
        while let Some(cur) = rq.pop_front() {
            for d in [N, E, S, W] {
                let nb = add(cur, d, 1);
                if reachable.contains(&nb) {
                    continue;
                }
                if placed.contains(&nb) || tile_cost(nb, &placed).is_some() {
                    reachable.insert(nb);
                    rq.push_back(nb);
                }
            }
        }
    }

    // Phase 1: cover every freezing entity whose 3×3 halo doesn't yet touch reachable heat.
    let mut uncovered: Vec<HashSet<Tile>> = Vec::new();
    for foot in freezing {
        let h = halo(foot);
        if h.iter().all(|t| !(placed.contains(t) && reachable.contains(t))) {
            uncovered.push(h);
        }
    }
    while !uncovered.is_empty() {
        let mut cov: HashMap<Tile, i64> = HashMap::new();
        for adj in &uncovered {
            for &t in adj {
                if reachable.contains(&t) && tile_cost(t, &placed).is_some() {
                    *cov.entry(t).or_insert(0) += 1;
                }
            }
        }
        let Some((&best, _)) = cov.iter().max_by_key(|(&t, &cnt)| {
            let off_pen = i64::from(!on_bus_lane(t) && !penalized_tiles.contains(&t));
            let dry = i64::from(grid.at(t) != b'I');
            let adj_heat = i64::from([N, E, S, W].iter().any(|&d| placed.contains(&add(t, d, 1))));
            (off_pen, cnt, adj_heat, dry, -t.1, -t.0)
        }) else {
            break;
        };
        placed.insert(best);
        new_pipes.insert(best);
        uncovered.retain(|adj| !adj.contains(&best));
    }

    // Phase 2a: connect every placed heat-pipe component back to heat_sources using
    // hop-penalized Dijkstra so distant clusters attach to short-hop spines instead of
    // chaining onto long 100+ tile dangling tails.
    let heat_hop_distances = |tiles: &HashSet<Tile>, sources: &HashSet<Tile>| -> HashMap<Tile, i64> {
        let mut hops: HashMap<Tile, i64> = HashMap::new();
        let mut q = VecDeque::new();
        for &s in sources {
            if tiles.contains(&s) && hops.insert(s, 0).is_none() {
                q.push_back(s);
            }
        }
        while let Some(cur) = q.pop_front() {
            let d0 = hops[&cur];
            for d in [N, E, S, W] {
                let nb = add(cur, d, 1);
                if tiles.contains(&nb) && !hops.contains_key(&nb) {
                    hops.insert(nb, d0 + 1);
                    q.push_back(nb);
                }
            }
        }
        hops
    };
    let mut main_comp: HashSet<Tile> = HashSet::new();
    let flood_main = |placed: &HashSet<Tile>, seeds: &[Tile], main: &mut HashSet<Tile>| {
        let mut q = VecDeque::new();
        for &s in seeds {
            if placed.contains(&s) && main.insert(s) {
                q.push_back(s);
            }
        }
        while let Some(cur) = q.pop_front() {
            for d in [N, E, S, W] {
                let nb = add(cur, d, 1);
                if placed.contains(&nb) && main.insert(nb) {
                    q.push_back(nb);
                }
            }
        }
    };
    let source_seeds: Vec<Tile> = heat_sources.iter().copied().collect();
    flood_main(&placed, &source_seeds, &mut main_comp);

    loop {
        if placed.iter().all(|t| main_comp.contains(t)) {
            break;
        }
        let main_hops = heat_hop_distances(&main_comp, heat_sources);
        let mut dist: HashMap<Tile, i64> = HashMap::new();
        let mut prev: HashMap<Tile, Tile> = HashMap::new();
        let mut heap: BinaryHeap<(Reverse<i64>, Tile)> = BinaryHeap::new();
        let mut seeds: Vec<Tile> = main_comp.iter().copied().collect();
        seeds.sort_unstable();
        for s in seeds {
            let h = main_hops.get(&s).copied().unwrap_or(0);
            dist.insert(s, h);
            heap.push((Reverse(h), s));
        }
        let mut hit: Option<Tile> = None;
        let mut expanded = 0usize;
        const MAX_EXPAND: usize = 500_000;
        while let Some((Reverse(cd), cur)) = heap.pop() {
            if cd > *dist.get(&cur).unwrap_or(&i64::MAX) {
                continue;
            }
            if placed.contains(&cur) && !main_comp.contains(&cur) {
                hit = Some(cur);
                break;
            }
            expanded += 1;
            if expanded > MAX_EXPAND {
                break;
            }
            for d in [N, E, S, W] {
                let nb = add(cur, d, 1);
                let step_cost = if placed.contains(&nb) && !main_comp.contains(&nb) {
                    Some(1)
                } else {
                    tile_cost(nb, &placed)
                };
                let Some(w) = step_cost else { continue };
                let nd = cd + w;
                if nd < *dist.get(&nb).unwrap_or(&i64::MAX) {
                    dist.insert(nb, nd);
                    prev.insert(nb, cur);
                    heap.push((Reverse(nd), nb));
                }
            }
        }
        let Some(target_tile) = hit else {
            break;
        };
        let mut cur = target_tile;
        let mut added_bridge = Vec::new();
        while !main_comp.contains(&cur) {
            if !placed.contains(&cur) {
                placed.insert(cur);
                new_pipes.insert(cur);
            }
            added_bridge.push(cur);
            let Some(&p) = prev.get(&cur) else { break };
            cur = p;
        }
        flood_main(&placed, &added_bridge, &mut main_comp);
    }

    // Phase 2a-unify: merge all separate heating-tower islands into ONE connected bus
    // thermal network so surplus heat from lighter boosters (e.g. 180°C south/outpost
    // towers) flows freely into heavier module/bus zones instead of stranding hot islands.
    // Skipped on late expansions: each tower/root keeps its local island so unlit/remote
    // bridge pipes do not dilute the gate average and are not dragged down by one tower.
    if unify_islands {
    loop {
        let mut comp_of: HashMap<Tile, usize> = HashMap::new();
        let mut comps: Vec<Vec<Tile>> = Vec::new();
        let mut all_placed: Vec<Tile> = main_comp.iter().copied().collect();
        all_placed.sort_unstable();
        for start in all_placed {
            if comp_of.contains_key(&start) {
                continue;
            }
            let cid = comps.len();
            let mut q = VecDeque::new();
            let mut members = Vec::new();
            comp_of.insert(start, cid);
            q.push_back(start);
            while let Some(cur) = q.pop_front() {
                members.push(cur);
                for d in [N, E, S, W] {
                    let nb = add(cur, d, 1);
                    if main_comp.contains(&nb) && !comp_of.contains_key(&nb) {
                        comp_of.insert(nb, cid);
                        q.push_back(nb);
                    }
                }
            }
            comps.push(members);
        }
        if comps.len() <= 1 {
            break;
        }
        // Pick the smallest component and bridge it via shortest Dijkstra path to any
        // other component so small isolated booster islands merge into the main spine.
        let (small_cid, _) = comps
            .iter()
            .enumerate()
            .min_by_key(|(_, m)| m.len())
            .unwrap();
        let mut dist: HashMap<Tile, i64> = HashMap::new();
        let mut prev: HashMap<Tile, Tile> = HashMap::new();
        let mut heap: BinaryHeap<(Reverse<i64>, Tile)> = BinaryHeap::new();
        for &s in &comps[small_cid] {
            dist.insert(s, 0);
            heap.push((Reverse(0), s));
        }
        let mut hit: Option<Tile> = None;
        let mut expanded = 0usize;
        const UNIFY_EXPAND: usize = 300_000;
        while let Some((Reverse(cd), cur)) = heap.pop() {
            if cd > *dist.get(&cur).unwrap_or(&i64::MAX) {
                continue;
            }
            if comp_of.get(&cur).is_some_and(|&c| c != small_cid) {
                hit = Some(cur);
                break;
            }
            expanded += 1;
            if expanded > UNIFY_EXPAND {
                break;
            }
            for d in [N, E, S, W] {
                let nb = add(cur, d, 1);
                let step_cost = if comp_of.get(&nb).is_some_and(|&c| c != small_cid) {
                    Some(1)
                } else {
                    tile_cost(nb, &placed)
                };
                let Some(w) = step_cost else { continue };
                let nd = cd + w;
                if nd < *dist.get(&nb).unwrap_or(&i64::MAX) {
                    dist.insert(nb, nd);
                    prev.insert(nb, cur);
                    heap.push((Reverse(nd), nb));
                }
            }
        }
        let Some(target) = hit else {
            break;
        };
        let mut cur = target;
        while let Some(&p) = prev.get(&cur) {
            if !placed.contains(&cur) {
                placed.insert(cur);
                main_comp.insert(cur);
                new_pipes.insert(cur);
            }
            cur = p;
        }
    }

    }
    // Phase 2b: entity-level hop-budget shortcut pass (single-entity Dijkstra).
    // Because Factorio 2.0 heat-pipes enforce a mandatory 1°C/tile `min_temperature_gradient`,
    // any freezing entity whose closest heat-pipe sits >26 hops from all heating-towers can stay
    // frozen even when a hot tower sits just a few tiles away on the opposite side of a pipe wall
    // (e.g. a pipe heated by a 49-hop tile on its west side while its east halo tile is 4 tiles
    // from a 3-hop tower). Seed Dijkstra from ALL valid halo tiles of the worst freezing entity
    // (both already-placed and open empty halo tiles) using real tile hop counts so Phase 2b can
    // bridge straight from the open side to the nearby hot spine.
    const MAX_TARGET_HOPS: i64 = 26;
    const MAX_SHORTCUTS: usize = 256;
    const MAX_ATTEMPTS: usize = 800;
    const MAX_BRIDGE_STEPS: i64 = 28;
    const MAX_COLD_WALK: i64 = 14;
    let freezing_halos: Vec<Vec<Tile>> = freezing
        .iter()
        .map(|foot| {
            let mut v: Vec<Tile> = halo(foot).into_iter().collect();
            v.sort_unstable();
            v
        })
        .collect();
    let mut hop_dist = heat_hop_distances(&main_comp, heat_sources);
    let mut tried_entities: HashSet<usize> = HashSet::new();
    let mut shortcuts = 0usize;
    for _ in 0..MAX_ATTEMPTS {
        if shortcuts >= MAX_SHORTCUTS {
            break;
        }
        let Some((worst_d, worst_idx)) = freezing_halos
            .iter()
            .enumerate()
            .filter(|(idx, _)| !tried_entities.contains(idx))
            .filter_map(|(idx, h)| {
                h.iter()
                    .filter_map(|t| hop_dist.get(t).copied())
                    .min()
                    .map(|d| (d, idx))
            })
            .max()
        else {
            break;
        };
        if worst_d <= MAX_TARGET_HOPS {
            break;
        }
        let mut dist: HashMap<Tile, (i64, i64)> = HashMap::new();
        let mut prev: HashMap<Tile, Tile> = HashMap::new();
        let mut heap: BinaryHeap<(Reverse<(i64, i64)>, Tile)> = BinaryHeap::new();
        let mut seed_set: HashSet<Tile> = HashSet::new();
        for &s in &freezing_halos[worst_idx] {
            if main_comp.contains(&s) {
                dist.insert(s, (0, 0));
                heap.push((Reverse((0, 0)), s));
                seed_set.insert(s);
            } else if let Some(c) = tile_cost(s, &placed) {
                let init_w = if c > 1 { 5 } else { 4 };
                dist.insert(s, (init_w, 0));
                heap.push((Reverse((init_w, 0)), s));
                seed_set.insert(s);
            }
        }
        // Best candidate: (new_hops, weighted_cost, anchor_tile)
        let mut best_target: Option<(i64, i64, Tile)> = None;
        let max_steps = (worst_d - 4).min(MAX_BRIDGE_STEPS);
        let mut expanded = 0usize;
        const SHORTCUT_EXPAND: usize = 30_000;
        while let Some((Reverse((cw, csteps)), cur)) = heap.pop() {
            if csteps >= max_steps {
                continue;
            }
            if best_target.is_some_and(|(bh, _, _)| csteps >= bh) {
                continue;
            }
            if (cw, csteps) > *dist.get(&cur).unwrap_or(&(i64::MAX, i64::MAX)) {
                continue;
            }
            if !seed_set.contains(&cur) {
                if let Some(&hd) = hop_dist.get(&cur) {
                    let new_hops = hd + csteps;
                    if new_hops < worst_d - 4 {
                        if best_target.is_none_or(|(bh, bw, _)| (new_hops, cw) < (bh, bw)) {
                            best_target = Some((new_hops, cw, cur));
                        }
                        continue;
                    }
                    if csteps >= MAX_COLD_WALK {
                        continue;
                    }
                }
            }
            expanded += 1;
            if expanded > SHORTCUT_EXPAND {
                break;
            }
            for d in [N, E, S, W] {
                let nb = add(cur, d, 1);
                let step = if placed.contains(&nb) {
                    if seed_set.contains(&nb) {
                        None
                    } else {
                        Some((2, 1))
                    }
                } else {
                    tile_cost(nb, &placed).map(|c| (if c > 1 { 5 } else { 4 }, 1))
                };
                let Some((dw, ds)) = step else { continue };
                let nw = cw + dw;
                let ns = csteps + ds;
                if ns <= max_steps
                    && best_target.is_none_or(|(bh, _, _)| ns < bh)
                    && (nw, ns) < *dist.get(&nb).unwrap_or(&(i64::MAX, i64::MAX))
                {
                    dist.insert(nb, (nw, ns));
                    prev.insert(nb, cur);
                    heap.push((Reverse((nw, ns)), nb));
                }
            }
        }
        if let Some((_, _, anchor)) = best_target {
            let mut cur = anchor;
            let mut added = false;
            loop {
                if !placed.contains(&cur) {
                    placed.insert(cur);
                    main_comp.insert(cur);
                    new_pipes.insert(cur);
                    added = true;
                }
                let Some(&p) = prev.get(&cur) else { break };
                cur = p;
            }
            if added {
                shortcuts += 1;
                hop_dist = heat_hop_distances(&main_comp, heat_sources);
            } else {
                tried_entities.insert(worst_idx);
            }
        } else {
            tried_entities.insert(worst_idx);
        }
    }
    let disconnected = placed.iter().filter(|t| !main_comp.contains(t)).count();
    (new_pipes.into_iter().collect(), uncovered.len(), disconnected)
}

/// Factorio 2.0/2.1 `heating-tower` (3x3) only exposes heat-pipe connection ports on the
/// center tile of each of its 4 edges (`(cx, cy±1)`, `(cx±1, cy)`), NOT on its 4 corners.
/// Using this 5-tile `+` cross for thermal conduction guarantees heat-pipes only attach to
/// real heat ports.
pub(crate) fn heating_tower_conduction_tiles(t0x: i64, t0y: i64) -> [Tile; 5] {
    let (cx, cy) = (t0x + 1, t0y + 1);
    [(cx, cy), (cx, cy - 1), (cx + 1, cy), (cx, cy + 1), (cx - 1, cy)]
}

/// Thermostat limits for Aquilo non-power thawing towers (`signal-T < limit`).
/// Starter-chest inserters (`aquilo-booster-buf`) burn rocket-fuel up to 250°C/160°C/120°C to
/// drive rapid cold-start heat diffusion across 20-hop ammonia & oil manifolds, while continuous
/// `solid-fuel` belt inserters (`aquilo-booster-fuel`, capped at `stack_size = 1`) hold steady-state
/// temperatures at 155°C/130°C/115°C so 45-hop north-bus drops stay >70°C above freeze while
/// upstream towers cap draw at 0.6 items/s and never starve the western ammonia core (`x < 50`).
const AQUILO_BUS_THERMOSTAT_C: i64 = 250;
const AQUILO_OUTPOST_THERMOSTAT_C: i64 = 160;
const AQUILO_TOP_LANE_THERMOSTAT_C: i64 = 120;
const AQUILO_BUS_BELT_THERMOSTAT_C: i64 = 100;
const AQUILO_LATE_BELT_THERMOSTAT_C: i64 = 160;
const AQUILO_LATE_EAST_BELT_THERMOSTAT_C: i64 = 160;
const AQUILO_LATE_OUTPOST_BELT_THERMOSTAT_C: i64 = 145;
const AQUILO_OUTPOST_BELT_THERMOSTAT_C: i64 = 90;
const AQUILO_TOP_LANE_BELT_THERMOSTAT_C: i64 = 105;
/// Minimum adjacent heat-pipe temperature (°C) at which Aquilo belts/inserters are
/// treated as thawed (live measurements: unfrozen at 34-35 °C, frozen at <=28 °C).
const AQUILO_THAW_C: i64 = 32;
const AQUILO_TOWER_SOURCE_C: i64 = 160; // live burning tower tmax 160.1 C (bw gate log)
/// Live heat pipes lose ~2 °C per hop under load (handoff §3/§5).
const AQUILO_LIVE_HOP_DECAY_C: i64 = 2;
/// Tuning clearance (tiles east of the local solid-fuel belt end) for the currently
/// disabled local solid-fuel spur-branch mode.
const AQUILO_LOCAL_SF_TOWER_CLEARANCE: i64 = 25;

/// Pure-geometry Aquilo bus booster heating-tower planner:
/// Places up to `target_xs.len()` compact thermostat-gated (`signal-T < 220`) `heating-tower`s
/// right beside the `solid-fuel` belt using self-powered `burner-inserter`s (immune to black-start
/// low power) plus a corner-mounted starter `wooden-chest` fuel buffer that leaves all 3 non-belt
/// edge-center heat-pipe ports completely unobstructed.
#[cfg(test)]
pub(crate) fn plan_aquilo_bus_boosters(
    data: &crate::rules::GameData,
    fuel_belts: &[Tile],
    target_xs: &[i64],
    existing_poles: &[(Tile, f64, f64)],
    pole_name: &str,
    occupied: &HashSet<Tile>,
    blocked_extra: &HashSet<Tile>,
    power_tiles: &HashSet<Tile>,
    grid: &Grid,
    allow_ocean: bool,
) -> Result<(Vec<Entity>, HashSet<Tile>)> {
    plan_aquilo_bus_boosters_with_existing(
        data,
        fuel_belts,
        target_xs,
        existing_poles,
        pole_name,
        occupied,
        blocked_extra,
        power_tiles,
        grid,
        allow_ocean,
        &[],
        AQUILO_BUS_BELT_THERMOSTAT_C,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_aquilo_bus_boosters_with_existing(
    data: &crate::rules::GameData,
    fuel_belts: &[Tile],
    target_xs: &[i64],
    _existing_poles: &[(Tile, f64, f64)],
    _pole_name: &str,
    occupied: &HashSet<Tile>,
    blocked_extra: &HashSet<Tile>,
    power_tiles: &HashSet<Tile>,
    grid: &Grid,
    allow_ocean: bool,
    existing_towers: &[Tile],
    belt_temp_limit: i64,
) -> Result<(Vec<Entity>, HashSet<Tile>)> {
    let mut out_entities: Vec<Entity> = Vec::new();
    let mut tower_tiles: HashSet<Tile> = HashSet::new();
    let mut used: HashSet<Tile> = occupied.clone();
    let mut placed_centers: Vec<Tile> = existing_towers.to_vec();
    let tile_ok = |t: Tile, used: &HashSet<Tile>| -> bool {
        if used.contains(&t) || blocked_extra.contains(&t) {
            return false;
        }
        match grid.at(t) {
            b'.' | b'R' | b'T' | b'M' => true,
            b'I' => allow_ocean,
            _ => false,
        }
    };
    for &tx in target_xs {
        if placed_centers.iter().any(|&(cx, cy)| {
            (cx - tx).abs() < 18
                && fuel_belts
                    .iter()
                    .any(|&(bx, by)| (bx - cx).abs() + (by - cy).abs() <= 8)
        }) {
            continue;
        }
        let mut cands: Vec<Tile> = fuel_belts
            .iter()
            .copied()
            .filter(|&(bx, by)| {
                !power_tiles
                    .iter()
                    .any(|&(px, py)| (bx - px).abs() + (by - py).abs() < 8)
                    && !placed_centers
                        .iter()
                        .any(|&(cx, cy)| (bx - cx).abs() + (by - cy).abs() < 18)
            })
            .collect();
        cands.sort_by_key(|&(bx, by)| ((bx - tx).abs(), by));
        // (score, tower_top_left, belt_inserter, belt_inserter_dir, optional (buf_ins, buf_dir, buf_chest))
        let mut best: Option<(i64, Tile, Tile, i64, Option<(Tile, i64, Tile)>)> = None;
        for belt in cands.into_iter().take(48) {
            for side in [S, N, E, W] {
                let ins = add(belt, side, 1);
                if !tile_ok(ins, &used) {
                    continue;
                }
                let (t0x, t0y) = match side {
                    S => (belt.0 - 1, belt.1 + 2),
                    N => (belt.0 - 1, belt.1 - 4),
                    E => (belt.0 + 2, belt.1 - 1),
                    W => (belt.0 - 4, belt.1 - 1),
                    _ => continue,
                };
                let tfoot: Vec<Tile> = (0..3)
                    .flat_map(|dx| (0..3).map(move |dy| (t0x + dx, t0y + dy)))
                    .collect();
                if !tfoot.iter().all(|&t| tile_ok(t, &used)) {
                    continue;
                }
                // Ensure at least one real edge-center heat-pipe port around the 3x3 tower
                // (not blocked by the inserter) is open so bus heat-pipes can actually conduct.
                let (cx, cy) = (t0x + 1, t0y + 1);
                let heat_ports = [(cx, cy - 2), (cx + 2, cy), (cx, cy + 2), (cx - 2, cy)];
                let open_ports = heat_ports
                    .into_iter()
                    .filter(|&p| p != ins && tile_ok(p, &used))
                    .count();
                if open_ports == 0 {
                    continue;
                }
                // Try placing a corner-adjacent starter fuel buffer (wooden-chest + burner-inserter)
                // that drops into a corner tile of the 3x3 tower (never blocking any heat-pipe port).
                let corner_bufs = [
                    ((t0x - 1, t0y + 2), W, (t0x - 2, t0y + 2)),
                    ((t0x + 3, t0y + 2), E, (t0x + 4, t0y + 2)),
                    ((t0x - 1, t0y), W, (t0x - 2, t0y)),
                    ((t0x + 3, t0y), E, (t0x + 4, t0y)),
                    ((t0x, t0y + 3), S, (t0x, t0y + 4)),
                    ((t0x + 2, t0y + 3), S, (t0x + 2, t0y + 4)),
                    ((t0x, t0y - 1), N, (t0x, t0y - 2)),
                    ((t0x + 2, t0y - 1), N, (t0x + 2, t0y - 2)),
                ];
                let adj_occ = |t: Tile| -> i64 {
                    [N, E, S, W]
                        .into_iter()
                        .filter(|&d| occupied.contains(&add(t, d, 1)))
                        .count() as i64
                };
                let buf = corner_bufs
                    .into_iter()
                    .filter(|&(bi, _, bc)| {
                        bi != ins
                            && bc != ins
                            && !tfoot.contains(&bi)
                            && !tfoot.contains(&bc)
                            && !heat_ports.contains(&bi)
                            && !heat_ports.contains(&bc)
                            && tile_ok(bi, &used)
                            && tile_ok(bc, &used)
                    })
                    .min_by_key(|&(bi, _, bc)| {
                        (
                            adj_occ(bi) + adj_occ(bc),
                            i64::from(grid.at(bi) == b'I') + i64::from(grid.at(bc) == b'I'),
                        )
                    });
                let ocean_tiles = tfoot
                    .iter()
                    .chain(std::iter::once(&ins))
                    .chain(buf.iter().flat_map(|(bi, _, bc)| [bi, bc]))
                    .filter(|&&t| grid.at(t) == b'I')
                    .count() as i64;
                let buf_pinch = buf.map(|(bi, _, bc)| (adj_occ(bi) + adj_occ(bc)) * 8).unwrap_or(0);
                let score = (belt.0 - tx).abs() * 2
                    + ocean_tiles * 6
                    + buf_pinch
                    + if buf.is_none() { 40 } else { 0 }
                    - (open_ports as i64) * 3;
                if best.is_none_or(|(bs, ..)| score < bs) {
                    best = Some((score, (t0x, t0y), ins, opposite(side), buf));
                }
            }
            if best.is_some_and(|(s, ..)| s <= 4) {
                break;
            }
        }
        let Some((_, (t0x, t0y), ins, ins_dir, buf)) = best else {
            continue;
        };
        let tower = make(data, HEATING_TOWER, t0x, t0y, N)?.role("aquilo-booster");
        let mut arm = make(data, "burner-inserter", ins.0, ins.1, ins_dir)?.role("aquilo-booster-fuel");
        // Continuous solid-fuel belt feed: hold steady-state temperature at
        // `AQUILO_BUS_BELT_THERMOSTAT_C` with `stack_size = 1` (0.6 items/s max) so upstream
        // towers never starve downstream ammonia-core towers on a 4.0 items/s solid-fuel belt.
        arm.gate = Some((t0x + 1, t0y + 1, "signal-T".into(), belt_temp_limit));
        arm.circuit = Some(crate::world::store::map_from(json!({"stack_size": 1})));
        for t in tower.tiles() {
            used.insert(t);
        }
        tower_tiles.extend(heating_tower_conduction_tiles(t0x, t0y));
        used.insert(ins);
        placed_centers.push((t0x + 1, t0y + 1));
        out_entities.push(tower);
        out_entities.push(arm);
        if let Some((bi, bdir, bc)) = buf {
            let mut barm = make(data, "burner-inserter", bi.0, bi.1, bdir)?.role("aquilo-booster-buf");
            barm.gate = Some((t0x + 1, t0y + 1, "signal-T".into(), AQUILO_BUS_THERMOSTAT_C));
            let chest = make(data, "wooden-chest", bc.0, bc.1, N)?.role("aquilo-booster-buf");
            used.insert(bi);
            used.insert(bc);
            out_entities.push(barm);
            out_entities.push(chest);
        }
    }
    Ok((out_entities, tower_tiles))
}

/// Pure-geometry Aquilo remote fluid-source outpost booster planner:
/// Any remote `pumpjack` or `offshore-pump` located more than `OUTPOST_DIST_THRESHOLD`
/// Manhattan tiles from existing bus heating-towers receives a compact thermostat-gated
/// (`signal-T < 260`) local `heating-tower` + `burner-inserter` + `wooden-chest` right
/// beside the outpost so the pumpjack and its pipeline heat from both ends immediately.
pub(crate) fn plan_aquilo_outpost_boosters(
    data: &crate::rules::GameData,
    fluid_sources: &[Tile],
    existing_towers: &[Tile],
    occupied: &HashSet<Tile>,
    blocked_extra: &HashSet<Tile>,
    grid: &Grid,
    allow_ocean: bool,
) -> Result<(Vec<Entity>, HashSet<Tile>)> {
    plan_aquilo_local_boosters(
        data,
        fluid_sources,
        existing_towers,
        occupied,
        blocked_extra,
        grid,
        allow_ocean,
        40,
        10,
        "aquilo-outpost",
        AQUILO_OUTPOST_THERMOSTAT_C,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_aquilo_local_boosters(
    data: &crate::rules::GameData,
    targets: &[Tile],
    existing_towers: &[Tile],
    occupied: &HashSet<Tile>,
    blocked_extra: &HashSet<Tile>,
    grid: &Grid,
    allow_ocean: bool,
    dist_threshold: i64,
    search_radius: i64,
    role_prefix: &str,
    temp_limit: i64,
) -> Result<(Vec<Entity>, HashSet<Tile>)> {
    let mut sources: Vec<Tile> = targets.to_vec();
    sources.sort_unstable();
    sources.dedup();
    let mut towers: Vec<Tile> = existing_towers.to_vec();
    let mut used: HashSet<Tile> = occupied.clone();
    let mut out_entities: Vec<Entity> = Vec::new();
    let mut tower_tiles: HashSet<Tile> = HashSet::new();
    let tile_ok = |t: Tile, used: &HashSet<Tile>| -> bool {
        if used.contains(&t) || blocked_extra.contains(&t) {
            return false;
        }
        match grid.at(t) {
            b'.' | b'R' | b'T' | b'M' => true,
            b'I' => allow_ocean,
            _ => false,
        }
    };
    let tower_role = format!("{role_prefix}-booster");
    let buf_role = format!("{role_prefix}-buf");
    for src in sources {
        if towers
            .iter()
            .any(|&(tx, ty)| (src.0 - tx).abs() + (src.1 - ty).abs() <= dist_threshold)
        {
            continue;
        }
        let mut best: Option<(i64, Tile, (Tile, i64, Tile))> = None;
        for dy in -search_radius..=search_radius {
            for dx in -search_radius..=search_radius {
                let (t0x, t0y) = (src.0 + dx - 1, src.1 + dy - 1);
                let tfoot: Vec<Tile> = (0..3)
                    .flat_map(|ix| (0..3).map(move |iy| (t0x + ix, t0y + iy)))
                    .collect();
                if !tfoot.iter().all(|&t| tile_ok(t, &used)) {
                    continue;
                }
                let (cx, cy) = (t0x + 1, t0y + 1);
                let heat_ports = [(cx, cy - 2), (cx + 2, cy), (cx, cy + 2), (cx - 2, cy)];
                let open_ports = heat_ports
                    .into_iter()
                    .filter(|&p| tile_ok(p, &used))
                    .count();
                if open_ports == 0 {
                    continue;
                }
                let corner_bufs = [
                    ((t0x - 1, t0y + 2), W, (t0x - 2, t0y + 2)),
                    ((t0x + 3, t0y + 2), E, (t0x + 4, t0y + 2)),
                    ((t0x - 1, t0y), W, (t0x - 2, t0y)),
                    ((t0x + 3, t0y), E, (t0x + 4, t0y)),
                    ((t0x, t0y + 3), S, (t0x, t0y + 4)),
                    ((t0x + 2, t0y + 3), S, (t0x + 2, t0y + 4)),
                    ((t0x, t0y - 1), N, (t0x, t0y - 2)),
                    ((t0x + 2, t0y - 1), N, (t0x + 2, t0y - 2)),
                ];
                let adj_occ = |t: Tile| -> i64 {
                    [N, E, S, W]
                        .into_iter()
                        .filter(|&d| occupied.contains(&add(t, d, 1)))
                        .count() as i64
                };
                let Some(buf) = corner_bufs
                    .into_iter()
                    .filter(|&(bi, _, bc)| {
                        !tfoot.contains(&bi)
                            && !tfoot.contains(&bc)
                            && !heat_ports.contains(&bi)
                            && !heat_ports.contains(&bc)
                            && tile_ok(bi, &used)
                            && tile_ok(bc, &used)
                    })
                    .min_by_key(|&(bi, _, bc)| {
                        (
                            adj_occ(bi) + adj_occ(bc),
                            i64::from(grid.at(bi) == b'I') + i64::from(grid.at(bc) == b'I'),
                        )
                    })
                else {
                    continue;
                };
                let (bi, _, bc) = buf;
                let ocean_tiles = tfoot
                    .iter()
                    .chain([&bi, &bc])
                    .filter(|&&t| grid.at(t) == b'I')
                    .count() as i64;
                let dist = (cx - src.0).abs() + (cy - src.1).abs();
                let score = dist * 2 + ocean_tiles * 8 - (open_ports as i64) * 3;
                if best.is_none_or(|(bs, ..)| score < bs) {
                    best = Some((score, (t0x, t0y), buf));
                }
            }
        }
        let Some((_, (t0x, t0y), (bi, bdir, bc))) = best else {
            continue;
        };
        let tower = make(data, HEATING_TOWER, t0x, t0y, N)?.role(&tower_role);
        let mut barm = make(data, "burner-inserter", bi.0, bi.1, bdir)?.role(&buf_role);
        barm.gate = Some((t0x + 1, t0y + 1, "signal-T".into(), temp_limit));
        let chest = make(data, "wooden-chest", bc.0, bc.1, N)?.role(&buf_role);
        for t in tower.tiles() {
            used.insert(t);
        }
        used.insert(bi);
        used.insert(bc);
        tower_tiles.extend(heating_tower_conduction_tiles(t0x, t0y));
        towers.push((t0x + 1, t0y + 1));
        out_entities.push(tower);
        out_entities.push(barm);
        out_entities.push(chest);
    }
    Ok((out_entities, tower_tiles))
}

/// Pure-geometry Aquilo solid-fuel spur router for north-bus spine heating-towers:
/// Side-taps an existing `solid-fuel` belt (preferring yellow `transport-belt` so zero-power
/// `burner-inserter`s reliably grab moving fuel) and routes a yellow `transport-belt` spur to a
/// thermostat-gated `burner-inserter` (`signal-T < AQUILO_BUS_THERMOSTAT_C`) on the spine tower,
/// keeping north-bus spine towers permanently supplied once starter chest fuel is consumed.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_aquilo_booster_fuel_spur(
    data: &crate::rules::GameData,
    tower_top_left: Tile,
    source_belts: &[Tile],
    obstacles: &[Entity],
    occupied: &HashSet<Tile>,
    blocked_extra: &HashSet<Tile>,
    grid: &Grid,
    allow_ocean: bool,
    temp_limit: i64,
) -> Result<Vec<Entity>> {
    plan_aquilo_booster_fuel_spur_ex(
        data,
        tower_top_left,
        source_belts,
        obstacles,
        occupied,
        blocked_extra,
        grid,
        allow_ocean,
        temp_limit,
        Some(1),
        false,
    )
}

/// Replace three consecutive straight solid-fuel spur belts with an underground
/// input/output pair and a heat pipe on the vacated middle tile whenever heat pipes
/// already run on both sides of the belt. This thermally bridges parallel heat-pipe
/// rows across the fuel belt without changing the belt route or occupied tiles.
fn bridge_aquilo_spur_belts(
    data: &crate::rules::GameData,
    build_entities: &mut Vec<Entity>,
    heat_pipes: &HashSet<Tile>,
) -> Result<Vec<Tile>> {
    if build_entities.len() < 3 {
        return Ok(Vec::new());
    }
    let ug = data.underground_for("transport-belt")?;
    let mut idx_by_tile: HashMap<Tile, usize> = HashMap::new();
    let mut next_into: HashMap<Tile, Vec<i64>> = HashMap::new();
    for (idx, e) in build_entities.iter().enumerate() {
        if e.name == "transport-belt" && e.w == 1 && e.h == 1 {
            idx_by_tile.insert(e.tile(), idx);
        }
        let flows = e.w == 1
            && e.h == 1
            && (e.name.ends_with("transport-belt")
                || (e.name.ends_with("underground-belt")
                    && e.ug.as_deref() == Some("output")));
        if flows {
            let nxt = add(e.tile(), e.d, 1);
            next_into.entry(nxt).or_default().push(e.d);
        }
    }
    let mut candidates: Vec<(Tile, usize)> = idx_by_tile.iter().map(|(&t, &i)| (t, i)).collect();
    candidates.sort_unstable_by_key(|(t, _)| *t);
    let mut removed = vec![false; build_entities.len()];
    let mut bridges: Vec<Tile> = Vec::new();
    for (t0, idx) in candidates {
        if removed[idx]
            || build_entities[idx].name != "transport-belt"
            || build_entities[idx].tile() != t0
        {
            continue;
        }
        let d = build_entities[idx].d;
        if d != N && d != E && d != S && d != W {
            continue;
        }
        let t_m1 = add(t0, d, -1);
        let t_p1 = add(t0, d, 1);
        let (Some(&j), Some(&k)) = (idx_by_tile.get(&t_m1), idx_by_tile.get(&t_p1)) else {
            continue;
        };
        if removed[j]
            || removed[k]
            || build_entities[j].name != "transport-belt"
            || build_entities[k].name != "transport-belt"
            || build_entities[j].d != d
            || build_entities[k].d != d
            || build_entities[j].tile() != t_m1
            || build_entities[k].tile() != t_p1
        {
            continue;
        }
        let (p1, p2) = if d == E || d == W {
            ((t0.0, t0.1 - 1), (t0.0, t0.1 + 1))
        } else {
            ((t0.0 - 1, t0.1), (t0.0 + 1, t0.1))
        };
        if !heat_pipes.contains(&p1) || !heat_pipes.contains(&p2) {
            continue;
        }
        if bridges
            .iter()
            .any(|b| (b.0 - t0.0).abs() + (b.1 - t0.1).abs() < 10)
        {
            continue;
        }
        // Converting a belt triple to an underground pair would turn the first tile
        // into an underground input, which cannot accept a perpendicular side-load.
        // Skip any triple touched by a perpendicular feeder (e.g. a spur corner turn).
        let mut has_side_feed = false;
        for t in [t_m1, t0, t_p1] {
            if next_into
                .get(&t)
                .is_some_and(|dirs| dirs.iter().any(|&fd| fd != d))
            {
                has_side_feed = true;
                break;
            }
        }
        if has_side_feed {
            continue;
        }
        let role = build_entities[idx].role.clone();
        let mut inp = make(data, &ug, t_m1.0, t_m1.1, d)?.role(&role);
        inp.ug = Some("input".into());
        let mut outp = make(data, &ug, t_p1.0, t_p1.1, d)?.role(&role);
        outp.ug = Some("output".into());
        build_entities[j] = inp;
        build_entities[k] = outp;
        removed[idx] = true;
        bridges.push(t0);
    }
    if !bridges.is_empty() {
        let mut idx = 0usize;
        build_entities.retain(|_| {
            let keep = !removed[idx];
            idx += 1;
            keep
        });
    }
    Ok(bridges)
}

#[allow(clippy::too_many_arguments)]
fn plan_aquilo_booster_fuel_spur_ex(
    data: &crate::rules::GameData,
    tower_top_left: Tile,
    source_belts: &[Tile],
    obstacles: &[Entity],
    occupied: &HashSet<Tile>,
    blocked_extra: &HashSet<Tile>,
    grid: &Grid,
    allow_ocean: bool,
    temp_limit: i64,
    tap_stack_size: Option<i64>,
    heat_cost: bool,
) -> Result<Vec<Entity>> {
    if source_belts.is_empty() || !data.belts.contains_key("transport-belt") {
        return Ok(Vec::new());
    }
    let tile_ok = |t: Tile| -> bool {
        if occupied.contains(&t) || blocked_extra.contains(&t) {
            return false;
        }
        match grid.at(t) {
            b'.' | b'R' | b'T' | b'M' => true,
            b'I' => allow_ocean,
            _ => false,
        }
    };
    let (t0x, t0y) = tower_top_left;
    let (cx, cy) = (t0x + 1, t0y + 1);
    let heat_ports = [(cx, cy - 2), (cx + 2, cy), (cx, cy + 2), (cx - 2, cy)];
    // Prefer corner slots first so all four edge-center heat-pipe ports stay unobstructed.
    let mut dst_cands: Vec<(Tile, i64, Tile)> = [
        ((t0x, t0y - 1), N),
        ((t0x + 2, t0y - 1), N),
        ((t0x + 3, t0y), E),
        ((t0x + 3, t0y + 2), E),
        ((t0x, t0y + 3), S),
        ((t0x + 2, t0y + 3), S),
        ((t0x - 1, t0y), W),
        ((t0x - 1, t0y + 2), W),
    ]
    .into_iter()
    .map(|(ins, dir)| (ins, dir, add(ins, dir, 1)))
    .filter(|&(ins, _, belt)| tile_ok(ins) && tile_ok(belt))
    .collect();
    // Fall back to edge-center slots only when at least one other heat-pipe port stays open.
    let open_ports = heat_ports.into_iter().filter(|&p| tile_ok(p)).count();
    if open_ports >= 2 {
        for (ins, dir) in [
            ((cx, cy - 2), N),
            ((cx + 2, cy), E),
            ((cx, cy + 2), S),
            ((cx - 2, cy), W),
        ] {
            let belt = add(ins, dir, 1);
            if tile_ok(ins) && tile_ok(belt) {
                dst_cands.push((ins, dir, belt));
            }
        }
    }
    if dst_cands.is_empty() {
        return Ok(Vec::new());
    }

    let mut nearest_sources: Vec<Tile> = source_belts.to_vec();
    nearest_sources.sort_by_key(|&(bx, by)| ((bx - cx).abs() + (by - cy).abs(), bx, by));
    nearest_sources.dedup();
    let mut src_cands: Vec<(Tile, Tile, i64, Tile)> = Vec::new();
    for sb in nearest_sources.into_iter().take(40) {
        let mut dirs = [N, S, E, W];
        dirs.sort_by_key(|&d| {
            let p = add(sb, d, 1);
            (p.0 - cx).abs() + (p.1 - cy).abs()
        });
        for d in dirs {
            let tap_ins = add(sb, d, 1);
            let src_spur = add(tap_ins, d, 1);
            if tile_ok(tap_ins) && tile_ok(src_spur) {
                src_cands.push((sb, tap_ins, d, src_spur));
                break;
            }
        }
        if src_cands.len() >= 14 {
            break;
        }
    }
    if src_cands.is_empty() {
        return Ok(Vec::new());
    }

    let mut bx0 = cx;
    let mut by0 = cy;
    let mut bx1 = cx;
    let mut by1 = cy;
    for &(ins, _, belt) in &dst_cands {
        for t in [ins, belt] {
            bx0 = bx0.min(t.0);
            by0 = by0.min(t.1);
            bx1 = bx1.max(t.0);
            by1 = by1.max(t.1);
        }
    }
    for &(sb, tap_ins, _, src_spur) in &src_cands {
        for t in [sb, tap_ins, src_spur] {
            bx0 = bx0.min(t.0);
            by0 = by0.min(t.1);
            bx1 = bx1.max(t.0);
            by1 = by1.max(t.1);
        }
    }
    let gx0 = grid.x0;
    let gy0 = grid.y0;
    let gx1 = grid.x0 + grid.w as i64 - 1;
    let gy1 = grid.y0 + grid.h as i64 - 1;
    let bounds = (
        (bx0 - 20).max(gx0),
        (by0 - 20).max(gy0),
        (bx1 + 20).min(gx1),
        (by1 + 20).min(gy1),
    );
    let mut non_heat_occ: HashSet<Tile> = HashSet::new();
    let mut heat_present: HashSet<Tile> = HashSet::new();
    for ob in obstacles {
        if ob.name == HEAT_PIPE || ob.name == HEATING_TOWER {
            heat_present.extend(ob.tiles());
        } else {
            non_heat_occ.extend(ob.tiles());
        }
    }
    let has_adj_heat = |t: Tile| -> bool {
        (-1..=1).any(|dx| (-1..=1).any(|dy| heat_present.contains(&(t.0 + dx, t.1 + dy))))
    };
    let endpoint_tiles: HashSet<Tile> = dst_cands
        .iter()
        .flat_map(|&(ins, _, belt)| [ins, belt])
        .chain(src_cands.iter().flat_map(|&(_, ti, _, ss)| [ti, ss]))
        .collect();
    let mut base_blocked: HashSet<Tile> = HashSet::new();
    for y in bounds.1..=bounds.3 {
        for x in bounds.0..=bounds.2 {
            let t = (x, y);
            if !tile_ok(t) {
                base_blocked.insert(t);
            } else if !endpoint_tiles.contains(&t)
                && !has_adj_heat(t)
                && ((non_heat_occ.contains(&(x, y - 1)) && non_heat_occ.contains(&(x, y + 1)))
                    || (non_heat_occ.contains(&(x - 1, y)) && non_heat_occ.contains(&(x + 1, y))))
            {
                // Avoid squeezing a fuel spur into a sealed 1-tile crack between two non-heat
                // walls (e.g. parallel belts) where no heat-pipe can ever touch it.
                base_blocked.insert(t);
            }
        }
    }
    let _ = heat_cost;
    let mut base_router = BeltRouter::new(data, "transport-belt", obstacles, bounds, &base_blocked, true)?;
    base_router.set_heat_cost(false);
    for &(dst_ins, dst_dir, dst_belt) in dst_cands.iter().take(6) {
        for &(_, tap_ins, tap_dir, src_spur) in &src_cands {
            if tap_ins == dst_ins || tap_ins == dst_belt || src_spur == dst_ins {
                continue;
            }
            if !base_router.free(src_spur, src_spur) || !base_router.free(dst_belt, src_spur) {
                continue;
            }
            let mut local_blocked = base_blocked.clone();
            local_blocked.insert(tap_ins);
            local_blocked.insert(dst_ins);
            let Ok(mut router) =
                BeltRouter::new(data, "transport-belt", obstacles, bounds, &local_blocked, true)
            else {
                continue;
            };
            router.set_heat_cost(false);
            router.set_no_ug_start(true);
            let goal_dir = opposite(dst_dir);
            let d_in = if src_spur == dst_belt && tap_dir == dst_dir {
                match dst_dir {
                    N | S => E,
                    _ => N,
                }
            } else {
                tap_dir
            };
            let Ok(res) = router.route(src_spur, d_in, dst_belt, goal_dir, 12_000) else {
                continue;
            };
            if res.entities.is_empty() || res.entities.len() > 180 {
                continue;
            }
            // The tap inserter must drop onto a surface transport belt. Starting the spur
            // with an underground hood leaves the inserted fuel stuck/invisible on the hood.
            if !res
                .entities
                .iter()
                .any(|e| e.tile() == src_spur && e.name == "transport-belt")
            {
                continue;
            }
            // Reject self-sandwiching hairpin routes where any spur belt has no heat-reachable
            // halo tile (e.g. a 1x2 pocket sealed off between the spur and its source belt).
            let spur_tiles: HashSet<Tile> = res
                .entities
                .iter()
                .flat_map(|e| e.tiles())
                .chain([tap_ins, dst_ins])
                .collect();
            let can_reach_heat = |start: Tile| -> bool {
                if heat_present.contains(&start) {
                    return true;
                }
                if !tile_ok(start) || spur_tiles.contains(&start) {
                    return false;
                }
                let mut seen: HashSet<Tile> = HashSet::from([start]);
                let mut q: VecDeque<Tile> = VecDeque::from([start]);
                while let Some(cur) = q.pop_front() {
                    if (cur.0 - start.0).abs() + (cur.1 - start.1).abs() >= 5 || seen.len() >= 24 {
                        return true;
                    }
                    for d in [N, E, S, W] {
                        let nb = add(cur, d, 1);
                        if heat_present.contains(&nb) {
                            return true;
                        }
                        if tile_ok(nb) && !spur_tiles.contains(&nb) && seen.insert(nb) {
                            q.push_back(nb);
                        }
                    }
                }
                false
            };
            let all_heatable = res.entities.iter().all(|e| {
                let t = e.tile();
                (-1..=1).any(|dx| (-1..=1).any(|dy| can_reach_heat((t.0 + dx, t.1 + dy))))
            });
            if !all_heatable {
                continue;
            }
            let mut tap = make(data, "burner-inserter", tap_ins.0, tap_ins.1, opposite(tap_dir))?
                .role("aquilo-booster-fuel");
            if let Some(ss) = tap_stack_size {
                tap.circuit = Some(crate::world::store::map_from(json!({"stack_size": ss})));
            }
            let mut dst = make(data, "burner-inserter", dst_ins.0, dst_ins.1, dst_dir)?
                .role("aquilo-booster-fuel");
            dst.gate = Some((cx, cy, "signal-T".into(), temp_limit));
            dst.circuit = Some(crate::world::store::map_from(json!({"stack_size": 1})));
            let mut out = Vec::with_capacity(res.entities.len() + 2);
            out.push(tap);
            out.push(dst);
            for e in res.entities {
                out.push(e.role("aquilo-booster-fuel"));
            }
            return Ok(out);
        }
    }
    Ok(Vec::new())
}

/// Along a newly routed solid-fuel spur, place relay heating towers beside the
/// spur belt at bounded spacing so the fuel line ignites top-down: each lit relay
/// (thermostat `temp_limit`) warms the next belt segment and relay until the
/// destination tower receives fuel. Relay towers have no starter chest; they burn
/// solid fuel picked from the same spur belt with a stack-1 burner arm.
#[allow(clippy::too_many_arguments)]
fn plan_aquilo_spur_relay_towers(
    data: &crate::rules::GameData,
    spur: &[Entity],
    tower_role: &str,
    temp_limit: i64,
    occupied: &HashSet<Tile>,
    blocked: &HashSet<Tile>,
    reserved: &HashSet<Tile>,
    grid: &Grid,
    allow_ocean: bool,
) -> Result<Vec<Entity>> {
    // Maximum belt distance between two heat sources on the chain. At the live
    // 2 C/hop decay and 32 C thaw threshold a 160 C tower reaches ~64 hops, so
    // 28 tiles (56 hops) leaves margin and splits long roots into bounded links.
    const RELAY_SPACING: i64 = 28;
    let path: Vec<(Tile, &Entity)> = spur
        .iter()
        .filter(|e| {
            matches!(
                e.name.as_str(),
                "transport-belt" | "underground-belt" | "splitter"
            )
        })
        .map(|e| (e.tile(), e))
        .collect();
    if path.len() < 8 {
        return Ok(Vec::new());
    }
    let mut dists: Vec<i64> = Vec::with_capacity(path.len());
    let mut cum = 0i64;
    for (i, &(t, _)) in path.iter().enumerate() {
        if i > 0 {
            let prev = path[i - 1].0;
            cum += ((t.0 - prev.0).abs() + (t.1 - prev.1).abs()).max(1);
        }
        dists.push(cum);
    }
    let total = cum;
    if total <= RELAY_SPACING {
        return Ok(Vec::new());
    }
    let path_set: HashSet<Tile> = spur.iter().flat_map(Entity::tiles).collect();
    let mut used: HashSet<Tile> = occupied.clone();
    used.extend(path_set.iter().copied());
    let tile_ok = |t: Tile, used: &HashSet<Tile>| -> bool {
        if used.contains(&t) || blocked.contains(&t) {
            return false;
        }
        match grid.at(t) {
            b'.' | b'R' | b'T' | b'M' => true,
            b'I' => allow_ocean,
            _ => false,
        }
    };
    let mut out: Vec<Entity> = Vec::new();
    let mut next_at = RELAY_SPACING;
    while next_at + RELAY_SPACING / 2 <= total {
        let mut cand_idx: Vec<usize> = (0..path.len()).collect();
        cand_idx.sort_by_key(|&i| ((dists[i] - next_at).abs(), path[i].0));
        let mut placed = false;
        for i in cand_idx.into_iter().take(12) {
            let e = path[i].1;
            if e.name != "transport-belt" {
                continue;
            }
            let belt = path[i].0;
            for side in [S, N, E, W] {
                let arm = add(belt, side, 1);
                let (t0x, t0y) = match side {
                    S => (belt.0 - 1, belt.1 + 2),
                    N => (belt.0 - 1, belt.1 - 4),
                    E => (belt.0 + 2, belt.1 - 1),
                    W => (belt.0 - 4, belt.1 - 1),
                    _ => continue,
                };
                if !tile_ok(arm, &used) || reserved.contains(&arm) {
                    continue;
                }
                // Normally the tower sits at the original side offset; if its
                // footprint would block a reserved bus lane row, try one-tile
                // shifts that keep it attached to the same fuel arm.
                let mut chosen: Option<(i64, i64, Vec<Tile>)> = None;
                for (ox, oy) in [(0, 0), (0, 1), (0, -1), (1, 0), (-1, 0)] {
                    let (tx, ty) = (t0x + ox, t0y + oy);
                    let foot: Vec<Tile> = (0..3)
                        .flat_map(|dx| (0..3).map(move |dy| (tx + dx, ty + dy)))
                        .collect();
                    if foot.iter().any(|t| reserved.contains(t))
                        || !foot.iter().all(|t| tile_ok(*t, &used))
                    {
                        continue;
                    }
                    let attached = foot
                        .iter()
                        .any(|t| (t.0 - arm.0).abs() + (t.1 - arm.1).abs() == 1);
                    if !attached {
                        continue;
                    }
                    chosen = Some((tx, ty, foot));
                    break;
                }
                let Some((tx, ty, foot)) = chosen else {
                    continue;
                };
                let tower = make(data, HEATING_TOWER, tx, ty, N)?.role(tower_role);
                let mut rel_arm = make(data, "burner-inserter", arm.0, arm.1, opposite(side))?
                    .role("aquilo-booster-fuel");
                rel_arm.gate = Some((tx + 1, ty + 1, "signal-T".into(), temp_limit));
                rel_arm.circuit = Some(crate::world::store::map_from(json!({"stack_size": 1})));
                for t in foot.iter().copied().chain(std::iter::once(arm)) {
                    used.insert(t);
                }
                out.push(tower);
                out.push(rel_arm);
                placed = true;
                break;
            }
            if placed {
                break;
            }
        }
        if !placed {
            break;
        }
        next_at += RELAY_SPACING;
    }
    Ok(out)
}

/// Bus- and plan-derived zones used by the Aquilo heat step. Every boundary is
/// computed from live `BusState` lane rows/feeds/module boxes and the current plan's
/// module ids (no map-absolute coordinates, fixed plan names or tower counts), so
/// translating or reshaping the base moves every zone with it.
#[derive(Clone, Debug, PartialEq)]
struct AquiloHeatRegions {
    /// The bus already carries a second (`top`) solid-fuel lane, i.e. this is a late
    /// bus expansion (p4/p5 in the stage-15 layout): a new north solid-fuel lane was
    /// added on top of the base single-fuel-lane bus.
    late_expansion: bool,
    /// A previous plan's modules already extend the bus east of the top solid-fuel
    /// lane feed (second late expansion, p5+): skip extra planet-wide relay towers.
    second_late_expansion: bool,
    /// Last feed column on the first (base) solid-fuel lane. East live-spur chains
    /// start beyond it: one lane-group pitch east for the south corridor, two for the
    /// upper-bus corridor.
    first_sf_last_feed_x: i64,
    /// First row south of the bus module band (bus corridor `slot_y` plus two
    /// lane-group pitches); towers/belts at or below it belong to the south corridor.
    south_band_y: i64,
    /// Row below which belts are in the upper-bus corridor (first solid-fuel lane
    /// row plus two lane-group pitches): north of this row is the upper-east zone.
    upper_band_y: i64,
    /// West boundary of the late east expansion: east edge of the base module boxes
    /// (modules west of the top solid-fuel lane feed) minus half a bus slot gap, so
    /// towers in the corridor just west of the expanded module row are included.
    east_tower_x: i64,
    /// Far-east sub-zone inside the current plan's module span (first quarter of the
    /// span) used to skip relays already within tower range.
    east_far_x: i64,
    /// Northmost bus lane row.
    top_lane_row: i64,
    /// Row of the topmost solid-fuel lane.
    top_sf_lane_row: i64,
    /// Row separating the south and north halves of the bus lane rows; non-critical
    /// freezing points at or north of it are far-north bus-lane belts.
    north_half_row: i64,
}

fn aquilo_heat_regions(plan: &Plan, st: Option<&BusState>) -> AquiloHeatRegions {
    let Some(st) = st else {
        return AquiloHeatRegions {
            late_expansion: false,
            second_late_expansion: false,
            first_sf_last_feed_x: 0,
            south_band_y: 0,
            upper_band_y: 0,
            east_tower_x: 0,
            east_far_x: 0,
            top_lane_row: 0,
            top_sf_lane_row: 0,
            north_half_row: i64::MIN,
        };
    };
    let geom = st.geom();
    let solid_lanes: Vec<&crate::geometry::bus_layout::Lane> =
        st.lanes.iter().filter(|l| l.item == "solid-fuel").collect();
    let late_expansion = solid_lanes.len() >= 2;
    let fallback_lane = st.lanes.iter().map(|l| l.index).min().unwrap_or(0);
    let first_sf = solid_lanes.iter().map(|l| l.index).min().unwrap_or(fallback_lane);
    let top_sf = solid_lanes.iter().map(|l| l.index).max().unwrap_or(first_sf);
    let first_sf_row = geom.lane_row(first_sf);
    let top_sf_lane_row = geom.lane_row(top_sf);
    let lane_feed_max = |lane: i64| -> i64 {
        st.feeds
            .iter()
            .filter(|f| f.lane == lane)
            .map(|f| f.c)
            .max()
            .or_else(|| st.lanes.iter().find(|l| l.index == lane).map(|l| l.fc))
            .unwrap_or(0)
    };
    let first_sf_last_feed_x = lane_feed_max(first_sf);
    let top_sf_feed_x = lane_feed_max(top_sf);
    let current_prefix = format!("{}:", plan.id);
    let current_mods: Vec<&crate::geometry::bus_layout::ModuleRec> = st
        .modules
        .iter()
        .filter(|m| m.id.starts_with(current_prefix.as_str()))
        .collect();
    let current_min_x = current_mods.iter().map(|m| m.x).min();
    let current_max_end_x = current_mods.iter().map(|m| m.x + m.width).max();
    let slot_gap = st.slot_gap.max(0);
    let prior_max_end_x = st.modules.iter().map(|m| m.x + m.width).max().unwrap_or(st.x0);
    let base_east_x = st
        .modules
        .iter()
        .filter(|m| m.x + m.width <= top_sf_feed_x)
        .map(|m| m.x + m.width)
        .max();
    let east_tower_x = base_east_x
        .map(|bx| bx - slot_gap / 2)
        .or_else(|| current_min_x.map(|mn| mn - slot_gap))
        .unwrap_or(prior_max_end_x);
    let east_far_x = match (current_min_x, current_max_end_x) {
        (Some(mn), Some(mx)) if mx > mn => mn + (mx - mn) / 4,
        _ => east_tower_x,
    };
    let second_late_expansion = late_expansion
        && st
            .modules
            .iter()
            .any(|m| !m.id.starts_with(current_prefix.as_str()) && m.x + m.width > top_sf_feed_x);
    let mut lane_rows: Vec<i64> = st.lanes.iter().map(|l| geom.lane_row(l.index)).collect();
    lane_rows.sort_unstable_by(|a, b| b.cmp(a));
    let north_half_row = lane_rows.get(lane_rows.len() / 2).copied().unwrap_or(i64::MIN);
    let top_lane_row = lane_rows.iter().min().copied().unwrap_or(0);
    AquiloHeatRegions {
        late_expansion,
        second_late_expansion,
        first_sf_last_feed_x,
        south_band_y: geom.slot_y() + 2 * GROUP_PITCH,
        upper_band_y: first_sf_row + 2 * GROUP_PITCH,
        east_tower_x,
        east_far_x,
        top_lane_row,
        top_sf_lane_row,
        north_half_row,
    }
}

/// Pick one top-lane tap tile per open vertical corridor between consecutive bus
/// module boxes (the slot gaps), choosing the lane tile nearest each gap centre.
/// Falls back to all lane tiles when no gap contains a lane tile.
fn aquilo_top_lane_gate_tiles(
    all: &[Tile],
    modules: &[crate::geometry::bus_layout::ModuleRec],
) -> Vec<Tile> {
    let mut mod_spans: Vec<(i64, i64)> = modules
        .iter()
        .map(|m| (m.x, m.x + m.width))
        .collect();
    mod_spans.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (x0, x1) in mod_spans {
        if let Some(last) = merged.last_mut() {
            if x0 <= last.1 {
                last.1 = last.1.max(x1);
                continue;
            }
        }
        merged.push((x0, x1));
    }
    let mut gates: Vec<Tile> = Vec::new();
    for pair in merged.windows(2) {
        let gap0 = pair[0].1;
        let gap1 = pair[1].0;
        if gap1 <= gap0 {
            continue;
        }
        let center2 = gap0 + gap1;
        if let Some(t) = all
            .iter()
            .copied()
            .filter(|t| t.0 >= gap0 && t.0 < gap1)
            .min_by_key(|t| ((2 * t.0 - center2).abs(), t.0))
        {
            if !gates.contains(&t) {
                gates.push(t);
            }
        }
    }
    gates.sort_unstable();
    if gates.is_empty() { all.to_vec() } else { gates }
}

fn run_aquilo_heat(
    ctx: &LogisticsContext,
    plan: &mut Plan,
    index: usize,
    mode: &str,
) -> Result<Json> {
    let data = ctx.data();
    let surface = ctx.surface();
    let regions = aquilo_heat_regions(&*plan, ctx.bus_state(None).as_ref());
    let heat_only = plan.steps[index].params.get("_heat_only") == Some(&json!(true));
    let mut entities: Vec<Entity> = Vec::new();
    let mut seen: HashSet<(String, i64, i64)> = HashSet::new();
    let mut push_entity = |e: Entity| {
        if seen.insert((e.name.clone(), e.x, e.y)) {
            entities.push(e);
        }
    };
    let bus_ents = ctx.bus_entities(None);
    for e in &bus_ents {
        push_entity(e.clone());
    }
    if let Ok(sup) = Supplier::new(ctx.clone()) {
        for e in sup.built_entities() {
            push_entity(e);
        }
    }
    let mut power_tiles: HashSet<Tile> = HashSet::new();
    let mut power_heat_keepout: HashSet<Tile> = HashSet::new();
    let mut power_reserve_tile: Option<Tile> = None;
    let mut power_water_targets: Vec<Tile> = Vec::new();
    let mut ht_steps: Vec<PlanStep> = plan
        .steps
        .iter()
        .filter(|s| s.status == "done")
        .cloned()
        .collect();
    if !ht_steps.iter().any(|s| s.kind == "heating_tower_power") {
        if let Ok(store) = super::district::store(ctx) {
            if let Ok(all_plans) = store.plans(Some(&surface)) {
                for rec in all_plans.values() {
                    if rec.plan.district_id != plan.district_id || rec.plan_id == plan.id {
                        continue;
                    }
                    for s in &rec.plan.steps {
                        if s.status == "done" && s.kind == "heating_tower_power" {
                            ht_steps.push(s.clone());
                        }
                    }
                }
            }
        }
    }
    for step in &ht_steps {
        if super::power::is_generator_step(&step.kind)
            || matches!(step.kind.as_str(), "steam_source" | "detached_factory")
        {
            if let Ok(lay) = placed_layout(ctx, step) {
                let is_ht_power = step.kind == "heating_tower_power";
                if is_ht_power {
                    for p in &lay.ports {
                        if p.kind == "in" && p.items.iter().any(|it| it == "water") {
                            power_water_targets.push(add((p.x, p.y), opposite(p.d), 12));
                        }
                    }
                }
                for e in lay.entities {
                    if is_ht_power {
                        if e.name == "wooden-chest" && e.role == "power-reserve" {
                            power_reserve_tile = Some(e.tile());
                        }
                        for t in e.tiles() {
                            power_tiles.insert(t);
                            if matches!(e.name.as_str(), HEAT_PIPE | HEATING_TOWER | "heat-exchanger") {
                                power_heat_keepout.insert(t);
                                for d in [N, E, S, W] {
                                    power_heat_keepout.insert(add(t, d, 1));
                                }
                            }
                        }
                    }
                    push_entity(e);
                }
            }
        }
    }
    let mut fuel_step_ids: HashSet<String> = plan
        .steps
        .iter()
        .filter(|s| {
            s.status == "done"
                && s.kind == "belt_link"
                && s.params.get("to_port").and_then(Json::as_str) == Some("fuel")
        })
        .map(|s| format!("{}:{}", plan.id, s.id))
        .collect();
    if fuel_step_ids.is_empty() {
        if let Ok(store) = super::district::store(ctx) {
            if let Ok(all_plans) = store.plans(Some(&surface)) {
                for rec in all_plans.values() {
                    if rec.plan.district_id != plan.district_id || rec.plan_id == plan.id {
                        continue;
                    }
                    for s in &rec.plan.steps {
                        if s.status == "done"
                            && s.kind == "belt_link"
                            && s.params.get("to_port").and_then(Json::as_str) == Some("fuel")
                        {
                            fuel_step_ids.insert(format!("{}:{}", rec.plan_id, s.id));
                        }
                    }
                }
            }
        }
    }
    let local_sf_step_ids: HashSet<String> = plan
        .steps
        .iter()
        .filter(|s| {
            s.status == "done"
                && s.kind == "sa_cryo"
                && (s.params.get("target").and_then(Json::as_str) == Some("solid-fuel")
                    || s.params.get("recipe").and_then(Json::as_str)
                        == Some("solid-fuel-from-ammonia"))
        })
        .map(|s| format!("{}:{}", plan.id, s.id))
        .collect();
    let mut fuel_belts: Vec<Tile> = Vec::new();
    let mut yellow_fuel_belts: Vec<Tile> = Vec::new();
    let mut local_sf_belts: Vec<Tile> = Vec::new();
    let mut chained_spur_belts: Vec<Tile> = Vec::new();
    let mut fuel_belt_set: HashSet<Tile> = HashSet::new();
    let mut local_sf_set: HashSet<Tile> = HashSet::new();
    let mut chained_spur_set: HashSet<Tile> = HashSet::new();
    if let Some(assets) = ctx.with_snap(|snap| {
        snap.assets
            .assets
            .values()
            .filter(|a| a.owner == "ai")
            .cloned()
            .collect::<Vec<_>>()
    }) {
        let existing_ht_centers: Vec<Tile> = assets
            .iter()
            .filter(|a| a.name == HEATING_TOWER)
            .map(|a| (a.x + a.w / 2, a.y + a.h / 2))
            .collect();
        let tower_bi_tiles: HashSet<Tile> = assets
            .iter()
            .filter(|a| {
                a.name == "burner-inserter"
                    && existing_ht_centers
                        .iter()
                        .any(|&(hx, hy)| (a.x - hx).abs() <= 2 && (a.y - hy).abs() <= 2)
            })
            .map(|a| (a.x, a.y))
            .collect();
        for a in assets {
            if fuel_step_ids.contains(&a.module_id) && data.belts.contains_key(&a.name) {
                if fuel_belt_set.insert((a.x, a.y)) {
                    fuel_belts.push((a.x, a.y));
                    if a.name == "transport-belt" {
                        yellow_fuel_belts.push((a.x, a.y));
                    }
                }
            } else if local_sf_step_ids.contains(&a.module_id)
                && a.name == "transport-belt"
                && local_sf_set.insert((a.x, a.y))
            {
                local_sf_belts.push((a.x, a.y));
            } else if a.module_id.starts_with("aquilo_heat:")
                && a.name == "transport-belt"
                && ![(0, -1), (1, 0), (0, 1), (-1, 0)]
                    .iter()
                    .any(|&(dx, dy)| tower_bi_tiles.contains(&(a.x + dx, a.y + dy)))
                && chained_spur_set.insert((a.x, a.y))
            {
                chained_spur_belts.push((a.x, a.y));
            }
            push_entity(Entity::new(&a.name, a.x, a.y, a.w, a.h, N));
        }
    }
    // Propagate `power_tiles` & `power_heat_keepout` across ALL existing heat-conducting
    // entities already connected to `heating_tower_power` (e.g., a 1-tile power-side spur
    // placed in an earlier plan such as p4). Running AFTER `ctx.with_snap` loads prior
    // `aquilo_heat:*` assets ensures later plans (p5+) never treat a power-side spur as
    // `bus_heat` and bridge the 540°C steam power loop into the planet-wide bus network.
    if !power_heat_keepout.is_empty() {
        let existing_heat_tiles: HashSet<Tile> = entities
            .iter()
            .filter(|e| matches!(e.name.as_str(), HEAT_PIPE | HEATING_TOWER | "heat-exchanger"))
            .flat_map(|e| e.tiles())
            .collect();
        let mut q: VecDeque<Tile> = power_tiles
            .iter()
            .copied()
            .filter(|t| existing_heat_tiles.contains(t))
            .collect();
        let mut visited: HashSet<Tile> = q.iter().copied().collect();
        while let Some(cur) = q.pop_front() {
            power_tiles.insert(cur);
            power_heat_keepout.insert(cur);
            for d in [N, E, S, W] {
                let nb = add(cur, d, 1);
                power_heat_keepout.insert(nb);
                if existing_heat_tiles.contains(&nb) && visited.insert(nb) {
                    q.push_back(nb);
                }
            }
        }
    }
    let mut north_fuel_belts: Vec<Tile> = Vec::new();
    let mut north_fuel_set: HashSet<Tile> = HashSet::new();
    if let Some(st) = ctx.bus_state(None) {
        let g = st.geom();
        for ln in &st.lanes {
            if ln.item == "solid-fuel" {
                let ly = g.lane_row(ln.index);
                for e in &bus_ents {
                    if e.y == ly && e.role == "bus-lane" && data.belts.contains_key(&e.name) {
                        if north_fuel_set.insert(e.tile()) {
                            north_fuel_belts.push(e.tile());
                            if e.name == "transport-belt" && fuel_belt_set.insert(e.tile()) {
                                yellow_fuel_belts.push(e.tile());
                            }
                        }
                    }
                }
            }
        }
    }
    if fuel_belts.is_empty() {
        fuel_belts = north_fuel_belts.clone();
    }
    let top_sf_belts: Vec<Tile> = if let Some(st) = ctx.bus_state(None).filter(|b| b.aquilo_heat) {
        if let Some(idx) = st
            .lanes
            .iter()
            .filter(|l| l.item == "solid-fuel")
            .map(|l| l.index)
            .max()
        {
            let y = st.geom().lane_row(idx);
            let all: Vec<Tile> = north_fuel_belts
                .iter()
                .copied()
                .filter(|t| t.1 == y)
                .collect();
            // Tap the top solid-fuel lane only at the vertical corridors between bus
            // module boxes (the open slot gaps between consecutive modules): those are
            // the plan-derived columns where a spur belt can descend between modules
            // instead of crossing them. Falls back to the whole lane when no gap tile is
            // available on the lane row.
            aquilo_top_lane_gate_tiles(&all, &st.modules)
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let mut all_heat_sources: HashSet<Tile> = HashSet::new();
    let mut all_existing_heat: HashSet<Tile> = HashSet::new();
    let mut occupied: HashSet<Tile> = HashSet::new();
    let mut all_freezing: Vec<Vec<Tile>> = Vec::new();
    let mut critical_relay_tiles: HashSet<Tile> = HashSet::new();
    let mut offshore_intakes: HashSet<Tile> = HashSet::new();
    let mut existing_poles: Vec<(Tile, f64, f64)> = Vec::new();
    for e in &entities {
        let foot: Vec<Tile> = e.tiles().collect();
        occupied.extend(foot.iter().copied());
        if let Some(ps) = data.poles.get(&e.name) {
            existing_poles.push((e.tile(), ps.supply_distance, ps.wire_distance));
        }
        if e.name == HEATING_TOWER && e.w == 3 && e.h == 3 {
            let conduct = heating_tower_conduction_tiles(e.x, e.y);
            all_heat_sources.extend(conduct);
            all_existing_heat.extend(conduct);
        } else if matches!(e.name.as_str(), HEATING_TOWER | "nuclear-reactor") {
            all_heat_sources.extend(foot.iter().copied());
            all_existing_heat.extend(foot.iter().copied());
        } else if e.name == HEAT_PIPE {
            all_existing_heat.extend(foot.iter().copied());
        } else if e.name == "offshore-pump" {
            offshore_intakes.extend(offshore_intake_tiles(e.tile(), e.d));
            let f2 = add(e.tile(), e.d, 2);
            let side = if e.d == N || e.d == S { E } else { S };
            offshore_intakes.insert(f2);
            offshore_intakes.insert(add(f2, side, 1));
            offshore_intakes.insert(add(f2, opposite(side), 1));
        }
        if entity_heating_kw(&e.name, &data) > 0.0 || e.name == "electric-furnace" {
            if matches!(
                e.name.as_str(),
                "pipe"
                    | "pipe-to-ground"
                    | "pump"
                    | "pumpjack"
                    | "offshore-pump"
                    | "cryogenic-plant"
                    | "chemical-plant"
                    | "assembling-machine-3"
                    | "electric-furnace"
                    | "rocket-silo"
            ) {
                critical_relay_tiles.extend(foot.iter().copied());
            }
            all_freezing.push(foot);
        }
    }
    if all_heat_sources.is_empty() {
        return Ok(json!({
            "ok": true,
            "heat_pipes": 0,
            "note": "当前地表未发现已建成的加热塔，跳过 Aquilo 全区供热连网"
        }));
    }

    let x0 = occupied.iter().map(|t| t.0).min().unwrap() - 16;
    let y0 = occupied.iter().map(|t| t.1).min().unwrap() - 16;
    let x1 = occupied.iter().map(|t| t.0).max().unwrap() + 17;
    let y1 = occupied.iter().map(|t| t.1).max().unwrap() + 17;
    let grid = ctx.scan_grid(x0, y0, x1, y1)?;
    let (_, no_ai) = ctx.zones()?;
    let margin = ctx.s_margin().max(2);
    let mut blocked_extra = offshore_intakes;
    for y in y0..y1 {
        for x in x0..x1 {
            let t = (x, y);
            if is_tile_in_boxes(t, &no_ai)
                || (-margin..=margin)
                    .any(|dx| (-margin..=margin).any(|dy| grid.at((x + dx, y + dy)) == b'H'))
            {
                blocked_extra.insert(t);
            }
        }
    }
    let tech = ctx.tech();
    let allow_ocean = tech.recipe_enabled("concrete") && tech.recipe_enabled("ice-platform");
    let pole_name = ctx
        .bus_state(None)
        .map(|b| b.pole)
        .unwrap_or_else(|| tech.best("pole", &data, None));
    // Exclude unfed standalone heating-towers (such as a robonet bootstrap tower with no
    // adjacent burner-inserter) from active bus boosters so pad/bus booster passes place
    // real thermostat-gated fueled towers and hop counts never treat dead towers as sources.
    let burner_inserter_tiles: Vec<Tile> = entities
        .iter()
        .filter(|e| e.name == "burner-inserter")
        .map(Entity::tile)
        .collect();
    let is_fueled_tower = |e: &Entity| {
        let cx = e.x + e.w / 2;
        let cy = e.y + e.h / 2;
        burner_inserter_tiles
            .iter()
            .any(|&(ix, iy)| (ix - cx).abs() <= 2 && (iy - cy).abs() <= 2)
    };
    let existing_bus_towers: Vec<Tile> = entities
        .iter()
        .filter(|e| {
            e.name == HEATING_TOWER
                && !e.tiles().any(|t| power_tiles.contains(&t))
                && is_fueled_tower(e)
        })
        .map(|e| (e.x + e.w / 2, e.y + e.h / 2))
        .collect();
    let existing_bus_heat_sources: HashSet<Tile> = entities
        .iter()
        .filter(|e| {
            e.name == HEATING_TOWER
                && !e.tiles().any(|t| power_tiles.contains(&t))
                && is_fueled_tower(e)
        })
        .flat_map(|e| {
            if e.w == 3 && e.h == 3 {
                heating_tower_conduction_tiles(e.x, e.y).to_vec()
            } else {
                e.tiles().collect()
            }
        })
        .collect();
    let mut pad_apron: HashSet<Tile> = HashSet::new();
    let mut pad_clear_3: HashSet<Tile> = HashSet::new();
    for e in &entities {
        if e.name == "cargo-landing-pad" {
            let (px, py, pw, ph) = (e.x, e.y, e.w, e.h);
            for y in (py - 3)..(py + ph + 3) {
                for x in (px - 3)..(px + pw + 3) {
                    if x >= px && x < px + pw && y >= py && y < py + ph {
                        continue;
                    }
                    pad_clear_3.insert((x, y));
                    if x >= px - 2 && x < px + pw + 2 && y >= py - 2 && y < py + ph + 2 {
                        pad_apron.insert((x, y));
                    }
                }
            }
        }
    }
    let step_id = plan.steps[index].id.clone();
    let label = format!("aquilo_heat:{}:{step_id}", plan.id);
    let mut last_reason = String::new();
    for _attempt in 0..3 {
        let mut build_entities: Vec<Entity> = Vec::new();
        let mut iter_occupied = occupied.clone();
        let mut iter_blocked = blocked_extra.clone();
        let mut iter_chained_spurs = chained_spur_belts.clone();
        let mut heat_sources = all_heat_sources.clone();
        let mut existing_heat = all_existing_heat.clone();
        let mut freezing = all_freezing.clone();
        let mut booster_count = 0usize;
        let mut pending_spur_towers: Vec<(Tile, i64)> = Vec::new();
        let mut pending_outpost_towers: HashSet<Tile> = HashSet::new();

        // Place distributed thermostat-gated bus booster heating-towers along the solid-fuel
        // belt when `heating_tower_power` is present, keeping the 500°C steam power loop
        // thermally isolated from the 30°C bus thawing network across ALL subsequent plans.
        if heat_only {
            heat_sources = existing_bus_heat_sources.clone();
            existing_heat.retain(|t| !power_tiles.contains(t));
            freezing.retain(|foot| !foot.iter().all(|t| power_tiles.contains(t)));
            iter_blocked.extend(power_heat_keepout.iter().copied());
            // p4/p5 late expansions add new north bus solid-fuel lanes. The warm-up step
            // runs before the final heat step that places the lane fuse towers, so keep
            // warm-up heat pipes off those lanes (and reserve their north-side burner-arm
            // row) instead of sealing the tower slots before the final heat step sees them.
            if let Some(st) = ctx
                .bus_state(None)
                .filter(|b| b.aquilo_heat)
            {
                let solid_lanes: Vec<(i64, i64)> = st
                    .lanes
                    .iter()
                    .filter(|l| l.item == "solid-fuel")
                    .map(|l| (st.geom().lane_row(l.index), l.fc))
                    .collect();
                if !solid_lanes.is_empty() {
                    let solid_rows: HashSet<i64> = solid_lanes.iter().map(|&(y, _)| y).collect();
                    freezing.retain(|foot| !foot.iter().any(|t| solid_rows.contains(&t.1)));
                    for &(y, fc) in &solid_lanes {
                        for x in (fc - 2)..=(st.end_x + 1) {
                            iter_blocked.insert((x, y - 1));
                        }
                    }
                }
            }
        } else if !power_tiles.is_empty()
            && (!fuel_belts.is_empty() || !existing_bus_heat_sources.is_empty())
            && tech.recipe_enabled(HEATING_TOWER)
        {
            let (boosters, booster_tiles) = if !fuel_belts.is_empty() {
                let (bus_min_x, bus_max_x) = ctx
                    .bus_state(None)
                    .filter(|b| !b.modules.is_empty())
                    .map(|b| {
                        let mn = b.modules.iter().map(|m| m.x).min().unwrap();
                        let mx = b.modules.iter().map(|m| m.x + m.width).max().unwrap();
                        (mn, mx)
                    })
                    .unwrap_or_else(|| {
                        let mn = fuel_belts.iter().map(|t| t.0).min().unwrap();
                        let mx = fuel_belts.iter().map(|t| t.0).max().unwrap();
                        (mn, mx)
                    });
                let span = (bus_max_x - bus_min_x).max(1);
                let bus_b = ctx.bus_state(None).map(|b| b.b).unwrap_or(0);
                let mut mid_fuel_ys: Vec<i64> = fuel_belts
                    .iter()
                    .filter(|&&(fx, _)| fx >= bus_min_x && fx <= bus_max_x)
                    .map(|&(_, fy)| fy)
                    .collect();
                mid_fuel_ys.sort_unstable();
                let fuel_belt_far_south = !mid_fuel_ys.is_empty()
                    && mid_fuel_ys[mid_fuel_ys.len() / 2] > bus_b + 24;
                let mut target_xs = if fuel_belt_far_south {
                    // When the fuel belt detoured south past a landing pad (e.g. y=32), place
                    // only 2 belt-warming boosters there and let the factory-core booster pass
                    // place high-value boosters directly beside the chemical plants / furnaces.
                    if span >= 60 {
                        vec![bus_min_x + span / 4, bus_min_x + (span * 3) / 4]
                    } else {
                        vec![bus_min_x + span / 2]
                    }
                } else if span >= 100 {
                    vec![
                        bus_min_x + span / 12,
                        bus_min_x + (span * 29) / 100,
                        bus_min_x + (span * 56) / 100,
                        bus_min_x + (span * 74) / 100,
                        bus_min_x + (span * 11) / 12,
                    ]
                } else if span >= 60 {
                    vec![
                        bus_min_x + span / 6,
                        bus_min_x + span / 2,
                        bus_min_x + (span * 5) / 6,
                    ]
                } else {
                    vec![bus_min_x + span / 2]
                };
                // Also place a belt-fed booster along the west fuel-line approach between
                // `heating_tower_power` and the west edge of the bus (`bus_min_x`), where
                // power-water and remote fluorine pipelines cross south of the fuel belt.
                let fuel_min_x = fuel_belts.iter().map(|t| t.0).min().unwrap_or(bus_min_x);
                if fuel_min_x + 12 < bus_min_x {
                    target_xs.push((bus_min_x - 8).max(fuel_min_x + 12));
                }
                plan_aquilo_bus_boosters_with_existing(
                    &data,
                    &fuel_belts,
                    &target_xs,
                    &existing_poles,
                    &pole_name,
                    &iter_occupied,
                    &iter_blocked,
                    &power_tiles,
                    &grid,
                    allow_ocean,
                    &existing_bus_towers,
                    AQUILO_BUS_BELT_THERMOSTAT_C,
                )?
            } else {
                (Vec::new(), HashSet::new())
            };
            if !booster_tiles.is_empty() || !existing_bus_heat_sources.is_empty() {
                let mut bus_tower_centers: Vec<Tile> = existing_bus_towers.clone();
                let new_bus_centers: Vec<Tile> = boosters
                    .iter()
                    .filter(|e| e.name == HEATING_TOWER)
                    .map(|e| (e.x + 1, e.y + 1))
                    .collect();
                booster_count = new_bus_centers.len();
                bus_tower_centers.extend(new_bus_centers);
                for e in &boosters {
                    iter_occupied.extend(e.tiles());
                }
                build_entities.extend(boosters);
                // Always isolate the high-temperature 500°C steam power loop from the 30°C bus
                // thawing network, preserving ALL previously built bus/outpost heating-towers.
                heat_sources = existing_bus_heat_sources.clone();
                heat_sources.extend(booster_tiles.iter().copied());
                existing_heat.retain(|t| !power_tiles.contains(t));
                existing_heat.extend(booster_tiles);
                freezing.retain(|foot| !foot.iter().all(|t| power_tiles.contains(t)));
                iter_blocked.extend(power_heat_keepout.iter().copied());

                // Place belt-fed north-bus booster(s) directly beside the north `solid-fuel`
                // bus lane (when distinct from south `fuel_belts`) so the north bus lanes
                // (`ice`, `lithium-plate`, `solid-fuel`) thaw immediately. Skip on late
                // expansions (a second top solid-fuel bus lane exists) where `cryo_boost`
                // already covers the east cryo row.
                let late_expansion = regions.late_expansion;
                if !late_expansion && !north_fuel_belts.is_empty() && north_fuel_belts != fuel_belts {
                    let nmin = north_fuel_belts.iter().map(|t| t.0).min().unwrap();
                    let nmax = north_fuel_belts.iter().map(|t| t.0).max().unwrap();
                    let nspan = (nmax - nmin).max(1);
                    let ntargets = vec![nmin + nspan / 2];
                    let (nboost, ntiles) = plan_aquilo_bus_boosters_with_existing(
                        &data,
                        &north_fuel_belts,
                        &ntargets,
                        &existing_poles,
                        &pole_name,
                        &iter_occupied,
                        &iter_blocked,
                        &power_tiles,
                        &grid,
                        allow_ocean,
                        &bus_tower_centers,
                        AQUILO_BUS_BELT_THERMOSTAT_C,
                    )?;
                    if !ntiles.is_empty() {
                        for e in &nboost {
                            if e.name == HEATING_TOWER {
                                bus_tower_centers.push((e.x + 1, e.y + 1));
                                booster_count += 1;
                            }
                            iter_occupied.extend(e.tiles());
                        }
                        build_entities.extend(nboost);
                        heat_sources.extend(ntiles.iter().copied());
                        existing_heat.extend(ntiles);
                    }
                }

                // Cover core production machines (chemical plants, furnaces, cryogenic plants,
                // assemblers, rocket silos) sitting >20 tiles from existing fueled boosters so
                // ammonia/crude-oil synthesis and east bus expansion always have a close booster.
                let mut cryo_centers: Vec<Tile> = entities
                    .iter()
                    .filter(|e| {
                        matches!(
                            e.name.as_str(),
                            "chemical-plant"
                                | "electric-furnace"
                                | "cryogenic-plant"
                                | "assembling-machine-3"
                                | "rocket-silo"
                        ) && !e.tiles().any(|t| power_tiles.contains(&t))
                    })
                    .map(|e| (e.x + e.w / 2, e.y + e.h / 2))
                    .collect();
                cryo_centers.sort_unstable();
                let mut cryo_blocked = iter_blocked.clone();
                cryo_blocked.extend(pad_clear_3.iter().copied());
                // On late-stage bus expansions (p4+ after >=15 existing bus/outpost towers,
                // leaving p2/p3 untouched), place ~5 evenly spaced cryo-row towers (<=27 tiles)
                // so a booster lands near x=162 to bridge solid-fuel across x=158 into p4 while
                // keeping p4 lean (~20 RF/tower) with no duplicate spine/top towers.
                let cryo_dist = if late_expansion { 16 } else { 22 };
                let (cryo_boost, cryo_tiles) = plan_aquilo_local_boosters(
                    &data,
                    &cryo_centers,
                    &bus_tower_centers,
                    &iter_occupied,
                    &cryo_blocked,
                    &grid,
                    allow_ocean,
                    cryo_dist,
                    12,
                    "aquilo-booster",
                    AQUILO_BUS_THERMOSTAT_C,
                )?;
                let mut local_bus_towers: Vec<(Tile, i64)> = Vec::new();
                if !cryo_tiles.is_empty() {
                    for e in &cryo_boost {
                        if e.name == HEATING_TOWER {
                            bus_tower_centers.push((e.x + 1, e.y + 1));
                            let cryo_belt_temp = if late_expansion && e.x >= regions.east_tower_x {
                                AQUILO_LATE_EAST_BELT_THERMOSTAT_C
                            } else if late_expansion {
                                AQUILO_LATE_BELT_THERMOSTAT_C
                            } else {
                                AQUILO_BUS_BELT_THERMOSTAT_C
                            };
                            local_bus_towers.push(((e.x, e.y), cryo_belt_temp));
                            booster_count += 1;
                        }
                        iter_occupied.extend(e.tiles());
                    }
                    build_entities.extend(cryo_boost);
                    heat_sources.extend(cryo_tiles.iter().copied());
                    existing_heat.extend(cryo_tiles);
                }

                // Late-stage Aquilo expansions add many northern bus lanes and module feed
                // routes (e.g. lanes 36/40 at y=-55/-61). The cryo-row boosters sit 60+ tiles
                // south, leaving those belts frozen and blocking module outputs. Place a sparse
                // row of thermostat-gated bus boosters directly beside the highest solid-fuel
                // bus lane, with their burner arms taking fuel from that lane itself (no long
                // cross-bus spur belts that would collide with later p5 bus extensions).
                if late_expansion {
                    if let Some(st) = ctx
                        .bus_state(None)
                        .filter(|b| !b.modules.is_empty() && !b.lanes.is_empty())
                    {
                        let prefix = format!("{}:", plan.id);
                        let xs: Vec<i64> = st
                            .modules
                            .iter()
                            .filter(|m| m.id.starts_with(&prefix))
                            .flat_map(|m| [m.x, m.x + m.width])
                            .collect();
                        if let (Some(&xmin), Some(&xmax)) = (xs.iter().min(), xs.iter().max()) {
                            let anchor_lane = st
                                .lanes
                                .iter()
                                .filter(|l| l.item == "solid-fuel")
                                .map(|l| l.index)
                                .max()
                                .or_else(|| st.lanes.iter().map(|l| l.index).max())
                                .unwrap_or(0);
                            let anchor_y = st.geom().lane_row(anchor_lane);
                            let lane_belts: Vec<Tile> = bus_ents
                                .iter()
                                .filter(|e| {
                                    e.role == "bus-lane"
                                        && e.y == anchor_y
                                        && data.belts.contains_key(&e.name)
                                })
                                .map(Entity::tile)
                                .collect();
                            if !lane_belts.is_empty() {
                                let lane_min_x = lane_belts.iter().map(|t| t.0).min().unwrap_or(xmin);
                                let lane_max_x = lane_belts.iter().map(|t| t.0).max().unwrap_or(xmax);
                                let mut targets: Vec<i64> = Vec::new();
                                let mut tx = lane_min_x + 3;
                                while tx <= lane_max_x - 2 {
                                    targets.push(tx);
                                    tx += 18;
                                }
                                if targets.is_empty() {
                                    targets.push((lane_min_x + lane_max_x) / 2);
                                } else if let Some(&last) = targets.last() {
                                    if (lane_max_x - 4) - last > 8 {
                                        targets.push(lane_max_x - 4);
                                    }
                                }
                                // Force the arm/tower on the north side of the east-flowing
                                // solid-fuel lane: the lane feed side-loads items onto its
                                // north lane, so a south-side burner would only ever see the
                                // empty near lane and starve.
                                let mut top_blocked = iter_blocked.clone();
                                for x in xmin..=xmax + 2 {
                                    top_blocked.insert((x, anchor_y + 1));
                                }
                                let (top_boost, top_tiles) = plan_aquilo_bus_boosters_with_existing(
                                    &data,
                                    &lane_belts,
                                    &targets,
                                    &existing_poles,
                                    &pole_name,
                                    &iter_occupied,
                                    &top_blocked,
                                    &power_tiles,
                                    &grid,
                                    allow_ocean,
                                    &bus_tower_centers,
                                    AQUILO_LATE_EAST_BELT_THERMOSTAT_C,
                                )?;
                                if !top_tiles.is_empty() {
                                    for e in &top_boost {
                                        if e.name == HEATING_TOWER {
                                            bus_tower_centers.push((e.x + 1, e.y + 1));
                                            booster_count += 1;
                                        }
                                        iter_occupied.extend(e.tiles());
                                    }
                                    build_entities.extend(top_boost);
                                    heat_sources.extend(top_tiles.iter().copied());
                                    existing_heat.extend(top_tiles);
                                }
                            }
                        }
                    }
                }

                // Cover the north bus lane spine (`lane 0`, e.g. `ice` west of `solid-fuel`
                // synthesis) with full-budget `"aquilo-booster"` towers so west/mid bus lanes
                // stay well within thermal hop range instead of hanging on a low-fuel outpost tail.
                // Skip on late expansions (p4+) where `cryo_boost` already covers the east bus.
                if let Some(st) = (!late_expansion)
                    .then(|| ctx.bus_state(None))
                    .flatten()
                    .filter(|b| !b.modules.is_empty() && !b.lanes.is_empty())
                {
                    let bmin = st.modules.iter().map(|m| m.x).min().unwrap();
                    let bmax = st.modules.iter().map(|m| m.x + m.width).max().unwrap();
                    let bspan = (bmax - bmin).max(1);
                    let spine_y = st.geom().lane_row(0);
                    let spine_step = if late_expansion { 65 } else { 40 };
                    let spine_dist = if late_expansion { 38 } else { 24 };
                    let mut spine_targets: Vec<Tile> = Vec::new();
                    let mut sx = bmin + 15;
                    while sx < bmax - 15 {
                        spine_targets.push((sx, spine_y));
                        sx += spine_step;
                    }
                    if bspan >= spine_step {
                        spine_targets.push((bmax - 10, spine_y));
                    }
                    let (spine_boost, spine_tiles) = plan_aquilo_local_boosters(
                        &data,
                        &spine_targets,
                        &bus_tower_centers,
                        &iter_occupied,
                        &iter_blocked,
                        &grid,
                        allow_ocean,
                        spine_dist,
                        12,
                        "aquilo-booster",
                        AQUILO_BUS_THERMOSTAT_C,
                    )?;
                    if !spine_tiles.is_empty() {
                        for e in &spine_boost {
                            if e.name == HEATING_TOWER {
                                bus_tower_centers.push((e.x + 1, e.y + 1));
                                local_bus_towers.push(((e.x, e.y), AQUILO_BUS_BELT_THERMOSTAT_C));
                                booster_count += 1;
                            }
                            iter_occupied.extend(e.tiles());
                        }
                        build_entities.extend(spine_boost);
                        heat_sources.extend(spine_tiles.iter().copied());
                        existing_heat.extend(spine_tiles);
                    }
                    // When late plans expand the north bus past the first lane-group pitch
                    // (lane index >= GROUP_PITCH), add at most a sparse row of low-temperature
                    // belt-warming towers along the top lane (step 72, min_dist 42, 90°C)
                    // without draining core rocket-fuel or solid-fuel.
                    let max_lane_idx = st.lanes.iter().map(|l| l.index).max().unwrap_or(0);
                    if max_lane_idx >= GROUP_PITCH && !late_expansion {
                        let top_step = 72;
                        let top_dist = 32;
                        // Place the upper-bus booster row at 3/4 of the bus height (e.g. lane 5
                        // y=-30 on an 8-lane bus) so it warms the upper lanes (superconductor,
                        // refined-concrete, processing-unit) and stays close to solid-fuel spurs
                        // instead of sitting stranded above the topmost empty lane.
                        let top_y = st.geom().lane_row((max_lane_idx * 3) / 4);
                        let mut top_targets: Vec<Tile> = Vec::new();
                        let mut tx = bmin + 24;
                        while tx < bmax - 20 {
                            top_targets.push((tx, top_y));
                            tx += top_step;
                        }
                        if bspan >= top_step {
                            top_targets.push((bmax - 16, top_y));
                        }
                        let (top_boost, top_tiles) = plan_aquilo_local_boosters(
                            &data,
                            &top_targets,
                            &bus_tower_centers,
                            &iter_occupied,
                            &iter_blocked,
                            &grid,
                            allow_ocean,
                            top_dist,
                            12,
                            "aquilo-outpost",
                            AQUILO_TOP_LANE_THERMOSTAT_C,
                        )?;
                        if !top_tiles.is_empty() {
                            for e in &top_boost {
                                if e.name == HEATING_TOWER {
                                    bus_tower_centers.push((e.x + 1, e.y + 1));
                                    local_bus_towers.push(((e.x, e.y), AQUILO_TOP_LANE_BELT_THERMOSTAT_C));
                                    booster_count += 1;
                                }
                                iter_occupied.extend(e.tiles());
                            }
                            build_entities.extend(top_boost);
                            heat_sources.extend(top_tiles.iter().copied());
                            existing_heat.extend(top_tiles);
                        }
                    }
                }

                // Cover the water-inlet approach outside `power_heat_keepout` where the
                // underground water feed emerges to supply `heating_tower_power` (and where
                // north-south pipelines cross past the power plant), so water never freezes
                // right outside the 540°C power loop.
                if !power_water_targets.is_empty() {
                    let (pw_boost, pw_tiles) = plan_aquilo_local_boosters(
                        &data,
                        &power_water_targets,
                        &bus_tower_centers,
                        &iter_occupied,
                        &iter_blocked,
                        &grid,
                        allow_ocean,
                        16,
                        10,
                        "aquilo-booster",
                        AQUILO_BUS_THERMOSTAT_C,
                    )?;
                    if !pw_tiles.is_empty() {
                        for e in &pw_boost {
                            if e.name == HEATING_TOWER {
                                bus_tower_centers.push((e.x + 1, e.y + 1));
                                local_bus_towers.push(((e.x, e.y), AQUILO_BUS_BELT_THERMOSTAT_C));
                                booster_count += 1;
                            }
                            iter_occupied.extend(e.tiles());
                        }
                        build_entities.extend(pw_boost);
                        heat_sources.extend(pw_tiles.iter().copied());
                        existing_heat.extend(pw_tiles);
                    }
                }
                // Cover Aquilo `cargo-landing-pad` / `pad_unloader` perimeters when located away
                // from fueled bus heating-towers so pad unloaders and export belts stay reliably thawed.
                let pad_targets: Vec<Tile> = entities
                    .iter()
                    .filter(|e| e.name == "cargo-landing-pad")
                    .map(|e| (e.x + e.w / 2, e.y + e.h / 2))
                    .collect();
                if !pad_targets.is_empty() {
                    let mut pad_blocked = iter_blocked.clone();
                    pad_blocked.extend(pad_clear_3.iter().copied());
                    let (pad_boost, pad_tiles) = plan_aquilo_local_boosters(
                        &data,
                        &pad_targets,
                        &bus_tower_centers,
                        &iter_occupied,
                        &pad_blocked,
                        &grid,
                        allow_ocean,
                        32,
                        16,
                        "aquilo-outpost",
                        AQUILO_OUTPOST_THERMOSTAT_C,
                    )?;
                    if !pad_tiles.is_empty() {
                        for e in &pad_boost {
                            if e.name == HEATING_TOWER {
                                bus_tower_centers.push((e.x + 1, e.y + 1));
                                local_bus_towers.push(((e.x, e.y), AQUILO_OUTPOST_BELT_THERMOSTAT_C));
                                booster_count += 1;
                            }
                            iter_occupied.extend(e.tiles());
                        }
                        build_entities.extend(pad_boost);
                        heat_sources.extend(pad_tiles.iter().copied());
                        existing_heat.extend(pad_tiles);
                    }
                }

                // Place local thermostat-gated outpost boosters beside remote fluid sources
                // (e.g. distant fluorine-vent / lithium-brine pumpjacks) so long pipelines
                // heat from both ends instead of fighting 120+ tile heat-pipe gradients.
                let fluid_sources: Vec<Tile> = entities
                    .iter()
                    .filter(|e| matches!(e.name.as_str(), "pumpjack" | "offshore-pump"))
                    .map(|e| (e.x + e.w / 2, e.y + e.h / 2))
                    .collect();
                let (outposts, outpost_tiles) = plan_aquilo_outpost_boosters(
                    &data,
                    &fluid_sources,
                    &bus_tower_centers,
                    &iter_occupied,
                    &iter_blocked,
                    &grid,
                    allow_ocean,
                )?;
                if !outpost_tiles.is_empty() {
                    booster_count += outposts
                        .iter()
                        .filter(|e| e.name == HEATING_TOWER)
                        .count();
                    for e in &outposts {
                        if e.name == HEATING_TOWER {
                            // Long north-of-bus pipeline outposts (north of the topmost bus lane
                            // row) span 45-70 heat-pipe hops between towers and need higher
                            // temperature to bridge; compact south/east outposts stay lower on
                            // late expansions.
                            let t_limit = if late_expansion && !(e.y < regions.top_lane_row) {
                                AQUILO_LATE_OUTPOST_BELT_THERMOSTAT_C
                            } else if late_expansion {
                                AQUILO_LATE_BELT_THERMOSTAT_C
                            } else {
                                AQUILO_OUTPOST_BELT_THERMOSTAT_C
                            };
                            local_bus_towers.push(((e.x, e.y), t_limit));
                            pending_outpost_towers.insert((e.x, e.y));
                        }
                        iter_occupied.extend(e.tiles());
                    }
                    build_entities.extend(outposts);
                    heat_sources.extend(outpost_tiles.iter().copied());
                    existing_heat.extend(outpost_tiles);
                }

                // Defer solid-fuel spur belt routing until AFTER factory heat-pipes are locked
                // so spur belts can never sandwich existing ammonia/oil/water pipes off heat.
                pending_spur_towers.extend(local_bus_towers);
                // Also wire any existing standalone non-power heating-tower (e.g. a pre-built
                // robonet tower) that lacks an adjacent belt-fed burner-inserter so it transitions
                // onto permanent solid-fuel instead of cooling down to 30°C once starter RF empties.
                let has_belt_arm = |t0x: i64, t0y: i64| -> bool {
                    entities.iter().any(|arm| {
                        arm.name == "burner-inserter"
                            && arm.x >= t0x - 1
                            && arm.x <= t0x + 3
                            && arm.y >= t0y - 1
                            && arm.y <= t0y + 3
                            && entities.iter().any(|b| {
                                (b.name.ends_with("transport-belt")
                                    || b.name.ends_with("underground-belt"))
                                    && (b.x - arm.x).abs() + (b.y - arm.y).abs() == 1
                            })
                    })
                };
                for e in &entities {
                    if e.name == HEATING_TOWER
                        && e.w == 3
                        && e.h == 3
                        && !e.tiles().any(|t| power_tiles.contains(&t))
                        && !has_belt_arm(e.x, e.y)
                        && !pending_spur_towers.iter().any(|&(pos, _)| pos == (e.x, e.y))
                    {
                        pending_spur_towers.push(((e.x, e.y), AQUILO_BUS_BELT_THERMOSTAT_C));
                    }
                }
            }
        }

        let bus_lane_origin = ctx
            .bus_state(None)
            .filter(|b| b.aquilo_heat)
            .map(|b| (b.x0, b.b));
        // Reserve one open corner `(dst_ins, dst_belt)` dock per pending fuel-spur tower before
        // routing factory heat-pipes so heat-pipes never seal off all 8 corner slots around a
        // cryo booster (e.g. HT(204,6)) while keeping all 4 edge-center heat ports open.
        let reserve_spur_docks = |towers: &[(Tile, i64)], occ: &HashSet<Tile>, blk: &HashSet<Tile>| -> HashSet<Tile> {
            let tile_free = |t: Tile| -> bool {
                !occ.contains(&t)
                    && !blk.contains(&t)
                    && match grid.at(t) {
                        b'.' | b'R' | b'T' | b'M' => true,
                        b'I' => allow_ocean,
                        _ => false,
                    }
            };
            let mut res = HashSet::new();
            for &((t0x, t0y), _) in towers {
                let corners = [
                    ((t0x, t0y - 1), N),
                    ((t0x + 2, t0y - 1), N),
                    ((t0x, t0y + 3), S),
                    ((t0x + 2, t0y + 3), S),
                    ((t0x - 1, t0y), W),
                    ((t0x - 1, t0y + 2), W),
                    ((t0x + 3, t0y), E),
                    ((t0x + 3, t0y + 2), E),
                ];
                for (ins, dir) in corners {
                    let belt = add(ins, dir, 1);
                    if tile_free(ins) && tile_free(belt) {
                        res.insert(ins);
                        res.insert(belt);
                        break;
                    }
                }
            }
            res
        };
        let mut phase_b_blocked = iter_blocked.clone();
        if regions.late_expansion {
            phase_b_blocked.extend(reserve_spur_docks(&pending_spur_towers, &iter_occupied, &iter_blocked));
        }
        let (mut pipe_tiles, mut unheated, mut disconnected) = plan_aquilo_heat_pipes_with_bus(
            &heat_sources,
            &existing_heat,
            &freezing,
            &iter_occupied,
            &grid,
            &phase_b_blocked,
            allow_ocean,
            bus_lane_origin,
            &pad_apron,
            !regions.late_expansion,
        );
        // Pipeline midpoint relay booster pass: if any freezing pipe/entity (such as the
        // midpoint of a 100-tile fluorine pipeline) still sits >38 heat-pipe hops from all
        // towers, place up to 2 compact outpost relay towers near the coldest midpoints and
        // re-route heat-pipes so max_hops stays well below the thermal gradient limit.
        if !heat_only && !power_tiles.is_empty() && tech.recipe_enabled(HEATING_TOWER) {
            let mut all_heat: HashSet<Tile> = existing_heat.clone();
            all_heat.extend(pipe_tiles.iter().copied());
            let mut hops: HashMap<Tile, i64> = HashMap::new();
            let mut hq = VecDeque::new();
            for &s in &heat_sources {
                if all_heat.contains(&s) && hops.insert(s, 0).is_none() {
                    hq.push_back(s);
                }
            }
            while let Some(cur) = hq.pop_front() {
                let d0 = hops[&cur];
                for d in [N, E, S, W] {
                    let nb = add(cur, d, 1);
                    if all_heat.contains(&nb) && !hops.contains_key(&nb) {
                        hops.insert(nb, d0 + 1);
                        hq.push_back(nb);
                    }
                }
            }
            let bus_core_box: Option<(i64, i64, i64, i64)> = ctx
                .bus_state(None)
                .filter(|b| !b.modules.is_empty())
                .map(|b| {
                    let x0 = b.modules.iter().map(|m| m.x).min().unwrap();
                    let x1 = b.modules.iter().map(|m| m.x + m.width).max().unwrap();
                    let y0 = b.modules.iter().map(|m| m.y).min().unwrap() - 12;
                    let y1 = b.modules.iter().map(|m| m.y + m.height).max().unwrap() + 12;
                    (x0, y0, x1, y1)
                });
            let late_relay = regions.late_expansion;
            let relay_min_h = 34;
            // On the first late bus expansion (a second solid-fuel lane without a prior
            // plan extending the bus past the top-lane feed), allow 5 relays to cover all
            // segments of the 167-tile north fluorine pipeline plus the south cryo pipe
            // corridor and far-east cryo row. On a second late expansion (previous plan
            // modules already extend east of the top-lane feed, e.g. the rocket-silo plan),
            // skip extra planet-wide relays.
            let relay_cap = if regions.second_late_expansion {
                0
            } else if late_relay {
                5
            } else {
                3
            };
            let mut far_pts: Vec<(bool, i64, Tile)> = Vec::new();
            for foot in &freezing {
                let best_h = foot
                    .iter()
                    .flat_map(|&(tx, ty)| {
                        (-1..=1).flat_map(move |dx| (-1..=1).map(move |dy| (tx + dx, ty + dy)))
                    })
                    .filter_map(|t| hops.get(&t).copied())
                    .min();
                if let Some(h) = best_h {
                    if h > relay_min_h {
                        let pt = foot[0];
                        let is_critical = foot.iter().any(|t| critical_relay_tiles.contains(t));
                        if late_relay && !is_critical && pt.1 <= regions.north_half_row {
                            // Never waste late-stage relay towers (and RF) on far-north empty
                            // bus belt lanes while long fluorine/brine pipelines need relays.
                            continue;
                        }
                        let prio = if late_relay {
                            is_critical
                        } else {
                            bus_core_box.is_some_and(|(x0, y0, x1, y1)| {
                                pt.0 >= x0 && pt.0 <= x1 && pt.1 >= y0 && pt.1 <= y1
                            })
                        };
                        far_pts.push((prio, h, pt));
                    }
                }
            }
            far_pts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
            let mut cur_towers: Vec<Tile> = existing_bus_towers.clone();
            cur_towers.extend(
                build_entities
                    .iter()
                    .filter(|e| e.name == HEATING_TOWER)
                    .map(|e| (e.x + 1, e.y + 1)),
            );
            let min_relay_sep = if late_relay { 34 } else { 28 };
            let mut relay_targets: Vec<Tile> = Vec::new();
            for (_, _, pt) in far_pts {
                if relay_targets.len() >= relay_cap {
                    break;
                }
                if late_relay
                    && pt.1 >= regions.south_band_y
                    && pt.0 >= regions.east_far_x
                    && cur_towers
                        .iter()
                        .any(|&(tx, ty)| (pt.0 - tx).abs() + (pt.1 - ty).abs() < 28)
                {
                    continue;
                }
                if relay_targets
                    .iter()
                    .all(|&(rx, ry)| (pt.0 - rx).abs() + (pt.1 - ry).abs() > min_relay_sep)
                {
                    relay_targets.push(pt);
                }
            }
            if !relay_targets.is_empty() {
                let mut relay_blocked = iter_blocked.clone();
                relay_blocked.extend(pad_clear_3.iter().copied());
                let (relays, relay_tiles) = plan_aquilo_local_boosters(
                    &data,
                    &relay_targets,
                    &cur_towers,
                    &iter_occupied,
                    &relay_blocked,
                    &grid,
                    allow_ocean,
                    8,
                    if late_relay { 12 } else { 8 },
                    "aquilo-outpost",
                    AQUILO_OUTPOST_THERMOSTAT_C,
                )?;
                if !relay_tiles.is_empty() {
                    for e in &relays {
                        if e.name == HEATING_TOWER {
                            booster_count += 1;
                            let t_limit = if late_relay {
                                if e.x < regions.east_tower_x {
                                    AQUILO_LATE_BELT_THERMOSTAT_C
                                } else {
                                    AQUILO_LATE_OUTPOST_BELT_THERMOSTAT_C
                                }
                            } else {
                                AQUILO_OUTPOST_BELT_THERMOSTAT_C
                            };
                            pending_spur_towers.push(((e.x, e.y), t_limit));
                        }
                        iter_occupied.extend(e.tiles());
                    }
                    build_entities.extend(relays);
                    heat_sources.extend(relay_tiles.iter().copied());
                    existing_heat.extend(relay_tiles);
                    let mut phase_c2_blocked = iter_blocked.clone();
                    if regions.late_expansion {
                        phase_c2_blocked.extend(reserve_spur_docks(&pending_spur_towers, &iter_occupied, &iter_blocked));
                    }
                    let rerouted = plan_aquilo_heat_pipes_with_bus(
                        &heat_sources,
                        &existing_heat,
                        &freezing,
                        &iter_occupied,
                        &grid,
                        &phase_c2_blocked,
                        allow_ocean,
                        bus_lane_origin,
                        &pad_apron,
                        !regions.late_expansion,
                    );
                    pipe_tiles = rerouted.0;
                    unheated = rerouted.1;
                    disconnected = rerouted.2;
                }
            }
        }
        // Phase D + E: Now that all factory pipes and machines have locked heat-pipe tiles,
        // route yellow solid-fuel belt spurs to every local/pad/outpost/relay booster around
        // the locked heat-pipes (avoiding cargo-landing-pad unloader aprons), then add minimal
        // incremental heat-pipes to cover the new spur belts.
        if !heat_only && !pending_spur_towers.is_empty() {
            let chain_live_spurs = regions.late_expansion;
            // Late expansions must not route tower spurs from the new bus solid-fuel lane
            // (it can still be frozen/backed up before the new fuel plant warms up). Feed
            // their boosters from the already-live fuel line/spur tree; new fuel-plant
            // output goes to the dedicated top-lane booster row.
            let mut main_sources: Vec<Tile> = if chain_live_spurs && !top_sf_belts.is_empty() {
                // Late expansion: branch east tower spurs from the new top solid-fuel lane
                // (hot fuse row with p4:s4 output), keeping the old live fuel line only as a
                // fallback for far-west towers/outposts that are nearer to it.
                let mut v = top_sf_belts.clone();
                v.extend(fuel_belts.iter().copied());
                v
            } else if chain_live_spurs && !fuel_belts.is_empty() {
                fuel_belts.clone()
            } else if !yellow_fuel_belts.is_empty() {
                yellow_fuel_belts.clone()
            } else {
                fuel_belts.clone()
            };
            // On late eastern bus expansions (p4+ after p2/p3 live spurs already carry solid-fuel
            // to x≈136), periodic depth-bounded roots tap the surface solid-fuel bus lanes
            // directly (both the old and new lane each carry a plant's ~4 SF/s) rather than
            // chaining arbitrarily deep off an earlier tower's single 0.6/s spur tap.
            if chain_live_spurs {
                for &cs in &iter_chained_spurs {
                    if !main_sources.contains(&cs) {
                        main_sources.push(cs);
                    }
                }
            }
            let mut fallback_sources: Vec<Tile> = iter_chained_spurs.clone();
            if !main_sources.is_empty() || !fallback_sources.is_empty() {
                // Reserve the processing-unit lane row for future horizontal lane
                // extensions (the rocket-silo / rocket-part plans extend this lane east
                // to the silo): keep new relay-tower footprints off that row so a later
                // plan can lay the lane without colliding with an old relay. Roots still
                // tunnel under row gaps via the terrain lane-gap repair.
                let mut reserved_lane_tiles: HashSet<Tile> = HashSet::new();
                if chain_live_spurs {
                    if let Some(st) = ctx.bus_state(None) {
                        let geom = st.geom();
                        for ln in &st.lanes {
                            if ln.item != "processing-unit" {
                                continue;
                            }
                            let row = geom.lane_row(ln.index);
                            for x in grid.x0..grid.x0 + grid.w as i64 {
                                reserved_lane_tiles.insert((x, row));
                            }
                        }
                    }
                }
                let mut spur_occupied = iter_occupied.clone();
                spur_occupied.extend(pipe_tiles.iter().copied());
                let mut spur_blocked = iter_blocked.clone();
                spur_blocked.extend(pad_clear_3.iter().copied());
                let mut route_obstacles: Vec<Entity> =
                    Vec::with_capacity(entities.len() + build_entities.len() + pipe_tiles.len());
                route_obstacles.extend(entities.iter().cloned());
                route_obstacles.extend(build_entities.iter().cloned());
                for &pt in &pipe_tiles {
                    route_obstacles.push(Entity::new(HEAT_PIPE, pt.0, pt.1, 1, 1, N));
                }
                let mut spur_freezing: Vec<Vec<Tile>> = Vec::new();
                // Inductive hot-upstream source set: starts with already-fueled towers from
                // prior plans (`all_heat_sources \ power_tiles`) and only adds a newly built
                // tower AFTER its solid-fuel spur is escorted by short-hop heat-pipes from the
                // already-lit upstream spine (preventing spurs from dangling on a cold 25°C
                // downstream tower's network before fuel ever arrives).
                let mut hot_sources: HashSet<Tile> = all_heat_sources
                    .iter()
                    .copied()
                    .filter(|t| !power_tiles.contains(t))
                    .collect();
                let inductive_spur_heat = !hot_sources.is_empty() && regions.late_expansion;
                let mut heat_with_factory: HashSet<Tile> = existing_heat.clone();
                heat_with_factory.extend(pipe_tiles.iter().copied());
                let mut local_sf_chained: Vec<Tile> = Vec::new();
                // Periodic depth-bounded roots: split the load between the two surface
                // solid-fuel bus lanes (each plant feeds ~4 SF/s). Eastern/local boosters
                // (east of the base module span) tap the new top lane at plan-derived
                // module-gap columns; western locals/outposts tap the older solid-fuel
                // lane/chain so neither lane is stranded while the other starves.
                let top_lane_direct: Vec<Tile> = if !top_sf_belts.is_empty() {
                    top_sf_belts.clone()
                } else {
                    north_fuel_belts
                        .iter()
                        .copied()
                        .filter(|t| t.1 == regions.top_sf_lane_row)
                        .collect()
                };
                let old_lane_direct: Vec<Tile> = north_fuel_belts
                    .iter()
                    .copied()
                    .filter(|t| t.1 > regions.top_sf_lane_row)
                    .collect();
                let all_lane_direct: Vec<Tile> = if !north_fuel_belts.is_empty() {
                    north_fuel_belts.clone()
                } else {
                    main_sources.clone()
                };
                // Existing upper-bus (east of the first solid-fuel lane's last feed by
                // two lane-group pitches, north of `upper_band_y`) and south-corridor
                // (east of that feed by one lane-group pitch, south of `south_band_y`)
                // live spur belts give late-stage east cryo expansions extra independent
                // 18 MW rails alongside the lower east spur, so neither the east cryo row
                // nor the south ammonia/crude-oil pipe corridor saturates one 0.6 SF/s tap.
                let upper_east_x = regions.first_sf_last_feed_x + 2 * GROUP_PITCH;
                let south_east_x = regions.first_sf_last_feed_x + GROUP_PITCH;
                let upper_east_sources: Vec<Tile> = iter_chained_spurs
                    .iter()
                    .copied()
                    .filter(|&(bx, by)| bx >= upper_east_x && by < regions.upper_band_y)
                    .collect();
                let mut upper_east_chained: Vec<Tile> = Vec::new();
                let south_east_sources: Vec<Tile> = iter_chained_spurs
                    .iter()
                    .copied()
                    .filter(|&(bx, by)| bx >= south_east_x && by >= regions.south_band_y)
                    .collect();
                let mut south_east_chained: Vec<Tile> = Vec::new();
                let mut lower_east_count: usize = 0;
                while !pending_spur_towers.is_empty() {
                    let ref_pts = if !main_sources.is_empty() {
                        &main_sources
                    } else {
                        &fallback_sources
                    };
                    let best_idx = pending_spur_towers
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, &((tx, ty), _))| {
                            ref_pts
                                .iter()
                                .map(|&(sx, sy)| (tx + 1 - sx).abs() + (ty + 1 - sy).abs())
                                .min()
                                .unwrap_or(i64::MAX)
                        })
                        .map(|(i, _)| i)
                        .unwrap();
                    let (tower_tl, tower_temp_limit) = pending_spur_towers.remove(best_idx);
                    // Fuel-tap budget across the Aquilo belt tree:
                    // - Towers strictly east of a newly-built local `solid-fuel` cryo plant
                    //   (east of the local plant belts' east edge by the tuning clearance)
                    //   split onto their own dedicated local solid-fuel branch (single
                    //   `Some(1)` tap = 0.6 SF/s so downstream recipes like `fluoroketone`
                    //   keep half the output, then uncapped chaining eastward), keeping the
                    //   booster right beside the plant so the plant always thaws first.
                    // - Second+ east cryo towers (east of the current plan's module zone and
                    //   north of the south band, before `local_sf`) split onto the independent
                    //   upper-bus live spur while the first east cryo tower + south corridor
                    //   stay on the lower spur.
                    // - All direct taps on `s1-heating_tower_power-fuel-line` and
                    //   western/northern taps: `Some(1)` (~0.6 SF/s) so
                    //   `heating_tower_power` stays pinned above 620°C.
                let local_sf_max_x: Option<i64> =
                    local_sf_belts.iter().map(|t| t.0).max();
                let use_local_sf = false
                    && chain_live_spurs
                    && !local_sf_belts.is_empty()
                    && local_sf_max_x.is_some_and(|mx| tower_tl.0 >= mx + AQUILO_LOCAL_SF_TOWER_CLEARANCE);
                    let use_south_east = chain_live_spurs
                        && !use_local_sf
                        && !south_east_sources.is_empty()
                        && tower_tl.0 >= regions.east_tower_x
                        && tower_tl.1 >= regions.south_band_y;
                    let use_upper_east = chain_live_spurs
                        && !use_local_sf
                        && !use_south_east
                        && !upper_east_sources.is_empty()
                        && tower_tl.0 >= regions.east_tower_x
                        && tower_tl.1 < regions.south_band_y
                        && lower_east_count >= 1;
                    let tap_stack = if chain_live_spurs
                        && (tower_tl.0 >= regions.east_tower_x
                            || tower_tl.1 <= regions.top_sf_lane_row)
                    {
                        None
                    } else {
                        Some(1)
                    };
                    let mut tapped_local_sf = false;
                    let mut tapped_south_east = false;
                    let mut tapped_upper_east = false;
                    // Periodic depth-bounded roots replace long serial tap chains for all
                    // close bus/local boosters; remote fluid-source outposts and pad
                    // unloaders keep the previous live-spur sourcing.
                    let use_periodic_lane = chain_live_spurs
                        && !pending_outpost_towers.contains(&tower_tl)
                        && tower_temp_limit != AQUILO_OUTPOST_BELT_THERMOSTAT_C;
                    let mut spur = if use_periodic_lane {
                        let direct_src: &[Tile] =
                            if tower_tl.0 >= regions.east_tower_x && !top_lane_direct.is_empty() {
                                &top_lane_direct
                            } else if !old_lane_direct.is_empty() {
                                &old_lane_direct
                            } else {
                                &all_lane_direct
                            };
                        let s = plan_aquilo_booster_fuel_spur_ex(
                            &data,
                            tower_tl,
                            direct_src,
                            &route_obstacles,
                            &spur_occupied,
                            &spur_blocked,
                            &grid,
                            allow_ocean,
                            tower_temp_limit.max(95),
                            Some(1),
                            tech.recipe_enabled("cryogenic-science-pack"),
                        )?;
                        if !s.is_empty() {
                            tapped_upper_east = true;
                        }
                        s
                    } else if use_local_sf {
                        let (src, stack) = if local_sf_chained.is_empty() {
                            (&local_sf_belts, Some(1))
                        } else {
                            (&local_sf_chained, None)
                        };
                        let s = plan_aquilo_booster_fuel_spur_ex(
                            &data,
                            tower_tl,
                            src,
                            &route_obstacles,
                            &spur_occupied,
                            &spur_blocked,
                            &grid,
                            allow_ocean,
                            tower_temp_limit.max(95),
                            stack,
                            tech.recipe_enabled("cryogenic-science-pack"),
                        )?;
                        if !s.is_empty() {
                            tapped_local_sf = true;
                        }
                        s
                    } else if use_south_east {
                        let src = if south_east_chained.is_empty() {
                            &south_east_sources
                        } else {
                            &south_east_chained
                        };
                        let s = plan_aquilo_booster_fuel_spur_ex(
                            &data,
                            tower_tl,
                            src,
                            &route_obstacles,
                            &spur_occupied,
                            &spur_blocked,
                            &grid,
                            allow_ocean,
                            tower_temp_limit.max(95),
                            None,
                            tech.recipe_enabled("cryogenic-science-pack"),
                        )?;
                        if !s.is_empty() {
                            tapped_south_east = true;
                        }
                        s
                    } else if use_upper_east {
                        let late_top_lane = !top_sf_belts.is_empty();
                        // Periodic depth-bounded roots: each upper-east pending tower
                        // gets a fresh surface-belt tap directly on the top solid-fuel
                        // bus lane at the nearest module-gap gate column instead of
                        // chaining arbitrarily deep off an earlier tower's spur.
                        let combined_src: Vec<Tile> = if late_top_lane {
                            main_sources.clone()
                        } else {
                            Vec::new()
                        };
                        let src: &[Tile] = if late_top_lane {
                            &combined_src
                        } else if upper_east_chained.is_empty() {
                            &upper_east_sources
                        } else {
                            &upper_east_chained
                        };
                        let s = plan_aquilo_booster_fuel_spur_ex(
                            &data,
                            tower_tl,
                            src,
                            &route_obstacles,
                            &spur_occupied,
                            &spur_blocked,
                            &grid,
                            allow_ocean,
                            tower_temp_limit,
                            None,
                            tech.recipe_enabled("cryogenic-science-pack"),
                        )?;
                        if !s.is_empty() {
                            tapped_upper_east = true;
                        }
                        s
                    } else {
                        Vec::new()
                    };
                    if spur.is_empty() && !main_sources.is_empty() {
                        spur = plan_aquilo_booster_fuel_spur_ex(
                            &data,
                            tower_tl,
                            &main_sources,
                            &route_obstacles,
                            &spur_occupied,
                            &spur_blocked,
                            &grid,
                            allow_ocean,
                            tower_temp_limit,
                            tap_stack,
                            tech.recipe_enabled("cryogenic-science-pack"),
                        )?;
                    }
                    if spur.is_empty() && !fallback_sources.is_empty() {
                        spur = plan_aquilo_booster_fuel_spur_ex(
                            &data,
                            tower_tl,
                            &fallback_sources,
                            &route_obstacles,
                            &spur_occupied,
                            &spur_blocked,
                            &grid,
                            allow_ocean,
                            tower_temp_limit,
                            tap_stack,
                            tech.recipe_enabled("cryogenic-science-pack"),
                        )?;
                    }
                    if !spur.is_empty() {
                        let mut relay_entities: Vec<Entity> = Vec::new();
                        if regions.late_expansion && use_periodic_lane {
                            let mut relay_occupied = iter_occupied.clone();
                            relay_occupied.extend(spur_occupied.iter().copied());
                            relay_occupied.extend(pipe_tiles.iter().copied());
                            for se in &spur {
                                relay_occupied.extend(se.tiles());
                            }
                            relay_entities = plan_aquilo_spur_relay_towers(
                                &data,
                                &spur,
                                "aquilo-booster-relay",
                                AQUILO_LATE_EAST_BELT_THERMOSTAT_C,
                                &relay_occupied,
                                &iter_blocked,
                                &reserved_lane_tiles,
                                &grid,
                                allow_ocean,
                            )?;
                        }
                        if let Some((rx, ry)) = power_reserve_tile {
                            if let Some(tap) = spur.first_mut() {
                                if tap.name == "burner-inserter"
                                    && tap.role == "aquilo-booster-fuel"
                                    && tap.gate.is_none()
                                {
                                    tap.gate = Some((rx, ry, "solid-fuel".into(), 20));
                                    tap.gate_cmp = Some("≥".into());
                                }
                            }
                        }
                        if chain_live_spurs
                            && !use_local_sf
                            && !tapped_upper_east
                            && tower_tl.0 >= regions.east_tower_x
                            && tower_tl.1 < regions.south_band_y
                        {
                            lower_east_count += 1;
                        }
                        let dst_bi = spur
                            .iter()
                            .find(|e| e.name == "burner-inserter" && e.gate.is_some())
                            .map(Entity::tile);
                        let mut this_spur_freezing: Vec<Vec<Tile>> = Vec::new();
                        for se in &spur {
                            let foot: Vec<Tile> = se.tiles().collect();
                            spur_occupied.extend(foot.iter().copied());
                            iter_occupied.extend(foot.iter().copied());
                            let is_terminal_dst = dst_bi.is_some_and(|bi| {
                                (se.x - bi.0).abs() + (se.y - bi.1).abs() == 1
                            });
                            if se.name == "transport-belt" && !is_terminal_dst {
                                fallback_sources.push(se.tile());
                                iter_chained_spurs.push(se.tile());
                                if tapped_local_sf {
                                    local_sf_chained.push(se.tile());
                                }
                                if tapped_south_east {
                                    south_east_chained.push(se.tile());
                                }
                                if tapped_upper_east {
                                    upper_east_chained.push(se.tile());
                                }
                                if chain_live_spurs && !tapped_upper_east && !tapped_south_east {
                                    main_sources.push(se.tile());
                                }
                            }
                            if entity_heating_kw(&se.name, &data) > 0.0
                                || se.name == "burner-inserter"
                            {
                                this_spur_freezing.push(foot.clone());
                                spur_freezing.push(foot.clone());
                                freezing.push(foot);
                            }
                            route_obstacles.push(se.clone());
                        }
                        build_entities.extend(spur);
                        if !relay_entities.is_empty() {
                            for e in &relay_entities {
                                iter_occupied.extend(e.tiles());
                                spur_occupied.extend(e.tiles());
                                route_obstacles.push(e.clone());
                                if e.name == HEATING_TOWER && e.w == 3 && e.h == 3 {
                                    let cond = heating_tower_conduction_tiles(e.x, e.y);
                                    heat_sources.extend(cond.iter().copied());
                                    heat_with_factory.extend(cond.iter().copied());
                                } else if e.name == "burner-inserter" {
                                    let foot: Vec<Tile> = e.tiles().collect();
                                    spur_freezing.push(foot.clone());
                                    freezing.push(foot);
                                }
                            }
                            build_entities.extend(relay_entities);
                        }
                        if inductive_spur_heat && !this_spur_freezing.is_empty() {
                            let (escort_pipes, _, _) = plan_aquilo_heat_pipes_with_bus(
                                &hot_sources,
                                &heat_with_factory,
                                &this_spur_freezing,
                                &spur_occupied,
                                &grid,
                                &iter_blocked,
                                allow_ocean,
                                bus_lane_origin,
                                &pad_apron,
                                !regions.late_expansion,
                            );
                            for pt in escort_pipes {
                                if heat_with_factory.insert(pt) {
                                    pipe_tiles.push(pt);
                                    spur_occupied.insert(pt);
                                    route_obstacles.push(Entity::new(HEAT_PIPE, pt.0, pt.1, 1, 1, N));
                                }
                            }
                            hot_sources.extend(heating_tower_conduction_tiles(tower_tl.0, tower_tl.1));
                        }
                    }
                }
                if !spur_freezing.is_empty() {
                    let (extra_pipes, extra_unheated, extra_disc) = plan_aquilo_heat_pipes_with_bus(
                        &heat_sources,
                        &heat_with_factory,
                        &spur_freezing,
                        &spur_occupied,
                        &grid,
                        &iter_blocked,
                        allow_ocean,
                        bus_lane_origin,
                        &pad_apron,
                        !regions.late_expansion,
                    );
                    pipe_tiles.extend(extra_pipes);
                    unheated += extra_unheated;
                    disconnected += extra_disc;
                }
            }
        }
        // If any freezing entity (such as the water-inlet pipe entering `heating_tower_power`)
        // sits inside `power_heat_keepout` and was left unheated, heat it with a 1-tile spur
        // from the isolated power loop while staying at least 1 tile clear of bus heat-pipes.
        if unheated > 0 && !power_tiles.is_empty() {
            let mut power_heat: HashSet<Tile> = all_existing_heat
                .iter()
                .copied()
                .filter(|t| power_tiles.contains(t))
                .collect();
            let bus_heat: HashSet<Tile> = existing_heat
                .iter()
                .copied()
                .chain(pipe_tiles.iter().copied())
                .collect();
            let mut spur_occ = iter_occupied.clone();
            spur_occ.extend(pipe_tiles.iter().copied());
            for foot in &freezing {
                let halo: HashSet<Tile> = foot
                    .iter()
                    .flat_map(|&(tx, ty)| {
                        (-1..=1).flat_map(move |dx| (-1..=1).map(move |dy| (tx + dx, ty + dy)))
                    })
                    .collect();
                if halo.iter().any(|t| bus_heat.contains(t) || power_heat.contains(t)) {
                    continue;
                }
                let spur = halo.iter().copied().find(|&t| {
                    !spur_occ.contains(&t)
                        && !blocked_extra.contains(&t)
                        && !bus_heat.contains(&t)
                        && !power_heat.contains(&t)
                        && matches!(grid.at(t), b'.' | b'R' | b'T' | b'M' | b'I')
                        && (grid.at(t) != b'I' || allow_ocean)
                        && [N, E, S, W].iter().any(|&d| power_heat.contains(&add(t, d, 1)))
                        && ![N, E, S, W].iter().any(|&d| bus_heat.contains(&add(t, d, 1)))
                });
                if let Some(t) = spur {
                    pipe_tiles.push(t);
                    power_heat.insert(t);
                    spur_occ.insert(t);
                    unheated = unheated.saturating_sub(1);
                }
            }
        }
        {
            let mut all_heat_for_bridge = existing_heat.clone();
            all_heat_for_bridge.extend(pipe_tiles.iter().copied());
            let bridges = bridge_aquilo_spur_belts(&data, &mut build_entities, &all_heat_for_bridge)?;
            for bt in bridges {
                if !pipe_tiles.contains(&bt) {
                    pipe_tiles.push(bt);
                }
            }
        }
        if !heat_only && !build_entities.is_empty() && regions.late_expansion {
            let mut lanes: Vec<AquiloLaneSpec> = Vec::new();
            if let Some(st) = ctx.bus_state(None).filter(|b| b.aquilo_heat) {
                let arms: HashSet<Tile> = build_entities
                    .iter()
                    .filter(|e| e.name == "burner-inserter")
                    .flat_map(|e| e.tiles().collect::<Vec<_>>())
                    .collect();
                for ln in st.lanes.iter().filter(|l| l.item == "solid-fuel") {
                    let y = st.geom().lane_row(ln.index);
                    let mut tiles: Vec<Tile> = Vec::new();
                    for e in entities.iter().chain(build_entities.iter()) {
                        if e.y == y
                            && e.x >= ln.fc
                            && (data.belts.contains_key(&e.name)
                                || data.undergrounds.contains_key(&e.name)
                                || e.name.ends_with("splitter"))
                        {
                            for t in e.tiles() {
                                if t.1 == y {
                                    tiles.push(t);
                                }
                            }
                        }
                    }
                    let mut new_towers: Vec<(Tile, Tile)> = Vec::new();
                    for e in build_entities.iter().filter(|e| e.name == HEATING_TOWER && e.w == 3 && e.h == 3) {
                        let cx = e.x + 1;
                        let cy = e.y + 1;
                        if cy == y - 3 && arms.contains(&(cx, y - 1)) {
                            new_towers.push(((cx, cy), (cx, y - 1)));
                        } else if cy == y + 3 && arms.contains(&(cx, y + 1)) {
                            new_towers.push(((cx, cy), (cx, y + 1)));
                        }
                    }
                    tiles.sort_unstable();
                    tiles.dedup();
                    new_towers.sort_unstable();
                    if !new_towers.is_empty() && !tiles.is_empty() {
                        let feed_x = ln.fc.min(tiles[0].0);
                        let end_x = tiles.iter().map(|t| t.0).max().unwrap_or(feed_x);
                        lanes.push(AquiloLaneSpec { y, feed_x, end_x, tiles, new_towers });
                    }
                }
            }
            if !lanes.is_empty() {
                let mut occupied_all: HashSet<Tile> = HashSet::new();
                for e in entities.iter().chain(build_entities.iter()) {
                    if e.name == HEAT_PIPE {
                        continue;
                    }
                    for t in e.tiles() {
                        occupied_all.insert(t);
                    }
                }
                let mut existing_pipes: HashSet<Tile> = entities
                    .iter()
                    .filter(|e| e.name == HEAT_PIPE)
                    .flat_map(|e| e.tiles().collect::<Vec<_>>())
                    .collect();
                existing_pipes.extend(pipe_tiles.iter().copied());
                let base_sources: Vec<(Tile, i64)> = entities
                    .iter()
                    .filter(|e| e.name == HEATING_TOWER && e.w == 3 && e.h == 3)
                    .filter(|e| !e.tiles().any(|t| power_tiles.contains(&t)))
                    .map(|e| ((e.x + 1, e.y + 1), 100))
                    .collect();
                let mut new_lane_pipes: BTreeSet<Tile> = BTreeSet::new();
                let lane_blocked: HashSet<Tile> = iter_blocked.clone();
                let extra_tower_centers: Vec<Tile> = build_entities
                    .iter()
                    .filter(|e| e.name == HEATING_TOWER && e.w == 3 && e.h == 3)
                    .map(|e| (e.x + 1, e.y + 1))
                    .collect();
                let extra_freezing_feet: Vec<Vec<Tile>> = build_entities
                    .iter()
                    .filter(|e| {
                        entity_heating_kw(&e.name, &data) > 0.0 || e.name == "electric-furnace"
                    })
                    .flat_map(|e| {
                        let tiles: Vec<Tile> = e.tiles().collect();
                        let mut feet = Vec::new();
                        if tiles.len() > 6 {
                            feet.push(tiles);
                        } else {
                            for t in tiles {
                                feet.push(vec![t]);
                            }
                        }
                        feet
                    })
                    .collect();
                let lane_centers: HashSet<Tile> = lanes
                    .iter()
                    .flat_map(|l| l.new_towers.iter().map(|&(c, _)| c))
                    .collect();
                let belt_tiles: HashSet<Tile> = entities
                    .iter()
                    .chain(build_entities.iter())
                    .filter(|e| {
                        data.belts.contains_key(&e.name)
                            || data.undergrounds.contains_key(&e.name)
                            || e.name.ends_with("splitter")
                    })
                    .flat_map(|e| e.tiles().collect::<Vec<_>>())
                    .collect();
                let extra_tower_fuels: Vec<AquiloExtraTowerFuel> = build_entities
                    .iter()
                    .filter(|e| e.name == HEATING_TOWER && e.w == 3 && e.h == 3)
                    .filter_map(|e| {
                        let center = (e.x + 1, e.y + 1);
                        if lane_centers.contains(&center)
                            || !e.role.starts_with("aquilo-booster")
                        {
                            return None;
                        }
                        let mut arm: Option<Tile> = None;
                        let mut pickups: Vec<Tile> = Vec::new();
                        for a in build_entities.iter().filter(|x| {
                            x.name == "burner-inserter" && x.role == "aquilo-booster-fuel"
                        }) {
                            if (a.x - (e.x + 1)).abs() > 2 || (a.y - (e.y + 1)).abs() > 2 {
                                continue;
                            }
                            let dv = dirv(a.d);
                            let pick = (a.x + dv.0, a.y + dv.1);
                            if belt_tiles.contains(&pick) {
                                arm.get_or_insert((a.x, a.y));
                                if !pickups.contains(&pick) {
                                    pickups.push(pick);
                                }
                            }
                        }
                        arm.map(|arm| AquiloExtraTowerFuel { center, arm, pickups })
                    })
                    .collect();
                let issues = ensure_aquilo_lane_fuse(
                    &grid,
                    allow_ocean,
                    &occupied_all,
                    &lane_blocked,
                    &existing_pipes,
                    &mut new_lane_pipes,
                    &lanes,
                    &base_sources,
                    true,
                    &extra_tower_centers,
                    &extra_freezing_feet,
                    &extra_tower_fuels,
                );
                if !issues.is_empty() {
                    crate::log_warn!(
                        "fai.fluid",
                        "Aquilo 固体燃料总线冷启动检查未通过（plan {}）：{:?}",
                        plan.id,
                        issues
                    );
                }
                for t in new_lane_pipes {
                    if !pipe_tiles.contains(&t) {
                        pipe_tiles.push(t);
                    }
                }
            }
        }
        if pipe_tiles.is_empty() && build_entities.is_empty() {
            return Ok(json!({
                "ok": true,
                "heat_pipes": 0,
                "boosters": booster_count,
                "unheated": unheated,
                "disconnected": disconnected,
            }));
        }
        let pipes: Vec<Entity> = pipe_tiles
            .iter()
            .map(|&(x, y)| make(&data, HEAT_PIPE, x, y, N).map(|e| e.role("heat")))
            .collect::<Result<Vec<_>>>()?;
        let pipe_count = pipes.len();
        build_entities.extend(pipes);
        let specs = ctx.to_specs(&build_entities);
        let mut pre = ctx.bridge().call(
            "check_placement",
            json!({"entities": specs, "mode": mode, "surface": surface}),
        )?;
        let mut conflicts = pre.list_of("conflicts").to_vec();
        let mut pf = pre["preflight"]["conflict"].as_i64().unwrap_or(0);
        if mode == "instant"
            && (pf > 0 || !conflicts.is_empty())
            && pre["preflight"]["self_block"].as_i64().unwrap_or(0) == 0
            && pre["preflight"]["player_block"].as_i64().unwrap_or(0) == 0
            && conflicts
                .iter()
                .all(|row| matches!(row["reason"].as_str(), Some("meltable" | "water")))
        {
            let mut to_pave = BTreeMap::new();
            for tile in build_entities.iter().flat_map(Entity::tiles) {
                let ch = grid.at_char(tile);
                if is_meltable_char(ch) || matches!(ch, 'T' | 'R') {
                    to_pave.insert(tile, 'M');
                } else if allow_ocean && is_liquid_char(ch) {
                    to_pave.insert(tile, ch);
                }
            }
            let max_pave = FILL_MAX * 6;
            if !to_pave.is_empty() && to_pave.len() as i64 <= max_pave {
                let mut batches: Vec<BTreeMap<Tile, char>> = Vec::new();
                let mut cur = BTreeMap::new();
                for (&tile, &ch) in &to_pave {
                    cur.insert(tile, ch);
                    if cur.len() >= FILL_MAX as usize {
                        batches.push(std::mem::take(&mut cur));
                    }
                }
                if !cur.is_empty() {
                    batches.push(cur);
                }
                let mut plans = Vec::with_capacity(batches.len());
                let mut all_enabled = true;
                for batch in &batches {
                    let tplan = planet_terrain_plan(&surface, batch, &[], CONCRETE_ITEM, false)?;
                    if !tplan["bom"]
                        .as_object()
                        .is_some_and(|bom| bom.keys().all(|item| tech.recipe_enabled(item)))
                    {
                        all_enabled = false;
                        break;
                    }
                    plans.push(tplan);
                }
                if all_enabled {
                    let agent = ctx.settings().agent_id;
                    for (bidx, tplan) in plans.iter().enumerate() {
                        for stage in tplan.list_of("stages") {
                            let mut payload = stage.clone();
                            payload["mode"] = json!("instant");
                            payload["surface"] = json!(surface);
                            payload["agent"] = json!(agent);
                            let req_id = if plans.len() > 1 {
                                format!("{label}:ground:{bidx}")
                            } else {
                                format!("{label}:ground")
                            };
                            payload["request_id"] = json!(req_id);
                            ctx.bridge().call("terraform", payload)?;
                        }
                    }
                    pre = ctx.bridge().call(
                        "check_placement",
                        json!({"entities": specs, "mode": mode, "surface": surface}),
                    )?;
                    conflicts = pre.list_of("conflicts").to_vec();
                    pf = pre["preflight"]["conflict"].as_i64().unwrap_or(0);
                }
            }
        }
        if pf == 0 && conflicts.is_empty() {
            let sub = ctx.bridge().call(
                "build",
                json!({"entities": specs, "mode": mode, "label": label, "atomic": true, "surface": surface}),
            )?;
            if sub["accepted"] != true {
                return Ok(json!({
                    "ok": false,
                    "reason": format!("Aquilo 热管网施工被拒绝：{}", sub.get("reason").unwrap_or(&sub)),
                }));
            }
            let job = sub["job"].as_i64();
            if let Some(j) = job {
                plan.steps[index].job = Some(j);
                plan.steps[index].jobs = vec![j];
            }
            if let Some(store) = &ctx.store {
                let mut tx = WorldTransaction::new(label.clone());
                let (outpost_ents, main_ents): (Vec<Entity>, Vec<Entity>) = build_entities
                    .iter()
                    .cloned()
                    .partition(|e| e.role.starts_with("aquilo-outpost"));
                tx.upsert_assets = entities_to_asset_records(
                    &entlikes(&main_ents),
                    "ai",
                    &ctx.active_district_id(),
                    &label,
                    &label,
                    false,
                );
                if !outpost_ents.is_empty() {
                    let outpost_label = format!("{label}:outpost");
                    tx.upsert_assets.extend(entities_to_asset_records(
                        &entlikes(&outpost_ents),
                        "ai",
                        &ctx.active_district_id(),
                        &outpost_label,
                        &outpost_label,
                        false,
                    ));
                }
                store.commit(&tx, Some(&surface))?;
            }
            return Ok(json!({
                "ok": true,
                "job": job,
                "boosters": booster_count,
                "heat_pipes": pipe_count,
                "unheated": unheated,
                "disconnected": disconnected,
            }));
        }
        for row in &conflicts {
            if let (Some(fx), Some(fy)) = (row["x"].as_f64(), row["y"].as_f64()) {
                blocked_extra.insert((fx.floor() as i64, fy.floor() as i64));
            }
        }
        last_reason = format!("Aquilo 热管预检冲突 {} 处：{:?}", pf.max(conflicts.len() as i64), conflicts.iter().take(3).collect::<Vec<_>>());
    }
    Ok(json!({"ok": false, "reason": last_reason}))
}


#[derive(Clone, Debug)]
struct AquiloLaneSpec {
    y: i64,
    feed_x: i64,
    end_x: i64,
    tiles: Vec<Tile>,
    new_towers: Vec<(Tile, Tile)>, // (center, arm tile), sorted west -> east
}

#[derive(Clone, Debug)]
struct AquiloExtraTowerFuel {
    center: Tile,
    arm: Tile,
    pickups: Vec<Tile>,
}

fn aquilo_pipe_temp_map(
    pipes: &HashSet<Tile>,
    sources: &[(Tile, i64)],
    decay: i64,
) -> HashMap<Tile, i64> {
    let mut best: HashMap<Tile, i64> = HashMap::new();
    let mut heap: BinaryHeap<(i64, Tile)> = BinaryHeap::new();
    for &((cx, cy), temp) in sources {
        for p in [(cx, cy - 2), (cx + 2, cy), (cx, cy + 2), (cx - 2, cy)] {
            if pipes.contains(&p) {
                let v = temp - decay;
                if v > best.get(&p).copied().unwrap_or(i64::MIN / 4) {
                    best.insert(p, v);
                    heap.push((v, p));
                }
            }
        }
    }
    while let Some((v, p)) = heap.pop() {
        if best.get(&p).copied().unwrap_or(i64::MIN / 4) != v {
            continue;
        }
        for nb in [(p.0 + 1, p.1), (p.0 - 1, p.1), (p.0, p.1 + 1), (p.0, p.1 - 1)] {
            if pipes.contains(&nb) {
                let nv = v - decay;
                if nv > best.get(&nb).copied().unwrap_or(i64::MIN / 4) {
                    best.insert(nb, nv);
                    heap.push((nv, nb));
                }
            }
        }
    }
    best
}

fn aquilo_tile_temp(map: &HashMap<Tile, i64>, t: Tile) -> i64 {
    let mut m = -9999;
    for dx in -1..=1 {
        for dy in -1..=1 {
            if let Some(&v) = map.get(&(t.0 + dx, t.1 + dy)) {
                if v > m {
                    m = v;
                }
            }
        }
    }
    m
}

/// Sequential cold-start fuse check for one solid-fuel bus lane.
/// tower k may ignite only if every lane belt tile from the lane feed to tower k and
/// tower k's burner-arm tile are above 30 C using only the already-burning towers
/// (earlier stages + towers 1..k-1). Tower 1 may bootstrap itself from starter chest fuel,
/// so it must sit within 10 tiles of the lane feed; its own lane segment is checked after
/// it is lit (before tower 2 ignites).
struct LaneFuseFront {
    errors: Vec<String>,
    cold_targets: Vec<Tile>,
    hot_pipes: HashSet<Tile>,
}

fn aquilo_lane_fuse_front(
    pipes: &HashSet<Tile>,
    base_sources: &[(Tile, i64)],
    lane_towers: &[(Tile, Tile)],
    lane_tiles: &[Tile],
    feed_x: i64,
    end_x: i64,
    require_first_near_feed: bool,
    decay: i64,
) -> LaneFuseFront {
    let mut errors = Vec::new();
    let mut active = base_sources.to_vec();
    let mut last_cx = feed_x;
    for (idx, &(center, arm)) in lane_towers.iter().enumerate() {
        let cx = center.0;
        if idx == 0 && require_first_near_feed && (cx - feed_x).abs() > 10 {
            errors.push(format!(
                "first lane tower x={cx} is {} tiles from lane feed x={feed_x} (max 10)",
                (cx - feed_x).abs()
            ));
            return LaneFuseFront { errors, cold_targets: Vec::new(), hot_pipes: HashSet::new() };
        }
        let skip_bootstrap = idx == 0 && require_first_near_feed;
        if !skip_bootstrap {
            let map = aquilo_pipe_temp_map(pipes, &active, decay);
            let mut cold: Vec<Tile> = Vec::new();
            let mut cold_desc: Vec<(i64, i64)> = Vec::new();
            for &(lx, ly) in lane_tiles {
                if lx >= feed_x && lx <= cx {
                    let t = aquilo_tile_temp(&map, (lx, ly));
                    if t < AQUILO_THAW_C {
                        cold.push((lx, ly));
                        cold_desc.push((lx, t));
                        if cold_desc.len() >= 6 {
                            break;
                        }
                    }
                }
            }
            let arm_t = aquilo_tile_temp(&map, arm);
            if arm_t < AQUILO_THAW_C {
                cold.push(arm);
            }
            if !cold.is_empty() {
                if !cold_desc.is_empty() {
                    errors.push(format!("tower x={cx} cold lane tiles before it: {cold_desc:?}"));
                }
                if arm_t < AQUILO_THAW_C {
                    errors.push(format!("tower x={cx} arm tile {arm:?} temp {arm_t} < {AQUILO_THAW_C}"));
                }
                let hot_pipes: HashSet<Tile> = map
                    .iter()
                    .filter(|(_, &v)| v >= AQUILO_THAW_C)
                    .map(|(&p, _)| p)
                    .collect();
                return LaneFuseFront { errors, cold_targets: cold, hot_pipes };
            }
        }
        active.push((center, AQUILO_TOWER_SOURCE_C));
        last_cx = cx;
    }
    let map = aquilo_pipe_temp_map(pipes, &active, decay);
    let mut cold: Vec<Tile> = Vec::new();
    let mut cold_desc: Vec<(i64, i64)> = Vec::new();
    for &(lx, ly) in lane_tiles {
        if lx > last_cx && lx <= end_x {
            let t = aquilo_tile_temp(&map, (lx, ly));
            if t < AQUILO_THAW_C {
                cold.push((lx, ly));
                cold_desc.push((lx, t));
                if cold_desc.len() >= 6 {
                    break;
                }
            }
        }
    }
    if !cold.is_empty() {
        errors.push(format!(
            "lane tail east of last burning tower x={last_cx} stays cold: {cold_desc:?}"
        ));
        let hot_pipes: HashSet<Tile> = map
            .iter()
            .filter(|(_, &v)| v >= AQUILO_THAW_C)
            .map(|(&p, _)| p)
            .collect();
        return LaneFuseFront { errors, cold_targets: cold, hot_pipes };
    }
    LaneFuseFront { errors, cold_targets: Vec::new(), hot_pipes: HashSet::new() }
}

pub(crate) fn aquilo_lane_fuse_issues(
    pipes: &HashSet<Tile>,
    base_sources: &[(Tile, i64)],
    lane_towers: &[(Tile, Tile)],
    lane_tiles: &[Tile],
    feed_x: i64,
    end_x: i64,
    require_first_near_feed: bool,
) -> Vec<String> {
    aquilo_lane_fuse_front(
        pipes,
        base_sources,
        lane_towers,
        lane_tiles,
        feed_x,
        end_x,
        require_first_near_feed,
        AQUILO_LIVE_HOP_DECAY_C,
    )
    .errors
}

fn aquilo_lane_land_ok(grid: &Grid, allow_ocean: bool, t: Tile) -> bool {
    match grid.at(t) {
        b'.' | b'R' | b'T' | b'M' => true,
        b'I' => allow_ocean,
        _ => false,
    }
}

fn aquilo_lane_connect_pipes(
    grid: &Grid,
    allow_ocean: bool,
    occupied: &HashSet<Tile>,
    blocked: &HashSet<Tile>,
    pipes: &mut HashSet<Tile>,
    new_pipes: &mut BTreeSet<Tile>,
    relevant: &HashSet<Tile>,
) {
    for _round in 0..64 {
        let mut comp_of: HashMap<Tile, usize> = HashMap::new();
        let mut comps: Vec<Vec<Tile>> = Vec::new();
        let mut world: Vec<Tile> = pipes.iter().copied().collect();
        world.sort_unstable();
        for &p in &world {
            if comp_of.contains_key(&p) {
                continue;
            }
            let cid = comps.len();
            let mut members = Vec::new();
            let mut q = VecDeque::new();
            comp_of.insert(p, cid);
            q.push_back(p);
            while let Some(c) = q.pop_front() {
                members.push(c);
                for nb in [(c.0 + 1, c.1), (c.0 - 1, c.1), (c.0, c.1 + 1), (c.0, c.1 - 1)] {
                    if pipes.contains(&nb) && !comp_of.contains_key(&nb) {
                        comp_of.insert(nb, cid);
                        q.push_back(nb);
                    }
                }
            }
            comps.push(members);
        }
        let mut rel_counts: HashMap<usize, usize> = HashMap::new();
        for r in relevant {
            if let Some(&cid) = comp_of.get(r) {
                *rel_counts.entry(cid).or_default() += 1;
            }
        }
        if rel_counts.len() <= 1 {
            break;
        }
        let main_cid = *rel_counts.iter().max_by_key(|(_, &n)| n).unwrap().0;
        let main_pipes: HashSet<Tile> = comps[main_cid].iter().copied().collect();
        let other_rel: HashSet<usize> = rel_counts
            .keys()
            .copied()
            .filter(|&cid| cid != main_cid)
            .collect();
        let mut visited: HashSet<Tile> = main_pipes.clone();
        let mut prev: HashMap<Tile, Tile> = HashMap::new();
        let mut q: VecDeque<Tile> = comps[main_cid].iter().copied().collect();
        let mut hit_prev: Option<Tile> = None;
        let mut expanded = 0usize;
        'bfs: while let Some(cur) = q.pop_front() {
            expanded += 1;
            if expanded > 200_000 {
                break;
            }
            for nb in [(cur.0 + 1, cur.1), (cur.0 - 1, cur.1), (cur.0, cur.1 + 1), (cur.0, cur.1 - 1)] {
                if pipes.contains(&nb) {
                    if let Some(&cid) = comp_of.get(&nb) {
                        if other_rel.contains(&cid) {
                            hit_prev = Some(cur);
                            break 'bfs;
                        }
                    }
                    continue;
                }
                if visited.contains(&nb)
                    || occupied.contains(&nb)
                    || blocked.contains(&nb)
                    || !aquilo_lane_land_ok(grid, allow_ocean, nb)
                {
                    continue;
                }
                visited.insert(nb);
                prev.insert(nb, cur);
                q.push_back(nb);
            }
        }
        let Some(mut cur) = hit_prev else {
            break;
        };
        let mut path = Vec::new();
        while !main_pipes.contains(&cur) {
            if path.len() > 512 {
                break;
            }
            path.push(cur);
            match prev.get(&cur) {
                Some(&p) => cur = p,
                None => break,
            }
        }
        if path.is_empty() {
            break;
        }
        let mut added = false;
        for t in path {
            if occupied.contains(&t) || blocked.contains(&t) || !aquilo_lane_land_ok(grid, allow_ocean, t) {
                continue;
            }
            if pipes.insert(t) {
                new_pipes.insert(t);
                added = true;
            }
        }
        if !added {
            break;
        }
    }
}

fn aquilo_add_pipe_path_to_halo(
    pipes: &mut HashSet<Tile>,
    new_pipes: &mut BTreeSet<Tile>,
    occupied: &HashSet<Tile>,
    blocked: &HashSet<Tile>,
    grid: &Grid,
    allow_ocean: bool,
    temp_map: &HashMap<Tile, i64>,
    target: Tile,
    decay: i64,
    min_tile: i64,
) -> bool {
    let is_free = |t: Tile, pipes: &HashSet<Tile>| -> bool {
        !pipes.contains(&t)
            && !occupied.contains(&t)
            && !blocked.contains(&t)
            && aquilo_lane_land_ok(grid, allow_ocean, t)
    };
    let in_halo = |t: Tile| (t.0 - target.0).abs() <= 1 && (t.1 - target.1).abs() <= 1;
    let touches_halo_pipe = |t: Tile, pipes: &HashSet<Tile>| {
        [(t.0 + 1, t.1), (t.0 - 1, t.1), (t.0, t.1 + 1), (t.0, t.1 - 1)]
            .iter()
            .any(|&nb| in_halo(nb) && pipes.contains(&nb))
    };
    let mut best_free: HashMap<Tile, i64> = HashMap::new();
    let mut prev: HashMap<Tile, Tile> = HashMap::new();
    let mut heap: BinaryHeap<(i64, Tile)> = BinaryHeap::new();
    for (&p, &v) in temp_map.iter() {
        if v < min_tile + decay {
            continue;
        }
        for nb in [(p.0 + 1, p.1), (p.0 - 1, p.1), (p.0, p.1 + 1), (p.0, p.1 - 1)] {
            if !is_free(nb, pipes) {
                continue;
            }
            let nv = v - decay;
            if nv >= min_tile && nv > best_free.get(&nb).copied().unwrap_or(i64::MIN / 4) {
                best_free.insert(nb, nv);
                prev.insert(nb, p);
                heap.push((nv, nb));
            }
        }
    }
    while let Some((v, cur)) = heap.pop() {
        if best_free.get(&cur).copied() != Some(v) {
            continue;
        }
        if in_halo(cur) || touches_halo_pipe(cur, pipes) {
            let mut path = Vec::new();
            let mut x = cur;
            while !pipes.contains(&x) && path.len() < 256 {
                path.push(x);
                match prev.get(&x) {
                    Some(&p) => x = p,
                    None => break,
                }
            }
            for p in path {
                if pipes.insert(p) {
                    new_pipes.insert(p);
                }
            }
            return true;
        }
        if v < min_tile + decay {
            continue;
        }
        for nb in [(cur.0 + 1, cur.1), (cur.0 - 1, cur.1), (cur.0, cur.1 + 1), (cur.0, cur.1 - 1)] {
            if !is_free(nb, pipes) {
                continue;
            }
            let nv = v - decay;
            if nv >= min_tile && nv > best_free.get(&nb).copied().unwrap_or(i64::MIN / 4) {
                best_free.insert(nb, nv);
                prev.insert(nb, cur);
                heap.push((nv, nb));
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn ensure_aquilo_lane_fuse(
    grid: &Grid,
    allow_ocean: bool,
    occupied: &HashSet<Tile>,
    blocked: &HashSet<Tile>,
    existing_pipes: &HashSet<Tile>,
    new_pipes: &mut BTreeSet<Tile>,
    lanes: &[AquiloLaneSpec],
    base_sources: &[(Tile, i64)],
    require_first_near_feed: bool,
    extra_tower_centers: &[Tile],
    extra_freezing_feet: &[Vec<Tile>],
    extra_tower_fuels: &[AquiloExtraTowerFuel],
) -> Vec<String> {
    let mut pipes: HashSet<Tile> = existing_pipes.clone();
    pipes.extend(new_pipes.iter().copied());
    let mut issues: Vec<String> = Vec::new();
    for lane in lanes {
        if lane.new_towers.is_empty() {
            continue;
        }
        let mut relevant: HashSet<Tile> = HashSet::new();
        for &(cx, cy) in &lane.new_towers {
            let _ = (cx, cy);
        }
        // Force a heat-pipe port on the east/west (and north if free) side of every new
        // lane tower so the tower actually injects heat into the lane backbone.
        for &((cx, cy), _arm) in &lane.new_towers {
            let ports = [(cx, cy - 2), (cx + 2, cy), (cx, cy + 2), (cx - 2, cy)];
            let mut grown = 0usize;
            for p in ports {
                if p == (cx, lane.y - 1) || p == (cx, lane.y + 1) {
                    continue; // burner arm occupies the lane-facing port
                }
                if occupied.contains(&p) || blocked.contains(&p) || !aquilo_lane_land_ok(grid, allow_ocean, p) {
                    if pipes.contains(&p) {
                        relevant.insert(p);
                        grown += 1;
                    }
                    continue;
                }
                if !pipes.contains(&p) {
                    pipes.insert(p);
                    new_pipes.insert(p);
                }
                relevant.insert(p);
                grown += 1;
                if grown >= 2 {
                    break;
                }
            }
        }
        let mut needed: Vec<Tile> = lane.tiles.clone();
        for &(_, arm) in &lane.new_towers {
            needed.push(arm);
        }
        for t in needed {
            let mut near: Vec<Tile> = Vec::new();
            for dx in -1..=1 {
                for dy in -1..=1 {
                    let p = (t.0 + dx, t.1 + dy);
                    if pipes.contains(&p) {
                        near.push(p);
                    }
                }
            }
            if !near.is_empty() {
                relevant.extend(near);
                continue;
            }
            // No adjacent pipe at all: add one on free ground in the 3x3 halo.
            let mut cands: Vec<Tile> = Vec::new();
            for dx in -1..=1 {
                for dy in -1..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let p = (t.0 + dx, t.1 + dy);
                    if !occupied.contains(&p)
                        && !blocked.contains(&p)
                        && aquilo_lane_land_ok(grid, allow_ocean, p)
                    {
                        cands.push(p);
                    }
                }
            }
            cands.sort_by_key(|p| ((p.0 - t.0).abs() + (p.1 - t.1).abs(), p.1, p.0));
            if let Some(p) = cands.into_iter().next() {
                pipes.insert(p);
                new_pipes.insert(p);
                relevant.insert(p);
            }
        }
        aquilo_lane_connect_pipes(
            grid,
            allow_ocean,
            occupied,
            blocked,
            &mut pipes,
            new_pipes,
            &relevant,
        );
        // Short-hop fuse repair: adding a nearby free pipe tile (or short free path)
        // next to a cold lane tile/arm keeps the temperature gradient below 1 C/tile
        // instead of relying on a long detour around a tower footprint or arm.
        for _repair in 0..64 {
            let front = aquilo_lane_fuse_front(
                &pipes,
                base_sources,
                &lane.new_towers,
                &lane.tiles,
                lane.feed_x,
                lane.end_x,
                require_first_near_feed,
                AQUILO_LIVE_HOP_DECAY_C,
            );
            if front.errors.is_empty() {
                break;
            }
            if front.cold_targets.is_empty() || front.hot_pipes.is_empty() {
                issues.append(&mut front.errors.clone());
                break;
            }
            let mut added = None;
            'targets: for &t in front.cold_targets.iter().take(4) {
                let mut cands: Vec<Tile> = Vec::new();
                for dx in -1..=1 {
                    for dy in -1..=1 {
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        let p = (t.0 + dx, t.1 + dy);
                        if pipes.contains(&p)
                            || occupied.contains(&p)
                            || blocked.contains(&p)
                            || !aquilo_lane_land_ok(grid, allow_ocean, p)
                        {
                            continue;
                        }
                        if [(p.0 + 1, p.1), (p.0 - 1, p.1), (p.0, p.1 + 1), (p.0, p.1 - 1)]
                            .iter()
                            .any(|nb| front.hot_pipes.contains(nb))
                        {
                            cands.push(p);
                        }
                    }
                }
                cands.sort_by_key(|p| ((p.0 - t.0).abs() + (p.1 - t.1).abs(), p.1, p.0));
                if let Some(p) = cands.into_iter().next() {
                    pipes.insert(p);
                    new_pipes.insert(p);
                    added = Some(p);
                    break 'targets;
                }
            }
            if added.is_none() {
                // Multi-source BFS from currently warm pipes to the 3x3 halo of the
                // first cold target, laying only free tiles.
                let t = front.cold_targets[0];
                let mut visited: HashSet<Tile> = front.hot_pipes.clone();
                let mut prev: HashMap<Tile, Tile> = HashMap::new();
                let mut q: VecDeque<Tile> = front.hot_pipes.iter().copied().collect();
                let mut hit: Option<Tile> = None;
                let mut expanded = 0usize;
                'bfs2: while let Some(cur) = q.pop_front() {
                    expanded += 1;
                    if expanded > 80_000 {
                        break;
                    }
                    if (cur.0 - t.0).abs() <= 1 && (cur.1 - t.1).abs() <= 1 && !front.hot_pipes.contains(&cur) {
                        hit = Some(cur);
                        break;
                    }
                    for nb in [(cur.0 + 1, cur.1), (cur.0 - 1, cur.1), (cur.0, cur.1 + 1), (cur.0, cur.1 - 1)] {
                        if visited.contains(&nb)
                            || pipes.contains(&nb)
                            || occupied.contains(&nb)
                            || blocked.contains(&nb)
                            || !aquilo_lane_land_ok(grid, allow_ocean, nb)
                        {
                            continue;
                        }
                        visited.insert(nb);
                        prev.insert(nb, cur);
                        q.push_back(nb);
                    }
                    let _ = &mut expanded;
                    if hit.is_some() {
                        break 'bfs2;
                    }
                }
                if let Some(tile) = hit {
                    let mut cur = tile;
                    let mut path = Vec::new();
                    while !front.hot_pipes.contains(&cur) {
                        if path.len() > 128 {
                            break;
                        }
                        path.push(cur);
                        match prev.get(&cur) {
                            Some(&p) => cur = p,
                            None => break,
                        }
                    }
                    for p in path {
                        if !occupied.contains(&p)
                            && !blocked.contains(&p)
                            && aquilo_lane_land_ok(grid, allow_ocean, p)
                            && pipes.insert(p)
                        {
                            new_pipes.insert(p);
                            added = Some(p);
                        }
                    }
                }
            }
            if added.is_none() {
                issues.append(&mut front.errors.clone());
                break;
            }
        }
    }
    // Generic coverage/port pass for every new tower and freezing belt/building in
    // this heat step (e.g. spur belts wrapped around a tower's north/south side).
    // Add a free heat-pipe in the entity halo when none exists, force a pipe on each
    // free tower port, then bridge all these pieces into the same hot pipe network.
    let mut extra_relevant: HashSet<Tile> = HashSet::new();
    for &(cx, cy) in extra_tower_centers {
        for p in [(cx, cy - 2), (cx + 2, cy), (cx, cy + 2), (cx - 2, cy)] {
            if occupied.contains(&p) || blocked.contains(&p) || !aquilo_lane_land_ok(grid, allow_ocean, p) {
                if pipes.contains(&p) {
                    extra_relevant.insert(p);
                }
                continue;
            }
            if !pipes.contains(&p) {
                pipes.insert(p);
                new_pipes.insert(p);
            }
            extra_relevant.insert(p);
        }
    }
    for foot in extra_freezing_feet {
        let mut near: Vec<Tile> = Vec::new();
        for &t in foot {
            for dx in -1..=1 {
                for dy in -1..=1 {
                    let p = (t.0 + dx, t.1 + dy);
                    if pipes.contains(&p) {
                        near.push(p);
                    }
                }
            }
        }
        if !near.is_empty() {
            extra_relevant.extend(near);
            continue;
        }
        let mut cands: Vec<Tile> = Vec::new();
        for &t in foot {
            for dx in -1..=1 {
                for dy in -1..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let p = (t.0 + dx, t.1 + dy);
                    if !pipes.contains(&p)
                        && !occupied.contains(&p)
                        && !blocked.contains(&p)
                        && aquilo_lane_land_ok(grid, allow_ocean, p)
                    {
                        cands.push(p);
                    }
                }
            }
        }
        cands.sort_by_key(|p| (p.1, p.0));
        cands.dedup();
        if let Some(p) = cands.into_iter().next() {
            pipes.insert(p);
            new_pipes.insert(p);
            extra_relevant.insert(p);
        }
    }
    if !extra_relevant.is_empty() {
        aquilo_lane_connect_pipes(
            grid,
            allow_ocean,
            occupied,
            blocked,
            &mut pipes,
            new_pipes,
            &extra_relevant,
        );
    }
    // Short-hop coverage repair for every new freezing entity tile (e.g. spur belts
    // wrapped tight around a tower where the nearest existing pipe is a long pipe-graph
    // detour away even though a 1-3 tile free-ground bridge exists).
    let mut all_sources: Vec<(Tile, i64)> = base_sources.to_vec();
    for &c in extra_tower_centers {
        all_sources.push((c, AQUILO_TOWER_SOURCE_C));
    }
    for _repair in 0..192 {
        let map = aquilo_pipe_temp_map(&pipes, &all_sources, 2);
        let mut cold: Vec<Tile> = Vec::new();
        for foot in extra_freezing_feet {
            for &t in foot {
                if aquilo_tile_temp(&map, t) < AQUILO_THAW_C {
                    cold.push(t);
                    if cold.len() >= 8 {
                        break;
                    }
                }
            }
            if cold.len() >= 8 {
                break;
            }
        }
        if cold.is_empty() {
            break;
        }
        let mut added = false;
        for &t in &cold {
            if aquilo_add_pipe_path_to_halo(
                &mut pipes,
                new_pipes,
                occupied,
                blocked,
                grid,
                allow_ocean,
                &map,
                t,
                2,
                32,
            ) {
                added = true;
                break;
            }
        }
        if !added {
            break;
        }
    }
    // Causal ignition wavefront for every new tower in this heat step: lane towers
    // (fed directly from a solid-fuel lane) and spur-fed towers (arm + pickup belt
    // tiles). An unlit tower is NEVER treated as a heat source: a tower joins `active`
    // only after its own fuel arm, pickups and connecting lane tiles are >=32 C at the
    // live 2 C/pipe-hop decay from already-burning towers. The first lane tower within
    // 10 tiles of the lane feed is the sole bootstrap (it owns ample starter RF).
    {
        struct FuseEvent {
            center: Tile,
            targets: Vec<Tile>,
            bootstrap: bool,
        }
        let mut events: Vec<FuseEvent> = Vec::new();
        for lane in lanes {
            for (idx, &(center, arm)) in lane.new_towers.iter().enumerate() {
                let mut targets = vec![arm];
                if (arm.1 - lane.y).abs() == 1 {
                    targets.push((arm.0, lane.y));
                }
                let bootstrap = idx == 0
                    && require_first_near_feed
                    && (center.0 - lane.feed_x).abs() <= 10;
                events.push(FuseEvent { center, targets, bootstrap });
            }
        }
        let mut ordered = extra_tower_fuels.to_vec();
        ordered.sort_by_key(|t| (t.center.0, t.center.1));
        for t in &ordered {
            let mut targets: Vec<Tile> = vec![t.arm];
            targets.extend(t.pickups.iter().copied());
            events.push(FuseEvent { center: t.center, targets, bootstrap: false });
        }
        if !events.is_empty() {
            let mut active: Vec<(Tile, i64)> = base_sources.to_vec();
            let mut done = vec![false; events.len()];
            let mut repair_rounds = 0usize;
            loop {
                repair_rounds += 1;
                if repair_rounds > 2048 {
                    for (i, ev) in events.iter().enumerate() {
                        if !done[i] {
                            issues.push(format!(
                                "causal fuse repair limit reached for tower at {:?}",
                                ev.center
                            ));
                        }
                    }
                    break;
                }
                let mut progressed = false;
                let map = aquilo_pipe_temp_map(
                    &pipes,
                    &active,
                    AQUILO_LIVE_HOP_DECAY_C,
                );
                for i in 0..events.len() {
                    if done[i] {
                        continue;
                    }
                    if events[i].bootstrap {
                        done[i] = true;
                        active.push((events[i].center, AQUILO_TOWER_SOURCE_C));
                        progressed = true;
                        continue;
                    }
                    if events[i]
                        .targets
                        .iter()
                        .all(|&q| aquilo_tile_temp(&map, q) >= AQUILO_THAW_C)
                    {
                        done[i] = true;
                        active.push((events[i].center, AQUILO_TOWER_SOURCE_C));
                        progressed = true;
                    }
                }
                if progressed {
                    continue;
                }
                let remaining: Vec<usize> = (0..events.len()).filter(|&i| !done[i]).collect();
                if remaining.is_empty() {
                    break;
                }
                // No tower can ignite yet. Try one free-ground pipe bridge from the
                // currently burning network to the nearest cold target of the first
                // blocked event; if no bridge exists, report it and stop depending on it.
                let map = aquilo_pipe_temp_map(
                    &pipes,
                    &active,
                    AQUILO_LIVE_HOP_DECAY_C,
                );
                let mut repaired = false;
                for &i in &remaining {
                    let cold: Vec<Tile> = events[i]
                        .targets
                        .iter()
                        .copied()
                        .filter(|&q| aquilo_tile_temp(&map, q) < AQUILO_THAW_C)
                        .collect();
                    for q in cold.into_iter().take(12) {
                        if aquilo_add_pipe_path_to_halo(
                            &mut pipes,
                            new_pipes,
                            occupied,
                            blocked,
                            grid,
                            allow_ocean,
                            &map,
                            q,
                            AQUILO_LIVE_HOP_DECAY_C,
                            AQUILO_THAW_C + 2,
                        ) {
                            repaired = true;
                            break;
                        }
                    }
                    if repaired {
                        break;
                    }
                }
                if !repaired {
                    for i in remaining {
                        let cold_count = events[i]
                            .targets
                            .iter()
                            .filter(|&&q| aquilo_tile_temp(&map, q) < AQUILO_THAW_C)
                            .count();
                        issues.push(format!(
                            "causal spur fuse could not warm tower at {:?} ({cold_count} cold targets left)",
                            events[i].center
                        ));
                        done[i] = true;
                    }
                    break;
                }
            }
        }
    }
    issues
}

fn fluid_port_row_ok(surface: &str, row: &Json, job: i64) -> bool {
    // On Aquilo, freshly placed pipes start frozen before heating-tower ignition,
    // so Factorio returns nil for `get_fluid_segment_id(1)` (`status = "unknown_segment"`)
    // even though the AI-built pipe physically exists with matching `build_job`.
    let status_ok = row["status"] == "ok"
        || (canonical_planet(surface) == "aquilo"
            && row["status"] == "unknown_segment"
            && row["unit"].as_u64().is_some_and(|u| u > 0));
    status_ok
        && row["build_job"] == job
        && matches!(row["name"].as_str(), Some("pipe" | "pipe-to-ground"))
}

fn verify_placed_port(
    ctx: &LogisticsContext,
    source: &PlanStep,
    port: &Json,
    direction: &str,
) -> Result<()> {
    if port["kind"] != direction {
        return Err(Error::Command(format!("{} 的流体端口方向无效", source.id)));
    }
    let tile: Tile = serde_json::from_value(port["tile"].clone())?;
    let job = source
        .job
        .ok_or_else(|| Error::Command(format!("{} 没有实体施工记录", source.id)))?;
    let surface = ctx.surface();
    let view = ctx.bridge().call(
        "fluid_segments",
        json!({"surface":surface,"positions":[tile]}),
    )?;
    let row = &view["rows"][0];
    if !fluid_port_row_ok(&surface, row, job) {
        return Err(Error::Command(format!(
            "{} 的 {} 管口已被移除或替换",
            source.id, port["port"]
        )));
    }
    Ok(())
}

fn placed_layout(ctx: &LogisticsContext, step: &PlanStep) -> Result<Layout> {
    let args = json!(step.params);
    let at: Tile = serde_json::from_value(args["_at"].clone())?;
    let layout = if step.kind == "detached_factory" {
        let mut layout = Layout::with_entities(serde_json::from_value(args["entities"].clone())?);
        layout.ports = serde_json::from_value(args["_relative_ports"].clone())?;
        layout
    } else {
        production::layout(&step.kind, &args, &ctx.data())?
    };
    let (left, top, _, _) = layout.bbox();
    Ok(layout.moved(at.0 - left, at.1 - top))
}

fn verify_pipe(
    ctx: &LogisticsContext,
    step: &PlanStep,
    layout: &Layout,
    name: &str,
    direction: &str,
    at: Tile,
    fluid: &str,
) -> Result<()> {
    let port = layout
        .ports
        .iter()
        .find(|p| {
            p.kind == direction
                && p.name == name
                && p.outside() == at
                && p.items.iter().any(|item| item == fluid)
        })
        .ok_or_else(|| Error::Command(format!("{} 的 {name} 流体接头无法复核", step.id)))?;
    let surface = ctx.surface();
    let measured = ctx.bridge().call(
        "fluid_segments",
        json!({
            "surface":surface,"positions":[port.tile()]
        }),
    )?;
    let row = &measured["rows"][0];
    let job = step
        .job
        .ok_or_else(|| Error::Command(format!("{} 没有实体施工记录", step.id)))?;
    if !fluid_port_row_ok(&surface, row, job) {
        return Err(Error::Command(format!(
            "{} 的 {name} 管口已移除或替换",
            step.id
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::templates::sa_machines::SaSpec;

    #[test]
    fn aquilo_surface_feeds_wire_fluoroketone_recycling_loop_power_water_and_heat_step() {
        let data = crate::rules::gamedata::bundled_space_age();
        let cryo = |id: &str, recipe: &str, rate: f64| {
            let mut spec = SaSpec::new(recipe);
            spec.machines = 1;
            spec.rate = rate;
            spec.aquilo_heat = true;
            let mut step = PlanStep::new(id, "sa_cryo", recipe);
            step.params = super::super::district::map(json!(spec));
            step
        };
        let mut melt_spec = SaSpec::new("ice-melting");
        melt_spec.machines = 2;
        melt_spec.rate = 42.0;
        melt_spec.aquilo_heat = true;
        let mut melt = PlanStep::new("s-melt", "sa_chem_fluid", "ice-melting");
        melt.params = super::super::district::map(json!(melt_spec));

        let mut power = PlanStep::new("s-power", "heating_tower_power", "40 MW 加热塔电站");
        power.params = super::super::district::map(json!({
            "target_mw": 40.0,
            "aquilo_heat": true,
            "fuel_item": "solid-fuel",
            "belt": "fast-transport-belt",
            "inserter": "fast-inserter",
            "pole": "medium-electric-pole"
        }));

        let mut plan = Plan::new("p1", "cryogenic-science-pack", 0.05);
        plan.steps = vec![
            power,
            cryo("s-sep", "ammoniacal-solution-separation", 2.2),
            melt,
            cryo("s-fuel", "solid-fuel-from-ammonia", 1.4),
            cryo("s-fk", "fluoroketone", 0.15),
            cryo("s-cool", "fluoroketone-cooling", 0.30),
            cryo("s-pack", "cryogenic-science-pack", 0.05),
        ];

        append_surface_feeds(&mut plan, "aquilo", &data, true).unwrap();

        // 1. fluoroketone-cooling must combine makeup fluoroketone-hot (0.15/s from s-fk)
        //    and recycled fluoroketone-hot (0.15/s from downstream s-pack)!
        let cool_feed = plan
            .steps
            .iter()
            .find(|s| s.kind == "fluid" && s.params.get("for").and_then(Json::as_str) == Some("s-cool"))
            .expect("fluoroketone-cooling fluid feed must exist");
        let from = cool_feed.params["from"].as_array().unwrap();
        let sources: Vec<&str> = from.iter().filter_map(|p| p["step"].as_str()).collect();
        assert_eq!(sources, vec!["s-fk", "s-pack"]);
        assert!(cool_feed.needs.contains(&"s-fk".to_string()));
        assert!(cool_feed.needs.contains(&"s-pack".to_string()));

        // 2. cryogenic-science-pack must receive fluoroketone-cold from s-cool.
        let pack_feed = plan
            .steps
            .iter()
            .find(|s| s.kind == "fluid" && s.params.get("for").and_then(Json::as_str) == Some("s-pack"))
            .expect("cryogenic-science-pack fluid feed must exist");
        assert_eq!(pack_feed.params["from"][0]["step"], json!("s-cool"));

        // 3. heating_tower_power must receive water from s-melt (ice-melting) on Aquilo.
        let power_water = plan
            .steps
            .iter()
            .find(|s| s.kind == "fluid" && s.params.get("for").and_then(Json::as_str) == Some("s-power"))
            .expect("heating_tower_power water feed must exist");
        assert_eq!(power_water.params["from"][0]["step"], json!("s-melt"));

        // 4. Final step must be the Aquilo district heat-pipe spine depending on all prior steps.
        let heat = plan.steps.last().unwrap();
        assert_eq!(heat.kind, "fluid");
        assert_eq!(heat.params.get("aquilo_heat"), Some(&json!(true)));
        assert!(heat.needs.contains(&"s-power".to_string()));
        assert!(heat.needs.contains(&"s-pack".to_string()));
        assert!(heat.needs.contains(&cool_feed.id));
    }

    #[test]
    fn aquilo_heat_planner_covers_bus_and_crosses_ocean_to_distant_pumpjack() {
        let mut grid = Grid::new(0, 0, 20, 10);
        let rows = vec![
            json!("MMMMMMMMIIMMMMMMMMMM"),
            json!("MMMMMMMMIIMMMMMMMMMM"),
            json!("MMMMMMMMIIMMMMMMMMMM"),
            json!("MMMMMMMMIIMMMMMMMMMM"),
            json!("MMMMMMMMIIMMMMMMMMMM"),
            json!("MMMMMMMMIIMMMMMMMMMM"),
            json!("MMMMMMMMIIMMMMMMMMMM"),
            json!("MMMMMMMMIIMMMMMMMMMM"),
            json!("MMMMMMMMIIMMMMMMMMMM"),
            json!("MMMMMMMMIIMMMMMMMMMM"),
        ];
        grid.put_chunk(0, 0, &rows);

        // Heating tower at (1..4, 2..5)
        let heat_sources: HashSet<Tile> = (1..4).flat_map(|x| (2..5).map(move |y| (x, y))).collect();
        // Bus belts on west island (5, 3..5) and distant pumpjack on east island across ocean (14..17, 3..6)
        let belt_a = vec![(5, 3)];
        let belt_b = vec![(5, 4)];
        let pumpjack: Vec<Tile> = (14..17).flat_map(|x| (3..6).map(move |y| (x, y))).collect();
        let mut occupied = heat_sources.clone();
        occupied.extend(&belt_a);
        occupied.extend(&belt_b);
        occupied.extend(&pumpjack);
        let freezing = vec![belt_a, belt_b, pumpjack];

        // Protect tile (8, 3) as offshore-pump intake so heat-pipes route around it.
        let blocked_extra: HashSet<Tile> = [(8, 3)].into_iter().collect();

        let (pipes, unheated, disconnected) = plan_aquilo_heat_pipes(
            &heat_sources,
            &heat_sources,
            &freezing,
            &occupied,
            &grid,
            &blocked_extra,
            true,
        );
        assert_eq!(unheated, 0, "all freezing entities must be covered");
        assert_eq!(disconnected, 0, "all heat-pipes must connect to heating-tower");
        assert!(!pipes.is_empty());
        assert!(pipes.iter().all(|t| !occupied.contains(t) && !blocked_extra.contains(t)));
    }

    #[test]
    fn aquilo_frozen_pipe_unknown_segment_is_accepted_only_with_matching_job() {
        let frozen_ok = json!({
            "x": 20, "y": 18, "unit": 27872, "name": "pipe",
            "build_job": 121, "status": "unknown_segment",
        });
        assert!(fluid_port_row_ok("aquilo", &frozen_ok, 121));
        assert!(!fluid_port_row_ok("aquilo", &frozen_ok, 999), "wrong job must fail");
        assert!(!fluid_port_row_ok("nauvis", &frozen_ok, 121), "non-Aquilo unknown_segment must fail");
        let missing = json!({"x": 20, "y": 18, "status": "missing"});
        assert!(!fluid_port_row_ok("aquilo", &missing, 121));
        let warm_ok = json!({
            "x": 20, "y": 18, "unit": 27872, "name": "pipe-to-ground",
            "build_job": 121, "status": "ok",
        });
        assert!(fluid_port_row_ok("nauvis", &warm_ok, 121));
    }

    #[test]
    fn aquilo_bus_boosters_place_thermostat_towers_along_solid_fuel_belt() {
        let data = crate::rules::bundled_space_age();
        let mut grid = Grid::new(0, 0, 100, 20);
        let row = json!("M".repeat(100));
        grid.put_chunk(0, 0, &vec![row; 20]);
        let fuel_belts: Vec<Tile> = (10..90).map(|x| (x, 8)).collect();
        let mut occupied: HashSet<Tile> = fuel_belts.iter().copied().collect();
        let poles = vec![((20, 6), 2.5, 7.5), ((50, 6), 2.5, 7.5), ((80, 6), 2.5, 7.5)];
        for &(p, _, _) in &poles {
            occupied.insert(p);
        }
        let (ents, tower_tiles) = plan_aquilo_bus_boosters(
            &data,
            &fuel_belts,
            &[20, 50, 80],
            &poles,
            "small-electric-pole",
            &occupied,
            &HashSet::new(),
            &HashSet::new(),
            &grid,
            true,
        )
        .unwrap();
        let towers: Vec<&Entity> = ents.iter().filter(|e| e.name == HEATING_TOWER).collect();
        let arms: Vec<&Entity> = ents.iter().filter(|e| e.name == "burner-inserter").collect();
        let chests: Vec<&Entity> = ents.iter().filter(|e| e.name == "wooden-chest").collect();
        assert_eq!(towers.len(), 3, "expected 3 distributed bus booster towers");
        assert_eq!(arms.len(), 6, "expected 3 belt + 3 buffer burner-inserters");
        assert_eq!(chests.len(), 3, "expected 3 starter fuel buffer wooden-chests");
        assert_eq!(tower_tiles.len(), 15, "3 towers * 5 conducting '+' tiles (corners excluded)");
        for t in &towers {
            for corner in [(t.x, t.y), (t.x + 2, t.y), (t.x, t.y + 2), (t.x + 2, t.y + 2)] {
                assert!(!tower_tiles.contains(&corner), "non-conducting tower corner {corner:?} must be excluded");
            }
        }
        for arm in &arms {
            let (gx, gy, sig, limit) = arm.gate.as_ref().expect("thermostat gate required");
            assert_eq!(sig, "signal-T");
            let expected = if arm.role == "aquilo-booster-fuel" {
                assert_eq!(
                    arm.circuit.as_ref().and_then(|c| c.get("stack_size")),
                    Some(&json!(1)),
                    "belt fuel inserter must cap stack_size=1"
                );
                AQUILO_BUS_BELT_THERMOSTAT_C
            } else {
                AQUILO_BUS_THERMOSTAT_C
            };
            assert_eq!(*limit, expected);
            assert!(
                towers.iter().any(|t| t.x + 1 == *gx && t.y + 1 == *gy),
                "gate must target booster tower center"
            );
        }
    }

    #[test]
    fn aquilo_heat_shortcut_pass_reduces_serpentine_hop_distance() {
        let mut grid = Grid::new(0, 0, 70, 20);
        let row = json!("M".repeat(70));
        grid.put_chunk(0, 0, &vec![row; 20]);

        // Tower at (2..5, 2..5), existing long serpentine heat-pipe going east y=3 to x=60,
        // south to y=12, then west to x=5 (so (5,12) is ~115 hops along existing heat-pipes,
        // even though it is only ~8 tiles south of the tower!).
        let heat_sources: HashSet<Tile> = heating_tower_conduction_tiles(2, 2).into_iter().collect();
        let mut existing_heat = heat_sources.clone();
        for x in 5..=60 {
            existing_heat.insert((x, 3));
        }
        for y in 3..=12 {
            existing_heat.insert((60, y));
        }
        for x in 5..=60 {
            existing_heat.insert((x, 12));
        }
        // Freezing pump sitting next to the long tail at (5, 13).
        let freezing = vec![vec![(5, 13)]];
        let mut occupied: HashSet<Tile> = (2..5).flat_map(|x| (2..5).map(move |y| (x, y))).collect();
        occupied.insert((5, 13));

        let (pipes, unheated, disconnected) = plan_aquilo_heat_pipes(
            &heat_sources,
            &existing_heat,
            &freezing,
            &occupied,
            &grid,
            &HashSet::new(),
            true,
        );
        assert_eq!(unheated, 0);
        assert_eq!(disconnected, 0);
        assert!(!pipes.is_empty(), "shortcut pass must bridge the 115-hop serpentine tail");

        // Compute resulting BFS hop distance from heat_sources to (5, 12).
        let mut all = existing_heat;
        all.extend(pipes);
        let mut dist: HashMap<Tile, i64> = HashMap::new();
        let mut q = VecDeque::new();
        for &s in &heat_sources {
            dist.insert(s, 0);
            q.push_back(s);
        }
        while let Some(cur) = q.pop_front() {
            let d0 = dist[&cur];
            for d in [N, E, S, W] {
                let nb = add(cur, d, 1);
                if all.contains(&nb) && !dist.contains_key(&nb) {
                    dist.insert(nb, d0 + 1);
                    q.push_back(nb);
                }
            }
        }
        let hops = dist[&(5, 12)];
        assert!(hops <= 20, "expected shortcut to cut hops from ~115 to <=20, got {hops}");
    }

    #[test]
    fn aquilo_outpost_boosters_heat_remote_fluid_sources_and_skip_nearby() {
        let data = crate::rules::bundled_space_age();
        let mut grid = Grid::new(0, 0, 120, 40);
        let row = json!("M".repeat(120));
        grid.put_chunk(0, 0, &vec![row; 40]);

        let existing_towers = vec![(15, 20)];
        // One nearby source (dist=20, skipped) and one remote source (dist=80, gets outpost booster).
        let fluid_sources = vec![(35, 20), (95, 20)];
        let mut occupied: HashSet<Tile> = HashSet::new();
        for &(sx, sy) in &fluid_sources {
            for dx in -1..=1 {
                for dy in -1..=1 {
                    occupied.insert((sx + dx, sy + dy));
                }
            }
        }

        let (ents, tiles) = plan_aquilo_outpost_boosters(
            &data,
            &fluid_sources,
            &existing_towers,
            &occupied,
            &HashSet::new(),
            &grid,
            true,
        )
        .unwrap();
        let towers: Vec<&Entity> = ents.iter().filter(|e| e.name == HEATING_TOWER).collect();
        assert_eq!(towers.len(), 1, "only remote source (>40 tiles) should receive an outpost booster");
        assert_eq!(tiles.len(), 5, "1 outpost tower -> 5 conducting '+' tiles");
        let t = towers[0];
        assert!(
            ((t.x + 1) - 95).abs() + ((t.y + 1) - 20).abs() <= 12,
            "outpost booster must sit near remote fluid source (95,20)"
        );
        let arm = ents.iter().find(|e| e.name == "burner-inserter").unwrap();
        assert_eq!(arm.gate, Some((t.x + 1, t.y + 1, "signal-T".into(), AQUILO_OUTPOST_THERMOSTAT_C)));
    }

    #[test]
    fn aquilo_heat_shortcut_crosses_ocean_gate_from_trapped_branch() {
        // Reproduces the r11 ammonia/water freeze bug: a freezing pipe branch sits on ocean ('I')
        // 40+ serpentine hops from the tower even though an open 5-tile ocean gate sits just 1 tile
        // away from the worst cold heat-pipe. Phase 2b must step out of the trapped tile and bridge
        // straight through the ocean gate instead of rejecting it via inflated ocean step weights.
        let mut grid = Grid::new(0, 0, 40, 20);
        let row = json!("I".repeat(40));
        grid.put_chunk(0, 0, &vec![row; 20]);

        let heat_sources: HashSet<Tile> = heating_tower_conduction_tiles(2, 2).into_iter().collect();
        let mut existing_heat = heat_sources.clone();
        for x in 5..=35 {
            existing_heat.insert((x, 3));
        }
        for y in 3..=11 {
            existing_heat.insert((35, y));
        }
        for x in 4..=35 {
            existing_heat.insert((x, 11));
        }
        // Horizontal wall of pipes/belts along y=7 blocking everywhere except a 1-tile gate at x=6.
        let mut occupied: HashSet<Tile> = (2..5).flat_map(|x| (2..5).map(move |y| (x, y))).collect();
        for x in 0..40 {
            if x != 6 && x != 35 {
                occupied.insert((x, 7));
            }
        }
        // Also occupy (4, 10) and (5, 10) so tile (4, 11) is trapped and must step along (5,11)->(6,11)
        // to exit north through the open x=6 ocean gate!
        occupied.insert((4, 10));
        occupied.insert((5, 10));
        let freezing = vec![vec![(4, 12)]];
        occupied.insert((4, 12));

        let (pipes, unheated, disconnected) = plan_aquilo_heat_pipes(
            &heat_sources,
            &existing_heat,
            &freezing,
            &occupied,
            &grid,
            &HashSet::new(),
            true,
        );
        assert_eq!(unheated, 0);
        assert_eq!(disconnected, 0);
        assert!(
            pipes.contains(&(6, 7)),
            "Phase 2b must bridge straight through the open x=6 ocean gate, got pipes={pipes:?}"
        );
    }

    #[test]
    fn aquilo_heat_shortcut_reheats_entity_from_opposite_side_of_pipe_wall() {
        // Reproduces the r16-paired (88,30)-(89,30) bug: a freezing pipe sits in a vertical pipe wall
        // heated only on its west side by a 45-hop cold branch, while its east halo tile is 4 empty
        // tiles away from a 2-hop tower spine. Entity-level Phase 2b must bridge from the open east
        // halo tile straight to the hot tower spine instead of being trapped on the west side.
        let mut grid = Grid::new(0, 0, 35, 30);
        let row = json!("I".repeat(35));
        grid.put_chunk(0, 0, &vec![row; 30]);

        let heat_sources: HashSet<Tile> = heating_tower_conduction_tiles(24, 14).into_iter().collect();
        let mut existing_heat = heat_sources.clone();
        // Long 45-hop serpentine loop from tower north to y=2, west to x=16, south to y=16.
        for y in 2..=14 {
            existing_heat.insert((25, y));
        }
        for x in 16..=25 {
            existing_heat.insert((x, 2));
        }
        for y in 2..=16 {
            existing_heat.insert((16, y));
        }
        // Vertical wall of occupied pipes along x=17 (y=4..=25) isolating (16,16) from the east tower.
        let mut occupied: HashSet<Tile> = (24..27).flat_map(|x| (14..17).map(move |y| (x, y))).collect();
        for y in 4..=25 {
            occupied.insert((17, y));
        }
        let freezing = vec![vec![(17, 16)]];

        let (pipes, unheated, disconnected) = plan_aquilo_heat_pipes(
            &heat_sources,
            &existing_heat,
            &freezing,
            &occupied,
            &grid,
            &HashSet::new(),
            true,
        );
        assert_eq!(unheated, 0);
        assert_eq!(disconnected, 0);
        // Must place a heat-pipe touching the east halo of (17,16) (x=18, y=15..17) bridged to tower.
        let mut all = existing_heat;
        all.extend(pipes);
        let mut dist: HashMap<Tile, i64> = HashMap::new();
        let mut q = VecDeque::new();
        for &s in &heat_sources {
            dist.insert(s, 0);
            q.push_back(s);
        }
        while let Some(cur) = q.pop_front() {
            let d0 = dist[&cur];
            for d in [N, E, S, W] {
                let nb = add(cur, d, 1);
                if all.contains(&nb) && !dist.contains_key(&nb) {
                    dist.insert(nb, d0 + 1);
                    q.push_back(nb);
                }
            }
        }
        let best_hops = (-1..=1)
            .flat_map(|dx| (-1..=1).map(move |dy| (17 + dx, 16 + dy)))
            .filter_map(|t| dist.get(&t).copied())
            .min()
            .unwrap();
        assert!(
            best_hops <= 10,
            "expected east-side bridge to cut hops of (17,16) from ~45 to <=10, got {best_hops}"
        );
    }

    #[test]
    fn aquilo_heat_unifies_disconnected_booster_islands_into_one_component() {
        let mut grid = Grid::new(0, 0, 50, 20);
        let row = json!("M".repeat(50));
        grid.put_chunk(0, 0, &vec![row; 20]);

        // Two separate booster towers at (2..5, 8..11) and (32..35, 8..11) with freezing
        // pipes only near each tower — without unification they form 2 disconnected islands.
        let mut heat_sources: HashSet<Tile> = heating_tower_conduction_tiles(2, 8).into_iter().collect();
        heat_sources.extend(heating_tower_conduction_tiles(32, 8));
        let freezing = vec![vec![(6, 9)], vec![(36, 9)]];
        let mut occupied: HashSet<Tile> = (2..5).flat_map(|x| (8..11).map(move |y| (x, y))).collect();
        occupied.extend((32..35).flat_map(|x| (8..11).map(move |y| (x, y))));
        occupied.insert((6, 9));
        occupied.insert((36, 9));

        let (pipes, unheated, disconnected) = plan_aquilo_heat_pipes(
            &heat_sources,
            &heat_sources,
            &freezing,
            &occupied,
            &grid,
            &HashSet::new(),
            true,
        );
        assert_eq!(unheated, 0);
        assert_eq!(disconnected, 0);
        let mut all = heat_sources.clone();
        all.extend(pipes);
        // Verify all tiles in `all` form exactly ONE orthogonal connected component.
        let start = *all.iter().next().unwrap();
        let mut seen = HashSet::new();
        let mut q = VecDeque::new();
        seen.insert(start);
        q.push_back(start);
        while let Some(cur) = q.pop_front() {
            for d in [N, E, S, W] {
                let nb = add(cur, d, 1);
                if all.contains(&nb) && seen.insert(nb) {
                    q.push_back(nb);
                }
            }
        }
        assert_eq!(seen.len(), all.len(), "all boosters must be unified into 1 connected heat network");
    }

    #[test]
    fn plan_aquilo_bus_boosters_with_existing_skips_already_covered_belt() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut grid = Grid::new(-10, -10, 120, 30);
        let row = json!("M".repeat(130));
        grid.put_chunk(-10, -10, &vec![row; 40]);

        let fuel_belts: Vec<Tile> = (10..=90).map(|x| (x, 10)).collect();
        let target_xs = vec![20, 50, 80];
        let mut occupied: HashSet<Tile> = fuel_belts.iter().copied().collect();

        // Pass 1 (Plan 1): places 3 boosters along the solid-fuel belt.
        let (ents1, tiles1) = plan_aquilo_bus_boosters_with_existing(
            &data,
            &fuel_belts,
            &target_xs,
            &[],
            "medium-electric-pole",
            &occupied,
            &HashSet::new(),
            &HashSet::new(),
            &grid,
            true,
            &[],
            AQUILO_BUS_BELT_THERMOSTAT_C,
        )
        .unwrap();
        let centers1: Vec<Tile> = ents1
            .iter()
            .filter(|e| e.name == HEATING_TOWER)
            .map(|e| (e.x + 1, e.y + 1))
            .collect();
        assert_eq!(centers1.len(), 3, "pass 1 should place 3 bus boosters");
        assert!(!tiles1.is_empty());
        for e in &ents1 {
            occupied.extend(e.tiles());
        }

        // Pass 2 (Plan 2+): passing existing centers must emit ZERO duplicate bus boosters.
        let (ents2, tiles2) = plan_aquilo_bus_boosters_with_existing(
            &data,
            &fuel_belts,
            &target_xs,
            &[],
            "medium-electric-pole",
            &occupied,
            &HashSet::new(),
            &HashSet::new(),
            &grid,
            true,
            &centers1,
            AQUILO_BUS_BELT_THERMOSTAT_C,
        )
        .unwrap();
        assert!(ents2.is_empty(), "pass 2 must not duplicate already-placed bus boosters: {ents2:?}");
        assert!(tiles2.is_empty());
    }

    #[test]
    fn aquilo_spine_booster_fuel_spur_routes_from_yellow_fuel_belt_around_obstacles() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut grid = Grid::new(0, -15, 45, 50);
        let row = json!("M".repeat(45));
        grid.put_chunk(0, -15, &vec![row; 50]);

        let mut obstacles: Vec<Entity> = Vec::new();
        let mut occupied: HashSet<Tile> = HashSet::new();
        // South yellow solid-fuel belt running west along y=25.
        let mut source_belts: Vec<Tile> = Vec::new();
        for x in 5..=35 {
            let b = make(&data, "transport-belt", x, 25, W).unwrap();
            occupied.extend(b.tiles());
            obstacles.push(b);
            source_belts.push((x, 25));
        }
        // Horizontal fast-transport-belt lane at y=-1 (simulating the Aquilo ice lane).
        for x in 5..=35 {
            let b = make(&data, "fast-transport-belt", x, -1, E).unwrap();
            occupied.extend(b.tiles());
            obstacles.push(b);
        }
        // Intervening module row at y=8..13 with a north-south corridor gap at x=21..24.
        for x in [14, 25] {
            let m = make(&data, "cryogenic-plant", x, 8, N).unwrap();
            occupied.extend(m.tiles());
            obstacles.push(m);
        }
        // Spine heating-tower at (17, -5) (footprint x=17..20, y=-5..-2) + starter corner chest.
        let tower = make(&data, HEATING_TOWER, 17, -5, N).unwrap().role("aquilo-booster");
        let buf_ins = make(&data, "burner-inserter", 16, -3, W).unwrap().role("aquilo-booster-buf");
        let buf_chest = make(&data, "wooden-chest", 15, -3, N).unwrap().role("aquilo-booster-buf");
        for e in [&tower, &buf_ins, &buf_chest] {
            occupied.extend(e.tiles());
            obstacles.push(e.clone());
        }

        let spur = plan_aquilo_booster_fuel_spur(
            &data,
            (17, -5),
            &source_belts,
            &obstacles,
            &occupied,
            &HashSet::new(),
            &grid,
            true,
            AQUILO_BUS_BELT_THERMOSTAT_C,
        )
        .unwrap();
        assert!(!spur.is_empty(), "expected a yellow solid-fuel spur to the spine heating-tower");

        let inserters: Vec<&Entity> = spur.iter().filter(|e| e.name == "burner-inserter").collect();
        assert_eq!(inserters.len(), 2, "expected source tap + tower feed burner-inserters");
        for ins in &inserters {
            assert_eq!(
                ins.circuit.as_ref().and_then(|c| c.get("stack_size")),
                Some(&json!(1)),
                "fuel spur burner-inserters must cap stack_size=1 so upstream taps never starve the bus"
            );
        }
        let gated = inserters
            .iter()
            .find(|e| e.gate.is_some())
            .expect("tower feed burner-inserter must carry thermostat gate");
        assert_eq!(
            gated.gate,
            Some((18, -4, "signal-T".into(), AQUILO_BUS_BELT_THERMOSTAT_C)),
            "thermostat gate must target spine tower center at AQUILO_BUS_BELT_THERMOSTAT_C"
        );
        // None of the spur entities may overlap existing obstacles or block all heat-pipe ports.
        let heat_ports = [(18, -6), (20, -4), (18, -2), (16, -4)];
        let spur_tiles: HashSet<Tile> = spur.iter().flat_map(|e| e.tiles()).collect();
        for t in &spur_tiles {
            assert!(!occupied.contains(t), "spur tile {t:?} overlaps existing obstacle");
        }
        let open_ports = heat_ports
            .into_iter()
            .filter(|p| !occupied.contains(p) && !spur_tiles.contains(p))
            .count();
        assert!(open_ports >= 3, "corner fuel spur should leave heat-pipe ports open, got {open_ports}");
        // Must contain yellow transport-belt / underground-belt segments connecting tap to tower.
        assert!(
            spur.iter().any(|e| matches!(e.name.as_str(), "transport-belt" | "underground-belt")),
            "expected routed yellow belt/underground segments in spur"
        );
    }

    #[test]
    fn aquilo_module_step_appends_aquilo_heat() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut plan = Plan::new("p3", "cryogenic-plant", 0.02);
        plan.steps.push(PlanStep::new("s1-cryogenic-plant", "module", "cryogenic-plant"));
        append_surface_feeds(&mut plan, "aquilo", &data, true).unwrap();
        assert!(
            plan.steps.iter().any(|s| s.kind == "fluid" && s.params.get("aquilo_heat") == Some(&json!(true))),
            "Aquilo module-only plans must append aquilo_heat step"
        );
    }

    #[test]
    fn aquilo_bus_booster_corner_buf_avoids_pinching_adjacent_pipes() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut grid = Grid::new(36, 12, 54, 24);
        let rows: Vec<Json> = (0..12).map(|_| json!("..................")).collect();
        grid.put_chunk(36, 12, &rows);
        let fuel_belts: Vec<Tile> = (44..=46).map(|x| (x, 15)).collect();
        let mut occupied: HashSet<Tile> = fuel_belts.iter().copied().collect();
        // Horizontal crude-oil pipe run right north of corner_bufs[0] = ((43,19), (42,19)).
        let pipes: Vec<Tile> = vec![(40, 18), (41, 18), (42, 18), (43, 18), (43, 17), (43, 16)];
        occupied.extend(pipes.iter().copied());
        let (ents, _) = plan_aquilo_bus_boosters_with_existing(
            &data,
            &fuel_belts,
            &[45],
            &[],
            "small-electric-pole",
            &occupied,
            &HashSet::new(),
            &HashSet::new(),
            &grid,
            true,
            &[],
            AQUILO_BUS_BELT_THERMOSTAT_C,
        )
        .unwrap();
        let chest = ents.iter().find(|e| e.name == "wooden-chest").expect("booster chest");
        assert!(
            !pipes.iter().any(|&(px, py)| (px - chest.x).abs() + (py - chest.y).abs() == 1),
            "booster chest at ({},{}) must not sit orthogonally adjacent to existing pipe run",
            chest.x,
            chest.y
        );
    }

    #[test]
    fn aquilo_heat_planner_avoids_horizontal_spines_on_future_bus_lane_rows() {
        let mut grid = Grid::new(0, -18, 24, -8);
        let rows: Vec<Json> = (0..10).map(|_| json!("........................")).collect();
        grid.put_chunk(0, -18, &rows);
        // Heating-tower center at (2, -13) (tiles 1..4, -14..-11) and freezing pipe far east at (20, -13).
        let sources: HashSet<Tile> = (1..4).flat_map(|x| (-14..-11).map(move |y| (x, y))).collect();
        let target = vec![(20, -13)];
        let mut occupied = sources.clone();
        occupied.extend(&target);
        let (pipes, unheated, disconnected) = plan_aquilo_heat_pipes_with_bus(
            &sources,
            &sources,
            &[target],
            &occupied,
            &grid,
            &HashSet::new(),
            true,
            Some((-14, 0)),
            &HashSet::new(),
            true,
        );
        assert_eq!(unheated, 0);
        assert_eq!(disconnected, 0);
        let on_lane_row = pipes.iter().filter(|&&(_, y)| y == -13).count();
        assert_eq!(
            on_lane_row, 0,
            "east-west heat spine must shift off bus-lane row y=-13 onto empty inter-lane rows: {pipes:?}"
        );
    }

    #[test]
    fn aquilo_heat_planner_avoids_transit_pipes_on_cargo_landing_pad_apron() {
        let mut grid = Grid::new(-16, 16, 16, 42);
        let rows: Vec<Json> = (0..26).map(|_| json!("................................")).collect();
        grid.put_chunk(-16, 16, &rows);
        // 8x8 cargo-landing-pad at (-6..2, 24..32), booster tower west at (-12, 27), freezing belt east at (8, 28).
        let mut occupied: HashSet<Tile> = (-6..2).flat_map(|x| (24..32).map(move |y| (x, y))).collect();
        let sources: HashSet<Tile> = (-13..-10).flat_map(|x| (26..29).map(move |y| (x, y))).collect();
        let target = vec![(8, 28)];
        occupied.extend(&sources);
        occupied.extend(&target);
        let mut pad_apron: HashSet<Tile> = HashSet::new();
        for y in 22..34 {
            for x in -8..4 {
                if !(-6..2).contains(&x) || !(24..32).contains(&y) {
                    pad_apron.insert((x, y));
                }
            }
        }
        let (pipes, unheated, disconnected) = plan_aquilo_heat_pipes_with_bus(
            &sources,
            &sources,
            &[target],
            &occupied,
            &grid,
            &HashSet::new(),
            true,
            None,
            &pad_apron,
            true,
        );
        assert_eq!(unheated, 0);
        assert_eq!(disconnected, 0);
        let on_apron = pipes.iter().filter(|t| pad_apron.contains(t)).count();
        assert_eq!(
            on_apron, 0,
            "transit heat-pipes must route around cargo-landing-pad 2-tile unloader apron: {pipes:?}"
        );
    }
    #[test]
    fn aquilo_heat_stage_coverage_and_start_order_are_coordinate_independent() {
        for (ox, oy) in [(1500i64, -900i64), (-800, 600)] {
            let w = 80i64;
            let h = 40i64;
            let x0 = ox - 10;
            let y0 = oy - 10;
            let mut grid = Grid::new(x0, y0, x0 + w, y0 + h);
            let rows: Vec<Json> = (0..h).map(|_| json!(".".repeat(w as usize))).collect();
            grid.put_chunk(x0, y0, &rows);
            // Upstream tower at arbitrary far coordinates; downstream tower + fuel pickup belt
            // 45 tiles east are freezing entities that must be covered by pipes from upstream.
            let up_tl = (ox + 4, oy + 10);
            let sources: HashSet<Tile> =
                heating_tower_conduction_tiles(up_tl.0, up_tl.1).into_iter().collect();
            let down_tl = (ox + 48, oy + 10);
            let down_foot: Vec<Tile> = (0..3)
                .flat_map(|dx| (0..3).map(move |dy| (down_tl.0 + dx, down_tl.1 + dy)))
                .collect();
            let fuel_belt = vec![(down_tl.0 + 2, down_tl.1 + 4)];
            let mut occupied = sources.clone();
            occupied.extend(down_foot.iter().copied());
            occupied.extend(fuel_belt.iter().copied());
            let freezing = vec![down_foot.clone(), fuel_belt.clone()];
            let (pipes, unheated, disconnected) = plan_aquilo_heat_pipes(
                &sources,
                &sources,
                &freezing,
                &occupied,
                &grid,
                &HashSet::new(),
                true,
            );
            assert_eq!(unheated, 0, "offset ({ox},{oy}) must heat downstream tower + fuel belt");
            assert_eq!(disconnected, 0, "offset ({ox},{oy}) heat-pipes must reach upstream tower");
            assert!(
                pipes.iter().all(|&(x, y)| {
                    x >= up_tl.0 - 30
                        && x <= down_tl.0 + 30
                        && y >= up_tl.1 - 30
                        && y <= down_tl.1 + 30
                }),
                "offset ({ox},{oy}) pipes leaked outside synthetic layout bounds: {pipes:?}"
            );
            // Start-order coverage: fuel pickup belt must be adjacent to a thawed heat-pipe,
            // and that pipe must be reachable from the upstream (other) tower within 70 hops.
            let pipe_set: HashSet<Tile> = pipes.iter().copied().collect();
            let mut adjacent_targets: Vec<Tile> = Vec::new();
            for &(fx, fy) in &fuel_belt {
                for dx in -1..=1 {
                    for dy in -1..=1 {
                        let p = (fx + dx, fy + dy);
                        if pipe_set.contains(&p) {
                            adjacent_targets.push(p);
                        }
                    }
                }
            }
            assert!(
                !adjacent_targets.is_empty(),
                "offset ({ox},{oy}) fuel pickup belt not adjacent to any heat-pipe"
            );
            let mut dist: HashMap<Tile, i64> = HashMap::new();
            let mut q = VecDeque::new();
            for &(sx, sy) in &sources {
                for (dx, dy) in [(0, 1), (0, -1), (1, 0), (-1, 0)] {
                    let p = (sx + dx, sy + dy);
                    if pipe_set.contains(&p) && dist.insert(p, 1).is_none() {
                        q.push_back(p);
                    }
                }
            }
            while let Some(cur) = q.pop_front() {
                let d0 = dist[&cur];
                for d in [N, E, S, W] {
                    let nb = add(cur, d, 1);
                    if pipe_set.contains(&nb) && !dist.contains_key(&nb) {
                        dist.insert(nb, d0 + 1);
                        q.push_back(nb);
                    }
                }
            }
            let best_hops = adjacent_targets
                .iter()
                .filter_map(|p| dist.get(p).copied())
                .min()
                .unwrap_or(i64::MAX);
            assert!(
                best_hops <= 70,
                "offset ({ox},{oy}) downstream fuel belt start-order hop distance {best_hops} too large"
            );
        }
    }


    fn load_lane_fuse_fixture(raw: &str) -> (HashSet<Tile>, Vec<(Tile, i64)>, Vec<(Tile, Tile)>, Vec<Tile>, i64, i64) {
        let v: Json = serde_json::from_str(raw).unwrap();
        let pipes: HashSet<Tile> = v["pipes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p[0].as_i64().unwrap(), p[1].as_i64().unwrap()))
            .collect();
        let base_sources: Vec<(Tile, i64)> = v["base_sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    (p[0][0].as_i64().unwrap(), p[0][1].as_i64().unwrap()),
                    p[1].as_i64().unwrap(),
                )
            })
            .collect();
        let lane_towers: Vec<(Tile, Tile)> = v["lane_towers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    (p[0][0].as_i64().unwrap(), p[0][1].as_i64().unwrap()),
                    (p[1][0].as_i64().unwrap(), p[1][1].as_i64().unwrap()),
                )
            })
            .collect();
        let lane_tiles: Vec<Tile> = v["lane_tiles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p[0].as_i64().unwrap(), p[1].as_i64().unwrap()))
            .collect();
        (
            pipes,
            base_sources,
            lane_towers,
            lane_tiles,
            v["feed_x"].as_i64().unwrap(),
            v["end_x"].as_i64().unwrap(),
        )
    }

    #[test]
    fn aquilo_spur_relay_towers_split_long_spurs_at_bounded_spacing() {
        let data = crate::rules::gamedata::bundled_space_age();
        let spur: Vec<Entity> = (0..100)
            .map(|x| Entity::new("transport-belt", x, 0, 1, 1, N))
            .collect();
        let mut grid = Grid::new(-10, -10, 110, 10);
        let rows: Vec<Json> = (0..20).map(|_| json!(".".repeat(120))).collect();
        grid.put_chunk(-10, -10, &rows);
        let relays = plan_aquilo_spur_relay_towers(
            &data,
            &spur,
            "aquilo-booster-relay",
            160,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &grid,
            true,
        )
        .unwrap();
        let towers: Vec<&Entity> = relays.iter().filter(|e| e.name == HEATING_TOWER).collect();
        let arms: Vec<&Entity> = relays.iter().filter(|e| e.name == "burner-inserter").collect();
        assert_eq!(towers.len(), 3, "100-tile spur needs relays at 28/56/84 tiles: {relays:?}");
        assert_eq!(arms.len(), towers.len(), "each relay tower needs one fuel arm");
        for pair in towers.windows(2) {
            let dx = (pair[1].x + 1) - (pair[0].x + 1);
            assert!(
                (1..=30).contains(&dx),
                "relay spacing must stay within the 160C reach bound (<=28 tiles + footprint): {dx}"
            );
        }
        for arm in &arms {
            assert_eq!(arm.role, "aquilo-booster-fuel");
            assert_eq!(arm.gate.as_ref().map(|g| g.3), Some(160));
            assert_eq!(
                arm.circuit
                    .as_ref()
                    .and_then(|c| c.get("stack_size"))
                    .and_then(Json::as_i64),
                Some(1),
                "relay arm must be stack-1 bounded (~0.6 SF/s)"
            );
            let belt_adj = spur
                .iter()
                .any(|b| (b.x - arm.x).abs() + (b.y - arm.y).abs() == 1);
            assert!(belt_adj, "relay arm at ({},{}) must touch the same spur belt", arm.x, arm.y);
        }
    }

    #[test]
    fn aquilo_lane_fuse_fails_on_run_ay_and_passes_on_new_layout() {
        let (pipes, base_sources, lane_towers, lane_tiles, feed_x, end_x) =
            load_lane_fuse_fixture(include_str!("../../tests/fixtures/aquilo_lane_fuse_ay.json"));
        let ay = aquilo_lane_fuse_issues(
            &pipes,
            &base_sources,
            &lane_towers,
            &lane_tiles,
            feed_x,
            end_x,
            true,
        );
        assert!(
            !ay.is_empty() && ay[0].contains("first lane tower"),
            "run ay lane fuse must fail on the missing x=160 seed tower: {ay:?}"
        );
        let (pipes, base_sources, lane_towers, lane_tiles, feed_x, end_x) =
            load_lane_fuse_fixture(include_str!("../../tests/fixtures/aquilo_lane_fuse_new.json"));
        let new = aquilo_lane_fuse_issues(
            &pipes,
            &base_sources,
            &lane_towers,
            &lane_tiles,
            feed_x,
            end_x,
            true,
        );
        assert!(
            new.is_empty(),
            "new layout lane fuse must pass sequentially west-to-east: {new:?}"
        );
    }

    fn test_module_record(id: &str, x: i64, width: i64) -> crate::geometry::bus_layout::ModuleRec {
        serde_json::from_value(json!({
            "id": id, "name": id, "kind": "module",
            "x": x, "y": 8, "width": width, "height": 10,
            "entities": [], "ports": []
        }))
        .unwrap()
    }

    fn test_bus_state(
        dx: i64,
        dy: i64,
        lanes: &[(i64, &str, i64)],
        modules: &[(&str, i64, i64)],
        feeds: &[(i64, i64)],
    ) -> BusState {
        let lanes_json: Vec<Json> = lanes
            .iter()
            .map(|&(index, item, fc)| json!({"index": index, "item": item, "fc": fc}))
            .collect();
        let modules_json: Vec<Json> = modules
            .iter()
            .map(|&(id, x, width)| {
                json!({
                    "id": id, "name": id, "kind": "module",
                    "x": x + dx, "y": 8 + dy, "width": width, "height": 10,
                    "entities": [], "ports": []
                })
            })
            .collect();
        let feeds_json: Vec<Json> = feeds
            .iter()
            .map(|&(lane, c)| json!({"lane": lane, "c": c + dx, "module": "m", "port": "out"}))
            .collect();
        serde_json::from_value(json!({
            "x0": -14 + dx,
            "B": dy,
            "corridor": 8,
            "slot_gap": 4,
            "belt": "transport-belt",
            "pole": "small-electric-pole",
            "end_x": 280 + dx,
            "lanes": lanes_json,
            "feeds": feeds_json,
            "modules": modules_json,
            "aquilo_heat": true
        }))
        .unwrap()
    }

    #[test]
    fn aquilo_heat_regions_follow_bus_lanes_feeds_and_module_boxes() {
        let lanes = [
            (0, "ice", -6),
            (4, "holmium-plate", 28),
            (8, "lithium", 41),
            (12, "lithium-plate", 64),
            (16, "solid-fuel", 79),
            (20, "processing-unit", 112),
            (24, "superconductor", 122),
            (28, "refined-concrete", 132),
            (32, "cryogenic-plant", 140),
            (36, "solid-fuel", 157),
            (40, "lithium", 198),
            (44, "cryogenic-science-pack", 275),
        ];
        let modules = [
            ("p2:s1-chemical", -10, 6),
            ("p3:s10-cryogenic-plant", 139, 13),
            ("p4:s4-solid-fuel", 156, 12),
            ("p4:s7-cryogenic-science-pack", 275, 46),
        ];
        let feeds = [(16, 79), (16, 88), (36, 157)];
        let p4 = Plan::new("p4", "cryogenic-science-pack", 0.05);
        let st = test_bus_state(0, 0, &lanes, &modules, &feeds);
        let r = aquilo_heat_regions(&p4, Some(&st));
        assert!(r.late_expansion, "second solid-fuel lane is a late bus expansion");
        assert!(!r.second_late_expansion, "no previous plan extends east of top-lane feed yet");
        assert_eq!(r.first_sf_last_feed_x, 88);
        assert_eq!(r.south_band_y, 20);
        assert_eq!(r.upper_band_y, -13);
        assert_eq!(r.east_tower_x, 150);
        assert_eq!(r.east_far_x, 197);
        assert_eq!(r.top_lane_row, -67);
        assert_eq!(r.top_sf_lane_row, -55);
        assert_eq!(r.north_half_row, -37);

        // Translating the whole base must translate every zone by the same offset.
        let st_t = test_bus_state(1000, -500, &lanes, &modules, &feeds);
        let rt = aquilo_heat_regions(&p4, Some(&st_t));
        assert_eq!(rt.late_expansion, r.late_expansion);
        assert_eq!(rt.second_late_expansion, r.second_late_expansion);
        assert_eq!(rt.first_sf_last_feed_x, r.first_sf_last_feed_x + 1000);
        assert_eq!(rt.south_band_y, r.south_band_y - 500);
        assert_eq!(rt.upper_band_y, r.upper_band_y - 500);
        assert_eq!(rt.east_tower_x, r.east_tower_x + 1000);
        assert_eq!(rt.east_far_x, r.east_far_x + 1000);
        assert_eq!(rt.top_lane_row, r.top_lane_row - 500);
        assert_eq!(rt.top_sf_lane_row, r.top_sf_lane_row - 500);
        assert_eq!(rt.north_half_row, r.north_half_row - 500);

        // Second late expansion: previous (p4) modules already extend east of the
        // top solid-fuel lane feed, and current p5 modules start a new east block.
        let p5_modules = [
            ("p2:s1-chemical", -10, 6),
            ("p3:s10-cryogenic-plant", 139, 13),
            ("p4:s7-cryogenic-science-pack", 275, 46),
            ("p5:s1-raw", 328, 3),
            ("p5:s7-silo", 345, 13),
        ];
        let p5 = Plan::new("p5", "rocket-part", 0.05);
        let st5 = test_bus_state(0, 0, &lanes, &p5_modules, &feeds);
        let r5 = aquilo_heat_regions(&p5, Some(&st5));
        assert!(r5.late_expansion);
        assert!(r5.second_late_expansion);
        assert_eq!(r5.east_tower_x, 150);
        assert_eq!(r5.east_far_x, 335);

        // Base bus with a single solid-fuel lane is not a late expansion.
        let base_lanes = &lanes[..5];
        let p2 = Plan::new("p2", "lithium-plate", 0.05);
        let st2 = test_bus_state(0, 0, base_lanes, &[("p2:s1-chemical", -10, 6)], &[(16, 79), (16, 88)]);
        let r2 = aquilo_heat_regions(&p2, Some(&st2));
        assert!(!r2.late_expansion);
        assert!(!r2.second_late_expansion);
    }

    #[test]
    fn aquilo_top_lane_gates_follow_module_box_gaps() {
        let modules = vec![
            test_module_record("a", 0, 10),
            test_module_record("b", 20, 10),
            test_module_record("c", 40, 10),
        ];
        let all: Vec<Tile> = (0..=50).map(|x| (x, 5)).collect();
        let gates = super::aquilo_top_lane_gate_tiles(&all, &modules);
        assert_eq!(gates, vec![(15, 5), (35, 5)], "one tap nearest each module gap centre");
        // Translating modules and lane tiles translates the chosen taps.
        let moved_mods = vec![
            test_module_record("a", 1000, 10),
            test_module_record("b", 1020, 10),
            test_module_record("c", 1040, 10),
        ];
        let moved_all: Vec<Tile> = (1000..=1050).map(|x| (x, 5)).collect();
        let moved_gates = super::aquilo_top_lane_gate_tiles(&moved_all, &moved_mods);
        assert_eq!(moved_gates, vec![(1015, 5), (1035, 5)]);
        // No lane tile inside any gap falls back to all lane tiles.
        let sparse: Vec<Tile> = (0..=9).chain(20..=30).map(|x| (x, 5)).collect();
        let fallback = super::aquilo_top_lane_gate_tiles(&sparse, &modules[..=1]);
        assert_eq!(fallback, sparse);
    }

}
