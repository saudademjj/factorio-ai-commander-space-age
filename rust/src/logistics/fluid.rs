//! 流体送料：给化工产线的原油口、水口铺管线。
//!
//! - 先找已建同种流体管网（油田、抽水机管线）还有余量的，从离口最近的普通管道旁接一根支线；
//! - 没有就新开：原油按需求 ×1.2 在最近油田挑井放抽油机；水在最近岸边放抽水机；
//! - 管线由 pipe_router 寻路（长距离地下管道串，不贴别的流体网），泵旁与抽油机旁放电线杆沿管线接回电网；
//! - 施工前把“已有世界 + 新管线”整体跑流体检查，新出现问题就不建。

use super::base::{dist_f, dist_i, host_capability, is_tile_in_boxes, offshore_intake_tiles, Box4, CommitArgs, LogisticsContext};
use super::mining::{detour_bounds, is_supply_err, supply_err, FluidNet, Supplier, SupplyRec, RING};
use crate::core::utils::{as_f64, as_i64, as_str_lossy, lua_list, py_repr, py_round, py_round0, py_str_repr, py_tuple_repr, truthy, Error, Json, Map, Result, Tile};
use crate::geometry::routers::belt_router::FxSet;
use crate::geometry::routers::pipe_router::{densify, PipeRouter};
use crate::geometry::templates::base::{add, make, opposite, Entity, E, N, S, W};
use crate::geometry::templates::fluids::{check_fluids, check_sa_fluids, fluid_role, fluid_tiles, is_fluid_entity, is_sa_fluid_entity, neighbours, ptg_pairs, ptg_spans, rot, FluidReport, PIPE, PTG, PUMP, PUMPJACK_KW, PUMP_KW};
use crate::geometry::terrain_math::{is_liquid_char, is_meltable_char, planet_terrain_plan, CONCRETE_ITEM, FILL_MAX};
use crate::perception::scanner::{is_free_ch, Grid};
use crate::rules::gamedata::GameData;
use crate::rules::surface_ctx::{canonical_planet, planet_profile};
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const CRUDE: &str = "crude-oil";
pub const WATER: &str = "water";
pub const WELL_FULL: f64 = 300000.0;
pub const WELL_RATE: f64 = 10.0;
pub const PUMP_WATER: f64 = 1200.0;
pub const MARGIN: f64 = 1.2;
pub const ROUTE_PAD: [i64; 3] = [24, 64, 160];
pub const ROUTE_BUDGET: [u64; 3] = [400_000, 800_000, 1_000_000];
/// Long pipelines use a two-level router instead of a single huge A* window:
/// a 16x16 coarse grid (blocked share from the same occupancy data) finds the
/// regional route, then 150-250 tile legs are solved inside a +/-24 tile corridor.
pub const LONG_ROUTE_MIN: i64 = 240;
pub const LONG_PIPE_CELL: i64 = 16;
pub const LONG_PIPE_CORRIDOR: i64 = 24;
pub const LONG_PIPE_LEG_TARGET: f64 = 180.0;
pub const LONG_PIPE_LEG_MAX: f64 = 250.0;
pub const LONG_PIPE_LEG_BUDGET: u64 = 150_000;
pub const PIPE_PLAN_TIME_LIMIT_S: u64 = 60;
pub const OIL_RING: f64 = 768.0;
pub const MAX_NATURAL_TEE_DIST: f64 = 480.0;
pub const MAX_FALLBACK_TEE_DIST: f64 = 768.0;
pub const TEE_GOAL_WINDOW: f64 = 96.0;
const MIN_TEE_PIPES: usize = 8;
pub const GEN_CHUNKS: i64 = 10;
pub const PUMP_SPAN: i64 = 200;
pub const FIRST_CRUDE: i64 = 160;
pub const FIRST_WATER: i64 = 200;
pub const FIRST_TEE: i64 = 60;
pub const TEE_FIRSTS: [Option<i64>; 3] = [None, Some(FIRST_TEE), Some(12)];
/// Aquilo keeps the wider tee pump-threshold ladder (extra pump thresholds at
/// 4 and 2 tiles) so its dense heat/cryo layouts plan the same pipe tees;
/// every other planet uses the 3-entry `TEE_FIRSTS` baseline above.
pub const AQUILO_TEE_FIRSTS: [Option<i64>; 5] = [None, Some(FIRST_TEE), Some(12), Some(4), Some(2)];
pub const TEE_GOALS: usize = 600;
pub const WATER_TRIES: usize = 4;
pub const CAP_SLACK: f64 = 1e-3;

type TS = FxSet<Tile>;

pub fn vent_resource_of(fluid: &str) -> Option<&'static str> {
    match fluid {
        CRUDE => Some(CRUDE),
        "sulfuric-acid" => Some("sulfuric-acid-geyser"),
        "lithium-brine" => Some("lithium-brine"),
        "fluorine" => Some("fluorine-vent"),
        _ => None,
    }
}

fn is_pipe_err(e: &Error) -> bool {
    matches!(e, Error::Named(n, _) if n == "PipeRouteError")
}

fn tile_repr(t: Tile) -> String {
    format!("({}, {})", t.0, t.1)
}

/// Coarse 16x16/8x8 route over the same terrain+occupancy openness used by the
/// fine pipe router. Each cell's cost grows sharply as its blocked share rises,
/// so regional routes prefer open corridors and skirt lakes/cliff walls.
fn coarse_long_path<F: Fn(Tile) -> bool>(
    open: &F,
    bounds: (i64, i64, i64, i64),
    start: Tile,
    goal: Tile,
    cell: i64,
) -> std::result::Result<Vec<Tile>, String> {
    let (x0, y0, x1, y1) = bounds;
    if x1 < x0 || y1 < y0 || cell <= 0 {
        return Err("无效范围".into());
    }
    let nx = ((x1 - x0) / cell + 1) as usize;
    let ny = ((y1 - y0) / cell + 1) as usize;
    let mut counts = vec![0u32; nx * ny];
    for y in y0..=y1 {
        let cy = ((y - y0) / cell) as usize;
        for x in x0..=x1 {
            if open((x, y)) {
                let cx = ((x - x0) / cell) as usize;
                counts[cy * nx + cx] += 1;
            }
        }
    }
    let idx = |t: Tile| -> usize {
        let cx = ((t.0 - x0) / cell).clamp(0, nx as i64 - 1) as usize;
        let cy = ((t.1 - y0) / cell).clamp(0, ny as i64 - 1) as usize;
        cy * nx + cx
    };
    let si = idx(start);
    let gi = idx(goal);
    if counts[si] == 0 {
        return Err(format!("起点粗格 {} 无空闲格", tile_repr(start)));
    }
    if counts[gi] == 0 {
        return Err(format!("终点粗格 {} 无空闲格", tile_repr(goal)));
    }
    let area = (cell * cell) as f64;
    let mut dist = vec![u64::MAX; nx * ny];
    let mut parent = vec![usize::MAX; nx * ny];
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::new();
    dist[si] = 0;
    heap.push(Reverse((0, si)));
    while let Some(Reverse((d, i))) = heap.pop() {
        if d != dist[i] {
            continue;
        }
        if i == gi {
            break;
        }
        let cx = i % nx;
        let cy = i / nx;
        for (dx, dy) in [(1i64, 0i64), (-1, 0), (0, 1), (0, -1)] {
            let nxi = cx as i64 + dx;
            let nyi = cy as i64 + dy;
            if nxi < 0 || nyi < 0 || nxi >= nx as i64 || nyi >= ny as i64 {
                continue;
            }
            let ni = nyi as usize * nx + nxi as usize;
            if counts[ni] == 0 {
                continue;
            }
            let share = (counts[ni] as f64 / area).clamp(0.0, 1.0);
            let step = 1000u64 + (((1.0 - share).powi(2)) * 24_000.0) as u64;
            let nd = d.saturating_add(step);
            if nd < dist[ni] {
                dist[ni] = nd;
                parent[ni] = i;
                heap.push(Reverse((nd, ni)));
            }
        }
    }
    if dist[gi] == u64::MAX {
        return Err(format!("粗网格 {cell}x{cell} 在 {} 格内找不到连续空闲路径", nx * ny));
    }
    let mut cells = Vec::new();
    let mut cur = gi;
    loop {
        cells.push(cur);
        if cur == si {
            break;
        }
        cur = parent[cur];
        if cur == usize::MAX || cells.len() > nx * ny {
            return Err("粗网格父链断裂".into());
        }
    }
    cells.reverse();
    let mut pts = Vec::with_capacity(cells.len());
    for (k, ci) in cells.iter().copied().enumerate() {
        if k == 0 {
            pts.push(start);
            continue;
        }
        if k + 1 == cells.len() {
            pts.push(goal);
            continue;
        }
        let cx = ci % nx;
        let cy = ci / nx;
        let bx0 = x0 + cx as i64 * cell;
        let by0 = y0 + cy as i64 * cell;
        let bx1 = (bx0 + cell - 1).min(x1);
        let by1 = (by0 + cell - 1).min(y1);
        let center = ((bx0 + bx1) as f64 / 2.0, (by0 + by1) as f64 / 2.0);
        let mut best: Option<((f64, Tile), Tile)> = None;
        for y in by0..=by1 {
            for x in bx0..=bx1 {
                let t = (x, y);
                if open(t) {
                    let d = (x as f64 - center.0).powi(2) + (y as f64 - center.1).powi(2);
                    let key = (d, t);
                    if best.as_ref().is_none_or(|(bk, _)| key < *bk) {
                        best = Some((key, t));
                    }
                }
            }
        }
        let t = best.map(|(_, t)| t).ok_or_else(|| format!("粗格 {cx},{cy} 无可用格"))?;
        if pts.last().is_none_or(|p| *p != t) {
            pts.push(t);
        }
    }
    Ok(pts)
}

fn leg_polyline_len(pts: &[Tile]) -> f64 {
    pts.windows(2)
        .map(|w| {
            let dx = (w[1].0 - w[0].0) as f64;
            let dy = (w[1].1 - w[0].1) as f64;
            dx.hypot(dy)
        })
        .sum()
}

fn split_long_legs(pts: &[Tile]) -> Vec<Vec<Tile>> {
    if pts.len() <= 1 {
        return vec![pts.to_vec()];
    }
    let mut legs: Vec<Vec<Tile>> = Vec::new();
    let mut cur = vec![pts[0]];
    let mut cur_len = 0.0;
    let mut i = 1usize;
    while i < pts.len() {
        let last = *cur.last().unwrap();
        let d = ((pts[i].0 - last.0) as f64).hypot((pts[i].1 - last.1) as f64);
        if cur.len() > 1 && (cur_len >= LONG_PIPE_LEG_TARGET || cur_len + d > LONG_PIPE_LEG_MAX) {
            let joint = last;
            legs.push(std::mem::take(&mut cur));
            cur = vec![joint];
            cur_len = 0.0;
            continue;
        }
        cur.push(pts[i]);
        cur_len += d;
        i += 1;
        if i == pts.len() {
            legs.push(cur);
            break;
        }
    }
    if legs.len() >= 2 {
        let last_len = leg_polyline_len(legs.last().unwrap());
        let prev_len = leg_polyline_len(&legs[legs.len() - 2]);
        if last_len < 150.0 && prev_len + last_len <= LONG_PIPE_LEG_MAX {
            let tail = legs.pop().unwrap();
            legs.last_mut().unwrap().extend(tail.into_iter().skip(1));
        }
    }
    legs
}

/// Two-level long pipeline router: coarse path on the occupancy grid, then the
/// fine A* solver only inside a +/-24 tile corridor around each 150-250 tile leg.
/// Pumps are always spaced <=200 tiles (<=300 extent limit) and the whole line
/// shares one 60 s deadline with explicit reasons on failure.
#[allow(clippy::too_many_arguments)]
fn route_long_pipe(
    base: &mut PipeRouter,
    start: Tile,
    goals: &HashSet<Tile>,
    first: Option<i64>,
    deadline: Instant,
    fluid: &str,
    corridor: i64,
    start_d: Option<i64>,
    isolated_socket: bool,
) -> Result<Vec<Entity>> {
    let full_bounds = base.bounds;
    let timed_out = |stage: &str, used: f64| {
        supply_err(format!(
            "{fluid} 长管线 {} 搜索超过 {}s 时限（{stage}，已用 {:.1}s）",
            tile_repr(start),
            PIPE_PLAN_TIME_LIMIT_S,
            used
        ))
    };
    let t0 = Instant::now();
    if t0 >= deadline {
        return Err(timed_out("起点", 0.0));
    }
    let goal = *goals
        .iter()
        .min_by(|a, b| {
            dist_i(**a, start)
                .partial_cmp(&dist_i(**b, start))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| (**a).cmp(b))
        })
        .ok_or_else(|| supply_err(format!("{fluid} 长管线 {} 没有终点", tile_repr(start))))?;
    if !base.ok(start) {
        return Err(supply_err(format!(
            "{fluid} 长管线起点 {} 不可用（blocked={} near_foreign={}）",
            tile_repr(start),
            base.blocked.contains(&start),
            base.near_foreign.contains(&start)
        )));
    }
    if !base.ok(goal) {
        return Err(supply_err(format!(
            "{fluid} 长管线终点 {} 不可用（blocked={} near_foreign={}）",
            tile_repr(goal),
            base.blocked.contains(&goal),
            base.near_foreign.contains(&goal)
        )));
    }
    let mut pts_opt: Option<Vec<Tile>> = None;
    let mut coarse_err = String::new();
    for &cell in &[LONG_PIPE_CELL, 8i64] {
        if Instant::now() >= deadline {
            return Err(timed_out("粗网格寻路", t0.elapsed().as_secs_f64()));
        }
        let res = {
            let open = |t: Tile| base.ok(t);
            coarse_long_path(&open, full_bounds, start, goal, cell)
        };
        match res {
            Ok(pts) => {
                pts_opt = Some(pts);
                break;
            }
            Err(e) => coarse_err = format!("{cell}x{cell}: {e}"),
        }
    }
    let pts = pts_opt.ok_or_else(|| {
        supply_err(format!(
            "{fluid} 长管线 {}→{} 粗网格寻路失败（{coarse_err}，已用 {:.1}s）",
            tile_repr(start),
            tile_repr(goal),
            t0.elapsed().as_secs_f64()
        ))
    })?;
    let legs = split_long_legs(&pts);
    let total_legs = legs.len();
    let mut combined: Vec<Entity> = Vec::new();
    for (li, leg) in legs.iter().enumerate() {
        if Instant::now() >= deadline {
            return Err(timed_out(&format!("第 {}/{} 段前", li + 1, total_legs), t0.elapsed().as_secs_f64()));
        }
        let a = leg[0];
        let b = *leg.last().unwrap();
        base.set_window(full_bounds, None);
        if !base.ok(a) || !base.ok(b) {
            return Err(supply_err(format!(
                "{fluid} 长管线第 {}/{} 段端点 {}→{} 不可用（blocked={}/{} near_foreign={}/{}）",
                li + 1,
                total_legs,
                tile_repr(a),
                tile_repr(b),
                base.blocked.contains(&a),
                base.blocked.contains(&b),
                base.near_foreign.contains(&a),
                base.near_foreign.contains(&b)
            )));
        }
        let (mut lx0, mut ly0, mut lx1, mut ly1) = (i64::MAX, i64::MAX, i64::MIN, i64::MIN);
        for p in leg {
            lx0 = lx0.min(p.0);
            ly0 = ly0.min(p.1);
            lx1 = lx1.max(p.0);
            ly1 = ly1.max(p.1);
        }
        lx0 = (lx0 - corridor).max(full_bounds.0);
        ly0 = (ly0 - corridor).max(full_bounds.1);
        lx1 = (lx1 + corridor).min(full_bounds.2);
        ly1 = (ly1 + corridor).min(full_bounds.3);
        let mut allowed = FxSet::default();
        for p in leg {
            for dx in -corridor..=corridor {
                for dy in -corridor..=corridor {
                    let t = (p.0 + dx, p.1 + dy);
                    if t.0 >= lx0 && t.0 <= lx1 && t.1 >= ly0 && t.1 <= ly1 {
                        allowed.insert(t);
                    }
                }
            }
        }
        base.set_window((lx0, ly0, lx1, ly1), Some(allowed));
        let goals_leg: HashSet<Tile> = std::iter::once(b).collect();
        let sd = if li == 0 { start_d } else { None };
        let iso = li == 0 && isolated_socket;
        // Keep later legs from reusing tiles already occupied by earlier legs
        // when neighboring corridors overlap near switchbacks.
        let mut added_block = Vec::new();
        for e in &combined {
            let t = e.tile();
            if t != a && base.blocked.insert(t) {
                added_block.push(t);
            }
        }
        let routed = base.route_with_socket(a, &goals_leg, LONG_PIPE_LEG_BUDGET, sd, iso);
        for t in added_block {
            base.blocked.remove(&t);
        }
        let leg_path = match routed {
            Ok(p) => p,
            Err(e) => {
                return Err(supply_err(format!(
                    "{fluid} 长管线第 {}/{} 段 {}→{} 在 ±{} 格走廊内寻路失败（{:.1}s）：{}",
                    li + 1,
                    total_legs,
                    tile_repr(a),
                    tile_repr(b),
                    corridor,
                    t0.elapsed().as_secs_f64(),
                    e
                )));
            }
        };
        if Instant::now() >= deadline {
            return Err(timed_out(&format!("第 {}/{} 段后", li + 1, total_legs), t0.elapsed().as_secs_f64()));
        }
        if li == 0 {
            combined = leg_path;
        } else {
            let mut it = leg_path.into_iter();
            if let Some(first_ent) = it.next() {
                let dup = combined
                    .last()
                    .is_some_and(|prev| prev.tile() == first_ent.tile() && prev.name == PIPE && first_ent.name == PIPE);
                if !dup {
                    combined.push(first_ent);
                }
            }
            combined.extend(it);
        }
    }
    base.set_window(full_bounds, None);
    let issues = FluidSupplier::self_issues(&combined);
    if !issues.is_empty() {
        return Err(supply_err(format!(
            "{fluid} 长管线 {}→{} 拼接后流体检查不过：{:?}",
            tile_repr(start),
            tile_repr(goal),
            issues.into_iter().take(3).collect::<Vec<_>>()
        )));
    }
    let pump_first = first.or(Some(FIRST_TEE));
    base.with_pumps(&combined, pump_first, PUMP_SPAN).map_err(|e| {
        supply_err(format!(
            "{fluid} 长管线 {}→{}（{} 段，{} 格）插泵失败：{e}",
            tile_repr(start),
            tile_repr(goal),
            total_legs,
            leg_polyline_len(&pts).round()
        ))
    })
}

fn tiles_of(ents: &[Entity]) -> TS {
    ents.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect()
}

/// 方案细节（info 字典）。
#[derive(Debug, Clone, Default)]
pub struct PlanInfo {
    pub source: String,
    pub root: Option<String>,
    pub cap: Option<f64>,
    pub pumpjacks: Option<i64>,
    pub poles: i64,
    pub added_cap: Option<f64>,
    pub path: Vec<Entity>,
}

pub struct FluidSupplier<'a> {
    pub c: LogisticsContext,
    pub sup: &'a mut Supplier,
    deadline: Option<Instant>,
}

impl<'a> FluidSupplier<'a> {
    pub fn new(c: LogisticsContext, sup: &'a mut Supplier) -> Self {
        FluidSupplier { c, sup, deadline: None }
    }

    fn data(&self) -> Arc<GameData> {
        self.c.data()
    }

    pub fn world_entities(&self) -> Vec<Entity> {
        let mut v = self.sup.built_entities();
        v.extend(self.c.bus_entities(None));
        let district = self.c.active_district_id();
        let manifolds = self.c.with_snap(|snapshot| {
            snapshot.plans.values().filter(|p| p.plan.district_id == district)
                .flat_map(|p| p.plan.steps.iter())
                .filter(|step| step.status == "done")
                .filter_map(|step| step.params.get("_chemical_topology")?["added"].as_array())
                .flatten()
                .filter_map(|pipe| serde_json::from_value(pipe.clone()).ok())
                .collect::<Vec<Entity>>()
        }).unwrap_or_default();
        v.extend(manifolds);
        v
    }

    pub fn nets(&self, fluid: &str) -> Vec<SupplyRec> {
        self.sup.recs.values().filter(|r| r.fluid.as_ref().map(|f| f.fluid == fluid && f.root == r.id).unwrap_or(false)).cloned().collect()
    }

    /// 各模块别种流体的外部口：口外两格当成那种流体的管子，后铺的管线才不会贴上去。
    fn port_stubs(&self, fluid: &str) -> HashSet<Tile> {
        let data = self.data();
        let mut out = HashSet::new();
        let Some(st) = self.c.bus_state(None) else { return out };
        for m in st.modules.iter().chain(st.detached.iter()) {
            for p in &m.ports {
                if !m.external.contains(&p.name) || p.items.is_empty() || p.items[0] == fluid || !data.is_fluid(&p.items[0]) {
                    continue;
                }
                let o = p.outside();
                out.insert(o);
                out.insert((2 * o.0 - p.x, 2 * o.1 - p.y));
            }
        }
        out
    }

    fn module_boxes(&self) -> Vec<(i64, i64, i64, i64)> {
        let Some(st) = self.c.bus_state(None) else { return vec![] };
        st.modules.iter().chain(st.detached.iter()).map(|m| (m.x - 1, m.y - 1, m.x + m.width + 1, m.y + m.height + 1)).collect()
    }

    /// Pure helper: collect straight 1-tile exit rays out of padded module bounding boxes
    /// for any endpoint (`start` or `goal`) matching an external fluid port on `modules`.
    fn port_exit_rays(modules: &[crate::geometry::bus_layout::ModuleRec], ends: &HashSet<Tile>, fluid: &str) -> TS {
        let mut out = TS::default();
        for m in modules {
            let (bx0, by0, bx1, by1) = (m.x - 1, m.y - 1, m.x + m.width + 1, m.y + m.height + 1);
            for p in &m.ports {
                if !m.external.contains(&p.name)
                    || p.items.first().map(String::as_str) != Some(fluid)
                {
                    continue;
                }
                let start = p.outside();
                if !ends.contains(&start) {
                    continue;
                }
                let outward = if p.kind == "out" { p.d } else { opposite(p.d) };
                let mut cur = start;
                for _ in 0..16 {
                    out.insert(cur);
                    let inside = bx0 <= cur.0 && cur.0 < bx1 && by0 <= cur.1 && cur.1 < by1;
                    if !inside {
                        break;
                    }
                    cur = add(cur, outward, 1);
                }
            }
        }
        out
    }

    /// Allow recessed external fluid ports (e.g. Aquilo heat-wrapped modules whose padded
    /// bounding box extends past a fluid stub) to exit cleanly straight out of their module
    /// box. Real entities (`known`), foreign fluids, `no_ai`, and player margins stay blocked.
    fn module_port_exit_access(&self, ends: &HashSet<Tile>, fluid: &str) -> TS {
        let Some(st) = self.c.bus_state(None) else { return TS::default() };
        let mut out = Self::port_exit_rays(&st.modules, ends, fluid);
        out.extend(Self::port_exit_rays(&st.detached, ends, fluid));
        out
    }

    /// Allow an external chemical inlet to connect through its district's
    /// reserved bus margin. Live entities, other leases and protected tiles
    /// still block all pipes in this corridor.
    fn chemical_socket(&self, start: Tile, fluid: &str) -> Option<(i64, TS)> {
        let bus = self.c.bus_state(None)?;
        let port = bus.modules.iter().filter(|m| m.kind == "chemical_cell")
            .flat_map(|m| m.ports.iter().filter(|p| m.external.contains(&p.name)))
            .find(|p| p.kind == "in" && p.items.len() == 1 && p.items[0] == fluid && p.outside() == start)?;
        let outward = opposite(port.d);
        Some((outward, self.c.district_port_access(start, Some(outward))?))
    }

    fn aquilo_overlay_flags(&self) -> (bool, bool) {
        if canonical_planet(&self.c.surface()) != "aquilo" {
            return (false, false);
        }
        let tech = self.c.tech();
        let allow_meltable = tech.recipe_enabled("concrete");
        let allow_ocean = allow_meltable && tech.recipe_enabled("ice-platform");
        (allow_meltable, allow_ocean)
    }

    fn can_landfill_water(&self) -> bool {
        let planet = canonical_planet(&self.c.surface());
        matches!(planet.as_str(), "nauvis" | "gleba")
            && self.c.tech().recipe_enabled("landfill")
    }

    fn rewrite_aquilo_grid(grid: &mut Grid, allow_meltable: bool, allow_ocean: bool, allow_landfill: bool) {
        if !allow_meltable && !allow_ocean && !allow_landfill {
            return;
        }
        for cell in &mut grid.cells {
            if (allow_meltable && *cell == b'M')
                || (allow_ocean && *cell == b'I')
                || (allow_landfill && matches!(*cell, b'~' | b'W'))
            {
                *cell = b'.';
            }
        }
    }

    fn scan_grid_aquilo(&self, x0: i64, y0: i64, x1: i64, y1: i64, allow_ocean: bool) -> Result<Grid> {
        let mut g = self.c.scan_grid(x0, y0, x1, y1)?;
        let (allow_meltable, ocean_cap) = self.aquilo_overlay_flags();
        let allow_landfill = allow_ocean && self.can_landfill_water();
        Self::rewrite_aquilo_grid(&mut g, allow_meltable, allow_ocean && ocean_cap, allow_landfill);
        Ok(g)
    }

    fn aquilo_fillable_in_box(&self, bx: (i64, i64, i64, i64), allow_ocean: bool) -> Result<Option<TS>> {
        let (allow_meltable, ocean_cap) = self.aquilo_overlay_flags();
        if !allow_meltable {
            return Ok(None);
        }
        let g = self.c.scan_grid(bx.0, bx.1, bx.2, bx.3)?;
        let (_, no_ai) = self.c.zones()?;
        let margin = self.c.s_margin().max(2);
        let mut out = TS::default();
        for y in bx.1..bx.3 {
            for x in bx.0..bx.2 {
                let tile = (x, y);
                let ch = g.at(tile);
                if ch != b'M' && !(allow_ocean && ocean_cap && ch == b'I') {
                    continue;
                }
                if is_tile_in_boxes(tile, &no_ai)
                    || (-margin..=margin).any(|dx| (-margin..=margin).any(|dy| g.at((x + dx, y + dy)) == b'H'))
                {
                    continue;
                }
                out.insert(tile);
            }
        }
        Ok(Some(out))
    }

    /// Aquilo 实体模式下若预检只报 meltable/water，则为本次管线/抽油机/电杆脚下自动铺设 concrete（跨海时先铺 ice-platform 再盖 concrete）。
    fn ensure_aquilo_ground(
        &self,
        planned: &[Entity],
        mode: &str,
        label: &str,
        conflicts: &[Json],
        pf: i64,
        pre: &Json,
    ) -> Result<bool> {
        if mode != "instant" || pf <= 0 || conflicts.is_empty() {
            return Ok(false);
        }
        let (allow_meltable, allow_ocean) = self.aquilo_overlay_flags();
        let allow_landfill = self.can_landfill_water();
        if !allow_meltable && !allow_landfill {
            return Ok(false);
        }
        if pre["preflight"]["self_block"].as_i64().unwrap_or(0) != 0
            || pre["preflight"]["player_block"].as_i64().unwrap_or(0) != 0
        {
            return Ok(false);
        }
        let only_ground = conflicts.iter().all(|row| {
            matches!(row["reason"].as_str(), Some("meltable" | "water"))
                && (allow_ocean || row["name"].as_str() != Some("offshore-pump"))
        });
        if !only_ground {
            return Ok(false);
        }
        let mut intake: HashSet<Tile> = HashSet::new();
        for e in planned.iter().filter(|e| e.name == "offshore-pump") {
            if !allow_ocean {
                intake.insert(e.tile());
                intake.extend(offshore_intake_tiles(e.tile(), e.d));
            } else {
                intake.extend(Self::aquilo_offshore_intake_tiles(e.tile(), e.d));
            }
        }
        let cells: Vec<Tile> = planned
            .iter()
            .filter(|e| allow_ocean || e.name != "offshore-pump")
            .flat_map(Entity::tiles)
            .filter(|t| !intake.contains(t))
            .collect();
        if cells.is_empty() {
            return Ok(false);
        }
        let margin = self.c.s_margin().max(2);
        let x0 = cells.iter().map(|t| t.0).min().unwrap() - margin;
        let y0 = cells.iter().map(|t| t.1).min().unwrap() - margin;
        let x1 = cells.iter().map(|t| t.0).max().unwrap() + 1 + margin;
        let y1 = cells.iter().map(|t| t.1).max().unwrap() + 1 + margin;
        let g = self.c.scan_grid(x0, y0, x1, y1)?;
        let (_, no_ai) = self.c.zones()?;
        let mut tiles = BTreeMap::new();
        for tile in cells {
            let ch = g.at_char(tile);
            // On Aquilo, 'R' (vent/oil well) and 'T' (lithium-iceberg) overwrite 'M' in scan_grid
            // even though the underlying ground tile is meltable ice/snow requiring concrete.
            let mapped = if allow_meltable && (is_meltable_char(ch) || matches!(ch, 'T' | 'R')) {
                Some('M')
            } else if (allow_ocean && is_liquid_char(ch))
                || (allow_landfill && matches!(ch, '~' | 'W'))
            {
                Some(ch)
            } else {
                None
            };
            let Some(ground_ch) = mapped else {
                continue;
            };
            if is_tile_in_boxes(tile, &no_ai)
                || (-margin..=margin)
                    .any(|dx| (-margin..=margin).any(|dy| g.at((tile.0 + dx, tile.1 + dy)) == b'H'))
            {
                return Ok(false);
            }
            tiles.insert(tile, ground_ch);
        }
        let surface = self.c.surface();
        let max_pave = if canonical_planet(&surface) == "aquilo" { FILL_MAX * 6 } else { FILL_MAX };
        if tiles.is_empty() || tiles.len() as i64 > max_pave {
            return Ok(false);
        }
        let tech = self.c.tech();
        let mut batches: Vec<BTreeMap<Tile, char>> = Vec::new();
        let mut cur = BTreeMap::new();
        for (&tile, &ch) in &tiles {
            cur.insert(tile, ch);
            if cur.len() >= FILL_MAX as usize {
                batches.push(std::mem::take(&mut cur));
            }
        }
        if !cur.is_empty() {
            batches.push(cur);
        }
        let mut plans = Vec::with_capacity(batches.len());
        for batch in &batches {
            let plan = planet_terrain_plan(&surface, batch, &[], CONCRETE_ITEM, false)?;
            if plan["bom"].as_object().is_none_or(|bom| bom.keys().any(|item| !tech.recipe_enabled(item))) {
                return Ok(false);
            }
            plans.push(plan);
        }
        let agent = self.c.settings().agent_id;
        let mut filled = false;
        for (bidx, plan) in plans.iter().enumerate() {
            for stage in lua_list(&plan["stages"]) {
                let mut payload = stage.clone();
                payload["mode"] = json!("instant");
                payload["surface"] = json!(surface);
                payload["agent"] = json!(agent);
                let req_id = if plans.len() > 1 {
                    format!("{label}:aquilo-ground:{bidx}")
                } else {
                    format!("{label}:aquilo-ground")
                };
                payload["request_id"] = json!(req_id);
                let res = self.c.bridge().call("terraform", payload)?;
                if ["tiles", "overlay_done"]
                    .iter()
                    .any(|k| res[*k].as_u64().is_some_and(|n| n > 0))
                {
                    filled = true;
                }
            }
        }
        Ok(filled)
    }

    /// On Aquilo, keep routed pipes out of the 1-tile halo around `solar-panel` arrays
    /// and `cargo-landing-pad` footprints so pipes never squeeze into unheatable 1-tile
    /// cracks (e.g. between two solar-panel rows or pinned against the landing pad).
    fn add_aquilo_pipe_halo_keepout(
        boxes: &[(i64, i64, i64, i64)],
        bx: (i64, i64, i64, i64),
        ends: &HashSet<Tile>,
        access: Option<&TS>,
        blocked: &mut TS,
    ) {
        let (x0, y0, x1, y1) = bx;
        for &(ex, ey, ew, eh) in boxes {
            let hx0 = (ex - 1).max(x0);
            let hy0 = (ey - 1).max(y0);
            let hx1 = (ex + ew + 1).min(x1);
            let hy1 = (ey + eh + 1).min(y1);
            for y in hy0..hy1 {
                for x in hx0..hx1 {
                    let t = (x, y);
                    if !ends.contains(&t) && access.is_none_or(|a| !a.contains(&t)) {
                        blocked.insert(t);
                    }
                }
            }
        }
    }

    fn router<'d>(&self, data: &'d GameData, fluid: &str, bx: (i64, i64, i64, i64), world: &[Entity], planned: &[Entity], avoid: &TS, ends: &HashSet<Tile>, access: Option<&TS>, allow_ocean: bool) -> Result<PipeRouter<'d>> {
        let (x0, y0, x1, y1) = bx;
        let g = self.scan_grid_aquilo(x0, y0, x1, y1, allow_ocean)?;
        let mut blocked = g.blocked_tiles(self.c.s_margin(), None);
        blocked.extend(self.sup.forbidden_with_access(bx, false, false, true, access)?);
        blocked.extend(avoid.iter().copied());
        let all: Vec<Entity> = world.iter().chain(planned.iter()).cloned().collect();
        let mut known: TS = tiles_of(&all);
        let is_aquilo = canonical_planet(&self.c.surface()) == "aquilo";
        let mut aquilo_halo_boxes: Vec<(i64, i64, i64, i64)> = Vec::new();
        // Reserve a wide landing-pad perimeter only for late cryogenic-era pipelines;
        // early p2/p3 fluid layouts keep their proven tight pad approach.
        let wide_pad_halo = self.c.tech().recipe_enabled("cryogenic-science-pack");
        if is_aquilo {
            const AQUILO_PAD_FLUID_MARGIN: i64 = 7;
            for e in &all {
                if e.name == "cargo-landing-pad" {
                    let m = if wide_pad_halo { AQUILO_PAD_FLUID_MARGIN } else { 0 };
                    aquilo_halo_boxes.push((e.x - m, e.y - m, e.w + 2 * m, e.h + 2 * m));
                } else if e.name == "solar-panel" {
                    aquilo_halo_boxes.push((e.x, e.y, e.w, e.h));
                }
            }
        }
        if let Some((non_fluid, snap_halos)) = self.c.with_snap(|snap| {
            let nf: Vec<Tile> = snap.assets.assets.values()
                .filter(|a| !is_sa_fluid_entity(&a.name))
                .flat_map(|a| (a.x..a.x + a.w).flat_map(move |ax| (a.y..a.y + a.h).map(move |ay| (ax, ay))))
                .collect();
            let sh: Vec<(i64, i64, i64, i64)> = if is_aquilo {
                const AQUILO_PAD_FLUID_MARGIN: i64 = 7;
                snap.assets.assets.values()
                    .filter_map(|a| {
                        if a.name == "cargo-landing-pad" {
                            let m = if wide_pad_halo { AQUILO_PAD_FLUID_MARGIN } else { 0 };
                            Some((a.x - m, a.y - m, a.w + 2 * m, a.h + 2 * m))
                        } else if a.name == "solar-panel" {
                            Some((a.x, a.y, a.w, a.h))
                        } else {
                            None
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };
            (nf, sh)
        }) {
            known.extend(non_fluid);
            aquilo_halo_boxes.extend(snap_halos);
        }
        blocked.extend(known.iter().copied());
        if is_aquilo && !aquilo_halo_boxes.is_empty() {
            Self::add_aquilo_pipe_halo_keepout(&aquilo_halo_boxes, bx, ends, access, &mut blocked);
        }
        if allow_ocean {
            for e in all.iter().filter(|e| e.name == "offshore-pump") {
                blocked.extend(Self::offshore_intake_tiles_for_planet(e.tile(), e.d, is_aquilo));
            }
        }
        for (bx0, by0, bx1, by1) in self.module_boxes() {
            if bx0 < x1 && x0 < bx1 && by0 < y1 && y0 < by1 {
                for x in bx0.max(x0)..bx1.min(x1) {
                    for y in by0.max(y0)..by1.min(y1) {
                        if !ends.contains(&(x, y)) && access.is_none_or(|access| !access.contains(&(x, y))) {
                            blocked.insert((x, y));
                        }
                    }
                }
            }
        }
        let (_, mut foreign) = fluid_tiles(&all, Some(fluid));
        // A registered underground end can only mix at its exposed face.
        // Its full footprint remains blocked, and span checks still protect the buried line.
        let mut underground_faces = Vec::new();
        for pipe in all.iter().filter(|e| e.name == PTG) {
            if foreign.remove(&pipe.tile()) {
                underground_faces.push(add(pipe.tile(), pipe.d, 1));
            }
        }
        foreign.extend(self.port_stubs(fluid));
        let visible_belts = g.belt_tiles(data);
        for y in y0..y1 {
            for x in x0..x1 {
                if g.at((x, y)) == b'A' && !known.contains(&(x, y)) && !visible_belts.contains(&(x, y)) {
                    foreign.insert((x, y));
                }
            }
        }
        let allp: Vec<Entity> = all.iter().filter(|e| e.name == PTG).cloned().collect();
        let ptg_tiles: HashMap<Tile, i64> = allp.iter().map(|e| (e.tile(), if e.d == 4 || e.d == 12 { 0 } else { 1 })).collect();
        let mut near: FxSet<Tile> = neighbours(&foreign).into_iter().chain(underground_faces).collect();
        if is_aquilo && matches!(fluid, "fluorine" | "fluoroketone-hot" | "fluoroketone-cold") {
            // Guard diagonal corners of foreign surface pipes when routing late-stage Aquilo
            // cryo fluids (`fluorine`/`fluoroketone-*`) so crossing pipes cannot pinch an
            // earlier ammonia/oil pipe's corner into an unheatable 1-tile pocket.
            for &(fx, fy) in &foreign {
                for (dx, dy) in [(-1, -1), (1, -1), (-1, 1), (1, 1)] {
                    let t = (fx + dx, fy + dy);
                    if !ends.contains(&t) && access.is_none_or(|a| !a.contains(&t)) {
                        near.insert(t);
                    }
                }
            }
        }
        let mut router = PipeRouter::new(data, fluid, (x0, y0, x1 - 1, y1 - 1), blocked, near, &ptg_spans(&allp), ptg_tiles);
        router.set_underground_barriers(g.underground_barriers());
        if canonical_planet(&self.c.surface()) == "aquilo" {
            router.set_prefer_surface(true);
            router.set_surface_heat_cost(false);
        }
        Ok(router)
    }

    fn route(&self, fluid: &str, start: Tile, goals: &HashSet<Tile>, world: &[Entity], planned: &[Entity], avoid: &TS, first: Option<i64>) -> Result<Vec<Entity>> {
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(supply_err(format!(
                "{fluid} 管线 {} 超过 {}s 规划时限",
                tile_repr(start),
                PIPE_PLAN_TIME_LIMIT_S
            )));
        }
        let pts: Vec<Tile> = std::iter::once(start).chain(goals.iter().copied()).collect();
        let occ: HashSet<Tile> = world.iter().chain(planned.iter()).filter(|e| is_sa_fluid_entity(&e.name)).flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        let back: Vec<i64> = [N, E, S, W].into_iter().filter(|d| occ.contains(&add(start, opposite(*d), 1))).collect();
        let socket = self.chemical_socket(start, fluid);
        let start_d = socket.as_ref().map(|(direction, _)| *direction)
            .or_else(|| (back.len() == 1).then(|| back[0]));
        let mut err = String::new();
        let (mnx, mxx) = (pts.iter().map(|p| p.0).min().unwrap(), pts.iter().map(|p| p.0).max().unwrap());
        let (mny, mxy) = (pts.iter().map(|p| p.1).min().unwrap(), pts.iter().map(|p| p.1).max().unwrap());
        let mut bb: Vec<((i64, i64, i64, i64), u64)> = ROUTE_PAD.iter().zip(ROUTE_BUDGET.iter()).map(|(&pad, &b)| ((mnx - pad, mny - pad, mxx + pad + 1, mxy + pad + 1), b)).collect();
        let wide = detour_bounds(bb.last().unwrap().0, (mnx, mny), (mxx, mxy), &self.sup.keepout());
        if wide != bb.last().unwrap().0 {
            bb.push((wide, *ROUTE_BUDGET.last().unwrap()));
        }
        let ends: HashSet<Tile> = pts.iter().copied().collect();
        let mut combined_access = self.module_port_exit_access(&ends, fluid);
        if let Some((_, ref sock_access)) = socket {
            combined_access.extend(sock_access.iter().copied());
        }
        let access_ref = (!combined_access.is_empty()).then_some(&combined_access);
        let data = self.data();
        let ocean_modes: &[bool] = if self.aquilo_overlay_flags().1 || self.can_landfill_water() {
            &[false, true]
        } else {
            &[false]
        };
        let long_dist = goals.iter().map(|g| dist_i(*g, start)).fold(0.0f64, f64::max);
        if !goals.is_empty() && long_dist > LONG_ROUTE_MIN as f64 {
            let line_deadline = self
                .deadline
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(PIPE_PLAN_TIME_LIMIT_S));
            let long_t0 = Instant::now();
            let pad = (long_dist / 4.0).round() as i64;
            let pad = pad.clamp(96, 400);
            let full = (mnx - pad, mny - pad, mxx + pad + 1, mxy + pad + 1);
            let mut last_long_err = String::new();
            for &allow_ocean in ocean_modes {
                if Instant::now() >= line_deadline {
                    break;
                }
                let mut base = self.router(&data, fluid, full, world, planned, avoid, &ends, access_ref, allow_ocean)?;
                match route_long_pipe(
                    &mut base,
                    start,
                    goals,
                    first,
                    line_deadline,
                    fluid,
                    LONG_PIPE_CORRIDOR,
                    start_d,
                    socket.is_some(),
                ) {
                    Ok(path) => return Ok(path),
                    Err(e) if is_supply_err(&e) => last_long_err = e.to_string(),
                    Err(e) => return Err(e),
                }
            }
            if last_long_err.is_empty() {
                last_long_err = format!(
                    "长管线 {}→{:?} 超过 {}s 规划时限（已用 {:.1}s）",
                    tile_repr(start),
                    goals.iter().next().copied().map(tile_repr),
                    PIPE_PLAN_TIME_LIMIT_S,
                    long_t0.elapsed().as_secs_f64()
                );
            }
            return Err(supply_err(format!(
                "{} 长管线 {} 分级寻路失败：{}",
                fluid,
                tile_repr(start),
                last_long_err.chars().take(320).collect::<String>()
            )));
        }
        for &allow_ocean in ocean_modes {
            for &(bx, budget) in &bb {
                let mut extra = TS::default();
                for _ in 0..6 {
                    let mut av = avoid.clone();
                    av.extend(extra.iter().copied());
                    let _tg = crate::core::timing::stage("pipe_route");
                    let mut router = self.router(&data, fluid, bx, world, planned, &av, &ends, access_ref, allow_ocean)?;
                    let mut routed = router.route_with_socket(start, goals, budget, start_d, socket.is_some());
                    if let Err(e) = &routed {
                        if is_pipe_err(e)
                            && self.c.tech().recipe_enabled("cryogenic-science-pack")
                            && canonical_planet(&self.c.surface()) == "aquilo"
                        {
                            // If the strict 150 kW PTG-cost search exhausts its state budget
                            // around dense late-stage obstacles, fall back to legacy surface
                            // routing so construction still completes.
                            router.set_surface_heat_cost(false);
                            routed = router.route_with_socket(start, goals, budget, start_d, socket.is_some());
                        }
                    }
                    let path = match routed {
                        Ok(p) => p,
                        Err(e) if is_pipe_err(&e) => {
                            err = e.to_string();
                            break;
                        }
                        Err(e) => return Err(e),
                    };
                    let bad = Self::self_issues(&path);
                    if bad.is_empty() {
                        match router.with_pumps(&path, first, PUMP_SPAN) {
                            Ok(p) => return Ok(p),
                            Err(e) if is_pipe_err(&e) => {
                                err = e.to_string();
                                break;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    extra.extend(bad);
                }
            }
        }
        Err(supply_err(format!("{} 管线 {} 找不到路线：{}", fluid, tile_repr(start), err.chars().take(160).collect::<String>())))
    }

    /// 当前表面能否用 offshore-pump 直接抽取该流体。
    pub fn is_offshore_fluid(&self, fluid: &str) -> bool {
        planet_profile(&self.c.surface()).offshore_fluid.as_deref() == Some(fluid)
    }

    /// 当前表面能否用抽油机采集该流体喷口，返回资源名。
    pub fn vent_resource(&self, fluid: &str) -> Option<String> {
        if fluid == CRUDE {
            return Some(CRUDE.into());
        }
        if fluid == "sulfuric-acid" {
            return if planet_profile(&self.c.surface()).name == "vulcanus" { Some("sulfuric-acid-geyser".into()) } else { None };
        }
        vent_resource_of(fluid).map(String::from)
    }

    fn check_fluid_net(&self, ents: &[Entity], fed: bool) -> FluidReport {
        let data = self.data();
        let sa_present = ents.iter().any(|e| is_sa_fluid_entity(&e.name) && !is_fluid_entity(&e.name));
        if sa_present {
            let v: Vec<Entity> = ents.iter().filter(|e| is_sa_fluid_entity(&e.name)).cloned().collect();
            return check_sa_fluids(&v, &data, fed);
        }
        let v: Vec<Entity> = ents.iter().filter(|e| is_fluid_entity(&e.name)).cloned().collect();
        check_fluids(&v, &data, fed)
    }

    fn extent_issues(&self, world: &[Entity], path: &[Entity]) -> Vec<String> {
        let before: HashSet<Option<Tile>> = self.check_fluid_net(world, false).issues.iter().filter(|i| i.kind == "fluid_extent").map(|i| i.at).collect();
        let all: Vec<Entity> = world.iter().chain(path.iter()).cloned().collect();
        self.check_fluid_net(&all, false).issues.iter().filter(|i| i.kind == "fluid_extent" && !before.contains(&i.at)).map(|i| i.detail.clone()).collect()
    }

    /// 路线自己和自己打架：同一格两个实体、地下管道配错。返回要封掉的格子。
    fn self_issues(path: &[Entity]) -> HashSet<Tile> {
        let mut seen: HashSet<Tile> = HashSet::new();
        let mut bad = HashSet::new();
        for e in path {
            if !seen.insert(e.tile()) {
                bad.insert(e.tile());
            }
        }
        let (_, issues) = ptg_pairs(path);
        bad.extend(issues.iter().filter_map(|i| i.at));
        bad
    }

    // ---- 油田 / 气泉 / 卤水喷口 ----

    fn sort_dedup_clusters(found: Vec<Json>, near: Tile, seen: &mut HashSet<Vec<i64>>) -> Vec<Json> {
        let mut out: Vec<(f64, Json)> = Vec::new();
        for cl in found {
            let key: Vec<i64> = lua_list(cl.get("box").unwrap_or(&Value::Null))
                .iter()
                .map(|v| as_f64(v).unwrap_or(0.0) as i64)
                .collect();
            if !seen.insert(key) {
                continue;
            }
            let c = cl.get("center").cloned().unwrap_or(Value::Null);
            let d = dist_f(
                (c.get("x").and_then(as_f64).unwrap_or(0.0), c.get("y").and_then(as_f64).unwrap_or(0.0)),
                (near.0 as f64, near.1 as f64),
            );
            let mut m = cl.as_object().cloned().unwrap_or_default();
            m.insert("dist".into(), json!(d));
            out.push((d, Value::Object(m)));
        }
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        out.into_iter().map(|(_, v)| v).collect()
    }

    fn outer_oil_clusters(&self, near: Tile, resource: &str) -> Result<Vec<Json>> {
        let mut found = Vec::new();
        for k in 0..8 {
            let a = k as f64 * std::f64::consts::PI / 4.0;
            let p = (
                py_round0(near.0 as f64 + OIL_RING * a.cos()),
                py_round0(near.1 as f64 + OIL_RING * a.sin()),
            );
            found.extend(self.sup.clusters(resource, p, 512)?);
        }
        Ok(found)
    }

    /// 流体井簇，按离 near 的直线距离排序。近处没有就在外圈 8 点再扫。
    pub fn oil_clusters(&self, near: Tile, resource: &str) -> Result<Vec<Json>> {
        let mut found = self.sup.clusters(resource, near, 512)?;
        if found.is_empty() {
            found.extend(self.outer_oil_clusters(near, resource)?);
        }
        let mut seen: HashSet<Vec<i64>> = HashSet::new();
        Ok(Self::sort_dedup_clusters(found, near, &mut seen))
    }

    fn well_walls(&self) -> Result<Vec<(i64, i64, i64, i64)>> {
        let mut walls = self.sup.keepout();
        let (_, no_ai) = self.c.zones()?;
        walls.extend(no_ai.iter().map(|b| (b.0.floor() as i64, b.1.floor() as i64, b.2.ceil() as i64, b.3.ceil() as i64)));
        Ok(walls)
    }

    /// 离 near 最近、有能用流体井的 3 片井田里的井（抽油机 3x3 落在禁区里的井不要）。
    pub fn wells(&self, near: Tile, resource: &str) -> Result<Vec<(i64, i64, f64)>> {
        let mut out = self.wells_inner(near, resource)?;
        if out.is_empty() {
            let r = self.c.bridge().call("generate_chunks", json!({"center": {"x": near.0, "y": near.1}, "chunks": GEN_CHUNKS, "surface": self.c.surface()}))?;
            if r.get("missing").filter(|v| truthy(v)).and_then(as_i64).unwrap_or(0) > 0 {
                out = self.wells_inner(near, resource)?;
            }
        }
        Ok(out)
    }

    fn hazard_info(&self, target: Tile, radius: f64) -> (f64, Vec<(f64, f64)>, Vec<Box4>) {
        let clear = self.c.s.read().unwrap().nest_clear as f64;
        let nests = if clear > 0.0 { self.sup.enemy_nests(target, radius + clear + 64.0) } else { vec![] };
        let mut demo = Vec::new();
        if canonical_planet(&self.c.surface()) == "vulcanus" {
            demo = self.c.demolisher_boxes(Some((target.0 as f64, target.1 as f64)), radius + 128.0);
        }
        (clear, nests, demo)
    }

    /// (是否安全, 到最近虫巢的距离)：在毁灭者危险框内或离虫巢不到 clear 都算不安全。
    fn point_safe(x: f64, y: f64, clear: f64, nests: &[(f64, f64)], demo: &[Box4], pad: f64) -> (bool, f64) {
        let in_demo = demo.iter().any(|d| x + pad >= d.0 - 16.0 && x - pad <= d.2 + 16.0 && y + pad >= d.1 - 16.0 && y - pad <= d.3 + 16.0);
        let nd = nests.iter().map(|&(nx, ny)| (x - nx).hypot(y - ny)).fold(f64::INFINITY, f64::min);
        (!in_demo && nd >= clear, nd)
    }

    fn wells_inner(&self, near: Tile, resource: &str) -> Result<Vec<(i64, i64, f64)>> {
        let walls = self.well_walls()?;
        let clear = self.c.s.read().unwrap().nest_clear as f64;
        let max_clusters = if clear > 0.0 { 6 } else { 3 };
        let ok = |x: i64, y: i64| !walls.iter().any(|b| b.0 <= x + 1 && x - 1 < b.2 && b.1 <= y + 1 && y - 1 < b.3);
        let mut out = Vec::new();
        let mut seen: HashSet<Tile> = HashSet::new();
        let mut seen_keys: HashSet<Vec<i64>> = HashSet::new();
        let mut used = 0;
        let mut collect = |clusters: Vec<Json>, used: &mut usize, out: &mut Vec<(i64, i64, f64)>| -> Result<()> {
            for cl in clusters {
                if *used >= max_clusters {
                    break;
                }
                let b: Vec<i64> = lua_list(cl.get("box").unwrap_or(&Value::Null))
                    .iter()
                    .map(|v| as_f64(v).unwrap_or(0.0) as i64)
                    .collect();
                let r = self.c.bridge().call(
                    "resource_entities",
                    json!({"area": [[b[0] - 4, b[1] - 4], [b[2] + 4, b[3] + 4]], "name": resource, "surface": self.c.surface()}),
                )?;
                let mut got = 0;
                for w in lua_list(r.get("entities").unwrap_or(&Value::Null)) {
                    let (x, y) = (
                        w.get("x").and_then(as_f64).unwrap_or(0.0).floor() as i64,
                        w.get("y").and_then(as_f64).unwrap_or(0.0).floor() as i64,
                    );
                    if seen.contains(&(x, y)) || !ok(x, y) {
                        continue;
                    }
                    seen.insert((x, y));
                    out.push((x, y, w.get("amount").and_then(as_f64).unwrap_or(0.0)));
                    got += 1;
                }
                if got > 0 {
                    *used += 1;
                }
            }
            Ok(())
        };
        let inner = Self::sort_dedup_clusters(self.sup.clusters(resource, near, 512)?, near, &mut seen_keys);
        collect(inner, &mut used, &mut out)?;
        // Expand to the outer ring when inner clusters are inside keepout or fewer than
        // max_clusters usable fields exist nearby.
        if used < max_clusters {
            let outer = Self::sort_dedup_clusters(self.outer_oil_clusters(near, resource)?, near, &mut seen_keys);
            collect(outer, &mut used, &mut out)?;
        }
        Ok(out)
    }

    /// 挑流体井放抽油机：[(抽油机, 出口格, 产量)], 总产量。安全井优先、离口近优先。
    pub fn pick_pumpjacks(&self, target: Tile, need: f64, avoid: &TS, fluid: &str, resource: &str) -> Result<(Vec<(Entity, Tile, f64)>, f64)> {
        self.pick_wells(target, need, avoid, fluid, resource, None, &[], &[])
    }

    /// New wells in a plan-owned zone never fall back to an unsafe deposit.
    pub(crate) fn pick_leased_crude_wells(&self, target: Tile, need: f64, lease: crate::core::BoxI) -> Result<(Vec<(Entity, Tile, f64)>, f64)> {
        self.pick_wells(target, need, &TS::default(), CRUDE, CRUDE, Some(lease), &[], &[])
    }


    /// Deterministic nearest safe freshwater source for one plan-owned site.
    /// Terrain is already generated; never acquire a separate lease or claim
    /// a shared pump through this construction job.
    pub(crate) fn pick_leased_water(
        &self, targets: &[Tile], need: f64, lease: crate::core::BoxI, mode: &str,
    ) -> Result<(Entity, Tile)> {
        if targets.is_empty() || !need.is_finite() || !(0.0 < need && need <= PUMP_WATER)
            || !self.is_offshore_fluid(WATER)
        {
            return Err(supply_err("unsupported local freshwater demand"));
        }
        let around = |axis: usize, low: bool| {
            let mut values: Vec<_> = targets.iter().map(|p| if axis == 0 { p.0 } else { p.1 }).collect();
            values.sort_unstable();
            if values[values.len() - 1] - values[0] > 188 {
                let middle = values[values.len() / 2];
                if low { middle - 94 } else { middle + 95 }
            } else if low {
                values[values.len() - 1] - 94
            } else {
                values[0] + 95
            }
        };
        let (x0,y0,x1,y1) = (lease.x0.max(around(0,true)),lease.y0.max(around(1,true)),
                             lease.x1.min(around(0,false)),lease.y1.min(around(1,false)));
        if x0 >= x1 || y0 >= y1 { return Err(supply_err("water terminals exceed local window")); }
        let grid = self.c.scan_grid(x0-1,y0-1,x1+1,y1+1)?;
        let blocked = grid.blocked_tiles(self.c.s_margin(),None);
        let forbid = self.sup.forbidden_tiles((x0,y0,x1,y1),true,false,true)?;
        let target = ((x0 + x1) / 2, (y0 + y1) / 2);
        let (clear,nests,demo) = self.hazard_info(target,256.0);
        let mut sites = Vec::new();
        for y in y0..y1 {
            for x in x0..x1 {
                let t = (x,y);
                let free = |p: Tile| lease.contains_tile(p) && x0 <= p.0 && p.0 < x1 && y0 <= p.1 && p.1 < y1
                    && is_free_ch(grid.at(p)) && !blocked.contains(&p) && !forbid.contains(&p);
                if !free(t) || !Self::point_safe(x as f64,y as f64,clear,&nests,&demo,1.5).0 {
                    continue;
                }
                for d in [N,E,S,W] {
                    let outlet = add(t,opposite(d),1);
                    if !free(outlet) || !offshore_intake_tiles(t, d)
                        .iter().all(|p| lease.contains_tile(*p) && !forbid.contains(p) && matches!(grid.at(*p), b'~' | b'W'))
                    {
                        continue;
                    }
                    let distance = |p: Tile| (p.0-outlet.0).abs()+(p.1-outlet.1).abs();
                    if targets.iter().any(|&p| distance(p) < 3) { continue; }
                    let cost = targets.iter().map(|&p| distance(p)).sum::<i64>();
                    let key = (cost,y,x,d);
                    sites.push((key,outlet));
                }
            }
        }
        sites.sort_unstable_by_key(|(key, _)| *key);
        let data = self.data();
        let surface = self.c.surface();
        for ((_,y,x,d),outlet) in sites.into_iter().take(64) {
            let pump = make(&data,"offshore-pump",x,y,d)?.role(&fluid_role(WATER));
            let check = self.c.bridge().call("check_placement", json!({
                "surface":surface, "mode":mode, "entities":self.c.to_specs(std::slice::from_ref(&pump)),
            }))?;
            let verdict = &check["preflight"];
            if verdict["ok"].as_u64().unwrap_or(0) + verdict["clearable"].as_u64().unwrap_or(0) == 1
                && verdict["conflict"] == 0 && verdict["exists"] == 0
                && verdict["player_block"] == 0 && verdict["self_block"] == 0
            {
                return Ok((pump,outlet));
            }
        }
        Err(supply_err("领地内没有通过实机预检的独立取水点"))
    }

    fn pick_wells(
        &self,
        target: Tile,
        need: f64,
        avoid: &TS,
        fluid: &str,
        resource: &str,
        lease: Option<crate::core::BoxI>,
        skip_wells: &[Tile],
        skip_clusters: &[Tile],
    ) -> Result<(Vec<(Entity, Tile, f64)>, f64)> {
        let data = self.data();
        let mut ws = self.wells(target, resource)?;
        if !skip_wells.is_empty() || !skip_clusters.is_empty() {
            ws.retain(|&(x, y, _)| {
                !skip_wells.contains(&(x, y))
                    && !skip_clusters
                        .iter()
                        .any(|&(cx, cy)| (x - cx).abs() <= 48 && (y - cy).abs() <= 48)
            });
        }
        if let Some(b) = lease {
            // Leave a two-tile edge for the selected rotated outlet.
            ws.retain(|&(x,y,_)| b.contains_tile((x-2,y-2)) && b.contains_tile((x+2,y+2)));
        }
        if ws.is_empty() {
            return Err(supply_err(format!("{} 格内没有能放抽油机的 {} 井（禁区外）", OIL_RING as i64 + 512, resource)));
        }
        let tf = (target.0 as f64, target.1 as f64);
        let is_aquilo = canonical_planet(&self.c.surface()) == "aquilo";
        let module_boxes = if is_aquilo { self.module_boxes() } else { Vec::new() };
        let max_d = ws.iter().map(|w| dist_f((w.0 as f64, w.1 as f64), tf)).fold(f64::NEG_INFINITY, f64::max);
        let (clear, nests, demo) = self.hazard_info(target, 256f64.max(max_d));
        let mut safe: Vec<(i64, i64, f64)> = Vec::new();
        let mut unsafe_: Vec<(f64, (i64, i64, f64))> = Vec::new();
        for w in &ws {
            let (okh, nd) = Self::point_safe(w.0 as f64, w.1 as f64, clear, &nests, &demo, 1.5);
            if okh {
                safe.push(*w);
            } else {
                unsafe_.push((nd, *w));
            }
        }
        let wd = |w: &(i64, i64, f64)| dist_f((w.0 as f64, w.1 as f64), tf);
        safe.sort_by(|a, b| wd(a).total_cmp(&wd(b)));
        unsafe_.sort_by(|a, b| (-a.0).total_cmp(&-b.0).then(wd(&a.1).total_cmp(&wd(&b.1))));
        let mut taken: HashSet<Tile> = HashSet::new();
        let mut outs: HashSet<Tile> = HashSet::new();
        let mut chosen: Vec<(Entity, Tile, f64)> = Vec::new();
        let mut total = 0.0;
        let try_batch = |batch: &[(i64, i64, f64)], taken: &mut HashSet<Tile>, outs: &mut HashSet<Tile>, chosen: &mut Vec<(Entity, Tile, f64)>, total: &mut f64| -> Result<()> {
            if batch.is_empty() || *total >= need - 1e-9 {
                return Ok(());
            }
            let sub = &batch[..batch.len().min(40)];
            for group in group_wells_by_proximity(sub, 64) {
                if *total >= need - 1e-9 {
                    break;
                }
                let xs: Vec<i64> = group.iter().map(|w| w.0).collect();
                let ys: Vec<i64> = group.iter().map(|w| w.1).collect();
                let bx = (xs.iter().min().unwrap() - 6, ys.iter().min().unwrap() - 6, xs.iter().max().unwrap() + 7, ys.iter().max().unwrap() + 7);
                let g = self.scan_grid_aquilo(bx.0, bx.1, bx.2, bx.3, false)?;
                let mut bad = g.blocked_tiles(self.c.s_margin(), None);
                bad.extend(self.sup.forbidden_tiles(bx, true, false, true)?);
                bad.extend(avoid.iter().copied());
                for w in &group {
                    let (cx, cy) = (w.0, w.1);
                    let foot: Vec<Tile> = (-1..=1).flat_map(|dx| (-1..=1).map(move |dy| (cx + dx, cy + dy))).collect();
                    if foot.iter().any(|t| taken.contains(t) || outs.contains(t) || bad.contains(t)) {
                        continue;
                    }
                    let mut best: Option<(f64, i64, Tile)> = None;
                    for d in [0, 4, 8, 12] {
                        let (ox, oy) = rot((1, -2), d);
                        let o = (cx + ox, cy + oy);
                        if bad.contains(&o)
                            || taken.contains(&o)
                            || outs.contains(&o)
                            || foot.contains(&o)
                            || Self::pumpjack_outlet_in_modules(o, &module_boxes, is_aquilo)
                        {
                            continue;
                        }
                        let score = dist_i(o, target);
                        if best.map(|b| score < b.0).unwrap_or(true) {
                            best = Some((score, d, o));
                        }
                    }
                    let Some((_, d, o)) = best else { continue };
                    let y = 2f64.max(WELL_RATE * w.2 / WELL_FULL);
                    chosen.push((make(&data, "pumpjack", cx - 1, cy - 1, d)?.role(&fluid_role(fluid)), o, y));
                    taken.extend(foot);
                    outs.insert(o);
                    *total += y;
                    if *total >= need - 1e-9 {
                        break;
                    }
                }
            }
            Ok(())
        };
        try_batch(&safe, &mut taken, &mut outs, &mut chosen, &mut total)?;
        if lease.is_none() && total < need - 1e-9 && !unsafe_.is_empty() {
            let b: Vec<(i64, i64, f64)> = unsafe_.iter().map(|x| x.1).collect();
            try_batch(&b, &mut taken, &mut outs, &mut chosen, &mut total)?;
        }
        if chosen.is_empty() {
            return Err(supply_err(format!("{} 井上放不下抽油机（地形或建筑挡着）", resource)));
        }
        Ok((chosen, total))
    }

    // ---- 近海流体 ----

    fn shores_in_radius(&self, target: Tile, fluid: &str, radius: i64) -> Result<(Vec<Json>, Vec<Json>)> {
        let pos = |sh: &Json| (sh["pos"]["x"].as_f64().unwrap_or(0.0), sh["pos"]["y"].as_f64().unwrap_or(0.0));
        let limit = if radius <= 64 { 40 } else { 64 };
        let shores: Vec<Json> = if fluid == WATER {
            let raw = self.c.bridge().call("scan_water", json!({"center": {"x": target.0, "y": target.1}, "radius": radius, "limit": limit, "surface": self.c.surface()}))?;
            lua_list(raw.get("shores").unwrap_or(&Value::Null)).to_vec()
        } else {
            let raw = self.c.bridge().call("scan_fluid_shores", json!({"center": {"x": target.0, "y": target.1}, "radius": radius, "limit": limit, "fluid": fluid, "surface": self.c.surface()}))?;
            lua_list(raw.get("shores").unwrap_or(&Value::Null)).iter().filter(|sh| match sh.get("fluid") {
                None | Some(Value::Null) => true,
                Some(f) => f.as_str() == Some(fluid),
            }).cloned().collect()
        };
        let near: Vec<Json> = shores.iter().filter(|sh| !self.across_bus(target, pos(sh))).cloned().collect();
        Ok((shores, near))
    }

    /// Baseline single-row offshore intake on every non-Aquilo surface;
    /// Aquilo protects its two-row ocean pump footprint with
    /// `aquilo_offshore_intake_tiles`.
    fn offshore_intake_tiles_for_planet(t: Tile, d: i64, is_aquilo: bool) -> Vec<Tile> {
        if is_aquilo {
            Self::aquilo_offshore_intake_tiles(t, d).to_vec()
        } else {
            offshore_intake_tiles(t, d).to_vec()
        }
    }

    /// Protect offshore pump intake tiles while routing/pole-placement on Aquilo.
    /// Non-Aquilo surfaces keep the baseline `avoid` set unchanged.
    fn pump_avoid_tiles(avoid: &TS, pump: &Entity, allow_ocean: bool, is_aquilo: bool) -> TS {
        let mut out = avoid.clone();
        if is_aquilo {
            if allow_ocean {
                out.extend(Self::aquilo_offshore_intake_tiles(pump.tile(), pump.d));
            } else {
                out.extend(offshore_intake_tiles(pump.tile(), pump.d));
            }
        }
        out
    }

    /// Bus module padded-box exclusion for pumpjack outlets is an Aquilo-only rule.
    fn pumpjack_outlet_in_modules(o: Tile, module_boxes: &[(i64, i64, i64, i64)], is_aquilo: bool) -> bool {
        is_aquilo
            && module_boxes
                .iter()
                .any(|b| b.0 <= o.0 && o.0 < b.2 && b.1 <= o.1 && o.1 < b.3)
    }

    /// Factorio 2.1 `offshore-pump` tile_buildability_rules require water_tile over
    /// `[-1..+1] x [1..2]` in front of the pump center (`front+1` and `front+2`), not
    /// just the first row (`front+1`). Protecting all 6 tiles ensures Aquilo ocean piers
    /// never pave over the second intake row when routing pipes or poles.
    fn aquilo_offshore_intake_tiles(t: Tile, d: i64) -> [Tile; 6] {
        let f1 = add(t, d, 1);
        let f2 = add(t, d, 2);
        let side = if d == N || d == S { E } else { S };
        let oside = opposite(side);
        [
            f1,
            add(f1, side, 1),
            add(f1, oside, 1),
            f2,
            add(f2, side, 1),
            add(f2, oside, 1),
        ]
    }

    fn aquilo_ocean_pump_candidates(
        data: &GameData,
        g: &Grid,
        target: Tile,
        fluid: &str,
        forb: &TS,
        no_ai: &[Box4],
        mod_boxes: &[(i64, i64, i64, i64)],
    ) -> Result<Vec<(Entity, Tile)>> {
        let in_mod = |t: Tile| {
            mod_boxes
                .iter()
                .any(|b| b.0 <= t.0 && t.0 < b.2 && b.1 <= t.1 && t.1 < b.3)
        };
        let buildable = |t: Tile| {
            (g.at(t) == b'I' || is_free_ch(g.at(t)) || g.at(t) == b'M')
                && !forb.contains(&t)
                && !is_tile_in_boxes(t, no_ai)
                && !in_mod(t)
        };
        let mut sites: Vec<((i64, i64, f64), Entity, Tile)> = Vec::new();
        for dy in -30..=30 {
            for dx in -30..=30 {
                let p = (target.0 + dx, target.1 + dy);
                if !buildable(p) {
                    continue;
                }
                for d in [S, N, E, W] {
                    let o = add(p, opposite(d), 1);
                    if !buildable(o) || dist_i(o, target) < 2.0 {
                        continue;
                    }
                    let intake_ok = Self::aquilo_offshore_intake_tiles(p, d).into_iter().all(|it| {
                        g.at(it) == b'I'
                            && !forb.contains(&it)
                            && !is_tile_in_boxes(it, no_ai)
                            && !in_mod(it)
                    });
                    if intake_ok {
                        let away_rank = if dist_i(o, target) < dist_i(p, target) { 0 } else { 1 };
                        let aligned_rank = if ((d == N || d == S) && (o.0 - target.0).abs() <= 2)
                            || ((d == E || d == W) && (o.1 - target.1).abs() <= 2)
                        {
                            0
                        } else {
                            1
                        };
                        sites.push((
                            (away_rank, aligned_rank, dist_i(o, target)),
                            make(data, "offshore-pump", p.0, p.1, d)?.role(&fluid_role(fluid)),
                            o,
                        ));
                    }
                }
            }
        }
        sites.sort_by(|a, b| {
            a.0 .0
                .cmp(&b.0 .0)
                .then_with(|| a.0 .1.cmp(&b.0 .1))
                .then_with(|| a.0 .2.total_cmp(&b.0 .2))
        });
        let mut out = Vec::new();
        let mut used: Vec<Tile> = Vec::new();
        for (_, e, o) in sites {
            if used.iter().any(|u| dist_i(o, *u) < 6.0) {
                continue;
            }
            used.push(o);
            out.push((e, o));
            if out.len() >= WATER_TRIES {
                break;
            }
        }
        Ok(out)
    }

    fn aquilo_ocean_pump_sites(&self, target: Tile, fluid: &str, no_ai: &[Box4]) -> Result<Vec<(Entity, Tile)>> {
        if !self.aquilo_overlay_flags().1 || fluid != "ammoniacal-solution" {
            return Ok(Vec::new());
        }
        let bx = (target.0 - 32, target.1 - 32, target.0 + 33, target.1 + 33);
        let g = self.c.scan_grid(bx.0, bx.1, bx.2, bx.3)?;
        let forb = self.sup.forbidden_tiles(bx, true, false, true)?;
        let mod_boxes = self.module_boxes();
        Self::aquilo_ocean_pump_candidates(&self.data(), &g, target, fluid, &forb, no_ai, &mod_boxes)
    }

    pub fn pump_sites(&self, target: Tile, fluid: &str) -> Result<Vec<(Entity, Tile)>> {
        let data = self.data();
        let (_, no_ai) = self.c.zones()?;
        let (clear, nests, demo) = self.hazard_info(target, 256.0);
        let has_hazards = !nests.is_empty() || !demo.is_empty();
        let sp = |sh: &Json| (sh["pos"]["x"].as_f64().unwrap_or(0.0), sh["pos"]["y"].as_f64().unwrap_or(0.0));
        let maybe_safe = |sh: &Json| -> bool {
            if !has_hazards {
                return true;
            }
            let (sx, sy) = sp(sh);
            let in_demo = demo.iter().any(|d| sx + 12.0 >= d.0 - 16.0 && sx - 12.0 <= d.2 + 16.0 && sy + 12.0 >= d.1 - 16.0 && sy - 12.0 <= d.3 + 16.0);
            if in_demo && demo.iter().any(|d| sx - 12.0 >= d.0 - 16.0 && sx + 12.0 <= d.2 + 16.0 && sy - 12.0 >= d.1 - 16.0 && sy + 12.0 <= d.3 + 16.0) {
                return false;
            }
            let nd = nests.iter().map(|&(nx, ny)| (sx - nx).hypot(sy - ny)).fold(f64::INFINITY, f64::min);
            nd >= clear - 14.0
        };
        let scan_group = |group: &[Json], require_safe: Option<bool>| -> Result<Vec<(Entity, Tile)>> {
            let mut sites: Vec<((f64, f64), Entity, Tile)> = Vec::new();
            let mut picked: Vec<Tile> = Vec::new();
            for sh in group {
                let (fx, fy) = sp(sh);
                let (sx, sy) = (fx.floor() as i64, fy.floor() as i64);
                if picked.iter().any(|q| dist_i((sx, sy), *q) < 12.0) {
                    continue;
                }
                // Stop at 6 shore bins once we already have buildable sites; if earlier bins are
                // blocked (e.g. inside a bus district), keep scanning up to 24 bins.
                if picked.len() >= 24 || (picked.len() >= 6 && !sites.is_empty()) {
                    break;
                }
                picked.push((sx, sy));
                let g = self.scan_grid_aquilo(sx - 12, sy - 12, sx + 13, sy + 13, false)?;
                let forb = self.sup.forbidden_tiles((sx - 12, sy - 12, sx + 13, sy + 13), true, false, true)?;
                for dy in -11..12 {
                    for dx in -11..12 {
                        let p = (sx + dx, sy + dy);
                        if !is_free_ch(g.at(p)) || forb.contains(&p) || is_tile_in_boxes(p, &no_ai) {
                            continue;
                        }
                        let (is_safe, nd) = Self::point_safe(p.0 as f64, p.1 as f64, clear, &nests, &demo, 1.0);
                        if require_safe == Some(true) && !is_safe {
                            continue;
                        }
                        if require_safe == Some(false) && is_safe {
                            continue;
                        }
                        for d in [0, 4, 8, 12] {
                            let o = add(p, opposite(d), 1);
                            if LogisticsContext::pump_ok(&g, p, d) && is_free_ch(g.at(o)) && !forb.contains(&o) {
                                let key = if is_safe { (0.0, dist_i(o, target)) } else { (-nd, dist_i(o, target)) };
                                sites.push((key, make(&data, "offshore-pump", p.0, p.1, d)?.role(&fluid_role(fluid)), o));
                            }
                        }
                    }
                }
            }
            sites.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            let mut out = Vec::new();
            let mut used: Vec<Tile> = Vec::new();
            for (_, e, o) in sites {
                if used.iter().any(|u| dist_i(o, *u) < 16.0) {
                    continue;
                }
                used.push(o);
                out.push((e, o));
                if out.len() >= WATER_TRIES {
                    break;
                }
            }
            Ok(out)
        };
        // Progressive shore scan (64 -> 128 -> 256): keep widening if a tighter radius only finds
        // forbidden/unbuildable shore tiles (e.g. a lake inside the active bus district) instead of
        // failing early without ever checking farther open shorelines.
        let mut last_shores: Vec<Json> = Vec::new();
        let mut last_near: Vec<Json> = Vec::new();
        for radius in [64, 128, 256] {
            let (shores, near) = self.shores_in_radius(target, fluid, radius)?;
            let near_safe: Vec<Json> = near.iter().filter(|s| maybe_safe(s)).cloned().collect();
            let safe_near = scan_group(&near_safe, Some(true))?;
            if !safe_near.is_empty() {
                return Ok(safe_near);
            }
            if radius == 64 {
                let ocean_sites = self.aquilo_ocean_pump_sites(target, fluid, &no_ai)?;
                if !ocean_sites.is_empty() {
                    return Ok(ocean_sites);
                }
            }
            if !shores.is_empty() {
                last_shores = shores;
                last_near = near;
            }
        }
        if last_near.is_empty() {
            let r = self.c.bridge().call("generate_chunks", json!({"center": {"x": target.0, "y": target.1}, "chunks": GEN_CHUNKS, "surface": self.c.surface()}))?;
            if r.get("missing").filter(|v| truthy(v)).and_then(as_i64).unwrap_or(0) > 0 {
                let (s2, n2) = self.shores_in_radius(target, fluid, 256)?;
                let near_safe: Vec<Json> = n2.iter().filter(|s| maybe_safe(s)).cloned().collect();
                let safe_near = scan_group(&near_safe, Some(true))?;
                if !safe_near.is_empty() {
                    return Ok(safe_near);
                }
                if !s2.is_empty() {
                    last_shores = s2;
                    last_near = n2;
                }
            }
        }
        if last_shores.is_empty() {
            return Err(supply_err(format!("附近 256 格内没有 {} 岸线", fluid)));
        }
        let far: Vec<Json> = last_shores.iter().filter(|sh| !last_near.contains(sh)).cloned().collect();
        let far_safe: Vec<Json> = far.iter().filter(|s| maybe_safe(s)).cloned().collect();
        let mut out = scan_group(&far_safe, Some(true))?;
        if has_hazards {
            out.extend(scan_group(&last_near, Some(false))?);
            out.extend(scan_group(&far, Some(false))?);
        }
        if out.is_empty() {
            return Err(supply_err("岸边没有能放抽水机的位置"));
        }
        Ok(out)
    }

    /// a、b 是不是在当前固定边界总线领地的南北两侧，或岸线落在总线主干内部。
    fn across_bus(&self, a: Tile, b: (f64, f64)) -> bool {
        let did = self.c.active_district_id();
        let Some(lease) = self.c.with_snap(|snap| snap.spatial.districts.get(&did).cloned()).flatten() else {
            return false;
        };
        if lease.kind != "bus" {
            return false;
        }
        let bx = lease.bounds;
        let st = self.c.bus_state(None);
        let south = st.as_ref().map(|s| s.geom().slot_y()).unwrap_or(bx.y1) as f64;
        let north = st.as_ref().map(|s| s.geom().north_edge(s.rows())).unwrap_or(bx.y0) as f64;
        let (x0, x1) = ((bx.x0 - 12) as f64, (bx.x1 + 12) as f64);
        let side = |y: f64| if y < north { -1 } else if y >= south { 1 } else { 0 };
        let sa = side(a.1 as f64);
        let sb = side(b.1);
        x0 <= b.0 && b.0 <= x1 && (sa * sb < 0 || (sa != 0 && sb == 0))
    }

    pub fn route_leg(&self, fluid: &str, start: Tile, goals: &HashSet<Tile>, world: &[Entity], planned: &[Entity], avoid: &TS, first: Option<i64>) -> Result<Vec<Entity>> {
        self.route(fluid, start, goals, world, planned, avoid, first)
    }

    // ---- 主流程 ----

    fn family_pipes(&self, root: &SupplyRec, extra: &[Entity]) -> Vec<Tile> {
        self.sup
            .recs
            .values()
            .filter(|r| r.fluid.as_ref().map(|f| f.root == root.id).unwrap_or(false))
            .flat_map(|r| r.entities.iter())
            .chain(extra.iter())
            .filter(|e| e.name == PIPE)
            .map(|e| e.tile())
            .collect()
    }

    fn net_min_dist(&self, root: &SupplyRec, target: Tile) -> Option<f64> {
        let pipes = self.family_pipes(root, &[]);
        let root_tees = root.fluid.as_ref().map(|f| f.tee.as_slice()).unwrap_or(&[]);
        select_tee_goals(&pipes, root_tees, target).1
    }

    fn tee_goals(&self, root: &SupplyRec, target: Tile, extra: &[Entity]) -> HashSet<Tile> {
        let pipes = self.family_pipes(root, extra);
        let root_tees = root.fluid.as_ref().map(|f| f.tee.as_slice()).unwrap_or(&[]);
        select_tee_goals(&pipes, root_tees, target).0
    }

    /// 生产方模块建好后登记它的出口管网：cap 是设计产率，消耗方的分接支线从 at 接入。
    pub fn register_producer(&mut self, rid: &str, fluid: &str, at: Tile, cap: f64) -> Result<()> {
        if self.sup.recs.contains_key(rid) {
            return Ok(());
        }
        self.sup.recs.insert(
            rid.into(),
            SupplyRec { id: rid.into(), items: vec![fluid.into()], target: at, d: 0, entities: vec![], job: None, mines: vec![], feeds: IndexMap::new(), fluid: Some(FluidNet { fluid: fluid.into(), cap, load: 0.0, root: rid.into(), tee: vec![at] }) },
        );
        self.sup.save()
    }

    fn ring(pj: &Entity) -> Vec<Tile> {
        let own: HashSet<Tile> = pj.tiles().collect();
        let mut out: Vec<Tile> = Vec::new();
        for t in pj.tiles() {
            for off in &RING[..4] {
                let q = (t.0 + off.0, t.1 + off.1);
                if !own.contains(&q) && !out.contains(&q) {
                    out.push(q);
                }
            }
        }
        out
    }

    /// Tee pump-threshold ladder: Aquilo uses the wider ladder, all other
    /// surfaces keep the baseline `TEE_FIRSTS`.
    fn tee_firsts(&self) -> &'static [Option<i64>] {
        if canonical_planet(&self.c.surface()) == "aquilo" {
            &AQUILO_TEE_FIRSTS
        } else {
            &TEE_FIRSTS
        }
    }

    fn try_tee_net(
        &self,
        root: &SupplyRec,
        fluid: &str,
        target: Tile,
        rate: f64,
        reserve: f64,
        anchors: &[Tile],
        pole: &str,
        world: &[Entity],
        avoid: &TS,
        allow_expand: bool,
        vent: Option<&str>,
        errs: &mut Vec<String>,
    ) -> Result<Option<(Vec<Entity>, PlanInfo)>> {
        let net = root.fluid.clone().unwrap();
        let mut extra: Vec<Entity> = Vec::new();
        let mut added = 0.0;
        if allow_expand && net.cap - net.load < rate * (1.0 - CAP_SLACK) - CAP_SLACK {
            if vent.is_none() || !root.entities.iter().any(|e| e.name == "pumpjack") {
                errs.push(format!("{} 余量 {:.3}/s 不够（要 {:.3}/s）", root.id, net.cap - net.load, rate));
                return Ok(None);
            }
            let need = (rate + reserve - (net.cap - net.load)) * MARGIN;
            match self.more_pumpjacks(root, need, world, avoid, pole, fluid, vent.unwrap()) {
                Ok((e, a)) => {
                    extra = e;
                    added = a;
                }
                Err(ex) if is_supply_err(&ex) => {
                    errs.push(format!("{} 余量 {:.1}/s 不够，补抽油机失败：{}", root.id, net.cap - net.load, ex));
                    return Ok(None);
                }
                Err(ex) => return Err(ex),
            }
            if net.cap + added - net.load < rate * (1.0 - CAP_SLACK) - CAP_SLACK {
                errs.push(format!("{} 补了 {:.1}/s 仍不够", root.id, added));
                return Ok(None);
            }
        }
        let is_aquilo = canonical_planet(&self.c.surface()) == "aquilo";
        for first in self.tee_firsts().iter().copied() {
            let goals = self.tee_goals(root, target, &extra);
            if goals.is_empty() {
                continue;
            }
            // An existing fluid segment can take a passive branch when
            // the resulting extent fits. Avoid creating an unnecessary
            // electric pump in a dense or reserved part of the bus.
            let route_first = if is_aquilo && fluid == CRUDE && first.is_none() {
                Some(FIRST_TEE)
            } else {
                first
            };
            let cand = match self.route_leg(fluid, target, &goals, world, &extra, avoid, route_first) {
                Ok(c) => c,
                Err(ex) if is_supply_err(&ex) => {
                    errs.push(ex.to_string());
                    continue;
                }
                Err(ex) => return Err(ex),
            };
            let mut ec = extra.clone();
            ec.extend(cand.iter().cloned());
            let long = self.extent_issues(world, &ec);
            if let Some(l) = long.first() {
                errs.push(format!("接 {}：{}", root.id, l));
                continue;
            }
            let mut taken = tiles_of(world);
            taken.extend(tiles_of(&ec));
            let pp = match self.pump_poles(&cand, anchors, pole, &mut taken, avoid) {
                Ok(poles) => poles,
                Err(error) if is_supply_err(&error) => {
                    errs.push(format!("接 {}：{}", root.id, error));
                    continue;
                }
                Err(error) => return Err(error),
            };
            let mut info = PlanInfo {
                source: "tee".into(),
                root: Some(root.id.clone()),
                path: cand.clone(),
                poles: (pp.len() + extra.iter().filter(|e| e.name == pole).count()) as i64,
                ..Default::default()
            };
            if added != 0.0 {
                info.added_cap = Some(added);
                info.pumpjacks = Some(extra.iter().filter(|e| e.name == "pumpjack").count() as i64);
            }
            extra.extend(cand);
            extra.extend(pp);
            return Ok(Some((extra, info)));
        }
        Ok(None)
    }

    fn plan(&self, fluid: &str, target: Tile, rate: f64, reserve: f64, anchors: &[Tile], pole: &str, world: &[Entity], avoid: &TS, allow_expand: bool) -> Result<(Vec<Entity>, PlanInfo)> {
        let data = self.data();
        let mut errs: Vec<String> = Vec::new();
        let vent = self.vent_resource(fluid);
        let has_natural_source = vent.is_some() || self.is_offshore_fluid(fluid);
        let mut ranked_nets: Vec<(f64, SupplyRec)> = self
            .nets(fluid)
            .into_iter()
            .map(|r| {
                let d = self.net_min_dist(&r, target).unwrap_or_else(|| dist_i(r.target, target));
                (d, r)
            })
            .collect();
        ranked_nets.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut fallback_nets: Vec<SupplyRec> = Vec::new();
        for (min_d, root) in ranked_nets {
            match tee_distance_band(min_d, has_natural_source) {
                TeeBand::Primary => {
                    if let Some(hit) = self.try_tee_net(
                        &root, fluid, target, rate, reserve, anchors, pole, world, avoid, allow_expand, vent.as_deref(), &mut errs,
                    )? {
                        return Ok(hit);
                    }
                }
                TeeBand::Fallback => {
                    errs.push(format!("{} 距目标 {:.0} 格，优先就近新开源点", root.id, min_d));
                    fallback_nets.push(root);
                }
                TeeBand::Skip => {
                    errs.push(format!("{} 距目标过远（{:.0} 格），跳过跨厂分接", root.id, min_d));
                }
            }
        }
        let mut natural_err: Option<Error> = None;
        if let Some(vr) = &vent {
            let mut skip_wells: Vec<Tile> = Vec::new();
            let mut skip_clusters: Vec<Tile> = Vec::new();
            let mut last_err: Option<Error> = None;
            let mut picked: Option<(Vec<(Entity, Tile, f64)>, f64, Vec<Entity>)> = None;
            for _ in 0..8 {
                let (pjs, total) = match self.pick_wells(
                    target,
                    (rate + reserve) * MARGIN,
                    avoid,
                    fluid,
                    vr,
                    None,
                    &skip_wells,
                    &skip_clusters,
                ) {
                    Ok(v) => v,
                    Err(e) if is_supply_err(&e) => {
                        last_err.get_or_insert(e);
                        break;
                    }
                    Err(e) => return Err(e),
                };
                let planned_pjs: Vec<Entity> = pjs.iter().map(|p| p.0.clone()).collect();
                let g0: HashSet<Tile> = [pjs[0].1].into_iter().collect();
                match self.route_leg(fluid, target, &g0, world, &planned_pjs, avoid, Some(FIRST_CRUDE)) {
                    Ok(main) => {
                        picked = Some((pjs, total, main));
                        break;
                    }
                    Err(e) if is_supply_err(&e) => {
                        let c = (pjs[0].0.x + 1, pjs[0].0.y + 1);
                        if skip_wells
                            .iter()
                            .any(|&(ox, oy)| (c.0 - ox).abs() <= 32 && (c.1 - oy).abs() <= 32)
                        {
                            skip_clusters.push(c);
                        }
                        skip_wells.push(c);
                        last_err = Some(e);
                    }
                    Err(e) => return Err(e),
                }
            }
            if let Some((pjs, total, main)) = picked {
                let mut planned: Vec<Entity> = pjs.iter().map(|p| p.0.clone()).collect();
                planned.extend(main.iter().cloned());
                let mut branches: Vec<Vec<Entity>> = Vec::new();
                for (_pj, o, _) in pjs.iter().skip(1) {
                    let pipe_tiles: HashSet<Tile> = planned.iter().filter(|e| e.name == PIPE).map(|e| e.tile()).collect();
                    let all_t: HashSet<Tile> = planned.iter().map(|e| e.tile()).collect();
                    let goals: HashSet<Tile> = neighbours(&pipe_tiles).into_iter().filter(|t| !all_t.contains(t)).collect();
                    let branch_first = if canonical_planet(&self.c.surface()) == "aquilo" {
                        Some(FIRST_CRUDE)
                    } else {
                        None
                    };
                    let br = self.route(fluid, *o, &goals, world, &planned, avoid, branch_first)?;
                    planned.extend(br.iter().cloned());
                    branches.push(br);
                }
                let all: Vec<Entity> = world.iter().chain(planned.iter()).cloned().collect();
                let mut taken = tiles_of(&all);
                taken.extend(avoid.iter().copied());
                let mut pj_poles: Vec<Entity> = Vec::new();
                for (pj, _, _) in &pjs {
                    let Some(spot) = Self::ring(pj).into_iter().find(|t| !taken.contains(t) && !avoid.contains(t)) else {
                        return Err(supply_err(format!("抽油机 {} 旁边放不下电线杆", tile_repr(pj.tile()))));
                    };
                    pj_poles.push(make(&data, pole, spot.0, spot.1, N)?.role("power"));
                    taken.insert(spot);
                }
                planned.extend(pj_poles.iter().cloned());
                let mut rev = main.clone();
                rev.reverse();
                let pole_fill = {
                    let pts: Vec<Tile> = rev.iter().chain(branches.iter().flatten()).map(Entity::tile)
                        .chain(pj_poles.iter().map(Entity::tile))
                        .chain(anchors.iter().copied())
                        .collect();
                    if let (Some(x0), Some(x1), Some(y0), Some(y1)) = (
                        pts.iter().map(|t| t.0).min(),
                        pts.iter().map(|t| t.0).max(),
                        pts.iter().map(|t| t.1).min(),
                        pts.iter().map(|t| t.1).max(),
                    ) {
                        self.aquilo_fillable_in_box((x0 - 16, y0 - 16, x1 + 17, y1 + 17), true)?
                    } else {
                        None
                    }
                };
                let mut keepout = if self.aquilo_overlay_flags().0 {
                    aquilo_pole_keepout(&all)
                } else {
                    TS::default()
                };
                if self.aquilo_overlay_flags().0 {
                    if let Some(ht_ports) = self.c.with_snap(|snap| {
                        snap.assets
                            .assets
                            .values()
                            .filter(|a| a.name == "heating-tower" && a.w == 3 && a.h == 3)
                            .flat_map(|a| {
                                let (cx, cy) = (a.x + 1, a.y + 1);
                                [(cx, cy - 2), (cx + 2, cy), (cx, cy + 2), (cx - 2, cy)]
                            })
                            .collect::<Vec<_>>()
                    }) {
                        keepout.extend(ht_ports);
                    }
                }
                let mut pole_taken = taken.clone();
                pole_taken.extend(keepout.iter().copied());
                let mut poles = match self.sup.poles_along_on_fill(&densify(&rev), &[pj_poles[0].tile()], anchors, pole, &pole_taken, pole_fill.as_ref()) {
                    Ok(ps) => ps,
                    Err(e) if is_supply_err(&e) && !keepout.is_empty() => {
                        self.sup.poles_along_on_fill(&densify(&rev), &[pj_poles[0].tile()], anchors, pole, &taken, pole_fill.as_ref())?
                    }
                    Err(e) => return Err(e),
                };
                taken.extend(poles.iter().map(|e| e.tile()));
                pole_taken.extend(poles.iter().map(|e| e.tile()));
                for (k, br) in branches.iter().enumerate() {
                    let mut near: Vec<Tile> = anchors.to_vec();
                    near.extend(poles.iter().chain(pj_poles[..k + 1].iter()).map(|e| e.tile()));
                    let ps = match self.sup.poles_along_on_fill(&densify(br), &[pj_poles[k + 1].tile()], &near, pole, &pole_taken, pole_fill.as_ref()) {
                        Ok(ps) => ps,
                        Err(e) if is_supply_err(&e) && !keepout.is_empty() => {
                            self.sup.poles_along_on_fill(&densify(br), &[pj_poles[k + 1].tile()], &near, pole, &taken, pole_fill.as_ref())?
                        }
                        Err(e) => return Err(e),
                    };
                    taken.extend(ps.iter().map(|e| e.tile()));
                    pole_taken.extend(ps.iter().map(|e| e.tile()));
                    poles.extend(ps);
                }
                let mut anc: Vec<Tile> = anchors.to_vec();
                anc.extend(poles.iter().chain(pj_poles.iter()).map(|e| e.tile()));
                let pp = self.pump_poles_on_fill(&main, &anc, pole, &mut taken, avoid, pole_fill.as_ref())?;
                let n_poles = (poles.len() + pj_poles.len() + pp.len()) as i64;
                planned.extend(poles);
                planned.extend(pp);
                let info = PlanInfo {
                    source: if fluid == CRUDE { "oil".into() } else { format!("vent:{}", fluid) },
                    cap: Some(total),
                    pumpjacks: Some(pjs.len() as i64),
                    path: main,
                    poles: n_poles,
                    ..Default::default()
                };
                return Ok((planned, info));
            }
            natural_err = last_err;
        }
        if self.is_offshore_fluid(fluid) {
            let mut last = String::new();
            let allow_ocean = self.aquilo_overlay_flags().1;
            let is_aquilo = canonical_planet(&self.c.surface()) == "aquilo";
            match self.pump_sites(target, fluid) {
                Ok(sites) => {
                    for (pump, o) in sites {
                        let goals: HashSet<Tile> = [o].into_iter().collect();
                        let pump_avoid = Self::pump_avoid_tiles(avoid, &pump, allow_ocean, is_aquilo);
                        for first in [None, Some(FIRST_WATER)] {
                            let res: Result<(Vec<Entity>, Vec<Entity>)> = (|| {
                                let path = self.route_leg(fluid, target, &goals, world, std::slice::from_ref(&pump), &pump_avoid, first)?;
                                let mut combined = vec![pump.clone()];
                                combined.extend(path.iter().cloned());
                                if let Some(issue) = self.extent_issues(world, &combined).into_iter().next() {
                                    return Err(supply_err(issue));
                                }
                                let mut taken = tiles_of(world);
                                taken.extend(tiles_of(&combined));
                                let pp = self.pump_poles(&path, anchors, pole, &mut taken, &pump_avoid)?;
                                Ok((path, pp))
                            })();
                            match res {
                                Ok((path, pp)) => {
                                    let mut out = vec![pump];
                                    out.extend(path.iter().cloned());
                                    let np = pp.len() as i64;
                                    out.extend(pp);
                                    return Ok((out, PlanInfo { source: if fluid == WATER { "water".into() } else { format!("offshore:{}", fluid) }, cap: Some(PUMP_WATER), path, poles: np, ..Default::default() }));
                                }
                                Err(ex) if is_supply_err(&ex) => last = ex.to_string(),
                                Err(ex) => return Err(ex),
                            }
                        }
                    }
                    let tail = if errs.is_empty() { String::new() } else { format!("；{}", errs.join("；")) };
                    natural_err = Some(supply_err(format!("几处 {} 岸边都铺不过来：{}{}", fluid, last, tail)));
                }
                Err(ex) if is_supply_err(&ex) => natural_err = Some(ex),
                Err(ex) => return Err(ex),
            }
        }
        for root in &fallback_nets {
            if let Some(hit) = self.try_tee_net(
                root, fluid, target, rate, reserve, anchors, pole, world, avoid, allow_expand, vent.as_deref(), &mut errs,
            )? {
                return Ok(hit);
            }
        }
        if let Some(err) = natural_err {
            return Err(err);
        }
        Err(supply_err(format!("{} 没有能分接的管网（{}）：先建对应流体生产模块", fluid, if errs.is_empty() { "还没有建它的生产方".to_string() } else { errs.join("；") })))
    }

    /// 流体根网余量不够：在它的抽油机附近的井再放抽油机，各拉支线接回这张网。
    fn more_pumpjacks(&self, root: &SupplyRec, need: f64, world: &[Entity], avoid: &TS, pole: &str, fluid: &str, resource: &str) -> Result<(Vec<Entity>, f64)> {
        let data = self.data();
        let fam: Vec<&SupplyRec> = self.sup.recs.values().filter(|r| r.fluid.as_ref().map(|f| f.root == root.id).unwrap_or(false)).collect();
        let pjs: Vec<&Entity> = fam.iter().flat_map(|r| r.entities.iter()).filter(|e| e.name == "pumpjack").collect();
        let cx = pjs.iter().map(|e| e.x as f64).sum::<f64>() / pjs.len() as f64 + 1.0;
        let cy = pjs.iter().map(|e| e.y as f64).sum::<f64>() / pjs.len() as f64 + 1.0;
        let mut av = avoid.clone();
        av.extend(tiles_of(world));
        let (chosen, total) = self.pick_pumpjacks((py_round0(cx), py_round0(cy)), need, &av, fluid, resource)?;
        let mut planned: Vec<Entity> = Vec::new();
        let mut branches: Vec<Vec<Entity>> = Vec::new();
        for (pj, o, _) in &chosen {
            planned.push(pj.clone());
            let goals = self.tee_goals(root, *o, &planned);
            let branch_first = if canonical_planet(&self.c.surface()) == "aquilo" {
                Some(FIRST_CRUDE)
            } else {
                None
            };
            let br = self.route(fluid, *o, &goals, world, &planned, avoid, branch_first)?;
            planned.extend(br.iter().cloned());
            branches.push(br);
        }
        let all: Vec<Entity> = world.iter().chain(planned.iter()).cloned().collect();
        let mut taken = tiles_of(&all);
        taken.extend(avoid.iter().copied());
        let mut near: Vec<Tile> = fam.iter().flat_map(|r| r.entities.iter()).filter(|e| data.poles.contains_key(&e.name)).map(|e| e.tile()).collect();
        let mut poles: Vec<Entity> = Vec::new();
        for ((pj, _, _), br) in chosen.iter().zip(branches.iter()) {
            let Some(spot) = Self::ring(pj).into_iter().find(|t| !taken.contains(t) && !avoid.contains(t)) else {
                return Err(supply_err(format!("抽油机 {} 旁边放不下电线杆", tile_repr(pj.tile()))));
            };
            let pe = make(&data, pole, spot.0, spot.1, N)?.role("power");
            taken.insert(spot);
            let pts: Vec<Tile> = br.iter().map(Entity::tile).chain(near.iter().copied()).chain([spot]).collect();
            let pole_fill = if let (Some(x0), Some(x1), Some(y0), Some(y1)) = (
                pts.iter().map(|t| t.0).min(),
                pts.iter().map(|t| t.0).max(),
                pts.iter().map(|t| t.1).min(),
                pts.iter().map(|t| t.1).max(),
            ) {
                self.aquilo_fillable_in_box((x0 - 16, y0 - 16, x1 + 17, y1 + 17), true)?
            } else {
                None
            };
            let mut keepout = if self.aquilo_overlay_flags().0 {
                aquilo_pole_keepout(&all)
            } else {
                TS::default()
            };
            if self.aquilo_overlay_flags().0 {
                if let Some(ht_ports) = self.c.with_snap(|snap| {
                    snap.assets
                        .assets
                        .values()
                        .filter(|a| a.name == "heating-tower" && a.w == 3 && a.h == 3)
                        .flat_map(|a| {
                            let (cx, cy) = (a.x + 1, a.y + 1);
                            [(cx, cy - 2), (cx + 2, cy), (cx, cy + 2), (cx - 2, cy)]
                        })
                        .collect::<Vec<_>>()
                }) {
                    keepout.extend(ht_ports);
                }
            }
            let mut pole_taken = taken.clone();
            pole_taken.extend(keepout.iter().copied());
            let ps = match self.sup.poles_along_on_fill(&densify(br), &[spot], &near, pole, &pole_taken, pole_fill.as_ref()) {
                Ok(ps) => ps,
                Err(e) if is_supply_err(&e) && !keepout.is_empty() => {
                    self.sup.poles_along_on_fill(&densify(br), &[spot], &near, pole, &taken, pole_fill.as_ref())?
                }
                Err(e) => return Err(e),
            };
            taken.extend(ps.iter().map(|e| e.tile()));
            near.push(spot);
            near.extend(ps.iter().map(|e| e.tile()));
            poles.push(pe);
            poles.extend(ps);
        }
        planned.extend(poles);
        Ok((planned, total))
    }

    /// 管线上每台泵旁边一根杆子，再沿管线往产线方向放杆子直到接上已有的杆子。
    pub fn pump_poles(&self, path: &[Entity], anchors: &[Tile], pole: &str, taken: &mut TS, avoid: &TS) -> Result<Vec<Entity>> {
        self.pump_poles_on_fill(path, anchors, pole, taken, avoid, None)
    }

    pub(crate) fn pump_poles_on_fill(
        &self, path: &[Entity], anchors: &[Tile], pole: &str, taken: &mut TS,
        avoid: &TS, fillable: Option<&TS>,
    ) -> Result<Vec<Entity>> {
        let data = self.data();
        let mut out = Vec::new();
        let mut near: Vec<Tile> = anchors.to_vec();
        let auto_fill = if fillable.is_none() && self.aquilo_overlay_flags().0 && path.iter().any(|p| p.name == PUMP) {
            let pts: Vec<Tile> = path.iter().map(Entity::tile).chain(anchors.iter().copied()).collect();
            if let (Some(x0), Some(x1), Some(y0), Some(y1)) = (
                pts.iter().map(|t| t.0).min(),
                pts.iter().map(|t| t.0).max(),
                pts.iter().map(|t| t.1).min(),
                pts.iter().map(|t| t.1).max(),
            ) {
                self.aquilo_fillable_in_box((x0 - 16, y0 - 16, x1 + 17, y1 + 17), true)?
            } else {
                None
            }
        } else {
            None
        };
        let eff_fill = fillable.or(auto_fill.as_ref());
        let tech = self.c.tech();
        let mut pole_tiers: Vec<String> = Vec::new();
        if data.poles.contains_key(pole) {
            pole_tiers.push(pole.to_string());
        }
        for cand in ["medium-electric-pole", "substation"] {
            if !pole_tiers.iter().any(|p| p == cand)
                && data.poles.contains_key(cand)
                && tech.entity_enabled(cand, &data)
            {
                pole_tiers.push(cand.to_string());
            }
        }
        let max_scan_r = pole_tiers
            .iter()
            .filter_map(|name| data.poles.get(name))
            .map(|spec| spec.supply_distance.ceil() as i64)
            .max()
            .unwrap_or(2);
        let default_small_spec = data.poles.get("small-electric-pole");
        for (i, p) in path.iter().enumerate() {
            if p.name != PUMP {
                continue;
            }
            if let Some(small) = default_small_spec {
                if near.iter().any(|&a| pole_covers_entity(a, small, p)) {
                    continue;
                }
            }
            let mut dp = densify(&path[..i + 1]);
            dp.reverse();
            let box_ = self.scan_grid_aquilo(
                p.x - max_scan_r,
                p.y - max_scan_r,
                p.x + p.w + max_scan_r,
                p.y + p.h + max_scan_r,
                true,
            )?;
            let blocked = box_.blocked_tiles(self.c.s_margin(), eff_fill);
            let mut reason = format!("泵 {} 旁边放不下电线杆", tile_repr(p.tile()));
            let mut choice: Option<(String, Tile, Vec<Entity>)> = None;
            'tier_loop: for cand_pole in &pole_tiers {
                let Some(spec) = data.poles.get(cand_pole) else {
                    continue;
                };
                let (pw, ph) = spec.size;
                let r = spec.supply_distance.ceil() as i64;
                let mut candidates: Vec<(i64, Tile)> = Vec::new();
                for py in (p.y - r)..=(p.y + p.h + r - ph) {
                    for px in (p.x - r)..=(p.x + p.w + r - pw) {
                        let spot = (px, py);
                        if !pole_covers_entity(spot, spec, p) {
                            continue;
                        }
                        let clear = (0..pw).all(|dx| {
                            (0..ph).all(|dy| {
                                let t = (px + dx, py + dy);
                                !taken.contains(&t) && !avoid.contains(&t) && !blocked.contains(&t)
                            })
                        });
                        if !clear {
                            continue;
                        }
                        let dx = if px + pw <= p.x {
                            p.x - (px + pw) + 1
                        } else if px >= p.x + p.w {
                            px - (p.x + p.w) + 1
                        } else {
                            0
                        };
                        let dy = if py + ph <= p.y {
                            p.y - (py + ph) + 1
                        } else if py >= p.y + p.h {
                            py - (p.y + p.h) + 1
                        } else {
                            0
                        };
                        candidates.push((dx.max(dy), spot));
                    }
                }
                candidates.sort_by_key(|&(ring_dist, tile)| {
                    let uses_fill = eff_fill.is_some_and(|fill| {
                        (0..pw).any(|dx| (0..ph).any(|dy| fill.contains(&(tile.0 + dx, tile.1 + dy))))
                    });
                    (uses_fill, ring_dist, tile.1, tile.0)
                });
                let relay_pole = if pw == 1 && ph == 1 { cand_pole.as_str() } else { pole };
                for (_, spot) in candidates {
                    let mut pole_taken = taken.clone();
                    pole_taken.extend(avoid.iter().copied());
                    for dx in 0..pw {
                        for dy in 0..ph {
                            pole_taken.insert((spot.0 + dx, spot.1 + dy));
                        }
                    }
                    let result = self.sup.poles_along_on_fill(&dp, &[spot], &near, relay_pole, &pole_taken, eff_fill);
                    match result {
                        Ok(extensions) => {
                            choice = Some((cand_pole.clone(), spot, extensions));
                            break 'tier_loop;
                        }
                        Err(error) if is_supply_err(&error) => reason = error.to_string(),
                        Err(error) => return Err(error),
                    }
                }
            }
            let (chosen_pole, spot, extensions) = choice.ok_or_else(|| supply_err(reason))?;
            let placed = make(&data, &chosen_pole, spot.0, spot.1, N)?.role("power");
            for t in placed.tiles() {
                taken.insert(t);
            }
            out.push(placed);
            taken.extend(extensions.iter().map(|e| e.tile()));
            near.push(spot);
            near.extend(extensions.iter().map(|e| e.tile()));
            out.extend(extensions);
        }
        Ok(out)
    }

    pub fn supply(&mut self, sid: &str, fluid: &str, target: Tile, rate: f64, anchors: &[Tile], mode: &str, pole: &str, reserve: f64, attempts: usize, extra_world: &[Entity], allow_expand: bool) -> Result<Json> {
        if let Some(record) = self.sup.recs.get(sid) {
            return Ok(json!({"ok": true, "id": sid, "job":record.job, "skipped": "已建过"}));
        }
        self.deadline = Some(Instant::now() + Duration::from_secs(PIPE_PLAN_TIME_LIMIT_S));
        let mut avoid = TS::default();
        let mut last = String::new();
        for attempt in 0..attempts {
            let mut world = self.world_entities();
            world.extend(extra_world.iter().cloned());
            let (planned, info) = match self.plan(fluid, target, rate, reserve, anchors, pole, &world, &avoid, allow_expand) {
                Ok(v) => v,
                Err(ex) if is_supply_err(&ex) => return Ok(json!({"ok": false, "id": sid, "reason": ex.to_string(), "attempt": attempt + 1})),
                Err(ex) => return Err(ex),
            };
            let before: HashSet<(String, Option<Tile>)> = self.check_fluid_net(&world, true).issues.iter().map(|i| (i.kind.clone(), i.at)).collect();
            let all: Vec<Entity> = world.iter().chain(planned.iter()).cloned().collect();
            let after = self.check_fluid_net(&all, true);
            let new: Vec<String> = after.issues.iter().filter(|i| !before.contains(&(i.kind.clone(), i.at))).map(|i| i.detail.clone()).collect();
            if !new.is_empty() {
                let l: Vec<String> = new.iter().take(3).map(|s| py_str_repr(s)).collect();
                return Ok(json!({"ok": false, "id": sid, "reason": format!("管线流体检查不过：[{}]", l.join(", "))}));
            }
            let specs = self.c.to_specs(&planned);
            let mut pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()}))?;
            let mut conflicts: Vec<Json> = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
            let mut pf = pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0);
            if (!conflicts.is_empty() || pf != 0)
                && self.ensure_aquilo_ground(&planned, mode, &format!("fluid:{sid}"), &conflicts, pf, &pre)?
            {
                pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()}))?;
                conflicts = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
                pf = pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0);
            }
            if conflicts.is_empty() && pf == 0 {
                let sub = self.c.bridge().call("build", json!({"entities": specs, "mode": mode, "label": format!("fluid:{}", sid), "atomic": true, "surface": self.c.surface()}))?;
                if !sub.get("accepted").map(truthy).unwrap_or(false) {
                    return Ok(json!({"ok": false, "id": sid, "reason": format!("游戏拒绝施工：{}", sub.get("reason").map(py_repr).unwrap_or_else(|| "None".into()))}));
                }
                let cap = host_capability(&self.c, Some(mode), None);
                let job = sub.get("job").and_then(as_i64);
                if !cap.requires_walkable_corridor {
                    if let Some(j) = job {
                        self.c.wait_job(j, 30.0)?;
                    }
                }
                let net = if info.source == "tee" {
                    let rid = info.root.clone().unwrap();
                    let root = self.sup.recs.get_mut(&rid).unwrap();
                    let f = root.fluid.as_mut().unwrap();
                    f.load += rate;
                    f.cap += info.added_cap.unwrap_or(0.0);
                    FluidNet { fluid: fluid.into(), cap: 0.0, load: rate, root: rid, tee: vec![] }
                } else {
                    FluidNet { fluid: fluid.into(), cap: info.cap.unwrap_or(0.0), load: rate, root: sid.into(), tee: vec![] }
                };
                self.sup.recs.insert(sid.into(), SupplyRec { id: sid.into(), items: vec![fluid.into()], target, d: 0, entities: planned.clone(), job, mines: vec![], feeds: IndexMap::new(), fluid: Some(net) });
                let cor_ents: Vec<Entity> = planned.iter().filter(|e| e.name == PIPE || e.name == PTG || e.name == PUMP).cloned().collect();
                let mut recs = Map::new();
                for (k, v) in &self.sup.recs {
                    recs.insert(k.clone(), serde_json::to_value(v).unwrap_or(Value::Null));
                }
                let mut ddu = IndexMap::new();
                ddu.insert(self.sup.store_key(), Value::Object(recs));
                self.c.commit_logistics_artifacts(CommitArgs {
                    description: format!("fluid_supply:{}", sid),
                    corridor_id: Some(format!("cor:pipe:{}", sid)),
                    corridor_kind: Some("pipe_trunk".into()),
                    corridor_entities: cor_ents,
                    port_kind: Some("fluid".into()),
                    port_resources: vec![fluid.into()],
                    port_target: Some(target),
                    connector_id: format!("cor:pipe:{}", sid),
                    built_entities: planned.clone(),
                    module_id: sid.into(),
                    district_data_updates: ddu,
                    ..Default::default()
                })?;
                let path = &info.path;
                let cnt = |n: &str, v: &[Entity]| v.iter().filter(|e| e.name == n).count();
                let mut res = json!({
                    "ok": true, "id": sid, "job": sub.get("job").cloned().unwrap_or(Value::Null), "source": info.source,
                    "entities": planned.len(), "pipes": cnt(PIPE, path), "ptg": cnt(PTG, path), "pumps": cnt(PUMP, &planned),
                    "power_kw": PUMPJACK_KW * cnt("pumpjack", &planned) as f64 + PUMP_KW * cnt(PUMP, &planned) as f64,
                    "missing": sub.get("missing").filter(|v| truthy(v)).cloned().unwrap_or(Value::Null),
                });
                if let Some(r) = &info.root {
                    res["root"] = json!(r);
                }
                if let Some(c) = info.cap {
                    res["cap"] = json!(py_round(c, 2));
                }
                if let Some(p) = info.pumpjacks {
                    res["pumpjacks"] = json!(p);
                }
                res["poles"] = json!(info.poles);
                if let Some(a) = info.added_cap {
                    res["added_cap"] = json!(py_round(a, 2));
                }
                return Ok(res);
            }
            for cf in &conflicts {
                if let (Some(fx), Some(fy)) = (cf.get("x").and_then(as_f64), cf.get("y").and_then(as_f64)) {
                    let (cx, cy) = (fx.floor() as i64, fy.floor() as i64);
                    for dx in -1..=1 {
                        for dy in -1..=1 {
                            avoid.insert((cx + dx, cy + dy));
                        }
                    }
                }
            }
            let parts: Vec<String> = conflicts
                .iter()
                .take(3)
                .map(|c| {
                    let what = c.get("what").filter(|v| truthy(v)).or(c.get("name")).cloned().unwrap_or(Value::Null);
                    py_tuple_repr(&[what, c.get("x").cloned().unwrap_or(Value::Null), c.get("y").cloned().unwrap_or(Value::Null), c.get("reason").cloned().unwrap_or(Value::Null)])
                })
                .collect();
            last = format!("冲突 {} 处，例 [{}]", conflicts.len(), parts.join(", "));
        }
        Ok(json!({"ok": false, "id": sid, "reason": format!("连续 {} 次预检都有冲突：{}", attempts, last)}))
    }

    /// 将额外产口（如低温科技包回流的 fluoroketone-hot）并入已建成的同种流体根管网，并累加其可用产能与负载。
    pub fn attach_producer(
        &mut self,
        sid: &str,
        root_id: &str,
        fluid: &str,
        producer_at: Tile,
        added_cap: f64,
        extra_load: f64,
        anchors: &[Tile],
        mode: &str,
        pole: &str,
        attempts: usize,
        extra_world: &[Entity],
    ) -> Result<Json> {
        if let Some(record) = self.sup.recs.get(sid) {
            return Ok(json!({"ok": true, "id": sid, "job": record.job, "skipped": "已建过"}));
        }
        let Some(root) = self.sup.recs.get(root_id).cloned() else {
            return Ok(json!({"ok": false, "id": sid, "reason": format!("找不到可并入的流体根网 {root_id}")}));
        };
        let mut avoid = TS::default();
        let mut last = String::new();
        for attempt in 0..attempts {
            let mut world = self.world_entities();
            world.extend(extra_world.iter().cloned());
            let goals = self.tee_goals(&root, producer_at, &[]);
            if goals.is_empty() {
                return Ok(json!({"ok": false, "id": sid, "reason": format!("{root_id} 没有可并入的管段")}));
            }
            let path = match self.route_leg(fluid, producer_at, &goals, &world, &[], &avoid, None) {
                Ok(p) => p,
                Err(ex) if is_supply_err(&ex) => {
                    return Ok(json!({"ok": false, "id": sid, "reason": ex.to_string(), "attempt": attempt + 1}));
                }
                Err(ex) => return Err(ex),
            };
            let mut taken = tiles_of(&world);
            taken.extend(tiles_of(&path));
            let pp = match self.pump_poles(&path, anchors, pole, &mut taken, &avoid) {
                Ok(poles) => poles,
                Err(ex) if is_supply_err(&ex) => {
                    return Ok(json!({"ok": false, "id": sid, "reason": ex.to_string(), "attempt": attempt + 1}));
                }
                Err(ex) => return Err(ex),
            };
            let mut planned = path.clone();
            planned.extend(pp);
            let before: HashSet<(String, Option<Tile>)> = self.check_fluid_net(&world, true).issues.iter().map(|i| (i.kind.clone(), i.at)).collect();
            let all: Vec<Entity> = world.iter().chain(planned.iter()).cloned().collect();
            let after = self.check_fluid_net(&all, true);
            let new: Vec<String> = after.issues.iter().filter(|i| !before.contains(&(i.kind.clone(), i.at))).map(|i| i.detail.clone()).collect();
            if !new.is_empty() {
                let l: Vec<String> = new.iter().take(3).map(|s| py_str_repr(s)).collect();
                return Ok(json!({"ok": false, "id": sid, "reason": format!("回流支线流体检查不过：[{}]", l.join(", "))}));
            }
            let specs = self.c.to_specs(&planned);
            let mut pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()}))?;
            let mut conflicts: Vec<Json> = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
            let mut pf = pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0);
            if (!conflicts.is_empty() || pf != 0)
                && self.ensure_aquilo_ground(&planned, mode, &format!("fluid:{sid}"), &conflicts, pf, &pre)?
            {
                pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()}))?;
                conflicts = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
                pf = pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0);
            }
            if conflicts.is_empty() && pf == 0 {
                let sub = self.c.bridge().call("build", json!({"entities": specs, "mode": mode, "label": format!("fluid:{}", sid), "atomic": true, "surface": self.c.surface()}))?;
                if !sub.get("accepted").map(truthy).unwrap_or(false) {
                    return Ok(json!({"ok": false, "id": sid, "reason": format!("游戏拒绝施工：{}", sub.get("reason").map(py_repr).unwrap_or_else(|| "None".into()))}));
                }
                let cap = host_capability(&self.c, Some(mode), None);
                let job = sub.get("job").and_then(as_i64);
                if !cap.requires_walkable_corridor {
                    if let Some(j) = job {
                        self.c.wait_job(j, 30.0)?;
                    }
                }
                if let Some(root_mut) = self.sup.recs.get_mut(root_id).and_then(|r| r.fluid.as_mut()) {
                    root_mut.cap += added_cap;
                    root_mut.load += extra_load;
                    if !root_mut.tee.contains(&producer_at) {
                        root_mut.tee.push(producer_at);
                    }
                }
                let net = FluidNet { fluid: fluid.into(), cap: 0.0, load: extra_load, root: root_id.into(), tee: vec![producer_at] };
                self.sup.recs.insert(sid.into(), SupplyRec { id: sid.into(), items: vec![fluid.into()], target: producer_at, d: 0, entities: planned.clone(), job, mines: vec![], feeds: IndexMap::new(), fluid: Some(net) });
                let cor_ents: Vec<Entity> = planned.iter().filter(|e| e.name == PIPE || e.name == PTG || e.name == PUMP).cloned().collect();
                let mut recs = Map::new();
                for (k, v) in &self.sup.recs {
                    recs.insert(k.clone(), serde_json::to_value(v).unwrap_or(Value::Null));
                }
                let mut ddu = IndexMap::new();
                ddu.insert(self.sup.store_key(), Value::Object(recs));
                self.c.commit_logistics_artifacts(CommitArgs {
                    description: format!("fluid_return:{}", sid),
                    corridor_id: Some(format!("cor:pipe:{}", sid)),
                    corridor_kind: Some("pipe_trunk".into()),
                    corridor_entities: cor_ents,
                    port_kind: Some("fluid".into()),
                    port_resources: vec![fluid.into()],
                    port_target: Some(producer_at),
                    connector_id: format!("cor:pipe:{}", sid),
                    built_entities: planned.clone(),
                    module_id: sid.into(),
                    district_data_updates: ddu,
                    ..Default::default()
                })?;
                return Ok(json!({
                    "ok": true, "id": sid, "job": sub.get("job").cloned().unwrap_or(Value::Null),
                    "source": "return_tee", "root": root_id, "added_cap": py_round(added_cap, 3),
                    "entities": planned.len(),
                }));
            }
            for cf in &conflicts {
                if let (Some(fx), Some(fy)) = (cf.get("x").and_then(as_f64), cf.get("y").and_then(as_f64)) {
                    let (cx, cy) = (fx.floor() as i64, fy.floor() as i64);
                    for dx in -1..=1 {
                        for dy in -1..=1 {
                            avoid.insert((cx + dx, cy + dy));
                        }
                    }
                }
            }
            let parts: Vec<String> = conflicts
                .iter()
                .take(3)
                .map(|c| {
                    let what = c.get("what").filter(|v| truthy(v)).or(c.get("name")).cloned().unwrap_or(Value::Null);
                    py_tuple_repr(&[what, c.get("x").cloned().unwrap_or(Value::Null), c.get("y").cloned().unwrap_or(Value::Null), c.get("reason").cloned().unwrap_or(Value::Null)])
                })
                .collect();
            last = format!("冲突 {} 处，例 [{}]", conflicts.len(), parts.join(", "));
        }
        Ok(json!({"ok": false, "id": sid, "reason": format!("回流支线连续 {} 次预检都有冲突：{}", attempts, last)}))
    }

    /// 读取未接通流体 ExternalPort 并铺设管线连通。
    pub fn connect_unconnected_ports(&mut self, district_id: Option<&str>, fluid: Option<&str>, mode: Option<&str>, pole: Option<&str>) -> Result<Json> {
        let did = district_id.map(String::from).unwrap_or_else(|| self.c.active_district_id());
        if did != self.c.active_district_id() {
            let sc = self.c.with_district(&did);
            let mut ssup = Supplier::new(sc.clone())?;
            let mut sfl = FluidSupplier::new(sc, &mut ssup);
            return sfl.connect_unconnected_ports(Some(&did), fluid, mode, pole);
        }
        let data = self.data();
        let cap = host_capability(&self.c, mode, None);
        let eff_mode = cap.build_mode.clone();
        let ports = self.c.get_unconnected_ports(Some(&did), Some("fluid"), Some("in"), fluid);
        let use_pole = pole.map(String::from).unwrap_or_else(|| self.c.tech().best("pole", &data, None));
        let anchors = self.c.bus_poles(Some(&did));
        let mut connected = Vec::new();
        for port in ports {
            let sid = format!("port:{}", port.port_id);
            let rate = if port.rate != 0.0 { port.rate } else { 10.0 };
            let res = self.supply(&sid, &port.resource, port.tile, rate, &anchors, &eff_mode, &use_pole, 0.0, 3, &[], true)?;
            let mut o = Map::new();
            o.insert("port_id".into(), json!(port.port_id));
            if let Some(m) = res.as_object() {
                for (k, v) in m {
                    o.insert(k.clone(), v.clone());
                }
            }
            connected.push(Value::Object(o));
        }
        let ok = connected.iter().all(|r| r.get("ok").map(truthy).unwrap_or(false));
        Ok(json!({"ok": ok, "district_id": did, "connected": connected}))
    }
}

pub type FluidLogistics<'a> = FluidSupplier<'a>;

/// On Aquilo, reserve aligned thermal crossing gate columns/rows (`x % 24 == 0` / `y % 24 == 0`)
/// and 1-tile corridors sandwiched between parallel pipes so electric poles placed along pipelines
/// never seal off a surface pipe from heat-pipe reachability.
fn aquilo_pole_keepout(entities: &[Entity]) -> TS {
    let mut pipes: HashSet<Tile> = HashSet::new();
    let mut keepout = TS::default();
    for e in entities {
        if matches!(e.name.as_str(), PIPE | PTG) {
            pipes.insert(e.tile());
        } else if e.name == "heating-tower" && e.w == 3 && e.h == 3 {
            // Keep the 4 edge-center heat-pipe ports around every heating-tower pole-free
            // so pipeline power poles never seal off a tower's thermal exits on Aquilo.
            let (cx, cy) = (e.x + 1, e.y + 1);
            for pt in [(cx, cy - 2), (cx + 2, cy), (cx, cy + 2), (cx - 2, cy)] {
                keepout.insert(pt);
            }
        }
    }
    for &(px, py) in &pipes {
        for dx in -1..=1 {
            for dy in -1..=1 {
                let t = (px + dx, py + dy);
                if pipes.contains(&t) {
                    continue;
                }
                let on_gate = t.0.rem_euclid(24) == 0 || t.1.rem_euclid(24) == 0;
                let pinched_ns = pipes.contains(&(t.0, t.1 - 1)) && pipes.contains(&(t.0, t.1 + 1));
                let pinched_ew = pipes.contains(&(t.0 - 1, t.1)) && pipes.contains(&(t.0 + 1, t.1));
                if on_gate || pinched_ns || pinched_ew {
                    keepout.insert(t);
                }
            }
        }
    }
    keepout
}

#[allow(dead_code)]
fn _unused(_: (f64, &str, &dyn Fn(Error) -> String)) {
    let _ = as_str_lossy;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TeeBand {
    Primary,
    Fallback,
    Skip,
}

pub(crate) fn tee_distance_band(min_dist: f64, has_natural_source: bool) -> TeeBand {
    if !has_natural_source || min_dist <= MAX_NATURAL_TEE_DIST {
        TeeBand::Primary
    } else if min_dist <= MAX_FALLBACK_TEE_DIST {
        TeeBand::Fallback
    } else {
        TeeBand::Skip
    }
}

pub(crate) fn select_tee_goals(pipes: &[Tile], root_tees: &[Tile], target: Tile) -> (HashSet<Tile>, Option<f64>) {
    let mut sorted_pipes: Vec<(f64, Tile)> = pipes.iter().map(|&t| (dist_i(t, target), t)).collect();
    sorted_pipes.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let min_pipe = sorted_pipes.first().map(|(d, _)| *d);
    let min_tee = root_tees
        .iter()
        .map(|&t| dist_i(t, target))
        .min_by(|a, b| a.total_cmp(b));
    let Some(nearest) = (match (min_pipe, min_tee) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }) else {
        return (HashSet::new(), None);
    };
    let cutoff = nearest + TEE_GOAL_WINDOW;
    let first: HashSet<Tile> = sorted_pipes
        .iter()
        .enumerate()
        .take(TEE_GOALS)
        .filter(|(idx, (d, _))| *idx < MIN_TEE_PIPES || *d <= cutoff)
        .map(|(_, (_, t))| *t)
        .collect();
    let mut out = neighbours(&first);
    for &t in root_tees {
        if sorted_pipes.is_empty() || dist_i(t, target) <= cutoff {
            out.insert(t);
        }
    }
    let all: HashSet<Tile> = pipes.iter().copied().collect();
    out.retain(|t| !all.contains(t));
    (out, Some(nearest))
}

fn pole_covers_entity(spot: Tile, pole: &crate::rules::gamedata::Pole, entity: &Entity) -> bool {
    let (pw, ph) = pole.size;
    let cx = spot.0 as f64 + pw as f64 / 2.0;
    let cy = spot.1 as f64 + ph as f64 / 2.0;
    let sd = pole.supply_distance;
    cx - sd < (entity.x + entity.w) as f64 - 0.25
        && cx + sd > entity.x as f64 + 0.25
        && cy - sd < (entity.y + entity.h) as f64 - 0.25
        && cy + sd > entity.y as f64 + 0.25
}

fn group_wells_by_proximity(wells: &[(i64, i64, f64)], max_span: i64) -> Vec<Vec<(i64, i64, f64)>> {
    let mut groups: Vec<Vec<(i64, i64, f64)>> = Vec::new();
    for &w in wells {
        if let Some(group) = groups
            .iter_mut()
            .find(|g| (w.0 - g[0].0).abs().max((w.1 - g[0].1).abs()) <= max_span)
        {
            group.push(w);
        } else {
            groups.push(vec![w]);
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logistics::base::pump_tile_ok;

    #[test]
    fn aquilo_grid_rewrite_unblocks_meltable_shore_while_preserving_ammoniacal_ocean_intake() {
        let mut grid = Grid::new(0, 0, 5, 4);
        grid.put_chunk(0, 0, &[
            json!("IIIII"),
            json!("MMMMM"),
            json!("MMMMM"),
            json!("MMXMM"),
        ]);
        // Before rewrite: meltable shore is rejected by pump_tile_ok.
        assert!(!pump_tile_ok(&grid, (2, 1), N));

        // Rewrite meltable ('M') only: offshore pump fits on (2,1) facing North into 'I',
        // outlet (2,2) is free, while cliff 'X' stays blocked.
        let mut shore = grid.clone();
        FluidSupplier::rewrite_aquilo_grid(&mut shore, true, false, false);
        assert!(pump_tile_ok(&shore, (2, 1), N));
        assert!(is_free_ch(shore.at((2, 2))));
        assert_eq!(shore.at((2, 0)), b'I');
        assert_eq!(shore.at((2, 3)), b'X');

        // Rewrite both 'M' and 'I' (cross-channel pipe fallback): ocean becomes routable,
        // hard obstacle 'X' remains blocked.
        let mut cross = grid;
        FluidSupplier::rewrite_aquilo_grid(&mut cross, true, true, false);
        assert!(is_free_ch(cross.at((2, 0))));
        assert!(is_free_ch(cross.at((2, 1))));
        assert!(!is_free_ch(cross.at((2, 3))));

        // Nauvis/Gleba landfill fallback rewrites '~' and 'W' to '.', leaving 'X' blocked.
        let mut lake = Grid::new(0, 0, 4, 1);
        lake.put_chunk(0, 0, &[json!("~WX.")]);
        FluidSupplier::rewrite_aquilo_grid(&mut lake, false, false, true);
        assert!(is_free_ch(lake.at((0, 0))));
        assert!(is_free_ch(lake.at((1, 0))));
        assert!(!is_free_ch(lake.at((2, 0))));
    }

    #[test]
    fn vent_resource_maps_all_aquilo_vents() {
        assert_eq!(vent_resource_of("crude-oil"), Some("crude-oil"));
        assert_eq!(vent_resource_of("lithium-brine"), Some("lithium-brine"));
        assert_eq!(vent_resource_of("fluorine"), Some("fluorine-vent"));
        assert_eq!(vent_resource_of("ammonia"), None);
    }

    #[test]
    fn port_exit_rays_open_recessed_aquilo_fluid_ports_for_start_and_goal() {
        use crate::geometry::bus_layout::ModuleRec;
        use crate::geometry::templates::base::Port;

        let m_out = ModuleRec {
            id: "p1:s1-ice".into(),
            name: "cryo:ammoniacal-solution-separation".into(),
            kind: "sa_cryo".into(),
            x: -10,
            y: 8,
            width: 13,
            height: 19, // heat-pipes extend south to y=26, padded box y1=28
            entities: vec![],
            ports: vec![Port::new("out", "ammonia", vec!["ammonia".into()], -1, 23, S, 22.5).external()],
            external: vec!["ammonia".into()],
            warnings: vec![],
            info: Default::default(),
        };
        let m_in = ModuleRec {
            id: "p1:s4-lithium".into(),
            name: "cryo:lithium".into(),
            kind: "sa_cryo".into(),
            x: 32,
            y: 8,
            width: 14,
            height: 21, // heat-pipes extend south to y=28, padded box y1=30
            entities: vec![],
            ports: vec![Port::new("in", "ammonia", vec!["ammonia".into()], 42, 25, N, 0.53).external()],
            external: vec!["ammonia".into()],
            warnings: vec![],
            info: Default::default(),
        };
        let ends: HashSet<Tile> = [(-1, 24), (42, 26)].into_iter().collect();
        let rays = FluidSupplier::port_exit_rays(&[m_out, m_in], &ends, "ammonia");
        for y in 24..=28 {
            assert!(rays.contains(&(-1, y)), "missing outlet ray tile (-1, {y})");
        }
        assert!(!rays.contains(&(-1, 29)));
        for y in 26..=30 {
            assert!(rays.contains(&(42, y)), "missing inlet ray tile (42, {y})");
        }
        assert!(!rays.contains(&(42, 31)));
        assert!(!rays.contains(&(0, 24)), "neighboring heat-pipe column must not be opened");
    }

    #[test]
    fn aquilo_pole_keepout_preserves_thermal_gates_and_inter_pipe_corridors() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut ents = Vec::new();
        // Two parallel pipes at y=28 and y=30, with an aligned x=48 gate in y=28.
        for x in 46..=56 {
            if x != 48 {
                ents.push(make(&data, if x == 47 || x == 49 { PTG } else { PIPE }, x, 28, N).unwrap());
            }
            ents.push(make(&data, PIPE, x, 30, N).unwrap());
        }
        ents.push(make(&data, "heating-tower", 0, 21, N).unwrap());
        let keepout = aquilo_pole_keepout(&ents);
        assert!(keepout.contains(&(48, 28)), "x=48 thermal gate tile must stay pole-free");
        assert!(keepout.contains(&(48, 27)), "north approach to x=48 gate must stay pole-free");
        assert!(keepout.contains(&(48, 29)), "south approach to x=48 gate must stay pole-free");
        assert!(keepout.contains(&(53, 29)), "1-tile corridor between parallel pipes must stay pole-free");
        assert!(!keepout.contains(&(53, 31)), "open outer side away from gates stays available for poles");
        assert!(keepout.contains(&(1, 20)), "heating-tower north heat-pipe port must stay pole-free");
        assert!(keepout.contains(&(3, 22)), "heating-tower east heat-pipe port must stay pole-free");
    }

    #[test]
    fn pole_hops_obeys_avoid_tiles_when_merged_into_taken() {
        // When check_placement flags a pole on a cliff (-1020, 654), FluidSupplier::supply adds
        // its 3x3 neighborhood to `avoid`; merging `avoid` into `taken` forces pole_hops to step
        // clear on retry instead of repeating the same cliff conflict 3 times.
        let mut bad = TS::default();
        for dx in -1..=1 {
            for dy in -1..=1 {
                bad.insert((-1020 + dx, 654 + dy));
            }
        }
        let hops = Supplier::pole_hops((-1020, 660), &[(-1020, 648)], &bad, 7.5, (-1030, 640, -1010, 670), 4000)
            .expect("should route pole chain around avoided cliff tiles");
        assert!(!hops.is_empty());
        assert!(hops.iter().all(|t| !bad.contains(t)), "hops hit avoided cliff tile: {hops:?}");
    }

    #[test]
    fn pole_covers_entity_matches_small_and_medium_pole_supply_radii() {
        let data = crate::rules::gamedata::bundled_space_age();
        let small = &data.poles["small-electric-pole"];
        let medium = &data.poles["medium-electric-pole"];
        let pump = make(&data, PUMP, 2693, -248, N).unwrap();
        // Ring-2 tile powers a pump via small-electric-pole (supply_distance=2.5).
        assert!(pole_covers_entity((2691, -248), small, &pump));
        assert!(!pole_covers_entity((2690, -248), small, &pump));
        // Ring-3 tile powers a pump via medium-electric-pole (supply_distance=3.5).
        assert!(pole_covers_entity((2690, -248), medium, &pump));
        assert!(!pole_covers_entity((2689, -248), medium, &pump));
    }

    #[test]
    fn select_tee_goals_windows_multi_branch_pipe_net_near_target() {
        // Multi-branch crude-oil network spanning x=654..2195 (1,541 tiles) with root tee at (654,-231).
        let mut pipes = Vec::new();
        for x in (654..=2194).step_by(20) {
            pipes.push((x, -231));
        }
        pipes.push((2195, -231));
        pipes.push((654, -686));
        let root_tees = vec![(654, -231)];
        let target = (2240, -231);
        let (goals, nearest) = select_tee_goals(&pipes, &root_tees, target);
        let nearest = nearest.expect("should report closest pipe distance");
        assert!((nearest - 45.0).abs() < 1e-6, "expected nearest=45, got {nearest}");
        let min_x = goals.iter().map(|t| t.0).min().unwrap();
        assert!(
            min_x >= 2000,
            "tee goals must stay tightly windowed near the target instead of spanning back to x=654 (min_x={min_x})"
        );
        assert!(!goals.contains(&(654, -231)), "distant root tee must not blow up bounding box");
        assert!(!goals.contains(&(654, -685)), "distant southern oilfield pipes must be excluded");
        assert!(goals.contains(&(2196, -231)), "nearest pipe neighbor must be included");
    }

    #[test]
    fn natural_source_tee_band_prefers_local_wells_over_cross_map_tees() {
        assert_eq!(tee_distance_band(368.0, true), TeeBand::Primary);
        assert_eq!(tee_distance_band(480.0, true), TeeBand::Primary);
        assert_eq!(tee_distance_band(600.0, true), TeeBand::Fallback);
        assert_eq!(tee_distance_band(1141.0, true), TeeBand::Skip);
        // Manufactured fluids without a natural source keep Primary regardless of distance.
        assert_eq!(tee_distance_band(1141.0, false), TeeBand::Primary);
    }

    #[test]
    fn group_wells_by_proximity_keeps_distant_oil_fields_in_separate_scan_boxes() {
        let wells = vec![
            (3503, -605, 300_000.0),
            (3515, -612, 280_000.0),
            (4250, -180, 320_000.0),
            (3509, -598, 250_000.0),
            (4262, -172, 310_000.0),
        ];
        let groups = group_wells_by_proximity(&wells, 64);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].len(), 3);
        assert_eq!(groups[1].len(), 2);
        assert_eq!(groups[0][0].0, 3503);
        assert_eq!(groups[1][0].0, 4250);
    }

    #[test]
    fn aquilo_ocean_pump_candidates_places_pier_on_ammoniacal_ocean_preserving_intake() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut g = Grid::new(150, 15, 190, 45);
        g.cells.fill(b'I');
        for y in 15..=25 {
            for x in 155..=175 {
                let idx = ((y - g.y0) as usize) * g.w + (x - g.x0) as usize;
                g.cells[idx] = b'A';
            }
        }
        let target = (167, 24);
        let mod_boxes = vec![(155, 15, 176, 26)];
        let forb: TS = [(167, 24), (167, 25)].into_iter().collect();
        let sites = FluidSupplier::aquilo_ocean_pump_candidates(
            &data,
            &g,
            target,
            "ammoniacal-solution",
            &forb,
            &[],
            &mod_boxes,
        )
        .unwrap();
        assert!(!sites.is_empty(), "should find ocean pier pump site south of Aquilo module");
        let (pump, outlet) = &sites[0];
        assert_eq!(pump.name, "offshore-pump");
        assert!(outlet.1 >= 26, "outlet must clear module box: {outlet:?}");
        for it in FluidSupplier::aquilo_offshore_intake_tiles(pump.tile(), pump.d) {
            assert_eq!(g.at(it), b'I', "intake tile {it:?} must stay ammoniacal-ocean");
        }
        assert!(
            dist_i(*outlet, target) < dist_i(pump.tile(), target),
            "ocean pier should orient pump away from target: outlet={outlet:?}, pump={:?}",
            pump.tile()
        );
    }

    #[test]
    fn aquilo_pipe_halo_keepout_blocks_solar_crack_and_pad_edge_preserving_endpoints() {
        // Two 3x3 solar panels at y=29..32 and y=33..36 leave an unheatable 1-tile crack at y=32.
        let boxes = vec![(-44, 29, 3, 3), (-44, 33, 3, 3), (-6, 24, 8, 8)];
        let ends = HashSet::from([(-42, 32)]);
        let mut blocked = TS::default();
        FluidSupplier::add_aquilo_pipe_halo_keepout(&boxes, (-50, 20, 10, 40), &ends, None, &mut blocked);
        assert!(blocked.contains(&(-43, 32)), "1-tile crack between solar rows must be blocked");
        assert!(blocked.contains(&(-4, 32)), "1-tile landing-pad apron must be blocked");
        assert!(!blocked.contains(&(-42, 32)), "explicit route endpoint must stay exempt");
        assert!(!blocked.contains(&(-43, 37)), "tiles outside halo must stay open");
    }

    #[test]
    fn tee_firsts_and_crude_branches_match_baseline_without_pump_expansion() {
        // Baseline tee attempts: passive branch, FIRST_TEE pump threshold, then 12.
        assert_eq!(TEE_FIRSTS, [None, Some(FIRST_TEE), Some(12)]);
        assert_eq!(AQUILO_TEE_FIRSTS, [None, Some(FIRST_TEE), Some(12), Some(4), Some(2)]);
        let data = crate::rules::gamedata::bundled_space_age();
        let mut path = Vec::new();
        for x in 0..180 {
            path.push(make(&data, PIPE, x, 5, N).unwrap());
        }
        let router = PipeRouter::new(
            &data,
            CRUDE,
            (0, 0, 190, 12),
            TS::default(),
            TS::default(),
            &[],
            HashMap::new(),
        );
        // Baseline passive branch route (`first = None`) must not insert pumps on crude oil.
        let passive = router.with_pumps(&path, None, PUMP_SPAN).unwrap();
        assert_eq!(passive.len(), path.len());
        assert!(passive.iter().all(|e| e.name == PIPE));
        // Control: explicitly allowing a pump inserts one on the same 180-tile run.
        let pumped = router.with_pumps(&path, Some(FIRST_CRUDE), PUMP_SPAN).unwrap();
        assert!(pumped.iter().any(|e| e.name == PUMP));
    }

    #[test]
    fn offshore_intake_selection_uses_baseline_rule_off_aquilo() {
        for d in [N, E, S, W] {
            let non_aquilo = FluidSupplier::offshore_intake_tiles_for_planet((10, 10), d, false);
            assert_eq!(non_aquilo, crate::logistics::base::offshore_intake_tiles((10, 10), d).to_vec());
            assert_eq!(non_aquilo.len(), 3, "non-Aquilo keeps the baseline single front row");
            let aquilo = FluidSupplier::offshore_intake_tiles_for_planet((10, 10), d, true);
            assert_eq!(aquilo, FluidSupplier::aquilo_offshore_intake_tiles((10, 10), d).to_vec());
            assert_eq!(aquilo.len(), 6, "Aquilo protects both intake rows");
        }
    }

    #[test]
    fn offshore_pump_avoid_is_scoped_to_aquilo() {
        let data = crate::rules::gamedata::bundled_space_age();
        let pump = make(&data, "offshore-pump", 10, 10, N).unwrap();
        let avoid: TS = [(50, 50)].into_iter().collect();
        let non_aquilo = FluidSupplier::pump_avoid_tiles(&avoid, &pump, false, false);
        assert_eq!(non_aquilo, avoid, "non-Aquilo offshore pump routes keep baseline avoid set");
        let aquilo_ocean = FluidSupplier::pump_avoid_tiles(&avoid, &pump, true, true);
        for t in FluidSupplier::aquilo_offshore_intake_tiles(pump.tile(), pump.d) {
            assert!(aquilo_ocean.contains(&t), "Aquilo ocean pump must avoid its 6-tile intake");
        }
        let aquilo_coast = FluidSupplier::pump_avoid_tiles(&avoid, &pump, false, true);
        for t in crate::logistics::base::offshore_intake_tiles(pump.tile(), pump.d) {
            assert!(aquilo_coast.contains(&t), "Aquilo coast pump keeps baseline 3-tile intake avoidance");
        }
    }

    #[test]
    fn pumpjack_outlet_module_box_blocking_is_scoped_to_aquilo() {
        let boxes = vec![(100, 100, 120, 120)];
        let inside = (105, 105);
        let outside = (130, 130);
        assert!(!FluidSupplier::pumpjack_outlet_in_modules(inside, &boxes, false));
        assert!(FluidSupplier::pumpjack_outlet_in_modules(inside, &boxes, true));
        assert!(!FluidSupplier::pumpjack_outlet_in_modules(outside, &boxes, true));
    }

    #[test]
    fn long_pipe_routes_1000_tile_synthetic_map_with_lakes_and_cliffs() {
        use crate::geometry::routers::pipe_router::seg_len;
        let data = crate::rules::gamedata::bundled_space_age();
        let start = (40, 500);
        let goal = (950, 500);
        let mut blocked = FxSet::default();
        // Two large lakes force a winding land path ~1,000 tiles long.
        for x in 350..=470 {
            for y in 0..=620 {
                blocked.insert((x, y));
            }
        }
        for x in 560..=650 {
            for y in 300..=999 {
                blocked.insert((x, y));
            }
        }
        // Cliff walls with narrow breaks between them.
        for k in 0..=90 {
            blocked.insert((180 + k, 420 + k / 3));
            blocked.insert((760 + k, 360 + k / 4));
        }
        blocked.remove(&start);
        blocked.remove(&goal);
        assert!(!blocked.contains(&start) && !blocked.contains(&goal));
        let mut router = PipeRouter::new(
            &data,
            "sulfuric-acid",
            (0, 0, 999, 999),
            blocked.clone(),
            FxSet::default(),
            &[],
            HashMap::new(),
        );
        let goals = HashSet::from([goal]);
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(30);
        let path = route_long_pipe(
            &mut router,
            start,
            &goals,
            None,
            deadline,
            "sulfuric-acid",
            LONG_PIPE_CORRIDOR,
            Some(E),
            false,
        )
        .expect("two-level long pipe route should succeed on synthetic terrain");
        assert!(t0.elapsed() < Duration::from_secs(15), "synthetic route must stay fast");
        assert_eq!(path.first().unwrap().tile(), start);
        assert_eq!(path.last().unwrap().tile(), goal);
        for e in &path {
            assert!(!blocked.contains(&e.tile()), "pipe/pump tile {:?} entered blocked terrain", e.tile());
        }
        let cum = seg_len(&path);
        let total = *cum.last().unwrap();
        assert!(total > 1000, "winding route expected over 1,000 tiles, got {total}");
        let pump_pos: Vec<i64> = path
            .iter()
            .enumerate()
            .filter(|(_, e)| e.name == PUMP)
            .map(|(i, _)| cum[i])
            .collect();
        assert!(!pump_pos.is_empty(), "long line must contain pumps");
        let mut prev = 0i64;
        for &p in &pump_pos {
            assert!(p - prev <= 300, "pump gap {} exceeds 300 tile extent limit", p - prev);
            prev = p;
        }
        assert!(total - prev <= 300, "tail pump gap {} exceeds 300 tile extent limit", total - prev);

        // Blocked endpoint fails fast with an explicit reason.
        let mut ring = blocked.clone();
        for dx in -1..=1 {
            for dy in -1..=1 {
                if (dx, dy) != (0, 0) {
                    ring.insert((goal.0 + dx, goal.1 + dy));
                }
            }
        }
        let mut blocked_router = PipeRouter::new(
            &data,
            "sulfuric-acid",
            (0, 0, 999, 999),
            ring,
            FxSet::default(),
            &[],
            HashMap::new(),
        );
        let err = route_long_pipe(
            &mut blocked_router,
            start,
            &goals,
            None,
            Instant::now() + Duration::from_secs(10),
            "sulfuric-acid",
            LONG_PIPE_CORRIDOR,
            Some(E),
            false,
        )
        .expect_err("walled-in goal must fail");
        let msg = err.to_string();
        assert!(msg.contains("长管线") && msg.contains("寻路失败"), "clear failure reason expected, got {msg}");
    }
}
