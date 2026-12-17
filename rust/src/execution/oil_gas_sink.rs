//! Explicit refinery gas-lane retrofit (`evolve_factory(action="add_gas_lane")`).
//!
//! Connects a refinery's verified petroleum-gas network to a solid-fuel lane that feeds
//! rocket-fuel machines through a gated chemical-plant branch (storage tank + circuit pump
//! opening only above 20,000 petroleum-gas), so only surplus gas is consumed.  The search
//! works on one world snapshot per action, in a local window around the target lane and
//! nearest gas pipe, with cheap checks first, at most 12 full checks and one 45 s deadline.

use super::{district, gas_sink, plan_run, planning, power, retrofits};
use crate::core::{BuildMode, Error, Json, Result, Tile};
use crate::geometry::bus_layout::{BusManager, BusState, ModuleRec};
use crate::geometry::templates::base::{add, opposite, Entity, Issue, Layout, E, N, S, W};
use crate::geometry::templates::chemical::{self, ChemicalCell, FluidGate};
use crate::geometry::templates::fluids::{check_sa_fluids, is_sa_fluid_entity};
use crate::logistics::base::{is_tile_in_boxes, Box4};
use crate::logistics::fluid::FluidSupplier;
use crate::logistics::mining::Supplier;
use crate::logistics::LogisticsContext;
use crate::perception::scanner::Grid;
use crate::rules::gamedata::GameData;
use crate::world::{PlanRecord, PlanStep, WorldTransaction};
use indexmap::IndexMap;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

const GAS: &str = "petroleum-gas";
const SOLID_FUEL: &str = "solid-fuel";
const RECIPE: &str = "solid-fuel-from-petroleum-gas";
const PRODUCT_PREFIX: &str = "retrofit:gas-lane:";
const MARKER: &str = "retrofit:gas-lane";
const MARKER_PENDING: &str = "retrofit:gas-lane:pending";
const LANE_CELL_RATE: f64 = 1.0;
const LANE_GAS_RATE: f64 = 20.0;
const LANE_GAS_GATE: i64 = 20_000;
const LANE_STEP_TIMEOUT_S: f64 = 180.0;
/// Whole lane-search pass deadline.  Checked inside the candidate loop.
pub(crate) const PASS_BUDGET_S: f64 = 45.0;
/// At most this many candidates per pass may run the full route/fluid/belt checks.
pub(crate) const MAX_FULL_CHECKS_PER_PASS: usize = 12;
/// Local search window width around the target lane and nearest gas pipe.
const SEARCH_WINDOW_PAD: i64 = 40;
const MAX_CANDIDATES: usize = 160;

#[derive(Debug, Clone)]
struct LaneTarget {
    lane: i64,
    item: String,
    side_tile: Tile,
    side_dir: i64,
    feed_belt: Tile,
    feed_belt_dir: i64,
    feed_module: String,
    feed_port: String,
    belt: String,
    rocket_modules: Vec<String>,
}

#[derive(Debug, Clone)]
struct PlannedLane {
    target: LaneTarget,
    origin: Tile,
    additions: Vec<Entity>,
    anchors: Vec<Tile>,
    gas_port: Tile,
    out_port: Tile,
}

type TargetKey = (i64, Tile, Tile);

fn target_key(t: &LaneTarget) -> TargetKey {
    (t.lane, t.side_tile, t.feed_belt)
}

/// Water tiles that normal instant placement would landfill are allowed through
/// the live-grid occupancy mask; live human/entity margins, cliffs and other
/// obstacles remain blocked. Mirrors `terrain::fill_blocking_water`.
fn allow_fillable_water(ctx: &LogisticsContext, grid: &Grid, live_blocked: &mut HashSet<Tile>) {
    let surface = ctx.surface();
    if !super::placement::can_fill_surface_water(ctx, &surface) {
        return;
    }
    let margin = ctx.s_margin();
    let humans = grid.human_tiles();
    let mut human_guard: HashSet<Tile> = HashSet::new();
    for (hx, hy) in humans {
        for dx in -margin..=margin {
            for dy in -margin..=margin {
                human_guard.insert((hx + dx, hy + dy));
            }
        }
    }
    for j in 0..grid.h {
        for i in 0..grid.w {
            let ch = grid.cells[j * grid.w + i] as char;
            if !(crate::geometry::terrain_math::is_liquid_char(ch)
                || crate::geometry::terrain_math::is_meltable_char(ch))
            {
                continue;
            }
            let tile = (grid.x0 + i as i64, grid.y0 + j as i64);
            if !human_guard.contains(&tile) {
                live_blocked.remove(&tile);
            }
        }
    }
}

/// Free tiles adjacent to the site's internal fluid parts.  Gas routing may
/// only connect through the site's declared port outside tile; touching the
/// internal stub, pump, tank or plant anywhere else could bypass the gate.
fn site_fluid_guard(site: &[Entity], site_tiles: &HashSet<Tile>, port_outside: Tile) -> HashSet<Tile> {
    let mut guard = HashSet::new();
    for e in site.iter().filter(|e| is_sa_fluid_entity(&e.name)) {
        for t in e.tiles() {
            for d in [N, E, S, W] {
                let n = add(t, d, 1);
                if n != port_outside && !site_tiles.contains(&n) {
                    guard.insert(n);
                }
            }
        }
    }
    guard
}

fn is_refinery_module(m: &ModuleRec) -> bool {
    m.kind == "refinery" || m.entities.iter().any(|e| e.name == "oil-refinery")
}

fn lane_already(bus: &BusState, module: &ModuleRec) -> bool {
    if module.info.contains_key(MARKER) {
        return true;
    }
    let detached_id = format!("{}:gas-lane", module.id);
    bus.detached.iter().find(|m| m.id == detached_id).is_some_and(|m| m.info.contains_key(MARKER))
}

fn find_module<'a>(bus: &'a BusState, id: &str) -> Option<&'a ModuleRec> {
    bus.modules.iter().chain(&bus.detached).find(|m| m.id == id)
}

fn repair_world_entities(ctx: &LogisticsContext, bus: &BusState, plans: &IndexMap<String, PlanRecord>, district_id: &str) -> Result<Vec<Entity>> {
    let data = ctx.data();
    let mut out = BusManager::new(bus.clone(), data).full_layout()?.entities;
    for rec in plans.values().filter(|r| r.plan.district_id == district_id) {
        for step in &rec.plan.steps {
            if step.status != "done" {
                continue;
            }
            if let Some(added) = step.params.get("_chemical_topology").and_then(|t| t.get("added")).and_then(Json::as_array) {
                for pipe in added {
                    if let Ok(e) = serde_json::from_value::<Entity>(pipe.clone()) {
                        out.push(e);
                    }
                }
            }
        }
    }
    Ok(out)
}

fn rocket_fuel_modules(bus: &BusState, plans: &IndexMap<String, PlanRecord>, district_id: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for rec in plans.values().filter(|r| r.plan.district_id == district_id) {
        for step in &rec.plan.steps {
            let is_rocket_fuel = step.params.get("recipe").and_then(Json::as_str) == Some("rocket-fuel") || step.outputs.contains_key("rocket-fuel") || step.item.as_deref() == Some("rocket-fuel");
            if !is_rocket_fuel {
                continue;
            }
            if let Some(mid) = step.module_id.as_deref() {
                if find_module(bus, mid).is_some() {
                    out.insert(mid.to_string());
                }
            }
        }
    }
    for m in bus.modules.iter().chain(&bus.detached) {
        if m.entities.iter().any(|e| e.recipe.as_deref() == Some("rocket-fuel")) {
            out.insert(m.id.clone());
        }
    }
    out
}

fn in_bounds(t: Tile, bounds: Option<(i64, i64, i64, i64)>) -> bool {
    bounds.is_none_or(|(x0, y0, x1, y1)| t.0 >= x0 && t.0 < x1 && t.1 >= y0 && t.1 < y1)
}

fn find_lane_targets(data: &GameData, bus: &BusState, plans: &IndexMap<String, PlanRecord>, district_id: &str, world: &[Entity], bounds: Option<(i64, i64, i64, i64)>, banned: &[Box4]) -> Vec<LaneTarget> {
    let world_tiles: HashSet<Tile> = world.iter().flat_map(Entity::tiles).collect();
    let rocket_modules = rocket_fuel_modules(bus, plans, district_id);
    let mut lane_indices: BTreeSet<i64> = BTreeSet::new();
    for mid in &rocket_modules {
        let Some(m) = find_module(bus, mid) else {
            continue;
        };
        let ports: Vec<&str> = m
            .ports
            .iter()
            .filter(|p| p.kind == "in" && (p.items.iter().any(|i| i == SOLID_FUEL) || p.name.contains(SOLID_FUEL)))
            .map(|p| p.name.as_str())
            .collect();
        let mut matched = false;
        for tap in &bus.taps {
            if &tap.module != mid {
                continue;
            }
            if !ports.is_empty() && !ports.iter().any(|p| *p == tap.port.as_str()) {
                continue;
            }
            if bus.lanes.iter().any(|l| l.index == tap.lane && l.item == SOLID_FUEL && !l.has_key() && !l.quota) {
                lane_indices.insert(tap.lane);
                matched = true;
            }
        }
        if !matched {
            for tap in &bus.taps {
                if &tap.module == mid && bus.lanes.iter().any(|l| l.index == tap.lane && l.item == SOLID_FUEL && !l.has_key() && !l.quota) {
                    lane_indices.insert(tap.lane);
                }
            }
        }
    }
    let mut out = Vec::new();
    for lane_idx in lane_indices {
        let Some(lane) = bus.lanes.iter().find(|l| l.index == lane_idx) else {
            continue;
        };
        if lane.item != SOLID_FUEL {
            continue;
        }
        for feed in bus.feeds.iter().filter(|f| f.lane == lane_idx) {
            let Some(fm) = find_module(bus, &feed.module) else {
                continue;
            };
            let Some(port) = fm.ports.iter().find(|p| p.name == feed.port) else {
                continue;
            };
            let outside = port.outside();
            let lo = outside.1.min(bus.b);
            let hi = outside.1.max(bus.b);
            let mut belts: Vec<&Entity> = world
                .iter()
                .filter(|e| data.belts.contains_key(&e.name) && e.w == 1 && e.h == 1 && e.x == feed.c && e.y >= lo && e.y <= hi && (e.d == N || e.d == S))
                .collect();
            belts.sort_by_key(|e| ((e.y - outside.1).abs(), e.x));
            for belt_ent in belts {
                for (dx, side_dir) in [(-1, E), (1, W)] {
                    let side = (belt_ent.x + dx, belt_ent.y);
                    if world_tiles.contains(&side) || !in_bounds(side, bounds) || is_tile_in_boxes(side, banned) {
                        continue;
                    }
                    if out.iter().any(|t: &LaneTarget| t.lane == lane_idx && t.side_tile == side && t.feed_belt == belt_ent.tile()) {
                        continue;
                    }
                    out.push(LaneTarget {
                        lane: lane_idx,
                        item: lane.item.clone(),
                        side_tile: side,
                        side_dir,
                        feed_belt: belt_ent.tile(),
                        feed_belt_dir: belt_ent.d,
                        feed_module: feed.module.clone(),
                        feed_port: feed.port.clone(),
                        belt: belt_ent.name.clone(),
                        rocket_modules: rocket_modules.iter().cloned().collect(),
                    });
                }
            }
        }
    }
    out
}

fn served_lanes(bus: &BusState) -> BTreeSet<i64> {
    let mut out = BTreeSet::new();
    for m in &bus.detached {
        if !m.info.contains_key(MARKER) {
            continue;
        }
        if let Some(lane) = m.info.get("gas_lane_target").and_then(|t| t.get("target_lane")).and_then(Json::as_i64) {
            out.insert(lane);
        }
    }
    out
}

fn chemical_base_layout(data: &GameData, belt: &str, pole: &str, inserter: &str) -> Result<Layout> {
    let spec = ChemicalCell {
        recipe: RECIPE.into(),
        machine: "chemical-plant".into(),
        inputs: IndexMap::from([(GAS.to_string(), LANE_GAS_RATE)]),
        outputs: IndexMap::from([(SOLID_FUEL.to_string(), LANE_CELL_RATE)]),
        belt: belt.into(),
        inserter: inserter.into(),
        pole: pole.into(),
        modules: Vec::new(),
    };
    let gate = FluidGate { fluid: GAS.into(), threshold: LANE_GAS_GATE };
    let lay = chemical::build_gated(&spec, data, &gate, false)?;
    let (x0, y0, _, _) = lay.bbox();
    Ok(lay.moved(-x0, -y0))
}

fn entity_intersects_window(e: &Entity, w: (i64, i64, i64, i64)) -> bool {
    e.x < w.2 && e.x + e.w.max(1) > w.0 && e.y < w.3 && e.y + e.h.max(1) > w.1
}

struct TargetSearch {
    target: LaneTarget,
    world: Vec<Entity>,
    old_issues: Vec<Issue>,
    goals: HashSet<Tile>,
    live_blocked: HashSet<Tile>,
}

struct LaneSearchPass<'a> {
    ctx: &'a LogisticsContext,
    data: std::sync::Arc<GameData>,
    district_id: String,
    plans: IndexMap<String, PlanRecord>,
    bus: BusState,
    bounds: Option<(i64, i64, i64, i64)>,
    banned: Vec<Box4>,
    world: Vec<Entity>,
    world_occ: HashSet<Tile>,
    started: Instant,
    deadline: Instant,
    full_checks: usize,
    candidates_considered: usize,
    failure_reasons: BTreeMap<&'static str, usize>,
    failure_samples: Vec<Json>,
    failure_sample_counts: BTreeMap<(&'static str, TargetKey), usize>,
    last_error: Option<String>,
    deadline_hit: bool,
    full_check_limit_hit: bool,
    searched_targets: HashMap<Vec<u64>, BTreeSet<TargetKey>>,
}

impl<'a> LaneSearchPass<'a> {
    fn new(ctx: &'a LogisticsContext) -> Result<Self> {
        let surf = ctx.surface();
        let store = district::store(ctx)?;
        let plans = store.plans(Some(&surf))?;
        let district_id = ctx.active_district_id();
        let bus = ctx.bus_state(None).ok_or_else(|| Error::Command("请先初始化工业区总线".into()))?;
        let bounds = store.with_snapshot(Some(&surf), |snap| snap.spatial.districts.get(&district_id).map(|d| (d.bounds.x0, d.bounds.y0, d.bounds.x1, d.bounds.y1)))?;
        let (_, banned) = ctx.zones()?;
        let world = repair_world_entities(ctx, &bus, &plans, &district_id)?;
        let world_occ: HashSet<Tile> = world.iter().flat_map(Entity::tiles).collect();
        let started = Instant::now();
        Ok(Self {
            ctx,
            data: ctx.data(),
            district_id,
            plans,
            bus,
            bounds,
            banned,
            world,
            world_occ,
            started,
            deadline: started + Duration::from_secs_f64(PASS_BUDGET_S),
            full_checks: 0,
            candidates_considered: 0,
            failure_reasons: BTreeMap::new(),
            failure_samples: Vec::new(),
            failure_sample_counts: BTreeMap::new(),
            last_error: None,
            deadline_hit: false,
            full_check_limit_hit: false,
            searched_targets: HashMap::new(),
        })
    }

    fn bump(&mut self, reason: &'static str) {
        *self.failure_reasons.entry(reason).or_insert(0) += 1;
    }

    fn record_failure(&mut self, reason: &'static str, origin: Tile, target: &LaneTarget, detail: Option<String>) {
        self.bump(reason);
        let count = self.failure_sample_counts.entry((reason, target_key(target))).or_insert(0);
        if *count < 2 {
            *count += 1;
            let mut sample = json!({
                "reason": reason,
                "origin": [origin.0, origin.1],
                "target_side": [target.side_tile.0, target.side_tile.1],
            });
            if let Some(detail) = detail {
                sample["detail"] = json!(detail.chars().take(160).collect::<String>());
            }
            self.failure_samples.push(sample);
        }
    }

    fn stats(&self) -> Json {
        json!({
            "candidates": self.candidates_considered,
            "full_checks": self.full_checks,
            "deadline_hit": self.deadline_hit,
            "full_check_limit_hit": self.full_check_limit_hit,
            "elapsed_ms": (self.started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
            "failure_reasons": self.failure_reasons,
            "failure_samples": self.failure_samples,
            "last_error": self.last_error,
        })
    }

    fn choose(&mut self, module_id: &str, targets: &[LaneTarget]) -> Result<PlannedLane> {
        let module = find_module(&self.bus, module_id).cloned().ok_or_else(|| Error::Command(format!("找不到炼油块 {module_id}")))?;
        let verified = match gas_sink::verify_gas_sources_with_segments(self.ctx, &module, &self.district_id, &self.plans) {
            Ok(v) => v,
            Err(err) => {
                self.bump("gas_source_verify_failed");
                self.last_error = Some(err.to_string());
                return Err(err);
            }
        };
        let sources = verified.sources;
        if sources.is_empty() {
            self.bump("gas_source_verify_failed");
            return Err(Error::Command("炼油块的石油气管口归属校验失败或已移除/替换".into()));
        }
        self.search_lane(&sources, verified.segments, targets)
    }

    fn search_lane(&mut self, sources: &[Tile], segments: BTreeSet<u64>, targets: &[LaneTarget]) -> Result<PlannedLane> {
        let segment_key: Vec<u64> = segments.iter().copied().collect();
        let searched = self.searched_targets.get(&segment_key).cloned().unwrap_or_default();
        let active: Vec<&LaneTarget> = targets.iter().filter(|t| !searched.contains(&target_key(t))).collect();
        if active.is_empty() {
            self.bump("target_already_searched");
            return Err(Error::Command("同一石油气管网段的固体燃料支线已经搜索过".into()));
        }
        let searched_entry = self.searched_targets.entry(segment_key).or_default();
        for target in &active {
            searched_entry.insert(target_key(target));
        }

        let data = self.data.clone();
        let source_set: HashSet<Tile> = sources.iter().copied().collect();
        let goals_all: HashSet<Tile> = sources
            .iter()
            .flat_map(|&at| [N, E, S, W].map(|d| add(at, d, 1)))
            .filter(|t| !self.world_occ.contains(t) && !source_set.contains(t) && in_bounds(*t, self.bounds) && !is_tile_in_boxes(*t, &self.banned))
            .collect();
        if goals_all.is_empty() {
            self.bump("no_gas_goal");
            return Err(Error::Command("石油气管网没有可分接的空位".into()));
        }
        let pole = self.bus.pole.clone();
        let inserter = self.ctx.tech().best("inserter", &data, None);
        let belt = active.first().map(|t| t.belt.clone()).unwrap_or_else(|| self.bus.belt_now());
        let base = chemical_base_layout(&data, &belt, &pole, &inserter)?;
        let out_port = base
            .ports
            .iter()
            .find(|p| p.kind == "out" && p.items.iter().any(|i| i == SOLID_FUEL))
            .ok_or_else(|| Error::Command("固体制料单元缺少固体燃料出口".into()))?;
        let gas_port = base
            .ports
            .iter()
            .find(|p| p.kind == "in" && p.items.iter().any(|i| i == GAS))
            .ok_or_else(|| Error::Command("固体制料单元缺少石油气入口".into()))?;
        let out_rel = out_port.outside();
        let gas_rel = gas_port.outside();
        let out_dir = out_port.d;
        let base_tiles_rel: Vec<Tile> = base.entities.iter().flat_map(Entity::tiles).collect();

        let active_targets: Vec<LaneTarget> = active.into_iter().cloned().collect();
        let mut searches: Vec<Option<TargetSearch>> = (0..active_targets.len()).map(|_| None).collect();

        let ctx = self.ctx;
        let mut gas_sup = Supplier::new(ctx.clone())?;
        let keepout = gas_sup.keepout();
        let in_keepout = |t: Tile| keepout.iter().any(|b| t.0 >= b.0 && t.0 < b.2 && t.1 >= b.1 && t.1 < b.3);
        let gas_outward = opposite(gas_port.d);
        let mut per_target: Vec<Vec<(f64, Tile, usize)>> = (0..active_targets.len()).map(|_| Vec::new()).collect();
        for (ti, target) in active_targets.iter().enumerate() {
            let tx = target.side_tile.0;
            let ty = target.side_tile.1;
            for ox in (tx - 24)..=(tx + 16) {
                for oy in (ty - 16)..=(ty + 16) {
                    let out_out = (ox + out_rel.0, oy + out_rel.1);
                    let gas_out = (ox + gas_rel.0, oy + gas_rel.1);
                    if out_out == target.side_tile || gas_out == target.side_tile || out_out == gas_out {
                        continue;
                    }
                    if !in_bounds(out_out, self.bounds) || !in_bounds(gas_out, self.bounds) {
                        self.bump("origin_out_of_bounds");
                        continue;
                    }
                    if is_tile_in_boxes(out_out, &self.banned) || is_tile_in_boxes(gas_out, &self.banned) {
                        self.bump("origin_banned");
                        continue;
                    }
                    if self.world_occ.contains(&out_out) || self.world_occ.contains(&gas_out) || self.world_occ.contains(&target.side_tile) {
                        self.bump("origin_occupied");
                        continue;
                    }
                    let mut ok = true;
                    for &(bx, by) in &base_tiles_rel {
                        let p = (ox + bx, oy + by);
                        if p == target.side_tile {
                            ok = false;
                            self.bump("origin_blocks_target");
                            break;
                        }
                        if !in_bounds(p, self.bounds) {
                            ok = false;
                            self.bump("origin_out_of_bounds");
                            break;
                        }
                        if is_tile_in_boxes(p, &self.banned) {
                            ok = false;
                            self.bump("origin_banned");
                            break;
                        }
                        if in_keepout(p) {
                            ok = false;
                            self.bump("origin_keepout");
                            break;
                        }
                        if self.world_occ.contains(&p) {
                            ok = false;
                            self.bump("origin_occupied");
                            break;
                        }
                    }
                    if !ok {
                        continue;
                    }
                    let dgoals = goals_all.iter().map(|g| (gas_out.0 - g.0).abs() + (gas_out.1 - g.1).abs()).min().unwrap_or(9999);
                    let dtarget = (out_out.0 - target.side_tile.0).abs() + (out_out.1 - target.side_tile.1).abs();
                    per_target[ti].push(((dtarget + dgoals) as f64, (ox, oy), ti));
                }
            }
        }
        let mut cands: Vec<(f64, Tile, usize)> = Vec::new();
        for mut list in per_target {
            list.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1 .0.cmp(&b.1 .0)).then(a.1 .1.cmp(&b.1 .1)));
            list.dedup_by(|a, b| a.1 == b.1);
            list.truncate(MAX_CANDIDATES);
            cands.extend(list);
        }
        cands.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1 .0.cmp(&b.1 .0)).then(a.1 .1.cmp(&b.1 .1)).then(a.2.cmp(&b.2)));
        if cands.is_empty() {
            self.bump("no_candidate");
            return Err(Error::Command("固体燃料支线附近找不到可接入石油气管网的空闲位置".into()));
        }

        let router = FluidSupplier::new(ctx.clone(), &mut gas_sup);
        let belt_sup = Supplier::new(ctx.clone())?;
        let mut last_err: Option<Error> = None;
        for (_, origin, ti) in cands {
            if Instant::now() >= self.deadline {
                self.deadline_hit = true;
                self.record_failure("deadline", origin, &active_targets[ti], None);
                last_err = Some(Error::Command("余气接料线搜索超过 45 秒预算".into()));
                break;
            }
            if searches[ti].is_none() {
                if Instant::now() >= self.deadline {
                    self.deadline_hit = true;
                    self.record_failure("deadline", origin, &active_targets[ti], None);
                    last_err = Some(Error::Command("余气接料线搜索超过 45 秒预算".into()));
                    break;
                }
                let target = &active_targets[ti];
                let tx = target.side_tile.0;
                let ty = target.side_tile.1;
                let Some(nearest) = sources.iter().min_by_key(|s| (s.0 - tx).abs() + (s.1 - ty).abs()).copied() else {
                    continue;
                };
                let window = (
                    tx.min(nearest.0) - SEARCH_WINDOW_PAD,
                    ty.min(nearest.1) - SEARCH_WINDOW_PAD,
                    tx.max(nearest.0) + SEARCH_WINDOW_PAD + 1,
                    ty.max(nearest.1) + SEARCH_WINDOW_PAD + 1,
                );
                let grid = self.ctx.scan_grid(window.0, window.1, window.2, window.3)?;
                let mut live_blocked: HashSet<Tile> = grid.blocked_tiles(self.ctx.s_margin(), None).into_iter().collect();
                allow_fillable_water(self.ctx, &grid, &mut live_blocked);
                let goals: HashSet<Tile> = goals_all.iter().copied().filter(|t| in_bounds(*t, Some(window)) && !live_blocked.contains(t)).collect();
                if goals.is_empty() {
                    self.record_failure("no_gas_goal_in_window", origin, target, None);
                    continue;
                }
                let window_world: Vec<Entity> = self.world.iter().filter(|e| entity_intersects_window(e, window)).cloned().collect();
                let old_issues = check_sa_fluids(&window_world, &data, false).issues;
                searches[ti] = Some(TargetSearch {
                    target: target.clone(),
                    world: window_world,
                    old_issues,
                    goals,
                    live_blocked,
                });
            }
            let ts = searches[ti].as_ref().unwrap();
            let target = &ts.target;
            self.candidates_considered += 1;
            if ts.live_blocked.contains(&target.side_tile) {
                self.record_failure("target_live_occupied", origin, target, None);
                continue;
            }
            let mut site = base.moved(origin.0, origin.1);
            let bridge = (origin.0 + 3, origin.1);
            let pole_size = data.poles.get(&pole).map(|p| p.size);
            if pole_size == Some((1, 1)) && !self.world_occ.contains(&bridge) && !site.occupied(bridge) && in_bounds(bridge, self.bounds) && !is_tile_in_boxes(bridge, &self.banned) {
                site.place(&data, &pole, bridge.0, bridge.1, N, "power")?;
            }
            let site_tiles: HashSet<Tile> = site.entities.iter().flat_map(Entity::tiles).collect();
            if site_tiles.iter().any(|t| self.world_occ.contains(t)) {
                self.record_failure("site_occupied", origin, target, None);
                continue;
            }
            if site_tiles.iter().any(|t| ts.live_blocked.contains(t)) {
                let tile = site_tiles.iter().find(|t| ts.live_blocked.contains(t)).copied();
                self.record_failure("site_live_occupied", origin, target, tile.map(|t| format!("live grid blocks ({},{})", t.0, t.1)));
                continue;
            }
            let gas_out = (origin.0 + gas_rel.0, origin.1 + gas_rel.1);
            let out_out = (origin.0 + out_rel.0, origin.1 + out_rel.1);
            if site_tiles.contains(&gas_out) || site_tiles.contains(&out_out) || self.world_occ.contains(&gas_out) || self.world_occ.contains(&out_out) || ts.live_blocked.contains(&gas_out) || ts.live_blocked.contains(&out_out) {
                self.record_failure("port_conflict", origin, target, None);
                continue;
            }
            let site_goals: HashSet<Tile> = ts.goals.iter().copied().filter(|t| !site_tiles.contains(t)).collect();
            if site_goals.is_empty() {
                self.record_failure("no_gas_goal", origin, target, None);
                continue;
            }
            if Instant::now() >= self.deadline {
                self.deadline_hit = true;
                self.record_failure("deadline", origin, target, None);
                last_err = Some(Error::Command("余气接料线搜索超过 45 秒预算".into()));
                break;
            }
            let start_access = ctx.district_port_access(gas_out, Some(gas_outward));
            let goal_in_access = start_access.as_ref().is_some_and(|access| site_goals.iter().any(|g| access.contains(g)));
            if !goal_in_access && site_goals.iter().all(|g| in_keepout(*g)) {
                self.record_failure("no_port_access_to_gas_goal", origin, target, None);
                continue;
            }
            if self.full_checks >= MAX_FULL_CHECKS_PER_PASS {
                self.full_check_limit_hit = true;
                self.record_failure("full_check_cap", origin, target, None);
                continue;
            }
            self.full_checks += 1;
            let fluid_guard = site_fluid_guard(&site.entities, &site_tiles, gas_out);
            let mut avoid = crate::geometry::routers::belt_router::FxSet::default();
            avoid.insert(target.side_tile);
            avoid.insert(out_out);
            avoid.extend(fluid_guard.iter().copied());
            let gas_line = match router.route_leg_with_access(GAS, gas_out, &site_goals, &ts.world, &site.entities, &avoid, None, start_access.as_ref()) {
                Ok(line) => line,
                Err(err) => {
                    self.record_failure("gas_route_failed", origin, target, Some(err.to_string()));
                    last_err = Some(err);
                    continue;
                }
            };
            let gas_tiles: HashSet<Tile> = gas_line.iter().flat_map(Entity::tiles).collect();
            if gas_tiles.iter().any(|t| self.world_occ.contains(t) || site_tiles.contains(t) || fluid_guard.contains(t) || t == &target.side_tile || t == &out_out) {
                self.record_failure("gas_route_overlap", origin, target, None);
                last_err = Some(Error::Command("石油气支线占用了已有建筑或固体制料出口".into()));
                continue;
            }
            let mut additions = site.entities.clone();
            additions.extend(gas_line.iter().cloned());
            {
                let assembled: Vec<Entity> = ts.world.iter().cloned().chain(additions.iter().cloned()).collect();
                let newer = check_sa_fluids(&assembled, &data, false);
                if newer.issues.iter().any(|issue| !ts.old_issues.contains(issue) && matches!(issue.kind.as_str(), "fluid_mixed" | "fluid_mix" | "fluid_extent")) {
                    self.record_failure("fluid_conflict", origin, target, None);
                    last_err = Some(Error::Command("加装固体制料单元会破坏已有流体管网".into()));
                    continue;
                }
            }
            if Instant::now() >= self.deadline {
                self.deadline_hit = true;
                self.record_failure("deadline", origin, target, None);
                last_err = Some(Error::Command("余气接料线搜索超过 45 秒预算".into()));
                break;
            }
            let start = out_out;
            let access = ctx.district_port_access(start, Some(out_dir));
            let avoid_belt = crate::geometry::routers::belt_router::FxSet::default();
            let belt_line = match belt_sup.route_smart_with_access(&target.belt, start, out_dir, target.side_tile, target.side_dir, &additions, &avoid_belt, None, false, access.as_ref()) {
                Ok(line) => line,
                Err(err) => {
                    self.record_failure("belt_route_failed", origin, target, Some(err.to_string()));
                    last_err = Some(err);
                    continue;
                }
            };
            if !belt_line.iter().any(|e| e.tile() == target.side_tile && e.d == target.side_dir) {
                self.record_failure("belt_not_on_target", origin, target, None);
                last_err = Some(Error::Command("固体制料出口传送带没有到达既有固体燃料支线侧口".into()));
                continue;
            }
            if belt_line.iter().flat_map(Entity::tiles).any(|t| self.world_occ.contains(&t) || site_tiles.contains(&t) || gas_tiles.contains(&t)) {
                self.record_failure("belt_overlap", origin, target, None);
                last_err = Some(Error::Command("固体制料出口传送带与已有建筑或管线冲突".into()));
                continue;
            }
            let next = add(target.side_tile, target.side_dir, 1);
            if next != target.feed_belt {
                self.record_failure("target_not_touching_feed", origin, target, None);
                last_err = Some(Error::Command("固体制料侧口没有指向既有固体燃料支线".into()));
                continue;
            }
            additions.extend(belt_line);
            let anchors: Vec<Tile> = additions.iter().filter(|e| data.poles.contains_key(&e.name)).map(Entity::tile).collect();
            return Ok(PlannedLane {
                target: target.clone(),
                origin,
                additions,
                anchors,
                gas_port: gas_out,
                out_port: out_out,
            });
        }
        self.last_error = last_err.as_ref().map(|e| e.to_string());
        Err(last_err.unwrap_or_else(|| Error::Command("固体燃料支线附近找不到可接入石油气管网的空闲位置".into())))
    }
}

fn plan_ready_for_power(record: &PlanRecord) -> bool {
    let additive_done = record.plan.steps.iter().any(|s| s.kind == "retrofit_additive" && s.status == "done");
    additive_done && record.plan.steps.iter().all(|s| matches!(s.status.as_str(), "done" | "skipped"))
}

fn find_incomplete_lane_plan<'a>(plans: &'a IndexMap<String, PlanRecord>, bus: &BusState, district_id: &str, module_id: &str) -> Option<&'a PlanRecord> {
    let product = format!("{PRODUCT_PREFIX}{module_id}");
    let detached_id = format!("{module_id}:gas-lane");
    plans.values().rev().find(|r| {
        if r.product != product || r.plan.district_id != district_id {
            return false;
        }
        if r.status == "abandoned" {
            return false;
        }
        let pending_link = r.plan.steps.iter().any(|s| s.params.contains_key("_pending_grid_link"));
        let terminal = bus.detached.iter().find(|m| m.id == detached_id).is_some_and(|m| m.info.contains_key(MARKER));
        r.status != "done" || pending_link || !terminal
    })
}

fn mark_lane_complete(ctx: &LogisticsContext, module_id: &str, entities_count: usize) -> Result<()> {
    let surf = ctx.surface();
    let district_id = ctx.active_district_id();
    let store = district::store(ctx)?;
    let old = store
        .with_snapshot(Some(&surf), |snap| snap.district_data.get(&district_id).cloned())?
        .ok_or_else(|| Error::Command("找不到余气接料线所属的工业区总线账本".into()))?;
    let mut bus: BusState = serde_json::from_value(old.get("bus_state").cloned().ok_or_else(|| Error::Command("工业区账本缺少 bus_state".into()))?)?;
    if let Some(module) = bus.module_mut(module_id) {
        module.info.insert(MARKER.into(), json!(entities_count));
        module.info.remove(MARKER_PENDING);
    }
    let detached_id = format!("{module_id}:gas-lane");
    if let Some(det) = bus.detached.iter_mut().find(|m| m.id == detached_id) {
        det.info.insert(MARKER.into(), json!(entities_count));
        det.info.remove(MARKER_PENDING);
    }
    let mut district_data = old.clone();
    district_data["bus_state"] = serde_json::to_value(bus)?;
    let mut tx = WorldTransaction::new(format!("gas-lane:complete:{module_id}"));
    tx.expected_district_data.insert(district_id.clone(), Some(old));
    tx.district_data_updates.insert(district_id, district_data);
    store.commit(&tx, Some(&surf))?;
    Ok(())
}

fn complete_lane_plan_sync(ctx: &LogisticsContext, plan_id: &str, module_id: &str, mode: BuildMode) -> Result<Json> {
    let record = plan_run::record(ctx, plan_id)?;
    if record.status == "abandoned" {
        return Err(Error::Command(format!("余气接料线计划 {plan_id} 已放弃")));
    }
    let mut step_results = None;
    if !plan_ready_for_power(&record) {
        let mut run_res = {
            let _defer_power = power::enter_deferred_link_scope();
            plan_run::run_locked(
                ctx,
                record,
                plan_run::Options {
                    mode: Some(mode),
                    max_steps: 4,
                    wait: true,
                    timeout: LANE_STEP_TIMEOUT_S,
                },
            )?
        };
        let updated = plan_run::record(ctx, plan_id)?;
        if !plan_ready_for_power(&updated) {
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
        .ok_or_else(|| Error::Command("余气接料线计划缺少已完成的加建步骤".into()))?;
    let anchors: Vec<Tile> = serde_json::from_value(step.params.get("_anchors").cloned().unwrap_or_else(|| json!([])))?;
    let entities_count = step.params.get("entities").and_then(Json::as_array).map(Vec::len).unwrap_or(0);
    let power_link = gas_sink::verify_and_link_power_sync(ctx, plan_id, &anchors, mode)?;
    mark_lane_complete(ctx, module_id, entities_count)?;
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
    if let Some(target) = step.params.get("_gas_lane") {
        out["gas_lane"] = target.clone();
    }
    if let Some(results) = step_results {
        out["results"] = results;
    }
    Ok(out)
}

fn execute_lane_repair(ctx: &LogisticsContext, pass: &mut LaneSearchPass, module_id: &str, targets: &[LaneTarget], apply: bool, mode: BuildMode) -> Result<Json> {
    if apply {
        if let Some(old) = find_incomplete_lane_plan(&pass.plans, &pass.bus, &pass.district_id, module_id) {
            let plan_id = old.plan_id.clone();
            return complete_lane_plan_sync(ctx, &plan_id, module_id, mode);
        }
    }
    let planned = pass.choose(module_id, targets)?;
    let product = format!("{PRODUCT_PREFIX}{module_id}");
    let mut plan = planning::new_plan(ctx, &product, LANE_CELL_RATE, &pass.plans);
    retrofits::add(ctx, &mut plan, module_id, "gas-lane", "安装余气石油气制固体燃料接料线", planned.additions.clone())?;
    let sink = plan.steps.first_mut().unwrap();
    sink.params.insert("_anchors".into(), json!(planned.anchors));
    sink.params.insert(
        "_gas_lane".into(),
        json!({
            "target_lane": planned.target.lane,
            "target_item": planned.target.item,
            "target_tile": [planned.target.side_tile.0, planned.target.side_tile.1],
            "target_dir": planned.target.side_dir,
            "feed_belt": [planned.target.feed_belt.0, planned.target.feed_belt.1],
            "feed_belt_dir": planned.target.feed_belt_dir,
            "feed_module": planned.target.feed_module,
            "feed_port": planned.target.feed_port,
            "site_origin": [planned.origin.0, planned.origin.1],
            "gas_port": [planned.gas_port.0, planned.gas_port.1],
            "out_port": [planned.out_port.0, planned.out_port.1],
            "rocket_modules": planned.target.rocket_modules,
            "gas_gate": {"fluid": GAS, "threshold": LANE_GAS_GATE},
            "sources": "verified refinery PG roots + manifold pipes",
            "product": "solid-fuel side-loaded into existing solid-fuel feed/lane for rocket-fuel machines",
        }),
    );
    if !apply {
        let gas_lane = sink.params.get("_gas_lane").cloned();
        let first = &plan.steps[0];
        let preview = retrofits::placement_preview(ctx, first, "gas-lane:preview", mode.as_str())?;
        return Ok(json!({
            "ok": true,
            "dry": true,
            "id": module_id,
            "entities": preview.request["entities"],
            "gas_lane": gas_lane,
        }));
    }
    let required: Vec<_> = plan.steps.iter().flat_map(|s| s.research.iter().cloned()).collect();
    plan.research = ctx.tech().path_for_techs(&required);
    if !plan.research.techs.is_empty() {
        let mut step = PlanStep::new("research", "research", "排队余气接料线前置科技");
        step.params.insert("techs".into(), json!(plan.research.techs));
        plan.steps.insert(0, step);
    }
    let id = plan.id.clone();
    planning::persist(ctx, plan)?;
    complete_lane_plan_sync(ctx, &id, module_id, mode)
}

fn already_result(ctx: &LogisticsContext, bus: &BusState, module_id: &str, mode: BuildMode) -> Result<Json> {
    let plans = district::store(ctx)?.plans(Some(&ctx.surface()))?;
    let product = format!("{PRODUCT_PREFIX}{module_id}");
    let mut out = json!({
        "ok": true,
        "completed": true,
        "already": true,
        "id": module_id,
        "module_id": module_id,
    });
    if let Some(done) = plans.values().rev().find(|r| r.product == product && r.plan.district_id == ctx.active_district_id() && r.status == "done") {
        out["plan"] = json!(done.plan_id);
        if let Some(step) = done.plan.steps.iter().find(|s| s.kind == "retrofit_additive" && s.status == "done") {
            if let Some(target) = step.params.get("_gas_lane") {
                out["gas_lane"] = target.clone();
            }
        }
    }
    let _ = (bus, mode);
    Ok(out)
}

/// Explicit action `evolve_factory(action="add_gas_lane", id=<refinery module, optional>)`.
pub(crate) fn run_locked(ctx: &LogisticsContext, spec: &Json, _wait: bool) -> Result<Json> {
    let data = ctx.data();
    let mode = spec["build_mode"].as_str().and_then(BuildMode::parse).unwrap_or_else(|| ctx.perception.build_policy().0);
    let target = spec["id"].as_str().or_else(|| spec["module_id"].as_str());
    let apply = spec["apply"] != false;
    if apply && mode == BuildMode::Ghost {
        return Err(Error::Command("余气接料线需要接入实体炼油块和实体管线".into()));
    }
    let bus = ctx.bus_state(None).ok_or_else(|| Error::Command("请先初始化工业区总线".into()))?;
    let district_id = ctx.active_district_id();
    let refinery_ids: Vec<String> = match target {
        Some(id) => {
            let module = find_module(&bus, id).filter(|m| is_refinery_module(m)).ok_or_else(|| Error::Command(format!("没有炼油块 {id}")))?;
            vec![module.id.clone()]
        }
        None => bus.modules.iter().chain(&bus.detached).filter(|m| is_refinery_module(m)).map(|m| m.id.clone()).collect(),
    };
    if refinery_ids.is_empty() {
        return Err(Error::Command("当前领地没有 AI 炼油块".into()));
    }
    let mut pass = LaneSearchPass::new(ctx)?;
    let all_targets = find_lane_targets(&data, &pass.bus, &pass.plans, &district_id, &pass.world, pass.bounds, &pass.banned);
    let served = served_lanes(&pass.bus);
    let targets: Vec<LaneTarget> = all_targets.iter().filter(|t| !served.contains(&t.lane)).cloned().collect();
    let already_ids: Vec<String> = refinery_ids.iter().filter(|id| find_module(&pass.bus, id).is_some_and(|m| lane_already(&pass.bus, m))).cloned().collect();
    if let Some(id) = target {
        if already_ids.iter().any(|a| a == id) {
            return already_result(ctx, &pass.bus, id, mode);
        }
        if targets.is_empty() {
            let mut out = json!({
                "ok": false,
                "id": id,
                "module_id": id,
                "reason": "no_solid_fuel_lane_for_rocket_fuel_chain",
                "search": pass.stats(),
                "failure_reasons": pass.failure_reasons,
            });
            out["failure_reasons"]["no_solid_fuel_lane_for_rocket_fuel_chain"] = json!(1);
            out["search"]["failure_reasons"] = json!(pass.failure_reasons);
            return Ok(out);
        }
    } else {
        let pending_ids: Vec<String> = refinery_ids.iter().filter(|id| !already_ids.contains(id)).cloned().collect();
        if pending_ids.is_empty() {
            let id = &already_ids[0];
            return already_result(ctx, &pass.bus, id, mode);
        }
        if targets.is_empty() && pending_ids.is_empty() {
            let id = &refinery_ids[0];
            return already_result(ctx, &pass.bus, id, mode);
        }
    }
    if targets.is_empty() {
        let mut failure = pass.failure_reasons.clone();
        failure.insert("no_solid_fuel_lane_for_rocket_fuel_chain".into(), 1);
        return Ok(json!({
            "ok": false,
            "reason": "no_solid_fuel_lane_for_rocket_fuel_chain",
            "search": pass.stats(),
            "failure_reasons": failure,
        }));
    }
    let candidates: Vec<String> = match target {
        Some(id) => vec![id.to_string()],
        None => refinery_ids.into_iter().filter(|id| !already_ids.contains(id)).collect(),
    };
    let mut last_error = String::new();
    for module_id in candidates {
        let old_plan = if apply {
            find_incomplete_lane_plan(&pass.plans, &pass.bus, &district_id, &module_id).map(|r| r.plan_id.clone())
        } else {
            None
        };
        if let Some(plan_id) = old_plan {
            let mut out = complete_lane_plan_sync(ctx, &plan_id, &module_id, mode)?;
            out["search"] = pass.stats();
            out["failure_reasons"] = json!(pass.failure_reasons);
            return Ok(out);
        }
        let outcome = execute_lane_repair(ctx, &mut pass, &module_id, &targets, apply, mode);
        match outcome {
            Ok(mut out) => {
                if out["ok"] == true && out["completed"] == true {
                    out["search"] = pass.stats();
                    out["failure_reasons"] = json!(pass.failure_reasons);
                    return Ok(out);
                }
                last_error = format!("gas_lane_incomplete: {out}");
                if pass.deadline_hit || pass.full_check_limit_hit {
                    break;
                }
            }
            Err(err) => {
                last_error = err.to_string();
                if pass.deadline_hit || pass.full_check_limit_hit || target.is_some() {
                    break;
                }
            }
        }
    }
    let mut failure = pass.failure_reasons.clone();
    if failure.is_empty() {
        failure.insert("no_candidate".into(), 1);
    }
    Ok(json!({
        "ok": false,
        "id": target,
        "reason": if pass.deadline_hit { "deadline" } else if pass.full_check_limit_hit { "full_check_limit" } else { "search_failed" },
        "error": last_error,
        "search": pass.stats(),
        "failure_reasons": failure,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Bridge, Settings};
    use crate::geometry::bus_layout::ModuleRec;
    use crate::perception::PerceptionEngine;
    use crate::rules::TechState;
    use crate::world::WorldStore;
    use serde_json::json;
    use std::sync::{Arc, RwLock};

    #[test]
    fn chemical_base_layout_has_gated_tank_and_pump_on_gas_branch() {
        let data = crate::rules::gamedata::bundled_space_age();
        let lay = chemical_base_layout(&data, "transport-belt", "small-electric-pole", "inserter").expect("gated chemical cell");
        assert!(lay.entities.iter().any(|e| e.name == "chemical-plant"));
        assert!(lay.collisions().is_empty(), "{:?}", lay.collisions());
        assert!(lay.entities.iter().any(|e| e.name == "storage-tank"));
        let pump = lay.entities.iter().find(|e| e.name == "pump").expect("gate pump");
        let gate = pump.gate.as_ref().expect("pump circuit gate");
        assert_eq!(gate.2, GAS);
        assert_eq!(gate.3, 20_000);
        let report = check_sa_fluids(&lay.entities, &data, false);
        assert!(
            !report.issues.iter().any(|i| matches!(i.kind.as_str(), "fluid_mixed" | "fluid_mix" | "fluid_extent")),
            "gated cell fluids invalid: {:?}",
            report.issues
        );
    }

    #[test]
    fn served_lanes_marker_is_idempotent_by_lane() {
        let mut bus = BusState::new(0, 20);
        let mut info = crate::core::Map::new();
        info.insert(MARKER.into(), json!(12));
        info.insert("gas_lane_target".into(), json!({"target_lane": 111}));
        bus.detached.push(ModuleRec {
            id: "p18:s1-chemical:gas-lane".into(),
            name: "gas-lane:p18:s1-chemical".into(),
            kind: "gas_lane".into(),
            x: 2625,
            y: -239,
            width: 5,
            height: 8,
            entities: vec![],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info,
        });
        assert!(served_lanes(&bus).contains(&111));
    }

    #[test]
    fn abandoned_lane_plan_is_ignored_for_retry() {
        let mut plan = crate::world::Plan::new("p9", "retrofit:gas-lane:p18:s1-chemical", 1.0);
        plan.district_id = "d".into();
        let mut step = PlanStep::new("s1", "retrofit_additive", "x");
        step.module_id = Some("p18:s1-chemical".into());
        plan.steps.push(step);
        let rec = PlanRecord {
            plan_id: "p9".into(),
            product: plan.product.clone(),
            rate: 1.0,
            status: "abandoned".into(),
            pending_hooks: vec![],
            plan,
        };
        let mut plans = IndexMap::new();
        plans.insert("p9".into(), rec);
        let bus = BusState::new(0, 20);
        assert!(find_incomplete_lane_plan(&plans, &bus, "d", "p18:s1-chemical").is_none());
    }

    #[test]
    fn synthetic_60k_world_first_20_fail_finishes_under_10s() {
        struct EmptyBridge;
        impl Bridge for EmptyBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                let _args = &_args;
                match cmd {
                    "get_config" => Ok(json!({
                        "human_margin": 2,
                        "build_mode": "instant",
                        "build_mode_from_game": true,
                        "free_materials": false,
                        "auto_craft": false,
                        "instant_research": false,
                    })),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "ping" => Ok(json!({"ok": true, "tick": 1})),
                    "scan_area" => {
                        let area = _args["area"].as_array().cloned().unwrap_or_default();
                        let x0 = area.get(0).and_then(|p| p.get(0)).and_then(Json::as_f64).unwrap_or(0.0).floor() as i64;
                        let y0 = area.get(0).and_then(|p| p.get(1)).and_then(Json::as_f64).unwrap_or(0.0).floor() as i64;
                        let x1 = area.get(1).and_then(|p| p.get(0)).and_then(Json::as_f64).unwrap_or(0.0).ceil() as i64;
                        let y1 = area.get(1).and_then(|p| p.get(1)).and_then(Json::as_f64).unwrap_or(0.0).ceil() as i64;
                        let w = (x1 - x0).max(0);
                        let h = (y1 - y0).max(0);
                        let row = ".".repeat(w as usize);
                        let rows = vec![row; h as usize];
                        Ok(json!({
                            "surface": "nauvis", "x0": x0, "y0": y0, "w": w, "h": h,
                            "rows": rows, "belts": []
                        }))
                    }
                    "fluid_segments" => Ok(json!({"rows": []})),
                    "job_status" => Ok(json!([])),
                    _ => Ok(json!({})),
                }
            }
        }
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-oil-sink-perf-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(dir.join("worlds")).unwrap();
        std::fs::write(
            dir.join("worlds/nauvis.world.json"),
            serde_json::to_string(&json!({
                "schema_version": 2, "surface": "nauvis", "planet": "nauvis",
                "active_district": "d",
                "spatial": {"districts": {"d": {"district_id": "d", "kind": "bus",
                    "bounds": {"x0": -5000, "y0": -5000, "x1": 5000, "y1": 5000}}}},
                "district_data": {"d": {"bus_state": serde_json::to_value(BusState::new(0, 20)).unwrap()}},
                "assets": {"assets": {}, "player_tiles": []}, "plans": {}
            }))
            .unwrap(),
        )
        .unwrap();
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            state_file: dir.join("state.json"),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            Arc::new(EmptyBridge) as Arc<dyn Bridge>,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::everything()),
        ));
        let store = WorldStore::new(&dir, "nauvis");
        let ctx = LogisticsContext::new(settings, perception, Some(store), Some("d".into()), None);
        let data = crate::rules::gamedata::bundled_space_age();
        let mut bus = BusState::new(0, 20);
        // A target-like lane target and 60,000 distant entities in the pass snapshot.
        let base = {
            let spec = ChemicalCell {
                recipe: RECIPE.into(),
                machine: "chemical-plant".into(),
                inputs: IndexMap::from([(GAS.to_string(), LANE_GAS_RATE)]),
                outputs: IndexMap::from([(SOLID_FUEL.to_string(), LANE_CELL_RATE)]),
                belt: "transport-belt".into(),
                inserter: "inserter".into(),
                pole: "small-electric-pole".into(),
                modules: Vec::new(),
            };
            chemical::build_gated(&spec, &data, &FluidGate { fluid: GAS.into(), threshold: LANE_GAS_GATE }, false).unwrap()
        };
        let _ = &base;
        let out_port = base.ports.iter().find(|p| p.kind == "out").unwrap();
        let target_side = out_port.outside();
        let target = LaneTarget {
            lane: 111,
            item: SOLID_FUEL.into(),
            side_tile: target_side,
            side_dir: out_port.d,
            feed_belt: add(target_side, out_port.d, 1),
            feed_belt_dir: out_port.d,
            feed_module: "feed".into(),
            feed_port: "in".into(),
            belt: "transport-belt".into(),
            rocket_modules: vec!["rf".into()],
        };
        let mut world = Vec::with_capacity(60_000);
        world.push(Entity::new("pipe", target_side.0 - 2, target_side.1, 1, 1, 0));
        for x in 0..30000 {
            world.push(Entity::new("pipe", 10000 + (x % 200), 10000 + (x / 200), 1, 1, 0));
            world.push(Entity::new("pipe", -10000 - (x % 200), -10000 - (x / 200), 1, 1, 0));
        }
        let mut pass = LaneSearchPass {
            ctx: &ctx,
            data: data.clone(),
            district_id: "d".into(),
            plans: IndexMap::new(),
            bus: bus.clone(),
            bounds: Some((-5000, -5000, 5000, 5000)),
            banned: Vec::new(),
            world,
            world_occ: HashSet::new(),
            started: Instant::now(),
            deadline: Instant::now() + Duration::from_secs_f64(PASS_BUDGET_S),
            full_checks: 0,
            candidates_considered: 0,
            failure_reasons: BTreeMap::new(),
            failure_samples: Vec::new(),
            failure_sample_counts: BTreeMap::new(),
            last_error: None,
            deadline_hit: false,
            full_check_limit_hit: false,
            searched_targets: HashMap::new(),
        };
        // 60k world entities with 20 failing candidate sites: occupy the first origins via
        // live/world overlap so cheap checks reject them and the pass ends quickly.
        for i in 0..20 {
            let ox = target.side_tile.0 - 16 + (i % 8);
            let oy = target.side_tile.1 - 8 + (i / 8);
            pass.world_occ.insert((ox, oy));
            pass.world_occ.insert((ox + 3, oy));
        }
        let source_pipe = (target.side_tile.0 - 2, target.side_tile.1);
        let mut sources = vec![source_pipe];
        // First 20 candidate origins are made occupied so cheap checks reject them.
        for i in 0..20i64 {
            let ox = target.side_tile.0 - 16 + (i % 8);
            let oy = target.side_tile.1 - 8 + (i / 8);
            pass.world_occ.insert((ox, oy));
            pass.world_occ.insert((ox + 3, oy));
        }
        let start = Instant::now();
        let res = pass.search_lane(&sources, BTreeSet::from([1]), &[target]);
        assert!(res.is_err());
        let limit = if cfg!(debug_assertions) { 30 } else { 10 };
        assert!(start.elapsed() < Duration::from_secs(limit), "pass took {:?} (expected <{}s); stats={}", start.elapsed(), limit, pass.stats());
        assert!(pass.failure_reasons.values().sum::<usize>() >= 20, "failure reasons counted: {}", pass.stats());
        assert!(pass.full_checks <= MAX_FULL_CHECKS_PER_PASS, "full checks capped: {}", pass.stats());
        sources.clear();
        let _ = ctx;
        let _ = &mut bus;
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn site_fluid_guard_keeps_internal_fluid_neighbours_free_except_port() {
        let data = crate::rules::gamedata::bundled_space_age();
        let base = chemical_base_layout(&data, "transport-belt", "small-electric-pole", "inserter").unwrap();
        let out_port = base.ports.iter().find(|p| p.kind == "out").unwrap();
        let gas_port = base.ports.iter().find(|p| p.kind == "in").unwrap();
        let site_tiles: HashSet<Tile> = base.entities.iter().flat_map(Entity::tiles).collect();
        let gas_out = gas_port.outside();
        let guard = site_fluid_guard(&base.entities, &site_tiles, gas_out);
        // Normal gated cell (bbox moved to origin): internal stub at (2,1), pump (3..4,1), tank (5..7,1..3).
        assert!(guard.contains(&(2, 0)), "north of internal stub must stay pipe-free: {guard:?}");
        assert!(guard.contains(&(1, 1)), "west of internal stub must stay pipe-free: {guard:?}");
        assert!(!guard.contains(&gas_out), "declared port outside tile must stay available");
        assert!(!guard.contains(&(2, 1)), "occupied internal pipe tile is already blocked");
        let _ = out_port;
    }

    #[test]
    fn synthetic_deep_water_site_gas_and_belt_are_fillable_with_landfill() {
        struct WaterBridge;
        impl Bridge for WaterBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "get_config" => Ok(json!({
                        "human_margin": 2,
                        "build_mode": "instant",
                        "build_mode_from_game": true,
                        "free_materials": false,
                        "auto_craft": false,
                        "instant_research": false,
                    })),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "ping" => Ok(json!({"ok": true, "tick": 1})),
                    "generate_chunks" => Ok(json!({"missing": 0})),
                    "scan_area" => {
                        let area = args["area"].as_array().cloned().unwrap_or_default();
                        let x0 = area.get(0).and_then(|p| p.get(0)).and_then(Json::as_f64).unwrap_or(0.0).floor() as i64;
                        let y0 = area.get(0).and_then(|p| p.get(1)).and_then(Json::as_f64).unwrap_or(0.0).floor() as i64;
                        let x1 = area.get(1).and_then(|p| p.get(0)).and_then(Json::as_f64).unwrap_or(0.0).ceil() as i64;
                        let y1 = area.get(1).and_then(|p| p.get(1)).and_then(Json::as_f64).unwrap_or(0.0).ceil() as i64;
                        let w = (x1 - x0).max(0);
                        let h = (y1 - y0).max(0);
                        let row = "~".repeat(w as usize);
                        Ok(json!({
                            "surface": "nauvis", "x0": x0, "y0": y0, "w": w, "h": h,
                            "rows": vec![row; h as usize], "belts": []
                        }))
                    }
                    "fluid_segments" => Ok(json!({"rows": []})),
                    "job_status" => Ok(json!([])),
                    _ => Ok(json!({})),
                }
            }
        }
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-oil-water-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(dir.join("worlds")).unwrap();
        let mut bus = BusState::new(-61, -50);
        bus.end_x = -59;
        std::fs::write(
            dir.join("worlds/nauvis.world.json"),
            serde_json::to_string(&json!({
                "schema_version": 2, "surface": "nauvis", "planet": "nauvis",
                "active_district": "d",
                "spatial": {"districts": {"d": {"district_id": "d", "kind": "bus",
                    "bounds": {"x0": -73, "y0": -80, "x1": 100, "y1": 30}}}},
                "district_data": {"d": {"bus_state": serde_json::to_value(&bus).unwrap()}},
                "assets": {"assets": {}, "player_tiles": []}, "plans": {}
            }))
            .unwrap(),
        )
        .unwrap();
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            state_file: dir.join("state.json"),
            ..Default::default()
        }));
        let data = crate::rules::gamedata::bundled_space_age();
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            Arc::new(WaterBridge) as Arc<dyn Bridge>,
            Some(data.clone()),
            Some(TechState::everything()),
        ));
        let store = WorldStore::new(&dir, "nauvis");
        let ctx = LogisticsContext::new(settings, perception, Some(store), Some("d".into()), None);
        let base = chemical_base_layout(&data, "transport-belt", "small-electric-pole", "inserter").unwrap();
        let out_port = base.ports.iter().find(|p| p.kind == "out").unwrap();
        let target_side = out_port.outside();
        let target = LaneTarget {
            lane: 111,
            item: SOLID_FUEL.into(),
            side_tile: target_side,
            side_dir: out_port.d,
            feed_belt: add(target_side, out_port.d, 1),
            feed_belt_dir: out_port.d,
            feed_module: "feed".into(),
            feed_port: "in".into(),
            belt: "transport-belt".into(),
            rocket_modules: vec!["rf".into()],
        };
        let source_pipe = (target_side.0 - 2, target_side.1 - 8);
        let mut world = vec![
            Entity::new("pipe", source_pipe.0, source_pipe.1, 1, 1, 0).role("fluid:petroleum-gas"),
            Entity::new("transport-belt", target.feed_belt.0, target.feed_belt.1, 1, 1, target.feed_belt_dir).role("feed"),
        ];
        let world_occ: HashSet<Tile> = world.iter().flat_map(Entity::tiles).collect();
        let mut pass = LaneSearchPass {
            ctx: &ctx,
            data: data.clone(),
            district_id: "d".into(),
            plans: IndexMap::new(),
            bus,
            bounds: Some((-73, -80, 100, 30)),
            banned: Vec::new(),
            world: world.clone(),
            world_occ,
            started: Instant::now(),
            deadline: Instant::now() + Duration::from_secs_f64(PASS_BUDGET_S),
            full_checks: 0,
            candidates_considered: 0,
            failure_reasons: BTreeMap::new(),
            failure_samples: Vec::new(),
            failure_sample_counts: BTreeMap::new(),
            last_error: None,
            deadline_hit: false,
            full_check_limit_hit: false,
            searched_targets: HashMap::new(),
        };
        let res = pass.search_lane(&[source_pipe], BTreeSet::from([1]), &[target.clone()]);
        assert!(res.is_ok(), "deep-water search should landfill site/gas/belt; stats={}", pass.stats());
        let planned = res.unwrap();
        assert_eq!(pass.failure_reasons.get("site_live_occupied"), None, "water must not be a live-grid obstacle: {}", pass.stats());
        // The gas route may only connect at the declared port outside tile, never touch
        // the 4-neighbour ring around the site's internal fluid parts.
        let site = base.moved(planned.origin.0, planned.origin.1);
        let site_tiles: HashSet<Tile> = site.entities.iter().flat_map(Entity::tiles).collect();
        let guard = site_fluid_guard(&site.entities, &site_tiles, planned.gas_port);
        assert!(guard.contains(&(planned.origin.0 + 2, planned.origin.1)));
        let gas_tiles: Vec<Tile> = planned
            .additions
            .iter()
            .filter(|e| is_sa_fluid_entity(&e.name) && !site_tiles.contains(&e.tile()))
            .flat_map(Entity::tiles)
            .collect();
        assert!(!gas_tiles.is_empty(), "gas route must be present");
        assert!(gas_tiles.iter().all(|t| !guard.contains(t)), "gas route uses guarded tile: {:?}", gas_tiles.iter().filter(|t| guard.contains(t)).collect::<Vec<_>>());
        world.clear();
        let _ = &mut world;
        let _ = std::fs::remove_dir_all(&dir);
    }

}
