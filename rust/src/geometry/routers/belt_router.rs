//! 自动布线：曼哈顿网格上的 A*，遇到障碍优先用地下带钻过去。
//!
//! 搜索状态是 (格子, 进入方向)。每一步二选一：
//! - 放一节传送带，朝向 d_out（不能掉头），走到相邻格；代价 1，转弯再加 0.5；
//! - 在本格放地下带入口（只能直行进入），往前第 k 格放出口，走到出口前方一格；代价 (k+1)+0.5。
//!
//! 性能要点：可落脚判定预先展开成 bounds 内的稠密字节图；
//! 宽松连通预检用按行区间 + 并查集（span.rs，AVX2/可移植扫描）代替逐格双向泛洪；
//! 短距离保留原有搜索顺序。长距离用放宽约束后的剩余距离降低绕行搜索量，施工约束和代价保持一致。

use super::span::{self, SpanWork};
use crate::core::utils::{Error, Result};
use crate::geometry::templates::base::{
    add, add1, axis, inserter_tiles, is_belt, is_inserter, is_splitter, is_ug, make, opposite, underground_pairs_ents, Entity, Tile, DIRS4,
};
use crate::rules::gamedata::GameData;
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::time::Instant;

pub const TURN_COST: f64 = 0.5;
pub const UG_EXTRA: f64 = 0.5;
/// Aquilo heat-aware belt costs: a surface belt tile is 10 kW (+ its share of
/// the adjacent heat-pipe corridor); each underground belt end burns 50 kW.
pub const AQUILO_SURFACE_BELT_COST: f64 = 11.0;
pub const AQUILO_UG_PAIR_COST: f64 = 100.0;
const LONG_ROUTE_DISTANCE: i64 = 192;

/// 简单快速的整数哈希（FxHash 同款）。
///
/// finish 时左旋 26 位（同 rustc-hash 2.x）：乘法只把低位扩散到高位，hashbrown 却用低位选桶；
/// 不旋转的话 state_key（x/y 在高位、方向在低 4 位）几乎全挤进同几个桶组，A* 大搜索会慢几十倍。
#[derive(Default, Clone, Copy)]
pub struct FxHasher(u64);
impl Hasher for FxHasher {
    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0.rotate_left(5) ^ *b as u64).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64)
    }
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64)
    }
}
pub type FxBuild = BuildHasherDefault<FxHasher>;
pub type FxMap<K, V> = HashMap<K, V, FxBuild>;
pub type FxSet<K> = HashSet<K, FxBuild>;

/// 路线错误：找不到路线 / 路线自交（调用方把该格封掉重找）。
#[derive(Debug, Clone)]
pub enum RouteError {
    Route(String),
    SelfCross(Tile),
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RouteError::Route(s) => f.write_str(s),
            RouteError::SelfCross(t) => write!(f, "路线在 ({}, {}) 自交", t.0, t.1),
        }
    }
}

impl From<RouteError> for Error {
    fn from(e: RouteError) -> Error {
        match &e {
            RouteError::Route(_) => Error::Named("RouteError".into(), e.to_string()),
            RouteError::SelfCross(_) => Error::Named("SelfCrossError".into(), e.to_string()),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RouteResult {
    pub entities: Vec<Entity>,
    pub cost: f64,
    pub belts: i64,
    pub undergrounds: i64,
}

/// 计时与规模统计（性能报告用）。
#[derive(Debug, Clone, Default)]
pub struct RouterStats {
    pub build_s: f64,
    pub precheck_s: f64,
    pub astar_s: f64,
    pub expanded: u64,
    pub precheck_result: Option<bool>,
}

/// 额外封锁格的查询接口：HashSet / 稠密网格 / 组合都可以。
pub trait Blocked {
    /// 在 bounds 窗口（x0,y0 起，宽 w 高 h）里把封锁格标成 1。
    fn mark(&self, x0: i64, y0: i64, w: usize, h: usize, out: &mut [u8]);
}

impl<S: std::hash::BuildHasher> Blocked for HashSet<Tile, S> {
    fn mark(&self, x0: i64, y0: i64, w: usize, h: usize, out: &mut [u8]) {
        if self.len() < w * h {
            for &(x, y) in self.iter() {
                let (dx, dy) = (x - x0, y - y0);
                if dx >= 0 && dy >= 0 && (dx as usize) < w && (dy as usize) < h {
                    out[dy as usize * w + dx as usize] = 1;
                }
            }
        } else {
            for j in 0..h {
                for i in 0..w {
                    if self.contains(&(x0 + i as i64, y0 + j as i64)) {
                        out[j * w + i] = 1;
                    }
                }
            }
        }
    }
}

impl Blocked for indexmap::IndexSet<Tile> {
    fn mark(&self, x0: i64, y0: i64, w: usize, h: usize, out: &mut [u8]) {
        for &(x, y) in self.iter() {
            let (dx, dy) = (x - x0, y - y0);
            if dx >= 0 && dy >= 0 && (dx as usize) < w && (dy as usize) < h {
                out[dy as usize * w + dx as usize] = 1;
            }
        }
    }
}

impl Blocked for [Tile] {
    fn mark(&self, x0: i64, y0: i64, w: usize, h: usize, out: &mut [u8]) {
        for &(x, y) in self.iter() {
            let (dx, dy) = (x - x0, y - y0);
            if dx >= 0 && dy >= 0 && (dx as usize) < w && (dy as usize) < h {
                out[dy as usize * w + dx as usize] = 1;
            }
        }
    }
}

/// 多个封锁来源的并集。
pub struct BlockedUnion<'a>(pub Vec<&'a dyn Blocked>);
impl Blocked for BlockedUnion<'_> {
    fn mark(&self, x0: i64, y0: i64, w: usize, h: usize, out: &mut [u8]) {
        for b in &self.0 {
            b.mark(x0, y0, w, h, out);
        }
    }
}

fn line_pos(t: Tile, ax: i64) -> (i64, i64) {
    if ax == 0 {
        (t.1, t.0)
    } else {
        (t.0, t.1)
    }
}

#[derive(Clone, Copy, Debug)]
enum Action {
    B(Tile, i64),
    U(Tile, Tile, i64),
}

type State = (Tile, i64);

#[derive(Clone, Copy)]
struct HeapItem {
    f: f64,
    remaining: f64,
    tie: u64,
    g: f64,
    st: State,
}
impl PartialEq for HeapItem {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for HeapItem {}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for HeapItem {
    fn cmp(&self, o: &Self) -> Ordering {
        o.f.total_cmp(&self.f)
            .then_with(|| o.remaining.total_cmp(&self.remaining))
            .then_with(|| o.tie.cmp(&self.tie))
    }
}

fn state_key(st: &State) -> u64 {
    let ((x, y), d) = *st;
    ((x as u64 & 0x1F_FFFF) << 43) | ((y as u64 & 0x1F_FFFF) << 22) | (d as u64 & 0xF)
}

/// 在给定障碍物上找传送带路线。bounds 为闭区间 (x0, y0, x1, y1)。
pub struct Router<'a> {
    pub data: &'a GameData,
    pub belt: String,
    pub ug: String,
    pub allow_underground: bool,
    pub max_dist: i64,
    pub bounds: (i64, i64, i64, i64),
    bw: usize,
    bh: usize,
    /// 1 = 被实体占用或额外封锁
    hard: Vec<u8>,
    /// 1 = 有别的传送带/分流器往里送料
    inflow: Vec<u8>,
    ug_tiles: FxMap<(i64, i64), Vec<i64>>,
    span_idx: FxMap<(i64, i64), Vec<(i64, i64)>>,
    underground_barriers: FxSet<Tile>,
    heat_cost: bool,
    no_ug_start: bool,
    pub stats: RouterStats,
}

impl<'a> Router<'a> {
    pub fn new(
        data: &'a GameData,
        belt: &str,
        obstacles: &[Entity],
        bounds: (i64, i64, i64, i64),
        blocked: &dyn Blocked,
        allow_underground: bool,
    ) -> Result<Router<'a>> {
        let t0 = Instant::now();
        let ug = data.underground_for(belt)?;
        let max_dist = if allow_underground {
            data.undergrounds.get(&ug).map(|u| u.max_distance).ok_or_else(|| Error::Key(ug.clone()))?
        } else {
            1
        };
        let (x0, y0, x1, y1) = bounds;
        let bw = (x1 - x0 + 1).max(0) as usize;
        let bh = (y1 - y0 + 1).max(0) as usize;
        let mut hard = vec![0u8; bw * bh];
        let mut inflow = vec![0u8; bw * bh];
        let idx = |t: Tile| -> Option<usize> {
            let (dx, dy) = (t.0 - x0, t.1 - y0);
            if dx >= 0 && dy >= 0 && (dx as usize) < bw && (dy as usize) < bh {
                Some(dy as usize * bw + dx as usize)
            } else {
                None
            }
        };
        for e in obstacles {
            for t in e.tiles() {
                if let Some(i) = idx(t) {
                    hard[i] = 1;
                }
            }
        }
        blocked.mark(x0, y0, bw, bh, &mut hard);
        let mut ug_tiles: FxMap<(i64, i64), Vec<i64>> = FxMap::default();
        let mut span_idx: FxMap<(i64, i64), Vec<(i64, i64)>> = FxMap::default();
        for e in obstacles {
            if is_belt(&e.name) {
                if let Some(i) = idx(add1(e.tile(), e.d)) {
                    inflow[i] = 1;
                }
            } else if is_ug(&e.name) {
                if e.is_ug_output() {
                    if let Some(i) = idx(add1(e.tile(), e.d)) {
                        inflow[i] = 1;
                    }
                }
                if e.name == ug {
                    let ax = axis(e.d);
                    let (line, pos) = line_pos(e.tile(), ax);
                    let v = ug_tiles.entry((ax, line)).or_default();
                    if !v.contains(&pos) {
                        v.push(pos);
                    }
                }
            } else if is_splitter(&e.name) {
                for t in e.tiles() {
                    if let Some(i) = idx(add1(t, e.d)) {
                        inflow[i] = 1;
                    }
                }
            } else if is_inserter(&e.name) && data.inserter_of(&e.name).is_some() {
                let (pick, drop) = inserter_tiles(e, data);
                for t in [pick, drop] {
                    if let Some(i) = idx(t) {
                        hard[i] = 1;
                    }
                }
            }
        }
        let (pairs, _) = underground_pairs_ents(obstacles, data);
        for (i, j) in pairs {
            let (a, b) = (&obstacles[i], &obstacles[j]);
            if a.name != ug {
                continue;
            }
            let ax = axis(a.d);
            let (la, pa) = line_pos(a.tile(), ax);
            let (_, pb) = line_pos(b.tile(), ax);
            span_idx.entry((ax, la)).or_default().push((pa.min(pb), pa.max(pb)));
        }
        let stats = RouterStats { build_s: t0.elapsed().as_secs_f64(), ..Default::default() };
        Ok(Router { data, belt: belt.into(), ug, allow_underground, max_dist, bounds, bw, bh, hard, inflow, ug_tiles, span_idx,
            underground_barriers: FxSet::default(), heat_cost: false, no_ug_start: false, stats })
    }

    #[inline(always)]
    fn idx(&self, t: Tile) -> Option<usize> {
        let (dx, dy) = (t.0 - self.bounds.0, t.1 - self.bounds.1);
        if dx >= 0 && dy >= 0 && (dx as usize) < self.bw && (dy as usize) < self.bh {
            Some(dy as usize * self.bw + dx as usize)
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn inside(&self, t: Tile) -> bool {
        self.idx(t).is_some()
    }

    #[inline(always)]
    pub fn free(&self, t: Tile, start: Tile) -> bool {
        match self.idx(t) {
            None => false,
            Some(i) => self.hard[i] == 0 && (t == start || self.inflow[i] == 0),
        }
    }

    fn ug_ok(&self, a: Tile, b: Tile, d: i64) -> bool {
        let ax = axis(d);
        let (line, pa) = line_pos(a, ax);
        let (_, pb) = line_pos(b, ax);
        let (lo, hi) = (pa.min(pb), pa.max(pb));
        if !self.underground_barriers.is_empty() && (lo + 1..hi).any(|p| {
            let tile = if a.0 == b.0 { (a.0, p) } else { (p, a.1) };
            self.underground_barriers.contains(&tile)
        }) {
            return false;
        }
        if let Some(ps) = self.ug_tiles.get(&(ax, line)) {
            if ps.iter().any(|&p| lo < p && p < hi) {
                return false;
            }
        }
        if let Some(sp) = self.span_idx.get(&(ax, line)) {
            if sp.iter().any(|&(slo, shi)| (slo < pa && pa < shi) || (slo < pb && pb < shi)) {
                return false;
            }
        }
        true
    }

    pub(crate) fn set_underground_barriers(&mut self, terrain: FxSet<Tile>) {
        self.underground_barriers = terrain;
    }

    pub(crate) fn set_heat_cost(&mut self, heat_cost: bool) {
        self.heat_cost = heat_cost;
    }

    /// Keep the first route tile a surface belt so an inserter tapping onto it can drop items.
    pub(crate) fn set_no_ug_start(&mut self, no_ug_start: bool) {
        self.no_ug_start = no_ug_start;
    }

    /// 宽松连通预检（区间并查集）。真实路线一定满足这个条件，所以不连通就一定找不到路线。
    pub fn connected(&mut self, start: Tile, goal: Tile) -> bool {
        if start == goal {
            return true;
        }
        let t0 = Instant::now();
        let (Some(si), Some(gi)) = (self.idx(start), self.idx(goal)) else {
            return false;
        };
        // 可落脚图：0 = 可走（起点格即使有来料也可走）
        let mut map: Vec<u8> = self.hard.iter().zip(self.inflow.iter()).map(|(h, f)| *h | *f).collect();
        map[si] = self.hard[si];
        let mut work = SpanWork::default();
        let r = span::connected(self.bw, self.bh, &map, si, gi, self.max_dist as usize, true, &mut work)
            .unwrap_or_else(|| span::connected_bfs(self.bw, self.bh, &map, si, gi, self.max_dist as usize));
        self.stats.precheck_s += t0.elapsed().as_secs_f64();
        self.stats.precheck_result = Some(r);
        r
    }

    fn fmt_bounds(&self) -> String {
        format!("({}, {}, {}, {})", self.bounds.0, self.bounds.1, self.bounds.2, self.bounds.3)
    }

    /// Lower bound on remaining cost. Keep physical underground spans and
    /// landing tiles, while skipping incoming headings and turn costs.
    fn relaxed_distances(&self, start: Tile, goal: Tile) -> Vec<u32> {
        let mut best = vec![u32::MAX; self.bw * self.bh];
        let mut pending = BinaryHeap::new();
        best[self.idx(goal).expect("valid route goal")] = 0;
        pending.push(Reverse((0u32, goal)));
        while let Some(Reverse((cost, tile))) = pending.pop() {
            if best[self.idx(tile).expect("queued tile in bounds")] != cost {
                continue;
            }
            for direction in DIRS4 {
                let mut enqueue = |next, length: i64| {
                    if let Some(index) = self.idx(next) {
                        let next_cost = cost + length as u32;
                        if next_cost < best[index] && self.free(next, start) {
                            best[index] = next_cost;
                            pending.push(Reverse((next_cost, next)));
                        }
                    }
                };
                let adjacent = add1(tile, direction);
                enqueue(adjacent, 1);
                if !self.allow_underground {
                    continue;
                }
                // A through underground step advances past its exit, while a
                // step terminating at the goal may finish at the exit itself.
                for exit in [Some(adjacent), (tile == goal).then_some(tile)].into_iter().flatten() {
                    if !self.free(exit, start) {
                        continue;
                    }
                    for steps in 2..=self.max_dist {
                        let next = add(exit, direction, steps);
                        if !self.inside(next) { break; }
                        if self.ug_ok(next, exit, direction) {
                            enqueue(next, steps + 1);
                        }
                    }
                }
            }
        }
        best
    }

    /// 从 start（物品沿 d_in 方向流进这一格）铺到 goal，goal 上的传送带朝 goal_dir 把物品送出去。
    pub fn route(&mut self, start: Tile, d_in: i64, goal: Tile, goal_dir: i64, max_expand: u64) -> std::result::Result<RouteResult, RouteError> {
        if !self.free(start, start) {
            return Err(RouteError::Route(format!("起点 ({}, {}) 不能放传送带", start.0, start.1)));
        }
        if !self.free(goal, start) {
            return Err(RouteError::Route(format!("终点 ({}, {}) 不能放传送带", goal.0, goal.1)));
        }
        if !self.connected(start, goal) {
            return Err(RouteError::Route(format!(
                "({}, {}) -> ({}, {}) 在范围 {} 内不连通（宽松检查，未展开）",
                start.0,
                start.1,
                goal.0,
                goal.1,
                self.fmt_bounds()
            )));
        }
        let mk = |name: &str, t: Tile, d: i64| -> std::result::Result<Entity, RouteError> {
            make(self.data, name, t.0, t.1, d).map(|e| e.role("route")).map_err(|e| RouteError::Route(e.to_string()))
        };
        if start == goal {
            if d_in == opposite(goal_dir) {
                return Err(RouteError::Route("起点即终点但方向相反".into()));
            }
            return Ok(RouteResult { entities: vec![mk(&self.belt, goal, goal_dir)?], cost: 1.0, belts: 1, undergrounds: 0 });
        }
        let t0 = Instant::now();
        let manhattan = |t: Tile| (t.0 - goal.0).abs() + (t.1 - goal.1).abs();
        let distances = (manhattan(start) >= LONG_ROUTE_DISTANCE).then(|| self.relaxed_distances(start, goal));
        if distances.as_ref().is_some_and(|cost| cost[self.idx(start).unwrap()] == u32::MAX) {
            return Err(RouteError::Route(format!(
                "({}, {}) -> ({}, {}) 在范围 {} 内不连通（传送带与地下口拓扑）",
                start.0, start.1, goal.0, goal.1, self.fmt_bounds()
            )));
        }
        let queued = |st: State, g: f64, tie: u64| {
            let raw = match &distances {
                Some(costs) => costs[self.idx(st.0).expect("queued tile in bounds")] as f64,
                None => manhattan(st.0) as f64,
            };
            // Heat-aware Aquilo costs are ~10-14x the unweighted step unit; keep the
            // heuristic an admissible lower bound for both surface and UG actions.
            let estimate = raw * if self.heat_cost { 8.0 } else { 1.0 };
            HeapItem { f: g + estimate, remaining: if distances.is_some() { estimate } else { 0.0 }, tie, g, st }
        };
        let start_state: State = (start, d_in);
        let mut best: FxMap<u64, f64> = FxMap::default();
        let mut came: FxMap<u64, Option<(State, Action)>> = FxMap::default();
        best.insert(state_key(&start_state), 0.0);
        came.insert(state_key(&start_state), None);
        let mut heap = BinaryHeap::new();
        heap.push(queued(start_state, 0.0, 0));
        let mut tie = 0u64;
        let mut expanded = 0u64;
        let mut final_: Option<(State, Action, f64)> = None;
        while let Some(HeapItem { f, g, st, .. }) = heap.pop() {
            if g > best.get(&state_key(&st)).copied().unwrap_or(f64::INFINITY) + 1e-12 {
                continue;
            }
            if let Some(fin) = &final_ {
                if f >= fin.2 - 1e-12 {
                    break;
                }
            }
            expanded += 1;
            if expanded > max_expand {
                break;
            }
            let (t, din) = st;
            if t == goal {
                if din != opposite(goal_dir) {
                    let step_cost = if self.heat_cost { AQUILO_SURFACE_BELT_COST } else { 1.0 };
                    let turn = if self.heat_cost { 1.0 } else { TURN_COST };
                    let cost = g + step_cost + if goal_dir != din { turn } else { 0.0 };
                    if final_.as_ref().map(|f| cost < f.2).unwrap_or(true) {
                        final_ = Some((st, Action::B(t, goal_dir), cost));
                    }
                }
                continue;
            }
            for dout in DIRS4 {
                if dout == opposite(din) {
                    continue;
                }
                let nt = add1(t, dout);
                if !self.free(nt, start) {
                    continue;
                }
                let ns: State = (nt, dout);
                let step_cost = if self.heat_cost { AQUILO_SURFACE_BELT_COST } else { 1.0 };
                let turn = if self.heat_cost { 1.0 } else { TURN_COST };
                let ng = g + step_cost + if dout != din { turn } else { 0.0 };
                let k = state_key(&ns);
                if ng < best.get(&k).copied().unwrap_or(f64::INFINITY) - 1e-12 {
                    best.insert(k, ng);
                    came.insert(k, Some((st, Action::B(t, dout))));
                    tie += 1;
                    heap.push(queued(ns, ng, tie));
                }
            }
            if self.no_ug_start && t == start {
                continue;
            }
            for k in 2..=self.max_dist {
                let ex = add(t, din, k);
                if !self.inside(ex) {
                    break;
                }
                if !self.free(ex, start) || !self.ug_ok(t, ex, din) {
                    continue;
                }
                let cost_ug = if self.heat_cost {
                    g + AQUILO_UG_PAIR_COST + k as f64 * 0.1
                } else {
                    g + k as f64 + 1.0 + UG_EXTRA
                };
                if ex == goal && din == goal_dir {
                    if final_.as_ref().map(|f| cost_ug < f.2).unwrap_or(true) {
                        final_ = Some((st, Action::U(t, ex, din), cost_ug));
                    }
                    continue;
                }
                let nt = add1(ex, din);
                if !self.free(nt, start) {
                    continue;
                }
                let ns: State = (nt, din);
                let key = state_key(&ns);
                if cost_ug < best.get(&key).copied().unwrap_or(f64::INFINITY) - 1e-12 {
                    best.insert(key, cost_ug);
                    came.insert(key, Some((st, Action::U(t, ex, din))));
                    tie += 1;
                    heap.push(queued(ns, cost_ug, tie));
                }
            }
        }
        self.stats.astar_s += t0.elapsed().as_secs_f64();
        self.stats.expanded += expanded;
        let Some((fst, fact, fcost)) = final_ else {
            return Err(RouteError::Route(format!(
                "({}, {}) -> ({}, {}) 在范围 {} 内找不到路线（展开 {} 个状态）",
                start.0,
                start.1,
                goal.0,
                goal.1,
                self.fmt_bounds(),
                expanded
            )));
        };
        let mut actions = vec![fact];
        let mut cur = came.get(&state_key(&fst)).cloned().flatten();
        while let Some((prev, act)) = cur {
            actions.push(act);
            cur = came.get(&state_key(&prev)).cloned().flatten();
        }
        actions.reverse();
        let mut res = RouteResult { cost: fcost, ..Default::default() };
        let mut used: FxSet<Tile> = FxSet::default();
        for act in actions {
            let tiles: Vec<Tile> = match act {
                Action::B(t, d) => {
                    res.entities.push(mk(&self.belt, t, d)?);
                    res.belts += 1;
                    vec![t]
                }
                Action::U(a, b, d) => {
                    res.entities.push(mk(&self.ug, a, d)?.ug_kind("input"));
                    res.entities.push(mk(&self.ug, b, d)?.ug_kind("output"));
                    res.undergrounds += 1;
                    vec![a, b]
                }
            };
            for t in tiles {
                if !used.insert(t) {
                    return Err(RouteError::SelfCross(t));
                }
            }
        }
        let (_, issues) = underground_pairs_ents(&res.entities, self.data);
        if let Some(i) = issues.first() {
            return Err(RouteError::Route(format!("路线自身地下带冲突：{}", i.detail)));
        }
        Ok(res)
    }
}

pub const DEFAULT_MAX_EXPAND: u64 = 200_000;

/// 找路线；路线自交或全局校验发现冲突时，把出问题的格子封掉再找。validate 返回冲突格子列表。
pub fn route_with_retry(
    data: &GameData,
    belt: &str,
    obstacles: &[Entity],
    bounds: (i64, i64, i64, i64),
    start: Tile,
    d_in: i64,
    goal: Tile,
    goal_dir: i64,
    blocked: &FxSet<Tile>,
    validate: Option<&dyn Fn(&RouteResult) -> Vec<Tile>>,
    attempts: usize,
    allow_underground: bool,
) -> Result<RouteResult> {
    let mut extra: FxSet<Tile> = blocked.clone();
    let mut reason = String::new();
    for _ in 0..attempts {
        let mut r = Router::new(data, belt, obstacles, bounds, &extra, allow_underground)?;
        let res = match r.route(start, d_in, goal, goal_dir, DEFAULT_MAX_EXPAND) {
            Ok(res) => res,
            Err(RouteError::SelfCross(t)) => {
                extra.insert(t);
                reason = format!("路线在 ({}, {}) 自交", t.0, t.1);
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let bad = validate.map(|v| v(&res)).unwrap_or_default();
        if bad.is_empty() {
            return Ok(res);
        }
        let bad: Vec<Tile> = bad.into_iter().filter(|t| *t != start && *t != goal).collect();
        if bad.is_empty() {
            return Err(Error::Named("RouteError".into(), "路线与已有结构冲突，且冲突就在起点/终点上".into()));
        }
        let fmt: Vec<String> = bad.iter().map(|t| format!("({}, {})", t.0, t.1)).collect();
        extra.extend(bad);
        reason = format!("冲突格子 [{}]", fmt.join(", "));
    }
    Err(Error::Named("RouteError".into(), format!("重试 {} 次仍找不到合规路线：{}", attempts, reason)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::templates::base::{E, N, S};
    use crate::rules::gamedata::bundled;

    #[test]
    fn long_route_finds_the_open_end_of_a_wall_within_the_search_budget() {
        let data = bundled();
        let blocked: FxSet<_> = (145..=162)
            .flat_map(|y| (15..=379).map(move |x| (x, y))).collect();
        let mut router = Router::new(&data, "transport-belt", &[], (0, 0, 379, 310), &blocked, true).unwrap();
        let route = router.route((320, 30), S, (320, 280), S, 260_000).unwrap();
        assert!(route.entities.iter().any(|e| e.x < 15));
        assert!(route.entities.iter().all(|e| !blocked.contains(&e.tile())));
        assert!(route.cost >= 860.0);
    }

    #[test]
    fn long_route_can_turn_at_goal_after_an_underground_exit() {
        let data = bundled();
        let blocked: FxSet<_> = (196..199).map(|x| (x, 0)).collect();
        let mut router = Router::new(&data, "transport-belt", &[], (0, 0, 200, 0), &blocked, true).unwrap();
        let route = router.route((0, 0), E, (200, 0), S, 20_000).unwrap();
        let end = route.entities.last().unwrap();
        assert_eq!(end.tile(), (200, 0));
        assert_eq!(end.d, S);
        assert!(route.entities.iter().any(|e| e.tile() == (199, 0) && e.ug.as_deref() == Some("output")));
    }

    #[test]
    fn underground_belt_cannot_cross_lava() {
        let data = crate::rules::gamedata::bundled();
        let blocked = FxSet::from_iter([(6, 0), (7, 0), (8, 0)]);
        let mut router = Router::new(&data, "transport-belt", &[], (0, 0, 14, 0), &blocked, true).unwrap();
        assert!(router.route((0, 0), E, (14, 0), E, 5000).is_ok());

        router.set_underground_barriers(blocked.clone());

        assert!(router.route((0, 0), E, (14, 0), E, 5000).is_err());
    }

    #[test]
    fn straight_and_tunnel() {
        let d = bundled();
        let none: FxSet<Tile> = FxSet::default();
        let mut r = Router::new(&d, "transport-belt", &[], (0, 0, 20, 10), &none, true).unwrap();
        let res = r.route((0, 5), E, (10, 5), E, DEFAULT_MAX_EXPAND).unwrap();
        assert_eq!(res.belts, 11);
        assert_eq!(res.undergrounds, 0);
        // 墙挡住：竖墙 x=5，y=0..10（全挡），需要地下带
        let wall: Vec<Entity> = (0..=10).map(|y| Entity::new("stone-wall", 5, y, 1, 1, N)).collect();
        let mut r = Router::new(&d, "transport-belt", &wall, (0, 0, 20, 10), &none, true).unwrap();
        let res = r.route((0, 5), E, (10, 5), E, DEFAULT_MAX_EXPAND).unwrap();
        assert_eq!(res.undergrounds, 1);
        // 不允许地下带时不连通
        let mut r = Router::new(&d, "transport-belt", &wall, (0, 0, 20, 10), &none, false).unwrap();
        let err = r.route((0, 5), E, (10, 5), S, DEFAULT_MAX_EXPAND).unwrap_err();
        assert!(err.to_string().contains("不连通"));
    }
}
