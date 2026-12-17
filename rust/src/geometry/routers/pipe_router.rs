//! 管道寻路：普通管道 + 地下管道（一对两端坐标最多差 10）的加权 A*。

use super::belt_router::{FxMap, FxSet};
use crate::core::utils::{Error, Result};
use crate::geometry::templates::base::{add, dirv, make, opposite, Entity, Tile, E, N, S, W};
use crate::geometry::templates::fluids::{fluid_role, ptg_pairs, PIPE, PTG, PTG_REACH, PUMP};
use crate::rules::gamedata::GameData;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};

pub const PIPE_COST: f64 = 1.0;
pub const PTG_COST: f64 = 2.6;
/// Aquilo heat-aware routing: a surface pipe costs 1 kW plus the heat-pipe
/// corridor that must run beside it; each pipe-to-ground end costs 150 kW.
pub const AQUILO_SURFACE_COST: f64 = 2.0;
pub const AQUILO_PTG_COST: f64 = 150.0;
pub const STEP_COST: f64 = 0.02;
pub const WEIGHT: f64 = 1.4;
pub const CELL: i64 = 8;
pub const UNREACHED: i64 = 100000;
pub const PER_TILE: f64 = (2.0 * PTG_COST + PIPE_COST) / (2.0 * PTG_REACH as f64 + 2.0);
/// Hard cap on A* state table entries per search so an unroutable wide box stays <120 MB RAM.
pub const MAX_STATES: usize = 600_000;

pub fn pipe_err(msg: String) -> Error {
    Error::Named("PipeRouteError".into(), msg)
}

type Key = (Tile, i64);

#[derive(Clone, Copy)]
struct Item {
    f: f64,
    g: f64,
    tie: u64,
    k: Key,
}
impl PartialEq for Item {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Item {}
impl PartialOrd for Item {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Item {
    fn cmp(&self, o: &Self) -> Ordering {
        o.f.total_cmp(&self.f).then_with(|| o.tie.cmp(&self.tie))
    }
}

pub struct PipeRouter<'a> {
    pub data: &'a GameData,
    pub fluid: String,
    pub bounds: (i64, i64, i64, i64),
    pub blocked: FxSet<Tile>,
    pub near_foreign: FxSet<Tile>,
    pub ptg_tiles: HashMap<Tile, i64>,
    spans: HashMap<(i64, i64), Vec<(i64, i64)>>,
    underground_barriers: FxSet<Tile>,
    corridor: Option<FxSet<Tile>>,
    prefer_surface: bool,
    heat_cost: bool,
    hop_penalty: f64,
    pub expanded: u64,
}

impl<'a> PipeRouter<'a> {
    pub fn new(
        data: &'a GameData,
        fluid: &str,
        bounds: (i64, i64, i64, i64),
        blocked: FxSet<Tile>,
        near_foreign: FxSet<Tile>,
        spans: &[(i64, i64, i64, i64)],
        ptg_tiles: HashMap<Tile, i64>,
    ) -> Self {
        let mut sp: HashMap<(i64, i64), Vec<(i64, i64)>> = HashMap::new();
        for (ax, fixed, lo, hi) in spans {
            sp.entry((*ax, *fixed)).or_default().push((*lo, *hi));
        }
        PipeRouter { data, fluid: fluid.into(), bounds, blocked, near_foreign, ptg_tiles, spans: sp,
            underground_barriers: FxSet::default(), corridor: None, prefer_surface: false, heat_cost: false,
            hop_penalty: 0.0, expanded: 0 }
    }

    /// Restrict the next searches to a sub-window and optional tile corridor.
    /// Used by the two-level long-pipe router: coarse waypoints first, then
    /// independent short leg searches inside a +/-24 tile corridor.
    pub(crate) fn set_window(&mut self, bounds: (i64, i64, i64, i64), corridor: Option<FxSet<Tile>>) {
        self.bounds = bounds;
        self.corridor = corridor;
    }

    pub(crate) fn set_underground_barriers(&mut self, terrain: FxSet<Tile>) {
        self.underground_barriers = terrain;
    }

    /// On Aquilo, `pipe-to-ground` loses 150 kW of heat vs 1 kW for a surface `pipe`.
    /// When enabled, A* only emits underground hops when the next tile ahead is actually
    /// blocked or near a foreign fluid, keeping open runs 100% surface pipes while crossing
    /// obstacles in <1 ms.
    pub(crate) fn set_prefer_surface(&mut self, prefer: bool) {
        self.prefer_surface = prefer;
    }

    /// Toggle the late-stage Aquilo heat-cost mode (surface pipe 1 kW + heat-pipe corridor,
    /// PTG end 150 kW, no periodic thermal gates). Off for p1-p3 keeps the proven T-era
    /// surface routes and periodic gates.
    pub(crate) fn set_surface_heat_cost(&mut self, heat_cost: bool) {
        self.heat_cost = heat_cost;
    }

    /// Extra cost per underground dip. Long pumped manifolds need enough
    /// surface straight runs for relay pumps, so tunneling through dense
    /// factory rows is retried with a rising penalty to find a pumpable
    /// surface detour around the obstruction instead.
    pub(crate) fn set_hop_penalty(&mut self, penalty: f64) {
        self.hop_penalty = penalty;
    }

    fn free(&self, t: Tile) -> bool {
        let (x0, y0, x1, y1) = self.bounds;
        x0 <= t.0 && t.0 <= x1 && y0 <= t.1 && t.1 <= y1 && !self.blocked.contains(&t)
            && self.corridor.as_ref().is_none_or(|c| c.contains(&t))
    }

    pub fn ok(&self, t: Tile) -> bool {
        self.free(t) && !self.near_foreign.contains(&t)
    }

    fn inside_span(&self, t: Tile, ax: i64) -> bool {
        let (fixed, v) = if ax == 0 { (t.1, t.0) } else { (t.0, t.1) };
        self.spans.get(&(ax, fixed)).map(|v2| v2.iter().any(|(lo, hi)| *lo < v && v < *hi)).unwrap_or(false)
    }

    fn span_ok(&self, a: Tile, b: Tile, d: i64) -> bool {
        let ax = if d == E || d == W { 0 } else { 1 };
        if self.inside_span(a, ax) || self.inside_span(b, ax) {
            return false;
        }
        let mut t = add(a, d, 1);
        while t != b {
            if self.ptg_tiles.get(&t) == Some(&ax) || self.underground_barriers.contains(&t) {
                return false;
            }
            t = add(t, d, 1);
        }
        true
    }

    fn cell(&self, t: Tile) -> (i64, i64) {
        ((t.0 - self.bounds.0).div_euclid(CELL), (t.1 - self.bounds.1).div_euclid(CELL))
    }

    fn coarse_dist(&self, goals: &HashSet<Tile>) -> HashMap<(i64, i64), i64> {
        let (x0, y0, x1, y1) = self.bounds;
        let (nx, ny) = ((x1 - x0).div_euclid(CELL) + 1, (y1 - y0).div_euclid(CELL) + 1);
        let mut open: HashSet<(i64, i64)> = HashSet::new();
        for y in y0..=y1 {
            for x in x0..=x1 {
                let c = ((x - x0).div_euclid(CELL), (y - y0).div_euclid(CELL));
                if !open.contains(&c) && self.ok((x, y)) {
                    open.insert(c);
                }
            }
        }
        let mut start: Vec<(i64, i64)> = goals.iter().map(|g| self.cell(*g)).collect();
        start.sort();
        start.dedup();
        let mut dist: HashMap<(i64, i64), i64> = start.iter().map(|c| (*c, 1)).collect();
        let mut q: VecDeque<(i64, i64)> = start.into_iter().collect();
        while let Some(c) = q.pop_front() {
            for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                for k in [1, 2] {
                    let n = (c.0 + dx * k, c.1 + dy * k);
                    if !(0 <= n.0 && n.0 < nx && 0 <= n.1 && n.1 < ny) {
                        break;
                    }
                    if open.contains(&n) {
                        if !dist.contains_key(&n) {
                            dist.insert(n, dist[&c] + k);
                            q.push_back(n);
                        }
                        break;
                    }
                }
            }
        }
        dist
    }

    pub fn route(&mut self, start: Tile, goals: &HashSet<Tile>, max_expand: u64, start_d: Option<i64>) -> Result<Vec<Entity>> {
        self.route_with_socket(start, goals, max_expand, start_d, false)
    }

    pub(crate) fn route_with_socket(&mut self, start: Tile, goals: &HashSet<Tile>, max_expand: u64,
        start_d: Option<i64>, isolated_socket: bool,
    ) -> Result<Vec<Entity>> {
        self.route_checked(start, goals, max_expand, start_d, isolated_socket, |_, _| Ok(()))
    }

    pub(crate) fn route_checked(
        &mut self, start: Tile, goals: &HashSet<Tile>, max_expand: u64,
        start_d: Option<i64>, isolated_socket: bool,
        mut verify: impl FnMut(&Self, &[Entity]) -> Result<()>,
    ) -> Result<Vec<Entity>> {
        let mut reason = None;
        for reach in (2..=PTG_REACH).rev().chain([0]) {
            let path = match self.route_with_socket_reach(start, goals, max_expand, start_d, isolated_socket, reach) {
                Ok((path, _)) => path,
                Err((err, stop_early)) => {
                    if !matches!(err, Error::Named(_, _)) || stop_early {
                        return Err(reason.unwrap_or(err));
                    }
                    reason.get_or_insert(err);
                    continue;
                }
            };
            // A cheaper candidate can revisit an endpoint as a different A*
            // state. It is safe to return only one entity per tile, with the
            // intended consecutive entrance and exit paired.
            let mut occupied = FxSet::default();
            if !path.iter().all(|e| occupied.insert(e.tile())) {
                reason = Some(pipe_err("管道路线在同一格重复布管".into()));
                continue;
            }
            let (pairs, errors) = ptg_pairs(&path);
            if !errors.is_empty() || pairs.iter().any(|(a, b)| a.abs_diff(*b) != 1 || pairs.get(b) != Some(a)) {
                reason = Some(pipe_err("管道路线的地下管道配对错误".into()));
                continue;
            }
            match verify(self, &path) {
                Ok(()) => return Ok(path),
                Err(err) => reason = Some(err),
            }
        }
        Err(reason.unwrap_or_else(|| pipe_err("没有可施工的管道路线".into())))
    }

    fn route_with_socket_reach(&mut self, start: Tile, goals: &HashSet<Tile>, max_expand: u64,
        start_d: Option<i64>, isolated_socket: bool, tunnel_reach: i64,
    ) -> std::result::Result<(Vec<Entity>, bool), (Error, bool)> {
        if goals.is_empty() {
            return Err((pipe_err("没有终点".into()), true));
        }
        let surface_start = self.ok(start);
        if !surface_start && !(isolated_socket && start_d.is_some() && self.free(start)) {
            return Err((pipe_err(format!("起点 ({}, {}) 被占或贴着别的流体", start.0, start.1)), true));
        }
        let gx0 = goals.iter().map(|g| g.0).min().unwrap();
        let gy0 = goals.iter().map(|g| g.1).min().unwrap();
        let gx1 = goals.iter().map(|g| g.0).max().unwrap();
        let gy1 = goals.iter().map(|g| g.1).max().unwrap();
        let coarse = self.coarse_dist(goals);
        // Keep the proven T-era surface routing costs for final connectivity: changing the
        // cost ratio in dense p4 modules reordered parallel fluid branches into each other's
        // corridors and blocked valid routes. `heat_cost` only suppresses the periodic 300 kW
        // PTG pass-through gates on late (p4/p5) fluid lines.
        let weight = WEIGHT;
        let surface_cost = PIPE_COST;
        let ptg_end_cost = PTG_COST;
        let heuristic_tile_cost = PER_TILE;
        let h = |me: &Self, t: Tile| -> f64 {
            let dx = (gx0 - t.0).max(0).max(t.0 - gx1);
            let dy = (gy0 - t.1).max(0).max(t.1 - gy1);
            let far = match coarse.get(&me.cell(t)) {
                Some(cd) => (cd - 1) * CELL,
                None => dx + dy + UNREACHED,
            };
            (dx + dy).max(far) as f64 * heuristic_tile_cost
        };
        let mut tie = 0u64;
        let startk: Key = (start, -1);
        let mut best: FxMap<Key, f64> = FxMap::default();
        let mut prev: FxMap<Key, (Option<Key>, Option<(Option<Tile>, Tile, i64)>)> = FxMap::default();
        best.insert(startk, 0.0);
        prev.insert(startk, (None, None));
        let mut heap = BinaryHeap::new();
        if surface_start {
            heap.push(Item { f: h(self, start) * weight, g: 0.0, tie, k: startk });
        }
        if let Some(sd) = start_d {
            if isolated_socket || !surface_start || ![N, E, S, W].iter().any(|d| self.ok(add(start, *d, 1))) {
                for k in (2..=tunnel_reach).rev() {
                    let b = add(start, sd, k);
                    // A verified socket can emerge beside the buried side
                    // of foreign plumbing. Its open face must lead to a
                    // tile where a new surface connection is safe.
                    let safe_exit = self.ok(b) || (isolated_socket && self.free(b) && self.ok(add(b, sd, 1)));
                    if safe_exit && !goals.contains(&b) && self.span_ok(start, b, sd) {
                        let bk = (b, sd);
                        let g = 2.0 * ptg_end_cost + self.hop_penalty + STEP_COST * k as f64;
                        best.insert(bk, g);
                        prev.insert(bk, (Some(startk), Some((None, start, sd))));
                        tie += 1;
                        heap.push(Item { f: g + h(self, b) * weight, g, tie, k: bk });
                    }
                }
            }
        }
        let mut expanded = 0u64;
        let mut budget_hit = false;
        while let Some(Item { g, k: cur, .. }) = heap.pop() {
            let (t, fd) = cur;
            let gcur = best[&cur];
            if g > gcur + 1e-9 {
                continue;
            }
            if fd == -1 && goals.contains(&t) {
                self.expanded += expanded;
                return self.build(cur, &prev).map(|p| (p, false)).map_err(|e| (e, false));
            }
            expanded += 1;
            if expanded > max_expand || best.len() >= MAX_STATES {
                budget_hit = true;
                break;
            }
            let back = prev[&cur].0.map(|k| k.0);
            let turn_dir = (fd <= -2).then_some(-2 - fd);
            let dirs: Vec<i64> = if let Some(td) = turn_dir {
                vec![td]
            } else if fd >= 0 {
                vec![fd]
            } else {
                vec![N, E, S, W]
            };
            for d in dirs {
                let n = add(t, d, 1);
                if Some(n) == back || !self.ok(n) {
                    continue;
                }
                let mut cand: Vec<(Key, f64, Option<(Option<Tile>, Tile, i64)>)> = if turn_dir.is_some() {
                    Vec::new()
                } else {
                    vec![((n, -1), surface_cost + STEP_COST, None)]
                };
                // When walking parallel to an obstacle/foreign-pipe wall, the wall-edge tile
                // can otherwise be visited first from the side and poison its neighbor's `prev`
                // pointer, preventing a 90-degree turn into an underground dive across the wall.
                // Emit a dedicated corner-turn state (fd = -2 - perp) right before wall edges.
                if self.prefer_surface && turn_dir.is_none() && !goals.contains(&n) {
                    let perps = if d == E || d == W { [N, S] } else { [E, W] };
                    for pd in perps {
                        let dive = add(n, pd, 1);
                        if self.ok(dive) && !goals.contains(&dive) && !self.ok(add(dive, pd, 1)) {
                            cand.push(((n, -2 - pd), surface_cost + STEP_COST, None));
                        }
                    }
                }
                if !goals.contains(&n) {
                    if self.prefer_surface {
                        // Only dive underground when the immediately next tile is blocked or
                        // touches a foreign fluid (crossing a belt, machine, or another pipe).
                        if !self.ok(add(n, d, 1)) {
                            let mut shortest: Option<(i64, Tile)> = None;
                            let mut longest: Option<(i64, Tile)> = None;
                            for k in 2..=tunnel_reach {
                                let b = add(n, d, k);
                                if self.ok(b) && !goals.contains(&b) && self.span_ok(n, b, d) {
                                    if shortest.is_none() {
                                        shortest = Some((k, b));
                                    }
                                    longest = Some((k, b));
                                }
                            }
                            if let Some((k, b)) = shortest {
                                cand.push(((b, d), 2.0 * ptg_end_cost + self.hop_penalty + STEP_COST * (k + 1) as f64, Some((None, n, d))));
                            }
                            if let Some((k, b)) = longest {
                                if shortest.is_none_or(|(sk, _)| sk != k) {
                                    cand.push(((b, d), 2.0 * ptg_end_cost + self.hop_penalty + STEP_COST * (k + 1) as f64, Some((None, n, d))));
                                }
                            }
                        }
                    } else {
                        for k in (2..=tunnel_reach).rev() {
                            let b = add(n, d, k);
                            if self.ok(b) && !goals.contains(&b) && self.span_ok(n, b, d) {
                                cand.push(((b, d), 2.0 * ptg_end_cost + self.hop_penalty + STEP_COST * (k + 1) as f64, Some((None, n, d))));
                                break;
                            }
                        }
                        // Allow launching a perpendicular tunnel from a corner step n -> a = add(n, d2, 1)
                        // when a faces a blocked/foreign-adjacent tile; avoids losing valid tunnels when
                        // (n, -1) was already closed from the direction of a.
                        let perp = if d == N || d == S { [E, W] } else { [N, S] };
                        for d2 in perp {
                            let a = add(n, d2, 1);
                            if a != t && self.ok(a) && !goals.contains(&a) && !self.ok(add(a, d2, 1)) {
                                for k in (2..=tunnel_reach).rev() {
                                    let b = add(a, d2, k);
                                    if self.ok(b) && !goals.contains(&b) && self.span_ok(a, b, d2) {
                                        cand.push(((b, d2), surface_cost + 2.0 * ptg_end_cost + self.hop_penalty + STEP_COST * (k + 2) as f64, Some((Some(n), a, d2))));
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                for (nk, c, hop) in cand {
                    let g2 = gcur + c;
                    if g2 < best.get(&nk).copied().unwrap_or(1e18) - 1e-9 {
                        best.insert(nk, g2);
                        prev.insert(nk, (Some(cur), hop));
                        tie += 1;
                        heap.push(Item { f: g2 + h(self, nk.0) * weight, g: g2, tie, k: nk });
                    }
                }
            }
        }
        self.expanded += expanded;
        let stop_early = budget_hit && max_expand >= 100_000;
        Err((pipe_err(format!("管道 ({}, {}) → {} 个终点格找不到路线（展开 {}）", start.0, start.1, goals.len(), expanded)), stop_early))
    }

    fn build(&self, key: Key, prev: &FxMap<Key, (Option<Key>, Option<(Option<Tile>, Tile, i64)>)>) -> Result<Vec<Entity>> {
        let role = fluid_role(&self.fluid);
        let mut out = Vec::new();
        let mut cur = Some(key);
        let mut skip: Option<Tile> = None;
        while let Some(c) = cur {
            let (p, hop) = prev[&c];
            let (t, _) = c;
            match hop {
                None => {
                    if Some(t) != skip {
                        out.push(make(self.data, PIPE, t.0, t.1, N)?.role(&role));
                    }
                }
                Some((corner, a, d)) => {
                    out.push(make(self.data, PTG, t.0, t.1, d)?.role(&role));
                    out.push(make(self.data, PTG, a.0, a.1, opposite(d))?.role(&role));
                    if let Some(ct) = corner {
                        out.push(make(self.data, PIPE, ct.0, ct.1, N)?.role(&role));
                    }
                    skip = if corner.is_none() && p.map(|pk| pk.0 == a).unwrap_or(false) { Some(a) } else { None };
                }
            }
            cur = p;
        }
        out.reverse();
        self.insert_thermal_gates(out)
    }

    /// On Aquilo (`prefer_surface`), insert aligned 1-tile underground pass-through gates
    /// at world coordinates `x % 24 == 0` (horizontal runs) and `y % 24 == 0` (vertical runs)
    /// so long surface pipe runs never form impenetrable walls blocking heat-pipes or movement
    /// while keeping total `pipe-to-ground` heating load modest.
    fn insert_thermal_gates(&self, path: Vec<Entity>) -> Result<Vec<Entity>> {
        // Legacy T-era routes keep periodic thermal gates; the heat-cost mode omits them.
        if !self.prefer_surface || self.heat_cost || path.len() < 5 {
            return Ok(path);
        }
        let role = fluid_role(&self.fluid);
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
                || out[i - 1].name != PIPE
                || out[i].name != PIPE
                || out[i + 1].name != PIPE
            {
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
            let dir_opt = [N, E, S, W].into_iter().find(|&d| {
                add(t_m2, d, 1) == t_m1
                    && add(t_m1, d, 1) == t0
                    && add(t0, d, 1) == t_p1
                    && add(t_p1, d, 1) == t_p2
            });
            let Some(d) = dir_opt else {
                i += 1;
                continue;
            };
            let parallel_blocked_wall = |off: (i64, i64)| {
                out.len() >= 40
                    && [t_m2, t_m1, t0, t_p1, t_p2]
                        .iter()
                        .filter(|&&t| self.blocked.contains(&(t.0 + off.0, t.1 + off.1)))
                        .count()
                        >= 3
            };
            let aligned = if d == E || d == W {
                t0.0.rem_euclid(24) == 0
                    || (t0.0.rem_euclid(12) == 0
                        && ([t_m2, t_m1, t0, t_p1, t_p2].iter().any(|&t| {
                            self.near_foreign.contains(&(t.0, t.1 - 1))
                                || self.near_foreign.contains(&(t.0, t.1 + 1))
                                || self.near_foreign.contains(&t)
                        }) || parallel_blocked_wall((0, -2))
                            || parallel_blocked_wall((0, 2))))
            } else {
                t0.1.rem_euclid(24) == 0
                    || (t0.1.rem_euclid(12) == 0
                        && ([t_m2, t_m1, t0, t_p1, t_p2].iter().any(|&t| {
                            self.near_foreign.contains(&(t.0 - 1, t.1))
                                || self.near_foreign.contains(&(t.0 + 1, t.1))
                                || self.near_foreign.contains(&t)
                        }) || parallel_blocked_wall((-2, 0))
                            || parallel_blocked_wall((2, 0))))
            };
            if !aligned || !self.span_ok(t_m1, t_p1, d) {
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
            out[i - 1] = make(self.data, PTG, t_m1.0, t_m1.1, opposite(d))?.role(&role);
            removed[i] = true;
            out[i + 1] = make(self.data, PTG, t_p1.0, t_p1.1, d)?.role(&role);
            i += 3;
        }
        Ok(out
            .into_iter()
            .enumerate()
            .filter_map(|(idx, e)| (!removed[idx]).then_some(e))
            .collect())
    }

    /// 长管线插泵。
    pub fn with_pumps(&self, path: &[Entity], first: Option<i64>, span: i64) -> Result<Vec<Entity>> {
        let Some(first) = first else { return Ok(path.to_vec()) };
        let cum = seg_len(path);
        let total = *cum.last().unwrap_or(&0);
        if total <= first && total <= span {
            return Ok(path.to_vec());
        }
        let cands = self.pump_candidates(path);
        let mut chosen: Vec<(&'static str, usize)> = Vec::new();
        let (mut last, mut limit) = (0i64, first);
        while total - last > (if chosen.is_empty() { first.min(span) } else { span }) {
            let ok: Vec<&(i64, &str, usize)> = cands.iter().filter(|c| last + 8 <= c.0 && c.0 <= last + limit).collect();
            let Some(best) = ok.iter().copied().max_by_key(|c| c.0) else {
                return Err(pipe_err(format!("管线 {} 格，离水源 {}–{} 格之间找不到放泵的位置", total, last, last + limit)));
            };
            chosen.push((best.1, best.2));
            last = best.0;
            limit = span;
        }
        self.apply_pumps(path, chosen)
    }

    /// Relay pump variant for a branch extending an existing pipe segment:
    /// place the first pump at the legal candidate nearest the existing
    /// segment (distance from the path end), then space later pumps normally.
    /// This keeps the merged existing+new segment within the extent limit.
    pub(crate) fn with_pumps_nearest(&self, path: &[Entity], span: i64) -> Result<Vec<Entity>> {
        let cum = seg_len(path);
        let total = *cum.last().unwrap_or(&0);
        let cands = self.pump_candidates(path);
        let mut chosen: Vec<(&'static str, usize)> = Vec::new();
        let Some(first) = cands.iter().filter(|c| c.0 >= 1).min_by_key(|c| c.0) else {
            return Err(pipe_err(format!("管线 {} 格，找不到贴近已有管段的放泵位置", total)));
        };
        chosen.push((first.1, first.2));
        let mut last = first.0;
        while total - last > span {
            let ok: Vec<&(i64, &str, usize)> = cands
                .iter()
                .filter(|c| c.0 >= last + 1 && c.0 <= last + span)
                .collect();
            let Some(best) = ok.iter().copied().max_by_key(|c| c.0) else {
                return Err(pipe_err(format!("管线 {} 格，离已有管段 {}–{} 格之间找不到放泵的位置", total, last, last + span)));
            };
            chosen.push((best.1, best.2));
            last = best.0;
        }
        self.apply_pumps(path, chosen)
    }

    fn pump_candidates(&self, path: &[Entity]) -> Vec<(i64, &'static str, usize)> {
        let cum = seg_len(path);
        let total = *cum.last().unwrap_or(&0);
        let dir_of = |v: (i64, i64)| -> Option<i64> { [N, E, S, W].into_iter().find(|d| dirv(*d) == v) };
        let mut cands: Vec<(i64, &'static str, usize)> = Vec::new();
        for i in 0..path.len().saturating_sub(1) {
            let (a, b) = (&path[i], &path[i + 1]);
            if a.name == PTG && b.name == PTG && b.tile() == add(a.tile(), a.d, 1) && b.d == opposite(a.d) && i + 2 < path.len() && path[i + 2].name == PTG {
                let c = &path[i + 2];
                let k = (c.x - b.x).abs() + (c.y - b.y).abs();
                let (t2, t3) = (add(a.tile(), a.d, 2), add(a.tile(), a.d, 3));
                let ax = if a.d == E || a.d == W { 0 } else { 1 };
                if k >= 4 && self.ok(t2) && self.ok(t3) && !self.inside_span(t3, ax) {
                    cands.push((total - cum[i + 1], "ptg", i));
                }
            }
            if a.name == PTG
                && b.name == PIPE
                && b.tile() == add(a.tile(), a.d, 1)
                && i + 3 < path.len()
                && path[i + 2].name == PTG
                && path[i + 2].tile() == add(a.tile(), a.d, 2)
                && path[i + 2].d == opposite(a.d)
                && path[i + 3].name == PTG
            {
                let c = &path[i + 3];
                let t3 = add(a.tile(), a.d, 3);
                let ax = if a.d == E || a.d == W { 0 } else { 1 };
                if (c.x - t3.0).abs() + (c.y - t3.1).abs() >= 2 && self.ok(t3) && !self.inside_span(t3, ax) {
                    cands.push((total - cum[i + 2], "ptg1", i));
                }
            }
            if 1 <= i && i + 2 < path.len() && a.name == PIPE && b.name == PIPE {
                let d1 = (b.x - a.x, b.y - a.y);
                let (pa, pb) = (&path[i - 1], &path[i + 2]);
                if let Some(dk) = dir_of(d1) {
                    let before = (pa.x + d1.0, pa.y + d1.1) == a.tile() && (pa.name == PIPE || (pa.name == PTG && pa.d == dk));
                    let after = (b.x + d1.0, b.y + d1.1) == pb.tile() && (pb.name == PIPE || (pb.name == PTG && pb.d == opposite(dk)));
                    if before && after {
                        cands.push((total - cum[i + 1], "pipe", i));
                    }
                }
            }
        }
        cands
    }

    fn apply_pumps(&self, path: &[Entity], mut chosen: Vec<(&'static str, usize)>) -> Result<Vec<Entity>> {
        let dir_of = |v: (i64, i64)| -> Option<i64> { [N, E, S, W].into_iter().find(|d| dirv(*d) == v) };
        let role = fluid_role(&self.fluid);
        let mut out = path.to_vec();
        chosen.sort_by(|a, b| b.1.cmp(&a.1));
        for (kind, i) in chosen {
            let (a, b) = (out[i].clone(), out[i + 1].clone());
            match kind {
                "ptg" | "ptg1" => {
                    let d = a.d;
                    let (t1, t2, t3) = (b.tile(), add(a.tile(), d, 2), add(a.tile(), d, 3));
                    let pump = make(self.data, PUMP, t1.0.min(t2.0), t1.1.min(t2.1), opposite(d))?.role(&role);
                    let ptg = make(self.data, PTG, t3.0, t3.1, opposite(d))?.role(&role);
                    let end = if kind == "ptg" { i + 2 } else { i + 3 };
                    out.splice(i + 1..end, [pump, ptg]);
                }
                _ => {
                    let d = dir_of((b.x - a.x, b.y - a.y)).unwrap_or(N);
                    let pump = make(self.data, PUMP, a.x.min(b.x), a.y.min(b.y), opposite(d))?.role(&role);
                    out.splice(i..i + 2, [pump]);
                }
            }
        }
        Ok(out)
    }
}

pub fn seg_len(path: &[Entity]) -> Vec<i64> {
    let mut out = vec![0];
    for w in path.windows(2) {
        let l = *out.last().unwrap();
        out.push(l + (w[0].x - w[1].x).abs() + (w[0].y - w[1].y).abs());
    }
    out
}

/// 把地下段补成连续格子（只给沿线放电线杆用，不施工）。
pub fn densify(path: &[Entity]) -> Vec<Entity> {
    let mut out = Vec::new();
    for (i, e) in path.iter().enumerate() {
        out.push(e.clone());
        if e.name == PTG && i + 1 < path.len() && path[i + 1].name == PTG {
            let (a, b) = (e.tile(), path[i + 1].tile());
            if a.0 == b.0 || a.1 == b.1 {
                let dx = (b.0 > a.0) as i64 - (b.0 < a.0) as i64;
                let dy = (b.1 > a.1) as i64 - (b.1 < a.1) as i64;
                let mut t = (a.0 + dx, a.1 + dy);
                while t != b {
                    let mut n = e.clone();
                    n.x = t.0;
                    n.y = t.1;
                    n.name = PIPE.into();
                    out.push(n);
                    t = (t.0 + dx, t.1 + dy);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_does_not_replace_an_underground_exit_with_a_surface_pipe() {
        let data = crate::rules::gamedata::bundled_space_age();
        // Captured from a heavy-oil branch, with the unrelated terrain removed.
        let blocked = [(5, 14), (5, 15), (6, 12), (7, 13), (15, 14), (6, 15), (16, 15)]
            .into_iter().collect();
        let near = [(6, 16)].into_iter().collect();
        let goal = HashSet::from([(6, 14), (7, 15)]);
        let mut router = PipeRouter::new(&data, "heavy-oil", (0, 0, 16, 17),
            blocked, near, &[], HashMap::new());

        let path = router.route_with_socket((16, 14), &goal, 5000, Some(N), true).unwrap();
        let unique: HashSet<_> = path.iter().map(Entity::tile).collect();
        assert_eq!(unique.len(), path.len());
        assert_eq!(path[0].tile(), (16, 14));
        assert!(goal.contains(&path.last().unwrap().tile()));
    }

    #[test]
    fn verified_socket_uses_a_ground_pipe_facing_away_from_the_foreign_fluid() {
        let data = crate::rules::gamedata::bundled();
        let start = (3, 5);
        let goals = HashSet::from([(19, 5)]);
        let near = [start, (4, 5)].into_iter().collect();
        let mut router = PipeRouter::new(&data, "water", (0, 0, 22, 10),
            FxSet::default(), near, &[], HashMap::new());
        assert!(router.route(start, &goals, 5000, Some(E)).is_err());
        let path = router.route_with_socket(start, &goals, 5000, Some(E), true).unwrap();
        assert_eq!(path[0].tile(), start);
        assert_eq!(path[0].name, PTG);
        assert_eq!(path[0].d, W);
        router.blocked.insert(start);
        assert!(router.route_with_socket(start, &goals, 5000, Some(E), true).is_err());
    }

    #[test]
    fn a_socket_can_escape_a_surface_dead_end_through_the_closed_side_of_a_pipe() {
        let data = crate::rules::gamedata::bundled_space_age();
        let start = (0, 5);
        let goals = HashSet::from([(0, -1)]);
        let blocked = [(0, 4), (1, 5), (0, 6), (-2, 5), (-1, 4), (-1, 6), (0, 1), (0, 2), (0, 3)]
            .into_iter().collect();
        let near = [(0, 0)].into_iter().collect();
        let mut router = PipeRouter::new(&data, "water", (-3, -1, 3, 7), blocked, near, &[], HashMap::new());
        let path = router.route_with_socket(start, &goals, 5000, Some(N), true).unwrap();
        assert_eq!((path[0].tile(), path[0].name.as_str(), path[0].d), (start, PTG, S));
        assert_eq!((path[1].tile(), path[1].name.as_str(), path[1].d), ((0, 0), PTG, N));
        assert_eq!(path[2].tile(), (0, -1));
    }

    #[test]
    fn prefer_surface_uses_pipes_on_open_runs_and_underground_only_over_obstacles() {
        let data = crate::rules::gamedata::bundled_space_age();
        let goals = HashSet::from([(14, 5)]);
        let mut open = PipeRouter::new(
            &data,
            "ammonia",
            (0, 0, 20, 10),
            FxSet::default(),
            FxSet::default(),
            &[],
            HashMap::new(),
        );
        open.set_prefer_surface(true);
        open.set_surface_heat_cost(true);
        let open_path = open.route((2, 5), &goals, 10_000, Some(E)).unwrap();
        assert!(
            open_path.iter().all(|e| e.name == PIPE),
            "short open Aquilo run must use 1 kW surface pipes, got {} ptg",
            open_path.iter().filter(|e| e.name == PTG).count()
        );

        // Long open Aquilo run inserts aligned 1-tile thermal crossing gates at x % 24 == 0.
        let long_goals = HashSet::from([(56, 5)]);
        let mut long_r = PipeRouter::new(
            &data,
            "ammonia",
            (0, 0, 60, 10),
            FxSet::default(),
            FxSet::default(),
            &[],
            HashMap::new(),
        );
        long_r.set_prefer_surface(true);
        long_r.set_surface_heat_cost(true);
        let long_path = long_r.route((2, 5), &long_goals, 10_000, Some(E)).unwrap();
        assert!(
            long_path.iter().any(|e| e.tile() == (24, 5)),
            "long open Aquilo run must stay a continuous surface pipe"
        );
        assert_eq!(
            long_path.iter().filter(|e| e.name == PTG).count(),
            0,
            "open Aquilo runs must not open periodic 150 kW PTG gates"
        );
        assert!(
            crate::geometry::templates::fluids::ptg_pairs(&long_path).1.is_empty(),
            "all thermal crossing PTG pairs must pair cleanly"
        );

        // Long vertical wall spanning the full search bounds forces a minimal underground hop
        // without blowing budget (a shorter wall would be cheaper to walk around on the surface).
        let wall: FxSet<Tile> = (-60..=60).map(|y| (10, y)).collect();
        let mut blocked = PipeRouter::new(
            &data,
            "ammonia",
            (0, -55, 20, 55),
            wall,
            FxSet::default(),
            &[],
            HashMap::new(),
        );
        blocked.set_prefer_surface(true);
        blocked.set_surface_heat_cost(true);
        let hop_path = blocked.route((2, 5), &goals, 5_000, Some(E)).unwrap();
        assert_eq!(
            hop_path.iter().filter(|e| e.name == PTG).count(),
            2,
            "should use exactly one underground pair to cross the wall"
        );
        assert!(
            blocked.expanded < 5_000,
            "underground hop over wall must stay bounded, expanded={}",
            blocked.expanded
        );

        // Exact Aquilo s1-ice/s4-lithium scenario: approach a recessed 1-tile port at (-1, 24)
        // from east (39, 26) across a horizontal foreign surface pipe wall at y=28.
        let mut blk2 = FxSet::default();
        let mut near2 = FxSet::default();
        // s1-ice padded module box x=-11..4, y=7..28, with straight exit ray open at x=-1, y=24..=28.
        for x in -11..4 {
            for y in 7..28 {
                if !(x == -1 && (24..=28).contains(&y)) {
                    blk2.insert((x, y));
                }
            }
        }
        // Horizontal foreign surface water pipe wall along y=28 from x=-20..=5.
        for x in -20..=5 {
            blk2.insert((x, 28));
            near2.insert((x, 27));
            near2.insert((x, 29));
        }
        let goal2 = HashSet::from([(-1, 24)]);
        let mut r2 = PipeRouter::new(&data, "ammonia", (-25, 0, 50, 45), blk2, near2, &[], HashMap::new());
        r2.set_prefer_surface(true);
        r2.set_surface_heat_cost(true);
        let p2 = r2.route((39, 26), &goal2, 50_000, Some(S)).unwrap();
        assert_eq!(p2[0].tile(), (39, 26));
        assert_eq!(p2.last().unwrap().tile(), (-1, 24));
        assert!(
            p2.iter().filter(|e| e.name == PTG).count() >= 2
                && crate::geometry::templates::fluids::ptg_pairs(&p2).1.is_empty(),
            "must cross the foreign surface pipe wall with valid paired PTGs"
        );
        assert!(r2.expanded < 5_000, "recessed port wall crossing must stay fast, expanded={}", r2.expanded);
    }

    #[test]
    fn prefer_surface_inserts_12_tile_thermal_gates_beside_parallel_foreign_pipes() {
        let data = crate::rules::gamedata::bundled_space_age();
        // Parallel foreign pipe along y=29 marks y=30 in `near`. A 15-tile run on y=31
        // from x=169..183 falls strictly between x=168 and x=192, so it must open a 1-tile
        // thermal crossing gate at x=180 (multiple of 12) so heat-pipes can cross y=31.
        let mut near = FxSet::default();
        for x in 165..=190 {
            near.insert((x, 30));
        }
        let goals = HashSet::from([(184, 31)]);
        let mut r = PipeRouter::new(
            &data,
            "ammonia",
            (160, 25, 195, 40),
            FxSet::default(),
            near,
            &[],
            HashMap::new(),
        );
        r.set_prefer_surface(true);
        r.set_surface_heat_cost(true);
        let path = r.route((169, 31), &goals, 10_000, Some(E)).unwrap();
        assert!(
            path.iter().any(|e| e.tile() == (180, 31)),
            "parallel Aquilo pipe run must stay continuous on the surface"
        );
        assert_eq!(
            path.iter().filter(|e| e.name == PTG).count(),
            0,
            "parallel foreign pipes must not trigger a 150 kW PTG gate"
        );
        // Simulate an already-gated neighbor pipe along y=31 (gap at x=180, PTGs at 179 & 181,
        // so (180,32) and (179,32)/(181,32) are absent from `near_foreign` while (178,32)/(182,32)
        // remain). The next parallel pipe on y=33 must still open an aligned gate at x=180.
        let mut near2 = FxSet::default();
        for x in 165..=190 {
            if !(179..=181).contains(&x) {
                near2.insert((x, 32));
            }
        }
        let goals2 = HashSet::from([(184, 33)]);
        let mut r2 = PipeRouter::new(
            &data,
            "crude-oil",
            (160, 25, 195, 40),
            FxSet::default(),
            near2,
            &[],
            HashMap::new(),
        );
        r2.set_prefer_surface(true);
        r2.set_surface_heat_cost(true);
        let path2 = r2.route((169, 33), &goals2, 10_000, Some(E)).unwrap();
        assert_eq!(
            path2.iter().filter(|e| e.name == PTG).count(),
            0,
            "parallel pipe runs must stay surface-only"
        );

        // A long pipeline (>=40 tiles) running 2 tiles north of an already-gated parallel wall
        // (blocked at y+2 except the x=180 gap) must also open an aligned x=180 gate, while an
        // isolated obstacle 2 tiles away must not trigger extra 150 kW PTGs.
        let mut blk3 = FxSet::default();
        for x in 175..=185 {
            if x != 180 {
                blk3.insert((x, 31));
            }
        }
        blk3.insert((156, 31)); // isolated obstacle near x=156 (12*13): must NOT trigger a gate
        let goals3 = HashSet::from([(190, 29)]);
        let mut r3 = PipeRouter::new(
            &data,
            "lithium-brine",
            (140, 29, 195, 29),
            blk3,
            FxSet::default(),
            &[],
            HashMap::new(),
        );
        r3.set_prefer_surface(true);
        r3.set_surface_heat_cost(true);
        let path3 = r3.route((146, 29), &goals3, 10_000, Some(E)).unwrap();
        assert!(
            path3.iter().all(|e| e.name == PIPE),
            "long surface run beside a blocked wall must stay surface-only, got {} PTG",
            path3.iter().filter(|e| e.name == PTG).count()
        );
    }

    #[test]
    fn nearest_pump_variant_places_first_pump_at_supply_end() {
        let data = crate::rules::gamedata::bundled();
        let role = fluid_role("water");
        let path: Vec<_> = (0..41)
            .map(|x| make(&data, PIPE, x, 3, N).unwrap().role(&role))
            .collect();
        let router = PipeRouter::new(
            &data,
            "water",
            (-5, 0, 45, 6),
            FxSet::default(),
            FxSet::default(),
            &[],
            HashMap::new(),
        );
        let out = router.with_pumps_nearest(&path, 200).unwrap();
        let pumps: Vec<_> = out.iter().filter(|e| e.name == PUMP).collect();
        assert_eq!(pumps.len(), 1);
        assert_eq!(pumps[0].x, 38);
        assert_eq!(pumps[0].y, 3);
        assert_eq!(out.iter().filter(|e| e.name == PIPE).count(), 39);
    }

    #[test]
    fn route_checked_stops_after_large_budget_exhaustion_without_retrying_all_reaches() {
        let data = crate::rules::gamedata::bundled_space_age();
        // Thick 12-tile vertical barrier dividing a large open box so no tunnel can cross.
        let mut wall = FxSet::default();
        for x in 40..52 {
            for y in -200..=200 {
                wall.insert((x, y));
            }
        }
        let goals = HashSet::from([(80, 0)]);
        let mut r = PipeRouter::new(&data, "crude-oil", (-200, -200, 200, 200), wall, FxSet::default(), &[], HashMap::new());
        let err = r.route((0, 0), &goals, 100_000, Some(E));
        assert!(err.is_err());
        // Must stop after the first budget exhaustion (~100k) instead of 10x (~1M) across reach=10..0.
        assert!(
            r.expanded <= 105_000,
            "large budget exhaustion must not retry all 10 reach values (expanded={})",
            r.expanded
        );
    }
}
