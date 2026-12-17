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
use std::cell::Cell;
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

thread_local! {
    static ASTAR_CALLS: Cell<u64> = const { Cell::new(0) };
}

pub fn astar_call_count() -> u64 {
    ASTAR_CALLS.with(Cell::get)
}

pub fn reset_astar_call_count() {
    ASTAR_CALLS.with(|c| c.set(0));
}

pub const TURN_COST: f64 = 0.5;
pub const UG_EXTRA: f64 = 0.5;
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
    pub reach_s: f64,
    pub reach_calls: u64,
    pub reach_cache_hits: u64,
    pub count_s: f64,
    pub count_calls: u64,
    pub count_cache_hits: u64,
    pub astar_calls: u64,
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
    reach_cache: FxMap<(Tile, i64), Arc<Vec<u8>>>,
    map_digest: Option<(u64, u64)>,
    pub stats: RouterStats,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ReachKey {
    bounds: (i64, i64, i64, i64),
    max_dist: i64,
    allow_underground: bool,
    goal: Tile,
    goal_dir: i64,
    digest: (u64, u64),
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ForwardKey {
    reach: ReachKey,
    start: Tile,
    d_in: i64,
    max_expand: u64,
}

static SHARED_REACH_CACHE: OnceLock<Mutex<HashMap<ReachKey, Arc<Vec<u8>>>>> = OnceLock::new();
static SHARED_COUNT_CACHE: OnceLock<Mutex<HashMap<ForwardKey, Option<u64>>>> = OnceLock::new();

fn mix_pair(a: &mut FxHasher, b: &mut FxHasher, v: u64) {
    a.write_u64(v);
    b.write_u64(v);
}

fn hash_bytes_pair(a: &mut FxHasher, b: &mut FxHasher, bytes: &[u8]) {
    for chunk in bytes.chunks(8) {
        let mut word = [0u8; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        mix_pair(a, b, u64::from_le_bytes(word));
    }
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
            underground_barriers: FxSet::default(), reach_cache: FxMap::default(), map_digest: None, stats })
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
        self.reach_cache.clear();
        self.map_digest = None;
    }

    fn graph_digest(&mut self) -> (u64, u64) {
        if let Some(d) = self.map_digest {
            return d;
        }
        let mut a = FxHasher::default();
        let mut b = FxHasher::default();
        mix_pair(&mut a, &mut b, 0x9E37_79B9_7F4A_7C15);
        for v in [
            self.bounds.0 as u64, self.bounds.1 as u64, self.bounds.2 as u64, self.bounds.3 as u64,
            self.bw as u64, self.bh as u64, self.max_dist as u64, self.allow_underground as u64,
        ] {
            mix_pair(&mut a, &mut b, v);
        }
        hash_bytes_pair(&mut a, &mut b, self.belt.as_bytes());
        mix_pair(&mut a, &mut b, 0xFFFF_FFFF);
        hash_bytes_pair(&mut a, &mut b, self.ug.as_bytes());
        hash_bytes_pair(&mut a, &mut b, &self.hard);
        hash_bytes_pair(&mut a, &mut b, &self.inflow);
        let mut barriers: Vec<Tile> = self.underground_barriers.iter().copied().collect();
        barriers.sort_unstable();
        mix_pair(&mut a, &mut b, barriers.len() as u64);
        for (x, y) in barriers {
            mix_pair(&mut a, &mut b, x as u64);
            mix_pair(&mut a, &mut b, y as u64);
        }
        let mut ug_keys: Vec<(i64, i64)> = self.ug_tiles.keys().copied().collect();
        ug_keys.sort_unstable();
        mix_pair(&mut a, &mut b, ug_keys.len() as u64);
        for key in ug_keys {
            mix_pair(&mut a, &mut b, key.0 as u64);
            mix_pair(&mut a, &mut b, key.1 as u64);
            let mut vals = self.ug_tiles[&key].clone();
            vals.sort_unstable();
            mix_pair(&mut a, &mut b, vals.len() as u64);
            for v in vals {
                mix_pair(&mut a, &mut b, v as u64);
            }
        }
        let mut span_keys: Vec<(i64, i64)> = self.span_idx.keys().copied().collect();
        span_keys.sort_unstable();
        mix_pair(&mut a, &mut b, span_keys.len() as u64);
        for key in span_keys {
            mix_pair(&mut a, &mut b, key.0 as u64);
            mix_pair(&mut a, &mut b, key.1 as u64);
            let mut vals = self.span_idx[&key].clone();
            vals.sort_unstable();
            mix_pair(&mut a, &mut b, vals.len() as u64);
            for (lo, hi) in vals {
                mix_pair(&mut a, &mut b, lo as u64);
                mix_pair(&mut a, &mut b, hi as u64);
            }
        }
        let d = (a.finish(), b.finish());
        self.map_digest = Some(d);
        d
    }

    fn reach_key(&mut self, goal: Tile, goal_dir: i64) -> ReachKey {
        let digest = self.graph_digest();
        ReachKey {
            bounds: self.bounds,
            max_dist: self.max_dist,
            allow_underground: self.allow_underground,
            goal,
            goal_dir,
            digest,
        }
    }

    fn dir_slot(d: i64) -> Option<usize> {
        match d {
            0 => Some(0),
            4 => Some(1),
            8 => Some(2),
            12 => Some(3),
            _ => None,
        }
    }

    fn fill_free_idx(&self, i: usize) -> bool {
        // Ignore inflow in the shared reachability fill: A* ignores inflow on
        // the start tile, and allowing inflow tiles makes the fill a superset
        // of any start's A* graph, so "unreachable" is always sound.
        self.hard[i] == 0
    }

    /// Reverse flood fill over the same directed state graph as A*: a state bit
    /// `(tile, direction)` is set when a belt route from that state can finish at
    /// `goal` (with `goal_dir`). Underground hops, their tier span, barriers and
    /// existing underground spans are respected. One fill answers every start in
    /// this map window for this goal; `route` caches it for later calls on the
    /// same Router.
    fn compute_reverse_reachable(&self, goal: Tile, goal_dir: i64) -> Vec<u8> {
        let n = self.bw * self.bh;
        let mut reach = vec![0u8; n];
        let Some(gi) = self.idx(goal) else { return reach; };
        if !self.fill_free_idx(gi) {
            return reach;
        }
        let mut queue: Vec<u32> = Vec::new();
        let push = |reach: &mut [u8], queue: &mut Vec<u32>, i: usize, di: usize| {
            let bit = 1u8 << di;
            if reach[i] & bit == 0 {
                reach[i] |= bit;
                queue.push((i * 4 + di) as u32);
            }
        };
        let opp_goal = opposite(goal_dir);
        for di in 0..4 {
            if DIRS4[di] != opp_goal {
                push(&mut reach, &mut queue, gi, di);
            }
        }
        if let Some(di_goal) = Self::dir_slot(goal_dir) {
            for k in 2..=self.max_dist {
                let pt = add(goal, opposite(goal_dir), k);
                let Some(pi) = self.idx(pt) else { break; };
                if self.fill_free_idx(pi) && self.ug_ok(pt, goal, goal_dir) {
                    push(&mut reach, &mut queue, pi, di_goal);
                }
            }
        }
        let mut head = 0usize;
        while head < queue.len() {
            let code = queue[head];
            head += 1;
            let idx = (code / 4) as usize;
            let di = (code % 4) as usize;
            let d = DIRS4[di];
            let t = (
                self.bounds.0 + (idx % self.bw) as i64,
                self.bounds.1 + (idx / self.bw) as i64,
            );
            // Belt predecessor state: enters `t` moving `d` from `t - d`.
            let pt = add(t, opposite(d), 1);
            if let Some(pi) = self.idx(pt) {
                if pi != gi && self.fill_free_idx(pi) {
                    let no = opposite(d);
                    for pdi in 0..4 {
                        if DIRS4[pdi] != no {
                            push(&mut reach, &mut queue, pi, pdi);
                        }
                    }
                }
            }
            // Underground predecessor state: travels straight `d`, exits at
            // `ex = t - d`, landing on `t`.
            let ex = add(t, opposite(d), 1);
            if let Some(ei) = self.idx(ex) {
                if self.fill_free_idx(ei) {
                    for k in 2..=self.max_dist {
                        let pt = add(t, opposite(d), k + 1);
                        let Some(pi) = self.idx(pt) else { break; };
                        if pi == gi || !self.fill_free_idx(pi) {
                            continue;
                        }
                        if !(ex == goal && d == goal_dir) && self.ug_ok(pt, ex, d) {
                            push(&mut reach, &mut queue, pi, di);
                        }
                    }
                }
            }
        }
        reach
    }

    fn reverse_reachable(&mut self, goal: Tile, goal_dir: i64) -> Arc<Vec<u8>> {
        let key = (goal, goal_dir);
        if let Some(v) = self.reach_cache.get(&key) {
            self.stats.reach_cache_hits += 1;
            return v.clone();
        }
        let shared_key = self.reach_key(goal, goal_dir);
        if let Some(v) = SHARED_REACH_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .ok()
            .and_then(|cache| cache.get(&shared_key).cloned())
        {
            self.stats.reach_cache_hits += 1;
            self.reach_cache.insert(key, v.clone());
            return v;
        }
        let t0 = Instant::now();
        let v = Arc::new(self.compute_reverse_reachable(goal, goal_dir));
        self.stats.reach_s += t0.elapsed().as_secs_f64();
        self.stats.reach_calls += 1;
        if let Ok(mut cache) = SHARED_REACH_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
        {
            if cache.len() >= 64 {
                cache.clear();
            }
            cache.insert(shared_key, v.clone());
        }
        self.reach_cache.insert(key, v.clone());
        v
    }

    fn state_reachable(&self, reach: &[u8], start: Tile, d_in: i64) -> Option<bool> {
        let si = self.idx(start)?;
        if self.hard[si] != 0 {
            return None;
        }
        let di = Self::dir_slot(d_in)?;
        Some(reach[si] & (1u8 << di) != 0)
    }

    fn forward_unreachable_expanded(
        &mut self,
        start: Tile,
        d_in: i64,
        goal: Tile,
        goal_dir: i64,
        max_expand: u64,
    ) -> Option<u64> {
        let shared_key = ForwardKey {
            reach: self.reach_key(goal, goal_dir),
            start,
            d_in,
            max_expand,
        };
        if let Some(v) = SHARED_COUNT_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .ok()
            .and_then(|cache| cache.get(&shared_key).copied())
        {
            self.stats.count_cache_hits += 1;
            return v;
        }
        let t0 = Instant::now();
        let v = self.compute_forward_unreachable_expanded(start, d_in, goal, goal_dir, max_expand);
        self.stats.count_s += t0.elapsed().as_secs_f64();
        self.stats.count_calls += 1;
        if let Ok(mut cache) = SHARED_COUNT_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
        {
            if cache.len() >= 256 {
                cache.clear();
            }
            cache.insert(shared_key, v);
        }
        v
    }

    /// Dense forward flood fill matching A*'s transition graph. Returns the exact
    /// A* expanded-state count when no route can finish, or None when a route
    /// exists (caller then runs A* unchanged to keep route choice identical).
    fn compute_forward_unreachable_expanded(
        &self,
        start: Tile,
        d_in: i64,
        goal: Tile,
        goal_dir: i64,
        max_expand: u64,
    ) -> Option<u64> {
        let si = self.idx(start)?;
        let di0 = Self::dir_slot(d_in)?;
        if !self.free(start, start) {
            return None;
        }
        let n = self.bw * self.bh;
        let mut seen = vec![0u8; n];
        let mut queue: Vec<u32> = Vec::new();
        seen[si] |= 1u8 << di0;
        queue.push((si * 4 + di0) as u32);
        let mut head = 0usize;
        let mut expanded = 0u64;
        let opp_goal = opposite(goal_dir);
        while head < queue.len() {
            let code = queue[head];
            head += 1;
            expanded += 1;
            if expanded > max_expand {
                return Some(max_expand + 1);
            }
            let idx = (code / 4) as usize;
            let di = (code % 4) as usize;
            let d = DIRS4[di];
            let t = (
                self.bounds.0 + (idx % self.bw) as i64,
                self.bounds.1 + (idx / self.bw) as i64,
            );
            if t == goal {
                if d != opp_goal {
                    return None;
                }
                continue;
            }
            for dout in DIRS4 {
                if dout == opposite(d) {
                    continue;
                }
                let nt = add1(t, dout);
                if !self.free(nt, start) {
                    continue;
                }
                let (Some(ni), Some(ndi)) = (self.idx(nt), Self::dir_slot(dout)) else { continue; };
                let bit = 1u8 << ndi;
                if seen[ni] & bit == 0 {
                    seen[ni] |= bit;
                    queue.push((ni * 4 + ndi) as u32);
                }
            }
            for k in 2..=self.max_dist {
                let ex = add(t, d, k);
                if !self.inside(ex) {
                    break;
                }
                if !self.free(ex, start) || !self.ug_ok(t, ex, d) {
                    continue;
                }
                if ex == goal && d == goal_dir {
                    return None;
                }
                let nt = add1(ex, d);
                if !self.free(nt, start) {
                    continue;
                }
                let Some(ni) = self.idx(nt) else { continue; };
                let bit = 1u8 << di;
                if seen[ni] & bit == 0 {
                    seen[ni] |= bit;
                    queue.push((ni * 4 + di) as u32);
                }
            }
        }
        Some(expanded)
    }

    fn unreachable_error(&self, start: Tile, goal: Tile, expanded: u64) -> String {
        format!(
            "({}, {}) -> ({}, {}) 在范围 {} 内找不到路线（展开 {} 个状态）",
            start.0, start.1, goal.0, goal.1, self.fmt_bounds(), expanded
        )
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
        let reach = self.reverse_reachable(goal, goal_dir);
        if self.state_reachable(&reach, start, d_in) == Some(false) {
            let tc = Instant::now();
            let expanded = self.forward_unreachable_expanded(start, d_in, goal, goal_dir, max_expand);
            self.stats.count_s += tc.elapsed().as_secs_f64();
            self.stats.count_calls += 1;
            if let Some(n) = expanded {
                return Err(RouteError::Route(self.unreachable_error(start, goal, n)));
            }
        }
        ASTAR_CALLS.with(|c| c.set(c.get() + 1));
        self.stats.astar_calls += 1;
        let queued = |st: State, g: f64, tie: u64| {
            let estimate = match &distances {
                Some(costs) => costs[self.idx(st.0).expect("queued tile in bounds")] as f64,
                None => manhattan(st.0) as f64,
            };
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
                    let cost = g + 1.0 + if goal_dir != din { TURN_COST } else { 0.0 };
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
                let ng = g + 1.0 + if dout != din { TURN_COST } else { 0.0 };
                let k = state_key(&ns);
                if ng < best.get(&k).copied().unwrap_or(f64::INFINITY) - 1e-12 {
                    best.insert(k, ng);
                    came.insert(k, Some((st, Action::B(t, dout))));
                    tie += 1;
                    heap.push(queued(ns, ng, tie));
                }
            }
            for k in 2..=self.max_dist {
                let ex = add(t, din, k);
                if !self.inside(ex) {
                    break;
                }
                if !self.free(ex, start) || !self.ug_ok(t, ex, din) {
                    continue;
                }
                let cost_ug = g + k as f64 + 1.0 + UG_EXTRA;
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

    fn reference_expanded(
        router: &Router,
        start: Tile,
        d_in: i64,
        goal: Tile,
        goal_dir: i64,
        max_expand: u64,
    ) -> Option<u64> {
        use std::collections::{HashSet, VecDeque};
        let mut seen: HashSet<(Tile, i64)> = HashSet::new();
        let mut queue: VecDeque<(Tile, i64)> = VecDeque::new();
        seen.insert((start, d_in));
        queue.push_back((start, d_in));
        let mut expanded = 0u64;
        while let Some((t, d)) = queue.pop_front() {
            expanded += 1;
            if expanded > max_expand {
                return Some(max_expand + 1);
            }
            if t == goal {
                if d != opposite(goal_dir) {
                    return None;
                }
                continue;
            }
            for dout in DIRS4 {
                if dout == opposite(d) {
                    continue;
                }
                let nt = add1(t, dout);
                if !router.free(nt, start) {
                    continue;
                }
                if seen.insert((nt, dout)) {
                    queue.push_back((nt, dout));
                }
            }
            for k in 2..=router.max_dist {
                let ex = add(t, d, k);
                if !router.inside(ex) {
                    break;
                }
                if !router.free(ex, start) || !router.ug_ok(t, ex, d) {
                    continue;
                }
                if ex == goal && d == goal_dir {
                    return None;
                }
                let nt = add1(ex, d);
                if !router.free(nt, start) {
                    continue;
                }
                if seen.insert((nt, d)) {
                    queue.push_back((nt, d));
                }
            }
        }
        Some(expanded)
    }

    #[test]
    fn unreachable_route_keeps_exact_astar_error_and_respects_budget() {
        let data = bundled();
        let wall: FxSet<Tile> = (0..=40).flat_map(|y| [(10, y), (11, y)]).collect();
        let mut router = Router::new(&data, "transport-belt", &[], (0, 0, 60, 40), &wall, true).unwrap();
        router.set_underground_barriers(wall);
        let want = reference_expanded(&router, (25, 20), E, (1, 20), E, DEFAULT_MAX_EXPAND).unwrap();
        let err = router.route((25, 20), E, (1, 20), E, DEFAULT_MAX_EXPAND).unwrap_err().to_string();
        assert_eq!(
            err,
            format!(
                "(25, 20) -> (1, 20) 在范围 (0, 0, 60, 40) 内找不到路线（展开 {} 个状态）",
                want
            )
        );
        let err = router.route((25, 20), E, (1, 20), E, 1000).unwrap_err().to_string();
        assert!(err.ends_with("展开 1001 个状态）"), "{err}");
    }

    #[test]
    fn routing_precheck_matches_reference_on_small_maps() {
        let data = bundled();
        let mut seed = 0x9e37_79b9u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as i64
        };
        for _case in 0..24 {
            let (w, h) = (9i64, 7i64);
            let mut blocked: FxSet<Tile> = FxSet::default();
            let mut barriers: FxSet<Tile> = FxSet::default();
            for y in 0..h {
                for x in 0..w {
                    if next() % 100 < 24 {
                        blocked.insert((x, y));
                    } else if next() % 100 < 8 {
                        barriers.insert((x, y));
                    }
                }
            }
            let free_tiles: Vec<Tile> = (0..h).flat_map(|y| (0..w).map(move |x| (x, y)))
                .filter(|t| !blocked.contains(t) && !barriers.contains(t))
                .collect();
            if free_tiles.len() < 4 {
                continue;
            }
            for &allow_underground in &[false, true] {
                let mut router = Router::new(&data, "transport-belt", &[], (0, 0, w - 1, h - 1), &blocked, allow_underground).unwrap();
                router.set_underground_barriers(barriers.clone());
                let goal = free_tiles[(next() as usize) % free_tiles.len()];
                let goal_dir = DIRS4[(next() as usize) % 4];
                for &start in free_tiles.iter().take(12) {
                    if start == goal {
                        continue;
                    }
                    for &d_in in &DIRS4 {
                        let connected = router.connected(start, goal);
                        let reference = reference_expanded(&router, start, d_in, goal, goal_dir, DEFAULT_MAX_EXPAND);
                        let got = router.route(start, d_in, goal, goal_dir, DEFAULT_MAX_EXPAND);
                        if !connected {
                            let msg = got.expect_err("span precheck rejects disconnected map").to_string();
                            assert!(msg.contains("宽松检查"), "{msg}");
                            continue;
                        }
                        match reference {
                            None => {
                                if let Err(RouteError::Route(msg)) = &got {
                                    assert!(
                                        !msg.contains("找不到路线（展开"),
                                        "reachable state was rejected by precheck: {msg}"
                                    );
                                }
                            }
                            Some(expanded) => {
                                let msg = got.expect_err("reference says unreachable").to_string();
                                let want = format!(
                                    "({}, {}) -> ({}, {}) 在范围 {} 内找不到路线（展开 {} 个状态）",
                                    start.0, start.1, goal.0, goal.1, router.fmt_bounds(), expanded
                                );
                                assert_eq!(msg, want);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn reverse_reachability_fill_is_cached_for_other_starts_in_window() {
        let data = bundled();
        let none: FxSet<Tile> = FxSet::default();
        let mut router = Router::new(&data, "transport-belt", &[], (10000, 10000, 10020, 10010), &none, true).unwrap();
        assert!(router.route((10000, 10005), E, (10015, 10005), E, DEFAULT_MAX_EXPAND).is_ok());
        assert!(router.route((10000, 10000), E, (10015, 10005), E, DEFAULT_MAX_EXPAND).is_ok());
        assert_eq!(router.stats.reach_calls, 1);
        assert_eq!(router.stats.reach_cache_hits, 1);
    }
}
