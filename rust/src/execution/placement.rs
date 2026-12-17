use super::district;
use crate::core::{BoxI, Error, Json, JsonExt, Result, Tile};
use crate::geometry::{
    bus_layout::{layout_diff, BusManager, Diff},
    templates::{
        base::{add, add1, make, Entity, Layout, Port, E, N, S, W},
        production,
    },
};
use crate::logistics::{base::{entlikes, Box4}, mining::Supplier, LogisticsContext};
use crate::perception::scanner::{is_free_ch, Grid};
use crate::rules::GameData;
use crate::world::{ledgers::entities_to_asset_records, Plan, PlanStep, WorldTransaction};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BinaryHeap, HashMap, HashSet};

pub(super) const MAX_SLOT_OFFSET: i64 = district::MAX_DETOUR;
const MAX_BLOCKED_LANE_RETRIES: usize = 16;

fn can_fill_surface_water(ctx: &LogisticsContext, surface: &str) -> bool {
    let profile = crate::rules::surface_ctx::planet_profile(surface);
    let tech = ctx.tech();
    profile
        .fill_tile
        .as_deref()
        .is_some_and(|item| tech.recipe_enabled(item))
        && profile
            .overlay_tile
            .as_deref()
            .is_none_or(|item| tech.recipe_enabled(item))
}

fn has_bus_trunk_water_conflict(pending: &Diff, conflicts: &Json) -> bool {
    conflicts.list_of("conflicts").iter().any(|row| {
        matches!(row["reason"].as_str(), Some("meltable" | "water"))
            && row["x"]
                .as_f64()
                .zip(row["y"].as_f64())
                .is_some_and(|(rx, ry)| {
                    let tile = (rx.floor() as i64, ry.floor() as i64);
                    pending.add.iter().any(|e| {
                        matches!(e.role.as_str(), "bus-lane" | "bus-tap" | "bus-feed")
                            && e.tile() == tile
                            && row["name"] == e.name
                    })
                })
    })
}

/// Unallocated bus lane indices whose row is occupied at or east of `slot_x` by a horizontal
/// non-bus transport corridor wider than a single underground span (>= 5 tiles). Skipping these
/// rows prevents a newly created output lane from colliding with (or silently merging onto) an
/// existing mining belt or pipe trunk running longitudinally along that row.
fn corridor_blocked_new_lanes(
    st: &crate::geometry::bus_layout::BusState,
    corridors: &[BoxI],
    slot_x: i64,
) -> HashSet<i64> {
    if corridors.is_empty() {
        return HashSet::new();
    }
    let geom = st.geom();
    let min_x1 = slot_x.saturating_sub(crate::geometry::bus_layout::SEARCH_SPAN + 8);
    let existing: HashSet<i64> = st.lanes.iter().map(|l| l.index).collect();
    let limit = st.rows() + 64;
    let group = crate::geometry::templates::bus_tap::GROUP;
    let mut blocked = HashSet::new();
    for k in 0..limit {
        let y = geom.lane_row(k);
        if corridors
            .iter()
            .any(|b| b.width() >= 5 && b.x1 > min_x1 && b.y0 - 1 <= y && y < b.y1 + 1)
        {
            // Both `feed_structure` and `tap_structure` run surface belts across lower rows
            // within the same 4-lane group, while higher groups jump underground across the
            // entire blocked group. Skip the remaining unallocated lanes in this group.
            let group_end = (k.div_euclid(group) + 1) * group;
            for rem in k..group_end {
                if !existing.contains(&rem) {
                    blocked.insert(rem);
                }
            }
        }
    }
    blocked
}

fn scan_locked_cliff_tiles(
    ctx: &LogisticsContext,
    st: &crate::geometry::bus_layout::BusState,
    holes: &[i64],
    width: i64,
) -> HashSet<Tile> {
    if holes.is_empty() || ctx.tech().recipe_enabled("cliff-explosives") {
        return HashSet::new();
    }
    let pad = crate::geometry::bus_layout::SEARCH_SPAN + 12;
    let mut intervals: Vec<(i64, i64)> = holes.iter().map(|&h| (h - pad, h + width + pad)).collect();
    intervals.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (a, b) in intervals {
        if let Some(last) = merged.last_mut() {
            if a <= last.1 + 16 {
                last.1 = last.1.max(b);
                continue;
            }
        }
        merged.push((a, b));
    }
    let geom = st.geom();
    let y0 = geom.north_edge(st.rows().max(1)) - 2;
    let y1 = geom.slot_y() + 2;
    let mut blocked = HashSet::new();
    for (x0, x1) in merged {
        let Ok(grid) = ctx.scan_grid(x0, y0, x1, y1) else {
            continue;
        };
        for y in y0..y1 {
            for x in x0..x1 {
                if grid.at_char((x, y)) == 'X' {
                    for dy in -1..=1 {
                        for dx in -1..=1 {
                            blocked.insert((x + dx, y + dy));
                        }
                    }
                }
            }
        }
    }
    blocked
}

fn record_cliff_conflict_tiles(conflicts: &Json, blocked: &mut HashSet<Tile>) -> bool {
    let before = blocked.len();
    for row in conflicts.list_of("conflicts") {
        if row["reason"].as_str() != Some("cliff") {
            continue;
        }
        if let (Some(rx), Some(ry)) = (row["x"].as_f64(), row["y"].as_f64()) {
            let (tx, ty) = (rx.floor() as i64, ry.floor() as i64);
            for dy in -1..=1 {
                for dx in -1..=1 {
                    blocked.insert((tx + dx, ty + dy));
                }
            }
        }
        if let (Some(ax), Some(ay)) = (row["at"]["x"].as_f64(), row["at"]["y"].as_f64()) {
            let (tx, ty) = (ax.floor() as i64, ay.floor() as i64);
            for dy in -2..=2 {
                for dx in -2..=2 {
                    blocked.insert((tx + dx, ty + dy));
                }
            }
        }
    }
    blocked.len() > before
}

/// Partition exact Factorio-reported locked cliff tiles into `bus-lane`/`bus-lane-detour` tiles
/// (handled by `repair_bus_lane_terrain`) and non-lane tiles (`bus-tap`, `bus-feed`, corridor
/// routes), interpolating the 1-tile odd gap between adjacent even tap hits on the same cliff row.
/// Returns true iff at least one new non-lane cliff tile above `slot_y` was recorded.
fn collect_locked_cliff_tiles(
    pending: &Diff,
    conflicts: &Json,
    slot_y: i64,
    lane_cliffs: &mut HashSet<Tile>,
    slot_cliffs: &mut HashSet<Tile>,
) -> bool {
    let mut raw: Vec<Tile> = Vec::new();
    if let Some(arr) = conflicts.get("cliff_tiles").and_then(Json::as_array) {
        for pt in arr {
            if let (Some(x), Some(y)) = (
                pt.get(0).and_then(Json::as_i64),
                pt.get(1).and_then(Json::as_i64),
            ) {
                raw.push((x, y));
            }
        }
    }
    for row in conflicts.list_of("conflicts") {
        if row["reason"].as_str() == Some("cliff") {
            if let (Some(rx), Some(ry)) = (row["x"].as_f64(), row["y"].as_f64()) {
                raw.push((rx.floor() as i64, ry.floor() as i64));
            }
        }
    }
    if raw.is_empty() {
        return false;
    }
    let lane_tiles: HashSet<Tile> = pending
        .add
        .iter()
        .filter(|e| matches!(e.role.as_str(), "bus-lane" | "bus-lane-detour"))
        .flat_map(Entity::tiles)
        .collect();
    let mut non_lane_batch: HashSet<Tile> = HashSet::new();
    let mut added_above_slot = false;
    for tile in raw {
        if lane_tiles.contains(&tile) {
            lane_cliffs.insert(tile);
        } else {
            non_lane_batch.insert(tile);
            if slot_cliffs.insert(tile) && tile.1 < slot_y {
                added_above_slot = true;
            }
        }
    }
    for &(tx, ty) in &non_lane_batch {
        if non_lane_batch.contains(&(tx + 2, ty)) {
            if slot_cliffs.insert((tx + 1, ty)) && ty < slot_y {
                added_above_slot = true;
            }
        }
    }
    added_above_slot
}

fn next_corridor_clear_x(
    standing_corridors: &[BoxI],
    min_x: i64,
    mod_width: i64,
) -> i64 {
    const CORRIDOR_PAD: i64 = 4;
    let mut x = min_x;
    loop {
        let hit_x1 = standing_corridors
            .iter()
            .filter(|b| x < b.x1 + CORRIDOR_PAD && b.x0 - CORRIDOR_PAD < x + mod_width)
            .map(|b| b.x1 + CORRIDOR_PAD)
            .max();
        match hit_x1 {
            Some(nx) if nx > x => x = nx,
            _ => return x,
        }
    }
}

fn extend_slot_cliff_scan(
    ctx: &LogisticsContext,
    st: &crate::geometry::bus_layout::BusState,
    slot_x: i64,
    mod_width: i64,
    scanned_x1: &mut i64,
    blocked: &mut HashSet<Tile>,
) {
    let need_x1 = slot_x + mod_width + crate::geometry::bus_layout::SEARCH_SPAN + 8;
    if need_x1 <= *scanned_x1 || ctx.tech().recipe_enabled("cliff-explosives") {
        return;
    }
    let x0 = (slot_x - crate::geometry::bus_layout::SEARCH_SPAN - 8).max(*scanned_x1);
    let x1 = (slot_x + mod_width + 256).max(need_x1);
    if x1 <= x0 || x1 - x0 > 512 {
        return;
    }
    let geom = st.geom();
    let y0 = geom.north_edge(st.rows().max(1)) - 2;
    let y1 = geom.slot_y();
    if y1 <= y0 {
        return;
    }
    if let Ok(grid) = ctx.scan_grid(x0, y0, x1, y1) {
        for y in y0..y1 {
            for x in x0..x1 {
                if grid.at_char((x, y)) == 'X' {
                    blocked.insert((x, y));
                }
            }
        }
        *scanned_x1 = x1;
    }
}

fn has_unbridgeable_west_bus_cliff(pending: &Diff, conflicts: &Json, module_x: i64) -> bool {
    conflicts.list_of("conflicts").iter().any(|row| {
        row["reason"].as_str() == Some("cliff")
            && row["x"]
                .as_f64()
                .zip(row["y"].as_f64())
                .is_some_and(|(rx, ry)| {
                    let tile = (rx.floor() as i64, ry.floor() as i64);
                    tile.0 < module_x - 2
                        && pending
                            .add
                            .iter()
                            .any(|e| e.role == "bus-lane" && e.tile() == tile && row["name"] == e.name)
                })
    })
}

fn lab_hole_candidates(st: &crate::geometry::bus_layout::BusState, width: i64) -> Vec<i64> {
    let mut spans: Vec<(i64, i64)> = st.modules.iter().map(|m| (m.x, m.x + m.width)).collect();
    spans.sort_unstable();
    let gap = st.slot_gap.min(3);
    let mut out = Vec::new();
    let mut start = st.x0 + 4;
    for &(a, b) in &spans {
        let max_x = a - width - gap;
        if start <= max_x {
            let mut x = start;
            while x <= max_x {
                let clear = !st
                    .reserved
                    .iter()
                    .any(|(r0, r1)| x < r1 + gap && r0 - gap < x + width);
                if clear {
                    out.push(x);
                }
                if x == max_x {
                    break;
                }
                x = (x + 4).min(max_x);
            }
        }
        start = start.max(b + gap);
    }
    out
}

fn blocked_trimmed_extension_lanes(
    before: &crate::geometry::bus_layout::BusState,
    pending: &Diff,
    conflicts: &Json,
    avoid_water: bool,
) -> Vec<i64> {
    let geom = before.geom();
    let mut blocked = std::collections::BTreeSet::new();
    for row in conflicts
        .list_of("conflicts")
        .iter()
        .chain(conflicts.list_of("other_obstructions"))
    {
        let blocked_reason = match row["reason"].as_str() {
            Some("ai_entity" | "cliff") => true,
            Some("water" | "meltable") => avoid_water,
            _ => false,
        };
        if !blocked_reason {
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
        let Some(lane) = before.lanes.iter().find(|ln| geom.lane_row(ln.index) == y) else {
            continue;
        };
        if before.trimmed(lane) && x > before.key_end(lane) {
            blocked.insert(lane.index);
        }
    }
    blocked.into_iter().collect()
}

fn blocked_to_end_extension_caps(
    before: &crate::geometry::bus_layout::BusState,
    trial: &crate::geometry::bus_layout::BusState,
    pending: &Diff,
    conflicts: &Json,
    avoid_water: bool,
) -> std::collections::BTreeMap<i64, i64> {
    let geom = before.geom();
    let mut min_hit: std::collections::BTreeMap<i64, i64> = std::collections::BTreeMap::new();
    for row in conflicts
        .list_of("conflicts")
        .iter()
        .chain(conflicts.list_of("other_obstructions"))
    {
        let blocked_reason = match row["reason"].as_str() {
            Some("cliff") => true,
            Some("water" | "meltable") => avoid_water,
            _ => false,
        };
        if !blocked_reason {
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
        let Some(lane) = before.lanes.iter().find(|ln| geom.lane_row(ln.index) == y) else {
            continue;
        };
        if before.trimmed(lane) || x <= before.key_end(lane) {
            continue;
        }
        // Only cap `to_end` lanes that the new module did not tap or feed.
        let before_taps = before.taps.iter().filter(|t| t.lane == lane.index).count();
        let trial_taps = trial.taps.iter().filter(|t| t.lane == lane.index).count();
        let before_feeds = before.feeds.iter().filter(|f| f.lane == lane.index).count();
        let trial_feeds = trial.feeds.iter().filter(|f| f.lane == lane.index).count();
        if trial_taps > before_taps || trial_feeds > before_feeds {
            continue;
        }
        min_hit
            .entry(lane.index)
            .and_modify(|prev| *prev = (*prev).min(x))
            .or_insert(x);
    }
    let mut caps = std::collections::BTreeMap::new();
    for (idx, hit_x) in min_hit {
        if let Some(lane) = before.lanes.iter().find(|ln| ln.index == idx) {
            let cap = (hit_x - 1).min(before.key_end(lane)).max(lane.fc);
            if before.lane_caps.get(&idx).copied() != Some(cap) {
                caps.insert(idx, cap);
            }
        }
    }
    caps
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Proposal {
    pub step: PlanStep,
    pub delta: WorldTransaction,
    pub request: Json,
}

pub(crate) fn propose(
    ctx: &LogisticsContext,
    plan: &Plan,
    step: &PlanStep,
    label: &str,
    mode: &str,
) -> Result<Proposal> {
    if step.kind == "robonet" {
        return propose_depot_link(ctx, step, label, mode);
    }
    if matches!(step.kind.as_str(), "upgrade" | "modules") {
        return super::evolution::placement(ctx, step, label, mode);
    }
    if step.kind == "retrofit_meter" {
        return super::meters::placement(ctx, step, label, mode);
    }
    if step.kind == "retrofit_additive" {
        return super::retrofits::placement(ctx, step, label, mode);
    }
    if step.kind == "demolish_module" {
        return super::demolish::placement(ctx, step, label, mode);
    }
    if matches!(step.kind.as_str(), "chemical_manifold" | "chemical_raw") {
        if mode == "ghost" {
            return Err(Error::Command("化工总管需要实体施工，不能用虚影确认管网".into()));
        }
        let surface = ctx.surface();
        let mut extra_blocked = crate::geometry::routers::belt_router::FxSet::default();
        let mut chosen = None;
        let mut last_preflight = None;
        for _attempt in 0..5 {
            let mut staged = step.clone();
            let mut placement = Diff {
                add: super::chemical_manifold::prepare_avoiding(ctx, plan, &mut staged, mode, &extra_blocked)?,
                remove: vec![],
            };
            let mut spec = request(ctx, &placement, &surface, label, mode);
            let mut preflight = ctx.bridge().call("check_placement", spec.clone())?;
            if mode == "instant" && preflight["preflight"]["exists"] == 0
                && preflight.list_of("conflicts").iter().all(|row| row["name"] != "offshore-pump")
                && super::terrain::fill_blocking_water(ctx, label, &mut preflight, &mut placement, false)?
            {
                spec = request(ctx, &placement, &surface, label, mode);
                preflight = ctx.bridge().call("check_placement", spec.clone())?;
            }
            if preflight["preflight"]["conflict"] == 0 && preflight["preflight"]["exists"] == 0 {
                chosen = Some((staged, placement, spec));
                break;
            }
            let before = extra_blocked.len();
            if let Some(arr) = preflight.get("cliff_tiles").and_then(Json::as_array) {
                for pt in arr {
                    if let (Some(x), Some(y)) = (
                        pt.get(0).and_then(Json::as_i64),
                        pt.get(1).and_then(Json::as_i64),
                    ) {
                        extra_blocked.insert((x, y));
                    }
                }
            }
            for row in preflight.list_of("conflicts") {
                if row["reason"].as_str() == Some("cliff") {
                    if let Some((x, y)) = row["x"].as_f64().zip(row["y"].as_f64()) {
                        extra_blocked.insert((x.floor() as i64, y.floor() as i64));
                    }
                }
            }
            last_preflight = Some(preflight);
            if extra_blocked.len() == before {
                break;
            }
        }
        let (staged, placement, spec) = match chosen {
            Some(found) => found,
            None => {
                let preflight = last_preflight.unwrap_or_else(|| json!({}));
                return Err(Error::Command(format!("无法建造独立化工总管：{preflight}")));
            }
        };
        let mut delta = WorldTransaction::new(label);
        delta.upsert_assets = entities_to_asset_records(
            &entlikes(&placement.add), "ai", &ctx.active_district_id(), label, label, false);
        return Ok(Proposal { step: staged, delta, request: spec });
    }
    let data = ctx.data();
    let surface = ctx.surface();
    let id = ctx.active_district_id();
    let mut next = step.clone();
    let mut delta = WorldTransaction::new(label);
    let mut mgr = if let Some(state) = ctx.bus_state(None) {
        Some(BusManager::new(state, data.clone()))
    } else {
        None
    };
    let placement = match step.kind.as_str() {
        "external_lane" => {
            let bm = mgr
                .as_mut()
                .ok_or_else(|| Error::Command("请先初始化总线".into()))?;
            let item = step.params.get("item").and_then(Json::as_str)
                .ok_or_else(|| Error::Value("外部送料步骤缺少 item".into()))?;
            let before = bm.full_layout()?;
            bm.add_lane(
                item,
                step.params
                    .get("rate")
                    .and_then(Json::as_f64)
                    .unwrap_or(step.rate),
            )?;
            let after = bm.full_layout()?;
            district::bus_delta(ctx, bm, district::lease(ctx, bm, Some(&after))?, &mut delta)?;
            layout_diff(&before, &after)
        }
        "landing_export" => {
            let bm = mgr
                .as_mut()
                .ok_or_else(|| Error::Command("着陆台升级需要已有总线".into()))?;
            let module_id = step.params.get("module_id").and_then(Json::as_str)
                .ok_or_else(|| Error::Value("着陆台升级步骤缺少 module_id".into()))?;
            let item = step.params.get("item").and_then(Json::as_str)
                .ok_or_else(|| Error::Value("着陆台升级步骤缺少 item".into()))?;
            let rate = step.params.get("rate").and_then(Json::as_f64).unwrap_or(0.5);
            let inserter = step.params.get("inserter").and_then(Json::as_str).unwrap_or("inserter");
            let pole = step.params.get("pole").and_then(Json::as_str).unwrap_or(&bm.state.pole);
            let mut trial = BusManager::new(bm.state.clone(), data.clone());
            let added = trial.add_landing_export(module_id, item, rate, inserter, pole)?;
            let mut diff = added.diff;
            if !diff.add.is_empty() || !diff.remove.is_empty() {
                let mut checked = preflight(ctx, &mut diff, &surface, label, mode)?;
                if mode == "instant" {
                    let mut cliffs_left = 4;
                    while let Some(conflicts) = &checked {
                        if cliffs_left == 0 || !super::terrain::clear_blocking_cliffs(ctx, label, conflicts)? {
                            break;
                        }
                        cliffs_left -= 1;
                        checked = preflight(ctx, &mut diff, &surface, label, mode)?;
                    }
                    if let Some(conflicts) = &mut checked {
                        if super::terrain::fill_blocking_water(ctx, label, conflicts, &mut diff, true)? {
                            checked = preflight(ctx, &mut diff, &surface, label, mode)?;
                        }
                    }
                }
                if let Some(conflicts) = checked {
                    return Err(Error::Command(format!(
                        "着陆台 {module_id} 增补 {item} 卸货口预检冲突：{conflicts}"
                    )));
                }
            }
            next.module_id = Some(module_id.into());
            district::bus_delta(ctx, &trial, district::lease(ctx, &trial, None)?, &mut delta)?;
            diff
        }
        kind if super::power::is_generator_step(kind) || kind == "steam_source" =>
            place_power(ctx, plan, step, &mut next, label, mode, &mut delta)?,
        "head_smelting" => {
            let mut lay=production::layout("smelting",&json!(step.params),&data)?;
            for port in &mut lay.ports { port.external=true; }
            let bus = mgr.as_mut().ok_or_else(|| Error::Command("车道头冶炼需要已有总线".into()))?;
            let near = (bus.state.x0 as f64-36.0,bus.state.geom().slot_y() as f64+12.0);
            let build_mode=crate::core::BuildMode::parse(mode).ok_or_else(|| Error::Value("施工模式无效".into()))?;
            let placed=super::bootstrap::clear_site_mode(ctx,&lay,near,44,build_mode)?;
            let (x,y,_,_)=placed.bbox();
            let (lx,ly,_,_)=lay.bbox();
            let key=format!("{}:{}",plan.id,step.id);
            let placed=bus.add_detached(&lay,&key,"smelting",x-lx,y-ly,&[])?;
            let mut diff = placed.diff;
            if let Some(conflicts) = preflight(ctx, &mut diff, &surface, label, mode)? {
                return Err(Error::Command(format!("车道头冶炼预检冲突 {conflicts}")));
            }
            next.module_id=Some(placed.module.id);
            collect_ports(&mut next,&placed.module.ports,&placed.module.entities,ctx);
            let state=district::lease(ctx,bus,None)?;
            district::bus_delta(ctx,bus,state,&mut delta)?;
            diff
        }
        "sa_ag_farm" if step.params.get("_field_outpost") == Some(&json!(true)) => {
            place_gleba_farm(ctx, step, &mut next, label, mode)?
        }
        "detached_factory" => {
            let mut layout = Layout::with_entities(serde_json::from_value(step.params["entities"].clone())?);
            if let Some(ports) = step.params.get("_relative_ports") {
                layout.ports = serde_json::from_value(ports.clone())?;
            }
            let near = ctx.perception.agent_center(Some(&surface), (0.0, 0.0));
            let mode = crate::core::BuildMode::parse(mode).ok_or_else(|| Error::Command("施工模式无效".into()))?;
            let placed = super::bootstrap::clear_site_mode(ctx, &layout, near, 80, mode)?;
            collect_ports(&mut next, &placed.ports, &placed.entities, ctx);
            let (x, y, _, _) = placed.bbox();
            next.params.insert("_at".into(), json!([x,y]));
            Diff { add: placed.entities, remove: vec![] }
        }
        "belt_link" => route_belt_link(ctx, plan, step, label, mode)?,
        "pad_unloader" => place_pad_unloader(ctx, step, &mut next, label, mode)?,
        "rock_unloader" => place_rock_unloader(ctx, step, &mut next, label, mode)?,
        "rail_tank" => {
            let bus = mgr.as_mut().ok_or_else(|| Error::Command("请先初始化总线".into()))?;
            let layout = production::layout(&step.kind, &json!(step.params), &data)?;
            let (x, y) = (bus.state.x0, bus.state.b + 28);
            let grid = ctx.scan_grid(x - 48, y, x + 98, y + 50)?;
            let (_, banned) = ctx.zones()?;
            let (width, height) = layout.size();
            let mut sites = Vec::new();
            for dx in (-48..=96-width).step_by(4) {
                for dy in (0..=48-height).step_by(4) {
                    sites.push((dx * dx + dy * dy, (x + dx, y + dy)));
                }
            }
            sites.sort_unstable();
            let id = format!("{}:{}", plan.id, step.id);
            let mut proposal = None;
            let mut last_error = None;
            let poles: Vec<_> = bus.full_layout()?.entities.into_iter()
                .filter(|e| data.poles.contains_key(&e.name)).collect();
            for (_, at) in sites {
                let moved = layout.moved(at.0, at.1);
                let occupied: HashSet<_> = moved.entities.iter().flat_map(Entity::tiles)
                    .chain(moved.ports.iter().map(|port| port.outside()))
                    .collect();
                if occupied.iter().any(|&tile| !crate::perception::scanner::is_site_free_ch(grid.at(tile))
                    || crate::logistics::base::is_tile_in_boxes(tile, &banned)) {
                    continue;
                }
                let mut wires = Vec::new();
                if let Some(pole) = moved.entities.iter().find(|e| data.poles.contains_key(&e.name)) {
                    if let Some(nearest) = poles.iter().min_by_key(|e|
                        (e.x - pole.x).pow(2) + (e.y - pole.y).pow(2)) {
                        let wire = data.poles[&nearest.name].wire_distance;
                        match ctx.pole_line(nearest.tile(), pole.tile(), &pole.name, Some(&occupied), 24, Some(wire)) {
                            Ok(line) => wires = line,
                            Err(error) => {
                                last_error = Some(error.to_string());
                                continue;
                            }
                        }
                    }
                }
                let mut trial = BusManager::new(bus.state.clone(), data.clone());
                let result = match trial.add_detached(&layout, &id, "fluid_tank", at.0, at.1, &wires) {
                    Ok(result) => result,
                    Err(error) => {
                        last_error = Some(error.to_string());
                        continue;
                    }
                };
                let mut diff = result.diff;
                match preflight(ctx, &mut diff, &surface, label, mode)? {
                    None => {
                        collect_ports(&mut next, &result.module.ports, &result.module.entities, ctx);
                        next.module_id = Some(result.module.id);
                        district::bus_delta(ctx, &trial, district::lease(ctx, &trial, None)?, &mut delta)?;
                        proposal = Some(diff);
                        break;
                    }
                    Some(conflict) => last_error = Some(conflict.to_string()),
                }
            }
            proposal.ok_or_else(|| Error::Command(format!(
                "总线外找不到流体接收罐的施工空位：{}",
                last_error.unwrap_or_else(|| "候选地块被占用或不可建造".into())
            )))?
        }
        "defense" | "standalone" => {
            let layout = Layout::with_entities(serde_json::from_value(step.params["entities"].clone())?);
            let banned = ctx.zones()?.1;
            if layout.entities.iter().any(|e| e.tiles().any(|t| crate::logistics::base::is_tile_in_boxes(t, &banned))) {
                return Err(Error::Command("施工实体进入 [NO_AI] 禁建区".into()));
            }
            Diff { add: layout.entities, remove: vec![] }
        }
        _ => {
            if step.kind == "landing" {
                let pads = ctx.bridge().call("landing_pads", json!({"surface":surface}))?;
                if !pads.list_of("pads").is_empty() {
                    return Err(Error::Command("此星球已有货运着陆台，未执行新着陆台施工".into()));
                }
            }
            let mut layout = production::layout(&step.kind, &json!(step.params), &data)?;
            translate_refs(&mut layout, plan, step);
            let supply = plan.steps.iter().find(|s| {
                (s.kind == "mining" && s.params.get("for").and_then(Json::as_str) == Some(step.id.as_str()))
                    || (s.kind == "belt_link" && s.params.get("to").and_then(Json::as_str) == Some(step.id.as_str()))
            });
            let bm = mgr
                .as_mut()
                .ok_or_else(|| Error::Command("请先初始化总线".into()))?;
            if step.kind == "depot" && step.params.get("mall") != Some(&json!(true)) {
                adjust_shared_depot_robot_gate(&mut layout, &bm.state);
            }
            if crate::rules::surface_ctx::canonical_planet(&surface) == "aquilo"
                && bm.state.lanes.is_empty()
                && bm.state.modules.is_empty()
            {
                bm.state.aquilo_heat = true;
                bm.state.corridor = bm.state.corridor.max(8);
            }
            let pristine_state = (step.kind == "byproduct_buffer").then(|| bm.state.clone());
            let mut last: Option<(i64, Json)> = None;
            let mut chosen = None;
            let mut repaired = 0;
            let mut blocked_lanes: HashSet<i64> = HashSet::new();
            let (mod_width, mod_depth) = layout.size();
            let slot_y = bm.state.geom().slot_y();
            let (horizontal_corridors, standing_corridors): (Vec<BoxI>, Vec<BoxI>) =
                district::store(ctx)?.with_snapshot(Some(&surface), |snap| {
                    let mut horiz = Vec::new();
                    let mut standing = Vec::new();
                    for c in snap.spatial.corridors.values() {
                        let is_standing = super::district::is_managed_belt(c)
                            || super::district::is_managed_pipe(c, &id);
                        for &b in &c.boxes {
                            if b.width() >= 5 && b.y0 < bm.state.b {
                                horiz.push(b);
                            }
                            if is_standing && b.y0 < slot_y + mod_depth && slot_y < b.y1 {
                                standing.push(b);
                            }
                        }
                    }
                    (horiz, standing)
                })?;
            let mut max_corridor_skip_x1: Option<i64> = None;
            let mut lane_avoid_retries: usize = 0;
            let mut original_bus = None;
            let mut cliff_clearances_left = 4;
            let mut filled_water = false;
            let mut early_water_filled = false;
            let mut early_water_tries: u8 = 0;
            let mut surveyed_depot_water = false;
            let mut offset = 0;
            let mut nest_slots = Vec::new();
            let mut last_nest = None;
            let mut last_bus_err: Option<Error> = None;
            let mut beyond_trunks = None;
            let mut trunk_retries = 0;
            // Slots freed between modules (e.g. by demolish_module) are tried first; one
            // that does not work out is skipped, and placement continues east as before.
            let mut holes = if matches!(step.kind.as_str(), "lab_chain" | "sa_biolab") {
                let norm = crate::geometry::bus_layout::normalize(&layout);
                let mut h = lab_hole_candidates(&bm.state, norm.size().0);
                // Prune holes strictly upstream of any required input lane's earliest start column
                // so cliff scans and slot trials never inspect unreachable western gaps on long buses.
                let min_x = norm
                    .ports
                    .iter()
                    .filter(|p| p.kind == "in" && !p.external && p.items.len() == 1)
                    .filter_map(|p| {
                        let min_lo = bm
                            .state
                            .lanes_of(&p.items[0], None)
                            .into_iter()
                            .map(|li| {
                                let ln = &bm.state.lanes[li];
                                if ln.from_west { ln.fc + 1 } else { ln.fc + 2 }
                            })
                            .min()?;
                        Some(min_lo - p.x + 1 - (crate::geometry::bus_layout::SEARCH_SPAN + 8))
                    })
                    .max();
                if let Some(mx) = min_x {
                    h.retain(|&x| x >= mx);
                }
                h
            } else {
                bm.free_slots(&bm.state, layout.size().0)
            };
            let mut blocked_cliff_tiles: HashSet<Tile> = if matches!(step.kind.as_str(), "lab_chain" | "sa_biolab") && !holes.is_empty() {
                scan_locked_cliff_tiles(ctx, &bm.state, &holes, layout.size().0)
            } else {
                HashSet::new()
            };
            let mut slot_blocked_cliff_tiles: HashSet<Tile> = HashSet::new();
            let mut bus_lane_cliff_tiles: HashSet<Tile> = HashSet::new();
            let mut scanned_cliff_x1: i64 = i64::MIN;
            let mut slot_cliff_retries = 0usize;
            let mut hole_cliff_retries = 0usize;
            holes.reverse();
            loop {
                crate::core::taskctl::checkpoint()?;
                let hole = holes.pop();
                let (x, beyond_trunk) = match hole {
                    Some(x) => (x, false),
                    None if offset <= MAX_SLOT_OFFSET => {
                        let (width, depth) = layout.size();
                        let first = bm.next_slot_x(&bm.state, width);
                        if offset == 0 {
                            if matches!(step.kind.as_str(), "lab_chain" | "sa_biolab") {
                                if let Err(reason) = district::room_east(ctx, &id, &bm.state, &[width], depth)? {
                                    return Err(Error::Named("PlacementError".into(),
                                        format!("工业区 {id} 无法扩建实验室：{reason}")));
                                }
                            }
                            nest_slots = super::terrain::nest_blocked_slots(
                                ctx, &bm.state, first, width, depth, MAX_SLOT_OFFSET + 1,
                            );
                        }
                        offset += 1;
                        if let Some(reason) = &nest_slots[(offset - 1) as usize] {
                            last_nest = Some(reason.clone());
                            if offset > MAX_SLOT_OFFSET && trunk_retries < 4 {
                                if let Some((x, conflicts)) = &last {
                                    beyond_trunks = super::terrain::slot_after_belt_trunks(ctx, *x, conflicts);
                                }
                            }
                            continue;
                        }
                        let cand_x = first + offset - 1;
                        if !standing_corridors.is_empty() {
                            const CORRIDOR_PAD: i64 = 4;
                            let hit_x1 = standing_corridors
                                .iter()
                                .filter(|b| {
                                    b.x1 > first
                                        && cand_x < b.x1 + CORRIDOR_PAD
                                        && b.x0 - CORRIDOR_PAD < cand_x + mod_width
                                })
                                .map(|b| b.x1 + CORRIDOR_PAD)
                                .max();
                            if let Some(bx1) = hit_x1 {
                                max_corridor_skip_x1 =
                                    Some(max_corridor_skip_x1.map_or(bx1, |m| m.max(bx1)));
                                if offset > MAX_SLOT_OFFSET
                                    && trunk_retries < 4
                                    && beyond_trunks.is_none()
                                {
                                    if let Some((lx, conflicts)) = &last {
                                        beyond_trunks = super::terrain::slot_after_belt_trunks(
                                            ctx, *lx, conflicts,
                                        );
                                    }
                                    if beyond_trunks.is_none() {
                                        if let Some(nx) = max_corridor_skip_x1.filter(|&nx| {
                                            nx > first + MAX_SLOT_OFFSET
                                                && nx - first
                                                    <= crate::geometry::terrain_math::LOOK_MAX
                                        }) {
                                            beyond_trunks = Some(nx);
                                        }
                                    }
                                }
                                continue;
                            }
                        }
                        (cand_x, false)
                    }
                    None => match beyond_trunks.take() {
                        Some(x) => {
                            trunk_retries += 1;
                            let (width, depth) = layout.size();
                            if let Some(reason) = super::terrain::nests_near(ctx, &bm.state, x, x + width, depth)? {
                                last_nest = Some(reason);
                                continue;
                            }
                            (x, true)
                        }
                        None => break,
                    },
                };
                let mut trial = BusManager::new(bm.state.clone(), data.clone());
                let key = format!("{}:{}", plan.id, step.id);
                if hole.is_none() && !slot_blocked_cliff_tiles.is_empty() {
                    extend_slot_cliff_scan(
                        ctx,
                        &bm.state,
                        x,
                        mod_width,
                        &mut scanned_cliff_x1,
                        &mut slot_blocked_cliff_tiles,
                    );
                }
                let tile_block = if hole.is_some() {
                    &blocked_cliff_tiles
                } else {
                    &slot_blocked_cliff_tiles
                };
                let corridor_lanes = corridor_blocked_new_lanes(&bm.state, &horizontal_corridors, x);
                let combined_blocked;
                let avoid_lanes = if corridor_lanes.is_empty() {
                    &blocked_lanes
                } else {
                    combined_blocked = blocked_lanes.union(&corridor_lanes).copied().collect();
                    &combined_blocked
                };
                let result = match trial.add_module_avoiding_terrain(
                    &layout,
                    Some(&key),
                    &step.kind,
                    Some(x),
                    avoid_lanes,
                    tile_block,
                ) {
                    Err(_) if hole.is_some() => continue,
                    Err(_) if beyond_trunk => {
                        if trunk_retries < 24 && !slot_blocked_cliff_tiles.is_empty() {
                            let base_first = bm.next_slot_x(&bm.state, mod_width);
                            let nx = next_corridor_clear_x(&standing_corridors, x + 16, mod_width);
                            if nx - base_first <= crate::geometry::terrain_math::LOOK_MAX {
                                beyond_trunks = Some(nx);
                                slot_cliff_retries = 0;
                                surveyed_depot_water = false;
                                early_water_tries = 0;
                            }
                        }
                        continue;
                    }
                    Err(err) if offset <= MAX_SLOT_OFFSET + 1 && matches!(&err, Error::Named(k, _) if k == "BusError") => {
                        last_bus_err = Some(err);
                        if !slot_blocked_cliff_tiles.is_empty() {
                            offset = (offset + 15).min(MAX_SLOT_OFFSET + 1);
                            if offset > MAX_SLOT_OFFSET && trunk_retries < 24 && beyond_trunks.is_none() {
                                let base_first = bm.next_slot_x(&bm.state, mod_width);
                                let nx = next_corridor_clear_x(&standing_corridors, x + 16, mod_width);
                                if nx - base_first <= crate::geometry::terrain_math::LOOK_MAX {
                                    beyond_trunks = Some(nx);
                                    slot_cliff_retries = 0;
                                    surveyed_depot_water = false;
                                    early_water_tries = 0;
                                }
                            }
                        }
                        continue;
                    }
                    other => other?,
                };
                let installed = Layout::with_entities(result.module.entities.clone());
                let lease = match district::lease(ctx, &trial, Some(&installed)) {
                    Err(_) if hole.is_some() || beyond_trunk => continue,
                    other => other?,
                };
                // A crossing added during a placement retry also changes
                // earlier lanes. Compare against the actual starting layout.
                let mut placement = match &original_bus {
                    Some(before) => layout_diff(before, &trial.full_layout()?),
                    None => result.diff,
                };
                let pre = if let Some(failure) = preflight_mining_ports(
                    ctx,
                    supply,
                    &result.module.ports,
                    &surface,
                    label,
                    mode,
                    hole.is_none() && offset >= 4,
                )? {
                    Some(failure)
                } else {
                    let early_depot = step.kind == "depot" && !surveyed_depot_water;
                    let permit_fill = (offset > MAX_SLOT_OFFSET || early_depot) && !filled_water;
                    let mut checked = preflight(ctx, &mut placement, &surface, label, mode)?;
                    if mode == "instant"
                        && hole.is_some()
                        && matches!(step.kind.as_str(), "lab_chain" | "sa_biolab")
                        && !filled_water
                        && can_fill_surface_water(ctx, &surface)
                    {
                        if let Some(conflicts) = &mut checked {
                            let has_water = conflicts.list_of("conflicts").iter().any(|row| {
                                matches!(row["reason"].as_str(), Some("meltable" | "water"))
                            });
                            if has_water
                                && super::terrain::fill_blocking_water(
                                    ctx,
                                    label,
                                    conflicts,
                                    &mut placement,
                                    true,
                                )?
                            {
                                filled_water = true;
                                checked = preflight(ctx, &mut placement, &surface, label, mode)?;
                            }
                        }
                    }
                    if mode == "instant" && hole.is_none() {
                        while let Some(conflicts) = &checked {
                            if cliff_clearances_left == 0
                                || !super::terrain::clear_blocking_cliffs(ctx, label, conflicts)?
                            {
                                break;
                            }
                            // Removing a cliff can reshape its neighbor and expose
                            // another obstruction in the same placement.
                            cliff_clearances_left -= 1;
                            checked = preflight(ctx, &mut placement, &surface, label, mode)?;
                        }
                        if let Some(conflicts) = &mut checked {
                            let count = conflicts["preflight"]["conflict"].as_u64().unwrap_or(0);
                            let has_water = conflicts.list_of("conflicts").iter().any(|row| {
                                matches!(row["reason"].as_str(), Some("meltable" | "water"))
                            });
                            let aquilo_meltable = !filled_water
                                && has_water
                                && crate::rules::surface_ctx::canonical_planet(&surface) == "aquilo"
                                && ctx.tech().recipe_enabled("concrete");
                            // Shifting a module east across 64 offsets cannot dodge a lake under
                            // its horizontal bus lanes/taps and leaves 68-tile holes on every step.
                            // After offset==1 gave narrow_gaps/terrain_lane_gaps a chance to bridge
                            // narrow water with undergrounds, fill unbridgeable water early once
                            // surface fill is unlocked (offset>=2 for bus trunk, offset>=4 general),
                            // while keeping `early_water_filled` separate from final `filled_water`
                            // so the `offset > MAX_SLOT_OFFSET` rescue fill is never blocked.
                            let early_water = !early_water_filled
                                && !filled_water
                                && has_water
                                && early_water_tries < 2
                                && can_fill_surface_water(ctx, &surface)
                                && ((offset >= 2 && has_bus_trunk_water_conflict(&placement, conflicts))
                                    || offset >= 4);
                            let final_fill =
                                aquilo_meltable || (permit_fill && (offset > MAX_SLOT_OFFSET || count > 40));
                            if final_fill || early_water {
                                if early_water && !final_fill {
                                    early_water_tries += 1;
                                }
                                surveyed_depot_water = true;
                                if super::terrain::fill_blocking_water(ctx, label, conflicts, &mut placement, true)? {
                                    if final_fill {
                                        filled_water = true;
                                    } else {
                                        early_water_filled = true;
                                    }
                                    checked = preflight(ctx, &mut placement, &surface, label, mode)?;
                                } else if early_water
                                    && !final_fill
                                    && conflicts["water_fill_reject"].as_str() == Some("pole_relocation_failed")
                                {
                                    early_water_tries = 2;
                                }
                            }
                        }
                    }
                    if checked.is_none() {
                        checked = preflight_fluid_ports(
                            ctx,
                            &result.module.ports,
                            &result.module.external,
                            &placement,
                            &surface,
                            label,
                            mode,
                            hole.is_none(),
                        )?;
                    }
                    checked
                };
                if let Some(hole_x) = hole {
                    if let Some(conflicts) = &pre {
                        if hole_cliff_retries < 4
                            && matches!(step.kind.as_str(), "lab_chain" | "sa_biolab")
                            && !ctx.tech().recipe_enabled("cliff-explosives")
                            && record_cliff_conflict_tiles(conflicts, &mut blocked_cliff_tiles)
                        {
                            hole_cliff_retries += 1;
                            holes.push(hole_x);
                        }
                        continue;
                    }
                }
                match pre {
                    None => {
                        if step.kind == "depot" {
                            stage_depot_grants(step, &mut next, &mut trial, &result.module.id, mode)?;
                        }
                        next.module_id = Some(result.module.id);
                        let mut ports = result.module.ports;
                        for port in &mut ports {
                            port.external |= result.module.external.contains(&port.name);
                        }
                        if step.kind == "chemical_cell" {
                            if mode == "ghost" {
                                return Err(Error::Command("化工流体口需要实体施工，不能用虚影确认管网".into()));
                            }
                            super::chemical_network::stage_stubs(&mut next, &ports, &installed.entities, &data)?;
                        }
                        collect_ports(&mut next, &ports, &placement.add, ctx);
                        district::bus_delta(ctx, &trial, lease, &mut delta)?;
                        chosen = Some(placement);
                        break;
                    }
                    Some(conflicts) => {
                        let mut retried_gap = false;
                        let is_port_approach = matches!(
                            conflicts["stage"].as_str(),
                            Some("fluid_port_approach" | "mining_port_approach")
                        );
                        let added_slot_cliffs = hole.is_none()
                            && !is_port_approach
                            && !ctx.tech().recipe_enabled("cliff-explosives")
                            && collect_locked_cliff_tiles(
                                &placement,
                                &conflicts,
                                slot_y,
                                &mut bus_lane_cliff_tiles,
                                &mut slot_blocked_cliff_tiles,
                            );
                        if repaired < 10 && !is_port_approach {
                            let gaps = super::terrain::narrow_gaps(ctx, &bm.state, &trial.state, &conflicts)?;
                            let mut lane_gaps: std::collections::BTreeMap<i64, Vec<(i64, i64)>> =
                                Default::default();
                            for (lane, gs) in
                                super::terrain::pipe_lane_gaps(ctx, &trial, &placement, &conflicts)
                            {
                                lane_gaps.entry(lane).or_default().extend(gs);
                            }
                            for (lane, gs) in super::terrain::belt_lane_gaps(
                                ctx,
                                &bm.state,
                                &trial,
                                &placement,
                                &conflicts,
                            )? {
                                lane_gaps.entry(lane).or_default().extend(gs);
                            }
                            for (lane, gs) in super::terrain::terrain_lane_gaps(
                                ctx,
                                &bm.state,
                                &trial,
                                &placement,
                                &conflicts,
                            )? {
                                lane_gaps.entry(lane).or_default().extend(gs);
                            }
                            let lane_repair = if gaps.is_empty() && lane_gaps.is_empty() {
                                super::terrain::repair_bus_lane_terrain(
                                    ctx,
                                    &bm.state,
                                    &trial,
                                    &placement,
                                    &conflicts,
                                    &bus_lane_cliff_tiles,
                                )?
                            } else {
                                Default::default()
                            };
                            for (lane, gs) in lane_repair.gaps {
                                lane_gaps.entry(lane).or_default().extend(gs);
                            }
                            if !gaps.is_empty() {
                                for gs in lane_gaps.values_mut() {
                                    gs.retain(|&(a, b)| {
                                        !gaps.iter().any(|&(ga, gb)| ga <= a && b <= gb)
                                    });
                                }
                                lane_gaps.retain(|_, gs| !gs.is_empty());
                            }
                            if !gaps.is_empty() || !lane_gaps.is_empty() || !lane_repair.detours.is_empty() {
                                if original_bus.is_none() {
                                    original_bus = Some(bm.full_layout()?);
                                }
                                let mut applied_any = false;
                                let mut check_trial = trial.state.clone();
                                for (a, b) in gaps {
                                    let mut next_bm = bm.state.clone();
                                    next_bm.gaps.retain(|&(c, d)| d < a || b < c);
                                    next_bm.gaps.push((a, b));
                                    next_bm.gaps.sort_unstable();
                                    let mut next_trial = check_trial.clone();
                                    next_trial.end_x = next_trial.end_x.max(b + 2);
                                    next_trial.gaps.retain(|&(c, d)| d < a || b < c);
                                    next_trial.gaps.push((a, b));
                                    next_trial.gaps.sort_unstable();
                                    if bm.try_structure_near(&next_bm, a - 4, b + 4).is_some()
                                        && trial.try_structure_near(&next_trial, a - 4, b + 4).is_some()
                                    {
                                        bm.reserve(a - 1, b + 2)?;
                                        bm.state.gaps = next_bm.gaps;
                                        check_trial = next_trial;
                                        applied_any = true;
                                    }
                                }
                                for (lane, gaps) in lane_gaps {
                                    for (a, b) in gaps {
                                        let mut next_bm = bm.state.clone();
                                        let bw = next_bm.lane_gaps.entry(lane).or_default();
                                        bw.retain(|&(c, d)| !(a <= c && d <= b));
                                        bw.push((a, b));
                                        bw.sort_unstable();
                                        bw.dedup();
                                        let mut next_trial = check_trial.clone();
                                        let tw = next_trial.lane_gaps.entry(lane).or_default();
                                        tw.retain(|&(c, d)| !(a <= c && d <= b));
                                        tw.push((a, b));
                                        tw.sort_unstable();
                                        tw.dedup();
                                        if bm.try_structure_near(&next_bm, a - 4, b + 4).is_some()
                                            && trial.try_structure_near(&next_trial, a - 4, b + 4).is_some()
                                        {
                                            bm.state = next_bm;
                                            check_trial = next_trial;
                                            applied_any = true;
                                        }
                                    }
                                }
                                for (lane, detours) in lane_repair.detours {
                                    let entry = bm.state.lane_detours.entry(lane).or_default();
                                    for dt in detours {
                                        entry.retain(|cur| cur.x1 < dt.x0 || dt.x1 < cur.x0);
                                        entry.push(dt);
                                        applied_any = true;
                                    }
                                    entry.sort_by_key(|d| d.x0);
                                }
                                if applied_any {
                                    repaired += 1;
                                    early_water_tries = 0;
                                    early_water_filled = false;
                                    surveyed_depot_water = false;
                                    offset = 0;
                                    trunk_retries = 0;
                                    max_corridor_skip_x1 = None;
                                    retried_gap = true;
                                }
                            }
                        }
                        if !retried_gap && added_slot_cliffs && slot_cliff_retries < 4 {
                            slot_cliff_retries += 1;
                            surveyed_depot_water = false;
                            early_water_tries = 0;
                            if beyond_trunk {
                                beyond_trunks = Some(x);
                            } else if offset > 0 {
                                offset -= 1;
                            }
                            last = Some((x, conflicts));
                            continue;
                        }
                        // Wait for early_water (offset >= 2) to fill water under trimmed bus
                        // lanes before banning high-supply lanes over fillable lakes.
                        let water_fillable_pending = mode == "instant"
                            && hole.is_none()
                            && can_fill_surface_water(ctx, &surface)
                            && !early_water_filled
                            && !filled_water
                            && early_water_tries < 2;
                        if !retried_gap && lane_avoid_retries < MAX_BLOCKED_LANE_RETRIES {
                            let new_caps = blocked_to_end_extension_caps(
                                &bm.state,
                                &trial.state,
                                &placement,
                                &conflicts,
                                !water_fillable_pending,
                            );
                            if !new_caps.is_empty() {
                                if original_bus.is_none() {
                                    original_bus = Some(bm.full_layout()?);
                                }
                                for (lane_idx, cap_x) in new_caps {
                                    bm.state.lane_caps.insert(lane_idx, cap_x);
                                }
                                lane_avoid_retries += 1;
                                early_water_tries = 0;
                                early_water_filled = false;
                                offset = 0;
                                last = Some((x, conflicts));
                                continue;
                            }
                            let newly_blocked: Vec<i64> =
                                blocked_trimmed_extension_lanes(
                                    &bm.state,
                                    &placement,
                                    &conflicts,
                                    !water_fillable_pending,
                                )
                                    .into_iter()
                                    .filter(|lane| blocked_lanes.insert(*lane))
                                    .collect();
                            if !newly_blocked.is_empty() {
                                lane_avoid_retries += 1;
                                early_water_tries = 0;
                                early_water_filled = false;
                                offset = 0;
                                last = Some((x, conflicts));
                                continue;
                            }
                        }
                        let unbridgeable_cliff = !ctx.tech().recipe_enabled("cliff-explosives")
                            && (has_unbridgeable_west_bus_cliff(&placement, &conflicts, x)
                                || conflicts["water_fill_reject"].as_str() == Some("cliff_clear_failed"));
                        if hole.is_none() && !retried_gap && offset >= 2 && unbridgeable_cliff {
                            if conflicts["water_fill_reject"].as_str() == Some("cliff_clear_failed")
                                && !slot_blocked_cliff_tiles.is_empty()
                                && trunk_retries < 24
                            {
                                let base_first = bm.next_slot_x(&bm.state, mod_width);
                                let nx = next_corridor_clear_x(&standing_corridors, x + 16, mod_width);
                                if nx - base_first <= crate::geometry::terrain_math::LOOK_MAX {
                                    offset = MAX_SLOT_OFFSET + 1;
                                    beyond_trunks = Some(nx);
                                    slot_cliff_retries = 0;
                                    surveyed_depot_water = false;
                                    early_water_tries = 0;
                                    last = Some((x, conflicts));
                                    continue;
                                }
                            }
                            last = Some((x, conflicts));
                            break;
                        }
                        if offset > MAX_SLOT_OFFSET && trunk_retries < 4 {
                            beyond_trunks = super::terrain::slot_after_belt_trunks(ctx, x, &conflicts);
                        }
                        last = Some((x, conflicts));
                    }
                }
            }
            if chosen.is_none() && step.kind == "byproduct_buffer" {
                if let Some(base_state) = pristine_state {
                    if let Some(north_diff) = place_byproduct_buffer_north_fallback(
                        ctx,
                        plan,
                        &base_state,
                        &data,
                        step,
                        &mut next,
                        &mut delta,
                        &surface,
                        label,
                        mode,
                    )? {
                        chosen = Some(north_diff);
                    }
                }
            }
            chosen.ok_or_else(|| {
                if last.is_none() && last_nest.is_none() {
                    if let Some(err) = last_bus_err {
                        return err;
                    }
                }
                Error::Named("PlacementError".into(), format!(
                    "找不到 {} 的施工空位：{}",
                    step.id,
                    last.map(|(_, value)| value.to_string()).or(last_nest)
                        .unwrap_or_else(|| "没有可用位置".into())
                ))
            })?
        }
    };
    let specs = request(ctx, &placement, &surface, label, mode);
    let mut existing = district::store(ctx)?.with_snapshot(Some(&surface), |snap| {
        snap.asset_ledger().ai_asset_ids_at_tiles(
            &placement
                .remove
                .iter()
                .flat_map(Entity::tiles)
                .collect::<Vec<_>>(),
        )
    })?;
    existing.sort();
    existing.dedup();
    delta.remove_assets = existing;
    delta.upsert_assets =
        entities_to_asset_records(&entlikes(&placement.add), "ai", &id, label, label, false);
    Ok(Proposal {
        step: next,
        delta,
        request: specs,
    })
}

fn stage_depot_grants(
    step: &PlanStep, next: &mut PlanStep, bus: &mut BusManager, depot: &str, mode: &str,
) -> Result<()> {
    let Some(grants) = step.params.get("_grants").and_then(Json::as_object) else { return Ok(()); };
    if grants.is_empty() { return Ok(()); }
    if mode == "ghost" {
        return Err(Error::Command("追加补给站定额需要先完成实体建造".into()));
    }
    let mut updates = Vec::new();
    let mut used = HashSet::new();
    for (lane, n) in grants {
        let index = lane.parse::<i64>().map_err(|_| Error::Value("补给站定额车道编号无效".into()))?;
        let increase = n.as_i64().filter(|value| *value > 0)
            .ok_or_else(|| Error::Value("补给站定额增加量无效".into()))?;
        let invalid = || Error::Command(format!("补给站没有接到车道 {lane} 的原有定额产线"));
        let occupied = bus.state.lanes.iter().find(|row| row.index == index && row.quota)
            .ok_or_else(invalid)?;
        if !bus.state.taps.iter().any(|tap| tap.lane == index && tap.module == depot) {
            return Err(invalid());
        }
        let mut sources = bus.state.feeds.iter().filter(|feed| feed.lane == index && feed.c == occupied.fc);
        let source = sources.next().filter(|_| sources.next().is_none()).ok_or_else(invalid)?.module.clone();
        let item = occupied.item.clone();
        if !used.insert(source.clone()) {
            return Err(Error::Value("补给站试图多次追加同一产线的定额".into()));
        }
        let quota = bus.state.module_mut(&source).and_then(|record| record.info.get_mut("quota"))
            .filter(|quota| quota["item"] == item && quota["const"].is_array())
            .ok_or_else(invalid)?;
        let expected = quota["grant"].as_i64().filter(|&n|i32::try_from(n).is_ok())
            .ok_or_else(invalid)?;
        let target = expected.checked_add(increase).filter(|&n|i32::try_from(n).is_ok())
            .ok_or_else(|| Error::Value("补给站追加后的定额超出组合器范围".into()))?;
        updates.push(json!({"c":quota["const"],"i":item,"expected":expected,"target":target}));
        quota["grant"] = json!(target);
    }
    next.params.insert("_quota_updates".into(),json!(updates));
    Ok(())
}

/// Stage a depot network extension without marking it linked until the regular
/// construction journal has settled the job and committed this transaction.
fn propose_depot_link(
    ctx: &LogisticsContext,
    step: &PlanStep,
    label: &str,
    mode: &str,
) -> Result<Proposal> {
    use crate::geometry::templates::platform::ROBOPORT;

    if mode == "ghost" {
        return Err(Error::Command("Depot linkage requires constructed roboports, not ghosts".into()));
    }
    let surface = ctx.surface();
    let district_id = ctx.active_district_id();
    let data = ctx.data();
    let depot_id = step.params.get("depot").and_then(Json::as_str)
        .ok_or_else(|| Error::Value("Depot link step is missing its depot".into()))?;
    let entities: Vec<Entity> = serde_json::from_value(step.params["entities"].clone())?;
    let is_aquilo = crate::rules::surface_ctx::canonical_planet(&surface) == "aquilo";
    if !entities.iter().any(|e| e.name == ROBOPORT) || entities.iter().any(|e| {
        let allowed_heat = is_aquilo && e.name == "heat-pipe";
        (!allowed_heat && e.role != "robonet")
            || (e.name != ROBOPORT && !data.poles.contains_key(&e.name) && !allowed_heat)
    }) {
        return Err(Error::Value("Depot link must contain roboports and only their power poles".into()));
    }
    let banned = ctx.zones()?.1;
    if entities.iter().any(|e| {
        e.tiles().any(|t| crate::logistics::base::is_tile_in_boxes(t, &banned))
    }) {
        return Err(Error::Command("Depot link intersects a [NO_AI] area".into()));
    }

    let standalone = step.params.get("standalone") == Some(&json!(true));
    let mut bus_opt = if standalone {
        None
    } else {
        let state = ctx.bus_state(None)
            .ok_or_else(|| Error::Command("Depot link needs an existing bus".into()))?;
        let mut bus = BusManager::new(state, data);
        let depot = bus.state.modules.iter_mut().find(|m| m.id == depot_id
            && matches!(m.kind.as_str(), "depot" | "export_depot" | "bus_export")
            && m.info.get("mall") != Some(&Json::Bool(true)))
            .ok_or_else(|| Error::Command(format!("Depot {depot_id} no longer exists in {district_id}")))?;
        depot.entities.extend(entities.iter().cloned());
        Some(bus)
    };
    let mut diff = Diff { add: entities, remove: vec![] };
    let mut specs = request(ctx, &diff, &surface, label, mode);
    let mut check = ctx.bridge().call("check_placement", specs.clone())?;
    if mode == "instant" && step.params.get("allow_landfill") == Some(&json!(true))
        && check["preflight"]["exists"] == 0
        && super::terrain::fill_blocking_water(ctx, label, &mut check, &mut diff, false)?
    {
        specs = request(ctx, &diff, &surface, label, mode);
        check = ctx.bridge().call("check_placement", specs.clone())?;
    }
    if check["preflight"]["conflict"] != 0 || check["preflight"]["exists"] != 0 || !check.list_of("conflicts").is_empty() {
        return Err(Error::Command(format!("Depot link placement is blocked: {check}")));
    }

    let mut next = step.clone();
    next.module_id = Some(depot_id.into());
    let mut delta = WorldTransaction::new(label);
    if let Some(bus) = bus_opt.take() {
        // This can be far outside the bus: update its ownership, not its bounds.
        district::bus_delta(ctx, &bus, district::lease(ctx, &bus, None)?, &mut delta)?;
    }
    delta.upsert_assets =
        entities_to_asset_records(&entlikes(&diff.add), "ai", &district_id, depot_id, label, false);
    Ok(Proposal { step: next, delta, request: specs })
}

pub(crate) fn request(ctx: &LogisticsContext, diff: &Diff, surface: &str, label: &str, mode: &str) -> Json {
    let remove: Vec<_> = diff
        .remove
        .iter()
        .map(|e| {
            json!([
                [e.x as f64 + 0.1, e.y as f64 + 0.1],
                [(e.x + e.w) as f64 - 0.1, (e.y + e.h) as f64 - 0.1]
            ])
        })
        .collect();
    json!({"entities":ctx.to_specs(&diff.add),"remove_ai":remove,"label":label,"mode":mode,"surface":surface,"atomic":true})
}

#[allow(clippy::too_many_arguments)]
fn preflight_mining_ports(
    ctx: &LogisticsContext,
    supply: Option<&PlanStep>,
    ports: &[Port],
    surface: &str,
    label: &str,
    mode: &str,
    allow_fill: bool,
) -> Result<Option<Json>> {
    let Some(supply) = supply else { return Ok(None) };
    let data = ctx.data();
    let belt = supply.params.get("belt").and_then(Json::as_str).unwrap_or("transport-belt");
    let link_port = (supply.kind == "belt_link")
        .then(|| supply.params.get("to_port").and_then(Json::as_str))
        .flatten();
    let selected = supply.params.get("ports").and_then(Json::as_array).map(Vec::as_slice).unwrap_or_default();
    let mut add = Vec::new();
    for port in ports.iter().filter(|p| {
        p.kind == "in"
            && (link_port == Some(p.name.as_str())
                || selected.iter().any(|v| v.as_str() == Some(p.name.as_str())))
    }) {
        let target = port.outside();
        add.push(make(&data, belt, target.0, target.1, port.d)?);
        if port.items.len() == 2 {
            for turn in [4, 12] {
                let (x, y) = add1(target, (port.d + turn) % 16);
                add.push(make(&data, belt, x, y, (port.d + 16 - turn) % 16)?);
            }
        }
    }
    if add.is_empty() {
        return Ok(None);
    }
    let mut probes = Diff { add, remove: vec![] };
    let mut response = ctx.bridge().call("check_placement", request(ctx, &probes, surface, label, mode))?;
    if response["preflight"]["conflict"] == 0 {
        return Ok(None);
    }
    if mode == "instant" && allow_fill {
        let has_water = response.list_of("conflicts").iter().any(|row| {
            matches!(row["reason"].as_str(), Some("water" | "meltable"))
        });
        let can_fill = can_fill_surface_water(ctx, surface)
            || (crate::rules::surface_ctx::canonical_planet(surface) == "aquilo"
                && ctx.tech().recipe_enabled("concrete"));
        if has_water
            && can_fill
            && super::terrain::fill_blocking_water(ctx, label, &mut response, &mut probes, false)?
        {
            response = ctx.bridge().call("check_placement", request(ctx, &probes, surface, label, mode))?;
            if response["preflight"]["conflict"] == 0 {
                return Ok(None);
            }
        }
    }
    response["stage"] = json!("mining_port_approach");
    Ok(Some(response))
}

#[allow(clippy::too_many_arguments)]
fn preflight_fluid_ports(
    ctx: &LogisticsContext,
    ports: &[Port],
    external: &[String],
    placement: &Diff,
    surface: &str,
    label: &str,
    mode: &str,
    allow_fill: bool,
) -> Result<Option<Json>> {
    let data = ctx.data();
    let occupied: HashSet<Tile> = placement.add.iter().flat_map(Entity::tiles).collect();
    let pipe_tiles: HashMap<Tile, String> = ctx.with_snap(|snap| {
        let mut map = HashMap::new();
        for lease in snap.spatial.corridors.values().filter(|c| c.kind == "pipe_trunk") {
            let fl = lease.corridor_id.rsplit(':').next().unwrap_or("").to_string();
            for b in &lease.boxes {
                for y in b.y0..b.y1 {
                    for x in b.x0..b.x1 {
                        map.insert((x, y), fl.clone());
                    }
                }
            }
        }
        map
    }).unwrap_or_default();
    let dirs = [(1, 0), (-1, 0), (0, 1), (0, -1)];
    if !pipe_tiles.is_empty() {
        for e in &placement.add {
            if let Some(ef) = e.role.strip_prefix("fluid:") {
                if matches!(e.name.as_str(), "pipe" | "pipe-to-ground" | "pump") && data.is_fluid(ef) {
                    let t = e.tile();
                    if dirs.iter().any(|&(dx, dy)| {
                        pipe_tiles.get(&(t.0 + dx, t.1 + dy)).is_some_and(|f| f.as_str() != ef)
                    }) {
                        return Ok(Some(json!({
                            "stage": "fluid_port_approach",
                            "preflight": {"ok": 0, "exists": 0, "clearable": 0, "conflict": 1, "self_block": 0, "player_block": 0},
                            "conflicts": [{"reason": "foreign_fluid_pipe", "x": t.0, "y": t.1, "name": e.name, "fluid": ef}],
                        })));
                    }
                }
            }
        }
    }
    let mut add = Vec::new();
    let mut seen = HashSet::new();
    for port in ports.iter().filter(|p| {
        (p.external || external.contains(&p.name))
            && p.items.iter().any(|item| data.is_fluid(item))
    }) {
        let target = port.outside();
        let pf = port.items.first().map(String::as_str).unwrap_or("");
        let pt = port.tile();
        if !pipe_tiles.is_empty()
            && (pipe_tiles.contains_key(&target)
                || dirs.iter().any(|&(dx, dy)| {
                    pipe_tiles.get(&(target.0 + dx, target.1 + dy)).is_some_and(|f| f != pf)
                        || pipe_tiles.get(&(pt.0 + dx, pt.1 + dy)).is_some_and(|f| f != pf)
                }))
        {
            return Ok(Some(json!({
                "stage": "fluid_port_approach",
                "preflight": {"ok": 0, "exists": 0, "clearable": 0, "conflict": 1, "self_block": 0, "player_block": 0},
                "conflicts": [{"reason": "foreign_fluid_pipe", "x": target.0, "y": target.1, "name": "pipe", "fluid": pf}],
            })));
        }
        if !occupied.contains(&target) && seen.insert(target) {
            add.push(make(&data, "pipe", target.0, target.1, N)?);
        }
    }
    if add.is_empty() {
        return Ok(None);
    }
    let mut probes = Diff { add, remove: vec![] };
    let mut response = ctx
        .bridge()
        .call("check_placement", request(ctx, &probes, surface, label, mode))?;
    if response["preflight"]["conflict"] == 0 {
        return Ok(None);
    }
    if mode == "instant" && allow_fill {
        let has_water = response.list_of("conflicts").iter().any(|row| {
            matches!(row["reason"].as_str(), Some("water" | "meltable"))
        });
        let can_fill = can_fill_surface_water(ctx, surface)
            || (crate::rules::surface_ctx::canonical_planet(surface) == "aquilo"
                && ctx.tech().recipe_enabled("concrete"));
        if has_water
            && can_fill
            && super::terrain::fill_blocking_water(ctx, label, &mut response, &mut probes, false)?
        {
            response = ctx
                .bridge()
                .call("check_placement", request(ctx, &probes, surface, label, mode))?;
            if response["preflight"]["conflict"] == 0 {
                return Ok(None);
            }
        }
    }
    response["stage"] = json!("fluid_port_approach");
    Ok(Some(response))
}

pub(crate) fn preflight(
    ctx: &LogisticsContext,
    diff: &mut Diff,
    surface: &str,
    label: &str,
    mode: &str,
) -> Result<Option<Json>> {
    if diff.add.is_empty() && diff.remove.is_empty() {
        return Ok(None);
    }
    let sample = ctx
        .bridge()
        .call("check_placement", request(ctx, diff, surface, label, mode))?;
    if sample["preflight"]["conflict"] == 0 {
        return Ok(None);
    }
    let moved = move_blocking_poles(ctx, diff, sample.list_of("conflicts"))?;
    let opened = open_blocking_walls(diff, sample.list_of("conflicts"));
    if !moved && !opened {
        return Ok(Some(sample));
    }
    let sample = ctx
        .bridge()
        .call("check_placement", request(ctx, diff, surface, label, mode))?;
    Ok((sample["preflight"]["conflict"] != 0).then_some(sample))
}

#[allow(clippy::too_many_arguments)]
fn place_byproduct_buffer_north_fallback(
    ctx: &LogisticsContext,
    plan: &Plan,
    pristine: &crate::geometry::bus_layout::BusState,
    data: &std::sync::Arc<GameData>,
    step: &PlanStep,
    next: &mut PlanStep,
    delta: &mut WorldTransaction,
    surface: &str,
    label: &str,
    mode: &str,
) -> Result<Option<Diff>> {
    use crate::geometry::bus_layout::{ModuleRec, TapRec};
    use crate::geometry::templates::bus_tap::{GROUP, GROUP_PITCH};

    let mid = format!("{}:{}", plan.id, step.id);
    if step.params.get("recycler_void") == Some(&json!(true)) {
        return Ok(None);
    }
    if pristine
        .modules
        .iter()
        .chain(&pristine.detached)
        .any(|m| m.id == mid)
    {
        return Ok(None);
    }
    let Some(item) = step
        .params
        .get("item")
        .and_then(Json::as_str)
        .or_else(|| step.inputs.keys().next().map(String::as_str))
    else {
        return Ok(None);
    };
    let belt = pristine.belt_now();
    let inserter = step
        .params
        .get("inserter")
        .and_then(Json::as_str)
        .unwrap_or("fast-inserter");
    let chest = step
        .params
        .get("chest")
        .and_then(Json::as_str)
        .unwrap_or("steel-chest");
    let chests = step
        .params
        .get("chests")
        .and_then(Json::as_i64)
        .unwrap_or(8)
        .clamp(2, 12);
    let pole_name = step
        .params
        .get("pole")
        .and_then(Json::as_str)
        .filter(|p| data.poles.contains_key(*p))
        .unwrap_or(&pristine.pole);
    let rate = step
        .inputs
        .get(item)
        .copied()
        .or_else(|| step.params.get("rate").and_then(Json::as_f64))
        .unwrap_or(1.0);

    let mut lane_indices: Vec<usize> = pristine
        .lanes
        .iter()
        .enumerate()
        .filter(|(_, ln)| {
            ln.item == item
                && (ln.supply > ln.demand + 1e-6
                    || pristine.feeds.iter().any(|f| f.lane == ln.index))
        })
        .map(|(idx, _)| idx)
        .collect();
    if lane_indices.is_empty() {
        return Ok(None);
    }
    lane_indices.sort_by(|&a, &b| {
        let la = &pristine.lanes[a];
        let lb = &pristine.lanes[b];
        let sa = la.supply - la.demand;
        let sb = lb.supply - lb.demand;
        la.has_key()
            .cmp(&lb.has_key())
            .then_with(|| sb.total_cmp(&sa))
            .then_with(|| la.index.cmp(&lb.index))
    });

    let before_bm = BusManager::new(pristine.clone(), data.clone());
    let before = before_bm.full_layout()?;
    let before_occ: HashSet<Tile> = before.occupancy().keys().copied().collect();
    let (pw, ph) = data.poles.get(pole_name).map(|p| p.size).unwrap_or((1, 1));
    let wire_reach = data
        .poles
        .get(pole_name)
        .map(|p| p.wire_distance)
        .unwrap_or(7.5);
    let pole_center = |t: Tile| -> (f64, f64) {
        (t.0 as f64 + pw as f64 / 2.0, t.1 as f64 + ph as f64 / 2.0)
    };
    let bus_poles: Vec<((f64, f64), f64)> = before
        .entities
        .iter()
        .filter_map(|e| {
            let spec = data.poles.get(&e.name)?;
            Some((e.center(), spec.wire_distance.min(wire_reach)))
        })
        .collect();
    let (_, banned) = ctx.zones()?;
    let total_groups = (pristine.rows() + GROUP - 1).div_euclid(GROUP).max(1);
    let north_exit_y = pristine.b - GROUP_PITCH * (total_groups - 1) - 5;

    let mut preflight_checks = 0usize;
    const MAX_PREFLIGHT_CHECKS: usize = 48;

    for lane_idx in lane_indices {
        let ln = &pristine.lanes[lane_idx];
        let max_feed_c = pristine
            .feeds
            .iter()
            .filter(|f| f.lane == ln.index)
            .map(|f| f.c)
            .max()
            .unwrap_or(ln.fc);
        let x_start = max_feed_c + 1;
        let x_end = pristine.end_x.max(max_feed_c + 24).min(max_feed_c + 80);

        for tap_x in x_start..=x_end {
            if preflight_checks >= MAX_PREFLIGHT_CHECKS {
                return Ok(None);
            }
            let col = tap_x + 1;
            for extra_north in [0i64, 2, 4, 8, 12] {
                if preflight_checks >= MAX_PREFLIGHT_CHECKS {
                    return Ok(None);
                }
                let by = north_exit_y - chests - extra_north;
                let mut detached_ents: Vec<Entity> = Vec::new();
                // Straight north bridge when shifted extra tiles north past north_exit_y.
                for yy in (by + chests)..north_exit_y {
                    detached_ents.push(make(data, &belt, col, yy, N)?.role("buffer"));
                }
                // North-facing byproduct_buffer: belt on col, inserter on col+1 facing W, chest on col+2, poles on col+3.
                for yy in by..(by + chests) {
                    detached_ents.push(make(data, &belt, col, yy, N)?.role("buffer"));
                    detached_ents.push(make(data, inserter, col + 1, yy, W)?.role("buffer"));
                    detached_ents.push(make(data, chest, col + 2, yy, N)?.role("buffer"));
                }
                let north_pole_y = by + 1;
                let south_pole_y = if chests > 4 { by + chests - 2 } else { by + 1 };
                detached_ents.push(make(data, pole_name, col + 3, north_pole_y, N)?.role("power"));
                if south_pole_y != north_pole_y {
                    detached_ents.push(make(data, pole_name, col + 3, south_pole_y, N)?.role("power"));
                }

                // Wire the buffer's south pole down through empty bus gap rows into the bus power grid.
                let mut local_occ = before_occ.clone();
                for e in &detached_ents {
                    for t in e.tiles() {
                        local_occ.insert(t);
                    }
                }
                // Reserve north tap columns so relay poles never sit on the tap path.
                for yy in north_exit_y..=pristine.b {
                    local_occ.insert((tap_x, yy));
                    local_occ.insert((col, yy));
                }

                let mut relay_poles: Vec<Entity> = Vec::new();
                if !bus_poles.is_empty() {
                    let start_pole = (col + 3, south_pole_y);
                    let mut target_rows: Vec<i64> = Vec::new();
                    let step_y = ((wire_reach - 1.0).floor() as i64).clamp(4, 6);
                    let mut cur_y = south_pole_y + step_y;
                    while cur_y < north_exit_y {
                        target_rows.push(cur_y);
                        cur_y += step_y;
                    }
                    target_rows.push(north_exit_y);
                    for gg in (0..total_groups).rev() {
                        target_rows.push(pristine.b - GROUP_PITCH * gg);
                    }

                    let mut chain: Vec<Tile> = vec![start_pole];
                    let mut ok_chain = true;
                    for &gy in &target_rows {
                        let prev = *chain.last().unwrap();
                        let prev_c = pole_center(prev);
                        if bus_poles.iter().any(|&(bc, link_reach)| {
                            (bc.0 - prev_c.0).hypot(bc.1 - prev_c.1) <= link_reach - 0.1
                        }) {
                            break;
                        }
                        let picked = [0i64, 1, -1, 2, -2, 3, -3]
                            .into_iter()
                            .map(|dx| (prev.0 + dx, gy))
                            .find(|&cand| {
                                !local_occ.contains(&cand)
                                    && !crate::logistics::base::is_tile_in_boxes(cand, &banned)
                                    && ((cand.0 - prev.0) as f64).hypot((cand.1 - prev.1) as f64)
                                        <= wire_reach - 0.1
                            });
                        match picked {
                            Some(cand) => {
                                local_occ.insert(cand);
                                chain.push(cand);
                            }
                            None => {
                                ok_chain = false;
                                break;
                            }
                        }
                    }
                    // Horizontal hop along y = B..B+2 if the nearest bus spine pole is further east/west.
                    if ok_chain {
                        let mut guard = 0;
                        while guard < 8 {
                            guard += 1;
                            let prev = *chain.last().unwrap();
                            let prev_c = pole_center(prev);
                            let &(nearest_c, link_reach) = bus_poles
                                .iter()
                                .min_by(|&&(ac, _), &&(bc, _)| {
                                    let da = (ac.0 - prev_c.0).powi(2) + (ac.1 - prev_c.1).powi(2);
                                    let db = (bc.0 - prev_c.0).powi(2) + (bc.1 - prev_c.1).powi(2);
                                    da.total_cmp(&db)
                                })
                                .unwrap();
                            if (nearest_c.0 - prev_c.0).hypot(nearest_c.1 - prev_c.1)
                                <= link_reach - 0.1
                            {
                                break;
                            }
                            let dir_x = (nearest_c.0 - prev_c.0).round() as i64;
                            let dir_x = dir_x.signum();
                            if dir_x == 0 {
                                break;
                            }
                            let hop_x = prev.0 + dir_x * ((wire_reach - 1.5).floor() as i64).clamp(4, 6);
                            let picked = [0i64, -dir_x, dir_x, -2 * dir_x]
                                .into_iter()
                                .flat_map(|dx| [prev.1, prev.1 + 1, prev.1 + 2].into_iter().map(move |y| (hop_x + dx, y)))
                                .find(|&cand| {
                                    !local_occ.contains(&cand)
                                        && !crate::logistics::base::is_tile_in_boxes(cand, &banned)
                                        && ((cand.0 - prev.0) as f64).hypot((cand.1 - prev.1) as f64)
                                            <= wire_reach - 0.1
                                });
                            match picked {
                                Some(cand) => {
                                    local_occ.insert(cand);
                                    chain.push(cand);
                                }
                                None => break,
                            }
                        }
                    }
                    if ok_chain {
                        for &pt in chain.iter().skip(1) {
                            relay_poles.push(make(data, pole_name, pt.0, pt.1, N)?.role("power"));
                        }
                    }
                }
                detached_ents.extend(relay_poles);

                let mut trial = BusManager::new(pristine.clone(), data.clone());
                trial.state.end_x = trial.state.end_x.max(tap_x + 2);
                trial.state.lanes[lane_idx].demand += rate;
                trial.state.taps.push(TapRec {
                    lane: ln.index,
                    x: tap_x,
                    module: mid.clone(),
                    port: "in".into(),
                    rate,
                    share_output: false,
                });
                let mut info = crate::core::Map::new();
                info.insert("detached".into(), json!(true));
                info.insert("north_tap_groups".into(), json!(total_groups));
                let in_port = Port::new("in", "in", vec![item.into()], col, by + chests - 1, N, rate);
                let rec = ModuleRec {
                    id: mid.clone(),
                    name: format!("buffer:{item}"),
                    kind: "byproduct_buffer".into(),
                    x: col,
                    y: by,
                    width: 4,
                    height: chests + extra_north,
                    entities: detached_ents,
                    ports: vec![in_port.clone()],
                    external: Vec::new(),
                    warnings: Vec::new(),
                    info,
                };
                trial.state.detached.push(rec);

                let rep = trial.validate(&trial.state);
                if !rep.ok() {
                    continue;
                }
                let after = trial.full_layout_of(&trial.state, false)?;
                let mut diff = layout_diff(&before, &after);
                if diff
                    .add
                    .iter()
                    .flat_map(Entity::tiles)
                    .any(|t| crate::logistics::base::is_tile_in_boxes(t, &banned))
                {
                    continue;
                }
                preflight_checks += 1;
                if let Some(conflicts) = preflight(ctx, &mut diff, surface, label, mode)? {
                    let hit_bus_zone = conflicts
                        .list_of("conflicts")
                        .iter()
                        .any(|row| row["y"].as_f64().is_some_and(|cy| cy >= north_exit_y as f64));
                    if hit_bus_zone {
                        break;
                    }
                    continue;
                }
                next.module_id = Some(mid);
                collect_ports(next, std::slice::from_ref(&in_port), &diff.add, ctx);
                district::bus_delta(ctx, &trial, district::lease(ctx, &trial, None)?, delta)?;
                return Ok(Some(diff));
            }
        }
    }
    Ok(None)
}

/// Most wall tiles one placement may open. A belt crossing a wall line needs
/// one or two; more than this means the module itself sits on the perimeter,
/// and the slot search should look elsewhere instead.
const MAX_OPENED_WALL_TILES: usize = 8;

/// Defensive walls are the one kind of AI-built blocker the router can neither
/// bridge nor relocate, so a supply belt that has to cross the perimeter used
/// to fail the whole step. Queue just the blocking wall tiles for removal (the
/// bridge only ever removes AI-registered entities); the turrets behind the
/// wall still cover the gap.
pub(super) fn open_blocking_walls(diff: &mut Diff, conflicts: &[Json]) -> bool {
    let mut walls: Vec<(i64, i64, String)> = conflicts
        .iter()
        .filter(|row| {
            row["reason"] == "ai_entity" && matches!(row["what"].as_str(), Some("stone-wall" | "gate"))
        })
        .filter_map(|row| {
            let x = row["at"]["x"].as_f64()?.floor() as i64;
            let y = row["at"]["y"].as_f64()?.floor() as i64;
            Some((x, y, row["what"].as_str()?.to_string()))
        })
        .collect();
    walls.sort();
    walls.dedup();
    if walls.is_empty() || walls.len() > MAX_OPENED_WALL_TILES {
        return false;
    }
    let before = diff.remove.len();
    for (x, y, name) in walls {
        if !diff.remove.iter().any(|e| e.name == name && e.x == x && e.y == y) {
            diff.remove.push(Entity::new(&name, x, y, 1, 1, 0));
        }
    }
    diff.remove.len() > before
}

pub(super) fn move_blocking_poles(
    ctx: &LogisticsContext, diff: &mut Diff, conflicts: &[Json],
) -> Result<bool> {
    let data = ctx.data();
    let conflicts: Vec<_> = conflicts.iter().filter(|row| {
        row["reason"] == "ai_entity"
            && row["what"].as_str().is_some_and(|name| data.poles.contains_key(name))
    }).cloned().collect();
    if conflicts.is_empty() {
        return Ok(false);
    }
    let mut moved = IndexMap::new();
    let mut removed = Vec::new();
    Supplier::new(ctx.clone())?.absorb_conflicts(
        &conflicts,
        &mut Default::default(),
        &mut moved,
        &mut removed,
        &mut HashSet::new(),
        &diff.add,
    )?;
    let banned = ctx.zones()?.1;
    moved.retain(|&old, pole| {
        !crate::logistics::base::is_tile_in_boxes(old, &banned)
            && !pole.tiles().any(|t| crate::logistics::base::is_tile_in_boxes(t, &banned))
    });
    let changed = !moved.is_empty();
    for (old, pole) in moved {
        diff.remove.push(Entity::new(
            &pole.name, old.0, old.1, pole.w, pole.h, pole.d,
        ));
        diff.add.push(pole);
    }
    Ok(changed)
}

pub(crate) fn translate_refs(lay: &mut Layout, plan: &Plan, step: &PlanStep) {
    for (key, value) in &step.params {
        let Some(field) = key.strip_prefix('_') else {
            continue;
        };
        match field {
            "lane_key" | "tap_keys" | "to_end" | "meter_rate" | "quota" | "no_meter" | "protect_quota_inputs" | "share_inputs" => {
                lay.info.insert(field.into(), value.clone());
            }
            "feed_to" | "tap_from" => {
                let convert = |node: &Json| {
                    if let Some(source) = node["step"].as_str() {
                        plan.step(source)
                            .and_then(|s| s.module_id.as_ref())
                            .map(|id| json!({"module":id}))
                    } else {
                        Some(node.clone())
                    }
                };
                if field == "feed_to" {
                    if let Some(value) = convert(value) {
                        lay.info.insert(field.into(), value);
                    }
                } else if let Some(obj) = value.as_object() {
                    let mapped: crate::core::Map = obj
                        .iter()
                        .filter_map(|(k, v)| Some((k.clone(), convert(v)?)))
                        .collect();
                    lay.info.insert(field.into(), Json::Object(mapped));
                }
            }
            _ => {}
        }
    }
}

fn adjust_shared_depot_robot_gate(
    layout: &mut Layout,
    bus: &crate::geometry::bus_layout::BusState,
) {
    let existing: i64 = bus
        .modules
        .iter()
        .filter(|m| m.kind == "depot" && m.info.get("mall") != Some(&Json::Bool(true)))
        .filter_map(|m| m.info.get("robots").and_then(Json::as_i64))
        .filter(|&n| n > 0)
        .sum();
    if existing <= 0 {
        return;
    }
    for entity in &mut layout.entities {
        if entity.filter.as_deref() == Some(crate::geometry::templates::platform::ROBOT) {
            if let Some((_, _, sig, limit)) = &mut entity.gate {
                if sig == "signal-Y" && *limit > 0 {
                    *limit += existing;
                }
            }
        }
    }
}

pub(crate) fn collect_ports(
    step: &mut PlanStep,
    ports: &[crate::geometry::templates::base::Port],
    entities: &[Entity],
    ctx: &LogisticsContext,
) {
    let external:Vec<_>=ports.iter().filter(|p|p.external).map(|p|
        json!({"port":p.name,"kind":p.kind,"items":p.items,"tile":p.tile(),"at":p.outside(),"d":p.d,"rate":p.rate,"split":p.split})).collect();
    step.params.insert("_ports".into(), json!(external));
    let anchors: Vec<Tile> = entities
        .iter()
        .filter(|e| ctx.data().poles.contains_key(&e.name))
        .map(Entity::tile)
        .collect();
    step.params.insert("_anchors".into(), json!(anchors));
}

fn place_power(
    ctx: &LogisticsContext,
    plan: &Plan,
    step: &PlanStep,
    next: &mut PlanStep,
    label: &str,
    mode: &str,
    delta: &mut WorldTransaction,
) -> Result<Diff> {
    let data = ctx.data();
    let template = production::layout(&step.kind, &json!(step.params), &data)?;
    let steam = step.kind == "power";
    let mut layouts = Vec::new();
    let orientations = if steam { 4 } else { 1 };
    for rotation in 0..orientations {
        let layout = template.rotated(rotation)?;
        let (left, top, _, _) = layout.bbox();
        layouts.push(layout.moved(-left, -top));
    }
    let surface = ctx.surface();
    let (x, y) = ctx.bus_state(None).map(|bus| (bus.x0, bus.b)).unwrap_or_else(|| {
        let (x, y) = ctx.perception.agent_center(Some(&surface), (0.0, 0.0));
        (x.floor() as i64, y.floor() as i64)
    });
    let (_, banned) = ctx.zones()?;
    let districts = ctx.with_snap(|snap| {
        snap.spatial.districts.values().map(|district| district.bounds).collect::<Vec<_>>()
    }).unwrap_or_default();
    let bus_corridor = ctx.bus_state(None).map(|bus| {
        let width = if crate::rules::surface_ctx::canonical_planet(&surface) == "fulgora" { 220 } else { 320 };
        BoxI::new(bus.x0 - 6, bus.b - 28, bus.x0 + width, bus.b + 32)
    });
    let factory = super::planning::factory_power_reservation(ctx, plan, &data)?;
    let is_aquilo = crate::rules::surface_ctx::canonical_planet(&surface) == "aquilo";
    let can_overlay_ice = mode == "instant"
        && is_aquilo
        && ctx.tech().recipe_enabled("concrete");
    let can_pave_ocean = can_overlay_ice && ctx.tech().recipe_enabled("ice-platform");
    let radii: &[i64] = if factory.is_some() || steam || !districts.is_empty() || bus_corridor.is_some() {
        &[96, 176, 256, 384]
    } else {
        &[96, 176, 256]
    };
    let ocean_modes: &[bool] = if can_pave_ocean { &[false, true] } else { &[false] };
    let mut best: Option<((bool, i64, usize), Layout)> = None;
    let mut checked = HashSet::new();
    for &allow_ocean in ocean_modes {
        for &radius in radii {
            let mut grid = ctx.scan_grid(x - radius, y - radius, x + radius, y + radius)?;
            if allow_ocean {
                for cell in grid.cells.iter_mut().filter(|c| **c == b'I') {
                    *cell = b'M';
                }
            }
            let edge = radius - 8;
            let mut shortlist = BinaryHeap::new();
            for (rotation, layout) in layouts.iter().enumerate() {
                let (w, h) = layout.size();
                for dx in -edge..edge - w {
                    for dy in -edge..edge - h {
                        let at = (x + dx, y + dy);
                        if checked.contains(&(rotation, at)) { continue; }
                        let footprint = BoxI::new(at.0, at.1, at.0 + w, at.1 + h);
                        if factory.is_some_and(|area| area.overlaps(&footprint.expanded(1))) {
                            continue;
                        }
                        let in_production_area = districts.iter().any(|district| district.overlaps(&footprint))
                            || bus_corridor.is_some_and(|corridor| corridor.overlaps(&footprint));
                        let score = (in_production_area, dx * dx + dy * dy, rotation);
                        let candidate = (score, at);
                        if best.as_ref().is_some_and(|(previous, _)| score >= *previous)
                            || shortlist.len() == 32 && shortlist.peek().is_some_and(|worst| candidate >= *worst)
                        {
                            continue;
                        }
                        if power_fits_at(layout, at, &grid, &banned, can_overlay_ice) {
                            shortlist.push(candidate);
                            if shortlist.len() > 32 { shortlist.pop(); }
                        }
                    }
                }
            }
            for (score, at) in shortlist.into_sorted_vec() {
                crate::core::taskctl::checkpoint()?;
                let rotation = score.2;
                checked.insert((rotation, at));
                let moved = layouts[rotation].moved(at.0, at.1);
                let mut preflight = ctx.bridge().call("check_placement", json!({
                    "surface":surface,"mode":mode,"entities":ctx.to_specs(&moved.entities),"atomic":true,
                }))?;
                if can_overlay_ice
                    && preflight["preflight"]["exists"] == 0
                    && preflight["preflight"]["conflict"] != 0
                    && !preflight.list_of("conflicts").is_empty()
                    && preflight.list_of("conflicts").iter().all(|row| {
                        let r = row["reason"].as_str();
                        (r == Some("meltable") || (allow_ocean && r == Some("water")))
                            && row["name"] != "offshore-pump"
                    })
                {
                    let mut diff = Diff { add: moved.entities.clone(), remove: vec![] };
                    if super::terrain::fill_blocking_water(ctx, label, &mut preflight, &mut diff, false)? {
                        preflight = ctx.bridge().call("check_placement", json!({
                            "surface":surface,"mode":mode,"entities":ctx.to_specs(&moved.entities),"atomic":true,
                        }))?;
                    }
                }
                let p = &preflight["preflight"];
                let valid = p["ok"].as_u64().unwrap_or(0) + p["clearable"].as_u64().unwrap_or(0);
                if valid == moved.entities.len() as u64 && p["conflict"] == 0 {
                    best = Some((score, moved));
                    break;
                }
            }
            if best.as_ref().is_some_and(|((in_production_area, _, _), _)| !in_production_area) { break; }
        }
        if if is_aquilo {
            best.as_ref().is_some_and(|((in_production_area, _, _), _)| !in_production_area)
        } else {
            best.is_some()
        } {
            break;
        }
    }
    let (_, moved) = best.ok_or_else(|| {
        let note = if factory.is_some() { "（已预留本计划的总线与产线扩建位置）" } else { "" };
        Error::Command(format!("({x},{y}) 附近找不到可施工的发电位置{note}"))
    })?;
    collect_ports(next, &moved.ports, &moved.entities, ctx);
    let at = if steam {
        let pump = moved.entities.iter().find(|entity| entity.name == "offshore-pump")
            .ok_or_else(|| Error::Command("蒸汽电站布局缺少抽水泵".into()))?;
        next.params.insert("_dir".into(), json!(pump.d));
        pump.tile()
    } else {
        let (x, y, _, _) = moved.bbox();
        (x, y)
    };
    next.params.insert("_at".into(), json!(at));
    if let Some(mw) = moved.info.get("max_mw").and_then(Json::as_f64)
        .or_else(|| moved.info.get("avg_kw").and_then(Json::as_f64).map(|kw| kw / 1000.0))
    {
        if mode != "ghost" {
            delta.upsert_generators_mw.insert(label.into(), mw);
        }
    }
    Ok(Diff {
        add: moved.entities,
        remove: vec![],
    })
}

fn power_fits_at(layout: &Layout, at: Tile, grid: &Grid, banned: &[Box4], allow_meltable: bool) -> bool {
    let on_site = |(x, y): Tile| (x + at.0, y + at.1);
    let allowed = |tile| !crate::logistics::base::is_tile_in_boxes(tile, banned);
    let tile_ok = |tile| {
        let cell = grid.at(tile);
        allowed(tile) && (is_free_ch(cell) || (allow_meltable && cell == b'M'))
    };
    let entities_fit = layout.entities.iter().all(|entity| {
        if entity.name == "offshore-pump" {
            let tile = on_site(entity.tile());
            return allowed(tile) && crate::logistics::base::pump_tile_ok(grid, tile, entity.d);
        }
        entity.tiles().map(on_site).all(tile_ok)
    });
    entities_fit && layout.ports.iter().filter(|p| p.external).all(|p| tile_ok(on_site(p.outside())))
}

fn place_gleba_farm(
    ctx: &LogisticsContext,
    step: &PlanStep,
    next: &mut PlanStep,
    label: &str,
    mode: &str,
) -> Result<Diff> {
    let data = ctx.data();
    let surface = ctx.surface();
    let crop = step.params.get("crop").and_then(Json::as_str).unwrap_or("yumako");
    let (plant, soil_tiles): (&str, &[&str]) = match crop {
        "yumako" => (
            "yumako-tree",
            &["natural-yumako-soil", "artificial-yumako-soil", "overgrowth-yumako-soil"],
        ),
        "jellynut" => (
            "jellystem",
            &["natural-jellynut-soil", "artificial-jellynut-soil", "overgrowth-jellynut-soil"],
        ),
        _ => ("yumako-tree", &[]),
    };
    let layout = production::layout(&step.kind, &json!(step.params), &data)?;
    let (w, h) = layout.size();
    let (bx, by) = ctx.bus_state(None).map(|bus| (bus.x0, bus.b)).unwrap_or_else(|| {
        let (x, y) = ctx.perception.agent_center(Some(&surface), (0.0, 0.0));
        (x.floor() as i64, y.floor() as i64)
    });
    ctx.ensure_chunks(bx - 448, by - 448, bx + 448, by + 448);
    let scan = ctx.bridge().call("scan_resources", json!({
        "center": {"x": bx, "y": by},
        "radius": 512,
        "names": [plant],
        "include_plants": true,
        "limit": 16,
        "surface": surface,
    }))?;
    let mut clusters: Vec<Json> = scan.list_of("clusters").to_vec();
    clusters.sort_by(|a, b| {
        a["dist"].as_f64().unwrap_or(1e9).total_cmp(&b["dist"].as_f64().unwrap_or(1e9))
    });
    if clusters.is_empty() {
        return Err(Error::Named("PlacementError".into(), format!("512 格内未找到 {plant} 植物群落")));
    }
    let (_, banned) = ctx.zones()?;
    let can_fill = mode == "instant" && ctx.tech().recipe_enabled("landfill");
    let tower_offsets: Vec<Tile> = layout.entities.iter()
        .filter(|e| e.name == "agricultural-tower")
        .map(|e| (e.x + 1, e.y + 1))
        .collect();
    let mut last_error: Option<String> = None;
    let mut all_candidates: Vec<((bool, i64, i64, i64, i64, i64), Tile, i64, i64)> = Vec::new();

    for cluster in clusters.iter().take(8) {
        let Some(cx) = cluster["center"]["x"].as_f64().map(|v| v.floor() as i64) else { continue };
        let Some(cy) = cluster["center"]["y"].as_f64().map(|v| v.floor() as i64) else { continue };
        let (x0, y0, x1, y1) = (cx - 64, cy - 64, cx + 64, cy + 64);
        let grid = ctx.scan_grid(x0, y0, x1, y1)?;
        let rgrid = ctx.bridge().call("resource_grid", json!({
            "area": [[x0, y0], [x1, y1]],
            "ore": plant,
            "include_plants": true,
            "soil_tiles": soil_tiles,
            "surface": surface,
        }))?;
        let mut plant_tiles: Vec<Tile> = Vec::new();
        for (ry, row) in rgrid.list_of("rows").iter().enumerate() {
            let Some(s) = row.as_str() else { continue };
            for (rx, b) in s.bytes().enumerate() {
                if b == b'O' {
                    plant_tiles.push((x0 + rx as i64, y0 + ry as i64));
                }
            }
        }
        let mut soil_set: HashSet<Tile> = HashSet::new();
        for (ry, row) in rgrid.list_of("soil_rows").iter().enumerate() {
            let Some(s) = row.as_str() else { continue };
            for (rx, b) in s.bytes().enumerate() {
                if b == b'S' {
                    soil_set.insert((x0 + rx as i64, y0 + ry as i64));
                }
            }
        }
        if plant_tiles.is_empty() && soil_set.is_empty() {
            continue;
        }
        let has_soil = !soil_set.is_empty();
        let mut best_soil_here = 0i64;
        for ax in (x0 + 4)..=(x1 - 4 - w) {
            for ay in (y0 + 4)..=(y1 - 4 - h) {
                let mut water_tiles = 0i64;
                let mut fits = true;
                'check: for e in &layout.entities {
                    for (ex, ey) in e.tiles() {
                        let t = (ax + ex, ay + ey);
                        if crate::logistics::base::is_tile_in_boxes(t, &banned) {
                            fits = false;
                            break 'check;
                        }
                        let ch = grid.at(t);
                        if crate::perception::scanner::is_site_free_ch(ch) {
                            continue;
                        }
                        if can_fill && ch == b'W' {
                            water_tiles += 1;
                            if water_tiles > 32 {
                                fits = false;
                                break 'check;
                            }
                        } else {
                            fits = false;
                            break 'check;
                        }
                    }
                }
                if fits {
                    for p in layout.ports.iter().filter(|p| p.external) {
                        let (ox, oy) = p.outside();
                        let t = (ax + ox, ay + oy);
                        if crate::logistics::base::is_tile_in_boxes(t, &banned) {
                            fits = false;
                            break;
                        }
                        let ch = grid.at(t);
                        if crate::perception::scanner::is_site_free_ch(ch) {
                            continue;
                        }
                        if can_fill && ch == b'W' {
                            water_tiles += 1;
                            if water_tiles > 32 {
                                fits = false;
                                break;
                            }
                        } else {
                            fits = false;
                            break;
                        }
                    }
                }
                if !fits {
                    continue;
                }
                let harvestable = plant_tiles.iter().filter(|&&(px, py)| {
                    let inside_fp = px >= ax && px < ax + w && py >= ay && py < ay + h;
                    !inside_fp && tower_offsets.iter().any(|&(tx, ty)| {
                        (px - (ax + tx)).abs() <= 10 && (py - (ay + ty)).abs() <= 10
                    })
                }).count() as i64;
                let (full_soil_slots, center_soil_slots) = if has_soil {
                    let mut full = 0i64;
                    let mut center = 0i64;
                    for &(tx, ty) in &tower_offsets {
                        let (tcx, tcy) = (ax + tx, ay + ty);
                        for gx in -3..=3 {
                            for gy in -3..=3 {
                                if gx == 0 && gy == 0 {
                                    continue;
                                }
                                let (sx, sy) = (tcx + gx * 3, tcy + gy * 3);
                                let overlaps_fp = sx + 1 >= ax && sx - 1 < ax + w && sy + 1 >= ay && sy - 1 < ay + h;
                                if overlaps_fp || !soil_set.contains(&(sx, sy)) {
                                    continue;
                                }
                                center += 1;
                                if (-1..=1).all(|dx| (-1..=1).all(|dy| soil_set.contains(&(sx + dx, sy + dy)))) {
                                    full += 1;
                                }
                            }
                        }
                    }
                    (full, center)
                } else {
                    (0, 0)
                };
                if has_soil {
                    if center_soil_slots < 2 && harvestable < 2 {
                        continue;
                    }
                } else if harvestable < 2 {
                    continue;
                }
                best_soil_here = best_soil_here.max(full_soil_slots);
                let dist2 = (ax - bx).pow(2) + (ay - by).pow(2);
                let key = if has_soil {
                    // Prioritize rich natural-soil plots (>= 12 full 3x3 slots, up to 24), then minimal landfill, then closer to bus.
                    (full_soil_slots < 12, -full_soil_slots.min(24), -center_soil_slots.min(30), water_tiles, dist2, -harvestable)
                } else {
                    (harvestable < 4, 0, 0, water_tiles, dist2, -harvestable)
                };
                all_candidates.push((key, (ax, ay), harvestable, full_soil_slots));
            }
        }
        if has_soil && best_soil_here >= 20 {
            break;
        }
    }
    all_candidates.sort_by_key(|c| c.0);
    for (_, at, harvestable, soil_slots) in all_candidates.into_iter().take(32) {
        crate::core::taskctl::checkpoint()?;
        let moved = layout.moved(at.0, at.1);
        let mut diff = Diff { add: moved.entities.clone(), remove: vec![] };
        let mut checked = preflight(ctx, &mut diff, &surface, label, mode)?;
        if can_fill {
            if let Some(conflicts) = &mut checked {
                let has_water = conflicts.list_of("conflicts").iter().any(|row| {
                    matches!(row["reason"].as_str(), Some("meltable" | "water"))
                });
                if has_water
                    && super::terrain::fill_blocking_water(ctx, label, conflicts, &mut diff, true)?
                {
                    checked = preflight(ctx, &mut diff, &surface, label, mode)?;
                }
            }
        }
        match checked {
            None => {
                collect_ports(next, &moved.ports, &diff.add, ctx);
                next.params.insert("_at".into(), json!(at));
                next.params.insert("_harvestable_plants".into(), json!(harvestable));
                next.params.insert("_plantable_soil_slots".into(), json!(soil_slots));
                return Ok(diff);
            }
            Some(conflict) => last_error = Some(conflict.to_string()),
        }
    }
    Err(Error::Named(
        "PlacementError".into(),
        format!(
            "{plant} 群落附近找不到可施工的农业塔空位：{}",
            last_error.unwrap_or_else(|| "湿地或障碍物阻挡".into())
        ),
    ))
}

fn bridge_gleba_wetland_causeway(
    ctx: &LogisticsContext,
    label: &str,
    from: Tile,
    to: Tile,
    avoid: &crate::geometry::routers::belt_router::FxSet<Tile>,
    access: Option<&crate::geometry::routers::belt_router::FxSet<Tile>>,
) -> Result<bool> {
    use crate::geometry::terrain_math::{planet_terrain_plan, CONCRETE_ITEM};
    use std::cmp::Reverse;
    use std::collections::{BTreeMap, HashMap};

    let surface = ctx.surface();
    if crate::rules::surface_ctx::canonical_planet(&surface) != "gleba"
        || !ctx.tech().recipe_enabled("landfill")
    {
        return Ok(false);
    }
    let pad = 64;
    let x0 = from.0.min(to.0) - pad;
    let y0 = from.1.min(to.1) - pad;
    let x1 = from.0.max(to.0) + pad + 1;
    let y1 = from.1.max(to.1) + pad + 1;
    let grid = ctx.scan_grid(x0, y0, x1, y1)?;
    let (_, banned) = ctx.zones()?;
    let districts: Vec<BoxI> = ctx.with_snap(|snap| {
        snap.spatial.districts.values().map(|d| d.bounds).collect()
    }).unwrap_or_default();

    let in_bounds = |t: Tile| t.0 >= x0 && t.0 < x1 && t.1 >= y0 && t.1 < y1;
    let tile_cost = |t: Tile| -> Option<u32> {
        if t == from || t == to {
            return Some(1);
        }
        if !in_bounds(t) || avoid.contains(&t) || crate::logistics::base::is_tile_in_boxes(t, &banned) {
            return None;
        }
        let in_access = access.is_some_and(|a| a.contains(&t));
        if !in_access && districts.iter().any(|b| b.contains_tile(t)) {
            return None;
        }
        let ch = grid.at_char(t);
        if crate::perception::scanner::is_site_free_ch(ch as u8) {
            Some(1)
        } else if ch == 'W' {
            Some(45)
        } else {
            None
        }
    };

    let mut dist: HashMap<Tile, u32> = HashMap::new();
    let mut prev: HashMap<Tile, Tile> = HashMap::new();
    let mut heap: BinaryHeap<Reverse<(u32, Tile)>> = BinaryHeap::new();
    dist.insert(from, 0);
    heap.push(Reverse((0, from)));
    let mut found = false;
    let mut pops = 0usize;
    while let Some(Reverse((d, u))) = heap.pop() {
        if u == to {
            found = true;
            break;
        }
        if d > *dist.get(&u).unwrap_or(&u32::MAX) {
            continue;
        }
        pops += 1;
        if pops > 450_000 {
            break;
        }
        for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let v = (u.0 + dx, u.1 + dy);
            let Some(step_c) = tile_cost(v) else { continue };
            let nd = d.saturating_add(step_c);
            if nd < *dist.get(&v).unwrap_or(&u32::MAX) {
                dist.insert(v, nd);
                prev.insert(v, u);
                heap.push(Reverse((nd, v)));
            }
        }
    }
    if !found {
        return Ok(false);
    }

    let mut water: BTreeMap<Tile, char> = BTreeMap::new();
    let mut cur = to;
    while cur != from {
        if grid.at_char(cur) == 'W' {
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (-1, 0), (0, -1)] {
                let nb = (cur.0 + dx, cur.1 + dy);
                if in_bounds(nb)
                    && grid.at_char(nb) == 'W'
                    && !crate::logistics::base::is_tile_in_boxes(nb, &banned)
                    && (access.is_some_and(|a| a.contains(&nb))
                        || !districts.iter().any(|b| b.contains_tile(nb)))
                {
                    water.insert(nb, 'W');
                }
            }
        }
        let Some(&p) = prev.get(&cur) else { break };
        cur = p;
    }
    if water.is_empty() || water.len() > 400 {
        return Ok(false);
    }
    let plan = planet_terrain_plan(&surface, &water, &[], CONCRETE_ITEM, false)?;
    let results = super::terrain::submit(ctx, "instant", &format!("{label}:wetland-causeway"), plan.list_of("stages"))?;
    Ok(results.iter().any(|row| row["tiles"].as_u64().is_some_and(|n| n > 0)))
}

fn approach_escapes<F: Fn(Tile) -> bool>(
    exit_tile: Tile,
    approach: Tile,
    req_clear: &F,
    ug_max_gap: usize,
    ug_tiles: &HashSet<Tile>,
) -> bool {
    let mut seen: HashSet<Tile> = HashSet::from([exit_tile, approach]);
    let mut q: std::collections::VecDeque<Tile> = std::collections::VecDeque::from([approach]);
    while let Some(cur) = q.pop_front() {
        if (cur.0 - approach.0).abs() + (cur.1 - approach.1).abs() >= 14 {
            return true;
        }
        for d in [N, E, S, W] {
            let nb = add1(cur, d);
            if req_clear(nb) {
                if seen.insert(nb) {
                    q.push_back(nb);
                }
            } else if ug_max_gap > 0 && !ug_tiles.contains(&cur) {
                // Account for underground-belt hops across 1..=ug_max_gap walls
                // (e.g. a single crossing belt or heat-pipe) so valid moat exits
                // aren't falsely rejected as trapped pockets.
                let mut mid = nb;
                let mut blocked_ug = ug_tiles.contains(&mid);
                for _span in 1..=ug_max_gap {
                    let land = add1(mid, d);
                    let after = add1(land, d);
                    // An underground-belt exit on `land` facing `d` MUST continue
                    // into `after = add1(land, d)` (it cannot turn 90° on `land`
                    // or launch a second underground from a 1x1 isolated tile).
                    if !blocked_ug
                        && req_clear(land)
                        && !ug_tiles.contains(&land)
                        && req_clear(after)
                    {
                        seen.insert(land);
                        if seen.insert(after) {
                            q.push_back(after);
                        }
                        break;
                    }
                    mid = land;
                    if ug_tiles.contains(&mid) {
                        blocked_ug = true;
                    }
                }
            }
        }
    }
    false
}

fn place_pad_unloader(
    ctx: &LogisticsContext,
    step: &PlanStep,
    next: &mut PlanStep,
    label: &str,
    mode: &str,
) -> Result<Diff> {
    let surface = ctx.surface();
    let data = ctx.data();
    let item = step
        .params
        .get("item")
        .and_then(Json::as_str)
        .ok_or_else(|| Error::Value("着陆台卸货口步骤缺少 item".into()))?;
    let belt = step
        .params
        .get("belt")
        .and_then(Json::as_str)
        .unwrap_or("transport-belt");
    let inserter = step
        .params
        .get("inserter")
        .and_then(Json::as_str)
        .unwrap_or("fast-inserter");
    let pole = step
        .params
        .get("pole")
        .and_then(Json::as_str)
        .unwrap_or("medium-electric-pole");

    let store = district::store(ctx)?;
    let (pad_rect, ai_occupied, ug_tiles, ai_poles) = store.with_snapshot(Some(&surface), |snap| {
        let mut pad: Option<(i64, i64, i64, i64)> = None;
        let mut occ: HashSet<Tile> = HashSet::new();
        let mut ugs: HashSet<Tile> = HashSet::new();
        let mut poles: Vec<(f64, f64, f64)> = Vec::new();
        for a in snap.assets.assets.values() {
            if a.owner != "ai" {
                continue;
            }
            for dx in 0..a.w.max(1) {
                for dy in 0..a.h.max(1) {
                    occ.insert((a.x + dx, a.y + dy));
                }
            }
            if a.name.ends_with("underground-belt") {
                ugs.insert((a.x, a.y));
            }
            if a.name == "cargo-landing-pad" && pad.is_none() {
                pad = Some((a.x, a.y, a.w.max(8), a.h.max(8)));
            }
            if let Some(ps) = data.poles.get(&a.name) {
                poles.push((
                    a.x as f64 + a.w.max(1) as f64 / 2.0,
                    a.y as f64 + a.h.max(1) as f64 / 2.0,
                    ps.supply_distance,
                ));
            }
        }
        (pad, occ, ugs, poles)
    })?;
    let (px, py, pw, ph) = match pad_rect {
        Some(rect) => rect,
        None => {
            let report = ctx.bridge().call("landing_pads", json!({"surface": surface}))?;
            let first = report
                .list_of("pads")
                .first()
                .ok_or_else(|| Error::Command(format!("{surface} 上找不到货运着陆台，无法安装 {item} 卸货口")))?;
            let cx = first["position"]["x"]
                .as_f64()
                .or_else(|| first["x"].as_f64())
                .ok_or_else(|| Error::Command("货运着陆台坐标无效".into()))?;
            let cy = first["position"]["y"]
                .as_f64()
                .or_else(|| first["y"].as_f64())
                .ok_or_else(|| Error::Command("货运着陆台坐标无效".into()))?;
            ((cx - 4.0).round() as i64, (cy - 4.0).round() as i64, 8, 8)
        }
    };

    let bus_anchor = ctx
        .bus_state(None)
        .map(|b| (b.x0 as f64, b.b as f64))
        .unwrap_or((px as f64, py as f64));
    let banned = ctx.zones()?.1;

    // Enumerate all perimeter tiles around the 8x8 cargo-landing-pad.
    // Factorio inserter direction = pickup direction (pointing toward the pad).
    let mut cands: Vec<(i64, i64, i64)> = Vec::new();
    for k in 0..pw {
        cands.push((px + k, py - 1, N)); // North side: pick S, drop N
        cands.push((px + k, py + ph, S)); // South side: pick N, drop S
    }
    for k in 0..ph {
        cands.push((px + pw, py + k, E)); // East side: pick W, drop E
        cands.push((px - 1, py + k, W)); // West side: pick E, drop W
    }
    cands.sort_by(|&(ax, ay, ad), &(bx, by, bd)| {
        let spaced = |ix: i64, iy: i64, dir: i64| {
            let perp = if matches!(dir, N | S) {
                [(ix - 1, iy), (ix + 1, iy)]
            } else {
                [(ix, iy - 1), (ix, iy + 1)]
            };
            i64::from(perp.iter().any(|t| ai_occupied.contains(t)))
        };
        let dist2 = |ix: i64, iy: i64| {
            let dx = ix as f64 - bus_anchor.0;
            let dy = iy as f64 - bus_anchor.1;
            dx * dx + dy * dy
        };
        spaced(ax, ay, ad)
            .cmp(&spaced(bx, by, bd))
            .then_with(|| dist2(ax, ay).total_cmp(&dist2(bx, by)))
            .then_with(|| (ay, ax).cmp(&(by, bx)))
    });

    let is_aquilo = crate::rules::surface_ctx::canonical_planet(&surface) == "aquilo";
    let ug_belt = if is_aquilo {
        data.underground_for(belt).ok()
    } else {
        None
    };
    let mut last_err = String::new();
    // On Aquilo, prefer bridging each pad unloader out through a 1-tile or 2-tile underground hop
    // (`arm -> ug_in -> [1..2 gap tiles] -> ug_out -> approach`) so `belt_link` starts clear of
    // the pad and can cross an existing perimeter heat-pipe ring cleanly without trapping
    // unloaders inside walled pockets. Require the approach tile to escape into open space on
    // the first passes so an unloader never points into a sealed pocket. When all ring-1 slots
    // around the pad are crowded by pipes/heat-pipes/prior unloaders, fall back to a ring-2
    // `long-handed-inserter` reaching across ring-1 directly from the pad to a ring-4 belt.
    let can_long = data.inserters.contains_key("long-handed-inserter")
        && ctx.tech().recipe_enabled("long-handed-inserter");
    let ug_max_gap = ug_belt
        .as_deref()
        .and_then(|u| data.undergrounds.get(u))
        .map(|u| (u.max_distance - 1).clamp(0, 4) as usize)
        .unwrap_or(0);
    let mut modes: Vec<(i64, usize, bool, bool)> = Vec::new();
    if !is_aquilo {
        // Outside Aquilo, try the straight reach-1 stub first to keep the baseline layout.
        modes.push((1, 0, false, true));
    }
    if ug_belt.is_some() {
        modes.extend((1..=ug_max_gap).map(|span| (1, span, true, false)));
        modes.push((1, 0, true, false));
    } else {
        modes.push((1, 0, true, false));
    }
    if can_long {
        modes.push((2, 0, true, false));
        for span in 1..=ug_max_gap {
            modes.push((2, span, true, false));
        }
    }
    if ug_belt.is_some() {
        for span in 1..=ug_max_gap {
            modes.push((1, span, false, false));
        }
    }
    modes.push((1, 0, false, false));
    if can_long {
        modes.push((2, 0, false, false));
        for span in 1..=ug_max_gap {
            modes.push((2, span, false, false));
        }
    }
    for (reach, moat_span, require_open_approach, baseline_straight) in modes {
        let arm_name = if reach == 2 { "long-handed-inserter" } else { inserter };
        for &(cand_x, cand_y, out_dir) in &cands {
            let (ix, iy) = if reach == 2 {
                add1((cand_x, cand_y), out_dir)
            } else {
                (cand_x, cand_y)
            };
            let out_tile = if reach == 2 {
                add1(add1((ix, iy), out_dir), out_dir)
            } else {
                add1((ix, iy), out_dir)
            };
            let exit_dirs: Vec<i64> = if moat_span == 0 && !baseline_straight {
                vec![out_dir, (out_dir + 4) % 16, (out_dir + 12) % 16]
            } else {
                vec![out_dir]
            };
            for exit_dir in exit_dirs {
                let mut moat_gaps: Vec<Tile> = Vec::new();
                let (exit_tile, approach) = if moat_span > 0 {
                    let mut cur = out_tile;
                    for _ in 0..moat_span {
                        cur = add1(cur, out_dir);
                        moat_gaps.push(cur);
                    }
                    let exit = add1(cur, out_dir);
                    let appr = add1(exit, out_dir);
                    (exit, appr)
                } else {
                    (out_tile, add1(out_tile, exit_dir))
                };
                let req_clear = |t: Tile| {
                    !ai_occupied.contains(&t) && !crate::logistics::base::is_tile_in_boxes(t, &banned)
                };
                if !req_clear((ix, iy))
                    || !req_clear(out_tile)
                    || !req_clear(exit_tile)
                    || !req_clear(approach)
                    || moat_gaps.iter().any(|g| ug_tiles.contains(g))
                {
                    continue;
                }
                if require_open_approach {
                    let open_exits = [N, E, S, W]
                        .into_iter()
                        .map(|d| add1(approach, d))
                        .filter(|&nb| nb != exit_tile && req_clear(nb))
                        .count();
                    if open_exits < 1 {
                        continue;
                    }
                    // Verify `approach` escapes into open space (not trapped inside a walled pocket
                    // between the landing pad, heat-pipes, and prior unloader belts).
                    if !approach_escapes(exit_tile, approach, &req_clear, ug_max_gap, &ug_tiles) {
                        continue;
                    }
                    if reach == 1 {
                        let perp = if matches!(out_dir, N | S) {
                            [(ix - 1, iy), (ix + 1, iy)]
                        } else {
                            [(ix, iy - 1), (ix, iy + 1)]
                        };
                        if perp.iter().any(|t| ai_occupied.contains(t)) {
                            continue;
                        }
                    }
                }
                let ins_dir = (out_dir + 8) % 16;
                let mut arm = make(&data, arm_name, ix, iy, ins_dir)?;
                arm.filter = Some(item.into());
                arm.role = "pad-unloader".into();
                let mut add = vec![arm];
                if moat_span > 0 {
                    let ug = ug_belt.as_deref().unwrap();
                    let mut ug_in = make(&data, ug, out_tile.0, out_tile.1, out_dir)?;
                    ug_in.ug = Some("input".into());
                    ug_in.role = "pad-unloader".into();
                    let mut ug_out = make(&data, ug, exit_tile.0, exit_tile.1, out_dir)?;
                    ug_out.ug = Some("output".into());
                    ug_out.role = "pad-unloader".into();
                    add.push(ug_in);
                    add.push(ug_out);
                } else {
                    let mut stub = make(&data, belt, out_tile.0, out_tile.1, exit_dir)?;
                    stub.role = "pad-unloader".into();
                    add.push(stub);
                }

                let covered = ai_poles.iter().any(|&(cx, cy, sd)| {
                    (ix as f64 + 0.5 - cx).abs() <= sd && (iy as f64 + 0.5 - cy).abs() <= sd
                });
                if !covered {
                    // On Aquilo:
                    // - For ring-1 inserters (`reach == 1`), keep ring-2 (`out_tile ± perp`) clear
                    //   so fallback `long-handed-inserter` unloaders can sit in ring-2 (heated by
                    //   the ring-3 heat-pipe perimeter) and reach right over ring-1 poles. Place
                    //   the pole on a ring-1 side slot `(ix ± perp)` ONLY when the opposite ring-1
                    //   side remains open/heated for the inserter's own heat-pipe.
                    // - For ring-2 `long-handed-inserter`s (`reach == 2`), prefer `(out_tile ± perp)`
                    //   (ring-4, distance (1, 2) <= 2.5) so adjacent ring-2 `L` slots stay open.
                    let perp: Vec<Tile> = if is_aquilo {
                        if reach == 1 {
                            let (s1, s2, o1, o2) = if matches!(out_dir, N | S) {
                                ((ix + 1, iy), (ix - 1, iy), (ix + 1, out_tile.1), (ix - 1, out_tile.1))
                            } else {
                                ((ix, iy + 1), (ix, iy - 1), (out_tile.0, iy + 1), (out_tile.0, iy - 1))
                            };
                            let mut v = Vec::with_capacity(4);
                            if req_clear(s2) {
                                v.push(s1);
                            }
                            if req_clear(s1) {
                                v.push(s2);
                            }
                            v.push(o1);
                            v.push(o2);
                            if !v.contains(&s1) {
                                v.push(s1);
                            }
                            if !v.contains(&s2) {
                                v.push(s2);
                            }
                            v
                        } else if matches!(out_dir, N | S) {
                            vec![(ix + 1, out_tile.1), (ix - 1, out_tile.1), (ix + 1, iy), (ix - 1, iy)]
                        } else {
                            vec![(out_tile.0, iy + 1), (out_tile.0, iy - 1), (ix, iy + 1), (ix, iy - 1)]
                        }
                    } else if matches!(out_dir, N | S) {
                        vec![(ix + 1, iy), (ix - 1, iy), (ix + 1, out_tile.1), (ix - 1, out_tile.1)]
                    } else {
                        vec![(ix, iy + 1), (ix, iy - 1), (out_tile.0, iy + 1), (out_tile.0, iy - 1)]
                    };
                    if let Some(&(qx, qy)) = perp.iter().find(|&&(qx, qy)| {
                        req_clear((qx, qy))
                            && (qx, qy) != out_tile
                            && (qx, qy) != exit_tile
                            && (qx, qy) != approach
                            && !moat_gaps.contains(&(qx, qy))
                    }) {
                        if let Ok(mut p) = make(&data, pole, qx, qy, N) {
                            p.role = "power".into();
                            add.push(p);
                        }
                    }
                }

                let mut diff = Diff { add, remove: vec![] };
                let mut checked = preflight(ctx, &mut diff, &surface, label, mode)?;
                if mode == "instant" {
                    if let Some(conflicts) = &mut checked {
                        if conflicts
                            .list_of("conflicts")
                            .iter()
                            .any(|r| matches!(r["reason"].as_str(), Some("water" | "meltable")))
                            && super::terrain::fill_blocking_water(ctx, label, conflicts, &mut diff, false)?
                        {
                            checked = preflight(ctx, &mut diff, &surface, label, mode)?;
                        }
                    }
                }
                if let Some(conflict) = checked {
                    last_err = conflict.to_string();
                    continue;
                }
                let mut anchors: Vec<Tile> = diff
                    .add
                    .iter()
                    .filter(|e| data.poles.contains_key(&e.name))
                    .map(Entity::tile)
                    .collect();
                if anchors.is_empty() {
                    if let Some(&(cx, cy, _)) = ai_poles.iter().find(|&&(cx, cy, sd)| {
                        (ix as f64 + 0.5 - cx).abs() <= sd && (iy as f64 + 0.5 - cy).abs() <= sd
                    }) {
                        anchors.push((cx.floor() as i64, cy.floor() as i64));
                    }
                }
                if !anchors.is_empty() {
                    next.params.insert("_anchors".into(), json!(anchors));
                    next.params.insert("_field_outpost".into(), json!(true));
                }
                let port = if is_aquilo {
                    json!([{
                        "port": "out",
                        "kind": "out",
                        "tile": [exit_tile.0, exit_tile.1],
                        "at": [approach.0, approach.1],
                        "d": exit_dir,
                        "items": [item],
                    }])
                } else {
                    // Non-Aquilo stubs keep the stub belt tile as `at` so existing lane/belt
                    // readers and saved plans link from the same tile as before.
                    json!([{
                        "port": "out",
                        "kind": "out",
                        "at": [out_tile.0, out_tile.1],
                        "d": exit_dir,
                        "items": [item],
                    }])
                };
                next.params.insert("_ports".into(), port);
                return Ok(diff);
            }
        }
    }
    Err(Error::Command(format!(
        "{surface} 货运着陆台周围找不到 {item} 卸货口空位：{last_err}"
    )))
}

pub(crate) const ROCK_HARVEST_MIN_MARKED: u64 = 10;
const ROCK_RELAY_STEP_TILES: f64 = 46.0;
const ROCK_RELAY_MAX_LINK_DIST: f64 = 49.0;
const ROCK_RELAY_MAX_HOPS: usize = 2;

pub(crate) fn harvest_marked_count(harvest: &Json) -> u64 {
    harvest["ordered"].as_u64().unwrap_or(0) + harvest["already_ordered"].as_u64().unwrap_or(0)
}

fn parse_xy_point(v: &Json) -> Option<(f64, f64)> {
    if let (Some(x), Some(y)) = (v["x"].as_f64(), v["y"].as_f64()) {
        return Some((x, y));
    }
    let arr = v.as_array()?;
    if arr.len() >= 2 {
        return Some((arr[0].as_f64()?, arr[1].as_f64()?));
    }
    None
}

fn select_relay_pole(ctx: &LogisticsContext, data: &GameData) -> (String, (i64, i64)) {
    let tech = ctx.tech();
    let pole = if tech.entity_enabled("medium-electric-pole", data)
        && data.poles.contains_key("medium-electric-pole")
    {
        "medium-electric-pole".to_owned()
    } else {
        let best = tech.best("pole", data, None);
        if !best.is_empty() && data.poles.contains_key(&best) {
            best
        } else {
            "small-electric-pole".to_owned()
        }
    };
    let size = data.poles.get(&pole).map(|p| p.size).unwrap_or((1, 1));
    (pole, size)
}

/// Expand the surface construction roboport network by 1–2 linked relay roboports (each strictly
/// <= 50 tiles from an existing roboport so they merge into the same logistic network) toward the
/// densest uncovered rock cluster within 160 tiles, connect power, and re-run `harvest_rocks`.
/// Caller must hold `lock_game_mutation` on `surface`.
pub(crate) fn expand_rock_harvest_roboport(
    ctx: &LogisticsContext,
    surface: &str,
    item: &str,
    max_rocks: i64,
    mode: &str,
    banned: &[Box4],
    initial_harvest: &Json,
    settle: std::time::Duration,
) -> Result<(Json, Vec<Json>)> {
    let mut harvest = initial_harvest.clone();
    let mut relays = Vec::new();
    let data = ctx.data();
    if !ctx.tech().entity_enabled("roboport", &data) {
        return Ok((harvest, relays));
    }
    let (pole_name, (pw, ph)) = select_relay_pole(ctx, &data);
    let mut extra_ports: Vec<(f64, f64)> = Vec::new();
    let bridge = ctx.bridge();
    let store = district::store(ctx)?;

    for hop in 0..ROCK_RELAY_MAX_HOPS {
        if harvest["ok"] != true || harvest_marked_count(&harvest) >= ROCK_HARVEST_MIN_MARKED {
            break;
        }
        let mut ports: Vec<(f64, f64)> = harvest
            .list_of("roboports")
            .iter()
            .filter_map(parse_xy_point)
            .collect();
        for &ep in &extra_ports {
            if ports
                .iter()
                .all(|&(px, py)| (px - ep.0).abs() >= 1.0 || (py - ep.1).abs() >= 1.0)
            {
                ports.push(ep);
            }
        }
        if ports.is_empty() {
            ports = store.with_snapshot(Some(surface), |snap| {
                snap.assets
                    .assets
                    .values()
                    .filter(|a| a.owner == "ai" && a.name == "roboport")
                    .map(|a| (a.x as f64 + 2.0, a.y as f64 + 2.0))
                    .collect::<Vec<_>>()
            })?;
        }
        if ports.is_empty() {
            break;
        }

        let raw_outside: Vec<(f64, f64)> = harvest
            .list_of("outside_rocks")
            .iter()
            .filter_map(parse_xy_point)
            .filter(|&(rx, ry)| {
                ports
                    .iter()
                    .all(|&(px, py)| (rx - px).abs() > 54.0 || (ry - py).abs() > 54.0)
            })
            .collect();
        let near_outside: Vec<(f64, f64)> = raw_outside
            .iter()
            .copied()
            .filter(|&(rx, ry)| {
                ports
                    .iter()
                    .any(|&(px, py)| (rx - px).hypot(ry - py) <= 160.0)
            })
            .collect();
        let outside = if near_outside.is_empty() {
            raw_outside
        } else {
            near_outside
        };

        // Rank (anchor, unit_dir) pairs by how many uncovered rocks fall into the new roboport's
        // 55-tile construction square (plus 2-hop 101-tile lookahead).
        let mut dir_candidates: Vec<(i64, (f64, f64), (f64, f64))> = Vec::new();
        if !outside.is_empty() {
            for &(ax, ay) in &ports {
                for step in 0..16usize {
                    let angle = (step as f64) * std::f64::consts::TAU / 16.0;
                    let (ux, uy) = (angle.cos(), angle.sin());
                    let (tx, ty) = (
                        ax + ux * ROCK_RELAY_STEP_TILES,
                        ay + uy * ROCK_RELAY_STEP_TILES,
                    );
                    let mut one_hop = 0i64;
                    let mut two_hop = 0i64;
                    for &(rx, ry) in &outside {
                        let cheb = (rx - tx).abs().max((ry - ty).abs());
                        if cheb <= 54.0 {
                            one_hop += 1;
                        } else if cheb <= 101.0 {
                            two_hop += 1;
                        }
                    }
                    let score = one_hop * 100 + two_hop * 10;
                    if score > 0 {
                        dir_candidates.push((score, (ax, ay), (ux, uy)));
                    }
                }
            }
            dir_candidates.sort_by_key(|c| std::cmp::Reverse(c.0));
        }
        if dir_candidates.is_empty() {
            let anchor = ports[0];
            for step in 0..8usize {
                let angle = (step as f64) * std::f64::consts::TAU / 8.0;
                dir_candidates.push((1, anchor, (angle.cos(), angle.sin())));
            }
        }

        const JITTER: &[(i64, i64)] = &[
            (0, 0),
            (2, 0),
            (-2, 0),
            (0, 2),
            (0, -2),
            (4, 0),
            (-4, 0),
            (0, 4),
            (0, -4),
            (4, 4),
            (-4, 4),
            (4, -4),
            (-4, -4),
            (6, 0),
            (-6, 0),
            (0, 6),
            (0, -6),
        ];

        let mut checks = 0usize;
        let mut chosen: Option<((f64, f64), (f64, f64), Vec<Entity>)> = None;

        'search: for &(_, (ax, ay), (ux, uy)) in dir_candidates.iter().take(8) {
            if checks >= 48 {
                break;
            }
            for step_dist in [ROCK_RELAY_STEP_TILES, 36.0] {
                if checks >= 48 {
                    break 'search;
                }
                let base_rx = (ax + ux * step_dist - 2.0).round() as i64;
                let base_ry = (ay + uy * step_dist - 2.0).round() as i64;
                for &(ox, oy) in JITTER {
                    if checks >= 48 {
                        break 'search;
                    }
                    let (rx, ry) = (base_rx + ox, base_ry + oy);
                    let (cx, cy) = (rx as f64 + 2.0, ry as f64 + 2.0);
                    let dx = (cx - ax).abs();
                    let dy = (cy - ay).abs();
                    // Hard same-logistic-network invariant: strictly <= 49 Chebyshev and <= 50 Euclidean.
                    if dx > ROCK_RELAY_MAX_LINK_DIST
                        || dy > ROCK_RELAY_MAX_LINK_DIST
                        || dx.hypot(dy) > 50.0
                        || dx.max(dy) < 18.0
                    {
                        continue;
                    }
                    if ports
                        .iter()
                        .any(|&(px, py)| (cx - px).abs() < 6.0 && (cy - py).abs() < 6.0)
                    {
                        continue;
                    }
                    let port = Entity::new("roboport", rx, ry, 4, 4, N).role("rock-relay");
                    if port
                        .tiles()
                        .any(|t| crate::logistics::base::is_tile_in_boxes(t, banned))
                    {
                        continue;
                    }
                    let pole_spots = [
                        (rx - pw, ry + 2),
                        (rx + 4, ry + 2),
                        (rx + 2, ry - ph),
                        (rx + 2, ry + 4),
                        (rx - pw, ry),
                        (rx + 4, ry),
                        (rx, ry - ph),
                        (rx, ry + 4),
                    ];
                    let mut port_verified_clear = false;
                    let mut tried_poles = 0usize;
                    for &(px, py) in &pole_spots {
                        if checks >= 48 || tried_poles >= 3 {
                            break;
                        }
                        let pole = Entity::new(&pole_name, px, py, pw, ph, N).role("rock-relay");
                        if pole
                            .tiles()
                            .any(|t| crate::logistics::base::is_tile_in_boxes(t, banned))
                        {
                            continue;
                        }
                        tried_poles += 1;
                        let candidate = vec![port.clone(), pole];
                        checks += 1;
                        let check = bridge.call(
                            "check_placement",
                            json!({
                                "surface": surface,
                                "mode": mode,
                                "entities": ctx.to_specs(&candidate),
                            }),
                        )?;
                        let clear = check["preflight"]["conflict"].as_u64() == Some(0)
                            && check["preflight"]["player_block"].as_u64().unwrap_or(0) == 0;
                        if clear {
                            chosen = Some(((ax, ay), (cx, cy), candidate));
                            break 'search;
                        }
                        if !port_verified_clear && checks < 48 {
                            checks += 1;
                            let port_only = bridge.call(
                                "check_placement",
                                json!({
                                    "surface": surface,
                                    "mode": mode,
                                    "entities": ctx.to_specs(std::slice::from_ref(&port)),
                                }),
                            )?;
                            let port_ok = port_only["preflight"]["conflict"].as_u64() == Some(0)
                                && port_only["preflight"]["player_block"].as_u64().unwrap_or(0) == 0;
                            if !port_ok {
                                break;
                            }
                            port_verified_clear = true;
                        }
                    }
                }
            }
        }

        let Some(((ax, ay), (cx, cy), ents)) = chosen else {
            break;
        };
        let label = format!("rock-relay:{surface}:{}", hop + 1);
        let reply = bridge.call(
            "build",
            json!({
                "entities": ctx.to_specs(&ents),
                "label": label,
                "mode": mode,
                "surface": surface,
                "atomic": true,
            }),
        )?;
        if reply["accepted"] != true {
            break;
        }
        let Some(job) = reply["job"].as_i64() else {
            break;
        };
        let job_state = ctx.wait_job(job, 120.0)?;
        let built = matches!(job_state["state"].as_str(), Some("done" | "gone"));
        if !built {
            break;
        }
        let mut tx = WorldTransaction::new(&label);
        tx.upsert_assets = entities_to_asset_records(
            &entlikes(&ents),
            "ai",
            &ctx.active_district_id(),
            &label,
            &label,
            false,
        );
        store.commit_tx(&tx, Some(surface))?;
        extra_ports.push((cx, cy));

        let mut link_ok = Json::Null;
        if surface == ctx.surface() {
            if let Ok(link_res) = super::power::link(ctx, mode, 512.0, false, true) {
                link_ok = link_res["ok"].clone();
            }
        }
        if !settle.is_zero() {
            std::thread::sleep(settle);
        }
        harvest = bridge.call(
            "harvest_rocks",
            json!({
                "surface": surface,
                "item": item,
                "max_rocks": max_rocks,
                "protected": banned,
            }),
        )?;
        relays.push(json!({
            "hop": hop + 1,
            "label": label,
            "job": job,
            "anchor": [ax, ay],
            "center": [cx, cy],
            "distance": ((cx - ax).hypot(cy - ay) * 10.0).round() / 10.0,
            "pole": pole_name,
            "power_link_ok": link_ok,
            "marked_after": harvest_marked_count(&harvest),
        }));
    }

    Ok((harvest, relays))
}

fn place_rock_unloader(
    ctx: &LogisticsContext,
    step: &PlanStep,
    next: &mut PlanStep,
    label: &str,
    mode: &str,
) -> Result<Diff> {
    let surface = ctx.surface();
    let data = ctx.data();
    let item = step
        .params
        .get("item")
        .and_then(Json::as_str)
        .unwrap_or("tungsten-ore");
    let belt = step
        .params
        .get("belt")
        .and_then(Json::as_str)
        .unwrap_or("transport-belt");
    let inserter = step
        .params
        .get("inserter")
        .and_then(Json::as_str)
        .unwrap_or("fast-inserter");
    let pole = step
        .params
        .get("pole")
        .and_then(Json::as_str)
        .unwrap_or("medium-electric-pole");
    let max_rocks = step
        .params
        .get("max_rocks")
        .and_then(Json::as_i64)
        .unwrap_or(45);

    let (_, banned) = ctx.zones()?;
    let mut harvest = ctx.bridge().call(
        "harvest_rocks",
        json!({
            "surface": surface,
            "item": item,
            "max_rocks": max_rocks,
            "protected": banned,
        }),
    )?;
    if harvest["ok"] != true {
        return Err(Error::Command(format!(
            "{surface} 无法调度建筑机器人开采火山岩（{}）",
            harvest["reason"].as_str().unwrap_or("unknown")
        )));
    }
    if harvest_marked_count(&harvest) < ROCK_HARVEST_MIN_MARKED {
        let (expanded, relays) = expand_rock_harvest_roboport(
            ctx,
            &surface,
            item,
            max_rocks,
            mode,
            &banned,
            &harvest,
            std::time::Duration::from_millis(250),
        )?;
        if expanded["ok"] == true {
            harvest = expanded;
        }
        if !relays.is_empty() {
            next.params.insert("_rock_harvest_relays".into(), json!(relays));
        }
    }
    let mut chests: Vec<(i64, i64, i64)> = harvest
        .list_of("chests")
        .iter()
        .filter_map(|c| {
            Some((
                c["x"].as_i64()?,
                c["y"].as_i64()?,
                c["item_count"].as_i64().unwrap_or(0),
            ))
        })
        .collect();
    if chests.is_empty() {
        return Err(Error::Command(format!(
            "{surface} 建筑机器人网络缺少存储箱（storage-chest），无法回收火山岩 {item}"
        )));
    }

    let store = district::store(ctx)?;
    let (ai_occupied, ai_poles) = store.with_snapshot(Some(&surface), |snap| {
        let mut occ: HashSet<Tile> = HashSet::new();
        let mut poles: Vec<(f64, f64, f64)> = Vec::new();
        for a in snap.assets.assets.values() {
            if a.owner != "ai" {
                continue;
            }
            for dx in 0..a.w.max(1) {
                for dy in 0..a.h.max(1) {
                    occ.insert((a.x + dx, a.y + dy));
                }
            }
            if let Some(ps) = data.poles.get(&a.name) {
                poles.push((
                    a.x as f64 + a.w.max(1) as f64 / 2.0,
                    a.y as f64 + a.h.max(1) as f64 / 2.0,
                    ps.supply_distance,
                ));
            }
        }
        (occ, poles)
    })?;

    // Each candidate specifies (inserters: (x, y, dir), belts: (x, y, dir), out_tile, out_dir).
    // Prefer dual-chest collectors when two storage chests sit side-by-side so robots can drop
    // into either chest without stranding ore.
    let mut cands: Vec<(Vec<(i64, i64, i64)>, Vec<(i64, i64, i64)>, Tile, i64)> = Vec::new();
    let chest_set: HashSet<Tile> = chests.iter().map(|&(x, y, _)| (x, y)).collect();
    for &(cx, cy, _) in &chests {
        if chest_set.contains(&(cx + 1, cy)) {
            // South side collector -> East or West
            cands.push((
                vec![(cx, cy + 1, N), (cx + 1, cy + 1, N)],
                vec![(cx, cy + 2, E), (cx + 1, cy + 2, E), (cx + 2, cy + 2, E)],
                (cx + 2, cy + 2),
                E,
            ));
            cands.push((
                vec![(cx, cy + 1, N), (cx + 1, cy + 1, N)],
                vec![(cx + 1, cy + 2, W), (cx, cy + 2, W), (cx - 1, cy + 2, W)],
                (cx - 1, cy + 2),
                W,
            ));
            // North side collector -> East or West
            cands.push((
                vec![(cx, cy - 1, S), (cx + 1, cy - 1, S)],
                vec![(cx, cy - 2, E), (cx + 1, cy - 2, E), (cx + 2, cy - 2, E)],
                (cx + 2, cy - 2),
                E,
            ));
            cands.push((
                vec![(cx, cy - 1, S), (cx + 1, cy - 1, S)],
                vec![(cx + 1, cy - 2, W), (cx, cy - 2, W), (cx - 1, cy - 2, W)],
                (cx - 1, cy - 2),
                W,
            ));
        }
        if chest_set.contains(&(cx, cy + 1)) {
            // East side collector -> South or North
            cands.push((
                vec![(cx + 1, cy, W), (cx + 1, cy + 1, W)],
                vec![(cx + 2, cy, S), (cx + 2, cy + 1, S), (cx + 2, cy + 2, S)],
                (cx + 2, cy + 2),
                S,
            ));
            cands.push((
                vec![(cx + 1, cy, W), (cx + 1, cy + 1, W)],
                vec![(cx + 2, cy + 1, N), (cx + 2, cy, N), (cx + 2, cy - 1, N)],
                (cx + 2, cy - 1),
                N,
            ));
            // West side collector -> South or North
            cands.push((
                vec![(cx - 1, cy, E), (cx - 1, cy + 1, E)],
                vec![(cx - 2, cy, S), (cx - 2, cy + 1, S), (cx - 2, cy + 2, S)],
                (cx - 2, cy + 2),
                S,
            ));
            cands.push((
                vec![(cx - 1, cy, E), (cx - 1, cy + 1, E)],
                vec![(cx - 2, cy + 1, N), (cx - 2, cy, N), (cx - 2, cy - 1, N)],
                (cx - 2, cy - 1),
                N,
            ));
        }
    }
    // Single-chest fallback, preferring chests that already hold the target item.
    chests.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| (a.0, a.1).cmp(&(b.0, b.1))));
    for &(cx, cy, _) in &chests {
        for (ix, iy, out_dir) in [
            (cx, cy + 1, S),
            (cx, cy - 1, N),
            (cx + 1, cy, E),
            (cx - 1, cy, W),
        ] {
            let ot = add1((ix, iy), out_dir);
            let ins_dir = (out_dir + 8) % 16;
            cands.push((vec![(ix, iy, ins_dir)], vec![(ot.0, ot.1, out_dir)], ot, out_dir));
        }
    }

    let pole_supply = data
        .poles
        .get(pole)
        .map(|p| p.supply_distance)
        .unwrap_or(3.5);
    let mut last_err = String::new();
    for (arms, belts, out_tile, out_dir) in cands {
        let approach = add1(out_tile, out_dir);
        let used: HashSet<Tile> = arms
            .iter()
            .map(|&(x, y, _)| (x, y))
            .chain(belts.iter().map(|&(x, y, _)| (x, y)))
            .collect();
        if used.iter().any(|t| ai_occupied.contains(t) || crate::logistics::base::is_tile_in_boxes(*t, &banned))
            || ai_occupied.contains(&approach)
            || crate::logistics::base::is_tile_in_boxes(approach, &banned)
        {
            continue;
        }
        let mut add = Vec::new();
        for &(ix, iy, dir) in &arms {
            let mut arm = make(&data, inserter, ix, iy, dir)?;
            arm.filter = Some(item.into());
            arm.role = "rock-unloader".into();
            add.push(arm);
        }
        for &(bx, by, dir) in &belts {
            let mut seg = make(&data, belt, bx, by, dir)?;
            seg.role = "rock-unloader".into();
            add.push(seg);
        }
        let all_powered = arms.iter().all(|&(ix, iy, _)| {
            ai_poles.iter().any(|&(cx, cy, sd)| {
                (ix as f64 + 0.5 - cx).abs() <= sd && (iy as f64 + 0.5 - cy).abs() <= sd
            })
        });
        if !all_powered {
            let (ax, ay) = (arms[0].0, arms[0].1);
            let mut pole_cands: Vec<(i64, i64, f64)> = Vec::new();
            for dx in -3..=3 {
                for dy in -3..=3 {
                    let q = (ax + dx, ay + dy);
                    if used.contains(&q)
                        || q == approach
                        || ai_occupied.contains(&q)
                        || crate::logistics::base::is_tile_in_boxes(q, &banned)
                    {
                        continue;
                    }
                    let covers_all = arms.iter().all(|&(ix, iy, _)| {
                        (ix - q.0).abs() as f64 <= pole_supply && (iy - q.1).abs() as f64 <= pole_supply
                    });
                    if !covers_all {
                        continue;
                    }
                    let min_wire = ai_poles
                        .iter()
                        .map(|&(cx, cy, _)| (q.0 as f64 + 0.5 - cx).hypot(q.1 as f64 + 0.5 - cy))
                        .fold(f64::INFINITY, f64::min);
                    pole_cands.push((q.0, q.1, min_wire));
                }
            }
            pole_cands.sort_by(|a, b| a.2.total_cmp(&b.2).then_with(|| (a.0, a.1).cmp(&(b.0, b.1))));
            if let Some(&(qx, qy, _)) = pole_cands.first() {
                if let Ok(mut p) = make(&data, pole, qx, qy, N) {
                    p.role = "power".into();
                    add.push(p);
                }
            }
        }
        let mut diff = Diff { add, remove: vec![] };
        if let Some(conflict) = preflight(ctx, &mut diff, &surface, label, mode)? {
            last_err = conflict.to_string();
            continue;
        }
        next.params.insert(
            "_ports".into(),
            json!([{
                "port": "out",
                "kind": "out",
                "tile": [out_tile.0, out_tile.1],
                "at": [approach.0, approach.1],
                "d": out_dir,
                "items": [item],
            }]),
        );
        return Ok(diff);
    }
    Err(Error::Command(format!(
        "{surface} 存储箱周围找不到 {item} 火山岩卸料口空位：{last_err}"
    )))
}

fn route_belt_link(ctx: &LogisticsContext, plan: &Plan, step: &PlanStep, label: &str, mode: &str) -> Result<Diff> {
    let params = json!(step.params);
    let port = |end: &str, key: &str, plan_key: &str, at_key: &str, dir_key: &str| -> Result<(Tile, i64)> {
        if let (Some(at_val), Some(d)) = (
            params.get(at_key),
            params.get(dir_key).and_then(Json::as_i64),
        ) {
            if let Ok(at) = serde_json::from_value::<Tile>(at_val.clone()) {
                return Ok((at, d));
            }
        }
        let id = params[end].as_str().ok_or_else(|| Error::Command(format!("传送带连接缺少 {end}")))?;
        let name = params[key].as_str().ok_or_else(|| Error::Command(format!("传送带连接缺少 {key}")))?;
        let parent = if let Some(pid) = params.get(plan_key).and_then(Json::as_str) {
            let surface = ctx.surface();
            let store = district::store(ctx)?;
            store
                .plans(Some(&surface))?
                .get(pid)
                .and_then(|rec| rec.plan.step(id).cloned())
                .ok_or_else(|| Error::Command(format!("计划 {pid} 中没有步骤 {id}")))?
        } else {
            plan.step(id)
                .cloned()
                .ok_or_else(|| Error::Command(format!("没有步骤 {id}")))?
        };
        let ports = parent.params.get("_ports").and_then(Json::as_array);
        let outlet = ports.into_iter().flatten().find(|port| port["port"] == name)
            .ok_or_else(|| Error::Command(format!("{id} 的 {name} 口还未定位")))?;
        let at = serde_json::from_value(outlet["at"].clone())?;
        let d = outlet["d"].as_i64().ok_or_else(|| Error::Command(format!("{id} 的端口方向无效")))?;
        Ok((at, d))
    };
    let (from, in_dir) = port("from", "from_port", "_from_plan", "_from_at", "_from_dir")?;
    let (to, out_dir) = port("to", "to_port", "_to_plan", "_to_at", "_to_dir")?;
    let belt = params["belt"].as_str().ok_or_else(|| Error::Command("缺少连接传送带档位".into()))?;
    let mut avoid: crate::geometry::routers::belt_router::FxSet<Tile> = Default::default();
    for s in &plan.steps {
        if let Some(ports) = s.params.get("_ports").and_then(Json::as_array) {
            for p in ports {
                if let Ok(at) = serde_json::from_value::<Tile>(p["at"].clone()) {
                    if at != from && at != to {
                        avoid.insert(at);
                        if let Some(d) = p["d"].as_i64() {
                            let step_dir = if p["kind"] == "in" { (d + 8) % 16 } else { d };
                            let adj = add1(at, step_dir);
                            if adj != from && adj != to {
                                avoid.insert(adj);
                            }
                        }
                    }
                }
            }
        }
    }
    let mut access = ctx.district_port_access(from, Some(in_dir));
    if let Some(approach) = ctx.district_port_access(to, Some((out_dir + 8) % 16)) {
        access.get_or_insert_with(Default::default).extend(approach);
    }
    let surface = ctx.surface();
    let is_aquilo = crate::rules::surface_ctx::canonical_planet(&surface) == "aquilo";
    // On Aquilo, prevent belt_links from sandwiching an existing fluid pipe that already
    // has one side occupied, threading through narrow 1-tile gaps between `solar-panel`
    // rows where heat-pipes cannot reach underground belts, or hugging the `cargo-landing-pad`
    // perimeter with non-pad belts (such as `fuel-line`) that would wall off later pad unloaders
    // (all relaxed automatically if no wider route exists).
    let mut pipe_halo: Vec<Tile> = Vec::new();
    if is_aquilo {
        if let Some((pipes, solar_tiles, pad_boxes, occ)) = ctx.with_snap(|snap| {
            let mut pipes: Vec<Tile> = Vec::new();
            let mut solar_tiles: Vec<Tile> = Vec::new();
            let mut pad_boxes: Vec<(i64, i64, i64, i64)> = Vec::new();
            let mut occ: std::collections::HashSet<Tile> = std::collections::HashSet::new();
            for a in snap.assets.assets.values() {
                if a.name == "heat-pipe" {
                    continue;
                }
                if matches!(a.name.as_str(), "pipe" | "pipe-to-ground") {
                    pipes.push((a.x, a.y));
                }
                if a.name == "cargo-landing-pad" {
                    pad_boxes.push((a.x, a.y, a.w.max(8), a.h.max(8)));
                }
                for dx in 0..a.w.max(1) {
                    for dy in 0..a.h.max(1) {
                        let t = (a.x + dx, a.y + dy);
                        occ.insert(t);
                        if a.name == "solar-panel" {
                            solar_tiles.push(t);
                        }
                    }
                }
            }
            (pipes, solar_tiles, pad_boxes, occ)
        }) {
            for (px, py) in pipes {
                for (dx, dy) in [(0, -1), (0, 1), (-1, 0), (1, 0)] {
                    let opp = (px - dx, py - dy);
                    if !occ.contains(&opp) {
                        continue;
                    }
                    let nb = (px + dx, py + dy);
                    if (nb.0 - from.0).abs() + (nb.1 - from.1).abs() > 2
                        && (nb.0 - to.0).abs() + (nb.1 - to.1).abs() > 2
                        && avoid.insert(nb)
                    {
                        pipe_halo.push(nb);
                    }
                }
            }
            for (sx, sy) in solar_tiles {
                for (dx, dy) in [(0, -1), (0, 1), (-1, 0), (1, 0)] {
                    let gap = (sx + dx, sy + dy);
                    if occ.contains(&gap) {
                        continue;
                    }
                    let far = (sx + 2 * dx, sy + 2 * dy);
                    if occ.contains(&far)
                        && (gap.0 - from.0).abs() + (gap.1 - from.1).abs() > 2
                        && (gap.0 - to.0).abs() + (gap.1 - to.1).abs() > 2
                        && avoid.insert(gap)
                    {
                        pipe_halo.push(gap);
                    }
                }
            }
            for (px, py, pw, ph) in pad_boxes {
                let in_apron = |t: Tile| {
                    t.0 >= px - 5 && t.0 < px + pw + 5 && t.1 >= py - 5 && t.1 < py + ph + 5
                };
                if in_apron(from) || in_apron(to) {
                    // Even for a pad-unloader's own belt link, keep the 2-tile landing-pad
                    // perimeter ring free (inserter row 1 + output belt row 2, outside the
                    // link's own exit/entry tiles) so one unloader belt never hugs the south
                    // or east pad face and blocks later pad unloaders (e.g. p5 LDS + RF).
                    for y in (py - 2)..(py + ph + 2) {
                        for x in (px - 2)..(px + pw + 2) {
                            if x >= px && x < px + pw && y >= py && y < py + ph {
                                continue;
                            }
                            if (x - from.0).abs() + (y - from.1).abs() <= 3
                                || (x - to.0).abs() + (y - to.1).abs() <= 3
                            {
                                continue;
                            }
                            if avoid.insert((x, y)) {
                                pipe_halo.push((x, y));
                            }
                        }
                    }
                    continue;
                }
                for y in (py - 4)..(py + ph + 4) {
                    for x in (px - 4)..(px + pw + 4) {
                        if x >= px && x < px + pw && y >= py && y < py + ph {
                            continue;
                        }
                        if avoid.insert((x, y)) {
                            pipe_halo.push((x, y));
                        }
                    }
                }
            }
        }
    }
    let mut bridged = false;
    let mut relaxed_pipe_halo = false;
    let mut last_diff: Option<Diff> = None;
    for _attempt in 0..8 {
        crate::core::taskctl::checkpoint()?;
        let supplier = Supplier::new(ctx.clone())?;
        let mut add = match supplier.route_smart_with_access(belt, from, in_dir, to, out_dir, &[], &avoid, None, false, access.as_ref()) {
            Ok(ents) => ents,
            Err(err) if !relaxed_pipe_halo && !pipe_halo.is_empty() && crate::logistics::mining::is_supply_err(&err) => {
                relaxed_pipe_halo = true;
                for t in &pipe_halo {
                    avoid.remove(t);
                }
                continue;
            }
            Err(err) if !bridged && mode == "instant" && crate::logistics::mining::is_supply_err(&err) => {
                bridged = true;
                if bridge_gleba_wetland_causeway(ctx, label, from, to, &avoid, access.as_ref())? {
                    Supplier::new(ctx.clone())?.route_smart_with_access(belt, from, in_dir, to, out_dir, &[], &avoid, None, false, access.as_ref())?
                } else {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        };
        // Keep the proven T-era 1-tile thermal belt routing geometry on every stage so
        // heat-pipes and parallel fluid branches stay routable.
        if is_aquilo {
            add = insert_aquilo_belt_thermal_gates(&ctx.data(), belt, add)?;
        }
        let mut diff = Diff { add, remove: vec![] };
        let Some(conflicts) = preflight(ctx, &mut diff, &surface, label, mode)? else {
            return Ok(diff);
        };
        let mut wf = conflicts.clone();
        if mode == "instant"
            && conflicts.list_of("conflicts").iter().any(|r| matches!(r["reason"].as_str(), Some("water" | "meltable")))
        {
            if super::terrain::fill_blocking_water(ctx, label, &mut wf, &mut diff, false)? {
                if preflight(ctx, &mut diff, &surface, label, mode)?.is_none() {
                    return Ok(diff);
                }
            } else if !bridged
                && crate::rules::surface_ctx::canonical_planet(&surface) == "gleba"
                && bridge_gleba_wetland_causeway(ctx, label, from, to, &avoid, access.as_ref())?
            {
                bridged = true;
                continue;
            }
        }
        let before = avoid.len();
        for row in conflicts
            .list_of("conflicts")
            .iter()
            .chain(wf.list_of("other_obstructions").iter())
            .chain(wf.list_of("other_cliffs").iter())
        {
            let is_cliff = row["reason"] == "cliff";
            let mut mark = |x: f64, y: f64| {
                let t = (x.floor() as i64, y.floor() as i64);
                if t != from && t != to {
                    avoid.insert(t);
                }
                if is_cliff {
                    for dx in -1..=1 {
                        for dy in -1..=1 {
                            let nb = (t.0 + dx, t.1 + dy);
                            if nb != from && nb != to {
                                avoid.insert(nb);
                            }
                        }
                    }
                }
            };
            if let (Some(x), Some(y)) = (row["x"].as_f64(), row["y"].as_f64()) {
                mark(x, y);
            }
            if let (Some(x), Some(y)) = (row["at"]["x"].as_f64(), row["at"]["y"].as_f64()) {
                mark(x, y);
            }
        }
        last_diff = Some(diff);
        if avoid.len() == before {
            break;
        }
    }
    Ok(last_diff.unwrap_or_default())
}

/// On Aquilo, insert aligned 1-tile underground pass-through gates at `x % 16 == 0`
/// (horizontal runs) and `y % 16 == 0` (vertical runs) along `belt_link` runs so long
/// solid-fuel belts never seal off south-side booster heating-towers from the modules north
/// of the belt (aligned with `PipeRouter::insert_thermal_gates`).
fn insert_aquilo_belt_thermal_gates(data: &GameData, belt: &str, path: Vec<Entity>) -> Result<Vec<Entity>> {
    if path.len() < 5 {
        return Ok(path);
    }
    let ug = data.underground_for(belt)?;
    let tile_to_idx: HashMap<Tile, usize> = path
        .iter()
        .enumerate()
        .map(|(i, e)| (e.tile(), i))
        .collect();
    let mut out = path;
    let mut removed = vec![false; out.len()];
    let mut i = 2usize;
    while i + 2 < out.len() {
        if removed[i - 1]
            || removed[i]
            || removed[i + 1]
            || out[i - 2].name != belt
            || out[i - 1].name != belt
            || out[i].name != belt
            || out[i + 1].name != belt
            || out[i + 2].name != belt
        {
            i += 1;
            continue;
        }
        let d = out[i].d;
        if out[i - 1].d != d || out[i + 1].d != d {
            i += 1;
            continue;
        }
        let (t_m2, t_m1, t0, t_p1, t_p2) = (
            out[i - 2].tile(),
            out[i - 1].tile(),
            out[i].tile(),
            out[i + 1].tile(),
            out[i + 2].tile(),
        );
        if add(t_m2, d, 1) != t_m1
            || add(t_m1, d, 1) != t0
            || add(t0, d, 1) != t_p1
            || add(t_p1, d, 1) != t_p2
        {
            i += 1;
            continue;
        }
        let aligned = if d == E || d == W {
            t0.0.rem_euclid(16) == 0
        } else {
            t0.1.rem_euclid(16) == 0
        };
        if !aligned {
            i += 1;
            continue;
        }
        let touches_extra = [t_m1, t0, t_p1].iter().any(|&t| {
            [N, E, S, W].iter().any(|&nd| {
                let nb = add(t, nd, 1);
                tile_to_idx
                    .get(&nb)
                    .is_some_and(|&j| j < i - 2 || j > i + 2)
            })
        });
        if touches_extra {
            i += 1;
            continue;
        }
        let role = out[i].role.clone();
        let mut inp = make(data, &ug, t_m1.0, t_m1.1, d)?.role(&role);
        inp.ug = Some("input".into());
        let mut outp = make(data, &ug, t_p1.0, t_p1.1, d)?.role(&role);
        outp.ug = Some("output".into());
        out[i - 1] = inp;
        removed[i] = true;
        out[i + 1] = outp;
        i += 3;
    }
    Ok(out
        .into_iter()
        .enumerate()
        .filter_map(|(idx, e)| (!removed[idx]).then_some(e))
        .collect())
}


#[cfg(test)]
mod wall_tests {
    use super::{open_blocking_walls, Diff, MAX_OPENED_WALL_TILES};
    use serde_json::json;

    fn wall(x: f64, y: f64) -> serde_json::Value {
        json!({"name":"transport-belt","x":x,"y":y,"reason":"ai_entity","what":"stone-wall","at":{"x":x,"y":y}})
    }

    #[test]
    fn opens_only_the_ai_walls_a_crossing_belt_hits() {
        let mut diff = Diff::default();
        let conflicts = vec![
            wall(133.5, 82.5),
            wall(133.5, 82.5),
            json!({"reason":"ai_entity","what":"small-electric-pole","at":{"x":10.5,"y":4.5}}),
            json!({"reason":"human_entity","what":"stone-wall","at":{"x":20.5,"y":4.5}}),
            json!({"reason":"water","at":{"x":1.5,"y":1.5}}),
        ];
        assert!(open_blocking_walls(&mut diff, &conflicts));
        assert_eq!(diff.remove.len(), 1);
        assert_eq!((diff.remove[0].name.as_str(), diff.remove[0].x, diff.remove[0].y), ("stone-wall", 133, 82));
        // A second pass over the same conflicts queues nothing new.
        assert!(!open_blocking_walls(&mut diff, &conflicts));
    }

    #[test]
    fn leaves_a_perimeter_alone_when_the_module_would_sit_on_it() {
        let mut diff = Diff::default();
        let conflicts: Vec<_> = (0..=MAX_OPENED_WALL_TILES).map(|i| wall(100.5 + i as f64, 50.5)).collect();
        assert!(!open_blocking_walls(&mut diff, &conflicts));
        assert!(diff.remove.is_empty());
    }

    #[test]
    fn power_fits_at_allows_meltable_tiles_only_when_ice_overlay_is_enabled() {
        use super::{power_fits_at, Entity, Grid, Layout, Port};
        let mut layout = Layout::with_entities(vec![Entity::new("heating-tower", 0, 0, 3, 3, 0)]);
        layout.ports.push(Port {
            kind: "in".into(), items: vec!["solid-fuel".into()], x: 0, y: 0, d: 12,
            rate: 1.0, name: "fuel".into(), split: Default::default(), external: true,
        });
        let mut grid = Grid::new(-4, -4, 8, 8);
        grid.cells.fill(b'M');
        assert!(!power_fits_at(&layout, (0, 0), &grid, &[], false));
        assert!(power_fits_at(&layout, (0, 0), &grid, &[], true));
        // Water still blocks even when meltable ice overlay is enabled.
        let idx = (4 * grid.w + 4) as usize;
        grid.cells[idx] = b'~';
        assert!(!power_fits_at(&layout, (0, 0), &grid, &[], true));
    }
    #[test]
    fn shared_depot_robot_gate_adds_existing_non_mall_depot_robots() {
        use super::{adjust_shared_depot_robot_gate, Entity, Layout};
        use crate::geometry::bus_layout::BusState;
        let mut inserter = Entity::new("inserter", 2, 2, 1, 1, 0);
        inserter.filter = Some("logistic-robot".into());
        inserter.gate = Some((3, 4, "signal-Y".into(), 10));
        let mut chest_inserter = Entity::new("inserter", 0, 2, 1, 1, 0);
        chest_inserter.filter = Some("solar-panel".into());
        chest_inserter.gate = Some((0, 3, "solar-panel".into(), 16));
        let mut layout = Layout::with_entities(vec![chest_inserter, inserter]);
        let bus: BusState = serde_json::from_value(json!({
            "x0": 0, "B": 0, "end_x": 100,
            "lanes": [],
            "modules": [
                {"id": "p9:s37-depot", "name": "depot", "kind": "depot", "x": 10, "y": 0, "width": 6, "height": 7, "entities": [], "ports": [], "info": {"robots": 10}},
                {"id": "mall:s1-depot", "name": "depot", "kind": "depot", "x": 30, "y": 0, "width": 6, "height": 7, "entities": [], "ports": [], "info": {"mall": true, "robots": 25}}
            ],
            "taps": []
        })).unwrap();
        adjust_shared_depot_robot_gate(&mut layout, &bus);
        assert_eq!(layout.entities[0].gate.as_ref().map(|g| g.3), Some(16));
        assert_eq!(layout.entities[1].gate.as_ref().map(|g| g.3), Some(20));
    }

    #[test]
    fn blocked_trimmed_extension_lanes_reroutes_and_exits_boundedly() {
        use super::{blocked_trimmed_extension_lanes, propose, BusManager, Diff, Entity};
        use crate::core::{Bridge, Error, Json, JsonExt, Result, Settings};
        use crate::geometry::bus_layout::BusState;
        use crate::geometry::templates::{base::N, production};
        use crate::logistics::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{Plan, PlanStep, WorldStore, WorldTransaction};
        use std::collections::{HashMap, HashSet};
        use std::sync::{Arc, Mutex, RwLock};

        let data = crate::rules::gamedata::bundled();
        let items = ["iron-ore".to_string(), "copper-ore".to_string()];
        let supply: indexmap::IndexMap<String, f64> =
            items.iter().map(|i| (i.clone(), 15.0)).collect();
        let mut bus = BusManager::create(
            0,
            0,
            &items,
            "transport-belt",
            6,
            4,
            "small-electric-pole",
            &supply,
            data.clone(),
            true,
        )
        .unwrap();
        let smelter_spec = json!({
            "product": "iron-plate", "furnaces": 4, "furnace": "electric-furnace", "fuel": "",
            "modules": [], "beacons": false, "beacon_modules": [],
            "belt": "transport-belt", "inserter": "inserter", "pole": "small-electric-pole",
        });
        let smelter = production::layout("smelting", &smelter_spec, &data).unwrap();
        bus.add_module(&smelter, Some("m1"), "smelting", None).unwrap();
        let l1_idx = bus.state.lane_of("iron-plate").unwrap();
        let l1_num = bus.state.lanes[l1_idx].index;
        let l1_end = bus.state.key_end(&bus.state.lanes[l1_idx]);
        // Add a second iron-plate trimmed lane l2 farther east by marking l1 exhausted briefly.
        bus.state.lanes[l1_idx].demand = bus.state.lanes[l1_idx].supply;
        let m2_x = l1_end + 40;
        let added2 = bus.add_module(&smelter, Some("m2"), "smelting", Some(m2_x)).unwrap();
        assert_eq!(added2.new_lanes.len(), 1);
        let l2_num = added2.new_lanes[0].index;
        let l2_end = bus.state.key_end(bus.state.lanes.iter().find(|l| l.index == l2_num).unwrap());
        // Give l1 HIGHER spare (10.0) than l2 (2.0) so connect_tap_any picks l1 first.
        let l1_pos = bus.state.lane_idx(l1_num).unwrap();
        let l2_pos = bus.state.lane_idx(l2_num).unwrap();
        bus.state.lanes[l1_pos].supply = 12.0;
        bus.state.lanes[l1_pos].demand = 2.0;
        bus.state.lanes[l2_pos].supply = 4.0;
        bus.state.lanes[l2_pos].demand = 2.0;

        let y1 = bus.state.geom().lane_row(l1_num);
        let y2 = bus.state.geom().lane_row(l2_num);

        // 1) Unit check on blocked_trimmed_extension_lanes filtering rules.
        let pending = Diff {
            add: vec![
                Entity::new("transport-belt", l1_end + 5, y1, 1, 1, N).role("bus-lane"),
                Entity::new("transport-belt", l1_end, y1, 1, 1, N).role("bus-lane"),
                Entity::new("transport-belt", l2_end + 5, y2, 1, 1, N).role("route"),
            ],
            remove: vec![],
        };
        let conflicts = json!({
            "conflicts": [
                {"name": "transport-belt", "x": (l1_end + 5) as f64 + 0.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "pipe-to-ground", "at": {"x": (l1_end + 5) as f64 + 0.5, "y": y1 as f64 + 0.5}},
                // Inside key_end -> ignored.
                {"name": "transport-belt", "x": l1_end as f64 + 0.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "pipe-to-ground"},
                // Not role=="bus-lane" -> ignored.
                {"name": "transport-belt", "x": (l2_end + 5) as f64 + 0.5, "y": y2 as f64 + 0.5, "reason": "ai_entity", "what": "pipe-to-ground"},
                // Non-ai_entity/terrain (human_entity) -> ignored.
                {"name": "transport-belt", "x": (l1_end + 5) as f64 + 0.5, "y": y1 as f64 + 0.5, "reason": "human_entity", "what": "pipe"}
            ]
        });
        assert_eq!(blocked_trimmed_extension_lanes(&bus.state, &pending, &conflicts, true), vec![l1_num]);
        // Cliff/water on a trimmed lane extension also avoids that lane when water cannot be filled,
        // while fillable water defers to early_water instead of banning a high-supply lane.
        let cliff_conflicts = json!({
            "conflicts": [
                {"name": "transport-belt", "x": (l1_end + 5) as f64 + 0.5, "y": y1 as f64 + 0.5, "reason": "cliff"}
            ]
        });
        assert_eq!(blocked_trimmed_extension_lanes(&bus.state, &pending, &cliff_conflicts, true), vec![l1_num]);
        let human_only = json!({
            "conflicts": [
                {"name": "transport-belt", "x": (l1_end + 5) as f64 + 0.5, "y": y1 as f64 + 0.5, "reason": "human_entity", "what": "pipe"}
            ]
        });
        assert!(blocked_trimmed_extension_lanes(&bus.state, &pending, &human_only, true).is_empty());
        // Water on a bus-lane/bus-tap/bus-feed is recognized for early water filling, while
        // water on an unrelated module entity or non-water conflict is not.
        let water_on_lane = json!({
            "conflicts": [
                {"name": "transport-belt", "x": (l1_end + 5) as f64 + 0.5, "y": y1 as f64 + 0.5, "reason": "water"}
            ]
        });
        assert_eq!(blocked_trimmed_extension_lanes(&bus.state, &pending, &water_on_lane, true), vec![l1_num]);
        assert!(blocked_trimmed_extension_lanes(&bus.state, &pending, &water_on_lane, false).is_empty());
        assert!(super::has_bus_trunk_water_conflict(&pending, &water_on_lane));
        assert!(!super::has_bus_trunk_water_conflict(&pending, &cliff_conflicts));
        let water_on_route = json!({
            "conflicts": [
                {"name": "transport-belt", "x": (l2_end + 5) as f64 + 0.5, "y": y2 as f64 + 0.5, "reason": "water"}
            ]
        });
        assert!(!super::has_bus_trunk_water_conflict(&pending, &water_on_route));
        // Obstructions exposed only via fill_blocking_water's bisected `other_obstructions`
        // (beyond the bridge's 40-row `conflicts` cap) must also avoid the blocked trimmed lane.
        let hidden_obstruction = json!({
            "conflicts": [],
            "other_obstructions": [
                {"name": "transport-belt", "x": (l1_end + 5) as f64 + 0.5, "y": y1 as f64 + 0.5, "reason": "ai_entity", "what": "pump"}
            ]
        });
        assert_eq!(
            blocked_trimmed_extension_lanes(&bus.state, &pending, &hidden_obstruction, true),
            vec![l1_num]
        );

        // 2) Full end-to-end propose(): mock check_placement blocks extensions on configured (row_y -> [min_x..=max_x]) pipe spans.
        struct BlockedLaneBridge {
            blocked_rows: Mutex<HashMap<i64, (i64, i64)>>,
            checks: Mutex<usize>,
        }
        impl Bridge for BlockedLaneBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 100})),
                    "export_prototypes" => Ok(json!({})),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "enemy_bases" => Ok(json!({"bases": [], "demolishers": []})),
                    "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false, "auto_craft": false})),
                    "check_placement" => {
                        *self.checks.lock().unwrap() += 1;
                        let blocked_rows = self.blocked_rows.lock().unwrap();
                        let mut hit = Vec::new();
                        for (idx, ent) in args.list_of("entities").iter().enumerate() {
                            let x = ent["x"].as_f64().unwrap_or(0.0);
                            let y = ent["y"].as_f64().unwrap_or(0.0);
                            let tx = x.floor() as i64;
                            let ty = y.floor() as i64;
                            if let Some(&(min_x, max_x)) = blocked_rows.get(&ty) {
                                if (min_x..=max_x).contains(&tx) {
                                    let name = ent.get("n").or_else(|| ent.get("name")).cloned().unwrap_or(Json::Null);
                                    hit.push(json!({
                                        "i": idx + 1,
                                        "name": name,
                                        "x": x,
                                        "y": y,
                                        "reason": "ai_entity",
                                        "what": "pipe-to-ground",
                                        "at": {"x": x, "y": y}
                                    }));
                                }
                            }
                        }
                        Ok(json!({
                            "preflight": {"conflict": hit.len(), "exists": 0, "ok": args.list_of("entities").len().saturating_sub(hit.len())},
                            "conflicts": hit
                        }))
                    }
                    other => Err(Error::Command(format!("unexpected mock call: {other}"))),
                }
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "fai-place-trimmed-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let district_id = "bus-test".to_string();
        let mut seed = WorldTransaction::new("seed-bus");
        seed.district_data_updates.insert(
            district_id.clone(),
            json!({"bus_state": serde_json::to_value(&bus.state).unwrap()}),
        );
        store.commit(&seed, Some("nauvis")).unwrap();

        let bridge = Arc::new(BlockedLaneBridge {
            blocked_rows: Mutex::new(HashMap::from([(y1, (l1_end + 1, l1_end + 15))])),
            checks: Mutex::new(0),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            ..Settings::default()
        }));
        let bridge_dyn: Arc<dyn Bridge> = bridge.clone();
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge_dyn,
            Some(data.clone()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store.clone()),
            Some(district_id.clone()),
            None,
        );

        let plan = Plan::new("p12", "automation-science-pack", 1.0);
        let mut step = PlanStep::new("s1-steel-plate", "smelting", "steel-plate");
        step.params.insert("product".into(), json!("steel-plate"));
        step.params.insert("furnaces".into(), json!(4));
        step.params.insert("furnace".into(), json!("electric-furnace"));
        step.params.insert("fuel".into(), json!(""));
        step.params.insert("modules".into(), json!([]));
        step.params.insert("beacons".into(), json!(false));
        step.params.insert("beacon_modules".into(), json!([]));
        step.params.insert("bus_inputs".into(), json!(true));
        step.params.insert("belt".into(), json!("transport-belt"));
        step.params.insert("inserter".into(), json!("inserter"));
        step.params.insert("pole".into(), json!("small-electric-pole"));

        // Case A: l1 blocked east of key_end -> reroutes on 2nd check to unobstructed l2!
        let prop = propose(&ctx, &plan, &step, "p12:s1-steel-plate", "instant")
            .expect("propose should avoid blocked trimmed lane l1 and succeed on l2");
        let checks_a = *bridge.checks.lock().unwrap();
        assert!(
            (2..=3).contains(&checks_a),
            "should fail on blocked l1 and succeed immediately on offset=0 retry via l2 (got {checks_a} checks)"
        );
        let next_bus: BusState = serde_json::from_value(
            prop.delta.district_data_updates[&district_id]["bus_state"].clone(),
        )
        .unwrap();
        let new_taps: HashSet<i64> = next_bus
            .taps
            .iter()
            .filter(|t| t.module == "p12:s1-steel-plate")
            .map(|t| t.lane)
            .collect();
        assert_eq!(new_taps, HashSet::from([l2_num]));
        assert_eq!(
            next_bus.key_end(next_bus.lanes.iter().find(|l| l.index == l1_num).unwrap()),
            l1_end,
            "persisted BusState must keep blocked trimmed lane l1 unextended and unpolluted"
        );

        // Case B: BOTH l1 and l2 blocked east of their key_ends -> retries boundedly and exits with Err.
        *bridge.checks.lock().unwrap() = 0;
        bridge
            .blocked_rows
            .lock()
            .unwrap()
            .insert(y2, (l2_end + 1, l2_end + 8));
        let err = propose(&ctx, &plan, &step, "p12:s1-steel-plate", "instant")
            .err()
            .expect("all-blocked lanes must return PlacementError");
        assert!(
            err.to_string().contains("找不到"),
            "all-blocked lanes must return PlacementError: {err}"
        );
        // Bounded check count: optional hole + at most 2 lane-avoid retries + (MAX_SLOT_OFFSET + 1) slots.
        let total_checks = *bridge.checks.lock().unwrap();
        assert!(
            total_checks <= (super::MAX_SLOT_OFFSET as usize) + 6,
            "all-blocked retry must terminate boundedly, got {total_checks} checks"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pad_unloader_places_distinct_filtered_arms_around_aquilo_landing_pad() {
        use super::propose;
        use crate::core::{Bridge, Json, Result, Settings};
        use crate::geometry::templates::base::{Entity, N};
        use crate::logistics::{base::entlikes, LogisticsContext};
        use crate::perception::PerceptionEngine;
        use crate::rules::{gamedata::bundled_space_age, TechState};
        use crate::world::{ledgers::entities_to_asset_records, Plan, PlanStep, WorldStore, WorldTransaction};
        use std::collections::HashSet;
        use std::sync::{Arc, RwLock};

        struct OpenBridge;
        impl Bridge for OpenBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                match cmd {
                    "check_placement" => Ok(json!({"preflight": {"conflict": 0, "exists": 0}, "conflicts": []})),
                    _ => Ok(json!({})),
                }
            }
        }

        let dir = std::env::temp_dir().join(format!("fai-pad-unloader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = WorldStore::new(&dir, "aquilo");
        let pad = Entity::new("cargo-landing-pad", 0, 0, 8, 8, N);
        let pole = Entity::new("medium-electric-pole", -2, -2, 1, 1, N);
        let mut tx = WorldTransaction::new("seed-aquilo-pad");
        tx.upsert_assets = entities_to_asset_records(
            &entlikes(&[pad, pole]),
            "ai",
            "bus-aquilo-cryogenics",
            "robonet-feeder",
            "robonet",
            false,
        );
        store.commit(&tx, Some("aquilo")).unwrap();

        let data = bundled_space_age();
        let settings = Arc::new(RwLock::new(Settings::default()));
        let bridge: Arc<dyn Bridge> = Arc::new(OpenBridge);
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store.clone()),
            Some("bus-aquilo-cryogenics".into()),
            None,
        )
        .with_surface_and_district("aquilo", "bus-aquilo-cryogenics");

        let plan = Plan::new("p5", "rocket-part", 0.1);
        let mut used_ports: HashSet<(i64, i64)> = HashSet::new();
        for item in ["low-density-structure", "processing-unit", "rocket-fuel"] {
            let mut step = PlanStep::new(&format!("u-{item}"), "pad_unloader", &format!("卸出 {item}"));
            step.params.insert("item".into(), json!(item));
            step.params.insert("belt".into(), json!("fast-transport-belt"));
            step.params.insert("inserter".into(), json!("fast-inserter"));
            step.params.insert("pole".into(), json!("medium-electric-pole"));
            let prop = propose(&ctx, &plan, &step, &format!("p5:u-{item}"), "instant").unwrap();
            let ports = prop.step.params["_ports"].as_array().unwrap();
            assert_eq!(ports.len(), 1);
            assert_eq!(ports[0]["port"], "out");
            let at: (i64, i64) = serde_json::from_value(ports[0]["at"].clone()).unwrap();
            let tile: (i64, i64) = serde_json::from_value(ports[0]["tile"].clone()).unwrap();
            assert_ne!(at, tile, "pad_unloader port.at must be empty approach tile outside stub belt");
            assert!(used_ports.insert(at), "duplicate pad_unloader port at {at:?}");
            assert!(prop.delta.upsert_assets.iter().any(|a| a.name == "fast-inserter"));
            assert_eq!(
                prop.delta.upsert_assets.iter().filter(|a| a.name == "fast-underground-belt").count(),
                2,
                "Aquilo pad_unloader should bridge out via an underground moat pair"
            );
            assert!(prop.delta.upsert_assets.iter().any(|a| a.name == "fast-underground-belt" && (a.x, a.y) == tile));
            store.commit(&prop.delta, Some("aquilo")).unwrap();
        }
        assert_eq!(used_ports.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn place_power_keeps_baseline_site_choice_outside_aquilo() {
        use super::place_power;
        use crate::core::{BoxI, Bridge, Json, Result, Settings};
        use crate::logistics::LogisticsContext;
        use crate::perception::PerceptionEngine;
        use crate::rules::{gamedata::bundled_space_age, TechState};
        use crate::world::{DistrictLease, Plan, PlanStep, WorldStore, WorldTransaction};
        use std::sync::{Arc, RwLock};

        struct GridBridge {
            ice_center: bool,
        }
        impl Bridge for GridBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "generate_chunks" => Ok(json!({"missing": 0})),
                    "agent_status" => Ok(json!({})),
                    "scan_area" => {
                        let ((x0, y0), (x1, y1)): ((i64, i64), (i64, i64)) =
                            serde_json::from_value(args["area"].clone())?;
                        let rows: Vec<String> = (y0..y1)
                            .map(|y| {
                                (x0..x1)
                                    .map(|x| {
                                        if self.ice_center && (x - 8).abs() <= 20 && (y - 8).abs() <= 20 {
                                            'I'
                                        } else {
                                            '.'
                                        }
                                    })
                                    .collect()
                            })
                            .collect();
                        Ok(json!({"x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows}))
                    }
                    "check_placement" => {
                        let n = args["entities"].as_array().map_or(0, Vec::len) as u64;
                        Ok(json!({"preflight": {"conflict": 0, "exists": 0, "ok": n}, "conflicts": []}))
                    }
                    other => Err(crate::core::Error::Command(format!("unexpected mock call: {other}"))),
                }
            }
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-power-site-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let data = bundled_space_age();
        let params = json!({"panels": 1, "accumulators": 0, "pole": "substation"});

        let cases = [
            // Nauvis: closest footprint outside the small district wins as before.
            ("nauvis", BoxI::new(-10, -10, 10, 10), false, (0, 10)),
            // Aquilo keeps the newer behavior of also trying the ice overlay mode and taking
            // the closer in-district footprint in the ice center.
            ("aquilo", BoxI::new(-500, -500, 500, 500), true, (0, 0)),
        ];
        for (surface, district, ice_center, expected_at) in cases {
            let store = WorldStore::new(&dir.join(surface), surface);
            let did = "bus-site";
            let mut seed = WorldTransaction::new("seed-district");
            seed.set_active_district = Some(did.into());
            seed.lease_districts.push(DistrictLease {
                district_id: did.into(),
                kind: "bus".into(),
                bounds: district,
                ports: vec![],
                allow_internal_traversal: false,
                metadata: Default::default(),
            });
            store.commit(&seed, Some(surface)).unwrap();
            let settings = Arc::new(RwLock::new(Settings {
                surface: surface.into(),
                state_file: dir.join(surface).join("world_state.json"),
                ..Settings::default()
            }));
            let perception = Arc::new(PerceptionEngine::new(
                settings.clone(),
                Arc::new(GridBridge { ice_center }),
                Some(data.clone()),
                Some(TechState::everything()),
            ));
            let ctx = LogisticsContext::new(settings, perception, Some(store), Some(did.into()), None)
                .with_surface_and_district(surface, did);
            let plan = Plan::new("p-site", "solar", 1.0);
            let mut step = PlanStep::new("s1-solar", "solar", "solar");
            step.params = crate::execution::district::map(params.clone());
            let mut next = step.clone();
            let mut delta = WorldTransaction::new("test-place-power");
            place_power(&ctx, &plan, &step, &mut next, "p-site:s1", "instant", &mut delta).unwrap();
            let at: (i64, i64) = serde_json::from_value(next.params["_at"].clone()).unwrap();
            assert_eq!(at, expected_at, "{surface} site choice");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pad_unloader_outside_aquilo_keeps_baseline_straight_stub_and_port_anchor() {
        use super::propose;
        use crate::core::{Bridge, Json, Result, Settings};
        use crate::geometry::templates::base::{Entity, N};
        use crate::logistics::{base::entlikes, LogisticsContext};
        use crate::perception::PerceptionEngine;
        use crate::rules::{gamedata::bundled_space_age, TechState};
        use crate::world::{ledgers::entities_to_asset_records, Plan, PlanStep, WorldStore, WorldTransaction};
        use std::sync::{Arc, RwLock};

        // Walls on the three non-exit neighbors of the north approach (0,-3) make it a
        // sealed pocket, which the Aquilo open-approach modes reject but Nauvis must accept.
        struct SealedNorthBridge;
        impl Bridge for SealedNorthBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                match cmd {
                    "read_map_tags" => Ok(json!({
                        "zones": [],
                        "no_ai": [
                            {"box": [-0.4, -4.4, 0.4, -3.6]},
                            {"box": [0.6, -3.4, 1.4, -2.6]},
                            {"box": [-1.4, -3.4, -0.6, -2.6]}
                        ]
                    })),
                    "check_placement" => Ok(json!({"preflight": {"conflict": 0, "exists": 0}, "conflicts": []})),
                    _ => Ok(json!({})),
                }
            }
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-pad-nauvis-{}-{stamp}", std::process::id()));
        let store = WorldStore::new(&dir, "nauvis");
        let pad = Entity::new("cargo-landing-pad", 0, 0, 8, 8, N);
        let pole = Entity::new("medium-electric-pole", -2, -2, 1, 1, N);
        let mut tx = WorldTransaction::new("seed-nauvis-pad");
        tx.upsert_assets = entities_to_asset_records(
            &entlikes(&[pad, pole]),
            "ai",
            "bus-nauvis",
            "robonet-feeder",
            "robonet",
            false,
        );
        store.commit(&tx, Some("nauvis")).unwrap();
        let data = bundled_space_age();
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            ..Settings::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            Arc::new(SealedNorthBridge),
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-nauvis".into()),
            None,
        )
        .with_surface_and_district("nauvis", "bus-nauvis");
        let plan = Plan::new("p-pad", "rocket-part", 0.1);
        let mut step = PlanStep::new("u-lds", "pad_unloader", "unload lds");
        step.params.insert("item".into(), json!("low-density-structure"));
        step.params.insert("belt".into(), json!("fast-transport-belt"));
        step.params.insert("inserter".into(), json!("fast-inserter"));
        step.params.insert("pole".into(), json!("medium-electric-pole"));
        let prop = propose(&ctx, &plan, &step, "p-pad:u-lds", "instant").unwrap();
        let ports = prop.step.params["_ports"].as_array().unwrap();
        assert_eq!(ports.len(), 1);
        let at: (i64, i64) = serde_json::from_value(ports[0]["at"].clone()).unwrap();
        assert_eq!(at, (0, -2), "port.at must stay on the stub belt tile");
        assert_eq!(ports[0]["d"], json!(N));
        assert!(ports[0].get("tile").is_none(), "non-Aquilo port keeps baseline shape for saved-plan readers");
        assert!(
            prop.delta.upsert_assets.iter().any(|a| a.name == "fast-inserter" && (a.x, a.y) == (0, -1)),
            "baseline reach-1 arm must stay on the first north slot"
        );
        assert!(
            prop.delta.upsert_assets.iter().any(|a| a.name == "fast-transport-belt" && (a.x, a.y) == (0, -2)),
            "baseline straight stub belt must stay at (0,-2)"
        );
        assert!(!prop.delta.upsert_assets.iter().any(|a| a.name == "long-handed-inserter"));
        assert!(!prop.delta.upsert_assets.iter().any(|a| a.name == "fast-underground-belt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_search_rejects_large_sealed_pocket() {
        use super::approach_escapes;
        use std::collections::HashSet;

        // Diamond of radius 13 around the approach: 365 walkable tiles (>160) but no tile
        // reaches the required Manhattan distance 14 from the approach.
        let approach = (0i64, 0i64);
        let room = |t: (i64, i64)| t.0.abs() + t.1.abs() <= 13;
        assert!(
            !approach_escapes((0, 1), approach, &room, 4, &HashSet::new()),
            "a sealed pocket larger than 160 tiles must not count as an escape"
        );
        assert!(
            approach_escapes((0, 1), approach, &|_| true, 4, &HashSet::new()),
            "open space reaching distance 14 must still count as an escape"
        );
    }

    #[test]
    fn place_rock_unloader_expands_same_network_roboport_relay_when_marked_low() {
        use super::{place_rock_unloader, Error, Json, LogisticsContext, PlanStep, Result};
        use crate::core::{Bridge, Settings};
        use crate::perception::PerceptionEngine;
        use crate::rules::{gamedata::bundled_space_age, tech::TechState};
        use crate::world::WorldStore;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex, RwLock,
        };

        struct RockRelayBridge {
            harvest_calls: AtomicUsize,
            calls: Mutex<Vec<(String, Json)>>,
            next_job: AtomicUsize,
        }

        impl Bridge for RockRelayBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                self.calls.lock().unwrap().push((cmd.to_owned(), args.clone()));
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 100})),
                    "set_config" | "export_prototypes" => Ok(json!({})),
                    "read_map_tags" => Ok(json!({"tags": []})),
                    "agent_status" => Ok(json!([])),
                    "harvest_rocks" => {
                        let n = self.harvest_calls.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            Ok(json!({
                                "ok": true,
                                "surface": "vulcanus",
                                "ordered": 2,
                                "already_ordered": 0,
                                "available_rocks": 2,
                                "chests": [{"x": -182, "y": -140, "item_count": 0}],
                                "robots": 10,
                                "roboports": [{"x": -178.0, "y": -142.0}],
                                "outside_rocks": [
                                    {"x": -100.0, "y": -142.0},
                                    {"x": -96.0, "y": -140.0},
                                    {"x": -92.0, "y": -144.0},
                                    {"x": -88.0, "y": -142.0}
                                ]
                            }))
                        } else {
                            Ok(json!({
                                "ok": true,
                                "surface": "vulcanus",
                                "ordered": 45,
                                "already_ordered": 0,
                                "available_rocks": 45,
                                "chests": [{"x": -182, "y": -140, "item_count": 200}],
                                "robots": 10,
                                "roboports": [{"x": -178.0, "y": -142.0}, {"x": -132.0, "y": -142.0}],
                                "outside_rocks": []
                            }))
                        }
                    }
                    "check_placement" => {
                        Ok(json!({"preflight": {"conflict": 0, "player_block": 0}, "conflicts": []}))
                    }
                    "build" => {
                        let job = self.next_job.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"accepted": true, "job": job}))
                    }
                    "job_status" => Ok(json!({"id": args["id"], "state": "done"})),
                    "pole_networks" => Ok(json!({"networks": []})),
                    other => Err(Error::Command(format!("unexpected rock relay call: {other}"))),
                }
            }
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fai-rock-relay-test-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "vulcanus");
        let settings = Arc::new(RwLock::new(Settings {
            surface: "vulcanus".into(),
            state_file: dir.join("world_state.json"),
            ..Default::default()
        }));
        let bridge = Arc::new(RockRelayBridge {
            harvest_calls: AtomicUsize::new(0),
            calls: Mutex::new(Vec::new()),
            next_job: AtomicUsize::new(500),
        });
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-vulcanus-bootstrap-2".into()),
            None,
        )
        .with_surface_and_district("vulcanus", "bus-vulcanus-bootstrap-2");

        let mut step = PlanStep::new("s20-raw-rock-unload", "rock_unloader", "卸出火山岩钨矿");
        step.params.insert("item".into(), json!("tungsten-ore"));
        step.params.insert("belt".into(), json!("fast-transport-belt"));
        step.params.insert("inserter".into(), json!("fast-inserter"));
        step.params.insert("pole".into(), json!("medium-electric-pole"));
        step.params.insert("max_rocks".into(), json!(45));
        let mut next = step.clone();
        let diff = place_rock_unloader(&ctx, &step, &mut next, "p4:s20", "instant").unwrap();
        assert!(!diff.add.is_empty());

        let relays = next.params["_rock_harvest_relays"].as_array().unwrap();
        assert_eq!(relays.len(), 1);
        let dist = relays[0]["distance"].as_f64().unwrap();
        assert!((18.0..=50.0).contains(&dist), "relay must stay within <=50 tiles for same logistic network, got {dist}");
        assert_eq!(relays[0]["marked_after"], json!(45));
        assert_eq!(bridge.harvest_calls.load(Ordering::SeqCst), 2);

        let calls = bridge.calls.lock().unwrap();
        let build = calls.iter().find(|(c, _)| c == "build").unwrap();
        assert_eq!(build.1["label"], json!("rock-relay:vulcanus:1"));
        let ents = build.1["entities"].as_array().unwrap();
        assert_eq!(ents[0]["n"], json!("roboport"));
        assert_eq!(ents[1]["n"], json!("medium-electric-pole"));
        assert!(calls.iter().any(|(c, _)| c == "pole_networks"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn byproduct_buffer_falls_back_north_of_12_lane_bus_when_east_blocked_by_cliffs_and_pipes() {
        use super::{propose, Error, Json, LogisticsContext, Plan, PlanStep, Result};
        use crate::core::{Bridge, Settings};
        use crate::geometry::bus_layout::{BusManager, FeedRec, Lane, ModuleRec};
        use crate::geometry::templates::base::{Entity, N};
        use crate::perception::PerceptionEngine;
        use crate::rules::{gamedata::bundled_space_age, tech::TechState};
        use crate::world::{WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use std::sync::{Arc, RwLock};

        // Simulates bus-vulcanus-launch: x0=420, B=444, corridor=6, end_x=650, 12 lanes,
        // stone on lane 1 (y=442) with feeds at c=435 and c=456, east blocked by pipe at x=571..618
        // and cliffs at x=606..665, while north of the bus (y=410..427) is wide open.
        struct VulcanusLaunchCliffBridge;
        impl Bridge for VulcanusLaunchCliffBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 500})),
                    "set_config" | "export_prototypes" => Ok(json!({})),
                    "read_map_tags" => Ok(json!({"tags": []})),
                    "agent_status" => Ok(json!([])),
                    "scan_area" => {
                        let ((x0, y0), (x1, y1)): ((i64, i64), (i64, i64)) =
                            serde_json::from_value(args["area"].clone())?;
                        let mut rows = Vec::with_capacity((y1 - y0) as usize);
                        for y in y0..y1 {
                            let mut row = String::with_capacity((x1 - x0) as usize);
                            for x in x0..x1 {
                                let cliff = (606..=680).contains(&x) && (438..=462).contains(&y);
                                row.push(if cliff { 'X' } else { '.' });
                            }
                            rows.push(row);
                        }
                        Ok(json!({"x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows}))
                    }
                    "check_placement" => {
                        let mut conflicts = Vec::new();
                        for e in args["entities"].as_array().into_iter().flatten() {
                            let ex = e["x"].as_f64().unwrap_or(0.0);
                            let ey = e["y"].as_f64().unwrap_or(0.0);
                            // Pipe blocking lane 1 east extension at x=571..618, y=442.5
                            let hits_pipe = (571.0..=618.0).contains(&ex) && (ey - 442.5).abs() < 1.0;
                            // Cliff wall blocking east end x >= 606, y in 438..462
                            let hits_cliff = ex >= 605.0 && (438.0..=462.0).contains(&ey);
                            if hits_pipe || hits_cliff {
                                conflicts.push(json!({
                                    "name": e["n"],
                                    "x": ex,
                                    "y": ey,
                                    "reason": if hits_cliff { "cliff" } else { "entity" }
                                }));
                            }
                        }
                        Ok(json!({
                            "preflight": {"conflict": conflicts.len(), "player_block": 0},
                            "conflicts": conflicts
                        }))
                    }
                    other => Err(Error::Command(format!("unexpected vulcanus launch mock call: {other}"))),
                }
            }
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fai-byproduct-north-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "vulcanus");
        let data = bundled_space_age();
        let tech = TechState::from_export(
            &json!({}),
            &json!({
                "fast-transport-belt": {"e": true},
                "fast-underground-belt": {"e": true},
                "fast-splitter": {"e": true},
                "fast-inserter": {"e": true},
                "steel-chest": {"e": true},
                "medium-electric-pole": {"e": true},
                "small-electric-pole": {"e": true}
            }),
        );
        let settings = Arc::new(RwLock::new(Settings {
            surface: "vulcanus".into(),
            state_file: dir.join("world_state.json"),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            Arc::new(VulcanusLaunchCliffBridge),
            Some(data.clone()),
            Some(tech.clone()),
        ));
        perception.set_data(data.clone());
        perception.set_tech(tech);
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store.clone()),
            Some("bus-vulcanus-launch".into()),
            None,
        )
        .with_surface_and_district("vulcanus", "bus-vulcanus-launch");

        let mut bm = BusManager::create(
            420,
            444,
            &[],
            "fast-transport-belt",
            6,
            2,
            "small-electric-pole",
            &IndexMap::new(),
            data.clone(),
            true,
        )
        .unwrap();
        bm.state.end_x = 650;
        let lane_items = [
            "calcite",
            "stone",
            "copper-plate",
            "iron-plate",
            "coal",
            "steel-plate",
            "electronic-circuit",
            "plastic-bar",
            "advanced-circuit",
            "processing-unit",
            "low-density-structure",
            "rocket-fuel",
        ];
        for (idx, item) in lane_items.iter().enumerate() {
            let fc = if idx == 1 {
                435
            } else if idx == 2 {
                440
            } else {
                475 + (idx as i64) * 4
            };
            bm.state.lanes.push(Lane {
                index: idx as i64,
                item: (*item).into(),
                fc,
                from_west: false,
                supply: 5.0,
                demand: 0.0,
                key: None,
                to_end: false,
                quota: false,
            });
            bm.state.feeds.push(FeedRec {
                lane: idx as i64,
                c: fc,
                module: format!("s{idx}"),
                port: "out".into(),
                rate: 5.0,
            });
        }
        // Second stone producer at c=456 (mirroring s6-molten-iron).
        bm.state.feeds.push(FeedRec {
            lane: 1,
            c: 456,
            module: "s6-molten-iron".into(),
            port: "out:stone".into(),
            rate: 3.0,
        });
        bm.state.lanes[1].supply = 8.0;
        // Anchor module at east end x=637..650 + corridor spine poles.
        bm.state.modules.push(ModuleRec {
            id: "s25-silo".into(),
            name: "silo".into(),
            kind: "silo".into(),
            x: 637,
            y: 450,
            width: 13,
            height: 12,
            entities: Vec::new(),
            ports: Vec::new(),
            external: Vec::new(),
            warnings: Vec::new(),
            info: crate::core::Map::new(),
        });
        for px in (424..=648).step_by(6) {
            bm.state
                .poles
                .push(Entity::new("small-electric-pole", px, 447, 1, 1, N).role("power"));
        }
        let lease = crate::execution::district::lease_in(&ctx, "bus-vulcanus-launch", &bm, None).unwrap();
        let mut seed_tx = WorldTransaction::new("seed-vulcanus-launch");
        crate::execution::district::bus_delta(&ctx, &bm, lease, &mut seed_tx).unwrap();
        seed_tx.set_active_district = Some("bus-vulcanus-launch".into());
        store.commit(&seed_tx, Some("vulcanus")).unwrap();

        let plan = Plan::new("p8", "rocket-part", 0.045);
        let mut step = PlanStep::new("s33-stone-buffer", "byproduct_buffer", "缓存熔岩冶炼副产石头防堵");
        step.params.insert("item".into(), json!("stone"));
        step.params.insert("rate".into(), json!(8.0));
        step.params.insert("belt".into(), json!("fast-transport-belt"));
        step.params.insert("pole".into(), json!("small-electric-pole"));
        step.params.insert("inserter".into(), json!("fast-inserter"));
        step.params.insert("chest".into(), json!("steel-chest"));
        step.params.insert("chests".into(), json!(8));
        step.inputs.insert("stone".into(), 8.0);

        let prop = propose(&ctx, &plan, &step, "p8:s33-stone-buffer", "instant").unwrap();
        assert_eq!(prop.step.module_id.as_deref(), Some("p8:s33-stone-buffer"));

        // Verify committed BusState passes full geometry, belt flow, and power validation!
        store.commit(&prop.delta, Some("vulcanus")).unwrap();
        let after_state = ctx.bus_state(Some("bus-vulcanus-launch")).unwrap();
        let after_bm = BusManager::new(after_state.clone(), data);
        let rep = after_bm.validate(&after_state);
        assert!(
            rep.ok(),
            "north-of-bus byproduct_buffer must pass full validation: collisions={} issues={} unpowered={} comps={}",
            rep.fmt_collisions(5),
            rep.fmt_issues(5),
            rep.fmt_unpowered(5),
            rep.power.components
        );

        let tap = after_state
            .taps
            .iter()
            .find(|t| t.module == "p8:s33-stone-buffer")
            .expect("north tap recorded in bm.state.taps");
        assert_eq!(tap.lane, 1);
        assert!(
            (457..571).contains(&tap.x),
            "tap must stay near s6 feed west of pipe/cliffs, got x={}",
            tap.x
        );
        let det = after_state
            .detached
            .iter()
            .find(|m| m.id == "p8:s33-stone-buffer")
            .expect("north buffer recorded in bm.state.detached");
        assert!(
            det.y + det.height <= 427,
            "detached buffer must sit strictly north of all 12 lanes (min_lane_y=428): y={} h={}",
            det.y,
            det.height
        );
        assert!(
            prop.delta
                .upsert_assets
                .iter()
                .any(|a| a.name == "steel-chest" && a.y < 428),
            "buffer steel-chests must be recorded in asset ledger north of bus"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn byproduct_buffer_north_fallback_handles_mixed_poles_and_skips_blocked_bus_columns() {
        use super::{propose, Error, Json, LogisticsContext, Plan, PlanStep, Result};
        use crate::core::{Bridge, Settings};
        use crate::geometry::bus_layout::{BusManager, FeedRec, Lane, ModuleRec};
        use crate::geometry::templates::base::{Entity, N};
        use crate::perception::PerceptionEngine;
        use crate::rules::{gamedata::bundled_space_age, tech::TechState};
        use crate::world::{WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use std::sync::{Arc, RwLock};

        // Tests both red-team blockers simultaneously:
        // 1) Mixed poles: bus spine uses small-electric-pole (reach 7.5) on y=446 while buffer uses medium-electric-pole (reach 9.0).
        // 2) Bus-zone pipe blocks x=457..=462 inside y>=427 -> must break out of extra_north immediately and land past x=462!
        struct MixedPoleBlockedBusBridge;
        impl Bridge for MixedPoleBlockedBusBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 500})),
                    "set_config" | "export_prototypes" => Ok(json!({})),
                    "read_map_tags" => Ok(json!({"tags": []})),
                    "agent_status" => Ok(json!([])),
                    "scan_area" => {
                        let ((x0, y0), (x1, y1)): ((i64, i64), (i64, i64)) =
                            serde_json::from_value(args["area"].clone())?;
                        let mut rows = Vec::with_capacity((y1 - y0) as usize);
                        for y in y0..y1 {
                            let mut row = String::with_capacity((x1 - x0) as usize);
                            for x in x0..x1 {
                                let cliff = (606..=680).contains(&x) && (438..=462).contains(&y);
                                row.push(if cliff { 'X' } else { '.' });
                            }
                            rows.push(row);
                        }
                        Ok(json!({"x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows}))
                    }
                    "check_placement" => {
                        let mut conflicts = Vec::new();
                        for e in args["entities"].as_array().into_iter().flatten() {
                            let ex = e["x"].as_f64().unwrap_or(0.0);
                            let ey = e["y"].as_f64().unwrap_or(0.0);
                            let hits_west_pipe = (457.0..=463.6).contains(&ex) && (435.0..=441.5).contains(&ey);
                            let hits_east_cliff = ex >= 605.0 && (438.0..=462.0).contains(&ey);
                            if hits_west_pipe || hits_east_cliff {
                                conflicts.push(json!({
                                    "name": e["n"],
                                    "x": ex,
                                    "y": ey,
                                    "reason": if hits_east_cliff { "cliff" } else { "entity" }
                                }));
                            }
                        }
                        Ok(json!({
                            "preflight": {"conflict": conflicts.len(), "player_block": 0},
                            "conflicts": conflicts
                        }))
                    }
                    other => Err(Error::Command(format!("unexpected mixed-pole mock call: {other}"))),
                }
            }
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fai-byproduct-mixed-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "vulcanus");
        let data = bundled_space_age();
        let tech = TechState::from_export(
            &json!({}),
            &json!({
                "fast-transport-belt": {"e": true},
                "fast-underground-belt": {"e": true},
                "fast-splitter": {"e": true},
                "fast-inserter": {"e": true},
                "steel-chest": {"e": true},
                "medium-electric-pole": {"e": true},
                "small-electric-pole": {"e": true}
            }),
        );
        let settings = Arc::new(RwLock::new(Settings {
            surface: "vulcanus".into(),
            state_file: dir.join("world_state.json"),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            Arc::new(MixedPoleBlockedBusBridge),
            Some(data.clone()),
            Some(tech.clone()),
        ));
        perception.set_data(data.clone());
        perception.set_tech(tech);
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store.clone()),
            Some("bus-vulcanus-launch".into()),
            None,
        )
        .with_surface_and_district("vulcanus", "bus-vulcanus-launch");

        let mut bm = BusManager::create(
            420,
            444,
            &[],
            "fast-transport-belt",
            6,
            2,
            "small-electric-pole",
            &IndexMap::new(),
            data.clone(),
            true,
        )
        .unwrap();
        bm.state.end_x = 650;
        for idx in 0..12 {
            let fc = if idx == 1 { 435 } else { 475 + idx * 4 };
            bm.state.lanes.push(Lane {
                index: idx,
                item: if idx == 1 { "stone".into() } else { format!("item-{idx}") },
                fc,
                from_west: false,
                supply: 5.0,
                demand: 0.0,
                key: None,
                to_end: false,
                quota: false,
            });
            bm.state.feeds.push(FeedRec {
                lane: idx,
                c: fc,
                module: format!("s{idx}"),
                port: "out".into(),
                rate: 5.0,
            });
        }
        bm.state.feeds.push(FeedRec {
            lane: 1,
            c: 456,
            module: "s6-molten-iron".into(),
            port: "out:stone".into(),
            rate: 3.0,
        });
        bm.state.lanes[1].supply = 8.0;
        bm.state.modules.push(ModuleRec {
            id: "s25-silo".into(),
            name: "silo".into(),
            kind: "silo".into(),
            x: 637,
            y: 450,
            width: 13,
            height: 12,
            entities: Vec::new(),
            ports: Vec::new(),
            external: Vec::new(),
            warnings: Vec::new(),
            info: crate::core::Map::new(),
        });
        // Bus spine uses small-electric-pole at y=446 (distance 8.0 from y=438, > 7.5 small-pole reach!).
        for px in (424..=648).step_by(6) {
            bm.state
                .poles
                .push(Entity::new("small-electric-pole", px, 446, 1, 1, N).role("power"));
        }
        let lease = crate::execution::district::lease_in(&ctx, "bus-vulcanus-launch", &bm, None).unwrap();
        let mut seed_tx = WorldTransaction::new("seed-vulcanus-mixed");
        crate::execution::district::bus_delta(&ctx, &bm, lease, &mut seed_tx).unwrap();
        seed_tx.set_active_district = Some("bus-vulcanus-launch".into());
        store.commit(&seed_tx, Some("vulcanus")).unwrap();

        let plan = Plan::new("p8", "rocket-part", 0.045);
        let mut step = PlanStep::new("s33-stone-buffer", "byproduct_buffer", "缓存熔岩冶炼副产石头防堵");
        step.params.insert("item".into(), json!("stone"));
        step.params.insert("rate".into(), json!(8.0));
        step.params.insert("belt".into(), json!("fast-transport-belt"));
        step.params.insert("pole".into(), json!("medium-electric-pole"));
        step.params.insert("inserter".into(), json!("fast-inserter"));
        step.params.insert("chest".into(), json!("steel-chest"));
        step.params.insert("chests".into(), json!(8));
        step.inputs.insert("stone".into(), 8.0);

        let prop = propose(&ctx, &plan, &step, "p8:s33-stone-buffer", "instant").unwrap();
        assert_eq!(prop.step.module_id.as_deref(), Some("p8:s33-stone-buffer"));
        store.commit(&prop.delta, Some("vulcanus")).unwrap();
        let after_state = ctx.bus_state(Some("bus-vulcanus-launch")).unwrap();
        let after_bm = BusManager::new(after_state.clone(), data);
        let rep = after_bm.validate(&after_state);
        assert!(
            rep.ok(),
            "mixed-pole north fallback must stay single connected grid: collisions={} issues={} unpowered={} comps={}",
            rep.fmt_collisions(5),
            rep.fmt_issues(5),
            rep.fmt_unpowered(5),
            rep.power.components
        );
        let tap = after_state
            .taps
            .iter()
            .find(|t| t.module == "p8:s33-stone-buffer")
            .unwrap();
        assert!(
            (463..571).contains(&tap.x),
            "must skip blocked bus columns 457..=462 without exhausting preflight budget, got x={}",
            tap.x
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corridor_blocked_new_lanes_skips_horizontal_belt_row_only_for_unallocated_lanes() {
        let mut st = crate::geometry::bus_layout::BusState::new(-61, -244);
        for idx in 0..197 {
            st.lanes.push(crate::geometry::bus_layout::Lane {
                index: idx,
                item: format!("item-{idx}"),
                fc: 0,
                from_west: true,
                supply: 15.0,
                demand: 0.0,
                key: None,
                to_end: false,
                quota: false,
            });
        }
        // Row of unallocated lane 197 is y = -540.
        assert_eq!(st.geom().lane_row(197), -540);
        assert_eq!(st.geom().lane_row(196), -539);
        let corridors = vec![
            // Wide horizontal mining belt on lane 197 row (group 49: lanes 196..199).
            super::BoxI::new(4313, -540, 4610, -539),
            // Narrow vertical crossing across lanes 195..204 (must NOT block new lanes).
            super::BoxI::new(4673, -560, 4674, -520),
            // Wide horizontal belt on already-allocated lane 196 (must NOT block existing lane 196).
            super::BoxI::new(4313, -539, 4610, -538),
        ];
        let blocked = super::corridor_blocked_new_lanes(&st, &corridors, 4324);
        assert!(blocked.contains(&197), "unallocated lane 197 must be blocked: {blocked:?}");
        assert!(
            blocked.contains(&198) && blocked.contains(&199),
            "remaining lanes in group 49 must be skipped so feed/tap jump underground over y=-540: {blocked:?}"
        );
        assert!(!blocked.contains(&196), "existing lane 196 must not be blocked: {blocked:?}");
        assert!(!blocked.contains(&200), "next clean group lane 200 must not be blocked: {blocked:?}");
        assert_eq!(st.next_lane_index_avoiding(&blocked), 200);

        // Safely east of the horizontal corridor, group 49 becomes usable again.
        let blocked_east = super::corridor_blocked_new_lanes(&st, &corridors, 4650);
        assert!(!blocked_east.contains(&197), "lane 197 east of corridor should be free: {blocked_east:?}");
    }

    #[test]
    fn collect_locked_cliff_tiles_separates_lane_and_tap_cliffs_and_bridges_even_tap_gaps() {
        let pending = super::Diff {
            add: vec![
                super::Entity::new("transport-belt", 4565, -553, 1, 1, 4).role("bus-lane"),
                super::Entity::new("transport-belt", 4571, -558, 1, 1, 4).role("bus-lane-detour"),
                super::Entity::new("underground-belt", 4714, -322, 1, 1, 8).role("bus-tap"),
                super::Entity::new("underground-belt", 4716, -322, 1, 1, 8).role("bus-tap"),
                super::Entity::new("passive-provider-chest", 4714, -236, 1, 1, 0).role("module"),
            ],
            remove: vec![],
        };
        let conflicts = json!({
            "cliff_tiles": [
                [4565, -553],
                [4571, -558],
                [4714, -322],
                [4716, -322],
                [4714, -236]
            ]
        });
        let mut lane_cliffs = std::collections::HashSet::new();
        let mut slot_cliffs = std::collections::HashSet::new();
        let added = super::collect_locked_cliff_tiles(
            &pending,
            &conflicts,
            -238,
            &mut lane_cliffs,
            &mut slot_cliffs,
        );
        assert!(added);
        assert!(lane_cliffs.contains(&(4565, -553)));
        assert!(lane_cliffs.contains(&(4571, -558)));
        assert!(!slot_cliffs.contains(&(4565, -553)));
        assert!(slot_cliffs.contains(&(4714, -322)));
        assert!(slot_cliffs.contains(&(4715, -322)));
        assert!(slot_cliffs.contains(&(4716, -322)));
        // Module-body cliff at y=-236 (>= slot_y=-238) alone should NOT trigger a same-slot retry.
        let body_only = json!({"cliff_tiles": [[4718, -235]]});
        assert!(!super::collect_locked_cliff_tiles(
            &pending,
            &body_only,
            -238,
            &mut lane_cliffs,
            &mut slot_cliffs,
        ));
    }
}
