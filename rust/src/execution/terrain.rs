use crate::core::{BoxI, Error, Json, JsonExt, Result, Tile};
use crate::geometry::{
    bus_layout::{BusManager, BusState, Diff, LaneDetour},
    routers::belt_router::{route_with_retry, FxSet, RouteResult},
    templates::{
        base::{is_ug, underground_pairs, Entity, Layout, E},
        production,
    },
    terrain_math::{
        is_liquid_char, is_meltable_char, planet_terrain_plan, CONCRETE_ITEM, FILL_MAX, LOOK_MAX,
        MERGE, SPAN_MAX,
    },
};
use crate::logistics::{base::{is_tile_in_boxes, Box4}, LogisticsContext};
use crate::perception::scanner::Grid;
use crate::world::{CorridorLease, Plan, PlanStep};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

fn ground(ch: char) -> bool {
    is_liquid_char(ch) || is_meltable_char(ch) || ch == 'X'
}

fn spans(grid: &Grid, area: &BoxI) -> Vec<(i64, i64)> {
    let mut blocked: Vec<(i64, i64)> = Vec::new();
    for x in area.x0..area.x1 {
        if !(area.y0..area.y1).any(|y| ground(grid.at_char((x, y)))) {
            continue;
        }
        match blocked.last_mut() {
            Some((_, end)) if x <= *end + MERGE => *end = x,
            _ => blocked.push((x, x)),
        }
    }
    blocked
}

fn bridge_width(ctx: &LogisticsContext, bus: &BusState) -> Result<i64> {
    let data = ctx.data();
    let ug = data.underground_for(&bus.belt_now())?;
    let belt = data.undergrounds.get(&ug).map_or(4, |p| p.max_distance - 1);
    let pole = data
        .poles
        .get(&bus.pole)
        .map_or(4, |p| (p.wire_distance - 1.5).floor() as i64);
    Ok(belt.min(pole).max(0))
}

pub(super) fn bus_step(kind: &str) -> bool {
    matches!(
        kind,
        "external_lane"
            | "smelting"
            | "steel"
            | "module"
            | "chemical_cell"
            | "depot"
            | "landing"
            | "silo"
            | "raw_lane"
            | "lab_chain"
            | "sa_biolab"
            | "sa_foundry"
            | "sa_emp"
            | "sa_biochamber"
            | "sa_cryo"
            | "sa_chem_fluid"
            | "sa_scrap_recycler"
            | "sa_ag_farm"
            | "sa_bacteria_ore"
            | "sa_captive_spawner"
            | "uranium"
            | "kovarex"
            | "bus_export"
            | "byproduct_buffer"
    )
}

#[derive(Clone, Copy)]
struct Cliff {
    at: (f64, f64),
    bounds: BoxI,
}

pub(crate) fn protected_tile(grid: &Grid, no_ai: &[Box4], (x, y): Tile, margin: i64) -> bool {
    is_tile_in_boxes((x, y), no_ai)
        || (-margin..=margin)
            .any(|dx| (-margin..=margin).any(|dy| grid.at((x + dx, y + dy)) == b'H'))
}

impl Cliff {
    fn in_scope(self, area: &BoxI, exact: Option<(f64, f64)>) -> bool {
        match exact {
            Some(at) => self.at == at,
            None => self.bounds.overlaps(area),
        }
    }
}

fn collect(
    ctx: &LogisticsContext,
    area: &BoxI,
    strict: bool,
    exact_cliff: Option<(f64, f64)>,
) -> Result<(BTreeMap<Tile, char>, Vec<(f64, f64)>)> {
    let margin = ctx.s_margin().max(2);
    let scan = area.expanded(margin + 8);
    let grid = ctx.scan_grid(scan.x0, scan.y0, scan.x1, scan.y1)?;
    let detail = ctx.bridge().call(
        "terrain_detail",
        json!({
            "surface":ctx.surface(),"area":[[scan.x0,scan.y0],[scan.x1,scan.y1]],
            "water":false,"meltable":false
        }),
    )?;
    let mut cliffs = Vec::new();
    for row in detail.list_of("cliffs") {
        let bounds: Vec<_> = row.list_of("box").iter().filter_map(Json::as_f64).collect();
        let [x0, y0, x1, y1] = bounds.as_slice() else {
            continue;
        };
        let Some(at) = row["x"].as_f64().zip(row["y"].as_f64()) else {
            continue;
        };
        let bounds = BoxI::new(
            (x0 + 0.01).floor() as i64,
            (y0 + 0.01).floor() as i64,
            (x1 - 0.01).ceil() as i64,
            (y1 - 0.01).ceil() as i64,
        );
        let cliff = Cliff { at, bounds };
        if cliff.in_scope(area, exact_cliff) {
            cliffs.push(cliff);
        }
    }
    let (_, no_ai) = ctx.zones()?;
    let protected = |tile| protected_tile(&grid, &no_ai, tile, margin);
    let blocked_tile =
        |(x, y)| Error::Command(format!("改地形经过受保护或无法施工的地块 ({x},{y})"));
    let mut tiles = BTreeMap::new();
    if exact_cliff.is_none() {
        for x in area.x0..area.x1 {
            for y in area.y0..area.y1 {
                let tile = (x, y);
                let ch = grid.at_char(tile);
                if is_liquid_char(ch) || is_meltable_char(ch) {
                    if strict && protected(tile) {
                        return Err(blocked_tile(tile));
                    }
                    tiles.insert(tile, ch);
                } else if strict && ch == 'X' && !cliffs.iter().any(|c| c.bounds.contains_tile(tile)) {
                    return Err(blocked_tile(tile));
                }
            }
        }
    }
    if strict {
        for cliff in &cliffs {
            for x in cliff.bounds.x0..cliff.bounds.x1 {
                for y in cliff.bounds.y0..cliff.bounds.y1 {
                    if protected((x, y)) {
                        return Err(blocked_tile((x, y)));
                    }
                }
            }
        }
    }
    Ok((tiles, cliffs.into_iter().map(|cliff| cliff.at).collect()))
}

pub(crate) fn survey_for_clearance(
    ctx: &LogisticsContext,
    area: BoxI,
) -> Result<(BTreeMap<Tile, char>, Vec<(f64, f64)>)> {
    let mut tiles = BTreeMap::new();
    let mut cliffs = Vec::new();
    for x in (area.x0..area.x1).step_by(160) {
        for y in (area.y0..area.y1).step_by(160) {
            let piece = BoxI::new(x, y, x.saturating_add(160).min(area.x1), y.saturating_add(160).min(area.y1));
            let (mut new_tiles, new_cliffs) = collect(ctx, &piece, true, None)?;
            tiles.append(&mut new_tiles);
            for cliff in new_cliffs {
                if !cliffs.contains(&cliff) { cliffs.push(cliff); }
            }
        }
    }
    Ok((tiles, cliffs))
}

/// Clear only cliffs reported by the physical placement preflight. Leave
/// other obstacles, and the area between cliffs, to the normal site search.
pub(super) fn clear_blocking_cliffs(ctx: &LogisticsContext, label: &str, preflight: &Json) -> Result<bool> {
    let conflicts = preflight.list_of("conflicts");
    if preflight["preflight"]["conflict"].as_u64() != Some(conflicts.len() as u64)
        || preflight["preflight"]["player_block"] != 0 || preflight["preflight"]["self_block"] != 0
        || !conflicts.iter().any(|row| row["reason"] == "cliff")
        || conflicts.iter().any(|row| !matches!(row["reason"].as_str(), Some("cliff" | "water" | "meltable")))
    {
        return Ok(false);
    }
    let mut positions = Vec::new();
    for row in conflicts.iter().filter(|row| row["reason"] == "cliff") {
        let Some((x,y)) = row["at"]["x"].as_f64().zip(row["at"]["y"].as_f64()) else {
            return Ok(false);
        };
        if !positions.contains(&(x,y)) {
            positions.push((x,y));
        }
    }
    clear_cliff_positions(ctx, label, &positions)
}

fn clear_cliff_positions(ctx: &LogisticsContext, label: &str, positions: &[(f64, f64)]) -> Result<bool> {
    if positions.is_empty() {
        return Ok(false);
    }
    for &(x,y) in positions {
        let (tx,ty) = (x.floor() as i64, y.floor() as i64);
        // A rotated cliff can have its position outside its collision box.
        // Match the reported position and still check the entire footprint.
        match collect(ctx, &BoxI::new(tx, ty, tx + 1, ty + 1), true, Some((x, y))) {
            Ok((_,cliffs)) if cliffs.contains(&(x,y)) => {}
            Ok(_) | Err(Error::Command(_)) => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    let staged = [json!({"tiles":[],"cliffs":positions})];
    let result = submit(ctx, "instant", &format!("{label}:placement-cliffs"), &staged)?;
    Ok(result.iter().any(|row| row["destroyed"].as_u64().is_some_and(|count| count > 0)))
}

#[derive(Default)]
struct PlacementTerrain {
    water: HashSet<Tile>,
    cliffs: Vec<(f64, f64)>,
    cliff_hits: Vec<Json>,
    cliff_tiles: BTreeSet<Tile>,
    obstructions: Vec<Json>,
}

fn no_protected_conflicts(preflight: &Json) -> bool {
    preflight["preflight"]["self_block"] == 0 && preflight["preflight"]["player_block"] == 0
}

fn collect_placement_terrain(
    preflight: &Json, entities: &[Entity], terrain: &mut PlacementTerrain,
) -> Option<()> {
    let conflicts = preflight.list_of("conflicts");
    if preflight["preflight"]["conflict"].as_u64() != Some(conflicts.len() as u64)
        || !no_protected_conflicts(preflight)
    {
        return None;
    }
    for row in conflicts {
        match row["reason"].as_str() {
            Some("water" | "meltable") => {
                let index = row["i"].as_u64()?.checked_sub(1)? as usize;
                terrain.water.extend(entities.get(index)?.tiles());
            }
            Some("cliff") => {
                let at = row["at"]["x"].as_f64().zip(row["at"]["y"].as_f64())?;
                if !terrain.cliffs.contains(&at) {
                    terrain.cliffs.push(at);
                }
                let mut hit = row.as_object()?.clone();
                hit.remove("i");
                terrain.cliff_hits.push(Json::Object(hit));
                if let Some(index) = row["i"].as_u64().and_then(|v| v.checked_sub(1)) {
                    if let Some(ent) = entities.get(index as usize) {
                        terrain.cliff_tiles.extend(ent.tiles());
                    }
                } else if let Some((x, y)) = row["x"].as_f64().zip(row["y"].as_f64()) {
                    terrain.cliff_tiles.insert((x.floor() as i64, y.floor() as i64));
                }
            }
            Some("human_entity" | "player_entity") => return None,
            _ => {
                let mut obstruction = row.as_object()?.clone();
                obstruction.remove("i");
                terrain.obstructions.push(Json::Object(obstruction));
            }
        }
    }
    Some(())
}

fn cell_scan_groups(cells: &HashSet<Tile>, margin: i64) -> Option<Vec<(BoxI, Vec<Tile>)>> {
    if cells.is_empty() {
        return Some(Vec::new());
    }
    let area = BoxI::new(
        cells.iter().map(|t| t.0).min()?,
        cells.iter().map(|t| t.1).min()?,
        cells.iter().map(|t| t.0).max()? + 1,
        cells.iter().map(|t| t.1).max()? + 1,
    );
    if area.width() <= 128 && area.height() <= 128 {
        return Some(vec![(area.expanded(margin), cells.iter().copied().collect())]);
    }
    // Long-span routes (e.g. a 350-tile mining belt crossing lakes near both
    // ends) have a huge sparse bounding box; scan compact 64x64 tile buckets
    // instead of rejecting on the global span.
    let mut buckets: BTreeMap<(i64, i64), Vec<Tile>> = BTreeMap::new();
    for &tile in cells {
        buckets
            .entry((tile.0.div_euclid(64), tile.1.div_euclid(64)))
            .or_default()
            .push(tile);
    }
    if buckets.len() > 256 {
        return None;
    }
    let mut groups = Vec::with_capacity(buckets.len());
    for tiles in buckets.into_values() {
        let b = BoxI::new(
            tiles.iter().map(|t| t.0).min()?,
            tiles.iter().map(|t| t.1).min()?,
            tiles.iter().map(|t| t.0).max()? + 1,
            tiles.iter().map(|t| t.1).max()? + 1,
        );
        groups.push((b.expanded(margin), tiles));
    }
    Some(groups)
}

fn split_water_batches(water: &BTreeMap<Tile, char>, batch_max: usize, total_max: usize) -> Option<Vec<BTreeMap<Tile, char>>> {
    if water.is_empty() || water.len() > total_max || batch_max == 0 {
        return None;
    }
    let mut batches = Vec::with_capacity(water.len().div_ceil(batch_max));
    let mut current = BTreeMap::new();
    for (&tile, &ch) in water {
        current.insert(tile, ch);
        if current.len() >= batch_max {
            batches.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        batches.push(current);
    }
    Some(batches)
}

fn reject_water_fill(preflight: &mut Json, reason: &str) -> Result<bool> {
    preflight["water_fill_reject"] = json!(reason);
    Ok(false)
}

pub(crate) fn fill_blocking_water(
    ctx: &LogisticsContext, label: &str, preflight: &mut Json, diff: &mut Diff, allow_relocations: bool,
) -> Result<bool> {
    let conflicts = preflight.list_of("conflicts");
    if !no_protected_conflicts(preflight) {
        return reject_water_fill(preflight, "protected_conflict");
    }
    if !conflicts.iter().any(|row| matches!(row["reason"].as_str(), Some("water" | "meltable"))) {
        return reject_water_fill(preflight, "no_water_conflict");
    }
    let surface = ctx.surface();
    let mut terrain = PlacementTerrain::default();
    if preflight["preflight"]["conflict"].as_u64() == Some(conflicts.len() as u64) {
        if collect_placement_terrain(preflight, &diff.add, &mut terrain).is_none() {
            return reject_water_fill(preflight, "collect_failed");
        }
    } else {
        // Slice in 256-entity chunks first so unobstructed regions finish in 1 RPC each;
        // only chunks whose conflict count exceeds the 40-row cap bisect further.
        let mut pending: Vec<_> = diff.add.chunks(256).rev().collect();
        while let Some(batch) = pending.pop() {
            let probe = Diff { add: batch.to_vec(), remove: diff.remove.clone() };
            let request = super::placement::request(ctx, &probe, &surface, label, "instant");
            let checked = ctx.bridge().call("check_placement", request)?;
            if !no_protected_conflicts(&checked) {
                return reject_water_fill(preflight, "bisect_protected");
            }
            if checked["preflight"]["conflict"].as_u64() == Some(checked.list_of("conflicts").len() as u64) {
                if collect_placement_terrain(&checked, batch, &mut terrain).is_none() {
                    return reject_water_fill(preflight, "bisect_collect_failed");
                }
            } else if batch.len() > 1 {
                let (a, b) = batch.split_at(batch.len() / 2);
                pending.extend([b, a]);
            } else {
                return reject_water_fill(preflight, "bisect_truncated");
            }
        }
    }
    let PlacementTerrain { water: cells, cliffs, cliff_hits, cliff_tiles, obstructions } = terrain;
    if !obstructions.is_empty() {
        preflight["other_obstructions"] = json!(obstructions.iter().take(256).collect::<Vec<_>>());
    }
    if !cliff_hits.is_empty() {
        preflight["other_cliffs"] = json!(cliff_hits.iter().take(256).collect::<Vec<_>>());
    } else if !cliffs.is_empty() {
        preflight["other_cliffs"] = json!(cliffs.iter().take(256).map(|(x, y)| json!({"x": x, "y": y, "reason": "cliff"})).collect::<Vec<_>>());
    }
    if !cliff_tiles.is_empty() {
        preflight["cliff_tiles"] = json!(cliff_tiles.iter().map(|&(x, y)| [x, y]).collect::<Vec<_>>());
    }
    if cells.is_empty() {
        return reject_water_fill(preflight, "empty_cells");
    }
    if !allow_relocations {
        if !cliffs.is_empty() && !ctx.tech().recipe_enabled("cliff-explosives") {
            return reject_water_fill(preflight, "disallowed_cliffs");
        }
        if !obstructions.is_empty() {
            return reject_water_fill(preflight, "disallowed_obstructions");
        }
    }
    let mut adjusted = None;
    if !obstructions.is_empty() {
        let all_relocatable_poles = obstructions.len() <= 16
            && obstructions.iter().all(|row| {
                row["reason"] == "ai_entity"
                    && row["what"]
                        .as_str()
                        .is_some_and(|w| ctx.data().poles.contains_key(w))
            });
        if !all_relocatable_poles {
            return reject_water_fill(preflight, "pole_relocation_failed");
        }
        let mut moved = diff.clone();
        if !super::placement::move_blocking_poles(ctx, &mut moved, &obstructions)?
            || !obstructions.iter().all(|row| {
                let at = row["at"]["x"].as_f64().zip(row["at"]["y"].as_f64());
                row["reason"] == "ai_entity" && moved.remove.iter().any(|pole| {
                    row["what"] == pole.name && at == Some(pole.center())
                })
            })
        {
            return reject_water_fill(preflight, "pole_relocation_failed");
        }
        let poles = Diff { add: moved.add[diff.add.len()..].to_vec(), remove: moved.remove.clone() };
        let probe = super::placement::request(ctx, &poles, &surface, label, "instant");
        if ctx.bridge().call("check_placement", probe)?["preflight"]["conflict"] != 0 {
            return reject_water_fill(preflight, "pole_probe_conflict");
        }
        adjusted = Some(moved);
    }
    let margin = ctx.s_margin().max(2);
    let Some(scan_groups) = cell_scan_groups(&cells, margin) else {
        return reject_water_fill(preflight, "too_many_scan_buckets");
    };
    let no_ai = ctx.zones()?.1;
    let district = ctx.active_district_id();
    let obstacles = super::district::store(ctx)?.with_snapshot(Some(&surface), |snapshot| {
        let traversable = snapshot
            .spatial
            .districts
            .get(&district)
            .is_some_and(|lease| lease.allow_internal_traversal);
        let passable_corridors: Vec<String> = snapshot
            .spatial
            .corridors
            .values()
            .filter(|corridor| {
                super::district::is_managed_belt(corridor)
                    || (traversable && super::district::is_managed_pipe(corridor, &district))
            })
            .map(|corridor| corridor.corridor_id.clone())
            .collect();
        snapshot
            .spatial_registry()
            .query_obstacles(None, &[district], &passable_corridors, true, true)
    })?;
    let is_aquilo = crate::rules::surface_ctx::canonical_planet(&surface) == "aquilo";
    let mut water = BTreeMap::new();
    for (scan, group_cells) in scan_groups {
        let grid = ctx.scan_grid(scan.x0, scan.y0, scan.x1, scan.y1)?;
        for tile in group_cells {
            let ch = grid.at_char(tile);
            let mapped = if is_liquid_char(ch) || is_meltable_char(ch) {
                Some(ch)
            } else if is_aquilo && matches!(ch, 'T' | 'R') {
                Some('M')
            } else {
                None
            };
            if let Some(ground_ch) = mapped {
                if obstacles.iter().any(|area| area.contains_tile(tile)) {
                    return reject_water_fill(preflight, "obstacle_tile");
                }
                if protected_tile(&grid, &no_ai, tile, margin) {
                    return reject_water_fill(preflight, "protected_tile");
                }
                water.insert(tile, ground_ch);
            }
        }
    }
    if water.is_empty() {
        return reject_water_fill(preflight, "no_water_on_grid");
    }
    let batch_max = FILL_MAX as usize;
    let total_max = batch_max.saturating_mul(6);
    let Some(water_batches) = split_water_batches(&water, batch_max, total_max) else {
        return reject_water_fill(preflight, "too_many_water_tiles");
    };
    let mut plans = Vec::with_capacity(water_batches.len());
    let tech = ctx.tech();
    for batch in &water_batches {
        let plan = planet_terrain_plan(&surface, batch, &[], CONCRETE_ITEM, false)?;
        if plan["bom"].as_object().is_none_or(|bom| bom.keys().any(|item| !tech.recipe_enabled(item))) {
            return reject_water_fill(preflight, "no_landfill");
        }
        plans.push(plan);
    }
    if !cliffs.is_empty() {
        let bus_lane_only_locked_cliffs = allow_relocations
            && !ctx.tech().recipe_enabled("cliff-explosives")
            && !cliff_tiles.is_empty()
            && cliff_tiles.iter().all(|t| {
                diff.add.iter().any(|e| {
                    matches!(e.role.as_str(), "bus-lane" | "bus-lane-detour") && e.tile() == *t
                })
            });
        if !bus_lane_only_locked_cliffs && !clear_cliff_positions(ctx, label, &cliffs)? {
            return reject_water_fill(preflight, "cliff_clear_failed");
        }
    }
    let mut filled = false;
    for (idx, plan) in plans.iter().enumerate() {
        let tag = if plans.len() == 1 {
            format!("{label}:placement-water")
        } else {
            format!("{label}:placement-water:{}", idx + 1)
        };
        let results = submit(ctx, "instant", &tag, plan.list_of("stages"))?;
        if results.iter().any(|row| ["tiles", "overlay_done"].iter()
            .any(|key| row[*key].as_u64().is_some_and(|count| count > 0)))
        {
            filled = true;
        }
    }
    if !filled {
        return reject_water_fill(preflight, "zero_tiles_filled");
    }
    if let Some(adjusted) = adjusted {
        *diff = adjusted;
    }
    Ok(true)
}

pub(super) struct WetSlotSpan {
    pub columns: (i64, i64),
    pub reason: String,
}

/// Half-open column spans of terrain that placement cannot fill or clear in the module rows:
/// water and lava it cannot fill, and cliffs while cliff explosives are locked.
pub(super) fn wet_slot_spans(ctx: &LogisticsContext, bus: &BusState, x0: i64, x1: i64, depth: i64) -> Result<Vec<WetSlotSpan>> {
    let y0 = bus.geom().slot_y();
    if x1 <= x0 || depth <= 0 || x1 - x0 > LOOK_MAX {
        return Ok(Vec::new());
    }
    let area = BoxI::new(x0, y0, x1, y0 + depth);
    let grid = ctx.scan_grid(area.x0, area.y0, area.x1, area.y1)?;
    let tech = ctx.tech();
    let mut spans = unfillable_spans(&grid, area, &ctx.surface(), |item| tech.recipe_enabled(item));
    if !tech.recipe_enabled("cliff-explosives") {
        spans.extend(cliff_spans(&grid, area));
        spans.sort_by_key(|span| span.columns);
    }
    Ok(spans)
}

/// Half-open column spans with a cliff in the module rows. Modules cannot stand on a cliff
/// that cannot be blown up, so the bus has to go around it; counting these up front lets a
/// cliff-ridden district read as full and the plan move to open ground, instead of squeezing
/// modules into the gaps between cliffs where their supply belts then have no way in.
pub(super) fn cliff_spans(grid: &Grid, area: BoxI) -> Vec<WetSlotSpan> {
    let mut spans = Vec::new();
    let mut start: Option<i64> = None;
    for x in area.x0..=area.x1 {
        let cliff = x < area.x1 && (area.y0..area.y1).any(|y| grid.at_char((x, y)) == 'X');
        match (cliff, start) {
            (true, None) => start = Some(x),
            (false, Some(a)) => {
                spans.push(WetSlotSpan {
                    columns: (a, x),
                    reason: format!("x={a} 起有悬崖（悬崖炸药未解锁，模块只能绕开）"),
                });
                start = None;
            }
            _ => {}
        }
    }
    spans
}

pub(super) fn unfillable_spans(grid: &Grid, area: BoxI, surface: &str, enabled: impl Fn(&str) -> bool) -> Vec<WetSlotSpan> {
    let mut spans = Vec::new();
    let mut band = BTreeMap::<Tile, char>::new();
    let mut finish_band = |band: &mut BTreeMap<Tile, char>, end| {
        if let Some((reason, &(start, _))) = unfillable(surface, band, &enabled).zip(band.keys().next()) {
            spans.push(WetSlotSpan { columns: (start, end), reason });
        }
        band.clear();
    };
    for x in area.x0..area.x1 {
        let before = band.len();
        band.extend((area.y0..area.y1).filter_map(|y| {
            let tile = (x, y);
            let ch = grid.at_char(tile);
            (is_liquid_char(ch) || is_meltable_char(ch)).then_some((tile, ch))
        }));
        if band.len() == before {
            finish_band(&mut band, x);
        }
    }
    finish_band(&mut band, area.x1);
    spans
}

fn max_fill_tiles(surface: &str) -> i64 {
    if crate::rules::surface_ctx::canonical_planet(surface) == "aquilo" {
        FILL_MAX * 6
    } else {
        FILL_MAX
    }
}

/// Why placement cannot fill `wet` now: more tiles than one fill may cover, a tile
/// this surface has no cover for, or a fill material whose recipe is still locked.
fn unfillable(surface: &str, wet: &BTreeMap<Tile, char>, enabled: impl Fn(&str) -> bool) -> Option<String> {
    let &(first, _) = wet.keys().next()?;
    let max_fill = max_fill_tiles(surface);
    if wet.len() as i64 > max_fill {
        return Some(format!("x={first} 起有 {} 格水面/熔岩，超过一次填海上限 {max_fill}", wet.len()));
    }
    let Ok(plan) = planet_terrain_plan(surface, wet, &[], CONCRETE_ITEM, false) else {
        return Some(format!("x={first} 起有 {} 格水面/熔岩，这个星球上填不了", wet.len()));
    };
    let locked: Vec<&str> = plan["bom"].as_object().into_iter().flatten()
        .map(|(item, _)| item.as_str()).filter(|item| !enabled(item)).collect();
    (!locked.is_empty()).then(|| format!(
        "x={first} 起有 {} 格水面/熔岩，填海材料 {} 还没解锁", wet.len(), locked.join("、")))
}

/// Tiles a spawner or worm must stay clear of where the bus would grow: closer and
/// placement hits it, or the new modules sit in its attack range.
const NEST_CLEAR: i64 = 32;

/// Why the bus should not grow from x0 to x1 (trunk and module rows `depth` deep):
/// spawners or worms within `NEST_CLEAR` of it. A failed query counts as none.
pub(super) fn nests_near(ctx: &LogisticsContext, bus: &BusState, x0: i64, x1: i64, depth: i64) -> Result<Option<String>> {
    if x1 <= x0 {
        return Ok(None);
    }
    let area = growth_area(bus, x0, x1, depth);
    Ok(nest_reason(&nest_points(ctx, &area), &area))
}

pub(super) fn nest_blocked_slots(
    ctx: &LogisticsContext, bus: &BusState, first: i64, width: i64, depth: i64, count: i64,
) -> Vec<Option<String>> {
    let area = growth_area(bus, first, first + count - 1 + width, depth);
    let points = nest_points(ctx, &area);
    (first..first + count)
        .map(|x| nest_reason(&points, &growth_area(bus, x, x + width, depth)))
        .collect()
}

fn growth_area(bus: &BusState, x0: i64, x1: i64, depth: i64) -> BoxI {
    let geom = bus.geom();
    BoxI::new(x0, geom.north_edge(bus.rows() + 2) - 1, x1, geom.slot_y() + depth.max(1))
}

fn nest_points(ctx: &LogisticsContext, area: &BoxI) -> Vec<(f64, f64)> {
    if ctx.perception.enemies_disabled(&ctx.surface()) {
        return vec![];
    }
    let near = area.expanded(NEST_CLEAR);
    let center = ((near.x0 + near.x1) / 2, (near.y0 + near.y1) / 2);
    let radius = (near.width() as f64).hypot(near.height() as f64) / 2.0 + 1.0;
    let Ok(found) = ctx.bridge().call("enemy_bases", json!({
        "center": [center.0, center.1], "radius": radius, "raw": true, "surface": ctx.surface(),
    })) else {
        return vec![];
    };
    if found["peaceful"] == true {
        return vec![];
    }
    found.list_of("points").iter()
        .filter_map(|p| Some((p.get(0)?.as_f64()?, p.get(1)?.as_f64()?)))
        .collect()
}

fn nest_reason(points: &[(f64, f64)], area: &BoxI) -> Option<String> {
    nests_in(points, area).map(|(n, (x, y))| format!(
        "x={} 往东要占的地方 {NEST_CLEAR} 格内有 {n} 个虫巢/虫塔（最近在 ({x:.0},{y:.0})），模块会放不下或一建好就挨打",
        area.x0
    ))
}

/// How many of `points` lie within `NEST_CLEAR` of `area`, and the first of them.
fn nests_in(points: &[(f64, f64)], area: &BoxI) -> Option<(usize, (f64, f64))> {
    let near = area.expanded(NEST_CLEAR);
    let hits: Vec<_> = points.iter().copied()
        .filter(|&(x, y)| near.contains_tile((x.floor() as i64, y.floor() as i64)))
        .collect();
    hits.first().map(|&first| (hits.len(), first))
}

fn terrain_item_native_to_surface(item: &str, surface: &str) -> bool {
    let planet = crate::rules::surface_ctx::canonical_planet(surface);
    match item {
        "cliff-explosives" => planet == "vulcanus",
        "foundation" | "ice-platform" => planet == "aquilo",
        _ => true,
    }
}

/// Terrain materials that cannot be researched/produced as a side prerequisite of a normal
/// bus expansion (e.g. locked `cliff-explosives` on Nauvis where calcite is absent, or
/// `cliff-explosives`/`foundation` before their triggers and required science packs are
/// unlocked): surface-incompatible, missing local planet raw inputs, unknown, trigger-gated,
/// or requiring science packs whose recipe is not yet enabled. Once a terrain material is
/// unlocked (`recipe_enabled`), or on its native planet after its triggers and science packs
/// are unlocked, `add_by_bus` runs normally.
#[cfg(test)]
fn unviable_bus_terrain_reason(
    tech: &crate::rules::tech::TechState,
    data: &crate::rules::GameData,
    surface: &str,
    items: &[String],
) -> Option<String> {
    unviable_bus_terrain_for_surface(tech, data, surface, items, true)
}

fn unviable_bus_terrain_for_surface(
    tech: &crate::rules::tech::TechState,
    data: &crate::rules::GameData,
    surface: &str,
    items: &[String],
    has_silo: bool,
) -> Option<String> {
    let locked: Vec<String> = items
        .iter()
        .filter(|item| !tech.recipe_enabled(item))
        .cloned()
        .collect();
    if locked.is_empty() {
        return None;
    }
    for item in &locked {
        if !terrain_item_native_to_surface(item, surface) {
            return Some(format!("{item} 依赖外星原料，无法在 {surface} 本地作为改地形前置"));
        }
        if let Some(rec) = data.recipes.get(item) {
            if !data.conditions_met(&rec.surface_conditions, surface) {
                return Some(format!("{item} 不能在 {surface} 制造"));
            }
        }
    }
    let path = tech.path_for_recipes(&locked);
    if !path.unknown.is_empty() {
        return Some(format!("未知配方 {:?}", path.unknown));
    }
    if !path.triggers.is_empty() {
        return Some(format!("受未完成触发科技 {:?} 限制", path.triggers));
    }
    let locked_packs: Vec<&str> = path
        .packs
        .keys()
        .map(String::as_str)
        .filter(|pack| !tech.recipe_enabled(pack))
        .collect();
    if !locked_packs.is_empty() {
        return Some(format!("需要尚未解锁的科技包 {:?}", locked_packs));
    }
    if !has_silo {
        let own_pack = match crate::rules::surface_ctx::canonical_planet(surface).as_str() {
            "vulcanus" => Some("metallurgic-science-pack"),
            "fulgora" => Some("electromagnetic-science-pack"),
            "gleba" => Some("agricultural-science-pack"),
            "aquilo" => Some("cryogenic-science-pack"),
            _ => None,
        };
        if let Some(pack) = own_pack {
            if path.packs.contains_key(pack) {
                return Some(format!(
                    "{surface} 尚无火箭发射井，无法运回 {pack} 研究改地形前置"
                ));
            }
        }
    }
    None
}

fn water_prefill_spans(
    grid: &Grid,
    band: &BoxI,
    allow_cliffs: bool,
    obstacles: &[BoxI],
    max_tiles: i64,
) -> Vec<(i64, i64)> {
    let mut raw: Vec<(i64, i64, i64)> = Vec::new();
    for x in band.x0..band.x1 {
        let mut wet = 0i64;
        let mut has_cliff = false;
        for y in band.y0..band.y1 {
            let ch = grid.at_char((x, y));
            if is_liquid_char(ch) || is_meltable_char(ch) {
                wet += 1;
            } else if ch == 'X' {
                has_cliff = true;
            }
        }
        if wet == 0 || (has_cliff && !allow_cliffs) {
            continue;
        }
        match raw.last_mut() {
            Some((start, end, count))
                if x <= *end + MERGE
                    && x - *start + 1 <= 64
                    && *count + wet <= max_tiles =>
            {
                *end = x;
                *count += wet;
            }
            _ => raw.push((x, x, wet)),
        }
    }
    let mut out = Vec::new();
    let mut total = 0i64;
    for (a, b, count) in raw {
        let span_box = BoxI::new(a, band.y0, b + 1, band.y1);
        if obstacles.iter().any(|o| o.overlaps(&span_box)) {
            continue;
        }
        if total + count > max_tiles {
            break;
        }
        total += count;
        out.push((a, b));
    }
    out
}

pub(super) fn add_by_bus(ctx: &LogisticsContext, plan: &mut Plan, bus: &BusState, instant_research: bool) -> Result<()> {
    let Some(before) = plan.steps.iter().position(|step| bus_step(&step.kind)) else {
        return Ok(());
    };
    let Some(bounds) = ctx
        .with_snap(|snap| {
            snap.spatial
                .districts
                .get(&plan.district_id)
                .map(|d| d.bounds)
        })
        .flatten()
    else {
        return Ok(());
    };
    let data = ctx.data();
    let width: i64 = plan
        .steps
        .iter()
        .filter(|step| bus_step(&step.kind))
        .filter_map(|step| production::layout(&step.kind, &json!(step.params), &data).ok())
        .map(|layout| layout.size().0 + bus.slot_gap)
        .sum();
    if width <= 0 {
        return Ok(());
    }
    let new_lanes = plan
        .steps
        .iter()
        .filter(|step| bus_step(&step.kind))
        .flat_map(|step| step.outputs.keys())
        .filter(|item| !data.is_fluid(item) && bus.lane_of(item).is_none())
        .count() as i64;
    let geom = bus.geom();
    let reach = bridge_width(ctx, bus)?;
    // Aquilo silo plans place their 13-wide rocket-silo module at the east end of
    // the bus footprint (after the raw lanes), beyond the pre-silo district box and
    // often beyond the currently revealed scanner columns. Do not clip the terrain
    // prefill to the stale district bound for these plans; the water span below is
    // extended to cover the full planned corridor so the silo placement never lands
    // on unfilled ocean.
    let aquilo_silo = crate::rules::surface_ctx::canonical_planet(&ctx.surface()) == "aquilo"
        && plan.steps.iter().any(|s| s.kind == "silo");
    let x1 = if aquilo_silo {
        // width includes the 13-wide silo module + slot gap, but the bus allocator
        // places the silo after the raw lanes with its own routing clearance and
        // its eastward drop/belt row can sit a full module corridor past them; add
        // a 128-tile east corridor margin so every silo candidate + drop belts are dry.
        (bus.end_x + width + 128).min(bus.end_x + LOOK_MAX)
    } else {
        (bus.end_x + width + 32)
            .min(bus.end_x + LOOK_MAX)
            .min(bounds.x1)
    };
    let surface = ctx.surface();
    let planet = crate::rules::surface_ctx::canonical_planet(&surface);
    // When landfill is already unlocked on Nauvis/Gleba, pre-fill water across
    // the upcoming corridor and upper/lower module bands in one upfront terrain
    // step (strictly bounded by FILL_MAX, excluding locked cliffs and foreign
    // obstacles) so individual modules do not stall on per-slot water fills.
    if matches!(planet.as_str(), "nauvis" | "gleba") && ctx.tech().recipe_enabled("landfill") {
        let band_x0 = bus.end_x.max(bounds.x0);
        let band = BoxI::new(band_x0, bounds.y0, x1, bounds.y1);
        if band.width() > 0
            && band.height() > 0
            && band.width() <= LOOK_MAX
            && band.width() * band.height() <= 160_000
        {
            let grid = ctx.scan_grid(band.x0, band.y0, band.x1, band.y1)?;
            let allow_cliffs = ctx.tech().recipe_enabled("cliff-explosives");
            let district = ctx.active_district_id();
            let obstacles = super::district::store(ctx)?.with_snapshot(Some(&surface), |s| {
                s.spatial_registry()
                    .query_obstacles(None, &[district], &[], true, true)
            })?;
            let spans_ok =
                water_prefill_spans(&grid, &band, allow_cliffs, &obstacles, FILL_MAX - 256);
            if !spans_ok.is_empty() {
                let mut step = PlanStep::new("terrain", "terrain", "清理总线与模块带水域");
                step.params = super::district::map(
                    json!({"rows":[band.y0,band.y1],"spans":spans_ok,"surface":surface}),
                );
                if let Ok(raw) = terrain_materials(ctx, &step, true) {
                    if let Ok(bom) =
                        serde_json::from_value::<BTreeMap<String, i64>>(raw["bom"].clone())
                    {
                        let tech = ctx.tech();
                        if !bom.is_empty()
                            && bom.keys().all(|item| tech.recipe_enabled(item))
                        {
                            step.bom = bom.into_iter().collect();
                            for (item, count) in &step.bom {
                                *plan.bom.entry(item.clone()).or_default() += count;
                            }
                            plan.warnings.push(format!(
                                "总线及模块带施工前一次性填水，材料：{}",
                                raw["bom"]
                            ));
                            for next in plan
                                .steps
                                .iter_mut()
                                .skip(before)
                                .filter(|other| bus_step(&other.kind))
                            {
                                next.needs.push(step.id.clone());
                            }
                            plan.steps.insert(before, step);
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
    let area = BoxI::new(
        if aquilo_silo {
            // The silo's shared-input belt taps run across the existing bus
            // district; prefill every wet tile across the bus width so the
            // silo candidate and its belt connections never land on ocean.
            bus.x0.max(bounds.x0)
        } else {
            (bus.end_x - reach - 4).max(bus.x0 + 2).max(bounds.x0)
        },
        (geom.north_edge(bus.rows() + new_lanes + 1) - 1).max(bounds.y0),
        x1,
        geom.slot_y().min(bounds.y1),
    );
    if area.height() == 0 || area.width() == 0 {
        return Ok(());
    }
    let grid = ctx.scan_grid(area.x0, area.y0, area.x1, area.y1)?;
    let mut wide: Vec<_> = spans(&grid, &area)
        .into_iter()
        .filter(|&(start, end)| {
            (aquilo_silo || end - start + 1 > reach)
                && !bus.gaps.iter().any(|&(a, b)| a <= start && end <= b)
        })
        .collect();
    if aquilo_silo {
        // Do not ask the terrain guard to fill through another corridor's leased
        // boxes (the terrain apply rejects spans overlapping other leases). Drop any
        // wet span that overlaps existing corridor boxes; the remaining silo-bus
        // spans still cover the belt-tap gaps.
        let leased: Vec<BoxI> = ctx
            .with_snap(|snap| {
                snap.spatial
                    .corridors
                    .values()
                    .flat_map(|c| c.boxes.iter().copied())
                    .collect()
            })
            .unwrap_or_default();
        wide.retain(|&(a, b)| {
            let span = BoxI::new(a, area.y0, b + 1, area.y1);
            !leased.iter().any(|boxed| boxed.overlaps(&span))
        });
        if let Some(idx) = (0..wide.len()).max_by_key(|&i| wide[i].1) {
            let target_end = (x1 - 1).max(wide[idx].1);
            if target_end > wide[idx].1 {
                wide[idx].1 = target_end;
            }
        }
    }
    if wide.is_empty() {
        return Ok(());
    }
    let mut step = PlanStep::new("terrain", "terrain", "清理总线走廊");
    step.params = super::district::map(
        json!({"rows":[area.y0,area.y1],"spans":wide,"surface":ctx.surface()}),
    );
    let mut raw = terrain_materials(ctx, &step, false)?;
    let mut bom: BTreeMap<String, i64> = serde_json::from_value(raw["bom"].clone())?;
    if bom.is_empty() {
        return Ok(());
    }
    let mut items: Vec<_> = bom.keys().cloned().collect();
    if !instant_research {
        let tech = ctx.tech();
        let surface = ctx.surface();
        let has_silo = ctx
            .with_snap(|snap| snap.assets.assets.values().any(|a| a.name == "rocket-silo"))
            .unwrap_or(false);
        if let Some(reason) = unviable_bus_terrain_for_surface(&tech, &data, &surface, &items, has_silo) {
            let mut kept_spans = Vec::new();
            if wide.len() > 1 {
                for &span in &wide {
                    let mut probe = PlanStep::new("terrain", "terrain", "清理总线走廊");
                    probe.params = super::district::map(
                        json!({"rows":[area.y0,area.y1],"spans":[span],"surface":surface}),
                    );
                    let probe_raw = terrain_materials(ctx, &probe, false)?;
                    let probe_bom: BTreeMap<String, i64> =
                        serde_json::from_value(probe_raw["bom"].clone())?;
                    let probe_items: Vec<_> = probe_bom.keys().cloned().collect();
                    if !probe_items.is_empty()
                        && unviable_bus_terrain_for_surface(&tech, &data, &surface, &probe_items, has_silo).is_none()
                    {
                        kept_spans.push(span);
                    }
                }
            }
            if kept_spans.is_empty() {
                plan.warnings.push(format!(
                    "跳过暂无法解锁的总线改地形前置（材料：{}，{}），改由施工阶段按需架桥/绕行",
                    raw["bom"], reason
                ));
                return Ok(());
            }
            plan.warnings.push(format!(
                "跳过部分暂无法解锁的总线改地形走廊（{}），保留可施工段落 {:?}",
                reason, kept_spans
            ));
            step.params = super::district::map(
                json!({"rows":[area.y0,area.y1],"spans":kept_spans,"surface":ctx.surface()}),
            );
            raw = terrain_materials(ctx, &step, false)?;
            bom = serde_json::from_value(raw["bom"].clone())?;
            if bom.is_empty() {
                return Ok(());
            }
            items = bom.keys().cloned().collect();
        }
    }
    step.bom = bom.into_iter().collect();
    if !instant_research && data.lab_inputs.contains(&plan.product) {
        check_science_materials(ctx, &plan.product, &items)?;
    }
    let path = ctx.tech().path_for_recipes(&items);
    step.research = path.techs;
    for (item, count) in &step.bom {
        *plan.bom.entry(item.clone()).or_default() += count;
    }
    plan.warnings
        .push(format!("总线施工前需要改地形，材料：{}", raw["bom"]));
    for next in plan
        .steps
        .iter_mut()
        .skip(before)
        .filter(|other| bus_step(&other.kind))
    {
        next.needs.push(step.id.clone());
    }
    plan.steps.insert(before, step);
    Ok(())
}

fn check_science_materials(ctx: &LogisticsContext, pack: &str, materials: &[String]) -> Result<()> {
    let tech = ctx.tech();
    for item in materials.iter().filter(|item| !tech.recipe_enabled(item)) {
        let path = tech.path_for_recipes(&[item.clone()]);
        if let Some(name) = path.techs.iter().find(|name| {
            tech.techs.get(*name).is_some_and(|t| t.ingredients.contains_key(pack))
        }) {
            return Err(Error::Command(format!(
                "这条产线无法生产首批 {pack}。总线改地形需要 {item}，其前置科技 {name} 需要 {pack}。请改用无需这项改地形的工业区，或先从已有产线供给科技包。"
            )));
        }
    }
    Ok(())
}

pub(super) fn validate_science_terrain(ctx: &LogisticsContext, plan: &Plan) -> Result<()> {
    if !ctx.data().lab_inputs.contains(&plan.product) { return Ok(()); }
    for step in plan.steps.iter().filter(|s| s.kind == "terrain"
        && !matches!(s.status.as_str(), "done" | "skipped"))
    {
        let recorded: Vec<_> = step.bom.keys().cloned().collect();
        if check_science_materials(ctx, &plan.product, &recorded).is_err() {
            let work = terrain_materials(ctx, step, false)?;
            let required = work["bom"].as_object().into_iter()
                .flat_map(|bom| bom.keys().cloned()).collect::<Vec<_>>();
            if let Err(error) = check_science_materials(ctx, &plan.product, &required) {
                return Err(Error::Command(format!(
                    "计划 {}。{error} 换址时可用 abandon_plan 关闭当前计划，再按原产物重新规划。", plan.id,
                )));
            }
        }
    }
    Ok(())
}

fn terrain_materials(ctx: &LogisticsContext, step: &PlanStep, strict: bool) -> Result<Json> {
    let (y0, y1): (i64, i64) = serde_json::from_value(step.params["rows"].clone())?;
    let spans: Vec<(i64, i64)> = serde_json::from_value(step.params["spans"].clone())?;
    let surface = ctx.surface();
    if step
        .params
        .get("surface")
        .and_then(Json::as_str)
        .is_some_and(|s| s != surface)
    {
        return Err(Error::Value("改地形步骤属于其他表面".into()));
    }
    let ctx_store = super::district::store(ctx)?;
    let district = ctx.active_district_id();
    let others = ctx_store.with_snapshot(Some(&surface), |s| {
        s.spatial_registry()
            .query_obstacles(None, &[district], &[], true, true)
    })?;
    let is_aquilo = crate::rules::surface_ctx::canonical_planet(&surface) == "aquilo";
    let max_span = if is_aquilo { SPAN_MAX * 2 } else { SPAN_MAX };
    let max_fill = max_fill_tiles(&surface);
    let mut tiles = BTreeMap::new();
    let mut cliffs = Vec::new();
    let mut size = 0;
    for (a, b) in spans {
        let width = b.saturating_sub(a).saturating_add(1);
        let height = y1.saturating_sub(y0);
        if ![a, b, y0, y1].iter().all(|n| n.unsigned_abs() < 1_000_000)
            || width <= 0
            || height <= 0
            || width > LOOK_MAX
            || height > 1024
        {
            return Err(Error::Value("改地形走廊的范围无效".into()));
        }
        let area = BoxI::new(a, y0, b + 1, y1);
        size += area.width() * area.height();
        if size > 160_000
            || (strict && (width > max_span || others.iter().any(|o| o.overlaps(&area))))
        {
            return Err(Error::Command(
                "改地形范围过大或进入其他领地与公共走廊".into(),
            ));
        }
        let (mut new_tiles, new_cliffs) = collect(ctx, &area, strict, None)?;
        tiles.append(&mut new_tiles);
        for cliff in new_cliffs {
            if !cliffs.contains(&cliff) {
                cliffs.push(cliff);
            }
        }
    }
    if strict && tiles.len() as i64 > max_fill {
        return Err(Error::Command(format!(
            "总线走廊需要改地形 {} 格，超过单次上限 {max_fill}",
            tiles.len()
        )));
    }
    let overlay = step
        .params
        .get("overlay_item")
        .and_then(Json::as_str)
        .unwrap_or(CONCRETE_ITEM);
    if tiles.len() <= FILL_MAX as usize {
        return planet_terrain_plan(&surface, &tiles, &cliffs, overlay, false);
    }
    let Some(batches) = split_water_batches(&tiles, FILL_MAX as usize, max_fill as usize) else {
        return planet_terrain_plan(&surface, &tiles, &cliffs, overlay, false);
    };
    let mut total_bom: BTreeMap<String, i64> = BTreeMap::new();
    let mut all_stages: Vec<Json> = Vec::new();
    for (idx, batch) in batches.iter().enumerate() {
        let batch_cliffs: &[(f64, f64)] = if idx == 0 { &cliffs } else { &[] };
        let part = planet_terrain_plan(&surface, batch, batch_cliffs, overlay, false)?;
        if let Some(obj) = part["bom"].as_object() {
            for (k, v) in obj {
                if let Some(n) = v.as_i64() {
                    *total_bom.entry(k.clone()).or_insert(0) += n;
                }
            }
        }
        all_stages.extend(part.list_of("stages").iter().cloned());
    }
    Ok(json!({
        "surface": surface,
        "planet": crate::rules::surface_ctx::canonical_planet(&surface),
        "bom": total_bom,
        "stages": all_stages,
    }))
}

pub(super) fn advance(
    ctx: &LogisticsContext,
    id: &str,
    step: &PlanStep,
    mode: &str,
) -> Result<Json> {
    let work = terrain_materials(ctx, step, true)?;
    let stages = work.list_of("stages");
    if stages.is_empty() {
        return Ok(json!({"state":"done","stage":"terrain"}));
    }
    let locked: Vec<_> = work["bom"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(item, _)| !ctx.tech().recipe_enabled(item))
        .map(|(item, _)| item.as_str())
        .collect();
    if !locked.is_empty() {
        return Ok(json!({"state":"waiting_terrain","reason":"尚未解锁改地形材料","items":locked}));
    }
    let results = submit(ctx, mode, &format!("{id}:{}", step.id), stages)?;
    if results.iter().any(|result| result["ok"] == false) {
        return Ok(
            json!({"state":"blocked","reason":"工程师尚未接受改地形任务","results":results}),
        );
    }
    if mode == "instant"
        && terrain_materials(ctx, step, true)?
            .list_of("stages")
            .is_empty()
    {
        return Ok(json!({"state":"done","stage":"terrain","results":results}));
    }
    Ok(
        json!({"state":"waiting_terrain","reason":"等总线走廊改地形完成后继续施工","results":results}),
    )
}

pub(crate) fn submit(
    ctx: &LogisticsContext,
    mode: &str,
    key: &str,
    stages: &[Json],
) -> Result<Vec<Json>> {
    let surface = ctx.surface();
    let agent = ctx.settings().agent_id;
    let bridge = ctx.bridge();
    let mut out = Vec::with_capacity(stages.len());
    for (idx, stage) in stages.iter().enumerate() {
        let mut payload = stage.clone();
        let label = if stages.len() > 1 {
            format!(
                "{surface}:{key}:{}:{}:{idx}",
                stage["tile_item"], stage["overlay_item"]
            )
        } else {
            format!(
                "{surface}:{key}:{}:{}",
                stage["tile_item"], stage["overlay_item"]
            )
        };
        payload["mode"] = json!(mode);
        payload["surface"] = json!(surface);
        payload["agent"] = json!(agent);
        payload["request_id"] = json!(label);
        let mut result = bridge.call("terraform", payload)?;
        result["ok"] = json!(mode != "character" || crate::core::utils::truthy(&result["queued"]));
        out.push(result);
    }
    Ok(out)
}

fn narrow_belt_span_at(
    corridors: &[&CorridorLease],
    tile: Tile,
    reach: i64,
) -> Option<(i64, i64)> {
    for lease in corridors {
        if !lease.boxes.iter().any(|bbox| bbox.contains_tile(tile)) {
            continue;
        }
        // Measure only the contiguous horizontal segment containing `tile` on row `tile.1`,
        // so a U-shaped corridor with two separate 1-wide vertical legs far apart is not
        // misclassified as a wide horizontal run, while a true horizontal run (even split
        // across touching corner boxes) still merges and is rejected when width > reach.
        let mut intervals: Vec<(i64, i64)> = lease
            .boxes
            .iter()
            .filter(|bbox| bbox.y0 <= tile.1 && tile.1 < bbox.y1 && bbox.x1 > bbox.x0)
            .map(|bbox| (bbox.x0, bbox.x1))
            .collect();
        intervals.sort_unstable();
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for (a, b) in intervals {
            match merged.last_mut() {
                Some((_, end)) if a <= *end => *end = (*end).max(b),
                _ => merged.push((a, b)),
            }
        }
        if let Some((lo, hi)) = merged
            .into_iter()
            .find(|&(lo, hi)| lo <= tile.0 && tile.0 < hi)
        {
            if hi > lo && hi - lo <= reach {
                return Some((lo, hi - 1));
            }
        }
    }
    None
}

fn narrow_belt_columns(
    rows: &[Json],
    corridors: &[&CorridorLease],
    y0: i64,
    y1: i64,
    reach: i64,
) -> Vec<i64> {
    let mut out = Vec::new();
    for row in rows {
        if row["reason"] != "ai_entity" {
            continue;
        }
        let Some((x, y)) = row["x"].as_f64().zip(row["y"].as_f64()) else {
            continue;
        };
        if !(y0 as f64 <= y && y < y1 as f64) {
            continue;
        }
        let tile = (x.floor() as i64, y.floor() as i64);
        if narrow_belt_span_at(corridors, tile, reach).is_some() {
            out.push(tile.0);
        }
    }
    out
}

fn valid_gaps_to_open(
    spans: Vec<(i64, i64)>,
    before: &BusState,
    after: &BusState,
    reach: i64,
    data: std::sync::Arc<crate::rules::GameData>,
) -> Vec<(i64, i64)> {
    let candidates = gaps_to_open(spans, before, reach);
    if candidates.is_empty() {
        return candidates;
    }
    let mut kept = Vec::new();
    let mut state = before.clone();
    let mut after_state = after.clone();
    for (a, b) in candidates {
        let mut trial_before = state.clone();
        trial_before.gaps.retain(|&(c, d)| d < a || b < c);
        trial_before.gaps.push((a, b));
        trial_before.gaps.sort_unstable();
        let mut trial_after = after_state.clone();
        trial_after.end_x = trial_after.end_x.max(b + 2);
        trial_after.gaps.retain(|&(c, d)| d < a || b < c);
        trial_after.gaps.push((a, b));
        trial_after.gaps.sort_unstable();
        let mgr_before = BusManager::new(trial_before.clone(), data.clone());
        let mgr_after = BusManager::new(trial_after.clone(), data.clone());
        if mgr_before.try_structure_window(&trial_before, a - 24, b + 24).is_some()
            && mgr_after.try_structure_window(&trial_after, a - 24, b + 24).is_some()
        {
            state = trial_before;
            after_state = trial_after;
            kept.push((a, b));
        }
    }
    kept
}

fn filter_bridgeable_ground_spans(
    ground: Vec<(i64, i64)>,
    belt_spans: &[(i64, i64)],
    reach: i64,
    hit: i64,
    before_end_x: i64,
) -> Vec<(i64, i64)> {
    ground
        .into_iter()
        .filter(|&(a, b)| {
            b - a + 1 <= reach
                && (b >= hit - 1 || a >= before_end_x)
                && !belt_spans
                    .iter()
                    .any(|&(bx, _)| a - 2 <= bx && bx <= b + 2 && b.max(bx) - a.min(bx) + 1 > reach)
        })
        .collect()
}

fn narrow_belt_boxes(boxes: &[BoxI], reach: i64) -> Vec<BoxI> {
    boxes
        .iter()
        .copied()
        .filter(|&b| {
            if b.width() > reach {
                return false;
            }
            if b.height() > 1 {
                return true;
            }
            !boxes.iter().any(|o| {
                o.width() > reach
                    && o.y0 < b.y1
                    && b.y0 < o.y1
                    && o.x0 <= b.x1 + reach + 2
                    && b.x0 <= o.x1 + reach + 2
            })
        })
        .collect()
}

pub(super) fn narrow_gaps(
    ctx: &LogisticsContext,
    before: &BusState,
    trial: &BusState,
    conflicts: &Json,
) -> Result<Vec<(i64, i64)>> {
    let geom = trial.geom();
    let y0 = geom.north_edge(trial.rows()) - 1;
    let y1 = geom.slot_y();
    let rows = conflicts.list_of("conflicts");
    let xy = |row: &Json| {
        let (x, y) = row["x"].as_f64().zip(row["y"].as_f64())?;
        (y0 as f64 <= y && y < y1 as f64).then_some((x.floor() as i64, y.floor() as i64))
    };
    let ground_hit = rows.iter()
        .filter(|row| matches!(row["reason"].as_str(), Some("water" | "meltable" | "cliff")))
        .filter_map(|row| xy(row).map(|(x, _)| x))
        .min();
    let reach = bridge_width(ctx, before)?;
    let other_rows = conflicts.list_of("other_obstructions");
    let has_ai_hit = rows
        .iter()
        .chain(other_rows.iter())
        .any(|row| row["reason"] == "ai_entity");
    let belt_columns = if has_ai_hit {
        let combined: Vec<Json> = rows.iter().chain(other_rows.iter()).cloned().collect();
        ctx.with_snap(|snap| {
            let corridors: Vec<_> = snap
                .spatial
                .corridors
                .values()
                .filter(|lease| super::district::is_managed_belt(lease))
                .collect();
            narrow_belt_columns(&combined, &corridors, y0, y1, reach)
        })
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    if ground_hit.is_none() && belt_columns.is_empty() {
        return Ok(vec![]);
    }
    let belt_spans: Vec<(i64, i64)> = belt_columns.into_iter().map(|x| (x, x)).collect();
    let mut spans_to_bridge = Vec::new();
    if let Some(hit) = ground_hit {
        let x0 = (hit.min(before.end_x) - reach - 4).max(before.x0 + 2);
        let x1 = trial.end_x.max(hit + 1) + reach + 4;
        if x1 > x0 && x1 - x0 <= LOOK_MAX {
            let area = BoxI::new(x0, y0, x1, y1);
            let grid = ctx.scan_grid(x0, y0, x1, y1)?;
            spans_to_bridge.extend(filter_bridgeable_ground_spans(
                spans(&grid, &area),
                &belt_spans,
                reach,
                hit,
                before.end_x,
            ));
        }
    }
    spans_to_bridge.extend(belt_spans);
    Ok(valid_gaps_to_open(spans_to_bridge, before, trial, reach, ctx.data()))
}

pub(super) fn pipe_lane_gaps(
    ctx: &LogisticsContext,
    bus: &BusManager,
    pending: &Diff,
    conflicts: &Json,
) -> BTreeMap<i64, Vec<(i64, i64)>> {
    let district = ctx.active_district_id();
    let reach = bridge_width(ctx, &bus.state).unwrap_or(4);
    let (managed, pole_corridors) = ctx.with_snap(|snapshot| {
        let mut narrow = Vec::new();
        let mut wide = Vec::new();
        for lease in snapshot.spatial.corridors.values().filter(|lease| {
            super::district::is_managed_pipe(lease, &district)
                || super::district::is_managed_belt(lease)
        }) {
            let is_belt = super::district::is_managed_belt(lease);
            let boxes = &lease.boxes;
            if !is_belt {
                narrow.extend(boxes.iter().copied());
            } else {
                narrow.extend(narrow_belt_boxes(boxes, reach));
            }
            for &b in boxes {
                if b.width() > reach {
                    wide.push(b);
                }
            }
        }
        (narrow, wide)
    }).unwrap_or_default();
    pipe_lane_gaps_with_poles(bus, pending, conflicts, &managed, &pole_corridors)
}

#[cfg(test)]
fn pipe_lane_gaps_from(
    bus: &BusManager,
    pending: &Diff,
    conflicts: &Json,
    managed: &[BoxI],
) -> BTreeMap<i64, Vec<(i64, i64)>> {
    pipe_lane_gaps_with_poles(bus, pending, conflicts, managed, &[])
}

fn pipe_lane_gaps_with_poles(
    bus: &BusManager,
    pending: &Diff,
    conflicts: &Json,
    managed: &[BoxI],
    pole_corridors: &[BoxI],
) -> BTreeMap<i64, Vec<(i64, i64)>> {
    let aquilo_heat = bus.state.aquilo_heat;
    let mut proposed: BTreeSet<(i64, i64)> = conflicts
        .list_of("conflicts")
        .iter()
        .chain(conflicts.list_of("other_obstructions").iter())
        .filter_map(|row| {
            if row["reason"] != "ai_entity" {
                return None;
            }
            let what = row["what"].as_str()?;
            let is_conduit = matches!(
                what,
                "pipe"
                    | "pipe-to-ground"
                    | "transport-belt"
                    | "fast-transport-belt"
                    | "express-transport-belt"
                    | "turbo-transport-belt"
                    | "underground-belt"
                    | "fast-underground-belt"
                    | "express-underground-belt"
                    | "turbo-underground-belt"
            );
            let is_pole = matches!(
                what,
                "small-electric-pole" | "medium-electric-pole" | "big-electric-pole"
            );
            let is_heat = aquilo_heat && what == "heat-pipe";
            if !is_conduit && !is_pole && !is_heat {
                return None;
            }
            let tile = (row["x"].as_f64()?.floor() as i64, row["y"].as_f64()?.floor() as i64);
            let blocker = (row["at"]["x"].as_f64()?.floor() as i64, row["at"]["y"].as_f64()?.floor() as i64);
            let in_managed = if is_heat {
                true
            } else if is_conduit {
                managed.iter().any(|area| area.contains_tile(tile))
            } else {
                (row["name"].as_str().is_some_and(is_ug)
                    && managed.iter().any(|area| area.expanded(1).contains_tile(tile)))
                    || pole_corridors
                        .iter()
                        .any(|area| area.expanded(1).contains_tile(tile))
            };
            (in_managed
                && tile == blocker
                && pending.add.iter().any(|e| {
                    e.role == "bus-lane" && e.tile() == tile && row["name"] == e.name
                }))
            .then_some(tile)
        })
        .collect();
    if proposed.is_empty() || (!aquilo_heat && managed.is_empty() && pole_corridors.is_empty()) {
        return BTreeMap::new();
    }
    // When preflight truncates conflicts (>40), also bridge every other newly added
    // bus-lane tile crossing the exact same managed vertical corridor column(s) in one pass.
    let truncated = conflicts["preflight"]["conflict"].as_u64().unwrap_or(0)
        > conflicts.list_of("conflicts").len() as u64;
    if truncated {
        let hit_cols: HashSet<i64> = proposed
            .iter()
            .filter(|&&(x, y)| managed.iter().any(|area| area.contains_tile((x, y))))
            .map(|&(x, _)| x)
            .collect();
        if !hit_cols.is_empty() {
            for e in &pending.add {
                if e.role == "bus-lane" && hit_cols.contains(&e.x) {
                    let tile = e.tile();
                    if managed.iter().any(|area| area.contains_tile(tile)) {
                        proposed.insert(tile);
                    }
                }
            }
        }
    }
    let geom = bus.state.geom();
    let row_to_lane: HashMap<i64, usize> = bus
        .state
        .lanes
        .iter()
        .enumerate()
        .map(|(idx, ln)| (geom.lane_row(ln.index), idx))
        .collect();
    let mut state = bus.state.clone();
    let mut gaps = BTreeMap::<i64, Vec<(i64, i64)>>::new();
    for (x, y) in proposed {
        let Some(&li) = row_to_lane.get(&y) else { continue; };
        let lane = &state.lanes[li];
        if x <= lane.fc + 1 || x >= state.end_x { continue; }
        let lane_index = lane.index;
        if state
            .lane_gaps
            .get(&lane_index)
            .is_some_and(|windows| windows.iter().any(|&(left, right)| (left..=right).contains(&x)))
        {
            continue;
        }
        let mut next = state.clone();
        next.lane_gaps.entry(lane_index).or_default().push((x, x));
        if bus.try_structure_window(&next, x - 24, x + 24).is_some() {
            state = next;
            gaps.entry(lane_index).or_default().push((x, x));
        }
    }
    gaps
}

fn is_belt_blocker(what: &str) -> bool {
    matches!(
        what,
        "transport-belt"
            | "fast-transport-belt"
            | "express-transport-belt"
            | "turbo-transport-belt"
            | "underground-belt"
            | "fast-underground-belt"
            | "express-underground-belt"
            | "turbo-underground-belt"
    )
}

/// Bridge narrow north-south managed `belt_trunk` crossings per bus lane via `lane_gaps`
/// (including crossings discovered inside `fill_blocking_water`'s `other_obstructions`),
/// avoiding global `bm.state.gaps` modifications on unrelated lanes that already have taps/feeds.
pub(super) fn belt_lane_gaps(
    ctx: &LogisticsContext,
    before: &BusState,
    trial: &BusManager,
    pending: &Diff,
    conflicts: &Json,
) -> Result<BTreeMap<i64, Vec<(i64, i64)>>> {
    let reach = bridge_width(ctx, before)?;
    if reach <= 0 {
        return Ok(BTreeMap::new());
    }
    let has_belt = conflicts
        .list_of("conflicts")
        .iter()
        .chain(conflicts.list_of("other_obstructions"))
        .any(|row| {
            row["reason"] == "ai_entity"
                && row["what"].as_str().is_some_and(is_belt_blocker)
        });
    if !has_belt {
        return Ok(BTreeMap::new());
    }
    Ok(ctx
        .with_snap(|snap| {
            let corridors: Vec<_> = snap
                .spatial
                .corridors
                .values()
                .filter(|lease| super::district::is_managed_belt(lease))
                .collect();
            let mut existing_belts: HashSet<Tile> = HashSet::new();
            for asset in snap.assets.assets.values() {
                if is_belt_blocker(&asset.name) {
                    existing_belts.extend(asset.tiles());
                }
            }
            belt_lane_gaps_from(
                before,
                trial,
                pending,
                conflicts,
                &corridors,
                &existing_belts,
                reach,
            )
        })
        .unwrap_or_default())
}

fn belt_lane_gaps_from(
    before: &BusState,
    trial: &BusManager,
    pending: &Diff,
    conflicts: &Json,
    corridors: &[&CorridorLease],
    existing_belts: &HashSet<Tile>,
    reach: i64,
) -> BTreeMap<i64, Vec<(i64, i64)>> {
    if reach <= 0 {
        return BTreeMap::new();
    }
    let geom = trial.state.geom();
    let mut raw_by_lane: BTreeMap<i64, Vec<(i64, i64)>> = BTreeMap::new();
    for row in conflicts
        .list_of("conflicts")
        .iter()
        .chain(conflicts.list_of("other_obstructions"))
    {
        if row["reason"] != "ai_entity" || !row["what"].as_str().is_some_and(is_belt_blocker) {
            continue;
        }
        let (Some(x), Some(y)) = (
            row["x"].as_f64().map(|v| v.floor() as i64),
            row["y"].as_f64().map(|v| v.floor() as i64),
        ) else {
            continue;
        };
        let tile = (x, y);
        if !pending
            .add
            .iter()
            .any(|e| e.role == "bus-lane" && e.tile() == tile && row["name"] == e.name)
        {
            continue;
        }
        let Some(span) = narrow_belt_span_at(corridors, tile, reach).or_else(|| {
            // Any narrow north-south surface belt column (including a fuel-root
            // column that is not registered as a managed trunk corridor) can be
            // crossed by opening a 1-tile underground window in the new east-west
            // lane: entrance at x-1, hidden tile x, exit at x+1. Reject wide or
            // horizontal obstacles where a single-tile window would break traffic.
            let vertical = existing_belts.contains(&(x, y - 1))
                && existing_belts.contains(&(x, y + 1));
            let horizontal = existing_belts.contains(&(x - 1, y))
                || existing_belts.contains(&(x + 1, y));
            (vertical && !horizontal).then_some((x, x))
        }) else {
            continue;
        };
        let Some(lane) = trial
            .state
            .lanes
            .iter()
            .find(|ln| geom.lane_row(ln.index) == y)
        else {
            continue;
        };
        raw_by_lane.entry(lane.index).or_default().push(span);
    }
    if raw_by_lane.is_empty() {
        return BTreeMap::new();
    }
    let near = |(a, b): (i64, i64), (c, d): (i64, i64)| a - 2 <= d && c <= b + 2;
    let mut trial_state = trial.state.clone();
    let mut before_state = before.clone();
    let mut out = BTreeMap::<i64, Vec<(i64, i64)>>::new();
    for (lane_index, mut spans) in raw_by_lane {
        let Some(ln) = trial_state
            .lanes
            .iter()
            .find(|l| l.index == lane_index)
            .cloned()
        else {
            continue;
        };
        let lo = if ln.from_west { ln.fc } else { ln.fc + 1 };
        let existing: Vec<(i64, i64)> = trial_state
            .gaps
            .iter()
            .chain(trial_state.lane_gaps.get(&lane_index).into_iter().flatten())
            .copied()
            .collect();
        spans.sort_unstable();
        spans.dedup();
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for span in spans {
            let span = existing
                .iter()
                .copied()
                .filter(|&gap| near(span, gap))
                .fold(span, |(a, b), (c, d)| (a.min(c), b.max(d)));
            match merged.last_mut() {
                Some(last) if near(*last, span) => *last = (last.0.min(span.0), last.1.max(span.1)),
                _ => merged.push(span),
            }
        }
        for (a, b) in merged {
            if b - a + 1 > reach
                || a - 1 < lo
                || b + 1 > trial_state.end_x
                || existing.iter().any(|&(c, d)| c <= a && b <= d)
                || trial_state
                    .taps
                    .iter()
                    .any(|t| t.lane == lane_index && (a - 1..=b + 1).contains(&t.x))
                || trial_state
                    .feeds
                    .iter()
                    .any(|f| f.lane == lane_index && (a - 1..=b + 1).contains(&f.c))
            {
                continue;
            }
            let mut next_trial = trial_state.clone();
            {
                let windows = next_trial.lane_gaps.entry(lane_index).or_default();
                windows.retain(|&(c, d)| !(a <= c && d <= b));
                windows.push((a, b));
                windows.sort_unstable();
                windows.dedup();
            }
            if trial.try_structure_near(&next_trial, a - 4, b + 4).is_none() {
                continue;
            }
            let mut next_before = before_state.clone();
            {
                let windows = next_before.lane_gaps.entry(lane_index).or_default();
                windows.retain(|&(c, d)| !(a <= c && d <= b));
                windows.push((a, b));
                windows.sort_unstable();
                windows.dedup();
            }
            let before_mgr = BusManager::new(next_before.clone(), trial.data.clone());
            if before_mgr.try_structure_near(&next_before, a - 4, b + 4).is_some() {
                trial_state = next_trial;
                before_state = next_before;
                out.entry(lane_index).or_default().push((a, b));
            }
        }
    }
    out
}

fn row_ground_spans(grid: &Grid, y: i64, x0: i64, x1: i64) -> Vec<(i64, i64)> {
    let mut blocked: Vec<(i64, i64)> = Vec::new();
    for x in x0..x1 {
        if !ground(grid.at_char((x, y))) {
            continue;
        }
        // Adjacent underground windows need >= 2 clear tiles (exit at end+1, next entrance at start-1),
        // so merge spans separated by <= 1 clear tile (x <= end + 2), matching merge_windows.
        match blocked.last_mut() {
            Some((_, end)) if x <= *end + 2 => *end = x,
            _ => blocked.push((x, x)),
        }
    }
    blocked
}

/// Bridge narrow per-row cliff/water obstacles on individual bus lanes via `lane_gaps`
/// when a 1D global `narrow_gaps` span is too wide (e.g. a diagonal cliff chain across rows)
/// or blocked by taps/feeds on unrelated lanes.
pub(super) fn terrain_lane_gaps(
    ctx: &LogisticsContext,
    before: &BusState,
    trial: &BusManager,
    pending: &Diff,
    conflicts: &Json,
) -> Result<BTreeMap<i64, Vec<(i64, i64)>>> {
    let reach = bridge_width(ctx, before)?;
    terrain_lane_gaps_from(before, trial, pending, conflicts, reach, |x0, y, x1| {
        let grid = ctx.scan_grid(x0, y, x1, y + 1)?;
        Ok(row_ground_spans(&grid, y, x0, x1))
    })
}

fn terrain_lane_gaps_from(
    before: &BusState,
    trial: &BusManager,
    pending: &Diff,
    conflicts: &Json,
    reach: i64,
    mut scan_row: impl FnMut(i64, i64, i64) -> Result<Vec<(i64, i64)>>,
) -> Result<BTreeMap<i64, Vec<(i64, i64)>>> {
    if reach <= 0 {
        return Ok(BTreeMap::new());
    }
    let geom = trial.state.geom();
    let mut hits_by_lane: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    let mut foreign_by_lane: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for row in conflicts
        .list_of("conflicts")
        .iter()
        .chain(conflicts.list_of("other_cliffs"))
    {
        let is_ground = matches!(row["reason"].as_str(), Some("cliff" | "water" | "meltable"));
        let is_passive_egg_raft = row["reason"].as_str() == Some("foreign_entity")
            && matches!(
                row["what"].as_str(),
                Some("gleba-spawner" | "gleba-spawner-small")
            );
        if !is_ground && !is_passive_egg_raft {
            continue;
        }
        let (Some(x), Some(y)) = (
            row["x"].as_f64().map(|v| v.floor() as i64),
            row["y"].as_f64().map(|v| v.floor() as i64),
        ) else {
            continue;
        };
        let tile = (x, y);
        if !pending.add.iter().any(|e| {
            e.role == "bus-lane"
                && e.tile() == tile
                && (row["name"].is_null() || row["name"] == e.name)
        }) {
            continue;
        }
        let Some(lane) = trial
            .state
            .lanes
            .iter()
            .find(|ln| geom.lane_row(ln.index) == y)
        else {
            continue;
        };
        hits_by_lane.entry(lane.index).or_default().push(x);
        if is_passive_egg_raft {
            foreign_by_lane.entry(lane.index).or_default().push(x);
        }
    }
    if hits_by_lane.is_empty() {
        return Ok(BTreeMap::new());
    }
    let near = |(a, b): (i64, i64), (c, d): (i64, i64)| a - 2 <= d && c <= b + 2;
    let mut trial_state = trial.state.clone();
    let mut before_state = before.clone();
    let mut out = BTreeMap::<i64, Vec<(i64, i64)>>::new();
    for (lane_index, mut xs) in hits_by_lane {
        let Some(ln) = trial_state
            .lanes
            .iter()
            .find(|l| l.index == lane_index)
            .cloned()
        else {
            continue;
        };
        let y = geom.lane_row(lane_index);
        let lo = if ln.from_west { ln.fc } else { ln.fc + 1 };
        xs.sort_unstable();
        xs.dedup();
        let mut raw_spans: Vec<(i64, i64)> = Vec::new();
        let mut cluster_start = xs[0];
        let mut cluster_end = xs[0];
        let mut scan_cluster = |c0: i64, c1: i64, acc: &mut Vec<(i64, i64)>| -> Result<()> {
            let x0 = (c0 - reach - 4).max(lo);
            let x1 = (c1 + reach + 5).min(trial_state.end_x + 1);
            if x1 > x0 && x1 - x0 <= LOOK_MAX {
                acc.extend(scan_row(x0, y, x1)?);
            }
            Ok(())
        };
        for &hx in &xs[1..] {
            if hx - cluster_end <= 256 {
                cluster_end = hx;
            } else {
                scan_cluster(cluster_start, cluster_end, &mut raw_spans)?;
                cluster_start = hx;
                cluster_end = hx;
            }
        }
        scan_cluster(cluster_start, cluster_end, &mut raw_spans)?;
        if let Some(fxs) = foreign_by_lane.get(&lane_index) {
            for &fx in fxs {
                raw_spans.push((fx, fx));
            }
        }
        raw_spans.sort_unstable();
        raw_spans.dedup();
        let existing: Vec<(i64, i64)> = trial_state
            .gaps
            .iter()
            .chain(trial_state.lane_gaps.get(&lane_index).into_iter().flatten())
            .copied()
            .collect();
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for span in raw_spans {
            if !xs.iter().any(|&hx| span.0 - 1 <= hx && hx <= span.1 + 1) {
                continue;
            }
            let span = existing
                .iter()
                .copied()
                .filter(|&gap| near(span, gap))
                .fold(span, |(a, b), (c, d)| (a.min(c), b.max(d)));
            match merged.last_mut() {
                Some(last) if near(*last, span) => *last = (last.0.min(span.0), last.1.max(span.1)),
                _ => merged.push(span),
            }
        }
        for (a, b) in merged {
            if b - a + 1 > reach
                || a - 1 < lo
                || b + 1 > trial_state.end_x
                || existing.iter().any(|&(c, d)| c <= a && b <= d)
                || trial_state
                    .taps
                    .iter()
                    .any(|t| t.lane == lane_index && (a - 1..=b + 1).contains(&t.x))
                || trial_state
                    .feeds
                    .iter()
                    .any(|f| f.lane == lane_index && (a - 1..=b + 1).contains(&f.c))
            {
                continue;
            }
            let mut next_trial = trial_state.clone();
            {
                let windows = next_trial.lane_gaps.entry(lane_index).or_default();
                windows.retain(|&(c, d)| !(a <= c && d <= b));
                windows.push((a, b));
                windows.sort_unstable();
                windows.dedup();
            }
            if trial.try_structure_near(&next_trial, a - 4, b + 4).is_none() {
                continue;
            }
            let mut next_before = before_state.clone();
            {
                let windows = next_before.lane_gaps.entry(lane_index).or_default();
                windows.retain(|&(c, d)| !(a <= c && d <= b));
                windows.push((a, b));
                windows.sort_unstable();
                windows.dedup();
            }
            let before_mgr = BusManager::new(next_before.clone(), trial.data.clone());
            if before_mgr.try_structure_near(&next_before, a - 4, b + 4).is_some() {
                trial_state = next_trial;
                before_state = next_before;
                out.entry(lane_index).or_default().push((a, b));
            }
        }
    }
    Ok(out)
}

fn row_ground_spans_with_cliffs(
    grid: &Grid,
    y: i64,
    x0: i64,
    x1: i64,
    extra_cliffs: &HashSet<Tile>,
) -> Vec<(i64, i64)> {
    let mut blocked: Vec<(i64, i64)> = Vec::new();
    for x in x0..x1 {
        if !ground(grid.at_char((x, y))) && !extra_cliffs.contains(&(x, y)) {
            continue;
        }
        // Adjacent underground windows need >= 2 clear tiles (exit at end+1, next entrance at start-1),
        // so merge spans separated by <= 1 clear tile (x <= end + 2), matching merge_windows.
        match blocked.last_mut() {
            Some((_, end)) if x <= *end + 2 => *end = x,
            _ => blocked.push((x, x)),
        }
    }
    blocked
}

#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct LaneTerrainRepair {
    pub gaps: BTreeMap<i64, Vec<(i64, i64)>>,
    pub detours: BTreeMap<i64, Vec<LaneDetour>>,
}

#[cfg(test)]
impl LaneTerrainRepair {
    pub(super) fn is_empty(&self) -> bool {
        self.gaps.is_empty() && self.detours.is_empty()
    }
}

fn active_lane_end(st: &BusState, ln: &crate::geometry::bus_layout::Lane) -> i64 {
    if ln.has_key() || st.trimmed(ln) || st.lane_caps.contains_key(&ln.index) {
        st.key_end(ln)
    } else {
        st.end_x
    }
}

fn lane_detour_conflicts(
    data: &crate::rules::gamedata::GameData,
    local_base: &Layout,
    old: &HashSet<(String, Option<Tile>)>,
    lava: &FxSet<Tile>,
    res: &RouteResult,
) -> Vec<Tile> {
    let mut ents = local_base.entities.clone();
    ents.extend(res.entities.iter().cloned());
    let lay = Layout::with_entities(ents);
    let n0 = local_base.entities.len();
    let mut bad: Vec<Tile> = lay
        .collisions()
        .into_iter()
        .filter(|(_, a, b)| *a >= n0 || *b >= n0)
        .map(|(t, _, _)| t)
        .collect();
    let (pairs, issues) = underground_pairs(&lay, data);
    let route_tiles: HashSet<Tile> = res.entities.iter().map(|e| e.tile()).collect();
    for i in issues {
        if old.contains(&(i.kind.clone(), i.at)) || i.at.is_none() {
            continue;
        }
        let at = i.at.unwrap();
        if route_tiles.contains(&at) {
            bad.push(at);
        } else {
            bad.extend(
                res.entities
                    .iter()
                    .filter(|e| is_ug(&e.name) && (e.x == at.0 || e.y == at.1))
                    .map(|e| e.tile()),
            );
        }
    }
    if !lava.is_empty() {
        for (ia, ib) in pairs {
            if ia < n0 && ib < n0 {
                continue;
            }
            let (a, b) = (&lay.entities[ia], &lay.entities[ib]);
            let spans_lava = if a.x == b.x {
                ((a.y.min(b.y) + 1)..a.y.max(b.y)).any(|yy| lava.contains(&(a.x, yy)))
            } else if a.y == b.y {
                ((a.x.min(b.x) + 1)..a.x.max(b.x)).any(|xx| lava.contains(&(xx, a.y)))
            } else {
                false
            };
            if spans_lava {
                if ia >= n0 {
                    bad.push(a.tile());
                }
                if ib >= n0 {
                    bad.push(b.tile());
                }
            }
        }
    }
    bad
}

#[allow(clippy::too_many_arguments)]
fn try_route_detour_with_state(
    trial: &BusManager,
    trial_state: &BusState,
    before_state: &BusState,
    lane_index: i64,
    x0: i64,
    x1: i64,
    by0: i64,
    by1: i64,
    detour_grid: &Grid,
    base_blocked: &FxSet<Tile>,
    lava: &FxSet<Tile>,
) -> Option<LaneDetour> {
    let ln = trial_state.lanes.iter().find(|l| l.index == lane_index)?;
    let geom = trial_state.geom();
    let y = geom.lane_row(lane_index);
    let lo = if ln.from_west { ln.fc } else { ln.fc + 1 };
    let lane_end = active_lane_end(trial_state, ln);
    if x0 < lo || x1 > lane_end || x0 + 1 >= x1 {
        return None;
    }
    if base_blocked.contains(&(x0, y))
        || base_blocked.contains(&(x0 + 1, y))
        || base_blocked.contains(&(x1 - 1, y))
        || base_blocked.contains(&(x1, y))
    {
        return None;
    }
    if trial_state
        .lane_detours
        .get(&lane_index)
        .is_some_and(|ds| ds.iter().any(|d| x0 <= d.x1 && d.x0 <= x1))
    {
        return None;
    }
    if trial_state
        .taps
        .iter()
        .any(|t| t.lane == lane_index && (x0..=x1).contains(&t.x))
        || trial_state
            .feeds
            .iter()
            .any(|f| f.lane == lane_index && (x0..=x1).contains(&f.c))
    {
        return None;
    }
    let bx0 = (x0 - 18).max(lo).max(detour_grid.x0);
    let bx1 = (x1 + 18).min(trial_state.end_x).min(detour_grid.x1 - 1);
    if bx0 > x0 || bx1 < x1 {
        return None;
    }
    let mut probe_state = trial_state.clone();
    probe_state
        .lane_detours
        .entry(lane_index)
        .or_default()
        .push(LaneDetour {
            x0,
            x1,
            entities: vec![],
        });
    let probe_lay = trial
        .full_layout_window(&probe_state, true, bx0 - 12, bx1 + 12)
        .ok()?;
    const LOCAL_PAD: i64 = 16;
    let local_base = Layout::with_entities(
        probe_lay
            .entities
            .into_iter()
            .filter(|e| {
                e.x + e.w > bx0 - LOCAL_PAD
                    && e.x <= bx1 + LOCAL_PAD
                    && e.y + e.h > by0 - LOCAL_PAD
                    && e.y <= by1 + LOCAL_PAD
            })
            .collect(),
    );
    let (_, before_issues) = underground_pairs(&local_base, &trial.data);
    let old: HashSet<(String, Option<Tile>)> = before_issues
        .into_iter()
        .map(|i| (i.kind, i.at))
        .collect();
    let validator = |r: &RouteResult| lane_detour_conflicts(&trial.data, &local_base, &old, lava, r);
    let res = route_with_retry(
        &trial.data,
        &trial_state.belt,
        &local_base.entities,
        (bx0, by0, bx1, by1),
        (x0 + 1, y),
        E,
        (x1 - 1, y),
        E,
        base_blocked,
        Some(&validator),
        8,
        true,
    )
    .ok()?;
    let entities: Vec<Entity> = res
        .entities
        .into_iter()
        .map(|e| e.role("bus-lane-detour"))
        .collect();
    let dt = LaneDetour { x0, x1, entities };

    let mut next_trial = trial_state.clone();
    let t_entry = next_trial.lane_detours.entry(lane_index).or_default();
    t_entry.push(dt.clone());
    t_entry.sort_by_key(|d| d.x0);
    if trial
        .try_structure_window(&next_trial, bx0 - 12, bx1 + 12)
        .is_none()
    {
        return None;
    }
    let mut next_before = before_state.clone();
    let b_entry = next_before.lane_detours.entry(lane_index).or_default();
    b_entry.push(dt.clone());
    b_entry.sort_by_key(|d| d.x0);
    let next_before_mgr = BusManager::new(next_before.clone(), trial.data.clone());
    if next_before_mgr
        .try_structure_window(&next_before, bx0 - 12, bx1 + 12)
        .is_none()
    {
        return None;
    }
    Some(dt)
}

#[allow(clippy::too_many_arguments)]
fn route_lane_detour(
    trial: &BusManager,
    trial_state: &BusState,
    before_state: &BusState,
    lane_index: i64,
    span: (i64, i64),
    prefer_pad: i64,
    detour_grid: &Grid,
    extra_cliffs: &HashSet<Tile>,
    no_ai: &[Box4],
    margin: i64,
) -> Option<(LaneDetour, Vec<(i64, Vec<(i64, i64)>)>)> {
    let ln = trial_state.lanes.iter().find(|l| l.index == lane_index)?;
    let geom = trial_state.geom();
    let y = geom.lane_row(lane_index);
    let lo = if ln.from_west { ln.fc } else { ln.fc + 1 };
    let lane_end = active_lane_end(trial_state, ln);
    let max_lane = trial_state
        .lanes
        .iter()
        .map(|l| l.index + 1)
        .max()
        .unwrap_or(0);
    let north_top = geom.north_edge(max_lane);
    let by0 = (if y - north_top <= 36 {
        (y - 28).min(north_top - 16)
    } else {
        y - 28
    })
    .max(detour_grid.y0);
    let by1 = (y + 24).min(geom.b).min(detour_grid.y1 - 1);
    if by0 > y || by1 < y {
        return None;
    }

    let mut base_blocked = detour_grid.blocked_tiles(margin, None);
    for &ct in extra_cliffs {
        base_blocked.insert(ct);
    }
    for &(nx0, ny0, nx1, ny1) in no_ai {
        let ix0 = (nx0.floor() as i64).max(detour_grid.x0);
        let iy0 = (ny0.floor() as i64).max(by0);
        let ix1 = (nx1.ceil() as i64).min(detour_grid.x1);
        let iy1 = (ny1.ceil() as i64).min(by1 + 1);
        for yy in iy0..iy1 {
            for xx in ix0..ix1 {
                base_blocked.insert((xx, yy));
            }
        }
    }
    // Own straight lane belts already placed in `before_state` appear as 'A' on the live map;
    // allow replacing only those tiles on row `y` (or bridged neighbor portals) if adjacent to `before`.
    let before_mgr = BusManager::new(before_state.clone(), trial.data.clone());
    let before_lane_tiles: HashSet<Tile> = before_mgr
        .full_layout_window(before_state, false, span.0 - 24, span.1 + 24)
        .map(|lay| {
            lay.entities
                .into_iter()
                .filter(|e| e.role == "bus-lane" && detour_grid.at(e.tile()) == b'A')
                .map(|e| e.tile())
                .collect()
        })
        .unwrap_or_default();
    for &t in &before_lane_tiles {
        if t.1 == y {
            base_blocked.remove(&t);
        }
    }
    let lava = detour_grid.underground_barriers();
    let tile_ok = |x: i64| !base_blocked.contains(&(x, y));
    let mut base_x0 = span.0 - 2;
    for shift in 0..=12 {
        let cand = span.0 - 2 - shift;
        if cand < lo {
            break;
        }
        if tile_ok(cand) && tile_ok(cand + 1) {
            base_x0 = cand;
            break;
        }
    }
    let mut base_x1 = span.1 + 2;
    for shift in 0..=12 {
        let cand = span.1 + 2 + shift;
        if cand > lane_end {
            break;
        }
        if tile_ok(cand - 1) && tile_ok(cand) {
            base_x1 = cand;
            break;
        }
    }

    let mut pads: Vec<i64> = Vec::new();
    if prefer_pad > 0 {
        pads.push(prefer_pad);
        pads.push(prefer_pad + 1);
    }
    for p in [0i64, 1, 2, 4, 6] {
        if !pads.contains(&p) {
            pads.push(p);
        }
    }

    // Attempt 1: direct route (outer lanes and inner lanes whose outer neighbor already vacated).
    let mut direct_pads: Vec<(i64, i64)> = pads.iter().map(|&p| (p, p)).collect();
    for pair in [(0i64, 2i64), (2, 0), (0, 3), (3, 0)] {
        if !direct_pads.contains(&pair) {
            direct_pads.push(pair);
        }
    }
    for &(left_pad, right_pad) in &direct_pads {
        let x0 = base_x0 - left_pad;
        let x1 = base_x1 + right_pad;
        // When widening an outer lane for inner lanes behind it, keep the vacated shoulder
        // tiles on row `y` empty so inner lanes can turn straight through them without needing
        // extra underground portal gaps.
        let nested_blocked;
        let blocked_ref = if prefer_pad > 0 && left_pad >= prefer_pad && right_pad >= prefer_pad {
            let mut b = base_blocked.clone();
            for xx in (x0 + 2)..span.0 {
                b.insert((xx, y));
            }
            for xx in (span.1 + 1)..=(x1 - 2) {
                b.insert((xx, y));
            }
            nested_blocked = b;
            &nested_blocked
        } else {
            &base_blocked
        };
        if let Some(dt) = try_route_detour_with_state(
            trial,
            trial_state,
            before_state,
            lane_index,
            x0,
            x1,
            by0,
            by1,
            detour_grid,
            blocked_ref,
            &lava,
        ) {
            return Some((dt, Vec::new()));
        }
    }

    // Attempt 2: sandwiched inner lane (j in {1, 2}) punches 1-tile underground bridge portals
    // at `start.x = x0 + 1` and `goal.x = x1 - 1` across the adjacent outer lane(s) in its
    // 4-lane group to escape into the neighboring empty inter-group gap.
    let j = lane_index.rem_euclid(4);
    if j == 1 || j == 2 {
        let gi = lane_index.div_euclid(4);
        let south_neighbors: Vec<i64> = (0..j)
            .map(|jj| gi * 4 + jj)
            .filter(|&li| trial_state.lanes.iter().any(|l| l.index == li))
            .collect();
        let north_neighbors: Vec<i64> = ((j + 1)..4)
            .map(|jj| gi * 4 + jj)
            .filter(|&li| trial_state.lanes.iter().any(|l| l.index == li))
            .collect();
        let escape_sets: [&[i64]; 2] = if j == 1 {
            [&south_neighbors, &north_neighbors]
        } else {
            [&north_neighbors, &south_neighbors]
        };
        for neighbors in escape_sets {
            if neighbors.is_empty() {
                continue;
            }
            for (left_pad, right_pad) in [
                (0i64, 0i64),
                (0, 2),
                (2, 0),
                (0, 3),
                (3, 0),
                (1, 1),
                (2, 2),
                (4, 4),
            ] {
                let x0 = base_x0 - left_pad;
                let x1 = base_x1 + right_pad;
                let (sx, gx) = (x0 + 1, x1 - 1);
                if x0 < lo || x1 > lane_end || sx >= gx {
                    continue;
                }
                let mut cand_trial = trial_state.clone();
                let mut cand_before = before_state.clone();
                let mut cand_blocked = base_blocked.clone();
                let mut added_gaps: Vec<(i64, Vec<(i64, i64)>)> = Vec::new();
                let mut ok_neighbors = true;
                for &n_idx in neighbors {
                    let Some(n_ln) = cand_trial.lanes.iter().find(|l| l.index == n_idx) else {
                        continue;
                    };
                    let n_lo = if n_ln.from_west { n_ln.fc } else { n_ln.fc + 1 };
                    let n_y = geom.lane_row(n_idx);
                    if sx - 1 < n_lo || gx + 1 > cand_trial.end_x {
                        ok_neighbors = false;
                        break;
                    }
                    let mut n_added = Vec::new();
                    for px in [sx, gx] {
                        let already_vacated = cand_trial
                            .lane_detours
                            .get(&n_idx)
                            .is_some_and(|ds| ds.iter().any(|d| d.x0 < px && px < d.x1));
                        if already_vacated {
                            continue;
                        }
                        if cand_trial
                            .taps
                            .iter()
                            .any(|t| t.lane == n_idx && (px - 1..=px + 1).contains(&t.x))
                            || cand_trial
                                .feeds
                                .iter()
                                .any(|f| f.lane == n_idx && (px - 1..=px + 1).contains(&f.c))
                        {
                            ok_neighbors = false;
                            break;
                        }
                        let tw = cand_trial.lane_gaps.entry(n_idx).or_default();
                        if !tw.iter().any(|&(a, b)| a <= px && px <= b) {
                            tw.push((px, px));
                            tw.sort_unstable();
                            tw.dedup();
                            let bw = cand_before.lane_gaps.entry(n_idx).or_default();
                            bw.push((px, px));
                            bw.sort_unstable();
                            bw.dedup();
                            n_added.push((px, px));
                        }
                        if before_lane_tiles.contains(&(px, n_y)) {
                            cand_blocked.remove(&(px, n_y));
                        }
                    }
                    if !ok_neighbors {
                        break;
                    }
                    if !n_added.is_empty() {
                        added_gaps.push((n_idx, n_added));
                    }
                }
                if !ok_neighbors {
                    continue;
                }
                if let Some(dt) = try_route_detour_with_state(
                    trial,
                    &cand_trial,
                    &cand_before,
                    lane_index,
                    x0,
                    x1,
                    by0,
                    by1,
                    detour_grid,
                    &cand_blocked,
                    &lava,
                ) {
                    return Some((dt, added_gaps));
                }
            }
        }
    }
    None
}

/// Bridge narrow per-row cliff/water obstacles via `lane_gaps` and route `LaneDetour`
/// bypasses around locked cliffs wider than underground reach (`!cliff-explosives`).
/// When `conflicts` is truncated (>40), inspects all newly added bus-lane extents in one pass.
pub(super) fn repair_bus_lane_terrain(
    ctx: &LogisticsContext,
    before: &BusState,
    trial: &BusManager,
    pending: &Diff,
    conflicts: &Json,
    extra_cliffs: &HashSet<Tile>,
) -> Result<LaneTerrainRepair> {
    let reach = bridge_width(ctx, before)?;
    if reach <= 0 {
        return Ok(LaneTerrainRepair::default());
    }
    let cliff_explosives = ctx.tech().recipe_enabled("cliff-explosives");
    let mut no_ai_cache: Option<Vec<Box4>> = None;
    let margin = ctx.s_margin().max(2);
    let mut cached_grid: Option<Grid> = None;
    let mut scan_box = |x0: i64, y0: i64, x1: i64, y1: i64| -> Result<Grid> {
        if let Some(g) = &cached_grid {
            if g.x0 <= x0 && g.y0 <= y0 && g.x1 >= x1 && g.y1 >= y1 {
                return Ok(g.clone());
            }
        }
        let grid = ctx.scan_grid(x0, y0, x1, y1)?;
        cached_grid = Some(grid.clone());
        Ok(grid)
    };
    let mut get_no_ai = || -> Vec<Box4> {
        if let Some(v) = &no_ai_cache {
            return v.clone();
        }
        let v = ctx.zones().map(|z| z.1).unwrap_or_default();
        no_ai_cache = Some(v.clone());
        v
    };
    repair_bus_lane_terrain_from(
        before,
        trial,
        pending,
        conflicts,
        extra_cliffs,
        reach,
        cliff_explosives,
        margin,
        &mut scan_box,
        &mut get_no_ai,
    )
}

#[allow(clippy::too_many_arguments)]
fn repair_bus_lane_terrain_from(
    before: &BusState,
    trial: &BusManager,
    pending: &Diff,
    conflicts: &Json,
    extra_cliffs: &HashSet<Tile>,
    reach: i64,
    cliff_explosives: bool,
    margin: i64,
    scan_box: &mut impl FnMut(i64, i64, i64, i64) -> Result<Grid>,
    get_no_ai: &mut impl FnMut() -> Vec<Box4>,
) -> Result<LaneTerrainRepair> {
    if reach <= 0 {
        return Ok(LaneTerrainRepair::default());
    }
    let mut all_cliffs = extra_cliffs.clone();
    if let Some(arr) = conflicts.get("cliff_tiles").and_then(Json::as_array) {
        for pt in arr {
            if let (Some(x), Some(y)) = (
                pt.get(0).and_then(Json::as_i64),
                pt.get(1).and_then(Json::as_i64),
            ) {
                all_cliffs.insert((x, y));
            }
        }
    }
    for row in conflicts.list_of("conflicts") {
        if row["reason"].as_str() == Some("cliff") {
            if let (Some(x), Some(y)) = (row["x"].as_f64(), row["y"].as_f64()) {
                all_cliffs.insert((x.floor() as i64, y.floor() as i64));
            }
        }
    }
    let geom = trial.state.geom();
    let row_to_lane: HashMap<i64, i64> = trial
        .state
        .lanes
        .iter()
        .map(|ln| (geom.lane_row(ln.index), ln.index))
        .collect();
    let mut hits_by_lane: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for row in conflicts.list_of("conflicts") {
        if !matches!(row["reason"].as_str(), Some("cliff" | "water" | "meltable")) {
            continue;
        }
        let (Some(x), Some(y)) = (
            row["x"].as_f64().map(|v| v.floor() as i64),
            row["y"].as_f64().map(|v| v.floor() as i64),
        ) else {
            continue;
        };
        let tile = (x, y);
        if !pending
            .add
            .iter()
            .any(|e| e.role == "bus-lane" && e.tile() == tile && row["name"] == e.name)
        {
            continue;
        }
        if let Some(&lane_index) = row_to_lane.get(&y) {
            hits_by_lane.entry(lane_index).or_default().push(x);
        }
    }
    if !all_cliffs.is_empty() {
        for e in &pending.add {
            if e.role == "bus-lane" && all_cliffs.contains(&e.tile()) {
                if let Some(&lane_index) = row_to_lane.get(&e.y) {
                    hits_by_lane.entry(lane_index).or_default().push(e.x);
                }
            }
        }
    }

    let mut trial_state = trial.state.clone();
    let mut before_state = before.clone();
    let mut out = LaneTerrainRepair::default();
    let mut pending_detours: Vec<(i64, (i64, i64))> = Vec::new();

    // If an existing LaneDetour grazed a rotated cliff edge missed by scan_grid,
    // drop it and queue a re-route with `all_cliffs` explicitly blocked.
    if !cliff_explosives && !all_cliffs.is_empty() && !trial_state.lane_detours.is_empty() {
        let mut broken: Vec<(i64, (i64, i64))> = Vec::new();
        for (&lane_index, detours) in &mut trial_state.lane_detours {
            detours.retain(|dt| {
                let hit = dt
                    .entities
                    .iter()
                    .any(|e| e.tiles().any(|t| all_cliffs.contains(&t)));
                if hit {
                    let s0 = (dt.x0 + 2).min(dt.x1 - 1);
                    let s1 = (dt.x1 - 2).max(s0);
                    broken.push((lane_index, (s0, s1)));
                    false
                } else {
                    true
                }
            });
        }
        for &(lane_index, (s0, s1)) in &broken {
            if let Some(bd) = before_state.lane_detours.get_mut(&lane_index) {
                bd.retain(|dt| {
                    let bs0 = (dt.x0 + 2).min(dt.x1 - 1);
                    let bs1 = (dt.x1 - 2).max(bs0);
                    !(bs0 == s0 && bs1 == s1)
                });
            }
            pending_detours.push((lane_index, (s0, s1)));
        }
    }

    if hits_by_lane.is_empty() && pending_detours.is_empty() {
        return Ok(LaneTerrainRepair::default());
    }

    let truncated = conflicts["preflight"]["conflict"].as_u64().unwrap_or(0)
        > conflicts.list_of("conflicts").len() as u64;
    // (lane_index -> (scan_x0, scan_x1, active_x0, active_x1, optional_hit_filter))
    let mut targets: BTreeMap<i64, (i64, i64, i64, i64, Option<Vec<i64>>)> = BTreeMap::new();
    if truncated {
        let mut added_span: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
        for e in &pending.add {
            if e.role != "bus-lane" {
                continue;
            }
            if let Some(&lane_index) = row_to_lane.get(&e.y) {
                added_span
                    .entry(lane_index)
                    .and_modify(|(mn, mx)| {
                        *mn = (*mn).min(e.x);
                        *mx = (*mx).max(e.x);
                    })
                    .or_insert((e.x, e.x));
            }
        }
        for (lane_index, (min_x, max_x)) in added_span {
            let Some(ln) = trial.state.lanes.iter().find(|l| l.index == lane_index) else {
                continue;
            };
            let lo = if ln.from_west { ln.fc } else { ln.fc + 1 };
            let x0 = (min_x - reach - 4).max(lo);
            let x1 = (max_x + reach + 5).min(trial.state.end_x + 1);
            if x1 > x0 && x1 - x0 <= 1280 {
                targets.insert(lane_index, (x0, x1, min_x, max_x, None));
            }
        }
    }
    for (lane_index, xs) in hits_by_lane {
        let Some(ln) = trial.state.lanes.iter().find(|l| l.index == lane_index) else {
            continue;
        };
        let lo = if ln.from_west { ln.fc } else { ln.fc + 1 };
        let min_hit = *xs.iter().min().unwrap();
        let max_hit = *xs.iter().max().unwrap();
        let x0 = (min_hit - reach - 4).max(lo);
        let x1 = (max_hit + reach + 5).min(trial.state.end_x + 1);
        if x1 > x0 && x1 - x0 <= 1280 {
            targets
                .entry(lane_index)
                .and_modify(|(tx0, tx1, ax0, ax1, _)| {
                    *tx0 = (*tx0).min(x0);
                    *tx1 = (*tx1).max(x1);
                    *ax0 = (*ax0).min(min_hit);
                    *ax1 = (*ax1).max(max_hit);
                })
                .or_insert((x0, x1, min_hit, max_hit, Some(xs)));
        }
    }
    if targets.is_empty() && pending_detours.is_empty() {
        return Ok(LaneTerrainRepair::default());
    }

    // Batch-scan all target rows in one `scan_grid` call when compact.
    let (mut g_x0, mut g_y0, mut g_x1, mut g_y1) = (i64::MAX, i64::MAX, i64::MIN, i64::MIN);
    for (&lane_index, &(x0, x1, _, _, _)) in &targets {
        let y = geom.lane_row(lane_index);
        g_x0 = g_x0.min(x0);
        g_x1 = g_x1.max(x1);
        g_y0 = g_y0.min(y);
        g_y1 = g_y1.max(y + 1);
    }
    let batch_grid = if !targets.is_empty() && g_x1 - g_x0 <= 1280 && g_y1 - g_y0 <= 384 {
        Some(scan_box(g_x0, g_y0, g_x1, g_y1)?)
    } else {
        None
    };

    let near = |(a, b): (i64, i64), (c, d): (i64, i64)| a - 2 <= d && c <= b + 2;

    // Pass 1: per-lane underground `lane_gaps` for all bridgeable spans (`len <= reach`),
    // collecting unbridgeable locked-cliff spans (`!cliff_explosives` + contains `'X'`) for Pass 2.
    for (&lane_index, (x0, x1, ax0, ax1, filter_xs)) in &targets {
        let Some(ln) = trial_state
            .lanes
            .iter()
            .find(|l| l.index == lane_index)
            .cloned()
        else {
            continue;
        };
        let y = geom.lane_row(lane_index);
        let lo = if ln.from_west { ln.fc } else { ln.fc + 1 };
        let row_grid = match &batch_grid {
            Some(g) => g.clone(),
            None => scan_box(*x0, y, *x1, y + 1)?,
        };
        let raw_spans = row_ground_spans_with_cliffs(&row_grid, y, *x0, *x1, &all_cliffs);
        if raw_spans.is_empty() {
            continue;
        }
        let existing: Vec<(i64, i64)> = trial_state
            .gaps
            .iter()
            .chain(trial_state.lane_gaps.get(&lane_index).into_iter().flatten())
            .copied()
            .collect();
        let existing_detours = trial_state.lane_detours.get(&lane_index);
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for span in raw_spans {
            if let Some(xs) = filter_xs {
                if !xs.iter().any(|&hx| span.0 - 1 <= hx && hx <= span.1 + 1) {
                    continue;
                }
            } else if span.1 < *ax0 - 1 || span.0 > *ax1 + 1 {
                continue;
            }
            if existing_detours
                .is_some_and(|ds| ds.iter().any(|d| d.x0 < span.0 && span.1 < d.x1))
            {
                continue;
            }
            let span = existing
                .iter()
                .copied()
                .filter(|&gap| near(span, gap))
                .fold(span, |(a, b), (c, d)| (a.min(c), b.max(d)));
            match merged.last_mut() {
                Some(last) if near(*last, span) => {
                    *last = (last.0.min(span.0), last.1.max(span.1));
                }
                _ => merged.push(span),
            }
        }
        for (a, b) in merged {
            let has_locked_cliff = !cliff_explosives
                && (a..=b).any(|xx| {
                    row_grid.at_char((xx, y)) == 'X' || all_cliffs.contains(&(xx, y))
                });
            if existing.iter().any(|&(c, d)| c <= a && b <= d) {
                continue;
            }
            let mut bridged = false;
            if b - a + 1 <= reach
                && a - 1 >= lo
                && b < trial_state.end_x
                && !trial_state
                    .taps
                    .iter()
                    .any(|t| t.lane == lane_index && (a - 1..=b + 1).contains(&t.x))
                && !trial_state
                    .feeds
                    .iter()
                    .any(|f| f.lane == lane_index && (a - 1..=b + 1).contains(&f.c))
            {
                let mut next_trial = trial_state.clone();
                {
                    let windows = next_trial.lane_gaps.entry(lane_index).or_default();
                    windows.retain(|&(c, d)| !(a <= c && d <= b));
                    windows.push((a, b));
                    windows.sort_unstable();
                    windows.dedup();
                }
                if trial
                    .try_structure_window(&next_trial, a - 24, b + 24)
                    .is_some()
                {
                    let mut next_before = before_state.clone();
                    {
                        let windows = next_before.lane_gaps.entry(lane_index).or_default();
                        windows.retain(|&(c, d)| !(a <= c && d <= b));
                        windows.push((a, b));
                        windows.sort_unstable();
                        windows.dedup();
                    }
                    let before_mgr = BusManager::new(next_before.clone(), trial.data.clone());
                    if before_mgr
                        .try_structure_window(&next_before, a - 24, b + 24)
                        .is_some()
                    {
                        trial_state = next_trial;
                        before_state = next_before;
                        out.gaps.entry(lane_index).or_default().push((a, b));
                        bridged = true;
                    }
                }
            }
            if !bridged && has_locked_cliff && b - a + 1 <= 64 {
                if !pending_detours
                    .iter()
                    .any(|&(li, (pa, pb))| li == lane_index && pa <= b && a <= pb)
                {
                    pending_detours.push((lane_index, (a, b)));
                }
            }
        }
    }

    // Pass 2: route pure-vanilla `LaneDetour` around unbridgeable locked cliffs.
    // Route outer/edge lanes before inner lanes so outer detours take a wider nested span
    // and vacate adjacent tiles for sandwiched inner lanes in the same 4-lane group.
    if !pending_detours.is_empty() {
        let occupied_rows: HashSet<i64> = trial_state
            .lanes
            .iter()
            .map(|l| geom.lane_row(l.index))
            .collect();
        let edge_rank = |lane_index: i64| -> u8 {
            let y = geom.lane_row(lane_index);
            if !occupied_rows.contains(&(y - 1)) || !occupied_rows.contains(&(y + 1)) {
                0
            } else {
                1
            }
        };
        pending_detours.sort_by_key(|&(li, span)| (edge_rank(li), li.div_euclid(4), li, span));
        let no_ai = get_no_ai();
        let max_lane = trial_state
            .lanes
            .iter()
            .map(|l| l.index + 1)
            .max()
            .unwrap_or(0);
        let north_top = geom.north_edge(max_lane);
        for idx in 0..pending_detours.len() {
            let (lane_index, span) = pending_detours[idx];
            let gi = lane_index.div_euclid(4);
            let remaining_in_group = pending_detours[(idx + 1)..]
                .iter()
                .filter(|&&(other_li, other_span)| {
                    other_li.div_euclid(4) == gi
                        && other_span.0 <= span.1 + 4
                        && span.0 <= other_span.1 + 4
                })
                .count() as i64;
            let prefer_pad = remaining_in_group.min(3);
            let y = geom.lane_row(lane_index);
            let dy0 = if y - north_top <= 36 {
                (y - 32).min(north_top - 20)
            } else {
                y - 32
            };
            let dy1 = (y + 28).min(geom.b + 1);
            let dx0 = span.0 - 36;
            let dx1 = span.1 + 37;
            let detour_grid = scan_box(dx0, dy0, dx1, dy1)?;
            if let Some((dt, neighbor_gaps)) = route_lane_detour(
                trial,
                &trial_state,
                &before_state,
                lane_index,
                span,
                prefer_pad,
                &detour_grid,
                &all_cliffs,
                &no_ai,
                margin,
            ) {
                for (n_idx, n_gaps) in neighbor_gaps {
                    let tw = trial_state.lane_gaps.entry(n_idx).or_default();
                    let bw = before_state.lane_gaps.entry(n_idx).or_default();
                    for g in n_gaps {
                        if !tw.contains(&g) {
                            tw.push(g);
                        }
                        if !bw.contains(&g) {
                            bw.push(g);
                        }
                        out.gaps.entry(n_idx).or_default().push(g);
                    }
                    tw.sort_unstable();
                    tw.dedup();
                    bw.sort_unstable();
                    bw.dedup();
                }
                let t_entry = trial_state.lane_detours.entry(lane_index).or_default();
                t_entry.push(dt.clone());
                t_entry.sort_by_key(|d| d.x0);
                let b_entry = before_state.lane_detours.entry(lane_index).or_default();
                b_entry.push(dt.clone());
                b_entry.sort_by_key(|d| d.x0);
                out.detours.entry(lane_index).or_default().push(dt);
            }
        }
    }
    Ok(out)
}

/// Trunk gaps that bridge `spans`. Two gaps need a tile between one's underground
/// exit and the next one's entrance, so spans less than that apart, or that close
/// to a gap the bus already has, become one wider gap; the caller replaces the
/// existing gaps a returned one covers.
fn gaps_to_open(mut spans: Vec<(i64, i64)>, before: &BusState, reach: i64) -> Vec<(i64, i64)> {
    let near = |(a, b): (i64, i64), (c, d): (i64, i64)| a - 2 <= d && c <= b + 2;
    spans.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for span in spans {
        let span = before.gaps.iter().copied().filter(|&gap| near(span, gap))
            .fold(span, |(a, b), (c, d)| (a.min(c), b.max(d)));
        match merged.last_mut() {
            Some(last) if near(*last, span) => *last = (last.0.min(span.0), last.1.max(span.1)),
            _ => merged.push(span),
        }
    }
    merged.into_iter().filter(|&(a, b)| {
        b - a + 1 <= reach && a > before.x0 + 1
            && !before.gaps.contains(&(a, b))
            && !before.taps.iter().any(|t| (a - 1..=b + 1).contains(&t.x))
            && !before.feeds.iter().any(|f| (a - 1..=b + 1).contains(&f.c))
    }).collect()
}

fn belt_trunk_shift(blockers: &[(Tile, i64)], corridors: &[&CorridorLease]) -> Option<i64> {
    let mut shift = 0;
    for &(occupied, proposed_x) in blockers {
        let right = corridors.iter()
            .filter(|lease| lease.boxes.iter().any(|bbox| bbox.contains_tile(occupied)))
            .flat_map(|lease| lease.boxes.iter())
            .filter(|bbox| bbox.y0 <= occupied.1 && occupied.1 < bbox.y1)
            .map(|bbox| bbox.x1).max()?;
        // Allow room for the next splitter or underground endpoint.
        shift = shift.max(right.saturating_sub(proposed_x).saturating_add(4));
    }
    (1..=LOOK_MAX).contains(&shift).then_some(shift)
}

pub(super) fn slot_after_belt_trunks(ctx: &LogisticsContext, x: i64, preflight: &Json) -> Option<i64> {
    let rows = if !preflight.list_of("other_obstructions").is_empty() {
        preflight.list_of("other_obstructions")
    } else {
        let conflicts = preflight.list_of("conflicts");
        if conflicts.is_empty() || preflight["preflight"]["conflict"].as_u64() != Some(conflicts.len() as u64) {
            return None;
        }
        conflicts
    };
    let blockers: Vec<_> = rows.iter().map(|row| {
        if row["reason"] != "ai_entity" {
            return None;
        }
        let tx = row["at"]["x"].as_f64()?.floor() as i64;
        let ty = row["at"]["y"].as_f64()?.floor() as i64;
        let proposed_x = row["x"].as_f64()?.floor() as i64;
        Some(((tx, ty), proposed_x))
    }).collect::<Option<_>>()?;
    let did = ctx.active_district_id();
    let shift = ctx.with_snap(|snapshot| {
        let corridors: Vec<_> = snapshot.spatial.corridors.values()
            .filter(|lease| {
                super::district::is_managed_belt(lease)
                    || super::district::is_managed_pipe(lease, &did)
            })
            .collect();
        belt_trunk_shift(&blockers, &corridors)
    }).flatten()?;
    x.checked_add(shift)
}

#[cfg(test)]
mod tests {
    use super::{belt_trunk_shift, collect_placement_terrain, gaps_to_open, nests_in, pipe_lane_gaps_from, unfillable, BoxI, BusManager, Cliff, CorridorLease, Diff, Entity, PlacementTerrain};

    #[test]
    fn nests_within_clearance_of_the_growth_area_count() {
        let area = BoxI::new(600, -490, 660, -460);
        // bus-research2: a spawner at (639.5,-468.5) sits inside the strip.
        assert_eq!(nests_in(&[(639.5, -468.5), (900.0, -468.0)], &area), Some((1, (639.5, -468.5))));
        assert_eq!(nests_in(&[(691.0, -470.0)], &area), Some((1, (691.0, -470.0))));
        assert_eq!(nests_in(&[(693.0, -470.0), (630.0, -400.0)], &area), None);
    }
    use serde_json::json;

    #[test]
    fn a_belt_beside_an_existing_gap_widens_it_instead_of_being_skipped() {
        let mut bus = crate::geometry::bus_layout::BusState::new(-31, 83);
        bus.gaps = vec![(353, 353)];
        // bus-main: a second belt at 354 beside the gap at 353, a third at 356.
        assert_eq!(gaps_to_open(vec![(354, 354), (356, 356)], &bus, 4), vec![(353, 356)]);
        // Too wide for one underground: nothing to open, as before.
        assert_eq!(gaps_to_open(vec![(354, 354), (356, 356)], &bus, 3), vec![]);
        // Far from any gap: opened on its own.
        assert_eq!(gaps_to_open(vec![(400, 400)], &bus, 4), vec![(400, 400)]);
        // Already bridged: nothing new.
        assert_eq!(gaps_to_open(vec![(353, 353)], &bus, 4), vec![]);
    }

    #[test]
    fn module_rows_need_unlocked_fill_for_their_water() {
        let wet: std::collections::BTreeMap<(i64, i64), char> = [((441, 89), '~'), ((442, 89), '~'), ((443, 90), '~')].into();
        let why = unfillable("nauvis", &wet, |_| false).unwrap();
        assert!(why.starts_with("x=441 起有 3 格") && why.contains("landfill"), "{why}");
        assert_eq!(unfillable("nauvis", &wet, |_| true), None);
        assert_eq!(unfillable("nauvis", &Default::default(), |_| false), None);
        let sea: std::collections::BTreeMap<(i64, i64), char> = (0..4001).map(|x| ((x, 0), '~')).collect();
        assert!(unfillable("nauvis", &sea, |_| true).unwrap().contains("超过一次填海上限"));
    }

    #[test]
    fn targeted_clearance_matches_the_cliff_even_outside_its_footprint() {
        let cliff = Cliff { at: (1934.0, 478.5), bounds: BoxI::new(1931, 479, 1936, 481) };
        let anchor_tile = BoxI::new(1934, 478, 1935, 479);
        let blocking_tile = BoxI::new(1932, 479, 1933, 480);

        assert!(!cliff.in_scope(&anchor_tile, None));
        assert!(cliff.in_scope(&blocking_tile, None));
        assert!(cliff.in_scope(&anchor_tile, Some(cliff.at)));
        assert!(!cliff.in_scope(&blocking_tile, Some((1930.0, 478.5))));
    }

    #[test]
    fn an_existing_belt_trunk_can_supply_a_slot_beyond_its_end() {
        let trunk = CorridorLease {
            corridor_id: "cor:belt:p11:input".into(),
            kind: "belt_trunk".into(),
            boxes: vec![BoxI::new(842, 52, 976, 54), BoxI::new(975, 54, 976, 58)],
            metadata: Default::default(),
        };
        assert_eq!(belt_trunk_shift(&[((957, 52), 957)], &[&trunk]), Some(23));
        assert_eq!(belt_trunk_shift(&[((957, 52), 957), ((958, 54), 958)], &[&trunk]), None);
    }

    #[test]
    fn terrain_clearance_uses_only_reported_conflicts_and_refuses_player_obstructions() {
        let entities = [
            Entity { x: 3, y: 4, w: 2, h: 1, ..Entity::default() },
            Entity { x: 8, y: 4, w: 1, h: 1, ..Entity::default() },
        ];
        let mut response = json!({
            "preflight":{"conflict":1,"player_block":0,"self_block":0},
            "conflicts":[{"i":1,"reason":"water"}]
        });
        let mut terrain = PlacementTerrain::default();
        assert!(collect_placement_terrain(&response, &entities, &mut terrain).is_some());
        assert_eq!(terrain.water, [(3, 4), (4, 4)].into());
        assert!(terrain.cliffs.is_empty());
        response["preflight"]["conflict"] = json!(2);
        assert!(collect_placement_terrain(&response, &entities, &mut PlacementTerrain::default()).is_none());
        let rows = response["conflicts"].as_array_mut().unwrap();
        rows.push(json!({"i":2,"reason":"cliff","at":{"x":9,"y":3.5}}));
        let mut mixed = PlacementTerrain::default();
        assert!(collect_placement_terrain(&response, &entities, &mut mixed).is_some());
        assert_eq!(mixed.water, terrain.water);
        assert_eq!(mixed.cliffs, [(9.,3.5)]);
        response["conflicts"].as_array_mut().unwrap().pop();
        response["conflicts"].as_array_mut().unwrap().push(json!({
            "i":2,"reason":"ai_entity","what":"small-electric-pole","at":{"x":8.5,"y":4.5}
        }));
        let mut obstructed = PlacementTerrain::default();
        assert!(collect_placement_terrain(&response, &entities, &mut obstructed).is_some());
        assert_eq!(obstructed.water, terrain.water);
        assert_eq!(obstructed.obstructions, [json!({
            "reason":"ai_entity","what":"small-electric-pole","at":{"x":8.5,"y":4.5}
        })]);
        response["conflicts"][1]["reason"] = json!("human_entity");
        assert!(collect_placement_terrain(&response, &entities, &mut PlacementTerrain::default()).is_none());
        let meltable = json!({
            "preflight":{"conflict":1,"player_block":0,"self_block":0},
            "conflicts":[{"i":1,"reason":"meltable"}]
        });
        let mut ice = PlacementTerrain::default();
        assert!(collect_placement_terrain(&meltable, &entities, &mut ice).is_some());
        assert_eq!(ice.water, [(3, 4), (4, 4)].into());
    }

    #[test]
    fn pipe_lane_gaps_bridges_only_managed_pipes_on_bus_lanes() {
        let data = crate::rules::gamedata::bundled();
        let items = ["iron-plate".into(), "copper-plate".into()];
        let mut bus = BusManager::create(0, -244, &items, "transport-belt", 6, 4,
            "small-electric-pole", &Default::default(), data, true).unwrap();
        bus.state.end_x = 30;
        let y0 = bus.state.geom().lane_row(0);
        let y1 = bus.state.geom().lane_row(1);
        let pending = Diff { add: bus.bus_entities(&bus.state, true).unwrap(), remove: vec![] };
        let managed = [BoxI::new(10, y1, 11, y1 + 1), BoxI::new(1, y0, 2, y0 + 1), BoxI::new(30, y0, 31, y0 + 1)];
        let conflicts = json!({
            "conflicts": [
                // Managed pipe-to-ground on lane 1 at x=10 -> bridged.
                {"name": "transport-belt", "x": 10.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "pipe-to-ground", "at": {"x": 10.5, "y": y1 as f64 + 0.5}},
                // Unmanaged pipe outside managed corridor boxes -> ignored.
                {"name": "transport-belt", "x": 14.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "pipe", "at": {"x": 14.5, "y": y1 as f64 + 0.5}},
                // Non-pipe entity -> ignored.
                {"name": "transport-belt", "x": 10.5, "y": y0 as f64 + 0.5, "reason": "ai_entity", "what": "assembling-machine-1", "at": {"x": 10.5, "y": y0 as f64 + 0.5}},
                // Too close to lane start (fc+1) or at end_x -> ignored.
                {"name": "transport-belt", "x": 1.5, "y": y0 as f64 + 0.5, "reason": "ai_entity", "what": "pipe-to-ground", "at": {"x": 1.5, "y": y0 as f64 + 0.5}},
                {"name": "transport-belt", "x": 30.5, "y": y0 as f64 + 0.5, "reason": "ai_entity", "what": "pipe-to-ground", "at": {"x": 30.5, "y": y0 as f64 + 0.5}}
            ]
        });
        let gaps = pipe_lane_gaps_from(&bus, &pending, &conflicts, &managed);
        assert_eq!(gaps, std::collections::BTreeMap::from([(1, vec![(10, 10)])]));
    }

    #[test]
    fn pipe_lane_gaps_widens_adjacent_underground_endpoint_and_rejects_oversized_spans() {
        let data = crate::rules::gamedata::bundled();
        let items = ["iron-plate".into(), "copper-plate".into()];
        let mut bus = BusManager::create(0, -244, &items, "transport-belt", 6, 4,
            "small-electric-pole", &Default::default(), data, true).unwrap();
        bus.state.end_x = 30;
        bus.state.lane_gaps.insert(1, vec![(10, 10)]);
        let y1 = bus.state.geom().lane_row(1);
        let pending = Diff { add: bus.bus_entities(&bus.state, true).unwrap(), remove: vec![] };
        // Underground exit sits at x=11; a managed pipe there widens the gap to 10..=11.
        let managed = [BoxI::new(11, y1, 16, y1 + 1)];
        let adjacent = json!({
            "conflicts": [
                {"name": "underground-belt", "x": 11.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "pipe-to-ground", "at": {"x": 11.5, "y": y1 as f64 + 0.5}}
            ]
        });
        assert_eq!(
            pipe_lane_gaps_from(&bus, &pending, &adjacent, &managed),
            std::collections::BTreeMap::from([(1, vec![(11, 11)])]),
        );
        // Spanning 5 tiles (10..=14) exceeds transport-belt underground reach (4) and is refused.
        bus.state.lane_gaps.insert(1, vec![(10, 13)]);
        let pending_wide = Diff { add: bus.bus_entities(&bus.state, true).unwrap(), remove: vec![] };
        let too_wide = json!({
            "conflicts": [
                {"name": "underground-belt", "x": 14.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "pipe-to-ground", "at": {"x": 14.5, "y": y1 as f64 + 0.5}}
            ]
        });
        assert!(pipe_lane_gaps_from(&bus, &pending_wide, &too_wide, &managed).is_empty());

        // Belt crossings hidden behind >40 water conflicts arrive in `other_obstructions`;
        // per-lane gaps must still be opened for narrow managed belt crossings.
        bus.state.lane_gaps.clear();
        let pending_clean = Diff { add: bus.bus_entities(&bus.state, true).unwrap(), remove: vec![] };
        let water_truncated = json!({
            "conflicts": [
                {"name": "transport-belt", "x": 5.5, "y": y1 as f64 + 0.5, "reason": "water"}
            ],
            "other_obstructions": [
                {"name": "transport-belt", "x": 10.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "transport-belt", "at": {"x": 10.5, "y": y1 as f64 + 0.5}},
                {"name": "transport-belt", "x": 14.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "transport-belt", "at": {"x": 14.5, "y": y1 as f64 + 0.5}},
                {"name": "transport-belt", "x": 11.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "small-electric-pole", "at": {"x": 11.5, "y": y1 as f64 + 0.5}}
            ]
        });
        assert_eq!(
            pipe_lane_gaps_from(&bus, &pending_clean, &water_truncated, &[BoxI::new(10, y1 - 2, 11, y1 + 3), BoxI::new(14, y1 - 2, 15, y1 + 3)]),
            std::collections::BTreeMap::from([(1, vec![(10, 10), (14, 14)])]),
        );
    }

    #[test]
    fn narrow_gaps_ignores_horizontal_belt_trunks_and_rejects_poison_gaps() {
        use super::{narrow_belt_columns, valid_gaps_to_open};
        // 1) Horizontal belt_trunk along lane y=-293 (width 115 > reach 4) must be ignored,
        //    including at a 1-wide corner box on the same row, while a narrow N-S crossing (width 1) is accepted.
        let horiz = CorridorLease {
            corridor_id: "cor:belt:p12:s4-iron-plate:in_a".into(),
            kind: "belt_trunk".into(),
            boxes: vec![
                BoxI::new(1243, -293, 1244, -292),
                BoxI::new(1244, -293, 1358, -292),
            ],
            metadata: Default::default(),
        };
        let crossing = CorridorLease {
            corridor_id: "cor:belt:crossing".into(),
            kind: "belt_trunk".into(),
            boxes: vec![BoxI::new(1310, -320, 1311, -240)],
            metadata: Default::default(),
        };
        let rows = vec![
            json!({"x": 1243.5, "y": -292.5, "reason": "ai_entity", "what": "transport-belt"}),
            json!({"x": 1260.5, "y": -292.5, "reason": "ai_entity", "what": "transport-belt"}),
            json!({"x": 1310.5, "y": -292.5, "reason": "ai_entity", "what": "transport-belt"}),
        ];
        let cols = narrow_belt_columns(&rows, &[&horiz, &crossing], -340, -238, 4);
        assert_eq!(cols, vec![1310]);

        // 2) valid_gaps_to_open must reject a candidate gap whose merged window with an existing
        //    lane_gap / crossing exceeds underground reach and would break `bus_entities`.
        let data = crate::rules::gamedata::bundled();
        let items = ["iron-plate".into()];
        let mut bus = BusManager::create(
            0,
            -244,
            &items,
            "transport-belt",
            6,
            4,
            "small-electric-pole",
            &Default::default(),
            data.clone(),
            true,
        )
        .unwrap();
        bus.state.end_x = 40;
        // Existing lane_gap [10, 13] (width 4 == transport-belt reach); adding global gap (15, 15)
        // merges into [10..=15] (width 6 > reach 4) and makes bus_entities return Err!
        bus.state.lane_gaps.insert(0, vec![(10, 13)]);
        assert!(
            valid_gaps_to_open(vec![(15, 15)], &bus.state, &bus.state, 4, data.clone()).is_empty(),
            "poison gap that breaks bus_entities must be rejected"
        );
        // Meanwhile an unobstructed gap (25, 25) well clear of [10..=13] is accepted and keeps bus valid.
        assert_eq!(
            valid_gaps_to_open(vec![(25, 25)], &bus.state, &bus.state, 4, data.clone()),
            vec![(25, 25)]
        );
        // 3) When a candidate gap lies past `before.end_x` (so `before` skips it) but merges with
        //    a tail tap once `after.end_x` advances, validating against `after` must reject it.
        let mut before_tail = bus.state.clone();
        before_tail.lane_gaps.clear();
        before_tail.end_x = 14;
        before_tail.lane_gaps.insert(0, vec![(12, 13)]);
        let mut after_tail = before_tail.clone();
        after_tail.end_x = 34;
        assert!(
            valid_gaps_to_open(vec![(15, 17)], &before_tail, &after_tail, 4, data).is_empty(),
            "gap past before.end_x that merges into [12,17] (len 6 > 4) on after must be rejected"
        );
    }

    #[test]
    fn unviable_bus_terrain_skips_planetary_and_trigger_locked_items_but_keeps_landfill() {
        use super::unviable_bus_terrain_reason;
        use crate::rules::gamedata::bundled_space_age;
        use crate::rules::tech::{Tech, TechState};

        // Use real Space Age prototypes (cliff-explosives has surface_conditions=[] and requires calcite).
        let data = bundled_space_age();
        let mut tech = TechState::default();
        tech.enabled.insert("automation-science-pack".into());
        tech.enabled.insert("logistic-science-pack".into());
        tech.techs.insert(
            "landfill".into(),
            Tech {
                name: "landfill".into(),
                unlocks: vec!["landfill".into()],
                count: 50.0,
                seconds: 30.0,
                ingredients: [
                    ("automation-science-pack".into(), 1.0),
                    ("logistic-science-pack".into(), 1.0),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
        );
        tech.techs.insert(
            "tungsten-carbide".into(),
            Tech {
                name: "tungsten-carbide".into(),
                trigger: Some("mine-entity".into()),
                ..Default::default()
            },
        );
        tech.techs.insert(
            "metallurgic-science-pack".into(),
            Tech {
                name: "metallurgic-science-pack".into(),
                prereqs: vec!["tungsten-carbide".into()],
                trigger: Some("craft-item".into()),
                ..Default::default()
            },
        );
        tech.techs.insert(
            "cliff-explosives".into(),
            Tech {
                name: "cliff-explosives".into(),
                prereqs: vec!["metallurgic-science-pack".into()],
                unlocks: vec!["cliff-explosives".into()],
                count: 1000.0,
                seconds: 30.0,
                ingredients: [
                    ("automation-science-pack".into(), 1.0),
                    ("metallurgic-science-pack".into(), 1.0),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
        );
        // Nauvis-researchable landfill stays allowed.
        assert_eq!(unviable_bus_terrain_reason(&tech, &data, "nauvis", &["landfill".into()]), None);
        // Locked cliff-explosives on Nauvis is rejected (calcite is not native to Nauvis).
        let why_nauvis =
            unviable_bus_terrain_reason(&tech, &data, "nauvis", &["cliff-explosives".into()]).unwrap();
        assert!(why_nauvis.contains("外星原料"), "{why_nauvis}");
        // On Vulcanus before triggers complete, rejected for trigger tech.
        let why_vulc_pre =
            unviable_bus_terrain_reason(&tech, &data, "vulcanus", &["cliff-explosives".into()]).unwrap();
        assert!(why_vulc_pre.contains("触发科技"), "{why_vulc_pre}");
        // On Vulcanus after triggers complete but before metallurgic-science-pack recipe is enabled, rejected.
        tech.techs.get_mut("tungsten-carbide").unwrap().researched = true;
        tech.techs.get_mut("metallurgic-science-pack").unwrap().researched = true;
        let why_vulc_pack =
            unviable_bus_terrain_reason(&tech, &data, "vulcanus", &["cliff-explosives".into()]).unwrap();
        assert!(why_vulc_pack.contains("尚未解锁的科技包"), "{why_vulc_pack}");
        // Before a rocket silo exists on Vulcanus, cliff-explosives cannot be researched yet.
        tech.enabled.insert("metallurgic-science-pack".into());
        assert!(
            super::unviable_bus_terrain_for_surface(&tech, &data, "vulcanus", &["cliff-explosives".into()], false).is_some()
        );
        // Late-game Vulcanus (metallurgic-science-pack enabled + rocket silo online) IS allowed to research cliff-explosives,
        // while Nauvis still skips locked cliff-explosives (no local calcite).
        assert_eq!(
            unviable_bus_terrain_reason(&tech, &data, "vulcanus", &["cliff-explosives".into()]),
            None
        );
        assert!(
            unviable_bus_terrain_reason(&tech, &data, "nauvis", &["cliff-explosives".into()]).is_some()
        );
        // Once cliff-explosives itself is unlocked, terrain clearing runs normally on any planet.
        tech.enabled.insert("cliff-explosives".into());
        assert_eq!(
            unviable_bus_terrain_reason(&tech, &data, "nauvis", &["cliff-explosives".into()]),
            None
        );
    }

    #[test]
    fn repair_bus_lane_terrain_bridges_diagonal_cliffs_and_detours_locked_wide_cliffs() {
        use super::repair_bus_lane_terrain_from;
        use crate::perception::scanner::Grid;

        let data = crate::rules::gamedata::bundled();
        let items = ["iron-plate".into(), "copper-plate".into(), "steel-plate".into()];
        let mut bus = BusManager::create(
            0,
            -244,
            &items,
            "transport-belt",
            6,
            4,
            "small-electric-pole",
            &Default::default(),
            data,
            false,
        )
        .unwrap();
        bus.state.end_x = 80;
        let y0 = bus.state.geom().lane_row(0);
        let y1 = bus.state.geom().lane_row(1);
        let y2 = bus.state.geom().lane_row(2);
        let pending = Diff {
            add: bus.bus_entities(&bus.state, true).unwrap(),
            remove: vec![],
        };
        let make_grid = |x0: i64, y0: i64, x1: i64, y1: i64, cells_fn: &dyn Fn(i64, i64) -> u8| {
            let mut g = Grid::new(x0, y0, x1, y1);
            for yy in y0..y1 {
                for xx in x0..x1 {
                    let idx = ((yy - y0) as usize) * g.w + (xx - x0) as usize;
                    g.cells[idx] = cells_fn(xx, yy);
                }
            }
            g
        };

        // 1) Diagonal cliff: lane 0 blocked at 18..=20 (width 3), lane 1 blocked at 20..=22 (width 3).
        // Combined 1D span is 18..=22 (width 5 > reach 4), so per-lane gaps bridge each row independently.
        let diag_conflicts = json!({
            "conflicts": [
                {"name": "transport-belt", "x": 19.5, "y": y0 as f64 + 0.5, "reason": "cliff"},
                {"name": "transport-belt", "x": 21.5, "y": y1 as f64 + 0.5, "reason": "cliff"}
            ]
        });
        let no_extra = std::collections::HashSet::new();
        let diag_res = repair_bus_lane_terrain_from(
            &bus.state,
            &bus,
            &pending,
            &diag_conflicts,
            &no_extra,
            4,
            true,
            2,
            &mut |x0, y_lo, x1, y_hi| {
                Ok(make_grid(x0, y_lo, x1, y_hi, &|x, y| {
                    if (y == y0 && (18..=20).contains(&x)) || (y == y1 && (20..=22).contains(&x)) {
                        b'X'
                    } else {
                        b'.'
                    }
                }))
            },
            &mut Vec::new,
        )
        .unwrap();
        assert_eq!(
            diag_res.gaps,
            std::collections::BTreeMap::from([(0, vec![(18, 20)]), (1, vec![(20, 22)])])
        );
        assert!(diag_res.detours.is_empty());

        // 2) Wide 5-tile cliff when cliff-explosives IS unlocked is NOT detoured.
        let wide_conflicts = json!({
            "conflicts": [
                {"name": "transport-belt", "x": 20.5, "y": y0 as f64 + 0.5, "reason": "cliff"}
            ]
        });
        let unlocked_refused = repair_bus_lane_terrain_from(
            &bus.state,
            &bus,
            &pending,
            &wide_conflicts,
            &no_extra,
            4,
            true,
            2,
            &mut |x0, y_lo, x1, y_hi| {
                Ok(make_grid(x0, y_lo, x1, y_hi, &|x, y| {
                    if y == y0 && (18..=22).contains(&x) { b'X' } else { b'.' }
                }))
            },
            &mut Vec::new,
        )
        .unwrap();
        assert!(unlocked_refused.is_empty());

        // 3) Wide 6-tile water (no cliff 'X') is NOT detoured even when !cliff-explosives.
        let water_conflicts = json!({
            "conflicts": [
                {"name": "transport-belt", "x": 20.5, "y": y0 as f64 + 0.5, "reason": "water"}
            ]
        });
        let water_not_detoured = repair_bus_lane_terrain_from(
            &bus.state,
            &bus,
            &pending,
            &water_conflicts,
            &no_extra,
            4,
            false,
            2,
            &mut |x0, y_lo, x1, y_hi| {
                Ok(make_grid(x0, y_lo, x1, y_hi, &|x, y| {
                    if y == y0 && (18..=23).contains(&x) { b'~' } else { b'.' }
                }))
            },
            &mut Vec::new,
        )
        .unwrap();
        assert!(water_not_detoured.is_empty());

        // 4) 12-tile solid locked cliff across 3 adjacent lanes (0, 1, 2) with !cliff-explosives:
        //    all 3 lanes get non-colliding pure-vanilla LaneDetours that pass full bus validation
        //    and flow every item past the cliff.
        let multi_conflicts = json!({
            "preflight": {"conflict": 50},
            "conflicts": [
                {"name": "transport-belt", "x": 30.5, "y": y0 as f64 + 0.5, "reason": "cliff"}
            ]
        });
        let multi = repair_bus_lane_terrain_from(
            &bus.state,
            &bus,
            &pending,
            &multi_conflicts,
            &no_extra,
            4,
            false,
            2,
            &mut |x0, y_lo, x1, y_hi| {
                Ok(make_grid(x0, y_lo, x1, y_hi, &|x, y| {
                    if (y == y0 || y == y1 || y == y2) && (25..=36).contains(&x) {
                        b'X'
                    } else {
                        b'.'
                    }
                }))
            },
            &mut Vec::new,
        )
        .unwrap();
        assert!(multi.gaps.is_empty(), "nested staircase should not need extra neighbor portal gaps: {:?}", multi.gaps);
        assert_eq!(multi.detours.len(), 3, "all 3 adjacent lanes must detour around 12-tile cliff");
        for lane in 0..=2 {
            let ds = &multi.detours[&lane];
            assert_eq!(ds.len(), 1);
            assert!(ds[0].entities.iter().all(|e| {
                !((e.y == y0 || e.y == y1 || e.y == y2) && (25..=36).contains(&e.x))
            }));
            bus.state.lane_detours.insert(lane, ds.clone());
        }
        let report = bus.validate(&bus.state);
        assert!(
            report.ok(),
            "detoured bus must validate cleanly: issues={} collisions={}",
            report.fmt_issues(5),
            report.fmt_collisions(5)
        );
        assert_eq!(report.lane_items.get("0:iron-plate"), Some(&vec!["iron-plate".to_string()]));
        assert_eq!(report.lane_items.get("1:copper-plate"), Some(&vec!["copper-plate".to_string()]));
        assert_eq!(report.lane_items.get("2:steel-plate"), Some(&vec!["steel-plate".to_string()]));

        // 5) Isolated sandwiched inner lane (lane 1 in full 4-lane group [0, 1, 2, 3]) hits a
        //    12-tile locked cliff while neighbors 0, 2, 3 stay straight: escapes via 1-tile
        //    underground bridge portals on outer neighbor lane 0 and validates cleanly.
        let items4 = [
            "iron-plate".into(),
            "copper-plate".into(),
            "steel-plate".into(),
            "coal".into(),
        ];
        let mut bus4 = BusManager::create(
            0,
            -244,
            &items4,
            "transport-belt",
            6,
            4,
            "small-electric-pole",
            &Default::default(),
            crate::rules::gamedata::bundled(),
            false,
        )
        .unwrap();
        bus4.state.end_x = 80;
        let pending4 = Diff {
            add: bus4.bus_entities(&bus4.state, true).unwrap(),
            remove: vec![],
        };
        let inner_conflicts = json!({
            "conflicts": [
                {"name": "transport-belt", "x": 30.5, "y": y1 as f64 + 0.5, "reason": "cliff"}
            ]
        });
        let inner_res = repair_bus_lane_terrain_from(
            &bus4.state,
            &bus4,
            &pending4,
            &inner_conflicts,
            &no_extra,
            4,
            false,
            2,
            &mut |x0, y_lo, x1, y_hi| {
                Ok(make_grid(x0, y_lo, x1, y_hi, &|x, y| {
                    if y == y1 && (25..=36).contains(&x) { b'X' } else { b'.' }
                }))
            },
            &mut Vec::new,
        )
        .unwrap();
        assert_eq!(inner_res.detours.len(), 1);
        assert!(inner_res.detours.contains_key(&1));
        assert!(!inner_res.gaps.is_empty(), "sandwiched inner lane should open neighbor portal gaps");
        for (li, gs) in inner_res.gaps {
            bus4.state.lane_gaps.entry(li).or_default().extend(gs);
        }
        for (li, ds) in inner_res.detours {
            bus4.state.lane_detours.entry(li).or_default().extend(ds);
        }
        let rep4 = bus4.validate(&bus4.state);
        assert!(
            rep4.ok(),
            "sandwiched inner detour must validate cleanly: issues={} collisions={}",
            rep4.fmt_issues(5),
            rep4.fmt_collisions(5)
        );
        assert_eq!(rep4.lane_items.get("0:iron-plate"), Some(&vec!["iron-plate".to_string()]));
        assert_eq!(rep4.lane_items.get("1:copper-plate"), Some(&vec!["copper-plate".to_string()]));
        assert_eq!(rep4.lane_items.get("2:steel-plate"), Some(&vec!["steel-plate".to_string()]));
        assert_eq!(rep4.lane_items.get("3:coal"), Some(&vec!["coal".to_string()]));

        // 6) Exact `cliff_tiles` reported by check_placement (even when scan_grid did not mark 'X')
        //    forces an existing detour to re-route around the grazed tile.
        let hit_tile = bus4.state.lane_detours[&1][0]
            .entities
            .iter()
            .find(|e| e.y != y1)
            .unwrap()
            .tile();
        let reroute_conflicts = json!({
            "cliff_tiles": [[hit_tile.0, hit_tile.1]]
        });
        let reroute = repair_bus_lane_terrain_from(
            &bus4.state,
            &bus4,
            &pending4,
            &reroute_conflicts,
            &no_extra,
            4,
            false,
            2,
            &mut |x0, y_lo, x1, y_hi| {
                Ok(make_grid(x0, y_lo, x1, y_hi, &|x, y| {
                    if y == y1 && (25..=36).contains(&x) { b'X' } else { b'.' }
                }))
            },
            &mut Vec::new,
        )
        .unwrap();
        assert_eq!(reroute.detours.len(), 1);
        assert!(
            reroute.detours[&1][0]
                .entities
                .iter()
                .all(|e| e.tile() != hit_tile),
            "re-routed detour must avoid newly reported cliff tile {:?}",
            hit_tile
        );
    }

    #[test]
    fn wide_ground_spans_do_not_swallow_narrow_belt_columns_and_vertical_shafts_stay_managed() {
        use super::{filter_bridgeable_ground_spans, narrow_belt_boxes};

        // Wide ground span (4601..=4614) overlapping belt column 4609 must be dropped so
        // gaps_to_open does not merge (4609,4609) into an unbridgeable span.
        let filtered = filter_bridgeable_ground_spans(
            vec![(3653, 4300), (4601, 4614), (4606, 4607), (4620, 4621)],
            &[(4609, 4609), (4673, 4673)],
            4,
            3653,
            4564,
        );
        // (4606, 4607) merged with (4609, 4609) has width 4 <= 4 so stays; wide spans are dropped.
        assert_eq!(filtered, vec![(4606, 4607), (4620, 4621)]);

        // A 4-wide ground span adjacent to belt column 4609 would merge to width 5 > 4 -> dropped.
        let filtered2 = filter_bridgeable_ground_spans(
            vec![(4605, 4608)],
            &[(4609, 4609)],
            4,
            3653,
            4564,
        );
        assert!(filtered2.is_empty());

        // Tall vertical belt shaft at x=4609 must stay in narrow_belt_boxes even when the same
        // corridor has a distant wide horizontal run at x=3559..3960 overlapping its y span.
        let boxes = vec![
            BoxI::new(3559, -184, 3960, -183),
            BoxI::new(4313, -540, 4610, -539),
            BoxI::new(4609, -539, 4610, -176),
            // 1-row stub right next to the horizontal run at y=-184: excluded.
            BoxI::new(3962, -184, 3964, -183),
        ];
        let narrow = narrow_belt_boxes(&boxes, 4);
        assert_eq!(narrow, vec![BoxI::new(4609, -539, 4610, -176)]);
    }

    #[test]
    fn cell_scan_groups_splits_long_span_routes_into_compact_buckets() {
        use super::{cell_scan_groups, HashSet, Tile};

        let compact: HashSet<Tile> = [(10, 20), (40, 50)].into_iter().collect();
        let groups = cell_scan_groups(&compact, 2).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, BoxI::new(8, 18, 43, 53));

        // Mirrors p18:s6-iron-plate:in_a spanning y=-217..86 (height 304 > SPAN_MAX).
        let long_span: HashSet<Tile> = [(1903, 86), (1903, 85), (2265, -217)].into_iter().collect();
        let groups = cell_scan_groups(&long_span, 2).unwrap();
        assert_eq!(groups.len(), 2);
        assert!(groups.iter().all(|(b, _)| b.width() <= 68 && b.height() <= 68));
        assert_eq!(groups.iter().map(|(_, ts)| ts.len()).sum::<usize>(), 3);

        // Over 256 distinct 64x64 buckets must still be refused.
        let huge: HashSet<Tile> = (0..257).map(|i| (i * 64, 0)).collect();
        assert!(cell_scan_groups(&huge, 2).is_none());

        // Large depot water fills (e.g. 13,109 tiles) split cleanly into <= FILL_MAX batches.
        let water: std::collections::BTreeMap<Tile, char> =
            (0..13_109).map(|i| ((i, 0), '~')).collect();
        let batches = super::split_water_batches(&water, 4000, 24_000).unwrap();
        assert_eq!(batches.len(), 4);
        assert!(batches.iter().all(|b| b.len() <= 4000));
        assert_eq!(batches.iter().map(|b| b.len()).sum::<usize>(), 13_109);
        assert!(super::split_water_batches(&water, 4000, 10_000).is_none());
    }

    #[test]
    fn water_prefill_spans_collects_module_band_water_and_skips_locked_cliffs_and_obstacles() {
        use super::water_prefill_spans;
        use crate::perception::scanner::Grid;

        let band = BoxI::new(100, -40, 120, -30);
        let w = band.width() as usize;
        let h = band.height() as usize;
        let mut cells = vec![b'.'; w * h];
        let mut set = |x: i64, y: i64, ch: u8| {
            cells[((y - band.y0) as usize) * w + (x - band.x0) as usize] = ch;
        };
        // Water at x=102..=104 (clean), x=108..=109 (x=108 has cliff 'X'), x=115..=116 (overlaps obstacle).
        for x in 102..=104 {
            set(x, -35, b'~');
        }
        set(108, -35, b'~');
        set(108, -32, b'X');
        set(109, -35, b'~');
        set(115, -35, b'~');
        set(116, -35, b'~');

        let mut grid = Grid::new(band.x0, band.y0, band.x1, band.y1);
        grid.cells = cells;
        let obstacles = [BoxI::new(114, -40, 118, -30)];
        let got = water_prefill_spans(&grid, &band, false, &obstacles, 100);
        assert_eq!(got, vec![(102, 104), (109, 109)]);
        // With cliffs allowed, x=108 joins 109.
        let got_cliffs = water_prefill_spans(&grid, &band, true, &obstacles, 100);
        assert_eq!(got_cliffs, vec![(102, 104), (108, 109)]);
    }

    #[test]
    fn terrain_lane_gaps_bridges_passive_gleba_egg_raft_with_underground_belt() {
        use super::terrain_lane_gaps_from;
        use crate::geometry::bus_layout::{BusManager, Diff};
        use crate::geometry::templates::base::{Entity, E};

        let data = crate::rules::gamedata::bundled_space_age();
        let mut supply = indexmap::IndexMap::new();
        supply.insert("iron-plate".to_string(), 10.0);
        let mut before = BusManager::create(
            400,
            0,
            &["iron-plate".to_string()],
            "fast-transport-belt",
            6,
            2,
            "small-electric-pole",
            &supply,
            data.clone(),
            true,
        )
        .unwrap();
        before.state.end_x = 420;
        let mut trial = BusManager::new(before.state.clone(), data);
        trial.state.end_x = 450;
        let y0 = trial.state.geom().lane_row(0);
        let pending = Diff {
            add: (421..=450)
                .map(|x| Entity::new("fast-transport-belt", x, y0, 1, 1, E).role("bus-lane"))
                .collect(),
            remove: vec![],
        };
        let conflicts = json!({
            "conflicts": [
                {"name": "fast-transport-belt", "x": 429.5, "y": y0 as f64 + 0.5, "reason": "foreign_entity", "what": "gleba-spawner"},
                {"name": "fast-transport-belt", "x": 430.5, "y": y0 as f64 + 0.5, "reason": "foreign_entity", "what": "gleba-spawner"},
                {"name": "fast-transport-belt", "x": 431.5, "y": y0 as f64 + 0.5, "reason": "foreign_entity", "what": "gleba-spawner"}
            ]
        });
        let gaps = terrain_lane_gaps_from(&before.state, &trial, &pending, &conflicts, 6, |_, _, _| Ok(vec![]))
            .unwrap();
        assert_eq!(gaps.get(&0), Some(&vec![(429, 431)]));
    }

    #[test]
    fn belt_lane_gaps_bridges_u_shaped_corridor_legs_and_adjacent_trunks_from_other_obstructions() {
        use super::{belt_lane_gaps_from, HashSet};

        let data = crate::rules::gamedata::bundled();
        let items = ["iron-plate".into(), "copper-plate".into()];
        let mut bus = BusManager::create(
            0,
            -244,
            &items,
            "transport-belt",
            6,
            4,
            "small-electric-pole",
            &Default::default(),
            data,
            true,
        )
        .unwrap();
        bus.state.end_x = 120;
        let y0 = bus.state.geom().lane_row(0);
        let y1 = bus.state.geom().lane_row(1);
        let pending = Diff {
            add: bus.bus_entities(&bus.state, true).unwrap(),
            remove: vec![],
        };
        // U-shaped corridor with two 1-wide vertical legs 60 tiles apart (x=22 and x=82)
        // plus a separate adjacent vertical leg at x=20 (merges with x=22 into [20, 22]).
        let u_corridor = CorridorLease {
            corridor_id: "cor:belt:u-shaped".into(),
            kind: "belt_trunk".into(),
            boxes: vec![
                BoxI::new(22, y1 - 20, 23, y1 + 20),
                BoxI::new(82, y1 - 20, 83, y1 + 20),
            ],
            metadata: Default::default(),
        };
        let adj_corridor = CorridorLease {
            corridor_id: "cor:belt:adj".into(),
            kind: "belt_trunk".into(),
            boxes: vec![BoxI::new(20, y1 - 20, 21, y1 + 20)],
            metadata: Default::default(),
        };
        // Horizontal run on y0 must still be refused.
        let horiz_corridor = CorridorLease {
            corridor_id: "cor:belt:horiz".into(),
            kind: "belt_trunk".into(),
            boxes: vec![BoxI::new(40, y0, 41, y0 + 1), BoxI::new(41, y0, 70, y0 + 1)],
            metadata: Default::default(),
        };
        let conflicts = json!({
            "conflicts": [],
            "other_obstructions": [
                {"name": "transport-belt", "x": 20.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "transport-belt"},
                {"name": "transport-belt", "x": 22.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "transport-belt"},
                {"name": "transport-belt", "x": 82.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "transport-belt"},
                {"name": "transport-belt", "x": 40.5, "y": y0 as f64 + 0.5, "reason": "ai_entity", "what": "transport-belt"}
            ]
        });
        let gaps = belt_lane_gaps_from(
            &bus.state,
            &bus,
            &pending,
            &conflicts,
            &[&u_corridor, &adj_corridor, &horiz_corridor],
            &HashSet::new(),
            4,
        );
        assert_eq!(
            gaps,
            std::collections::BTreeMap::from([(1, vec![(20, 22), (82, 82)])])
        );
    }

    #[test]
    fn belt_lane_gaps_bridges_narrow_vertical_belt_root_without_corridor_lease() {
        use super::{belt_lane_gaps_from, HashSet, Tile};
        let data = crate::rules::gamedata::bundled_space_age();
        let items = ["ice".into(), "iron-plate".into()];
        let mut bus = BusManager::create(0, 0, &items, "transport-belt", 8, 4,
            "small-electric-pole", &Default::default(), data, true).unwrap();
        bus.state.end_x = 120;
        let y1 = bus.state.geom().lane_row(1);
        let pending = Diff {
            add: bus.bus_entities(&bus.state, true).unwrap(),
            remove: vec![],
        };
        let x = 60i64;
        let conflicts = json!({
            "conflicts": [],
            "other_obstructions": [
                {"name": "transport-belt", "x": x as f64 + 0.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "transport-belt"}
            ]
        });
        let root: HashSet<Tile> = HashSet::from([
            (x, y1 - 1),
            (x, y1),
            (x, y1 + 1),
        ]);
        let gaps = belt_lane_gaps_from(
            &bus.state,
            &bus,
            &pending,
            &conflicts,
            &[],
            &root,
            4,
        );
        assert_eq!(
            gaps,
            std::collections::BTreeMap::from([(1, vec![(x, x)])]),
            "a narrow vertical fuel-root belt must get a 1-tile lane window"
        );
        // A wide or horizontal existing belt is not treated as a bridgeable column.
        let wide: HashSet<Tile> = HashSet::from([
            (x - 1, y1),
            (x, y1),
            (x + 1, y1),
            (x, y1 - 1),
            (x, y1 + 1),
        ]);
        assert!(belt_lane_gaps_from(
            &bus.state, &bus, &pending, &conflicts, &[], &wide, 4
        )
        .is_empty());
    }

    #[test]
    fn pipe_lane_gaps_bridges_aquilo_heat_pipes_on_bus_lanes_without_corridor_lease() {
        let data = crate::rules::gamedata::bundled_space_age();
        let items = ["ice".into()];
        let mut bus = BusManager::create(0, 0, &items, "express-transport-belt", 8, 4,
            "small-electric-pole", &Default::default(), data, true).unwrap();
        bus.state.aquilo_heat = true;
        bus.state.end_x = 40;
        let y0 = bus.state.geom().lane_row(0);
        let pending = Diff { add: bus.bus_entities(&bus.state, true).unwrap(), remove: vec![] };
        let conflicts = json!({
            "conflicts": [
                {"name": "express-transport-belt", "x": 15.5, "y": y0 as f64 + 0.5, "reason": "ai_entity", "what": "heat-pipe", "at": {"x": 15.5, "y": y0 as f64 + 0.5}}
            ]
        });
        assert_eq!(
            pipe_lane_gaps_from(&bus, &pending, &conflicts, &[]),
            std::collections::BTreeMap::from([(0, vec![(15, 15)])])
        );
        bus.state.aquilo_heat = false;
        assert!(pipe_lane_gaps_from(&bus, &pending, &conflicts, &[]).is_empty());
    }
}

#[cfg(test)]
mod cliff_span_tests {
    use super::cliff_spans;
    use crate::core::BoxI;
    use crate::perception::scanner::Grid;

    #[test]
    fn cliffs_in_the_module_rows_become_column_spans() {
        let mut grid = Grid::new(0, 0, 20, 6);
        grid.cells.fill(b'.');
        let mut cliff = |x: i64, y: i64| grid.cells[(y * 20 + x) as usize] = b'X';
        cliff(3, 1);
        cliff(4, 4);
        cliff(5, 2);
        cliff(12, 5);
        cliff(19, 0);
        let spans: Vec<_> = cliff_spans(&grid, BoxI::new(0, 0, 20, 6)).into_iter().map(|s| s.columns).collect();
        assert_eq!(spans, vec![(3, 6), (12, 13), (19, 20)]);
        // Rows outside the module depth do not count.
        let shallow: Vec<_> = cliff_spans(&grid, BoxI::new(0, 0, 20, 2)).into_iter().map(|s| s.columns).collect();
        assert_eq!(shallow, vec![(3, 4), (19, 20)]);
    }
}
