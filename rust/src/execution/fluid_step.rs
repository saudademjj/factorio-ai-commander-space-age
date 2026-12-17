use crate::core::{Error, Json, JsonExt, Result, Tile};
use crate::geometry::{
    routers::belt_router::Router as BeltRouter,
    templates::{
        base::{add, make, opposite, Entity, Layout, E, N, S, W},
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
    let segment = inlet["segment"].as_u64().filter(|n| *n > 0).ok_or_else(|| fail("实际供料管不可连通"))?;
    let built = inlet["build_job"].as_i64().filter(|id| *id > 0);
    if physical["surface"] != surface || physical["tick"].as_u64().is_none()
        || inlet["x"] != at.0 || inlet["y"] != at.1 || inlet["status"] != "ok" || inlet["name"] != entry.name
        || (entry.name == "pipe-to-ground" && inlet["direction"] != entry.d)
        || (built != Some(job) && (built.is_none() || inlet["original_build_job"] != job))
        || stub["segment"] != segment || !inlet.list_of("connections").iter().any(|e| e["unit"] == stub["unit"])
    {
        return Err(fail("原进料管与现存化工管口不连通或归属不符"));
    }
    let mut local = stub.clone();
    let contacts = local["connections"].as_array_mut().ok_or_else(|| fail("缺少管口连接"))?;
    let count = contacts.len();
    contacts.retain(|e| e["unit"] != inlet_unit);
    if contacts.len() + 1 != count {
        return Err(fail("原流体入口缺少双向连接"));
    }
    super::chemical_network::confirm_port_reading(ctx, &plan.district_id, cell, cell_job, name, "in", &local)?;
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
    let target = plan
        .step(id)
        .ok_or_else(|| Error::Command(format!("没有步骤 {id}")))?;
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
                    | "chemical_cell"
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
pub(crate) fn plan_aquilo_heat_pipes(
    heat_sources: &HashSet<Tile>,
    existing_heat: &HashSet<Tile>,
    freezing: &[Vec<Tile>],
    occupied: &HashSet<Tile>,
    grid: &Grid,
    blocked_extra: &HashSet<Tile>,
    allow_ocean: bool,
) -> (Vec<Tile>, usize, usize) {
    if heat_sources.is_empty() {
        return (vec![], freezing.len(), 0);
    }
    let tile_cost = |t: Tile, placed: &HashSet<Tile>| -> Option<i64> {
        if occupied.contains(&t) || blocked_extra.contains(&t) || placed.contains(&t) {
            return None;
        }
        match grid.at(t) {
            b'.' | b'R' | b'T' | b'M' => Some(1),
            b'I' if allow_ocean => Some(2),
            _ => None,
        }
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
            let dry = i64::from(grid.at(t) != b'I');
            let adj_heat = i64::from([N, E, S, W].iter().any(|&d| placed.contains(&add(t, d, 1))));
            (cnt, adj_heat, dry, -t.1, -t.0)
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
    const MAX_COLD_WALK: i64 = 6;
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
/// 220°C / 180°C provides >150-190°C ΔT above the 30°C thaw threshold (comfortably driving
/// heat through 35-40 hop branches with pipe-to-ground loads) while avoiding unnecessary
/// 450°C+ over-heating of the 2,000+ tile heat-pipe mesh.
const AQUILO_BUS_THERMOSTAT_C: i64 = 220;
const AQUILO_OUTPOST_THERMOSTAT_C: i64 = 180;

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
                let buf = corner_bufs.into_iter().find(|&(bi, _, bc)| {
                    bi != ins
                        && bc != ins
                        && !tfoot.contains(&bi)
                        && !tfoot.contains(&bc)
                        && !heat_ports.contains(&bi)
                        && !heat_ports.contains(&bc)
                        && tile_ok(bi, &used)
                        && tile_ok(bc, &used)
                });
                let ocean_tiles = tfoot
                    .iter()
                    .chain(std::iter::once(&ins))
                    .chain(buf.iter().flat_map(|(bi, _, bc)| [bi, bc]))
                    .filter(|&&t| grid.at(t) == b'I')
                    .count() as i64;
                let score = (belt.0 - tx).abs() * 2
                    + ocean_tiles * 6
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
        // Thermostat gate: read heating-tower temperature (`signal-T`) and only insert fuel
        // while below `AQUILO_BUS_THERMOSTAT_C` (220°C, >180°C ΔT above the 30°C thaw threshold)
        // so starter rocket-fuel and upstream solid-fuel aren't sunk into over-heating 2,000+ pipes.
        arm.gate = Some((t0x + 1, t0y + 1, "signal-T".into(), AQUILO_BUS_THERMOSTAT_C));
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
                let Some(buf) = corner_bufs.into_iter().find(|&(bi, _, bc)| {
                    !tfoot.contains(&bi)
                        && !tfoot.contains(&bc)
                        && !heat_ports.contains(&bi)
                        && !heat_ports.contains(&bc)
                        && tile_ok(bi, &used)
                        && tile_ok(bc, &used)
                }) else {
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
    for sb in nearest_sources.into_iter().take(24) {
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
        if src_cands.len() >= 10 {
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
        (bx0 - 16).max(gx0),
        (by0 - 16).max(gy0),
        (bx1 + 16).min(gx1),
        (by1 + 16).min(gy1),
    );
    let mut base_blocked: HashSet<Tile> = HashSet::new();
    for y in bounds.1..=bounds.3 {
        for x in bounds.0..=bounds.2 {
            let t = (x, y);
            if !tile_ok(t) {
                base_blocked.insert(t);
            }
        }
    }
    let base_router = BeltRouter::new(data, "transport-belt", obstacles, bounds, &base_blocked, true)?;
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
            if res.entities.is_empty() || res.entities.len() > 120 {
                continue;
            }
            let tap = make(data, "burner-inserter", tap_ins.0, tap_ins.1, opposite(tap_dir))?
                .role("aquilo-booster-fuel");
            let mut dst = make(data, "burner-inserter", dst_ins.0, dst_ins.1, dst_dir)?
                .role("aquilo-booster-fuel");
            dst.gate = Some((cx, cy, "signal-T".into(), AQUILO_BUS_THERMOSTAT_C));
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

fn run_aquilo_heat(
    ctx: &LogisticsContext,
    plan: &mut Plan,
    index: usize,
    mode: &str,
) -> Result<Json> {
    let data = ctx.data();
    let surface = ctx.surface();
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
    let mut fuel_belts: Vec<Tile> = Vec::new();
    let mut yellow_fuel_belts: Vec<Tile> = Vec::new();
    let mut fuel_belt_set: HashSet<Tile> = HashSet::new();
    if let Some(assets) = ctx.with_snap(|snap| {
        snap.assets
            .assets
            .values()
            .filter(|a| a.owner == "ai")
            .cloned()
            .collect::<Vec<_>>()
    }) {
        for a in assets {
            if fuel_step_ids.contains(&a.module_id) && data.belts.contains_key(&a.name) {
                if fuel_belt_set.insert((a.x, a.y)) {
                    fuel_belts.push((a.x, a.y));
                    if a.name == "transport-belt" {
                        yellow_fuel_belts.push((a.x, a.y));
                    }
                }
            }
            push_entity(Entity::new(&a.name, a.x, a.y, a.w, a.h, N));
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
                        }
                    }
                }
            }
        }
    }
    if fuel_belts.is_empty() {
        fuel_belts = north_fuel_belts.clone();
    }

    let mut all_heat_sources: HashSet<Tile> = HashSet::new();
    let mut all_existing_heat: HashSet<Tile> = HashSet::new();
    let mut occupied: HashSet<Tile> = HashSet::new();
    let mut all_freezing: Vec<Vec<Tile>> = Vec::new();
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
        }
        if entity_heating_kw(&e.name, &data) > 0.0 || e.name == "electric-furnace" {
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
    let existing_bus_towers: Vec<Tile> = entities
        .iter()
        .filter(|e| {
            e.name == HEATING_TOWER
                && !e.tiles().any(|t| power_tiles.contains(&t))
        })
        .map(|e| (e.x + e.w / 2, e.y + e.h / 2))
        .collect();
    let existing_bus_heat_sources: HashSet<Tile> = all_heat_sources
        .iter()
        .copied()
        .filter(|t| !power_tiles.contains(t))
        .collect();
    let step_id = plan.steps[index].id.clone();
    let label = format!("aquilo_heat:{}:{step_id}", plan.id);
    let mut last_reason = String::new();
    for _attempt in 0..3 {
        let mut build_entities: Vec<Entity> = Vec::new();
        let mut iter_occupied = occupied.clone();
        let mut iter_blocked = blocked_extra.clone();
        let mut heat_sources = all_heat_sources.clone();
        let mut existing_heat = all_existing_heat.clone();
        let mut freezing = all_freezing.clone();
        let mut booster_count = 0usize;

        // Place distributed thermostat-gated bus booster heating-towers along the solid-fuel
        // belt when `heating_tower_power` is present, keeping the 500°C steam power loop
        // thermally isolated from the 30°C bus thawing network across ALL subsequent plans.
        if !power_tiles.is_empty()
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
                let mut target_xs = if span >= 100 {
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
                // (`ice`, `lithium-plate`, `solid-fuel`) thaw immediately.
                if !north_fuel_belts.is_empty() && north_fuel_belts != fuel_belts {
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

                // Cover any cryogenic-plant sitting in a thermal gap (>24 tiles from existing
                // belt-fed bus boosters, e.g. `solid-fuel-from-ammonia`) with a local booster so
                // fuel synthesis thaws rapidly without bunching redundant east-side towers.
                let cryo_centers: Vec<Tile> = entities
                    .iter()
                    .filter(|e| e.name == "cryogenic-plant")
                    .map(|e| (e.x + e.w / 2, e.y + e.h / 2))
                    .collect();
                let (cryo_boost, cryo_tiles) = plan_aquilo_local_boosters(
                    &data,
                    &cryo_centers,
                    &bus_tower_centers,
                    &iter_occupied,
                    &iter_blocked,
                    &grid,
                    allow_ocean,
                    24,
                    14,
                    "aquilo-booster",
                    AQUILO_BUS_THERMOSTAT_C,
                )?;
                let mut local_bus_towers: Vec<Tile> = Vec::new();
                if !cryo_tiles.is_empty() {
                    for e in &cryo_boost {
                        if e.name == HEATING_TOWER {
                            bus_tower_centers.push((e.x + 1, e.y + 1));
                            local_bus_towers.push((e.x, e.y));
                            booster_count += 1;
                        }
                        iter_occupied.extend(e.tiles());
                    }
                    build_entities.extend(cryo_boost);
                    heat_sources.extend(cryo_tiles.iter().copied());
                    existing_heat.extend(cryo_tiles);
                }

                // Cover the north bus lane spine (`lane 0`, e.g. `ice` west of `solid-fuel`
                // synthesis) with full-budget `"aquilo-booster"` towers so west/mid bus lanes
                // stay well within thermal hop range instead of hanging on a low-fuel outpost tail.
                if let Some(st) = ctx
                    .bus_state(None)
                    .filter(|b| !b.modules.is_empty() && !b.lanes.is_empty())
                {
                    let bmin = st.modules.iter().map(|m| m.x).min().unwrap();
                    let bmax = st.modules.iter().map(|m| m.x + m.width).max().unwrap();
                    let bspan = (bmax - bmin).max(1);
                    let spine_y = st.geom().lane_row(0);
                    let spine_targets = vec![
                        (bmin + bspan / 5, spine_y),
                        (bmin + bspan / 2, spine_y),
                    ];
                    let (spine_boost, spine_tiles) = plan_aquilo_local_boosters(
                        &data,
                        &spine_targets,
                        &bus_tower_centers,
                        &iter_occupied,
                        &iter_blocked,
                        &grid,
                        allow_ocean,
                        24,
                        12,
                        "aquilo-booster",
                        AQUILO_BUS_THERMOSTAT_C,
                    )?;
                    if !spine_tiles.is_empty() {
                        for e in &spine_boost {
                            if e.name == HEATING_TOWER {
                                bus_tower_centers.push((e.x + 1, e.y + 1));
                                local_bus_towers.push((e.x, e.y));
                                booster_count += 1;
                            }
                            iter_occupied.extend(e.tiles());
                        }
                        build_entities.extend(spine_boost);
                        heat_sources.extend(spine_tiles.iter().copied());
                        existing_heat.extend(spine_tiles);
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
                                local_bus_towers.push((e.x, e.y));
                                booster_count += 1;
                            }
                            iter_occupied.extend(e.tiles());
                        }
                        build_entities.extend(pw_boost);
                        heat_sources.extend(pw_tiles.iter().copied());
                        existing_heat.extend(pw_tiles);
                    }
                }

                // Automatically feed each local bus booster (cryo-gap, north-bus spine, and
                // power-water approach) from the solid-fuel belt via a yellow transport-belt
                // spur so starter wooden-chest exhaustion can never re-freeze bus lanes.
                if !local_bus_towers.is_empty() {
                    let spur_sources = if !yellow_fuel_belts.is_empty() {
                        &yellow_fuel_belts
                    } else {
                        &fuel_belts
                    };
                    if !spur_sources.is_empty() {
                        let mut route_obstacles: Vec<Entity> =
                            Vec::with_capacity(entities.len() + build_entities.len());
                        route_obstacles.extend(entities.iter().cloned());
                        route_obstacles.extend(build_entities.iter().cloned());
                        for tower_tl in local_bus_towers {
                            let spur = plan_aquilo_booster_fuel_spur(
                                &data,
                                tower_tl,
                                spur_sources,
                                &route_obstacles,
                                &iter_occupied,
                                &iter_blocked,
                                &grid,
                                allow_ocean,
                            )?;
                            if !spur.is_empty() {
                                for se in &spur {
                                    let foot: Vec<Tile> = se.tiles().collect();
                                    iter_occupied.extend(foot.iter().copied());
                                    if entity_heating_kw(&se.name, &data) > 0.0 {
                                        freezing.push(foot);
                                    }
                                    route_obstacles.push(se.clone());
                                }
                                build_entities.extend(spur);
                            }
                        }
                    }
                }

                // Cover Aquilo `cargo-landing-pad` / `pad_unloader` perimeters when located away
                // from bus heating-towers so pad unloaders and export belts stay reliably thawed.
                let pad_targets: Vec<Tile> = entities
                    .iter()
                    .filter(|e| e.name == "cargo-landing-pad")
                    .map(|e| (e.x + e.w / 2, e.y + e.h / 2))
                    .collect();
                if !pad_targets.is_empty() {
                    let (pad_boost, pad_tiles) = plan_aquilo_local_boosters(
                        &data,
                        &pad_targets,
                        &bus_tower_centers,
                        &iter_occupied,
                        &iter_blocked,
                        &grid,
                        allow_ocean,
                        28,
                        12,
                        "aquilo-outpost",
                        AQUILO_OUTPOST_THERMOSTAT_C,
                    )?;
                    if !pad_tiles.is_empty() {
                        for e in &pad_boost {
                            if e.name == HEATING_TOWER {
                                bus_tower_centers.push((e.x + 1, e.y + 1));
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
                        iter_occupied.extend(e.tiles());
                    }
                    build_entities.extend(outposts);
                    heat_sources.extend(outpost_tiles.iter().copied());
                    existing_heat.extend(outpost_tiles);
                }
            }
        }

        let (mut pipe_tiles, mut unheated, mut disconnected) = plan_aquilo_heat_pipes(
            &heat_sources,
            &existing_heat,
            &freezing,
            &iter_occupied,
            &grid,
            &iter_blocked,
            allow_ocean,
        );
        // Pipeline midpoint relay booster pass: if any freezing pipe/entity (such as the
        // midpoint of a 100-tile fluorine pipeline) still sits >34 heat-pipe hops from all
        // towers, place up to 2 compact outpost relay towers near the coldest midpoints and
        // re-route heat-pipes so max_hops stays well below the thermal gradient limit.
        if !power_tiles.is_empty() && tech.recipe_enabled(HEATING_TOWER) {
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
                    if h > 38 {
                        let pt = foot[0];
                        let in_core = bus_core_box.is_some_and(|(x0, y0, x1, y1)| {
                            pt.0 >= x0 && pt.0 <= x1 && pt.1 >= y0 && pt.1 <= y1
                        });
                        far_pts.push((in_core, h, pt));
                    }
                }
            }
            far_pts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
            let mut relay_targets: Vec<Tile> = Vec::new();
            for (_, _, pt) in far_pts {
                if relay_targets.len() >= 2 {
                    break;
                }
                if relay_targets
                    .iter()
                    .all(|&(rx, ry)| (pt.0 - rx).abs() + (pt.1 - ry).abs() > 28)
                {
                    relay_targets.push(pt);
                }
            }
            if !relay_targets.is_empty() {
                let mut cur_towers: Vec<Tile> = existing_bus_towers.clone();
                cur_towers.extend(
                    build_entities
                        .iter()
                        .filter(|e| e.name == HEATING_TOWER)
                        .map(|e| (e.x + 1, e.y + 1)),
                );
                let (relays, relay_tiles) = plan_aquilo_local_boosters(
                    &data,
                    &relay_targets,
                    &cur_towers,
                    &iter_occupied,
                    &iter_blocked,
                    &grid,
                    allow_ocean,
                    8,
                    8,
                    "aquilo-outpost",
                    AQUILO_OUTPOST_THERMOSTAT_C,
                )?;
                if !relay_tiles.is_empty() {
                    booster_count += relays
                        .iter()
                        .filter(|e| e.name == HEATING_TOWER)
                        .count();
                    for e in &relays {
                        iter_occupied.extend(e.tiles());
                    }
                    build_entities.extend(relays);
                    heat_sources.extend(relay_tiles.iter().copied());
                    existing_heat.extend(relay_tiles);
                    let rerouted = plan_aquilo_heat_pipes(
                        &heat_sources,
                        &existing_heat,
                        &freezing,
                        &iter_occupied,
                        &grid,
                        &iter_blocked,
                        allow_ocean,
                    );
                    pipe_tiles = rerouted.0;
                    unheated = rerouted.1;
                    disconnected = rerouted.2;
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
            if !to_pave.is_empty() && to_pave.len() as i64 <= FILL_MAX {
                let tplan = planet_terrain_plan(&surface, &to_pave, &[], CONCRETE_ITEM, false)?;
                if tplan["bom"]
                    .as_object()
                    .is_some_and(|bom| bom.keys().all(|item| tech.recipe_enabled(item)))
                {
                    let agent = ctx.settings().agent_id;
                    for stage in tplan.list_of("stages") {
                        let mut payload = stage.clone();
                        payload["mode"] = json!("instant");
                        payload["surface"] = json!(surface);
                        payload["agent"] = json!(agent);
                        payload["request_id"] = json!(format!("{label}:ground"));
                        ctx.bridge().call("terraform", payload)?;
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
        production::layout_with_tech(&step.kind, &args, &ctx.data(), ctx.tech().as_ref())?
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
            assert_eq!(*limit, AQUILO_BUS_THERMOSTAT_C);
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
        )
        .unwrap();
        assert!(!spur.is_empty(), "expected a yellow solid-fuel spur to the spine heating-tower");

        let inserters: Vec<&Entity> = spur.iter().filter(|e| e.name == "burner-inserter").collect();
        assert_eq!(inserters.len(), 2, "expected source tap + tower feed burner-inserters");
        let gated = inserters
            .iter()
            .find(|e| e.gate.is_some())
            .expect("tower feed burner-inserter must carry thermostat gate");
        assert_eq!(
            gated.gate,
            Some((18, -4, "signal-T".into(), AQUILO_BUS_THERMOSTAT_C)),
            "thermostat gate must target spine tower center at AQUILO_BUS_THERMOSTAT_C"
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
}
