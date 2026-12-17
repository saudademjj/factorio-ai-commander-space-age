//! One internal, plan-owned passive fluid network, with physical verification.
use super::{chemical_network::{confirm_recorded_stub, restore_build_ghosts, PlacedStub}, district};
use crate::core::utils::lua_list;
use crate::core::{BoxI, Error, Json, Result, Tile};
use crate::geometry::{
    routers::{belt_router::FxSet, fluid_manifold::{network, route_supplied_with_tanks, Stub}},
    terrain_math::{is_liquid_char, is_meltable_char},
    templates::{base::{add, make, opposite, Entity, E, N, S, W}, fluids::{fluid_boxes, fluid_role, PIPE, PTG, PTG_REACH, PUMP, TANK}},
};
use crate::logistics::{base::{is_tile_in_boxes, offshore_intake_tiles}, LogisticsContext};
use crate::perception::scanner::Grid;
use crate::rules::GameData;
use crate::world::{Plan, PlanStep, WorldSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OwnedRoot {
    stub: PlacedStub,
    unit: u64,
    job: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_job: Option<i64>,
    machine_unit: u64,
    #[serde(default)]
    machine_job: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    machine_original_job: Option<i64>,
    #[serde(skip)]
    module: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Topology {
    roots: Vec<OwnedRoot>,
    added: Vec<Entity>,
    #[serde(default)]
    supplied: Vec<PlannedSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    power_extension: Vec<Entity>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlannedSource {
    machine: Entity,
    pipe: Tile,
    outward: i64,
    pole: Option<Entity>,
}

const FLUID_SEGMENTS_BATCH: usize = 1024;
const MAX_SEGMENT_TILES: usize = 4096;

fn err(msg: &str) -> Error {
    Error::Command(format!("化工总管：{msg}"))
}

fn pipe_snapshot(ctx: &LogisticsContext, positions: &[Tile]) -> Result<Json> {
    let surface = ctx.surface();
    if positions.is_empty() {
        return Err(err("游戏返回的管网读数不完整"));
    }
    if positions.len() <= FLUID_SEGMENTS_BATCH {
        let reply = ctx.bridge().call("fluid_segments", json!({"surface":surface,"positions":positions}))?;
        if reply["surface"] != surface || reply["tick"].as_u64().is_none()
            || reply["rows"].as_array().is_none_or(|r| r.len() != positions.len())
        {
            return Err(err("游戏返回的管网读数不完整"));
        }
        return Ok(reply);
    }
    let mut rows = Vec::with_capacity(positions.len());
    let mut last_tick = None;
    let mut owned_job_restore = true;
    for chunk in positions.chunks(FLUID_SEGMENTS_BATCH) {
        let reply = ctx.bridge().call("fluid_segments", json!({"surface":surface,"positions":chunk}))?;
        let Some(tick) = reply["tick"].as_u64() else {
            return Err(err("游戏返回的管网读数不完整"));
        };
        let Some(chunk_rows) = reply["rows"].as_array().filter(|r| r.len() == chunk.len()) else {
            return Err(err("游戏返回的管网读数不完整"));
        };
        if reply["surface"] != surface {
            return Err(err("游戏返回的管网读数不完整"));
        }
        last_tick = Some(tick);
        owned_job_restore &= reply["owned_job_restore"].as_bool().unwrap_or(false);
        rows.extend(chunk_rows.iter().cloned());
    }
    Ok(json!({
        "surface": surface,
        "tick": last_tick.unwrap_or(0),
        "rows": rows,
        "owned_job_restore": owned_job_restore,
    }))
}

/// Restrict membership to the completed cell steps of this plan and retain
/// the exact physical job and unit identity, not just any pipe on the tile.
fn sources(plan: &Plan, step: &PlanStep, fluid: &str, new_raw: bool) -> Result<Vec<OwnedRoot>> {
    let mut roots = Vec::new();
    let mut unique = BTreeSet::new();
    if step.needs.is_empty() {
        return Err(err("没有可接入的化工步骤"));
    }
    for id in &step.needs {
        let expected_module = format!("{}:{id}", plan.id);
        let member = plan.step(id).filter(|s| {
            s.kind == "chemical_cell" && s.status == "done"
                && s.module_id.as_deref() == Some(expected_module.as_str())
                && s.params.get("_completion_mode").is_some_and(|m| m == "character" || m == "instant")
        }).ok_or_else(|| err("关联化工步骤尚未完成实体施工"))?;
        let job = member.job.filter(|j| *j > 0).ok_or_else(|| err("缺少关联管口的施工任务"))?;
        let stubs: Vec<PlacedStub> = serde_json::from_value(member.params["_chemical_stubs"].clone())?;
        let units: Vec<u64> = serde_json::from_value(member.params["_chemical_stub_units"].clone())?;
        if stubs.len() != units.len() {
            return Err(err("缺少已确认的实际管口"));
        }
        let before = roots.len();
        for (stub, unit) in stubs.into_iter().zip(units).filter(|(s, _)| s.fluid == fluid) {
            if unit == 0 || !unique.insert(stub.pipe) {
                return Err(err("同一实际管口不能重复接入"));
            }
            roots.push(OwnedRoot {
                stub, unit, job, original_job: None, machine_unit: 0,
                machine_job: None, machine_original_job: None, module: expected_module.clone(),
            });
        }
        if before == roots.len() {
            return Err(err("关联步骤中没有对应流体口"));
        }
    }
    if (!new_raw && !roots.iter().any(|r| r.stub.kind == "out")) || !roots.iter().any(|r| r.stub.kind == "in") {
        return Err(err("独立总管需要至少一个产口和一个用料口"));
    }
    Ok(roots)
}

fn matches_build(row: &Json, job: i64, unit: Option<u64>, original: Option<i64>) -> bool {
    let Some(built) = row["build_job"].as_i64().filter(|n| *n > 0) else { return false };
    if built == job {
        return unit.is_none_or(|unit| row["unit"] == unit);
    }
    row["original_build_job"] == original.unwrap_or(job)
}

fn machine_matches(root: &OwnedRoot, contact: &Json) -> bool {
    let recipe_matches = if root.stub.recipe.is_empty() {
        contact["recipe"].is_null()
    } else {
        contact["recipe"] == root.stub.recipe
    };
    contact["name"] == root.stub.machine
        && recipe_matches
        && matches_build(contact, root.machine_job.unwrap_or(root.job), Some(root.machine_unit), root.machine_original_job)
        && contact["x"].as_f64() == Some(root.stub.machine_center.0)
        && contact["y"].as_f64() == Some(root.stub.machine_center.1)
        && contact["unit"].as_u64().is_some_and(|n| n > 0 && n != root.unit)
}

fn check_isolated(ctx: &LogisticsContext, district: &str, roots: &mut [OwnedRoot], rows: &[Json]) -> Result<()> {
    let mut segments = BTreeSet::new();
    for (root, row) in roots.iter_mut().zip(rows) {
        let live = confirm_recorded_stub(ctx, district, &root.module, &root.stub, root.job, root.unit, row)?;
        if !row["segment"].as_u64().is_some_and(|s| segments.insert(s)) {
            return Err(err("专用化工管口在施工前已经同网"));
        }
        root.unit = live.unit;
        root.job = live.job;
        root.original_job = live.original_job;
        root.machine_unit = live.machine_unit;
        root.machine_job = Some(live.machine_job);
        root.machine_original_job = live.machine_original_job;
    }
    Ok(())
}

fn entity_bounds(e: &Entity) -> BoxI {
    BoxI::new(e.x, e.y, e.x + e.w, e.y + e.h)
}

fn build_window(stubs: &[Stub], lease: BoxI) -> Result<BoxI> {
    let mut box_ = BoxI::new(i64::MAX, i64::MAX, i64::MIN, i64::MIN);
    for r in stubs {
        let (x, y) = r.pipe;
        if x.unsigned_abs() > 999_800 || y.unsigned_abs() > 999_800 || !lease.contains_tile((x, y)) {
            return Err(err("工作区外的管口不能并入此总管"));
        }
        box_.x0 = box_.x0.min(x);
        box_.y0 = box_.y0.min(y);
        box_.x1 = box_.x1.max(x+1);
        box_.y1 = box_.y1.max(y+1);
    }
    let box_ = box_.expanded(14);
    let bounded = BoxI::new(box_.x0.max(lease.x0), box_.y0.max(lease.y0),
                            box_.x1.min(lease.x1), box_.y1.min(lease.y1));
    // The router splits a long line into legal fluid segments. Bound the
    // whole search independently to keep map scans and routing work finite.
    let halo = bounded.expanded(PTG_REACH + 2);
    if bounded.width() > 1536 || bounded.height() > 1536
        || halo.width() * halo.height() > 131_072
    {
        return Err(err("总管超过当前安全施工窗口"));
    }
    Ok(bounded)
}

fn occupancy(ctx: &LogisticsContext, surface: &str, area: BoxI) -> Result<Vec<Json>> {
    let mut rows = Vec::new();
    // Each request stays within the existing Mod's response limits, so
    // in-flight saves can use a new Rust runner with the same game bridge.
    let chunk = if area.width() <= 352 && area.height() <= 352
        && area.width() * area.height() <= 161 * 161 { 352 } else { 160 };
    for y in (area.y0..area.y1).step_by(chunk) {
        for x in (area.x0..area.x1).step_by(chunk) {
            let bounds = [x, y, (x + chunk as i64).min(area.x1) - 1, (y + chunk as i64).min(area.y1) - 1];
            let reply = ctx.bridge().call("fluid_route_occupancy", json!({"surface":surface,"bounds":bounds}))?;
            if reply["surface"] != surface || reply["bounds"] != json!(bounds) || reply["tick"].as_u64().is_none()
                || !(reply["rows"].is_array() || reply["rows"].as_object().is_some_and(|r| r.is_empty()))
            {
                return Err(err("无法核对附近的实际地下管线"));
            }
            rows.extend_from_slice(lua_list(&reply["rows"]));
        }
    }
    Ok(rows)
}

fn planned_crude_sources(
    ctx: &LogisticsContext, roots: &[OwnedRoot], lease: BoxI, pole: &str,
) -> Result<Vec<PlannedSource>> {
    use crate::logistics::{fluid::FluidSupplier, mining::{supply_err, Supplier}};
    if roots.is_empty()
        || roots
            .iter()
            .any(|r| r.stub.kind != "in" || !r.stub.rate.is_finite() || r.stub.rate <= 0.0)
    {
        return Err(err("原油用料量无效"));
    }
    let total_rate: f64 = roots.iter().map(|r| r.stub.rate).sum();
    let mut sup = Supplier::new(ctx.clone())?;
    let fluid = FluidSupplier::new(ctx.clone(), &mut sup);
    // This first journaled raw source stays on the same reserved site. The
    // existing general route may reach beyond it, but must not claim this job.
    let p = roots[0].stub.pipe;
    let data = ctx.data();
    let (found, capacity) = fluid.pick_leased_crude_wells(p, total_rate, lease)?;
    if capacity + 1e-9 < total_rate {
        return Err(supply_err("实际油井设计产能不足"));
    }
    let mut avoid: FxSet<_> = found.iter().flat_map(|(pump, pipe, _)| pump.tiles().chain([*pipe])).collect();
    let mut out = Vec::new();
    for (pump, pipe, _nominal) in found {
        let origin = pump.tile();
        if !pump.tiles().all(|t| lease.contains_tile(t)) || !lease.contains_tile(pipe) {
            return Err(supply_err("没有位于同一工业区内的合适油井"));
        }
        let box_ = fluid_boxes(&pump,&data).and_then(|mut b| b.pop()).ok_or_else(|| err("没有抽油机出料几何"))?;
        let outward = box_.points.iter().find_map(|&(own, target)| {
            [N,E,S,W].into_iter().find(|d| target == pipe && add(own,*d,1)==pipe)
        }).ok_or_else(|| err("无法核对抽油机的出料口"))?;
        let b = entity_bounds(&pump).expanded(3);
        let mut grid = ctx.scan_grid(b.x0,b.y0,b.x1,b.y1)?;
        if crate::rules::surface_ctx::canonical_planet(&ctx.surface()) == "aquilo"
            && ctx.tech().recipe_enabled("concrete")
        {
            for cell in grid.cells.iter_mut().filter(|ch| **ch == b'M') {
                *cell = b'.';
            }
        }
        let (_,ban) = ctx.zones()?;
        let mut power = None;
        let blocked = grid.blocked_tiles(ctx.s_margin(),None);
        // Keep the pole and its adjacent fluid outlet collision-free.
        for (dx,dy) in [(1,-1),(3,1),(1,3),(-1,1),(0,-1),(3,0),(0,3),(-1,0)] {
            let t = (origin.0+dx,origin.1+dy);
            if lease.contains_tile(t) && t != pipe && !avoid.contains(&t)
                && !blocked.contains(&t) && !is_tile_in_boxes(t,&ban)
            {
                power = Some(make(&data,pole,t.0,t.1,N)?.role("power"));
                break;
            }
        }
        let power = power.ok_or_else(|| err("抽油机旁没有安全电杆位"))?;
        avoid.insert(power.tile());
        out.push(PlannedSource { machine:pump, pipe, outward, pole:Some(power) });
    }
    Ok(out)
}


fn planned_water_source(ctx: &LogisticsContext, roots: &[OwnedRoot], lease: BoxI, mode: &str) -> Result<PlannedSource> {
    use crate::logistics::{fluid::FluidSupplier, mining::Supplier};
    if roots.iter().any(|r| r.stub.kind != "in" || !r.stub.rate.is_finite() || r.stub.rate <= 0.0) {
        return Err(err("水源只能接到声明了需求的入水口"));
    }
    let mut sup = Supplier::new(ctx.clone())?;
    let fluid = FluidSupplier::new(ctx.clone(), &mut sup);
    let terminals: Vec<_> = roots.iter().map(|r| r.stub.pipe).collect();
    let (machine, pipe) = fluid.pick_leased_water(&terminals, roots.iter().map(|r| r.stub.rate).sum(), lease, mode)?;
    let outward = opposite(machine.d);
    Ok(PlannedSource { machine, pipe, outward, pole: None })
}

#[cfg_attr(not(test), allow(dead_code))]
fn fillable_liquid_tiles(
    blocked: &FxSet<Tile>, reserved: &FxSet<Tile>, area: BoxI, grid: &Grid,
    no_ai: &[crate::logistics::base::Box4], margin: i64,
) -> FxSet<Tile> {
    fillable_ground_tiles(blocked, reserved, area, grid, no_ai, margin, true, false)
}

fn fillable_ground_tiles(
    blocked: &FxSet<Tile>, reserved: &FxSet<Tile>, area: BoxI, grid: &Grid,
    no_ai: &[crate::logistics::base::Box4], margin: i64,
    allow_liquid: bool, allow_meltable: bool,
) -> FxSet<Tile> {
    blocked.iter().copied().filter(|&tile| {
        let ch = grid.at_char(tile);
        area.contains_tile(tile) && !reserved.contains(&tile)
            && ((allow_liquid && is_liquid_char(ch)) || (allow_meltable && is_meltable_char(ch)))
            && !super::terrain::protected_tile(grid, no_ai, tile, margin)
    }).collect()
}

fn is_non_fluid_asset(name: &str) -> bool {
    name.ends_with("electric-pole")
        || name == "substation"
        || name.contains("transport-belt")
        || name.contains("underground-belt")
        || name.contains("splitter")
        || name.contains("inserter")
        || matches!(
            name,
            "stone-wall"
                | "gate"
                | "wooden-chest"
                | "iron-chest"
                | "steel-chest"
                | "passive-provider-chest"
                | "storage-chest"
                | "active-provider-chest"
                | "requester-chest"
                | "buffer-chest"
                | "roboport"
                | "radar"
                | "solar-panel"
                | "accumulator"
                | "lamp"
        )
}

fn known_non_fluid_tiles(snap: &crate::world::WorldSnapshot, halo: BoxI) -> FxSet<Tile> {
    let mut tiles = FxSet::default();
    for asset in snap.assets.assets.values() {
        if asset.owner != "ai" || !is_non_fluid_asset(&asset.name) {
            continue;
        }
        let b = BoxI::new(asset.x, asset.y, asset.x + asset.w.max(1), asset.y + asset.h.max(1));
        if !halo.overlaps(&b) {
            continue;
        }
        for ty in b.y0..b.y1 {
            for tx in b.x0..b.x1 {
                tiles.insert((tx, ty));
            }
        }
    }
    tiles
}

pub(super) fn prepare_avoiding(
    ctx: &LogisticsContext,
    plan: &Plan,
    step: &mut PlanStep,
    mode: &str,
    extra_blocked: &FxSet<Tile>,
) -> Result<Vec<Entity>> {
    let data = ctx.data();
    let name = step.params.get("fluid").and_then(Json::as_str).filter(|n| data.is_fluid(n))
        .ok_or_else(|| err("缺少有效流体类型"))?.to_owned();
    let surface = ctx.surface();
    let new_raw = step.kind == "chemical_raw";
    if new_raw && !matches!(name.as_str(), "crude-oil" | "water") { return Err(err("暂仅支持独立原油井和取水点")); }
    let mut roots = sources(plan, step, &name, new_raw)?;
    if roots.len() >= MAX_SEGMENT_TILES {
        return Err(err("管口数量超过同一帧现场核对上限"));
    }
    let positions: Vec<_> = roots.iter().map(|r| r.stub.pipe).collect();
    let observed = pipe_snapshot(ctx, &positions)?;
    check_isolated(ctx, &plan.district_id, &mut roots, observed["rows"].as_array().unwrap())?;

    let lease = district::store(ctx)?.with_snapshot(Some(&surface), |snap| {
        snap.spatial.districts.get(&plan.district_id).map(|d| d.bounds)
    })?.ok_or_else(|| err("缺少计划的施工区域"))?;
    let supplied = match (new_raw, name.as_str()) {
        (true, "crude-oil") => planned_crude_sources(ctx, &roots, lease, "small-electric-pole")?,
        (true, "water") => vec![planned_water_source(ctx, &roots, lease, mode)?],
        _ => vec![],
    };
    let mut stubs: Vec<_> = roots.iter().map(|r| Stub { pipe: r.stub.pipe, outward: r.stub.outward }).collect();
    stubs.extend(supplied.iter().map(|r| Stub { pipe:r.pipe, outward:r.outward }));
    let area = build_window(&stubs, lease)?;
    let halo = area.expanded(PTG_REACH + 2);
    let scan = ctx.scan_grid(halo.x0, halo.y0, halo.x1, halo.y1)?;
    let points = occupancy(ctx, &surface, halo)?;
    let mut known: Vec<_> = ctx.bus_entities(Some(&plan.district_id)).into_iter()
        .filter(|e| !matches!(e.name.as_str(), PIPE | PTG) && halo.overlaps(&entity_bounds(e))).collect();
    let original: BTreeMap<_, _> = roots.iter().map(|r| (r.stub.pipe, r.unit)).collect();
    let mut visited = BTreeSet::new();
    for row in points {
        let (x, y) = row["x"].as_i64().zip(row["y"].as_i64()).filter(|&p| halo.contains_tile(p))
            .ok_or_else(|| err("附近管线坐标无效"))?;
        let proto = row["name"].as_str().filter(|n| matches!(*n, PIPE | PTG))
            .ok_or_else(|| err("附近管线类型无效"))?;
        let d = row["direction"].as_i64().filter(|d| [N, E, S, W].contains(d))
            .ok_or_else(|| err("附近管线方向无效"))?;
        if !visited.insert((x, y)) {
            return Err(err("发现重叠的实际管线"));
        }
        let mut part = Entity::new(proto, x, y, 1, 1, d);
        if let Some(unit) = original.get(&(x,y)) {
            if proto != PIPE || row["unit"] != *unit {
                return Err(err("已有管口在取样之间发生变更"));
            }
            part = part.role(&fluid_role(&name));
        }
        known.push(part);
    }
    if roots.iter().any(|r| !visited.contains(&r.stub.pipe)) {
        return Err(err("原有管口在取样之间已消失"));
    }

    let (_, no_ai) = ctx.zones()?;
    let margin = ctx.s_margin();
    let mut unavailable = scan.blocked_tiles(margin, None);
    let mut reserved = FxSet::default();
    for source in supplied.iter().filter(|source| source.machine.name == "offshore-pump") {
        reserved.extend(offshore_intake_tiles(source.machine.tile(), source.machine.d));
    }
    // A different fluid may be connected later. Keep its first two approach
    // tiles and adjacent surface connections clear of the new manifold.
    for cell in plan.steps.iter().filter(|s| s.kind == "chemical_cell" && s.status == "done") {
        let Some(recorded) = cell.params.get("_chemical_stubs") else { continue };
        let stubs: Vec<PlacedStub> = serde_json::from_value(recorded.clone())?;
        for other in stubs.iter().filter(|stub| stub.fluid != name) {
            for n in [1, 2] {
                let tile = add(other.pipe, other.outward, n);
                reserved.insert(tile);
                reserved.extend([N, E, S, W].into_iter().map(|d| add(tile, d, 1)));
            }
        }
    }
    if let Some(bus) = ctx.bus_state(None) {
        for m in bus.modules.iter().chain(bus.detached.iter()) {
            for port in &m.ports {
                if !m.external.contains(&port.name) {
                    continue;
                }
                let Some(fl) = port.items.first().map(String::as_str) else { continue };
                if !data.is_fluid(fl) || fl == name {
                    continue;
                }
                let outward = opposite(port.d);
                let base = (port.x, port.y);
                for n in [1, 2] {
                    let tile = add(base, outward, n);
                    if !original.contains_key(&tile) {
                        reserved.insert(tile);
                    }
                    for d in [N, E, S, W] {
                        let nb = add(tile, d, 1);
                        if !original.contains_key(&nb) {
                            reserved.insert(nb);
                        }
                    }
                }
            }
        }
    }
    let known_tiles: FxSet<_> = known.iter().flat_map(Entity::tiles).collect();
    let known_non_fluid = district::store(ctx)?
        .with_snapshot(Some(&surface), |snap| known_non_fluid_tiles(snap, halo))?;
    let visible_belts = scan.belt_tiles(&data);
    for y in halo.y0..halo.y1 {
        for x in halo.x0..halo.x1 {
            let tile = (x, y);
            if is_tile_in_boxes(tile, &no_ai) {
                if original.contains_key(&tile) { return Err(err("已有管口进入 [NO_AI] 禁建区")); }
                reserved.insert(tile);
            }
            // If a live player/AI building has no known model, don't put a new pipe
            // against it: the unknown entity could expose a fluid connection.
            // Cliffs / out-of-map / neutral obstacles ('X') and recorded AI non-fluid
            // entities stay tile-blocked via `scan.blocked_tiles` but cannot mix fluids.
            let ch = scan.at(tile);
            if matches!(ch, b'A' | b'H') && !known_tiles.contains(&tile)
                && !(ch == b'A' && (visible_belts.contains(&tile) || known_non_fluid.contains(&tile)))
            {
                for d in [N,E,S,W] { reserved.insert(add(tile,d,1)); }
            }
        }
    }
    reserved.extend(extra_blocked.iter().copied());
    unavailable.extend(reserved.iter().copied());
    let mut fittings = Vec::new();
    let mut network_parts = Vec::new();
    for source in &supplied {
        let stub_pipe = make(&data,PIPE,source.pipe.0,source.pipe.1,N)?.role(&fluid_role(&name));
        for part in [&source.machine, &stub_pipe].into_iter().chain(&source.pole) {
            if part.tiles().any(|tile| unavailable.contains(&tile) || known_tiles.contains(&tile)) {
                return Err(err("供料设备或出料管与现场冲突"));
            }
        }
        fittings.push(source.machine.clone());
        fittings.extend(source.pole.iter().cloned());
        network_parts.push(stub_pipe);
    }
    known.extend(fittings.iter().chain(&network_parts).cloned());
    let tank_roots: HashSet<Tile> = roots
        .iter()
        .filter(|r| r.stub.machine == TANK)
        .map(|r| r.stub.pipe)
        .collect();
    let supplies: Vec<_> = roots.iter().filter(|r| r.stub.kind == "out").map(|r| r.stub.pipe)
        .chain(supplied.iter().map(|r| r.pipe)).collect();
    let route = |blocked: &FxSet<Tile>| route_supplied_with_tanks(
        &data, &name, (area.x0, area.y0, area.x1 - 1, area.y1 - 1),
        &stubs, &known, blocked, &supplies, &tank_roots,
    );
    let planet = crate::rules::surface_ctx::canonical_planet(&surface);
    let can_fill_water = mode == "instant"
        && matches!(planet.as_str(), "nauvis" | "gleba")
        && ctx.tech().recipe_enabled("landfill");
    let can_fill_aquilo_ice = mode == "instant"
        && planet == "aquilo"
        && ctx.tech().recipe_enabled("concrete");
    let can_fill_aquilo_ocean = can_fill_aquilo_ice && ctx.tech().recipe_enabled("ice-platform");
    let fillable = if can_fill_water || can_fill_aquilo_ice {
        fillable_ground_tiles(
            &unavailable, &reserved, area, &scan, &no_ai, margin.max(2),
            can_fill_water || can_fill_aquilo_ocean,
            can_fill_aquilo_ice,
        )
    } else {
        FxSet::default()
    };
    let added = match route(&unavailable) {
        Ok(added) => added,
        Err(Error::Named(kind, _)) if kind == "PipeRouteError" && !fillable.is_empty() => {
            // The module may sit on fill only under its entities. Retry with
            // eligible water in the search space, then preflight and fill only
            // the tiles physically used by the validated route.
            unavailable.retain(|tile| !fillable.contains(tile));
            route(&unavailable)?
        }
        Err(error) => return Err(error),
    };
    network_parts.extend(added);
    let pumps: Vec<_> = network_parts.iter().filter(|e| e.name == PUMP).collect();
    if network_parts.is_empty() || roots.len() + network_parts.len() - pumps.len() > MAX_SEGMENT_TILES {
        return Err(err("拟议总管无法在一帧内完整确认"));
    }
    if !pumps.is_empty() && step.rate > 1200.0 {
        return Err(err("专用流体总管的设计需求超过单台中继泵的额定流量"));
    }
    let mut power_extension = Vec::new();
    if !pumps.is_empty() || supplied.iter().any(|source| source.pole.is_some()) {
        use crate::logistics::{fluid::FluidSupplier, mining::Supplier};
        let mut builder = Supplier::new(ctx.clone())?;
        let mut anchors: Vec<_> = ctx.bus_poles(Some(&plan.district_id)).into_iter().filter(|&p| area.contains_tile(p)).collect();
        if anchors.is_empty() { return Err(err("找不到供料设备可接入的电杆")); }
        let mut occupied: FxSet<_> = known.iter().chain(&network_parts).flat_map(Entity::tiles).collect();
        let mut avoid_poles = unavailable;
        avoid_poles.retain(|tile| !fillable.contains(tile));
        for y in halo.y0..halo.y1 {
            for x in halo.x0..halo.x1 {
                if !lease.contains_tile((x, y)) {
                    avoid_poles.insert((x, y));
                }
            }
        }
        for pump in pumps {
            let power = FluidSupplier::new(ctx.clone(), &mut builder).pump_poles_on_fill(
                std::slice::from_ref(pump), &anchors, "small-electric-pole", &mut occupied,
                &avoid_poles, Some(&fillable),
            )?;
            if power.iter().any(|p| !lease.contains_tile(p.tile()) || is_tile_in_boxes(p.tile(), &no_ai)) {
                return Err(err("中继泵电力线路超出已授权范围"));
            }
            anchors.extend(power.iter().map(Entity::tile));
            power_extension.extend(power);
        }
        for pole in supplied.iter().filter_map(|source| source.pole.as_ref()) {
            let extension = builder.poles_along(&[], &[pole.tile()], &anchors, "small-electric-pole", &occupied, 4)?;
            for pole in extension {
                if !lease.contains_tile(pole.tile()) || !occupied.insert(pole.tile()) {
                    return Err(err("供料电力线路超出已授权范围"));
                }
                power_extension.push(pole);
            }
        }
    }
    step.params.insert("_chemical_topology".into(), serde_json::to_value(Topology {
        roots, added: network_parts.clone(), supplied, power_extension: power_extension.clone(),
    })?);
    fittings.extend(power_extension);
    fittings.extend(network_parts);
    let added = fittings;
    Ok(added)
}

impl Topology {
    fn parts(&self) -> Vec<Entity> {
        self.roots.iter().map(|r| Entity::new(PIPE, r.stub.pipe.0, r.stub.pipe.1, 1, 1, N))
            .chain(self.added.iter().cloned()).collect()
    }
}

/// Pipes of finished manifolds that led only to ports which are gone once `module` is:
/// each dead end back to the first junction, supply or port still in use. Left standing,
/// the pipe at an old port touches the port of the next cell built in that bay.
pub(super) fn dead_ends(snap: &WorldSnapshot, data: &GameData, module: &str) -> Vec<Entity> {
    let pipes: BTreeMap<Tile, (&str, &str)> = snap.assets.assets.values()
        .filter(|a| a.owner == "ai" && matches!(a.name.as_str(), PIPE | PTG | PUMP))
        .map(|a| ((a.x, a.y), (a.name.as_str(), a.module_id.as_str())))
        .collect();
    let mut out = Vec::new();
    for record in snap.plans.values() {
        for step in record.plan.steps.iter().filter(|s| {
            s.status == "done" && matches!(s.kind.as_str(), "chemical_manifold" | "chemical_raw")
        }) {
            let Some(topology) = step.params.get("_chemical_topology").cloned()
                .and_then(|v| serde_json::from_value::<Topology>(v).ok()) else { continue };
            let owner = |tile: &Tile| pipes.get(tile).map_or("", |(_, module)| module);
            if !topology.roots.iter().any(|r| owner(&r.stub.pipe) == module) {
                continue;
            }
            let cells = format!("{}:", record.plan_id);
            let manifold = format!("{cells}{}", step.id);
            let mut parts: Vec<_> = topology.roots.iter().map(|r| r.stub.pipe)
                .filter(|tile| owner(tile) != module && owner(tile).starts_with(&cells))
                .map(|(x, y)| Entity::new(PIPE, x, y, 1, 1, N)).collect();
            let ports = parts.len();
            parts.extend(topology.added.iter()
                .filter(|e| pipes.get(&e.tile()) == Some(&(e.name.as_str(), manifold.as_str()))).cloned());
            let Ok(graph) = network(&parts, data) else { continue };
            let kept = |i: usize| i < ports || topology.supplied.iter().any(|s| s.pipe == parts[i].tile());
            let mut gone = vec![false; parts.len()];
            let mut pending: Vec<_> = (ports..parts.len()).collect();
            while let Some(i) = pending.pop() {
                let mut links = graph.edges[i].iter().copied().filter(|&j| !gone[j]);
                let (next, junction) = (links.next(), links.next().is_some());
                if gone[i] || kept(i) || junction {
                    continue;
                }
                gone[i] = true;
                pending.extend(next);
            }
            out.extend(parts.into_iter().zip(gone).filter_map(|(part, gone)| gone.then_some(part)));
        }
    }
    out
}

fn verify(topology: &Topology, parts: &[Entity], rows: &[Json], job: i64, data: &GameData) -> Result<Vec<u64>> {
    let graph = network(parts, data)?;
    let pipe_indices: Vec<_> = graph.segments.iter().enumerate().filter_map(|(i, group)| group.map(|g| (i, g))).collect();
    if job <= 0 || pipe_indices.len() != rows.len() || topology.roots.is_empty() || topology.added.is_empty() {
        return Err(err("现场管网无法对应待确认的施工任务"));
    }
    let mut units = BTreeSet::new();
    let mut receipt = vec![0; parts.len()];
    let mut actual_segments = BTreeMap::new();
    let mut planned_segments = BTreeMap::new();
    for (&(i, group), row) in pipe_indices.iter().zip(rows) {
        let pipe = &parts[i];
        let segment = row["segment"].as_u64().filter(|v| *v > 0).ok_or_else(|| err("现场管段无法识别"))?;
        if actual_segments.insert(group, segment).is_some_and(|previous| previous != segment)
            || planned_segments.insert(segment, group).is_some_and(|previous| previous != group)
        {
            return Err(err("实际分段与管网设计不一致"));
        }
        let unit = row["unit"].as_u64().filter(|v| *v > 0 && units.insert(*v)).ok_or_else(|| err("现场管线缺失或重复"))?;
        let recorded = topology.roots.get(i).map_or((job, None, None),
            |r| (r.job, Some(r.unit), r.original_job));
        if row["x"] != pipe.x || row["y"] != pipe.y || row["name"] != pipe.name || row["status"] != "ok"
            || !matches_build(row, recorded.0, recorded.1, recorded.2)
            || (pipe.name == PTG && row["direction"] != pipe.d)
        {
            return Err(err("实际管线与声明位置、方向或施工归属不符"));
        }
        receipt[i] = unit;
    }
    for (&(i, _), row) in pipe_indices.iter().zip(rows) {
        let pipe = &parts[i];
        let contacts = row["connections"].as_array().ok_or_else(|| err("游戏没有提供物理连接"))?;
        let mut permitted = BTreeSet::new();
        for &j in &graph.edges[i] {
            let neighbour = &parts[j];
            if neighbour.name == PUMP {
                let (x, y) = neighbour.center();
                let unit = contacts.iter().find(|c| {
                    c["name"] == PUMP && matches_build(c, job, None, None) && c["direction"] == neighbour.d
                        && c["x"].as_f64() == Some(x) && c["y"].as_f64() == Some(y)
                }).and_then(|c| c["unit"].as_u64()).filter(|u| *u > 0)
                    .ok_or_else(|| err("中继泵的位置、朝向或施工归属不符"))?;
                if receipt[j] == 0 {
                    if !units.insert(unit) { return Err(err("中继泵的实体记录重复")); }
                    receipt[j] = unit;
                } else if receipt[j] != unit {
                    return Err(err("同一中继泵两端的实体记录不符"));
                }
            }
            permitted.insert(receipt[j]);
        }
        if let Some(root) = topology.roots.get(i) {
            let machine = contacts.iter().find(|contact| machine_matches(root, contact))
                .and_then(|contact| contact["unit"].as_u64()).filter(|unit| !units.contains(unit))
                .ok_or_else(|| err("关联设备已更换或更改配方"))?;
            permitted.insert(machine);
        }
        for source in topology.supplied.iter().filter(|s| s.pipe == pipe.tile()) {
            let (x,y) = source.machine.center();
            let contact = contacts.iter().find(|c| {
                c["name"] == source.machine.name && c["x"].as_f64() == Some(x)
                    && c["y"].as_f64() == Some(y) && matches_build(c, job, None, None) && c["direction"] == source.machine.d
            }).and_then(|c| c["unit"].as_u64()).filter(|u| *u > 0 && !units.contains(u))
                .ok_or_else(|| err("现场供料井与施工来源不符"))?;
            permitted.insert(contact);
        }
        let attached: BTreeSet<_> = contacts.iter().filter_map(|c| c["unit"].as_u64()).collect();
        if permitted != attached || attached.len() != contacts.len() {
            return Err(err("发现未计划的连接或管口脱落"));
        }
    }
    Ok(receipt)
}

pub(super) fn confirm(
    ctx: &LogisticsContext, plan: &Plan, proposal: &super::placement::Proposal, job: i64, verify_layout: bool,
) -> Result<Vec<u64>> {
    let step = &proposal.step;
    let mut topology: Topology = serde_json::from_value(step.params.get("_chemical_topology").cloned().unwrap_or(Json::Null))?;
    let fluid = step.params.get("fluid").and_then(Json::as_str).ok_or_else(|| err("原施工记录缺少流体类型"))?;
    let recorded = sources(plan, step, fluid, step.kind == "chemical_raw")?;
    if recorded.len() != topology.roots.len() {
        return Err(err("原施工记录的专用管口数量不一致"));
    }
    for (root, old) in topology.roots.iter_mut().zip(recorded) {
        if root.stub != old.stub {
            return Err(err("原施工记录的专用管口已变更"));
        }
        // Existing journals may record a recovery job without the original
        // construction identity. The completed producer's stage supplies it.
        root.original_job.get_or_insert(old.job);
        root.machine_original_job.get_or_insert(old.job);
    }
    let parts = topology.parts();
    let positions: Vec<_> = parts.iter().filter(|e| e.name != PUMP).map(Entity::tile).collect();
    let data = ctx.data();
    let validate = |reply: &Json| -> Result<Vec<u64>> {
        let units = verify(&topology, &parts, reply["rows"].as_array().unwrap(), job, &data)?;
        if verify_layout {
            let count = proposal.request["entities"].as_array().filter(|e| !e.is_empty())
                .ok_or_else(|| err("原施工记录没有实体布局"))?.len() as u64;
            let reply = ctx.bridge().call("check_placement", proposal.request.clone())?;
            if reply["preflight"]["exists"] != count {
                return Err(err("原施工任务已过期，未确认完整实体布局"));
            }
        }
        Ok(units)
    };
    let reply = pipe_snapshot(ctx, &positions)?;
    let error = match validate(&reply) {
        Ok(units) => return Ok(units),
        Err(error) => error,
    };
    if !restore_build_ghosts(ctx, proposal, job, &reply)? {
        return Err(error);
    }
    validate(&pipe_snapshot(ctx, &positions)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shoreline_manifold_can_consider_water_without_unblocking_reserved_tiles() {
        let record: Json = serde_json::from_str(include_str!(
            "../../tests/fixtures/s2_submerged_manifold_port.json"
        )).unwrap();
        let from: Tile = serde_json::from_value(record["from"].clone()).unwrap();
        let mut grid = Grid::new(from.0, from.1, from.0 + 5, from.1 + 4);
        grid.put_chunk(from.0, from.1, record["cells"].as_array().unwrap());
        let blocked = grid.blocked_tiles(0, None);
        let reserved = [(427, 11)].into_iter().collect();
        assert!(blocked.contains(&(426, 11)));
        let fillable = fillable_liquid_tiles(&blocked, &reserved,
            BoxI::new(425, 10, 430, 14), &grid, &[], 0);
        assert!(fillable.contains(&(426, 11)));
        assert!(!fillable.contains(&(427, 11)));
        assert!(!fillable.contains(&(426, 12)));
    }

    #[test]
    fn aquilo_manifold_unblocks_meltable_and_ocean_tiles_outside_reserved_and_no_ai() {
        let mut grid = Grid::new(0, 0, 5, 3);
        grid.put_chunk(0, 0, &[json!("MMIMM"), json!("MI.IM"), json!("MMXMM")]);
        let blocked = grid.blocked_tiles(0, None);
        let reserved = [(2, 0)].into_iter().collect();
        let no_ai = [(4.0, 0.0, 5.0, 3.0)];
        let ice_only = fillable_ground_tiles(
            &blocked, &reserved, BoxI::new(0, 0, 5, 3), &grid, &no_ai, 0, false, true,
        );
        assert!(ice_only.contains(&(0, 0)));
        assert!(!ice_only.contains(&(1, 1)), "ocean should stay blocked without ice-platform");
        assert!(!ice_only.contains(&(2, 2)), "cliff/hard obstacle must stay blocked");
        assert!(!ice_only.contains(&(4, 0)), "no_ai tile must stay blocked");

        let ice_and_ocean = fillable_ground_tiles(
            &blocked, &reserved, BoxI::new(0, 0, 5, 3), &grid, &no_ai, 0, true, true,
        );
        assert!(ice_and_ocean.contains(&(1, 1)));
        assert!(!ice_and_ocean.contains(&(2, 0)), "reserved intake tile must stay blocked");
        assert!(!ice_and_ocean.contains(&(2, 2)));
        assert!(!ice_and_ocean.contains(&(4, 1)));
    }

    #[test]
    fn long_manifold_windows_keep_a_bounded_scan() {
        let stub = |x, y| Stub { pipe: (x, y), outward: N };
        let lease = BoxI::new(-20, -100, 700, 500);
        let narrow = build_window(&[stub(0, 0), stub(284, 4)], lease).unwrap();
        assert_eq!((narrow.width(), narrow.height()), (313, 33));
        let long = build_window(&[stub(0, 0), stub(514, 6)], lease).unwrap();
        assert_eq!((long.width(), long.height()), (543, 35));
        assert!(build_window(&[stub(0, 0), stub(350, 350)], lease).is_err());
        assert!(build_window(&[stub(-21, 0), stub(30, 0)], lease).is_err());
    }

    #[test]
    fn demolishing_a_cell_clears_only_the_pipes_that_led_to_it() {
        use crate::world::{AssetRecord, PlanRecord};
        let data = crate::rules::gamedata::bundled_space_age();
        let root = |x: i64, side: &str| OwnedRoot {
            stub: PlacedStub {
                port: side.into(), fluid: "sulfuric-acid".into(), rate: 0.2, kind: side.into(), pipe: (x, 1),
                outward: N, machine: "assembling-machine-2".into(), machine_center: (x as f64 + 0.5, 3.5),
                recipe: "processing-unit".into(),
            },
            unit: 1, job: 1, original_job: None, machine_unit: 2, machine_job: None,
            machine_original_job: None, module: String::new(),
        };
        // maker at x=0, users at x=11 and x=24, one acid line above all three.
        let added = vec![
            Entity::new(PIPE, 0, 0, 1, 1, N), Entity::new(PTG, 1, 0, 1, 1, W), Entity::new(PTG, 10, 0, 1, 1, E),
            Entity::new(PIPE, 11, 0, 1, 1, N), Entity::new(PIPE, 12, 0, 1, 1, N),
            Entity::new(PTG, 13, 0, 1, 1, W), Entity::new(PTG, 23, 0, 1, 1, E), Entity::new(PIPE, 24, 0, 1, 1, N),
        ];
        let mut snap = WorldSnapshot::default();
        let mut own = |name: &str, (x, y): Tile, module: &str| {
            let row: AssetRecord = serde_json::from_value(
                json!({"asset_id":format!("{module}:{x}:{y}"),"name":name,"x":x,"y":y,"module_id":module})).unwrap();
            snap.assets.assets.insert(row.asset_id.clone(), row);
        };
        for (x, cell) in [(0, "p8:maker"), (11, "p8:middle"), (24, "p8:end")] { own(PIPE, (x, 1), cell); }
        for pipe in &added { own(&pipe.name, pipe.tile(), "p8:acid"); }
        let mut step = PlanStep::new("acid", "chemical_manifold", "");
        step.status = "done".into();
        step.params.insert("_chemical_topology".into(), serde_json::to_value(Topology {
            roots: vec![root(0, "out"), root(11, "in"), root(24, "in")], added, supplied: vec![], power_extension: vec![],
        }).unwrap());
        let mut plan = Plan::new("p8", "rocket-part", 0.0);
        plan.steps.push(step);
        snap.plans.insert("p8".into(), PlanRecord {
            plan_id: "p8".into(), product: plan.product.clone(), rate: 0.0, status: "done".into(), plan, pending_hooks: vec![],
        });
        let cleared = |snap: &WorldSnapshot, cell: &str| {
            let mut xs: Vec<_> = dead_ends(snap, &data, cell).iter().map(|e| e.x).collect();
            xs.sort_unstable();
            xs
        };
        assert_eq!(cleared(&snap, "p8:end"), [12, 13, 23, 24]);
        assert!(cleared(&snap, "p8:middle").is_empty(), "the line still runs through to the last user");
        assert!(cleared(&snap, "p9:other").is_empty());
        snap.assets.assets.shift_remove("p8:middle:11:1");
        assert_eq!(cleared(&snap, "p8:end"), [0, 1, 10, 11, 12, 13, 23, 24]);
        // A player's record on a cleared tile stays on the ledger.
        let players: AssetRecord = serde_json::from_value(
            json!({"asset_id":"theirs","name":"iron-chest","x":12,"y":0,"owner":"player"})).unwrap();
        snap.assets.assets.insert(players.asset_id.clone(), players);
        assert_eq!(snap.asset_ledger().ai_asset_ids_at_tiles(&[(12, 0)]), ["p8:acid:12:0"]);
        // Once a branch is off the ledger, what is left is worked out without it.
        for x in [12, 13, 23, 24] { snap.assets.assets.shift_remove(&format!("p8:acid:{x}:0")); }
        assert_eq!(cleared(&snap, "p8:maker"), [0, 1, 10, 11]);
        assert_eq!(snap.asset_ledger().standing_pipes().iter().filter(|(_, module)| *module == "p8:acid").count(), 4);
    }

    #[test]
    fn live_segment_requires_exact_edges_directions_and_original_units() {
        let data = crate::rules::gamedata::bundled_space_age();
        let root = |x: i64, side: &str, unit, owner, machine_unit| OwnedRoot {
            stub: PlacedStub {
                port: side.into(), fluid: "petroleum-gas".into(), rate: 0.5, kind: side.into(),
                pipe: (x, 0), outward: if x == 0 { E } else { W },
                machine: "chemical-plant".into(), machine_center: (x as f64 + 0.5, -1.5),
                recipe: "plastic-bar".into(),
            },
            unit, job: owner, original_job: None, machine_unit, machine_job: None,
            machine_original_job: None, module: String::new(),
        };
        let topology = Topology {
            roots: vec![root(0, "out", 1, 101, 20), root(6, "in", 2, 102, 21)],
            added: vec![Entity::new(PTG, 1, 0, 1, 1, W), Entity::new(PTG, 5, 0, 1, 1, E)], supplied: vec![],
            power_extension: vec![],
        };
        let pipes = topology.parts();
        let mut rows: Vec<_> = pipes.iter().enumerate().map(|(i, e)| {
            let (owner, links) = match i {
                0 => (101, vec![json!({"unit":3}), json!({
                    "unit":20, "name":"chemical-plant", "recipe":"plastic-bar", "build_job":101, "x":0.5, "y":-1.5
                })]),
                1 => (102, vec![json!({"unit":4}), json!({
                    "unit":21, "name":"chemical-plant", "recipe":"plastic-bar", "build_job":102, "x":6.5, "y":-1.5
                })]),
                2 => (103, vec![json!({"unit":1}), json!({"unit":4})]),
                _ => (103, vec![json!({"unit":2}), json!({"unit":3})]),
            };
            json!({"x":e.x,"y":e.y,"status":"ok","name":e.name,"unit":i+1,
                   "build_job":owner,"direction":e.d,"segment":77,"connections":links})
        }).collect();
        assert_eq!(verify(&topology,&pipes,&rows,103,&data).unwrap(), [1,2,3,4]);
        for (i, field, altered) in [
            (0, "unit", json!(5)), (1, "build_job", json!(103)), (2, "direction", json!(N)),
            (3, "segment", json!(79)), (2, "connections", json!([{"unit":1},{"unit":4},{"unit":99}])),
        ] {
            let mut faulty = rows.clone();
            faulty[i][field] = altered;
            assert!(verify(&topology,&pipes,&faulty,103,&data).is_err(), "{field}");
        }
        let mut restored = rows.clone();
        restored[2]["unit"] = json!(30);
        restored[2]["build_job"] = json!(201);
        restored[2]["original_build_job"] = json!(103);
        restored[0]["connections"][0]["unit"] = json!(30);
        restored[3]["connections"][1]["unit"] = json!(30);
        assert_eq!(verify(&topology, &pipes, &restored, 103, &data).unwrap(), [1, 2, 30, 4]);
        restored[2]["original_build_job"] = json!(99);
        assert!(verify(&topology, &pipes, &restored, 103, &data).is_err());
        rows[0]["connections"][1]["recipe"] = json!("light-oil-cracking");
        assert!(verify(&topology,&pipes,&rows,103,&data).is_err());
    }

    #[test]
    fn live_segment_verifies_storage_tank_root_without_recipe() {
        let data = crate::rules::gamedata::bundled_space_age();
        let src_root = OwnedRoot {
            stub: PlacedStub {
                port: "out:heavy-oil".into(), fluid: "heavy-oil".into(), rate: 5.0, kind: "out".into(),
                pipe: (0, 0), outward: E,
                machine: "oil-refinery".into(), machine_center: (0.5, 3.5),
                recipe: "advanced-oil-processing".into(),
            },
            unit: 1, job: 101, original_job: None, machine_unit: 20, machine_job: None,
            machine_original_job: None, module: String::new(),
        };
        let tank_root = OwnedRoot {
            stub: PlacedStub {
                port: "in:heavy-oil".into(), fluid: "heavy-oil".into(), rate: 5.0, kind: "in".into(),
                pipe: (6, 0), outward: W,
                machine: TANK.into(), machine_center: (7.5, 1.5),
                recipe: String::new(),
            },
            unit: 2, job: 102, original_job: None, machine_unit: 21, machine_job: None,
            machine_original_job: None, module: String::new(),
        };
        let topology = Topology {
            roots: vec![src_root, tank_root],
            added: vec![Entity::new(PTG, 1, 0, 1, 1, W), Entity::new(PTG, 5, 0, 1, 1, E)],
            supplied: vec![],
            power_extension: vec![],
        };
        let pipes = topology.parts();
        let rows = vec![
            json!({"x":0,"y":0,"status":"ok","name":PIPE,"unit":1,"build_job":101,"direction":N,"segment":88,
                "connections":[
                    {"unit":3},
                    {"unit":20,"name":"oil-refinery","recipe":"advanced-oil-processing","build_job":101,"x":0.5,"y":3.5}
                ]}),
            json!({"x":6,"y":0,"status":"ok","name":PIPE,"unit":2,"build_job":102,"direction":N,"segment":88,
                "connections":[
                    {"unit":4},
                    {"unit":21,"name":TANK,"build_job":102,"x":7.5,"y":1.5}
                ]}),
            json!({"x":1,"y":0,"status":"ok","name":PTG,"unit":3,"build_job":103,"direction":W,"segment":88,
                "connections":[{"unit":1},{"unit":4}]}),
            json!({"x":5,"y":0,"status":"ok","name":PTG,"unit":4,"build_job":103,"direction":E,"segment":88,
                "connections":[{"unit":2},{"unit":3}]}),
        ];
        assert_eq!(verify(&topology, &pipes, &rows, 103, &data).unwrap(), [1, 2, 3, 4]);
    }

    #[test]
    fn known_non_fluid_ai_pole_exempts_halo_while_keeping_fluid_and_player_entities_guarded() {
        let mut snap = crate::world::WorldSnapshot::default();
        let mut add_asset = |id: &str, name: &str, x: i64, y: i64, w: i64, owner: &str| {
            let a: crate::world::AssetRecord = serde_json::from_value(json!({
                "asset_id": id, "name": name, "x": x, "y": y, "w": w, "h": w, "owner": owner
            })).unwrap();
            snap.assets.assets.insert(id.into(), a);
        };
        add_asset("pole_ai", "small-electric-pole", -910, 417, 1, "ai");
        add_asset("belt_ai", "fast-transport-belt", -911, 417, 1, "ai");
        add_asset("pole_player", "small-electric-pole", -905, 417, 1, "player");
        add_asset("drill_ai", "electric-mining-drill", -900, 417, 3, "ai");
        add_asset("chem_ai", "chemical-plant", -895, 417, 3, "ai");
        let halo = BoxI::new(-920, 405, -885, 430);
        let safe = known_non_fluid_tiles(&snap, halo);
        assert!(safe.contains(&(-910, 417)));
        assert!(safe.contains(&(-911, 417)));
        assert!(!safe.contains(&(-905, 417)), "player entities must remain guarded");
        assert!(!safe.contains(&(-900, 417)), "drills can have uranium fluid boxes");
        assert!(!safe.contains(&(-895, 417)), "chemical plants have fluid boxes");
    }

    #[test]
    fn pipe_snapshot_chunks_large_manifolds_within_bridge_batch_limit() {
        use crate::core::{Bridge, Settings};
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use std::sync::{Arc, Mutex};

        struct BatchBridge {
            sizes: Mutex<Vec<usize>>,
        }
        impl Bridge for BatchBridge {
            fn call(&self, command: &str, args: Json) -> Result<Json> {
                assert_eq!(command, "fluid_segments");
                let pos = args["positions"].as_array().unwrap();
                assert!(pos.len() <= FLUID_SEGMENTS_BATCH);
                self.sizes.lock().unwrap().push(pos.len());
                let rows: Vec<Json> = pos
                    .iter()
                    .map(|p| json!({"x": p[0], "y": p[1], "status": "ok", "segment": 7}))
                    .collect();
                Ok(json!({"surface": args["surface"], "tick": 42, "rows": rows, "owned_job_restore": true}))
            }
        }
        let bridge = Arc::new(BatchBridge { sizes: Mutex::new(Vec::new()) });
        let data = crate::rules::gamedata::bundled_space_age();
        let settings = Arc::new(std::sync::RwLock::new(Settings::default()));
        let perc = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perc, None, None, None);
        let positions: Vec<Tile> = (0..1500).map(|x| (x, -238)).collect();
        let snap = pipe_snapshot(&ctx, &positions).unwrap();
        assert_eq!(*bridge.sizes.lock().unwrap(), vec![FLUID_SEGMENTS_BATCH, 476]);
        assert_eq!(snap["rows"].as_array().unwrap().len(), 1500);
        assert_eq!(snap["owned_job_restore"], json!(true));
        assert_eq!(snap["rows"][1499]["x"], json!(1499));
    }
}

