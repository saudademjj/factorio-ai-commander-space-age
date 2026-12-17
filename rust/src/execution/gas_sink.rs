use super::{
    bootstrap,
    chemical_network::PlacedStub,
    district, plan_run, planning,
    power::{self, AnchorPowerStatus},
    retrofits,
};
use crate::core::{BuildMode, Error, Json, JsonExt, Result, Tile};
use crate::geometry::{
    bus_layout::{BusState, ModuleRec},
    templates::{
        base::{add, Entity, Layout, Port, E, N, S, W},
        fluids::{check_sa_fluids, fluid_role, role_fluid, PIPE, PUMP, TANK},
        sa_machines::ensure_connected_power,
    },
};
use crate::logistics::{fluid::FluidSupplier, mining::Supplier, LogisticsContext};
use crate::rules::GameData;
use crate::world::{PlanRecord, PlanStep, WorldTransaction};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};

const GAS: &str = "petroleum-gas";
const RECIPE: &str = "solid-fuel-from-petroleum-gas";
const GATE: i64 = 20_000;
const PRODUCT_PREFIX: &str = "retrofit:gas-sink:";
// Strict inner wait bounds so worst-case additive (<=180s) + water (<=180s + 30s)
// + power link (<=120s) stays strictly below 600s and well inside outer timeout_s=900.
const GAS_SINK_STEP_TIMEOUT_S: f64 = 180.0;
const GAS_SINK_POWER_TIMEOUT_S: f64 = 120.0;

#[derive(Debug, Clone, Deserialize)]
struct ManifoldRootRecord {
    stub: PlacedStub,
    unit: u64,
    job: i64,
    #[serde(default)]
    original_job: Option<i64>,
    #[serde(default)]
    machine_unit: u64,
    #[serde(default)]
    machine_job: Option<i64>,
    #[serde(default)]
    machine_original_job: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
struct ManifoldTopologyView {
    #[serde(default)]
    roots: Vec<ManifoldRootRecord>,
    #[serde(default)]
    added: Vec<Entity>,
}

#[derive(Debug, Clone, PartialEq)]
struct ExpectedMachine {
    name: String,
    center: (f64, f64),
    recipe: String,
    job: Option<i64>,
    unit: Option<u64>,
    original_job: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
struct PipeExpectation {
    pipe: Tile,
    job: Option<i64>,
    unit: Option<u64>,
    original_job: Option<i64>,
    machine: Option<ExpectedMachine>,
}

/// Same physical provenance check used by `chemical_manifold::matches_build`:
/// accepts the exact recorded `(job, unit)` or a legitimate defense/repair rebuild
/// carrying the recorded `original_build_job`, while rejecting same-tile pipes
/// placed by an unrelated AI job or player.
fn matches_build(row: &Json, job: i64, unit: Option<u64>, original: Option<i64>) -> bool {
    let Some(built) = row["build_job"].as_i64().filter(|n| *n > 0) else {
        return false;
    };
    if built == job {
        return unit.is_none_or(|u| row["unit"].as_u64() == Some(u));
    }
    row["original_build_job"].as_i64() == Some(original.unwrap_or(job))
}

fn matches_optional_build(
    row: &Json,
    job: Option<i64>,
    unit: Option<u64>,
    original: Option<i64>,
) -> bool {
    match job {
        Some(j) if j > 0 => matches_build(row, j, unit, original),
        _ => row["build_job"].as_i64().is_some_and(|j| j > 0),
    }
}

fn machine_contact_matches(expected: &ExpectedMachine, contact: &Json, pipe_unit: u64) -> bool {
    let recipe_matches = if expected.recipe.is_empty() {
        contact["recipe"].is_null()
    } else {
        contact["recipe"].as_str() == Some(expected.recipe.as_str())
    };
    contact["name"].as_str() == Some(expected.name.as_str())
        && recipe_matches
        && matches_optional_build(contact, expected.job, expected.unit, expected.original_job)
        && contact["x"].as_f64() == Some(expected.center.0)
        && contact["y"].as_f64() == Some(expected.center.1)
        && contact["unit"]
            .as_u64()
            .is_some_and(|u| u > 0 && u != pipe_unit)
}

fn find_owner_plan_and_step<'a>(
    module_id: &str,
    district_id: &str,
    plans: &'a IndexMap<String, PlanRecord>,
) -> Option<(&'a PlanRecord, &'a PlanStep)> {
    plans
        .values()
        .filter(|r| r.plan.district_id == district_id)
        .find_map(|r| {
            r.plan
                .steps
                .iter()
                .find(|s| s.module_id.as_deref() == Some(module_id))
                .map(|s| (r, s))
        })
}

fn collect_refinery_root_expectations(
    module: &ModuleRec,
    district_id: &str,
    plans: &IndexMap<String, PlanRecord>,
) -> Result<(Vec<PipeExpectation>, Vec<Tile>, Option<i64>)> {
    if let Some((record, owner_step)) = find_owner_plan_and_step(&module.id, district_id, plans) {
        if owner_step.params.contains_key("_chemical_stubs") {
            let owner_job = owner_step.job.filter(|&j| j > 0).ok_or_else(|| {
                Error::Command("炼油块缺少可核对的原施工任务号，无法验证石油气管口归属".into())
            })?;
            let stubs: Vec<PlacedStub> =
                serde_json::from_value(owner_step.params["_chemical_stubs"].clone())?;
            let stub_units: Vec<u64> = owner_step
                .params
                .get("_chemical_stub_units")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default();
            if !stub_units.is_empty() && stub_units.len() != stubs.len() {
                return Err(Error::Command(
                    "炼油块的已登记石油气管口实体记录不完整".into(),
                ));
            }
            // Pull richer root machine_unit/job provenance from any completed gas manifold if present.
            let mut manifold_roots: BTreeMap<Tile, ManifoldRootRecord> = BTreeMap::new();
            for step in record.plan.steps.iter().filter(|s| {
                s.kind == "chemical_manifold"
                    && s.status == "done"
                    && s.params.get("fluid").and_then(Json::as_str) == Some(GAS)
                    && s.needs.iter().any(|n| n == &owner_step.id)
            }) {
                if let Some(topo_val) = step.params.get("_chemical_topology") {
                    if let Ok(topo) =
                        serde_json::from_value::<ManifoldTopologyView>(topo_val.clone())
                    {
                        for root in topo.roots {
                            manifold_roots.insert(root.stub.pipe, root);
                        }
                    }
                }
            }
            let mut roots = Vec::new();
            for (idx, stub) in stubs.into_iter().enumerate() {
                if stub.fluid != GAS || stub.kind != "out" {
                    continue;
                }
                let recorded_unit = stub_units.get(idx).copied().filter(|&u| u > 0);
                if let Some(mroot) = manifold_roots.get(&stub.pipe) {
                    roots.push(PipeExpectation {
                        pipe: stub.pipe,
                        job: Some(mroot.job),
                        unit: (mroot.unit > 0).then_some(mroot.unit).or(recorded_unit),
                        original_job: mroot.original_job.or(Some(owner_job)),
                        machine: Some(ExpectedMachine {
                            name: stub.machine,
                            center: stub.machine_center,
                            recipe: stub.recipe,
                            job: Some(mroot.machine_job.unwrap_or(mroot.job)),
                            unit: (mroot.machine_unit > 0).then_some(mroot.machine_unit),
                            original_job: mroot.machine_original_job.or(Some(owner_job)),
                        }),
                    });
                } else {
                    roots.push(PipeExpectation {
                        pipe: stub.pipe,
                        job: Some(owner_job),
                        unit: recorded_unit,
                        original_job: Some(owner_job),
                        machine: Some(ExpectedMachine {
                            name: stub.machine,
                            center: stub.machine_center,
                            recipe: stub.recipe,
                            job: Some(owner_job),
                            unit: None,
                            original_job: Some(owner_job),
                        }),
                    });
                }
            }
            return Ok((roots, Vec::new(), Some(owner_job)));
        }

        // Legacy non-chemical_cell refinery step with a recorded step job.
        let owner_job = owner_step.job.filter(|&j| j > 0);
        let pipes: Vec<Tile> = module
            .entities
            .iter()
            .filter(|e| e.name == PIPE && role_fluid(e).as_deref() == Some(GAS))
            .map(Entity::tile)
            .take(256)
            .collect();
        let machines: Vec<ExpectedMachine> = module
            .entities
            .iter()
            .filter(|e| e.name == "oil-refinery")
            .map(|e| ExpectedMachine {
                name: e.name.clone(),
                center: e.center(),
                recipe: e.recipe.clone().unwrap_or_default(),
                job: owner_job,
                unit: None,
                original_job: owner_job,
            })
            .collect();
        let exps = legacy_pipe_expectations(&pipes, &machines, owner_job);
        return Ok((exps, pipes, owner_job));
    }

    // Legacy refinery without a plan step record: still require adjacent refinery match + positive build_job.
    let pipes: Vec<Tile> = module
        .entities
        .iter()
        .filter(|e| e.name == PIPE && role_fluid(e).as_deref() == Some(GAS))
        .map(Entity::tile)
        .take(256)
        .collect();
    let machines: Vec<ExpectedMachine> = module
        .entities
        .iter()
        .filter(|e| e.name == "oil-refinery")
        .map(|e| ExpectedMachine {
            name: e.name.clone(),
            center: e.center(),
            recipe: e.recipe.clone().unwrap_or_default(),
            job: None,
            unit: None,
            original_job: None,
        })
        .collect();
    let exps = legacy_pipe_expectations(&pipes, &machines, None);
    Ok((exps, pipes, None))
}

fn legacy_pipe_expectations(
    pipes: &[Tile],
    machines: &[ExpectedMachine],
    owner_job: Option<i64>,
) -> Vec<PipeExpectation> {
    pipes
        .iter()
        .map(|&pipe| {
            let machine = machines
                .iter()
                .min_by(|a, b| {
                    let da = (a.center.0 - (pipe.0 as f64 + 0.5))
                        .hypot(a.center.1 - (pipe.1 as f64 + 0.5));
                    let db = (b.center.0 - (pipe.0 as f64 + 0.5))
                        .hypot(b.center.1 - (pipe.1 as f64 + 0.5));
                    da.total_cmp(&db)
                })
                .cloned();
            PipeExpectation {
                pipe,
                job: owner_job,
                unit: None,
                original_job: owner_job,
                machine,
            }
        })
        .collect()
}

fn verify_refinery_root_rows(
    rows: &[Json],
    expectations: &[PipeExpectation],
) -> (HashSet<u64>, BTreeSet<Tile>) {
    let mut segments = HashSet::new();
    let mut verified_pipes = BTreeSet::new();
    for (row, exp) in rows.iter().zip(expectations) {
        if row["status"] != "ok"
            || row["name"] != PIPE
            || row["x"].as_i64() != Some(exp.pipe.0)
            || row["y"].as_i64() != Some(exp.pipe.1)
        {
            continue;
        }
        let Some(seg) = row["segment"].as_u64().filter(|&s| s > 0) else {
            continue;
        };
        let Some(unit) = row["unit"].as_u64().filter(|&u| u > 0) else {
            continue;
        };
        if !matches_optional_build(row, exp.job, exp.unit, exp.original_job) {
            continue;
        }
        if let Some(machine) = &exp.machine {
            let Some(contacts) = row["connections"].as_array() else {
                continue;
            };
            if !contacts
                .iter()
                .any(|c| machine_contact_matches(machine, c, unit))
            {
                continue;
            }
        }
        segments.insert(seg);
        verified_pipes.insert(exp.pipe);
    }
    (segments, verified_pipes)
}

fn collect_manifold_gas_expectations(
    module_id: &str,
    district_id: &str,
    plans: &IndexMap<String, PlanRecord>,
) -> Vec<PipeExpectation> {
    let mut by_tile: BTreeMap<Tile, PipeExpectation> = BTreeMap::new();
    for record in plans.values().filter(|r| r.plan.district_id == district_id) {
        let Some(owner_step_id) = record
            .plan
            .steps
            .iter()
            .find(|s| s.module_id.as_deref() == Some(module_id))
            .map(|s| s.id.as_str())
        else {
            continue;
        };
        for step in record.plan.steps.iter().filter(|s| {
            s.kind == "chemical_manifold"
                && s.status == "done"
                && s.params.get("fluid").and_then(Json::as_str) == Some(GAS)
                && s.needs.iter().any(|n| n == owner_step_id)
        }) {
            let Some(manifold_job) = step.job.filter(|&j| j > 0) else {
                continue;
            };
            let Some(topo_val) = step.params.get("_chemical_topology") else {
                continue;
            };
            let Ok(topo) = serde_json::from_value::<ManifoldTopologyView>(topo_val.clone()) else {
                continue;
            };
            let units: Vec<u64> = step
                .params
                .get("_chemical_manifold_units")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            for (i, root) in topo.roots.iter().enumerate() {
                if root.job <= 0 {
                    continue;
                }
                let unit = (root.unit > 0)
                    .then_some(root.unit)
                    .or_else(|| units.get(i).copied().filter(|&u| u > 0));
                let machine = (!root.stub.machine.is_empty()).then(|| ExpectedMachine {
                    name: root.stub.machine.clone(),
                    center: root.stub.machine_center,
                    recipe: root.stub.recipe.clone(),
                    job: Some(root.machine_job.unwrap_or(root.job)),
                    unit: (root.machine_unit > 0).then_some(root.machine_unit),
                    original_job: root
                        .machine_original_job
                        .or(root.original_job)
                        .or(Some(root.job)),
                });
                by_tile.entry(root.stub.pipe).or_insert(PipeExpectation {
                    pipe: root.stub.pipe,
                    job: Some(root.job),
                    unit,
                    original_job: root.original_job.or(Some(root.job)),
                    machine,
                });
            }
            let root_count = topo.roots.len();
            for (k, ent) in topo.added.iter().enumerate() {
                if ent.name != PIPE {
                    continue;
                }
                let tile = ent.tile();
                let unit = units.get(root_count + k).copied().filter(|&u| u > 0);
                by_tile.entry(tile).or_insert(PipeExpectation {
                    pipe: tile,
                    job: Some(manifold_job),
                    unit,
                    original_job: Some(manifold_job),
                    machine: None,
                });
            }
        }
    }
    by_tile.into_values().collect()
}

fn verify_manifold_pipe_rows(
    rows: &[Json],
    expectations: &[PipeExpectation],
    allowed_segments: &HashSet<u64>,
) -> Vec<Tile> {
    let mut out = Vec::new();
    for (row, exp) in rows.iter().zip(expectations) {
        if row["status"] != "ok"
            || row["name"] != PIPE
            || row["x"].as_i64() != Some(exp.pipe.0)
            || row["y"].as_i64() != Some(exp.pipe.1)
        {
            continue;
        }
        let Some(seg) = row["segment"].as_u64() else {
            continue;
        };
        if !allowed_segments.contains(&seg) {
            continue;
        }
        let Some(unit) = row["unit"].as_u64().filter(|&u| u > 0) else {
            continue;
        };
        let Some(job) = exp.job.filter(|&j| j > 0) else {
            continue;
        };
        if !matches_build(row, job, exp.unit, exp.original_job) {
            continue;
        }
        if let Some(machine) = &exp.machine {
            let Some(contacts) = row["connections"].as_array() else {
                continue;
            };
            if !contacts
                .iter()
                .any(|c| machine_contact_matches(machine, c, unit))
            {
                continue;
            }
        }
        out.push(exp.pipe);
    }
    out
}

fn candidate_anchors(module: &ModuleRec, south_goals: &HashSet<Tile>) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    let mut ranked: Vec<Tile> = south_goals.iter().copied().collect();
    // Prefer open southern manifold tap tiles closest to the refinery first.
    ranked.sort_by_key(|&(x, y)| (-y, (x - module.x).abs(), x));
    let mut picked: Vec<Tile> = Vec::new();
    for (gx, gy) in ranked {
        if picked
            .iter()
            .any(|&(px, py)| (px - gx).abs() + (py - gy).abs() < 24)
        {
            continue;
        }
        picked.push((gx, gy));
        out.push((gx as f64, gy as f64 + 16.0));
        out.push((gx as f64, gy as f64 + 30.0));
        if picked.len() >= 4 {
            break;
        }
    }
    out.push((module.x as f64 + module.width as f64 + 8.0, module.y as f64));
    out.push((
        module.x as f64 + module.width as f64 + 8.0,
        module.y as f64 + 28.0,
    ));
    out
}

fn block(data: &GameData, boilers: i64, pole: &str, arm: &str) -> Result<Layout> {
    let mut layout = Layout::default();
    let gas = fluid_role(GAS);
    let water = fluid_role("water");
    layout.place(data, TANK, 1, 0, N, &gas)?;
    layout.place(data, PIPE, 0, 0, N, &gas)?;
    layout.place_with(data, PUMP, 4, 2, E, &gas, |e| {
        e.gate = Some((2, 1, GAS.into(), GATE));
    })?;
    let last = 8 + 4 * (boilers - 1);
    for x in 6..=last {
        layout.place(data, PIPE, x, 2, N, &gas)?;
    }
    let engine_pole = if data.poles.get(pole).is_some_and(|p| p.size == (1, 1)) {
        pole
    } else {
        "small-electric-pole"
    };
    for index in 0..boilers {
        let x = 8 + 4 * index;
        layout.place_with(data, "chemical-plant", x - 1, 3, N, "gas-sink", |e| {
            e.recipe = Some(RECIPE.into());
        })?;
        layout.place(data, arm, x, 6, N, "gas-sink")?;
        layout.place(data, "boiler", x - 1, 7, S, "gas-sink")?;
        layout.place(data, "steam-engine", x - 1, 9, N, "gas-sink")?;
        layout.place(data, "steam-engine", x - 1, 14, N, "gas-sink")?;
        layout.place(data, PIPE, x + 2, 7, N, &water)?;
        // `ensure_connected_power` only checks consumers (`is_electric`), not generators;
        // place a 1x1 pole in each column's east gap so both north & south steam engines
        // are covered and wire-linked into the block's single pole network.
        layout.place(data, engine_pole, x + 2, 13, N, "power")?;
    }
    layout
        .ports
        .push(Port::new("in", "gas", vec![GAS.into()], 0, 0, E, boilers as f64 * 3.0).external());
    layout.ports.push(
        Port::new(
            "in",
            "water",
            vec!["water".into()],
            last + 2,
            7,
            W,
            boilers as f64 * data.power.steam_per_boiler(),
        )
        .external(),
    );
    ensure_connected_power(&mut layout, data, engine_pole)?;
    if layout.ports.iter().any(|p| layout.occupied(p.outside())) {
        return Err(Error::Command("余气发电块进料口被占用".into()));
    }
    Ok(layout)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingGridLink {
    label: String,
    district_id: String,
    entities: Vec<Entity>,
    #[serde(default)]
    job: Option<i64>,
}

fn has_pending_grid_link(record: &PlanRecord) -> bool {
    record
        .plan
        .steps
        .iter()
        .any(|s| s.kind == "retrofit_additive" && s.params.contains_key("_pending_grid_link"))
}

fn is_plan_incomplete_for_module(record: &PlanRecord, bus: &BusState, module_id: &str) -> bool {
    if record.status == "abandoned" {
        return false;
    }
    if record.status != "done" || has_pending_grid_link(record) {
        return true;
    }
    bus.module(module_id)
        .is_some_and(|m| !m.info.contains_key("retrofit:gas-sink"))
}

fn find_incomplete_plan_for_module<'a>(
    plans: &'a IndexMap<String, PlanRecord>,
    bus: &BusState,
    district_id: &str,
    module_id: &str,
) -> Option<&'a PlanRecord> {
    let product = format!("{PRODUCT_PREFIX}{module_id}");
    plans.values().rev().find(|r| {
        r.product == product
            && r.plan.district_id == district_id
            && is_plan_incomplete_for_module(r, bus, module_id)
    })
}

fn find_latest_done_plan_for_module<'a>(
    plans: &'a IndexMap<String, PlanRecord>,
    district_id: &str,
    module_id: &str,
) -> Option<&'a PlanRecord> {
    let product = format!("{PRODUCT_PREFIX}{module_id}");
    plans.values().rev().find(|r| {
        r.product == product && r.plan.district_id == district_id && r.status == "done"
    })
}

fn plan_steps_ready_for_power(record: &PlanRecord) -> bool {
    let additive_done = record
        .plan
        .steps
        .iter()
        .any(|s| s.kind == "retrofit_additive" && s.status == "done");
    let water_done = record
        .plan
        .steps
        .iter()
        .any(|s| s.id == "gas-sink-water" && s.kind == "fluid" && s.status == "done");
    additive_done
        && water_done
        && record
            .plan
            .steps
            .iter()
            .all(|s| matches!(s.status.as_str(), "done" | "skipped"))
}

fn mark_retrofit_complete(
    ctx: &LogisticsContext,
    module_id: &str,
    entities_count: usize,
) -> Result<()> {
    let surf = ctx.surface();
    let district_id = ctx.active_district_id();
    let store = district::store(ctx)?;
    let old = store
        .with_snapshot(Some(&surf), |snap| {
            snap.district_data.get(&district_id).cloned()
        })?
        .ok_or_else(|| Error::Command("找不到余气改造所属的工业区总线账本".into()))?;
    let mut bus: BusState = serde_json::from_value(
        old.get("bus_state")
            .cloned()
            .ok_or_else(|| Error::Command("工业区账本缺少 bus_state".into()))?,
    )?;
    let module = bus
        .module_mut(module_id)
        .ok_or_else(|| Error::Command(format!("找不到炼油块 {module_id}")))?;
    module
        .info
        .insert("retrofit:gas-sink".into(), json!(entities_count));
    module.info.remove("retrofit:gas-sink:pending");
    let mut district_data = old.clone();
    district_data["bus_state"] = serde_json::to_value(bus)?;
    let mut tx = WorldTransaction::new(format!("gas-sink:complete:{module_id}"));
    tx.expected_district_data.insert(district_id.clone(), Some(old));
    tx.district_data_updates.insert(district_id, district_data);
    store.commit(&tx, Some(&surf))?;
    Ok(())
}

fn save_pending_grid_link(
    ctx: &LogisticsContext,
    plan_id: &str,
    pending: Option<&PendingGridLink>,
) -> Result<()> {
    let surf = ctx.surface();
    let store = district::store(ctx)?;
    let current = plan_run::record(ctx, plan_id)?;
    let mut updated = current.plan.clone();
    let step = updated
        .steps
        .iter_mut()
        .find(|s| s.kind == "retrofit_additive")
        .ok_or_else(|| Error::Command("余气改造计划缺少加建步骤，无法更新接电意图".into()))?;
    match pending {
        Some(intent) => {
            step.params
                .insert("_pending_grid_link".into(), serde_json::to_value(intent)?);
        }
        None => {
            step.params.remove("_pending_grid_link");
        }
    }
    store.replace_plan(&current, &updated, Some(&surf))?;
    Ok(())
}

fn begin_pending_grid_link(
    ctx: &LogisticsContext,
    plan_id: &str,
    planned: &power::PlannedAnchorLink,
) -> Result<PendingGridLink> {
    let surf = ctx.surface();
    let store = district::store(ctx)?;
    let current = plan_run::record(ctx, plan_id)?;
    let mut updated = current.plan.clone();
    let step = updated
        .steps
        .iter_mut()
        .find(|s| s.kind == "retrofit_additive")
        .ok_or_else(|| Error::Command("余气改造计划缺少加建步骤，无法记录接电意图".into()))?;
    let attempt = step
        .params
        .get("_grid_link_attempts")
        .and_then(Json::as_u64)
        .unwrap_or(0)
        .saturating_add(1);
    let intent = PendingGridLink {
        label: format!(
            "grid-link:{plan_id}:{attempt}:{}:{}",
            planned.from_net, planned.to_net
        ),
        district_id: planned.district_id.clone(),
        entities: planned.entities.clone(),
        job: None,
    };
    step.params
        .insert("_grid_link_attempts".into(), json!(attempt));
    step.params
        .insert("_pending_grid_link".into(), serde_json::to_value(&intent)?);
    store.replace_plan(&current, &updated, Some(&surf))?;
    Ok(intent)
}

fn load_pending_grid_link(record: &PlanRecord) -> Result<Option<PendingGridLink>> {
    let Some(raw) = record
        .plan
        .steps
        .iter()
        .find(|s| s.kind == "retrofit_additive")
        .and_then(|s| s.params.get("_pending_grid_link"))
    else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_value(raw.clone())?))
}

fn grid_job_has_no_placed_entities(status: &Json) -> bool {
    let Some(counts) = status.get("counts").and_then(Json::as_object) else {
        return false;
    };
    !counts.is_empty()
        && counts.get("done").and_then(Json::as_u64).unwrap_or(0) == 0
        && counts.get("placed").and_then(Json::as_u64).unwrap_or(0) == 0
}

fn grid_job_built_all_entities(status: &Json, expected: usize) -> bool {
    let Some(counts) = status.get("counts").and_then(Json::as_object) else {
        return false;
    };
    let done = counts.get("done").and_then(Json::as_u64).unwrap_or(0);
    let exists = counts.get("exists").and_then(Json::as_u64).unwrap_or(0);
    let other_non_done = counts
        .iter()
        .any(|(k, v)| k != "done" && v.as_u64().unwrap_or(0) > 0);
    expected > 0 && done == expected as u64 && exists == 0 && !other_non_done
}

fn reconcile_pending_grid_link(
    ctx: &LogisticsContext,
    plan_id: &str,
    mut pending: PendingGridLink,
) -> Result<Option<Json>> {
    let job_id = match pending.job {
        Some(id) => id,
        None => {
            let all = ctx.bridge().call("job_status", json!({}))?;
            let matches: Vec<i64> = crate::core::utils::lua_list(&all)
                .iter()
                .filter(|j| j["label"].as_str() == Some(pending.label.as_str()))
                .filter_map(|j| j["id"].as_i64())
                .collect();
            match matches.as_slice() {
                [id] => {
                    pending.job = Some(*id);
                    save_pending_grid_link(ctx, plan_id, Some(&pending))?;
                    *id
                }
                [] => {
                    let check = ctx.bridge().call(
                        "check_placement",
                        json!({
                            "surface": ctx.surface(),
                            "mode": "instant",
                            "entities": ctx.to_specs(&pending.entities)
                        }),
                    )?;
                    if check["preflight"]["exists"].as_u64() == Some(0) {
                        save_pending_grid_link(ctx, plan_id, None)?;
                        return Ok(None);
                    }
                    return Err(Error::Command(
                        "上次接电施工回执缺失且现场存在实体，留待核对，未写入完成标记".into(),
                    ));
                }
                _ => {
                    return Err(Error::Command(format!(
                        "发现多个同名待核对接电任务 {}，留待核对，未写入完成标记",
                        pending.label
                    )));
                }
            }
        }
    };

    let mut status = ctx.job_status(job_id)?;
    if matches!(status["state"].as_str(), Some("queued" | "running")) {
        status = ctx.wait_job(job_id, GAS_SINK_POWER_TIMEOUT_S)?;
    }
    let state = status["state"].as_str().unwrap_or("unknown");
    if state != "gone" && status["label"].as_str() != Some(pending.label.as_str()) {
        return Err(Error::Command(format!(
            "待核对接电任务 {job_id} 标签不符（expected={}），留待核对，未写入完成标记",
            pending.label
        )));
    }
    if state == "done" {
        if !grid_job_built_all_entities(&status, pending.entities.len()) {
            return Err(Error::Command(format!(
                "待核对接电任务 {job_id} 建造计数未全量匹配（expected={}, counts={}），拒绝登账并保留待核对意图，未写入完成标记",
                pending.entities.len(),
                status["counts"]
            )));
        }
        power::commit_grid_link_assets(
            ctx,
            &pending.district_id,
            &pending.label,
            &pending.entities,
        )?;
        save_pending_grid_link(ctx, plan_id, None)?;
        return Ok(Some(json!({
            "ok": true,
            "power_state": "reconciled",
            "label": pending.label,
            "job": job_id,
            "poles": pending.entities.len()
        })));
    }
    if matches!(state, "failed" | "cancelled") && grid_job_has_no_placed_entities(&status) {
        save_pending_grid_link(ctx, plan_id, None)?;
        return Err(Error::Command(format!(
            "接电任务 {job_id} 未施工（state={state}），已清理待核对意图"
        )));
    }
    Err(Error::Command(format!(
        "待核对接电任务 {job_id} 尚未完成（state={state}），保留待核对意图，未写入完成标记"
    )))
}

/// Synchronously reconcile any pending `grid_link` intent BEFORE checking live
/// `Powered` status, then plan/journal/build/wait/commit `grid_link` assets if
/// anchors are still unpowered, and verify live `gen_ready > 0` connectivity.
pub(crate) fn verify_and_link_power_sync(
    ctx: &LogisticsContext,
    plan_id: &str,
    anchors: &[Tile],
    mode: BuildMode,
) -> Result<Json> {
    let record = plan_run::record(ctx, plan_id)?;
    let mut reconciled = None;
    if let Some(pending) = load_pending_grid_link(&record)? {
        reconciled = reconcile_pending_grid_link(ctx, plan_id, pending)?;
    }

    match power::anchors_power_status(ctx, anchors)? {
        AnchorPowerStatus::Powered => {
            return Ok(reconciled.unwrap_or_else(|| json!({"ok": true, "power_state": "powered"})));
        }
        AnchorPowerStatus::MissingPoles => {
            return Err(Error::Command(
                "余气发电模块电杆未在现场电网中出现，无法验证供电连接".into(),
            ));
        }
        AnchorPowerStatus::Unpowered => {}
    }

    let planned = power::plan_next_anchor_link(ctx, mode.as_str(), 120.0, anchors)?;
    // Atomically increment `_grid_link_attempts` and persist `_pending_grid_link`
    // BEFORE issuing `build` so every attempt has a unique label and any RCON
    // timeout during `build` or `wait_job` reconciles cleanly before terminal completion.
    let mut intent = begin_pending_grid_link(ctx, plan_id, &planned)?;

    let build = ctx.bridge().call(
        "build",
        json!({
            "entities": ctx.to_specs(&intent.entities),
            "surface": ctx.surface(),
            "mode": mode.as_str(),
            "label": intent.label,
            "atomic": true
        }),
    )?;
    if build["accepted"] != true {
        save_pending_grid_link(ctx, plan_id, None)?;
        let reason = build
            .get("reason")
            .unwrap_or(&build["conflicts"])
            .to_string();
        return Err(Error::Command(format!("余气发电模块接电施工被拒绝：{reason}")));
    }
    let job = build["job"]
        .as_i64()
        .filter(|&id| id > 0)
        .ok_or_else(|| Error::Command("接电施工未返回有效任务编号，留待核对".into()))?;
    intent.job = Some(job);
    save_pending_grid_link(ctx, plan_id, Some(&intent))?;

    let status = ctx.wait_job(job, GAS_SINK_POWER_TIMEOUT_S)?;
    let state = status["state"].as_str().unwrap_or("unknown");
    let label_matches = status["label"].as_str() == Some(intent.label.as_str());
    if state != "done" || !label_matches {
        if matches!(state, "failed" | "cancelled")
            && label_matches
            && grid_job_has_no_placed_entities(&status)
        {
            save_pending_grid_link(ctx, plan_id, None)?;
        }
        return Err(Error::Command(format!(
            "余气发电模块接电任务 {job} 未成功完成（state={state}）"
        )));
    }
    if !grid_job_built_all_entities(&status, intent.entities.len()) {
        return Err(Error::Command(format!(
            "余气发电模块接电任务 {job} 建造计数未全量匹配（expected={}, counts={}），拒绝登账并保留待核对意图，未写入完成标记",
            intent.entities.len(),
            status["counts"]
        )));
    }
    power::commit_grid_link_assets(ctx, &intent.district_id, &intent.label, &intent.entities)?;
    save_pending_grid_link(ctx, plan_id, None)?;

    if power::anchors_power_status(ctx, anchors)? != AnchorPowerStatus::Powered {
        return Err(Error::Command(
            "余气发电模块中继杆已施工并登账，但现场电网仍未检测到可用电源".into(),
        ));
    }
    Ok(json!({
        "ok": true,
        "power_state": "linked",
        "label": intent.label,
        "job": job,
        "poles": intent.entities.len()
    }))
}

fn complete_plan_sync(
    ctx: &LogisticsContext,
    plan_id: &str,
    module_id: &str,
    mode: BuildMode,
) -> Result<Json> {
    let record = plan_run::record(ctx, plan_id)?;
    if record.status == "abandoned" {
        return Err(Error::Command(format!("余气改造计划 {plan_id} 已放弃")));
    }

    let mut step_results = None;
    if !plan_steps_ready_for_power(&record) {
        let mut run_res = {
            // Defer plan_run's global 400-tile end-of-plan link_anchors so gas_sink
            // performs its own verified synchronous link_anchors + asset registration.
            let _defer_power = power::enter_deferred_link_scope();
            plan_run::run_locked(
                ctx,
                record,
                plan_run::Options {
                    mode: Some(mode),
                    max_steps: 4,
                    wait: true,
                    timeout: GAS_SINK_STEP_TIMEOUT_S,
                },
            )?
        };
        let updated = plan_run::record(ctx, plan_id)?;
        if !plan_steps_ready_for_power(&updated) {
            run_res["plan"] = json!(plan_id);
            run_res["id"] = json!(module_id);
            run_res["module_id"] = json!(module_id);
            run_res["completed"] = json!(false);
            return Ok(run_res);
        }
        step_results = run_res.get("results").cloned();
    }

    let updated = plan_run::record(ctx, plan_id)?;
    let step = updated
        .plan
        .steps
        .iter()
        .find(|s| s.kind == "retrofit_additive" && s.status == "done")
        .ok_or_else(|| Error::Command("余气改造计划缺少已完成的加建步骤".into()))?;
    let anchors: Vec<Tile> = serde_json::from_value(
        step.params
            .get("_anchors")
            .cloned()
            .unwrap_or_else(|| json!([])),
    )?;
    let entities_count = step
        .params
        .get("entities")
        .and_then(Json::as_array)
        .map(Vec::len)
        .unwrap_or(0);

    let power_link = verify_and_link_power_sync(ctx, plan_id, &anchors, mode)?;
    mark_retrofit_complete(ctx, module_id, entities_count)?;

    let mut out = json!({
        "ok": true,
        "completed": true,
        "id": module_id,
        "module_id": module_id,
        "plan": plan_id,
        "entities": entities_count,
        "phase": "completed",
        "power_link": power_link,
    });
    if let Some(results) = step_results {
        out["results"] = results;
    }
    Ok(out)
}

/// Verify authentic refinery petroleum-gas root pipes + adjacent refinery ownership and
/// include verified same-segment pipes from the refinery's `chemical_manifold`.
pub(crate) struct GasSources {
    pub sources: Vec<Tile>,
    pub segments: BTreeSet<u64>,
}

pub(crate) fn verify_gas_sources(
    ctx: &LogisticsContext,
    module: &ModuleRec,
    district_id: &str,
    plans: &IndexMap<String, PlanRecord>,
) -> Result<Vec<Tile>> {
    Ok(verify_gas_sources_with_segments(ctx, module, district_id, plans)?.sources)
}

pub(crate) fn verify_gas_sources_with_segments(
    ctx: &LogisticsContext,
    module: &ModuleRec,
    district_id: &str,
    plans: &IndexMap<String, PlanRecord>,
) -> Result<GasSources> {
    let surf = ctx.surface();
    let (root_expectations, legacy_module_pipes, legacy_owner_job) =
        collect_refinery_root_expectations(module, district_id, plans)?;
    if root_expectations.is_empty() {
        return Err(Error::Command(
            "该炼油块没有可核对的已登记石油气管口".into(),
        ));
    }
    let root_positions: Vec<Tile> = root_expectations.iter().map(|e| e.pipe).collect();
    let available = ctx.bridge().call(
        "fluid_segments",
        json!({"surface": surf, "positions": root_positions}),
    )?;
    let (refinery_segments, mut source_set) =
        verify_refinery_root_rows(available.list_of("rows"), &root_expectations);
    if refinery_segments.is_empty() || source_set.is_empty() {
        return Err(Error::Command(
            "炼油块的石油气管口归属校验失败或已移除/替换".into(),
        ));
    }
    // For legacy non-chemical_cell refineries that hold multiple internal gas pipes,
    // allow additional internal module pipes on the verified refinery segment with matching build job.
    if !legacy_module_pipes.is_empty() {
        for (row, &tile) in available
            .list_of("rows")
            .iter()
            .zip(&legacy_module_pipes)
        {
            if row["status"] == "ok"
                && row["name"] == PIPE
                && row["x"].as_i64() == Some(tile.0)
                && row["y"].as_i64() == Some(tile.1)
                && row["segment"]
                    .as_u64()
                    .is_some_and(|seg| refinery_segments.contains(&seg))
                && matches_optional_build(row, legacy_owner_job, None, legacy_owner_job)
            {
                source_set.insert(tile);
            }
        }
    }

    // Include verified same-segment pipes from the refinery's `chemical_manifold`
    // (requiring recorded manifold/root job + unit or original_build_job match,
    // and stopping upstream of any eastbound relay pumps that split the fluid segment).
    let extra_expectations: Vec<PipeExpectation> =
        collect_manifold_gas_expectations(&module.id, district_id, plans)
            .into_iter()
            .filter(|e| !source_set.contains(&e.pipe))
            .collect();
    for chunk in extra_expectations.chunks(256) {
        let positions: Vec<Tile> = chunk.iter().map(|e| e.pipe).collect();
        let reply = ctx
            .bridge()
            .call("fluid_segments", json!({"surface": surf, "positions": positions}))?;
        source_set.extend(verify_manifold_pipe_rows(
            reply.list_of("rows"),
            chunk,
            &refinery_segments,
        ));
    }
    Ok(GasSources {
        sources: source_set.into_iter().collect(),
        segments: refinery_segments.into_iter().collect(),
    })
}

/// Synchronously plan and execute a pure-vanilla overflow gas-sink retrofit
/// (`evolve_factory(action="add_gas_sink")`). Always runs blocking (`wait=true`)
/// so `retrofit_additive`, `gas-sink-water`, synchronous `power::link_anchors`
/// (with `grid_link` asset registration), and terminal `retrofit:gas-sink`
/// completion are verified in order and remain idempotent across retries.
pub(crate) fn run_locked(ctx: &LogisticsContext, spec: &Json, _wait: bool) -> Result<Json> {
    let surf = ctx.surface();
    let store = district::store(ctx)?;
    let plans = store.plans(Some(&surf))?;
    let data = ctx.data();
    let tech = ctx.tech();
    let mode = spec["build_mode"]
        .as_str()
        .and_then(BuildMode::parse)
        .unwrap_or_else(|| ctx.perception.build_policy().0);
    let target = spec["module_id"].as_str();
    let apply = spec["apply"] == true;
    if apply && mode == BuildMode::Ghost {
        return Err(Error::Command(
            "余气出口需要接入实体炼油块和实体管线".into(),
        ));
    }
    let bus = ctx
        .bus_state(None)
        .ok_or_else(|| Error::Command("请先初始化工业区总线".into()))?;
    let district_id = ctx.active_district_id();
    let module = bus
        .modules
        .iter()
        .chain(&bus.detached)
        .find(|m| {
            target.is_none_or(|id| id == m.id)
                && (m.kind == "refinery" || m.entities.iter().any(|e| e.name == "oil-refinery"))
        })
        .ok_or_else(|| Error::Command("当前领地没有指定的 AI 炼油块".into()))?;
    let product = format!("{PRODUCT_PREFIX}{}", module.id);
    if apply {
        // Always resume an existing incomplete/unfinalized plan by (surface, district, module_id, plan_id)
        // before checking terminal markers.
        if let Some(old) = find_incomplete_plan_for_module(&plans, &bus, &district_id, &module.id) {
            return complete_plan_sync(ctx, &old.plan_id, &module.id, mode);
        }
    }
    if module.info.contains_key("retrofit:gas-sink")
        || module
            .info
            .get("gas_sink")
            .and_then(Json::as_i64)
            .is_some_and(|n| n > 0)
    {
        let mut out = json!({
            "ok": true,
            "completed": true,
            "already": true,
            "id": module.id,
            "module_id": module.id,
        });
        if apply {
            if let Some(done_plan) =
                find_latest_done_plan_for_module(&plans, &district_id, &module.id)
            {
                out["plan"] = json!(done_plan.plan_id);
                if let Some(step) = done_plan
                    .plan
                    .steps
                    .iter()
                    .find(|s| s.kind == "retrofit_additive" && s.status == "done")
                {
                    let anchors: Vec<Tile> = serde_json::from_value(
                        step.params
                            .get("_anchors")
                            .cloned()
                            .unwrap_or_else(|| json!([])),
                    )?;
                    if !anchors.is_empty() {
                        out["power_link"] =
                            verify_and_link_power_sync(ctx, &done_plan.plan_id, &anchors, mode)?;
                    }
                }
            }
        }
        return Ok(out);
    }

    let sources = verify_gas_sources(ctx, module, &district_id, &plans)?;

    let pole = tech.best("pole", &data, None);
    let arm = tech.best("inserter", &data, None);
    let gas = data
        .recipes
        .get(RECIPE)
        .ok_or_else(|| Error::Command("缺少石油气固体燃料配方".into()))?;
    let gas_per_craft = gas
        .ingredients
        .iter()
        .filter(|item| item.name == GAS)
        .map(|item| item.amount)
        .sum::<f64>();
    let fuel = data
        .fuel_values
        .get("solid-fuel")
        .copied()
        .unwrap_or(12_000_000.0);
    let per_engine = data.power.boiler.consumption_w / fuel * gas_per_craft;
    let source_specs = plans
        .values()
        .flat_map(|record| &record.plan.steps)
        .find(|step| step.module_id.as_deref() == Some(&module.id));
    let rate = source_specs
        .and_then(|step| step.outputs.get(GAS))
        .copied()
        .unwrap_or(per_engine)
        .max(per_engine);
    let n = (rate / per_engine).ceil().clamp(1.0, 8.0) as i64;
    let layout = block(&data, n, &pole, &arm)?;
    let mut supplier = Supplier::new(ctx.clone())?;
    let router = FluidSupplier::new(ctx.clone(), &mut supplier);
    let world = router.world_entities();
    let world_occ: HashSet<Tile> = world.iter().flat_map(Entity::tiles).collect();
    let all_goals: HashSet<Tile> = sources
        .iter()
        .flat_map(|&at| [N, E, S, W].map(|d| add(at, d, 1)))
        .filter(|tile| !world_occ.contains(tile))
        .collect();
    if all_goals.is_empty() {
        return Err(Error::Command("石油气管网没有可分接的空位".into()));
    }
    let slot_y = bus.geom().slot_y();
    let south_goals: HashSet<Tile> = all_goals
        .iter()
        .copied()
        .filter(|&(_, y)| y >= slot_y)
        .collect();
    let old = check_sa_fluids(&world, &data, false);
    let anchors = candidate_anchors(module, &south_goals);
    let mut tried_origins = HashSet::new();
    let mut chosen = None;
    let mut last_err = None;
    for anchor in anchors {
        let site = match bootstrap::clear_site_mode(ctx, &layout, anchor, 46, mode) {
            Ok(site) => site,
            Err(err) => {
                last_err = Some(err);
                continue;
            }
        };
        let bounds = site.bbox();
        if !tried_origins.insert((bounds.0, bounds.1)) {
            continue;
        }
        let gas_port = site.ports.iter().find(|p| p.name == "gas").unwrap().outside();
        let water_port = site.ports.iter().find(|p| p.name == "water").unwrap().clone();
        if gas_port == water_port.outside()
            || world_occ.contains(&gas_port)
            || world_occ.contains(&add(gas_port, W, 1))
            || world_occ.contains(&water_port.outside())
        {
            last_err = Some(Error::Command("余气出口候选点端口被周边建筑遮挡".into()));
            continue;
        }
        let site_occ: HashSet<Tile> = site.entities.iter().flat_map(Entity::tiles).collect();
        let filter_goals = |pool: &HashSet<Tile>| -> HashSet<Tile> {
            pool.iter()
                .copied()
                .filter(|t| !site_occ.contains(t) && *t != water_port.outside())
                .collect()
        };
        let mut goal_sets = Vec::new();
        let preferred = filter_goals(&south_goals);
        if !preferred.is_empty() {
            goal_sets.push(preferred);
        }
        let fallback = filter_goals(&all_goals);
        if !fallback.is_empty() && goal_sets.first().is_none_or(|p| p.len() != fallback.len()) {
            goal_sets.push(fallback);
        }
        let mut avoid = crate::geometry::routers::belt_router::FxSet::default();
        avoid.insert(water_port.outside());
        let mut routed = None;
        for goals in goal_sets {
            match router.route_leg(GAS, gas_port, &goals, &world, &site.entities, &avoid, None) {
                Ok(line) => {
                    let mut additions = site.entities.clone();
                    additions.extend(line);
                    let assembled: Vec<_> =
                        world.iter().cloned().chain(additions.iter().cloned()).collect();
                    let newer = check_sa_fluids(&assembled, &data, false);
                    if newer.issues.iter().any(|issue| {
                        !old.issues.contains(issue)
                            && matches!(
                                issue.kind.as_str(),
                                "fluid_mixed" | "fluid_mix" | "fluid_extent"
                            )
                    }) {
                        last_err = Some(Error::Command("加装余气出口会破坏已有流体管网".into()));
                        continue;
                    }
                    routed = Some((bounds, water_port.clone(), additions, assembled));
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        if let Some(hit) = routed {
            chosen = Some(hit);
            break;
        }
    }
    let Some((bounds, water, additions, assembled)) = chosen else {
        return Err(last_err.unwrap_or_else(|| Error::Command("石油气管网没有可分接的空位".into())));
    };
    let mut plan = planning::new_plan(ctx, &product, rate, &plans);
    retrofits::add(
        ctx,
        &mut plan,
        &module.id,
        "gas-sink",
        "安装余气发电模块",
        additions,
    )?;
    let sink = plan.steps.first_mut().unwrap();
    let anchors: Vec<_> = assembled
        .iter()
        .filter(|e| {
            e.role == "power"
                && data.poles.contains_key(&e.name)
                && e.x >= bounds.0
                && e.x < bounds.2
                && e.y >= bounds.1
                && e.y < bounds.3
        })
        .map(Entity::tile)
        .collect();
    sink.params.insert("_anchors".into(), json!(anchors));
    sink.params.insert(
        "_ports".into(),
        json!([{"port":"water","items":["water"],
        "at":water.outside(),"d":water.d,"rate":water.rate}]),
    );
    let mut supply = PlanStep::new("gas-sink-water", "fluid", "将水源接入余气发电模块");
    supply.needs.push(sink.id.clone());
    supply.params.insert("for".into(), json!(sink.id));
    supply.params.insert("ports".into(), json!(["water"]));
    plan.steps.push(supply);
    if !apply {
        let first = &plan.steps[0];
        let preview = retrofits::placement_preview(ctx, first, "gas-sink:preview", mode.as_str())?;
        return Ok(json!({
            "ok": true,
            "dry": true,
            "id": module.id,
            "engines": n * 2,
            "entities": preview.request["entities"],
            "water_rate": water.rate
        }));
    }
    let required: Vec<_> = plan
        .steps
        .iter()
        .flat_map(|s| s.research.iter().cloned())
        .collect();
    plan.research = tech.path_for_techs(&required);
    if !plan.research.techs.is_empty() {
        let mut step = PlanStep::new("research", "research", "排队余气改造前置科技");
        step.params
            .insert("techs".into(), json!(plan.research.techs));
        plan.steps.insert(0, step);
    }
    let id = plan.id.clone();
    planning::persist(ctx, plan)?;
    complete_plan_sync(ctx, &id, &module.id, mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Bridge, Settings};
    use crate::geometry::bus_layout::{BusState, ModuleRec};
    use crate::perception::scanner::PerceptionEngine;
    use crate::rules::TechState;
    use crate::world::{Plan, WorldStore};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, RwLock};

    fn make_v83_refinery_plan() -> (ModuleRec, IndexMap<String, PlanRecord>) {
        let mut plan = Plan::new("p10", "platform:science", 0.0);
        plan.district_id = "bus-nauvis-orbit".into();
        let mut ref_step = PlanStep::new("s1-chemical", "chemical_cell", "refinery");
        ref_step.status = "done".into();
        ref_step.job = Some(253);
        ref_step.module_id = Some("p10:s1-chemical".into());
        ref_step.params.insert(
            "_chemical_stubs".into(),
            json!([
                {
                    "port": "out:petroleum-gas",
                    "fluid": "petroleum-gas",
                    "rate": 6.1,
                    "kind": "out",
                    "pipe": [655, -238],
                    "outward": 0,
                    "machine": "oil-refinery",
                    "machine_center": [653.5, -234.5],
                    "recipe": "advanced-oil-processing"
                }
            ]),
        );
        ref_step
            .params
            .insert("_chemical_stub_units".into(), json!([42043]));
        plan.steps.push(ref_step);

        let mut gas_man =
            PlanStep::new("s57-chemical_manifold", "chemical_manifold", "petroleum-gas");
        gas_man.status = "done".into();
        gas_man.job = Some(313);
        gas_man.needs = vec!["s1-chemical".into(), "s17-chemical".into()];
        gas_man.params.insert("fluid".into(), json!("petroleum-gas"));
        gas_man.params.insert(
            "_chemical_topology".into(),
            json!({
                "roots": [
                    {
                        "stub": {
                            "port": "out:petroleum-gas",
                            "fluid": "petroleum-gas",
                            "rate": 6.1,
                            "kind": "out",
                            "pipe": [655, -238],
                            "outward": 0,
                            "machine": "oil-refinery",
                            "machine_center": [653.5, -234.5],
                            "recipe": "advanced-oil-processing"
                        },
                        "unit": 42043,
                        "job": 253,
                        "machine_unit": 42038,
                        "machine_job": 253
                    }
                ],
                "added": [
                    {"name": "pipe", "x": 828, "y": -233, "w": 1, "h": 1, "d": 0},
                    {"name": "pipe", "x": 829, "y": -233, "w": 1, "h": 1, "d": 0},
                    {"name": "pipe-to-ground", "x": 826, "y": -233, "w": 1, "h": 1, "d": 0},
                    {"name": "pump", "x": 924, "y": -247, "w": 2, "h": 1, "d": 4},
                    {"name": "pipe", "x": 1014, "y": -247, "w": 1, "h": 1, "d": 0}
                ]
            }),
        );
        // 1 root + 5 added parts = 6 recorded units
        gas_man.params.insert(
            "_chemical_manifold_units".into(),
            json!([42043, 79500, 79501, 79502, 79611, 79620]),
        );
        plan.steps.push(gas_man);

        let plans = IndexMap::from([(
            "p10".into(),
            PlanRecord {
                plan_id: "p10".into(),
                product: "platform:science".into(),
                rate: 0.0,
                status: "done".into(),
                plan,
                pending_hooks: vec![],
            },
        )]);
        let mut refinery_ent = Entity::new("oil-refinery", 651, -237, 5, 5, 0);
        refinery_ent.recipe = Some("advanced-oil-processing".into());
        let pipe_ent = Entity::new("pipe", 655, -238, 1, 1, 0).role("fluid:petroleum-gas");
        let module = ModuleRec {
            id: "p10:s1-chemical".into(),
            name: "chemical:advanced-oil-processing".into(),
            kind: "chemical_cell".into(),
            x: 651,
            y: -238,
            width: 6,
            height: 7,
            entities: vec![refinery_ent, pipe_ent],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        };
        (module, plans)
    }

    #[test]
    fn provenance_accepts_original_and_legitimate_rebuild_rejects_unrelated_job_and_downstream_pump()
    {
        let (module, plans) = make_v83_refinery_plan();
        let (root_exps, _, _) =
            collect_refinery_root_expectations(&module, "bus-nauvis-orbit", &plans).unwrap();
        assert_eq!(root_exps.len(), 1);
        assert_eq!(root_exps[0].pipe, (655, -238));
        assert_eq!(root_exps[0].job, Some(253));
        assert_eq!(root_exps[0].unit, Some(42043));
        assert_eq!(
            root_exps[0].machine.as_ref().and_then(|m| m.unit),
            Some(42038)
        );

        // 1) Original root pipe + original adjacent refinery -> accepted, establishes seg 92.
        let original_root_row = vec![json!({
            "x": 655, "y": -238, "status": "ok", "name": "pipe",
            "unit": 42043, "build_job": 253, "segment": 92,
            "connections": [{
                "unit": 42038, "name": "oil-refinery", "recipe": "advanced-oil-processing",
                "x": 653.5, "y": -234.5, "build_job": 253
            }]
        })];
        let (segs, roots) = verify_refinery_root_rows(&original_root_row, &root_exps);
        assert_eq!(segs, HashSet::from([92]));
        assert!(roots.contains(&(655, -238)));

        // 2) Legitimate defense/repair rebuild carrying original_build_job == 253 -> accepted.
        let rebuilt_root_row = vec![json!({
            "x": 655, "y": -238, "status": "ok", "name": "pipe",
            "unit": 88888, "build_job": 999, "original_build_job": 253, "segment": 92,
            "connections": [{
                "unit": 88887, "name": "oil-refinery", "recipe": "advanced-oil-processing",
                "x": 653.5, "y": -234.5, "build_job": 998, "original_build_job": 253
            }]
        })];
        let (segs_rebuilt, _) = verify_refinery_root_rows(&rebuilt_root_row, &root_exps);
        assert_eq!(segs_rebuilt, HashSet::from([92]));

        // 3) Same-tile replacement by an unrelated AI job (no original_build_job=253) -> REJECTED!
        let foreign_root_row = vec![json!({
            "x": 655, "y": -238, "status": "ok", "name": "pipe",
            "unit": 99999, "build_job": 777, "segment": 55,
            "connections": [{
                "unit": 42038, "name": "oil-refinery", "recipe": "advanced-oil-processing",
                "x": 653.5, "y": -234.5, "build_job": 253
            }]
        })];
        let (segs_foreign, _) = verify_refinery_root_rows(&foreign_root_row, &root_exps);
        assert!(
            segs_foreign.is_empty(),
            "same-tile replacement from unrelated build_job must not establish refinery segment"
        );

        // 4) Manifold candidate verification:
        //    - (828,-233): original unit=79500, job=313, upstream seg=92 -> ACCEPTED
        //    - (829,-233): legitimate rebuild build_job=900, original_build_job=313, upstream seg=92 -> ACCEPTED
        //    - (1014,-247): downstream of eastbound relay pump seg=99 != 92 -> REJECTED
        //    - plus unrelated same-tile replacement on (828,-233) (build_job=777, no original_build_job) -> REJECTED
        let man_exps: Vec<PipeExpectation> =
            collect_manifold_gas_expectations("p10:s1-chemical", "bus-nauvis-orbit", &plans)
                .into_iter()
                .filter(|e| e.pipe != (655, -238))
                .collect();
        assert_eq!(man_exps.len(), 3);
        let rows_by_tile: HashMap<Tile, Json> = HashMap::from([
            (
                (828, -233),
                json!({"x": 828, "y": -233, "status": "ok", "name": "pipe", "unit": 79500, "build_job": 313, "segment": 92}),
            ),
            (
                (829, -233),
                json!({"x": 829, "y": -233, "status": "ok", "name": "pipe", "unit": 99000, "build_job": 900, "original_build_job": 313, "segment": 92}),
            ),
            (
                (1014, -247),
                json!({"x": 1014, "y": -247, "status": "ok", "name": "pipe", "unit": 79620, "build_job": 313, "segment": 99}),
            ),
        ]);
        let ordered_rows: Vec<Json> = man_exps
            .iter()
            .map(|e| rows_by_tile[&e.pipe].clone())
            .collect();
        let accepted = verify_manifold_pipe_rows(&ordered_rows, &man_exps, &segs);
        assert_eq!(accepted, vec![(828, -233), (829, -233)]);

        // Replace (828, -233) with an unrelated AI build job on the same tile -> must be rejected.
        let mut tampered = rows_by_tile;
        tampered.insert(
            (828, -233),
            json!({"x": 828, "y": -233, "status": "ok", "name": "pipe", "unit": 99901, "build_job": 777, "segment": 92}),
        );
        let tampered_rows: Vec<Json> = man_exps
            .iter()
            .map(|e| tampered[&e.pipe].clone())
            .collect();
        let accepted_tampered = verify_manifold_pipe_rows(&tampered_rows, &man_exps, &segs);
        assert_eq!(accepted_tampered, vec![(829, -233)]);

        let anchors = candidate_anchors(&module, &HashSet::from([(828, -232), (829, -232)]));
        assert_eq!(anchors[0], (828.0, -216.0));
    }

    struct SyncGasSinkBridge {
        next_job: Mutex<i64>,
        job_labels: Mutex<HashMap<i64, String>>,
        job_entity_counts: Mutex<HashMap<i64, usize>>,
        job_states: Mutex<HashMap<i64, String>>,
        build_labels: Mutex<Vec<String>>,
        grid_link_poles_built: Mutex<usize>,
        powered: Mutex<bool>,
        fail_power_build_once: Mutex<bool>,
        fail_grid_job_zero_built_once: Mutex<bool>,
        fail_grid_build_after_accept_once: Mutex<bool>,
        fail_grid_job_status_once: Mutex<bool>,
        grid_job_state_override: Mutex<Option<String>>,
        grid_job_exists_override: Mutex<Option<usize>>,
        anchor_pole: Mutex<(f64, f64)>,
        shore_x: Mutex<f64>,
    }

    impl SyncGasSinkBridge {
        fn new() -> Self {
            Self {
                next_job: Mutex::new(900),
                job_labels: Mutex::new(HashMap::new()),
                job_entity_counts: Mutex::new(HashMap::new()),
                job_states: Mutex::new(HashMap::new()),
                build_labels: Mutex::new(Vec::new()),
                grid_link_poles_built: Mutex::new(0),
                powered: Mutex::new(false),
                fail_power_build_once: Mutex::new(false),
                fail_grid_job_zero_built_once: Mutex::new(false),
                fail_grid_build_after_accept_once: Mutex::new(false),
                fail_grid_job_status_once: Mutex::new(false),
                grid_job_state_override: Mutex::new(None),
                grid_job_exists_override: Mutex::new(None),
                anchor_pole: Mutex::new((10.5, 48.5)),
                shore_x: Mutex::new(20.0),
            }
        }
    }

    impl Bridge for SyncGasSinkBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 100})),
                "export_prototypes" => Ok(json!({})),
                "generate_chunks" => Ok(json!({"missing": 0, "chunks": 1})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "agent_status" => Ok(json!([])),
                "character_status" => Ok(json!({"ok": true, "ready": true})),
                "enemy_bases" => Ok(json!({"bases": [], "demolishers": []})),
                "inspect_entities" => Ok(json!({"entities": []})),
                "terrain_detail" => Ok(json!({"tiles": []})),
                "resource_entities" => Ok(json!({"entities": []})),
                "scan_water" => {
                    let sx = *self.shore_x.lock().unwrap();
                    Ok(json!({"shores": [{"pos": {"x": sx, "y": 67.0}}]}))
                }
                "get_config" => {
                    Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false, "auto_craft": false}))
                }
                "set_config" => Ok(json!({})),
                "scan_area" => {
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let y0 = area[0][1].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let y1 = area[1][1].as_i64().unwrap();
                    let w = (x1 - x0) as usize;
                    let h = (y1 - y0) as usize;
                    // Open water pond along y in [68..=74] south of the entire gas-sink block.
                    let mut rows = Vec::with_capacity(h);
                    for wy in y0..y1 {
                        let ch = if (68..=74).contains(&wy) { '~' } else { '.' };
                        rows.push(json!(std::iter::repeat_n(ch, w).collect::<String>()));
                    }
                    Ok(json!({"surface": "nauvis", "x0": x0, "y0": y0, "w": w, "h": h, "rows": rows, "belts": []}))
                }
                "check_placement" => {
                    Ok(json!({"preflight": {"conflict": 0, "exists": 0}, "conflicts": []}))
                }
                "build" => {
                    let label = args["label"].as_str().unwrap_or("").to_string();
                    let ent_count = args["entities"].as_array().map(Vec::len).unwrap_or(0);
                    self.build_labels.lock().unwrap().push(label.clone());
                    let mut job_state = "done".to_string();
                    let mut drop_reply_after_accept = false;
                    if label.starts_with("grid-link:") {
                        let mut fail_once = self.fail_power_build_once.lock().unwrap();
                        if *fail_once {
                            *fail_once = false;
                            return Err(Error::Command(
                                "simulated transient power link RCON error".into(),
                            ));
                        }
                        let mut fail_zero = self.fail_grid_job_zero_built_once.lock().unwrap();
                        if *fail_zero {
                            *fail_zero = false;
                            job_state = "failed".into();
                        } else {
                            *self.grid_link_poles_built.lock().unwrap() += ent_count;
                            *self.powered.lock().unwrap() = true;
                            let mut drop_after =
                                self.fail_grid_build_after_accept_once.lock().unwrap();
                            if *drop_after {
                                *drop_after = false;
                                drop_reply_after_accept = true;
                            }
                        }
                    }
                    let mut nj = self.next_job.lock().unwrap();
                    *nj += 1;
                    let id = *nj;
                    self.job_labels.lock().unwrap().insert(id, label);
                    self.job_entity_counts.lock().unwrap().insert(id, ent_count);
                    self.job_states.lock().unwrap().insert(id, job_state);
                    if drop_reply_after_accept {
                        return Err(Error::Command(
                            "simulated RCON timeout after build accepted".into(),
                        ));
                    }
                    Ok(json!({"accepted": true, "job": id}))
                }
                "job_status" => {
                    let Some(id) = args.get("id").and_then(Json::as_i64) else {
                        let labels = self.job_labels.lock().unwrap();
                        let states = self.job_states.lock().unwrap();
                        let list: Vec<Json> = labels
                            .iter()
                            .map(|(&id, label)| {
                                let st = states.get(&id).map(String::as_str).unwrap_or("done");
                                json!({"id": id, "label": label, "state": st})
                            })
                            .collect();
                        return Ok(json!(list));
                    };
                    let label = self
                        .job_labels
                        .lock()
                        .unwrap()
                        .get(&id)
                        .cloned()
                        .unwrap_or_default();
                    let ent_count = self
                        .job_entity_counts
                        .lock()
                        .unwrap()
                        .get(&id)
                        .copied()
                        .unwrap_or(1);
                    let stored_state = self
                        .job_states
                        .lock()
                        .unwrap()
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| "done".into());
                    if stored_state == "failed" {
                        return Ok(json!({
                            "id": id,
                            "state": "failed",
                            "label": label,
                            "counts": {"failed": ent_count},
                            "gate_failed": []
                        }));
                    }
                    if label.starts_with("grid-link:") {
                        let mut fail_once = self.fail_grid_job_status_once.lock().unwrap();
                        if *fail_once {
                            *fail_once = false;
                            return Err(Error::Command(
                                "simulated RCON timeout during wait_job".into(),
                            ));
                        }
                        if let Some(state) = self.grid_job_state_override.lock().unwrap().clone() {
                            return Ok(json!({
                                "id": id,
                                "state": state,
                                "label": label,
                                "counts": {"done": ent_count},
                                "gate_failed": []
                            }));
                        }
                        if let Some(exists_n) = *self.grid_job_exists_override.lock().unwrap() {
                            return Ok(json!({
                                "id": id,
                                "state": "done",
                                "label": label,
                                "counts": {
                                    "done": ent_count.saturating_sub(exists_n),
                                    "exists": exists_n
                                },
                                "gate_failed": []
                            }));
                        }
                    }
                    Ok(json!({
                        "id": id,
                        "state": "done",
                        "label": label,
                        "counts": {"done": ent_count, "exists": 0},
                        "gate_failed": []
                    }))
                }
                "pole_networks" => {
                    let powered = *self.powered.lock().unwrap();
                    let ap = *self.anchor_pole.lock().unwrap();
                    if powered {
                        Ok(json!({
                            "networks": [
                                {"id": 1, "poles": [[0.5, 0.5], [ap.0, ap.1]], "gen_ready": 8, "gen_total": 10, "consumers": 20, "starved": 0}
                            ]
                        }))
                    } else {
                        Ok(json!({
                            "networks": [
                                {"id": 1, "poles": [[0.5, 0.5]], "gen_ready": 8, "gen_total": 8, "consumers": 18, "starved": 0},
                                {"id": 2, "poles": [[ap.0, ap.1]], "gen_ready": 0, "gen_total": 2, "consumers": 3, "starved": 0}
                            ]
                        }))
                    }
                }
                other => Err(Error::Command(format!(
                    "unexpected sync gas_sink mock call: {other}"
                ))),
            }
        }
    }

    fn build_ctx_on_store(
        store: Arc<WorldStore>,
        bridge: Arc<SyncGasSinkBridge>,
        district_id: &str,
    ) -> LogisticsContext {
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            build_mode: BuildMode::Instant,
            ..Settings::default()
        }));
        let bridge_dyn: Arc<dyn Bridge> = bridge;
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge_dyn,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::everything()),
        ));
        LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some(district_id.into()),
            None,
        )
    }

    fn setup_sync_gas_sink_env(
        tag: &str,
        bridge: Arc<SyncGasSinkBridge>,
        additive_already_done: bool,
    ) -> (LogisticsContext, std::path::PathBuf, String, usize) {
        let dir = std::env::temp_dir().join(format!(
            "fai-gassink-sync-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let district_id = "bus-nauvis-orbit".to_string();

        let data = crate::rules::gamedata::bundled_space_age();
        let site = block(&data, 1, "small-electric-pole", "inserter")
            .unwrap()
            .moved(8, 40);
        let water_port = site.ports.iter().find(|p| p.name == "water").unwrap().clone();
        let anchors: Vec<Tile> = site
            .entities
            .iter()
            .filter(|e| e.role == "power" && data.poles.contains_key(&e.name))
            .map(Entity::tile)
            .collect();
        assert!(!anchors.is_empty());
        *bridge.anchor_pole.lock().unwrap() =
            (anchors[0].0 as f64 + 0.5, anchors[0].1 as f64 + 0.5);
        *bridge.shore_x.lock().unwrap() = water_port.outside().0 as f64;
        let entities_count = site.entities.len();

        let mut bus = BusState::new(0, 0);
        bus.end_x = 100;
        let mut ref_ent = Entity::new("oil-refinery", 0, -6, 5, 5, 0);
        ref_ent.recipe = Some("advanced-oil-processing".into());
        let pipe_ent = Entity::new("pipe", 4, -7, 1, 1, 0).role("fluid:petroleum-gas");
        let mut ref_info = crate::core::Map::new();
        if additive_already_done {
            ref_info.insert("retrofit:gas-sink:pending".into(), json!(entities_count));
        }
        bus.modules.push(ModuleRec {
            id: "p10:s1-chemical".into(),
            name: "chemical:advanced-oil-processing".into(),
            kind: "chemical_cell".into(),
            x: 0,
            y: -7,
            width: 6,
            height: 7,
            entities: vec![ref_ent, pipe_ent],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: ref_info,
        });
        bus.modules.push(ModuleRec {
            id: "p10:s62-depot".into(),
            name: "depot".into(),
            kind: "depot".into(),
            x: 80,
            y: 20,
            width: 12,
            height: 12,
            entities: vec![],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });
        if additive_already_done {
            let (x0, y0, x1, y1) = site.bbox();
            let mut info = crate::core::Map::new();
            info.insert("detached".into(), json!(true));
            info.insert("parent_module".into(), json!("p10:s1-chemical"));
            bus.detached.push(ModuleRec {
                id: "p10:s1-chemical:gas-sink".into(),
                name: "gas-sink:p10:s1-chemical".into(),
                kind: "gas_sink".into(),
                x: x0,
                y: y0,
                width: (x1 - x0).max(1),
                height: (y1 - y0).max(1),
                entities: site.entities.clone(),
                ports: vec![],
                external: vec![],
                warnings: vec![],
                info,
            });
        }
        let mut tx = WorldTransaction::new("seed-bus");
        tx.district_data_updates.insert(
            district_id.clone(),
            json!({"bus_state": serde_json::to_value(&bus).unwrap()}),
        );
        store.commit(&tx, Some("nauvis")).unwrap();

        let mut plan = Plan::new("p11", "retrofit:gas-sink:p10:s1-chemical", 6.1);
        plan.district_id = district_id.clone();
        let mut s1 = PlanStep::new("s1-retrofit_additive", "retrofit_additive", "安装余气发电模块");
        s1.module_id = Some("p10:s1-chemical".into());
        if additive_already_done {
            s1.status = "done".into();
        }
        s1.params.insert("_retrofit".into(), json!("gas-sink"));
        s1.params
            .insert("entities".into(), serde_json::to_value(&site.entities).unwrap());
        s1.params.insert("_anchors".into(), json!(anchors));
        s1.params.insert(
            "_ports".into(),
            json!([{
                "port": "water",
                "items": ["water"],
                "at": water_port.outside(),
                "d": water_port.d,
                "rate": water_port.rate
            }]),
        );
        let mut s2 = PlanStep::new("gas-sink-water", "fluid", "将水源接入余气发电模块");
        s2.needs.push(s1.id.clone());
        s2.params.insert("for".into(), json!(s1.id));
        s2.params.insert("ports".into(), json!(["water"]));
        plan.steps.push(s1);
        plan.steps.push(s2);
        store
            .save_plan(
                &plan,
                Some("nauvis"),
                if additive_already_done {
                    "running"
                } else {
                    "planned"
                },
            )
            .unwrap();

        let ctx = build_ctx_on_store(store, bridge, &district_id);
        (ctx, dir, "p11".into(), entities_count)
    }

    #[test]
    fn sync_interrupted_after_additive_resumes_water_and_power_with_single_grid_link_assets() {
        let bridge = Arc::new(SyncGasSinkBridge::new());
        // Simulate process restarted after retrofit_additive committed (pending marker, no terminal marker).
        let (ctx1, dir, plan_id, expected_entities) =
            setup_sync_gas_sink_env("resume-sync", bridge.clone(), true);
        drop(ctx1);

        let store2 = WorldStore::new(&dir, "nauvis");
        let ctx2 = build_ctx_on_store(store2.clone(), bridge.clone(), "bus-nauvis-orbit");
        let spec = json!({"module_id": "p10:s1-chemical", "apply": true});

        let res = run_locked(&ctx2, &spec, true).unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["completed"], true);
        assert_eq!(res["id"], "p10:s1-chemical");
        assert_eq!(res["plan"], plan_id);

        // Exactly 1 plan, additive NOT rebuilt, water built once, grid-link built once.
        let plans = store2.plans(Some("nauvis")).unwrap();
        assert_eq!(plans.len(), 1);
        assert!(plans.contains_key(&plan_id));
        let labels = bridge.build_labels.lock().unwrap();
        assert_eq!(
            labels
                .iter()
                .filter(|l| l.as_str() == "p11:s1-retrofit_additive")
                .count(),
            0,
            "completed additive step must not be rebuilt after restart"
        );
        assert_eq!(
            labels
                .iter()
                .filter(|l| l.starts_with("fluid:p11:s1-retrofit_additive:water"))
                .count(),
            1
        );
        assert_eq!(
            labels.iter().filter(|l| l.starts_with("grid-link:")).count(),
            1
        );

        // Verify grid_link pole assets were registered exactly once with owner=ai and matching district/module.
        let built_poles = *bridge.grid_link_poles_built.lock().unwrap();
        assert!(built_poles > 0);
        let snap = store2.snapshot(Some("nauvis")).unwrap();
        let grid_assets: Vec<_> = snap
            .assets
            .assets
            .values()
            .filter(|a| a.module_id.starts_with("grid-link:"))
            .collect();
        assert_eq!(
            grid_assets.len(),
            built_poles,
            "grid_link assets must match built relay poles exactly once"
        );
        assert!(grid_assets
            .iter()
            .all(|a| a.owner == "ai" && a.district_id == "bus-nauvis-orbit" && a.module_id == "grid-link:p11:1:2:1"));

        let bus = ctx2.bus_state(None).unwrap();
        assert_eq!(bus.detached.len(), 1);
        assert_eq!(bus.detached[0].entities.len(), expected_entities);
        let refinery = bus.module("p10:s1-chemical").unwrap();
        assert_eq!(refinery.info["retrofit:gas-sink"], expected_entities);
        assert!(!refinery.info.contains_key("retrofit:gas-sink:pending"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_power_failure_and_idempotent_retry_register_assets_once_and_preserve_terminal_state() {
        let bridge = Arc::new(SyncGasSinkBridge::new());
        *bridge.fail_power_build_once.lock().unwrap() = true;
        let (ctx, dir, plan_id, expected_entities) =
            setup_sync_gas_sink_env("power-and-idempotent", bridge.clone(), false);
        let spec = json!({"module_id": "p10:s1-chemical", "apply": true});

        // 1) First sync attempt: additive + water finish, power link fails transiently -> MUST return Err!
        let err = run_locked(&ctx, &spec, true).unwrap_err();
        assert!(
            err.to_string()
                .contains("simulated transient power link RCON error"),
            "unexpected error: {err}"
        );
        let store = district::store(&ctx).unwrap();
        let bus_mid = ctx.bus_state(None).unwrap();
        let ref_mid = bus_mid.module("p10:s1-chemical").unwrap();
        assert!(
            !ref_mid.info.contains_key("retrofit:gas-sink"),
            "power failure must NOT write terminal retrofit:gas-sink"
        );
        assert_eq!(ref_mid.info["retrofit:gas-sink:pending"], expected_entities);
        assert_eq!(
            store
                .snapshot(Some("nauvis"))
                .unwrap()
                .assets
                .assets
                .values()
                .filter(|a| a.module_id.starts_with("grid-link:"))
                .count(),
            0,
            "failed power link must not register grid_link assets"
        );

        // 2) Retry sync call: resumes exact plan_id, links power, commits grid_link assets + terminal marker.
        let r2 = run_locked(&ctx, &spec, true).unwrap();
        assert_eq!(r2["ok"], true);
        assert_eq!(r2["completed"], true);
        assert_eq!(r2["id"], "p10:s1-chemical");
        assert_eq!(r2["plan"], plan_id);
        let builds_after_complete = bridge.build_labels.lock().unwrap().len();
        let built_poles = *bridge.grid_link_poles_built.lock().unwrap();
        assert!(built_poles > 0);
        let grid_assets_after = store
            .snapshot(Some("nauvis"))
            .unwrap()
            .assets
            .assets
            .values()
            .filter(|a| a.module_id.starts_with("grid-link:"))
            .count();
        assert_eq!(grid_assets_after, built_poles);
        assert_eq!(
            ctx.bus_state(None).unwrap().module("p10:s1-chemical").unwrap().info["retrofit:gas-sink"],
            expected_entities
        );

        // 3) Idempotent retry after terminal completion: returns ok+completed+already with ZERO new builds or assets.
        let r3 = run_locked(&ctx, &spec, true).unwrap();
        assert_eq!(r3["ok"], true);
        assert_eq!(r3["completed"], true);
        assert_eq!(r3["already"], true);
        assert_eq!(r3["id"], "p10:s1-chemical");
        assert_eq!(r3["plan"], plan_id);
        assert_eq!(
            bridge.build_labels.lock().unwrap().len(),
            builds_after_complete,
            "idempotent retry must not submit any additional builds"
        );
        assert_eq!(
            store
                .snapshot(Some("nauvis"))
                .unwrap()
                .assets
                .assets
                .values()
                .filter(|a| a.module_id.starts_with("grid-link:"))
                .count(),
            built_poles,
            "idempotent retry must not duplicate grid_link assets"
        );
        assert_eq!(store.plans(Some("nauvis")).unwrap().len(), 1);
        assert_eq!(ctx.bus_state(None).unwrap().detached.len(), 1);
        assert_eq!(ctx.bus_state(None).unwrap().detached[0].entities.len(), expected_entities);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_grid_link_wait_timeout_reconciles_assets_before_powered_shortcircuit_and_blocks_unverified()
    {
        // Case A: `build` is accepted and physically powers the anchors, then `wait_job`
        // fails with an RCON timeout. On retry, `pole_networks` ALREADY reports `Powered`,
        // yet `verify_and_link_power_sync` MUST reconcile `_pending_grid_link` BEFORE the
        // `Powered` short-circuit, commit `grid_link` assets once, clear `_pending_grid_link`,
        // and only then write terminal `retrofit:gas-sink`.
        let bridge = Arc::new(SyncGasSinkBridge::new());
        *bridge.fail_grid_job_status_once.lock().unwrap() = true;
        let (ctx, dir, plan_id, expected_entities) =
            setup_sync_gas_sink_env("grid-timeout-reconcile", bridge.clone(), false);
        let spec = json!({"module_id": "p10:s1-chemical", "apply": true});

        let err = run_locked(&ctx, &spec, true).unwrap_err();
        assert!(
            err.to_string()
                .contains("simulated RCON timeout during wait_job"),
            "unexpected error: {err}"
        );

        let store = district::store(&ctx).unwrap();
        let built_poles = *bridge.grid_link_poles_built.lock().unwrap();
        assert!(built_poles > 0, "relay poles should already be built in game");
        assert!(
            *bridge.powered.lock().unwrap(),
            "pole_networks should already report Powered before retry"
        );
        let mid_rec = plan_run::record(&ctx, &plan_id).unwrap();
        let pending = load_pending_grid_link(&mid_rec)
            .unwrap()
            .expect("_pending_grid_link must remain persisted after wait_job timeout");
        assert_eq!(pending.label, "grid-link:p11:1:2:1");
        assert!(pending.job.is_some());
        assert_eq!(
            store
                .snapshot(Some("nauvis"))
                .unwrap()
                .assets
                .assets
                .values()
                .filter(|a| a.module_id.starts_with("grid-link:"))
                .count(),
            0,
            "assets must not be registered before wait_job confirms done"
        );
        assert!(
            !ctx.bus_state(None)
                .unwrap()
                .module("p10:s1-chemical")
                .unwrap()
                .info
                .contains_key("retrofit:gas-sink"),
            "wait_job timeout must NOT write terminal retrofit:gas-sink"
        );

        let builds_before_retry = bridge.build_labels.lock().unwrap().len();
        let r2 = run_locked(&ctx, &spec, true).unwrap();
        assert_eq!(r2["ok"], true);
        assert_eq!(r2["completed"], true);
        assert_eq!(r2["id"], "p10:s1-chemical");
        assert_eq!(r2["plan"], plan_id);
        assert_eq!(r2["power_link"]["power_state"], "reconciled");
        assert_eq!(
            bridge.build_labels.lock().unwrap().len(),
            builds_before_retry,
            "reconciling a done pending grid_link must not submit extra builds"
        );
        assert!(
            load_pending_grid_link(&plan_run::record(&ctx, &plan_id).unwrap())
                .unwrap()
                .is_none(),
            "_pending_grid_link must be cleared after asset commit"
        );
        let snap_after = store.snapshot(Some("nauvis")).unwrap();
        let grid_assets: Vec<_> = snap_after
            .assets
            .assets
            .values()
            .filter(|a| a.module_id.starts_with("grid-link:"))
            .collect();
        assert_eq!(grid_assets.len(), built_poles);
        assert!(grid_assets.iter().all(|a| {
            a.owner == "ai"
                && a.district_id == "bus-nauvis-orbit"
                && a.module_id == "grid-link:p11:1:2:1"
        }));
        let ref_done = ctx
            .bus_state(None)
            .unwrap()
            .module("p10:s1-chemical")
            .unwrap()
            .clone();
        assert_eq!(ref_done.info["retrofit:gas-sink"], expected_entities);
        assert!(!ref_done.info.contains_key("retrofit:gas-sink:pending"));

        // Post-terminal idempotent re-entry: 0 new builds, 0 duplicate assets.
        let r3 = run_locked(&ctx, &spec, true).unwrap();
        assert_eq!(r3["ok"], true);
        assert_eq!(r3["completed"], true);
        assert_eq!(r3["already"], true);
        assert_eq!(bridge.build_labels.lock().unwrap().len(), builds_before_retry);
        assert_eq!(
            store
                .snapshot(Some("nauvis"))
                .unwrap()
                .assets
                .assets
                .values()
                .filter(|a| a.module_id.starts_with("grid-link:"))
                .count(),
            built_poles
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Case B: Unverified pending grid_link (`blocked` or `gone`) while `pole_networks`
        // reports `Powered` MUST retain `_pending_grid_link`, return `Err`, register 0 assets,
        // and NEVER write terminal `retrofit:gas-sink`.
        let bridge_b = Arc::new(SyncGasSinkBridge::new());
        *bridge_b.fail_grid_job_status_once.lock().unwrap() = true;
        *bridge_b.grid_job_state_override.lock().unwrap() = Some("blocked".into());
        let (ctx_b, dir_b, plan_id_b, _) =
            setup_sync_gas_sink_env("grid-timeout-unverified", bridge_b.clone(), false);

        assert!(run_locked(&ctx_b, &spec, true).is_err());
        assert!(*bridge_b.powered.lock().unwrap());
        let builds_b = bridge_b.build_labels.lock().unwrap().len();

        for unverified_state in ["blocked", "gone"] {
            *bridge_b.grid_job_state_override.lock().unwrap() = Some(unverified_state.into());
            let err_b = run_locked(&ctx_b, &spec, true).unwrap_err();
            assert!(
                err_b.to_string().contains(unverified_state),
                "expected state {unverified_state} in error: {err_b}"
            );
            assert!(
                load_pending_grid_link(&plan_run::record(&ctx_b, &plan_id_b).unwrap())
                    .unwrap()
                    .is_some(),
                "unverified state {unverified_state} must retain _pending_grid_link"
            );
            assert_eq!(
                district::store(&ctx_b)
                    .unwrap()
                    .snapshot(Some("nauvis"))
                    .unwrap()
                    .assets
                    .assets
                    .values()
                    .filter(|a| a.module_id.starts_with("grid-link:"))
                    .count(),
                0,
                "unverified state {unverified_state} must register 0 grid_link assets"
            );
            assert!(
                !ctx_b
                    .bus_state(None)
                    .unwrap()
                    .module("p10:s1-chemical")
                    .unwrap()
                    .info
                    .contains_key("retrofit:gas-sink"),
                "unverified state {unverified_state} must NOT write terminal retrofit:gas-sink"
            );
            assert_eq!(
                bridge_b.build_labels.lock().unwrap().len(),
                builds_b,
                "unverified state {unverified_state} must not submit new builds"
            );
        }
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn sync_grid_link_unique_attempt_label_reconciles_null_job_despite_prior_failed_job() {
        let bridge = Arc::new(SyncGasSinkBridge::new());
        *bridge.fail_grid_job_zero_built_once.lock().unwrap() = true;
        let (ctx, dir, plan_id, expected_entities) =
            setup_sync_gas_sink_env("grid-unique-attempt", bridge.clone(), false);
        let spec = json!({"module_id": "p10:s1-chemical", "apply": true});

        // Attempt 1: build accepted -> job finishes failed with 0 placed entities -> clears
        // _pending_grid_link while preserving _grid_link_attempts == 1.
        let err1 = run_locked(&ctx, &spec, true).unwrap_err();
        assert!(err1.to_string().contains("failed"), "unexpected err1: {err1}");
        let rec1 = plan_run::record(&ctx, &plan_id).unwrap();
        assert!(load_pending_grid_link(&rec1).unwrap().is_none());
        let step1 = rec1
            .plan
            .steps
            .iter()
            .find(|s| s.kind == "retrofit_additive")
            .unwrap();
        assert_eq!(step1.params["_grid_link_attempts"], 1);
        assert!(!*bridge.powered.lock().unwrap());
        assert_eq!(
            bridge
                .job_labels
                .lock()
                .unwrap()
                .values()
                .filter(|l| l.as_str() == "grid-link:p11:1:2:1")
                .count(),
            1
        );

        // Attempt 2: build gets accepted by Lua (attempt=2 -> "grid-link:p11:2:2:1", poles built,
        // powered=true), then RCON drops before Rust reads the job id so _pending_grid_link.job is None.
        *bridge.fail_grid_build_after_accept_once.lock().unwrap() = true;
        let err2 = run_locked(&ctx, &spec, true).unwrap_err();
        assert!(
            err2.to_string()
                .contains("simulated RCON timeout after build accepted"),
            "unexpected err2: {err2}"
        );
        assert!(*bridge.powered.lock().unwrap());
        let rec2 = plan_run::record(&ctx, &plan_id).unwrap();
        let pending2 = load_pending_grid_link(&rec2)
            .unwrap()
            .expect("_pending_grid_link must persist when build times out after accept");
        assert_eq!(pending2.label, "grid-link:p11:2:2:1");
        assert_eq!(pending2.job, None);
        let step2 = rec2
            .plan
            .steps
            .iter()
            .find(|s| s.kind == "retrofit_additive")
            .unwrap();
        assert_eq!(step2.params["_grid_link_attempts"], 2);

        // Attempt 3: job_status({}) contains BOTH old failed job ("grid-link:p11:1:2:1") AND
        // new done job ("grid-link:p11:2:2:1"), while pole_networks ALREADY reports Powered.
        // Unique attempt label MUST match only the new done job, commit assets once, clear intent,
        // and write terminal retrofit:gas-sink without submitting any extra build!
        let builds_before = bridge.build_labels.lock().unwrap().len();
        let built_poles = *bridge.grid_link_poles_built.lock().unwrap();
        assert!(built_poles > 0);
        let r3 = run_locked(&ctx, &spec, true).unwrap();
        assert_eq!(r3["ok"], true);
        assert_eq!(r3["completed"], true);
        assert_eq!(r3["plan"], plan_id);
        assert_eq!(r3["power_link"]["power_state"], "reconciled");
        assert_eq!(r3["power_link"]["label"], "grid-link:p11:2:2:1");
        assert_eq!(bridge.build_labels.lock().unwrap().len(), builds_before);
        assert!(
            load_pending_grid_link(&plan_run::record(&ctx, &plan_id).unwrap())
                .unwrap()
                .is_none()
        );
        let snap = district::store(&ctx).unwrap().snapshot(Some("nauvis")).unwrap();
        let grid_assets: Vec<_> = snap
            .assets
            .assets
            .values()
            .filter(|a| a.module_id.starts_with("grid-link:"))
            .collect();
        assert_eq!(grid_assets.len(), built_poles);
        assert!(grid_assets.iter().all(|a| {
            a.owner == "ai"
                && a.district_id == "bus-nauvis-orbit"
                && a.module_id == "grid-link:p11:2:2:1"
        }));
        assert_eq!(
            ctx.bus_state(None).unwrap().module("p10:s1-chemical").unwrap().info["retrofit:gas-sink"],
            expected_entities
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_grid_link_rejects_asset_commit_when_job_counts_has_existing_poles() {
        let bridge = Arc::new(SyncGasSinkBridge::new());
        *bridge.grid_job_exists_override.lock().unwrap() = Some(1);
        let (ctx, dir, plan_id, _) =
            setup_sync_gas_sink_env("grid-exists-reject", bridge.clone(), false);
        let spec = json!({"module_id": "p10:s1-chemical", "apply": true});

        // 1) Fresh build path: job reports state=done with counts.exists == 1 (e.g., player pole
        // on one tile) -> MUST reject AI asset registration, retain _pending_grid_link, and NOT
        // write terminal retrofit:gas-sink.
        let err1 = run_locked(&ctx, &spec, true).unwrap_err();
        assert!(
            err1.to_string().contains("建造计数未全量匹配"),
            "unexpected err1: {err1}"
        );
        assert!(*bridge.powered.lock().unwrap());
        let builds_after_first = bridge.build_labels.lock().unwrap().len();
        assert!(
            load_pending_grid_link(&plan_run::record(&ctx, &plan_id).unwrap())
                .unwrap()
                .is_some(),
            "exists > 0 on fresh build must retain _pending_grid_link"
        );
        assert_eq!(
            district::store(&ctx)
                .unwrap()
                .snapshot(Some("nauvis"))
                .unwrap()
                .assets
                .assets
                .values()
                .filter(|a| a.module_id.starts_with("grid-link:"))
                .count(),
            0,
            "exists > 0 must NOT register AI grid_link assets"
        );
        assert!(
            !ctx.bus_state(None)
                .unwrap()
                .module("p10:s1-chemical")
                .unwrap()
                .info
                .contains_key("retrofit:gas-sink"),
            "exists > 0 must NOT write terminal retrofit:gas-sink"
        );

        // 2) Reconcile/recovery path while pole_networks ALREADY reports Powered: MUST still
        // reject before Powered short-circuit, submit 0 builds, retain _pending_grid_link,
        // register 0 assets, and NEVER write terminal retrofit:gas-sink.
        let err2 = run_locked(&ctx, &spec, true).unwrap_err();
        assert!(
            err2.to_string().contains("建造计数未全量匹配"),
            "unexpected err2: {err2}"
        );
        assert_eq!(bridge.build_labels.lock().unwrap().len(), builds_after_first);
        assert!(
            load_pending_grid_link(&plan_run::record(&ctx, &plan_id).unwrap())
                .unwrap()
                .is_some()
        );
        assert_eq!(
            district::store(&ctx)
                .unwrap()
                .snapshot(Some("nauvis"))
                .unwrap()
                .assets
                .assets
                .values()
                .filter(|a| a.module_id.starts_with("grid-link:"))
                .count(),
            0
        );
        assert!(
            !ctx.bus_state(None)
                .unwrap()
                .module("p10:s1-chemical")
                .unwrap()
                .info
                .contains_key("retrofit:gas-sink")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn block_powers_all_steam_engines_in_single_connected_network() {
        let data = crate::rules::gamedata::bundled_space_age();
        for pole in ["small-electric-pole", "medium-electric-pole", "substation"] {
            for boilers in 1..=8 {
                let layout = block(&data, boilers, pole, "inserter")
                    .unwrap_or_else(|e| panic!("block failed for pole={pole} boilers={boilers}: {e}"));

                let mut occupied = HashSet::new();
                for ent in &layout.entities {
                    for tile in ent.tiles() {
                        assert!(
                            occupied.insert(tile),
                            "overlapping tile {tile:?} for {} (pole={pole}, boilers={boilers})",
                            ent.name
                        );
                    }
                }
                for port in &layout.ports {
                    assert!(
                        !layout.occupied(port.outside()),
                        "port {} outside tile {:?} occupied (pole={pole}, boilers={boilers})",
                        port.name,
                        port.outside()
                    );
                }

                let rep = crate::geometry::templates::base::check_power(&layout, &data, &[]);
                assert!(
                    rep.unpowered.is_empty(),
                    "unpowered consumers {:?} (pole={pole}, boilers={boilers})",
                    rep.unpowered
                );
                assert_eq!(
                    rep.components, 1,
                    "all poles in gas_sink::block must form 1 connected wire network (pole={pole}, boilers={boilers})"
                );

                let poles: Vec<&Entity> = layout
                    .entities
                    .iter()
                    .filter(|e| data.poles.contains_key(&e.name))
                    .collect();
                let steam_engines: Vec<&Entity> = layout
                    .entities
                    .iter()
                    .filter(|e| e.name == "steam-engine")
                    .collect();
                assert_eq!(steam_engines.len(), (boilers * 2) as usize);
                for eng in &steam_engines {
                    let covered = poles.iter().any(|p| {
                        let sd = data.poles[&p.name].supply_distance;
                        let (cx, cy) = p.center();
                        (eng.x as f64).max(cx - sd) < ((eng.x + eng.w) as f64).min(cx + sd)
                            && (eng.y as f64).max(cy - sd) < ((eng.y + eng.h) as f64).min(cy + sd)
                    });
                    assert!(
                        covered,
                        "steam-engine at ({}, {}) not covered by any pole (pole={pole}, boilers={boilers})",
                        eng.x,
                        eng.y
                    );
                }
            }
        }
    }
}
