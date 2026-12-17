//! Perishable science-pack feed speed-up on the home surface.
//!
//! For every perishable item (`spoil_ticks > 0` in game data) carried by belts from a
//! cargo landing pad to lab input inserters, trace the real belt/underground/splitter
//! path from the persisted ledger, weigh each entity by its actual ledger tier speed,
//! and upgrade only that path to the fastest unlocked belt tier when transit costs more
//! than ~5% of the pack's life. Repairs are persisted as normal plan steps using the
//! builder's in-place fast-replace (`up`), chunked small enough that each build request
//! is cheap, and update the bus ledger (explicit module/route entity names, asset
//! records, and the per-lane belt tier) only after the matching job succeeds.

use super::{district, plan_run};
use crate::core::{BuildMode, Error, Json, Result};
use crate::geometry::bus_layout::{BusManager, BusState};
use crate::geometry::templates::base::{
    add, is_belt, is_belt_like, is_splitter, is_ug, inserter_tiles, opposite, Entity,
    Layout, Tile,
};
use crate::geometry::upgrade_math;
use crate::logistics::LogisticsContext;
use crate::rules::gamedata::GameData;
use crate::world::ledgers::json_entities_to_asset_records;
use crate::world::{Plan, PlanStep, WorldTransaction};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::time::Instant;

/// Ledger plan-step chunk size. Large enough that a 2,000+ tile lane needs only a
/// handful of durable plan steps (Nauvis world commits are expensive), while each
/// step still checkpoints progress. Inside a step the builder processes at most its
/// normal 40-entity tick budget, keeping every game stop bounded; requests larger
/// than one tick budget use the builder's deferred chunked preflight so even
/// synchronous preflight cannot exceed that budget.
pub(crate) const CHUNK_ENTITIES: usize = 512;
/// Builder's unchanged per-tick entity budget (builder.lua default 40).
pub(crate) const BUILDER_TICK_BUDGET: usize = 40;
/// A perishable path whose full transit costs more than this fraction of the pack's
/// lifetime is upgraded.
pub(crate) const MAX_TRANSIT_FRACTION: f64 = 0.05;

fn elapsed_ms(start: Instant) -> f64 {
    (start.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0
}

fn short_hash(parts: &[String]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    let hex = format!("{:x}", h.finalize());
    hex[..12].to_string()
}

fn belt_kind(name: &str) -> u8 {
    if is_belt(name) {
        0
    } else if is_ug(name) {
        1
    } else if is_splitter(name) {
        2
    } else {
        3
    }
}

pub(crate) fn speed_items_per_s(data: &GameData, name: &str) -> f64 {
    if let Some(b) = data.belts.get(name) {
        return b.items_per_s;
    }
    if is_ug(name) {
        for (belt, b) in &data.belts {
            if data.underground_for(belt).ok().as_deref() == Some(name) {
                return b.items_per_s;
            }
        }
    }
    if is_splitter(name) {
        for (belt, b) in &data.belts {
            if data.splitter_for(belt).ok().as_deref() == Some(name) {
                return b.items_per_s;
            }
        }
    }
    data.belts.get("transport-belt").map(|b| b.items_per_s).unwrap_or(15.0)
}

/// Micro-ticks per tile (1000x ticks) for stable integer Dijkstra comparisons.
pub(crate) fn ticks_per_tile_scaled(data: &GameData, name: &str) -> u64 {
    let items = speed_items_per_s(data, name).max(0.001);
    (480_000.0 / items).round().max(1.0) as u64
}

fn target_belt_name(data: &GameData, target_belt: &str, old: &str) -> Option<String> {
    if is_belt(old) {
        return data.belts.contains_key(target_belt).then(|| target_belt.to_string());
    }
    if is_ug(old) {
        return data.underground_for(target_belt).ok().filter(|n| data.undergrounds.contains_key(n));
    }
    if is_splitter(old) {
        return data.splitter_for(target_belt).ok().filter(|n| data.has_size(n));
    }
    None
}

struct DistrictAssets {
    by_tile: HashMap<Tile, String>,
}

impl DistrictAssets {
    fn from_snapshot(snap: &crate::world::WorldSnapshot, district: &str) -> Self {
        let mut by_tile = HashMap::new();
        for a in snap.assets.assets.values() {
            if a.owner == "ai" && a.district_id == district {
                by_tile.entry((a.x, a.y)).or_insert_with(|| a.name.clone());
            }
        }
        Self { by_tile }
    }

    fn actual_name(&self, e: &Entity) -> String {
        if let Some(asset_name) = self.by_tile.get(&e.tile()) {
            if belt_kind(asset_name) == belt_kind(&e.name) {
                return asset_name.clone();
            }
        }
        e.name.clone()
    }
}

struct FeedGraph<'a> {
    lay: &'a Layout,
    data: &'a GameData,
    occ: HashMap<Tile, usize>,
    actual: Vec<String>,
    ug_pair: HashMap<Tile, Tile>,
}

impl<'a> FeedGraph<'a> {
    fn new(lay: &'a Layout, data: &'a GameData, assets: &DistrictAssets) -> Self {
        let occ = lay.occupancy();
        let actual: Vec<String> = lay.entities.iter().map(|e| assets.actual_name(e)).collect();
        let mut ug_pair = HashMap::new();
        for (i, e) in lay.entities.iter().enumerate() {
            let nm = &actual[i];
            if !is_ug(nm) || !e.is_ug_input() {
                continue;
            }
            let reach = data.undergrounds.get(nm).map(|u| u.max_distance).unwrap_or(5).max(1);
            for k in 1..=reach {
                let nt = add(e.tile(), e.d, k);
                let Some(&j) = occ.get(&nt) else { continue };
                let oe = &lay.entities[j];
                let onm = &actual[j];
                // Underground belts pass beneath intervening at-grade belts (crossings),
                // so only a matching underground output tiles counts; skip anything else.
                if is_ug(onm) && oe.d == e.d && oe.is_ug_output() {
                    ug_pair.insert(e.tile(), nt);
                    break;
                }
            }
        }
        Self { lay, data, occ, actual, ug_pair }
    }

    fn accepts(&self, incoming: i64, dst: Tile) -> bool {
        let Some(&j) = self.occ.get(&dst) else { return false };
        let oe = &self.lay.entities[j];
        let nm = &self.actual[j];
        if is_belt(nm) {
            return oe.d != opposite(incoming);
        }
        if is_ug(nm) {
            if oe.is_ug_input() {
                return oe.d != opposite(incoming);
            }
            return oe.d != incoming && oe.d != opposite(incoming);
        }
        if is_splitter(nm) {
            return oe.d == incoming;
        }
        false
    }

    fn trace(&self, starts: &[Tile], ends: &HashSet<Tile>) -> (HashSet<Tile>, u64) {
        let mut dist: HashMap<Tile, u64> = HashMap::new();
        let mut pred: HashMap<Tile, Tile> = HashMap::new();
        let mut heap: BinaryHeap<Reverse<(u64, Tile)>> = BinaryHeap::new();
        for &s in starts {
            if self.occ.get(&s).is_some_and(|&i| is_belt_like(&self.actual[i])) {
                dist.insert(s, 0);
                heap.push(Reverse((0, s)));
            }
        }
        while let Some(Reverse((d, t))) = heap.pop() {
            if dist.get(&t).is_some_and(|&cur| d > cur) {
                continue;
            }
            let Some(&idx) = self.occ.get(&t) else { continue };
            let e = &self.lay.entities[idx];
            let nm = &self.actual[idx];
            let ptt = ticks_per_tile_scaled(self.data, nm);
            let mut nexts: Vec<(Tile, u64)> = Vec::new();
            if is_belt(nm) {
                let nt = add(t, e.d, 1);
                if self.accepts(e.d, nt) {
                    nexts.push((nt, ptt));
                }
            } else if is_ug(nm) {
                if e.is_ug_input() {
                    if let Some(&out) = self.ug_pair.get(&t) {
                        let tiles = ((out.0 - t.0).abs() + (out.1 - t.1).abs()) as u64;
                        nexts.push((out, ptt.saturating_mul(tiles.max(1))));
                    }
                } else {
                    let nt = add(t, e.d, 1);
                    if self.accepts(e.d, nt) {
                        nexts.push((nt, ptt));
                    }
                }
            } else if is_splitter(nm) {
                for tt in e.tiles() {
                    let nt = add(tt, e.d, 1);
                    if self.accepts(e.d, nt) {
                        nexts.push((nt, ptt));
                    }
                }
            }
            for (nt, cost) in nexts {
                let nd = d.saturating_add(cost);
                if dist.get(&nt).is_none_or(|&old| nd < old) {
                    dist.insert(nt, nd);
                    pred.insert(nt, t);
                    heap.push(Reverse((nd, nt)));
                }
            }
        }
        let mut nodes: HashSet<Tile> = HashSet::new();
        let mut worst = 0u64;
        for &end in ends {
            let Some(&d) = dist.get(&end) else { continue };
            if d > worst {
                worst = d;
            }
            let mut cur = end;
            loop {
                nodes.insert(cur);
                match pred.get(&cur) {
                    Some(&p) => cur = p,
                    None => break,
                }
            }
        }
        (nodes, worst)
    }
}

fn inserter_accepts(ins: &Entity, item: &str) -> bool {
    if let Some(fs) = ins.filters.as_ref().filter(|v| !v.is_empty()) {
        return fs.iter().any(|f| f == item);
    }
    match ins.filter.as_deref().filter(|f| !f.is_empty()) {
        Some(f) => f == item,
        None => true,
    }
}

fn lab_end_tiles(lay: &Layout, data: &GameData, occ: &HashMap<Tile, usize>, item: &str) -> HashSet<Tile> {
    let mut out = HashSet::new();
    for e in lay.entities.iter().filter(|e| crate::geometry::templates::base::is_inserter(&e.name)) {
        if !inserter_accepts(e, item) {
            continue;
        }
        let (pick, drop) = inserter_tiles(e, data);
        let Some(&di) = occ.get(&drop) else { continue };
        let dst = &lay.entities[di];
        if !matches!(dst.name.as_str(), "lab" | "biolab") {
            continue;
        }
        if occ.get(&pick).is_some_and(|&i| is_belt_like(&lay.entities[i].name)) {
            out.insert(pick);
        }
    }
    out
}

fn landing_starts(
    bus: &BusState,
    occ: &HashMap<Tile, usize>,
    lay: &Layout,
    item: &str,
) -> Vec<Tile> {
    let mut starts = Vec::new();
    for m in bus.modules.iter().chain(bus.detached.iter()) {
        let is_landing = m.kind == "landing" || m.entities.iter().any(|e| e.name == "cargo-landing-pad");
        if !is_landing {
            continue;
        }
        for p in &m.ports {
            if p.kind != "out" || !p.items.iter().any(|it| it == item) {
                continue;
            }
            let t = p.tile();
            let tile = if occ.get(&t).is_some_and(|&i| is_belt_like(&lay.entities[i].name)) {
                t
            } else {
                p.outside()
            };
            if occ.get(&tile).is_some_and(|&i| is_belt_like(&lay.entities[i].name)) {
                starts.push(tile);
            }
        }
    }
    starts.sort_unstable();
    starts.dedup();
    starts
}

#[derive(Clone)]
struct UpgradeEnt {
    idx: usize,
    tile: Tile,
    spec: Json,
    update: Json,
    old: String,
    new: String,
    is_ug: bool,
}

fn build_upgrades(
    graph: &FeedGraph,
    path_nodes: &HashSet<Tile>,
    target_belt: &str,
    data: &GameData,
) -> Vec<UpgradeEnt> {
    let mut seen: HashSet<usize> = HashSet::new();
    let mut out = Vec::new();
    for &tile in path_nodes {
        let Some(&idx) = graph.occ.get(&tile) else { continue };
        if !seen.insert(idx) {
            continue;
        }
        let e = &graph.lay.entities[idx];
        let old = graph.actual[idx].clone();
        let Some(new) = target_belt_name(data, target_belt, &old) else { continue };
        if new == old {
            continue;
        }
        let mut ne = e.clone();
        ne.name = new.clone();
        let mut spec = ne.to_spec();
        spec["up"] = json!(old);
        let update = json!([e.x, e.y, old, new]);
        let is_ug_ent = is_ug(&old);
        out.push(UpgradeEnt { idx, tile: e.tile(), spec, update, old, new, is_ug: is_ug_ent });
    }
    out.sort_by_key(|u| (u.tile.1, u.tile.0, u.old.clone(), u.new.clone()));
    out
}

fn pair_ug_units(graph: &FeedGraph, upgrades: Vec<UpgradeEnt>) -> Vec<Vec<UpgradeEnt>> {
    let by_tile: HashMap<Tile, usize> = upgrades.iter().enumerate().map(|(i, u)| (u.tile, i)).collect();
    let mut used = vec![false; upgrades.len()];
    let mut units = Vec::new();
    for i in 0..upgrades.len() {
        if used[i] {
            continue;
        }
        used[i] = true;
        let mut unit = vec![upgrades[i].clone()];
        if upgrades[i].is_ug {
            let e = &graph.lay.entities[upgrades[i].idx];
            let partner_tile = if e.is_ug_input() {
                graph.ug_pair.get(&upgrades[i].tile).copied()
            } else {
                graph.ug_pair.iter().find(|(_, &out)| out == upgrades[i].tile).map(|(inp, _)| *inp)
            };
            if let Some(pt) = partner_tile {
                if let Some(&pi) = by_tile.get(&pt) {
                    if !used[pi] {
                        used[pi] = true;
                        unit.push(upgrades[pi].clone());
                    }
                }
            }
        }
        units.push(unit);
    }
    units
}

fn chunk_units(units: Vec<Vec<UpgradeEnt>>) -> Vec<Vec<UpgradeEnt>> {
    let mut chunks: Vec<Vec<UpgradeEnt>> = Vec::new();
    let mut cur: Vec<UpgradeEnt> = Vec::new();
    for unit in units {
        if !cur.is_empty() && cur.len() + unit.len() > CHUNK_ENTITIES {
            chunks.push(std::mem::take(&mut cur));
        }
        cur.extend(unit);
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

fn apply_ledger_updates(step: &PlanStep, ctx: &LogisticsContext, delta: &mut WorldTransaction) -> Result<()> {
    let Some(pf) = step.params.get("_perishable_feed").and_then(Json::as_object) else {
        return Ok(());
    };
    let store = district::store(ctx)?;
    let district = ctx.active_district_id();
    let surface = ctx.surface();
    let bus_json = store.with_snapshot(Some(&surface), |s| {
        s.district_data.get(&district).and_then(|b| b.get("bus_state")).cloned()
    })?;
    let Some(bus_json) = bus_json else { return Ok(()) };
    let mut bus: BusState = serde_json::from_value(bus_json)
        .map_err(|e| Error::Command(format!("领地 {district} 总线账本无法解析：{e}")))?;
    let updates = pf.get("updates").and_then(Json::as_array).cloned().unwrap_or_default();
    let mut changed = false;
    let rename_entity = |e: &mut Entity, changed: &mut bool| {
        for row in &updates {
            let arr = row.as_array().map(Vec::as_slice).unwrap_or(&[]);
            if arr.len() != 4 {
                continue;
            }
            let (Some(x), Some(y), Some(old), Some(new)) = (
                arr[0].as_i64(), arr[1].as_i64(), arr[2].as_str(), arr[3].as_str(),
            ) else { continue };
            if e.x == x && e.y == y && e.name == old {
                e.name = new.to_string();
                *changed = true;
            }
        }
    };
    for m in bus.modules.iter_mut().chain(bus.detached.iter_mut()) {
        for e in m.entities.iter_mut() {
            rename_entity(e, &mut changed);
        }
    }
    for r in bus.routes.iter_mut() {
        for e in r.entities.iter_mut() {
            rename_entity(e, &mut changed);
        }
    }
    for c in bus.crossings.iter_mut() {
        for e in c.entities.iter_mut() {
            rename_entity(e, &mut changed);
        }
    }
    if let Some(lanes) = pf.get("lane_belts").and_then(Json::as_object) {
        for (idx_s, tier) in lanes {
            let Ok(idx) = idx_s.parse::<i64>() else { continue };
            let Some(tier) = tier.as_str().filter(|t| !t.is_empty()) else { continue };
            if bus.lane_belts.get(&idx).map(String::as_str) != Some(tier) {
                bus.lane_belts.insert(idx, tier.to_string());
                changed = true;
            }
        }
    }
    if changed {
        let bm = BusManager::new(bus, ctx.data());
        district::bus_delta(ctx, &bm, district::lease(ctx, &bm, None)?, delta)?;
    }
    Ok(())
}

/// Placement for a `perishable_feed` upgrade step: in-place fast replace specs plus
/// asset-ledger and bus-ledger delta committed only after the build job finishes.
pub(crate) fn placement(ctx: &LogisticsContext, step: &PlanStep, label: &str, mode: &str) -> Result<super::placement::Proposal> {
    let mut params = step.params.clone();
    params.remove("_perishable_feed");
    let clean_step = PlanStep { params, ..step.clone() };
    let entities: Vec<Json> = clean_step.params.get("entities")
        .and_then(Json::as_array).cloned().unwrap_or_default();
    let mut delta = WorldTransaction::new(label);
    let district_id = ctx.active_district_id();
    let surface = ctx.surface();
    let store = district::store(ctx)?;
    let new_assets = json_entities_to_asset_records(&entities, "ai", &district_id, label);
    store.with_snapshot(Some(&surface), |snap| -> Result<()> {
        let current = &snap.assets.assets;
        let ledger = snap.asset_ledger();
        for mut asset in new_assets {
            let tiles = asset.tiles();
            let overlaps = ledger.ai_asset_ids_at_tiles(&tiles);
            let old = overlaps.iter().filter_map(|id| current.get(id)).find(|e| {
                e.x == asset.x && e.y == asset.y && e.w == asset.w && e.h == asset.h
                    && e.district_id == district_id
            });
            if let Some(old) = old {
                if mode != "ghost" {
                    asset.district_id = old.district_id.clone();
                    asset.module_id = old.module_id.clone();
                    asset.modules = old.modules.clone();
                    asset.meter_config = old.meter_config.clone();
                    delta.remove_assets.push(old.asset_id.clone());
                    delta.upsert_assets.push(asset);
                }
            }
            delta.mutate_tiles.extend(tiles);
        }
        ledger.assert_ai_ownership_only(
            &delta.remove_assets,
            &delta.mutate_tiles,
            &snap.spatial.human_tiles,
            &snap.spatial.no_ai_boxes,
            snap.spatial.human_margin,
            &Default::default(),
        )
    })??;
    if mode != "ghost" {
        apply_ledger_updates(step, ctx, &mut delta)?;
    }
    let mut request = json!({
        "entities": entities,
        "remove_ai": [],
        "mode": mode,
        "surface": surface,
        "label": label,
        "atomic": true,
    });
    if entities.len() > BUILDER_TICK_BUDGET {
        request["defer_preflight"] = json!(true);
    }
    Ok(super::placement::Proposal { step: clean_step, delta, request })
}

fn update_lane_ledger(ctx: &LogisticsContext, lanes: &BTreeMap<i64, String>) -> Result<bool> {
    if lanes.is_empty() {
        return Ok(false);
    }
    let store = district::store(ctx)?;
    let surface = ctx.surface();
    let district = ctx.active_district_id();
    let bus_json = store.with_snapshot(Some(&surface), |s| {
        s.district_data.get(&district).and_then(|b| b.get("bus_state")).cloned()
    })?;
    let Some(bus_json) = bus_json else { return Ok(false) };
    let mut bus: BusState = serde_json::from_value(bus_json)
        .map_err(|e| Error::Command(format!("领地 {district} 总线账本无法解析：{e}")))?;
    let mut changed = false;
    for (idx, tier) in lanes {
        if bus.lane_belts.get(idx).map(String::as_str) != Some(tier.as_str()) {
            bus.lane_belts.insert(*idx, tier.clone());
            changed = true;
        }
    }
    if changed {
        let bm = BusManager::new(bus, ctx.data());
        let mut tx = WorldTransaction::new(format!("perishable-feed-lane:{district}"));
        district::bus_delta(ctx, &bm, district::lease(ctx, &bm, None)?, &mut tx)?;
        store.commit(&tx, Some(&surface))?;
    }
    Ok(changed)
}

/// Repair perishable pack belt feeds in one home-surface district.
pub(crate) fn repair_district(ctx: &LogisticsContext, district_id: &str, mode: &str) -> Result<Json> {
    repair_district_inner(ctx, district_id, mode, false)
}

/// Dry-run status for side-research decisions: report path transit fractions and
/// whether any perishable path still exceeds the 5% spoil-life threshold.
pub(crate) fn inspect_home(ctx: &LogisticsContext) -> Result<Json> {
    let surface = ctx.surface();
    let store = district::store(ctx)?;
    let districts: Vec<String> = store.with_snapshot(Some(&surface), |snap| {
        snap.district_data.iter().filter_map(|(did, blob)| {
            let bus = blob.get("bus_state")?;
            let arr = bus.get("modules").and_then(Json::as_array)?;
            let mut pad = false;
            let mut lab = false;
            for m in arr {
                let kind = m.get("kind").and_then(Json::as_str).unwrap_or("");
                let mut has_pad = kind == "landing";
                let mut has_lab = false;
                if let Some(ents) = m.get("entities").and_then(Json::as_array) {
                    for e in ents {
                        match e.get("name").and_then(Json::as_str) {
                            Some("cargo-landing-pad") => has_pad = true,
                            Some("lab") => has_lab = true,
                            _ => {}
                        }
                    }
                }
                pad |= has_pad;
                lab |= has_lab;
            }
            (pad && lab).then(|| did.clone())
        }).collect()
    })?;
    let mut items: Vec<Json> = Vec::new();
    let mut over = false;
    let mut seen: Vec<String> = Vec::new();
    for did in districts {
        let report = repair_district_inner(ctx, &did, "instant", true)?;
        if report.get("skipped").is_none() {
            seen.push(did.clone());
            if let Some(rows) = report.get("items").and_then(Json::as_array) {
                for row in rows {
                    let mut row = row.clone();
                    row["district"] = json!(did);
                    items.push(row);
                }
            }
            if report.get("path_over_5pct") == Some(&json!(true)) {
                over = true;
            }
        }
    }
    Ok(json!({
        "surface": surface,
        "path_over_5pct": over,
        "items": items,
        "districts": seen,
    }))
}

fn repair_district_inner(ctx: &LogisticsContext, district_id: &str, mode: &str, dry_run: bool) -> Result<Json> {
    let started = Instant::now();
    let t_prepare = Instant::now();
    let surface = ctx.surface();
    let build_mode = BuildMode::parse(mode).unwrap_or(BuildMode::Instant);
    if build_mode == BuildMode::Ghost {
        return Ok(json!({
            "surface": surface, "district": district_id, "skipped": "ghost_mode",
            "items": [], "chunks": 0, "upgrades": 0, "repaired": [], "already_target": true,
        }));
    }
    let store = district::store(ctx)?;
    let (bus_json, assets) = store.with_snapshot(Some(&surface), |snap| {
        (
            snap.district_data.get(district_id).and_then(|b| b.get("bus_state")).cloned(),
            DistrictAssets::from_snapshot(snap, district_id),
        )
    })?;
    let Some(bus_json) = bus_json else {
        return Ok(json!({
            "surface": surface, "district": district_id, "skipped": "no_bus_state",
            "items": [], "chunks": 0, "upgrades": 0, "repaired": [], "already_target": true,
        }));
    };
    let bus: BusState = serde_json::from_value(bus_json)
        .map_err(|e| Error::Command(format!("领地 {district_id} 总线账本无法解析：{e}")))?;
    let load_ms = elapsed_ms(t_prepare);
    let t_layout = Instant::now();
    let has_landing = bus.modules.iter().chain(bus.detached.iter())
        .any(|m| m.kind == "landing" || m.entities.iter().any(|e| e.name == "cargo-landing-pad"));
    let has_labs = bus.modules.iter().chain(bus.detached.iter())
        .any(|m| m.entities.iter().any(|e| matches!(e.name.as_str(), "lab" | "biolab")));
    if !has_landing || !has_labs {
        return Ok(json!({
            "surface": surface, "district": district_id, "skipped": "no_landing_or_labs",
            "items": [], "chunks": 0, "upgrades": 0, "repaired": [], "already_target": true,
        }));
    }
    let data = ctx.data();
    let bm = BusManager::new(bus.clone(), data.clone());
    let lay = bm.full_layout()?;
    let graph = FeedGraph::new(&lay, &data, &assets);
    let layout_ms = elapsed_ms(t_layout);
    let t_trace = Instant::now();
    let mut perishable: BTreeSet<String> = BTreeSet::new();
    for m in bus.modules.iter().chain(bus.detached.iter()) {
        if m.kind == "landing" || m.entities.iter().any(|e| e.name == "cargo-landing-pad") {
            for p in &m.ports {
                if p.kind == "out" {
                    for it in &p.items {
                        if data.items.get(it).is_some_and(|proto| proto.spoil_ticks > 0) {
                            perishable.insert(it.clone());
                        }
                    }
                }
            }
        }
    }
    let target_belt = upgrade_math::best_upgrade_tier("belt", &ctx.tech(), &data);
    let mut item_rows: Vec<Json> = Vec::new();
    let mut path_upgrade_nodes: HashSet<Tile> = HashSet::new();
    let mut path_lanes: BTreeMap<i64, String> = BTreeMap::new();
    let mut full_path_tiles: BTreeSet<(i64, i64)> = BTreeSet::new();
    let mut items_selected: Vec<String> = Vec::new();
    for item in &perishable {
        let spoil_ticks = data.items.get(item).map(|p| p.spoil_ticks).unwrap_or(0).max(0) as u64;
        let starts = landing_starts(&bus, &graph.occ, &lay, item);
        let ends = lab_end_tiles(&lay, &data, &graph.occ, item);
        if starts.is_empty() || ends.is_empty() {
            continue;
        }
        let (nodes, transit_scaled) = graph.trace(&starts, &ends);
        if nodes.is_empty() {
            continue;
        }
        let reachable_ends = ends.iter().filter(|t| nodes.contains(*t) || true).count();
        let _ = reachable_ends;
        let transit_ticks = (transit_scaled as f64 / 1000.0).round() as u64;
        let fraction = if spoil_ticks > 0 { transit_ticks as f64 / spoil_ticks as f64 } else { 0.0 };
        let over = spoil_ticks > 0
            && (transit_scaled as u128) * 20 > (spoil_ticks as u128) * 1000;
        let path_count = nodes.len();
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for t in &nodes {
            if let Some(&i) = graph.occ.get(t) {
                *counts.entry(graph.actual[i].as_str()).or_default() += 1;
            }
        }
        let mut by_name = serde_json::Map::new();
        let mut name_keys: Vec<&str> = counts.keys().copied().collect();
        name_keys.sort_unstable();
        for k in name_keys { by_name.insert(k.to_string(), json!(counts[k])); }
        item_rows.push(json!({
            "item": item,
            "starts": starts.len(),
            "ends_reachable": path_count,
            "path_entities": {
                "belt": nodes.iter().filter(|t| graph.occ.get(t).is_some_and(|&i| is_belt(&graph.actual[i]))).count(),
                "underground": nodes.iter().filter(|t| graph.occ.get(t).is_some_and(|&i| is_ug(&graph.actual[i]))).count(),
                "splitter": nodes.iter().filter(|t| graph.occ.get(t).is_some_and(|&i| is_splitter(&graph.actual[i]))).count(),
            },
            "by_name": Json::Object(by_name),
            "transit_ticks": transit_ticks,
            "spoil_ticks": spoil_ticks,
            "transit_fraction": (fraction * 10000.0).round() / 10000.0,
            "threshold_fraction": MAX_TRANSIT_FRACTION,
            "upgrade_selected": over,
            "target_tier": target_belt,
        }));
        for t in &nodes {
            full_path_tiles.insert((t.0, t.1));
        }
        if over {
            items_selected.push(item.clone());
            path_upgrade_nodes.extend(nodes);
            let landing_ids: HashSet<&str> = bus.modules.iter().chain(bus.detached.iter())
                .filter(|m| m.kind == "landing" || m.entities.iter().any(|e| e.name == "cargo-landing-pad"))
                .map(|m| m.id.as_str()).collect();
            for f in &bus.feeds {
                if landing_ids.contains(f.module.as_str())
                    && bus.lanes.iter().any(|l| l.index == f.lane && l.item == *item)
                {
                    path_lanes.insert(f.lane, target_belt.clone());
                }
            }
        }
    }
    let trace_ms = elapsed_ms(t_trace);
    if dry_run {
        let over = item_rows.iter().any(|r| r.get("upgrade_selected") == Some(&json!(true)));
        return Ok(json!({
            "surface": surface, "district": district_id, "dry_run": true,
            "items": item_rows, "path_over_5pct": over,
            "load_ms": load_ms, "layout_ms": layout_ms, "trace_ms": trace_ms,
            "elapsed_ms": elapsed_ms(started),
        }));
    }
    let mut upgrades: Vec<UpgradeEnt> = if items_selected.is_empty() {
        Vec::new()
    } else {
        build_upgrades(&graph, &path_upgrade_nodes, &target_belt, &data)
    };
    for u in upgrades.iter_mut().filter(|u| u.is_ug) {
        let e = &graph.lay.entities[u.idx];
        let (a, b) = if e.is_ug_input() {
            match graph.ug_pair.get(&e.tile()).copied() {
                Some(out) => (e.tile(), out),
                None => continue,
            }
        } else {
            match graph.ug_pair.iter().find(|(_, &out)| out == e.tile()) {
                Some((&inp, _)) => (inp, e.tile()),
                None => continue,
            }
        };
        let (p0, p1) = if a <= b { (a, b) } else { (b, a) };
        u.spec["pg"] = json!(format!("{}:{}:{}:{}", p0.0, p0.1, p1.0, p1.1));
    }
    let units = pair_ug_units(&graph, upgrades.clone());
    let chunks = chunk_units(units);
    let mut hash_parts: Vec<String> = vec![
        surface.clone(), district_id.to_string(), target_belt.clone(),
        perishable.iter().cloned().collect::<Vec<_>>().join(","),
    ];
    hash_parts.extend(full_path_tiles.iter().map(|(x, y)| format!("{x}:{y}")));
    let plan_id = format!("perishable-feed-{surface}-{}", short_hash(&hash_parts));
    let recorded = store.with_snapshot(Some(&surface), |s| s.plans.get(&plan_id).cloned())?;
    let active_recorded = recorded.as_ref().filter(|r| r.status != "done" && r.status != "abandoned" && r.status != "failed").cloned();
    if upgrades.is_empty() && active_recorded.is_none() {
        let lane_changed = update_lane_ledger(ctx, &path_lanes)?;
        return Ok(json!({
            "surface": surface, "district": district_id,
            "items": item_rows, "upgrades": 0, "chunks": 0,
            "repaired": [], "already_target": true, "lane_belts_updated": lane_changed,
            "target_tier": target_belt, "elapsed_ms": elapsed_ms(started),
        }));
    }
    let mut rec = match active_recorded {
        Some(r) if r.status != "abandoned" && r.status != "failed" => r,
        _ => {
            let mut plan = Plan::new(&plan_id, &format!("perishable-feed:{surface}"), 0.0);
            plan.district_id = district_id.to_string();
            let mut prev: Option<String> = None;
            let n_chunks = chunks.len();
            for (i, chunk) in chunks.iter().enumerate() {
                let sid = format!("chunk-{:03}", i + 1);
                let mut step = PlanStep::new(
                    &sid,
                    "upgrade",
                    &format!("易腐包供料带提速 {surface} {district_id} 块 {} 个实体", i + 1),
                );
                if let Some(prev_id) = &prev {
                    step.needs.push(prev_id.clone());
                }
                let specs: Vec<Json> = chunk.iter().map(|u| u.spec.clone()).collect();
                let updates: Vec<Json> = chunk.iter().map(|u| u.update.clone()).collect();
                step.entities = specs.len() as i64;
                step.params.insert("entities".into(), json!(specs));
                let mut pf = serde_json::Map::new();
                pf.insert("district".into(), json!(district_id));
                pf.insert("updates".into(), json!(updates));
                if i + 1 == n_chunks && !path_lanes.is_empty() {
                    let lane_map: serde_json::Map<String, Json> = path_lanes.iter()
                        .map(|(k, v)| (k.to_string(), json!(v))).collect();
                    pf.insert("lane_belts".into(), Json::Object(lane_map));
                }
                step.params.insert("_perishable_feed".into(), Json::Object(pf));
                prev = Some(sid);
                plan.steps.push(step);
            }
            let snap = store.save_plan(&plan, Some(&surface), "pending")?;
            snap.plans.get(&plan_id).cloned()
                .ok_or_else(|| Error::Command(format!("找不到刚保存的易腐供料带计划 {plan_id}")))?
        }
    };
    let mut step_ms: Vec<f64> = Vec::new();
    let mut last_error: Option<String> = None;
    let mut planned_chunks = rec.plan.steps.len();
    if planned_chunks == 0 { planned_chunks = chunks.len(); }
    let max_calls = planned_chunks + 2;
    for _ in 0..max_calls {
        if rec.status == "done" {
            break;
        }
        let before_done = rec.plan.steps.iter().filter(|s| s.status == "done").count();
        let t = Instant::now();
        let result = plan_run::run_locked(
            ctx,
            rec.clone(),
            plan_run::Options {
                mode: Some(build_mode),
                max_steps: planned_chunks + 1,
                wait: true,
                timeout: 120.0,
            },
        );
        let ms = elapsed_ms(t);
        step_ms.push(ms);
        match result {
            Ok(_) => {}
            Err(err) => {
                last_error = Some(err.to_string());
                break;
            }
        }
        let Some(next) = store.with_snapshot(Some(&surface), |s| s.plans.get(&plan_id).cloned())? else {
            last_error = Some("plan disappeared from ledger".into());
            break;
        };
        rec = next;
        if rec.status == "failed" {
            last_error = Some("build failed".into());
            break;
        }
        let after_done = rec.plan.steps.iter().filter(|s| s.status == "done").count();
        if after_done == before_done && rec.status != "done" {
            let pending = rec.plan.steps.iter().any(|s| matches!(s.status.as_str(), "submitted" | "pending"));
            if !pending {
                break;
            }
        }
    }
    let done_steps: Vec<Json> = rec.plan.steps.iter().filter(|s| s.status == "done").map(|s| json!(s.id)).collect();
    let failed_steps: Vec<Json> = rec.plan.steps.iter().filter(|s| s.status == "failed").map(|s| json!(s.id)).collect();
    let finished = rec.status == "done";
    let lane_ledger_changed = if finished { update_lane_ledger(ctx, &path_lanes)? } else { false };
    let lane_updated = lane_ledger_changed || (finished && !path_lanes.is_empty());
    let repaired: Vec<Json> = if finished {
        vec![json!({
            "plan": plan_id,
            "entities": upgrades.len(),
            "chunks": chunks.len(),
            "target_tier": target_belt,
            "items": items_selected,
        })]
    } else { vec![] };
    let mut report = json!({
        "surface": surface,
        "district": district_id,
        "ok": finished,
        "items": item_rows,
        "upgrades": upgrades.len(),
        "chunks": chunks.len(),
        "chunk_size": CHUNK_ENTITIES,
        "builder_tick_budget": BUILDER_TICK_BUDGET,
        "plan": plan_id,
        "plan_status": rec.status,
        "done_steps": done_steps,
        "failed_steps": failed_steps,
        "repaired": repaired,
        "already_target": false,
        "target_tier": target_belt,
        "lane_belts": path_lanes.keys().map(|k| k.to_string()).collect::<Vec<_>>(),
        "lane_belts_updated": lane_updated,
        "max_step_ms": step_ms.iter().copied().fold(0.0f64, f64::max),
        "total_step_ms": (step_ms.iter().sum::<f64>() * 10.0).round() / 10.0,
        "load_ms": load_ms,
        "layout_ms": layout_ms,
        "trace_ms": trace_ms,
        "elapsed_ms": elapsed_ms(started),
    });
    if let Some(err) = last_error {
        report["error"] = json!(err);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    #[ignore]
    fn formal_ledger_probe() {
        let dir = std::env::var("PF_FORMAL_DIR").expect("PF_FORMAL_DIR");
        let store = crate::world::WorldStore::new(Path::new(&dir), "nauvis");
        let data = crate::rules::gamedata::bundled_space_age();
        let (bus_json, district_id, assets) = store.with_snapshot(Some("nauvis"), |snap| {
            let mut found = None;
            for (did, blob) in &snap.district_data {
                let Some(b) = blob.get("bus_state") else { continue };
                let Ok(bus) = serde_json::from_value::<BusState>(b.clone()) else { continue };
                let has_pad = bus.modules.iter().chain(bus.detached.iter()).any(|m| m.kind == "landing" || m.entities.iter().any(|e| e.name == "cargo-landing-pad"));
                let has_lab = bus.modules.iter().chain(bus.detached.iter()).any(|m| m.entities.iter().any(|e| e.name == "lab"));
                if has_pad && has_lab {
                    found = Some((b.clone(), did.clone(), DistrictAssets::from_snapshot(snap, did)));
                    break;
                }
            }
            found
        }).unwrap().expect("district with pad and labs");
        let bus: BusState = serde_json::from_value(bus_json).unwrap();
        let bm = BusManager::new(bus.clone(), data.clone());
        let lay = bm.full_layout().unwrap();
        let graph = FeedGraph::new(&lay, &data, &assets);
        println!("PROBE district={district_id} layout_entities={} occ={}", lay.entities.len(), graph.occ.len());
        let item = "agricultural-science-pack";
        let starts = landing_starts(&bus, &graph.occ, &lay, item);
        let ends = lab_end_tiles(&lay, &data, &graph.occ, item);
        let (nodes, transit_scaled) = graph.trace(&starts, &ends);
        let mut names: BTreeMap<String, usize> = BTreeMap::new();
        for t in &nodes {
            if let Some(&i) = graph.occ.get(t) {
                *names.entry(graph.actual[i].clone()).or_default() += 1;
            }
        }
        println!("PROBE starts={starts:?} ends={ends:?}");
        println!("PROBE nodes={} transit_ticks={} fraction={:.5}", nodes.len(), transit_scaled / 1000, transit_scaled as f64 / 1000.0 / 216000.0);
        println!("PROBE names={names:?}");
        for tier in ["fast-transport-belt", "express-transport-belt", "turbo-transport-belt"] {
            let ups = build_upgrades(&graph, &nodes, tier, &data);
            let mut by_new: BTreeMap<String, usize> = BTreeMap::new();
            for u in &ups { *by_new.entry(u.new.clone()).or_default() += 1; }
            println!("PROBE target={tier} upgrades={} by_new={by_new:?}", ups.len());
            if tier == "fast-transport-belt" {
                let sample: Vec<(i64,i64,String)> = ups.iter().take(8).map(|u| (u.tile.0,u.tile.1,u.old.clone())).collect();
                println!("PROBE sample={sample:?}");
            }
        }
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use crate::core::{Bridge, Settings};
    use crate::execution::district;
    use crate::geometry::bus_layout::{ModuleRec, RouteRec};
    use crate::perception::PerceptionEngine;
    use crate::rules::TechState;
    use crate::world::WorldStore;
    use std::sync::{Arc, Mutex, RwLock};

    const ITEM: &str = "agricultural-science-pack";

    fn data() -> Arc<GameData> {
        crate::rules::gamedata::bundled_space_age()
    }

    fn fast_tech() -> TechState {
        let mut st = TechState::default();
        for n in ["fast-transport-belt", "fast-underground-belt", "fast-splitter"] {
            st.enabled.insert(n.into());
        }
        st
    }

    fn express_tech() -> TechState {
        let mut st = fast_tech();
        for n in ["express-transport-belt", "express-underground-belt", "express-splitter"] {
            st.enabled.insert(n.into());
        }
        st
    }

    fn assets_for(ents: &[Entity]) -> DistrictAssets {
        let mut by_tile = HashMap::new();
        for e in ents {
            for t in e.tiles() {
                by_tile.entry(t).or_insert_with(|| e.name.clone());
            }
        }
        DistrictAssets { by_tile }
    }

    fn small_graph() -> (Layout, Arc<GameData>, DistrictAssets, BusState) {
        let d = data();
        let ents = vec![
            Entity::new("transport-belt", 1, 1, 1, 1, 4),
            Entity::new("fast-transport-belt", 2, 1, 1, 1, 4),
            Entity::new("underground-belt", 3, 1, 1, 1, 4).ug_kind("input"),
            Entity::new("transport-belt", 4, 1, 1, 1, 0), // crossing other lane north-south
            Entity::new("transport-belt", 5, 1, 1, 1, 0),
            Entity::new("underground-belt", 6, 1, 1, 1, 4).ug_kind("output"),
            Entity::new("transport-belt", 7, 1, 1, 1, 4),
            Entity::new("splitter", 8, 0, 1, 2, 4),
            Entity::new("transport-belt", 9, 1, 1, 1, 4),
            Entity::new("fast-inserter", 10, 1, 1, 1, 12),
            Entity::new("lab", 11, 1, 3, 3, 0),
        ];
        let assets = assets_for(&ents);
        let lay = Layout::with_entities(ents);
        let mut bus = BusState::new(0, 20);
        bus.modules.push(ModuleRec {
            id: "landing-m".into(), name: "landing".into(), kind: "landing".into(),
            x: 0, y: 0, width: 3, height: 3, entities: vec![], ports: vec![],
            external: vec![], warnings: vec![], info: Default::default(),
        });
        bus.modules[0].ports.push(crate::geometry::templates::base::Port::new(
            "out", "out:ag", vec![ITEM.into()], 1, 1, 4, 0.5,
        ));
        (lay, d, assets, bus)
    }

    #[test]
    fn trace_uses_actual_tiers_ug_jumps_splitter_and_excludes_crossings() {
        let (lay, d, assets, bus) = small_graph();
        let graph = FeedGraph::new(&lay, &d, &assets);
        let starts = landing_starts(&bus, &graph.occ, &lay, ITEM);
        let ends = lab_end_tiles(&lay, &d, &graph.occ, ITEM);
        assert_eq!(starts, vec![(1, 1)]);
        assert_eq!(ends, HashSet::from([(9, 1)]));
        let (nodes, transit_scaled) = graph.trace(&starts, &ends);
        assert_eq!(nodes, HashSet::from([(1,1),(2,1),(3,1),(6,1),(7,1),(8,1),(9,1)]));
        assert!(!nodes.contains(&(4, 1)) && !nodes.contains(&(5, 1)), "crossing belts excluded");
        assert_eq!(transit_scaled, 240_000, "mixed path = 240 ticks (32+16+3*32+32+32+32)");
        let names: Vec<String> = {
            let mut v: Vec<_> = nodes.iter().map(|t| graph.actual[graph.occ[t]].clone()).collect();
            v.sort(); v
        };
        assert_eq!(names.iter().filter(|n| *n == "fast-transport-belt").count(), 1);
    }

    #[test]
    fn target_upgrades_only_path_entities_including_ug_pair_and_splitter() {
        let (lay, d, assets, _) = small_graph();
        let graph = FeedGraph::new(&lay, &d, &assets);
        let nodes: HashSet<Tile> = [(1,1),(2,1),(3,1),(6,1),(7,1),(8,1),(9,1)].into_iter().collect();
        let fast = build_upgrades(&graph, &nodes, "fast-transport-belt", &d);
        let mut by_new: BTreeMap<String, usize> = BTreeMap::new();
        let mut tiles = HashSet::new();
        for u in &fast {
            *by_new.entry(u.new.clone()).or_default() += 1;
            tiles.insert((u.tile, u.old.clone()));
            assert_eq!(u.spec["up"], json!(u.old));
        }
        assert_eq!(by_new, BTreeMap::from([
            ("fast-splitter".into(), 1),
            ("fast-transport-belt".into(), 3), // (1,1),(7,1),(9,1); (2,1) already fast
            ("fast-underground-belt".into(), 2),
        ]));
        assert_eq!(fast.len(), 6);
        assert!(!fast.iter().any(|u| u.tile == (4,1) || u.tile == (5,1) || u.tile == (2,1)));
        let units = pair_ug_units(&graph, fast.clone());
        assert!(units.iter().any(|u| u.len() == 2 && u.iter().all(|x| x.new == "fast-underground-belt")));
        let turbo = build_upgrades(&graph, &nodes, "turbo-transport-belt", &d);
        assert_eq!(turbo.len(), 7, "all path entities incl already fast and UG pair upgrade");
        assert!(turbo.iter().all(|u| u.new.starts_with("turbo-")));
        assert!(!turbo.iter().any(|u| u.tile == (4,1) || u.tile == (5,1)));
    }

    #[test]
    fn target_tier_tracks_unlocked_tech_fast_express_turbo() {
        let d = data();
        assert_eq!(crate::geometry::upgrade_math::best_upgrade_tier("belt", &fast_tech(), &d), "fast-transport-belt");
        assert_eq!(crate::geometry::upgrade_math::best_upgrade_tier("belt", &express_tech(), &d), "express-transport-belt");
        assert_eq!(crate::geometry::upgrade_math::best_upgrade_tier("belt", &TechState::everything(), &d), "turbo-transport-belt");
        let check = build_upgrades(
            &FeedGraph::new(
                &Layout::with_entities(vec![Entity::new("transport-belt", 0, 0, 1, 1, 4)]),
                &d,
                &assets_for(&[Entity::new("transport-belt", 0, 0, 1, 1, 4)]),
            ),
            &HashSet::from([(0, 0)]),
            &crate::geometry::upgrade_math::best_upgrade_tier("belt", &express_tech(), &d),
            &d,
        );
        assert_eq!(check.len(), 1);
        assert_eq!(check[0].new, "express-transport-belt");
    }

    #[test]
    fn threshold_is_five_percent_of_spoil_life() {
        // 240 ticks transit vs 4800 ticks = exactly 5% (not selected), vs 4000 = 6% (selected).
        assert!(!(240_000u128 * 20 > 4800u128 * 1000));
        assert!(240_000u128 * 20 > 4000u128 * 1000);
    }

    #[test]
    fn chunks_respect_entity_budget_and_keep_ug_pairs_atomic() {
        let d = data();
        let n = CHUNK_ENTITIES - 1;
        let mut ents: Vec<Entity> = (1..=n as i64)
            .map(|x| Entity::new("transport-belt", x, 1, 1, 1, 4))
            .collect();
        ents.push(Entity::new("underground-belt", (n + 1) as i64, 1, 1, 1, 4).ug_kind("input"));
        ents.push(Entity::new("transport-belt", (n + 2) as i64, 2, 1, 1, 0));
        ents.push(Entity::new("underground-belt", (n + 3) as i64, 1, 1, 1, 4).ug_kind("output"));
        let lay = Layout::with_entities(ents.clone());
        let assets = assets_for(&ents);
        let graph = FeedGraph::new(&lay, &d, &assets);
        let nodes: HashSet<Tile> = (1..=n as i64).map(|x| (x, 1)).chain([((n + 1) as i64, 1), ((n + 3) as i64, 1)]).collect();
        let ups = build_upgrades(&graph, &nodes, "fast-transport-belt", &d);
        assert_eq!(ups.len(), CHUNK_ENTITIES + 1);
        let chunks = chunk_units(pair_ug_units(&graph, ups));
        assert!(chunks.iter().all(|c| c.len() <= CHUNK_ENTITIES), "chunk sizes {:?}", chunks.iter().map(Vec::len).collect::<Vec<_>>());
        assert_eq!(chunks.iter().map(Vec::len).sum::<usize>(), CHUNK_ENTITIES + 1);
        let ug_chunks: Vec<usize> = chunks.iter().enumerate()
            .filter(|(_, c)| c.iter().any(|u| u.is_ug))
            .map(|(i, _)| i).collect();
        assert_eq!(ug_chunks.len(), 1, "both UG ends stay in one chunk");
        assert_eq!(chunks[ug_chunks[0]].iter().filter(|u| u.is_ug).count(), 2);
        assert_eq!(chunks.iter().map(Vec::len).collect::<Vec<_>>(), vec![n, 2]);
    }

    struct TestBridge {
        built: Mutex<Vec<Vec<Json>>>,
        requests: Mutex<Vec<Json>>,
        jobs: Mutex<Vec<Json>>,
    }

    impl Bridge for TestBridge {
        fn call(&self, cmd: &str, args: Json) -> crate::core::Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 1})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "resource_grid" | "resource_entities" | "pole_networks" => Ok(json!({"rows": [], "entities": [], "networks": []})),
                "export_prototypes" => Ok(json!({})),
                "set_config" | "generate_chunks" => Ok(json!({"ok": true})),
                "get_config" => Ok(json!({
                    "human_margin": 2, "build_mode": "instant",
                    "build_mode_from_game": true, "free_materials": false, "auto_craft": false,
                })),
                "build" => {
                    self.requests.lock().unwrap().push(args.clone());
                    let ents = args["entities"].as_array().cloned().unwrap_or_default();
                    let mut jobs = self.jobs.lock().unwrap();
                    let jid = (jobs.len() + 1) as u64;
                    jobs.push(json!({
                        "id": jid, "state": "done",
                        "label": args["label"].as_str().unwrap_or(""),
                        "mode": args["mode"].as_str().unwrap_or("instant"),
                        "counts": {"done": ents.len(), "exists": 0},
                    }));
                    self.built.lock().unwrap().push(ents.clone());
                    Ok(json!({"ok": true, "accepted": true, "job": jid, "state": "done"}))
                }
                "job_status" => {
                    let jobs = self.jobs.lock().unwrap();
                    if let Some(id) = args["id"].as_u64() {
                        Ok(jobs.iter().find(|j| j["id"].as_u64() == Some(id)).cloned()
                            .unwrap_or_else(|| json!({"id": id, "state": "gone"})))
                    } else { Ok(json!(jobs.clone())) }
                }
                other => Err(crate::core::Error::Command(format!("unexpected perishable feed mock: {other}"))),
            }
        }
    }

    fn short_spoil_data() -> Arc<GameData> {
        let base = crate::rules::gamedata::bundled_space_age();
        let mut cloned = (*base).clone();
        if let Some(it) = cloned.items.get_mut(ITEM) { it.spoil_ticks = 10_000; }
        Arc::new(cloned)
    }

    fn make_world(n_belts: i64, tech: TechState) -> (LogisticsContext, std::path::PathBuf, Arc<TestBridge>, String, String) {
        make_world_data(n_belts, tech, data())
    }

    fn make_world_data(n_belts: i64, tech: TechState, d: Arc<GameData>) -> (LogisticsContext, std::path::PathBuf, Arc<TestBridge>, String, String) {
        let mut path_ents: Vec<Entity> = (1..=n_belts)
            .map(|x| Entity::new("transport-belt", x, 1, 1, 1, 4)).collect();
        let inserter = Entity::new("fast-inserter", n_belts + 1, 1, 1, 1, 12);
        let lab = Entity::new("lab", n_belts + 2, 1, 3, 3, 0);
        let all_ents: Vec<Entity> = path_ents.iter().cloned().chain([inserter.clone(), lab.clone()]).collect();
        let did = "bus-test".to_string();
        let split = ((n_belts / 2).max(1)) as usize;
        let first: Vec<Entity> = path_ents[..split].to_vec();
        let last: Vec<Entity> = path_ents[split..].to_vec();
        let mut bus = BusState::new(0, 20);
        bus.end_x = n_belts + 8;
        let mut landing = ModuleRec {
            id: "landing-m".into(), name: "landing".into(), kind: "landing".into(),
            x: 0, y: 0, width: split as i64 + 1, height: 4, entities: first,
            ports: vec![], external: vec![], warnings: vec![], info: Default::default(),
        };
        landing.ports.push(crate::geometry::templates::base::Port::new(
            "out", "out:ag", vec![ITEM.into()], 1, 1, 4, 0.5,
        ));
        let mut lab_mod = ModuleRec {
            id: "labs-m".into(), name: "labs".into(), kind: "factory".into(),
            x: split as i64 + 1, y: 0, width: n_belts - split as i64 + 5, height: 5,
            entities: last.into_iter().chain([inserter, lab]).collect(),
            ports: vec![], external: vec![], warnings: vec![], info: Default::default(),
        };
        lab_mod.ports.push(crate::geometry::templates::base::Port::new(
            "in", "in:ag", vec![ITEM.into()], n_belts + 1, 1, 12, 0.1,
        ));
        let route_ent = path_ents.remove(0);
        let mut bus = bus;
        bus.modules = vec![landing, lab_mod];
        bus.routes.push(RouteRec { module: "landing-m".into(), port: "out:ag".into(), entities: vec![route_ent.clone()] });
        // Ensure route entity does not duplicate the belt at (1,1): remove from module if present.
        if let Some(m) = bus.modules.iter_mut().find(|m| m.id == "landing-m") {
            if m.entities.len() > 1 && m.entities.iter().any(|e| e.x == route_ent.x && e.y == route_ent.y) {
                m.entities.retain(|e| !(e.x == route_ent.x && e.y == route_ent.y));
            }
        }
        let all_ents: Vec<Entity> = all_ents;
        let specs: Vec<Json> = all_ents.iter().map(Entity::to_spec).collect();
        let assets: serde_json::Map<String, Json> = json_entities_to_asset_records(&specs, "ai", &did, "seed")
            .into_iter().map(|a| { let id = a.asset_id.clone(); (id, serde_json::to_value(a).unwrap()) }).collect();
        let snapshot = json!({
            "schema_version": 2, "surface": "nauvis", "planet": "nauvis",
            "active_district": did,
            "district_data": { did.clone(): { "bus_state": serde_json::to_value(&bus).unwrap() } },
            "assets": { "assets": Json::Object(assets), "player_tiles": [] },
            "plans": {},
        });
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-perishable-feed-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(dir.join("worlds")).unwrap();
        std::fs::write(dir.join("worlds").join("nauvis.world.json"), serde_json::to_string(&snapshot).unwrap()).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let bridge = Arc::new(TestBridge { built: Mutex::new(Vec::new()), requests: Mutex::new(Vec::new()), jobs: Mutex::new(Vec::new()) });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            state_file: dir.join("base_state.json"),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(), bridge.clone() as Arc<dyn Bridge>, Some(d), Some(tech),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store), Some(did.clone()), None);
        (ctx, dir, bridge, did, "nauvis".into())
    }

    #[test]
    fn long_lane_upgrades_chunked_then_idempotent_and_updates_ledger() {
        let (ctx, dir, bridge, did, _) = make_world(340, fast_tech());
        let report = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(report["ok"], json!(true), "{report}");
        assert_eq!(report["target_tier"], json!("fast-transport-belt"));
        assert_eq!(report["upgrades"], json!(340));
        assert_eq!(report["chunks"], json!(1), "340 <= 512 one durable plan step");
        assert_eq!(report["builder_tick_budget"], json!(40));
        assert_eq!(report["plan_status"], json!("done"));
        let calls = bridge.built.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        let sizes: Vec<usize> = calls.iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![340]);
        assert!(sizes.iter().all(|&n| n <= CHUNK_ENTITIES));
        let reqs = bridge.requests.lock().unwrap().clone();
        assert_eq!(reqs[0]["defer_preflight"], json!(true), "large step defers preflight in 40-entity ticks");
        assert!(calls.iter().flatten().all(|s| s["up"] == json!("transport-belt") && s["n"] == json!("fast-transport-belt")));
        assert!(calls.iter().flatten().all(|s| {
            let x = s["x"].as_f64().unwrap();
            (1.5..=340.5).contains(&x) || (x == 0.5)
        }), "no crossing or unrelated entity in requests");
        // Ledger: module/route entity names and asset records updated once; no old yellow path asset remains.
        let store = district::store(&ctx).unwrap();
        let snap = store.snapshot(Some("nauvis")).unwrap();
        let updated_bus: BusState = serde_json::from_value(snap.district_data[&did]["bus_state"].clone()).unwrap();
        let all_mod_ents: Vec<&Entity> = updated_bus.modules.iter().flat_map(|m| m.entities.iter())
            .chain(updated_bus.routes.iter().flat_map(|r| r.entities.iter())).collect();
        assert_eq!(all_mod_ents.iter().filter(|e| e.name == "fast-transport-belt").count(), 340, "module/route entities renamed");
        assert_eq!(all_mod_ents.iter().filter(|e| e.name == "transport-belt").count(), 0);
        let assets = &snap.assets.assets;
        assert_eq!(assets.values().filter(|a| a.name == "fast-transport-belt").count(), 340);
        assert_eq!(assets.values().filter(|a| a.name == "transport-belt").count(), 0);
        // Second run is idempotent: no build calls, no plan change.
        let before = bridge.built.lock().unwrap().len();
        let again = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(again["already_target"], json!(true), "{again}");
        assert_eq!(again["upgrades"], json!(0));
        assert_eq!(bridge.built.lock().unwrap().len(), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restart_mid_chunks_resumes_same_plan_and_mixed_tiers_work() {
        // Start from a fixture and produce a complete plan, then rewind the ledger to the
        // state after chunk-001 only (mixed fast + yellow on the lane) and resume.
        let (ctx, dir, bridge, did, _) = make_world_data(600, fast_tech(), short_spoil_data());
        let first = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(first["ok"], json!(true), "{first}");
        let plan_id = first["plan"].as_str().unwrap().to_string();
        let built_first: Vec<Vec<Json>> = bridge.built.lock().unwrap().clone();
        assert_eq!(built_first.len(), 2, "600 = 512 + 88 plan steps");
        let store = district::store(&ctx).unwrap();
        let snap = store.snapshot(Some("nauvis")).unwrap();
        let mut world_val = serde_json::to_value(&snap).unwrap();
        // Rewind ledger: all path entities back to yellow, then simulate chunk-001 and
        // chunk-002 already done? Keep mixed: apply only chunk-001 by replacing bus/asset
        // names for the first 32 coords.
        let first_coords: HashSet<(i64, i64)> = built_first[0].iter().map(|s|
            (s["x"].as_f64().unwrap().floor() as i64, s["y"].as_f64().unwrap().floor() as i64)
        ).collect();
        assert_eq!(first_coords.len(), 512);
        // Convert back all bus entities to old name.
        let bus_val = &mut world_val["district_data"][&did]["bus_state"];
        let rename_all = |ents: &mut Vec<Json>| {
            for e in ents {
                if e["name"] == "fast-transport-belt" {
                    let x = e["x"].as_i64().unwrap(); let y = e["y"].as_i64().unwrap();
                    e["name"] = json!(if first_coords.contains(&(x,y)) { "fast-transport-belt" } else { "transport-belt" });
                }
            }
        };
        for m in bus_val["modules"].as_array_mut().unwrap() { rename_all(m["entities"].as_array_mut().unwrap()); }
        for r in bus_val["routes"].as_array_mut().unwrap() { rename_all(r["entities"].as_array_mut().unwrap()); }
        // Assets: revert all path fast assets except first_coords.
        for a in world_val["assets"]["assets"].as_object_mut().unwrap().values_mut() {
            if a["name"] == "fast-transport-belt" {
                let x = a["x"].as_i64().unwrap(); let y = a["y"].as_i64().unwrap();
                if !first_coords.contains(&(x,y)) { a["name"] = json!("transport-belt"); }
            }
        }
        // Plan status: running, chunks 2.. pending, chunk-001 done.
        let plan = &mut world_val["plans"][&plan_id];
        plan["status"] = json!("running");
        for (i, step) in plan["plan"]["steps"].as_array_mut().unwrap().iter_mut().enumerate() {
            if i == 0 { step["status"] = json!("done"); }
            else { step["status"] = json!("pending"); step["job"] = Json::Null; step["jobs"] = json!([]); }
        }
        std::fs::write(dir.join("worlds").join("nauvis.world.json"), serde_json::to_string(&world_val).unwrap()).unwrap();
        // Reopen fresh store/context so no cache hides file rewrite.
        let store2 = WorldStore::new(&dir, "nauvis");
        let bridge2 = Arc::new(TestBridge { built: Mutex::new(Vec::new()), requests: Mutex::new(Vec::new()), jobs: Mutex::new(Vec::new()) });
        let settings2 = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(), state_file: dir.join("base_state.json"), ..Default::default()
        }));
        let perception2 = Arc::new(PerceptionEngine::new(
            settings2.clone(), bridge2.clone() as Arc<dyn Bridge>, Some(short_spoil_data()), Some(fast_tech()),
        ));
        let ctx2 = LogisticsContext::new(settings2, perception2, Some(store2), Some(did.clone()), None);
        let resumed = repair_district(&ctx2, &did, "instant").unwrap();
        assert_eq!(resumed["ok"], json!(true), "{resumed}");
        assert_eq!(resumed["plan"], json!(plan_id), "same plan resumed");
        assert_eq!(resumed["upgrades"], json!(88), "remaining step only (600-512)");
        assert_eq!(resumed["chunks"], json!(1), "remaining 88 fits one plan step");
        assert_eq!(bridge2.built.lock().unwrap().iter().map(Vec::len).sum::<usize>(), 88);
        let snap2 = district::store(&ctx2).unwrap().snapshot(Some("nauvis")).unwrap();
        assert_eq!(snap2.assets.assets.values().filter(|a| a.name == "fast-transport-belt").count(), 600);
        assert_eq!(snap2.assets.assets.values().filter(|a| a.name == "transport-belt").count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[ignore]
    fn formal_repair_probe() {
        let dir_s = std::env::var("PF_FORMAL_REPAIR_DIR").expect("PF_FORMAL_REPAIR_DIR");
        let dir = std::path::PathBuf::from(&dir_s);
        let store = WorldStore::new(&dir, "nauvis");
        let bridge = Arc::new(TestBridge { built: Mutex::new(Vec::new()), requests: Mutex::new(Vec::new()), jobs: Mutex::new(Vec::new()) });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            state_file: dir.join("base_state.json"),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(), bridge.clone() as Arc<dyn Bridge>, Some(data()), Some(fast_tech()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store), Some("bus-nauvis-orbit".into()), None);
        let report = repair_district(&ctx, "bus-nauvis-orbit", "instant").unwrap();
        println!("FORMAL_REPORT {}", serde_json::to_string_pretty(&report).unwrap_or_default());
        let calls = bridge.built.lock().unwrap().clone();
        println!("FORMAL_REQUESTS batches={} sizes={:?}", calls.len(), calls.iter().map(Vec::len).collect::<Vec<_>>());
        for s in calls.iter().flatten() {
            println!("SPEC n={} x={} y={} up={}", s["n"], s["x"], s["y"], s["up"]);
        }
    }

    #[test]
    fn dry_inspect_reports_over_threshold_without_building_or_changing_ledger() {
        let (ctx, dir, bridge, _, _) = make_world(340, fast_tech());
        let report = inspect_home(&ctx).unwrap();
        assert_eq!(report["path_over_5pct"], json!(true), "{report}");
        let items = report["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["district"], json!("bus-test"));
        assert!(items[0]["transit_fraction"].as_f64().unwrap() > 0.05);
        assert!(bridge.built.lock().unwrap().is_empty(), "dry inspection must not build");
        let store = district::store(&ctx).unwrap();
        let snap = store.snapshot(Some("nauvis")).unwrap();
        let bus: BusState = serde_json::from_value(snap.district_data["bus-test"]["bus_state"].clone()).unwrap();
        assert!(bus.lane_belts.is_empty());
        assert!(snap.plans.is_empty(), "dry inspection must not create a plan");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lane_tier_ledger_updates_without_touching_other_lanes() {
        let (ctx, dir, _bridge, did, _) = make_world(40, fast_tech());
        let lanes = BTreeMap::from([(144i64, "fast-transport-belt".to_string())]);
        assert!(update_lane_ledger(&ctx, &lanes).unwrap());
        assert!(!update_lane_ledger(&ctx, &lanes).unwrap(), "idempotent");
        let store = district::store(&ctx).unwrap();
        let snap = store.snapshot(Some("nauvis")).unwrap();
        let bus: BusState = serde_json::from_value(snap.district_data[&did]["bus_state"].clone()).unwrap();
        assert_eq!(bus.lane_belts.get(&144).map(String::as_str), Some("fast-transport-belt"));
        assert!(bus.tier_map.is_empty(), "global tier_map untouched");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
