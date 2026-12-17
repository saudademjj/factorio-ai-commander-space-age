use crate::core::{Error, Json, JsonExt, Result, Tile};
use crate::geometry::templates::{
    base::{add, opposite, Entity, Port, E, N, S, W},
    fluids::{center_tile, role_fluid, sa_fluid_boxes, FBox, PIPE, PUMP, TANK},
    production,
};
use crate::logistics::LogisticsContext;
use crate::rules::GameData;
use crate::world::{Plan, PlanStep};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Endpoint {
    pub step: String,
    pub port: String,
    pub rate: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Manifold {
    /// Join all these outputs before claiming the combined supply.
    pub sources: Vec<Endpoint>,
    pub sinks: Vec<Endpoint>,
    /// Remaining rate required from outside the planned chemical cells.
    pub external_rate: f64,
    /// Positive flow which has no declared receiver; not sustainable storage.
    pub unassigned_rate: f64,
}

pub(super) fn describe(steps: &[PlanStep], data: &GameData) -> Result<BTreeMap<String, Manifold>> {
    let mut nets = BTreeMap::<String, Manifold>::new();
    let mut identities = BTreeSet::new();
    for step in steps.iter().filter(|s| s.kind == "chemical_cell") {
        let uranium_acid_src = step.params.get("_uranium_acid_source") == Some(&json!(true));
        let layout = production::layout(&step.kind, &json!(step.params), data)?;
        for port in &layout.ports {
            if !port.external || port.items.len() != 1 || !data.is_fluid(&port.items[0]) {
                continue;
            }
            let item = &port.items[0];
            if uranium_acid_src && port.kind == "out" && item == "sulfuric-acid" {
                continue;
            }
            if !identities.insert((&step.id, port.name.clone())) {
                return Err(Error::Value(format!("{} 中出现重复化工管口 {}", step.id, port.name)));
            }
            let net = nets.entry(item.clone()).or_default();
            let endpoint = Endpoint { step: step.id.clone(), port: port.name.clone(), rate: port.rate };
            match port.kind.as_str() {
                "in" => net.sinks.push(endpoint),
                "out" => net.sources.push(endpoint),
                other => return Err(Error::Value(format!("{} 化工管口方向无效：{other}", port.name))),
            }
        }
    }
    for net in nets.values_mut() {
        let supplied: f64 = net.sources.iter().map(|p| p.rate).sum();
        let required: f64 = net.sinks.iter().map(|p| p.rate).sum();
        if !supplied.is_finite() || !required.is_finite() {
            return Err(Error::Value("化工总管汇总速率溢出".into()));
        }
        let margin = 1e-8 * supplied.max(required) + 1e-9;
        if required - supplied > margin {
            net.external_rate = required - supplied;
        } else if supplied - required > margin {
            net.unassigned_rate = supplied - required;
        }
    }
    Ok(nets)
}

pub(super) fn uranium_acid_sources(steps: &[PlanStep], data: &GameData) -> Result<Vec<Endpoint>> {
    let mut out = Vec::new();
    for step in steps.iter().filter(|s| {
        s.kind == "chemical_cell" && s.params.get("_uranium_acid_source") == Some(&json!(true))
    }) {
        let layout = production::layout(&step.kind, &json!(step.params), data)?;
        for port in &layout.ports {
            if port.external
                && port.kind == "out"
                && port.items.len() == 1
                && port.items[0] == "sulfuric-acid"
            {
                out.push(Endpoint {
                    step: step.id.clone(),
                    port: port.name.clone(),
                    rate: port.rate,
                });
            }
        }
    }
    Ok(out)
}


/// Compile the isolated connections whose source and sink rates balance.
pub(super) fn construction_steps(
    cells: &[PlanStep], networks: &BTreeMap<String, Manifold>,
) -> (Vec<PlanStep>, Vec<String>) {
    let mut steps = Vec::new();
    let mut blocked = Vec::new();
    let mut ordered: Vec<_> = networks.iter().collect();
    let priority = |fluid: &str| -> i32 { match fluid {
        "heavy-oil" => 0,
        "light-oil" => 1,
        "petroleum-gas" => 2,
        "water" => 4,
        "crude-oil" => 5,
        _ => 3,
    }};
    ordered.sort_by(|(a, _), (b, _)| priority(a).cmp(&priority(b)).then_with(|| a.cmp(b)));
    for (fluid, net) in ordered {
        let has_source = !net.sources.is_empty();
        let has_sink = !net.sinks.is_empty();
        let supported = if net.unassigned_rate != 0.0 || !has_sink {
            None
        } else if has_source && net.external_rate == 0.0 {
            Some(("chemical_manifold", "专用管网"))
        } else if !has_source && net.external_rate > 0.0
            && matches!(fluid.as_str(), "water" | "crude-oil")
        {
            Some(("chemical_raw", "独立流体取料"))
        } else {
            None
        };
        let Some((kind, title)) = supported else {
            blocked.push(fluid.clone());
            continue;
        };
        let owners: BTreeSet<_> = net.sources.iter().chain(&net.sinks).map(|e| e.step.as_str()).collect();
        let needs: Vec<_> = cells.iter().filter(|s| owners.contains(s.id.as_str())).map(|s| s.id.clone()).collect();
        if needs.len() != owners.len() {
            blocked.push(fluid.clone());
            continue;
        }
        let mut step = PlanStep::new(
            &format!("s{}-{kind}", cells.len() + steps.len() + 1), kind,
            &format!("{fluid} {title}"),
        );
        step.needs = needs;
        step.params.insert("fluid".into(), json!(fluid));
        step.rate = net.sinks.iter().map(|p| p.rate).sum();
        steps.push(step);
    }
    (steps, blocked)
}

/// Check saved plans before dispatch, including plans created by earlier versions.
pub(super) fn check_platform_networks(plan: &Plan, data: &GameData) -> Result<()> {
    let networks = describe(&plan.steps, data)?;
    let (required, unresolved) = construction_steps(&plan.steps, &networks);
    if !unresolved.is_empty() {
        return Err(Error::Command(format!("平台补给站的隔离管网需求未闭合：{}", unresolved.join("、"))));
    }
    let depot = plan.steps.iter().find(|step| step.kind == "depot")
        .ok_or_else(|| Error::Command("平台化工计划缺少补给站".into()))?;
    for connection in required {
        let available = plan.steps.iter().any(|step| {
            step.kind == connection.kind && step.params.get("fluid") == connection.params.get("fluid")
                && step.needs == connection.needs && depot.needs.contains(&step.id)
        });
        if !available {
            return Err(Error::Command(format!("平台计划缺少{}的已登记接管步骤，请重新规划补给站", connection.title)));
        }
    }
    Ok(())
}

/// Staged physical port, kept in the ordinary construction journal until the
/// Mod confirms the pipe, its job identity and its only live connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct PlacedStub {
    pub port: String,
    pub fluid: String,
    #[serde(default)]
    pub rate: f64,
    pub kind: String,
    pub pipe: Tile,
    pub outward: i64,
    pub machine: String,
    pub machine_center: (f64, f64),
    pub recipe: String,
}

fn gated_tank_for_port<'a>(
    port: &Port,
    fluid: &str,
    pipe: Tile,
    machine_side: Tile,
    boxes: &[FBox],
    entities: &'a [Entity],
    data: &GameData,
) -> Option<&'a Entity> {
    if port.kind != "in" {
        return None;
    }
    let tank = entities.iter().find(|e| {
        e.name == TANK
            && role_fluid(e).as_deref() == Some(fluid)
            && sa_fluid_boxes(e, data).is_some_and(|fbs| {
                fbs.iter().flat_map(|fb| &fb.points).any(|&pt| pt == (machine_side, pipe))
            })
    })?;
    let tank_boxes = sa_fluid_boxes(tank, data)?;
    let tank_center = center_tile(tank);
    let pump_ok = entities.iter().any(|pump| {
        if pump.name != PUMP || role_fluid(pump).as_deref() != Some(fluid) {
            return false;
        }
        let Some((gx, gy, ref sig, threshold)) = pump.gate else {
            return false;
        };
        if (gx, gy) != tank_center || sig != fluid || threshold <= 0 {
            return false;
        }
        let Some(pboxes) = sa_fluid_boxes(pump, data) else {
            return false;
        };
        let Some(p_in) = pboxes.iter().find(|b| b.kind == "in") else {
            return false;
        };
        let Some(p_out) = pboxes.iter().find(|b| b.kind == "out") else {
            return false;
        };
        let feeds_from_tank = p_in.points.iter().any(|&(p_own, p_ext)| {
            tank_boxes
                .iter()
                .flat_map(|tb| &tb.points)
                .any(|&(t_own, t_ext)| t_own == p_ext && t_ext == p_own)
        });
        if !feeds_from_tank {
            return false;
        }
        p_out.points.iter().any(|&(p_own, p_ext)| {
            if boxes.iter().any(|fb| {
                fb.kind == "in"
                    && fb.fluid.as_deref() == Some(fluid)
                    && fb.points.contains(&(p_ext, p_own))
            }) {
                return true;
            }
            entities.iter().any(|elbow| {
                elbow.name == PIPE
                    && elbow.tile() == p_ext
                    && elbow.tile() != pipe
                    && role_fluid(elbow).as_deref() == Some(fluid)
                    && boxes.iter().any(|fb| {
                        fb.kind == "in"
                            && fb.fluid.as_deref() == Some(fluid)
                            && fb.points.iter().any(|&(_, ext)| ext == p_ext)
                    })
            })
        })
    });
    pump_ok.then_some(tank)
}

pub(super) fn stage_stubs(step: &mut PlanStep, ports: &[Port], entities: &[Entity], data: &GameData) -> Result<()> {
    let error = |why: &str| Error::Value(format!("{} 化工管口声明无效：{why}", step.id));
    let mut machines = entities.iter().filter(|e| e.role == "chemical-machine");
    let machine = machines.next().ok_or_else(|| error("缺少化工设备"))?;
    if machines.next().is_some() {
        return Err(error("化工设备不唯一"));
    }
    let recipe = machine.recipe.as_ref().ok_or_else(|| error("配方缺失"))?;
    let boxes = sa_fluid_boxes(machine, data).ok_or_else(|| error("没有流体接口模型"))?;
    let mut stubs = Vec::new();
    let mut tiles = BTreeSet::new();
    for port in ports.iter().filter(|p| p.external && p.items.iter().any(|i| data.is_fluid(i))) {
        if port.items.len() != 1 || !matches!(port.kind.as_str(), "in" | "out")
            || ![N, E, S, W].contains(&port.d) || !tiles.insert(port.tile())
        {
            return Err(error(&port.name));
        }
        let fluid = &port.items[0];
        let outward = if port.kind == "in" { opposite(port.d) } else { port.d };
        let pipe = port.tile();
        let machine_side = add(pipe, opposite(outward), 1);
        if entities.iter().filter(|e| e.name == PIPE && e.tile() == pipe && role_fluid(e).as_ref() == Some(fluid)).count() != 1 {
            return Err(error(&port.name));
        }
        let (stub_machine, stub_center, stub_recipe) = if boxes.iter().any(|fb| {
            fb.kind == port.kind && fb.fluid.as_ref() == Some(fluid)
                && fb.points.contains(&(machine_side, pipe))
        }) {
            (machine.name.clone(), machine.center(), recipe.clone())
        } else if let Some(tank) = gated_tank_for_port(port, fluid, pipe, machine_side, &boxes, entities, data) {
            (tank.name.clone(), tank.center(), String::new())
        } else {
            return Err(error(&port.name));
        };
        stubs.push(PlacedStub {
            port: port.name.clone(), fluid: fluid.clone(), rate: port.rate, kind: port.kind.clone(), pipe, outward,
            machine: stub_machine, machine_center: stub_center, recipe: stub_recipe,
        });
    }
    if stubs.len() != boxes.len() || stubs.is_empty() || stubs.len() > 256 {
        return Err(error("流体接口数据不完整"));
    }
    step.params.insert("_chemical_stubs".into(), serde_json::to_value(stubs)?);
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub(super) struct LiveStub {
    pub unit: u64,
    pub job: i64,
    pub original_job: Option<i64>,
    pub machine_unit: u64,
    pub machine_job: i64,
    pub machine_original_job: Option<i64>,
}

fn observe_stub(surface: &str, stub: &PlacedStub, row: &Json, job: i64, unit: Option<u64>, rebuilt: bool) -> Option<LiveStub> {
    // On Aquilo, freshly placed frozen pipes return nil for `get_fluid_segment_id(1)`
    // (`status = "unknown_segment"`) AND empty `{}` for `fluidbox.get_connections(1)`
    // until heated, while physical `(x, y)`, `name`, `unit`, and `build_job` remain exact.
    let aquilo_frozen = crate::rules::surface_ctx::canonical_planet(surface) == "aquilo"
        && row["status"] == "unknown_segment"
        && row["segment"].is_null();
    let from_job = |part: &Json| part["build_job"] == job || part["original_build_job"] == job;
    if aquilo_frozen && row["connections"].as_array().is_none_or(Vec::is_empty) {
        if row["x"] != stub.pipe.0 || row["y"] != stub.pipe.1 || row["name"] != PIPE {
            return None;
        }
        let pipe_unit = row["unit"].as_u64().filter(|&u| u > 0)?;
        let pipe_job = row["build_job"].as_i64().filter(|&j| j > 0)?;
        let orig_job = row["original_build_job"].as_i64().filter(|n| *n > 0);
        if (!rebuilt && !from_job(row))
            || (pipe_job == job && unit.is_some_and(|old| old != pipe_unit))
        {
            return None;
        }
        return Some(LiveStub {
            unit: pipe_unit,
            job: pipe_job,
            original_job: orig_job,
            machine_unit: 0,
            machine_job: pipe_job,
            machine_original_job: orig_job,
        });
    }
    let mut matching = row["connections"].as_array()?.iter();
    let machine = matching.next()?;
    let recipe_matches = if stub.recipe.is_empty() {
        machine["recipe"].is_null()
    } else {
        machine["recipe"] == stub.recipe
    };
    let status_ok = (row["status"] == "ok" && row["segment"].as_u64().is_some_and(|v| v > 0))
        || aquilo_frozen;
    if matching.next().is_some() || row["x"] != stub.pipe.0 || row["y"] != stub.pipe.1
        || row["name"] != PIPE || !status_ok
        || machine["name"] != stub.machine || !recipe_matches
        || machine["x"].as_f64() != Some(stub.machine_center.0) || machine["y"].as_f64() != Some(stub.machine_center.1)
    {
        return None;
    }
    let live = LiveStub {
        unit: row["unit"].as_u64()?,
        job: row["build_job"].as_i64()?,
        original_job: row["original_build_job"].as_i64().filter(|n| *n > 0),
        machine_unit: machine["unit"].as_u64()?,
        machine_job: machine["build_job"].as_i64()?,
        machine_original_job: machine["original_build_job"].as_i64().filter(|n| *n > 0),
    };
    if live.unit == 0 || live.machine_unit == 0 || live.unit == live.machine_unit
        || live.job <= 0 || live.machine_job <= 0
        || (!rebuilt && (!from_job(row) || !from_job(machine)))
        || (live.job == job && unit.is_some_and(|old| old != live.unit))
    {
        return None;
    }
    Some(live)
}

pub(super) fn confirm_recorded_stub(
    ctx: &LogisticsContext, district: &str, module: &str, stub: &PlacedStub, job: i64, unit: u64, row: &Json,
) -> Result<LiveStub> {
    let surface = ctx.surface();
    if let Some(live) = observe_stub(&surface, stub, row, job, Some(unit), false) {
        return Ok(live);
    }
    // Defense repair can rebuild a pipe separately from its machine. Require
    // the Mod's ownership of both live units and the exact module's ledger
    // entries, independent of the game's short-lived construction job list.
    let recorded = ctx.with_snap(|snapshot| {
        let owned = || snapshot.assets.assets.values().filter(|a| {
            a.owner == "ai" && a.district_id == district && a.module_id == module
        });
        owned().any(|a| a.name == PIPE && (a.x, a.y) == stub.pipe)
            && owned().any(|a| a.name == stub.machine
                && (a.x as f64 + a.w as f64 / 2., a.y as f64 + a.h as f64 / 2.) == stub.machine_center)
    }).unwrap_or(false);
    if recorded {
        if let Some(live) = observe_stub(&surface, stub, row, job, Some(unit), true) {
            return Ok(live);
        }
    }
    Err(Error::Command(format!("{module} 的化工管口 {} {:?} 缺失、未获授权或已接入其他管线", stub.port, stub.pipe)))
}

fn verify_stub_snapshot(surface: &str, job: i64, stubs: &[PlacedStub], observed: &Json) -> Result<Vec<u64>> {
    let error = |why: &str| Error::Command(format!("未确认施工任务 {job} 的管口：{why}"));
    if job <= 0 || stubs.is_empty() || observed["surface"] != surface || observed["tick"].as_u64().is_none() {
        return Err(error("缺少本地表面或施工任务的现场读数"));
    }
    let rows = observed["rows"].as_array().filter(|r| r.len() == stubs.len()).ok_or_else(|| error("读数不完整"))?;
    let is_aquilo = crate::rules::surface_ctx::canonical_planet(surface) == "aquilo";
    let mut units = BTreeSet::new();
    let mut segments = BTreeSet::new();
    let mut units_in_order = Vec::with_capacity(rows.len());
    for (stub, row) in stubs.iter().zip(rows) {
        let live = observe_stub(surface, stub, row, job, None, false).ok_or_else(|| error(&stub.port))?;
        if !units.insert(live.unit) {
            return Err(error(&stub.port));
        }
        if let Some(seg) = row["segment"].as_u64().filter(|&v| v > 0) {
            if !segments.insert(seg) {
                return Err(error(&stub.port));
            }
        } else if !(is_aquilo && row["status"] == "unknown_segment") {
            return Err(error(&stub.port));
        }
        units_in_order.push(live.unit);
    }
    Ok(units_in_order)
}

/// Returns true if this staged chemical cell includes a fluid storage-tank
/// circuit gate (`fluid_gate` step parameter or any entity gate spec).
pub(super) fn proposal_has_fluid_gate(proposal: &super::placement::Proposal) -> bool {
    proposal.step.params.get("fluid_gate").is_some_and(|v| !v.is_null())
        || proposal.request["entities"].as_array().is_some_and(|ents| {
            ents.iter().any(|e| {
                e.get("g").is_some_and(|v| !v.is_null())
                    || e.get("gate").is_some_and(|v| !v.is_null())
            })
        })
}

/// Called only for freshly built (not ghost) cells before committing their
/// placement delta. A later manifold may rely on the stored unit witness.
pub(super) fn confirm_stubs(
    ctx: &LogisticsContext, proposal: &super::placement::Proposal, job: i64, verify_layout: bool,
) -> Result<Vec<u64>> {
    if verify_layout && proposal_has_fluid_gate(proposal) {
        return Err(Error::Command(
            "带流体储罐闸门的化工施工任务已过期，当前接口无法核验泵的红线、信号、比较符与阈值，留待核对".into(),
        ));
    }
    let stubs: Vec<PlacedStub> = serde_json::from_value(proposal.step.params.get("_chemical_stubs").cloned().unwrap_or(Json::Null))?;
    let positions: Vec<_> = stubs.iter().map(|s| s.pipe).collect();
    let surface = ctx.surface();
    let collect = || ctx.bridge().call("fluid_segments", json!({"surface":surface, "positions":positions}));
    let validate = |observed: &Json| -> Result<Vec<u64>> {
        let witness = verify_stub_snapshot(&surface, job, &stubs, observed)?;
        if verify_layout {
            let positions = proposal.request["entities"].as_array().filter(|e| !e.is_empty())
                .ok_or_else(|| Error::Command("原化工施工记录缺少实体布局".into()))?;
            let check = ctx.bridge().call("check_placement", proposal.request.clone())?;
            if check["preflight"]["exists"].as_u64() != Some(positions.len() as u64) {
                return Err(Error::Command("原化工施工任务已过期，当前布局未全部恢复为实体".into()));
            }
        }
        Ok(witness)
    };
    let observed = collect()?;
    let error = match validate(&observed) {
        Ok(witness) => return Ok(witness),
        Err(error) => error,
    };
    if !restore_build_ghosts(ctx, proposal, job, &observed)? {
        return Err(error);
    }
    validate(&collect()?)
}

pub(super) fn restore_build_ghosts(
    ctx: &LogisticsContext, proposal: &super::placement::Proposal, job: i64, observed: &Json,
) -> Result<bool> {
    if proposal.request["mode"] != "instant" || observed["owned_job_restore"] != true
        || proposal.request["entities"].as_array().is_none_or(Vec::is_empty)
    {
        return Ok(false);
    }
    // The game filters the exact staged specs to ghosts from this job. This
    // remains safe after a timeout or partial rebuild, with no bus replay.
    let repair = ctx.bridge().call("build", json!({
        "surface":ctx.surface(),"mode":"instant","atomic":false,"restore_from_job":job,
        "entities":proposal.request["entities"],
        "label":format!("{}:restore", proposal.request["label"].as_str().unwrap_or("chemical-cell")),
    }))?;
    let Some(repair_job) = repair["job"].as_i64().filter(|_| repair["accepted"] == true) else { return Ok(false) };
    let status = ctx.wait_job(repair_job, 30.0)?;
    if !status.list_of("gate_failed").is_empty() {
        return Err(Error::Command(format!(
            "恢复施工任务 {repair_job} 的流体闸门接线失败，留待核对"
        )));
    }
    Ok(status["state"] == "done")
}

pub(super) fn confirm_port(ctx: &LogisticsContext, district: &str, step: &PlanStep, job: i64, port: &str, kind: &str) -> Result<()> {
    let stubs: Vec<PlacedStub> = serde_json::from_value(step.params.get("_chemical_stubs").cloned().unwrap_or(Json::Null))?;
    let Some(stub) = stubs.iter().find(|stub| stub.port == port && stub.kind == kind) else {
        return Err(Error::Command(format!("{} 没有登记化工管口 {port}", step.id)));
    };
    let surface = ctx.surface();
    let observed = ctx.bridge().call("fluid_segments", json!({"surface":surface, "positions":[stub.pipe]}))?;
    if observed["surface"] != surface || observed["tick"].as_u64().is_none()
        || observed["rows"].as_array().is_none_or(|r| r.len() != 1)
    {
        return Err(Error::Command(format!("{} 的化工管口 {port} 缺少现场读数", step.id)));
    }
    confirm_port_reading(ctx, district, step, job, port, kind, &observed["rows"][0])
}

pub(super) fn confirm_port_reading(
    ctx: &LogisticsContext, district: &str, step: &PlanStep, job: i64,
    port: &str, kind: &str, reading: &Json,
) -> Result<()> {
    let stubs: Vec<PlacedStub> = serde_json::from_value(step.params.get("_chemical_stubs").cloned().unwrap_or(Json::Null))?;
    let (index, stub) = stubs.iter().enumerate().find(|(_, stub)| stub.port == port && stub.kind == kind)
        .ok_or_else(|| Error::Command(format!("{} 没有登记化工管口 {port}", step.id)))?;
    let module = step.module_id.as_deref().ok_or_else(|| Error::Command(format!("{} 没有所属模组", step.id)))?;
    let unit = step.params.get("_chemical_stub_units").and_then(|v| v[index].as_u64())
        .filter(|u| *u > 0).ok_or_else(|| Error::Command(format!("{} 的化工管口 {port} 没有实体记录", step.id)))?;
    confirm_recorded_stub(ctx, district, module, stub, job, unit, reading)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::templates::chemical::ChemicalCell;
    use indexmap::IndexMap;

    #[test]
    fn construction_steps_keep_owned_dependencies_and_refuse_partial_sources() {
        let cells = [
            PlanStep::new("refinery", "chemical_cell", ""),
            PlanStep::new("cracker", "chemical_cell", ""),
            PlanStep::new("plastic", "chemical_cell", ""),
        ];
        let ep = |step: &str, port: &str| Endpoint {step:step.into(), port:port.into(), rate:1.0};
        let networks = BTreeMap::from([
            ("heavy-oil".into(), Manifold {
                sources: vec![ep("refinery","out")], sinks: vec![ep("cracker","in")],
                ..Manifold::default()
            }),
            ("petroleum-gas".into(), Manifold {
                sources: vec![ep("refinery","out")], sinks: vec![ep("plastic","in")],
                external_rate: 1.0, ..Manifold::default()
            }),
            ("water".into(), Manifold {
                sinks: vec![ep("cracker","a"),ep("cracker","b"),ep("refinery","in")],
                external_rate: 3.0, ..Manifold::default()
            }),
            ("crude-oil".into(), Manifold {
                sinks: vec![ep("refinery","in")], external_rate: 1.0, ..Manifold::default()
            }),
            ("lubricant".into(), Manifold {
                sources: vec![ep("refinery","out")], sinks: vec![ep("missing","in")],
                ..Manifold::default()
            }),
        ]);
        let (steps, blocked) = construction_steps(&cells,&networks);
        assert_eq!(blocked, ["petroleum-gas","lubricant"]);
        assert_eq!(steps.iter().map(|s|s.kind.as_str()).collect::<Vec<_>>(),
                   ["chemical_manifold","chemical_raw","chemical_raw"]);
        assert_eq!(steps.iter().map(|s|s.params["fluid"].as_str().unwrap()).collect::<Vec<_>>(),
                   ["heavy-oil","water","crude-oil"]);
        assert_eq!(steps[0].needs, ["refinery","cracker"]);
        assert_eq!(steps[1].needs, ["refinery","cracker"]);
        assert_eq!(steps[1].rate, 3.0);
        assert_eq!(steps[2].needs, ["refinery"]);
    }

    #[test]
    fn staged_cell_requires_original_job_and_only_matching_recipe_contact() {
        let data = crate::rules::gamedata::bundled_space_age();
        let rec = &data.recipes["basic-oil-processing"];
        let spec = ChemicalCell {
            recipe: "basic-oil-processing".into(), machine: "oil-refinery".into(),
            inputs: rec.ingredients.iter().map(|a| (a.name.clone(), a.amount)).collect(),
            outputs: rec.products.iter().map(|a| (a.name.clone(), a.amount)).collect(),
            belt: "transport-belt".into(), inserter: "inserter".into(),
            pole: "small-electric-pole".into(), modules: vec![],
        };
        let layout = crate::geometry::templates::chemical::build(&spec, &data).unwrap().moved(35, -14);
        let mut step = PlanStep::new("refinery", "chemical_cell", "refinery");
        stage_stubs(&mut step, &layout.ports, &layout.entities, &data).unwrap();
        let stubs: Vec<PlacedStub> = serde_json::from_value(step.params["_chemical_stubs"].clone()).unwrap();
        assert_eq!(stubs.len(), 2);
        assert!(stubs.iter().any(|s| s.kind == "in" && s.fluid == "crude-oil"));
        assert!(stubs.iter().any(|s| s.kind == "out" && s.fluid == "petroleum-gas"));
        let rows: Vec<_> = stubs.iter().enumerate().map(|(i, s)| json!({
            "x": s.pipe.0, "y": s.pipe.1, "status": "ok", "name": "pipe",
            "segment": 30+i, "unit": 41+i, "build_job": 18,
            "connections": [{
                "unit": 40, "name": s.machine, "recipe": s.recipe, "build_job": 18,
                "x": s.machine_center.0, "y": s.machine_center.1,
            }]
        })).collect();
        let witnessed = json!({"surface":"nauvis","tick":100,"rows":rows});
        assert_eq!(verify_stub_snapshot("nauvis",18,&stubs,&witnessed).unwrap(), [41,42]);
        assert!(verify_stub_snapshot("nauvis",19,&stubs,&witnessed).is_err());
        let mut replacement = witnessed["rows"][0].clone();
        replacement["unit"] = json!(71);
        replacement["build_job"] = json!(83);
        assert!(observe_stub("nauvis", &stubs[0], &replacement, 18, Some(41), false).is_none());
        let observed = observe_stub("nauvis", &stubs[0], &replacement, 18, Some(41), true).unwrap();
        assert_eq!((observed.unit, observed.job, observed.machine_unit, observed.machine_job), (71, 83, 40, 18));
        replacement["connections"][0]["build_job"] = Json::Null;
        assert!(observe_stub("nauvis", &stubs[0], &replacement, 18, Some(41), true).is_none());
        // On Aquilo, freshly placed frozen pipes return status="unknown_segment", segment=null,
        // and empty connections `{}` while retaining exact physical unit/build_job; Nauvis rejects.
        let mut frozen = witnessed.clone();
        frozen["surface"] = json!("aquilo");
        for row in frozen["rows"].as_array_mut().unwrap() {
            row["status"] = json!("unknown_segment");
            row["segment"] = Json::Null;
            row["connections"] = json!({});
        }
        assert_eq!(verify_stub_snapshot("aquilo", 18, &stubs, &frozen).unwrap(), [41, 42]);
        frozen["surface"] = json!("nauvis");
        assert!(verify_stub_snapshot("nauvis", 18, &stubs, &frozen).is_err());
        for (field, change) in [
            ("segment", json!(31)), ("x", json!(999)), ("unit", json!(42)),
            ("connections", json!([])), ("build_job", Json::Null)
        ] {
            let mut wrong = witnessed.clone();
            wrong["rows"][0][field] = change;
            assert!(verify_stub_snapshot("nauvis",18,&stubs,&wrong).is_err(), "{field}");
        }
        let mut wrong = witnessed.clone();
        wrong["rows"][0]["connections"][0]["recipe"] = json!("advanced-oil-processing");
        assert!(verify_stub_snapshot("nauvis",18,&stubs,&wrong).is_err());
        let mut wrong = witnessed;
        wrong["rows"][0]["connections"].as_array_mut().unwrap().push(json!({"name":"pipe","unit":56}));
        assert!(verify_stub_snapshot("nauvis",18,&stubs,&wrong).is_err());
    }

    #[test]
    fn refinery_and_cracker_keep_distinct_sources_in_one_gas_manifold() {
        let data = crate::rules::gamedata::bundled_space_age();
        let cell = |id: &str, recipe: &str, machine: &str, crafts: f64| {
            let rec = &data.recipes[recipe];
            let amounts = |terms: &[crate::rules::gamedata::Amount]| {
                terms.iter().map(|a| (a.name.clone(), a.amount * crafts)).collect::<IndexMap<_, _>>()
            };
            let spec = ChemicalCell {
                recipe: recipe.into(), machine: machine.into(),
                inputs: amounts(&rec.ingredients), outputs: amounts(&rec.products),
                belt: "transport-belt".into(), inserter: "inserter".into(),
                pole: "small-electric-pole".into(), modules: vec![],
            };
            let mut s = PlanStep::new(id, "chemical_cell", id);
            s.params = crate::world::store::map_from(json!(spec));
            s
        };
        let refinery = cell("refinery", "advanced-oil-processing", "oil-refinery", 1.0);
        let cracker = cell("cracker", "light-oil-cracking", "chemical-plant", 1.0);
        let plastic = cell("plastic", "plastic-bar", "chemical-plant", 5.0);
        let nets = describe(&[refinery, cracker, plastic], &data).unwrap();
        let gas = &nets["petroleum-gas"];
        assert_eq!(gas.sources.iter().map(|e| e.step.as_str()).collect::<Vec<_>>(), ["refinery", "cracker"]);
        assert_eq!(gas.sinks.len(), 1);
        assert_eq!(gas.sinks[0].step, "plastic");
        assert!(gas.sinks[0].rate > gas.sources[0].rate && gas.sinks[0].rate > gas.sources[1].rate);
        assert_eq!(gas.external_rate, 25.0);
        assert_eq!(gas.unassigned_rate, 0.0);
        assert!(nets["water"].external_rate > 0.0);
        assert!(nets["heavy-oil"].unassigned_rate > 0.0);
        assert!(!nets.contains_key("plastic-bar"));
    }

    #[test]
    fn closed_oil_cracking_chain_leaves_zero_heavy_oil_surplus() {
        let data = crate::rules::gamedata::bundled_space_age();
        let cell = |id: &str, recipe: &str, machine: &str, crafts: f64| {
            let rec = &data.recipes[recipe];
            let amounts = |terms: &[crate::rules::gamedata::Amount]| {
                terms.iter().map(|a| (a.name.clone(), a.amount * crafts)).collect::<IndexMap<_, _>>()
            };
            let spec = ChemicalCell {
                recipe: recipe.into(), machine: machine.into(),
                inputs: amounts(&rec.ingredients), outputs: amounts(&rec.products),
                belt: "fast-transport-belt".into(), inserter: "fast-inserter".into(),
                pole: "medium-electric-pole".into(), modules: vec![],
            };
            let mut s = PlanStep::new(id, "chemical_cell", id);
            s.params = crate::world::store::map_from(json!(spec));
            s
        };
        // 1.0 craft/s advanced-oil-processing -> 25 heavy, 45 light, 55 gas
        // 0.625 craft/s heavy-oil-cracking -> consumes 25 heavy, makes 18.75 light
        // 2.125 craft/s light-oil-cracking -> consumes 63.75 light, makes 42.5 gas
        // 4.875 craft/s solid-fuel-from-petroleum-gas -> consumes 97.5 gas
        let steps = vec![
            cell("refinery", "advanced-oil-processing", "oil-refinery", 1.0),
            cell("hcrack", "heavy-oil-cracking", "chemical-plant", 0.625),
            cell("lcrack", "light-oil-cracking", "chemical-plant", 2.125),
            cell("fuel", "solid-fuel-from-petroleum-gas", "chemical-plant", 4.875),
        ];
        let nets = describe(&steps, &data).unwrap();
        for fluid in ["heavy-oil", "light-oil", "petroleum-gas"] {
            assert_eq!(nets[fluid].unassigned_rate, 0.0, "{fluid} surplus");
            assert_eq!(nets[fluid].external_rate, 0.0, "{fluid} deficit");
        }
        let (built, blocked) = construction_steps(&steps, &nets);
        assert!(blocked.is_empty(), "blocked={blocked:?}");
        assert_eq!(
            built.iter().map(|s| (s.kind.as_str(), s.params["fluid"].as_str().unwrap())).collect::<Vec<_>>(),
            vec![
                ("chemical_manifold", "heavy-oil"),
                ("chemical_manifold", "light-oil"),
                ("chemical_manifold", "petroleum-gas"),
                ("chemical_raw", "water"),
                ("chemical_raw", "crude-oil"),
            ]
        );
    }

    #[test]
    fn gated_cracking_cell_stages_tank_stub_and_verifies_live_snapshot() {
        use crate::geometry::templates::chemical::{self, FluidGate, DEFAULT_CRACK_GATE_THRESHOLD};
        let data = crate::rules::gamedata::bundled_space_age();
        let rec = &data.recipes["heavy-oil-cracking"];
        let spec = ChemicalCell {
            recipe: "heavy-oil-cracking".into(), machine: "chemical-plant".into(),
            inputs: rec.ingredients.iter().map(|a| (a.name.clone(), a.amount)).collect(),
            outputs: rec.products.iter().map(|a| (a.name.clone(), a.amount)).collect(),
            belt: "fast-transport-belt".into(), inserter: "fast-inserter".into(),
            pole: "small-electric-pole".into(), modules: vec![],
        };
        let gate = FluidGate { fluid: "heavy-oil".into(), threshold: DEFAULT_CRACK_GATE_THRESHOLD };
        let layout = chemical::build_gated(&spec, &data, &gate, false).unwrap().moved(40, -12);
        let mut step = PlanStep::new("hcrack", "chemical_cell", "hcrack");
        stage_stubs(&mut step, &layout.ports, &layout.entities, &data).unwrap();
        let stubs: Vec<PlacedStub> = serde_json::from_value(step.params["_chemical_stubs"].clone()).unwrap();
        assert_eq!(stubs.len(), 3);
        let heavy = stubs.iter().find(|s| s.fluid == "heavy-oil").unwrap();
        assert_eq!(heavy.machine, TANK);
        assert!(heavy.recipe.is_empty());
        let water = stubs.iter().find(|s| s.fluid == "water").unwrap();
        assert_eq!(water.machine, "chemical-plant");
        assert_eq!(water.recipe, "heavy-oil-cracking");

        let rows: Vec<_> = stubs.iter().enumerate().map(|(i, s)| {
            let mut conn = json!({
                "unit": if s.machine == TANK { 50 } else { 40 },
                "name": s.machine, "build_job": 25,
                "x": s.machine_center.0, "y": s.machine_center.1,
            });
            if !s.recipe.is_empty() {
                conn["recipe"] = json!(s.recipe);
            }
            json!({
                "x": s.pipe.0, "y": s.pipe.1, "status": "ok", "name": "pipe",
                "segment": 60 + i, "unit": 70 + i, "build_job": 25,
                "connections": [conn]
            })
        }).collect();
        let witnessed = json!({"surface": "nauvis", "tick": 200, "rows": rows});
        assert_eq!(verify_stub_snapshot("nauvis", 25, &stubs, &witnessed).unwrap(), [70, 71, 72]);

        // Tampering with the tank stub (unexpected recipe or extra pipe connection) must fail.
        let hi = stubs.iter().position(|s| s.fluid == "heavy-oil").unwrap();
        let mut wrong = witnessed.clone();
        wrong["rows"][hi]["connections"][0]["recipe"] = json!("heavy-oil-cracking");
        assert!(verify_stub_snapshot("nauvis", 25, &stubs, &wrong).is_err());
        let mut extra = witnessed;
        extra["rows"][hi]["connections"].as_array_mut().unwrap().push(json!({"name": "pipe", "unit": 99}));
        assert!(verify_stub_snapshot("nauvis", 25, &stubs, &extra).is_err());
    }

    #[test]
    fn confirm_stubs_rejects_expired_gated_cell_and_gate_failed_restore() {
        use crate::core::{Bridge, Settings};
        use crate::geometry::templates::chemical::{self, FluidGate, DEFAULT_CRACK_GATE_THRESHOLD};
        use crate::perception::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::WorldTransaction;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, RwLock,
        };

        struct RestoreGateBridge {
            fluid_calls: AtomicUsize,
            build_calls: AtomicUsize,
            missing_first: Json,
            valid_after: Json,
        }

        impl Bridge for RestoreGateBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                match cmd {
                    "fluid_segments" => {
                        let n = self.fluid_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(if n == 0 { self.missing_first.clone() } else { self.valid_after.clone() })
                    }
                    "build" => {
                        self.build_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"accepted": true, "job": 99}))
                    }
                    "job_status" => Ok(json!({
                        "id": 99,
                        "state": "done",
                        "gate_failed": [{"name": "pump", "x": 49.0, "y": -7.5, "src": [51.5, -6.5]}],
                    })),
                    other => Err(Error::Command(format!("unexpected mock call: {other}"))),
                }
            }
        }

        let data = crate::rules::gamedata::bundled_space_age();
        let rec = &data.recipes["heavy-oil-cracking"];
        let spec = ChemicalCell {
            recipe: "heavy-oil-cracking".into(),
            machine: "chemical-plant".into(),
            inputs: rec.ingredients.iter().map(|a| (a.name.clone(), a.amount)).collect(),
            outputs: rec.products.iter().map(|a| (a.name.clone(), a.amount)).collect(),
            belt: "fast-transport-belt".into(),
            inserter: "fast-inserter".into(),
            pole: "small-electric-pole".into(),
            modules: vec![],
        };
        let gate = FluidGate { fluid: "heavy-oil".into(), threshold: DEFAULT_CRACK_GATE_THRESHOLD };
        let layout = chemical::build_gated(&spec, &data, &gate, false).unwrap().moved(40, -12);
        let mut step = PlanStep::new("hcrack", "chemical_cell", "hcrack");
        step.params.insert("fluid_gate".into(), json!(gate));
        stage_stubs(&mut step, &layout.ports, &layout.entities, &data).unwrap();
        let stubs: Vec<PlacedStub> = serde_json::from_value(step.params["_chemical_stubs"].clone()).unwrap();
        let entity_specs: Vec<Json> = layout.entities.iter().map(Entity::to_spec).collect();
        let proposal = super::super::placement::Proposal {
            step,
            delta: WorldTransaction::new("test"),
            request: json!({
                "surface": "nauvis",
                "mode": "instant",
                "label": "p1:hcrack",
                "entities": entity_specs,
            }),
        };
        assert!(proposal_has_fluid_gate(&proposal));

        let valid_rows: Vec<Json> = stubs.iter().enumerate().map(|(i, s)| {
            let mut conn = json!({
                "unit": if s.machine == TANK { 50 } else { 40 },
                "name": s.machine, "build_job": 25,
                "x": s.machine_center.0, "y": s.machine_center.1,
            });
            if !s.recipe.is_empty() {
                conn["recipe"] = json!(s.recipe);
            }
            json!({
                "x": s.pipe.0, "y": s.pipe.1, "status": "ok", "name": "pipe",
                "segment": 60 + i, "unit": 70 + i, "build_job": 25,
                "connections": [conn],
            })
        }).collect();
        let mut missing_rows = valid_rows.clone();
        missing_rows[0]["status"] = json!("missing");
        let bridge = Arc::new(RestoreGateBridge {
            fluid_calls: AtomicUsize::new(0),
            build_calls: AtomicUsize::new(0),
            missing_first: json!({"surface": "nauvis", "tick": 200, "rows": missing_rows, "owned_job_restore": true}),
            valid_after: json!({"surface": "nauvis", "tick": 201, "rows": valid_rows, "owned_job_restore": true}),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            ..Default::default()
        }));
        let bridge_dyn: Arc<dyn Bridge> = bridge.clone();
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge_dyn,
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, None, None, None);

        // 1) Expired-job layout verification must refuse gated chemical_cell without issuing restore build.
        let expired_err = confirm_stubs(&ctx, &proposal, 25, true).unwrap_err().to_string();
        assert!(expired_err.contains("闸门"), "unexpected expired err: {expired_err}");
        assert_eq!(bridge.build_calls.load(Ordering::SeqCst), 0);

        // 2) Ghost restore returning gate_failed must fail even if pipes/tank look valid afterward.
        let restore_err = confirm_stubs(&ctx, &proposal, 25, false).unwrap_err().to_string();
        assert!(restore_err.contains("流体闸门接线失败"), "unexpected restore err: {restore_err}");
        assert_eq!(bridge.build_calls.load(Ordering::SeqCst), 1);
    }
}
