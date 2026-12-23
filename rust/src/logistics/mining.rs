//! 原料供给：在矿区建采矿场，把矿/煤用传送带送到产线或电站的外部输入口，电线杆沿传送带接回电网。
//!
//! - 单一原料口：一座矿场，一条带直接送到口外那一格；
//! - 矿 + 煤混合口：口外一格放朝口的直带 M，矿/煤从两侧侧插；
//! - 同区同簇的纯料段用分流器分接。燃料还可通过机械臂旁挂，均按根线累计负荷验算。
//! - 选址只在最近几个矿簇里找；所有新实体离线算好再整体 check_placement，冲突就封格重算，最后原子施工；
//! - 同一个口失败后短时间内复查冲突仍在就直接返回上次结果（_FAILED 缓存）。

use super::base::{dist_f, dist_i, host_capability, is_tile_in_boxes, read_store_blob, Box4, CommitArgs, LogisticsContext};
use crate::core::timing;
use crate::core::utils::{as_f64, as_i64, as_str_lossy, lua_list, py_repr, py_round, py_round0, py_str_repr, py_tuple_repr, truthy, Error, Json, Map, Result, Tile};
use crate::geometry::bus_layout::{BusManager, BusState};
use crate::geometry::routers::belt_router::{FxSet, RouteError, Router};
use crate::geometry::templates::base::{add, inserter_tiles, is_belt, is_splitter, is_ug, make, opposite, Entity, Layout, BELTS, E, N, S, W};
use crate::geometry::templates::bus_tap::{cross_entities, BusGeom, GROUP, GROUP_PITCH};
use crate::geometry::templates::mining::{build_two_row_mine, drill_kw, drill_rate, drills_for, left_of, mining_area, orient, right_of, MineSpec, ORIENTATIONS};
use crate::geometry::templates::sa_mining::{big_drill_rate, big_drills_for, big_mining_area, build_big_mine, build_two_row_big_mine, BigMineSpec, BIG_DRILL, BIG_DRILL_KW};
use crate::perception::scanner::{is_free_ch, Grid, GRID_CHUNK};
use crate::rules::gamedata::GameData;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

mod shortcut;
mod trunk;
use super::ore;

pub const FUEL_ITEMS: [&str; 3] = ["coal", "wood", "solid-fuel"];
pub const SITE_WINDOW: i64 = 96;
const MINE_RADIUS: i64 = 512;
const WIDE_MINE_RADIUS: i64 = 768;
/// Start of the reason given when belts reach only a field that runs out early.
pub(crate) const SHORT_FIELD: &str = "传送带只能接到短期矿场";

fn big_mine_spec(spec: &MineSpec) -> BigMineSpec {
    BigMineSpec { drills: spec.drills, belt: spec.belt.clone(), pole: spec.pole.clone(), ..BigMineSpec::new(&spec.resource) }
}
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
pub const GATE_MIN: i64 = 2;
pub const MINE_LIFE_H: f64 = 8.0;
const MINE_LIFE_MIN_H: f64 = 2.0;
const NEST_ROUTE_CLEAR: i64 = 36;
pub const RESERVE_TRIES: usize = 3;
pub const LOW_LIFE_H: f64 = 2.0;
/// A line whose drills run dry is topped up once it would drop below this share of its load.
const FADE_FLOOR: f64 = 0.95;
/// Square side for ore queries: 40 x 40 tiles always fit the game's 2000 rows per answer.
const ORE_SQUARE: i64 = 40;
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
) -> (HashMap<Tile, i64>, Vec<Tile>) {
    let mut seen_foreign: HashSet<Tile> = HashSet::new();
    let mut ore = HashMap::new();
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
            ore.entry(t).or_insert_with(|| e.get("amount").filter(|v| truthy(v)).and_then(as_i64).unwrap_or(0));
        } else if !name.is_empty() && !data.is_fluid(name) && seen_foreign.insert(t) {
            foreign.push(t);
        }
    }
    foreign.sort_unstable();
    (ore, foreign)
}

struct Fade {
    dry: usize,
    fading: usize,
    live_rate: f64,
    top_up: f64,
}

/// Ore each drill can count on. A tile within reach of several drills is shared equally.
fn drill_reserves(areas: &[Vec<Tile>], ore: &HashMap<Tile, i64>) -> Vec<f64> {
    let mut users: HashMap<Tile, f64> = HashMap::new();
    for t in areas.iter().flatten() {
        *users.entry(*t).or_insert(0.0) += 1.0;
    }
    areas.iter().map(|a| a.iter().map(|t| ore.get(t).copied().unwrap_or(0) as f64 / users[t]).sum()).collect()
}

/// `lives` holds (rate per second, hours of ore left) per drill. Reports a line that loses
/// drills within `LOW_LIFE_H` and then no longer carries its load. The top-up replaces every
/// drill that will not last `MINE_LIFE_H`, so one repair covers the drills that follow.
fn fading(lives: &[(f64, f64)], needed: f64) -> Option<Fade> {
    let rate_after = |h: f64| lives.iter().filter(|l| l.1 >= h).map(|l| l.0).sum::<f64>();
    let fading = lives.iter().filter(|l| l.1 < LOW_LIFE_H).count();
    if fading == 0 || rate_after(LOW_LIFE_H) + 1e-6 >= needed * FADE_FLOOR {
        return None;
    }
    Some(Fade {
        dry: lives.iter().filter(|l| l.1 <= 0.0).count(),
        fading,
        live_rate: rate_after(f64::MIN_POSITIVE),
        top_up: needed - rate_after(MINE_LIFE_H),
    })
}

/// Hours until so many drills have run dry that the mine no longer carries its load. The
/// whole reserve divided by the rate (`lifetime_ticks`) is longer than this on most fields.
fn full_rate_hours(lives: &[(f64, f64)], needed: f64) -> f64 {
    let mut left: f64 = lives.iter().map(|l| l.0).sum();
    let floor = needed.min(left) * FADE_FLOOR;
    let mut order = lives.to_vec();
    order.sort_by(|a, b| a.1.total_cmp(&b.1));
    for (rate, hours) in order {
        left -= rate;
        if left + 1e-6 < floor {
            return hours;
        }
    }
    0.0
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FallbackKind {
    Space,
    Reserve,
    Route,
}

impl FallbackKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Space => "space",
            Self::Reserve => "reserve",
            Self::Route => "route",
        }
    }
}

struct MineSearchErr {
    error: Error,
    kind: FallbackKind,
}

impl MineSearchErr {
    fn new(kind: FallbackKind, error: Error) -> Self {
        Self { error, kind }
    }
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

/// What surrounds a pole that has to move.
struct PoleSite<'a> {
    supply: f64,
    wire: f64,
    neighbours: Vec<(f64, f64, f64)>,
    consumers: Vec<Box4>,
    others: Vec<(f64, f64, f64)>,
    free: &'a dyn Fn(Tile) -> bool,
}

/// Poles as they stand after a change: each one it takes away gives way to its replacements.
fn follow_moves(poles: &[(f64, f64, f64)], moved: &HashMap<Tile, Vec<Tile>>) -> Vec<(f64, f64, f64)> {
    poles.iter().flat_map(|&pole| match moved.get(&(pole.0.floor() as i64, pole.1.floor() as i64)) {
        Some(new) => new.iter().map(|t| (t.0 as f64 + 0.5, t.1 as f64 + 0.5, pole.2)).collect(),
        None => vec![pole],
    }).collect()
}

/// A line with a pole every 7 tiles leaves a 7.5-tile wire almost no slack, so a belt along the
/// pole's column can take every tile it could move to. A pole on each side of the belt still works.
#[allow(clippy::too_many_arguments)]
fn pick_pole_pair(
    old: Tile,
    supply: f64,
    wire: f64,
    neighbours: &[(f64, f64, f64)],
    consumers: &[Box4],
    others: &[(f64, f64, f64)],
    blocked: &HashSet<Tile>,
    free: &dyn Fn(Tile) -> bool,
    radius: i64,
) -> Option<(Tile, Tile)> {
    let mut firsts: Vec<Tile> = (-radius..=radius)
        .flat_map(|dx| (-radius..=radius).map(move |dy| (old.0 + dx, old.1 + dy)))
        .filter(|t| *t != old && !blocked.contains(t) && free(*t))
        .collect();
    firsts.sort_by_key(|t| ((t.0 - old.0).abs() + (t.1 - old.1).abs(), *t));
    firsts.into_iter().find_map(|first| {
        let (x, y) = (first.0 as f64 + 0.5, first.1 as f64 + 0.5);
        let mut near = neighbours.to_vec();
        near.push((x, y, wire));
        let mut all = others.to_vec();
        all.push((x, y, supply));
        let mut taken = blocked.clone();
        taken.insert(first);
        pick_pole_spot(old, supply, wire, &near, consumers, &all, &taken, free, radius).map(|second| (first, second))
    })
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

fn add_mine_life_fields(obj: &mut Map, mine: &Layout) {
    for key in [
        "cluster_box",
        "planned_source",
        "source_fallback",
        "fallback_kind",
        "short_lived",
        "reserve",
        "required_reserve",
        "needed_rate",
        "rate_shortfall",
        "lifetime_ticks",
        "full_rate_ticks",
        "required_ticks",
        "clearable_tiles",
    ] {
        if let Some(value) = mine.info.get(key) {
            obj.insert(key.into(), value.clone());
        }
    }
}

/// Measured scrap/pack ratio from the long-window production statistics returned by
/// `research_supply.production` (scrap consumed / electromagnetic packs produced).
fn scrap_ratio_from_production(raw: &Json) -> Option<f64> {
    let flow = raw.get("production")?;
    let used = flow.get("scrap")?.get("used").and_then(as_f64)?;
    let made = flow.get("electromagnetic-science-pack")?.get("made").and_then(as_f64)?;
    if used > 0.0 && made > 0.0 {
        let ratio = used / made;
        if ratio.is_finite() && (1.0..=2000.0).contains(&ratio) {
            return Some(ratio);
        }
    }
    None
}

/// Conservative recipe-tree fallback when production statistics are unavailable.
/// Expands the full electromagnetic-pack recipe tree and maps each raw leaf to the
/// scrap-recycled outputs that can supply it (iron gear wheels -> iron plates,
/// scrap battery/stone/direct holmium ore, low-density-structure -> copper plates).
/// The scarcest recycled leaf (holmium ore, 2.4/pack at 1% per scrap) sets the bound.
fn theoretical_scrap_per_pack(data: &GameData) -> Option<f64> {
    let scrap = crate::geometry::templates::planetary::yields("scrap")?;
    let direct = |name: &str| scrap.1.iter().find(|(n, _)| *n == name).map(|(_, y)| *y);
    let mut demand: HashMap<String, f64> = HashMap::new();
    fn expand(item: &str, amount: f64, depth: usize, data: &GameData, demand: &mut HashMap<String, f64>) {
        if !amount.is_finite() || amount <= 0.0 || depth > 16 {
            return;
        }
        *demand.entry(item.to_string()).or_insert(0.0) += amount;
        if matches!(
            item,
            "water" | "crude-oil" | "coal" | "iron-ore" | "copper-ore" | "stone" | "sulfur"
                | "heavy-oil" | "light-oil" | "petroleum-gas" | "steam" | "holmium-ore" | "ice" | "scrap"
        ) {
            return;
        }
        let usable = |r: &&crate::rules::gamedata::Recipe| {
            !r.categories.iter().any(|c| c == "recycling")
                && !r.name.starts_with("empty-")
                && r.products.iter().any(|p| p.name == item)
        };
        let recipe = data.recipes.get(item).filter(usable).or_else(|| data.recipes.values().find(usable));
        let Some(recipe) = recipe else {
            return;
        };
        let Some(out) = recipe.products.iter().find(|p| p.name == item).map(|p| p.amount) else {
            return;
        };
        if out <= 0.0 {
            return;
        }
        for ing in &recipe.ingredients {
            expand(&ing.name, amount * ing.amount / out, depth + 1, data, demand);
        }
    }
    expand("electromagnetic-science-pack", 1.0, 0, data, &mut demand);
    let iron_plate_per_scrap = direct("iron-gear-wheel").unwrap_or(0.0)
        * crate::geometry::templates::planetary::yields("iron-gear-wheel")
            .and_then(|(_, ys)| ys.iter().find(|(n, _)| *n == "iron-plate").map(|(_, y)| *y))
            .unwrap_or(0.0);
    let copper_plate_per_scrap = direct("low-density-structure").unwrap_or(0.0)
        * crate::geometry::templates::planetary::yields("low-density-structure")
            .and_then(|(_, ys)| ys.iter().find(|(n, _)| *n == "copper-plate").map(|(_, y)| *y))
            .unwrap_or(0.0);
    let holmium_yield = direct("holmium-ore").unwrap_or(0.0);
    let stone_yield = direct("stone").unwrap_or(0.0);
    let mut worst: f64 = 0.0;
    for (item, need) in &demand {
        let per_scrap = match item.as_str() {
            "holmium-ore" => holmium_yield,
            "iron-ore" | "iron-plate" => iron_plate_per_scrap,
            "copper-ore" | "copper-plate" => copper_plate_per_scrap,
            "stone" => stone_yield,
            _ => 0.0,
        };
        if per_scrap > 0.0 {
            worst = worst.max(*need / per_scrap);
        }
    }
    (worst > 0.0).then_some(worst)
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
    planned_sources: ore::Sources,
    replacing: Option<String>,
    pub(crate) coal_site: Option<crate::core::BoxI>,
    pub(crate) pending_bus_area: Option<crate::core::BoxI>,
    relax_east_bus_reserve: bool,
    skip_full_footprint_first: bool,
    /// The inlet pocket of the port `supply` is routing to, which its own legs may use.
    port_exempt: HashSet<Tile>,
    /// Cached remaining raw scrap needed to finish the current electromagnetic-science
    /// research, or `None` when research is inactive/unavailable. Queried at most once.
    research_scrap_need: Mutex<Option<Option<f64>>>,
    grid_cache: Mutex<HashMap<(i64, i64, i64, i64), Arc<Grid>>>,
    nests_cache: Mutex<HashMap<(i64, i64, u64), Vec<(f64, f64)>>>,
    clusters_cache: Mutex<HashMap<(String, i64, i64, i64), Arc<Vec<Json>>>>,
    resource_rows_cache: Mutex<HashMap<(String, i64, i64, i64, i64), Arc<HashMap<Tile, u8>>>>,
    ore_amounts_cache: Mutex<HashMap<(String, i64, i64, i64, i64), Arc<HashMap<Tile, i64>>>>,
    pending_probe: Mutex<Option<PendingExtend>>,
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

fn strict_is_ok(cached_strict: bool, current_strict: bool) -> bool {
    cached_strict || !current_strict
}

/// Precomputed placement geometry for one oriented mine template.
struct MineShapeInfo<'a> {
    shp: &'a Layout,
    rel_body: Vec<Tile>,
    rel_areas: Vec<Vec<Tile>>,
    rel_area_unique: Vec<Tile>,
    rel_footprint_unique: Vec<Tile>,
    rel_other: Vec<Tile>,
    rel_start: Tile,
    rel_f: Option<(Tile, Tile)>,
    sx0: i64,
    sy0: i64,
    sx1: i64,
    sy1: i64,
}

#[derive(Clone, PartialEq)]
struct ProbeKey {
    sid: String,
    item: String,
    need_bits: u64,
    rate_bits: u64,
    add_: bool,
    attempts: usize,
    goal_tries: usize,
    mode: String,
    belt: String,
    pole: String,
    drill: String,
}

struct PendingExtend {
    key: ProbeKey,
    mine: Layout,
    goal: Tile,
    path: Vec<Entity>,
    fport: Option<crate::geometry::templates::base::Port>,
    planned: Vec<Entity>,
    st: Tile,
    used_bypass: bool,
    used_belt: String,
    errs: Vec<String>,
}

#[derive(Clone)]
struct CachedProbe {
    out: Json,
    best_reserve: f64,
    target: Tile,
    entities_len: usize,
    mines_len: usize,
    need_bits: u64,
    at: Instant,
}

const PROBE_FAIL_TTL_S: f64 = 3600.0;
const SITE_SEARCH_TTL_S: f64 = 3600.0;

#[derive(Clone)]
enum CachedSiteResult {
    Ok(Layout),
    SupplyErr(String),
}

#[derive(Clone)]
struct CachedSite {
    result: CachedSiteResult,
    strict: bool,
    at: Instant,
}

fn site_search_cache() -> &'static Mutex<HashMap<String, CachedSite>> {
    static C: OnceLock<Mutex<HashMap<String, CachedSite>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn avoid_fingerprint(avoid: &TS) -> (usize, u64) {
    let mut h = 0u64;
    for &(x, y) in avoid.iter() {
        let v = (x as u64).wrapping_mul(0x9E3779B97F4A7C15)
            ^ (y as u64).wrapping_mul(0xC2B2AE3D27D4EB4F);
        h ^= v.rotate_left((x as u32).wrapping_add(y as u32) & 63);
    }
    (avoid.len(), h)
}

fn probe_failures() -> &'static Mutex<HashMap<String, CachedProbe>> {
    static C: OnceLock<Mutex<HashMap<String, CachedProbe>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn restrict_power_coal(clusters: &mut Vec<Json>, item: &str, patch: Option<crate::core::BoxI>) {
    if let Some(patch) = patch.filter(|_| item == "coal") {
        clusters.retain(|c| {
            let (a,b,c,d) = Supplier::box_of(c);
            patch.overlaps(&crate::core::BoxI::new(a,b,c,d))
        });
    }
}

#[cfg(test)]
#[test]
fn power_site_keeps_the_promised_patch() {
    let mut list = vec![json!({"box":[0,0,24,24]}),json!({"box":[60,20,80,60]})];
    let site = Some(crate::core::BoxI::new(60,20,80,60));
    restrict_power_coal(&mut list,"iron-ore",site);
    restrict_power_coal(&mut list,"coal",None);
    assert_eq!(list.len(),2);
    restrict_power_coal(&mut list,"coal",site);
    assert_eq!(list,vec![json!({"box":[60,20,80,60]})]);
}

impl Supplier {
    pub(crate) fn use_district_sources(&mut self, replacing: Option<&str>) {
        self.select_sources(replacing,replacing);
    }

    pub(crate) fn select_sources(&mut self,sid:Option<&str>,replacing:Option<&str>){
        self.replacing = replacing.map(String::from);
        if replacing.is_some_and(|sid| sid.ends_with(":fuel")) {
            self.planned_sources.clear();
            return;
        }
        let id = self.c.active_district_id();
        self.planned_sources = self.c.with_snap(|s| ore::planned_for(s, &id,sid)).unwrap_or_default();
    }


    pub fn new(c: LogisticsContext) -> Result<Supplier> {
        let mut s = Supplier {
            c,
            recs: IndexMap::new(),
            notes: vec![],
            planned_sources: Default::default(),
            replacing: None,
            coal_site: None,
            pending_bus_area: None,
            relax_east_bus_reserve: false,
            skip_full_footprint_first: false,
            port_exempt: HashSet::new(),
            research_scrap_need: Mutex::new(None),
            grid_cache: Mutex::new(HashMap::new()),
            nests_cache: Mutex::new(HashMap::new()),
            clusters_cache: Mutex::new(HashMap::new()),
            resource_rows_cache: Mutex::new(HashMap::new()),
            ore_amounts_cache: Mutex::new(HashMap::new()),
            pending_probe: Mutex::new(None),
        };
        s.load();
        Ok(s)
    }

    fn data(&self) -> Arc<GameData> {
        self.c.data()
    }

    fn scan_grid_cached(&self, x0: i64, y0: i64, x1: i64, y1: i64) -> Result<Arc<Grid>> {
        let key = (x0, y0, x1, y1);
        if let Some(g) = self.grid_cache.lock().unwrap().get(&key) {
            return Ok(g.clone());
        }
        let g = Arc::new(self.c.scan_grid(x0, y0, x1, y1)?);
        self.grid_cache.lock().unwrap().insert(key, g.clone());
        Ok(g)
    }

    pub fn clear_caches(&self) {
        self.grid_cache.lock().unwrap().clear();
        self.nests_cache.lock().unwrap().clear();
        self.clusters_cache.lock().unwrap().clear();
        self.resource_rows_cache.lock().unwrap().clear();
        self.ore_amounts_cache.lock().unwrap().clear();
        *self.pending_probe.lock().unwrap() = None;
    }

    fn shield_lightning_tiles(&self, planned: &[Entity], mode: &str) -> Option<Json> {
        if crate::rules::surface_ctx::canonical_planet(&self.c.surface()) != "fulgora" {
            return None;
        }
        let mut tiles: Vec<Tile> = planned.iter().flat_map(|e| e.tiles()).collect();
        tiles.sort_unstable();
        tiles.dedup();
        Some(match crate::execution::power::shield_tiles_lightning(&self.c, &tiles, mode, true) {
            Ok(report) => report,
            Err(ex) => json!({
                "ok": false,
                "tiles": tiles.len(),
                "rods_built": 0,
                "uncovered_count": tiles.len(),
                "uncovered_tiles": tiles.iter().take(32).map(|t| json!([t.0, t.1])).collect::<Vec<_>>(),
                "uncovered_tiles_truncated": tiles.len() > 32,
                "error": ex.to_string(),
            }),
        })
    }

    fn attach_lightning_report(out: &mut Json, report: &Json) {
        let Some(obj) = out.as_object_mut() else { return };
        obj.insert("lightning_shield".into(), report.clone());
        if report["ok"] != true {
            let count = report["uncovered_count"].as_i64().unwrap_or(0);
            let note = format!("lightning shield could not cover {} new tile(s)", count);
            let merged = match obj.get("warning").and_then(Value::as_str) {
                Some(old) if !old.is_empty() => format!("{old}；{note}"),
                _ => note,
            };
            obj.insert("warning".into(), json!(merged));
        }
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
        if let Some(store) = &self.c.store {
            let mut tx = crate::world::WorldTransaction::new("save_mining_supply");
            self.stage_records(&mut tx.district_data_updates)?;
            store.commit_tx(&tx, Some(&self.c.surface()))?;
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

    /// Keep only the built bus, its lease and pending area clear in the east. Returns the old setting.
    pub(super) fn relax_east_reserve(&mut self, relax: bool) -> bool {
        std::mem::replace(&mut self.relax_east_bus_reserve, relax)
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

    fn resource_rows(&self, bx: (i64, i64, i64, i64), ore: &str) -> Result<Arc<HashMap<Tile, u8>>> {
        let (x0, y0, x1, y1) = bx;
        let surface = self.c.surface();
        let key = (format!("{surface}|{ore}"), x0, y0, x1, y1);
        if let Some(hit) = self.resource_rows_cache.lock().unwrap().get(&key) {
            return Ok(hit.clone());
        }
        let r = self.c.bridge().call("resource_grid", json!({"area": [[x0, y0], [x1, y1]], "ore": ore, "surface": surface}))?;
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
        let arc = Arc::new(out);
        self.resource_rows_cache.lock().unwrap().insert(key, arc.clone());
        Ok(arc)
    }

    fn ore_amounts(&self, bx: (i64, i64, i64, i64), ore: &str) -> Result<Arc<HashMap<Tile, i64>>> {
        let (x0, y0, x1, y1) = bx;
        let surface = self.c.surface();
        let key = (format!("{surface}|{ore}"), x0, y0, x1, y1);
        if let Some(hit) = self.ore_amounts_cache.lock().unwrap().get(&key) {
            return Ok(hit.clone());
        }
        let r = self.c.bridge().call(
            "resource_entities",
            json!({"area": [[x0, y0], [x1, y1]], "name": ore, "limit": 2000, "surface": surface}),
        )?;
        let mut out = HashMap::new();
        for e in lua_list(r.get("entities").unwrap_or(&Value::Null)) {
            if e.get("name").and_then(Value::as_str).is_some_and(|n| n != ore) {
                continue;
            }
            let (Some(x), Some(y)) = (e.get("x").and_then(as_f64), e.get("y").and_then(as_f64)) else { continue };
            let amount = e.get("amount").filter(|v| truthy(v)).and_then(as_i64).unwrap_or(0);
            if amount > 0 {
                out.insert((x.floor() as i64, y.floor() as i64), amount);
            }
        }
        let arc = Arc::new(out);
        self.ore_amounts_cache.lock().unwrap().insert(key, arc.clone());
        Ok(arc)
    }

    pub fn clusters(&self, resource: &str, near: Tile, radius: i64) -> Result<Vec<Json>> {
        let surface = self.c.surface();
        let key = (format!("{surface}|{resource}|{}", self.planned_sources.contains_key(resource)), near.0, near.1, radius);
        if let Some(hit) = self.clusters_cache.lock().unwrap().get(&key) {
            return Ok((**hit).clone());
        }
        let is_fulgora = crate::rules::surface_ctx::canonical_planet(&self.c.surface()) == "fulgora";
        // Do not truncate a planned field just because several closer patches
        // were returned first. The Lua scanner has already grouped every field.
        let limit = if self.planned_sources.contains_key(resource) {
            i32::MAX
        } else if radius > MINE_RADIUS || is_fulgora { 16 } else { 8 };
        let res = self.c.bridge().call(
            "scan_resources",
            json!({"center": {"x": near.0, "y": near.1}, "radius": radius, "names": [resource], "limit": limit, "surface": surface}),
        )?;
        let list: Vec<Json> = lua_list(res.get("clusters").unwrap_or(&Value::Null)).iter().filter(|c| c.get("resource").and_then(|v| v.as_str()) == Some(resource)).cloned().collect();
        let arc = Arc::new(list);
        self.clusters_cache.lock().unwrap().insert(key, arc.clone());
        Ok((*arc).clone())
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
        let key = (near.0, near.1, radius.to_bits());
        if let Some(points) = self.nests_cache.lock().unwrap().get(&key) {
            return points.clone();
        }
        let points: Vec<(f64, f64)> = match self.c.bridge().call("enemy_bases", json!({"center": [near.0, near.1], "radius": radius, "raw": true, "surface": self.c.surface()})) {
            Ok(r) => lua_list(r.get("points").unwrap_or(&Value::Null)).iter().filter_map(|p| Some((as_f64(p.get(0)?)?, as_f64(p.get(1)?)?))).collect(),
            Err(ex) => {
                crate::log_debug!("fai.supply", "enemy_bases 失败：{}", ex);
                vec![]
            }
        };
        self.nests_cache.lock().unwrap().insert(key, points.clone());
        points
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
        let original_rate = self.target_rate(spec)?;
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
            if s2.target_rate.is_none() {
                s2.target_rate = Some(original_rate);
            }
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
            info_f(&m.info, "rate_shortfall") > 1e-6,
            info_i(&m.info, "reserve") as f64 + 1e-6 < info_f(&m.info, "required_reserve"),
            -info_i(&m.info, "lifetime_ticks"),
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

    /// Exact drill-count site lookup for the extension drill-tier loop: unlike
    /// `fit_mine_opt`, it does not recurse into smaller mine layouts itself, so trying
    /// a tier list does not re-run the same shrinking search from every tier.
    fn fit_mine_exact(&self, spec: &MineSpec, near: Tile, avoid: &TS, supplemental: bool) -> Result<Layout> {
        let m = self.find_mine(spec, near, avoid)?;
        let drills = info_i(&m.info, "drills");
        let dist = info_f(&m.info, "site_score");
        let rate = info_f(&m.info, "rate");
        if is_degenerate_remote_micro_mine(spec.drills, drills, dist, rate, supplemental) {
            return Err(supply_err(format!(
                "{} 仅剩过远小矿点（{} 台钻机 {:.2}/s，估距 {:.0} 格），拒绝拉超长传送带",
                spec.resource, drills, rate, dist
            )));
        }
        Ok(m)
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
    pub(crate) fn drills_for(&self, resource: &str, rate: f64, drill: &str) -> Result<i64> {
        if drill == BIG_DRILL {
            Ok(big_drills_for(resource, rate, &self.data()))
        } else {
            drills_for(resource, rate, drill, &self.data())
        }
    }

    /// Remaining scrap needed to finish the active research that consumes electromagnetic
    /// science packs. Uses the measured long-window production ratio when available, otherwise
    /// the conservative full-recipe-tree fallback. Stock is intentionally not counted (no
    /// bounded live inventory query), so this is conservative.
    fn compute_research_scrap_need(&self) -> Option<f64> {
        let raw = self
            .c
            .bridge()
            .call("research_supply", json!({"surface": self.c.surface()}))
            .ok()?;
        let data = self.data();
        let per_pack = scrap_ratio_from_production(&raw).or_else(|| theoretical_scrap_per_pack(&data))?;
        let research = raw.get("research").and_then(Value::as_str)?.to_string();
        let packs = raw.get("packs").and_then(Value::as_object)?;
        let pack = "electromagnetic-science-pack";
        let row = packs.get(pack)?;
        let amount = row.get("amount").and_then(as_f64).unwrap_or(1.0).max(0.0);
        let unit_count = raw
            .get("unit_count")
            .and_then(as_f64)
            .or_else(|| self.c.tech().techs.get(&research).map(|t| t.count))?;
        if unit_count <= 0.0 {
            return None;
        }
        let progress = raw.get("progress").and_then(as_f64).unwrap_or(0.0).clamp(0.0, 1.0);
        let remaining_units = (unit_count * (1.0 - progress)).max(0.0);
        let remaining_packs = (remaining_units * amount - 1e-6).max(0.0).ceil();
        Some(remaining_packs * per_pack)
    }

    pub(crate) fn research_scrap_need(&self) -> Option<f64> {
        let mut cache = self.research_scrap_need.lock().unwrap();
        if let Some(value) = *cache {
            return value;
        }
        let value = self.compute_research_scrap_need();
        *cache = Some(value);
        value
    }

    /// Required reserve for a replacement mine at `needed_rate`: for scrap during
    /// electromagnetic-science research it is the total scrap still needed to finish the
    /// research; otherwise the historical `MINE_LIFE_H` horizon at the required rate.
    pub(crate) fn required_reserve_for_rate(&self, resource: &str, needed_rate: f64) -> f64 {
        if resource == "scrap" {
            if let Some(need) = self.research_scrap_need() {
                return need.max(1.0);
            }
        }
        needed_rate.max(0.0) * MINE_LIFE_H * 3600.0
    }

    fn target_rate(&self, spec: &MineSpec) -> Result<f64> {
        let own = spec.drills as f64 * self.drill_rate(&spec.resource, &spec.drill)?;
        Ok(spec.target_rate.unwrap_or(own).max(0.0))
    }

    fn required_reserve_for(&self, spec: &MineSpec) -> Result<f64> {
        Ok(self.required_reserve_for_rate(&spec.resource, self.target_rate(spec)?))
    }

    fn nearest_lasting_field(&self, resource: &str, near: Tile, required_reserve: f64) -> Option<Json> {
        let clusters = self.clusters(resource, near, WIDE_MINE_RADIUS).ok()?;
        let mut lasting: Vec<&Json> = clusters
            .iter()
            .filter(|c| c.get("amount").and_then(as_f64).unwrap_or(0.0) >= required_reserve)
            .collect();
        lasting.sort_by_key(|c| {
            let (cx, cy) = xy(c.get("center")).unwrap_or((near.0 as f64, near.1 as f64));
            ((cx - near.0 as f64).abs() + (cy - near.1 as f64).abs()).round() as i64
        });
        lasting.first().map(|c| {
            json!({
                "at": c.get("center").cloned().unwrap_or(Value::Null),
                "amount": c.get("amount").cloned().unwrap_or(Value::Null),
                "tiles": c.get("tiles").cloned().unwrap_or(Value::Null),
                "box": c.get("box").cloned().unwrap_or(Value::Null),
            })
        })
    }

    fn lasting_field_info(
        &self,
        resource: &str,
        near: Tile,
        required_reserve: f64,
        errs: &[String],
    ) -> (String, Option<Json>) {
        let nearest = self.nearest_lasting_field(resource, near, required_reserve);
        let field = nearest
            .as_ref()
            .map(|f| {
                let at = f.get("at").map(py_repr).unwrap_or_else(|| "(未知)".into());
                let amount = f.get("amount").and_then(as_f64).unwrap_or(0.0);
                format!("最近持久矿场在 {at} 约 {:.0} 件", amount)
            })
            .unwrap_or_else(|| "附近没有储量足够的持久矿场".into());
        let why = errs
            .iter()
            .rev()
            .find(|e| {
                e.contains("oil-ocean")
                    || e.contains("油海")
                    || e.contains("不连通")
                    || e.contains("找不到路线")
            })
            .or_else(|| errs.last())
            .cloned()
            .unwrap_or_else(|| "没有可接入的路线".into());
        (format!("{field}，但没有可达的持久矿场：{}", trunc_chars(&why, 800)), nearest)
    }

    fn annotate_mine_life(&self, m: &mut Layout, reserve: i64, needed_rate: f64, required_reserve: f64) {
        let rate = info_f(&m.info, "rate").max(0.0);
        let rate_shortfall = (needed_rate - rate).max(0.0);
        let lifetime_ticks = if rate > 0.0 { (reserve as f64 / rate * 60.0).floor() as i64 } else { 0 };
        let required_ticks = if needed_rate > 0.0 {
            (required_reserve / needed_rate * 60.0).ceil() as i64
        } else {
            0
        };
        let short_lived = (reserve as f64 + 1e-6 < required_reserve) || rate_shortfall > 1e-6;
        m.info.insert("reserve".into(), json!(reserve));
        m.info.insert("required_reserve".into(), json!(py_round(required_reserve, 3)));
        m.info.insert("needed_rate".into(), json!(py_round(needed_rate, 3)));
        m.info.insert("rate_shortfall".into(), json!(py_round(rate_shortfall, 3)));
        m.info.insert("lifetime_ticks".into(), json!(lifetime_ticks));
        m.info.insert("required_ticks".into(), json!(required_ticks));
        m.info.insert("short_lived".into(), json!(short_lived));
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
            return build_big_mine(&big_mine_spec(spec), &self.data());
        }
        crate::geometry::templates::mining::build_mine(spec, &self.data())
    }

    fn build_two_rows(&self, spec: &MineSpec) -> Result<Layout> {
        if spec.drill == BIG_DRILL {
            return build_two_row_big_mine(&big_mine_spec(spec), &self.data());
        }
        build_two_row_mine(spec, &self.data())
    }

    fn needs_both_lanes(&self, spec: &MineSpec) -> bool {
        let data = self.data();
        spec.drills >= 2
            && data.resources.get(&spec.resource).is_some_and(|r| r.fluid.is_none())
            && data.belts.get(&spec.belt).zip(self.drill_rate(&spec.resource, &spec.drill).ok())
                .is_some_and(|(belt, each)| spec.drills as f64 * each > belt.items_per_s / 2.0 + 1e-6)
    }

    /// 有多处安全矿时，在储量和送料距离之间按 0.2.7 的选址规则取舍。
    pub fn find_mine(&self, spec: &MineSpec, near: Tile, avoid: &TS) -> Result<Layout> {
        let direct=self.cached_mine(spec,near,avoid)?;
        let future=super::reserve::planned(&self.c);
        let clear = |layout: &Layout| {
            !super::reserve::touches(&future, &layout.entities)
                && layout.ports.iter().filter(|p| p.kind == "out").all(|p|
                    !future.iter().any(|b| b.contains_tile(p.outside())))
        };
        if clear(&direct) {return Ok(direct);}
        let mut blocked=avoid.clone();
        super::reserve::block(&future,&mut blocked);
        match self.cached_mine(spec,near,&blocked) {
            Ok(layout) if clear(&layout)=>return Ok(layout),
            Err(e) if !is_supply_err(&e)=>return Err(e),
            _=>{}
        }
        eprintln!("{} 矿区在待建区 {future:?} 外无可行布局，临时占用预留地",spec.resource);
        Ok(direct)
    }

    fn cached_mine(&self, spec: &MineSpec, near: Tile, avoid: &TS) -> Result<Layout> {
        let root = self.c.store.as_ref().map(|s| s.state_root.to_string_lossy().to_string()).unwrap_or_default();
        let (alen, ahash) = avoid_fingerprint(avoid);
        let strict = !self.relax_east_bus_reserve && !self.skip_full_footprint_first;
        let root = format!("{root}|{:?}|{:?}|{}",self.coal_site,self.planned_sources.get(&spec.resource),spec.belt);
        // Other districts can commit a claim in the lifetime of a cached hit.
        if self.planned_sources.contains_key(&spec.resource) {
            return self.find_mine_uncached(spec,near,avoid);
        }
        let lookup_key = format!(
            "{root}|{}|{}|{}|{}|{},{}|{:?}|{}|{}",
            self.c.surface(), spec.resource, spec.drill, spec.drills,
            near.0, near.1, spec.target_rate.map(f64::to_bits), alen, ahash
        );
        {
            let mut cache = site_search_cache().lock().unwrap();
            if let Some(hit) = cache.get(&lookup_key) {
                let fresh = hit.at.elapsed().as_secs_f64() <= SITE_SEARCH_TTL_S;
                let usable = strict_is_ok(hit.strict, strict);
                if fresh && usable {
                    return match &hit.result {
                        CachedSiteResult::Ok(layout) => Ok(layout.clone()),
                        CachedSiteResult::SupplyErr(msg) => Err(supply_err(msg.clone())),
                    };
                }
                if !fresh {
                    cache.remove(&lookup_key);
                }
            }
        }
        let res = self.find_mine_uncached(spec, near, avoid);
        let to_cache = match &res {
            Ok(layout) => Some(CachedSiteResult::Ok(layout.clone())),
            Err(ex) if is_supply_err(ex) => Some(CachedSiteResult::SupplyErr(ex.to_string())),
            Err(_) => None,
        };
        if let Some(result) = to_cache {
            let mut cache = site_search_cache().lock().unwrap();
            if cache.len() > 4096 {
                cache.clear();
            }
            cache.insert(lookup_key, CachedSite { result, strict, at: Instant::now() });
        }
        res
    }

    fn find_mine_uncached(&self, spec: &MineSpec, near: Tile, avoid: &TS) -> Result<Layout> {
        let _tg = timing::stage("site_select");
        if let Some(q) = self.planned_sources.get(&spec.resource) {
            let dist = (near.0-q.point.0).abs() + (near.1-q.point.1).abs();
            let radius = (dist+96).clamp(MINE_RADIUS,WIDE_MINE_RADIUS);
            let mut m = match self.find_mine_in_radius_classified(spec, near, avoid, radius, true) {
                Ok(m) => m,
                Err(MineSearchErr { error: e, kind }) if is_supply_err(&e) => {
                    // Report why the planned field failed, not only why the spare search did.
                    let mut m = self.find_mine_in_radius(spec, near, avoid, WIDE_MINE_RADIUS, false).map_err(|spare| {
                        if is_supply_err(&spare) {supply_err(format!("{spare}；规划矿簇不可用：{e}"))} else {spare}
                    })?;
                    m.info.insert("source_fallback".into(),json!(e.to_string()));
                    m.info.insert("fallback_kind".into(),json!(kind.as_str()));
                    m
                }
                Err(MineSearchErr { error: e, .. }) => return Err(e),
            };
            m.info.insert("planned_source".into(),json!(q.point));
            return Ok(m);
        }
        match self.find_mine_in_radius(spec, near, avoid, MINE_RADIUS, false) {
            Ok(m)
                if info_f(&m.info, "site_score") >= UNREACHABLE_BELT_EST
                    || info_b(&m.info, "short_lived") =>
            {
                // Only a short-lived or unreachable patch fit inside MINE_RADIUS; widen to
                // WIDE_MINE_RADIUS to prefer a lasting, reachable field before falling back.
                match self.find_mine_in_radius(spec, near, avoid, WIDE_MINE_RADIUS, false) {
                    Ok(wide)
                        if !info_b(&wide.info, "short_lived")
                            && info_f(&wide.info, "site_score") < UNREACHABLE_BELT_EST =>
                    {
                        Ok(wide)
                    }
                    Ok(wide)
                        if info_f(&m.info, "site_score") >= UNREACHABLE_BELT_EST
                            && info_f(&wide.info, "site_score") < UNREACHABLE_BELT_EST =>
                    {
                        Ok(wide)
                    }
                    _ => Ok(m),
                }
            }
            Err(error) if mine_does_not_fit(&error)
                || (is_supply_err(&error) && error.to_string().contains("格内找不到")) =>
            {
                self.find_mine_in_radius(spec, near, avoid, WIDE_MINE_RADIUS, false)
            }
            result => result,
        }
    }

    fn find_mine_in_radius(&self, spec: &MineSpec, near: Tile, avoid: &TS, radius: i64, preferred:bool) -> Result<Layout> {
        self.find_mine_in_radius_classified(spec, near, avoid, radius, preferred)
            .map_err(|e| e.error)
    }

    fn find_mine_in_radius_classified(
        &self, spec: &MineSpec, near: Tile, avoid: &TS, radius: i64, preferred: bool,
    ) -> std::result::Result<Layout, MineSearchErr> {
        if self.skip_full_footprint_first {
            return self.find_mine_with_coverage_classified(spec, near, avoid, radius, false, preferred, false);
        }
        // A row of drills fills only the lane on its own side of the belt.
        if self.needs_both_lanes(spec) {
            for full in [true, false] {
                match self.find_mine_with_coverage_classified(spec, near, avoid, radius, full, preferred, true) {
                    // A single row may still find a safe field that lasts when this one does not.
                    Ok(mine) if info_f(&mine.info, "full_rate_ticks") >= info_f(&mine.info, "required_ticks")
                        && info_f(&mine.info, "site_score") < UNREACHABLE_BELT_EST
                        && !info_b(&mine.info, "nest_warn")
                        && !info_b(&mine.info, "demolisher_warn") => return Ok(mine),
                    Err(err) if !is_supply_err(&err.error) => return Err(err),
                    _ => {}
                }
            }
        }
        match self.find_mine_with_coverage_classified(spec, near, avoid, radius, true, preferred, false) {
            Err(err) if mine_does_not_fit(&err.error) => {
                self.find_mine_with_coverage_classified(spec, near, avoid, radius, false, preferred, false)
            }
            result => result,
        }
    }

    fn find_mine_with_coverage_classified(
        &self, spec: &MineSpec, near: Tile, avoid: &TS, radius: i64, require_full_footprint: bool, preferred:bool, two_rows: bool,
    ) -> std::result::Result<Layout, MineSearchErr> {
        let needed_rate = self.target_rate(spec).map_err(|e| MineSearchErr::new(FallbackKind::Reserve, e))?;
        let need = self.required_reserve_for(spec).map_err(|e| MineSearchErr::new(FallbackKind::Reserve, e))?;
        // A mine split into parts cannot carry the whole rate alone. Every drill
        // must still reach full output; later parts on the same field add the rest.
        let part_rate = if self.planned_sources.contains_key(&spec.resource) {
            let own = spec.drills as f64 * self.drill_rate(&spec.resource, &spec.drill)
                .map_err(|e| MineSearchErr::new(FallbackKind::Reserve, e))?;
            needed_rate.min(own)
        } else {
            needed_rate
        };
        let mut best: Option<Layout> = None;
        let mut near_ok: Option<Layout> = None;
        let score = |mine: &Layout| info_f(&mine.info, "site_score");
        let mut skip = TS::default();
        let mut seen_boxes: Vec<(i64, i64, i64, i64)> = Vec::new();
        let mut rejected_mixed = false;
        for k in 0..RESERVE_TRIES + 2 {
            if k == RESERVE_TRIES + 1 {
                if seen_boxes.is_empty() || preferred {
                    break;
                }
                for b in &seen_boxes {
                    skip.extend(box_tiles(*b));
                }
            }
            let mut av = avoid.clone();
            av.extend(skip.iter().copied());
            let mut m = match self.find_mine_once_classified(spec, near, &av, radius, false, require_full_footprint, preferred, two_rows) {
                Ok(m) => m,
                Err(e) => {
                    if !is_supply_err(&e.error) || best.is_none() {
                        if rejected_mixed && best.is_none() {
                            return Err(MineSearchErr::new(FallbackKind::Space, supply_err(format!(
                                "{} 矿点采矿区存在异种杂矿混采风险，已拒绝选址（放不下纯矿场）",
                                spec.resource
                            ))));
                        }
                        return Err(e);
                    }
                    break;
                }
            };
            let drills: Vec<Entity> = m.entities.iter().filter(|e| e.role == "drill").cloned().collect();
            let (ore, contaminated) = self.ore_amount_and_purity(&drills, &spec.resource)
                .map_err(|e| MineSearchErr::new(FallbackKind::Reserve, e))?;
            let reserve: i64 = ore.values().sum();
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
            self.annotate_mine_life(&mut m, reserve, needed_rate, need);
            if let Some(lives) = self.drill_lives(&drills, &spec.resource, &ore) {
                let hours = full_rate_hours(&lives, needed_rate);
                m.info.insert("full_rate_ticks".into(), json!((hours * 216_000.0).floor() as i64));
            }
            let key = |l: &Layout| (
                info_f(&l.info, "site_score") >= UNREACHABLE_BELT_EST,
                info_b(&l.info, "demolisher_warn"),
                info_b(&l.info, "nest_warn"),
                info_f(&l.info, "rate") + 1e-6 < needed_rate,
                -info_i(&l.info, "reserve"),
            );
            if best.as_ref().map(|b| key(b) > key(&m)).unwrap_or(true) {
                best = Some(m.clone());
            }
            let safe = score(&m) < UNREACHABLE_BELT_EST
                && !info_b(&m.info, "nest_warn")
                && !info_b(&m.info, "demolisher_warn");
            let rate_ok = info_f(&m.info, "rate") + 1e-6 >= part_rate;
            if self.planned_sources.contains_key(&spec.resource) && safe && rate_ok && reserve as f64 + 1e-6 >= need {
                return Ok(m);
            }
            if safe && reserve as f64 + 1e-6 >= need && rate_ok {
                // Keep the historical cost rule for ordinary ores (and scrap without
                // active research): a near 2h-8h field is still kept when the farther
                // full-horizon field costs more than 1.5x + 24. Scrap during active
                // electromagnetic research must prefer the lasting field.
                if spec.resource == "scrap" && self.research_scrap_need().is_some() {
                    return Ok(m);
                }
                return Ok(near_ok.filter(|near| score(&m) > 1.5 * score(near) + 24.0).unwrap_or(m));
            }
            if safe && rate_ok && reserve as f64 >= need * MINE_LIFE_MIN_H / MINE_LIFE_H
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
            if spec.resource == "scrap"
                && self.research_scrap_need().is_some()
                && safe
                && rate_ok
                && reserve as f64 + 1e-6 < need
            {
                // find_mine_once already scanned all candidate clusters/placements and picked
                // the highest-reserve placement; retrying with the avoid set can only shrink
                // that placement and cannot improve reserve when no single site meets the need.
                break;
            }
        }
        let Some(best) = best else {
            return Err(MineSearchErr::new(FallbackKind::Space, supply_err(format!(
                "{} 矿点采矿区存在异种杂矿混采风险，已拒绝选址（放不下纯矿场）",
                spec.resource
            ))));
        };
        if self.planned_sources.contains_key(&spec.resource) {
            let safe = score(&best) < UNREACHABLE_BELT_EST
                && !info_b(&best.info, "nest_warn")
                && !info_b(&best.info, "demolisher_warn");
            let rate_ok = info_f(&best.info, "rate") + 1e-6 >= part_rate;
            if safe && rate_ok {
                // The field itself is already reserved for 50 hours; if no single drill
                // placement reaches 8 hours, keep the richest safe placement on this field.
                return Ok(best);
            }
            let kind = if !safe { FallbackKind::Route } else { FallbackKind::Space };
            return Err(MineSearchErr::new(
                kind,
                supply_err(format!("{} 放不下安全且产能足够的矿场", spec.resource)),
            ));
        }
        Ok(near_ok.filter(|near| score(near) < score(&best)).unwrap_or(best))
    }

    /// 在矿簇里找一处送料带最短（按绕开禁区估的带长）的位置，返回世界坐标布局。
    fn find_mine_once_classified(
        &self, spec: &MineSpec, near: Tile, avoid: &TS, radius: i64, gen_tried: bool, require_full_footprint: bool, preferred:bool, two_rows: bool,
    ) -> std::result::Result<Layout, MineSearchErr> {
        let build = if two_rows { self.build_two_rows(spec) } else { self.build_mine(spec) };
        let mut templates = vec![build.map_err(|e| MineSearchErr::new(FallbackKind::Space, e))?];
        if !require_full_footprint && spec.drills >= 2 && spec.drill != BIG_DRILL
            && self.data().resources.get(&spec.resource).is_some_and(|r| r.fluid.is_none())
        {
            let compact = build_two_row_mine(spec, &self.data())
                .map_err(|e| MineSearchErr::new(FallbackKind::Space, e))?;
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
        let mut cl = self.clusters(&spec.resource, near, radius)
            .map_err(|e| MineSearchErr::new(FallbackKind::Reserve, e))?;
        restrict_power_coal(&mut cl, &spec.resource, self.coal_site);
        if let Some(q) = self.planned_sources.get(&spec.resource) {
            let active=self.c.active_district_id();
            let data=self.data();
            let rate=q.rate.max(self.target_rate(spec).map_err(|e| MineSearchErr::new(FallbackKind::Reserve, e))?);
            self.c.with_snap(|s| cl.retain(|c| {
                let Some(b)=ore::bounds(&c["box"]) else {return false};
                if q.planned(b) != preferred {return false;}
                let booked=ore::booked(s,&active,&spec.resource,self.replacing.as_deref(),b,&data)
                    +if preferred {0.} else {ore::fallback_claims(s,&active,&spec.resource,b)};
                c["amount"].as_f64().unwrap_or(0.) + 1e-6 >= (booked+rate)*ore::HORIZON
            })).ok_or_else(|| MineSearchErr::new(FallbackKind::Reserve, supply_err("缺少矿簇储量账本")))?;
            if cl.is_empty(){
                return Err(MineSearchErr::new(FallbackKind::Reserve, supply_err(format!("{} {} 格内找不到满足 50 小时累计需求的{}矿簇",spec.resource,radius,if preferred {"规划"} else {"备用"}))));
            }
        }
        let can_generate = !gen_tried;
        let gen_r = (radius - 64).max(448).min(WIDE_MINE_RADIUS);
        if cl.is_empty() {
            if can_generate && self.c.ensure_chunks(near.0 - gen_r, near.1 - gen_r, near.0 + gen_r, near.1 + gen_r) > 0 {
                return self.find_mine_once_classified(spec, near, avoid, radius, true, require_full_footprint, preferred, two_rows);
            }
            return Err(MineSearchErr::new(FallbackKind::Reserve, supply_err(format!("{} 格内找不到 {} 矿", radius, spec.resource))));
        }
        let cboxes: Vec<(i64, i64, i64, i64)> = cl.iter().map(Self::box_of).collect();
        let est = self.belt_estimator(near, &cboxes)
            .map_err(|e| MineSearchErr::new(FallbackKind::Route, e))?;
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
        // (site_score, ore_reserve_under_drills, clearable_tiles_in_layout, layout, cluster_box)
        let mut best: Option<(i64, i64, i64, Layout, [i64; 4])> = None;
        // far = (demo_key, nd, score, layout, box, in_demo)
        let mut far: Option<(i64, f64, i64, Layout, [i64; 4], bool)> = None;
        let mut best_nd = f64::INFINITY;
        let margin = self.c.s_margin();
        let prefer_rich = spec.resource == "scrap" && self.research_scrap_need().is_some();
        let required_reserve = self.required_reserve_for(spec).unwrap_or(0.0);
        let shape_infos: Vec<MineShapeInfo> = shapes
            .iter()
            .map(|shp| -> Result<MineShapeInfo> {
                let drills: Vec<&Entity> = shp.entities.iter().filter(|e| e.role == "drill").collect();
                let rel_body: Vec<Tile> = drills.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                let rel_areas: Vec<Vec<Tile>> = drills.iter().map(|e| self.mining_area(e)).collect();
                let mut area_set: TS = TS::default();
                for area in &rel_areas {
                    area_set.extend(area.iter().copied());
                }
                let mut rel_area_unique: Vec<Tile> = area_set.iter().copied().collect();
                rel_area_unique.sort_unstable();
                let rel_other: Vec<Tile> = shp.entities.iter().filter(|e| e.role != "drill").flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                let mut foot_set: TS = TS::default();
                foot_set.extend(rel_body.iter().copied());
                foot_set.extend(rel_other.iter().copied());
                let mut rel_footprint_unique: Vec<Tile> = foot_set.iter().copied().collect();
                rel_footprint_unique.sort_unstable();
                let port = shp.ports.iter().find(|p| p.kind == "out").ok_or_else(|| supply_err("矿场布局缺出口"))?;
                let fport = shp.ports.iter().find(|p| p.kind == "in" && p.external);
                let rel_start = port.outside();
                let rel_f = fport.map(|f| (f.outside(), add(f.outside(), opposite(f.d), 1)));
                let (sx0, sy0, sx1, sy1) = shp.bbox();
                Ok(MineShapeInfo {
                    shp, rel_body, rel_areas, rel_area_unique, rel_footprint_unique, rel_other,
                    rel_start, rel_f, sx0, sy0, sx1, sy1,
                })
            })
            .collect::<Result<Vec<_>>>()
            .map_err(|e| MineSearchErr::new(FallbackKind::Space, e))?;
        for (c_demo, lb, (px, py), ci) in order {
            if let Some(b) = &best {
                if c_demo > 0 || (!prefer_rich && lb >= b.0) {
                    break;
                }
                // Upper bound: this cluster cannot beat best rich even if every ore tile
                // in the cluster sat under the preferred placement.
                if prefer_rich
                    && cl[ci]
                        .get("amount")
                        .and_then(as_f64)
                        .is_some_and(|amt| amt < b.1 as f64)
                {
                    continue;
                }
            }
            let (bx0, by0, bx1, by1) = cboxes[ci];
            let h = SITE_WINDOW / 2;
            let (wx0, wy0) = ((bx0 - 6).max(px - h), (by0 - 6).max(py - h));
            let (wx1, wy1) = ((bx1 + 6).min(px + h), (by1 + 6).min(py + h));
            // 资源格查询比选址窗口外扩 drill_pad，确保边界钻机的完整采矿半径都在杂矿校验覆盖内。
            let (rx0, ry0, rx1, ry1) = (wx0 - drill_pad, wy0 - drill_pad, wx1 + drill_pad, wy1 + drill_pad);
            let ore = self.resource_rows((rx0, ry0, rx1, ry1), &spec.resource)
                .map_err(|e| MineSearchErr::new(FallbackKind::Reserve, e))?;
            let amounts = if prefer_rich {
                self.ore_amounts((rx0, ry0, rx1, ry1), &spec.resource)
                    .map_err(|e| MineSearchErr::new(FallbackKind::Reserve, e))?
            } else {
                Arc::new(HashMap::new())
            };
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
            // Dense per-window maps: placement search touches these thousands of times per
            // cluster, so array indexing replaces repeated hash lookups.
            let res_w = (rx1 - rx0).max(0) as usize;
            let res_h = (ry1 - ry0).max(0) as usize;
            let mut ore_dense = vec![0u8; res_w * res_h];
            for (&(x, y), &c) in ore.iter() {
                if x >= rx0 && x < rx1 && y >= ry0 && y < ry1 {
                    ore_dense[(y - ry0) as usize * res_w + (x - rx0) as usize] = c;
                }
            }
            let mut amount_dense = vec![0i64; if prefer_rich { res_w * res_h } else { 0 }];
            if prefer_rich {
                for (&(x, y), &amount) in amounts.iter() {
                    if x >= rx0 && x < rx1 && y >= ry0 && y < ry1 {
                        amount_dense[(y - ry0) as usize * res_w + (x - rx0) as usize] = amount;
                    }
                }
            }
            let g = self.scan_grid_cached(wx0, wy0, wx1, wy1)
                .map_err(|e| MineSearchErr::new(FallbackKind::Space, e))?;
            let mut bad = self.forbidden((wx0, wy0, wx1, wy1), true, false, true)
                .map_err(|e| MineSearchErr::new(FallbackKind::Space, e))?;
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
            let res_off_x = (wx0 - rx0) as usize;
            let res_off_y = (wy0 - ry0) as usize;
            for j in 0..wh {
                for i in 0..ww {
                    let t = (wx0 + i as i64, wy0 + j as i64);
                    let rx = res_off_x + i;
                    let ry = res_off_y + j;
                    target[j * ww + i] = rx < res_w && ry < res_h && ore_dense[ry * res_w + rx] == b'O';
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
            for si in &shape_infos {
                let shp = si.shp;
                let rel_body = &si.rel_body;
                let rel_areas = &si.rel_areas;
                let rel_other = &si.rel_other;
                let rel_start = si.rel_start;
                let rel_f = si.rel_f;
                let (sx0, sy0, sx1, sy1) = (si.sx0, si.sy0, si.sx1, si.sy1);
                for oy in (wy0 - sy0)..=(wy1 - sy1) {
                    for ox in (wx0 - sx0)..=(wx1 - sx1) {
                        // A drill can collect ore within its mining radius even if some
                        // tiles under its footprint have already been mined out.
                        let mut weakest = 0i64;
                        let has_ore = if require_full_footprint {
                            rel_body.iter().all(|&(x, y)| is_target((x + ox, y + oy)))
                        } else if two_rows {
                            // At the edge of a field, one of the rows would soon run dry.
                            let tiles = |area: &Vec<Tile>| area.iter().filter(|&&(x, y)| is_target((x + ox, y + oy))).count();
                            let half = rel_areas[0].len() / 2;
                            weakest = rel_areas.iter().map(|area| tiles(area).min(half)).min().unwrap_or(0) as i64;
                            weakest * 3 >= rel_areas[0].len() as i64
                        } else {
                            rel_areas.iter().all(|area| area.iter().any(|&(x, y)| is_target((x + ox, y + oy))))
                        };
                        if !has_ore {
                            continue;
                        }
                        if si.rel_area_unique.iter().any(|&(x, y)| {
                            let (tx, ty) = (x + ox, y + oy);
                            if tx < rx0 || tx >= rx1 || ty < ry0 || ty >= ry1 {
                                return true;
                            }
                            ore_dense[(ty - ry0) as usize * res_w + (tx - rx0) as usize] == b'R'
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
                        let rich = if prefer_rich {
                            let mut total = 0i64;
                            for &(x, y) in &si.rel_area_unique {
                                let (tx, ty) = (x + ox, y + oy);
                                if tx >= rx0 && tx < rx1 && ty >= ry0 && ty < ry1 {
                                    total += amount_dense[(ty - ry0) as usize * res_w + (tx - rx0) as usize];
                                }
                            }
                            total
                        } else {
                            weakest
                        };
                        let clears = if prefer_rich {
                            si.rel_footprint_unique
                                .iter()
                                .filter(|&&(x, y)| g.at((x + ox, y + oy)) == b'T')
                                .count() as i64
                        } else {
                            0
                        };
                        let ok_safe = nd >= clear && !in_demo;
                        if ok_safe {
                            if let Some(b) = &best {
                                let better = if prefer_rich {
                                    let adequate = required_reserve <= 0.0 || rich as f64 >= required_reserve;
                                    let best_adequate = required_reserve <= 0.0 || b.1 as f64 >= required_reserve;
                                    match (adequate, best_adequate) {
                                        (true, false) => true,
                                        (false, true) => false,
                                        (true, true) => {
                                            clears < b.2
                                                || (clears == b.2
                                                    && (rich > b.1 || (rich == b.1 && score < b.0)))
                                        }
                                        (false, false) => {
                                            rich > b.1
                                                || (rich == b.1
                                                    && (clears < b.2 || (clears == b.2 && score < b.0)))
                                        }
                                    }
                                } else {
                                    rich > b.1 || (rich == b.1 && score < b.0)
                                };
                                if !better {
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
                        if !Self::has_exit_offset(st, &si.rel_footprint_unique, ox, oy, &ok_tile, (wx0, wy0, wx1, wy1)) {
                            continue;
                        }
                        if !ok_safe {
                            far = Some((if in_demo { -1 } else { 0 }, nd, score, shp.moved(ox, oy), [bx0, by0, bx1, by1], in_demo));
                            continue;
                        }
                        best = Some((score, rich, clears, shp.moved(ox, oy), [bx0, by0, bx1, by1]));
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
        if let Some((score, _rich, _clears, mut lay, bx)) = best {
            // If every currently generated candidate is behind a blocking bus/keepout
            // wall (est >= UNREACHABLE_BELT_EST), generate unexplored chunks in this
            // radius before accepting an unreachable cross-bus patch.
            if (score as f64) >= UNREACHABLE_BELT_EST
                && can_generate
                && self.c.ensure_chunks(near.0 - gen_r, near.1 - gen_r, near.0 + gen_r, near.1 + gen_r) > 0
            {
                return self.find_mine_once_classified(spec, near, avoid, radius, true, require_full_footprint, preferred, two_rows);
            }
            lay.info.insert("site_score".into(), json!(score));
            lay.info.insert("cluster_box".into(), json!(bx));
            if prefer_rich {
                lay.info.insert("clearable_tiles".into(), json!(_clears));
            }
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
        let had_far = far.is_some();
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
            return self.find_mine_once_classified(spec, near, avoid, radius, true, require_full_footprint, preferred, two_rows);
        }
        let kind = if had_far { FallbackKind::Route } else { FallbackKind::Space };
        let tr = if tried.is_empty() { "(无)".to_string() } else { format!("[{}]", tried.iter().map(|s| py_str_repr(s)).collect::<Vec<_>>().join(", ")) };
        Err(MineSearchErr::new(
            kind,
            supply_err(format!("{} 矿簇 {} 里放不下 {} 台采矿机的矿场（地形/别的矿/建筑）", spec.resource, tr, spec.drills)),
        ))
    }

    /// 出口格往外（不穿过矿场自己）至少连着 EXIT_MIN 格空地，或者能走到搜索窗口边上。
    fn has_exit_offset(
        start: Tile,
        own_rel: &[Tile],
        ox: i64,
        oy: i64,
        ok_tile: &dyn Fn(Tile) -> bool,
        window: (i64, i64, i64, i64),
    ) -> bool {
        let (wx0, wy0, wx1, wy1) = window;
        let own = |t: Tile| own_rel.iter().any(|&(x, y)| x + ox == t.0 && y + oy == t.1);
        let mut seen: Vec<Tile> = Vec::with_capacity(EXIT_MIN + 4);
        seen.push(start);
        let mut todo = vec![start];
        while let Some((x, y)) = todo.pop() {
            if seen.len() >= EXIT_MIN || !(wx0 < x && x < wx1 - 1 && wy0 < y && y < wy1 - 1) {
                return true;
            }
            for n in [(x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)] {
                if !seen.contains(&n) && !own(n) && ok_tile(n) {
                    seen.push(n);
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

    /// Belt tiers to try for a repair leg on Fulgora: the chosen belt first, then faster
    /// unlocked belt tiers (with their matching underground belts) when an oil crossing
    /// needs a longer underground span. Other planets keep exactly the chosen belt.
    fn route_belt_tiers(&self, belt: &str) -> Vec<String> {
        let mut tiers = vec![belt.to_string()];
        if crate::rules::surface_ctx::canonical_planet(&self.c.surface()) != "fulgora" {
            return tiers;
        }
        let data = self.data();
        let tech = self.c.tech();
        let Some(pos) = BELTS.iter().position(|b| *b == belt) else {
            return tiers;
        };
        for candidate in BELTS.iter().skip(pos + 1) {
            if !data.belts.contains_key(*candidate) {
                continue;
            }
            let Ok(ug) = data.underground_for(candidate) else { continue };
            if tech.recipe_enabled(candidate) && tech.recipe_enabled(&ug) {
                tiers.push((*candidate).to_string());
            }
        }
        tiers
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
        super::reserve::route(&self.c,avoid,|av, bypass| {
            let search = |water| self.route_with_ocean_inner(belt, start, d_in, goal, goal_dir,
                planned, av, wide, narrow, relax_tiles, ignore_west_keepout, allow_tiles,
                port_access, water, bypass);
            match search(allow_ocean) {
                Err(e) if bypass.is_some() && !allow_ocean && is_supply_err(&e)
                    && self.can_water_route() => search(true),
                other => other,
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn route_with_ocean_inner(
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
        bypass: Option<(i64, &[crate::core::BoxI])>,
    ) -> Result<Vec<Entity>> {
        let data = self.data();
        let mut reason = "没有可试的寻路范围".to_string();
        let boxes = self.route_boxes(start, goal);
        let distance = start.0.abs_diff(goal.0).saturating_add(start.1.abs_diff(goal.1));
        let expansion_budget = if distance > 512 || bypass.is_some() { MAX_EXPAND * 2 } else { MAX_EXPAND };
        let n = ROUTE_PADS.len();
        let mut use_: Vec<(i64, i64, i64, i64)> = Vec::new();
        if narrow {
            use_.extend(boxes.iter().take(n).copied());
        }
        if wide {
            use_.extend(boxes.iter().skip(n).copied());
        }
        if let Some((length, hit)) = bypass {
            // The successful direct pass may have been narrow-only. Its
            // failure to avoid a future district must not skip the wide pass.
            let bounds = super::reserve::bypass_bounds(start, goal, length, hit);
            if !use_.contains(&bounds) {
                use_.push(bounds);
            }
        }
        let planet = crate::rules::surface_ctx::canonical_planet(&self.c.surface());
        let is_aquilo = planet == "aquilo";
        let allow_aquilo_m = is_aquilo && self.c.tech().recipe_enabled("concrete");
        let allow_aquilo_i = allow_aquilo_m && self.c.tech().recipe_enabled("ice-platform");
        let allow_landfill = matches!(planet.as_str(), "nauvis" | "gleba")
            && self.c.tech().recipe_enabled("landfill");
        let allow_i = allow_ocean && (allow_aquilo_i || allow_landfill);
        let mut oil_shallow = 0usize;
        let mut oil_deep = 0usize;
        let mut oil_at: Option<Tile> = None;
        for &bx in &use_ {
            let expansion_budget = if bypass.is_some() {
                super::reserve::bypass_budget(bx, expansion_budget)
            } else { expansion_budget };
            let mut g = (*self.scan_grid_cached(bx.0, bx.1, bx.2, bx.3)?).clone();
            if planet == "fulgora" {
                for (idx, &cell) in g.cells.iter().enumerate() {
                    if matches!(cell, b'O' | b'D') {
                        let t = (g.x0 + (idx % g.w) as i64, g.y0 + (idx / g.w) as i64);
                        if cell == b'O' { oil_shallow += 1; } else { oil_deep += 1; }
                        if oil_at.is_none() { oil_at = Some(t); }
                    }
                }
            }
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
        let mut detail = trunc_chars(&reason, 160);
        if planet == "fulgora" && (oil_shallow > 0 || oil_deep > 0) {
            let mut kinds = Vec::new();
            if oil_shallow > 0 { kinds.push(format!("oil-ocean-shallow {oil_shallow} 格")); }
            if oil_deep > 0 { kinds.push(format!("oil-ocean-deep {oil_deep} 格")); }
            let at = oil_at.map(tile_repr).unwrap_or_else(|| "(未知)".into());
            let max_gap = data
                .underground_for(belt)
                .ok()
                .and_then(|ug| data.undergrounds.get(&ug))
                .map_or(0, |u| (u.max_distance - 1).max(0));
            detail.push_str(&format!(
                "；原因：Fulgora 油海格（{}，例 {}）的 tile collision_mask 含 water_tile（oil-ocean-shallow={{water_tile,resource}}，oil-ocean-deep 另含 rail_support），传送带、地下带端点、电线杆和地面铁轨都不能铺在油海上；地下带只能由两岸陆地端点跨过不超过 {max_gap} 格的窄缺口（{} 的 max_distance），本次油海缺口更宽或两岸电线杆无法跨接；已尝试窄口与绕行，跨过油海需要 foundation/elevated-rail/rail-support-foundations（当前不可用），因此无法跨过油海",
                kinds.join("、"), at, belt
            ));
        }
        Err(supply_err(format!("送料带 {} → {} 找不到路线：{}", tile_repr(start), tile_repr(goal), detail)))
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
        let rows = shortcut::crossing_rows(&self.c.active_district_id(), st.rows());
        let mut bus_y0 = g.north_edge(rows) - 2;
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
            let scan = self.scan_grid_cached(c - margin, top.1 - margin, c + margin + 1, exit.1 + margin + 1)?;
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

    /// Like `poles_along`, but allows specific corridor tiles through the bus keepout
    /// (used by Vulcanus detached north-buffer lava sinks). `taken` still blocks all
    /// already-used tiles and assets.
    pub(crate) fn poles_along_with_allowed(
        &self, path: &[Entity], start_poles: &[Tile], anchors: &[Tile], pole: &str,
        taken: &TS, box_pad: i64, allowed: Option<&HashSet<Tile>>,
    ) -> Result<Vec<Entity>> {
        self.poles_along_with_access_inner(path, start_poles, anchors, pole, taken, box_pad, None, None, allowed)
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
        match self.poles_along_with_access_inner(path, start_poles, anchors, pole, taken, box_pad, port_access, fillable, None) {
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
                let g = self.scan_grid_cached(b.0, b.1, b.2, b.3)?;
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
                    None,
                )
            }
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn poles_along_with_access_inner(
        &self, path: &[Entity], start_poles: &[Tile], anchors: &[Tile], pole: &str, taken: &TS,
        box_pad: i64, port_access: Option<&TS>, fillable: Option<&TS>, allowed: Option<&HashSet<Tile>>,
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
            let g = self.scan_grid_cached(b.0, b.1, b.2, b.3)?;
            let mut blk = g.blocked_tiles(self.c.s_margin(), fillable);
            // Small poles adjacent to a cliff/X tile are rejected by the real
            // check_placement collision check even when the tile itself is free.
            for j in 0..g.h {
                for i in 0..g.w {
                    if g.cells[j * g.w + i] == b'X' {
                        let x = g.x0 + i as i64;
                        let y = g.y0 + j as i64;
                        for dx in -1..=1 {
                            for dy in -1..=1 {
                                blk.insert((x + dx, y + dy));
                            }
                        }
                    }
                }
            }
            let mut forbidden = self.forbidden_with_access(b, true, false, true, eff_access)?;
            if let Some(at) = allowed {
                forbidden.retain(|t| !at.contains(t));
            }
            blk.extend(forbidden);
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
    fn plan_tap(&self, item: &str, need: f64, goal: Tile, gdir: i64, planned: &[Entity], taken: &TS, belt: &str, pole: &str, inserter: &str, anchors: &[Tile], port_access: Option<&TS>, field: Option<crate::core::BoxI>) -> Result<Option<TapPlan>> {
        let data = self.data();
        let cap = self.tap_cap(inserter);
        if need <= 0.0 || need > cap {
            return Ok(None);
        }
        let mut sources: Vec<(i64, (String, String), Tile)> = Vec::new();
        for (rid, rec) in &self.recs {
            let Some(f) = rec.feeds.get(item) else { continue };
            if let Some(b) = field {
                let same = ore::current(&rec.mines,item).and_then(|m|ore::Source::mine(m,f.load))
                    .is_some_and(|q|q.matches(b,16,64.));
                if !same || f.load + need > data.belts[belt].items_per_s + 1e-9 { continue; }
            }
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
        let g = self.scan_grid_cached(bx.0, bx.1, bx.2, bx.3)?;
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
        self.with_pole_site(name, old, |s| {
            pick_pole_spot(old, s.supply, s.wire, &s.neighbours, &s.consumers, &s.others, blocked, s.free, POLE_MOVE_RADIUS)
        })
    }

    /// Two poles that take over from `old` where no single tile can. `moved` maps poles
    /// that the same change takes away to what replaces them.
    pub(crate) fn pole_pair(&self, name: &str, old: Tile, blocked: &HashSet<Tile>, moved: &HashMap<Tile, Vec<Tile>>) -> Result<Option<(Tile, Tile)>> {
        self.with_pole_site(name, old, |s| {
            s.neighbours = follow_moves(&s.neighbours, moved);
            s.others = follow_moves(&s.others, moved);
            pick_pole_pair(old, s.supply, s.wire, &s.neighbours, &s.consumers, &s.others, blocked, s.free, POLE_MOVE_RADIUS)
        })
    }

    fn with_pole_site<T>(&self, name: &str, old: Tile, pick: impl FnOnce(&mut PoleSite) -> Option<T>) -> Result<Option<T>> {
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
        let g = self.scan_grid_cached(old.0 - r - 1, old.1 - r - 1, old.0 + r + 2, old.1 + r + 2)?;
        Ok(pick(&mut PoleSite { supply: spec.supply_distance, wire: reach, neighbours, consumers, others, free: &|t| is_free_ch(g.at(t)) }))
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
        let mut allow_split = trunk::enabled(opt.share, mode, &self.c.surface());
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
            let mut branches = Vec::new();
            let mut branch_ranges = Vec::new();
            let plan_res: Result<()> = (|| {
                for (item, goal, gdir, r) in &legs {
                    let mut taken: TS = planned.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                    taken.extend(avoid.iter().copied());
                    taken.extend(leg_goals.iter().copied().filter(|g| g != goal));
                    let solid = ore::SOLIDS.contains(&item.as_str());
                    let shared = allow_split && solid;
                    let mut candidate = None;
                    let mut tap = None;
                    let mut bound = i64::MAX;
                    if shared {
                        for field in self.tap_fields(item, *r, *goal)? {
                            if let Some(b) = self.branch(item, *r, field, *goal, *gdir, &planned, &taken,
                                belt, opt.port_access.as_ref(), bound)? {
                                bound = super::reserve::span(&b.path);
                                candidate = Some(b);
                                tap = None;
                            }
                            if is_fuel(item) {
                                if let Some(a) = self.plan_tap(item, *r, *goal, *gdir, &planned, &taken, belt, pole,
                                    &opt.inserter, anchors, opt.port_access.as_ref(), Some(field))?
                                    .filter(|a|super::reserve::span(&a.path)<=bound) {
                                    bound = super::reserve::span(&a.path);
                                    tap = Some(a);
                                    candidate = None;
                                }
                            }
                        }
                    } else if opt.share && is_fuel(item) {
                        if self.planned_sources.contains_key(item) {
                            for field in self.tap_fields(item, *r, *goal)? {
                                tap = self.plan_tap(item, *r, *goal, *gdir, &planned, &taken, belt, pole,
                                    &opt.inserter, anchors, opt.port_access.as_ref(), Some(field))?;
                                if tap.is_some() { break; }
                            }
                        } else {
                            tap = self.plan_tap(item, *r, *goal, *gdir, &planned, &taken, belt, pole,
                                &opt.inserter, anchors, opt.port_access.as_ref(), None)?;
                        }
                    }
                    let throughput=data.belts[belt].items_per_s;
                    let comparing = candidate.is_some() || tap.is_some();
                    let extra_r = if opt.tappable && (is_fuel(item) || solid) {
                        let spare=opt.reserve.get(item).copied().unwrap_or(0.).min((throughput-r).max(0.));
                        self.planned_sources.get(item).map_or(spare,|q|spare.min((q.rate-r).max(0.)))
                    } else { 0.0 };
                    let use_drill = self.drill_for(item, &opt.drill);
                    let mut n = self.drills_for(item, r + extra_r, &use_drill)?;
                    let spec = MineSpec {
                        resource: item.clone(),
                        drills: n,
                        drill: use_drill.clone(),
                        belt: belt.into(),
                        pole: pole.into(),
                        target_rate: Some((r + extra_r).max(0.0)),
                    };
                    let lower = if shared && comparing {
                        self.direct_lower_bound(&spec, *goal)?
                    } else { 0 };
                    // Search for new drills only after testing the live trunk.
                    // If the lower bound cannot settle the comparison, route
                    // a direct leg for this inlet alone. A failed comparison
                    // never invalidates a usable existing root.
                    let mut route_errs = Vec::new();
                    let mut direct_leg = || -> Result<_> {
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
                            match self.new_mine_leg(belt, port.outside(), port.d, *goal, *gdir, &here, &taken2, opt.port_access.as_ref()) {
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
                                    route_errs.push(ex.to_string());
                                    rejected_route = Some(ex.to_string());
                                }
                            }
                        }
                        Ok(chosen.unwrap())
                    };
                    let mut direct_error = None;
                    let chosen = if comparing && (!shared || bound < lower) {
                        None
                    } else {
                        match direct_leg() {
                            Ok(site) => Some(site),
                            Err(e) if comparing && is_supply_err(&e) => {
                                direct_error = Some(e.to_string());
                                None
                            }
                            Err(e) => return Err(e),
                        }
                    };
                    let direct = chosen.as_ref().map(|(_, path, _, _)| super::reserve::span(path));
                    if direct.is_none_or(|n| bound < n) {
                        if let Some(b) = candidate {
                            let src = (b.root.clone(), item.clone());
                            feeds.insert(item.clone(), Feed { tiles: Self::feed_tiles(&b.path), cap:b.capacity,
                                load:*r, parent: Some(src.clone()), tappable:false });
                            mines.push(json!({"item":item,"tap":b.root,"at":b.old.tile(),"gate":b.outlet,
                                "splitter":[b.splitter.x,b.splitter.y,b.splitter.d],"belts":b.path.len(),
                                "direct_span":direct,"direct_lower_bound":lower,"direct_error":direct_error,
                                "branch_span":bound,"poles":0}));
                            taps.push((src,*r));
                            let start = planned.len();
                            planned.push(b.splitter.clone());
                            planned.extend(b.path.iter().cloned());
                            branch_ranges.push(start..planned.len());
                            branches.push(b);
                            continue;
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
                    }
                    let (mine, path, fport, f_keep) = chosen.unwrap();
                    let lasting_field = if info_b(&mine.info, "short_lived") {
                        let required = info_f(&mine.info, "required_reserve")
                            .max(self.required_reserve_for(&spec).unwrap_or(0.0));
                        Some(self.lasting_field_info(&item, *goal, required, &route_errs))
                    } else {
                        None
                    };
                    if let Some((_, Some(field))) = &lasting_field {
                        let reserve = info_f(&mine.info, "reserve");
                        if opt.lasting && reserve < info_f(&mine.info, "required_reserve") {
                            return Err(supply_err(format!(
                                "{SHORT_FIELD}（{item} 约 {reserve:.0} 件）；持久矿场约 {} 件",
                                field["amount"]
                            )));
                        }
                    }
                    let port = mine.ports.iter().find(|p| p.kind == "out").cloned().unwrap();
                    planned.extend(mine.entities.iter().cloned());
                    planned.extend(path.iter().cloned());
                    if info_i(&mine.info, "drills") < n {
                        short.insert(item.clone(), r + extra_r - info_f(&mine.info, "rate"));
                        n = info_i(&mine.info, "drills");
                    }
                    let mut fb: Vec<Entity> = mine.entities.iter().filter(|e| e.role == "mine").cloned().collect();
                    fb.extend(path.iter().cloned());
                    feeds.insert(item.clone(), Feed { tiles: Self::feed_tiles(&fb), cap: info_f(&mine.info, "rate").min(throughput), load: *r, parent: None, tappable: opt.tappable });
                    let mut rec_m = json!({"item": item, "drills": n, "at": [port.outside().0, port.outside().1], "rate": py_round(info_f(&mine.info, "rate"), 3),
                                           "belts": path.iter().filter(|e| is_belt(&e.name) || is_ug(&e.name)).count(), "nest": mine.info.get("nest_dist").cloned().unwrap_or(Value::Null)});
                    if let Some(obj) = rec_m.as_object_mut() {
                        add_mine_life_fields(obj, &mine);
                        if let Some((note, nearest)) = &lasting_field {
                            obj.insert("lasting_field_error".into(), json!(note));
                            obj.insert("warning".into(), json!(note));
                            if let Some(field) = nearest {
                                obj.insert("nearest_lasting_field".into(), field.clone());
                            }
                            obj.insert("nearest_reachable_lasting_field".into(), Value::Null);
                        }
                    }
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
                if !branches.is_empty() && is_supply_err(&ex) {
                    allow_split=false;
                    progress=true;
                    continue;
                }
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
            let mut removals = remove_boxes.clone();
            removals.extend(branches.iter().map(trunk::Branch::removal));
            let specs = self.c.to_specs(&planned);
            let mut args = json!({"entities": specs, "mode": mode, "surface": self.c.surface()});
            if !removals.is_empty() {
                args["remove_ai"] = json!(removals);
            }
            if !branch_ranges.is_empty() {
                args["report_exists"] = json!(true);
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
            if trunk::obstructed(&pre, &branch_ranges) {
                allow_split = false;
                progress = true;
                continue;
            }
            if conflicts.is_empty() && pf == 0 {
                let mut bargs = json!({"entities": specs, "mode": mode, "label": format!("supply:{}", sid), "atomic": true, "surface": self.c.surface()});
                if !removals.is_empty() {
                    bargs["remove_ai"] = json!(removals);
                }
                let sub = self.c.bridge().call("build", bargs)?;
                if !sub.get("accepted").map(truthy).unwrap_or(false) {
                    return Ok(json!({"ok": false, "id": sid, "reason": format!("游戏拒绝施工：{}", sub.get("reason").map(py_repr).unwrap_or_else(|| "None".into()))}));
                }
                let cap = host_capability(&self.c, Some(mode), None);
                let job = sub.get("job").and_then(as_i64);
                if !cap.requires_walkable_corridor {
                    if let Some(j) = job {
                        let outcome = self.c.wait_job(j, 30.0)?;
                        if !branches.is_empty() && outcome["state"]!="done" {
                            return Err(supply_err(format!("{sid} 分流器施工未完成 {:?}",outcome["state"])));
                        }
                    }
                }
                for (it, mn) in &leg_mines {
                    self.note_nest(it, mn);
                }
                planned.retain(|e|e.role!="trunk-splitter");
                for branch in &branches {
                    branch.install(self.recs.get_mut(&branch.root).unwrap());
                }
                let trunk_changes=branches.iter().map(|b|{
                    let trunk=self.recs[&b.root].entities.iter().filter(|e|is_belt(&e.name)||is_ug(&e.name)||is_splitter(&e.name)).cloned().collect();
                    (b.root.clone(),b.old.clone(),b.splitter.clone(),trunk)
                }).collect();
                self.recs.insert(sid.into(), SupplyRec { id: sid.into(), items: items.to_vec(), target, d, entities: planned.clone(), job, mines: mines.clone(), feeds, fluid: None });
                for (key, r) in &taps {
                    self.add_load(key, *r);
                }
                let cor_ents: Vec<Entity> = planned.iter().filter(|e| is_belt(&e.name) || is_ug(&e.name)).cloned().collect();
                let mut ddu = IndexMap::new();
                self.stage_records(&mut ddu)?;
                self.c.commit_logistics_artifacts(CommitArgs {
                    description: format!("mining_supply:{}", sid),
                    trunk_changes,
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
                let lightning = self.shield_lightning_tiles(&planned, mode);
                let kw: f64 = planned.iter().map(|e| if e.name == BIG_DRILL { BIG_DRILL_KW } else { drill_kw(&e.name) }).sum();
                let mut fluid_ports: Vec<Json> = mines.iter().filter_map(|m| m.get("fluid_port").filter(|v| v.is_object()).cloned()).collect();
                let missing = sub.get("missing").filter(|v| truthy(v)).cloned().unwrap_or(Value::Null);
                let mut out = json!({"ok": true, "id": sid, "job": sub.get("job").cloned().unwrap_or(Value::Null), "entities": planned.len(), "mines": mines,
                                     "poles": power_poles.len() + tap_poles.len(), "power_kw": kw, "missing": missing});
                if let Some(report) = &lightning {
                    Self::attach_lightning_report(&mut out, report);
                }
                self.clear_caches();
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
                if let Some(rows) = out.get("mines").and_then(Value::as_array) {
                    let short_rows: Vec<Json> = rows.iter().filter(|m| m["short_lived"] == true).cloned().collect();
                    if !short_rows.is_empty() {
                        out["short_lived"] = json!(true);
                        if let Some(first) = short_rows.first() {
                            for key in [
                                "lasting_field_error",
                                "nearest_lasting_field",
                                "nearest_reachable_lasting_field",
                                "warning",
                            ] {
                                if let Some(value) = first.get(key) {
                                    out[key] = value.clone();
                                }
                            }
                        }
                        out["short_lived_mines"] = json!(short_rows);
                        if out.get("warning").is_none() {
                            out["warning"] = json!("新矿场储量或出矿速率不足以持续满足需求（short_lived）");
                        }
                    }
                }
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
            let r = self.extend_inner(sid, item, anchors, mode, belt, pole, drill, Some(need), 3, 6, true, true, false)?;
            if !r.get("ok").map(truthy).unwrap_or(false) {
                warns.push(format!("{} 主矿场放不下全部采矿机，补开矿场失败（还差 {:.2}/s）：{}", item, need, r.get("reason").map(|v| if v.is_string() { as_str_lossy(v) } else { py_repr(v) }).unwrap_or_else(|| "None".into())));
                exhausted = false;
                break;
            }
            need -= r.get("rate").and_then(as_f64).unwrap_or(0.0);
            let mut mrec = json!({"item": item, "drills": r["drills"], "rate": r["rate"], "joins": r["joins"], "extends": true});
            for key in [
                "short_lived",
                "reserve",
                "required_reserve",
                "needed_rate",
                "rate_shortfall",
                "lifetime_ticks",
                "full_rate_ticks",
                "required_ticks",
                "lasting_field_error",
                "nearest_lasting_field",
                "warning",
            ] {
                if let Some(value) = r.get(key) {
                    mrec[key] = value.clone();
                }
            }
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
        // One line can draw on fields hundreds of tiles apart, and the game answers at most
        // 256 x 256 tiles per request: look only at the squares that hold mining area.
        let mut squares: HashMap<Tile, (i64, i64, i64, i64)> = HashMap::new();
        let (x0, y0) = (area.iter().map(|t| t.0).min().unwrap(), area.iter().map(|t| t.1).min().unwrap());
        for &(x, y) in &area {
            let b = squares.entry(((x - x0) / GRID_CHUNK, (y - y0) / GRID_CHUNK)).or_insert((x, y, x + 1, y + 1));
            *b = (b.0.min(x), b.1.min(y), b.2.max(x + 1), b.3.max(y + 1));
        }
        let mut left = 0;
        for b in squares.into_values() {
            let rows = self.resource_rows(b, item)?;
            left += area.iter().filter(|t| b.0 <= t.0 && t.0 < b.2 && b.1 <= t.1 && t.1 < b.3)
                .filter(|t| rows.get(t) == Some(&b'O')).count() as i64;
        }
        Ok(left)
    }

    /// 一次 RCON 同时核对采矿区的目标矿储量与异种固体矿污染格（防混矿）。
    fn ore_amount_and_purity(&self, drills: &[Entity], item: &str) -> Result<(HashMap<Tile, i64>, Vec<Tile>)> {
        let area: HashSet<Tile> = drills.iter().flat_map(|e| self.mining_area(e)).collect();
        if area.is_empty() {
            return Ok((HashMap::new(), Vec::new()));
        }
        let (x0, x1) = (area.iter().map(|t| t.0).min().unwrap(), area.iter().map(|t| t.0).max().unwrap());
        let (y0, y1) = (area.iter().map(|t| t.1).min().unwrap(), area.iter().map(|t| t.1).max().unwrap());
        let r = self.c.bridge().call("resource_entities", json!({"area": [[x0, y0], [x1 + 1, y1 + 1]], "limit": 2000, "surface": self.c.surface()}))?;
        let data = self.data();
        Ok(inspect_mining_area_purity(lua_list(r.get("entities").unwrap_or(&Value::Null)), &area, item, &data))
    }

    /// (rate per second, hours of ore left) of each drill; None for a drill without a known rate.
    fn drill_lives(&self, drills: &[Entity], item: &str, ore: &HashMap<Tile, i64>) -> Option<Vec<(f64, f64)>> {
        let areas: Vec<Vec<Tile>> = drills.iter().map(|e| self.mining_area(e)).collect();
        drills.iter().zip(drill_reserves(&areas, ore)).map(|(drill, reserve)| {
            let rate = self.drill_rate(item, &drill.name).ok().filter(|r| *r > 0.0)?;
            Some((rate, reserve / rate / 3600.0))
        }).collect()
    }

    /// Ore amount of every `item` tile these drills can reach. Asked square by square: one
    /// line can draw on fields far apart, and the game cuts an answer off at 2000 tiles.
    fn ore_under(&self, areas: &[Vec<Tile>], item: &str) -> Result<HashMap<Tile, i64>> {
        let area: HashSet<Tile> = areas.iter().flatten().copied().collect();
        let mut squares: std::collections::BTreeMap<Tile, (i64, i64, i64, i64)> = Default::default();
        let x0 = area.iter().map(|t| t.0).min().unwrap_or(0);
        let y0 = area.iter().map(|t| t.1).min().unwrap_or(0);
        for &(x, y) in &area {
            let b = squares.entry(((x - x0) / ORE_SQUARE, (y - y0) / ORE_SQUARE)).or_insert((x, y, x + 1, y + 1));
            *b = (b.0.min(x), b.1.min(y), b.2.max(x + 1), b.3.max(y + 1));
        }
        let mut out = HashMap::new();
        for (x0, y0, x1, y1) in squares.into_values() {
            let r = self.c.bridge().call("resource_entities", json!({"area": [[x0, y0], [x1, y1]], "name": item, "limit": 2000, "surface": self.c.surface()}))?;
            for e in lua_list(r.get("entities").unwrap_or(&Value::Null)) {
                let (Some(x), Some(y)) = (e.get("x").and_then(as_f64), e.get("y").and_then(as_f64)) else { continue };
                let t = (x.floor() as i64, y.floor() as i64);
                if area.contains(&t) {
                    out.entry(t).or_insert_with(|| e.get("amount").filter(|v| truthy(v)).and_then(as_i64).unwrap_or(0));
                }
            }
        }
        Ok(out)
    }

    fn drill_power_rows(&self, drills: &[Entity]) -> Option<Vec<Json>> {
        let wanted: Vec<Json> = drills
            .iter()
            .map(|e| {
                let (x, y) = e.center();
                json!({"name": e.name, "x": x, "y": y})
            })
            .collect();
        let surface = self.c.surface();
        let mut rows = Vec::with_capacity(drills.len());
        for chunk in wanted.chunks(128) {
            let reply = self
                .c
                .bridge()
                .call("mine_power_status", json!({"surface": surface, "drills": chunk}))
                .ok()?;
            if reply.get("surface").and_then(Value::as_str) != Some(surface.as_str()) {
                return None;
            }
            let got = reply.get("rows").and_then(Value::as_array)?;
            if got.len() != chunk.len() {
                return None;
            }
            rows.extend(got.iter().cloned());
        }
        Some(rows)
    }

    fn main_network_id(&self) -> Option<i64> {
        let view = self
            .c
            .bridge()
            .call("pole_networks", json!({"surface": self.c.surface()}))
            .ok()?;
        let nets = view.get("networks").and_then(Value::as_array)?;
        let bus = self.c.bus_poles(None);
        if !bus.is_empty() {
            for net in nets {
                let Some(id) = net.get("id").and_then(as_i64) else { continue };
                let Some(poles) = net.get("poles").and_then(Value::as_array) else { continue };
                for p in poles {
                    let (Some(px), Some(py)) = (p.get(0).and_then(as_f64), p.get(1).and_then(as_f64)) else { continue };
                    let (tx, ty) = (px.floor() as i64, py.floor() as i64);
                    if bus.iter().any(|t| (t.0 - tx).abs() <= 1 && (t.1 - ty).abs() <= 1) {
                        return Some(id);
                    }
                }
            }
        }
        nets.iter()
            .filter_map(|n| Some((n.get("id")?.as_i64()?, n.get("poles")?.as_array()?.len())))
            .max_by_key(|(_, count)| *count)
            .map(|(id, _)| id)
    }

    /// Mine-line health rows: `(low, short_lived)`. `low` keeps the legacy rule
    /// (remaining life < LOW_LIFE_H) and adds lines whose drills run dry one by one, with the
    /// `top_up_rate` that restores them; `short_lived` reports reserve below the required
    /// lifetime (remaining research scrap for scrap), load > cap, or an isolated network.
    pub fn running_life_reports(&self) -> Result<(Vec<Json>, Vec<Json>)> {
        let mut lows = Vec::new();
        let mut shorts = Vec::new();
        for (sid, rec) in &self.recs {
            if rec.fluid.is_some() {
                continue;
            }
            let mut per_drills: IndexMap<String, Vec<Entity>> = IndexMap::new();
            for (item, drills) in Self::legs(rec) {
                per_drills.entry(item).or_default().extend(drills);
            }
            for (item, drills) in per_drills {
                let Some(feed) = rec.feeds.get(&item) else { continue };
                let power_rows = self.drill_power_rows(&drills);
                let main_net = if power_rows.is_some() { self.main_network_id() } else { None };
                let mut reserve_drills = Vec::new();
                let mut missing_drills = 0i64;
                let mut isolated_drills = 0i64;
                let mut low_power_drills = 0i64;
                let mut unpowered_drills = 0i64;
                match power_rows {
                    Some(rows) => {
                        for (drill, row) in drills.iter().zip(rows.iter()) {
                            let status = row.get("status").and_then(Value::as_str).unwrap_or("unknown");
                            let raw = row.get("raw_status").and_then(Value::as_str).unwrap_or(status);
                            let network = row.get("network").and_then(as_i64);
                            match status {
                                "powered" | "burner" => reserve_drills.push(drill.clone()),
                                "missing" | "foreign" => missing_drills += 1,
                                _ => {
                                    unpowered_drills += 1;
                                    if raw == "low_power" {
                                        low_power_drills += 1;
                                    }
                                    let on_main = network.is_some() && main_net.is_none_or(|m| network == Some(m));
                                    if on_main {
                                        reserve_drills.push(drill.clone());
                                    } else {
                                        isolated_drills += 1;
                                    }
                                }
                            }
                        }
                    }
                    None => reserve_drills = drills.clone(),
                }
                let areas: Vec<Vec<Tile>> = reserve_drills.iter().map(|e| self.mining_area(e)).collect();
                let ore = self.ore_under(&areas, &item)?;
                let left: i64 = ore.values().sum();
                let power_issue = isolated_drills > 0;
                if feed.parent.is_some() || (left <= 0 && !power_issue && missing_drills == 0) {
                    continue;
                }
                let use_ = if feed.cap > 0.0 { feed.load.min(feed.cap) } else { feed.load };
                if use_ <= 0.0 {
                    continue;
                }
                let needed_rate = feed.load.max(0.0);
                let required_reserve = self.required_reserve_for_rate(&item, needed_rate);
                let rate_shortfall = (needed_rate - use_).max(0.0);
                let lifetime_ticks = (left as f64 / use_ * 60.0).floor() as i64;
                let required_ticks = if needed_rate > 0.0 {
                    (required_reserve / needed_rate * 60.0).ceil() as i64
                } else {
                    0
                };
                let short_by_reserve = left as f64 + 1e-6 < required_reserve;
                let short_by_rate = rate_shortfall > 1e-6;
                let short_lived = short_by_reserve || short_by_rate || power_issue;
                let hours = left as f64 / use_ / 3600.0;
                let legacy_low = hours < LOW_LIFE_H;
                // The ore of a field is no use to a drill that cannot reach it: edge drills
                // stop hours before the field is empty, and the line slowly loses rate.
                let research_scrap = item == "scrap" && self.research_scrap_need().is_some();
                let fade = if legacy_low || power_issue || research_scrap {
                    None
                } else {
                    self.drill_lives(&reserve_drills, &item, &ore).and_then(|lives| fading(&lives, needed_rate))
                };
                if !legacy_low && !short_lived && fade.is_none() {
                    continue;
                }
                let mut row = json!({
                    "id": sid,
                    "item": item,
                    "left": left,
                    "rate": py_round(use_, 4),
                    "needed_rate": py_round(needed_rate, 4),
                    "rate_shortfall": py_round(rate_shortfall, 4),
                    "hours": py_round(hours, 2),
                    "reserve": left,
                    "required_reserve": py_round(required_reserve, 3),
                    "lifetime_ticks": lifetime_ticks,
                    "required_ticks": required_ticks,
                    "short_lived": short_lived,
                    "unpowered_drills": unpowered_drills,
                    "isolated_drills": isolated_drills,
                    "low_power_drills": low_power_drills,
                    "missing_drills": missing_drills,
                    "power_state": if power_issue { "isolated" } else if low_power_drills > 0 { "low_power" } else { "ready" },
                });
                if short_lived {
                    row["short_lived_reason"] = json!(match (short_by_reserve, short_by_rate, power_issue) {
                        (true, true, true) => "reserve_and_rate_and_power",
                        (true, false, true) => "reserve_and_power",
                        (false, true, true) => "rate_and_power",
                        (false, false, true) => "power",
                        (true, true, false) => "reserve_and_rate",
                        (true, false, false) => "reserve",
                        _ => "rate",
                    });
                }
                if let Some(f) = &fade {
                    row["drills"] = json!(areas.len());
                    row["dry_drills"] = json!(f.dry);
                    row["fading_drills"] = json!(f.fading);
                    row["live_rate"] = json!(py_round(f.live_rate, 4));
                    row["top_up_rate"] = json!(py_round(f.top_up, 4));
                }
                if legacy_low || fade.is_some() {
                    lows.push(row.clone());
                }
                if short_lived {
                    shorts.push(row);
                }
            }
        }
        Ok((lows, shorts))
    }

    /// 自己开矿的送料线：剩下的储量按当前负荷不够挖 LOW_LIFE_H 小时（旧的修复触发规则）。
    pub fn running_low(&self) -> Result<Vec<Json>> {
        Ok(self.running_life_reports()?.0)
    }

    /// Separate report list for short-lived lines (reserve below required lifetime or load > cap).
    pub fn running_short_lived(&self) -> Result<Vec<Json>> {
        Ok(self.running_life_reports()?.1)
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

    /// Capacity of a line as its drills stand now; returns the value it replaces.
    pub(crate) fn set_feed_cap(&mut self, sid: &str, item: &str, cap: f64) -> Option<f64> {
        let feed = self.recs.get_mut(sid)?.feeds.get_mut(item)?;
        Some(std::mem::replace(&mut feed.cap, cap))
    }

    /// 新矿场的带子能并进旧送料腿的位置：(新带最后一节的格子, 它的朝向)。
    fn join_goals(&self, rec: &SupplyRec, item: &str) -> Vec<(Tile, i64)> {
        let taken: HashSet<Tile> = self.built_entities().iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        join_goals_for_record(rec, item, &taken)
    }

    /// sid 这条送料线的 item 矿挖空了：就近新开一处同种矿，送料带并进原来那条送料腿；
    /// 若旧送料腿被地形/建筑围死无法回接，自动尝试末端旁路补矿 fallback。
    pub fn extend(&mut self, sid: &str, item: &str, anchors: &[Tile], mode: &str, belt: &str, pole: &str, drill: &str, rate: Option<f64>, attempts: usize, goal_tries: usize, add_: bool) -> Result<Json> {
        self.extend_inner(sid, item, anchors, mode, belt, pole, drill, rate, attempts, goal_tries, add_, false, false)
    }

    /// Probe whether an extension site can be selected and routed without building/committing.
    /// Failed or exhausted site searches are memoized for the same world/field/need so the
    /// next periodic check does not repeat a multi-minute scan.
    pub(crate) fn probe_extend(&mut self, sid: &str, item: &str, anchors: &[Tile], mode: &str, belt: &str, pole: &str, drill: &str, rate: Option<f64>, attempts: usize, goal_tries: usize, add_: bool) -> Result<Json> {
        let Some((target, feed_load, entities_len, mines_len)) = self.recs.get(sid).map(|r| {
            (
                r.target,
                r.feeds.get(item).map(|f| f.load),
                r.entities.len(),
                r.mines.len(),
            )
        }) else {
            return self.extend_inner(sid, item, anchors, mode, belt, pole, drill, rate, attempts, goal_tries, add_, false, true);
        };
        let Some(feed_load) = feed_load else {
            return self.extend_inner(sid, item, anchors, mode, belt, pole, drill, rate, attempts, goal_tries, add_, false, true);
        };
        let need = trunk::repair_rate(feed_load,rate,add_);
        let required = self.required_reserve_for_rate(item, need);
        let root = self.c.store.as_ref().map(|s| s.state_root.to_string_lossy().to_string()).unwrap_or_default();
        let key = format!(
            "{root}|{}|{sid}|{item}|{:?}",
            self.c.surface(),
            (target, need.to_bits(), mode, belt, pole, drill, add_, attempts, goal_tries, entities_len, mines_len)
        );
        {
            let mut cache = probe_failures().lock().unwrap();
            if let Some(hit) = cache.get(&key) {
                let fresh = hit.at.elapsed().as_secs_f64() <= PROBE_FAIL_TTL_S;
                let still_short = required + 1e-6 >= hit.best_reserve;
                if fresh && still_short && hit.target == target && hit.entities_len == entities_len && hit.mines_len == mines_len && hit.need_bits == need.to_bits() {
                    return Ok(hit.out.clone());
                }
                if !fresh || !still_short || hit.entities_len != entities_len || hit.mines_len != mines_len || hit.need_bits != need.to_bits() {
                    cache.remove(&key);
                }
            }
        }
        let out = self.extend_inner(sid, item, anchors, mode, belt, pole, drill, rate, attempts, goal_tries, add_, false, true)?;
        let failed_or_exhausted = out.get("ok").and_then(Value::as_bool) != Some(true)
            || out.get("short_lived").and_then(Value::as_bool) == Some(true);
        if failed_or_exhausted {
            let best_reserve = if out.get("ok").and_then(Value::as_bool) == Some(true) {
                out.get("reserve").and_then(as_f64).unwrap_or(0.0)
            } else {
                0.0
            };
            probe_failures().lock().unwrap().insert(
                key,
                CachedProbe {
                    out: out.clone(),
                    best_reserve,
                    target,
                    entities_len,
                    mines_len,
                    need_bits: need.to_bits(),
                    at: Instant::now(),
                },
            );
        }
        Ok(out)
    }

    fn extend_inner(&mut self, sid: &str, item: &str, anchors: &[Tile], mode: &str, belt: &str, pole: &str, drill: &str, rate: Option<f64>, attempts: usize, goal_tries: usize, add_: bool, supplemental: bool, dry_run: bool) -> Result<Json> {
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
            sid, item, &rec, &feed, anchors, mode, belt, pole, drill, rate, attempts, goal_tries, add_, supplemental, false, dry_run,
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
            sid, item, &rec, &feed, anchors, mode, belt, pole, drill, rate, attempts, goal_tries, add_, supplemental, true, dry_run,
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
        dry_run: bool,
    ) -> Result<Json> {
        let prev_relax = self.relax_east_bus_reserve;
        let prev_skip = self.skip_full_footprint_first;
        self.relax_east_bus_reserve = fallback_relaxed;
        self.skip_full_footprint_first = fallback_relaxed;
        let res = self.extend_inner_pass_body(
            sid, item, rec, feed, anchors, mode, belt, pole, drill, rate, attempts, goal_tries, add_, supplemental, fallback_relaxed, dry_run,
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
        dry_run: bool,
    ) -> Result<Json> {
        use std::cell::Cell;
        let t_start = Instant::now();
        let site_ns = Cell::new(0u64);
        let route_ns = Cell::new(0u64);
        let check_ns = Cell::new(0u64);
        let build_ns = Cell::new(0u64);
        let shield_ns = Cell::new(0u64);
        let data = self.data();
        let need = trunk::repair_rate(feed.load,rate,add_);
        let use_drill = self.drill_for(item, drill);
        let n = self.drills_for(item, need, &use_drill)?;
        let spec = MineSpec {
            resource: item.into(),
            drills: n,
            drill: use_drill,
            belt: belt.into(),
            pole: pole.into(),
            target_rate: Some(need.max(0.0)),
        };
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
        let up = trunk::upstream(&self.recs,rec,item);
        let root = up.as_ref().map_or(rec, |(r,_)|r);
        let mut joins = self.join_goals(root, item);
        if let Some((_,Some(g))) = &up {
            if !self.built_entities().iter().any(|e|e.tiles().any(|t|t==g.0)) {joins.insert(0,*g);}
        }
        let goals = filter_goals(joins)?;
        let taken_built: HashSet<Tile> = self.built_entities().iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        let bypass_goals: Vec<(Tile, i64)> = filter_goals(if up.is_none(){bypass_join_goals(rec, item, &taken_built)}else{vec![]})?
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
        let probe_key = ProbeKey {
            sid: sid.to_string(),
            item: item.to_string(),
            need_bits: need.to_bits(),
            rate_bits: rate.map(f64::to_bits).unwrap_or(0),
            add_,
            attempts,
            goal_tries,
            mode: mode.to_string(),
            belt: belt.to_string(),
            pole: pole.to_string(),
            drill: drill.to_string(),
        };
        let mut cached_plan = if dry_run {
            None
        } else {
            let mut pending = self.pending_probe.lock().unwrap();
            if pending.as_ref().is_some_and(|p| p.key == probe_key) {
                pending.take()
            } else {
                None
            }
        };
        let mut avoid: TS = TS::default();
        let mut last_err = String::new();
        for attempt in 0..attempts {
            let mut tried: TS = TS::default();
            let mut errs: Vec<String> = Vec::new();
            let cached_this = if attempt == 0 { cached_plan.take() } else { None };
            if let Some(cp) = &cached_this {
                errs = cp.errs.clone();
            }
            let res: Result<(Layout, Tile, Vec<Entity>, Option<crate::geometry::templates::base::Port>, Vec<Entity>, Tile, bool, String)> = if let Some(cp) = cached_this {
                Ok((cp.mine, cp.goal, cp.path, cp.fport, cp.planned, cp.st, cp.used_bypass, cp.used_belt))
            } else { (|| {
                let own: TS = self.built_entities().iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                let mut chosen: Option<(Layout, Tile, Vec<Entity>, Option<crate::geometry::templates::base::Port>, HashSet<Tile>, bool, String)> = None;
                let max_sites = if crate::rules::surface_ctx::canonical_planet(&self.c.surface()) == "fulgora" {
                    FULGORA_SCAN_CLUSTERS
                } else {
                    MINE_SITES
                };
                let min_drills = if spec.drill == BIG_DRILL || spec.resource == "scrap" { 1 } else { SPLIT_MIN };
                let drill_tiers = repair_drill_tiers(spec.drills, min_drills);
                let try_phase = |phase_goals: &[(Tile, i64)], is_bypass: bool, tried: &mut TS, errs: &mut Vec<String>| -> Result<Option<(Layout, Tile, Vec<Entity>, Option<crate::geometry::templates::base::Port>, HashSet<Tile>, bool, String)>> {
                    if phase_goals.is_empty() {
                        return Ok(None);
                    }
                    let mut any_disconnected = false;
                    let mut allow_smaller = false;
                    'tiers: for (tier_idx, &tier_drills) in drill_tiers.iter().enumerate() {
                        if tier_idx > 0 && !any_disconnected && !allow_smaller {
                            break;
                        }
                        let mut tier_not_fit = false;
                        let mut tier_spec = spec.clone();
                        tier_spec.drills = tier_drills;
                        let site_budget = if tier_idx == 0 { max_sites } else { MINE_SITES };
                        for _site in 0..site_budget {
                            let mut av = avoid.clone();
                            av.extend(tried.iter().copied());
                            av.extend(own.iter().copied());
                            let t_site = Instant::now();
                            let fit_mine = self.fit_mine_exact(&tier_spec, search_near, &av, supplemental);
                            site_ns.set(site_ns.get() + t_site.elapsed().as_nanos() as u64);
                            let mine = match fit_mine {
                                Ok(m) => m,
                                Err(ex) if is_supply_err(&ex) => {
                                    errs.push(trunc_chars(&ex.to_string(), 120));
                                    if mine_does_not_fit(&ex) {
                                        tier_not_fit = true;
                                        break;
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
                                let mut routed: Result<(Vec<Entity>, String)> = Err(supply_err("没有可试的送料带"));
                                let mut tier_errs: Vec<String> = Vec::new();
                                for tier in self.route_belt_tiers(belt) {
                                    let t_route = Instant::now();
                                    let attempt = if is_bypass {
                                        self.route_smart_with_access(
                                            &tier, st, port.d, goal, gdir, &mine.entities, &av2, None, true, port_access.as_ref(),
                                        )
                                    } else {
                                        self.mine_leg(&tier, st, port.d, goal, gdir, &mine.entities, &av2, port_access.as_ref())
                                    };
                                    route_ns.set(route_ns.get() + t_route.elapsed().as_nanos() as u64);
                                    match attempt {
                                        Ok(path) => {
                                            routed = Ok((path, tier));
                                            break;
                                        }
                                        Err(ex) if is_supply_err(&ex) => {
                                            tier_errs.push(format!("{tier}：{}", trunc_chars(&ex.to_string(), 800)));
                                        }
                                        Err(ex) => return Err(ex),
                                    }
                                }
                                if routed.is_err() {
                                    if tier_errs.len() > 1 {
                                        routed = Err(supply_err(tier_errs.join("；")));
                                    } else if !tier_errs.is_empty() {
                                        routed = Err(supply_err(tier_errs.remove(0)));
                                    }
                                }
                                match routed {
                                    Ok((path, used_belt)) => {
                                        return Ok(Some((mine.clone(), goal, path, fport.clone(), f_keep.clone(), is_bypass, used_belt)));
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
                                        errs.push(trunc_chars(&msg, 800));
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
                        allow_smaller = any_disconnected || tier_not_fit;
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
                let Some((mine, goal, path, fport, f_keep, used_bypass, used_belt)) = chosen else {
                    let required = self.required_reserve_for(&spec).unwrap_or(0.0);
                    let (lasting_note, _) = self.lasting_field_info(&spec.resource, search_near, required, &errs);
                    return Err(supply_err(format!(
                        "{} 处新矿场都接不回旧送料腿（含旁路兜底）：{}；{}",
                        max_sites,
                        errs.iter().take(3).cloned().collect::<Vec<_>>().join("；"),
                        lasting_note
                    )));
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
                Ok((mine, goal, path, fport, planned, st, used_bypass, used_belt))
            })() };
            let (mine, goal, path, fport, planned, st, used_bypass, used_belt) = match res {
                Ok(v) => v,
                Err(ex) if is_supply_err(&ex) => return Ok(json!({"ok": false, "id": sid, "item": item, "reason": ex.to_string(), "attempt": attempt + 1})),
                Err(ex) => return Err(ex),
            };
            let short_lived = info_b(&mine.info, "short_lived");
            let lasting_field = if short_lived {
                let required = info_f(&mine.info, "required_reserve").max(self.required_reserve_for(&spec).unwrap_or(0.0));
                let (note, nearest) = self.lasting_field_info(&spec.resource, search_near, required, &errs);
                Some((note, nearest))
            } else {
                None
            };
            let n_poles = planned.iter().filter(|e| data.poles.contains_key(&e.name)).count() - mine.entities.iter().filter(|e| data.poles.contains_key(&e.name)).count();
            let specs = self.c.to_specs(&planned);
            let t_check = Instant::now();
            let mut pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()}))?;
            check_ns.set(check_ns.get() + t_check.elapsed().as_nanos() as u64);
            let mut conflicts: Vec<Json> = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
            let mut pf = pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0);
            let timing_json = || {
                let ms = |ns: u64| py_round((ns as f64 / 1_000_000.0 * 10.0).round() / 10.0, 1);
                json!({
                    "site_search_ms": ms(site_ns.get()),
                    "route_ms": ms(route_ns.get()),
                    "check_placement_ms": ms(check_ns.get()),
                    "build_ms": ms(build_ns.get()),
                    "shield_ms": ms(shield_ns.get()),
                    "total_ms": (t_start.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
                })
            };
            if mode == "instant"
                && !dry_run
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
                    let t_check = Instant::now();
                    pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()}))?;
                    check_ns.set(check_ns.get() + t_check.elapsed().as_nanos() as u64);
                    conflicts = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
                    pf = pre
                        .get("preflight")
                        .and_then(|p| p.get("conflict"))
                        .and_then(as_i64)
                        .unwrap_or(0);
                }
            }
            if conflicts.is_empty() && pf == 0 {
                if dry_run {
                    *self.pending_probe.lock().unwrap() = Some(PendingExtend {
                        key: probe_key.clone(),
                        mine: mine.clone(),
                        goal,
                        path: path.clone(),
                        fport: fport.clone(),
                        planned: planned.clone(),
                        st,
                        used_bypass,
                        used_belt: used_belt.clone(),
                        errs: errs.clone(),
                    });
                    let rate_new = py_round(info_f(&mine.info, "rate"), 3);
                    let nd = info_i(&mine.info, "drills");
                    let underground_pairs = path.iter().filter(|e| is_ug(&e.name) && e.ug.as_deref() == Some("input")).count();
                    let mut out = json!({
                        "ok": true, "dry_run": true, "id": sid, "item": item,
                        "drills": nd, "rate": rate_new,
                        "belt": used_belt, "belt_length": path.len(), "underground_pairs": underground_pairs,
                    });
                    if let Some(obj) = out.as_object_mut() {
                        add_mine_life_fields(obj, &mine);
                        obj.insert("timing".into(), timing_json());
                        if let Some((note, nearest)) = &lasting_field {
                            obj.insert("lasting_field_error".into(), json!(note));
                            obj.insert("warning".into(), json!(note));
                            if let Some(field) = nearest {
                                obj.insert("nearest_lasting_field".into(), field.clone());
                            }
                            obj.insert("nearest_reachable_lasting_field".into(), Value::Null);
                        }
                    }
                    return Ok(out);
                }
                let t_build = Instant::now();
                let sub = self.c.bridge().call("build", json!({"entities": specs, "mode": mode, "label": format!("resupply:{}:{}", sid, item), "atomic": true, "surface": self.c.surface()}))?;
                build_ns.set(build_ns.get() + t_build.elapsed().as_nanos() as u64);
                if !sub.get("accepted").map(truthy).unwrap_or(false) {
                    return Ok(json!({"ok": false, "id": sid, "item": item, "reason": format!("游戏拒绝施工：{}", sub.get("reason").map(py_repr).unwrap_or_else(|| "None".into()))}));
                }
                let rate_new = py_round(info_f(&mine.info, "rate"), 3);
                let nd = info_i(&mine.info, "drills");
                self.note_nest(item, &mine);
                let underground_pairs = path.iter().filter(|e| is_ug(&e.name) && e.ug.as_deref() == Some("input")).count();
                let mut rec_m = json!({"item": item, "drills": nd, "at": [st.0, st.1], "rate": rate_new, "joins": [goal.0, goal.1],
                                       "belts": path.iter().filter(|e| is_belt(&e.name) || is_ug(&e.name)).count(), "extends": true, "supplemental": add_,
                                       "belt": used_belt.clone(), "underground_pairs": underground_pairs,
                                       "bypass": used_bypass,
                                       "nest": mine.info.get("nest_dist").cloned().unwrap_or(Value::Null)});
                if let Some(obj) = rec_m.as_object_mut() {
                    add_mine_life_fields(obj, &mine);
                    if let Some((note, _)) = &lasting_field {
                        obj.insert("warning".into(), json!(note));
                    }
                }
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
                    let capacity = info_f(&mine.info, "rate") + if add_ { f.cap } else { 0. };
                    f.cap = capacity.min(data.belts[used_belt.as_str()].items_per_s);
                    f.tiles.extend(new_tiles);
                }
                let cor_ents: Vec<Entity> = planned.iter().filter(|e| is_belt(&e.name) || is_ug(&e.name)).cloned().collect();
                let mut ddu = IndexMap::new();
                self.stage_records(&mut ddu)?;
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
                let t_shield = Instant::now();
                let lightning = self.shield_lightning_tiles(&planned, mode);
                shield_ns.set(shield_ns.get() + t_shield.elapsed().as_nanos() as u64);
                let mut out = json!({"ok": true, "id": sid, "item": item, "job": sub.get("job").cloned().unwrap_or(Value::Null), "drills": nd, "rate": rate_new,
                                     "joins": [goal.0, goal.1], "bypass": used_bypass, "entities": planned.len(), "poles": n_poles,
                                     "belt": used_belt, "belt_length": path.len(), "underground_pairs": underground_pairs,
                                     "missing": sub.get("missing").filter(|v| truthy(v)).cloned().unwrap_or(Value::Null)});
                if let Some(obj) = out.as_object_mut() {
                    add_mine_life_fields(obj, &mine);
                    obj.insert("timing".into(), timing_json());
                    if let Some((note, nearest)) = &lasting_field {
                        obj.insert("lasting_field_error".into(), json!(note));
                        obj.insert("warning".into(), json!(note));
                        if let Some(field) = nearest {
                            obj.insert("nearest_lasting_field".into(), field.clone());
                        }
                        obj.insert("nearest_reachable_lasting_field".into(), Value::Null);
                    }
                }
                if let Some(fp) = rec_m.get("fluid_port") {
                    out["fluid_port"] = fp.clone();
                }
                if let Some(report) = &lightning {
                    Self::attach_lightning_report(&mut out, report);
                }
                if let Some(timing) = out.get("timing") {
                    crate::log_info!(
                        "fai.mining",
                        "extend timing ms: {} dispatching",
                        timing
                    );
                }
                self.clear_caches();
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
    /// Build nothing on a field that runs out early while a lasting one lies out of reach of
    /// belts; the reason then starts with [`SHORT_FIELD`].
    pub lasting: bool,
}

impl Default for SupplyOpts {
    fn default() -> Self {
        SupplyOpts { drill: "electric-mining-drill".into(), attempts: 3, inserter: "inserter".into(), reserve: IndexMap::new(), tappable: true, share: true, keep_free: HashSet::new(), port_access: None, lasting: false }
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
    fn a_pole_under_a_crossing_belt_becomes_two() {
        // Poles every 7 tiles along y = -167; a belt comes down the column of the middle one.
        let old = (-389, -167);
        let line = [(-395.5, -166.5, 7.5), (-381.5, -166.5, 7.5)];
        let belt: HashSet<Tile> = (-172..-160).map(|y| (-389, y)).collect();
        assert_eq!(pick_pole_spot(old, 2.5, 7.5, &line, &[], &[], &belt, &|_| true, POLE_MOVE_RADIUS), None);
        let (a, b) = pick_pole_pair(old, 2.5, 7.5, &line, &[], &[], &belt, &|_| true, POLE_MOVE_RADIUS).unwrap();
        assert!(!belt.contains(&a) && !belt.contains(&b) && a != b);
        let (west, east) = if a.0 < b.0 { (a, b) } else { (b, a) };
        assert!(dist_i((-396, -167), west) <= 7.5 && dist_i(west, east) <= 7.5 && dist_i(east, (-382, -167)) <= 7.5);
        // Nothing to stand on beside the belt: still no answer.
        assert_eq!(pick_pole_pair(old, 2.5, 7.5, &line, &[], &[], &belt, &|_| false, POLE_MOVE_RADIUS), None);
    }

    #[test]
    fn a_second_pole_pair_connects_to_the_first() {
        let line = [(0.5, 0.5, 7.5), (14.5, 0.5, 7.5)];
        let free = |t: Tile| matches!(t, (6, 0) | (8, 0));
        let pick = |near: &[(f64, f64, f64)]| pick_pole_pair((7, 0), 2.5, 7.5, near, &[], &[], &HashSet::new(), &free, 5);
        assert_eq!(pick(&line), Some(((6, 0), (8, 0))));
        // The west neighbour is replaced in the same change; its new poles are what counts.
        let near = follow_moves(&line, &HashMap::from([((0, 0), vec![(-3, 0), (1, 0)])]));
        assert_eq!(near, [(-2.5, 0.5, 7.5), (1.5, 0.5, 7.5), (14.5, 0.5, 7.5)]);
        assert_eq!(pick(&near), Some(((6, 0), (8, 0))));
        // Too far west now: the old position would still have looked connected.
        assert_eq!(pick(&follow_moves(&line, &HashMap::from([((0, 0), vec![(-3, 0), (-5, 0)])]))), None);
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
        let (ore, foreign) = inspect_mining_area_purity(&entities, &area, "iron-ore", &data);
        assert_eq!(ore.values().sum::<i64>(), 9000);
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
        repair_drill_tiers, Feed, SupplyRec, FULGORA_SCAN_CLUSTERS, GATE_MIN,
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

    #[test]
    fn coal_tap_gate_threshold_fits_the_side_load_junction_lane() {
        // The gate sensor reads the side-load junction tile, which holds at most 2 coal per lane.
        assert_eq!(GATE_MIN, 2);
    }
}

#[cfg(test)]
mod fulgora_scrap_lifetime_tests {
    use super::*;
    use crate::core::config::Settings;
    use crate::core::rcon::Bridge;
    use crate::logistics::base::LogisticsContext;
    use crate::perception::PerceptionEngine;
    use crate::rules::TechState;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, RwLock};

    #[derive(Clone)]
    struct ScrapScans {
        surface: String,
        resource: String,
        ore: HashMap<Tile, i64>,
        clusters: Vec<Json>,
        research: Json,
        oil_columns: Option<(i64, i64)>,
        builds: Arc<AtomicUsize>,
        power_rows: Option<Vec<Json>>,
        pole_networks: Option<Json>,
        block_scan_after_build: bool,
        job_states: Arc<Mutex<HashMap<i64, Option<String>>>>,
    }

    impl ScrapScans {
        fn fulgora() -> Self {
            Self {
                surface: "fulgora".into(),
                resource: "scrap".into(),
                ore: HashMap::new(),
                clusters: vec![],
                research: json!({
                    "research": "electromagnetics",
                    "progress": 0.0,
                    "unit_count": 790,
                    "packs": {
                        "electromagnetic-science-pack": {"amount": 1}
                    },
                    "production": {
                        "scrap": {"used": 29739.0},
                        "electromagnetic-science-pack": {"made": 170.6}
                    }
                }),
                oil_columns: None,
                builds: Arc::new(AtomicUsize::new(0)),
                power_rows: None,
                pole_networks: None,
                block_scan_after_build: false,
                job_states: Arc::new(Mutex::new(HashMap::new())),
            }
        }

        fn iron() -> Self {
            Self {
                surface: "nauvis".into(),
                resource: "iron-ore".into(),
                ore: HashMap::new(),
                clusters: vec![],
                research: json!({}),
                oil_columns: None,
                builds: Arc::new(AtomicUsize::new(0)),
                power_rows: None,
                pole_networks: None,
                block_scan_after_build: false,
                job_states: Arc::new(Mutex::new(HashMap::new())),
            }
        }

        fn context(&self) -> LogisticsContext {
            self.context_with_store(None)
        }

        fn context_with_store(&self, store: Option<Arc<crate::world::WorldStore>>) -> LogisticsContext {
            let settings = Arc::new(RwLock::new(Settings {
                surface: self.surface.clone(),
                ..Settings::default()
            }));
            let bridge: Arc<dyn Bridge> = Arc::new(ScrapBridge {
                surface: self.surface.clone(),
                resource: self.resource.clone(),
                ore: self.ore.clone(),
                clusters: self.clusters.clone(),
                research: self.research.clone(),
                oil_columns: self.oil_columns,
                builds: self.builds.clone(),
                power_rows: self.power_rows.clone(),
                pole_networks: self.pole_networks.clone(),
                block_scan_after_build: self.block_scan_after_build,
                job_states: self.job_states.clone(),
            });
            let perception = Arc::new(PerceptionEngine::new(
                settings.clone(),
                bridge,
                Some(crate::rules::gamedata::bundled_space_age()),
                Some(TechState::everything()),
            ));
            LogisticsContext::new(settings, perception, store, None, None)
        }
    }

    struct ScrapBridge {
        surface: String,
        resource: String,
        ore: HashMap<Tile, i64>,
        clusters: Vec<Json>,
        research: Json,
        oil_columns: Option<(i64, i64)>,
        builds: Arc<AtomicUsize>,
        power_rows: Option<Vec<Json>>,
        pole_networks: Option<Json>,
        block_scan_after_build: bool,
        job_states: Arc<Mutex<HashMap<i64, Option<String>>>>,
    }

    impl Bridge for ScrapBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 1})),
                "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false})),
                "generate_chunks" => Ok(json!({"missing": 0, "chunks": 1})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "enemy_bases" => Ok(json!({"points": []})),
                "lightning_coverage" => Ok(json!({"attractors": [{"name": "lightning-collector", "x": 0.0, "y": 0.0, "range": 100000.0}]})),
                "research_supply" => Ok(self.research.clone()),
                "check_placement" if args["verify_owned"] == true => {
                    Ok(json!({"preflight": {"owned_exists": 1}}))
                }
                "check_placement" => Ok(json!({"conflicts": [], "preflight": {"conflict": 0, "exists": 0}})),
                "build" => {
                    if args["entities"].as_array().is_some_and(|es| es.iter().any(|e| e["name"] == "splitter")) {
                        assert_eq!(args["atomic"], true);
                        assert_eq!(args["remove_ai"].as_array().unwrap().len(), 1);
                    }
                    self.builds.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"accepted": true, "job": 1}))
                }
                "job_status" => {
                    if let Some(id) = args.get("id").and_then(Json::as_i64) {
                        if let Some(entry) = self.job_states.lock().unwrap().get(&id).cloned() {
                            return match entry {
                                Some(state) => Ok(json!({"id": id, "state": state})),
                                None => Err(crate::core::Error::Bridge {
                                    cmd: "job_status".into(),
                                    err: format!("__factorio_ai_bridge__/modules/builder.lua:1706: 找不到任务 {id}"),
                                    tick: None,
                                }),
                            };
                        }
                        Ok(json!({"id": id, "state": "done"}))
                    } else {
                        Ok(json!([]))
                    }
                }
                "mine_power_status" => {
                    if let Some(rows) = &self.power_rows {
                        return Ok(json!({"surface": self.surface, "rows": rows.clone()}));
                    }
                    let n = args["drills"].as_array().map_or(0, |a| a.len());
                    Ok(json!({
                        "surface": self.surface,
                        "rows": (0..n).map(|_| json!({"status": "powered"})).collect::<Vec<_>>(),
                    }))
                }
                "pole_networks" => Ok(self.pole_networks.clone().unwrap_or_else(|| json!({"networks": []}))),
                "scan_resources" => Ok(json!({"clusters": self.clusters.clone(), "total_clusters": self.clusters.len()})),
                "resource_grid" => {
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let y0 = area[0][1].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let y1 = area[1][1].as_i64().unwrap();
                    if (x1 - x0) * (y1 - y0) > 65536 {
                        return Err(Error::Command("区域必须非空且不超过 65536 格".into()));
                    }
                    let mut rows = Vec::new();
                    for y in y0..y1 {
                        let mut row = String::new();
                        for x in x0..x1 {
                            row.push(if self.ore.contains_key(&(x, y)) { 'O' } else { '.' });
                        }
                        rows.push(json!(row));
                    }
                    Ok(json!({"x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows}))
                }
                "resource_entities" => {
                    if args.get("name").and_then(Value::as_str).is_some_and(|name| name != self.resource) {
                        return Ok(json!({"entities": []}));
                    }
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let y0 = area[0][1].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let y1 = area[1][1].as_i64().unwrap();
                    let mut entities = Vec::new();
                    let mut tiles: Vec<Tile> = self
                        .ore
                        .keys()
                        .copied()
                        .filter(|&(x, y)| x0 <= x && x < x1 && y0 <= y && y < y1)
                        .collect();
                    tiles.sort_unstable();
                    for (x, y) in tiles {
                        entities.push(json!({
                            "name": self.resource,
                            "x": x as f64 + 0.5,
                            "y": y as f64 + 0.5,
                            "amount": self.ore[&(x, y)],
                        }));
                    }
                    Ok(json!({"entities": entities}))
                }
                "scan_area" => {
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let y0 = area[0][1].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let y1 = area[1][1].as_i64().unwrap();
                    let blocked = self.block_scan_after_build && self.builds.load(Ordering::SeqCst) > 0;
                    let mut rows = Vec::new();
                    for _y in y0..y1 {
                        let mut row = String::new();
                        for x in x0..x1 {
                            let oil = self
                                .oil_columns
                                .is_some_and(|(a, b)| a <= x && x <= b);
                            row.push(if blocked { 'X' } else if oil { 'O' } else { '.' });
                        }
                        rows.push(json!(row));
                    }
                    Ok(json!({"surface": self.surface, "x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows, "belts": []}))
                }
                other => Err(Error::Command(format!("unexpected scrap mock call: {other}"))),
            }
        }
    }

    fn cluster(resource: &str, box_: [i64; 4], amount: i64, center: (f64, f64)) -> Json {
        json!({
            "resource": resource,
            "center": {"x": center.0, "y": center.1},
            "amount": amount,
            "tiles": 1,
            "box": box_,
            "dist": 0.0,
        })
    }

    #[derive(Clone)]
    struct MapEntity {
        name: String,
        kind: String,
        l: i64,
        t: i64,
        r: i64,
        b: i64,
        d: i64,
        force: String,
    }

    struct RealMap {
        x0: i64,
        y0: i64,
        w: i64,
        h: i64,
        grid: Vec<Vec<u8>>,
        occupied: HashSet<Tile>,
        cliff_tiles: HashSet<Tile>,
        ruins: Vec<MapEntity>,
        scrap: Vec<(i64, i64, i64)>,
        scrap_map: HashMap<Tile, i64>,
        entities: Vec<MapEntity>,
        clusters: Vec<Json>,
    }

    impl RealMap {
        fn load() -> Self {
            let raw: Json = serde_json::from_str(include_str!("../../tests/fixtures/fulgora-real-map.json")).unwrap();
            let x0 = raw["x0"].as_i64().unwrap();
            let y0 = raw["y0"].as_i64().unwrap();
            let w = raw["w"].as_i64().unwrap();
            let h = raw["h"].as_i64().unwrap();
            let mut grid: Vec<Vec<u8>> = raw["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r.as_str().unwrap().as_bytes().to_vec())
                .collect();
            assert_eq!(grid.len(), h as usize);
            let mut entities = Vec::new();
            let mut occupied = HashSet::new();
            let mut cliff_tiles = HashSet::new();
            let mut ruins = Vec::new();
            for e in raw["entities"].as_array().unwrap() {
                let arr = e.as_array().unwrap();
                let name = arr[0].as_str().unwrap().to_string();
                let kind = arr[1].as_str().unwrap().to_string();
                let l = arr[2].as_i64().unwrap();
                let t = arr[3].as_i64().unwrap();
                let r = arr[4].as_i64().unwrap();
                let b = arr[5].as_i64().unwrap();
                let d = arr[6].as_i64().unwrap();
                let force = arr[7].as_str().unwrap().to_string();
                let clearable = kind == "simple-entity" && force == "neutral";
                for y in t..b {
                    for x in l..r {
                        let (dx, dy) = (x - x0, y - y0);
                        if dx >= 0 && dy >= 0 && dx < w && dy < h {
                            let tile = &mut grid[dy as usize][dx as usize];
                            if clearable {
                                if *tile == b'.' {
                                    *tile = b'T';
                                }

                            } else {
                                occupied.insert((x, y));
                                if kind == "cliff" {
                                    cliff_tiles.insert((x, y));
                                }
                                *tile = b'X';
                            }
                        }
                    }
                }
                let me = MapEntity { name, kind, l, t, r, b, d, force };
                if clearable {
                    ruins.push(me.clone());
                }
                entities.push(me);
            }
            let mut scrap = Vec::new();
            let mut scrap_map = HashMap::new();
            for e in raw["scrap"].as_array().unwrap() {
                let arr = e.as_array().unwrap();
                let x = arr[0].as_i64().unwrap();
                let y = arr[1].as_i64().unwrap();
                let amount = arr[2].as_i64().unwrap();
                scrap.push((x, y, amount));
                *scrap_map.entry((x, y)).or_insert(0) += amount;
            }
            let clusters = Self::build_clusters(&scrap);
            Self { x0, y0, w, h, grid, occupied, cliff_tiles, ruins, scrap, scrap_map, entities, clusters }
        }

        fn build_clusters(scrap: &[(i64, i64, i64)]) -> Vec<Json> {
            const CELL: i64 = 8;
            let mut cells: HashMap<(i64, i64), (i64, i64, f64, f64)> = HashMap::new();
            for &(x, y, a) in scrap {
                let entry = cells.entry((x.div_euclid(CELL), y.div_euclid(CELL))).or_insert((0, 0, 0.0, 0.0));
                entry.0 += a;
                entry.1 += 1;
                entry.2 += x as f64 * a as f64;
                entry.3 += y as f64 * a as f64;
            }
            let mut seen: HashSet<(i64, i64)> = HashSet::new();
            let mut out = Vec::new();
            for &key in cells.keys() {
                if !seen.insert(key) {
                    continue;
                }
                let mut stack = vec![key];
                let (mut amount, mut tiles, mut sx, mut sy) = (0i64, 0i64, 0.0, 0.0);
                let (mut minx, mut miny, mut maxx, mut maxy) = (key.0, key.1, key.0, key.1);
                while let Some(c) = stack.pop() {
                    let v = cells[&c];
                    amount += v.0;
                    tiles += v.1;
                    sx += v.2;
                    sy += v.3;
                    minx = minx.min(c.0);
                    miny = miny.min(c.1);
                    maxx = maxx.max(c.0);
                    maxy = maxy.max(c.1);
                    for dx in -1..=1 {
                        for dy in -1..=1 {
                            let n = (c.0 + dx, c.1 + dy);
                            if cells.contains_key(&n) && seen.insert(n) {
                                stack.push(n);
                            }
                        }
                    }
                }
                out.push(json!({
                    "resource": "scrap",
                    "center": {"x": sx / amount as f64, "y": sy / amount as f64},
                    "amount": amount,
                    "tiles": tiles,
                    "box": [minx * CELL, miny * CELL, (maxx + 1) * CELL, (maxy + 1) * CELL],
                    "dist": 0.0,
                }));
            }
            out.sort_by(|a, b| {
                b["amount"].as_i64().unwrap_or(0).cmp(&a["amount"].as_i64().unwrap_or(0))
            });
            out
        }

        fn terrain(&self, t: Tile) -> u8 {
            let (dx, dy) = (t.0 - self.x0, t.1 - self.y0);
            if dx >= 0 && dy >= 0 && dx < self.w && dy < self.h {
                self.grid[dy as usize][dx as usize]
            } else {
                b'X'
            }
        }
    }

    struct RealMapBridge {
        map: Arc<RealMap>,
        research: Json,
        cluster_filter: Option<[i64; 4]>,
        builds: Arc<AtomicUsize>,
    }

    impl Bridge for RealMapBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 1})),
                "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": true})),
                "generate_chunks" => Ok(json!({"missing": 0, "chunks": 1})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "enemy_bases" => Ok(json!({"points": []})),
                "lightning_coverage" => Ok(json!({"attractors": [{"name": "lightning-collector", "x": 0.0, "y": 0.0, "range": 100000.0}]})),
                "research_supply" => Ok(self.research.clone()),
                "check_placement" => {
                    let mut conflicts = Vec::new();
                    for (idx, spec) in args["entities"].as_array().into_iter().flatten().enumerate() {
                        let name = spec["n"].as_str().unwrap_or("");
                        if name != "small-electric-pole" {
                            continue;
                        }
                        let x = spec["x"].as_f64().unwrap_or(0.0);
                        let y = spec["y"].as_f64().unwrap_or(0.0);
                        let (tx, ty) = (x.floor() as i64, y.floor() as i64);
                        for dx in -1..=1 {
                            for dy in -1..=1 {
                                let t = (tx + dx, ty + dy);
                                if self.map.cliff_tiles.contains(&t) {
                                    conflicts.push(json!({
                                        "i": idx + 1,
                                        "name": name,
                                        "x": x,
                                        "y": y,
                                        "reason": "cliff",
                                        "at": {"x": t.0 as f64 + 0.5, "y": t.1 as f64 + 0.5},
                                    }));
                                }
                            }
                        }
                    }
                    let pf = conflicts.len();
                    Ok(json!({"conflicts": conflicts, "preflight": {"conflict": pf, "exists": 0}}))
                }
                "build" => {
                    self.builds.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"accepted": true, "job": 1}))
                }
                "job_status" => {
                    if args.get("id").is_some() {
                        Ok(json!({"id": 1, "state": "done"}))
                    } else {
                        Ok(json!([]))
                    }
                }
                "mine_power_status" => {
                    let n = args["drills"].as_array().map_or(0, |a| a.len());
                    Ok(json!({
                        "surface": "fulgora",
                        "rows": (0..n).map(|_| json!({"status": "powered"})).collect::<Vec<_>>(),
                    }))
                }
                "scan_resources" => {
                    let cx = args["center"]["x"].as_f64().unwrap_or(0.0);
                    let cy = args["center"]["y"].as_f64().unwrap_or(0.0);
                    let radius = args["radius"].as_f64().unwrap_or(512.0);
                    let limit = args["limit"].as_i64().unwrap_or(24) as usize;
                    let mut list: Vec<(f64, Json)> = self
                        .map
                        .clusters
                        .iter()
                        .filter_map(|c| {
                            let x = c["center"]["x"].as_f64()?;
                            let y = c["center"]["y"].as_f64()?;
                            let (d, dist) = ((x - cx).powi(2) + (y - cy).powi(2), (y - cy).abs() + (x - cx).abs());
                            let _ = dist;
                            if d > radius * radius {
                                return None;
                            }
                            if let Some(f) = self.cluster_filter {
                                if !(f[0] as f64 <= x && x <= f[2] as f64 && f[1] as f64 <= y && y <= f[3] as f64) {
                                    return None;
                                }
                            }
                            let mut row = c.clone();
                            row["dist"] = json!(((d.sqrt()) * 10.0).round() / 10.0);
                            Some((d, row))
                        })
                        .collect();
                    list.sort_by(|a, b| a.0.total_cmp(&b.0));
                    let out: Vec<Json> = list.into_iter().take(limit).map(|(_, c)| c).collect();
                    Ok(json!({"clusters": out, "total_clusters": out.len(), "scanned": out.len()}))
                }
                "resource_grid" => {
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let y0 = area[0][1].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let y1 = area[1][1].as_i64().unwrap();
                    let mut rows = Vec::new();
                    for y in y0..y1 {
                        let mut row = String::new();
                        for x in x0..x1 {
                            row.push(if self.map.scrap_map.contains_key(&(x, y)) { 'O' } else { '.' });
                        }
                        rows.push(json!(row));
                    }
                    Ok(json!({"x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows}))
                }
                "resource_entities" => {
                    if args.get("name").and_then(Value::as_str).is_some_and(|name| name != "scrap") {
                        return Ok(json!({"entities": []}));
                    }
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let y0 = area[0][1].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let y1 = area[1][1].as_i64().unwrap();
                    let limit = args["limit"].as_i64().unwrap_or(400).max(0) as usize;
                    let mut out = Vec::new();
                    for &(x, y, amount) in &self.map.scrap {
                        if x0 <= x && x < x1 && y0 <= y && y < y1 && out.len() < limit {
                            out.push(json!({
                                "name": "scrap",
                                "x": x as f64 + 0.5,
                                "y": y as f64 + 0.5,
                                "amount": amount,
                            }));
                        }
                    }
                    Ok(json!({"entities": out}))
                }
                "scan_area" => {
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let y0 = area[0][1].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let y1 = area[1][1].as_i64().unwrap();
                    let mut rows = Vec::new();
                    for y in y0..y1 {
                        let mut row = String::new();
                        for x in x0..x1 {
                            row.push(self.map.terrain((x, y)) as char);
                        }
                        rows.push(json!(row));
                    }
                    Ok(json!({"surface": args["surface"], "x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows, "belts": []}))
                }
                other => Err(Error::Command(format!("unexpected real-map mock call: {other}"))),
            }
        }
    }

    fn fast_belt_tech() -> TechState {
        let mut tech = TechState { offline: false, ..Default::default() };
        for recipe in [
            "transport-belt", "underground-belt", "splitter",
            "fast-transport-belt", "fast-underground-belt", "fast-splitter",
            "electric-mining-drill", "small-electric-pole", "lightning-rod",
        ] {
            tech.enabled.insert(recipe.into());
        }
        tech
    }

    fn real_map_old_supply_rec(map: &RealMap) -> SupplyRec {
        real_map_old_supply_rec_with(map, "p2:s1-recycle:in", 8.0, 8.0)
    }

    fn real_map_old_supply_rec_with(map: &RealMap, id: &str, load: f64, cap: f64) -> SupplyRec {
        let mut entities = Vec::new();
        let mut feed_tiles = Vec::new();
        for e in &map.entities {
            if e.force != "player" {
                continue;
            }
            let ai_entity = matches!(
                e.name.as_str(),
                "fast-transport-belt" | "fast-underground-belt" | "fast-splitter" | "small-electric-pole"
                    | "electric-mining-drill" | "big-mining-drill"
            );
            if !ai_entity {
                continue;
            }
            let old_field = 475 <= e.l && e.r <= 575 && 120 <= e.t && e.b <= 210;
            let old_feed = e.t >= 206 && e.b <= 208 && 297 <= e.l && e.l <= 529;
            if !(old_field || old_feed) {
                continue;
            }
            let role = if e.kind == "mining-drill" {
                "drill"
            } else if matches!(e.name.as_str(), "small-electric-pole") {
                "power"
            } else {
                "mine"
            };
            let mut ent = Entity::new(&e.name, e.l, e.t, e.r - e.l, e.b - e.t, e.d);
            ent.role = role.into();
            if matches!(e.name.as_str(), "fast-transport-belt") && (e.t >= 206 || e.l == 488) {
                feed_tiles.push((e.l, e.t));
            }
            entities.push(ent);
        }
        let drills = entities.iter().filter(|e| e.role == "drill").count() as i64;
        feed_tiles.sort_unstable();
        feed_tiles.dedup();
        SupplyRec {
            id: id.into(),
            items: vec!["scrap".into()],
            target: (297, 193),
            d: 0,
            entities,
            job: Some(1),
            mines: vec![json!({"item": "scrap", "drills": drills})],
            feeds: IndexMap::from([("scrap".into(), Feed {
                tiles: feed_tiles,
                cap,
                load,
                parent: None,
                tappable: true,
            })]),
            fluid: None,
        }
    }

    fn real_map_research(packs: f64) -> Json {
        real_map_research_progress(packs, 0.0)
    }

    fn real_map_research_progress(units: f64, progress: f64) -> Json {
        json!({
            "research": "electromagnetics",
            "progress": progress,
            "unit_count": units,
            "packs": {
                "electromagnetic-science-pack": {"amount": 1}
            },
            "production": {
                "scrap": {"used": 29739.0},
                "electromagnetic-science-pack": {"made": 170.6}
            }
        })
    }

    fn planned_iron(label: &str, amount: i64) -> (Supplier, std::path::PathBuf) {
        let mut scans = ScrapScans::iron();
        for start in [10, 110] {
            for x in start..start+24 {
                for y in 0..24 {
                    scans.ore.insert((x, y), 2500);
                }
            }
        }
        scans.clusters = vec![
            cluster("iron-ore", [10, 0, 34, 24], 1440000, (22., 12.)),
            cluster("iron-ore", [110, 0, 134, 24], amount, (122., 12.)),
        ];
        let dir = std::env::temp_dir().join(format!("fai-trunk-{label}-{}", std::process::id()));
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let mut tx = crate::world::WorldTransaction::new("two iron fields");
        tx.district_data_updates.insert("_nauvis_district_plan".into(), json!({
            "sites":{"bus-main":{"feeds":{"iron-ore":{"source":[122,12],"rate":1.75}}}}
        }));
        store.commit_tx(&tx, None).unwrap();
        let ctx = scans.context_with_store(Some(store)).with_district("bus-main");
        let mut s = Supplier::new(ctx).unwrap();
        s.use_district_sources(None);
        (s, dir)
    }

    #[test]
    fn planned_mine_needs_the_full_fifty_hours_before_sharing() {
        let (s, dir) = planned_iron("short", 314999);
        let m = s.find_mine(&MineSpec::new("iron-ore", 1), (0, 12), &TS::default()).unwrap();
        assert_eq!(m.info["cluster_box"], json!([10, 0, 34, 24]));
        assert_eq!(m.info["planned_source"], json!([122, 12]));
        assert!(m.info["source_fallback"].as_str().unwrap().contains("50"));
        assert_eq!(m.info["fallback_kind"], json!("reserve"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn planned_root_and_branch_commit_one_owned_splitter() {
        let (mut supplier, dir) = planned_iron("commit", 1440000);
        let ore = "iron-ore";
        let root = "p6:s1:in";
        let child = "p6:s7:in";
        for (id, target, rate, extra) in [(root, (0, 12), 0.25, 1.5), (child, (0, 26), 1.5, 0.)] {
            supplier.use_district_sources(None);
            let opts = SupplyOpts {
                reserve: IndexMap::from([(ore.into(), extra)]),
                ..Default::default()
            };
            let result = supplier.supply(id, &[ore.into()], target, W, rate, None, &[(0, 0)],
                "instant", "transport-belt", "small-electric-pole", opts).unwrap();
            assert_eq!(result["ok"], true, "{result}");
        }
        let reloaded = Supplier::new(supplier.c.clone()).unwrap();
        let r = &reloaded.recs[root];
        let b = &reloaded.recs[child];
        assert_eq!(r.mines[0]["cluster_box"], json!([110, 0, 134, 24]));
        assert_eq!(r.mines[0]["drills"], 4);
        assert_eq!(r.feeds[ore].load, 1.75);
        assert!((1.75..=15.).contains(&r.feeds[ore].cap));
        assert_eq!(b.feeds[ore].parent, Some((root.into(), ore.into())));
        let at: Tile = serde_json::from_value(b.mines[0]["at"].clone()).unwrap();
        assert!(!r.feeds[ore].tiles.contains(&at));
        let m=&b.mines[0];
        let cmp=m["direct_span"].as_i64().or_else(||m["direct_lower_bound"].as_i64()).unwrap();
        assert!(m["branch_span"].as_i64().unwrap() < cmp);
        let snap = reloaded.c.store.as_ref().unwrap().snapshot(None).unwrap();
        let assets: Vec<_> = snap.assets.assets.values().filter(|e| e.tiles().contains(&at)).collect();
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].name, "splitter");
        assert_eq!(assets[0].module_id, root);
        assert!(snap.spatial.corridors.contains_key(&format!("cor:belt:{child}")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn full_patch_keeps_its_existing_root_even_with_another_free_field() {
        let (mut s, dir) = planned_iron("full", 1440000);
        let item = "iron-ore";
        for (id, target) in [("root", (0, 12)), ("branch", (66, 20))] {
            s.use_district_sources(None);
            let mut opts = SupplyOpts::default();
            if id == "root" {
                opts.reserve.insert(item.into(), 1.5);
            } else {
                // Simulate the remainder of C becoming unbuildable, leaving C2 free.
                opts.keep_free.extend(box_tiles((106, -4, 138, 28)));
            }
            let out = s.supply(id, &[item.into()], target, W, 0.25, None, &[(0, 0)],
                "instant", "transport-belt", "small-electric-pole", opts).unwrap();
            assert_eq!(out["ok"], true, "{out}");
        }
        assert_eq!(s.recs["branch"].mines[0]["tap"], "root");
        assert!(s.recs["branch"].mines[0]["splitter"].is_array());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn next_inlet_follows_a_committed_fallback_and_taps_it() {
        let (mut s, dir) = planned_iron("follow", 314999);
        let item = "iron-ore";
        for (id, target) in [("root", (-90, 12)), ("branch", (-64, 20))] {
            s.use_district_sources(None);
            let mut opts = SupplyOpts::default();
            if id == "root" {
                opts.reserve.insert(item.into(), 1.5);
            } else {
                assert_eq!(s.planned_sources[item].point, (22, 12));
                assert_eq!(s.planned_sources[item].rate, 1.5);
            }
            let out = s.supply(id, &[item.into()], target, W, 0.25, None, &[(0, 0)],
                "instant", "transport-belt", "small-electric-pole", opts).unwrap();
            assert_eq!(out["ok"], true, "{out}");
        }
        assert_eq!(s.recs["root"].mines[0]["cluster_box"],json!([10,0,34,24]));
        assert_eq!(s.recs["branch"].mines[0]["tap"], "root");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn branch_accepts_pruned_root_job_and_skips_running_root_job() {
        let mut scans = ScrapScans::iron();
        for start in [10, 110] {
            for x in start..start + 24 {
                for y in 0..24 {
                    scans.ore.insert((x, y), 2500);
                }
            }
        }
        scans.clusters = vec![
            cluster("iron-ore", [10, 0, 34, 24], 1440000, (22., 12.)),
            cluster("iron-ore", [110, 0, 134, 24], 1440000, (122., 12.)),
        ];
        let dir = std::env::temp_dir().join(format!("fai-trunk-gone-{}", std::process::id()));
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let mut tx = crate::world::WorldTransaction::new("two iron fields");
        tx.district_data_updates.insert(
            "_nauvis_district_plan".into(),
            json!({"sites":{"bus-main":{"feeds":{"iron-ore":{"source":[122,12],"rate":1.75}}}}}),
        );
        store.commit_tx(&tx, None).unwrap();
        let job_states = scans.job_states.clone();
        let ctx = scans.context_with_store(Some(store)).with_district("bus-main");
        let mut s = Supplier::new(ctx).unwrap();
        let ore = "iron-ore";
        s.use_district_sources(None);
        let root_opts = SupplyOpts {
            reserve: IndexMap::from([(ore.into(), 1.5)]),
            ..Default::default()
        };
        let res = s
            .supply(
                "p11:s13:in",
                &[ore.into()],
                (0, 12),
                W,
                0.25,
                None,
                &[(0, 0)],
                "instant",
                "transport-belt",
                "small-electric-pole",
                root_opts,
            )
            .unwrap();
        assert_eq!(res["ok"], true, "{res}");
        let job_id = s.recs["p11:s13:in"].job.expect("root job id");
        let field = crate::core::BoxI::new(110, 0, 134, 24);
        // Running root must not be tapped.
        job_states.lock().unwrap().insert(job_id, Some("running".into()));
        let running = s
            .branch(ore, 1.5, field, (0, 26), W, &[], &TS::default(), "transport-belt", None, 200)
            .unwrap();
        assert!(running.is_none(), "running root job must be skipped");
        // Pruned root ("找不到任务") must not fail and must still allow branching.
        job_states.lock().unwrap().insert(job_id, None);
        let pruned = s
            .branch(ore, 1.5, field, (0, 26), W, &[], &TS::default(), "transport-belt", None, 200)
            .expect("pruned root job must not raise BridgeError");
        assert_eq!(pruned.as_ref().map(|b| b.root.as_str()), Some("p11:s13:in"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn space_fallback_for_large_mine_keeps_planned_cluster_for_smaller_inlet() {
        let mut scans = ScrapScans::iron();
        // Planned cluster A: 12x12 patch (fits 4 drills, cannot fit 19 drills), abundant 50h reserve.
        for x in 10..22 {
            for y in 0..12 {
                scans.ore.insert((x, y), 35000);
            }
        }
        // Backup cluster B: 44x44 patch (easily fits 19 drills), abundant 50h reserve.
        for x in 120..164 {
            for y in 0..44 {
                scans.ore.insert((x, y), 3000);
            }
        }
        scans.clusters = vec![
            cluster("iron-ore", [10, 0, 22, 12], 5_000_000, (16., 6.)),
            cluster("iron-ore", [120, 0, 164, 44], 5_000_000, (142., 22.)),
        ];
        let dir = std::env::temp_dir().join(format!("fai-space-fb-{}", std::process::id()));
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let mut tx = crate::world::WorldTransaction::new("planned small patch + large backup");
        tx.district_data_updates.insert(
            "_nauvis_district_plan".into(),
            json!({
                "sites":{"bus-orbit":{"feeds":{"iron-ore":{
                    "source":[16,6],"cluster_box":[10,0,22,12],"rate":11.25
                }}}}
            }),
        );
        store.commit_tx(&tx, None).unwrap();
        let ctx = scans.context_with_store(Some(store)).with_district("bus-orbit");
        let mut s = Supplier::new(ctx).unwrap();
        let ore = "iron-ore";

        // 19-drill demand cannot fit on planned cluster A -> falls back to B with fallback_kind="space".
        s.use_district_sources(None);
        let r1 = s.supply(
            "p11:s4:in", &[ore.into()], (0, 30), W, 9.375, None, &[(0, 30)],
            "instant", "transport-belt", "small-electric-pole", SupplyOpts::default(),
        ).unwrap();
        assert_eq!(r1["ok"], true, "{r1}");
        assert_eq!(s.recs["p11:s4:in"].mines[0]["cluster_box"], json!([120, 0, 164, 44]));
        assert_eq!(s.recs["p11:s4:in"].mines[0]["fallback_kind"], json!("space"));
        assert!(!s.recs["p11:s4:in"].mines[0]["source_fallback"].is_null());

        // Subsequent 4-drill demand must still target and build on the original planned cluster A.
        s.use_district_sources(None);
        assert_eq!(s.planned_sources[ore].patch, Some(crate::core::BoxI::new(10, 0, 22, 12)));
        let r2 = s.supply(
            "p12:s2:in", &[ore.into()], (0, 6), W, 1.875, None, &[(0, 0)],
            "instant", "transport-belt", "small-electric-pole", SupplyOpts::default(),
        ).unwrap();
        assert_eq!(r2["ok"], true, "{r2}");
        assert_eq!(s.recs["p12:s2:in"].mines[0]["cluster_box"], json!([10, 0, 22, 12]));
        assert!(s.recs["p12:s2:in"].mines[0]["source_fallback"].is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn direct_win_while_comparing_still_builds_reserved_drills() {
        let mut scans = ScrapScans::iron();
        for x in 110..134 {
            for y in 0..24 {
                scans.ore.insert((x, y), 10000);
            }
        }
        scans.clusters = vec![cluster("iron-ore", [110, 0, 134, 24], 5_000_000, (122., 12.))];
        let dir = std::env::temp_dir().join(format!("fai-cmp-res-{}", std::process::id()));
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let mut tx = crate::world::WorldTransaction::new("planned coal-like shared field");
        tx.district_data_updates.insert(
            "_nauvis_district_plan".into(),
            json!({
                "sites":{"bus-orbit":{"feeds":{"iron-ore":{
                    "source":[122,12],"cluster_box":[110,0,134,24],"rate":1.31
                }}}}
            }),
        );
        store.commit_tx(&tx, None).unwrap();
        let ctx = scans.context_with_store(Some(store)).with_district("bus-orbit");
        let mut s = Supplier::new(ctx).unwrap();
        let ore = "iron-ore";

        // First root on the west side with spare capacity (2 drills = 1.0/s, load = 0.675/s, spare = 0.325/s).
        s.use_district_sources(None);
        let root_opts = SupplyOpts {
            reserve: IndexMap::from([(ore.into(), 0.325)]),
            ..Default::default()
        };
        let r1 = s.supply(
            "p11:s13:in", &[ore.into()], (0, 12), W, 0.675, None, &[(0, 0)],
            "instant", "transport-belt", "small-electric-pole", root_opts,
        ).unwrap();
        assert_eq!(r1["ok"], true, "{r1}");
        assert_eq!(s.recs["p11:s13:in"].mines[0]["drills"], 2);

        // Second inlet right beside the east edge of the cluster: tap is feasible (comparing=true),
        // direct leg wins by distance, and the new direct root must include reserve (0.068 + 0.5675 -> 2 drills).
        s.use_district_sources(None);
        let fields = s.tap_fields(ore, 0.068, (146, 12)).unwrap();
        assert!(!fields.is_empty(), "expected tappable root field");
        let cand = s.branch(ore, 0.068, fields[0], (146, 12), E, &[], &TS::default(), "transport-belt", None, i64::MAX).unwrap();
        assert!(cand.is_some(), "expected comparing=true branch candidate before direct comparison");
        let cmp_opts = SupplyOpts {
            reserve: IndexMap::from([(ore.into(), 0.5675)]),
            ..Default::default()
        };
        let r2 = s.supply(
            "p12:s2:in", &[ore.into()], (146, 12), E, 0.068, None, &[(146, 0)],
            "instant", "transport-belt", "small-electric-pole", cmp_opts,
        ).unwrap();
        assert_eq!(r2["ok"], true, "{r2}");
        let m2 = &s.recs["p12:s2:in"].mines[0];
        assert!(m2["tap"].is_null(), "expected direct win over tap, got {m2}");
        assert_eq!(m2["drills"], 2, "direct root must include extra_r reserve when comparing=true: {m2}");
        assert!(s.recs["p12:s2:in"].feeds[ore].cap >= 1.0 - 1e-6);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn planned_source_avoids_short_lived_edge_when_richer_spot_exists_on_same_patch() {
        let mut scans = ScrapScans::iron();
        // Planned patch [10,0,34,24]: thin west edge (x<16, ~2500 under 1 drill < 8h need)
        // and rich interior (x>=16, ~125000 under 1 drill >= 8h need).
        for x in 10..34 {
            for y in 0..24 {
                let amt = if x < 16 { 100 } else { 5000 };
                scans.ore.insert((x, y), amt);
            }
        }
        scans.clusters = vec![cluster("iron-ore", [10, 0, 34, 24], 5_000_000, (22., 12.))];
        let dir = std::env::temp_dir().join(format!("fai-plan-8h-{}", std::process::id()));
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let mut tx = crate::world::WorldTransaction::new("planned patch with thin edge");
        tx.district_data_updates.insert(
            "_nauvis_district_plan".into(),
            json!({
                "sites":{"bus-blue":{"feeds":{"iron-ore":{
                    "source":[22,12],"cluster_box":[10,0,34,24],"rate":0.5
                }}}}
            }),
        );
        store.commit_tx(&tx, None).unwrap();
        let ctx = scans.context_with_store(Some(store)).with_district("bus-blue");
        let mut s = Supplier::new(ctx).unwrap();
        s.use_district_sources(None);
        let m = s.find_mine(&MineSpec::new("iron-ore", 1), (0, 12), &TS::default()).unwrap();
        assert!(m.info.get("source_fallback").is_none(), "must stay on planned patch");
        assert_eq!(m.info["cluster_box"], json!([10, 0, 34, 24]));
        assert!(!info_b(&m.info, "short_lived"), "must not pick short-lived edge sliver: {:?}", m.info);
        assert!(
            info_i(&m.info, "reserve") as f64 + 1e-6 >= info_f(&m.info, "required_reserve"),
            "reserve must meet 8h need on rich interior: {:?}",
            m.info
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn planned_field_too_short_for_one_mine_is_split_instead_of_abandoned() {
        // Deep enough for 50 hours at 13.5/s, but 27 drills in two rows need 42 tiles.
        let mut scans = ScrapScans::iron();
        for x in 10..40 {
            for y in 0..30 {
                scans.ore.insert((x, y), 5000);
            }
        }
        scans.clusters = vec![cluster("iron-ore", [10, 0, 40, 30], 4_500_000, (25., 15.))];
        let dir = std::env::temp_dir().join(format!("fai-plan-split-{}", std::process::id()));
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let mut tx = crate::world::WorldTransaction::new("planned patch shorter than the mine");
        tx.district_data_updates.insert(
            "_nauvis_district_plan".into(),
            json!({
                "sites":{"bus-blue":{"feeds":{"iron-ore":{
                    "source":[25,15],"cluster_box":[10,0,40,30],"rate":13.5
                }}}}
            }),
        );
        store.commit_tx(&tx, None).unwrap();
        let ctx = scans.context_with_store(Some(store)).with_district("bus-blue");
        let mut s = Supplier::new(ctx).unwrap();
        s.use_district_sources(None);
        let whole = s.find_mine(&MineSpec::new("iron-ore", 27), (0, 12), &TS::default()).unwrap_err().to_string();
        assert!(whole.contains("备用") && whole.contains("规划矿簇不可用"), "{whole}");
        let m = s.fit_mine(&MineSpec::new("iron-ore", 27), (0, 12), &TS::default()).unwrap();
        let drills = info_i(&m.info, "drills");
        assert_eq!(m.info["cluster_box"], json!([10, 0, 40, 30]));
        assert!((9..27).contains(&drills), "{:?}", m.info);
        assert!((info_f(&m.info, "rate") - drills as f64 * 0.5).abs() < 1e-6, "{:?}", m.info);
        assert!(info_f(&m.info, "rate_shortfall") > 0., "{:?}", m.info);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ore_left_counts_fields_far_apart() {
        let mut scans = ScrapScans::iron();
        let drills = [(0, 0), (900, -700)].map(|(x, y)| Entity::new("electric-mining-drill", x, y, 3, 3, 0));
        scans.ore = HashMap::from([((1, 1), 500), ((2, 1), 500), ((901, -699), 500), ((450, -350), 500)]);
        let ctx = scans.context();
        assert_eq!(Supplier::new(ctx).unwrap().ore_left(&drills, "iron-ore").unwrap(), 3);
    }

    #[test]
    fn mine_choice_prefers_lasting_field_over_near_exhausted_scrap_leftover() {
        let mut scans = ScrapScans::fulgora();
        // Near field: 45 tiles (15x3) holding exactly the live game's 68,203 leftover scrap.
        // Requested rate is 2/s (two electric drills): the old 8h horizon needed only 57,600
        // and accepted it, while the ~790-pack measured-ratio horizon needs ~137,700.
        let mut near_total = 0i64;
        for y in 0..3 {
            for x in 1..=15 {
                let amount = if (x, y) == (15, 2) { 1499 } else { 1516 };
                scans.ore.insert((x, y), amount);
                near_total += amount;
            }
        }
        assert_eq!(near_total, 68_203);
        // Farther field: 27 tiles (9x3) holding 162,000 scrap; two drills cover 24 tiles
        // (144,000 scrap), enough for both the old 8h and measured-ratio research horizons.
        for y in 0..3 {
            for x in 120..129 {
                scans.ore.insert((x, y), 6_000);
            }
        }
        scans.clusters = vec![
            cluster("scrap", [0, 0, 20, 10], 68_203, (8.0, 2.0)),
            cluster("scrap", [115, 0, 135, 10], 162_000, (124.0, 2.0)),
        ];
        let ctx = scans.context();
        let supplier = Supplier::new(ctx).unwrap();
        let spec = MineSpec::new("scrap", 2);
        let mine = supplier.find_mine(&spec, (0, 0), &TS::default()).unwrap();
        assert_eq!(info_i(&mine.info, "reserve"), 162_000, "chosen mine: {:?}", mine.info);
        assert_eq!(info_i(&mine.info, "drills"), 2);
        assert!(!info_b(&mine.info, "short_lived"), "rich field should not be short-lived: {:?}", mine.info);
        assert!(info_f(&mine.info, "required_reserve") > 130_000.0);
        assert_eq!(mine.info.get("cluster_box").and_then(|v| v.as_array()).map(|v| v.iter().map(|x| x.as_i64().unwrap()).collect::<Vec<_>>()), Some(vec![115, 0, 135, 10]));
    }

    #[test]
    fn route_refuses_oil_ocean_shallow_across_12_tiles_but_tunnels_narrow_gaps() {
        for width in [1i64, 4] {
            let mut scans = ScrapScans::fulgora();
            scans.oil_columns = Some((20, 20 + width - 1));
            let ctx = scans.context();
            let supplier = Supplier::new(ctx).unwrap();
            let path = supplier
                .route(
                    "transport-belt",
                    (5, 10),
                    E,
                    (45, 10),
                    E,
                    &[],
                    &TS::default(),
                    true,
                    true,
                    None,
                    false,
                    None,
                    None,
                )
                .unwrap_or_else(|e| panic!("width {width} is bridgeable by underground-belt: {e}"));
            assert!(
                path.iter().any(|e| e.name == "underground-belt"),
                "width {width} should route an underground-belt under the shallow oil"
            );
            assert!(
                path.iter().all(|e| !(20..20 + width).contains(&e.x) || e.name == "underground-belt" || e.name == "transport-belt" || !e.tiles().any(|t| (20..20 + width).contains(&t.0))),
                "width {width}: no placed entity may sit on an oil tile"
            );
            // Underground endpoints are on land, not on oil-ocean-shallow.
            for e in path.iter().filter(|e| e.name == "underground-belt") {
                assert!(!(20..20 + width).contains(&e.x), "width {width}: underground endpoint on oil: {e:?}");
            }
        }
        for width in [5i64, 12] {
            let mut scans = ScrapScans::fulgora();
            scans.oil_columns = Some((20, 20 + width - 1));
            let ctx = scans.context();
            let supplier = Supplier::new(ctx).unwrap();
            let err = supplier
                .route(
                    "transport-belt",
                    (5, 10),
                    E,
                    (45, 10),
                    E,
                    &[],
                    &TS::default(),
                    true,
                    true,
                    None,
                    false,
                    None,
                    None,
                )
                .expect_err("transport-belt cannot cross a 5/12-tile oil-ocean-shallow gap")
                .to_string();
            assert!(err.contains("oil-ocean-shallow"), "width {width}: {err}");
            assert!(err.contains("water_tile"), "width {width}: {err}");
            assert!(err.contains("max_distance"), "width {width}: {err}");
            assert!(err.contains("foundation"), "width {width}: {err}");
            assert!(err.contains("elevated-rail"), "width {width}: {err}");
            assert!(err.contains("rail-support-foundations"), "width {width}: {err}");
            assert!(err.contains("地面铁轨"), "width {width}: {err}");
        }
        let mut land = ScrapScans::fulgora();
        land.oil_columns = None;
        let ctx = land.context();
        let supplier = Supplier::new(ctx).unwrap();
        assert!(
            supplier
                .route(
                    "transport-belt",
                    (5, 10),
                    E,
                    (45, 10),
                    E,
                    &[],
                    &TS::default(),
                    true,
                    true,
                    None,
                    false,
                    None,
                    None
                )
                .is_ok(),
            "control route on dry land should succeed"
        );
    }

    #[test]
    fn extend_marks_unreachable_lasting_field_and_reports_short_lived_bridge() {
        let mut scans = ScrapScans::fulgora();
        for y in 0..3 {
            for x in 1..=14 {
                let amount = if (x, y) == (14, 2) { 1619 } else { 1624 };
                scans.ore.insert((x, y), amount);
            }
        }
        for y in 0..3 {
            for x in 120..138 {
                scans.ore.insert((x, y), 3_000);
            }
        }
        scans.clusters = vec![
            cluster("scrap", [0, 0, 20, 10], 68_203, (8.0, 2.0)),
            cluster("scrap", [115, 0, 145, 10], 162_000, (129.0, 2.0)),
        ];
        // Twelve-tile shallow oil strip separates the lasting field from the old leg
        // (beyond turbo underground max distance 11 too).
        scans.oil_columns = Some((40, 51));
        let ctx = scans.context();
        let mut supplier = Supplier::new(ctx).unwrap();
        let mut old_belt = Entity::new("transport-belt", 0, 0, 1, 1, E);
        old_belt.role = "mine".into();
        let rec = SupplyRec {
            id: "p2:s1-recycle:in".into(),
            items: vec!["scrap".into()],
            target: (0, 0),
            d: E,
            entities: vec![old_belt],
            job: Some(1),
            mines: vec![json!({"item": "scrap", "drills": 5})],
            feeds: IndexMap::from([("scrap".into(), Feed {
                tiles: vec![(0, 0)],
                cap: 5.0,
                load: 5.0,
                parent: None,
                tappable: true,
            })]),
            fluid: None,
        };
        supplier.recs.insert(rec.id.clone(), rec);
        let out = supplier
            .extend(
                "p2:s1-recycle:in",
                "scrap",
                &[],
                "instant",
                "transport-belt",
                "small-electric-pole",
                "electric-mining-drill",
                None,
                3,
                6,
                false,
            )
            .unwrap();
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["short_lived"], true, "must not report plain ok=true: {out}");
        let ticks = out["lifetime_ticks"].as_i64().unwrap();
        let required_ticks = out["required_ticks"].as_i64().unwrap();
        assert!(ticks > 0 && ticks < required_ticks, "{out}");
        assert_eq!(out["nearest_reachable_lasting_field"], Value::Null, "{out}");
        assert_eq!(out["nearest_lasting_field"]["amount"], 162_000, "{out}");
        let why = out["lasting_field_error"].as_str().unwrap_or("");
        assert!(why.contains("oil-ocean-shallow"), "{out}");
        assert!(why.contains("water_tile"), "{out}");
        assert!(why.contains("162000"), "{out}");
        assert!(out["warning"].as_str().unwrap_or("").contains("oil-ocean-shallow"), "{out}");
        let rec = supplier.recs.get("p2:s1-recycle:in").unwrap();
        let last = rec.mines.last().unwrap();
        assert_eq!(last["short_lived"], true, "{last}");
        assert_eq!(last["lifetime_ticks"], ticks, "{last}");
        assert_eq!(last["extends"], true, "{last}");
    }

    #[test]
    fn running_low_counts_overlapping_old_and_new_mine_areas_once() {
        let mut scans = ScrapScans::fulgora();
        scans.ore.insert((11, 11), 68_203);
        let ctx = scans.context();
        let mut supplier = Supplier::new(ctx).unwrap();
        let mut old = Entity::new("electric-mining-drill", 10, 10, 3, 3, 0);
        old.role = "drill".into();
        let mut new = old.clone();
        new.y = 11; // overlapping mining area
        let rec = SupplyRec {
            id: "p2:s1-recycle:in".into(),
            items: vec!["scrap".into()],
            target: (0, 0),
            d: E,
            entities: vec![old, new],
            job: Some(1),
            mines: vec![json!({"item": "scrap", "drills": 1}), json!({"item": "scrap", "drills": 1, "extends": true})],
            feeds: IndexMap::from([("scrap".into(), Feed {
                tiles: vec![(0, 0)],
                cap: 10.0,
                load: 10.0,
                parent: None,
                tappable: true,
            })]),
            fluid: None,
        };
        supplier.recs.insert(rec.id.clone(), rec);
        let rows = supplier.running_low().unwrap();
        let row = rows.iter().find(|r| r["id"] == "p2:s1-recycle:in").expect("low row");
        assert_eq!(row["reserve"], 68_203, "overlap must not be double counted: {row}");
        assert_eq!(row["short_lived"], true, "{row}");
        let (_, shorts) = supplier.running_life_reports().unwrap();
        assert!(
            shorts.iter().any(|r| r["id"] == "p2:s1-recycle:in" && r["reserve"] == 68_203),
            "short_lived report must also list it: {shorts:?}"
        );
    }

    #[test]
    fn a_mine_faster_than_one_lane_has_drills_on_both_sides() {
        let mut scans = ScrapScans::fulgora();
        scans.research = json!({});
        scans.ore = (0..40).flat_map(|y| (0..40).map(move |x| ((x, y), 5_000))).collect();
        scans.clusters = vec![cluster("scrap", [0, 0, 40, 40], 8_000_000, (20.0, 20.0))];
        let supplier = Supplier::new(scans.context()).unwrap();
        // A fast belt takes 15 per second on each lane.
        for (drill, drills, sides) in [(BIG_DRILL, 3, 1), (BIG_DRILL, 4, 2), ("electric-mining-drill", 4, 1)] {
            let spec = MineSpec { drill: drill.into(), belt: "fast-transport-belt".into(), ..MineSpec::new("scrap", drills) };
            let mine = supplier.find_mine(&spec, (-10, 20), &TS::default()).unwrap();
            let faces: HashSet<i64> = mine.entities.iter().filter(|e| e.role == "drill").map(|e| e.d).collect();
            assert_eq!(faces.len(), sides, "{drill} {drills}");
        }
        // Ten tiles are too narrow for two rows that stand on ore, but both rows reach it.
        for (amount, sides) in [(5_000, 2), (100, 1)] {
            scans.ore = (0..40).flat_map(|y| (15..25).map(move |x| ((x, y), amount))).collect();
            let supplier = Supplier::new(scans.context()).unwrap();
            let spec = MineSpec { drill: BIG_DRILL.into(), belt: "fast-transport-belt".into(), ..MineSpec::new("scrap", 4) };
            let mine = supplier.find_mine_uncached(&spec, (-10, 20), &TS::default()).unwrap();
            let faces: HashSet<i64> = mine.entities.iter().filter(|e| e.role == "drill").map(|e| e.d).collect();
            assert_eq!(faces.len(), sides, "{amount}: {:?}", mine.info);
        }
        // A near field with room for both rows does not win over a narrow one that lasts.
        scans.ore = (0..40).flat_map(|y| (0..30).map(move |x| ((x, y), 100)).chain((60..66).map(move |x| ((x, y), 50_000)))).collect();
        scans.clusters = vec![
            cluster("scrap", [0, 0, 30, 40], 120_000, (15.0, 20.0)),
            cluster("scrap", [60, 0, 66, 40], 12_000_000, (63.0, 20.0)),
        ];
        let supplier = Supplier::new(scans.context()).unwrap();
        let spec = MineSpec { drill: BIG_DRILL.into(), belt: "fast-transport-belt".into(), ..MineSpec::new("scrap", 4) };
        let mine = supplier.find_mine_uncached(&spec, (-10, 20), &TS::default()).unwrap();
        assert_eq!(mine.info["short_lived"], json!(false), "{:?}", mine.info);
    }

    #[test]
    fn a_short_field_is_refused_while_a_lasting_one_lies_across_the_sea() {
        let mut scans = ScrapScans::fulgora();
        scans.research = json!({});
        for y in 0..12 {
            for x in 1..=14 {
                scans.ore.insert((x, y), 400);
            }
            for x in 120..138 {
                scans.ore.insert((x, y), 9_000);
            }
        }
        let near = cluster("scrap", [0, 0, 20, 12], 67_200, (8.0, 6.0));
        let far = cluster("scrap", [115, 0, 145, 12], 1_944_000, (129.0, 6.0));
        scans.oil_columns = Some((40, 51));
        let supply = |clusters: Vec<Json>, lasting: bool| {
            let mut scans = scans.clone();
            scans.clusters = clusters;
            scans.builds = Default::default();
            let mut supplier = Supplier::new(scans.context()).unwrap();
            let opts = SupplyOpts { lasting, ..Default::default() };
            let out = supplier.supply("p1:s1:in", &["scrap".into()], (-10, 6), W, 5.0, None, &[(-12, 6)],
                "instant", "transport-belt", "small-electric-pole", opts).unwrap();
            (out, scans.builds.load(Ordering::Relaxed))
        };
        let (out, builds) = supply(vec![near.clone(), far.clone()], true);
        assert!(out["reason"].as_str().unwrap_or("").starts_with(SHORT_FIELD), "{out}");
        assert_eq!((&out["ok"], builds), (&json!(false), 0));
        // The short field is used as the last resort, or when there is no better one.
        for (clusters, lasting) in [(vec![near.clone(), far], false), (vec![near], true)] {
            let (out, builds) = supply(clusters, lasting);
            assert_eq!((&out["ok"], builds), (&json!(true), 1), "{out}");
            assert_eq!(out["mines"][0]["short_lived"], true, "{out}");
        }
    }

    #[test]
    fn scrap_drill_tier_fallback_is_short_lived_below_requested_rate() {
        let mut scans = ScrapScans::fulgora();
        // A single rich ore tile can support at most two drill mining areas, never the
        // five electric drills requested for 5/s; the tier fallback must be marked short-lived.
        scans.ore.insert((11, 11), 300_000);
        scans.clusters = vec![cluster("scrap", [0, 0, 30, 30], 300_000, (11.5, 11.5))];
        let ctx = scans.context();
        let supplier = Supplier::new(ctx).unwrap();
        let spec = MineSpec::new("scrap", 5);
        let mine = supplier.fit_mine_opt(&spec, (0, 0), &TS::default(), false).unwrap();
        assert!(info_i(&mine.info, "drills") < 5, "tier fallback should reduce drills: {:?}", mine.info);
        assert_eq!(info_b(&mine.info, "short_lived"), true, "{:?}", mine.info);
        assert!(info_f(&mine.info, "rate_shortfall") > 1.9, "{:?}", mine.info);
        assert_eq!(info_i(&mine.info, "reserve"), 300_000, "{:?}", mine.info);
    }

    #[test]
    fn measured_scrap_ratio_matches_live_samples_and_790_pack_need() {
        for (used, made) in [(29_739.0, 170.6), (5_135.0, 30.0)] {
            let raw = json!({
                "production": {
                    "scrap": {"used": used},
                    "electromagnetic-science-pack": {"made": made}
                }
            });
            let ratio = scrap_ratio_from_production(&raw).expect("measured production ratio");
            assert!((ratio - 172.0).abs() < 4.0, "used={used} made={made} ratio={ratio}");
            let need = ratio * 790.0;
            assert!((130_000.0..=142_000.0).contains(&need), "need for 790 packs: {need}");
        }
        // Live fifty_hours values are per-minute averages: 44.4457 and 0.2540.
        // The old one-decimal rounded output was 44.4 / 0.3 = 148, not ~175.
        let rate = scrap_ratio_from_production(&json!({
            "production": {
                "scrap": {"used": 44.4457},
                "electromagnetic-science-pack": {"made": 0.2540}
            }
        }))
        .expect("unrounded rate ratio");
        assert!((rate - 175.0).abs() < 2.0, "rate ratio={rate}");
        let fallback = theoretical_scrap_per_pack(&crate::rules::gamedata::bundled_space_age())
            .expect("full recipe tree fallback");
        assert!(fallback > 172.0 && fallback < 400.0, "conservative fallback={fallback}");
    }

    #[test]
    fn scrap_research_lifetime_uses_measured_ratio_not_holmium_only() {
        let scans = ScrapScans::fulgora();
        let ctx = scans.context();
        let supplier = Supplier::new(ctx).unwrap();
        let need = supplier.research_scrap_need().expect("active electromagnetic research");
        assert!((130_000.0..=142_000.0).contains(&need), "unexpected scrap need {need}");
    }

    #[test]
    fn iron_ore_repair_keeps_near_2h_8h_field_when_far_field_costs_more() {
        let mut scans = ScrapScans::iron();
        // Near field: 27 tiles of 740 = 19,980 iron ore (between 2h and 8h for 2 drills).
        let mut near_total = 0i64;
        for y in 0..3 {
            for x in 1..=9 {
                scans.ore.insert((x, y), 740);
                near_total += 740;
            }
        }
        assert_eq!(near_total, 19_980);
        // Farther field: 27 tiles of 2,000; costs much more than 1.5x the near site.
        for y in 0..3 {
            for x in 120..129 {
                scans.ore.insert((x, y), 2_000);
            }
        }
        scans.clusters = vec![
            cluster("iron-ore", [0, 0, 20, 10], 19_980, (5.0, 2.0)),
            cluster("iron-ore", [115, 0, 135, 10], 54_000, (124.0, 2.0)),
        ];
        let ctx = scans.context();
        let supplier = Supplier::new(ctx).unwrap();
        let spec = MineSpec::new("iron-ore", 2);
        let mine = supplier.find_mine(&spec, (0, 0), &TS::default()).unwrap();
        assert_eq!(
            mine.info.get("cluster_box").and_then(|v| v.as_array()).map(|v| v.iter().map(|x| x.as_i64().unwrap()).collect::<Vec<_>>()),
            Some(vec![0, 0, 20, 10]),
            "ordinary ore must keep the near 2h-8h site as at 94da584: {:?}",
            mine.info
        );
        assert!(info_i(&mine.info, "reserve") >= 7_200 && info_i(&mine.info, "reserve") < 28_800);
    }

    fn real_map_context_with_store(
        map: Arc<RealMap>,
        research: Json,
        cluster_filter: Option<[i64; 4]>,
        store: Option<Arc<crate::world::WorldStore>>,
        builds: Arc<AtomicUsize>,
    ) -> LogisticsContext {
        let settings = Arc::new(RwLock::new(Settings {
            surface: "fulgora".into(),
            ..Settings::default()
        }));
        let bridge: Arc<dyn Bridge> = Arc::new(RealMapBridge { map, research, cluster_filter, builds });
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(fast_belt_tech()),
        ));
        LogisticsContext::new(settings, perception, store, None, None)
    }

    fn real_map_context(
        map: Arc<RealMap>,
        research: Json,
        cluster_filter: Option<[i64; 4]>,
    ) -> LogisticsContext {
        real_map_context_with_store(map, research, cluster_filter, None, Arc::new(AtomicUsize::new(0)))
    }

    #[test]
    fn real_map_repair_crosses_shallow_oil_with_fast_underground() {
        let map = Arc::new(RealMap::load());
        let ctx = real_map_context(map.clone(), real_map_research(790.0), None);
        let mut supplier = Supplier::new(ctx).unwrap();
        let rec = real_map_old_supply_rec(&map);
        let sid = rec.id.clone();
        let old_len = rec.entities.len();
        supplier.recs.insert(sid.clone(), rec);
        let out = supplier
            .extend(
                &sid,
                "scrap",
                &[],
                "instant",
                "fast-transport-belt",
                "small-electric-pole",
                "electric-mining-drill",
                None,
                3,
                6,
                false,
            )
            .unwrap();
        let rec = supplier.recs.get(&sid).unwrap();
        let new_ents = &rec.entities[old_len..];
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["short_lived"], false, "{out}");
        assert_eq!(out["belt"], "fast-transport-belt", "{out}");
        let drills: Vec<&Entity> = new_ents.iter().filter(|e| e.name == "electric-mining-drill").collect();
        assert_eq!(drills.len(), 8, "drills={}", drills.len());
        let reserve = out["reserve"].as_f64().unwrap_or(0.0);
        let required = out["required_reserve"].as_f64().unwrap_or(f64::INFINITY);
        assert!(reserve >= required, "reserve={reserve} required={required} out={out}");
        assert!(required > 130_000.0 && required < 142_000.0, "required={required}");
        for d in &drills {
            let (cx, cy) = d.center();
            assert!(470.0 <= cx && cx <= 559.0 && 326.0 <= cy && cy <= 419.0,
                "drill outside southern lasting field: {} at ({cx},{cy})", d.name);
        }
        // The fast underground pair must tunnel under the 5-tile shallow oil strip at y=292.
        let mut crossing = None;
        for e in new_ents.iter().filter(|e| e.name == "fast-underground-belt" && e.ug.as_deref() == Some("input")) {
            let (dx, dy) = match e.d {
                0 => (0, -1),
                4 => (1, 0),
                8 => (0, 1),
                12 => (-1, 0),
                _ => continue,
            };
            for k in 2..=10 {
                let exit = (e.x + dx * k, e.y + dy * k);
                if new_ents.iter().any(|o| {
                    o.name == "fast-underground-belt"
                        && o.ug.as_deref() == Some("output")
                        && o.tile() == exit
                }) {
                    if (1..k).any(|j| {
                        let t = (e.x + dx * j, e.y + dy * j);
                        map.terrain(t) == b'O' || map.terrain(t) == b'D'
                    }) {
                        crossing = Some((e.x, e.y, exit.0, exit.1));
                    }
                }
            }
        }
        assert!(crossing.is_some(), "expected a fast-underground pair crossing the shallow oil: {out}");
        // No new entity may collide with cliffs or player/blocking entities; neutral
        // simple-entity ruins are clearable by the real builder (builder.lua clear_naturals)
        // and are counted explicitly.
        let new_tiles: HashSet<Tile> = new_ents.iter().flat_map(|e| e.tiles()).collect();
        for e in new_ents {
            for t in e.tiles() {
                assert!(
                    !map.occupied.contains(&t),
                    "new {} at {:?} collides with a cliff/entity at {t:?}",
                    e.name, (e.x, e.y)
                );
                assert!(
                    matches!(map.terrain(t), b'.' | b'T'),
                    "new {} at {:?} is on non-land tile {t:?} ({:?})",
                    e.name, (e.x, e.y), map.terrain(t) as char
                );
            }
        }
        let mut cleared: BTreeMap<&str, usize> = BTreeMap::new();
        let mut cleared_entities = 0usize;
        for r in &map.ruins {
            let hit = (r.l..r.r).any(|x| (r.t..r.b).any(|y| new_tiles.contains(&(x, y))));
            if hit {
                cleared_entities += 1;
                *cleared.entry(r.name.as_str()).or_default() += 1;
            }
        }
        let cleared_tiles = new_tiles.iter().filter(|t| map.terrain(**t) == b'T').count();
        println!("REAL_MAP_REPAIR cleared_ruins={} cleared_tiles={} breakdown={:?}", cleared_entities, cleared_tiles, cleared);
        assert!(cleared_entities < 20, "layout clears too many ruins: {cleared_entities} {cleared:?}");
        let mut items: BTreeMap<&str, usize> = BTreeMap::new();
        for e in new_ents {
            *items.entry(e.name.as_str()).or_default() += 1;
        }
        println!(
            "REAL_MAP_REPAIR belt={} belt_length={} underground_pairs={} drills={} rate={} reserve={} required_reserve={} mine_clearable_tiles={} crossing={:?} items={:?} missing={}",
            out["belt"], out["belt_length"], out["underground_pairs"], out["drills"], out["rate"],
            out["reserve"], out["required_reserve"], out["clearable_tiles"], crossing, items, out["missing"]
        );
    }

    #[test]
    fn old_field_bridge_drills_cover_the_richest_remaining_tiles() {
        let map = Arc::new(RealMap::load());
        // Only the old-field clusters (x470..570, y135..175); the map is already crowded
        // with the old mine, so drill-tier fallback may select fewer than five drills.
        let ctx = real_map_context(map.clone(), real_map_research(790.0), Some([470, 135, 570, 175]));
        let supplier = Supplier::new(ctx).unwrap();
        let spec = MineSpec::new("scrap", 5);
        let mine = supplier.fit_mine_opt(&spec, (548, 160), &TS::default(), false).unwrap();
        assert_eq!(info_b(&mine.info, "short_lived"), true, "{:?}", mine.info);
        let drills: Vec<&Entity> = mine.entities.iter().filter(|e| e.role == "drill").collect();
        assert!(!drills.is_empty());
        let mut covered: HashSet<Tile> = HashSet::new();
        for d in &drills {
            covered.extend(supplier.mining_area(d));
        }
        let cluster = mine.info.get("cluster_box").and_then(|v| v.as_array()).unwrap();
        let (bx0, by0, bx1, by1) = (
            cluster[0].as_i64().unwrap(), cluster[1].as_i64().unwrap(),
            cluster[2].as_i64().unwrap(), cluster[3].as_i64().unwrap(),
        );
        let (richest_tile, richest) = map
            .scrap_map
            .iter()
            .filter(|((x, y), _)| bx0 <= *x && *x < bx1 && by0 <= *y && *y < by1)
            .max_by_key(|(_, amount)| **amount)
            .map(|(t, amount)| (*t, *amount))
            .expect("scrap in bridge cluster");
        assert!(
            covered.contains(&richest_tile),
            "drills must cover richest tile {richest_tile:?} worth {richest}: drills={drills:?} reserve={} info={:?}",
            info_i(&mine.info, "reserve"), mine.info
        );
        assert!(info_i(&mine.info, "reserve") >= 20_000, "rich bridge placement reserve: {:?}", mine.info);
        println!(
            "OLD_FIELD_BRIDGE reserve={} drills={} rate={} richest_tile={:?} amount={} positions={:?}",
            info_i(&mine.info, "reserve"), info_i(&mine.info, "drills"), info_f(&mine.info, "rate"),
            richest_tile, richest, drills.iter().map(|d| d.center()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn repair_tries_faster_unlocked_belt_tier_across_five_tile_oil_gap() {
        let mut scans = ScrapScans::fulgora();
        for y in 0..3 {
            for x in 30..60 {
                scans.ore.insert((x, y), 4_000);
            }
        }
        scans.clusters = vec![cluster("scrap", [28, 0, 64, 10], 360_000, (45.0, 1.5))];
        // Five-tile oil strip between the old feed at x=0 and the lasting field x>=30.
        scans.oil_columns = Some((10, 14));
        let ctx = scans.context();
        let mut supplier = Supplier::new(ctx).unwrap();
        let mut old_belt = Entity::new("fast-transport-belt", 0, 0, 1, 1, E);
        old_belt.role = "mine".into();
        let rec = SupplyRec {
            id: "p2:s1-recycle:in".into(),
            items: vec!["scrap".into()],
            target: (0, 0),
            d: E,
            entities: vec![old_belt],
            job: Some(1),
            mines: vec![json!({"item": "scrap", "drills": 5})],
            feeds: IndexMap::from([("scrap".into(), Feed {
                tiles: vec![(0, 0)],
                cap: 8.0,
                load: 8.0,
                parent: None,
                tappable: true,
            })]),
            fluid: None,
        };
        supplier.recs.insert(rec.id.clone(), rec);
        let out = supplier
            .extend(
                "p2:s1-recycle:in", "scrap", &[], "instant",
                "transport-belt", "small-electric-pole", "electric-mining-drill",
                None, 3, 6, false,
            )
            .unwrap();
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["belt"], "fast-transport-belt", "must retry faster unlocked tier: {out}");
        assert_eq!(out["short_lived"], false, "{out}");
        let rec = supplier.recs.get("p2:s1-recycle:in").unwrap();
        assert!(
            rec.entities.iter().any(|e| e.name == "fast-underground-belt" && e.ug.as_deref() == Some("input")),
            "repair must place a fast-underground pair across the 5-tile gap"
        );
    }

    fn seed_old_ore(scans: &mut ScrapScans, drill: &Entity, total: i64) {
        let data = crate::rules::gamedata::bundled_space_age();
        let area = mining_area(drill, &data);
        let n = area.len() as i64;
        assert!(n > 0);
        for (i, tile) in area.into_iter().enumerate() {
            let amount = if i == 0 { total - (total / n) * (n - 1) } else { total / n };
            scans.ore.insert(tile, amount);
        }
    }

    fn seed_iron_line(id: &str, load: f64, cap: f64, old_drill: Entity) -> SupplyRec {
        let old_belt = Entity::new("transport-belt", 20, 10, 1, 1, E);
        let mut old_belt = old_belt;
        old_belt.role = "mine".into();
        let drill_count = 1;
        let mut entities = vec![old_drill];
        entities.push(old_belt);
        SupplyRec {
            id: id.into(),
            items: vec!["iron-ore".into()],
            target: (20, 10),
            d: E,
            entities,
            job: Some(1),
            mines: vec![json!({"item": "iron-ore", "drills": drill_count})],
            feeds: IndexMap::from([("iron-ore".into(), Feed {
                tiles: vec![(20, 10)],
                cap,
                load,
                parent: None,
                tappable: true,
            })]),
            fluid: None,
        }
    }

    fn run_check_world(scans: &ScrapScans, rec: SupplyRec, checks: usize) -> (usize, Vec<Json>) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-mine-check-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::world::WorldStore::new(&dir, &scans.surface);
        let mut tx = crate::world::WorldTransaction::new("seed-old-line");
        tx.district_data_updates.insert(
            "_logistics_supply:bus-main".into(),
            json!({rec.id.clone(): serde_json::to_value(&rec).unwrap()}),
        );
        store.commit(&tx, Some(&scans.surface)).unwrap();
        let ctx = scans.context_with_store(Some(store));
        let mut results = Vec::new();
        for _ in 0..checks {
            results.push(crate::execution::mining::check(&ctx, true, Some("instant")).unwrap());
        }
        let builds = scans.builds.load(Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir);
        (builds, results)
    }

    #[test]
    fn check_repair_does_not_build_for_short_lived_iron_line_above_low_life() {
        let mut scans = ScrapScans::iron();
        let mut old_drill = Entity::new("electric-mining-drill", 10, 10, 3, 3, 0);
        old_drill.role = "drill".into();
        // 54,000 iron ore under the old drill at use rate min(6.88, 3.0) = 3/s is 5 h of ore.
        seed_old_ore(&mut scans, &old_drill, 54_000);
        for y in 1..8 {
            for x in 40..99 {
                scans.ore.insert((x, y), 1_000);
            }
        }
        scans.clusters = vec![cluster("iron-ore", [38, 0, 102, 10], 59 * 7 * 1_000, (69.0, 4.0))];
        let rec = seed_iron_line("iron-long", 6.88, 3.0, old_drill);
        let (builds, results) = run_check_world(&scans, rec, 4);
        assert_eq!(builds, 0, "short-lived iron report must not trigger repair: {results:?}");
        for result in &results {
            assert!(result["low"].as_array().unwrap().is_empty(), "5 h > LOW_LIFE_H: {result}");
            assert!(
                result["short_lived"].as_array().unwrap().iter().any(|row| row["item"] == "iron-ore"),
                "short-lived report should still exist: {result}"
            );
        }
    }

    #[test]
    fn drill_life_counts_each_drill_by_itself() {
        let areas = vec![vec![(0, 0), (1, 0)], vec![(1, 0), (2, 0)], vec![(9, 9)]];
        let ore = HashMap::from([((0, 0), 100), ((1, 0), 60), ((2, 0), 10)]);
        assert_eq!(drill_reserves(&areas, &ore), vec![130.0, 40.0, 0.0]);
        // Ten drills of 0.5/s for a load of 5/s: two are dry, one lasts 5 h, seven 20 h.
        let mut lives = vec![(0.5, 20.0); 7];
        lives.extend([(0.5, 0.0), (0.5, 0.0), (0.5, 5.0)]);
        let f = fading(&lives, 5.0).unwrap();
        assert_eq!((f.dry, f.fading, f.live_rate, f.top_up), (2, 2, 4.0, 1.5));
        assert!(fading(&lives, 4.0).is_none(), "the drills that last still carry this load");
        assert!(fading(&[(0.5, 3.0); 4], 5.0).is_none(), "nothing runs dry within two hours");
        assert_eq!(full_rate_hours(&[(0.5, 1.0), (0.5, 3.0), (0.5, 9.0), (0.5, 9.0)], 1.5), 3.0);
        assert_eq!(full_rate_hours(&[(0.5, 6.0); 4], 9.0), 6.0, "a mine that was never big enough");
    }

    /// Ten drills in a row, `dry` of them without ore, on a line that needs all ten.
    fn fading_iron_line(scans: &mut ScrapScans, dry: i64) -> SupplyRec {
        let mut rec = seed_iron_line("iron-fade", 5.0, 5.0, Entity::new("electric-mining-drill", -90, 40, 3, 3, 0));
        rec.entities.retain(|e| e.role != "drill");
        for i in 0..10 {
            let mut drill = Entity::new("electric-mining-drill", -90 + 6 * i, 40, 3, 3, 0);
            drill.role = "drill".into();
            if i >= dry {
                seed_old_ore(scans, &drill, 60_000);
            }
            rec.entities.push(drill);
        }
        rec.mines = vec![json!({"item": "iron-ore", "drills": 10})];
        for y in 0..3 {
            for x in 30..=60 {
                scans.ore.insert((x, y), 9_000);
            }
        }
        scans.clusters = vec![cluster("iron-ore", [28, 0, 62, 10], 31 * 3 * 9_000, (45.0, 1.5))];
        rec
    }

    #[test]
    fn check_tops_up_a_line_whose_edge_drills_ran_dry() {
        let mut scans = ScrapScans::iron();
        let rec = fading_iron_line(&mut scans, 3);
        let (builds, results) = run_check_world(&scans, rec, 3);
        let low = results[0]["low"].as_array().unwrap();
        assert_eq!(low.len(), 1, "{}", results[0]);
        assert!(low[0]["hours"].as_f64().unwrap() > LOW_LIFE_H, "the field as a whole still lasts: {}", low[0]);
        assert_eq!((&low[0]["dry_drills"], &low[0]["live_rate"], &low[0]["top_up_rate"]), (&json!(3), &json!(3.5), &json!(1.5)), "{}", low[0]);
        let repaired = results[0]["repaired"].as_array().unwrap();
        assert_eq!(repaired[0]["ok"], true, "{}", results[0]);
        assert_eq!(repaired[0]["drills"], 3, "only the lost rate is added: {}", repaired[0]);
        assert_eq!(builds, 1, "one top-up settles it: {results:?}");
        assert!(results[2]["low"].as_array().unwrap().is_empty(), "{}", results[2]);
    }

    #[test]
    fn check_leaves_a_line_alone_while_all_drills_last() {
        let mut scans = ScrapScans::iron();
        let rec = fading_iron_line(&mut scans, 0);
        let (builds, results) = run_check_world(&scans, rec, 1);
        assert_eq!(builds, 0, "{results:?}");
        assert!(results[0]["low"].as_array().unwrap().is_empty(), "{}", results[0]);
    }

    #[test]
    fn topping_up_adds_to_the_rate_that_is_left() {
        let mut scans = ScrapScans::iron();
        let rec = fading_iron_line(&mut scans, 3);
        let mut supplier = Supplier::new(scans.context()).unwrap();
        supplier.recs.insert(rec.id.clone(), rec);
        assert_eq!(supplier.set_feed_cap("iron-fade", "iron-ore", 3.5), Some(5.0));
        let out = supplier.extend("iron-fade", "iron-ore", &[], "instant", "transport-belt", "small-electric-pole",
            "electric-mining-drill", Some(1.5), 3, 6, true).unwrap();
        assert_eq!(out["ok"], true, "{out}");
        assert!(out["full_rate_ticks"].as_i64().unwrap() > 0, "{out}");
        assert_eq!(supplier.recs["iron-fade"].feeds["iron-ore"].cap, 5.0);
    }

    #[test]
    fn check_repair_builds_near_8h_iron_field_once_and_stops() {
        let mut scans = ScrapScans::iron();
        let mut old_drill = Entity::new("electric-mining-drill", 10, 10, 3, 3, 0);
        old_drill.role = "drill".into();
        // Old ore is 3,000 at 1/s = 50 min, so it is in the legacy low list.
        seed_old_ore(&mut scans, &old_drill, 3_000);
        // Near field: 27 tiles * 740 = 19,980 (between 2 h and 8 h at 1/s).
        for y in 0..3 {
            for x in 30..=38 {
                scans.ore.insert((x, y), 740);
            }
        }
        // Far field: 27 tiles * 2,000 = 54,000 (8 h lasting field, costs >1.5x near + 24).
        for y in 0..3 {
            for x in 90..=98 {
                scans.ore.insert((x, y), 2_000);
            }
        }
        scans.clusters = vec![
            cluster("iron-ore", [28, 0, 42, 10], 19_980, (34.0, 1.5)),
            cluster("iron-ore", [85, 0, 105, 10], 54_000, (94.0, 1.5)),
        ];
        let rec = seed_iron_line("iron-near", 1.0, 1.0, old_drill);
        let (builds, results) = run_check_world(&scans, rec, 4);
        assert_eq!(builds, 1, "near 2-8 h field must be built once, not every check: {results:?}");
        let first_repair = results[0]["repaired"].as_array().unwrap();
        assert_eq!(first_repair.len(), 1, "{:?}", results[0]);
        let reserve = first_repair[0]["reserve"].as_i64().unwrap_or(0);
        assert!((7_200..28_800).contains(&reserve), "must choose near 2-8 h field: {:?}", first_repair[0]);
    }

    fn real_map_repair_case(
        map: &Arc<RealMap>,
        id: &str,
        load: f64,
        cap: f64,
        research: Json,
    ) -> (Json, Vec<Entity>) {
        let ctx = real_map_context(map.clone(), research, None);
        let mut supplier = Supplier::new(ctx).unwrap();
        let rec = real_map_old_supply_rec_with(map, id, load, cap);
        let sid = rec.id.clone();
        let old_len = rec.entities.len();
        supplier.recs.insert(sid.clone(), rec);
        let out = supplier
            .extend(
                &sid, "scrap", &[], "instant",
                "fast-transport-belt", "small-electric-pole", "electric-mining-drill",
                None, 3, 6, false,
            )
            .unwrap();
        let new_ents = supplier.recs.get(&sid).unwrap().entities[old_len..].to_vec();
        (out, new_ents)
    }

    fn assert_real_map_layout_clean(map: &RealMap, out: &Json, new_ents: &[Entity]) -> Option<(i64, i64, i64, i64)> {
        assert_eq!(out["ok"], true, "{out}");
        let drills: Vec<&Entity> = new_ents.iter().filter(|e| e.name == "electric-mining-drill").collect();
        for d in &drills {
            let (cx, cy) = d.center();
            assert!(470.0 <= cx && cx <= 559.0 && 326.0 <= cy && cy <= 419.0,
                "drill outside southern lasting field: {} at ({cx},{cy})", d.name);
        }
        for e in new_ents {
            for t in e.tiles() {
                assert!(!map.occupied.contains(&t), "new {} collides at {t:?}", e.name);
                assert!(matches!(map.terrain(t), b'.' | b'T'), "new {} on non-land {t:?}", e.name);
            }
        }
        let mut crossing = None;
        for e in new_ents.iter().filter(|e| e.name == "fast-underground-belt" && e.ug.as_deref() == Some("input")) {
            let (dx, dy) = match e.d {
                0 => (0, -1),
                4 => (1, 0),
                8 => (0, 1),
                12 => (-1, 0),
                _ => continue,
            };
            for k in 2..=10 {
                let exit = (e.x + dx * k, e.y + dy * k);
                if new_ents.iter().any(|o| {
                    o.name == "fast-underground-belt"
                        && o.ug.as_deref() == Some("output")
                        && o.tile() == exit
                }) {
                    if (1..k).any(|j| {
                        let t = (e.x + dx * j, e.y + dy * j);
                        map.terrain(t) == b'O' || map.terrain(t) == b'D'
                    }) {
                        crossing = Some((e.x, e.y, exit.0, exit.1));
                    }
                }
            }
        }
        assert!(crossing.is_some(), "expected fast underground crossing under shallow oil: {out}");
        crossing
    }

    fn real_ledger_store() -> (std::path::PathBuf, Arc<crate::world::WorldStore>) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-real-ledger-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(dir.join("worlds")).unwrap();
        std::fs::write(
            dir.join("worlds/fulgora.world.json"),
            include_str!("../../tests/fixtures/fulgora-real-ledger.json"),
        )
        .unwrap();
        let store = crate::world::WorldStore::new(&dir, "fulgora");
        (dir, store)
    }

    #[test]
    fn real_ledger_repair_builds_southern_mine_at_both_progresses() {
        let map = Arc::new(RealMap::load());
        for (progress, min_drills) in [(0.7039, 12), (0.266, 12)] {
            let (dir, store) = real_ledger_store();
            let builds = Arc::new(AtomicUsize::new(0));
            let ctx = real_map_context_with_store(
                map.clone(),
                real_map_research_progress(3000.0, progress),
                None,
                Some(store),
                builds.clone(),
            );
            let result = crate::execution::mining::check(&ctx, true, Some("instant")).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            let repaired = result["repaired"].as_array().cloned().unwrap_or_default();
            let mine = repaired
                .iter()
                .find(|row| row["id"] == "p2:s1-recycle:in" && row["ok"] == true)
                .unwrap_or_else(|| panic!("progress {progress}: p2 was not repaired: {result}"));
            assert!(
                mine["drills"].as_i64().unwrap_or(0) >= min_drills,
                "progress {progress}: {mine}"
            );
            assert!(mine["reserve"].as_i64().unwrap_or(0) >= 120_000, "progress {progress}: {mine}");
            assert_eq!(mine["short_lived"], true, "progress {progress}: {mine}");
            let shield = mine.get("lightning_shield").unwrap_or_else(|| panic!("progress {progress}: mine repair did not shield lightning: {mine}"));
            assert_eq!(shield["ok"], true, "progress {progress}: {shield}");
            assert!(shield["tiles"].as_u64().unwrap_or(0) >= 200, "progress {progress}: {shield}");
            assert!(
                result["lightning_shield"].as_array().is_some_and(|rows| !rows.is_empty()),
                "progress {progress}: check_mines must report lightning shield status: {result}"
            );
            assert!(builds.load(Ordering::SeqCst) >= 1, "progress {progress}");
        }
    }

    #[test]
    fn real_map_repair_matches_formal_p2_and_p3_loads() {
        let map = Arc::new(RealMap::load());
        let research = real_map_research_progress(3000.0, 0.6208);
        let (out, ents) = real_map_repair_case(&map, "p2:s1-recycle:in", 19.5556, 1.0, research.clone());
        let crossing = assert_real_map_layout_clean(&map, &out, &ents);
        let drills = ents.iter().filter(|e| e.name == "electric-mining-drill").count();
        let reserve = out["reserve"].as_i64().unwrap_or(0);
        assert_eq!(drills, 20, "p2 real load drills: {out}");
        assert_eq!(out["rate"], 20.0, "p2 real load rate: {out}");
        assert_eq!(crossing, Some((477, 293, 477, 286)), "p2 crossing: {out}");
        assert!(reserve >= 125_000, "p2 reserve={reserve} out={out}");
        println!("REAL_MAP_P2_LOAD drills={drills} rate={} reserve={} crossing={:?}", out["rate"], reserve, crossing);

        let (out3, ents3) = real_map_repair_case(&map, "p3:s1-recycle:in", 7.142857, 3.0, research);
        let crossing3 = assert_real_map_layout_clean(&map, &out3, &ents3);
        let drills3 = ents3.iter().filter(|e| e.name == "electric-mining-drill").count();
        let reserve3 = out3["reserve"].as_i64().unwrap_or(0);
        assert_eq!(drills3, 8, "p3 real load drills: {out3}");
        assert_eq!(reserve3, 160_685, "p3 reserve: {out3}");
        assert_eq!(crossing3, Some((477, 293, 477, 286)), "p3 crossing: {out3}");
        println!("REAL_MAP_P3_LOAD drills={drills3} rate={} reserve={} crossing={:?}", out3["rate"], reserve3, crossing3);
    }

    #[test]
    fn check_repair_scrap_real_load_builds_once_then_stops_while_covered() {
        let map = Arc::new(RealMap::load());
        let rec = real_map_old_supply_rec_with(&map, "p3:s1-recycle:in", 7.142857, 3.0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-scrap-check-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::world::WorldStore::new(&dir, "fulgora");
        let mut tx = crate::world::WorldTransaction::new("seed-scrap-old");
        tx.district_data_updates.insert(
            "_logistics_supply:bus-main".into(),
            json!({rec.id.clone(): serde_json::to_value(&rec).unwrap()}),
        );
        store.commit(&tx, Some("fulgora")).unwrap();
        let builds = Arc::new(AtomicUsize::new(0));
        let ctx = real_map_context_with_store(
            map.clone(),
            real_map_research(790.0),
            None,
            Some(store),
            builds.clone(),
        );
        let mut results = Vec::new();
        for _ in 0..4 {
            results.push(crate::execution::mining::check(&ctx, true, Some("instant")).unwrap());
        }
        let total = builds.load(Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(total, 1, "scrap line should build once then stay covered: {results:?}");
        let repaired = results[0]["repaired"].as_array().unwrap();
        assert_eq!(repaired.len(), 1, "first check must build: {:?}", results[0]);
        assert_eq!(repaired[0]["ok"], true, "{:?}", repaired[0]);
        assert!(
            results[1]["short_lived"].as_array().unwrap().is_empty(),
            "new mine covers remaining need, so no short-lived report/build after first check: {:?}",
            results[1]
        );
        assert!(results[1]["low"].as_array().unwrap().is_empty(), "{:?}", results[1]);

        // Formal p2 line: load 19.5556, cap 1.0, research 3000 at progress 0.6208.
        // Check 0 builds the 20-drill mine, check 1 may repair the legacy <2h low line,
        // then checks 2..5 must not build once reserve covers the need.
        let rec2 = real_map_old_supply_rec_with(&map, "p2:s1-recycle:in", 19.5556, 1.0);
        let stamp2 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir2 = std::env::temp_dir().join(format!("fai-scrap-check-p2-{}-{stamp2}", std::process::id()));
        std::fs::create_dir_all(&dir2).unwrap();
        let store2 = crate::world::WorldStore::new(&dir2, "fulgora");
        let mut tx2 = crate::world::WorldTransaction::new("seed-scrap-p2");
        tx2.district_data_updates.insert(
            "_logistics_supply:bus-main".into(),
            json!({rec2.id.clone(): serde_json::to_value(&rec2).unwrap()}),
        );
        store2.commit(&tx2, Some("fulgora")).unwrap();
        let builds2 = Arc::new(AtomicUsize::new(0));
        let ctx2 = real_map_context_with_store(
            map.clone(),
            real_map_research_progress(3000.0, 0.6208),
            None,
            Some(store2),
            builds2.clone(),
        );
        let mut results2 = Vec::new();
        let mut deltas = Vec::new();
        for _ in 0..6 {
            let before = builds2.load(Ordering::SeqCst);
            results2.push(crate::execution::mining::check(&ctx2, true, Some("instant")).unwrap());
            deltas.push(builds2.load(Ordering::SeqCst) - before);
        }
        let total2 = builds2.load(Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir2);
        let first = results2[0]["repaired"].as_array().unwrap();
        assert!(!first.is_empty(), "first check must build: {:?}", results2[0]);
        assert_eq!(first[0]["drills"], 20, "first p2 build must be 20 drills: {:?}", first[0]);
        assert!(total2 <= 3, "p2 total builds should be at most 3, deltas={deltas:?} results={results2:?}");
        assert!(
            deltas[3] == 0 && deltas[4] == 0 && deltas[5] == 0,
            "last 3 p2 checks must build nothing, deltas={deltas:?} results={results2:?}"
        );
    }

    fn low_iron_scan_for_check() -> (ScrapScans, Entity) {
        let mut scans = ScrapScans::iron();
        let mut old_drill = Entity::new("electric-mining-drill", 10, 10, 3, 3, 0);
        old_drill.role = "drill".into();
        seed_old_ore(&mut scans, &old_drill, 3_000);
        for y in 0..3 {
            for x in 30..=38 {
                scans.ore.insert((x, y), 740);
            }
        }
        scans.clusters = vec![cluster("iron-ore", [28, 0, 42, 10], 19_980, (34.0, 1.5))];
        (scans, old_drill)
    }

    #[test]
    fn low_iron_line_with_low_power_on_main_network_still_extends() {
        let (mut scans, old_drill) = low_iron_scan_for_check();
        scans.power_rows = Some(vec![json!({
            "status": "needs_power", "raw_status": "low_power", "network": 603
        })]);
        scans.pole_networks = Some(json!({"networks": [{
            "id": 603, "poles": [[0.5, 0.5], [2.5, 0.5]],
            "gen_ready": 1, "gen_total": 1, "consumers": 1, "starved": 0
        }]}));
        let rec = seed_iron_line("iron-low-power", 1.0, 1.0, old_drill);
        let (builds, results) = run_check_world(&scans, rec, 1);
        assert_eq!(builds, 1, "low_power on main network must not block extension: {results:?}");
        assert_eq!(results[0]["repaired"][0]["ok"], true, "{results:?}");
        let row = results[0]["low"].as_array().unwrap().iter()
            .find(|r| r["id"] == "iron-low-power").expect("low row");
        assert_eq!(row["low_power_drills"], 1, "{row}");
        assert_eq!(row["isolated_drills"], 0, "{row}");
        assert_eq!(row["power_state"], "low_power", "{row}");
        assert!(row["reserve"].as_i64().unwrap_or(0) >= 3_000, "{row}");
        assert!(row["repair_skipped_reason"].is_null(), "{row}");
    }

    #[test]
    fn low_iron_line_with_one_missing_drill_still_extends() {
        let (mut scans, old_drill) = low_iron_scan_for_check();
        let mut missing_drill = Entity::new("electric-mining-drill", 10, 16, 3, 3, 0);
        missing_drill.role = "drill".into();
        let old_belt = {
            let mut b = Entity::new("transport-belt", 20, 10, 1, 1, E);
            b.role = "mine".into();
            b
        };
        scans.power_rows = Some(vec![
            json!({"status": "powered", "raw_status": "working", "network": 603}),
            json!({"status": "missing"}),
        ]);
        let rec = SupplyRec {
            id: "iron-missing-drill".into(),
            items: vec!["iron-ore".into()],
            target: (20, 10),
            d: E,
            entities: vec![old_drill, missing_drill, old_belt],
            job: Some(1),
            mines: vec![json!({"item": "iron-ore", "drills": 2})],
            feeds: IndexMap::from([("iron-ore".into(), Feed {
                tiles: vec![(20, 10)],
                cap: 1.0,
                load: 1.0,
                parent: None,
                tappable: true,
            })]),
            fluid: None,
        };
        let (builds, results) = run_check_world(&scans, rec, 1);
        assert_eq!(builds, 1, "missing drill must only lower the line count, not block extension: {results:?}");
        assert_eq!(results[0]["repaired"][0]["ok"], true, "{results:?}");
        let row = results[0]["low"].as_array().unwrap().iter()
            .find(|r| r["id"] == "iron-missing-drill").expect("low row");
        assert_eq!(row["missing_drills"], 1, "{row}");
        assert_eq!(row["isolated_drills"], 0, "{row}");
        assert!(row["repair_skipped_reason"].is_null(), "{row}");
    }

    #[test]
    fn isolated_line_with_failed_link_repair_is_reported_not_covered() {
        let (mut scans, old_drill) = low_iron_scan_for_check();
        let mut old_pole = Entity::new("small-electric-pole", 12, 10, 1, 1, N);
        old_pole.role = "power".into();
        let old_belt = {
            let mut b = Entity::new("transport-belt", 20, 10, 1, 1, E);
            b.role = "mine".into();
            b
        };
        scans.power_rows = Some(vec![json!({
            "status": "needs_power", "raw_status": "no_power", "network": 734
        })]);
        scans.pole_networks = Some(json!({"networks": [
            {
                "id": 603, "poles": [[10000.5, 10000.5], [10002.5, 10000.5]],
                "gen_ready": 1, "gen_total": 1, "consumers": 4, "starved": 0
            },
            {
                "id": 734, "poles": [[12.5, 10.5]],
                "gen_ready": 0, "gen_total": 0, "consumers": 1, "starved": 1
            }
        ]}));
        let rec = SupplyRec {
            id: "iron-isolated".into(),
            items: vec!["iron-ore".into()],
            target: (20, 10),
            d: E,
            entities: vec![old_drill, old_pole, old_belt],
            job: Some(1),
            mines: vec![json!({"item": "iron-ore", "drills": 1})],
            feeds: IndexMap::from([("iron-ore".into(), Feed {
                tiles: vec![(20, 10)],
                cap: 1.0,
                load: 1.0,
                parent: None,
                tappable: true,
            })]),
            fluid: None,
        };
        let (builds, results) = run_check_world(&scans, rec, 1);
        assert_eq!(builds, 0, "isolated line whose link repair failed must not extend: {results:?}");
        assert_eq!(results[0]["repaired"], json!([]), "{results:?}");
        let row = results[0]["short_lived"].as_array().unwrap().iter()
            .find(|r| r["id"] == "iron-isolated").expect("isolated short-lived row");
        assert_eq!(row["isolated_drills"], 1, "{row}");
        assert_eq!(row["reserve"], 0, "isolated reserve must not count as covered: {row}");
        assert_eq!(row["repair_skipped_reason"], "network_isolated_repair_failed", "{row}");
        assert_eq!(results[0]["power_repair"]["ok"], false, "{results:?}");
    }

    #[test]
    fn check_repairs_two_low_iron_lines_with_fresh_map_cache_between_builds() {
        let (mut scans, old_drill) = low_iron_scan_for_check();
        scans.block_scan_after_build = true;
        let rec_a = seed_iron_line("iron-a", 1.0, 1.0, old_drill.clone());
        let rec_b = seed_iron_line("iron-b", 1.0, 1.0, old_drill);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-two-lines-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let mut tx = crate::world::WorldTransaction::new("seed-two-lines");
        tx.district_data_updates.insert(
            "_logistics_supply:bus-main".into(),
            json!({
                "iron-a": serde_json::to_value(&rec_a).unwrap(),
                "iron-b": serde_json::to_value(&rec_b).unwrap(),
            }),
        );
        store.commit(&tx, Some("nauvis")).unwrap();
        let ctx = scans.context_with_store(Some(store));
        let result = crate::execution::mining::check(&ctx, true, Some("instant")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(scans.builds.load(Ordering::SeqCst), 1,
            "second line must see the map after the first build (caches cleared): {result}");
        let repaired = result["repaired"].as_array().unwrap();
        assert_eq!(repaired.len(), 2, "{result}");
        assert_eq!(repaired[0]["id"], "iron-a", "{result}");
        assert_eq!(repaired[0]["ok"], true, "{result}");
        assert_eq!(repaired[1]["id"], "iron-b", "{result}");
        assert_eq!(repaired[1]["ok"], false, "{result}");
    }
}
