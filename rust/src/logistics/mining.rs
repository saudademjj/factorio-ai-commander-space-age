//! 原料供给：在矿区建采矿场，把矿/煤用传送带送到产线或电站的外部输入口，电线杆沿传送带接回电网。
//!
//! - 单一原料口：一座矿场，一条带直接送到口外那一格；
//! - 矿 + 煤混合口：口外一格放朝口的直带 M，矿/煤从两侧侧插；
//! - 共用煤线：燃料腿先找已建纯煤带分接（电力机械臂抓到新支线），沿上游核对余量；找不到才新开煤矿；
//! - 选址只在最近几个矿簇里找；所有新实体离线算好再整体 check_placement，冲突就封格重算，最后原子施工；
//! - 同一个口失败后短时间内复查冲突仍在就直接返回上次结果（_FAILED 缓存）。

use super::base::{dist_f, dist_i, host_capability, is_tile_in_boxes, read_store_blob, write_store_blob, Box4, CommitArgs, LogisticsContext};
use crate::core::timing;
use crate::core::utils::{as_f64, as_i64, as_str_lossy, lua_list, py_repr, py_round, py_round0, py_str_repr, py_tuple_repr, truthy, Error, Json, Map, Result, Tile};
use crate::geometry::bus_layout::{BusManager, BusState};
use crate::geometry::routers::belt_router::{FxSet, RouteError, Router};
use crate::geometry::templates::base::{add, inserter_tiles, is_belt, is_splitter, is_ug, make, opposite, Entity, Layout, E, N, S, W};
use crate::geometry::templates::bus_tap::{cross_entities, BusGeom, GROUP, GROUP_PITCH};
use crate::geometry::templates::mining::{build_two_row_mine, drill_kw, drill_rate, drills_for, left_of, mining_area, orient, right_of, MineSpec, ORIENTATIONS};
use crate::geometry::templates::sa_mining::{big_drill_rate, big_drills_for, big_mining_area, build_big_mine, BigMineSpec, BIG_DRILL, BIG_DRILL_KW};
use crate::perception::scanner::{is_free_ch, Grid};
use crate::rules::gamedata::GameData;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

pub const FUEL_ITEMS: [&str; 3] = ["coal", "wood", "solid-fuel"];
pub const SITE_WINDOW: i64 = 96;
const MINE_RADIUS: i64 = 512;
const WIDE_MINE_RADIUS: i64 = 768;
pub const ROUTE_PADS: [i64; 2] = [24, 64];
pub const MAX_EXPAND: u64 = 600000;
pub const WIDE_PAD: i64 = 24;
const MAX_ROUTE_DETOUR: i64 = 480;
pub const EXIT_MIN: usize = 24;
pub const MINE_SITES: usize = 6;
pub const TRIED_PAD: i64 = 64;
pub const SPLIT_MIN: i64 = 2;
pub const SPLIT_EXTRA: usize = 3;
pub const GEO_CELL: i64 = 4;
pub const GEO_REACH: i64 = 832;
pub const UNREACHABLE_BELT_EST: f64 = 100_000.0;
pub const TAP_FACTOR: f64 = 0.5;
pub const TAP_SOURCES: usize = 60;
pub const GATE_MIN: i64 = 3;
pub const MINE_LIFE_H: f64 = 8.0;
const MINE_LIFE_MIN_H: f64 = 2.0;
const NEST_ROUTE_CLEAR: i64 = 36;
pub const RESERVE_TRIES: usize = 3;
pub const LOW_LIFE_H: f64 = 2.0;
pub const GATE_REACH: f64 = 8.0;
pub const TAP_DETOUR: (f64, f64) = (1.5, 20.0);
pub const NEST_CLUSTERS: usize = 6;
/// 每次选址最多对前 N 个按绕障距离排序的矿簇做 RCON 细扫（含无敌人模式，防止失败路径扫描爆炸）。
pub const MAX_SCAN_CLUSTERS: usize = 6;
/// Fulgora 群岛地图最近若干矿簇常落在隔海岛屿上，需与 max_sites=16 匹配的细扫预算才能触及同岛矿点。
pub const FULGORA_SCAN_CLUSTERS: usize = 16;
/// 选址评分中单座矿场的固定路线开销（防止极小远矿压过正常规模矿场，并支持分支限界早停）。
pub const SITE_ROUTE_OVERHEAD: f64 = 60.0;
/// 缩减钻机台数或补充矿场时，拒绝“过远且低产”的劣质小矿点（如 2 台钻机拉 733 格带）。
pub const REMOTE_MICRO_DIST: f64 = 420.0;
pub const MAX_TILES_PER_RATE: f64 = 380.0;
/// 补矿接回旧送料腿时，备选汇入口之间的最小曼哈顿间距（避免连续尝试同一阻塞段的相邻格）。
pub const JOIN_GOAL_SPACING: i64 = 16;
pub const OBSTACLE_EXTRA_TRIES: usize = 3;
pub const CLIFF_PAD: i64 = 1;
pub const CLIFF_SCAN: i64 = 12;
pub const POLE_MOVE_RADIUS: i64 = 4;
pub const FAIL_TTL_S: f64 = 1200.0;
pub const ROUTE_FAIL_TTL_S: f64 = 600.0;

/// 带子旁边放杆子的候选偏移：先贴边，再隔一格。
pub const RING: [(i64, i64); 20] = [
    (1, 0), (-1, 0), (0, 1), (0, -1), (1, 1), (-1, -1), (1, -1), (-1, 1),
    (2, 0), (-2, 0), (0, 2), (0, -2), (2, 1), (2, -1), (-2, 1), (-2, -1), (1, 2), (-1, 2), (1, -2), (-1, -2),
];

type TS = FxSet<Tile>;

/// 带固定开销的单台钻机等效成本（越小越好）。
fn site_cost(site_score: f64, drills: i64) -> f64 {
    (site_score.max(0.0) + SITE_ROUTE_OVERHEAD) / drills.max(1) as f64
}

/// 识别劣质远矿（例如因大矿放不下而退化到 2 台钻机却要拉 733 格超长传送带）。
fn is_degenerate_remote_micro_mine(
    requested_drills: i64,
    actual_drills: i64,
    site_score: f64,
    rate: f64,
    supplemental: bool,
) -> bool {
    let shrunk_or_extra = supplemental || actual_drills < requested_drills;
    shrunk_or_extra
        && site_score > REMOTE_MICRO_DIST
        && rate > 1e-6
        && (site_score / rate) > MAX_TILES_PER_RATE
}

/// 粗检一个矿簇外框是否已被 `avoid`（例如先前 `不连通` 重试排除的失败矿点）完全覆盖；
/// 已整体排除的簇不应再占用 `scan_cap` 细扫名额。
fn cluster_box_avoided(cbox: (i64, i64, i64, i64), avoid: &TS) -> bool {
    if avoid.is_empty() {
        return false;
    }
    let (bx0, by0, bx1, by1) = cbox;
    let w = (bx1 - bx0 + 1).max(0);
    let h = (by1 - by0 + 1).max(0);
    if w == 0 || h == 0 || w.saturating_mul(h) > 16384 {
        return false;
    }
    for x in bx0..=bx1 {
        for y in by0..=by1 {
            if !avoid.contains(&(x, y)) {
                return false;
            }
        }
    }
    true
}

/// 预检 `scan_grid` 前的数学下界：窗口内未被 `avoid` 排除的目标矿格若连这个数都不到，必然放不下。
fn min_required_ore_tiles(
    drills: i64,
    drill_name: &str,
    require_full_footprint: bool,
    data: &GameData,
) -> usize {
    let drills = drills.max(1) as usize;
    if require_full_footprint {
        let (w, h) = data.size_of(drill_name).unwrap_or((3, 3));
        drills.saturating_mul((w.max(1) * h.max(1)) as usize)
    } else {
        // 3×3 电动钻机 5×5 采矿区至多 4 台共格；5×5 大型钻机 13×13 采矿区至多 9 台共格。
        let share = if drill_name == BIG_DRILL { 9 } else { 4 };
        drills.div_ceil(share).max(1)
    }
}

/// 从旧送料腿备选接回点里挑选空间分散的候选（先近后远，尽量错开同一阻塞段）。
fn select_spaced_join_goals(
    goals: &[(Tile, i64)],
    from: Tile,
    max_goals: usize,
    min_spacing: i64,
) -> Vec<(Tile, i64)> {
    if goals.is_empty() || max_goals == 0 {
        return Vec::new();
    }
    let mut ranked: Vec<(i64, Tile, i64)> = goals
        .iter()
        .map(|&(t, d)| ((t.0 - from.0).abs() + (t.1 - from.1).abs(), t, d))
        .collect();
    ranked.sort_unstable_by_key(|&(dist, t, d)| (dist, t, d));
    let mut picked: Vec<(Tile, i64)> = Vec::with_capacity(max_goals.min(ranked.len()));
    let mut deferred: Vec<(Tile, i64)> = Vec::new();
    for &(_, t, d) in &ranked {
        if picked.len() >= max_goals {
            break;
        }
        let far_enough = picked.iter().all(|&(pt, _)| {
            (pt.0 - t.0).abs() + (pt.1 - t.1).abs() >= min_spacing
        });
        if far_enough {
            picked.push((t, d));
        } else {
            deferred.push((t, d));
        }
    }
    for cand in deferred {
        if picked.len() >= max_goals {
            break;
        }
        picked.push(cand);
    }
    picked
}

/// 统计采矿区内的目标矿储量，并检出任何落在采矿区内的异种固体矿（防混矿进入炉口/产线）。
fn inspect_mining_area_purity(
    entities: &[Json],
    area: &HashSet<Tile>,
    item: &str,
    data: &GameData,
) -> (i64, Vec<Tile>) {
    let mut seen_target: HashSet<Tile> = HashSet::new();
    let mut seen_foreign: HashSet<Tile> = HashSet::new();
    let mut total = 0i64;
    let mut foreign = Vec::new();
    for e in entities {
        let (Some(x), Some(y)) = (e.get("x").and_then(as_f64), e.get("y").and_then(as_f64)) else {
            continue;
        };
        let t = (x.floor() as i64, y.floor() as i64);
        if !area.contains(&t) {
            continue;
        }
        let name = e.get("name").and_then(Value::as_str).unwrap_or("");
        if name == item {
            if seen_target.insert(t) {
                total += e
                    .get("amount")
                    .filter(|v| truthy(v))
                    .and_then(as_i64)
                    .unwrap_or(0);
            }
        } else if !name.is_empty() && !data.is_fluid(name) && seen_foreign.insert(t) {
            foreign.push(t);
        }
    }
    foreign.sort_unstable();
    (total, foreign)
}

/// 计算旧送料腿上允许并入新矿场带的全部候选格（兼容地下带出口后的直带，且自动去重）。
fn join_goals_for_record(rec: &SupplyRec, item: &str, taken: &HashSet<Tile>) -> Vec<(Tile, i64)> {
    let Some(feed) = rec.feeds.get(item) else {
        return Vec::new();
    };
    let own: HashSet<Tile> = feed.tiles.iter().copied().collect();
    let belts: HashMap<Tile, &Entity> = rec
        .entities
        .iter()
        .filter(|e| is_belt(&e.name))
        .map(|e| (e.tile(), e))
        .collect();
    let ug_outs: HashMap<Tile, &Entity> = rec
        .entities
        .iter()
        .filter(|e| is_ug(&e.name) && e.is_ug_output())
        .map(|e| (e.tile(), e))
        .collect();
    let mut out = Vec::new();
    let mut push_unique = |cand: (Tile, i64)| {
        if !taken.contains(&cand.0) && !out.contains(&cand) {
            out.push(cand);
        }
    };
    for t in &feed.tiles {
        let Some(e) = belts.get(t) else { continue };
        let back = add(*t, opposite(e.d), 1);
        match belts.get(&back) {
            Some(b) if own.contains(&back) && b.d == e.d => {
                for side in [left_of(e.d), right_of(e.d)] {
                    push_unique((add(*t, side, 1), opposite(side)));
                }
            }
            None => {
                if ug_outs.get(&back).is_some_and(|u| u.d == e.d) {
                    for side in [left_of(e.d), right_of(e.d)] {
                        push_unique((add(*t, side, 1), opposite(side)));
                    }
                } else {
                    push_unique((back, e.d));
                }
            }
            _ => {}
        }
    }
    out
}

/// 返回某条送料记录中属于 `item` 的纯净可分接带格（排除其他物品腿与混料合并格）。
fn pure_tap_tiles(rec: &SupplyRec, item: &str) -> Vec<Tile> {
    let Some(f) = rec.feeds.get(item) else {
        return Vec::new();
    };
    let other_tiles: HashSet<Tile> = rec
        .feeds
        .iter()
        .filter(|(k, _)| k.as_str() != item)
        .flat_map(|(_, other)| other.tiles.iter().copied())
        .chain((rec.items.len() > 1).then_some(rec.target))
        .collect();
    f.tiles
        .iter()
        .copied()
        .filter(|t| !other_tiles.contains(t))
        .collect()
}

/// 旧送料腿无法从上游回接时的末端旁路接入点：
/// - 单物品线：允许直接侧插或直连到 `rec.target`（受 `port_access` 放行）；
/// - 混合线（矿+煤）：只允许接入该物品专用腿的末端格，严禁直接插进 `rec.target` 合并格或另一条腿，避免混矿。
fn bypass_join_goals(rec: &SupplyRec, item: &str, taken: &HashSet<Tile>) -> Vec<(Tile, i64)> {
    let mut out = Vec::new();
    let mut push_unique = |cand: (Tile, i64)| {
        if !taken.contains(&cand.0) && !out.contains(&cand) {
            out.push(cand);
        }
    };
    let belts: HashMap<Tile, &Entity> = rec
        .entities
        .iter()
        .filter(|e| is_belt(&e.name))
        .map(|e| (e.tile(), e))
        .collect();
    if rec.items.len() == 1 && rec.items[0] == item {
        let tgt = rec.target;
        let dir = belts.get(&tgt).map(|e| e.d).unwrap_or(rec.d);
        for side in [left_of(dir), right_of(dir)] {
            push_unique((add(tgt, side, 1), opposite(side)));
        }
        push_unique((add(tgt, opposite(dir), 1), dir));
    } else if rec.items.len() == 2 && rec.items.iter().any(|x| x == item) {
        let ore = rec
            .items
            .iter()
            .find(|i| !is_fuel(i))
            .unwrap_or(&rec.items[0]);
        let (leg_end, leg_dir) = if item == ore {
            (add(rec.target, left_of(rec.d), 1), right_of(rec.d))
        } else {
            (add(rec.target, right_of(rec.d), 1), left_of(rec.d))
        };
        if let Some(e) = belts.get(&leg_end) {
            // 只向本物品末端直带侧插或从其后方直入，严禁经过 rec.target。
            for side in [left_of(e.d), right_of(e.d)] {
                let n = add(leg_end, side, 1);
                if n != rec.target {
                    push_unique((n, opposite(side)));
                }
            }
            let back = add(leg_end, opposite(e.d), 1);
            if back != rec.target {
                push_unique((back, e.d));
            }
        } else {
            // 末端格本身若已被清空，可直接作为本物品腿的新终点。
            push_unique((leg_end, leg_dir));
        }
    }
    out
}

pub fn supply_err(msg: impl Into<String>) -> Error {
    Error::Named("SupplyError".into(), msg.into())
}

pub fn is_supply_err(e: &Error) -> bool {
    matches!(e, Error::Named(n, _) if n == "SupplyError")
}

fn mine_does_not_fit(error: &Error) -> bool {
    is_supply_err(error) && error.to_string().contains("放不下")
}

fn is_fuel(i: &str) -> bool {
    FUEL_ITEMS.contains(&i)
}

fn tile_repr(t: Tile) -> String {
    format!("({}, {})", t.0, t.1)
}

fn trunc_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

struct FailRec {
    t: Instant,
    out: Json,
    specs: Vec<Json>,
    route: bool,
}

fn failed() -> &'static Mutex<HashMap<(String, String), FailRec>> {
    static F: OnceLock<Mutex<HashMap<(String, String), FailRec>>> = OnceLock::new();
    F.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Mod 返回的位置：{x=,y=} 或 [x, y]。
fn xy(v: Option<&Json>) -> Option<(f64, f64)> {
    match v? {
        Value::Object(o) if o.contains_key("x") && o.contains_key("y") => Some((as_f64(&o["x"])?, as_f64(&o["y"])?)),
        Value::Array(a) if a.len() >= 2 => Some((as_f64(&a[0])?, as_f64(&a[1])?)),
        _ => None,
    }
}

/// 给挡在进料口必经格上的自家 1×1 电杆找个新位置（邻杆仍连成一张网、原供电设备仍有电），找不到返回 None。
pub fn pick_pole_spot(
    old: Tile,
    supply: f64,
    wire: f64,
    neighbours: &[(f64, f64, f64)],
    consumers: &[Box4],
    others: &[(f64, f64, f64)],
    blocked: &HashSet<Tile>,
    free: &dyn Fn(Tile) -> bool,
    radius: i64,
) -> Option<Tile> {
    let (cx, cy) = (old.0 as f64 + 0.5, old.1 as f64 + 0.5);
    let area = |px: f64, py: f64, r: f64| (px - r, py - r, px + r, py + r);
    let hit = |a: Box4, b: Box4| a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3;
    let connected = |px: f64, py: f64| -> bool {
        let mut nodes: Vec<(f64, f64, f64)> = neighbours.to_vec();
        nodes.push((px, py, wire));
        let last = nodes.len() - 1;
        let mut seen: HashSet<usize> = [last].into_iter().collect();
        let mut todo = vec![last];
        while let Some(a) = todo.pop() {
            for b in 0..nodes.len() {
                if !seen.contains(&b) && dist_f((nodes[a].0, nodes[a].1), (nodes[b].0, nodes[b].1)) <= nodes[a].2.min(nodes[b].2) + 1e-6 {
                    seen.insert(b);
                    todo.push(b);
                }
            }
        }
        seen.len() == nodes.len()
    };
    let mine: Vec<Box4> = consumers.iter().copied().filter(|c| hit(*c, area(cx, cy, supply))).collect();
    let need: Vec<Box4> = mine.into_iter().filter(|c| !others.iter().any(|&(ox, oy, r)| hit(*c, area(ox, oy, r)))).collect();
    let mut cands: Vec<Tile> = Vec::new();
    for dx in -radius..=radius {
        for dy in -radius..=radius {
            if (dx, dy) != (0, 0) {
                cands.push((old.0 + dx, old.1 + dy));
            }
        }
    }
    cands.sort_by_key(|t| ((t.0 - old.0).abs().max((t.1 - old.1).abs()), (t.0 - old.0).abs() + (t.1 - old.1).abs(), *t));
    for t in cands {
        if blocked.contains(&t) || !free(t) {
            continue;
        }
        let (px, py) = (t.0 as f64 + 0.5, t.1 as f64 + 0.5);
        if !neighbours.is_empty() && !connected(px, py) {
            continue;
        }
        if need.iter().any(|c| !hit(*c, area(px, py, supply))) {
            continue;
        }
        return Some(t);
    }
    None
}

/// 一条送料腿上的纯单一物品带：能不能从这里分接、还有多少余量。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Feed {
    #[serde(default)]
    pub tiles: Vec<Tile>,
    #[serde(default)]
    pub cap: f64,
    #[serde(default)]
    pub load: f64,
    #[serde(default)]
    pub parent: Option<(String, String)>,
    #[serde(default = "yes")]
    pub tappable: bool,
}

impl Feed {
    fn can_supply_tap(&self, need: f64) -> bool {
        // Nested circuit-controlled taps repeatedly wait for downstream belts
        // to fill. Nominal spare capacity on a branch can leave later furnaces
        // dry even while the root mine and the first furnaces are working.
        self.tappable && self.parent.is_none() && self.load + need <= self.cap + 1e-9
    }
}

fn yes() -> bool {
    true
}

fn add_load(recs: &mut IndexMap<String, SupplyRec>, key: &(String, String), need: f64) {
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut cur = Some(key.clone());
    while let Some(k) = cur {
        if !seen.insert(k.clone()) {
            break;
        }
        let Some(f) = recs.get_mut(&k.0).and_then(|r| r.feeds.get_mut(&k.1)) else { return };
        f.load = (f.load + need).max(0.0);
        cur = f.parent.clone();
    }
}

pub(crate) fn tapped_by(recs: &IndexMap<String, SupplyRec>, sid: &str) -> Vec<String> {
    recs.iter()
        .filter(|(k, r)| k.as_str() != sid && r.feeds.values().any(|f| f.parent.as_ref().is_some_and(|p| p.0 == sid)))
        .map(|(k, _)| k.clone())
        .collect()
}

fn forget(recs: &mut IndexMap<String, SupplyRec>, sid: &str) -> Option<SupplyRec> {
    let rec = recs.shift_remove(sid)?;
    for f in rec.feeds.values() {
        if let Some(k) = &f.parent {
            add_load(recs, k, -f.load);
        }
    }
    Some(rec)
}

fn rename(recs: &mut IndexMap<String, SupplyRec>, from: &str, to: &str) -> bool {
    if recs.contains_key(to) {
        return false;
    }
    let Some(mut rec) = recs.shift_remove(from) else { return false };
    rec.id = to.into();
    recs.insert(to.into(), rec);
    for r in recs.values_mut() {
        for f in r.feeds.values_mut() {
            if let Some(p) = f.parent.as_mut().filter(|p| p.0 == from) {
                p.0 = to.into();
            }
        }
        for m in &mut r.mines {
            if m.get("tap").and_then(Value::as_str) == Some(from) {
                m["tap"] = json!(to);
            }
        }
    }
    true
}

/// 流体管线的管网记录：新开油田/抽水机的那条是根，接上来的支线记 root。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct FluidNet {
    pub fluid: String,
    #[serde(default)]
    pub cap: f64,
    #[serde(default)]
    pub load: f64,
    pub root: String,
    #[serde(default)]
    pub tee: Vec<Tile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SupplyRec {
    pub id: String,
    pub items: Vec<String>,
    pub target: Tile,
    pub d: i64,
    #[serde(default)]
    pub entities: Vec<Entity>,
    #[serde(default)]
    pub job: Option<i64>,
    #[serde(default)]
    pub mines: Vec<Json>,
    #[serde(default)]
    pub feeds: IndexMap<String, Feed>,
    #[serde(default)]
    pub fluid: Option<FluidNet>,
}

fn box_tiles(b: (i64, i64, i64, i64)) -> Vec<Tile> {
    let mut v = Vec::new();
    for x in b.0..b.2 {
        for y in b.1..b.3 {
            v.push((x, y));
        }
    }
    v
}

fn info_f(m: &Map, k: &str) -> f64 {
    m.get(k).and_then(as_f64).unwrap_or(0.0)
}
fn info_i(m: &Map, k: &str) -> i64 {
    m.get(k).and_then(as_i64).unwrap_or(0)
}
fn info_b(m: &Map, k: &str) -> bool {
    m.get(k).map(truthy).unwrap_or(false)
}

/// 估带长：粗格 BFS 绕开禁区；走不到的格按曼哈顿距离 + 10 万。
enum BeltEst {
    Manhattan(Tile),
    Grid { goal: Tile, x0: i64, y0: i64, dist: HashMap<(i64, i64), i64> },
}

impl BeltEst {
    fn est(&self, t: Tile) -> i64 {
        match self {
            BeltEst::Manhattan(g) => (t.0 - g.0).abs() + (t.1 - g.1).abs(),
            BeltEst::Grid { goal, x0, y0, dist } => {
                let c = GEO_CELL;
                let (i, j) = ((t.0 - x0).div_euclid(c), (t.1 - y0).div_euclid(c));
                let mut best: Option<i64> = None;
                for di in [-1, 0, 1] {
                    for dj in [-1, 0, 1] {
                        if let Some(d) = dist.get(&(i + di, j + dj)) {
                            let cx = x0 + (i + di) * c + c / 2;
                            let cy = y0 + (j + dj) * c + c / 2;
                            let v = d * c + (t.0 - cx).abs() + (t.1 - cy).abs();
                            if best.map(|b| v < b).unwrap_or(true) {
                                best = Some(v);
                            }
                        }
                    }
                }
                best.unwrap_or_else(|| (t.0 - goal.0).abs() + (t.1 - goal.1).abs() + 100000)
            }
        }
    }
}

/// 预先算好的施工计划（分接）。
struct TapPlan {
    path: Vec<Entity>,
    extra: Vec<Entity>,
    src: (String, String),
    at: Tile,
    belts: usize,
    poles: usize,
    gate: Tile,
}

pub struct Supplier {
    pub c: LogisticsContext,
    pub recs: IndexMap<String, SupplyRec>,
    pub notes: Vec<String>,
    pub(crate) pending_bus_area: Option<crate::core::BoxI>,
    relax_east_bus_reserve: bool,
    skip_full_footprint_first: bool,
    /// The inlet pocket of the port `supply` is routing to, which its own legs may use.
    port_exempt: HashSet<Tile>,
}

/// Tiles a belt-fed external inlet needs kept clear: the tile in front of it and the one
/// past it, and for an ore+coal inlet also the two side tiles its legs merge from plus the
/// row past all three. Without them another supply belt, pole or mine could run along a
/// dense row of furnace columns and seal an inlet before its own supply was built.
pub(crate) fn inlet_pocket(outside: Tile, d: i64, mixed: bool) -> Vec<Tile> {
    let out = opposite(d);
    let front = if mixed {
        vec![outside, add(outside, left_of(d), 1), add(outside, right_of(d), 1)]
    } else {
        vec![outside]
    };
    let past: Vec<Tile> = front.iter().map(|&t| add(t, out, 1)).collect();
    front.into_iter().chain(past).collect()
}

fn clamp_i(v: i64, lo: i64, hi: i64) -> i64 {
    v.max(lo).min(hi)
}

pub(super) fn detour_bounds(
    base: (i64, i64, i64, i64),
    start: Tile,
    goal: Tile,
    keepout: &[(i64, i64, i64, i64)],
) -> (i64, i64, i64, i64) {
    let (mut x0, mut y0, mut x1, mut y1) = base;
    for &(a, b, c, d) in keepout {
        if a < x1 && x0 < c && b < y1 && y0 < d {
            x0 = x0.min(a - WIDE_PAD);
            y0 = y0.min(b - WIDE_PAD);
            x1 = x1.max(c + WIDE_PAD);
            y1 = y1.max(d + WIDE_PAD);
        }
    }
    // Apply the detour limit outside the endpoint rectangle. Centering a
    // fixed-width box on a long route can clip the only way around a district.
    (
        x0.max(start.0.min(goal.0) - MAX_ROUTE_DETOUR),
        y0.max(start.1.min(goal.1) - MAX_ROUTE_DETOUR),
        x1.min(start.0.max(goal.0) + MAX_ROUTE_DETOUR + 1),
        y1.min(start.1.max(goal.1) + MAX_ROUTE_DETOUR + 1),
    )
}

impl Supplier {
    pub fn new(c: LogisticsContext) -> Result<Supplier> {
        let mut s = Supplier {
            c,
            recs: IndexMap::new(),
            notes: vec![],
            pending_bus_area: None,
            relax_east_bus_reserve: false,
            skip_full_footprint_first: false,
            port_exempt: HashSet::new(),
        };
        s.load();
        Ok(s)
    }

    fn data(&self) -> Arc<GameData> {
        self.c.data()
    }

    // ---- 持久化（统一存入 WorldStore）----

    pub fn store_key(&self) -> String {
        format!("_logistics_supply:{}", self.c.active_district_id())
    }

    fn load(&mut self) {
        if self.c.store.is_none() {
            self.recs = IndexMap::new();
            return;
        }
        let raw = read_store_blob(self.c.store.as_ref(), &self.c.surface(), &self.store_key());
        let mut recs = IndexMap::new();
        for (k, v) in raw {
            match serde_json::from_value::<SupplyRec>(v) {
                Ok(r) => {
                    recs.insert(k, r);
                }
                Err(ex) => crate::log_warn!("fai.supply", "跳过无法解析的采矿物流记录 {}：{}", k, ex),
            }
        }
        self.recs = recs;
    }

    pub(crate) fn recs_json(&self) -> Json {
        let mut m = Map::new();
        for (k, v) in &self.recs {
            m.insert(k.clone(), serde_json::to_value(v).unwrap_or(Value::Null));
        }
        Value::Object(m)
    }

    pub fn save(&self) -> Result<()> {
        if self.c.store.is_some() {
            write_store_blob(self.c.store.as_ref(), &self.c.surface(), &self.store_key(), self.recs_json(), "save_mining_supply")?;
        }
        Ok(())
    }

    pub fn built_entities(&self) -> Vec<Entity> {
        let mut out: Vec<Entity> = self.recs.values().flat_map(|r| r.entities.iter().cloned()).collect();
        if self.c.store.is_some() {
            let raw = read_store_blob(self.c.store.as_ref(), &self.c.surface(), &format!("_logistics_rail_direct:{}", self.c.active_district_id()));
            for rrec in raw.values() {
                if let Some(ents) = rrec.get("entities").and_then(|v| v.as_array()) {
                    for ed in ents {
                        if let Ok(e) = serde_json::from_value::<Entity>(ed.clone()) {
                            out.push(e);
                        }
                    }
                }
            }
        }
        out
    }

    // ---- 禁区 ----

    fn keepout_boxes(&self, include_player_margin: bool) -> Vec<(i64, i64, i64, i64)> {
        let did = self.c.active_district_id();
        let Some((other, lease)) = self.c.with_snap(|snap| {
            let ignore: Vec<String> = snap.spatial.corridors.iter().filter(|(_, c)| c.kind == "belt_trunk" || c.kind == "pipe_trunk").map(|(k, _)| k.clone()).collect();
            let other: Vec<_> = snap.spatial_registry().query_obstacles(
                None, std::slice::from_ref(&did), &ignore, false, include_player_margin,
            ).iter().map(|b| b.as_tuple()).collect();
            let lease = snap.spatial.districts.get(&did).map(|l| (l.kind == "bus",l.bounds));
            (other, lease)
        }) else { return vec![] };
        let Some((is_bus, b)) = lease else { return other };
        let st = self.c.bus_state(Some(&did));
        let (true, Some(st)) = (is_bus, st) else {
            let mut v = vec![b.as_tuple()];
            v.extend(other);
            return v;
        };
        let end = BusManager::new(st.clone(), self.data()).next_slot_x(&st, 0);
        let east = self.pending_bus_area.unwrap_or(b);
        let mut v = bus_keepout_boxes_with_reserve(&st, b, east, end, self.relax_east_bus_reserve).to_vec();
        v.extend(other);
        v
    }

    pub fn keepout(&self) -> Vec<(i64, i64, i64, i64)> {
        self.keepout_boxes(true)
    }

    /// 各模块流体外部口外的两格，以及还没送上料的外部进料口门前的空位（见 `inlet_pocket`）：
    /// 采矿场、送料带和电线杆都不能占，正在接的那个口除外。
    pub fn port_reserve(&self) -> HashSet<Tile> {
        let data = self.data();
        let mut out = HashSet::new();
        if let Some(st) = self.c.bus_state(None) {
            let fed: HashSet<Tile> = self.recs.values().map(|r| r.target).collect();
            for m in st.modules.iter().chain(st.detached.iter()) {
                for p in &m.ports {
                    if p.items.is_empty() {
                        continue;
                    }
                    let o = p.outside();
                    if data.is_fluid(&p.items[0]) {
                        if m.external.contains(&p.name) {
                            out.insert(o);
                            out.insert((2 * o.0 - p.x, 2 * o.1 - p.y));
                        }
                    } else if p.kind == "in" && (p.external || m.external.contains(&p.name)) && !fed.contains(&o) {
                        out.extend(inlet_pocket(o, p.d, p.items.len() > 1).into_iter().filter(|t| !self.port_exempt.contains(t)));
                    }
                }
            }
        }
        for r in self.recs.values() {
            for mn in &r.mines {
                if let Some(fp) = mn.get("fluid_port").filter(|v| v.is_object()) {
                    if let Some(at) = fp.get("at").filter(|v| truthy(v)).and_then(|v| v.as_array()) {
                        let o = (as_i64(&at[0]).unwrap_or(0), as_i64(&at[1]).unwrap_or(0));
                        out.insert(o);
                        out.insert(add(o, opposite(fp.get("d").and_then(as_i64).unwrap_or(0)), 1));
                    }
                }
            }
        }
        out
    }

    pub fn forbidden_tiles(&self, b: (i64, i64, i64, i64), ports: bool, ignore_west_keepout: bool, include_player_margin: bool) -> Result<TS> {
        self.forbidden(b, ports, ignore_west_keepout, include_player_margin)
    }

    /// box 范围内：禁区、[NO_AI]、已建的供给实体；ports 时加上流体口外两格。
    fn forbidden(&self, bx: (i64, i64, i64, i64), ports: bool, ignore_west_keepout: bool, include_player_margin: bool) -> Result<TS> {
        self.forbidden_with_access(bx, ports, ignore_west_keepout, include_player_margin, None)
    }

    pub(super) fn forbidden_with_access(&self, bx: (i64, i64, i64, i64), ports: bool,
        ignore_west_keepout: bool, include_player_margin: bool, access: Option<&TS>,
    ) -> Result<TS> {
        let (x0, y0, x1, y1) = bx;
        let mut out = TS::default();
        if ports {
            out.extend(self.port_reserve().into_iter().filter(|t| x0 <= t.0 && t.0 < x1 && y0 <= t.1 && t.1 < y1));
        }
        let has_bus = self.c.bus_state(None).is_some();
        let ko = self.keepout_boxes(include_player_margin);
        for (idx, k) in ko.iter().enumerate() {
            if ignore_west_keepout && has_bus && idx == 1 {
                continue;
            }
            let (kx0, ky0, kx1, ky1) = (k.0.max(x0), k.1.max(y0), k.2.min(x1), k.3.min(y1));
            if kx0 < kx1 && ky0 < ky1 {
                let access = access.filter(|_| has_bus && idx < 3);
                out.extend(box_tiles((kx0, ky0, kx1, ky1)).into_iter().filter(|tile|
                    access.is_none_or(|access| !access.contains(tile))));
            }
        }
        let (_, no_ai) = self.c.zones()?;
        for b in no_ai {
            let (bx0, by0) = (x0.max(b.0.floor() as i64), y0.max(b.1.floor() as i64));
            let (bx1, by1) = (x1.min(b.2.ceil() as i64), y1.min(b.3.ceil() as i64));
            if bx0 < bx1 && by0 < by1 {
                out.extend(box_tiles((bx0, by0, bx1, by1)));
            }
        }
        for e in self.built_entities() {
            out.extend(e.tiles());
        }
        // Keep other districts' recorded belts available for repair even when
        // a recent attack left those surface tiles temporarily empty.
        let did = self.c.active_district_id();
        if let Some(tiles) = self.c.with_snap(|snapshot| {
            snapshot.assets.assets.values().filter(|asset| {
                asset.owner == "ai" && asset.district_id != did
                    && (is_belt(&asset.name) || is_splitter(&asset.name) || is_ug(&asset.name))
            }).flat_map(|asset| asset.tiles())
                .filter(|&(x,y)| x0 <= x && x < x1 && y0 <= y && y < y1)
                .collect::<Vec<_>>()
        }) {
            out.extend(tiles);
        }
        for t in self.c.power_tiles() {
            if x0 <= t.0 && t.0 < x1 && y0 <= t.1 && t.1 < y1 {
                out.insert(t);
            }
        }
        Ok(out)
    }

    // ---- 选址 ----

    fn resource_rows(&self, bx: (i64, i64, i64, i64), ore: &str) -> Result<HashMap<Tile, u8>> {
        let (x0, y0, x1, y1) = bx;
        let r = self.c.bridge().call("resource_grid", json!({"area": [[x0, y0], [x1, y1]], "ore": ore, "surface": self.c.surface()}))?;
        let rx0 = r.get("x0").and_then(as_i64).unwrap_or(x0);
        let ry0 = r.get("y0").and_then(as_i64).unwrap_or(y0);
        let mut out = HashMap::new();
        for (j, row) in lua_list(r.get("rows").unwrap_or(&Value::Null)).iter().enumerate() {
            for (i, ch) in as_str_lossy(row).chars().enumerate() {
                if ch != '.' {
                    out.insert((rx0 + i as i64, ry0 + j as i64), ch as u32 as u8);
                }
            }
        }
        Ok(out)
    }

    pub fn clusters(&self, resource: &str, near: Tile, radius: i64) -> Result<Vec<Json>> {
        let is_fulgora = crate::rules::surface_ctx::canonical_planet(&self.c.surface()) == "fulgora";
        let limit = if radius > MINE_RADIUS || is_fulgora { 16 } else { 8 };
        let res = self.c.bridge().call(
            "scan_resources",
            json!({"center": {"x": near.0, "y": near.1}, "radius": radius, "names": [resource], "limit": limit, "surface": self.c.surface()}),
        )?;
        Ok(lua_list(res.get("clusters").unwrap_or(&Value::Null)).iter().filter(|c| c.get("resource").and_then(|v| v.as_str()) == Some(resource)).cloned().collect())
    }

    fn box_of(c: &Json) -> (i64, i64, i64, i64) {
        let b = lua_list(c.get("box").unwrap_or(&Value::Null));
        let g = |i: usize| b.get(i).and_then(as_f64).unwrap_or(0.0) as i64;
        (g(0), g(1), g(2), g(3))
    }

    fn belt_estimator(&self, goal: Tile, boxes: &[(i64, i64, i64, i64)]) -> Result<BeltEst> {
        let mut walls: Vec<(i64, i64, i64, i64)> = self.keepout();
        let (_, no_ai) = self.c.zones()?;
        walls.extend(no_ai.iter().map(|b| (b.0.floor() as i64, b.1.floor() as i64, b.2.ceil() as i64, b.3.ceil() as i64)));
        if walls.is_empty() {
            return Ok(BeltEst::Manhattan(goal));
        }
        let c = GEO_CELL;
        let pad = WIDE_PAD + 2 * c;
        let all: Vec<&(i64, i64, i64, i64)> = boxes.iter().chain(walls.iter()).collect();
        let xs: Vec<i64> = std::iter::once(goal.0).chain(all.iter().flat_map(|b| [b.0, b.2])).collect();
        let ys: Vec<i64> = std::iter::once(goal.1).chain(all.iter().flat_map(|b| [b.1, b.3])).collect();
        let x0 = (xs.iter().min().unwrap() - pad).max(goal.0 - GEO_REACH);
        let y0 = (ys.iter().min().unwrap() - pad).max(goal.1 - GEO_REACH);
        let nx = ((xs.iter().max().unwrap() + pad).min(goal.0 + GEO_REACH) - x0).div_euclid(c) + 1;
        let ny = ((ys.iter().max().unwrap() + pad).min(goal.1 + GEO_REACH) - y0).div_euclid(c) + 1;
        let blocked = |i: i64, j: i64| -> bool {
            let (cx, cy) = (x0 + i * c + c / 2, y0 + j * c + c / 2);
            walls.iter().any(|w| w.0 <= cx && cx < w.2 && w.1 <= cy && cy < w.3)
        };
        let (gi, gj) = ((goal.0 - x0).div_euclid(c), (goal.1 - y0).div_euclid(c));
        let mut dist: HashMap<(i64, i64), i64> = HashMap::new();
        dist.insert((gi, gj), 0);
        let mut todo = VecDeque::from([(gi, gj)]);
        while let Some((i, j)) = todo.pop_front() {
            let d = dist[&(i, j)] + 1;
            for n in [(i + 1, j), (i - 1, j), (i, j + 1), (i, j - 1)] {
                if !dist.contains_key(&n) && 0 <= n.0 && n.0 < nx && 0 <= n.1 && n.1 < ny && !blocked(n.0, n.1) {
                    dist.insert(n, d);
                    todo.push_back(n);
                }
            }
        }
        Ok(BeltEst::Grid { goal, x0, y0, dist })
    }

    /// 选出的矿场离虫巢不到 nest_clear 或落入火山星毁灭者领地时记一条提醒。
    pub fn note_nest(&mut self, item: &str, mine: &Layout) {
        let at = mine.ports[0].outside();
        if info_b(&mine.info, "demolisher_warn") {
            self.notes.push(format!("{} 矿：附近可用矿脉均落入火山星活跃毁灭者领地 [{}, {}]，切勿直接扩建，请先调用 plan_demolisher_killbox 在领地边界外清除毁灭者", item, at.0, at.1));
        }
        if info_b(&mine.info, "nest_warn") {
            let clear = self.c.s.read().unwrap().nest_clear;
            let nd = mine.info.get("nest_dist").map(py_repr).unwrap_or_else(|| "None".into());
            self.notes.push(format!("{} 矿：附近能用的矿离虫巢都不到 {} 格，退而选了离虫巢最远的一处 [{}, {}]（离最近的虫巢 {} 格），会持续挨打：建议设防", item, clear, at.0, at.1, nd));
        }
    }

    pub fn pop_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    fn in_danger_boxes(b: Box4, danger: &[Box4], pad: f64) -> bool {
        danger.iter().any(|d| b.0 - pad <= d.2 && d.0 <= b.2 + pad && b.1 - pad <= d.3 && d.1 <= b.3 + pad)
    }

    pub fn enemy_nests(&self, near: Tile, radius: f64) -> Vec<(f64, f64)> {
        self.nests(near, radius)
    }

    /// near 周围 radius 以内的虫巢、虫塔位置；老 Mod 没有这个命令时返回空。
    fn nests(&self, near: Tile, radius: f64) -> Vec<(f64, f64)> {
        match self.c.bridge().call("enemy_bases", json!({"center": [near.0, near.1], "radius": radius, "raw": true, "surface": self.c.surface()})) {
            Ok(r) => lua_list(r.get("points").unwrap_or(&Value::Null)).iter().filter_map(|p| Some((as_f64(p.get(0)?)?, as_f64(p.get(1)?)?))).collect(),
            Err(ex) => {
                crate::log_debug!("fai.supply", "enemy_bases 失败：{}", ex);
                vec![]
            }
        }
    }

    /// 外框到最近虫巢的距离（框内为 0）；没有虫巢返回无穷大。
    fn nest_tiles(&self, (x0, y0, x1, y1): (i64, i64, i64, i64)) -> TS {
        let center = ((x0 + x1).div_euclid(2), (y0 + y1).div_euclid(2));
        let radius = ((x1 - x0) as f64).hypot((y1 - y0) as f64) / 2.0 + NEST_ROUTE_CLEAR as f64;
        let mut tiles = TS::default();
        for (nx, ny) in self.nests(center, radius) {
            let (cx, cy) = (nx.floor() as i64, ny.floor() as i64);
            for x in x0.max(cx - NEST_ROUTE_CLEAR)..x1.min(cx + NEST_ROUTE_CLEAR + 1) {
                let span = (NEST_ROUTE_CLEAR.pow(2) - (x - cx).pow(2)).isqrt();
                tiles.extend((y0.max(cy - span)..y1.min(cy + span + 1)).map(|y| (x, y)));
            }
        }
        tiles
    }

    pub fn nest_dist(b: Box4, nests: &[(f64, f64)]) -> f64 {
        let mut best = f64::INFINITY;
        for &(x, y) in nests {
            let dx = (b.0 - x).max(0.0).max(x - b.2);
            let dy = (b.1 - y).max(0.0).max(y - b.3);
            let d = dx.hypot(dy);
            if d < best {
                best = d;
            }
        }
        best
    }

    fn fit_mine(&self, spec: &MineSpec, near: Tile, avoid: &TS) -> Result<Layout> {
        self.fit_mine_opt(spec, near, avoid, false)
    }

    fn fit_mine_opt(&self, spec: &MineSpec, near: Tile, avoid: &TS, supplemental: bool) -> Result<Layout> {
        let mut rejected_remote: Option<String> = None;
        let check_remote = |m: &Layout, req: i64| -> Option<String> {
            let drills = info_i(&m.info, "drills");
            let dist = info_f(&m.info, "site_score");
            let rate = info_f(&m.info, "rate");
            if is_degenerate_remote_micro_mine(req, drills, dist, rate, supplemental) {
                Some(format!(
                    "{} 仅剩过远小矿点（{} 台钻机 {:.2}/s，估距 {:.0} 格），拒绝拉超长传送带",
                    spec.resource, drills, rate, dist
                ))
            } else {
                None
            }
        };
        let min_drills = if spec.drill == BIG_DRILL || spec.resource == "scrap" { 1 } else { SPLIT_MIN };
        let first = match self.find_mine(spec, near, avoid) {
            Ok(m) => {
                if let Some(reason) = check_remote(&m, spec.drills) {
                    return Err(supply_err(reason));
                }
                return Ok(m);
            }
            Err(e) => {
                if spec.drills <= min_drills || !mine_does_not_fit(&e) {
                    return Err(e);
                }
                e
            }
        };
        let mut cands: Vec<Layout> = Vec::new();
        let mut best_safe_cost = f64::INFINITY;
        let mut n = spec.drills;
        while n > min_drills {
            n = min_drills.max((2 * n).div_euclid(3));
            // 分支限界早停：即便未来矿场距离为 0，SITE_ROUTE_OVERHEAD / n 也不可能优于当前安全最优解。
            if best_safe_cost <= SITE_ROUTE_OVERHEAD / n as f64 {
                break;
            }
            let mut s2 = spec.clone();
            s2.drills = n;
            match self.find_mine(&s2, near, avoid) {
                Ok(m) => {
                    if let Some(reason) = check_remote(&m, spec.drills) {
                        rejected_remote.get_or_insert(reason);
                        continue;
                    }
                    let safe = !info_b(&m.info, "demolisher_warn") && !info_b(&m.info, "nest_warn");
                    if safe {
                        best_safe_cost = best_safe_cost.min(site_cost(
                            info_f(&m.info, "site_score"),
                            info_i(&m.info, "drills"),
                        ));
                    }
                    cands.push(m);
                }
                Err(e) => {
                    if !mine_does_not_fit(&e) {
                        if cands.is_empty() {
                            return Err(e);
                        }
                        break;
                    }
                }
            }
        }
        if cands.is_empty() {
            if let Some(reason) = rejected_remote {
                return Err(supply_err(reason));
            }
            return Err(first);
        }
        let key = |m: &Layout| (
            info_b(&m.info, "demolisher_warn"),
            info_b(&m.info, "nest_warn"),
            site_cost(info_f(&m.info, "site_score"), info_i(&m.info, "drills")),
            -info_i(&m.info, "drills"),
        );
        let mut best = 0;
        for i in 1..cands.len() {
            if key(&cands[i]).partial_cmp(&key(&cands[best])) == Some(std::cmp::Ordering::Less) {
                best = i;
            }
        }
        Ok(cands.swap_remove(best))
    }

    /// 硬矿（钨矿 hard-solid）强制升级到 5×5 大型采矿机。
    fn drill_for(&self, resource: &str, drill: &str) -> String {
        match self.data().resources.get(resource) {
            Some(r) if r.category == "hard-solid" => BIG_DRILL.into(),
            _ => drill.into(),
        }
    }
    fn drill_rate(&self, resource: &str, drill: &str) -> Result<f64> {
        if drill == BIG_DRILL {
            Ok(big_drill_rate(resource, &self.data()))
        } else {
            drill_rate(resource, drill, &self.data())
        }
    }
    fn drills_for(&self, resource: &str, rate: f64, drill: &str) -> Result<i64> {
        if drill == BIG_DRILL {
            Ok(big_drills_for(resource, rate, &self.data()))
        } else {
            drills_for(resource, rate, drill, &self.data())
        }
    }
    fn mining_area(&self, e: &Entity) -> Vec<Tile> {
        if e.name == BIG_DRILL {
            big_mining_area(e, Some(&self.data()))
        } else {
            mining_area(e, &self.data())
        }
    }
    fn build_mine(&self, spec: &MineSpec) -> Result<Layout> {
        if spec.drill == BIG_DRILL {
            let mut b = BigMineSpec::new(&spec.resource);
            b.drills = spec.drills;
            b.belt = spec.belt.clone();
            b.pole = spec.pole.clone();
            return build_big_mine(&b, &self.data());
        }
        crate::geometry::templates::mining::build_mine(spec, &self.data())
    }

    /// 有多处安全矿时，在储量和送料距离之间按 0.2.7 的选址规则取舍。
    pub fn find_mine(&self, spec: &MineSpec, near: Tile, avoid: &TS) -> Result<Layout> {
        let _tg = timing::stage("site_select");
        match self.find_mine_in_radius(spec, near, avoid, MINE_RADIUS) {
            Ok(m) if info_f(&m.info, "site_score") >= UNREACHABLE_BELT_EST => {
                // Only an unreachable cross-keepout patch fit inside MINE_RADIUS;
                // widen to WIDE_MINE_RADIUS to prefer a reachable same-side patch.
                match self.find_mine_in_radius(spec, near, avoid, WIDE_MINE_RADIUS) {
                    Ok(wide) if info_f(&wide.info, "site_score") < UNREACHABLE_BELT_EST => Ok(wide),
                    _ => Ok(m),
                }
            }
            Err(error) if mine_does_not_fit(&error)
                || (is_supply_err(&error) && error.to_string().contains("格内找不到")) =>
            {
                self.find_mine_in_radius(spec, near, avoid, WIDE_MINE_RADIUS)
            }
            result => result,
        }
    }

    fn find_mine_in_radius(&self, spec: &MineSpec, near: Tile, avoid: &TS, radius: i64) -> Result<Layout> {
        if self.skip_full_footprint_first {
            return self.find_mine_with_coverage(spec, near, avoid, radius, false);
        }
        match self.find_mine_with_coverage(spec, near, avoid, radius, true) {
            Err(error) if mine_does_not_fit(&error) => {
                self.find_mine_with_coverage(spec, near, avoid, radius, false)
            }
            result => result,
        }
    }

    fn find_mine_with_coverage(
        &self, spec: &MineSpec, near: Tile, avoid: &TS, radius: i64, require_full_footprint: bool,
    ) -> Result<Layout> {
        let need = spec.drills as f64 * self.drill_rate(&spec.resource, &spec.drill)? * MINE_LIFE_H * 3600.0;
        let mut best: Option<Layout> = None;
        let mut near_ok: Option<Layout> = None;
        let score = |mine: &Layout| info_f(&mine.info, "site_score");
        let mut skip = TS::default();
        let mut seen_boxes: Vec<(i64, i64, i64, i64)> = Vec::new();
        let mut rejected_mixed = false;
        for k in 0..RESERVE_TRIES + 2 {
            if k == RESERVE_TRIES + 1 {
                if seen_boxes.is_empty() {
                    break;
                }
                for b in &seen_boxes {
                    skip.extend(box_tiles(*b));
                }
            }
            let mut av = avoid.clone();
            av.extend(skip.iter().copied());
            let mut m = match self.find_mine_once(spec, near, &av, radius, false, require_full_footprint) {
                Ok(m) => m,
                Err(e) => {
                    if !is_supply_err(&e) || best.is_none() {
                        if rejected_mixed && best.is_none() {
                            return Err(supply_err(format!(
                                "{} 矿点采矿区存在异种杂矿混采风险，已拒绝选址（放不下纯矿场）",
                                spec.resource
                            )));
                        }
                        return Err(e);
                    }
                    break;
                }
            };
            let drills: Vec<Entity> = m.entities.iter().filter(|e| e.role == "drill").cloned().collect();
            let (reserve, contaminated) = self.ore_amount_and_purity(&drills, &spec.resource)?;
            if !contaminated.is_empty() {
                // 采矿区存在重叠/邻接异种矿（即使 resource_grid 同格被标成 O），坚决拒选并避开污染格。
                rejected_mixed = true;
                for t in &contaminated {
                    skip.insert(*t);
                }
                for e in &drills {
                    let area = self.mining_area(e);
                    if area.iter().any(|t| contaminated.contains(t)) {
                        skip.extend(e.tiles());
                    }
                }
                continue;
            }
            m.info.insert("reserve".into(), json!(reserve));
            let key = |l: &Layout| (
                info_f(&l.info, "site_score") >= UNREACHABLE_BELT_EST,
                info_b(&l.info, "demolisher_warn"),
                info_b(&l.info, "nest_warn"),
                -info_i(&l.info, "reserve"),
            );
            if best.as_ref().map(|b| key(b) > key(&m)).unwrap_or(true) {
                best = Some(m.clone());
            }
            let safe = score(&m) < UNREACHABLE_BELT_EST
                && !info_b(&m.info, "nest_warn")
                && !info_b(&m.info, "demolisher_warn");
            if safe && reserve as f64 >= need {
                return Ok(near_ok.filter(|near| score(&m) > 1.5 * score(near) + 24.0).unwrap_or(m));
            }
            if safe && reserve as f64 >= need * MINE_LIFE_MIN_H / MINE_LIFE_H
                && near_ok.as_ref().is_none_or(|near| score(&m) < score(near)) {
                near_ok = Some(m.clone());
            }
            for e in &drills {
                skip.extend(self.mining_area(e));
            }
            if let Some(b) = m.info.get("cluster_box").and_then(|v| v.as_array()) {
                let t = (as_i64(&b[0]).unwrap_or(0), as_i64(&b[1]).unwrap_or(0), as_i64(&b[2]).unwrap_or(0), as_i64(&b[3]).unwrap_or(0));
                if !seen_boxes.contains(&t) {
                    seen_boxes.push(t);
                }
            }
        }
        let Some(best) = best else {
            return Err(supply_err(format!(
                "{} 矿点采矿区存在异种杂矿混采风险，已拒绝选址（放不下纯矿场）",
                spec.resource
            )));
        };
        Ok(near_ok.filter(|near| score(near) < score(&best)).unwrap_or(best))
    }

    /// 在矿簇里找一处送料带最短（按绕开禁区估的带长）的位置，返回世界坐标布局。
    fn find_mine_once(
        &self, spec: &MineSpec, near: Tile, avoid: &TS, radius: i64, gen_tried: bool, require_full_footprint: bool,
    ) -> Result<Layout> {
        let mut templates = vec![self.build_mine(spec)?];
        if !require_full_footprint && spec.drills >= 2 && spec.drill != BIG_DRILL
            && self.data().resources.get(&spec.resource).is_some_and(|r| r.fluid.is_none())
        {
            let compact = build_two_row_mine(spec, &self.data())?;
            if compact.collisions().is_empty() {
                templates.push(compact);
            }
        }
        let shapes: Vec<Layout> = templates.iter()
            .flat_map(|layout| ORIENTATIONS.iter().map(move |&(k, f)| orient(layout, k, f)))
            .collect();
        let clear = self.c.s.read().unwrap().nest_clear as f64;
        let nests = if clear > 0.0 { self.nests(near, radius as f64 + clear + SITE_WINDOW as f64) } else { vec![] };
        let demo_boxes = self.c.demolisher_boxes(Some((near.0 as f64, near.1 as f64)), (radius + SITE_WINDOW) as f64);
        let cl = self.clusters(&spec.resource, near, radius)?;
        let can_generate = !gen_tried;
        let gen_r = (radius - 64).max(448).min(WIDE_MINE_RADIUS);
        if cl.is_empty() {
            if can_generate && self.c.ensure_chunks(near.0 - gen_r, near.1 - gen_r, near.0 + gen_r, near.1 + gen_r) > 0 {
                return self.find_mine_once(spec, near, avoid, radius, true, require_full_footprint);
            }
            return Err(supply_err(format!("{} 格内找不到 {} 矿", radius, spec.resource)));
        }
        let cboxes: Vec<(i64, i64, i64, i64)> = cl.iter().map(Self::box_of).collect();
        let est = self.belt_estimator(near, &cboxes)?;
        let mut order: Vec<(i64, i64, Tile, usize)> = Vec::new();
        for (ci, &(bx0, by0, bx1, by1)) in cboxes.iter().enumerate() {
            if cluster_box_avoided((bx0, by0, bx1, by1), avoid) {
                continue;
            }
            let mut p = (clamp_i(near.0, bx0, bx1), clamp_i(near.1, by0, by1));
            let mut pv = est.est(p);
            let mut x = bx0;
            while x <= bx1 {
                let mut y = by0;
                while y <= by1 {
                    let v = est.est((x, y));
                    if v < pv {
                        pv = v;
                        p = (x, y);
                    }
                    y += GEO_CELL;
                }
                x += GEO_CELL;
            }
            let c_demo = if !demo_boxes.is_empty() && Self::in_danger_boxes((bx0 as f64, by0 as f64, bx1 as f64, by1 as f64), &demo_boxes, 8.0) { 1 } else { 0 };
            order.push((c_demo, pv, p, ci));
        }
        order.sort_by_key(|o| (o.0, o.1));
        // 始终限制按绕障距离排序后的最大 RCON 细扫簇数（含无敌人模式），避免失败路径全簇扫描爆炸。
        let is_fulgora = crate::rules::surface_ctx::canonical_planet(&self.c.surface()) == "fulgora";
        let scan_cap = if !nests.is_empty() || !demo_boxes.is_empty() {
            NEST_CLUSTERS.min(MAX_SCAN_CLUSTERS)
        } else if is_fulgora {
            FULGORA_SCAN_CLUSTERS
        } else {
            MAX_SCAN_CLUSTERS
        };
        order.truncate(scan_cap);
        let data = self.data();
        let min_ore = min_required_ore_tiles(spec.drills, &spec.drill, require_full_footprint, &data);
        let drill_pad = if spec.drill == BIG_DRILL { 4 } else { 2 };
        let mut tried: Vec<String> = Vec::new();
        let mut best: Option<(i64, Layout, [i64; 4])> = None;
        // far = (demo_key, nd, score, layout, box, in_demo)
        let mut far: Option<(i64, f64, i64, Layout, [i64; 4], bool)> = None;
        let mut best_nd = f64::INFINITY;
        let margin = self.c.s_margin();
        for (c_demo, lb, (px, py), ci) in order {
            if let Some(b) = &best {
                if c_demo > 0 || lb >= b.0 {
                    break;
                }
            }
            let (bx0, by0, bx1, by1) = cboxes[ci];
            let h = SITE_WINDOW / 2;
            let (wx0, wy0) = ((bx0 - 6).max(px - h), (by0 - 6).max(py - h));
            let (wx1, wy1) = ((bx1 + 6).min(px + h), (by1 + 6).min(py + h));
            // 资源格查询比选址窗口外扩 drill_pad，确保边界钻机的完整采矿半径都在杂矿校验覆盖内。
            let (rx0, ry0, rx1, ry1) = (wx0 - drill_pad, wy0 - drill_pad, wx1 + drill_pad, wy1 + drill_pad);
            let ore = self.resource_rows((rx0, ry0, rx1, ry1), &spec.resource)?;
            let usable_ore = ore
                .iter()
                .filter(|(&(x, y), &c)| {
                    c == b'O' && wx0 <= x && x < wx1 && wy0 <= y && y < wy1 && !avoid.contains(&(x, y))
                })
                .count();
            if usable_ore < min_ore {
                let c = cl[ci].get("center").cloned().unwrap_or(Value::Null);
                tried.push(if let Value::String(s) = &c { s.clone() } else { py_repr(&c) });
                continue;
            }
            let in_res_box = |t: Tile| rx0 <= t.0 && t.0 < rx1 && ry0 <= t.1 && t.1 < ry1;
            let g = self.c.scan_grid(wx0, wy0, wx1, wy1)?;
            let mut bad = self.forbidden((wx0, wy0, wx1, wy1), true, false, true)?;
            bad.extend(avoid.iter().copied());
            for y in wy0..wy1 {
                for x in wx0..wx1 {
                    if g.at((x, y)) == b'H' {
                        for dx in -margin..=margin {
                            for dy in -margin..=margin {
                                bad.insert((x + dx, y + dy));
                            }
                        }
                    }
                }
            }
            // 窗口稠密图：目标矿 / 杂矿 / 可放置
            let ww = (wx1 - wx0).max(0) as usize;
            let wh = (wy1 - wy0).max(0) as usize;
            let mut target = vec![false; ww * wh];
            let mut okt = vec![false; ww * wh];
            for j in 0..wh {
                for i in 0..ww {
                    let t = (wx0 + i as i64, wy0 + j as i64);
                    target[j * ww + i] = ore.get(&t) == Some(&b'O');
                    okt[j * ww + i] = is_free_ch(g.at(t)) && !bad.contains(&t);
                }
            }
            let widx = |t: Tile| -> Option<usize> {
                let (dx, dy) = (t.0 - wx0, t.1 - wy0);
                if dx >= 0 && dy >= 0 && (dx as usize) < ww && (dy as usize) < wh {
                    Some(dy as usize * ww + dx as usize)
                } else {
                    None
                }
            };
            let ok_tile = |t: Tile| -> bool {
                match widx(t) {
                    Some(i) => okt[i],
                    None => is_free_ch(g.at(t)) && !bad.contains(&t),
                }
            };
            let is_target = |t: Tile| widx(t).map(|i| target[i]).unwrap_or(false);
            let near_nests: Vec<(f64, f64)> = nests
                .iter()
                .copied()
                .filter(|q| (wx0 as f64) - clear - 8.0 <= q.0 && q.0 <= wx1 as f64 + clear + 8.0 && (wy0 as f64) - clear - 8.0 <= q.1 && q.1 <= wy1 as f64 + clear + 8.0)
                .collect();
            let mut found = false;
            for shp in &shapes {
                let drills: Vec<&Entity> = shp.entities.iter().filter(|e| e.role == "drill").collect();
                let rel_body: Vec<Tile> = drills.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                let rel_areas: Vec<Vec<Tile>> = drills.iter().map(|e| self.mining_area(e)).collect();
                let rel_other: Vec<Tile> = shp.entities.iter().filter(|e| e.role != "drill").flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                let port = shp.ports.iter().find(|p| p.kind == "out").ok_or_else(|| supply_err("矿场布局缺出口"))?;
                let fport = shp.ports.iter().find(|p| p.kind == "in" && p.external);
                let rel_start = port.outside();
                let rel_f = fport.map(|f| (f.outside(), add(f.outside(), opposite(f.d), 1)));
                let (sx0, sy0, sx1, sy1) = shp.bbox();
                for oy in (wy0 - sy0)..=(wy1 - sy1) {
                    for ox in (wx0 - sx0)..=(wx1 - sx1) {
                        // A drill can collect ore within its mining radius even if some
                        // tiles under its footprint have already been mined out.
                        let has_ore = if require_full_footprint {
                            rel_body.iter().all(|&(x, y)| is_target((x + ox, y + oy)))
                        } else {
                            rel_areas.iter().all(|area| area.iter().any(|&(x, y)| is_target((x + ox, y + oy))))
                        };
                        if !has_ore {
                            continue;
                        }
                        if rel_areas.iter().flatten().any(|&(x, y)| {
                            let tile = (x + ox, y + oy);
                            !in_res_box(tile) || ore.get(&tile) == Some(&b'R')
                        }) {
                            continue;
                        }
                        if !rel_body.iter().all(|&(x, y)| ok_tile((x + ox, y + oy))) {
                            continue;
                        }
                        if !rel_other.iter().all(|&(x, y)| ok_tile((x + ox, y + oy))) {
                            continue;
                        }
                        let st = (rel_start.0 + ox, rel_start.1 + oy);
                        if !ok_tile(st) {
                            continue;
                        }
                        if let Some((a, b)) = rel_f {
                            if !ok_tile((a.0 + ox, a.1 + oy)) || !ok_tile((b.0 + ox, b.1 + oy)) {
                                continue;
                            }
                        }
                        let score = est.est(st);
                        let mut nd = f64::INFINITY;
                        let mut in_demo = false;
                        if !near_nests.is_empty() || !demo_boxes.is_empty() {
                            let bxs = rel_body.iter().map(|t| t.0 + ox);
                            let bys = rel_body.iter().map(|t| t.1 + oy);
                            let dbox = (bxs.clone().min().unwrap() as f64, bys.clone().min().unwrap() as f64, (bxs.max().unwrap() + 1) as f64, (bys.max().unwrap() + 1) as f64);
                            if !near_nests.is_empty() {
                                nd = Self::nest_dist(dbox, &near_nests);
                            }
                            if !demo_boxes.is_empty() {
                                in_demo = Self::in_danger_boxes(dbox, &demo_boxes, 8.0);
                            }
                        }
                        let ok_safe = nd >= clear && !in_demo;
                        if ok_safe {
                            if let Some(b) = &best {
                                if score >= b.0 {
                                    continue;
                                }
                            }
                        } else {
                            let ck = (if in_demo { -1 } else { 0 }, nd, -score);
                            if let Some(f) = &far {
                                if ck.partial_cmp(&(f.0, f.1, -f.2)) != Some(std::cmp::Ordering::Greater) {
                                    continue;
                                }
                            }
                        }
                        let own: HashSet<Tile> = rel_body.iter().chain(rel_other.iter()).map(|&(x, y)| (x + ox, y + oy)).collect();
                        if !Self::has_exit(st, &own, &ok_tile, (wx0, wy0, wx1, wy1)) {
                            continue;
                        }
                        if !ok_safe {
                            far = Some((if in_demo { -1 } else { 0 }, nd, score, shp.moved(ox, oy), [bx0, by0, bx1, by1], in_demo));
                            continue;
                        }
                        best = Some((score, shp.moved(ox, oy), [bx0, by0, bx1, by1]));
                        best_nd = nd;
                        found = true;
                    }
                }
            }
            if !found {
                let c = cl[ci].get("center").cloned().unwrap_or(Value::Null);
                tried.push(if let Value::String(s) = &c { s.clone() } else { py_repr(&c) });
            }
        }
        if let Some((score, mut lay, bx)) = best {
            // If every currently generated candidate is behind a blocking bus/keepout
            // wall (est >= UNREACHABLE_BELT_EST), generate unexplored chunks in this
            // radius before accepting an unreachable cross-bus patch.
            if (score as f64) >= UNREACHABLE_BELT_EST
                && can_generate
                && self.c.ensure_chunks(near.0 - gen_r, near.1 - gen_r, near.0 + gen_r, near.1 + gen_r) > 0
            {
                return self.find_mine_once(spec, near, avoid, radius, true, require_full_footprint);
            }
            lay.info.insert("site_score".into(), json!(score));
            lay.info.insert("cluster_box".into(), json!(bx));
            if !nests.is_empty() {
                let drills: Vec<&Entity> = lay.entities.iter().filter(|e| e.role == "drill").collect();
                let b = (
                    drills.iter().map(|e| e.x).min().unwrap() as f64,
                    drills.iter().map(|e| e.y).min().unwrap() as f64,
                    drills.iter().map(|e| e.x + e.w).max().unwrap() as f64,
                    drills.iter().map(|e| e.y + e.h).max().unwrap() as f64,
                );
                best_nd = Self::nest_dist(b, &nests);
            }
            lay.info.insert("nest_dist".into(), if best_nd.is_infinite() { Value::Null } else { json!(py_round0(best_nd)) });
            return Ok(lay);
        }
        if let Some((_, f_nd, f_score, mut m, f_box, f_demo)) = far.filter(|_| radius == MINE_RADIUS) {
            m.info.insert("site_score".into(), json!(f_score));
            m.info.insert("cluster_box".into(), json!(f_box));
            m.info.insert("nest_dist".into(), if f_nd.is_infinite() { Value::Null } else { json!(py_round0(f_nd)) });
            if f_nd < clear {
                m.info.insert("nest_warn".into(), json!(true));
            }
            if f_demo {
                m.info.insert("demolisher_warn".into(), json!(true));
            }
            return Ok(m);
        }
        if can_generate && self.c.ensure_chunks(near.0 - gen_r, near.1 - gen_r, near.0 + gen_r, near.1 + gen_r) > 0 {
            return self.find_mine_once(spec, near, avoid, radius, true, require_full_footprint);
        }
        let tr = if tried.is_empty() { "(无)".to_string() } else { format!("[{}]", tried.iter().map(|s| py_str_repr(s)).collect::<Vec<_>>().join(", ")) };
        Err(supply_err(format!("{} 矿簇 {} 里放不下 {} 台采矿机的矿场（地形/别的矿/建筑）", spec.resource, tr, spec.drills)))
    }

    /// 出口格往外（不穿过矿场自己）至少连着 EXIT_MIN 格空地，或者能走到搜索窗口边上。
    fn has_exit(start: Tile, own: &HashSet<Tile>, ok_tile: &dyn Fn(Tile) -> bool, window: (i64, i64, i64, i64)) -> bool {
        let (wx0, wy0, wx1, wy1) = window;
        let mut seen: HashSet<Tile> = [start].into_iter().collect();
        let mut todo = vec![start];
        while let Some((x, y)) = todo.pop() {
            if seen.len() >= EXIT_MIN || !(wx0 < x && x < wx1 - 1 && wy0 < y && y < wy1 - 1) {
                return true;
            }
            for n in [(x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)] {
                if !seen.contains(&n) && !own.contains(&n) && ok_tile(n) {
                    seen.insert(n);
                    todo.push(n);
                }
            }
        }
        false
    }

    // ---- 寻路 ----

    fn obstacles(&self, g: &Grid, planned: &[Entity]) -> Vec<Entity> {
        let data = self.data();
        let mut out: Vec<Entity> = planned.to_vec();
        out.extend(self.built_entities());
        out.extend(self.c.bus_entities(None));
        for b in &g.belts {
            let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if !is_belt(name) && !is_ug(name) {
                continue;
            }
            let (Some(x), Some(y)) = (b.get("x").and_then(as_f64), b.get("y").and_then(as_f64)) else { continue };
            let d = b.get("dir").and_then(as_i64).unwrap_or(0);
            if let Ok(mut e) = make(&data, name, x.floor() as i64, y.floor() as i64, d) {
                e.ug = b.get("ug").and_then(|v| v.as_str()).map(String::from);
                out.push(e);
            }
        }
        out
    }

    /// 先在起终点附近找路，再按最大绕行距离把挡路的禁区外缘纳入搜索范围。
    fn route_boxes(&self, start: Tile, goal: Tile) -> Vec<(i64, i64, i64, i64)> {
        let mut boxes: Vec<(i64, i64, i64, i64)> = ROUTE_PADS
            .iter()
            .map(|&p| (start.0.min(goal.0) - p, start.1.min(goal.1) - p, start.0.max(goal.0) + p + 1, start.1.max(goal.1) + p + 1))
            .collect();
        let wide = detour_bounds(*boxes.last().unwrap(), start, goal, &self.keepout());
        if wide != *boxes.last().unwrap() {
            boxes.push(wide);
        }
        boxes
    }

    /// wide=false：只试 ROUTE_PADS 两档；narrow=false：只试绕总线那一档。
    fn can_water_route(&self) -> bool {
        let planet = crate::rules::surface_ctx::canonical_planet(&self.c.surface());
        (planet == "aquilo"
            && self.c.tech().recipe_enabled("concrete")
            && self.c.tech().recipe_enabled("ice-platform"))
            || (matches!(planet.as_str(), "nauvis" | "gleba")
                && self.c.tech().recipe_enabled("landfill"))
    }

    pub fn route(
        &self,
        belt: &str,
        start: Tile,
        d_in: i64,
        goal: Tile,
        goal_dir: i64,
        planned: &[Entity],
        avoid: &TS,
        wide: bool,
        narrow: bool,
        relax_tiles: Option<&HashSet<Tile>>,
        ignore_west_keepout: bool,
        allow_tiles: Option<&HashSet<Tile>>,
        port_access: Option<&TS>,
    ) -> Result<Vec<Entity>> {
        match self.route_with_ocean(
            belt, start, d_in, goal, goal_dir, planned, avoid, wide, narrow, relax_tiles,
            ignore_west_keepout, allow_tiles, port_access, false,
        ) {
            Ok(p) => Ok(p),
            Err(e) if is_supply_err(&e) && self.can_water_route() => self.route_with_ocean(
                belt, start, d_in, goal, goal_dir, planned, avoid, wide, narrow, relax_tiles,
                ignore_west_keepout, allow_tiles, port_access, true,
            ),
            Err(e) => Err(e),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn route_with_ocean(
        &self,
        belt: &str,
        start: Tile,
        d_in: i64,
        goal: Tile,
        goal_dir: i64,
        planned: &[Entity],
        avoid: &TS,
        wide: bool,
        narrow: bool,
        relax_tiles: Option<&HashSet<Tile>>,
        ignore_west_keepout: bool,
        allow_tiles: Option<&HashSet<Tile>>,
        port_access: Option<&TS>,
        allow_ocean: bool,
    ) -> Result<Vec<Entity>> {
        let data = self.data();
        let mut reason = "没有可试的寻路范围".to_string();
        let boxes = self.route_boxes(start, goal);
        let distance = start.0.abs_diff(goal.0).saturating_add(start.1.abs_diff(goal.1));
        let expansion_budget = if distance > 512 { MAX_EXPAND * 2 } else { MAX_EXPAND };
        let n = ROUTE_PADS.len();
        let mut use_: Vec<(i64, i64, i64, i64)> = Vec::new();
        if narrow {
            use_.extend(boxes.iter().take(n).copied());
        }
        if wide {
            use_.extend(boxes.iter().skip(n).copied());
        }
        let planet = crate::rules::surface_ctx::canonical_planet(&self.c.surface());
        let is_aquilo = planet == "aquilo";
        let allow_aquilo_m = is_aquilo && self.c.tech().recipe_enabled("concrete");
        let allow_aquilo_i = allow_aquilo_m && self.c.tech().recipe_enabled("ice-platform");
        let allow_landfill = matches!(planet.as_str(), "nauvis" | "gleba")
            && self.c.tech().recipe_enabled("landfill");
        let allow_i = allow_ocean && (allow_aquilo_i || allow_landfill);
        for &bx in &use_ {
            let mut g = self.c.scan_grid(bx.0, bx.1, bx.2, bx.3)?;
            if allow_aquilo_m || (allow_i && allow_landfill) {
                for cell in &mut g.cells {
                    if (allow_aquilo_m && *cell == b'M')
                        || (allow_aquilo_i && allow_i && *cell == b'I')
                        || (allow_landfill && allow_i && matches!(*cell, b'~' | b'W'))
                    {
                        *cell = b'.';
                    }
                }
            }
            let margin = self.c.s_margin();
            let mut stored_humans: HashSet<Tile> = HashSet::new();
            if let Some(ph) = self.c.with_snap(|s| s.asset_ledger().player_tile_set()) {
                for (hx, hy) in ph {
                    if bx.0 - margin <= hx && hx < bx.2 + margin && bx.1 - margin <= hy && hy < bx.3 + margin {
                        stored_humans.insert((hx, hy));
                    }
                }
            }
            let (base_blk, forb): (TS, TS) = if let Some(rt) = relax_tiles.filter(|r| !r.is_empty()) {
                let mut hard = g.blocked_tiles(0, None);
                hard.extend(stored_humans.iter().copied());
                let safe_relax: HashSet<Tile> = rt.iter().copied().filter(|t| !hard.contains(t)).collect();
                let mut bb = g.blocked_tiles(margin, None);
                for &(hx, hy) in &stored_humans {
                    for dy in -margin..=margin {
                        for dx in -margin..=margin {
                            bb.insert((hx + dx, hy + dy));
                        }
                    }
                }
                bb.retain(|t| !safe_relax.contains(t));
                (bb, self.forbidden_with_access(bx, true, ignore_west_keepout, false, port_access)?)
            } else {
                (g.blocked_tiles(margin, None), self.forbidden_with_access(bx, true, ignore_west_keepout, true, port_access)?)
            };
            let mut blocked: TS;
            if let Some(at) = allow_tiles.filter(|a| !a.is_empty()) {
                let all_humans: HashSet<Tile> = g.human_tiles().into_iter().chain(stored_humans.iter().copied()).collect();
                let mut human_blk: HashSet<Tile> = HashSet::new();
                for &(hx, hy) in &all_humans {
                    for dy in -margin..=margin {
                        for dx in -margin..=margin {
                            human_blk.insert((hx + dx, hy + dy));
                        }
                    }
                }
                let (_, no_ai) = self.c.zones()?;
                let safe_allow: HashSet<Tile> = at
                    .iter()
                    .copied()
                    .filter(|t| !matches!(g.at(*t), b'H' | b'~' | b'L' | b'O' | b'D' | b'I' | b'W' | b'M' | b'X' | b'?') && !human_blk.contains(t) && !is_tile_in_boxes(*t, &no_ai))
                    .collect();
                blocked = base_blk.union(&forb).copied().filter(|t| !safe_allow.contains(t)).collect();
                blocked.extend(avoid.iter().copied());
            } else {
                blocked = base_blk;
                blocked.extend(forb);
                blocked.extend(avoid.iter().copied());
            }
            blocked.remove(&start);
            blocked.remove(&goal);
            let mut obstacles = self.obstacles(&g, planned);
            if let Some(at) = allow_tiles.filter(|a| !a.is_empty()) {
                obstacles.retain(|e| !at.contains(&e.tile()));
            }
            let bounds = (bx.0, bx.1, bx.2 - 1, bx.3 - 1);
            let barriers = g.underground_barriers();
            let mut extra = self.nest_tiles(bx);
            extra.remove(&start);
            extra.remove(&goal);
            for pass in 0..=usize::from(!extra.is_empty()) {
                if pass == 1 { extra.clear(); }
                for _ in 0..6 {
                    let union = crate::geometry::routers::belt_router::BlockedUnion(vec![&blocked, &extra]);
                    let _tg = timing::stage("route");
                    let mut router = Router::new(&data, belt, &obstacles, bounds, &union, true)?;
                    router.set_underground_barriers(barriers.clone());
                    // Keep proven T-era belt routes on Aquilo; the surface-pipe heat-cost
                    // experiment is limited to fluid lines (p4/p5) to avoid layout holes.
                    router.set_heat_cost(false);
                    let route = router.route(start, d_in, goal, goal_dir, expansion_budget);
                    timing::add("route_build", router.stats.build_s);
                    timing::add("route_precheck", router.stats.precheck_s);
                    timing::add("route_astar", router.stats.astar_s);
                    match route {
                        Ok(rr) => {
                            if pass == 1 { crate::log_warn!("fai.logistics", "送料带 {:?} → {:?} 绕不开虫巢，贴着虫巢走", start, goal); }
                            return Ok(rr.entities);
                        }
                        Err(RouteError::SelfCross(t)) => { extra.insert(t); }
                        Err(RouteError::Route(s)) => { reason = s; break; }
                    }
                }
            }
        }
        Err(supply_err(format!("送料带 {} → {} 找不到路线：{}", tile_repr(start), tile_repr(goal), trunc_chars(&reason, 160))))
    }

    /// 智能送料寻路：先近距直连，再绕领地外缘走廊；全部干地候选框无解后再启用填水兜底。
    pub fn route_smart(&self, belt: &str, start: Tile, d_in: i64, goal: Tile, goal_dir: i64, planned: &[Entity], avoid: &TS, relax_tiles: Option<&HashSet<Tile>>, ignore_west_keepout: bool) -> Result<Vec<Entity>> {
        self.route_smart_with_access(belt, start, d_in, goal, goal_dir, planned,
            avoid, relax_tiles, ignore_west_keepout, None)
    }

    pub(crate) fn route_smart_with_access(&self, belt: &str, start: Tile, d_in: i64, goal: Tile,
        goal_dir: i64, planned: &[Entity], avoid: &TS, relax_tiles: Option<&HashSet<Tile>>,
        ignore_west_keepout: bool, port_access: Option<&TS>,
    ) -> Result<Vec<Entity>> {
        let mut errs: Vec<String> = Vec::new();
        let ocean_modes: &[bool] = if self.can_water_route() { &[false, true] } else { &[false] };
        for &allow_ocean in ocean_modes {
            match self.route_with_ocean(belt, start, d_in, goal, goal_dir, planned, avoid, false, true, relax_tiles, ignore_west_keepout, None, port_access, allow_ocean) {
                Ok(p) => return Ok(p),
                Err(e) if is_supply_err(&e) => errs.push(e.to_string()),
                Err(e) => return Err(e),
            }
            match self.route_with_ocean(belt, start, d_in, goal, goal_dir, planned, avoid, true, false, relax_tiles, ignore_west_keepout, None, port_access, allow_ocean) {
                Ok(p) => return Ok(p),
                Err(e) if is_supply_err(&e) => {
                    if !e.to_string().contains("没有可试的寻路范围") {
                        errs.push(format!("绕领地外缘：{}", e));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(supply_err(if errs.is_empty() { format!("送料带 {} → {} 找不到路线", tile_repr(start), tile_repr(goal)) } else { errs.join("；") }))
    }

    /// 矿场出口到口外：先近距直连，受阻时沿固定边界外缘绕行；全部干地候选框无解后再启用填水兜底；
    /// 若矿在总线北侧且口在南侧导致绕行完全不连通，改走总线预留缝隙地下带直穿。
    fn mine_leg(&self, belt: &str, start: Tile, d_in: i64, goal: Tile, goal_dir: i64, planned: &[Entity], avoid: &TS, port_access: Option<&TS>) -> Result<Vec<Entity>> {
        let mut errs: Vec<String> = Vec::new();
        let ocean_modes: &[bool] = if self.can_water_route() { &[false, true] } else { &[false] };
        for &allow_ocean in ocean_modes {
            match self.route_with_ocean(belt, start, d_in, goal, goal_dir, planned, avoid, false, true, None, false, None, port_access, allow_ocean) {
                Ok(p) => return Ok(p),
                Err(e) if is_supply_err(&e) => errs.push(e.to_string()),
                Err(e) => return Err(e),
            }
            match self.route_with_ocean(belt, start, d_in, goal, goal_dir, planned, avoid, true, false, None, false, None, port_access, allow_ocean) {
                Ok(p) => return Ok(p),
                Err(e) if is_supply_err(&e) => {
                    if !e.to_string().contains("没有可试的寻路范围") {
                        errs.push(format!("绕领地外缘：{}", e));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        if errs.iter().any(|e| e.contains("不连通")) {
            if let Some(p) = self.mine_leg_across_bus(belt, start, d_in, goal, goal_dir, planned, avoid, port_access)? {
                return Ok(p);
            }
        }
        Err(supply_err(errs.join("；")))
    }

    /// 矿在总线北侧、目标口在总线南侧且外绕不可达时，通过已有模块间空隙的地下带直穿总线（不占任何现有/未来车道）。
    #[allow(clippy::too_many_arguments)]
    fn mine_leg_across_bus(
        &self,
        belt: &str,
        start: Tile,
        d_in: i64,
        goal: Tile,
        goal_dir: i64,
        planned: &[Entity],
        avoid: &TS,
        port_access: Option<&TS>,
    ) -> Result<Option<Vec<Entity>>> {
        let Some(st) = self.c.bus_state(None) else {
            return Ok(None);
        };
        if st.lanes.is_empty() {
            return Ok(None);
        }
        let g = st.geom();
        if start.1 >= g.b || goal.1 <= g.slot_y() {
            return Ok(None);
        }
        let data = self.data();
        let bm = BusManager::new(st.clone(), data.clone());
        let mut bus_y0 = g.north_edge(st.rows() + 4) - 2;
        if let Some(pend) = self.pending_bus_area {
            bus_y0 = bus_y0.min(pend.y0);
        }
        for k in self.keepout_boxes(false).iter().take(3) {
            bus_y0 = bus_y0.min(k.1);
        }
        let cur_groups = (st.rows() - 1).div_euclid(GROUP) + 1;
        let need_groups = (g.b - (bus_y0 - 2) + GROUP_PITCH - 1).div_euclid(GROUP_PITCH);
        let groups = cur_groups.max(need_groups).max(1);

        let mut cols = bm.cross_candidates(&st);
        if cols.is_empty() {
            return Ok(None);
        }
        cols.sort_by_key(|&c| (c - goal.0).abs() * 4 + (c - start.0).abs());
        cols.truncate(16);

        let mut occ: HashSet<Tile> = self
            .c
            .bus_entities(None)
            .iter()
            .flat_map(|e| e.tiles().collect::<Vec<_>>())
            .collect();
        for e in self.built_entities() {
            occ.extend(e.tiles());
        }
        for e in planned {
            occ.extend(e.tiles());
        }
        occ.extend(avoid.iter().copied());
        occ.extend(self.port_reserve());

        let cross_geom = BusGeom {
            x0: g.x0,
            b: g.b,
            corridor: g.corridor,
            belt: belt.to_string(),
        };
        let (_, no_ai) = self.c.zones()?;
        let margin = self.c.s_margin().max(2);
        let can_water = self.can_water_route();
        let ocean_modes: &[bool] = if can_water { &[false, true] } else { &[false] };

        let mut usable: Vec<(bool, Vec<Entity>, Tile, Tile)> = Vec::new();
        for &c in &cols {
            let Ok((cross_ents, top, exit)) = cross_entities(&cross_geom, &data, c, groups, 1) else {
                continue;
            };
            if top.1 >= bus_y0 {
                continue;
            }
            if occ.contains(&top)
                || occ.contains(&exit)
                || cross_ents.iter().any(|e| e.tiles().any(|t| occ.contains(&t)))
            {
                continue;
            }
            let scan = self.c.scan_grid(c - margin, top.1 - margin, c + margin + 1, exit.1 + margin + 1)?;
            let tile_ok = |t: Tile, allow_wet: bool| -> bool {
                if is_tile_in_boxes(t, &no_ai) {
                    return false;
                }
                for dy in -margin..=margin {
                    for dx in -margin..=margin {
                        if scan.at((t.0 + dx, t.1 + dy)) == b'H' {
                            return false;
                        }
                    }
                }
                let ch = scan.at(t);
                if matches!(ch, b'A' | b'H' | b'X' | b'?' | b'L' | b'O' | b'D') {
                    return false;
                }
                if matches!(ch, b'~' | b'W' | b'I' | b'M') && !allow_wet {
                    return false;
                }
                true
            };
            let all_tiles_ok = |allow_wet: bool| {
                tile_ok(top, allow_wet)
                    && tile_ok(exit, allow_wet)
                    && cross_ents.iter().all(|e| e.tiles().all(|t| tile_ok(t, allow_wet)))
            };
            let dry_ok = all_tiles_ok(false);
            if !dry_ok && !(can_water && all_tiles_ok(true)) {
                continue;
            }
            usable.push((!dry_ok, cross_ents, top, exit));
            if usable.len() >= 6 {
                break;
            }
        }

        for &allow_ocean in ocean_modes {
            for (needs_water, cross_ents, top, exit) in &usable {
                if *needs_water && !allow_ocean {
                    continue;
                }
                let mut avoid_cross = avoid.clone();
                for e in cross_ents {
                    avoid_cross.extend(e.tiles());
                }
                let north = match self.route_with_ocean(
                    belt, start, d_in, *top, S, planned, &avoid_cross, false, true, None, false, None, None, allow_ocean,
                ) {
                    Ok(p) => p,
                    Err(e) if is_supply_err(&e) => match self.route_with_ocean(
                        belt, start, d_in, *top, S, planned, &avoid_cross, true, false, None, false, None, None, allow_ocean,
                    ) {
                        Ok(p) => p,
                        Err(e2) if is_supply_err(&e2) => continue,
                        Err(e2) => return Err(e2),
                    },
                    Err(e) => return Err(e),
                };
                let mut planned_south = planned.to_vec();
                planned_south.extend(north.iter().cloned());
                planned_south.extend(cross_ents.iter().cloned());
                let mut avoid_south = avoid_cross;
                for e in &north {
                    avoid_south.extend(e.tiles());
                }
                let south = match self.route_with_ocean(
                    belt, *exit, S, goal, goal_dir, &planned_south, &avoid_south, false, true, None, false, None, port_access, allow_ocean,
                ) {
                    Ok(p) => p,
                    Err(e) if is_supply_err(&e) => match self.route_with_ocean(
                        belt, *exit, S, goal, goal_dir, &planned_south, &avoid_south, true, false, None, false, None, port_access, allow_ocean,
                    ) {
                        Ok(p) => p,
                        Err(e2) if is_supply_err(&e2) => continue,
                        Err(e2) => return Err(e2),
                    },
                    Err(e) => return Err(e),
                };
                let mut combined = north;
                combined.extend(cross_ents.iter().cloned());
                combined.extend(south);
                return Ok(Some(combined));
            }
        }
        Ok(None)
    }

    // ---- 电线杆 ----

    /// 从矿场的杆子出发，沿送料带每隔不超过导线长度在带子旁边放一根，直到能连上 anchors 里的杆子。
    pub fn poles_along(&self, path: &[Entity], start_poles: &[Tile], anchors: &[Tile], pole: &str, taken: &TS, box_pad: i64) -> Result<Vec<Entity>> {
        self.poles_along_with_access(path, start_poles, anchors, pole, taken, box_pad, None, None)
    }

    pub(crate) fn poles_along_on_fill(
        &self, path: &[Entity], start_poles: &[Tile], anchors: &[Tile], pole: &str,
        taken: &TS, fillable: Option<&TS>,
    ) -> Result<Vec<Entity>> {
        self.poles_along_with_access(path, start_poles, anchors, pole, taken, 4, None, fillable)
    }

    fn poles_along_with_access(
        &self, path: &[Entity], start_poles: &[Tile], anchors: &[Tile], pole: &str, taken: &TS,
        box_pad: i64, port_access: Option<&TS>, fillable: Option<&TS>,
    ) -> Result<Vec<Entity>> {
        match self.poles_along_with_access_inner(path, start_poles, anchors, pole, taken, box_pad, port_access, fillable) {
            Ok(out) => Ok(out),
            Err(err)
                if fillable.is_none()
                    && is_supply_err(&err)
                    && matches!(
                        crate::rules::surface_ctx::canonical_planet(&self.c.surface()).as_str(),
                        "nauvis" | "gleba"
                    )
                    && self.c.tech().recipe_enabled("landfill") =>
            {
                let pts: Vec<Tile> = path
                    .iter()
                    .map(|e| e.tile())
                    .chain(start_poles.iter().copied())
                    .chain(anchors.iter().copied())
                    .collect();
                let Some((xmin, xmax, ymin, ymax)) = (|| {
                    Some((
                        pts.iter().map(|t| t.0).min()?,
                        pts.iter().map(|t| t.0).max()?,
                        pts.iter().map(|t| t.1).min()?,
                        pts.iter().map(|t| t.1).max()?,
                    ))
                })() else {
                    return Err(err);
                };
                let pad = (box_pad + 12).max(16);
                let b = (xmin - pad, ymin - pad, xmax + pad + 1, ymax + pad + 1);
                let g = self.c.scan_grid(b.0, b.1, b.2, b.3)?;
                let (_, no_ai) = self.c.zones()?;
                let margin = self.c.s_margin().max(2);
                let mut fill = TS::default();
                for y in b.1..b.3 {
                    for x in b.0..b.2 {
                        let t = (x, y);
                        if !matches!(g.at(t), b'~' | b'W')
                            || is_tile_in_boxes(t, &no_ai)
                            || (-margin..=margin).any(|dx| {
                                (-margin..=margin).any(|dy| g.at((x + dx, y + dy)) == b'H')
                            })
                        {
                            continue;
                        }
                        fill.insert(t);
                    }
                }
                if fill.is_empty() {
                    return Err(err);
                }
                self.poles_along_with_access_inner(
                    path,
                    start_poles,
                    anchors,
                    pole,
                    taken,
                    box_pad,
                    port_access,
                    Some(&fill),
                )
            }
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn poles_along_with_access_inner(
        &self, path: &[Entity], start_poles: &[Tile], anchors: &[Tile], pole: &str, taken: &TS,
        box_pad: i64, port_access: Option<&TS>, fillable: Option<&TS>,
    ) -> Result<Vec<Entity>> {
        let data = self.data();
        let wire = data.poles.get(pole).ok_or_else(|| Error::Key(pole.into()))?.wire_distance;
        if start_poles.is_empty() {
            return Ok(vec![]);
        }
        let tiles: Vec<Tile> = path.iter().map(|e| e.tile()).collect();
        let pts: Vec<Tile> = tiles.iter().chain(start_poles.iter()).chain(anchors.iter()).copied().collect();
        let (xmin, xmax) = (pts.iter().map(|t| t.0).min().unwrap(), pts.iter().map(|t| t.0).max().unwrap());
        let (ymin, ymax) = (pts.iter().map(|t| t.1).min().unwrap(), pts.iter().map(|t| t.1).max().unwrap());
        let bm_tiles: TS = self.c.bus_entities(None).iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        let cross_access = self.c.bus_state(None).and_then(|st| bus_cross_pole_access(&st, path, port_access));
        let eff_access = cross_access.as_ref().or(port_access);
        let load_box = |pad: i64| -> Result<((i64, i64, i64, i64), TS)> {
            let b = (xmin - pad, ymin - pad, xmax + pad + 1, ymax + pad + 1);
            let g = self.c.scan_grid(b.0, b.1, b.2, b.3)?;
            let mut blk = g.blocked_tiles(self.c.s_margin(), fillable);
            blk.extend(self.forbidden_with_access(b, true, false, true, eff_access)?);
            blk.extend(taken.iter().copied());
            blk.extend(bm_tiles.iter().copied());
            Ok((b, blk))
        };
        let (bx, mut bad) = load_box(box_pad)?;
        let near_anchor = |t: Tile| anchors.iter().any(|a| dist_i(t, *a) <= wire - 0.3);
        let mut last = *start_poles.iter().min_by(|a, b| {
            let da = if tiles.is_empty() { 0.0 } else { dist_i(**a, tiles[0]) };
            let db = if tiles.is_empty() { 0.0 } else { dist_i(**b, tiles[0]) };
            da.total_cmp(&db)
        }).unwrap();
        let mut out: Vec<Entity> = Vec::new();
        let hop_to = |last: Tile, targets: &[Tile], bad: &TS, out: &[Entity]| -> Result<Option<Vec<Tile>>> {
            if let Some(h) = Self::pole_hops(last, targets, bad, wire, bx, 40000) {
                return Ok(Some(h));
            }
            let (box2, mut bad2) = load_box((box_pad + 24).max(32))?;
            bad2.extend(out.iter().map(|e| e.tile()));
            Ok(Self::pole_hops(last, targets, &bad2, wire, box2, 40000))
        };
        if near_anchor(last) {
            return Ok(out);
        }
        let mut i = 0usize;
        while i < tiles.len() {
            if out.len() > tiles.len() + 50 {
                return Err(supply_err("沿送料带放电线杆没有进展"));
            }
            let mut j = i;
            while j + 1 < tiles.len() && dist_i(last, tiles[j + 1]) <= wire - 1.5 {
                j += 1;
            }
            let mut placed = false;
            let mut k = j as i64;
            while k >= i as i64 {
                let (tx, ty) = tiles[k as usize];
                for off in RING {
                    let t = (tx + off.0, ty + off.1);
                    if bad.contains(&t) || dist_i(last, t) > wire - 0.3 {
                        continue;
                    }
                    out.push(make(&data, pole, t.0, t.1, N)?.role("power"));
                    bad.insert(t);
                    last = t;
                    placed = true;
                    break;
                }
                if placed {
                    i = k as usize + 1;
                    break;
                }
                k -= 1;
            }
            if !placed {
                let ahead = tiles[(j + 3).min(tiles.len() - 1)];
                let r = wire.floor() as i64;
                let mut cands: Vec<Tile> = Vec::new();
                for dx in -r..=r {
                    for dy in -r..=r {
                        let t = (last.0 + dx, last.1 + dy);
                        if !bad.contains(&t) && dist_i(last, t) <= wire - 0.3 && dist_i(t, ahead) < dist_i(last, ahead) - 0.5 {
                            cands.push(t);
                        }
                    }
                }
                if cands.is_empty() {
                    if !anchors.is_empty() {
                        if let Some(hops) = hop_to(last, anchors, &bad, &out)? {
                            for ht in hops {
                                out.push(make(&data, pole, ht.0, ht.1, N)?.role("power"));
                                bad.insert(ht);
                            }
                            return Ok(out);
                        }
                    }
                    let rest: Vec<Tile> = tiles[(j + 1).min(tiles.len() - 1)..].to_vec();
                    let hb = if rest.is_empty() { None } else { hop_to(last, &rest, &bad, &out)? };
                    if let Some(hops) = hb {
                        for ht in hops {
                            out.push(make(&data, pole, ht.0, ht.1, N)?.role("power"));
                            bad.insert(ht);
                            last = ht;
                            if near_anchor(last) {
                                return Ok(out);
                            }
                        }
                        if j + 1 < tiles.len() {
                            let q = (0..tiles.len()).min_by(|a, b| (dist_i(tiles[*a], last) - *a as f64 * 1e-6).total_cmp(&(dist_i(tiles[*b], last) - *b as f64 * 1e-6))).unwrap();
                            i = (j + 1).max(q);
                            continue;
                        }
                        break;
                    }
                    return Err(supply_err(format!("送料带 {} 附近放不下电线杆", tile_repr(tiles[i]))));
                }
                let t = *cands.iter().min_by(|a, b| dist_i(**a, ahead).total_cmp(&dist_i(**b, ahead))).unwrap();
                out.push(make(&data, pole, t.0, t.1, N)?.role("power"));
                bad.insert(t);
                last = t;
                i = (0..tiles.len()).min_by(|a, b| (dist_i(tiles[*a], t) - *a as f64 * 1e-6).total_cmp(&(dist_i(tiles[*b], t) - *b as f64 * 1e-6))).unwrap();
            }
            if near_anchor(last) {
                return Ok(out);
            }
        }
        if anchors.is_empty() {
            return Ok(out);
        }
        let Some(hops) = hop_to(last, anchors, &bad, &out)? else {
            let a = *anchors.iter().min_by(|p, q| dist_i(**p, last).total_cmp(&dist_i(**q, last))).unwrap();
            return Err(supply_err(format!("电线杆从 {} 接不到电网杆子 {}", tile_repr(last), tile_repr(a))));
        };
        for t in hops {
            out.push(make(&data, pole, t.0, t.1, N)?.role("power"));
            bad.insert(t);
        }
        Ok(out)
    }

    /// 广度优先：每一跳不超过导线长度、落在空格上，直到落进某根锚点杆子的导线范围。返回新杆子位置。
    pub fn pole_hops(start: Tile, anchors: &[Tile], bad: &TS, wire: f64, bx: (i64, i64, i64, i64), limit: usize) -> Option<Vec<Tile>> {
        let reach = wire - 0.3;
        let r = reach.floor() as i64;
        let mut offs: Vec<(i64, i64)> = Vec::new();
        for dx in -r..=r {
            for dy in -r..=r {
                if (dx != 0 || dy != 0) && dist_i((dx, dy), (0, 0)) <= reach {
                    offs.push((dx, dy));
                }
            }
        }
        offs.sort_by(|p, q| dist_i(*q, (0, 0)).total_cmp(&dist_i(*p, (0, 0))));
        let mut zone: HashSet<Tile> = anchors.iter().copied().collect();
        for a in anchors {
            for (dx, dy) in &offs {
                zone.insert((a.0 + dx, a.1 + dy));
            }
        }
        if zone.contains(&start) {
            return Some(vec![]);
        }
        let (x0, y0, x1, y1) = (bx.0, bx.1, bx.2 - 1, bx.3 - 1);
        let mut prev: HashMap<Tile, Option<Tile>> = HashMap::new();
        prev.insert(start, None);
        let mut frontier = vec![start];
        let mut seen = 0usize;
        while !frontier.is_empty() && seen < limit {
            let mut nxt = Vec::new();
            for cur in &frontier {
                for (dx, dy) in &offs {
                    let t = (cur.0 + dx, cur.1 + dy);
                    if prev.contains_key(&t) || bad.contains(&t) || !(x0 <= t.0 && t.0 <= x1 && y0 <= t.1 && t.1 <= y1) {
                        continue;
                    }
                    prev.insert(t, Some(*cur));
                    seen += 1;
                    if zone.contains(&t) {
                        let mut path = Vec::new();
                        let mut q = Some(t);
                        while let Some(qq) = q {
                            if qq == start {
                                break;
                            }
                            path.push(qq);
                            q = prev[&qq];
                        }
                        path.reverse();
                        return Some(path);
                    }
                    nxt.push(t);
                }
            }
            frontier = nxt;
        }
        None
    }

    // ---- 共用煤线：分接 ----

    fn feed_tiles(belts: &[Entity]) -> Vec<Tile> {
        let mut t: Vec<Tile> = belts.iter().filter(|e| is_belt(&e.name)).map(|e| e.tile()).collect();
        t.pop();
        t
    }

    fn add_load(&mut self, key: &(String, String), need: f64) {
        add_load(&mut self.recs, key, need);
    }

    /// Take a record off the books; the lines it tapped get their load back.
    pub(crate) fn forget(&mut self, sid: &str) -> Option<SupplyRec> {
        forget(&mut self.recs, sid)
    }

    /// Move a record to a new key; the taps hanging off it follow.
    pub(crate) fn rename(&mut self, from: &str, to: &str) -> bool {
        rename(&mut self.recs, from, to)
    }

    pub fn tap_cap(&self, inserter: &str) -> f64 {
        match self.data().inserter_of(inserter) {
            Some(s) if s.electric && s.reach == 1 => s.items_per_s(1) * TAP_FACTOR,
            _ => 0.0,
        }
    }

    /// 分接机械臂看的那格带：从取料格顺着带子往下游走，电线够得着的最远一格普通传送带。
    fn gate_tile(&self, src: Tile, ins: Tile, planned: &[Entity]) -> Tile {
        let data = self.data();
        let mut belts: HashMap<Tile, Entity> = HashMap::new();
        for e in self.built_entities().into_iter().chain(planned.iter().cloned()) {
            if is_belt(&e.name) || is_ug(&e.name) {
                belts.insert(e.tile(), e);
            }
        }
        let (mut best, mut cur) = (src, src);
        let mut seen: HashSet<Tile> = [src].into_iter().collect();
        for _ in 0..(4 * GATE_REACH as i64 + 8) {
            let Some(e) = belts.get(&cur) else { break };
            let mut nxt = add(cur, e.d, 1);
            if is_ug(&e.name) && e.ug.as_deref() == Some("input") {
                let reach = data.undergrounds.get(&e.name).map(|u| u.max_distance).unwrap_or(5);
                let mut found = false;
                for k in 1..reach + 2 {
                    let t = add(cur, e.d, k);
                    if let Some(o) = belts.get(&t) {
                        if o.name == e.name && o.ug.as_deref() == Some("output") {
                            nxt = add(t, e.d, 1);
                            found = true;
                            break;
                        }
                    }
                }
                if !found {
                    break;
                }
            }
            if seen.contains(&nxt) || !belts.contains_key(&nxt) {
                break;
            }
            seen.insert(nxt);
            cur = nxt;
            if is_belt(&belts[&cur].name) && dist_i(cur, ins) <= GATE_REACH {
                best = cur;
            }
        }
        best
    }

    fn powered_poles(&self, anchors: &[Tile]) -> Vec<Tile> {
        let data = self.data();
        let mut out: Vec<Tile> = self.built_entities().iter().filter(|e| data.poles.contains_key(&e.name)).map(|e| e.tile()).collect();
        out.extend(anchors.iter().copied());
        out.extend(self.c.bus_poles(None));
        out
    }

    /// 找一处已建煤带分接；接不了返回 None。
    #[allow(clippy::too_many_arguments)]
    fn plan_tap(&self, item: &str, need: f64, goal: Tile, gdir: i64, planned: &[Entity], taken: &TS, belt: &str, pole: &str, inserter: &str, anchors: &[Tile], port_access: Option<&TS>) -> Result<Option<TapPlan>> {
        let data = self.data();
        let cap = self.tap_cap(inserter);
        if need <= 0.0 || need > cap {
            return Ok(None);
        }
        let mut sources: Vec<(i64, (String, String), Tile)> = Vec::new();
        for (rid, rec) in &self.recs {
            let Some(f) = rec.feeds.get(item) else { continue };
            if !f.can_supply_tap(need) {
                continue;
            }
            if let Some(job) = rec.job {
                if let Ok(status) = self.c.bridge().call("job_status", json!({"id": job})) {
                    let state = status["state"].as_str().filter(|s| !s.is_empty()).unwrap_or("done");
                    if !matches!(state, "done" | "done_with_conflicts") {
                        continue;
                    }
                }
            }
            // 核对根煤线的矿机是否仍有煤可采，避免把新炉子/产线分接到一条已挖空的死煤线上。
            let item_drills: Vec<Entity> = Self::legs(rec)
                .into_iter()
                .filter(|(k, _)| k == item)
                .flat_map(|(_, ds)| ds)
                .collect();
            if !item_drills.is_empty() && self.ore_left(&item_drills, item).ok() == Some(0) {
                continue;
            }
            let key = (rid.clone(), item.to_string());
            for t in pure_tap_tiles(rec, item) {
                sources.push(((t.0 - goal.0).abs() + (t.1 - goal.1).abs(), key.clone(), t));
            }
        }
        if sources.is_empty() {
            return Ok(None);
        }
        let cl = self.clusters(item, goal, 512)?;
        if !cl.is_empty() {
            let g = (goal.0 as f64, goal.1 as f64);
            let mine_d = cl
                .iter()
                .map(|c| {
                    let b = lua_list(c.get("box").unwrap_or(&Value::Null));
                    let f = |i: usize| b.get(i).and_then(as_f64).unwrap_or(0.0);
                    dist_f(g, (g.0.max(f(0)).min(f(2)), g.1.max(f(1)).min(f(3))))
                })
                .fold(f64::INFINITY, f64::min);
            let limit = mine_d * TAP_DETOUR.0 + TAP_DETOUR.1;
            sources.retain(|s| s.0 as f64 <= limit);
            if sources.is_empty() {
                return Ok(None);
            }
        }
        sources = select_diverse_tap_sources(sources, TAP_SOURCES, 12, 160);
        let xs: Vec<i64> = sources.iter().map(|s| s.2 .0).collect();
        let ys: Vec<i64> = sources.iter().map(|s| s.2 .1).collect();
        let ps = &data.poles[pole];
        let wire = ps.wire_distance;
        let pad = wire as i64 * 3;
        let bx = (xs.iter().min().unwrap() - pad, ys.iter().min().unwrap() - pad, xs.iter().max().unwrap() + pad + 1, ys.iter().max().unwrap() + pad + 1);
        let g = self.c.scan_grid(bx.0, bx.1, bx.2, bx.3)?;
        let obs = self.obstacles(&g, planned);
        let occ: TS = obs.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        let mut inflow: HashSet<Tile> = HashSet::new();
        let mut pickdrop: HashSet<Tile> = HashSet::new();
        for e in &obs {
            if is_belt(&e.name) || (is_ug(&e.name) && e.ug.as_deref() == Some("output")) {
                inflow.insert(add(e.tile(), e.d, 1));
            } else if is_splitter(&e.name) {
                inflow.extend(e.tiles().map(|t| add(t, e.d, 1)));
            } else if data.inserters.contains_key(&e.name) {
                let (a, b) = inserter_tiles(e, &data);
                pickdrop.insert(a);
                pickdrop.insert(b);
            }
        }
        let mut bad = g.blocked_tiles(self.c.s_margin(), None);
        bad.extend(self.forbidden_with_access(bx, true, false, true, port_access)?);
        bad.extend(taken.iter().copied());
        bad.extend(occ);
        let inside = |t: Tile| bx.0 <= t.0 && t.0 < bx.2 && bx.1 <= t.1 && t.1 < bx.3;
        let sd = ps.supply_distance.floor() as i64;
        let powered: Vec<Tile> = self.powered_poles(anchors).into_iter().filter(|p| inside(*p)).collect();
        let covered = |t: Tile| powered.iter().any(|p| (t.0 - p.0).abs() <= sd && (t.1 - p.1).abs() <= sd);
        let mut cands: Vec<TapCandidate> = Vec::new();
        for (_dist, key, src) in &sources {
            for dd in [0, 4, 8, 12] {
                let ins = add(*src, dd, 1);
                let drop = add(ins, dd, 1);
                if !(inside(ins) && inside(drop)) || bad.contains(&ins) || bad.contains(&drop) {
                    continue;
                }
                if inflow.contains(&drop) || pickdrop.contains(&drop) || pickdrop.contains(&ins) {
                    continue;
                }
                let mut poles: Vec<Tile> = Vec::new();
                if !covered(ins) {
                    let mut best: Option<Vec<Tile>> = None;
                    let added_i = bad.insert(ins);
                    let added_d = bad.insert(drop);
                    for off in &RING[..8] {
                        let pt = (ins.0 + off.0, ins.1 + off.1);
                        // pt ≠ ins/drop 时，临时放进 bad 的 ins/drop 不影响「pt in bad」的判断（与用原 bad 判等价）
                        if pt == ins || pt == drop || bad.contains(&pt) || !inside(pt) || pickdrop.contains(&pt) {
                            continue;
                        }
                        if let Some(hops) = Self::pole_hops(pt, &powered, &bad, wire, bx, 8000) {
                            if best.as_ref().map(|b| hops.len() + 1 < b.len()).unwrap_or(true) {
                                let mut v = vec![pt];
                                v.extend(hops);
                                best = Some(v);
                            }
                        }
                    }
                    if added_i {
                        bad.remove(&ins);
                    }
                    if added_d {
                        bad.remove(&drop);
                    }
                    let Some(b) = best else { continue };
                    poles = b;
                }
                let score = (drop.0 - goal.0).abs() + (drop.1 - goal.1).abs() + 4 * poles.len() as i64;
                cands.push(TapCandidate { score, key: key.clone(), src: *src, ins, dd, poles });
            }
        }
        for TapCandidate { key, src, ins, dd, poles, .. } in select_diverse_tap_candidates(cands, 16, 2) {
            let drop = add(ins, dd, 1);
            let mut avoid = taken.clone();
            avoid.insert(ins);
            avoid.extend(poles.iter().copied());
            let path = match self.route(belt, drop, dd, goal, gdir, planned, &avoid, false, true, None, false, None, port_access) {
                Ok(p) => p,
                Err(e) if is_supply_err(&e) => continue,
                Err(e) => return Err(e),
            };
            let gt = self.gate_tile(src, ins, planned);
            let mut tap = make(&data, inserter, ins.0, ins.1, opposite(dd))?.role("tap");
            tap.gate = Some((gt.0, gt.1, item.to_string(), GATE_MIN));
            let mut extra = vec![tap];
            for t in &poles {
                extra.push(make(&data, pole, t.0, t.1, N)?.role("power"));
            }
            let belts = path.len();
            return Ok(Some(TapPlan { path, extra, src: key, at: src, belts, poles: poles.len(), gate: gt }));
        }
        Ok(None)
    }

    // ---- 预检冲突的处理（挡口的自家电杆、成片悬崖、同一个口反复失败）----

    fn pole_spot(&self, name: &str, old: Tile, blocked: &HashSet<Tile>) -> Result<Option<Tile>> {
        let data = self.data();
        let Some(spec) = data.poles.get(name) else { return Ok(None) };
        if spec.size != (1, 1) {
            return Ok(None);
        }
        let (cx, cy) = (old.0 as f64 + 0.5, old.1 as f64 + 0.5);
        let reach = spec.wire_distance;
        let got = match self.c.bridge().call("inspect_entities", json!({"position": [cx, cy], "radius": reach + 8.0, "limit": 500, "surface": self.c.surface()})) {
            Ok(g) => g,
            Err(ex) => {
                crate::log_warn!("fai.supply", "读电杆 {} 周围失败：{}", tile_repr(old), ex);
                return Ok(None);
            }
        };
        let mut neighbours = Vec::new();
        let mut others = Vec::new();
        let mut consumers = Vec::new();
        for e in lua_list(got.get("entities").unwrap_or(&Value::Null)) {
            let nm = e.get("name").map(as_str_lossy).unwrap_or_default();
            let ex_ = e.get("x").and_then(as_f64).unwrap_or(0.0);
            let ey_ = e.get("y").and_then(as_f64).unwrap_or(0.0);
            if let Some(ps) = data.poles.get(&nm) {
                if (ex_ - cx).abs() < 0.01 && (ey_ - cy).abs() < 0.01 {
                    continue;
                }
                others.push((ex_, ey_, ps.supply_distance));
                if dist_f((ex_, ey_), (cx, cy)) <= reach.min(ps.wire_distance) + 1e-6 {
                    neighbours.push((ex_, ey_, ps.wire_distance));
                }
            } else if data.is_electric(&nm) {
                let (w, h) = data.size_of(&nm).unwrap_or((1, 1));
                consumers.push((ex_ - w as f64 / 2.0, ey_ - h as f64 / 2.0, ex_ + w as f64 / 2.0, ey_ + h as f64 / 2.0));
            }
        }
        let r = POLE_MOVE_RADIUS;
        let g = self.c.scan_grid(old.0 - r - 1, old.1 - r - 1, old.0 + r + 2, old.1 + r + 2)?;
        Ok(pick_pole_spot(old, spec.supply_distance, reach, &neighbours, &consumers, &others, blocked, &|t| is_free_ch(g.at(t)), POLE_MOVE_RADIUS))
    }

    /// 冲突点周围整段悬崖（外包框外再让 CLIFF_PAD 格）。
    fn cliff_tiles(&self, points: &[(f64, f64)]) -> HashSet<Tile> {
        let xs: Vec<f64> = points.iter().map(|p| p.0).collect();
        let ys: Vec<f64> = points.iter().map(|p| p.1).collect();
        let fmin = |v: &[f64]| v.iter().copied().fold(f64::INFINITY, f64::min);
        let fmax = |v: &[f64]| v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let area = json!([[fmin(&xs).floor() as i64 - CLIFF_SCAN, fmin(&ys).floor() as i64 - CLIFF_SCAN], [fmax(&xs).ceil() as i64 + CLIFF_SCAN, fmax(&ys).ceil() as i64 + CLIFF_SCAN]]);
        let det = match self.c.bridge().call("terrain_detail", json!({"area": area, "water": false, "meltable": false, "surface": self.c.surface()})) {
            Ok(d) => d,
            Err(ex) => {
                crate::log_warn!("fai.supply", "读悬崖失败：{}", ex);
                return HashSet::new();
            }
        };
        let mut out = HashSet::new();
        for c in lua_list(det.get("cliffs").unwrap_or(&Value::Null)) {
            let b: Vec<f64> = lua_list(c.get("box").unwrap_or(&Value::Null)).iter().filter_map(as_f64).collect();
            if b.len() < 4 {
                continue;
            }
            for x in (b[0].floor() as i64 - CLIFF_PAD)..(b[2].ceil() as i64 + CLIFF_PAD) {
                for y in (b[1].floor() as i64 - CLIFF_PAD)..(b[3].ceil() as i64 + CLIFF_PAD) {
                    out.insert((x, y));
                }
            }
        }
        out
    }

    /// 把一轮预检冲突变成下一轮约束：挡路的自家电杆挪开，撞上悬崖整段让开，其余让开冲突格 3×3。
    pub(crate) fn absorb_conflicts(&self, conflicts: &[Json], avoid: &mut TS, relocated: &mut IndexMap<Tile, Entity>, remove_boxes: &mut Vec<Json>, pole_bad: &mut HashSet<Tile>, planned: &[Entity]) -> Result<bool> {
        let data = self.data();
        let mut progress = false;
        let new_at: HashMap<Tile, Tile> = relocated.iter().map(|(old, e)| (e.tile(), *old)).collect();
        let mut cliffs: Vec<(f64, f64)> = Vec::new();
        let taken: HashSet<Tile> = planned.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        for cf in conflicts {
            let (Some(fx), Some(fy)) = (cf.get("x").and_then(as_f64), cf.get("y").and_then(as_f64)) else { continue };
            let (cx, cy) = (fx.floor() as i64, fy.floor() as i64);
            if let Some(&old) = new_at.get(&(cx, cy)) {
                pole_bad.insert((cx, cy));
                let blk: HashSet<Tile> = taken.iter().copied().chain(avoid.iter().copied())
                    .chain(pole_bad.iter().copied()).chain(relocated.values().flat_map(Entity::tiles)).collect();
                let nm = relocated[&old].name.clone();
                if let Some(spot) = self.pole_spot(&nm, old, &blk)? {
                    relocated.insert(old, make(&data, &nm, spot.0, spot.1, N)?.role("power"));
                    progress = true;
                }
                continue;
            }
            let at = xy(cf.get("at"));
            let what = cf.get("what").filter(|v| truthy(v)).map(as_str_lossy).unwrap_or_default();
            if cf.get("reason").and_then(|v| v.as_str()) == Some("ai_entity") && data.poles.contains_key(&what) {
                if let Some(a) = at {
                    let old = (a.0.floor() as i64, a.1.floor() as i64);
                    if relocated.contains_key(&old) {
                        continue;
                    }
                    let mut blk: HashSet<Tile> = taken.iter().copied().chain(avoid.iter().copied())
                        .chain(pole_bad.iter().copied()).chain(relocated.values().flat_map(Entity::tiles)).collect();
                    blk.insert((cx, cy));
                    if let Some(spot) = self.pole_spot(&what, old, &blk)? {
                        relocated.insert(old, make(&data, &what, spot.0, spot.1, N)?.role("power"));
                        remove_boxes.push(json!([[old.0 as f64 + 0.1, old.1 as f64 + 0.1], [old.0 as f64 + 0.9, old.1 as f64 + 0.9]]));
                        progress = true;
                        continue;
                    }
                }
            }
            if cf.get("reason").and_then(|v| v.as_str()) == Some("cliff") {
                cliffs.push(at.unwrap_or((cx as f64 + 0.5, cy as f64 + 0.5)));
            }
            for dx in -1..=1 {
                for dy in -1..=1 {
                    avoid.insert((cx + dx, cy + dy));
                }
            }
        }
        if !cliffs.is_empty() {
            let more: Vec<Tile> = self.cliff_tiles(&cliffs).into_iter().filter(|t| !avoid.contains(t)).collect();
            if !more.is_empty() {
                avoid.extend(more);
                progress = true;
            }
        }
        Ok(progress)
    }

    /// 同一个口上次失败的冲突还在就直接返回上次的结果。
    fn cached_failure(&self, sid: &str, mode: &str) -> Option<Json> {
        let _timer = timing::stage("failure_cache");
        let key = (self.c.surface(), sid.to_string());
        let (age, out, specs, route) = {
            let f = failed().lock().unwrap();
            let r = f.get(&key)?;
            (r.t.elapsed().as_secs_f64(), r.out.clone(), r.specs.clone(), r.route)
        };
        let with = |note: String| -> Json {
            let mut o = out.as_object().cloned().unwrap_or_default();
            o.insert("cached".into(), json!(true));
            o.insert("note".into(), json!(note));
            Value::Object(o)
        };
        if route {
            if age > ROUTE_FAIL_TTL_S {
                failed().lock().unwrap().remove(&key);
                return None;
            }
            return Some(with(format!(
                "{:.0} 分钟前同一个口刚寻路失败过（{:.0} 分钟内不重跑，省下几分钟）；换个口、先清掉挡路的建筑，或过一会儿再试",
                age / 60.0,
                ROUTE_FAIL_TTL_S / 60.0
            )));
        }
        if age > FAIL_TTL_S || specs.is_empty() {
            failed().lock().unwrap().remove(&key);
            return None;
        }
        let pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()})).ok()?;
        if lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).is_empty() {
            failed().lock().unwrap().remove(&key);
            return None;
        }
        Some(with("和上次失败时同样的冲突还在，没有重新规划（省下几分钟）；先处理挡路的东西，或换个口/换个位置".into()))
    }

    fn remember_failure(&self, sid: &str, out: &Json, specs: &[Json], conflicts: &[Json]) {
        let hit: Vec<Json> = conflicts
            .iter()
            .filter_map(|cf| {
                let i = cf.get("i").filter(|v| v.is_number()).and_then(as_f64)? as i64;
                if 0 < i && i as usize <= specs.len() {
                    Some(specs[i as usize - 1].clone())
                } else {
                    None
                }
            })
            .take(8)
            .collect();
        failed().lock().unwrap().insert((self.c.surface(), sid.into()), FailRec { t: Instant::now(), out: out.clone(), specs: hit, route: false });
    }

    pub fn clear_cached_failure(&self, sid: &str) {
        failed().lock().unwrap().remove(&(self.c.surface(), sid.to_string()));
    }

    fn conflict_summary(conflicts: &[Json]) -> String {
        let parts: Vec<String> = conflicts
            .iter()
            .take(3)
            .map(|c| {
                let what = c.get("what").filter(|v| truthy(v)).or(c.get("name")).cloned().unwrap_or(Value::Null);
                py_tuple_repr(&[what, c.get("x").cloned().unwrap_or(Value::Null), c.get("y").cloned().unwrap_or(Value::Null), c.get("reason").cloned().unwrap_or(Value::Null)])
            })
            .collect();
        format!("冲突 {} 处，例 [{}]", conflicts.len(), parts.join(", "))
    }

    // ---- 主流程 ----

    /// 给一个输入口送料。target 是口外那一格（送料带最后一节放这里，朝 d 流进口）。
    pub fn supply(&mut self, sid: &str, items: &[String], target: Tile, d: i64, rate: f64, split: Option<&IndexMap<String, f64>>, anchors: &[Tile], mode: &str, belt: &str, pole: &str, opt: SupplyOpts) -> Result<Json> {
        let own: HashSet<Tile> = inlet_pocket(target, d, items.len() > 1).into_iter().collect();
        let saved = std::mem::replace(&mut self.port_exempt, own);
        let out = self.supply_to(sid, items, target, d, rate, split, anchors, mode, belt, pole, opt);
        self.port_exempt = saved;
        out
    }

    fn supply_to(&mut self, sid: &str, items: &[String], target: Tile, d: i64, rate: f64, split: Option<&IndexMap<String, f64>>, anchors: &[Tile], mode: &str, belt: &str, pole: &str, opt: SupplyOpts) -> Result<Json> {
        if self.recs.contains_key(sid) {
            return Ok(json!({"ok": true, "id": sid, "skipped": "已建过"}));
        }
        if let Some(c) = self.cached_failure(sid, mode) {
            return Ok(c);
        }
        let data = self.data();
        let raw = data.raw_resources();
        let bad_items: Vec<&String> = items.iter().filter(|i| !raw.contains(*i)).collect();
        if !bad_items.is_empty() || items.is_empty() || items.len() > 2 {
            return Err(supply_err(format!("只能从矿区直送原矿/煤，{} 不行", py_repr(&json!(items)))));
        }
        let empty = IndexMap::new();
        let split = split.unwrap_or(&empty);
        let mut legs: Vec<(String, Tile, i64, f64)> = Vec::new();
        let mut planned_base: Vec<Entity> = Vec::new();
        if items.len() == 1 {
            legs.push((items[0].clone(), target, d, *split.get(&items[0]).unwrap_or(&rate)));
        } else {
            let ore = items.iter().find(|i| !is_fuel(i)).unwrap_or(&items[0]).clone();
            let other = items.iter().find(|i| **i != ore).unwrap().clone();
            planned_base.push(make(&data, belt, target.0, target.1, d)?.role("merge"));
            legs.push((ore.clone(), add(target, left_of(d), 1), right_of(d), *split.get(&ore).unwrap_or(&rate)));
            legs.push((other.clone(), add(target, right_of(d), 1), left_of(d), *split.get(&other).unwrap_or(&(rate * 0.1))));
        }
        let leg_goals: HashSet<Tile> = legs.iter().map(|l| l.1).collect();
        let mut avoid: TS = opt.keep_free.iter().copied().filter(|t| *t != target && !leg_goals.contains(t)).collect();
        let mut last_err = String::new();
        let mut relocated: IndexMap<Tile, Entity> = IndexMap::new();
        let mut remove_boxes: Vec<Json> = Vec::new();
        let mut pole_bad: HashSet<Tile> = HashSet::new();
        let mut progress = false;
        let mut last_conflicts: Vec<Json> = Vec::new();
        let mut last_specs: Vec<Json> = Vec::new();
        let mut tries = 0;
        for attempt in 0..opt.attempts + OBSTACLE_EXTRA_TRIES {
            if attempt >= opt.attempts && !progress {
                break;
            }
            tries = attempt + 1;
            let mut planned: Vec<Entity> = planned_base.iter().cloned().chain(relocated.values().cloned()).collect();
            let mut mines: Vec<Json> = Vec::new();
            let mut power_poles: Vec<Entity> = Vec::new();
            let mut leg_paths: Vec<(Layout, Vec<Entity>)> = Vec::new();
            let mut leg_mines: Vec<(String, Layout)> = Vec::new();
            let mut feeds: IndexMap<String, Feed> = IndexMap::new();
            let mut short: IndexMap<String, f64> = IndexMap::new();
            let mut taps: Vec<((String, String), f64)> = Vec::new();
            let mut tap_poles: Vec<Entity> = Vec::new();
            let plan_res: Result<()> = (|| {
                for (item, goal, gdir, r) in &legs {
                    let mut taken: TS = planned.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                    taken.extend(avoid.iter().copied());
                    taken.extend(leg_goals.iter().copied().filter(|g| g != goal));
                    let mut tap = None;
                    if opt.share && is_fuel(item) {
                        tap = self.plan_tap(item, *r, *goal, *gdir, &planned, &taken, belt, pole, &opt.inserter, anchors, opt.port_access.as_ref())?;
                    }
                    if let Some(tp) = tap {
                        planned.extend(tp.path.iter().cloned());
                        planned.extend(tp.extra.iter().cloned());
                        tap_poles.extend(tp.extra.iter().filter(|e| e.role == "power").cloned());
                        feeds.insert(item.clone(), Feed { tiles: Self::feed_tiles(&tp.path), cap: self.tap_cap(&opt.inserter), load: *r, parent: Some(tp.src.clone()), tappable: opt.tappable });
                        taps.push((tp.src.clone(), *r));
                        mines.push(json!({"item": item, "tap": tp.src.0, "at": [tp.at.0, tp.at.1], "belts": tp.belts, "poles": tp.poles, "gate": [tp.gate.0, tp.gate.1]}));
                        continue;
                    }
                    let extra_r = if is_fuel(item) && opt.tappable { opt.reserve.get(item).copied().unwrap_or(0.0) } else { 0.0 };
                    let use_drill = self.drill_for(item, &opt.drill);
                    let mut n = self.drills_for(item, r + extra_r, &use_drill)?;
                    let spec = MineSpec { resource: item.clone(), drills: n, drill: use_drill.clone(), belt: belt.into(), pole: pole.into() };
                    let mut tried = TS::default();
                    let mut rejected_route = None;
                    let mut chosen: Option<(Layout, Vec<Entity>, Option<crate::geometry::templates::base::Port>, HashSet<Tile>)> = None;
                    let max_sites = if crate::rules::surface_ctx::canonical_planet(&self.c.surface()) == "fulgora" { 12 } else { MINE_SITES };
                    for site in 0..max_sites {
                        let mut av = taken.clone();
                        av.extend(tried.iter().copied());
                        let mine = match self.fit_mine(&spec, *goal, &av) {
                            Ok(mine) => mine,
                            Err(error) if is_supply_err(&error) && rejected_route.is_some() =>
                                return Err(supply_err(format!("{}；备用矿场：{error}", rejected_route.unwrap()))),
                            Err(error) => return Err(error),
                        };
                        let port = mine.ports.iter().find(|p| p.kind == "out").cloned().ok_or_else(|| supply_err("矿场布局缺出口"))?;
                        let fport = mine.ports.iter().find(|p| p.kind == "in" && p.external).cloned();
                        let here: Vec<Entity> = planned.iter().cloned().chain(mine.entities.iter().cloned()).collect();
                        let f_keep: HashSet<Tile> = fport.as_ref().map(|f| [f.outside(), add(f.outside(), opposite(f.d), 1)].into_iter().collect()).unwrap_or_default();
                        let mut taken2: TS = here.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                        taken2.extend(avoid.iter().copied());
                        taken2.extend(leg_goals.iter().copied().filter(|g| g != goal));
                        taken2.extend(f_keep.iter().copied());
                        match self.mine_leg(belt, port.outside(), port.d, *goal, *gdir, &here, &taken2, opt.port_access.as_ref()) {
                            Ok(path) => {
                                chosen = Some((mine, path, fport, f_keep));
                                break;
                            }
                            Err(ex) => {
                                if !is_supply_err(&ex) || site == max_sites - 1 {
                                    return Err(ex);
                                }
                                tried.extend(mine.entities.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()));
                                tried.insert(port.outside());
                                if should_blacklist_mine_cluster(&ex.to_string()) {
                                    if let Some(b) = mine.info.get("cluster_box").and_then(|v| v.as_array()) {
                                        let bx0 = b.first().and_then(as_i64).unwrap_or(0);
                                        let by0 = b.get(1).and_then(as_i64).unwrap_or(0);
                                        let bx1 = b.get(2).and_then(as_i64).unwrap_or(0);
                                        let by1 = b.get(3).and_then(as_i64).unwrap_or(0);
                                        for x in (bx0 - 4)..=(bx1 + 4) {
                                            for y in (by0 - 4)..=(by1 + 4) {
                                                tried.insert((x, y));
                                            }
                                        }
                                    }
                                    let (ox, oy) = port.outside();
                                    for x in (ox - TRIED_PAD)..=(ox + TRIED_PAD) {
                                        for y in (oy - TRIED_PAD)..=(oy + TRIED_PAD) {
                                            tried.insert((x, y));
                                        }
                                    }
                                }
                                rejected_route = Some(ex.to_string());
                            }
                        }
                    }
                    let (mine, path, fport, f_keep) = chosen.unwrap();
                    let port = mine.ports.iter().find(|p| p.kind == "out").cloned().unwrap();
                    planned.extend(mine.entities.iter().cloned());
                    planned.extend(path.iter().cloned());
                    if info_i(&mine.info, "drills") < n {
                        short.insert(item.clone(), r + extra_r - info_f(&mine.info, "rate"));
                        n = info_i(&mine.info, "drills");
                    }
                    let mut fb: Vec<Entity> = mine.entities.iter().filter(|e| e.role == "mine").cloned().collect();
                    fb.extend(path.iter().cloned());
                    feeds.insert(item.clone(), Feed { tiles: Self::feed_tiles(&fb), cap: info_f(&mine.info, "rate"), load: *r, parent: None, tappable: opt.tappable });
                    let mut rec_m = json!({"item": item, "drills": n, "at": [port.outside().0, port.outside().1], "rate": py_round(info_f(&mine.info, "rate"), 3),
                                           "belts": path.iter().filter(|e| is_belt(&e.name) || is_ug(&e.name)).count(), "nest": mine.info.get("nest_dist").cloned().unwrap_or(Value::Null)});
                    if let Some(f) = &fport {
                        rec_m["fluid_port"] = json!({"port": f.name, "items": f.items, "at": [f.outside().0, f.outside().1], "d": f.d, "rate": py_round(f.rate, 3)});
                        avoid.extend(f_keep.iter().copied());
                    }
                    mines.push(rec_m);
                    leg_mines.push((item.clone(), mine.clone()));
                    leg_paths.push((mine, path));
                }
                let mut taken: TS = planned.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                taken.extend(avoid.iter().copied());
                for k in 0..leg_paths.len() {
                    let (mine, path) = &leg_paths[k];
                    let mpoles: Vec<Tile> = mine.entities.iter().filter(|e| data.poles.contains_key(&e.name)).map(|e| e.tile()).collect();
                    let built: Vec<Tile> = self.recs.values().flat_map(|r| r.entities.iter()).filter(|e| data.poles.contains_key(&e.name) && dist_i(e.tile(), target) <= 48.0).map(|e| e.tile()).collect();
                    let mut near: Vec<Tile> = anchors.to_vec();
                    near.extend(built);
                    near.extend(power_poles.iter().chain(tap_poles.iter()).map(|e| e.tile()));
                    if k > 0 {
                        near.extend(leg_paths[..k].iter().flat_map(|(m, _)| m.entities.iter()).filter(|e| data.poles.contains_key(&e.name)).map(|e| e.tile()));
                    }
                    let ps = self.poles_along_with_access(
                        path, &mpoles, &near, pole, &taken, 4, opt.port_access.as_ref(), None,
                    )?;
                    taken.extend(ps.iter().map(|e| e.tile()));
                    power_poles.extend(ps);
                }
                planned.extend(power_poles.iter().cloned());
                Ok(())
            })();
            if let Err(ex) = plan_res {
                if !is_supply_err(&ex) {
                    return Err(ex);
                }
                let msg = ex.to_string();
                let out_err = json!({"ok": false, "id": sid, "reason": msg, "attempt": attempt + 1});
                if msg.contains("找不到路线") || msg.contains("不连通") {
                    failed().lock().unwrap().insert((self.c.surface(), sid.into()), FailRec { t: Instant::now(), out: out_err.clone(), specs: vec![], route: true });
                }
                return Ok(out_err);
            }
            let specs = self.c.to_specs(&planned);
            let mut args = json!({"entities": specs, "mode": mode, "surface": self.c.surface()});
            if !remove_boxes.is_empty() {
                args["remove_ai"] = json!(remove_boxes);
            }
            let mut pre = self.c.bridge().call("check_placement", args.clone())?;
            let mut conflicts: Vec<Json> = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
            let mut pf = pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0);
            if mode == "instant"
                && (!conflicts.is_empty() || pf != 0)
                && conflicts
                    .iter()
                    .any(|row| matches!(row["reason"].as_str(), Some("water" | "meltable")))
            {
                let mut diff = crate::geometry::bus_layout::Diff {
                    add: planned.clone(),
                    remove: relocated
                        .iter()
                        .filter_map(|(old, e)| make(&data, &e.name, old.0, old.1, N).ok())
                        .collect(),
                };
                if crate::execution::terrain::fill_blocking_water(
                    &self.c,
                    &format!("supply:{sid}"),
                    &mut pre,
                    &mut diff,
                    false,
                )? {
                    pre = self.c.bridge().call("check_placement", args.clone())?;
                    conflicts = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
                    pf = pre
                        .get("preflight")
                        .and_then(|p| p.get("conflict"))
                        .and_then(as_i64)
                        .unwrap_or(0);
                }
            }
            if conflicts.is_empty() && pf == 0 {
                let mut bargs = json!({"entities": specs, "mode": mode, "label": format!("supply:{}", sid), "atomic": true, "surface": self.c.surface()});
                if !remove_boxes.is_empty() {
                    bargs["remove_ai"] = json!(remove_boxes);
                }
                let sub = self.c.bridge().call("build", bargs)?;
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
                for (it, mn) in &leg_mines {
                    self.note_nest(it, mn);
                }
                self.recs.insert(sid.into(), SupplyRec { id: sid.into(), items: items.to_vec(), target, d, entities: planned.clone(), job, mines: mines.clone(), feeds, fluid: None });
                for (key, r) in &taps {
                    self.add_load(key, *r);
                }
                self.save()?;
                let cor_ents: Vec<Entity> = planned.iter().filter(|e| is_belt(&e.name) || is_ug(&e.name)).cloned().collect();
                let mut ddu = IndexMap::new();
                ddu.insert(self.store_key(), self.recs_json());
                self.c.commit_logistics_artifacts(CommitArgs {
                    description: format!("mining_supply:{}", sid),
                    corridor_id: Some(format!("cor:belt:{}", sid)),
                    corridor_kind: Some("belt_trunk".into()),
                    corridor_entities: cor_ents,
                    port_kind: Some("belt".into()),
                    port_resources: items.to_vec(),
                    port_target: Some(target),
                    connector_id: format!("cor:belt:{}", sid),
                    built_entities: planned.clone(),
                    module_id: sid.into(),
                    district_data_updates: ddu,
                    ..Default::default()
                })?;
                let kw: f64 = planned.iter().map(|e| if e.name == BIG_DRILL { BIG_DRILL_KW } else { drill_kw(&e.name) }).sum();
                let mut fluid_ports: Vec<Json> = mines.iter().filter_map(|m| m.get("fluid_port").filter(|v| v.is_object()).cloned()).collect();
                let missing = sub.get("missing").filter(|v| truthy(v)).cloned().unwrap_or(Value::Null);
                let mut out = json!({"ok": true, "id": sid, "job": sub.get("job").cloned().unwrap_or(Value::Null), "entities": planned.len(), "mines": mines,
                                     "poles": power_poles.len() + tap_poles.len(), "power_kw": kw, "missing": missing});
                failed().lock().unwrap().remove(&(self.c.surface(), sid.to_string()));
                if !relocated.is_empty() {
                    out["moved_poles"] = json!(relocated.iter().map(|(o, e)| json!({"from": [o.0, o.1], "to": [e.x, e.y]})).collect::<Vec<_>>());
                }
                let mut mines_now = out["mines"].as_array().cloned().unwrap_or_default();
                for (item, need) in &short {
                    let r = self.make_up(sid, item, *need, anchors, mode, belt, pole, &opt.drill, &mut mines_now, &mut fluid_ports)?;
                    for (k, v) in r {
                        out[k] = v;
                    }
                }
                out["mines"] = json!(mines_now);
                if !fluid_ports.is_empty() {
                    out["fluid_ports"] = json!(fluid_ports);
                }
                return Ok(out);
            }
            progress = self.absorb_conflicts(&conflicts, &mut avoid, &mut relocated, &mut remove_boxes, &mut pole_bad, &planned)?;
            last_err = Self::conflict_summary(&conflicts);
            if let Some(reject) = pre.get("water_fill_reject").and_then(Json::as_str) {
                last_err.push_str(&format!("（填水拒因：{reject}）"));
            }
            last_conflicts = conflicts;
            last_specs = specs;
        }
        let out = json!({"ok": false, "id": sid, "reason": format!("连续 {} 次预检都有冲突：{}", tries, last_err)});
        self.remember_failure(sid, &out, &last_specs, &last_conflicts);
        Ok(out)
    }

    /// 主矿场放不下要的台数：差额就近另开矿场并进同一条送料腿，最多 SPLIT_EXTRA 处。
    fn make_up(&mut self, sid: &str, item: &str, mut need: f64, anchors: &[Tile], mode: &str, belt: &str, pole: &str, drill: &str, mines: &mut Vec<Json>, fluid_ports: &mut Vec<Json>) -> Result<Map> {
        let mut warns: Vec<String> = Vec::new();
        let mut exhausted = true;
        for _ in 0..SPLIT_EXTRA {
            if need <= 1e-6 {
                exhausted = false;
                break;
            }
            let r = self.extend_inner(sid, item, anchors, mode, belt, pole, drill, Some(need), 3, 6, true, true)?;
            if !r.get("ok").map(truthy).unwrap_or(false) {
                warns.push(format!("{} 主矿场放不下全部采矿机，补开矿场失败（还差 {:.2}/s）：{}", item, need, r.get("reason").map(|v| if v.is_string() { as_str_lossy(v) } else { py_repr(v) }).unwrap_or_else(|| "None".into())));
                exhausted = false;
                break;
            }
            need -= r.get("rate").and_then(as_f64).unwrap_or(0.0);
            let mut mrec = json!({"item": item, "drills": r["drills"], "rate": r["rate"], "joins": r["joins"], "extends": true});
            if r["bypass"] == true {
                mrec["bypass"] = json!(true);
            }
            if let Some(fp) = r.get("fluid_port").filter(|v| v.is_object()) {
                mrec["fluid_port"] = fp.clone();
                fluid_ports.push(fp.clone());
            }
            mines.push(mrec);
        }
        // 循环没被 break 才检查剩余差额
        if exhausted && need > 1e-6 {
            warns.push(format!("{} 开了 {} 处补充矿场还差 {:.2}/s", item, SPLIT_EXTRA, need));
        }
        let mut m = Map::new();
        if !warns.is_empty() {
            m.insert("warnings".into(), json!(warns));
        }
        Ok(m)
    }

    // ---- 矿挖空了 ----

    pub(crate) fn legs(rec: &SupplyRec) -> Vec<(String, Vec<Entity>)> {
        let drills: Vec<Entity> = rec.entities.iter().filter(|e| e.role == "drill").cloned().collect();
        let mut out = Vec::new();
        let mut k = 0usize;
        for m in &rec.mines {
            let n = m.get("drills").filter(|v| truthy(v)).and_then(as_i64).unwrap_or(0);
            if n <= 0 {
                continue;
            }
            let end = (k + n as usize).min(drills.len());
            out.push((m.get("item").map(as_str_lossy).unwrap_or_default(), drills[k.min(drills.len())..end].to_vec()));
            k += n as usize;
        }
        out
    }

    /// 这几台采矿机采矿范围里还剩多少格 item 矿（格数）。
    pub fn ore_left(&self, drills: &[Entity], item: &str) -> Result<i64> {
        let area: HashSet<Tile> = drills.iter().flat_map(|e| self.mining_area(e)).collect();
        if area.is_empty() {
            return Ok(0);
        }
        let (x0, x1) = (area.iter().map(|t| t.0).min().unwrap(), area.iter().map(|t| t.0).max().unwrap());
        let (y0, y1) = (area.iter().map(|t| t.1).min().unwrap(), area.iter().map(|t| t.1).max().unwrap());
        let rows = self.resource_rows((x0, y0, x1 + 1, y1 + 1), item)?;
        Ok(area.iter().filter(|t| rows.get(t) == Some(&b'O')).count() as i64)
    }

    /// 一次 RCON 同时核对采矿区的目标矿储量与异种固体矿污染格（防混矿）。
    fn ore_amount_and_purity(&self, drills: &[Entity], item: &str) -> Result<(i64, Vec<Tile>)> {
        let area: HashSet<Tile> = drills.iter().flat_map(|e| self.mining_area(e)).collect();
        if area.is_empty() {
            return Ok((0, Vec::new()));
        }
        let (x0, x1) = (area.iter().map(|t| t.0).min().unwrap(), area.iter().map(|t| t.0).max().unwrap());
        let (y0, y1) = (area.iter().map(|t| t.1).min().unwrap(), area.iter().map(|t| t.1).max().unwrap());
        let r = self.c.bridge().call("resource_entities", json!({"area": [[x0, y0], [x1 + 1, y1 + 1]], "limit": 2000, "surface": self.c.surface()}))?;
        let data = self.data();
        Ok(inspect_mining_area_purity(lua_list(r.get("entities").unwrap_or(&Value::Null)), &area, item, &data))
    }

    /// 这几台采矿机采矿范围里 item 矿的储量（各格 amount 之和，重叠的格只算一次）。
    pub fn ore_amount(&self, drills: &[Entity], item: &str) -> Result<i64> {
        let area: HashSet<Tile> = drills.iter().flat_map(|e| self.mining_area(e)).collect();
        if area.is_empty() {
            return Ok(0);
        }
        let (x0, x1) = (area.iter().map(|t| t.0).min().unwrap(), area.iter().map(|t| t.0).max().unwrap());
        let (y0, y1) = (area.iter().map(|t| t.1).min().unwrap(), area.iter().map(|t| t.1).max().unwrap());
        let r = self.c.bridge().call("resource_entities", json!({"area": [[x0, y0], [x1 + 1, y1 + 1]], "name": item, "limit": 2000, "surface": self.c.surface()}))?;
        let mut seen: HashSet<Tile> = HashSet::new();
        let mut total = 0i64;
        for e in lua_list(r.get("entities").unwrap_or(&Value::Null)) {
            let (Some(x), Some(y)) = (e.get("x").and_then(as_f64), e.get("y").and_then(as_f64)) else { continue };
            let t = (x.floor() as i64, y.floor() as i64);
            if area.contains(&t) && seen.insert(t) {
                total += e.get("amount").filter(|v| truthy(v)).and_then(as_i64).unwrap_or(0);
            }
        }
        Ok(total)
    }

    /// 自己开矿的送料线：剩下的储量按当前负荷不够挖 LOW_LIFE_H 小时、但还没挖空。
    pub fn running_low(&self) -> Result<Vec<Json>> {
        let mut out = Vec::new();
        for (sid, rec) in &self.recs {
            if rec.fluid.is_some() {
                continue;
            }
            let mut per: IndexMap<String, i64> = IndexMap::new();
            for (item, drills) in Self::legs(rec) {
                let a = self.ore_amount(&drills, &item)?;
                *per.entry(item).or_insert(0) += a;
            }
            for (item, left) in per {
                let Some(feed) = rec.feeds.get(&item) else { continue };
                if feed.parent.is_some() || left <= 0 {
                    continue;
                }
                let use_ = if feed.cap > 0.0 { feed.load.min(feed.cap) } else { feed.load };
                if use_ <= 0.0 {
                    continue;
                }
                let hours = left as f64 / use_ / 3600.0;
                if hours < LOW_LIFE_H {
                    out.push(json!({"id": sid, "item": item, "left": left, "rate": py_round(use_, 4), "hours": py_round(hours, 2)}));
                }
            }
        }
        Ok(out)
    }

    /// 每条送料线、每种矿：原矿场和后来并进来的矿场采矿范围里都没有这种矿了，就算挖空。
    pub fn depleted(&self) -> Result<Vec<Json>> {
        let mut out = Vec::new();
        for (sid, rec) in &self.recs {
            if rec.fluid.is_some() {
                continue;
            }
            let mut per: IndexMap<String, Vec<i64>> = IndexMap::new();
            for (item, drills) in Self::legs(rec) {
                let l = self.ore_left(&drills, &item)?;
                per.entry(item).or_default().push(l);
            }
            for (item, left) in per {
                if let Some(feed) = rec.feeds.get(&item) {
                    if feed.parent.is_none() && !left.iter().any(|v| *v != 0) {
                        out.push(json!({"id": sid, "item": item, "legs": left.len(), "rate": py_round(feed.load, 4)}));
                    }
                }
            }
        }
        Ok(out)
    }

    /// 新矿场的带子能并进旧送料腿的位置：(新带最后一节的格子, 它的朝向)。
    fn join_goals(&self, rec: &SupplyRec, item: &str) -> Vec<(Tile, i64)> {
        let taken: HashSet<Tile> = self.built_entities().iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        join_goals_for_record(rec, item, &taken)
    }

    /// sid 这条送料线的 item 矿挖空了：就近新开一处同种矿，送料带并进原来那条送料腿；
    /// 若旧送料腿被地形/建筑围死无法回接，自动尝试末端旁路补矿 fallback。
    pub fn extend(&mut self, sid: &str, item: &str, anchors: &[Tile], mode: &str, belt: &str, pole: &str, drill: &str, rate: Option<f64>, attempts: usize, goal_tries: usize, add_: bool) -> Result<Json> {
        self.extend_inner(sid, item, anchors, mode, belt, pole, drill, rate, attempts, goal_tries, add_, false)
    }

    fn extend_inner(&mut self, sid: &str, item: &str, anchors: &[Tile], mode: &str, belt: &str, pole: &str, drill: &str, rate: Option<f64>, attempts: usize, goal_tries: usize, add_: bool, supplemental: bool) -> Result<Json> {
        let (rec, feed) = match self.recs.get(sid) {
            Some(r) => match r.feeds.get(item) {
                Some(f) => (r.clone(), f.clone()),
                None => return Err(supply_err(format!("{} 没有 {} 送料腿", sid, item))),
            },
            None => return Err(supply_err(format!("{} 没有 {} 送料腿", sid, item))),
        };
        if feed.parent.is_some() {
            return Err(supply_err(format!("{} 的 {} 是从别的线分接来的，要修上游那条", sid, item)));
        }
        let first = self.extend_inner_pass(
            sid, item, &rec, &feed, anchors, mode, belt, pole, drill, rate, attempts, goal_tries, add_, supplemental, false,
        );
        let should_fallback = match &first {
            Ok(v) => v.get("ok").and_then(Value::as_bool) != Some(true)
                && !v.get("reason").and_then(Value::as_str).unwrap_or("").starts_with("游戏拒绝施工"),
            Err(e) => is_supply_err(e),
        };
        if !should_fallback {
            return first;
        }
        // Fallback when normal keepout / full-footprint search cannot reach any patch
        // (e.g. finite Fulgora dry island where speculative +192 east bus growth reserve
        // covers the island's remaining sparse scrap patches and existing leg join points).
        let fallback = self.extend_inner_pass(
            sid, item, &rec, &feed, anchors, mode, belt, pole, drill, rate, attempts, goal_tries, add_, supplemental, true,
        );
        match (&first, &fallback) {
            (_, Ok(v)) if v.get("ok").and_then(Value::as_bool) == Some(true) => fallback,
            (Ok(_), Err(e)) if is_supply_err(e) => first,
            _ => fallback,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn extend_inner_pass(
        &mut self,
        sid: &str,
        item: &str,
        rec: &SupplyRec,
        feed: &Feed,
        anchors: &[Tile],
        mode: &str,
        belt: &str,
        pole: &str,
        drill: &str,
        rate: Option<f64>,
        attempts: usize,
        goal_tries: usize,
        add_: bool,
        supplemental: bool,
        fallback_relaxed: bool,
    ) -> Result<Json> {
        let prev_relax = self.relax_east_bus_reserve;
        let prev_skip = self.skip_full_footprint_first;
        self.relax_east_bus_reserve = fallback_relaxed;
        self.skip_full_footprint_first = fallback_relaxed;
        let res = self.extend_inner_pass_body(
            sid, item, rec, feed, anchors, mode, belt, pole, drill, rate, attempts, goal_tries, add_, supplemental, fallback_relaxed,
        );
        self.relax_east_bus_reserve = prev_relax;
        self.skip_full_footprint_first = prev_skip;
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn extend_inner_pass_body(
        &mut self,
        sid: &str,
        item: &str,
        rec: &SupplyRec,
        feed: &Feed,
        anchors: &[Tile],
        mode: &str,
        belt: &str,
        pole: &str,
        drill: &str,
        rate: Option<f64>,
        attempts: usize,
        goal_tries: usize,
        add_: bool,
        supplemental: bool,
        fallback_relaxed: bool,
    ) -> Result<Json> {
        let data = self.data();
        let need = rate.unwrap_or(feed.load);
        let use_drill = self.drill_for(item, drill);
        let n = self.drills_for(item, need, &use_drill)?;
        let spec = MineSpec { resource: item.into(), drills: n, drill: use_drill, belt: belt.into(), pole: pole.into() };
        let port_access = self.c.district_port_access(rec.target, Some(opposite(rec.d)));
        let filter_goals = |raw: Vec<(Tile, i64)>| -> Result<Vec<(Tile, i64)>> {
            if raw.is_empty() {
                return Ok(raw);
            }
            let gx: Vec<i64> = raw.iter().map(|g| g.0 .0).collect();
            let gy: Vec<i64> = raw.iter().map(|g| g.0 .1).collect();
            let fb = self.forbidden_with_access(
                (*gx.iter().min().unwrap(), *gy.iter().min().unwrap(), gx.iter().max().unwrap() + 1, gy.iter().max().unwrap() + 1),
                true,
                false,
                true,
                port_access.as_ref(),
            )?;
            Ok(raw.into_iter().filter(|g| !fb.contains(&g.0)).collect())
        };
        let goals = filter_goals(self.join_goals(rec, item))?;
        let taken_built: HashSet<Tile> = self.built_entities().iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        let bypass_goals: Vec<(Tile, i64)> = filter_goals(bypass_join_goals(rec, item, &taken_built))?
            .into_iter()
            .filter(|g| !goals.contains(g))
            .collect();
        if goals.is_empty() && bypass_goals.is_empty() {
            return Err(supply_err(format!("{} 的 {} 送料腿旁边与末端旁路均没有空格可以并进去", sid, item)));
        }
        let search_near = if fallback_relaxed {
            extend_fallback_search_near(rec, item, &goals, &bypass_goals)
        } else {
            rec.target
        };
        let max_goal_tries = goal_tries.max(6);
        let mut avoid: TS = TS::default();
        let mut last_err = String::new();
        for attempt in 0..attempts {
            let mut tried: TS = TS::default();
            let mut errs: Vec<String> = Vec::new();
            let res: Result<(Layout, Tile, Vec<Entity>, Option<crate::geometry::templates::base::Port>, Vec<Entity>, Tile, bool)> = (|| {
                let own: TS = self.built_entities().iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                let mut chosen: Option<(Layout, Tile, Vec<Entity>, Option<crate::geometry::templates::base::Port>, HashSet<Tile>, bool)> = None;
                let max_sites = if crate::rules::surface_ctx::canonical_planet(&self.c.surface()) == "fulgora" {
                    FULGORA_SCAN_CLUSTERS
                } else {
                    MINE_SITES
                };
                let min_drills = if spec.drill == BIG_DRILL || spec.resource == "scrap" { 1 } else { SPLIT_MIN };
                let drill_tiers = repair_drill_tiers(spec.drills, min_drills);
                let try_phase = |phase_goals: &[(Tile, i64)], is_bypass: bool, tried: &mut TS, errs: &mut Vec<String>| -> Result<Option<(Layout, Tile, Vec<Entity>, Option<crate::geometry::templates::base::Port>, HashSet<Tile>, bool)>> {
                    if phase_goals.is_empty() {
                        return Ok(None);
                    }
                    let mut any_disconnected = false;
                    'tiers: for (tier_idx, &tier_drills) in drill_tiers.iter().enumerate() {
                        if tier_idx > 0 && !any_disconnected {
                            break;
                        }
                        let mut tier_spec = spec.clone();
                        tier_spec.drills = tier_drills;
                        let site_budget = if tier_idx == 0 { max_sites } else { MINE_SITES };
                        for _site in 0..site_budget {
                            let mut av = avoid.clone();
                            av.extend(tried.iter().copied());
                            av.extend(own.iter().copied());
                            let mine = match self.fit_mine_opt(&tier_spec, search_near, &av, supplemental) {
                                Ok(m) => m,
                                Err(ex) if is_supply_err(&ex) => {
                                    errs.push(trunc_chars(&ex.to_string(), 120));
                                    if mine_does_not_fit(&ex) {
                                        break 'tiers;
                                    }
                                    break;
                                }
                                Err(ex) => return Err(ex),
                            };
                            let port = mine.ports.iter().find(|p| p.kind == "out").cloned().ok_or_else(|| supply_err("矿场布局缺出口"))?;
                            let fport = mine.ports.iter().find(|p| p.kind == "in" && p.external).cloned();
                            let f_keep: HashSet<Tile> = fport.as_ref().map(|f| [f.outside(), (2 * f.outside().0 - f.x, 2 * f.outside().1 - f.y)].into_iter().collect()).unwrap_or_default();
                            let st = port.outside();
                            let pool: Vec<(Tile, i64)> = phase_goals.iter().copied().filter(|g| !avoid.contains(&g.0)).collect();
                            let near = select_spaced_join_goals(&pool, st, max_goal_tries, JOIN_GOAL_SPACING);
                            let mt: TS = mine.entities.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                            let mut disconnected = false;
                            let mut blacklist_cluster = false;
                            for (goal, gdir) in near {
                                // 不把旧送料腿两侧全部备选格都塞进 av2（obstacles 已保护既有带不误插），
                                // 否则会把旧带封成 3 格宽实心墙导致平行接近或跨带全部失败。
                                let mut av2 = mt.clone();
                                av2.extend(avoid.iter().copied());
                                av2.extend(f_keep.iter().copied());
                                let routed = if is_bypass {
                                    self.route_smart_with_access(
                                        belt, st, port.d, goal, gdir, &mine.entities, &av2, None, true, port_access.as_ref(),
                                    )
                                } else {
                                    self.mine_leg(belt, st, port.d, goal, gdir, &mine.entities, &av2, port_access.as_ref())
                                };
                                match routed {
                                    Ok(path) => {
                                        return Ok(Some((mine.clone(), goal, path, fport.clone(), f_keep.clone(), is_bypass)));
                                    }
                                    Err(ex) if is_supply_err(&ex) => {
                                        let msg = ex.to_string();
                                        if msg.contains("不连通") {
                                            disconnected = true;
                                            any_disconnected = true;
                                        }
                                        if should_blacklist_mine_cluster(&msg) {
                                            blacklist_cluster = true;
                                        }
                                        errs.push(trunc_chars(&msg, 120));
                                    }
                                    Err(ex) => return Err(ex),
                                }
                            }
                            tried.extend(mt.iter().copied());
                            tried.insert(st);
                            if disconnected || blacklist_cluster {
                                // 与 supply() 一致：不连通/寻路失败时整簇排除 cluster_box + TRIED_PAD，
                                // 迫使下一轮换到其他矿簇（并让 cluster_box_avoided 省出细扫名额）。
                                if let Some(b) = mine.info.get("cluster_box").and_then(|v| v.as_array()) {
                                    let bx0 = b.first().and_then(as_i64).unwrap_or(0);
                                    let by0 = b.get(1).and_then(as_i64).unwrap_or(0);
                                    let bx1 = b.get(2).and_then(as_i64).unwrap_or(0);
                                    let by1 = b.get(3).and_then(as_i64).unwrap_or(0);
                                    for x in (bx0 - 4)..=(bx1 + 4) {
                                        for y in (by0 - 4)..=(by1 + 4) {
                                            tried.insert((x, y));
                                        }
                                    }
                                }
                                for x in (st.0 - TRIED_PAD)..=(st.0 + TRIED_PAD) {
                                    for y in (st.1 - TRIED_PAD)..=(st.1 + TRIED_PAD) {
                                        tried.insert((x, y));
                                    }
                                }
                            }
                        }
                    }
                    Ok(None)
                };
                if let Some(hit) = try_phase(&goals, false, &mut tried, &mut errs)? {
                    chosen = Some(hit);
                } else if !bypass_goals.is_empty() {
                    let mut bypass_tried = TS::default();
                    if let Some(hit) = try_phase(&bypass_goals, true, &mut bypass_tried, &mut errs)? {
                        chosen = Some(hit);
                    }
                }
                let Some((mine, goal, path, fport, f_keep, used_bypass)) = chosen else {
                    return Err(supply_err(format!("{} 处新矿场都接不回旧送料腿（含旁路兜底）：{}", max_sites, errs.iter().take(3).cloned().collect::<Vec<_>>().join("；"))));
                };
                let st = mine.ports.iter().find(|p| p.kind == "out").unwrap().outside();
                let mut planned: Vec<Entity> = mine.entities.iter().cloned().chain(path.iter().cloned()).collect();
                let mut taken: TS = planned.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                taken.extend(avoid.iter().copied());
                taken.extend(f_keep.iter().copied());
                let mpoles: Vec<Tile> = mine.entities.iter().filter(|e| data.poles.contains_key(&e.name)).map(|e| e.tile()).collect();
                let built: Vec<Tile> = self.recs.values().flat_map(|r| r.entities.iter()).filter(|e| data.poles.contains_key(&e.name) && (dist_i(e.tile(), goal) <= 48.0 || dist_i(e.tile(), st) <= 48.0)).map(|e| e.tile()).collect();
                let mut anc = anchors.to_vec();
                anc.extend(built);
                let poles = self.poles_along_with_access(&path, &mpoles, &anc, pole, &taken, 4, port_access.as_ref(), None)?;
                planned.extend(poles.iter().cloned());
                Ok((mine, goal, path, fport, planned, st, used_bypass))
            })();
            let (mine, goal, path, fport, planned, st, used_bypass) = match res {
                Ok(v) => v,
                Err(ex) if is_supply_err(&ex) => return Ok(json!({"ok": false, "id": sid, "item": item, "reason": ex.to_string(), "attempt": attempt + 1})),
                Err(ex) => return Err(ex),
            };
            let n_poles = planned.iter().filter(|e| data.poles.contains_key(&e.name)).count() - mine.entities.iter().filter(|e| data.poles.contains_key(&e.name)).count();
            let specs = self.c.to_specs(&planned);
            let mut pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()}))?;
            let mut conflicts: Vec<Json> = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
            let mut pf = pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0);
            if mode == "instant"
                && (!conflicts.is_empty() || pf != 0)
                && conflicts
                    .iter()
                    .any(|row| matches!(row["reason"].as_str(), Some("water" | "meltable")))
            {
                let mut diff = crate::geometry::bus_layout::Diff {
                    add: planned.clone(),
                    remove: vec![],
                };
                if crate::execution::terrain::fill_blocking_water(
                    &self.c,
                    &format!("resupply:{sid}:{item}"),
                    &mut pre,
                    &mut diff,
                    false,
                )? {
                    pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()}))?;
                    conflicts = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
                    pf = pre
                        .get("preflight")
                        .and_then(|p| p.get("conflict"))
                        .and_then(as_i64)
                        .unwrap_or(0);
                }
            }
            if conflicts.is_empty() && pf == 0 {
                let sub = self.c.bridge().call("build", json!({"entities": specs, "mode": mode, "label": format!("resupply:{}:{}", sid, item), "atomic": true, "surface": self.c.surface()}))?;
                if !sub.get("accepted").map(truthy).unwrap_or(false) {
                    return Ok(json!({"ok": false, "id": sid, "item": item, "reason": format!("游戏拒绝施工：{}", sub.get("reason").map(py_repr).unwrap_or_else(|| "None".into()))}));
                }
                let rate_new = py_round(info_f(&mine.info, "rate"), 3);
                let nd = info_i(&mine.info, "drills");
                self.note_nest(item, &mine);
                let mut rec_m = json!({"item": item, "drills": nd, "at": [st.0, st.1], "rate": rate_new, "joins": [goal.0, goal.1],
                                       "belts": path.iter().filter(|e| is_belt(&e.name) || is_ug(&e.name)).count(), "extends": true,
                                       "bypass": used_bypass,
                                       "nest": mine.info.get("nest_dist").cloned().unwrap_or(Value::Null)});
                if let Some(f) = &fport {
                    rec_m["fluid_port"] = json!({"port": f.name, "items": f.items, "at": [f.outside().0, f.outside().1], "d": f.d, "rate": py_round(f.rate, 3)});
                }
                let mut fb: Vec<Entity> = mine.entities.iter().filter(|e| e.role == "mine").cloned().collect();
                fb.extend(path.iter().cloned());
                let new_tiles = Self::feed_tiles(&fb);
                let n_mines;
                {
                    let r = self.recs.get_mut(sid).unwrap();
                    r.entities.extend(planned.iter().cloned());
                    r.mines.push(rec_m.clone());
                    n_mines = r.mines.len();
                    let f = r.feeds.get_mut(item).unwrap();
                    f.cap = if add_ { f.cap + info_f(&mine.info, "rate") } else { info_f(&mine.info, "rate") };
                    f.tiles.extend(new_tiles);
                }
                let cor_ents: Vec<Entity> = planned.iter().filter(|e| is_belt(&e.name) || is_ug(&e.name)).cloned().collect();
                let mut ddu = IndexMap::new();
                ddu.insert(self.store_key(), self.recs_json());
                self.c.commit_logistics_artifacts(CommitArgs {
                    description: format!("mining_extend:{}:{}", sid, item),
                    corridor_id: Some(format!("cor:belt:{}:ext:{}", sid, n_mines)),
                    corridor_kind: Some("belt_trunk".into()),
                    corridor_entities: cor_ents,
                    built_entities: planned.clone(),
                    module_id: sid.into(),
                    district_data_updates: ddu,
                    ..Default::default()
                })?;
                let mut out = json!({"ok": true, "id": sid, "item": item, "job": sub.get("job").cloned().unwrap_or(Value::Null), "drills": nd, "rate": rate_new,
                                     "joins": [goal.0, goal.1], "bypass": used_bypass, "entities": planned.len(), "poles": n_poles,
                                     "missing": sub.get("missing").filter(|v| truthy(v)).cloned().unwrap_or(Value::Null)});
                if let Some(fp) = rec_m.get("fluid_port") {
                    out["fluid_port"] = fp.clone();
                }
                return Ok(out);
            }
            let mut cliffs: Vec<(f64, f64)> = Vec::new();
            for cf in &conflicts {
                if let (Some(fx), Some(fy)) = (cf.get("x").and_then(as_f64), cf.get("y").and_then(as_f64)) {
                    let (cx, cy) = (fx.floor() as i64, fy.floor() as i64);
                    for dx in -1..=1 {
                        for dy in -1..=1 {
                            avoid.insert((cx + dx, cy + dy));
                        }
                    }
                    if cf.get("reason").and_then(|v| v.as_str()) == Some("cliff") {
                        cliffs.push(xy(cf.get("at")).unwrap_or((cx as f64 + 0.5, cy as f64 + 0.5)));
                    }
                }
            }
            if !cliffs.is_empty() {
                avoid.extend(self.cliff_tiles(&cliffs));
            }
            last_err = Self::conflict_summary(&conflicts);
        }
        Ok(json!({"ok": false, "id": sid, "item": item, "reason": format!("连续 {} 次预检都有冲突：{}", attempts, last_err)}))
    }

    /// 读取未接通固体 ExternalPort 并用采矿送料连通，自动落盘 CorridorLease 与 connect_ports。
    pub fn connect_unconnected_ports(&mut self, district_id: Option<&str>, resource: Option<&str>, mode: Option<&str>, belt: Option<&str>, pole: Option<&str>, drill: &str) -> Result<Json> {
        let did = district_id.map(String::from).unwrap_or_else(|| self.c.active_district_id());
        if did != self.c.active_district_id() {
            let mut scoped = Supplier::new(self.c.with_district(&did))?;
            return scoped.connect_unconnected_ports(Some(&did), resource, mode, belt, pole, drill);
        }
        let data = self.data();
        let cap = host_capability(&self.c, mode, None);
        let eff_mode = cap.build_mode.clone();
        let ports = self.c.get_unconnected_ports(Some(&did), Some("belt"), Some("in"), resource);
        let raw = data.raw_resources();
        let st = self.c.bus_state(Some(&did));
        let use_belt = belt.map(String::from).unwrap_or_else(|| st.as_ref().map(|s| s.belt_now()).unwrap_or_else(|| self.c.tech().best("belt", &data, None)));
        let use_pole = pole.map(String::from).unwrap_or_else(|| self.c.tech().best("pole", &data, None));
        let anchors = self.c.bus_poles(Some(&did));
        let mut connected = Vec::new();
        let mut skipped = Vec::new();
        for port in ports {
            let items: Vec<String> = match port.metadata.get("items").filter(|v| truthy(v)).and_then(|v| v.as_array()) {
                Some(a) => a.iter().map(as_str_lossy).collect(),
                None => vec![port.resource.clone()],
            };
            if items.is_empty() || items.iter().any(|i| !raw.contains(i)) {
                skipped.push(json!({"port_id": port.port_id, "reason": format!("非原矿端口：{}", py_repr(&json!(items)))}));
                continue;
            }
            let sid = format!("port:{}", port.port_id);
            let d = match port.direction.as_str() {
                "E" => E,
                "S" => S,
                "W" => W,
                _ => N,
            };
            let rate = if port.rate != 0.0 { port.rate } else { 15.0 };
            let res = self.supply(&sid, &items, port.tile, d, rate, None, &anchors, &eff_mode, &use_belt, &use_pole, SupplyOpts { drill: drill.into(), ..Default::default() })?;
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
        Ok(json!({"ok": ok, "district_id": did, "connected": connected, "skipped": skipped}))
    }
}

/// supply() 的可选关键字参数。
#[derive(Clone)]
pub struct SupplyOpts {
    pub drill: String,
    pub attempts: usize,
    pub inserter: String,
    pub reserve: IndexMap<String, f64>,
    pub tappable: bool,
    pub share: bool,
    pub keep_free: HashSet<Tile>,
    pub port_access: Option<TS>,
}

impl Default for SupplyOpts {
    fn default() -> Self {
        SupplyOpts { drill: "electric-mining-drill".into(), attempts: 3, inserter: "inserter".into(), reserve: IndexMap::new(), tappable: true, share: true, keep_free: HashSet::new(), port_access: None }
    }
}

pub type MiningLogistics = Supplier;

fn bus_cross_pole_access(st: &BusState, path: &[Entity], base: Option<&TS>) -> Option<TS> {
    let g = st.geom();
    let mut cols: HashMap<i64, i64> = HashMap::new();
    for e in path.iter().filter(|e| {
        e.role == "bus-cross"
            || (matches!(e.name.as_str(), "pipe" | "pipe-to-ground")
                && e.x >= st.x0 - 12
                && e.y < g.slot_y()
                && e.y >= g.b - 64)
    }) {
        cols.entry(e.x)
            .and_modify(|y| *y = (*y).min(e.y))
            .or_insert(e.y);
    }
    if cols.is_empty() {
        return None;
    }
    let (r0, r1) = g.corridor_rows();
    let mut access = base.cloned().unwrap_or_default();
    for (c, min_y) in cols {
        for pc in [c - 2, c - 1, c + 1, c + 2] {
            let mut gg = 0i64;
            loop {
                let y = g.b - GROUP_PITCH * gg - 5;
                access.insert((pc, y));
                if y <= min_y - GROUP_PITCH {
                    break;
                }
                gg += 1;
            }
            for r in r0..=r1 {
                access.insert((pc, r));
            }
        }
    }
    Some(access)
}

#[cfg(test)]
fn bus_keepout_boxes(
    st: &crate::geometry::bus_layout::BusState,
    b: crate::core::BoxI,
    east: crate::core::BoxI,
    end: i64,
) -> [(i64, i64, i64, i64); 3] {
    bus_keepout_boxes_with_reserve(st, b, east, end, false)
}

fn bus_keepout_boxes_with_reserve(
    st: &crate::geometry::bus_layout::BusState,
    b: crate::core::BoxI,
    east: crate::core::BoxI,
    end: i64,
    relax_east_reserve: bool,
) -> [(i64, i64, i64, i64); 3] {
    let g = st.geom();
    let compact = b.x1 - b.x0 <= 128;
    // Reserve northward lane-growth headroom and an eastward growth buffer past `end` even
    // after the bus outgrows its initial lease bounds, so pipes and mining belts coming from
    // northern/eastern patches route clear of future bus lanes and module slots.
    // When `relax_east_reserve` is enabled during mine-repair fallback, trim only the
    // speculative eastward growth buffer past `(end + 8).max(b.x1).max(east.x1)` while
    // still protecting the entire built bus, its district lease, and pending bus area.
    let north_lanes = if compact { 8 } else { 16 };
    let bus_y0 = b.y0.min(g.north_edge(st.rows() + north_lanes) - 2);
    let east_reserve = if relax_east_reserve {
        8
    } else if compact {
        48
    } else {
        192
    };
    [
        (end, bus_y0.min(east.y0), (end + east_reserve).max(b.x1).max(east.x1), b.y1.max(east.y1)),
        (b.x0, bus_y0, st.x0 + 1, g.b + 1),
        (st.x0, bus_y0, (st.x0 + 1).max(end), g.slot_y()),
    ]
}

/// Choose a safe search anchor for mine-repair fallback: pick the valid join goal closest
/// to the depleted mine leg (so finite-island repairs rank adjacent same-island patches
/// ahead of off-island clusters and keep `belt_estimator` starting on an unblocked tile).
fn extend_fallback_search_near(
    rec: &SupplyRec,
    item: &str,
    goals: &[(Tile, i64)],
    bypass_goals: &[(Tile, i64)],
) -> Tile {
    let mut drill_xs = 0i64;
    let mut drill_ys = 0i64;
    let mut drill_n = 0i64;
    for (leg_item, drills) in Supplier::legs(rec) {
        if leg_item != item {
            continue;
        }
        for d in drills {
            drill_xs += d.x + d.w / 2;
            drill_ys += d.y + d.h / 2;
            drill_n += 1;
        }
    }
    let anchor = if drill_n > 0 {
        (drill_xs / drill_n, drill_ys / drill_n)
    } else if let Some(feed) = rec.feeds.get(item) {
        feed.tiles
            .iter()
            .copied()
            .max_by_key(|t| (t.0 - rec.target.0).abs() + (t.1 - rec.target.1).abs())
            .unwrap_or(rec.target)
    } else {
        rec.target
    };
    goals
        .iter()
        .chain(bypass_goals.iter())
        .map(|&(t, _)| t)
        .min_by_key(|t| ((t.0 - anchor.0).abs() + (t.1 - anchor.1).abs(), *t))
        .unwrap_or(rec.target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgetting_a_tapping_line_gives_the_load_back_and_renaming_keeps_the_taps() {
        let rec = |id: &str, feeds: Vec<(&str, Feed)>| SupplyRec {
            id: id.into(), items: vec!["coal".into()], target: (0, 0), d: N, entities: vec![], job: None,
            mines: vec![], feeds: feeds.into_iter().map(|(k, f)| (k.to_string(), f)).collect(), fluid: None,
        };
        let trunk = Feed { tiles: vec![(0, 1)], cap: 15.0, load: 3.0, parent: None, tappable: true };
        let tap = Feed { tiles: vec![(1, 1)], cap: 0.8, load: 0.5, parent: Some(("p1:s1:in_a".into(), "coal".into())), tappable: true };
        let mut recs: IndexMap<String, SupplyRec> = IndexMap::new();
        recs.insert("p1:s1:in_a".into(), rec("p1:s1:in_a", vec![("coal", trunk)]));
        let mut user = rec("p2:s1:in", vec![("coal", tap)]);
        user.mines.push(json!({"item": "coal", "tap": "p1:s1:in_a"}));
        recs.insert("p2:s1:in".into(), user);

        assert_eq!(tapped_by(&recs, "p1:s1:in_a"), vec!["p2:s1:in".to_string()]);
        assert!(tapped_by(&recs, "p2:s1:in").is_empty());
        assert!(rename(&mut recs, "p1:s1:in_a", "p1:s1:in_a~burner"));
        assert!(!rename(&mut recs, "nope", "x"));
        assert_eq!(recs["p1:s1:in_a~burner"].id, "p1:s1:in_a~burner");
        assert_eq!(recs["p2:s1:in"].feeds["coal"].parent.as_ref().unwrap().0, "p1:s1:in_a~burner");
        assert_eq!(recs["p2:s1:in"].mines[0]["tap"], "p1:s1:in_a~burner");
        assert_eq!(tapped_by(&recs, "p1:s1:in_a~burner"), vec!["p2:s1:in".to_string()]);

        let gone = forget(&mut recs, "p2:s1:in").unwrap();
        assert_eq!(gone.id, "p2:s1:in");
        assert_eq!(recs["p1:s1:in_a~burner"].feeds["coal"].load, 2.5);
        assert!(tapped_by(&recs, "p1:s1:in_a~burner").is_empty());
        assert!(forget(&mut recs, "p2:s1:in").is_none());
    }

    #[test]
    fn inlet_pocket_keeps_the_merge_row_and_the_row_past_it_clear() {
        // An inlet at (5,9) taking items northward: its supply arrives on (5,10).
        let mut single = inlet_pocket((5, 10), N, false);
        single.sort_unstable();
        assert_eq!(single, vec![(5, 10), (5, 11)]);
        // Ore and coal legs merge from both sides, so their tiles and the row past stay free.
        let mut mixed = inlet_pocket((5, 10), N, true);
        mixed.sort_unstable();
        assert_eq!(mixed, vec![(4, 10), (4, 11), (5, 10), (5, 11), (6, 10), (6, 11)]);
        // Facing east the pocket turns with it.
        let mut east = inlet_pocket((10, 3), E, true);
        east.sort_unstable();
        assert_eq!(east, vec![(9, 2), (9, 3), (9, 4), (10, 2), (10, 3), (10, 4)]);
    }

    #[test]
    fn s1_fuel_branch_cannot_act_as_another_mine() {
        let fixture: Json =
            serde_json::from_str(include_str!("../../tests/fixtures/s1_fuel_taps.json")).unwrap();
        let root: Feed = serde_json::from_value(fixture["root"].clone()).unwrap();
        let branch: Feed = serde_json::from_value(fixture["branch"].clone()).unwrap();
        let demand = fixture["load"].as_f64().unwrap();
        assert!(root.can_supply_tap(demand));
        assert!(!root.can_supply_tap(0.2));
        assert!(!branch.can_supply_tap(demand));
    }

    #[test]
    fn pole_spot_prefers_near() {
        let blocked = HashSet::new();
        let r = pick_pole_spot((0, 0), 2.5, 7.5, &[(7.5, 0.5, 7.5)], &[], &[], &blocked, &|_| true, 3);
        assert_eq!(r, Some((0, -1)));
    }

    #[test]
    fn pole_spot_reaches_the_first_open_row_across_the_bus() {
        let neighbours = [
            (384.5, -125.5, 7.5),
            (384.5, -120.5, 7.5),
            (384.5, -112.5, 7.5),
            (386.5, -112.5, 7.5),
        ];
        let free = |tile| matches!(tile, (383, -122) | (384, -116));
        let blocked = HashSet::new();
        let old = (384, -120);
        assert_eq!(pick_pole_spot(old, 2.5, 7.5, &neighbours, &[], &[], &blocked, &free, 3), None);
        assert_eq!(
            pick_pole_spot(old, 2.5, 7.5, &neighbours, &[], &[], &blocked, &free, POLE_MOVE_RADIUS),
            Some((384, -116))
        );
    }

    #[test]
    fn pole_hops_straight() {
        let bad = TS::default();
        let h = Supplier::pole_hops((0, 0), &[(30, 0)], &bad, 7.5, (-40, -40, 40, 40), 40000).unwrap();
        assert!(!h.is_empty());
        assert!(dist_i(*h.last().unwrap(), (30, 0)) <= 7.2);
    }

    #[test]
    fn long_belt_search_keeps_the_path_around_the_west_end_of_a_bus() {
        let start = (199, -333);
        let goal = (392, 93);
        let bounds = detour_bounds((135, -397, 457, 158), start, goal, &[(-43, 47, 398, 89)]);
        assert!(bounds.0 <= -50);
        assert!(bounds.1 <= start.1 && bounds.3 > goal.1);
        assert!(bounds.2 > goal.0);
    }

    #[test]
    fn remote_micro_mine_guard_blocks_two_drill_733_tile_belt_but_keeps_valid_mines() {
        // 典型失败案例：需求 12 台，退化到 2 台钻机（1.0/s）却要拉 733 格带 → 必须拒绝
        assert!(is_degenerate_remote_micro_mine(12, 2, 733.0, 1.0, false));
        // 补充小矿场（make_up）2 台拉 600 格带 → 同样拒绝
        assert!(is_degenerate_remote_micro_mine(2, 2, 600.0, 1.0, true));
        // 近距 2 台钻机（180 格）→ 允许
        assert!(!is_degenerate_remote_micro_mine(12, 2, 180.0, 1.0, false));
        // 3 台石矿（1.5/s）拉 480 格带（320 格/(件/s)）→ 允许（p10 回归场景）
        assert!(!is_degenerate_remote_micro_mine(12, 3, 480.0, 1.5, false));
        // 10 台主矿（5.0/s）拉 700 格带（140 格/(件/s)）→ 允许
        assert!(!is_degenerate_remote_micro_mine(12, 10, 700.0, 5.0, false));
        // Vulcanus 1 台大型钻机（2.5/s）拉 650 格带（260 格/(件/s)）→ 允许
        assert!(!is_degenerate_remote_micro_mine(2, 1, 650.0, 2.5, false));
        // 带固定开销评分：8 台 200 格优于 2 台 100 格，远优于 2 台 733 格
        assert!(site_cost(200.0, 8) < site_cost(100.0, 2));
        assert!(site_cost(500.0, 10) < site_cost(733.0, 2));
    }

    #[test]
    fn ore_tile_lower_bound_prunes_impossible_windows_before_grid_scan() {
        let data = crate::rules::gamedata::bundled_space_age();
        assert_eq!(min_required_ore_tiles(15, "electric-mining-drill", true, &data), 135);
        assert_eq!(min_required_ore_tiles(15, "electric-mining-drill", false, &data), 4);
        assert_eq!(min_required_ore_tiles(4, BIG_DRILL, true, &data), 100);
        assert_eq!(min_required_ore_tiles(10, BIG_DRILL, false, &data), 2);
    }

    #[test]
    fn purity_check_detects_overlapping_copper_ore_inside_iron_or_coal_mining_area() {
        let data = crate::rules::gamedata::bundled_space_age();
        let area: HashSet<Tile> = [(10, 10), (11, 10), (12, 10)].into_iter().collect();
        let entities = vec![
            json!({"name": "iron-ore", "x": 10.5, "y": 10.5, "amount": 5000}),
            json!({"name": "iron-ore", "x": 11.5, "y": 10.5, "amount": 4000}),
            // 同一格重叠铜矿（scanner resource_grid 会覆盖成 O，必须由实体纯度校验拦住）
            json!({"name": "copper-ore", "x": 11.5, "y": 10.5, "amount": 800}),
            // 流体原油不视为固体杂矿
            json!({"name": "crude-oil", "x": 12.5, "y": 10.5, "amount": 30000}),
        ];
        let (reserve, foreign) = inspect_mining_area_purity(&entities, &area, "iron-ore", &data);
        assert_eq!(reserve, 9000);
        assert_eq!(foreign, vec![(11, 10)]);
    }

    #[test]
    fn spaced_join_goals_diversify_across_long_leg_and_accept_ug_output_segments() {
        let mut rec = SupplyRec {
            id: "p1:s1:in_a".into(),
            items: vec!["copper-ore".into()],
            target: (100, 0),
            d: E,
            entities: vec![],
            job: Some(1),
            mines: vec![],
            feeds: IndexMap::new(),
            fluid: None,
        };
        let mut ug_out = Entity::new("underground-belt", 9, 0, 1, 1, E);
        ug_out.ug = Some("output".into());
        rec.entities.push(ug_out);
        let mut tiles = Vec::new();
        for x in 10..=99 {
            rec.entities.push(Entity::new("transport-belt", x, 0, 1, 1, E));
            tiles.push((x, 0));
        }
        rec.feeds.insert(
            "copper-ore".into(),
            Feed { tiles, cap: 15.0, load: 5.0, parent: None, tappable: true },
        );
        let taken: HashSet<Tile> = rec.entities.iter().flat_map(Entity::tiles).collect();
        let goals = join_goals_for_record(&rec, "copper-ore", &taken);
        // x=10 紧接地下带出口，现在能正确识别其两侧 (10,-1) 和 (10,1)
        assert!(goals.contains(&((10, -1), S)));
        assert!(goals.contains(&((10, 1), N)));
        let picked = select_spaced_join_goals(&goals, (10, -20), 4, JOIN_GOAL_SPACING);
        assert_eq!(picked.len(), 4);
        // 第 1、2 个候选点间距至少 JOIN_GOAL_SPACING，避免全挤在同一处堵点
        let d01 = (picked[0].0 .0 - picked[1].0 .0).abs() + (picked[0].0 .1 - picked[1].0 .1).abs();
        assert!(d01 >= JOIN_GOAL_SPACING, "picked={picked:?}");
    }

    #[test]
    fn bypass_join_goals_preserve_mixed_ore_and_coal_separation() {
        // 混料炉口：target=(50,10) 朝 N，左(W)=(49,10) 朝 E 送矿，右(E)=(51,10) 朝 W 送煤
        let rec = SupplyRec {
            id: "p2:s1:in_a".into(),
            items: vec!["iron-ore".into(), "coal".into()],
            target: (50, 10),
            d: N,
            entities: vec![
                Entity::new("transport-belt", 50, 10, 1, 1, N),
                Entity::new("transport-belt", 49, 10, 1, 1, E),
                Entity::new("transport-belt", 51, 10, 1, 1, W),
            ],
            job: Some(2),
            mines: vec![],
            feeds: IndexMap::new(),
            fluid: None,
        };
        let taken: HashSet<Tile> = rec.entities.iter().flat_map(Entity::tiles).collect();
        let iron_bypass = bypass_join_goals(&rec, "iron-ore", &taken);
        // 铁矿旁路只能接向 (49,10)，绝对不能包含合并格 (50,10) 或煤腿 (51,10)
        assert!(!iron_bypass.is_empty());
        assert!(iron_bypass.iter().all(|&(t, _)| t != (50, 10) && t != (51, 10)));
        assert!(iron_bypass.contains(&((48, 10), E)));
        assert!(iron_bypass.contains(&((49, 9), S)));
        assert!(iron_bypass.contains(&((49, 11), N)));

        let coal_bypass = bypass_join_goals(&rec, "coal", &taken);
        assert!(coal_bypass.iter().all(|&(t, _)| t != (50, 10) && t != (49, 10)));
        assert!(coal_bypass.contains(&((52, 10), W)));
    }

    #[test]
    fn pure_tap_tiles_excludes_merge_tile_and_foreign_ore_leg() {
        let mut feeds = IndexMap::new();
        feeds.insert(
            "iron-ore".into(),
            Feed {
                tiles: vec![(48, 10), (49, 10)],
                cap: 15.0,
                load: 5.0,
                parent: None,
                tappable: true,
            },
        );
        feeds.insert(
            "coal".into(),
            Feed {
                tiles: vec![(52, 10), (51, 10), (50, 10), (49, 10)],
                cap: 15.0,
                load: 1.0,
                parent: None,
                tappable: true,
            },
        );
        let rec = SupplyRec {
            id: "p3:s1:in_a".into(),
            items: vec!["iron-ore".into(), "coal".into()],
            target: (50, 10),
            d: N,
            entities: vec![],
            job: Some(3),
            mines: vec![],
            feeds,
            fluid: None,
        };
        let coal_tiles = pure_tap_tiles(&rec, "coal");
        assert_eq!(coal_tiles, vec![(52, 10), (51, 10)]);
    }

    #[test]
    fn bus_keepout_boxes_protect_all_north_expanded_bus_lanes_past_initial_lease_y0() {
        let mut st = crate::geometry::bus_layout::BusState::new(0, -244);
        // Simulate a grown Nauvis orbital bus with 57 lanes (lanes 0..=56, north_edge=-334)
        // while the initial DistrictLease.bounds.y0 stayed at -280 (only 24 lanes).
        for idx in 0..57 {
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
        let lease = crate::core::BoxI::new(-20, -280, 1400, -160);
        let boxes = bus_keepout_boxes(&st, lease, lease, 1360);
        let g = st.geom();
        let lane32_y = g.lane_row(32); // steel-plate row (-293)
        let lane44_y = g.lane_row(44); // space-science-pack row (-311)
        let lane56_y = g.lane_row(56);
        assert!(lane32_y < lease.y0 && lane44_y < lease.y0 && lane56_y < lease.y0);
        let main_bus_box = boxes[2];
        assert!(
            main_bus_box.1 <= g.north_edge(st.rows() + 16) - 2,
            "main bus keepout y0={} must cover north_edge(rows+16)-2={}",
            main_bus_box.1,
            g.north_edge(st.rows() + 16) - 2
        );
        let future_lane60_y = g.lane_row(60);
        let future_lane72_y = g.lane_row(72);
        for (lane, y) in [
            (32, lane32_y),
            (44, lane44_y),
            (56, lane56_y),
            (60, future_lane60_y),
            (72, future_lane72_y),
        ] {
            assert!(
                main_bus_box.1 <= y && y < main_bus_box.3,
                "lane {lane} at y={y} must lie inside bus keepout {main_bus_box:?}"
            );
            assert!(
                boxes[0].1 <= y && boxes[1].1 <= y,
                "east/west bus keepout boxes must also extend north to cover lane {lane} (y={y})"
            );
        }
        assert!(
            boxes[0].2 >= 1360 + 192,
            "east keepout x1={} must reserve 192-tile eastward growth band past end=1360",
            boxes[0].2
        );
        let compact_lease = crate::core::BoxI::new(0, -280, 96, -160);
        let compact_boxes = bus_keepout_boxes(&st, compact_lease, compact_lease, 80);
        assert_eq!(compact_boxes[0].2, 80 + 48);
        assert!(compact_boxes[2].1 <= g.north_edge(st.rows() + 8) - 2);
    }

    #[test]
    fn bus_cross_pole_access_stays_strictly_off_all_bus_lane_rows() {
        let data = crate::rules::gamedata::bundled_space_age();
        let st = crate::geometry::bus_layout::BusState::new(-61, -244);
        let g = st.geom();
        let (cross_ents, top, exit) = cross_entities(&g, &data, 2280, 25, 1).unwrap();
        assert!(top.1 < g.lane_row(99));
        assert!(exit.1 > g.slot_y());
        let lane_ys: HashSet<i64> = (0..120).map(|k| g.lane_row(k)).collect();
        for e in &cross_ents {
            assert!(
                !lane_ys.contains(&e.y) || e.y < g.lane_row(99),
                "crossing entity {e:?} must not occupy a covered bus lane row"
            );
        }
        let access = bus_cross_pole_access(&st, &cross_ents, None).unwrap();
        assert!(!access.is_empty());
        for &(_x, y) in &access {
            assert!(
                !lane_ys.contains(&y),
                "pole access tile at y={y} must never overlap any bus lane row"
            );
        }
        // Fluid pipes crossing north bus keepout also get gap-row pole access strictly off lane rows.
        let pipe_path: Vec<Entity> = (-280..=-238)
            .map(|y| make(&data, "pipe", 25, y, N).unwrap().role("fluid:sulfuric-acid"))
            .collect();
        let pipe_access = bus_cross_pole_access(&st, &pipe_path, None).unwrap();
        assert!(pipe_access.contains(&(24, g.b - 5)));
        assert!(pipe_access.iter().all(|&(_x, y)| !lane_ys.contains(&y)));
    }

    #[test]
    fn cluster_box_avoided_skips_fully_excluded_clusters_without_dropping_partial_ones() {
        let cbox = (472, 136, 496, 168);
        let mut avoid = TS::default();
        assert!(!cluster_box_avoided(cbox, &avoid));
        for x in 472..=496 {
            for y in 136..=168 {
                if (x, y) != (496, 168) {
                    avoid.insert((x, y));
                }
            }
        }
        assert!(!cluster_box_avoided(cbox, &avoid));
        avoid.insert((496, 168));
        assert!(cluster_box_avoided(cbox, &avoid));
    }

    #[test]
    fn select_diverse_tap_candidates_includes_opposite_side_and_alternate_feed() {
        let make_cand = |score: i64, feed: &str, x: i64, dd: i64| TapCandidate {
            score,
            key: (feed.to_string(), "coal".to_string()),
            src: (x, -204),
            ins: (x, -204),
            dd,
            poles: Vec::new(),
        };
        let cands = vec![
            make_cand(44, "s18:in_a", 3536, N),
            make_cand(45, "s18:in_a", 3535, N),
            make_cand(45, "s18:in_a", 3537, W),
            make_cand(46, "s18:in_a", 3537, W),
            make_cand(46, "s18:in_a", 3534, N),
            make_cand(47, "s18:in_a", 3533, N),
            make_cand(47, "s18:in_a", 3537, S),
            make_cand(71, "s14:in_a", 3504, E),
        ];
        let picked = select_diverse_tap_candidates(cands, 6, 2);
        assert_eq!(picked.len(), 6);
        assert!(
            picked.iter().any(|c| c.key.0 == "s18:in_a" && c.dd == S),
            "south-side tap candidate must not be crowded out by trapped north/west candidates"
        );
        assert!(
            picked.iter().any(|c| c.key.0 == "s14:in_a"),
            "alternate root coal feed must also be represented"
        );
        assert!(should_blacklist_mine_cluster("不连通"));
        assert!(should_blacklist_mine_cluster("送料带 (3506, 214) → (3574, -212) 找不到路线"));
        assert!(!should_blacklist_mine_cluster("冲突 2 处"));
    }

    #[test]
    fn select_diverse_tap_sources_prevents_parallel_belts_from_starving_reachable_feed() {
        let mut sources = Vec::new();
        for i in 0..30 {
            sources.push((31 + i, ("s7:in_a".into(), "coal".into()), (3546 + i, -181)));
            sources.push((33 + i, ("s7:in_b".into(), "coal".into()), (3546 + i, -179)));
            sources.push((36 + i, ("s9:in_a".into(), "coal".into()), (3546 + i, -176)));
        }
        for i in 0..10 {
            sources.push((43 + i, ("s14:in_a".into(), "coal".into()), (3504 - i, -208)));
        }
        // Distant legacy feed outside the locality window must not inflate scan bounds.
        sources.push((3300, ("p8:s4:in_a".into(), "coal".into()), (200, -210)));
        let picked = select_diverse_tap_sources(sources, 60, 12, 160);
        assert_eq!(picked.len(), 60);
        let s14_count = picked.iter().filter(|(_, (rid, _), _)| rid == "s14:in_a").count();
        assert_eq!(s14_count, 10, "all 10 nearby s14:in_a tiles must survive TAP_SOURCES truncation");
        assert!(
            picked.iter().all(|(_, (rid, _), _)| rid != "p8:s4:in_a"),
            "distant legacy feeds beyond max_extra_dist must be excluded"
        );
    }
}

struct TapCandidate {
    score: i64,
    key: (String, String),
    src: Tile,
    ins: Tile,
    dd: i64,
    poles: Vec<Tile>,
}

fn select_diverse_tap_sources(
    mut sources: Vec<(i64, (String, String), Tile)>,
    max_total: usize,
    max_per_feed: usize,
    max_extra_dist: i64,
) -> Vec<(i64, (String, String), Tile)> {
    if sources.is_empty() {
        return sources;
    }
    sources.sort();
    let max_dist = sources[0].0 + max_extra_dist;
    sources.retain(|s| s.0 <= max_dist);
    let mut picked = Vec::with_capacity(max_total.min(sources.len()));
    let mut deferred = Vec::new();
    let mut per_feed: HashMap<(String, String), usize> = HashMap::new();
    for item in sources {
        let count = per_feed.entry(item.1.clone()).or_insert(0);
        if *count < max_per_feed && picked.len() < max_total {
            *count += 1;
            picked.push(item);
        } else {
            deferred.push(item);
        }
    }
    for item in deferred {
        if picked.len() >= max_total {
            break;
        }
        picked.push(item);
    }
    picked.sort();
    picked
}

fn select_diverse_tap_candidates(
    mut cands: Vec<TapCandidate>,
    max_total: usize,
    max_per_bucket: usize,
) -> Vec<TapCandidate> {
    cands.sort_by_key(|c| (c.score, c.src, c.dd));
    let mut buckets: IndexMap<((String, String), i64), VecDeque<TapCandidate>> = IndexMap::new();
    for cand in cands {
        buckets.entry((cand.key.clone(), cand.dd)).or_default().push_back(cand);
    }
    let mut picked = Vec::with_capacity(max_total);
    for _round in 0..max_per_bucket {
        for queue in buckets.values_mut() {
            if picked.len() >= max_total {
                return picked;
            }
            if let Some(cand) = queue.pop_front() {
                picked.push(cand);
            }
        }
    }
    let mut rest: Vec<TapCandidate> = buckets.into_values().flatten().collect();
    rest.sort_by_key(|c| (c.score, c.src, c.dd));
    for cand in rest {
        if picked.len() >= max_total {
            break;
        }
        picked.push(cand);
    }
    picked
}

fn should_blacklist_mine_cluster(err: &str) -> bool {
    err.contains("不连通") || err.contains("找不到路线")
}

/// Ordered drill-count fallback tiers for `repair_mine` when all full-size candidate patches
/// sit across unbridgeable terrain (e.g. Fulgora deep oil ocean), allowing smaller dry-island
/// patches on the same landmass to be mined cleanly.
fn repair_drill_tiers(requested: i64, min_drills: i64) -> Vec<i64> {
    let mut tiers = vec![requested.max(1)];
    let mut n = requested.max(1);
    while n > min_drills {
        let next = min_drills.max((2 * n).div_euclid(3));
        if next >= n {
            break;
        }
        tiers.push(next);
        n = next;
    }
    tiers
}

#[cfg(test)]
mod repair_mine_fallback_tests {
    use super::{
        bus_keepout_boxes, bus_keepout_boxes_with_reserve, extend_fallback_search_near,
        repair_drill_tiers, Feed, SupplyRec, FULGORA_SCAN_CLUSTERS,
    };
    use crate::core::BoxI;
    use crate::geometry::bus_layout::{BusState, Lane};
    use crate::geometry::templates::base::{Entity, E, N, W};
    use indexmap::IndexMap;
    use serde_json::json;

    #[test]
    fn repair_drill_tiers_steps_down_big_scrap_mines_to_same_island_sizes() {
        assert_eq!(repair_drill_tiers(4, 1), vec![4, 2, 1]);
        assert_eq!(repair_drill_tiers(6, 1), vec![6, 4, 2, 1]);
        assert_eq!(repair_drill_tiers(2, 1), vec![2, 1]);
        assert_eq!(repair_drill_tiers(1, 1), vec![1]);
        assert_eq!(FULGORA_SCAN_CLUSTERS, 16);
    }

    #[test]
    fn bus_keepout_relax_east_reserve_keeps_built_bus_protected_and_unblocks_island_patches() {
        let mut st = BusState::new(272, 174);
        for idx in 0..16 {
            st.lanes.push(Lane {
                index: idx,
                item: format!("item-{idx}"),
                fc: 280 + idx * 3,
                from_west: false,
                supply: 1.0,
                demand: 0.5,
                key: None,
                to_end: false,
                quota: false,
            });
        }
        let lease = BoxI::new(266, 148, 476, 202);
        let end = 466;
        let normal = bus_keepout_boxes(&st, lease, lease, end);
        assert_eq!(normal[0].2, end + 192);
        // Speculative +192 east buffer swallowed both same-island scrap patches (482,149) and (555,167).
        assert!(normal[0].0 <= 555 && 555 < normal[0].2 && normal[0].1 <= 167 && 167 < normal[0].3);

        let relaxed = bus_keepout_boxes_with_reserve(&st, lease, lease, end, true);
        assert_eq!(relaxed[1], normal[1], "west bus margin must remain protected");
        assert_eq!(relaxed[2], normal[2], "built bus lanes and headroom must remain protected");
        assert_eq!(relaxed[0].0, end);
        assert_eq!(relaxed[0].2, lease.x1.max(end + 8));
        // Built bus + lease (266..476) stay protected; east island patch (555,167) and leg (543,175) are unblocked.
        assert!(relaxed[0].0 <= 475 && 475 < relaxed[0].2);
        assert!(relaxed[0].2 <= 543);
    }

    #[test]
    fn extend_fallback_search_near_prefers_goal_near_depleted_mine_end() {
        let mut feeds = IndexMap::new();
        feeds.insert(
            "scrap".into(),
            Feed {
                tiles: vec![(543, 172), (543, 196), (277, 196)],
                cap: 20.0,
                load: 19.5,
                parent: None,
                tappable: true,
            },
        );
        let mut drills = Vec::new();
        for y in [170, 176, 182, 188] {
            let mut d = Entity::new("big-mining-drill", 544, y, 5, 5, W);
            d.role = "drill".into();
            drills.push(d);
        }
        let rec = SupplyRec {
            id: "p2:s1-recycle:in".into(),
            items: vec!["scrap".into()],
            target: (276, 196),
            d: N,
            entities: drills,
            job: Some(1),
            mines: vec![json!({"item": "scrap", "drills": 4})],
            feeds,
            fluid: None,
        };
        let goals = vec![((280, 208), N), ((513, 208), N), ((542, 181), E)];
        let bypass = vec![((276, 197), N)];
        assert_eq!(
            extend_fallback_search_near(&rec, "scrap", &goals, &bypass),
            (542, 181)
        );
        assert_eq!(
            extend_fallback_search_near(&rec, "scrap", &[], &[]),
            (276, 196)
        );
    }
}
