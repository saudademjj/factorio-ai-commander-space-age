//! 火车采矿送料（含高架铁路多行星适配）：从远矿（最远 2048 格）用 1-N-1 双向列车运矿回总线。

use super::base::{dist_f, dist_i, host_capability, read_store_blob, register_deferred_hook, write_store_blob, Box4, CommitArgs, LogisticsContext};
use super::fluid::{FluidSupplier, FIRST_WATER};
use super::mining::{is_supply_err, supply_err, Supplier, SupplyOpts};
use crate::core::utils::{as_f64, as_i64, lua_list, py_repr, py_round, py_round0, py_tuple_repr, truthy, Error, Json, Map, Result, Tile};
use crate::geometry::routers::belt_router::FxSet;
use crate::geometry::routers::rail_router::{place_track_signals, poles_along_rail_checked, route_rail, RailPath, TileTerrain, RAIL_BUDGET};
use crate::geometry::templates::base::{make, opposite, Entity, Layout, Port, E, N, S, W};
use crate::geometry::templates::rail::{build_fluid_station, build_train_station, rolling_stock_entities, FluidStationSpec, StationSpec, LOCOMOTIVE, RAIL_RAMP, STRAIGHT_RAIL};
use crate::execution::power::{shield_tiles_lightning, shield_tiles_lightning_avoid};
use crate::geometry::templates::mining::{drill_kw, drills_for};
use crate::geometry::templates::sa_mining::{big_drills_for, BIG_DRILL, BIG_DRILL_KW};
use crate::perception::scanner::Grid;
use crate::rules::surface_ctx::canonical_planet;
use crate::rules::TechState;
use crate::world::DeferredHook;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};

pub const RAIL_MAX_RADIUS: i64 = 2048;
const RAIL_CANDIDATE_LIMIT_S: u64 = 120;
pub const RAIL_TECHS: [&str; 2] = ["railway", "automated-rail-transportation"];
pub const ELEVATED_TECH: &str = "elevated-rail";
pub const FOUNDATION_TECH: &str = "foundation";
pub const CHUNK_SCAN: i64 = 128;

/// Unresearched technologies required before a direct rail line can be built
/// (prerequisites first, as returned by `TechState::closure`). `elevated` is
/// required when explicitly requested or on Fulgora where oil oceans force it.
pub(crate) fn missing_rail_techs(
    tech: &TechState,
    data: &crate::rules::gamedata::GameData,
    item: &str,
    elevated: &str,
    surface: &str,
) -> Vec<String> {
    if tech.offline {
        return Vec::new();
    }
    let mut roots: Vec<String> = RAIL_TECHS.iter().map(|t| t.to_string()).collect();
    if data.is_fluid(item) && tech.techs.contains_key("fluid-wagon") {
        roots.push("fluid-wagon".into());
    }
    if elevated == "always" || (elevated == "auto" && canonical_planet(surface) == "fulgora") {
        roots.push(ELEVATED_TECH.into());
    }
    let mut out = tech.closure(&roots);
    for root in roots {
        if !tech.researched(&root)
            && !out.contains(&root)
            && !tech.techs.contains_key(&root)
        {
            out.push(root);
        }
    }
    out
}

fn d_two() -> i64 {
    2
}
fn d_true() -> bool {
    true
}
fn d_coal() -> String {
    "coal".into()
}

/// Stable per-line station names: two districts may each build their first
/// rail line, so a per-district index would give both stations the same name
/// and make train routing ambiguous.
/// Extract receiver->sink join endpoints: the sink branch must leave the
/// receiver's `out_sink` port in that port's own direction (south for the
/// scrap receiver splitter), while the sink module input is entered along the
/// sink port's direction.
fn join_sink_geometry(rj: &Json) -> Option<(Tile, i64, Tile, i64)> {
    let p = rj.get("sink")?.get("port")?;
    let at: Tile = serde_json::from_value(p.get("at")?.clone()).ok()?;
    let sink_d = p.get("d").and_then(|v| v.as_i64()).unwrap_or(0);
    let os = rj.get("out_sink")?;
    let branch: Tile = serde_json::from_value(os.get("at")?.clone()).ok()?;
    let branch_d = os.get("d").and_then(|v| v.as_i64()).unwrap_or(S);
    Some((branch, branch_d, at, sink_d))
}

pub(crate) fn line_station_names(item: &str, sid: &str) -> (String, String) {
    let mut hash: u32 = 2166136261;
    for b in sid.bytes() {
        hash ^= b as u32;
        hash = hash.wrapping_mul(16777619);
    }
    let tag = format!("{:08x}", hash);
    (format!("FAI-{}-装-{}", item, tag), format!("FAI-{}-卸-{}", item, tag))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RailLineRec {
    pub id: String,
    pub item: String,
    pub load_station: String,
    pub unload_station: String,
    pub load_at: (i64, i64),
    pub unload_at: (i64, i64),
    #[serde(default = "d_two")]
    pub wagons: i64,
    #[serde(default)]
    pub entities: Vec<Entity>,
    #[serde(default)]
    pub train_pos: Option<(f64, f64)>,
    #[serde(default)]
    pub mine_sid: String,
    #[serde(default)]
    pub length_tiles: i64,
    #[serde(default)]
    pub turns: i64,
    #[serde(default)]
    pub elevated: bool,
    #[serde(default)]
    pub ramps: i64,
    #[serde(default)]
    pub supports: i64,
    #[serde(default)]
    pub foundation_tiles: i64,
    #[serde(default)]
    pub fluid_ports: Vec<Json>,
    #[serde(default)]
    pub is_fluid: bool,
    #[serde(default)]
    pub signals: i64,
    #[serde(default = "d_coal")]
    pub fuel_item: String,
    #[serde(default)]
    pub pending_schedule: Vec<Json>,
    #[serde(default = "d_true")]
    pub train_activated: bool,
    #[serde(default)]
    pub pending_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rust_progress: Option<RailProgress>,
    /// Bounding box of the resource cluster this line mines, used to avoid
    /// choosing the same exhausted field for a replacement line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_box: Option<[f64; 4]>,
    /// Enough of the chosen plan to resume the mine/stock/train phases after a
    /// controller restart in the middle of the build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<Json>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RailPhase {
    Infrastructure,
    Mine,
    Stock,
    Submitted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RailProgress {
    pub phase: RailPhase,
    pub job_infra: Option<i64>,
    pub job_mine: Option<i64>,
    pub job_train: Option<i64>,
}

impl RailLineRec {
    pub(crate) fn fully_submitted(&self) -> bool {
        match self.rust_progress {
            Some(p) => p.phase == RailPhase::Submitted,
            None => !self.mine_sid.is_empty() && self.train_pos.is_some(),
        }
    }
}

// Share game terrain across candidate station pairs only for this supply call.
// The margin and meltable policy are part of the key; pair-local obstacles,
// licensed districts and NO_AI zones are still checked for each route.
type RailChunks = std::rc::Rc<RefCell<HashMap<(i64, i64, i64, bool), FxSet<Tile>>>>;

/// 按 128×128 分块懒加载扫描地图障碍。
struct LazyBlocker {
    c: LogisticsContext,
    margin: i64,
    ko: Vec<(i64, i64, i64, i64)>,
    no_ai: Vec<Box4>,
    static_obs: HashSet<Tile>,
    allow_meltable: bool,
    chunks: RailChunks,
    err: RefCell<Option<Error>>,
}

impl LazyBlocker {
    fn is_blocked(&self, t: Tile) -> bool {
        let (x, y) = t;
        if self.static_obs.contains(&t) {
            return true;
        }
        if self.ko.iter().any(|k| k.0 <= x && x < k.2 && k.1 <= y && y < k.3) {
            return true;
        }
        let (fx, fy) = (x as f64 + 0.5, y as f64 + 0.5);
        if self.no_ai.iter().any(|b| b.0 <= fx && fx <= b.2 && b.1 <= fy && fy <= b.3) {
            return true;
        }
        if self.err.borrow().is_some() { return true; }
        let key = (x.div_euclid(CHUNK_SCAN), y.div_euclid(CHUNK_SCAN), self.margin, self.allow_meltable);
        if let Some(b) = self.chunks.borrow().get(&key) {
            return b.contains(&t);
        }
        let _timer = crate::core::timing::stage("rail_chunk_scan");
        let (x0, y0) = (key.0 * CHUNK_SCAN, key.1 * CHUNK_SCAN);
        let blk = match self.c.scan_grid(x0, y0, x0 + CHUNK_SCAN, y0 + CHUNK_SCAN) {
            Ok(g) => {
                let mut b = g.blocked_tiles(self.margin, None);
                if self.allow_meltable {
                    b.retain(|t| g.at(*t) != b'M');
                }
                b
            }
            Err(e) => {
                self.err.borrow_mut().get_or_insert(e);
                return true;
            }
        };
        let r = blk.contains(&t);
        self.chunks.borrow_mut().insert(key, blk);
        r
    }
    fn take_err(&self) -> Result<()> {
        match self.err.borrow_mut().take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// 按 128×128 分块懒加载的 4 级高架地形分类器 + foundation 可填判别。
struct LazyTerrain {
    c: LogisticsContext,
    margin: i64,
    ko: Vec<(i64, i64, i64, i64)>,
    no_ai: Vec<Box4>,
    static_obs: HashSet<Tile>,
    water_is_support: bool,
    has_found: bool,
    chunks: RefCell<HashMap<(i64, i64), (Grid, HashSet<Tile>)>>,
    err: RefCell<Option<Error>>,
}

impl LazyTerrain {
    fn load(&self, key: (i64, i64)) {
        if self.chunks.borrow().contains_key(&key) {
            return;
        }
        let (x0, y0) = (key.0 * CHUNK_SCAN, key.1 * CHUNK_SCAN);
        let (x1, y1) = (x0 + CHUNK_SCAN, y0 + CHUNK_SCAN);
        self.c.ensure_chunks(x0, y0, x1, y1);
        let mut g = Grid::new(x0, y0, x1, y1);
        let surf = self.c.surface();
        let mut gy = y0;
        while gy < y1 {
            let mut gx = x0;
            while gx < x1 {
                let (ex, ey) = (x1.min(gx + 64), y1.min(gy + 64));
                match self.c.bridge().call("scan_area", json!({"area": [[gx, gy], [ex, ey]], "surface": surf, "extended": true})) {
                    Ok(r) => g.put_chunk(r.get("x0").and_then(as_i64).unwrap_or(gx), r.get("y0").and_then(as_i64).unwrap_or(gy), lua_list(r.get("rows").unwrap_or(&Value::Null))),
                    Err(e) => {
                        self.err.borrow_mut().get_or_insert(e);
                    }
                }
                gx += 64;
            }
            gy += 64;
        }
        let humans: HashSet<Tile> = g.human_tiles().into_iter().collect();
        if !humans.is_empty() {
            if let Err(e) = self.c.sync_observed_human_tiles(&humans) {
                self.err.borrow_mut().get_or_insert(e);
            }
        }
        let mut halo = HashSet::new();
        for (hx, hy) in humans {
            for dx in -self.margin..=self.margin {
                for dy in -self.margin..=self.margin {
                    halo.insert((hx + dx, hy + dy));
                }
            }
        }
        self.chunks.borrow_mut().insert(key, (g, halo));
    }
    fn terrain(&self, t: Tile) -> TileTerrain {
        let (x, y) = t;
        if self.ko.iter().any(|k| k.0 <= x && x < k.2 && k.1 <= y && y < k.3) {
            return TileTerrain::Forbidden;
        }
        let (fx, fy) = (x as f64 + 0.5, y as f64 + 0.5);
        if self.no_ai.iter().any(|b| b.0 <= fx && fx <= b.2 && b.1 <= fy && fy <= b.3) {
            return TileTerrain::Forbidden;
        }
        let key = (x.div_euclid(CHUNK_SCAN), y.div_euclid(CHUNK_SCAN));
        self.load(key);
        let ch = self.chunks.borrow();
        let (g, halo) = &ch[&key];
        if halo.contains(&t) {
            return TileTerrain::Forbidden;
        }
        let c = g.at(t);
        if c == b'?' {
            return TileTerrain::Forbidden;
        }
        if self.static_obs.contains(&t) || matches!(c, b'A' | b'X' | b'D' | b'L') {
            return TileTerrain::SpanOnly;
        }
        if matches!(c, b'O' | b'W' | b'I') {
            return TileTerrain::SupportOnly;
        }
        if c == b'~' {
            return if self.water_is_support { TileTerrain::SupportOnly } else { TileTerrain::SpanOnly };
        }
        TileTerrain::Ground
    }
    /// Raw scan tile is buildable ground (not oil/lava/water); used to shield
    /// the land part of a new rail/outpost without trying to cover open oil spans.
    fn is_free_ground(&self, t: Tile) -> bool {
        let key = (t.0.div_euclid(CHUNK_SCAN), t.1.div_euclid(CHUNK_SCAN));
        self.load(key);
        let ch = self.chunks.borrow();
        let (g, _) = &ch[&key];
        crate::perception::scanner::is_free_ch(g.at(t))
    }
    fn foundation_ok(&self, t: Tile) -> bool {
        if !self.has_found {
            return false;
        }
        let key = (t.0.div_euclid(CHUNK_SCAN), t.1.div_euclid(CHUNK_SCAN));
        self.load(key);
        let ch = self.chunks.borrow();
        let (g, halo) = &ch[&key];
        !halo.contains(&t) && matches!(g.at(t), b'~' | b'D' | b'L')
    }
    fn take_err(&self) -> Result<()> {
        match self.err.borrow_mut().take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

fn is_rail_err(e: &Error) -> bool {
    matches!(e, Error::Named(n, _) if n == "RailRouteError")
}

fn cluster_box(c: &Json) -> Option<[f64; 4]> {
    let b = c.get("box")?.as_array()?;
    if b.len() < 4 {
        return None;
    }
    Some([b[0].as_f64()?, b[1].as_f64()?, b[2].as_f64()?, b[3].as_f64()?])
}

/// supply() 的可选关键字参数。
#[derive(Clone)]
pub struct RailOpts {
    pub drill: String,
    pub max_radius: i64,
    pub wagons: i64,
    pub min_dist: f64,
    pub fuel: String,
    pub extra_avoid: Option<HashSet<Tile>>,
    pub elevated: String,
    pub allow_foundation: bool,
    pub signals: bool,
    pub exclude_fields: Vec<[f64; 4]>,
    /// Remaining electromagnetic science packs across the whole victory path supplied by
    /// the controller. When present, scrap reserve = 1.25 × packs × scrap-per-pack ratio.
    pub reserve_packs: Option<f64>,
}

impl Default for RailOpts {
    fn default() -> Self {
        RailOpts { drill: "electric-mining-drill".into(), max_radius: RAIL_MAX_RADIUS, wagons: 2, min_dist: 0.0, fuel: "auto".into(), extra_avoid: None, elevated: "auto".into(), allow_foundation: false, signals: false, exclude_fields: Vec::new(), reserve_packs: None }
    }
}

pub struct RailSupplier {
    pub c: LogisticsContext,
    pub sup: Supplier,
    pub recs: IndexMap<String, RailLineRec>,
    /// Receiver output port/consumer join for a scrap rail line (set by rail_supply).
    pub receiver_join: Option<Json>,
}

impl RailSupplier {
    pub fn new(c: LogisticsContext, supplier: Option<Supplier>) -> Result<Self> {
        let sup = match supplier {
            Some(s) => s,
            None => Supplier::new(c.clone())?,
        };
        let mut r = RailSupplier { c, sup, recs: IndexMap::new(), receiver_join: None };
        r.load();
        Ok(r)
    }

    fn store_key(&self) -> String {
        format!("_logistics_rail_direct:{}", self.c.active_district_id())
    }

    fn load(&mut self) {
        if self.c.store.is_none() {
            self.recs = IndexMap::new();
            return;
        }
        let raw = read_store_blob(self.c.store.as_ref(), &self.c.surface(), &self.store_key());
        let mut recs = IndexMap::new();
        for (k, v) in raw {
            if !v.is_object() {
                continue;
            }
            match serde_json::from_value::<RailLineRec>(v) {
                Ok(r) => {
                    recs.insert(k, r);
                }
                Err(ex) => crate::log_warn!("fai.rail", "跳过无法解析的点对点铁路记录 {}：{}", k, ex),
            }
        }
        self.recs = recs;
    }

    fn recs_json(&self) -> Json {
        let mut m = Map::new();
        for (k, v) in &self.recs {
            m.insert(k.clone(), serde_json::to_value(v).unwrap_or(Value::Null));
        }
        Value::Object(m)
    }

    pub fn save(&self) -> Result<()> {
        if self.c.store.is_some() {
            write_store_blob(self.c.store.as_ref(), &self.c.surface(), &self.store_key(), self.recs_json(), "save_rail_direct")?;
        }
        Ok(())
    }

    pub fn built_entities(&self) -> Vec<Entity> {
        self.recs.values().flat_map(|r| r.entities.iter().cloned()).collect()
    }

    fn rail_pole(&self) -> String {
        let data = self.c.data();
        if data.poles.contains_key("medium-electric-pole") && self.c.tech().recipe_enabled("medium-electric-pole") {
            return "medium-electric-pole".into();
        }
        self.c.tech().best("pole", &data, None)
    }

    fn track_pole(&self, elevated: bool) -> String {
        if elevated && self.c.data().poles.contains_key("big-electric-pole") && self.c.tech().recipe_enabled("big-electric-pole") {
            return "big-electric-pole".into();
        }
        self.rail_pole()
    }

    fn default_fuel(&self, fuel: &str) -> String {
        if !fuel.is_empty() && fuel != "auto" {
            return fuel.into();
        }
        let surf = self.c.s.read().unwrap().surface.to_lowercase();
        if surf == "fulgora" || surf == "aquilo" {
            for cand in ["rocket-fuel", "solid-fuel"] {
                if self.c.tech().recipe_enabled(cand) && self.c.data().recipes.contains_key(cand) {
                    return cand.into();
                }
            }
            return "solid-fuel".into();
        }
        "coal".into()
    }

    fn has_elevated_tech(&self) -> bool {
        self.c.tech().researched(ELEVATED_TECH) && (self.c.data().recipes.contains_key(RAIL_RAMP) || self.c.tech().recipe_enabled(RAIL_RAMP))
    }

    /// Scrap reserve needed for the remaining victory path: 1.25 × remaining packs ×
    /// measured scrap-per-pack ratio. Falls back to 1.25 × active research need, then to
    /// the historical 8 h horizon at the requested rate.
    pub(crate) fn required_reserve(&self, resource: &str, rate: f64, reserve_packs: Option<f64>) -> f64 {
        if resource == "scrap" {
            if let Some(packs) = reserve_packs.filter(|p| p.is_finite() && *p >= 0.0) {
                if let Some(per_pack) = self.sup.scrap_per_pack() {
                    return (1.25 * packs * per_pack).max(1.0);
                }
            }
            if let Some(need) = self.sup.research_scrap_need() {
                return (1.25 * need).max(1.0);
            }
        }
        (rate.max(0.0) * 8.0 * 3600.0).max(1.0)
    }

    /// Backwards-compatible entry point: derives the fallback reserve from active research
    /// demand (1.25×) and filters zero-tile fields.
    pub(crate) fn pick_clusters(
        &self,
        resource: &str,
        near: Tile,
        max_radius: i64,
        min_dist: f64,
        exclude_fields: &[[f64; 4]],
    ) -> Result<Vec<Json>> {
        let required_reserve = self.required_reserve(resource, 0.0, None);
        self.pick_clusters_for(resource, near, max_radius, min_dist, exclude_fields, 1, required_reserve)
    }

    /// 在 max_radius 格内挑选候选矿簇：硬过滤禁区/旧矿区/距离/格数不足，
    /// 优先满足整条胜利路线所需储量的矿点，否则优先储量最大的可达矿点。
    pub(crate) fn pick_clusters_for(
        &self,
        resource: &str,
        near: Tile,
        max_radius: i64,
        min_dist: f64,
        exclude_fields: &[[f64; 4]],
        needed_drills: i64,
        required_reserve: f64,
    ) -> Result<Vec<Json>> {
        let res = self.c.bridge().call("scan_resources", json!({
            "center": {"x": near.0, "y": near.1},
            "radius": max_radius,
            "names": [resource],
            "limit": 128,
            "sort": "amount",
            "surface": self.c.surface()
        }))?;
        let clusters: Vec<Json> = lua_list(res.get("clusters").unwrap_or(&Value::Null)).iter().filter(|c| c.get("resource").and_then(|v| v.as_str()) == Some(resource)).cloned().collect();
        if clusters.is_empty() {
            return Err(supply_err(format!("{} 格内找不到 {} 矿", max_radius, resource)));
        }
        let ko = self.sup.keepout();
        let active: Vec<(i64, i64, i64, i64)> = if ko.len() > 3 { ko[..3].to_vec() } else { ko.clone() };
        let min_south = active.iter().map(|b| b.3).max().unwrap_or(near.1) as f64;
        let cxy = |c: &Json| (c["center"]["x"].as_f64().unwrap_or(0.0), c["center"]["y"].as_f64().unwrap_or(0.0));
        let need_tiles = needed_drills.max(0) as f64;
        let mut usable: Vec<Json> = Vec::new();
        let mut too_small = 0usize;
        for c in &clusters {
            let (cx, cy) = cxy(c);
            if ko.iter().any(|k| (k.0 as f64) <= cx && cx <= k.2 as f64 && (k.1 as f64) <= cy && cy <= k.3 as f64) {
                continue;
            }
            if let Some(cb) = cluster_box(c) {
                if exclude_fields.iter().any(|e| !(cb[2] < e[0] || e[2] < cb[0] || cb[3] < e[1] || e[3] < cb[1])) {
                    continue;
                }
            }
            if min_dist > 0.0 && c.get("dist").and_then(as_f64).unwrap_or(0.0) < min_dist {
                continue;
            }
            if need_tiles > 0.0 {
                let tiles = c.get("tiles").and_then(as_f64).unwrap_or(0.0);
                if tiles < need_tiles {
                    too_small += 1;
                    continue;
                }
            }
            usable.push(c.clone());
        }
        if usable.is_empty() {
            if !exclude_fields.is_empty() {
                return Err(supply_err(format!("{} 格内没有未排除的 {} 矿（已排除 {} 个旧矿区）", max_radius, resource, exclude_fields.len())));
            }
            if min_dist > 0.0 {
                return Err(supply_err(format!("{:.0}..{} 格内找不到 {} 矿", min_dist, max_radius, resource)));
            }
            if too_small > 0 {
                return Err(supply_err(format!("{} 格内的 {} 矿点格数不足以放置 {} 台钻机", max_radius, resource, needed_drills)));
            }
            return Err(supply_err(format!("{} 格内找不到可用的 {} 矿", max_radius, resource)));
        }
        let clear = self.c.s.read().unwrap().nest_clear as f64;
        let nests = if clear > 0.0 { self.sup.enemy_nests(near, max_radius as f64 + clear + 64.0) } else { vec![] };
        let demo = self.c.demolisher_boxes(Some((near.0 as f64, near.1 as f64)), max_radius as f64 + 128.0);
        let in_demo = |b: Box4| demo.iter().any(|d| b.0 - 16.0 <= d.2 && d.0 <= b.2 + 16.0 && b.1 - 16.0 <= d.3 && d.1 <= b.3 + 16.0);
        let score = |c: &Json| -> (i64, i64, f64, f64, f64) {
            let b = lua_list(c.get("box").unwrap_or(&Value::Null));
            let f = |i: usize| b.get(i).and_then(as_f64).unwrap_or(0.0);
            let bx = (f(0), f(1), f(2), f(3));
            let nd = if nests.is_empty() { f64::INFINITY } else { Supplier::nest_dist(bx, &nests) };
            let warn = if nd < clear { 1 } else { 0 };
            let demo_pen = if !demo.is_empty() && in_demo(bx) { 4 } else { 0 };
            let conflict = demo_pen + warn * 2;
            let north = if cxy(c).1 < min_south - 20.0 { 1.0 } else { 0.0 };
            let dist = c.get("dist").and_then(as_f64).unwrap_or(0.0);
            let amount = c.get("amount").and_then(as_f64).unwrap_or(0.0);
            if amount >= required_reserve {
                (0, conflict, north, dist, -amount)
            } else {
                (1, conflict, -amount, north, dist)
            }
        };
        usable.sort_by(|a, b| score(a).partial_cmp(&score(b)).unwrap_or(std::cmp::Ordering::Equal));
        Ok(usable)
    }

    fn pick_fluid_sources(&mut self, fluid: &str, near: Tile, max_radius: i64, min_dist: f64) -> Result<Vec<Json>> {
        let ctx = self.c.clone();
        let fl = FluidSupplier::new(ctx, &mut self.sup);
        let vent = fl.vent_resource(fluid);
        let offshore = fl.is_offshore_fluid(fluid) || ["water", "lava", "heavy-oil", "ammoniacal-solution"].contains(&fluid);
        drop(fl);
        if let Some(v) = vent {
            return self.pick_clusters_for(&v, near, max_radius, min_dist, &[], 0, 0.0);
        }
        if !offshore {
            return Err(supply_err(format!("流体 {} 不能直接野外采集，无法建远距流体铁路线", fluid)));
        }
        let shores: Vec<Json> = if fluid == "water" {
            let raw = self.c.bridge().call("scan_water", json!({"center": {"x": near.0, "y": near.1}, "radius": max_radius, "limit": 24, "surface": self.c.surface()}))?;
            lua_list(raw.get("shores").unwrap_or(&Value::Null)).to_vec()
        } else {
            let raw = self.c.bridge().call("scan_fluid_shores", json!({"center": {"x": near.0, "y": near.1}, "radius": max_radius, "limit": 24, "fluid": fluid, "surface": self.c.surface()}))?;
            lua_list(raw.get("shores").unwrap_or(&Value::Null)).iter().filter(|sh| matches!(sh.get("fluid"), None | Some(Value::Null)) || sh.get("fluid").and_then(|v| v.as_str()) == Some(fluid)).cloned().collect()
        };
        let ko = self.sup.keepout();
        let mut cands: Vec<Json> = Vec::new();
        for sh in shores {
            let Some(pos) = sh.get("pos").filter(|p| p.get("x").is_some() && p.get("y").is_some()) else { continue };
            let (sx, sy) = (as_f64(&pos["x"]).unwrap_or(0.0), as_f64(&pos["y"]).unwrap_or(0.0));
            let dist = sh.get("dist").and_then(as_f64).unwrap_or_else(|| (sx - near.0 as f64).hypot(sy - near.1 as f64));
            if dist > (max_radius + 32) as f64 || (min_dist > 0.0 && dist < min_dist) {
                continue;
            }
            if ko.iter().any(|k| (k.0 as f64) <= sx && sx <= k.2 as f64 && (k.1 as f64) <= sy && sy <= k.3 as f64) {
                continue;
            }
            let (ix, iy) = (py_round0(sx), py_round0(sy));
            cands.push(json!({"resource": fluid, "center": {"x": sx, "y": sy}, "box": [ix - 4, iy - 4, ix + 4, iy + 4], "dist": dist, "amount": 1_000_000, "shore": true}));
        }
        if cands.is_empty() {
            return Err(supply_err(format!("{} 格内找不到 {} 岸线", max_radius, fluid)));
        }
        cands.sort_by(|a, b| a["dist"].as_f64().unwrap_or(0.0).total_cmp(&b["dist"].as_f64().unwrap_or(0.0)));
        Ok(cands)
    }

    /// 在 anchor 附近找一块偶数格对齐的空地放车站，且保证铁轨出口前畅通。
    fn find_station_site(&self, lay: &Layout, anchor: Tile, mode: &str, avoid_boxes: &[(i64, i64, i64, i64)], avoid_tiles: &HashSet<Tile>, max_ring: i64, step: i64) -> Result<(i64, i64)> {
        let _timer = crate::core::timing::stage("rail_station_site");
        let (bx0, by0, bx1, by1) = lay.bbox();
        let (ax, ay) = (anchor.0.div_euclid(2) * 2, anchor.1.div_euclid(2) * 2);
        let re = lay.info.get("rail_exit").cloned().unwrap_or(Value::Null);
        let (exit_dx, exit_dy, exit_d) = (re["cx"].as_i64().unwrap_or(0), re["cy"].as_i64().unwrap_or(0), re["d"].as_i64().unwrap_or(0));
        let ex_vx = if exit_d == E { 1 } else { -1 };
        let mut cands: Vec<(f64, i64, i64)> = Vec::new();
        let mut dy = -max_ring;
        while dy <= max_ring {
            let mut dx = -max_ring;
            while dx <= max_ring {
                let (ox, oy) = (ax + dx, ay + dy);
                dx += step;
                if ox.rem_euclid(2) != 0 || oy.rem_euclid(2) != 0 {
                    continue;
                }
                if avoid_boxes.iter().any(|b| !(ox + bx1 <= b.0 || ox + bx0 >= b.2 || oy + by1 <= b.1 || oy + by0 >= b.3)) {
                    continue;
                }
                let d = (ox as f64 + (bx0 + bx1) as f64 / 2.0 - anchor.0 as f64).hypot(oy as f64 + (by0 + by1) as f64 / 2.0 - anchor.1 as f64);
                cands.push((d, ox, oy));
            }
            dy += step;
        }
        cands.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        if cands.is_empty() {
            return Err(supply_err(format!("({}, {}) 周围 {} 格内找不到空地放车站", anchor.0, anchor.1, max_ring)));
        }
        let top: Vec<(f64, i64, i64)> = cands.into_iter().take(600).collect();
        let (sx0, sy0) = (top.iter().map(|c| c.1).min().unwrap() + bx0 - 18, top.iter().map(|c| c.2).min().unwrap() + by0 - 6);
        let (sx1, sy1) = (top.iter().map(|c| c.1).max().unwrap() + bx1 + 18, top.iter().map(|c| c.2).max().unwrap() + by1 + 6);
        let g = self.c.scan_grid(sx0, sy0, sx1, sy1)?;
        let mut blocked = g.blocked_tiles(self.c.s_margin(), None);
        blocked.extend(self.sup.forbidden_tiles((sx0, sy0, sx1, sy1), true, false, true)?);
        blocked.extend(avoid_tiles.iter().copied());
        let mut checked = 0;
        let p = lay.ports[0].clone();
        for (_, ox, oy) in top {
            let mut ok = true;
            'outer: for y in (oy + by0)..(oy + by1) {
                for x in (ox + bx0)..(ox + bx1) {
                    if blocked.contains(&(x, y)) {
                        ok = false;
                        break 'outer;
                    }
                }
            }
            if !ok {
                continue;
            }
            let (ecx, ecy) = (ox + exit_dx, oy + exit_dy);
            for k in 1..11 {
                let (rx, ry) = (ecx + 2 * k * ex_vx, ecy);
                if [-1, 0].iter().any(|dx| [-3, -1, 0, 2].iter().any(|dy| blocked.contains(&(rx + dx, ry + dy)))) {
                    ok = false;
                    break;
                }
            }
            if !ok {
                continue;
            }
            let o = p.outside();
            let po = (ox + o.0, oy + o.1);
            let po2 = (ox + 2 * o.0 - p.x, oy + 2 * o.1 - p.y);
            if blocked.contains(&po) || blocked.contains(&po2) {
                continue;
            }
            let moved = lay.moved(ox, oy);
            checked += 1;
            let pre = self.c.bridge().call("check_placement", json!({"entities": self.c.to_specs(&moved.entities), "mode": mode, "surface": self.c.surface()}))?;
            if pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0) == 0 {
                return Ok((ox, oy));
            }
            if checked >= 20 {
                break;
            }
        }
        Err(supply_err(format!("({}, {}) 附近试了 {} 处空地都放不下火车站（地形/建筑/矿区冲突）", anchor.0, anchor.1, checked)))
    }

    fn lazy_blocker(&self, extra: &HashSet<Tile>, allow_meltable: bool, chunks: &RailChunks) -> Result<LazyBlocker> {
        let mut st: HashSet<Tile> = self.sup.built_entities().iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        st.extend(extra.iter().copied());
        st.extend(self.c.bus_entities(None).iter().flat_map(|e| e.tiles().collect::<Vec<_>>()));
        Ok(LazyBlocker { c: self.c.clone(), margin: self.c.s_margin(), ko: self.sup.keepout(), no_ai: self.c.zones()?.1, static_obs: st, allow_meltable, chunks: chunks.clone(), err: RefCell::new(None) })
    }

    fn lazy_terrain(&self, extra: &HashSet<Tile>, allow_foundation: bool) -> Result<LazyTerrain> {
        let mut st: HashSet<Tile> = self.sup.built_entities().iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        st.extend(extra.iter().copied());
        st.extend(self.c.bus_entities(None).iter().flat_map(|e| e.tiles().collect::<Vec<_>>()));
        let surf = self.c.surface().to_lowercase();
        let has_found = allow_foundation && (self.c.tech().researched(FOUNDATION_TECH) || self.c.tech().recipe_enabled("foundation"));
        Ok(LazyTerrain {
            c: self.c.clone(),
            margin: self.c.s_margin(),
            ko: self.sup.keepout(),
            no_ai: self.c.zones()?.1,
            static_obs: st,
            water_is_support: ["nauvis", "gleba", "fulgora", "aquilo"].contains(&surf.as_str()),
            has_found,
            chunks: RefCell::new(HashMap::new()),
            err: RefCell::new(None),
        })
    }

    pub(crate) fn validate_supply(&self, item: &str, elevated: &str) -> Result<()> {
        let data = self.c.data();
        let tech = self.c.tech();
        let is_fluid = data.is_fluid(item);
        if !is_fluid && !data.raw_resources_for_surface(&self.c.surface()).contains(item) {
            return Err(supply_err(format!("火车采矿只支持原矿/煤/废料或可采集流体，{} 不行", item)));
        }
        if !["auto", "always", "never"].contains(&elevated) {
            return Err(supply_err(format!("elevated 只能是 auto / always / never，不能是 {}", crate::core::utils::py_str_repr(elevated))));
        }
        let missing = missing_rail_techs(&tech, &data, item, elevated, &self.c.surface());
        if !missing.is_empty() {
            return Err(supply_err(format!("还没研究铁路科技：{}", missing.join(", "))));
        }
        if elevated == "always" && !self.has_elevated_tech() {
            return Err(supply_err("elevated='always' 需要先研究 elevated-rail 科技"));
        }
        Ok(())
    }

    fn apply_join_ledger(&mut self, sid: &str, resume: &Json, rate: f64) -> Result<()> {
        let Some(ji) = resume.get("join").filter(|v| v.is_object()) else {
            return Ok(());
        };
        let Some(rec_id) = ji["rec"].as_str() else {
            return Ok(());
        };
        if self.sup.recs.get(rec_id).is_some_and(|r| Supplier::rec_rail_source(r).is_some()) {
            return Ok(());
        }
        let entities: Vec<Entity> = serde_json::from_value(ji["entities"].clone()).unwrap_or_default();
        let feed_tiles: Vec<Tile> = serde_json::from_value(ji["feed_tiles"].clone()).unwrap_or_default();
        let receiver = ji["receiver"].as_str().unwrap_or("");
        let plan = ji["plan"].as_str().unwrap_or(sid);
        self.sup.apply_rail_join(rec_id, sid, plan, receiver, rate, &entities, &feed_tiles)?;
        Ok(())
    }

    /// Finish mine/stock/train phases from a persisted resume record. Used both
    /// for a fresh build after phase 1 and for a controller restart in the middle
    /// of the same plan.
    fn finish_phases(&mut self, sid: &str, resume: &Json, infra_done: bool, warnings: &mut Vec<String>) -> Result<Json> {
        let item = resume["item"].as_str().unwrap_or("scrap").to_string();
        let rate = resume["rate"].as_f64().unwrap_or(0.0);
        let mode = resume["mode"].as_str().unwrap_or("instant");
        let belt = resume["belt"].as_str().unwrap_or("fast-transport-belt").to_string();
        let pole = resume["pole"].as_str().unwrap_or("medium-electric-pole").to_string();
        let fuel_item = resume["fuel_item"].as_str().unwrap_or("solid-fuel").to_string();
        let is_fluid = resume["is_fluid"].as_bool().unwrap_or(false);
        let is_elev = resume["is_elev"].as_bool().unwrap_or(false);
        let load_name = resume["load_station"].as_str().unwrap_or("").to_string();
        let unload_name = resume["unload_station"].as_str().unwrap_or("").to_string();
        let load_at: (i64, i64) = serde_json::from_value(resume["load_at"].clone()).unwrap_or((0, 0));
        let unload_at: (i64, i64) = serde_json::from_value(resume["unload_at"].clone()).unwrap_or((0, 0));
        let l_port: Port = serde_json::from_value(resume["l_port"].clone())
            .map_err(|_| supply_err("铁路续建缺少装货站接口"))?;
        let l_poles: Vec<Tile> = serde_json::from_value(resume["l_poles"].clone()).unwrap_or_default();
        let drill_used = resume["drill_used"].as_str().unwrap_or(BIG_DRILL).to_string();
        let cap = host_capability(&self.c, Some(mode), None);
        let mut rec_now = self
            .recs
            .get(sid)
            .cloned()
            .ok_or_else(|| supply_err(format!("没有铁路记录 {}", sid)))?;
        let phase = rec_now.rust_progress.as_ref().map(|p| p.phase).unwrap_or(RailPhase::Infrastructure);
        let job_infra = rec_now.rust_progress.as_ref().and_then(|p| p.job_infra);
        if phase == RailPhase::Infrastructure && !infra_done {
            if let Some(jid) = job_infra {
                let st = self.c.wait_job(jid, 120.0)?;
                if st["state"].as_str() != Some("done") {
                    return Err(supply_err(format!(
                        "铁路 Phase 1 施工未核实完成：{}",
                        st["state"].as_str().unwrap_or("unknown")
                    )));
                }
            }
            if mode != "ghost" {
                if let Ok(tiles) = serde_json::from_value::<Vec<Tile>>(
                    resume.get("phase1_shield_tiles").cloned().unwrap_or(Value::Null),
                ) {
                    let report = shield_tiles_lightning(&self.c, &tiles, mode, true)
                        .unwrap_or_else(|ex| json!({"ok": false, "error": ex.to_string()}));
                    if report["ok"] != true {
                        let count = report["uncovered_count"].as_i64().unwrap_or(0);
                        warnings.push(format!("铁路/车站新建设施防雷覆盖不完整：未覆盖 {} 格", count));
                    }
                }
            }
        }
        self.apply_join_ledger(sid, resume, rate)?;
        let mine_sid = format!("{}:mine", sid);
        let mine_res = if rec_now.mine_sid.is_empty() {
            let res = if is_fluid {
                let lo = l_port.outside();
                let keys: Vec<String> = self.sup.recs.iter()
                    .filter(|(_, r)| r.fluid.as_ref().map(|f| f.fluid == item).unwrap_or(false) && dist_i(r.target, lo) > 256.0)
                    .map(|(k, _)| k.clone()).collect();
                let mut stashed: Vec<(String, crate::logistics::mining::SupplyRec)> = Vec::new();
                let mut stashed_ents: Vec<Entity> = Vec::new();
                for k in keys {
                    if let Some(r) = self.sup.recs.shift_remove(&k) {
                        stashed_ents.extend(r.entities.iter().cloned());
                        stashed.push((k, r));
                    }
                }
                let ctx = self.c.clone();
                let res = { let mut fl = FluidSupplier::new(ctx, &mut self.sup); fl.supply(&mine_sid, &item, lo, rate, &l_poles, mode, &pole, 0.0, 3, &stashed_ents, true) };
                if !stashed.is_empty() { for (k, r) in stashed { self.sup.recs.insert(k, r); } self.sup.save()?; }
                res?
            } else {
                self.sup.supply(&mine_sid, &[item.clone()], l_port.outside(), l_port.d, rate, None, &l_poles, mode, &belt, &pole,
                    SupplyOpts { drill: drill_used.clone(), tappable: false, share: false, ..Default::default() })?
            };
            if !res.get("ok").map(truthy).unwrap_or(false) {
                return Err(supply_err(format!("远矿装货站采矿送料失败：{}", res.get("reason").map(py_str).unwrap_or_else(|| "None".into()))));
            }
            if let Some(rec) = self.sup.recs.get_mut(&mine_sid) { Supplier::mark_rail_mine(rec, sid); }
            self.sup.save()?;
            res
        } else {
            json!({"ok": true, "id": mine_sid, "skipped": "已建过"})
        };
        let fluid_ports: Vec<Json> = mine_res.get("fluid_ports").filter(|v| truthy(v)).and_then(|v| v.as_array()).cloned().unwrap_or_default();
        {
            let r = self.recs.get_mut(sid).unwrap();
            r.mine_sid = mine_sid.clone();
            r.fluid_ports = fluid_ports.clone();
            r.rust_progress = Some(RailProgress { phase: RailPhase::Mine, job_infra, job_mine: mine_res.get("job").and_then(as_i64), job_train: r.rust_progress.as_ref().and_then(|p| p.job_train) });
        }
        self.save()?;
        let (front, job2) = if let Some(p) = self.recs.get(sid).and_then(|r| r.train_pos) {
            (p, self.recs.get(sid).and_then(|r| r.rust_progress.as_ref().and_then(|p| p.job_train)))
        } else {
            let stock: Vec<Entity> = serde_json::from_value(resume["stock"].clone()).map_err(|_| supply_err("铁路续建缺少车厢布局"))?;
            let sub2 = self.c.bridge().call("build", json!({"entities": self.c.to_specs(&stock), "mode": mode, "label": format!("train:{}", sid), "atomic": true, "surface": self.c.surface()}))?;
            if !sub2.get("accepted").map(truthy).unwrap_or(false) {
                let conflicts: Vec<_> = lua_list(&sub2["conflicts"]).iter().take(3).collect();
                return Err(supply_err(format!("游戏拒绝放列车车厢：{}；冲突 {:?}", sub2.get("reason").map(py_str).unwrap_or_else(|| "None".into()), conflicts)));
            }
            let job2 = sub2.get("job").and_then(as_i64);
            let front = stock.first().map(Entity::center).ok_or_else(|| supply_err("列车车厢布局为空"))?;
            let r = self.recs.get_mut(sid).unwrap();
            r.train_pos = Some(front);
            if let Some(p) = &mut r.rust_progress { p.phase = RailPhase::Stock; p.job_train = job2; }
            self.save()?;
            (front, job2)
        };
        let wait_ticks = resume["wait_ticks"].as_i64().unwrap_or(7200);
        // Leave on full/empty or on the long safety timeout. A short
        // inactivity condition makes trains depart half-loaded whenever the
        // mine/chests pause for a few ticks, which starves the belt.
        let schedule = json!([
            {"station": load_name, "wait_conditions": [
                {"type": "full", "compare_type": "and"},
                {"type": "time", "compare_type": "or", "ticks": wait_ticks}
            ]},
            {"station": unload_name, "wait_conditions": [
                {"type": "empty", "compare_type": "and"},
                {"type": "time", "compare_type": "or", "ticks": wait_ticks}
            ]},
        ]);
        let train_info: Json;
        if cap.can_spawn_rolling_stock_directly {
            let id = job2.ok_or_else(|| supply_err("列车施工缺少游戏任务号"))?;
            let status = self.c.wait_job(id, 15.0)?;
            if status["state"].as_str() != Some("done") {
                return Err(supply_err(format!("列车施工未核实完成：{}", status["state"].as_str().unwrap_or("unknown"))));
            }
            let ti = self.c.bridge().call("setup_train", json!({"pos": [front.0, front.1], "records": schedule, "fuel_item": fuel_item, "fuel_count": 150, "insert_fuel": true, "request_fuel": false, "auto": true, "surface": self.c.surface()}))?;
            if !ti.get("ok").map(truthy).unwrap_or(false) {
                return Err(supply_err(format!("列车时刻表配置失败：{}", ti.get("reason").map(py_str).unwrap_or_else(|| "None".into()))));
            }
            let r = self.recs.get_mut(sid).unwrap();
            r.train_activated = true;
            r.pending_schedule = vec![];
            r.pending_mode = String::new();
            train_info = ti;
        } else {
            {
                let r = self.recs.get_mut(sid).unwrap();
                r.pending_schedule = schedule.as_array().cloned().unwrap_or_default();
                r.train_activated = false;
                r.pending_mode = mode.into();
            }
            let try_res = self.c.bridge().call("setup_train", json!({"pos": [front.0, front.1], "records": schedule, "fuel_item": fuel_item, "fuel_count": 150, "insert_fuel": false,
                "request_fuel": !cap.can_spawn_rolling_stock_directly && !cap.requires_walkable_corridor, "auto": true, "surface": self.c.surface()})).unwrap_or(json!({}));
            if try_res.get("ok").map(truthy).unwrap_or(false) {
                if cap.requires_walkable_corridor { self.dispatch_character_refuel(front, &fuel_item); }
                let r = self.recs.get_mut(sid).unwrap();
                r.train_activated = true;
                r.pending_schedule = vec![];
                r.pending_mode = String::new();
                let mut m = try_res.as_object().cloned().unwrap_or_default();
                m.insert("activated".into(), json!(true));
                m.insert("mode".into(), json!(mode));
                train_info = Value::Object(m);
            } else {
                let hook = DeferredHook::new(&format!("rail_direct:{}:spawn_train", sid), "station_built", "spawn_train_and_schedule", crate::world::store::map_from(json!({"line_id": sid, "kind": "direct", "mode": mode})));
                let hid = hook.hook_id.clone();
                register_deferred_hook(self.c.store.as_ref(), &self.c.surface(), hook)?;
                train_info = json!({"pending_mode": mode, "activated": false, "schedule": [load_name, unload_name], "deferred_hook": hid,
                    "hint": "已注册 DeferredHook(station_built -> spawn_train_and_schedule)，车厢建完后自动激活（也可调 activate_trains）"});
            }
        }
        if let Some(p) = &mut self.recs.get_mut(sid).unwrap().rust_progress { p.phase = RailPhase::Submitted; }
        self.save()?;
        let mut out = json!({
            "ok": true, "id": sid, "item": item, "is_fluid": is_fluid,
            "transport": if is_elev { "elevated-rail" } else { "rail" },
            "load_station": load_name, "unload_station": unload_name,
            "load_at": [load_at.0, load_at.1], "unload_at": [unload_at.0, unload_at.1],
            "ore_dist": resume.get("ore_dist").cloned().unwrap_or(json!(0.0)),
            "rail_length": resume.get("rail_length").cloned().unwrap_or(json!(0)),
            "rail_turns": resume.get("rail_turns").cloned().unwrap_or(json!(0)),
            "rail_pieces": resume.get("rail_pieces").cloned().unwrap_or(json!(0)),
            "signals": resume.get("signals").cloned().unwrap_or(json!(0)),
            "elevated_pieces": resume.get("elevated_pieces").cloned().unwrap_or(json!(0)),
            "ramps": resume.get("ramps").cloned().unwrap_or(json!(0)),
            "supports": resume.get("supports").cloned().unwrap_or(json!(0)),
            "foundation_tiles": resume.get("foundation_tiles").cloned().unwrap_or(json!(0)),
            "track_poles": resume.get("track_poles").cloned().unwrap_or(json!(0)),
            "link_poles": resume.get("link_poles").cloned().unwrap_or(json!(0)),
            "unload_belts": resume.get("unload_belts").cloned().unwrap_or(json!(0)),
            "mine": mine_res, "train": train_info,
            "job_infra": job_infra.map(|j| json!(j)).unwrap_or(Value::Null),
            "job_train": job2.map(|j| json!(j)).unwrap_or(Value::Null),
        });
        if is_fluid { out["unload_pipes"] = resume.get("unload_pipes").cloned().unwrap_or(json!(0)); }
        if let Some(power) = resume.get("outpost_power").filter(|v| !v.is_null()) { out["outpost_power"] = power.clone(); }
        if let Some(fb) = self.recs.get(sid).and_then(|r| r.field_box) { out["field_box"] = json!(fb); }
        if !warnings.is_empty() { out["warnings"] = json!(warnings); }
        if !fluid_ports.is_empty() { out["fluid_ports"] = json!(fluid_ports); }
        Ok(out)
    }

    pub fn supply(&mut self, sid: &str, item: &str, target: Tile, target_d: i64, rate: f64, anchors: &[Tile], mode: &str, belt: &str, o: &RailOpts) -> Result<Json> {
        let _timer = crate::core::timing::stage("rail_supply");
        let surface = self.c.surface();
        let journal = self.c.store.as_ref().map(|s| crate::world::journal::StepJournal::new(
            &s.path_for(Some(&surface)), sid, "rail-direct"
        ));
        if let Some(j) = &journal {
            if let Some(intent) = j.pending()? {
                if let Some(rec) = self.recs.get(sid).cloned() {
                    if rec.fully_submitted() {
                        j.clear_after_reconciliation()?;
                        return Ok(json!({"ok": true, "id": sid, "skipped": "已建过", "load_station": rec.load_station, "unload_station": rec.unload_station, "is_fluid": rec.is_fluid,
                            "job_infra": rec.rust_progress.and_then(|p|p.job_infra), "job": rec.rust_progress.and_then(|p|p.job_mine), "job_train": rec.rust_progress.and_then(|p|p.job_train)}));
                    }
                    if let Some(resume) = rec.resume.clone() {
                        let mut w: Vec<String> = resume.get("warnings").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
                        let out = self.finish_phases(sid, &resume, false, &mut w)?;
                        j.clear_after_reconciliation()?;
                        return Ok(out);
                    }
                } else if let Some(prev) = intent.payload.as_ref().and_then(|p| p.get("rec")).cloned() {
                    let mut rec: RailLineRec = serde_json::from_value(prev)
                        .map_err(|_| supply_err("铁路续建记录无法解析"))?;
                    let label = format!("rail:{}", sid);
                    let jobs = self.c.bridge().call("job_status", json!({}))?;
                    let known: Vec<_> = lua_list(&jobs)
                        .iter()
                        .filter(|job| job["label"] == label && job["mode"] == intent.mode)
                        .cloned()
                        .collect();
                    if !known.is_empty() {
                        let state = known[0]["state"].as_str().unwrap_or("unknown");
                        if state == "done" {
                            if let Some(p) = &mut rec.rust_progress {
                                p.job_infra = known[0]["id"].as_i64();
                            }
                            let resume = rec.resume.clone().unwrap_or(Value::Null);
                            self.recs.insert(sid.into(), rec);
                            self.save()?;
                            let mut w: Vec<String> = resume.get("warnings").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
                            let out = self.finish_phases(sid, &resume, false, &mut w)?;
                            j.clear_after_reconciliation()?;
                            return Ok(out);
                        }
                        return Ok(json!({"ok":false,"id":sid,"state":"needs_reconciliation",
                            "reason":"之前的铁路请求可能已下发；未重复施工",
                            "jobs":known,"progress":rec.rust_progress}));
                    }
                    j.clear_after_reconciliation()?;
                } else {
                    let label = format!("rail:{}", sid);
                    let jobs = self.c.bridge().call("job_status", json!({}))?;
                    let known: Vec<_> = lua_list(&jobs).iter().filter(|job| job["label"] == label).cloned().collect();
                    if !known.is_empty() {
                        return Ok(json!({"ok":false,"id":sid,"state":"needs_reconciliation",
                            "reason":"之前的铁路请求可能已下发；未重复施工",
                            "jobs":known,"progress":self.recs.get(sid).and_then(|r|r.rust_progress)}));
                    }
                    j.clear_after_reconciliation()?;
                }
            }
        }
        if let Some(r) = self.recs.get(sid).cloned() {
            if r.fully_submitted() {
                return Ok(json!({"ok": true, "id": sid, "skipped": "已建过", "load_station": r.load_station, "unload_station": r.unload_station, "is_fluid": r.is_fluid,
                    "job_infra":r.rust_progress.and_then(|p|p.job_infra),"job":r.rust_progress.and_then(|p|p.job_mine),"job_train":r.rust_progress.and_then(|p|p.job_train)}));
            }
            if let Some(resume) = r.resume.clone() {
                let mut w: Vec<String> = resume.get("warnings").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
                let out = self.finish_phases(sid, &resume, false, &mut w)?;
                if let Some(j) = &journal {
                    if j.pending()?.is_some() { j.clear_after_reconciliation()?; }
                }
                return Ok(out);
            }
            return Ok(json!({"ok":false,"id":sid,"state":"needs_reconciliation",
                "reason":"既有铁路只提交了部分阶段；未重复下发，请先核对游戏施工任务",
                "progress":r.rust_progress}));
        }
        self.validate_supply(item, &o.elevated)?;
        let data = self.c.data();
        let tech = self.c.tech();
        let is_fluid = data.is_fluid(item);
        let drill_fallback = match data.resources.get(item) {
            Some(r) if r.category == "hard-solid" => BIG_DRILL,
            _ if item == "scrap"
                && data.recipes.contains_key(BIG_DRILL)
                && tech.recipe_enabled(BIG_DRILL) => BIG_DRILL,
            _ => o.drill.as_str(),
        };
        let drill_used = drill_fallback;
        let planned_drills = if is_fluid {
            0
        } else if drill_used == BIG_DRILL {
            big_drills_for(item, rate, &data)
        } else {
            drills_for(item, rate, drill_used, &data).unwrap_or(1)
        };
        let drill_kw_total = planned_drills as f64
            * if drill_used == BIG_DRILL { BIG_DRILL_KW } else { drill_kw(drill_used) };
        // The remote loading station's electric inserters draw from the same
        // isolated outpost grid as the drills; size storage for both so a dry
        // Fulgora day does not brown out the mine or the train loading.
        let station_inserter_kw = |lays: &[Layout]| -> f64 {
            lays.iter()
                .flat_map(|l| l.entities.iter())
                .filter_map(|e| match e.name.as_str() {
                    "fast-inserter" => Some(46.0),
                    "bulk-inserter" | "long-handed-inserter" => Some(20.0),
                    "stack-inserter" => Some(336.0),
                    "inserter" => Some(13.2),
                    _ => None,
                })
                .sum()
        };
        let outpost_required_kw = if is_fluid { 400.0 } else { drill_kw_total + 200.0 };
        let pole = self.rail_pole();
        let use_fuel = self.default_fuel(&o.fuel);
        let mut inserter = tech.best("inserter", &data, None);
        if data.inserters.contains_key("bulk-inserter") && tech.entity_enabled("bulk-inserter", &data) {
            // Bulk inserters (Fulgora) move several items per swing; the
            // station chests buffer the belt, so wagon transfer is otherwise
            // the train-cycle bottleneck.
            inserter = "bulk-inserter".into();
        } else if inserter == "inserter" && tech.recipe_enabled("fast-inserter") {
            inserter = "fast-inserter".into();
        }
        let surf = self.c.surface().to_lowercase();
        let can_elev = o.elevated != "never" && self.has_elevated_tech();
        let prefer_elev = o.elevated == "always" || (o.elevated == "auto" && can_elev && ["fulgora", "vulcanus", "aquilo"].contains(&surf.as_str()));
        let required_reserve = if is_fluid { 0.0 } else { self.required_reserve(item, rate, o.reserve_packs) };
        let min_tile_drills = if item == "scrap" { big_drills_for(item, rate, &data) } else { planned_drills };
        let picked = if is_fluid {
            self.pick_fluid_sources(item, target, o.max_radius, o.min_dist)
        } else {
            self.pick_clusters_for(item, target, o.max_radius, o.min_dist, &o.exclude_fields, min_tile_drills, required_reserve)
        };
        let clusters = match picked {
            Ok(v) => v,
            Err(e) if is_supply_err(&e) => return Ok(json!({
                "ok": false, "id": sid, "state": "blocked", "rail_possible": false,
                "reason": e.to_string(), "failed_fields": [],
            })),
            Err(e) => return Err(e),
        };
        let (load_name, unload_name) = line_station_names(item, sid);
        let ko_boxes = self.sup.keepout();
        let active: Vec<(i64, i64, i64, i64)> = if ko_boxes.len() > 3 { ko_boxes[..3].to_vec() } else { ko_boxes.clone() };
        let min_south = active.iter().map(|b| b.3 + 8).max().unwrap_or(target.1 + 28);
        let make_station = |st_mode: &str, st_name: &str, facing: i64| -> Result<Layout> {
            if is_fluid {
                let mut s = FluidStationSpec::new(st_mode, item, st_name);
                s.wagons = o.wagons;
                s.facing = facing;
                s.pole = pole.clone();
                s.inserter = inserter.clone();
                return build_fluid_station(&s, &data);
            }
            let mut s = StationSpec::new(st_mode, item, st_name);
            s.wagons = o.wagons;
            s.facing = facing;
            s.belt = belt.into();
            s.inserter = inserter.clone();
            s.pole = pole.clone();
            build_train_station(&s, &data)
        };
        struct Chosen {
            cluster: Json,
            unload_lay: Layout,
            unload_world: Layout,
            ux: i64,
            uy: i64,
            unload_tiles: HashSet<Tile>,
            load_world: Layout,
            lx: i64,
            ly: i64,
            load_tiles: HashSet<Tile>,
            rpath: RailPath,
            station_obs: HashSet<Tile>,
        }
        let shared_chunks=RailChunks::default();
        let mut chosen: Option<Chosen> = None;
        let mut last_err = String::new();
        let mut failed_fields: Vec<[f64; 4]> = Vec::new();
        let candidate_started = std::time::Instant::now();
        let candidate_limit = std::time::Duration::from_secs(RAIL_CANDIDATE_LIMIT_S);
        let deadline_reason = || format!("候选矿点与车站选址超过 {} 秒时间上限，已返回可排除候选", RAIL_CANDIDATE_LIMIT_S);
        'clusters: for cluster in clusters.iter().take(128) {
            if candidate_started.elapsed() >= candidate_limit {
                last_err = deadline_reason();
                if let Some(cb) = cluster_box(cluster) { failed_fields.push(cb); }
                break;
            }
            let ore_cx = py_round0(cluster["center"]["x"].as_f64().unwrap_or(0.0));
            let ore_cy = py_round0(cluster["center"]["y"].as_f64().unwrap_or(0.0));
            let b = lua_list(cluster.get("box").unwrap_or(&Value::Null));
            let gi = |i: usize| b.get(i).and_then(as_f64).unwrap_or(0.0) as i64;
            let (ox0, oy0, ox1, oy1) = (gi(0), gi(1), gi(2), gi(3));
            let ore_east = ore_cx >= target.0;
            let unload_facing = if ore_east { W } else { E };
            let unload_lay = make_station("unload", &unload_name, unload_facing)?;
            let step_x = if ore_east { 180 } else { -180 };
            let base_y = (target.1 + 28).max(min_south);
            let anchors_u = [(target.0, base_y), (target.0 + step_x, base_y), (target.0, base_y + 200), (target.0 + step_x, base_y + 200)];
            let mut tried_u: Vec<(i64, i64)> = Vec::new();
            for ua in anchors_u {
                if candidate_started.elapsed() >= candidate_limit {
                    last_err = deadline_reason();
                    if let Some(cb) = cluster_box(cluster) { failed_fields.push(cb); }
                    break 'clusters;
                }
                let (ux, uy) = match self.find_station_site(&unload_lay, ua, mode, &ko_boxes, &HashSet::new(), 140, 6) {
                    Ok(v) => v,
                    Err(e) if is_supply_err(&e) => {
                        last_err = e.to_string();
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if tried_u.iter().any(|&(px, py)| ((ux - px) as f64).hypot((uy - py) as f64) < 40.0) {
                    continue;
                }
                tried_u.push((ux, uy));
                let unload_world = unload_lay.moved(ux, uy);
                let unload_tiles: HashSet<Tile> = unload_world.entities.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                let ure = unload_lay.info.get("rail_exit").cloned().unwrap_or(Value::Null);
                let start_c = (ux + ure["cx"].as_i64().unwrap_or(0), uy + ure["cy"].as_i64().unwrap_or(0));
                let start_d = ure["d"].as_i64().unwrap_or(0);
                let ore_avoid = (ox0 - 2, oy0 - 2, ox1 + 2, oy1 + 2);
                let u_rail_y = uy + ure["cy"].as_i64().unwrap_or(0);
                let primary = if ore_east { E } else { W };
                for load_facing in [primary, opposite(primary)] {
                    if candidate_started.elapsed() >= candidate_limit {
                        last_err = deadline_reason();
                        if let Some(cb) = cluster_box(cluster) { failed_fields.push(cb); }
                        break 'clusters;
                    }
                    let load_lay = make_station("load", &load_name, load_facing)?;
                    let side_x = if load_facing == E { ox0 - load_lay.size().0 - 8 } else { ox1 + 8 };
                    let lre = load_lay.info.get("rail_exit").cloned().unwrap_or(Value::Null);
                    let lcy = lre["cy"].as_i64().unwrap_or(0);
                    let mut la = (side_x, ore_cy);
                    let dd = ((ore_cy + lcy) - u_rail_y).abs();
                    if 0 < dd && dd < 30 {
                        la = (side_x, u_rail_y - lcy);
                    }
                    let mut av_boxes = ko_boxes.clone();
                    av_boxes.push(ore_avoid);
                    let (lx, ly) = match self.find_station_site(&load_lay, la, mode, &av_boxes, &unload_tiles, 110, 4) {
                        Ok(v) => v,
                        Err(e) if is_supply_err(&e) => {
                            last_err = e.to_string();
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    let load_world = load_lay.moved(lx, ly);
                    let load_tiles: HashSet<Tile> = load_world.entities.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                    let goal_c = (lx + lre["cx"].as_i64().unwrap_or(0), ly + lcy);
                    let goal_d = opposite(lre["d"].as_i64().unwrap_or(0));
                    let pad = 128;
                    let rbox = (start_c.0.min(goal_c.0) - pad, start_c.1.min(goal_c.1) - pad, start_c.0.max(goal_c.0) + pad, start_c.1.max(goal_c.1) + pad);
                    let ends: HashSet<Tile> = [-1, 0].iter().flat_map(|dx| [-1, 0].iter().flat_map(move |dy| [(start_c.0 + dx, start_c.1 + dy), (goal_c.0 + dx, goal_c.1 + dy)])).collect();
                    let station_obs: HashSet<Tile> = unload_tiles.union(&load_tiles).copied().filter(|t| !ends.contains(t)).collect();
                    let blocker = self.lazy_blocker(&station_obs, false, &shared_chunks)?;
                    let melt = if surf == "aquilo" { Some(self.lazy_blocker(&station_obs, true, &shared_chunks)?) } else { None };
                    let mut rpath: Option<RailPath> = None;
                    let _tg = crate::core::timing::stage("rail_route");
                    if !prefer_elev {
                        let rb = melt.as_ref().unwrap_or(&blocker);
                        let r = route_rail(start_c, start_d, goal_c, goal_d, &|t| rb.is_blocked(t), rbox, RAIL_BUDGET, false, None, None);
                        rb.take_err()?;
                        match r {
                            Ok(p) => rpath = Some(p),
                            Err(e) if is_rail_err(&e) => last_err = format!("地面铁轨寻路失败：{}", e),
                            Err(e) => return Err(e),
                        }
                    }
                    if rpath.is_none() && can_elev {
                        let lt = self.lazy_terrain(&station_obs, o.allow_foundation)?;
                        let tf = |t: Tile| lt.terrain(t);
                        let ff = |t: Tile| lt.foundation_ok(t);
                        let r = route_rail(start_c, start_d, goal_c, goal_d, &|t| blocker.is_blocked(t), rbox, RAIL_BUDGET, true, Some(&tf), if lt.has_found { Some(&ff) } else { None });
                        blocker.take_err()?;
                        lt.take_err()?;
                        match r {
                            Ok(p) => rpath = Some(p),
                            Err(e) if is_rail_err(&e) => last_err = format!("高架铁轨寻路失败：{}", e),
                            Err(e) => return Err(e),
                        }
                    }
                    if let Some(rp) = rpath {
                        chosen = Some(Chosen { cluster: cluster.clone(), unload_lay: unload_lay.clone(), unload_world, ux, uy, unload_tiles: unload_tiles.clone(), load_world, lx, ly, load_tiles, rpath: rp, station_obs });
                        break 'clusters;
                    }
                }
            }
            if let Some(cb) = cluster_box(cluster) {
                failed_fields.push(cb);
            }
        }
        let Some(ch) = chosen else {
            let reason = if last_err.is_empty() { "找不到可铺设铁轨的车站与路线".to_string() } else { last_err };
            return Ok(json!({
                "ok": false, "id": sid, "state": "blocked", "rail_possible": false,
                "reason": reason, "failed_fields": failed_fields,
            }));
        };
        let failed_field_box = cluster_box(&ch.cluster);
        let post_result: Result<Json> = (|| -> Result<Json> {
            let blocker = self.lazy_blocker(&ch.station_obs, false, &shared_chunks)?;
            let mut warnings: Vec<String> = Vec::new();
            if canonical_planet(&surf) == "vulcanus" {
                let b = lua_list(ch.cluster.get("box").unwrap_or(&Value::Null));
                let f = |i: usize| b.get(i).and_then(as_f64).unwrap_or(0.0);
                let cb = (f(0), f(1), f(2), f(3));
                let (cx, cy) = ((cb.0 + cb.2) / 2.0, (cb.1 + cb.3) / 2.0);
                let half = (cb.2 - cb.0).max(cb.3 - cb.1) / 2.0;
                let dboxes = self.c.demolisher_boxes(Some((cx, cy)), half + 16.0 + 256.0);
                if dboxes.iter().any(|d| cb.0 - 16.0 <= d.2 && d.0 <= cb.2 + 16.0 && cb.1 - 16.0 <= d.3 && d.1 <= cb.3 + 16.0) {
                    warnings.push("告警：所选火山星远矿落入活跃毁灭者领地，施工前请先用 plan_demolisher_killbox 清理".into());
                }
            }
            let rpath = &ch.rpath;
            let is_elev = rpath.elevated_pieces > 0;
            let rail_tiles: HashSet<Tile> = rpath.rails.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
            let u_poles: Vec<Tile> = ch.unload_world.entities.iter().filter(|e| data.poles.contains_key(&e.name)).map(|e| e.tile()).collect();
            let l_poles: Vec<Tile> = ch.load_world.entities.iter().filter(|e| data.poles.contains_key(&e.name)).map(|e| e.tile()).collect();
            let u_port = ch.unload_world.ports[0].clone();
            let l_port = ch.load_world.ports[0].clone();
            let port_keep: HashSet<Tile> = [u_port.outside(), l_port.outside(), target].into_iter().collect();
            let track_pole = self.track_pole(is_elev);
            let extra_avoid: HashSet<Tile> = o.extra_avoid.clone().unwrap_or_default();
            let pole_blocked = |t: Tile| rail_tiles.contains(&t) || ch.unload_tiles.contains(&t) || ch.load_tiles.contains(&t) || port_keep.contains(&t) || extra_avoid.contains(&t) || blocker.is_blocked(t);
            let (track_poles, power_ok) = poles_along_rail_checked(&rpath.centers, &u_poles, &l_poles, &track_pole, &data, &pole_blocked)?;
            let load_station_kw = station_inserter_kw(&[ch.load_world.clone()]);
            let outpost_required_kw = if is_fluid { outpost_required_kw } else { drill_kw_total + load_station_kw + 200.0 };
            blocker.take_err()?;
            let mut remote_power_ents: Vec<Entity> = Vec::new();
            let mut outpost_power: Option<Json> = None;
            if !power_ok {
                if canonical_planet(&surf) == "fulgora"
                    && !l_poles.is_empty()
                    && tech.recipe_enabled("lightning-rod")
                    && tech.recipe_enabled("accumulator")
                {
                    let cb = lua_list(ch.cluster.get("box").unwrap_or(&Value::Null));
                    let cluster_box = if cb.len() >= 4 {
                        Some((
                            cb[0].as_f64().unwrap_or(0.0).floor() as i64 - 1,
                            cb[1].as_f64().unwrap_or(0.0).floor() as i64 - 1,
                            cb[2].as_f64().unwrap_or(0.0).ceil() as i64 + 1,
                            cb[3].as_f64().unwrap_or(0.0).ceil() as i64 + 1,
                        ))
                    } else {
                        None
                    };
                    let l_out = l_port.outside();
                    let mut blocked_power = |t: Tile| {
                        pole_blocked(t)
                            || ((t.0 - l_out.0).abs() <= 2 && (t.1 - l_out.1).abs() <= 2)
                            || cluster_box.is_some_and(|(x0, y0, x1, y1)| {
                                t.0 >= x0 && t.0 <= x1 && t.1 >= y0 && t.1 <= y1
                            })
                    };
                    // 25% storage margin over the dry spell so the isolated outpost
                    // does not brown out at the end of a day; 40 kW per accumulator.
                    let outpost_sized_kw = outpost_required_kw * 1.25;
                    let clusters_for_kw = ((outpost_sized_kw / 40.0).ceil() as usize).div_ceil(4).max(1);
                    remote_power_ents = build_fulgora_load_power(
                        &l_poles,
                        &pole,
                        &data,
                        &mut blocked_power,
                        clusters_for_kw * 3 + 2,
                        outpost_sized_kw,
                        0,
                    );
                    blocker.take_err()?;
                    if !remote_power_ents.is_empty() {
                        let accumulators = remote_power_ents.iter().filter(|e| e.name == "accumulator").count();
                        let lightning_rods = remote_power_ents.iter().filter(|e| e.name == "lightning-rod").count();
                        let capacity_kw = accumulators as f64 * 40.0;
                        outpost_power = Some(json!({
                            "required_kw": py_round(outpost_required_kw, 1),
                            "accumulators": accumulators,
                            "lightning_rods": lightning_rods,
                            "capacity_kw": py_round(capacity_kw, 1),
                        }));
                        if capacity_kw + 1e-6 < outpost_required_kw {
                            return Err(supply_err(format!(
                                "远端采矿供电容量不足：蓄电池 {} kW 低于钻机与装货站需求 {} kW（需补更多避雷针/蓄电池）",
                                capacity_kw.round() as i64, outpost_required_kw.round() as i64
                            )));
                        }
                    }
                }
                if remote_power_ents.is_empty() {
                    if canonical_planet(&surf) == "fulgora"
                        && tech.recipe_enabled("lightning-rod")
                        && tech.recipe_enabled("accumulator")
                    {
                        return Err(supply_err(format!(
                            "远端采矿供电容量不足：未能布置蓄电池/避雷针，需求 {} kW",
                            outpost_required_kw.round() as i64
                        )));
                    }
                    warnings.push(if is_elev { "跨海/跨熔岩高架段超出电杆拉线跨度，远程装货站需本地独立供电（如福尔戈拉避雷网+蓄电池）".into() } else { "沿轨电杆被水域/冰面截断无法贯通，远程装货站需本地独立供电（如阿奎罗本地加热塔/聚变电站）".into() });
                }
            }
            let mut bus_poles: Vec<Tile> = anchors.to_vec();
            bus_poles.extend(self.c.bus_poles(None));
            let mut link_poles: Vec<Entity> = Vec::new();
            if !bus_poles.is_empty() && !u_poles.is_empty() {
                let mut best: Option<(Tile, Tile, f64)> = None;
                for p in &u_poles {
                    for q in &bus_poles {
                        let d = dist_i(*p, *q);
                        if best.map(|b| d < b.2).unwrap_or(true) {
                            best = Some((*p, *q, d));
                        }
                    }
                }
                let (a, b, _) = best.unwrap();
                let wire = data.poles[&pole].wire_distance.min(data.poles[&tech.best("pole", &data, None)].wire_distance);
                let av: HashSet<Tile> = ch.unload_tiles.iter().chain(rail_tiles.iter()).chain(port_keep.iter()).chain(extra_avoid.iter()).copied().collect();
                link_poles = self.c.pole_line(a, b, &pole, Some(&av), 48, Some(wire))
                    .map_err(|error| match error {
                        Error::Command(reason) => supply_err(format!("卸货站无法接入电网：{reason}")),
                        other => other,
                    })?;
            }
            // Scrap rail receivers join the existing recycler external feed belt
            // (the old depleted belt record becomes the rail-fed consumer state).
            let mut join_info: Option<Json> = None;
            let mut join_entities: Vec<Entity> = Vec::new();
            if item == "scrap" {
                if let Some(rj) = self.receiver_join.clone() {
                    let start: Tile = serde_json::from_value(rj["port"]["at"].clone())
                        .map_err(|_| supply_err("铁路接收口输出口坐标缺失"))?;
                    let start_d = rj["port"]["d"].as_i64().unwrap_or(0);
                    let rec_id = self
                        .sup
                        .rail_consumer_recs()
                        .into_iter()
                        .next()
                        .ok_or_else(|| supply_err("找不到可接入废料的外部送料记录"))?;
                    let sink = join_sink_geometry(&rj);
                    let join = self
                        .sup
                        .plan_rail_join(&rec_id, item, start, start_d, belt, &pole, anchors, sink, mode)?;
                    join_entities = serde_json::from_value(join["entities"].clone()).unwrap_or_default();
                    join_info = Some(json!({
                        "rec": rec_id,
                        "line": sid,
                        "plan": sid.strip_suffix(":rail").unwrap_or(sid),
                        "receiver": rj.get("receiver_module").cloned().unwrap_or(json!("")),
                        "rate": rate,
                        "entities": join_entities.clone(),
                        "feed_tiles": join["feed_tiles"],
                        "start": [start.0, start.1],
                        "sink": rj.get("sink").cloned().unwrap_or(Value::Null),
                        "splitter": join["splitter"],
                    }));
                }
            }
            let mut planned_infra: Vec<Entity> = ch.unload_world.entities.clone();
            planned_infra.extend(ch.load_world.entities.iter().cloned());
            planned_infra.extend(join_entities.iter().cloned());
            planned_infra.extend(rpath.rails.iter().cloned());
            planned_infra.extend(track_poles.iter().cloned());
            planned_infra.extend(remote_power_ents.iter().cloned());
            planned_infra.extend(link_poles.iter().cloned());
            let mut infra_tiles: FxSet<Tile> = planned_infra.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
            infra_tiles.extend(extra_avoid.iter().copied());
            let u_conn: Vec<Entity> = if is_fluid {
                let ctx = self.c.clone();
                let fl = FluidSupplier::new(ctx, &mut self.sup);
                let world_now = fl.world_entities();
                let goals: HashSet<Tile> = [target].into_iter().collect();
                let av: FxSet<Tile> = extra_avoid.iter().copied().filter(|t| *t != u_port.outside() && *t != target).collect();
                let u_pipe = fl.route_leg(item, u_port.outside(), &goals, &world_now, &planned_infra, &av, Some(FIRST_WATER))?;
                let mut taken: FxSet<Tile> = world_now.iter().chain(planned_infra.iter()).chain(u_pipe.iter()).flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                taken.extend(port_keep.iter().copied());
                let mut anc = u_poles.clone();
                anc.extend(bus_poles.iter().copied());
                let ea: FxSet<Tile> = extra_avoid.iter().copied().collect();
                let pp = fl.pump_poles(&u_pipe, &anc, &pole, &mut taken, &ea)?;
                let mut v = u_pipe;
                v.extend(pp);
                v
            } else {
                let mut av = infra_tiles.clone();
                av.remove(&u_port.outside());
                av.remove(&target);
                let mut routed = None;
                for _attempt in 0..6 {
                    let path = self.sup.route(
                        belt, u_port.outside(), u_port.d, target, target_d,
                        &planned_infra, &av, true, true, None, false, None, None,
                    )?;
                    let check = self.c.bridge().call("check_placement", json!({
                        "surface": self.c.surface(), "mode": mode,
                        "entities": self.c.to_specs(&path), "atomic": true,
                    }))?;
                    let bad = check.get("conflicts").and_then(Value::as_array)
                        .map(|a| a.to_vec()).unwrap_or_default();
                    if bad.is_empty() {
                        routed = Some(path);
                        break;
                    }
                    let pts: Vec<(f64, f64)> = bad.iter().filter_map(|c| {
                        Some((c.get("x")?.as_f64()?, c.get("y")?.as_f64()?))
                    }).collect();
                    let mut added = false;
                    for t in self.sup.cliff_tiles(&pts) {
                        added |= av.insert(t);
                    }
                    for c in &bad {
                        if let (Some(x), Some(y)) = (c.get("x").and_then(as_f64), c.get("y").and_then(as_f64)) {
                            let (tx, ty) = (x.floor() as i64, y.floor() as i64);
                            for dx in -1..=1 {
                                for dy in -1..=1 {
                                    added |= av.insert((tx + dx, ty + dy));
                                }
                            }
                        }
                    }
                    if !added { break; }
                }
                routed.ok_or_else(|| supply_err("卸货站到接收口的送料带预检冲突，无法绕开悬崖或障碍".to_string()))?
            };
            let mut track_signals: Vec<Entity> = Vec::new();
            if o.signals {
                if tech.recipe_enabled("rail-signal") {
                    let mut sig_occ: HashSet<Tile> = planned_infra.iter().chain(u_conn.iter()).flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
                    sig_occ.extend(extra_avoid.iter().copied());
                    sig_occ.extend(port_keep.iter().copied());
                    let mut cand: HashSet<Tile> = HashSet::new();
                    for e in &rpath.rails {
                        if e.name != STRAIGHT_RAIL {
                            continue;
                        }
                        let (rcx, rcy) = (e.x + 1, e.y + 1);
                        if e.d == E || e.d == W {
                            cand.insert((rcx, rcy + 1));
                            cand.insert((rcx, rcy - 2));
                        } else {
                            cand.insert((rcx + 1, rcy));
                            cand.insert((rcx - 2, rcy));
                        }
                    }
                    for ct in cand {
                        if !sig_occ.contains(&ct) && blocker.is_blocked(ct) {
                            sig_occ.insert(ct);
                        }
                    }
                    blocker.take_err()?;
                    track_signals = place_track_signals(rpath, &data, &sig_occ, 32)?;
                } else {
                    warnings.push("rail-signal 尚未解锁，本次已跳过沿轨自动信号灯布设".into());
                }
            }
            let mut phase1 = planned_infra.clone();
            phase1.extend(u_conn.iter().cloned());
            phase1.extend(track_signals.iter().cloned());
            let phase1_shield_tiles: Vec<Tile> = if mode == "ghost" {
                Vec::new()
            } else {
                let mut tiles: Vec<Tile> = phase1.iter().flat_map(|e| e.tiles()).collect();
                tiles.sort_unstable();
                tiles.dedup();
                tiles
            };
            let stock_entities = rolling_stock_entities(&ch.unload_lay.info, ch.ux, ch.uy);
            let train_front = stock_entities.first().map(Entity::center).unwrap_or((0.0, 0.0));
            let cargo_per_wagon = if is_fluid {
                50_000.0
            } else {
                40.0 * data.items.get(item).map(|p| p.stack_size.max(1) as f64).unwrap_or(50.0)
            };
            let fill_ticks = (o.wagons as f64 * cargo_per_wagon / rate.max(0.05) * 60.0).ceil() as i64;
            let wait_ticks = (fill_ticks.saturating_mul(5) / 4 + 600).max(7200);
            let field_box = ch.cluster.get("box").and_then(|b| b.as_array()).and_then(|b| {
                if b.len() < 4 { return None; }
                Some([b[0].as_f64()?, b[1].as_f64()?, b[2].as_f64()?, b[3].as_f64()?])
            });
            let resume_json = json!({
                "item": item,
                "rate": rate,
                "reserve_packs": o.reserve_packs,
                "mode": mode,
                "belt": belt,
                "pole": pole,
                "fuel_item": use_fuel,
                "is_fluid": is_fluid,
                "is_elev": is_elev,
                "load_station": load_name,
                "unload_station": unload_name,
                "load_at": [ch.lx, ch.ly],
                "unload_at": [ch.ux, ch.uy],
                "wagons": o.wagons,
                "l_port": serde_json::to_value(&l_port).unwrap_or(Value::Null),
                "l_poles": l_poles,
                "drill_used": drill_used,
                "target": [target.0, target.1],
                "target_d": target_d,
                "anchors": anchors,
                "phase1_shield_tiles": phase1_shield_tiles,
                "join": join_info.clone().unwrap_or(Value::Null),
                "stock": serde_json::to_value(&stock_entities).unwrap_or(Value::Null),
                "train_pos": [train_front.0, train_front.1],
                "wait_ticks": wait_ticks,
                "outpost_power": outpost_power.clone().unwrap_or(Value::Null),
                "warnings": warnings.clone(),
                "ore_dist": py_round(ch.cluster.get("dist").and_then(as_f64).unwrap_or(0.0), 1),
                "rail_length": rpath.length_tiles,
                "rail_turns": rpath.turns,
                "rail_pieces": rpath.rails.len(),
                "signals": track_signals.len(),
                "elevated_pieces": rpath.elevated_pieces,
                "ramps": rpath.ramps,
                "supports": rpath.supports,
                "foundation_tiles": rpath.foundation_tiles.len(),
                "track_poles": track_poles.len(),
                "link_poles": link_poles.len(),
                "unload_belts": if is_fluid { 0 } else { u_conn.len() },
                "unload_pipes": if is_fluid { u_conn.len() } else { 0 },
                "drills": planned_drills,
            });
            let mut rec_preview = RailLineRec {
                id: sid.into(),
                item: item.into(),
                load_station: load_name.clone(),
                unload_station: unload_name.clone(),
                load_at: (ch.lx, ch.ly),
                unload_at: (ch.ux, ch.uy),
                wagons: o.wagons,
                entities: phase1.clone(),
                train_pos: None,
                mine_sid: String::new(),
                length_tiles: rpath.length_tiles,
                turns: rpath.turns,
                elevated: is_elev,
                ramps: rpath.ramps,
                supports: rpath.supports,
                foundation_tiles: rpath.foundation_tiles.len() as i64,
                fluid_ports: vec![],
                is_fluid,
                signals: track_signals.len() as i64,
                fuel_item: use_fuel.clone(),
                pending_schedule: vec![],
                train_activated: true,
                pending_mode: String::new(),
                rust_progress: Some(RailProgress { phase: RailPhase::Infrastructure, job_infra: None, job_mine: None, job_train: None }),
                field_box,
                resume: Some(resume_json.clone()),
            };
            let cap = host_capability(&self.c, Some(mode), None);
            let intent=crate::world::journal::Intent{plan:sid.into(),step:"rail-direct".into(),
                surface:surface.clone(),mode:mode.into(),payload:Some(json!({
                    "item":item,"target":target,"job_label":format!("rail:{sid}"),"total":phase1.len(),
                    "rec": serde_json::to_value(&rec_preview).unwrap_or(Value::Null)
                }))};
            let terraform_first = !rpath.foundation_tiles.is_empty();
            if terraform_first {
                if let Some(j) = &journal {j.begin(&intent)?;}
                let agent = self.c.s.read().unwrap().agent_id.clone();
                let tf = self.c.bridge().call("terraform", json!({"tiles": rpath.foundation_tiles.iter().map(|t| json!([t.0, t.1])).collect::<Vec<_>>(), "cliffs": [], "tile_item": "foundation", "mode": mode, "agent": agent, "surface": self.c.surface()}))?;
                if tf.get("ok") == Some(&json!(false)) || tf.get("accepted") == Some(&json!(false)) {
                    let why = tf.get("reason").filter(|v| truthy(v)).map(|v| if let Value::String(s) = v { s.clone() } else { py_repr(v) }).unwrap_or_else(|| py_repr(&tf));
                    return Err(supply_err(format!("高架桥墩铺设 foundation 失败：{}", why)));
                }
                if cap.requires_walkable_corridor && tf.get("queued").map(truthy).unwrap_or(false) {
                    return Ok(json!({"ok": false, "pending_terraform": true, "reason": "高架桥墩 foundation 铺地任务已下发给 AI 角色，待角色铺完后再次调用完成建轨", "foundation_tiles": rpath.foundation_tiles.len(), "terraform": tf}));
                }
            }
            let specs1 = self.c.to_specs(&phase1);
            let pre = self.c.bridge().call("check_placement", json!({"entities": specs1, "mode": mode, "surface": self.c.surface()}))?;
            let conflicts: Vec<Json> = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
            if !conflicts.is_empty() || pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0) > 0 {
                let ex3: Vec<String> = conflicts.iter().take(3).map(|c| py_tuple_repr(&[c.get("name").cloned().unwrap_or(Value::Null), c.get("x").cloned().unwrap_or(Value::Null), c.get("y").cloned().unwrap_or(Value::Null), c.get("reason").cloned().unwrap_or(Value::Null)])).collect();
                return Err(supply_err(format!("铁路 Phase 1 预检冲突 {} 处：[{}]", conflicts.len(), ex3.join(", "))));
            }
            if !terraform_first {if let Some(j) = &journal {j.begin(&intent)?;}}
            // Planned remote power rods already protect their own footprint. Do
            // not pre-build unconnected shield rods inside that coverage: they
            // would absorb lightning strikes and waste the energy instead of the
            // connected outpost grid receiving it.
            let phase1_shield_pre_tiles: Vec<Tile> = if remote_power_ents.is_empty() {
                phase1_shield_tiles.clone()
            } else {
                let planned_rods: Vec<(f64, f64)> = remote_power_ents
                    .iter()
                    .filter(|e| e.name == "lightning-rod" || e.name == "lightning-collector")
                    .flat_map(|e| e.tiles().collect::<Vec<_>>())
                    .map(|t| (t.0 as f64 + 0.5, t.1 as f64 + 0.5))
                    .collect();
                phase1_shield_tiles
                    .iter()
                    .copied()
                    .filter(|&t| {
                        let p = (t.0 as f64 + 0.5, t.1 as f64 + 0.5);
                        planned_rods.iter().all(|&c| dist_f(c, p) > 14.5)
                    })
                    .collect()
            };
            let phase1_shield_pre = if mode != "ghost" {
                Some(shield_tiles_lightning_avoid(&self.c, &phase1_shield_pre_tiles, mode, true, &phase1_shield_tiles)
                    .unwrap_or_else(|ex| json!({"ok": false, "error": ex.to_string()})))
            } else {
                None
            };
            let sub1 = self.c.bridge().call("build", json!({"entities": specs1, "mode": mode, "label": format!("rail:{}", sid), "atomic": true, "surface": self.c.surface()}))?;
            if !sub1.get("accepted").map(truthy).unwrap_or(false) {
                if !terraform_first && sub1["accepted"]==false {if let Some(j) = &journal {j.clear_after_reconciliation()?;}}
                return Err(supply_err(format!("游戏拒绝建铁路：{}", sub1.get("reason").map(py_str).unwrap_or_else(|| "None".into()))));
            }
            let job1 = sub1.get("job").and_then(as_i64);
            if let Some(p) = &mut rec_preview.rust_progress {
                p.job_infra = job1;
            }
            self.recs.insert(sid.into(), rec_preview);
            let mut ddu = IndexMap::new();
            ddu.insert(self.store_key(), self.recs_json());
            self.c.commit_logistics_artifacts(CommitArgs {
                description: format!("rail_direct:{}", sid),
                corridor_id: Some(format!("cor:rail:{}", sid)),
                corridor_kind: Some("rail_trunk".into()),
                corridor_entities: rpath.rails.clone(),
                port_kind: Some(if is_fluid { "fluid".into() } else { "belt".into() }),
                port_resources: vec![item.into()],
                port_target: Some(target),
                connector_id: format!("cor:rail:{}", sid),
                built_entities: phase1.clone(),
                module_id: sid.into(),
                district_data_updates: ddu,
                ..Default::default()
            })?;
            if !cap.requires_walkable_corridor {
                let id = job1.ok_or_else(|| supply_err("铁路施工缺少游戏任务号"))?;
                let st1 = self.c.wait_job(id, 30.0)?;
                let s = st1.get("state");
                if s.and_then(|v| v.as_str()) != Some("done") {
                    return Err(supply_err(format!("铁路 Phase 1 施工未核实完成：{}", s.map(py_str).unwrap_or_default())));
                }
            }
            let phase1_shield = phase1_shield_pre.map(|report| {
                if report["ok"] != true {
                    let count = report["uncovered_count"].as_i64().unwrap_or(0);
                    warnings.push(format!("铁路/车站新建设施防雷覆盖不完整：未覆盖 {} 格", count));
                }
                report
            });
            let mut out = self.finish_phases(sid, &resume_json, true, &mut warnings)?;
            if let Some(report) = &phase1_shield {
                out["lightning_shield"] = report.clone();
            }
            if !failed_fields.is_empty() {
                out["failed_fields"] = json!(failed_fields);
            }
            if let Some(j) = &journal {
                if j.pending()?.is_some() {
                    j.clear_after_reconciliation()?;
                }
            }
            Ok(out)
        })();
        match post_result {
            Ok(out) => Ok(out),
            Err(error) => {
                let reason = error.to_string();
                let mut reply = json!({
                    "ok": false, "id": sid, "state": "blocked", "rail_possible": false,
                    "reason": reason, "failed_fields": failed_fields,
                });
                if let Some(box4) = failed_field_box {
                    let box_json = json!(box4);
                    let already = reply["failed_fields"].as_array().is_some_and(|a| a.iter().any(|b| b == &box_json));
                    if !already {
                        if let Some(arr) = reply["failed_fields"].as_array_mut() { arr.push(box_json.clone()); }
                    }
                    reply["field_box"] = box_json;
                }
                Ok(reply)
            }
        }
    }


    /// character 模式下派 AI 工程师从背包/材料箱取燃料给机车加油（无角色时不报错）。
    fn dispatch_character_refuel(&self, pos: (f64, f64), fuel_item: &str) -> Json {
        let r: Result<Json> = (|| {
            let mut items = Map::new();
            items.insert(fuel_item.into(), json!(100));
            self.c.dispatch_agent_command("supply", json!({"items": items}))?;
            self.c.dispatch_agent_command("refuel", json!({"position": {"x": pos.0, "y": pos.1}, "radius": 36, "min": 50, "amount": 50, "fuel": fuel_item, "entity_names": [LOCOMOTIVE]}))
        })();
        match r {
            Ok(res) => json!({"ok": true, "fuel": fuel_item, "agent": res}),
            Err(ex) => {
                crate::log_debug!("fai.rail", "character 模式机车自动补燃料跳过：{}", ex);
                json!({"ok": false, "reason": ex.to_string()})
            }
        }
    }

    /// 遍历全部尚未激活的铁路线：写时刻表、补燃料请求或派角色加油并切自动运行。
    pub fn activate_pending_trains(&mut self, build_mode: Option<&str>) -> Result<Json> {
        let mut activated = Vec::new();
        let mut pending = Vec::new();
        let mut changed = false;
        let ids: Vec<String> = self.recs.keys().cloned().collect();
        for id in ids {
            let rec = self.recs[&id].clone();
            if rec.train_activated || rec.train_pos.is_none() || rec.pending_schedule.is_empty() {
                continue;
            }
            let bm = build_mode.map(String::from).or_else(|| if rec.pending_mode.is_empty() { None } else { Some(rec.pending_mode.clone()) });
            let cap = host_capability(&self.c, bm.as_deref(), None);
            let mode = cap.build_mode.clone();
            let fuel_item = if rec.fuel_item.is_empty() { self.default_fuel("auto") } else { rec.fuel_item.clone() };
            let pos = rec.train_pos.unwrap();
            let res = self.c.bridge().call(
                "setup_train",
                json!({"pos": [pos.0, pos.1], "records": rec.pending_schedule, "fuel_item": fuel_item, "fuel_count": 150, "insert_fuel": cap.can_spawn_rolling_stock_directly,
                       "request_fuel": !cap.can_spawn_rolling_stock_directly && !cap.requires_walkable_corridor, "auto": true, "surface": self.c.surface()}),
            )?;
            if res.get("ok").map(truthy).unwrap_or(false) {
                let mut entry = json!({"id": rec.id, "item": rec.item, "is_fluid": rec.is_fluid, "mode": mode, "fuel_item": fuel_item, "train": res});
                if cap.requires_walkable_corridor {
                    entry["refuel"] = self.dispatch_character_refuel(pos, &fuel_item);
                }
                let r = self.recs.get_mut(&id).unwrap();
                r.train_activated = true;
                r.pending_mode = String::new();
                changed = true;
                activated.push(entry);
            } else {
                let reason = res.get("reason").filter(|v| truthy(v)).cloned().unwrap_or(json!("机车尚未建成或仍为虚影"));
                pending.push(json!({"id": rec.id, "item": rec.item, "is_fluid": rec.is_fluid, "mode": mode, "reason": reason}));
            }
        }
        if changed {
            self.save()?;
        }
        Ok(json!({"ok": true, "activated_count": activated.len(), "pending_count": pending.len(), "activated": activated, "pending": pending}).pipe_fix())
    }
}

/// 转成文本：字符串原样，其它按 repr 形式。
fn py_str(v: &Json) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

trait PipeFix {
    fn pipe_fix(self) -> Json;
}
impl PipeFix for Json {
    /// activate_pending_trains 的键序：ok, activated, pending, activated_count, pending_count。
    fn pipe_fix(self) -> Json {
        let m = self.as_object().cloned().unwrap_or_default();
        let mut o = Map::new();
        for k in ["ok", "activated", "pending", "activated_count", "pending_count"] {
            if let Some(v) = m.get(k) {
                o.insert(k.into(), v.clone());
            }
        }
        Value::Object(o)
    }
}

/// Add more lightning-rod + accumulator clusters to an isolated remote rail
/// outpost grid after a live power dip. Returns only the newly placed entities;
/// the caller appends them to the line ledger through the normal builder.
pub(crate) fn add_fulgora_outpost_power(
    station_poles: &[Tile],
    existing_entities: &[Entity],
    pole: &str,
    data: &crate::rules::GameData,
    is_blocked: &mut impl FnMut(Tile) -> bool,
    extra_accs: usize,
) -> Vec<Entity> {
    let existing_accs = existing_entities.iter().filter(|e| e.name == "accumulator").count();
    let mut anchors = station_poles.to_vec();
    for e in existing_entities {
        if e.role == "rail-remote-power" && data.poles.contains_key(&e.name) {
            anchors.push(e.tile());
        }
    }
    if anchors.is_empty() {
        return Vec::new();
    }
    let extra = extra_accs.max(4);
    let target_kw = (existing_accs + extra) as f64 * 40.0;
    let max_clusters = extra.div_ceil(2) + 4;
    build_fulgora_load_power(
        &anchors,
        pole,
        data,
        is_blocked,
        max_clusters,
        target_kw,
        existing_accs,
    )
}

/// Build up to `max_clusters` local Fulgora lightning-rod + accumulator power
/// clusters wired into an isolated remote rail loading station's poles so drills
/// and station inserters run without cross-ocean electric pole links.
///
/// Lightning generation on Fulgora is proportional to the surface area covered
/// by connected rods, not to the raw number of overlapping rods. Clusters are
/// therefore spread outwards over the local island (farthest-point selection
/// from existing rods within pole wire reach) and extra pole+rod arms widen the
/// coverage until the outpost catches enough strikes per day.
struct FulgoraPowerLayout {
    anchors: Vec<Tile>,
    rod_centers: Vec<(f64, f64)>,
    local_occ: HashSet<Tile>,
    blocked_cache: HashMap<Tile, bool>,
    out: Vec<Entity>,
    placed_accs: usize,
    rods_placed: usize,
}

fn fulgora_tile_is_blocked(
    cache: &mut HashMap<Tile, bool>,
    is_blocked: &mut impl FnMut(Tile) -> bool,
    t: Tile,
) -> bool {
    if let Some(&b) = cache.get(&t) {
        return b;
    }
    let b = is_blocked(t);
    cache.insert(t, b);
    b
}

fn fulgora_power_tile_clear(
    is_blocked: &mut impl FnMut(Tile) -> bool,
    cache: &mut HashMap<Tile, bool>,
    occ: &HashSet<Tile>,
    t: Tile,
) -> bool {
    if occ.contains(&t) {
        return false;
    }
    // Keep one tile of clearance from existing/planned structures: same-job
    // phase-1 entities (ramps, rails, stations) are not visible to the world
    // snapshot yet and ramps can reject an adjacent power pole.
    for dx in -1..=1 {
        for dy in -1..=1 {
            if fulgora_tile_is_blocked(cache, is_blocked, (t.0 + dx, t.1 + dy)) {
                return false;
            }
        }
    }
    true
}

fn place_fulgora_power_step(
    st: &mut FulgoraPowerLayout,
    pole: &str,
    data: &crate::rules::GameData,
    is_blocked: &mut impl FnMut(Tile) -> bool,
    want_accs: bool,
    max_radius: f64,
    center: (f64, f64),
) -> bool {
    let Some(ps) = data.poles.get(pole) else {
        return false;
    };
    let wire_r = (ps.wire_distance - 0.5).min(7.0).max(3.0);
    let max_d = wire_r.floor() as i64;
    let rod_offsets = [(0, -1), (0, 1), (-1, 0), (1, 0)];
    let acc_offsets = [(-2, -2), (1, -2), (-2, 1), (1, 1)];
    let mut cands: Vec<(i64, Tile)> = Vec::new();
    let mut seen: HashSet<Tile> = HashSet::new();
    for &(ax, ay) in &st.anchors {
        for dx in -max_d..=max_d {
            for dy in -max_d..=max_d {
                let d2 = dx * dx + dy * dy;
                if d2 < 9 || (d2 as f64).sqrt() > wire_r {
                    continue;
                }
                let t = (ax + dx, ay + dy);
                if dist_f(center, (t.0 as f64 + 0.5, t.1 as f64 + 0.5)) > max_radius {
                    continue;
                }
                if seen.insert(t) {
                    cands.push((d2, t));
                }
            }
        }
    }
    cands.sort_unstable_by_key(|&(d2, t)| (d2, t.0, t.1));

    let mut best: Option<(f64, i64, Vec<Entity>, HashSet<Tile>, (f64, f64), Tile, usize)> = None;
    for (d2, (kx, ky)) in cands {
        let Ok(p_ent) = make(data, pole, kx, ky, N) else {
            continue;
        };
        let p_tiles: Vec<Tile> = p_ent.tiles().collect();
        if p_tiles.iter().any(|&t| !fulgora_power_tile_clear(is_blocked, &mut st.blocked_cache, &st.local_occ, t)) {
            continue;
        }
        let mut trial_occ = st.local_occ.clone();
        trial_occ.extend(p_tiles.iter().copied());

        let mut rod = None;
        for &(rx, ry) in &rod_offsets {
            if let Ok(ent) = make(data, "lightning-rod", kx + rx, ky + ry, N) {
                if ent.tiles().all(|t| fulgora_power_tile_clear(is_blocked, &mut st.blocked_cache, &trial_occ, t)) {
                    rod = Some(ent);
                    break;
                }
            }
        }
        let Some(rod) = rod else {
            continue;
        };
        let rod_tile = rod.tile();
        let rod_center = (rod_tile.0 as f64 + 0.5, rod_tile.1 as f64 + 0.5);
        trial_occ.extend(rod.tiles());

        let mut accs = Vec::new();
        if want_accs {
            for &(ax, ay) in &acc_offsets {
                if let Ok(acc) = make(data, "accumulator", kx + ax, ky + ay, N) {
                    if acc.tiles().all(|t| fulgora_power_tile_clear(is_blocked, &mut st.blocked_cache, &trial_occ, t)) {
                        trial_occ.extend(acc.tiles());
                        accs.push(acc);
                    }
                }
            }
            if accs.len() < 2 {
                continue;
            }
        }
        // Spread rods as far apart as the existing anchor network allows:
        // farthest-point sampling on the reachable pole frontier fills the
        // local area instead of piling rods over the station.
        let score = if st.rod_centers.is_empty() {
            -(d2 as f64)
        } else {
            st.rod_centers.iter().map(|&c| dist_f(c, rod_center)).fold(f64::INFINITY, f64::min)
        };
        let better = match &best {
            None => true,
            Some((bs, bd2, ..)) => score > *bs + 1e-9 || ((score - *bs).abs() <= 1e-9 && d2 < *bd2),
        };
        if better {
            let mut ents = vec![p_ent.role("rail-remote-power"), rod.role("rail-remote-power")];
            let acc_n = accs.len();
            for acc in accs {
                ents.push(acc.role("rail-remote-power"));
            }
            best = Some((score, d2, ents, trial_occ, rod_center, (kx, ky), acc_n));
        }
    }
    let Some((_, _, ents, occ, rod_center, pole_tile, acc_n)) = best else {
        return false;
    };
    st.local_occ = occ;
    st.anchors.push(pole_tile);
    st.rod_centers.push(rod_center);
    st.placed_accs += acc_n;
    st.rods_placed += 1;
    st.out.extend(ents);
    true
}

/// Spread connected rod+pole arms over the local island so the union of rod
/// protection circles (which determines lightning captured) covers much more
/// ground than a compact cluster. Uses one BFS tree over clear pole tiles from
/// the existing outpost network; target sites sit on a ~14-tile lattice.
fn place_spread_fulgora_rods(
    st: &mut FulgoraPowerLayout,
    pole: &str,
    data: &crate::rules::GameData,
    is_blocked: &mut impl FnMut(Tile) -> bool,
    count: usize,
    max_radius: f64,
    center: (f64, f64),
) -> usize {
    if count == 0 {
        return 0;
    }
    let Some(ps) = data.poles.get(pole) else {
        return 0;
    };
    let wire_r = (ps.wire_distance - 0.5).min(7.0).max(3.0);
    let max_d = wire_r.floor() as i64;
    let mut hops: Vec<(i64, i64)> = Vec::new();
    for dx in -max_d..=max_d {
        for dy in -max_d..=max_d {
            if dx == 0 && dy == 0 {
                continue;
            }
            if ((dx * dx + dy * dy) as f64) <= wire_r * wire_r {
                hops.push((dx, dy));
            }
        }
    }
    hops.sort_unstable_by_key(|&(dx, dy)| (-(dx * dx + dy * dy), dx, dy));
    let bound = (max_radius + wire_r + 2.0).ceil() as i64;
    let x0 = center.0.floor() as i64 - bound;
    let y0 = center.1.floor() as i64 - bound;
    let x1 = center.0.floor() as i64 + bound;
    let y1 = center.1.floor() as i64 + bound;
    let mut parent: HashMap<Tile, Option<Tile>> = HashMap::new();
    let mut queue: VecDeque<Tile> = VecDeque::new();
    for &a in &st.anchors {
        if parent.contains_key(&a) {
            continue;
        }
        parent.insert(a, None);
        queue.push_back(a);
    }
    while let Some(t) = queue.pop_front() {
        for &(dx, dy) in &hops {
            let n = (t.0 + dx, t.1 + dy);
            if n.0 < x0 || n.0 > x1 || n.1 < y0 || n.1 > y1 || parent.contains_key(&n) {
                continue;
            }
            if !fulgora_power_tile_clear(is_blocked, &mut st.blocked_cache, &st.local_occ, n) {
                continue;
            }
            parent.insert(n, Some(t));
            queue.push_back(n);
        }
    }
    let rod_offsets = [(0, -1), (0, 1), (-1, 0), (1, 0)];
    let spacing = 14.0_f64;
    let n = (max_radius / spacing).ceil() as i64 + 1;
    let mut sites: Vec<(f64, Tile)> = Vec::new();
    for i in -n..=n {
        for j in -n..=n {
            let fx = center.0 + i as f64 * spacing;
            let fy = center.1 + j as f64 * spacing;
            let d = dist_f(center, (fx, fy));
            if d > max_radius {
                continue;
            }
            sites.push((d, (fx.floor() as i64, fy.floor() as i64)));
        }
    }
    sites.sort_unstable_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    let mut placed = 0usize;
    for (_, site) in sites {
        if placed >= count {
            break;
        }
        if st.rod_centers.iter().any(|&c| dist_f(c, (site.0 as f64 + 0.5, site.1 as f64 + 0.5)) < 9.0) {
            continue;
        }
        let mut done = false;
        'spot: for rad in 0..=2_i64 {
            for dx in -rad..=rad {
                for dy in -rad..=rad {
                    if dx.abs().max(dy.abs()) != rad {
                        continue;
                    }
                    let k = (site.0 + dx, site.1 + dy);
                    if !parent.contains_key(&k) || st.anchors.contains(&k) {
                        continue;
                    }
                    if !fulgora_power_tile_clear(is_blocked, &mut st.blocked_cache, &st.local_occ, k) {
                        continue;
                    }
                    let Some(rt) = rod_offsets.iter().find_map(|&(rx, ry)| {
                        let rt = (k.0 + rx, k.1 + ry);
                        let rc = (rt.0 as f64 + 0.5, rt.1 as f64 + 0.5);
                        if st.rod_centers.iter().any(|&c| dist_f(c, rc) < 9.0) {
                            return None;
                        }
                        fulgora_power_tile_clear(is_blocked, &mut st.blocked_cache, &st.local_occ, rt)
                            .then_some(rt)
                    }) else {
                        continue;
                    };
                    let mut path: Vec<Tile> = Vec::new();
                    let mut cur = k;
                    let mut ok = true;
                    let mut guard = 0;
                    loop {
                        guard += 1;
                        if guard > 4096 {
                            ok = false;
                            break;
                        }
                        match parent.get(&cur) {
                            Some(None) => break,
                            Some(Some(p)) => {
                                if st.local_occ.contains(&cur) {
                                    ok = false;
                                    break;
                                }
                                path.push(cur);
                                cur = *p;
                            }
                            None => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok || path.is_empty() {
                        continue;
                    }
                    path.reverse();
                    if path.contains(&rt) {
                        continue;
                    }
                    for &t in &path {
                        let Ok(ent) = make(data, pole, t.0, t.1, N) else {
                            ok = false;
                            break;
                        };
                        for tile in ent.tiles() {
                            st.local_occ.insert(tile);
                        }
                        st.out.push(ent.role("rail-remote-power"));
                        st.anchors.push(t);
                    }
                    if !ok {
                        continue;
                    }
                    let Ok(rod) = make(data, "lightning-rod", rt.0, rt.1, N) else {
                        continue;
                    };
                    for tile in rod.tiles() {
                        st.local_occ.insert(tile);
                    }
                    st.out.push(rod.role("rail-remote-power"));
                    st.rod_centers.push((rt.0 as f64 + 0.5, rt.1 as f64 + 0.5));
                    st.rods_placed += 1;
                    placed += 1;
                    done = true;
                    break 'spot;
                }
            }
        }
        let _ = done;
    }
    placed
}

fn build_fulgora_load_power(
    station_poles: &[Tile],
    pole: &str,
    data: &crate::rules::GameData,
    is_blocked: &mut impl FnMut(Tile) -> bool,
    max_clusters: usize,
    required_kw: f64,
    already_accs: usize,
) -> Vec<Entity> {
    let Some(ps) = data.poles.get(pole) else {
        return Vec::new();
    };
    let wire_r = (ps.wire_distance - 0.5).min(7.0).max(3.0);
    // One accumulator (5 MJ) covers 0.04 MW across Fulgora's ~140s recharge gap
    // (see sa_power); 0.08 MW blacked out at night on real scalar/outpost grids.
    let target_accs = if required_kw > 0.0 {
        (required_kw / 40.0).ceil().max(1.0) as usize
    } else {
        max_clusters * 4
    };
    let spread_goal = if already_accs == 0 {
        (target_accs / 2).max(4)
    } else {
        target_accs.saturating_sub(already_accs).max(4)
    };
    let center = if station_poles.is_empty() {
        (0.5, 0.5)
    } else {
        let n = station_poles.len() as f64;
        (
            station_poles.iter().map(|t| t.0 as f64 + 0.5).sum::<f64>() / n,
            station_poles.iter().map(|t| t.1 as f64 + 0.5).sum::<f64>() / n,
        )
    };
    let mut st = FulgoraPowerLayout {
        anchors: station_poles.to_vec(),
        rod_centers: Vec::new(),
        local_occ: HashSet::new(),
        blocked_cache: HashMap::new(),
        out: Vec::new(),
        placed_accs: already_accs,
        rods_placed: 0,
    };
    let init_radius = st
        .anchors
        .iter()
        .map(|&t| dist_f(center, (t.0 as f64 + 0.5, t.1 as f64 + 0.5)))
        .fold(0.0_f64, f64::max)
        + wire_r + 4.0;
    let spread_radius = (28.0 + (spread_goal as f64).sqrt() * 6.0).max(init_radius);

    for _ in 0..max_clusters {
        if st.placed_accs >= target_accs {
            break;
        }
        if !place_fulgora_power_step(&mut st, pole, data, is_blocked, true, spread_radius, center) {
            break;
        }
    }
    place_spread_fulgora_rods(&mut st, pole, data, is_blocked, spread_goal, spread_radius, center);
    st.out
}

pub type DirectRailLogistics = RailSupplier;

#[allow(dead_code)]
fn _unused() {
    let _ = dist_f;
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    use crate::core::{Bridge, Settings};
    use crate::perception::PerceptionEngine;
    use std::sync::{Arc, RwLock, atomic::{AtomicUsize, Ordering}};

    #[derive(Default)]
    struct Scans { count: AtomicUsize }
    impl Bridge for Scans {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            if cmd != "scan_area" {return Ok(json!({"missing":0}));}
            self.count.fetch_add(1, Ordering::Relaxed);
            let x=args["area"][0][0].as_i64().unwrap();
            let y=args["area"][0][1].as_i64().unwrap();
            let width=args["area"][1][0].as_i64().unwrap()-x;
            let height=args["area"][1][1].as_i64().unwrap()-y;
            Ok(json!({"x0":x,"y0":y,"rows":vec![".".repeat(width as usize);height as usize],"belts":[]}))
        }
    }

    #[test]
    fn station_pairs_reuse_terrain_but_not_static_obstacles() {
        let settings=Arc::new(RwLock::new(Settings::default()));
        let counter=Arc::new(Scans::default());
        let perception=Arc::new(PerceptionEngine::new(settings.clone(),counter.clone(),None,None));
        let c=LogisticsContext::new(settings,perception,None,None,None);
        let shared=RailChunks::default();
        let make=|margin,static_obs| LazyBlocker {
            c:c.clone(),margin,ko:vec![],no_ai:vec![],static_obs,
            allow_meltable:false,chunks:shared.clone(),err:RefCell::new(None)
        };
        assert!(!make(2,HashSet::new()).is_blocked((3,3)));
        let first=counter.count.load(Ordering::Relaxed);
        assert!(first>0);
        let next=make(2,HashSet::from([(3,3)]));
        assert!(next.is_blocked((3,3)));
        assert!(!next.is_blocked((4,4)));
        assert_eq!(counter.count.load(Ordering::Relaxed),first);
        assert!(!make(3,HashSet::new()).is_blocked((4,4)));
        assert!(counter.count.load(Ordering::Relaxed)>first);
    }

    #[test]
    fn scrap_join_sink_branch_leaves_receiver_in_out_sink_direction() {
        let rj = json!({
            "out_sink": {"at": [100, 4], "d": S},
            "sink": {"port": {"at": [200, 7], "d": N}},
        });
        assert_eq!(join_sink_geometry(&rj), Some(((100, 4), S, (200, 7), N)));
    }

    #[test]
    fn station_names_are_unique_per_line_across_districts() {
        let a = line_station_names("scrap", "p4:rail");
        let b = line_station_names("scrap", "p5:rail");
        assert_ne!(a.0, b.0);
        assert_ne!(a.1, b.1);
        assert!(a.0.contains("scrap") && a.1.contains("scrap"));
        assert_eq!(a, line_station_names("scrap", "p4:rail"));
        assert_ne!(line_station_names("scrap", "p4:rail"), line_station_names("iron-ore", "p4:rail"));
    }

    #[test]
    fn phase_record_distinguishes_a_partial_railway_from_submitted_stock() {
        let legacy = || serde_json::from_value::<RailLineRec>(json!({
            "id":"p9:s1:in_a","item":"iron-ore","load_station":"load","unload_station":"unload",
            "load_at":[1,2],"unload_at":[3,4]
        })).unwrap();
        let mut line=legacy();
        assert!(!line.fully_submitted());
        assert!(serde_json::to_value(&line).unwrap().get("rust_progress").is_none());
        line.mine_sid="p9:s1:in_a:mine".into();
        line.train_pos=Some((5.0,6.0));
        assert!(line.fully_submitted());
        line.rust_progress=Some(RailProgress {phase:RailPhase::Stock,job_infra:Some(7),job_mine:Some(8),job_train:Some(9)});
        assert!(!line.fully_submitted());
        let persisted=serde_json::to_string(&line).unwrap();
        let mut loaded:RailLineRec=serde_json::from_str(&persisted).unwrap();
        assert_eq!(loaded.rust_progress.unwrap().job_train,Some(9));
        assert!(!loaded.fully_submitted());
        loaded.rust_progress.as_mut().unwrap().phase=RailPhase::Submitted;
        assert!(loaded.fully_submitted());
    }

    #[test]
    fn fulgora_remote_load_power_wires_rods_and_accumulators_to_station_poles() {
        let data = crate::rules::gamedata::bundled_space_age();
        let station_poles = vec![(0, 0), (6, 0)];
        let blocked_set: HashSet<Tile> = [
            (0, 0), (6, 0), (1, 0), (2, 0), (3, 0), (4, 0), (5, 0),
        ].into_iter().collect();
        let mut is_blocked = |t: Tile| blocked_set.contains(&t);
        let ents = build_fulgora_load_power(&station_poles, "small-electric-pole", &data, &mut is_blocked, 4, 1280.0, 0);
        let rods = ents.iter().filter(|e| e.name == "lightning-rod").count();
        let accs = ents.iter().filter(|e| e.name == "accumulator").count();
        let poles = ents.iter().filter(|e| e.name == "small-electric-pole").count();
        assert!(rods >= 4, "expected spread lightning rods, got {rods}");
        assert!(poles >= rods, "each rod needs a wired pole: {poles} poles, {rods} rods");
        assert!(accs >= 12, "expected at least 12 accumulators across the clusters, got {accs}");
        // Every cluster pole must connect into the station pole network within wire_distance.
        let wire = data.poles["small-electric-pole"].wire_distance;
        let mut net = station_poles.clone();
        for e in ents.iter().filter(|e| e.name == "small-electric-pole") {
            let t = e.tile();
            assert!(
                net.iter().any(|&p| dist_i(p, t) <= wire),
                "cluster pole {t:?} unreachable from {net:?}"
            );
            net.push(t);
        }
        // No overlapping tiles across placed power entities.
        let mut used = HashSet::new();
        for e in &ents {
            for t in e.tiles() {
                assert!(!blocked_set.contains(&t), "overlapped blocked tile {t:?}");
                assert!(used.insert(t), "duplicate tile {t:?}");
            }
        }
    }
}

#[cfg(test)]
mod fulgora_rail_supply_tests {
    use super::*;
    use crate::core::{Bridge, Settings};
    use crate::geometry::bus_layout::BusState;
    use crate::geometry::templates::base::{E, N, S};
    use crate::perception::PerceptionEngine;
    use crate::rules::TechState;
    use crate::world::{Plan, PlanRecord, PlanStep, WorldStore, WorldTransaction};
    use serde_json::{json, Map};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, RwLock};

    struct SynthState {
        data: Arc<crate::rules::GameData>,
        ore: Mutex<HashMap<Tile, i64>>,
        clusters: Vec<[i64; 4]>,
        deep_gap: bool,
        occupied: Mutex<HashSet<Tile>>,
        built_specs: Mutex<Vec<Json>>,
        rods: Mutex<Vec<(f64, f64)>>,
        accumulators: AtomicUsize,
        builds: AtomicUsize,
        trains: Mutex<Vec<Json>>,
        assume_powered: std::sync::atomic::AtomicBool,
        scan_override: Mutex<Option<Vec<Json>>>,
        scan_calls: Mutex<Vec<Json>>,
    }

    #[derive(Clone)]
    struct SynthBridge {
        state: Arc<SynthState>,
    }

    fn fill_box(ore: &mut HashMap<Tile, i64>, b: [i64; 4], amount: i64) {
        for y in b[1]..b[3] {
            for x in b[0]..b[2] {
                ore.insert((x, y), amount);
            }
        }
    }

    fn synth_world(deep_gap: bool) -> Arc<SynthState> {
        synth_world_boxes(deep_gap, vec![[145, 420, 225, 480], [305, 420, 385, 480]])
    }

    fn synth_world_boxes(deep_gap: bool, boxes: Vec<[i64; 4]>) -> Arc<SynthState> {
        let mut ore = HashMap::new();
        for b in &boxes {
            fill_box(&mut ore, *b, 10_000);
        }
        Arc::new(SynthState {
            data: crate::rules::gamedata::bundled_space_age(),
            ore: Mutex::new(ore),
            clusters: boxes,
            deep_gap,
            occupied: Mutex::new(HashSet::new()),
            built_specs: Mutex::new(Vec::new()),
            rods: Mutex::new(Vec::new()),
            accumulators: AtomicUsize::new(0),
            builds: AtomicUsize::new(0),
            trains: Mutex::new(Vec::new()),
            assume_powered: std::sync::atomic::AtomicBool::new(false),
            scan_override: Mutex::new(None),
            scan_calls: Mutex::new(Vec::new()),
        })
    }

    impl SynthState {
        fn terrain(&self, x: i64, y: i64) -> u8 {
            if self.occupied.lock().unwrap().contains(&(x, y)) {
                return b'X';
            }
            if y < -100 || y > 520 || x < -50 || x > 450 {
                return b'X';
            }
            // Base island (x<=45, y<=90); an 80-tile oil gap strip (x=46..125)
            // separates it from the field island (x>=126, y>=390). Everything else
            // is forbidden so fallback station anchors cannot land near the field.
            if x <= 45 && y <= 250 {
                return b'.';
            }
            if x >= 126 && y >= 390 {
                return b'.';
            }
            if (46..=125).contains(&x) && y <= 500 {
                if self.deep_gap {
                    return b'D';
                }
                if (60..65).contains(&x) || (100..105).contains(&x) {
                    return b'D';
                }
                return b'O';
            }
            b'X'
        }

        fn footprint(&self, spec: &Json) -> Vec<Tile> {
            let name = spec["n"].as_str().unwrap_or("");
            let cx = spec["x"].as_f64().unwrap_or(0.0);
            let cy = spec["y"].as_f64().unwrap_or(0.0);
            let d = spec["d"].as_i64().unwrap_or(N);
            let (mut w, mut h) = self.data.size_of(name).unwrap_or((1, 1));
            if d == E || d == W {
                std::mem::swap(&mut w, &mut h);
            }
            let x0 = (cx - w as f64 / 2.0 + 0.01).floor() as i64;
            let y0 = (cy - h as f64 / 2.0 + 0.01).floor() as i64;
            let mut out = Vec::new();
            for dy in 0..h {
                for dx in 0..w {
                    out.push((x0 + dx, y0 + dy));
                }
            }
            out
        }

        fn spec_exists(&self, spec: &Json) -> bool {
            let cx = spec["x"].as_f64().unwrap_or(0.0);
            let cy = spec["y"].as_f64().unwrap_or(0.0);
            let (tx, ty) = ((cx - 0.5).round() as i64, (cy - 0.5).round() as i64);
            let occ = self.occupied.lock().unwrap();
            // Check the center tile is occupied by an already built entity.
            let x = cx.floor() as i64;
            let y = cy.floor() as i64;
            occ.contains(&(x, y)) || occ.contains(&(tx, ty))
        }
    }

    impl Bridge for SynthBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            let st = &self.state;
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 1})),
                "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false})),
                "generate_chunks" => Ok(json!({"missing": 0, "chunks": 1})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "enemy_bases" => Ok(json!({"points": []})),
                "demolisher_territories" => Ok(json!({"surface": "fulgora", "count": 0, "territories": [], "danger_boxes": []})),
                "research_supply" => Ok(json!({
                    "research": "electromagnetics", "progress": 0.0, "unit_count": 3000,
                    "packs": {"electromagnetic-science-pack": {"amount": 1}},
                    "production": {"scrap": {"used": 29739.0}, "electromagnetic-science-pack": {"made": 170.6}}
                })),
                "terraform" => Ok(json!({"ok": true, "accepted": true})),
                "scan_area" => {
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let y0 = area[0][1].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let y1 = area[1][1].as_i64().unwrap();
                    let rows: Vec<String> = (y0..y1)
                        .map(|y| (x0..x1).map(|x| st.terrain(x, y) as char).collect())
                        .collect();
                    Ok(json!({"surface": "fulgora", "x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows, "belts": []}))
                }
                "scan_resources" => {
                    st.scan_calls.lock().unwrap().push(args.clone());
                    let over = st.scan_override.lock().unwrap().clone();
                    if let Some(clusters) = over {
                        let center = &args["center"];
                        let cx = center["x"].as_f64().unwrap_or(0.0);
                        let cy = center["y"].as_f64().unwrap_or(0.0);
                        let radius = args["radius"].as_f64().unwrap_or(2048.0);
                        let want = args["names"].as_array().and_then(|a| a.first()).and_then(Value::as_str);
                        let rows: Vec<Json> = clusters
                            .into_iter()
                            .filter(|c| {
                                let x = c["center"]["x"].as_f64().unwrap_or(0.0);
                                let y = c["center"]["y"].as_f64().unwrap_or(0.0);
                                let in_radius = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt() <= radius;
                                let name_ok = want.map_or(true, |w| c["resource"].as_str() == Some(w));
                                in_radius && name_ok
                            })
                            .collect();
                        let total = rows.len();
                        return Ok(json!({"clusters": rows, "total_clusters": total, "scanned": total}));
                    }
                    let center = &args["center"];
                    let cx = center["x"].as_f64().unwrap_or(0.0);
                    let cy = center["y"].as_f64().unwrap_or(0.0);
                    let radius = args["radius"].as_f64().unwrap_or(2048.0);
                    let ore = st.ore.lock().unwrap();
                    let mut rows: Vec<(f64, Json)> = st.clusters.iter().filter_map(|b| {
                        let amount: i64 = (b[1]..b[3]).flat_map(|y| (b[0]..b[2]).map(move |x| (x, y)))
                            .filter_map(|t| ore.get(&t).copied())
                            .filter(|a| *a > 0)
                            .sum();
                        if amount <= 0 { return None; }
                        let bx = [b[0] as f64, b[1] as f64, b[2] as f64, b[3] as f64];
                        let ccx = (bx[0] + bx[2]) / 2.0;
                        let ccy = (bx[1] + bx[3]) / 2.0;
                        let dist = ((ccx - cx).powi(2) + (ccy - cy).powi(2)).sqrt();
                        if dist > radius { return None; }
                        Some((dist, json!({
                            "resource": "scrap", "center": {"x": ccx, "y": ccy},
                            "amount": amount, "tiles": amount / 10_000,
                            "box": bx, "dist": (dist * 10.0).round() / 10.0,
                        })))
                    }).collect();
                    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
                    Ok(json!({"clusters": rows.into_iter().map(|(_, c)| c).collect::<Vec<_>>(), "total_clusters": 2}))
                }
                "resource_grid" => {
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let y0 = area[0][1].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let y1 = area[1][1].as_i64().unwrap();
                    let ore = st.ore.lock().unwrap();
                    let rows: Vec<String> = (y0..y1)
                        .map(|y| (x0..x1).map(|x| if ore.get(&(x, y)).copied().unwrap_or(0) > 0 { 'O' } else { '.' }).collect())
                        .collect();
                    Ok(json!({"x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows}))
                }
                "resource_entities" => {
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let y0 = area[0][1].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let y1 = area[1][1].as_i64().unwrap();
                    let name = args.get("name").and_then(Value::as_str).unwrap_or("scrap");
                    if name != "scrap" {
                        return Ok(json!({"entities": []}));
                    }
                    let limit = args.get("limit").and_then(Value::as_i64).unwrap_or(2000).max(0) as usize;
                    let ore = st.ore.lock().unwrap();
                    let mut out = Vec::new();
                    'outer: for y in y0..y1 {
                        for x in x0..x1 {
                            let amount = ore.get(&(x, y)).copied().unwrap_or(0);
                            if amount > 0 {
                                out.push(json!({"name": "scrap", "x": x as f64 + 0.5, "y": y as f64 + 0.5, "amount": amount}));
                                if out.len() >= limit {
                                    break 'outer;
                                }
                            }
                        }
                    }
                    Ok(json!({"entities": out}))
                }
                "check_placement" => {
                    let specs = args["entities"].as_array().cloned().unwrap_or_default();
                    let exists = specs.iter().filter(|s| st.spec_exists(s)).count();
                    Ok(json!({
                        "conflicts": [],
                        "preflight": {
                            "conflict": 0, "self_block": 0, "player_block": 0,
                            "exists": exists, "owned_exists": exists,
                            "ok": specs.len().saturating_sub(exists), "clearable": 0,
                        }
                    }))
                }
                "build" => {
                    let specs = args["entities"].as_array().cloned().unwrap_or_default();
                    st.builds.fetch_add(1, Ordering::SeqCst);
                    {
                        let mut occ = st.occupied.lock().unwrap();
                        let mut built = st.built_specs.lock().unwrap();
                        for spec in &specs {
                            for t in st.footprint(spec) {
                                occ.insert(t);
                            }
                            if spec["n"].as_str() == Some("accumulator") {
                                st.accumulators.fetch_add(1, Ordering::SeqCst);
                            }
                            if spec["n"].as_str() == Some("lightning-rod") || spec["n"].as_str() == Some("lightning-collector") {
                                st.rods.lock().unwrap().push((
                                    spec["x"].as_f64().unwrap_or(0.0),
                                    spec["y"].as_f64().unwrap_or(0.0),
                                ));
                            }
                            built.push(spec.clone());
                        }
                    }
                    Ok(json!({"accepted": true, "job": st.builds.load(Ordering::SeqCst) as i64}))
                }
                "job_status" => {
                    if args.get("id").is_some() {
                        Ok(json!({"id": args["id"], "state": "done"}))
                    } else {
                        Ok(json!([]))
                    }
                }
                "mine_power_status" => {
                    let n = args["drills"].as_array().map_or(0, |a| a.len());
                    let powered = st.assume_powered.load(Ordering::SeqCst) || st.accumulators.load(Ordering::SeqCst) > 0;
                    let status = if powered { "powered" } else { "needs_power" };
                    Ok(json!({
                        "surface": "fulgora",
                        "rows": (0..n).map(|_| json!({"status": status, "raw_status": if powered { "working" } else { "no_power" }, "network": 1})).collect::<Vec<_>>(),
                    }))
                }
                "pole_networks" => Ok(json!({"networks": []})),
                "lightning_coverage" => {
                    let rods = st.rods.lock().unwrap();
                    let attractors: Vec<Json> = rods.iter().map(|(x, y)| json!({
                        "name": "lightning-rod", "x": x, "y": y, "range": 15.0,
                    })).collect();
                    Ok(json!({"attractors": attractors}))
                }
                "setup_train" => {
                    st.trains.lock().unwrap().push(args.clone());
                    Ok(json!({
                        "ok": true, "train_id": 1, "carriages": 4, "cargo_wagons": 2,
                        "fueled": 300, "manual_mode": false, "state": "on_the_path", "has_path": true,
                    }))
                }
                "set_config" => Ok(json!({"ok": true})),
                other => Err(Error::Command(format!("unexpected synth bridge call: {other}"))),
            }
        }
    }

    struct TestCtx {
        ctx: LogisticsContext,
        state: Arc<SynthState>,
        _dir: std::path::PathBuf,
    }

    fn temp_store(surface: &str, districts: &[&str]) -> (std::path::PathBuf, Arc<WorldStore>) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-rail-scrap-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, surface);
        let mut tx = WorldTransaction::new("seed-buses");
        for did in districts {
            tx.district_data_updates.insert(
                (*did).into(),
                json!({"bus_state": serde_json::to_value(BusState::new(1000, 1000)).unwrap()}),
            );
        }
        store.commit(&tx, Some(surface)).unwrap();
        (dir, store)
    }

    fn test_ctx(
        state: Arc<SynthState>,
        tech: TechState,
        district: &str,
        store: Option<Arc<WorldStore>>,
        dir: std::path::PathBuf,
    ) -> TestCtx {
        let settings = Arc::new(RwLock::new(Settings {
            surface: "fulgora".into(),
            ..Settings::default()
        }));
        let bridge: Arc<dyn Bridge> = Arc::new(SynthBridge { state: state.clone() });
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(state.data.clone()),
            Some(tech),
        ));
        let ctx = LogisticsContext::new(settings, perception, store, Some(district.into()), None);
        TestCtx { ctx, state, _dir: dir }
    }

    fn order(rate: f64) -> Json {
        json!({
            "resource": "scrap", "rate": rate, "max_radius": 1024,
            "wagons": 2, "min_dist": 0.0, "elevated": "auto",
            "allow_foundation": false, "signals": false, "build_mode": "instant",
        })
    }

    fn plan_for(id: &str, order: &Json, target: Tile, anchors: &[Tile]) -> Plan {
        let mut plan = Plan::new(id, "rail:scrap", order["rate"].as_f64().unwrap());
        plan.district_id = "bus-a".into();
        let mut receiver = PlanStep::new("receiver", "rail_inlet", "receiver");
        let mut params = Map::new();
        params.insert("_ports".into(), json!([{"at": [target.0, target.1], "d": E}]));
        params.insert("_anchors".into(), json!(anchors.iter().map(|t| json!([t.0, t.1])).collect::<Vec<_>>()));
        params.insert("belt".into(), json!("transport-belt"));
        receiver.params = params;
        let mut rail = PlanStep::new("rail", "rail_direct", "rail");
        rail.params.insert("order".into(), order.clone());
        plan.steps.push(receiver);
        plan.steps.push(rail);
        plan
    }

    #[test]
    fn missing_rail_tech_answers_needs_research_without_building() {
        let state = synth_world(false);
        let (dir, store) = temp_store("fulgora", &["bus-a"]);
        let mut tech = TechState { offline: false, ..Default::default() };
        tech.techs.insert("railway".into(), crate::rules::tech::Tech {
            name: "railway".into(),
            researched: true,
            ..Default::default()
        });
        let tc = test_ctx(state.clone(), tech, "bus-a", Some(store), dir);
        let ord = order(15.0);
        let mut plan = plan_for("p1", &ord, (10, 10), &[(20, 50), (24, 50)]);
        let reply = crate::execution::rail_supply::submit(&tc.ctx, &mut plan, 1, "instant").unwrap();
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["state"], "needs_research", "{reply}");
        assert_eq!(reply["rail_possible"], true, "{reply}");
        let missing: Vec<String> = reply["needs_research"].as_array().unwrap().iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
        assert!(missing.iter().any(|t| t == "automated-rail-transportation"), "{reply}");
        assert!(missing.iter().any(|t| t == "elevated-rail"), "{reply}");
        assert_eq!(state.builds.load(Ordering::SeqCst), 0);
        assert!(plan.steps[1].params["rail_result"]["state"] == "needs_research");
    }

    #[test]
    fn route_impossible_answers_blocked_with_reason() {
        let state = synth_world_boxes(true, vec![[145, 420, 225, 480]]); // 80 tiles of deep oil: no support, span > 24, no foundation
        let (dir, store) = temp_store("fulgora", &["bus-a"]);
        let tc = test_ctx(state.clone(), TechState::everything(), "bus-a", Some(store), dir);
        let ord = order(15.0);
        let mut plan = plan_for("p1", &ord, (10, 10), &[(20, 50), (24, 50)]);
        let reply = crate::execution::rail_supply::submit(&tc.ctx, &mut plan, 1, "instant").unwrap();
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["state"], "blocked", "{reply}");
        assert_eq!(reply["rail_possible"], false, "{reply}");
        let reason = reply["reason"].as_str().unwrap_or("");
        assert!(reason.contains("高架铁轨寻路失败") || reason.contains("找不到") || reason.contains("放不下"), "reason={reason}");
        let failed = reply["failed_fields"].as_array().expect("failed_fields array");
        assert!(failed.iter().any(|b| b[0].as_f64() == Some(145.0)), "failed field box should be reported: {reply}");
        assert_eq!(state.builds.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn fulgora_outpost_power_repair_adds_rods_and_accumulators_for_power_dip() {
        let data = crate::rules::gamedata::bundled_space_age();
        let existing: Vec<Entity> = (0..10)
            .map(|i| Entity::new("accumulator", 12 + i * 3, 12, 2, 2, 0).role("rail-remote-power"))
            .collect();
        let station_poles = vec![(0, 0), (0, 5)];
        let occ: HashSet<Tile> = existing.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        let mut is_blocked = |t: Tile| occ.contains(&t);
        let ents = add_fulgora_outpost_power(&station_poles, &existing, "medium-electric-pole", &data, &mut is_blocked, 8);
        let accs = ents.iter().filter(|e| e.name == "accumulator").count();
        let rods = ents.iter().filter(|e| e.name == "lightning-rod").count();
        assert!(accs >= 8, "power repair must add accumulator capacity, got {accs}");
        assert!(rods >= 4, "power repair must add connected rods, got {rods}");
        assert!(ents.iter().all(|e| e.role == "rail-remote-power"));
    }

    #[test]
    fn fulgora_oil_gap_plan_powered_with_lightning_cover_and_timed_train() {
        let state = synth_world(false);
        let (dir, store) = temp_store("fulgora", &["bus-a"]);
        let tc = test_ctx(state.clone(), TechState::everything(), "bus-a", Some(store), dir);
        let ord = order(15.0);
        let mut plan = plan_for("p1", &ord, (10, 10), &[(20, 50), (24, 50)]);
        let reply = crate::execution::rail_supply::submit(&tc.ctx, &mut plan, 1, "instant").unwrap();
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["transport"], "elevated-rail", "{reply}");
        assert!(reply["ramps"].as_i64().unwrap_or(0) >= 2, "{reply}");
        assert!(reply["supports"].as_i64().unwrap_or(0) >= 3, "{reply}");
        assert!(reply["elevated_pieces"].as_i64().unwrap_or(0) > 0, "{reply}");
        let mine = &reply["mine"];
        assert_eq!(mine["ok"], true, "{reply}");
        // Big mining drill is unlocked -> 15/s uses 3 big drills at 300 kW each.
        assert_eq!(mine["power_kw"], 900.0, "{reply}");
        let power = &reply["outpost_power"];
        let required_kw = power["required_kw"].as_f64().unwrap();
        assert!(required_kw >= 900.0, "{reply}");
        let accs = power["accumulators"].as_u64().unwrap() as f64;
        assert!(accs >= (required_kw / 40.0).ceil(), "power={power}");
        assert!(power["capacity_kw"].as_f64().unwrap() + 1e-6 >= required_kw, "power={power}");
        assert!(state.accumulators.load(Ordering::SeqCst) as f64 >= (required_kw / 40.0).ceil());
        // The 80-tile oil span cannot be covered by land lightning rods: the
        // report must count those oil-span tiles as uncovered instead of
        // silently dropping them from the shield set.
        assert_eq!(reply["lightning_shield"]["ok"], false, "{reply}");
        assert!(reply["lightning_shield"]["uncovered_count"].as_u64().unwrap_or(0) > 0, "{reply}");
        assert!(reply["warnings"].as_array().is_some_and(|w| w.iter().any(|m| m.as_str().unwrap_or("").contains("防雷覆盖不完整"))), "{reply}");
        assert_eq!(mine["lightning_shield"]["ok"], true, "{reply}");
        assert!(state.rods.lock().unwrap().len() > 0);
        // Train setup: fueled directly, auto mode, full/empty wait with time limit and inactivity fallback.
        let trains = state.trains.lock().unwrap();
        let setup = trains.last().expect("setup_train called");
        assert_eq!(setup["auto"], true);
        assert_eq!(setup["insert_fuel"], true);
        assert_eq!(setup["fuel_count"], 150);
        assert_eq!(setup["fuel_item"], "rocket-fuel");
        let records = setup["records"].as_array().unwrap();
        for (rec, kind) in records.iter().zip(["full", "empty"]) {
            let waits = rec["wait_conditions"].as_array().unwrap();
            assert!(waits.iter().any(|w| w["type"] == kind), "{rec}");
            assert!(!waits.iter().any(|w| w["type"] == "inactivity"), "short inactivity wait would send half-loaded trains: {rec}");
            assert!(waits.iter().any(|w| w["type"] == "time" && w["ticks"].as_i64().unwrap_or(0) > 0), "{rec}");
        }
        // Persisted records: rail line stores field box and mine SupplyRec exists.
        let rail_blob = crate::logistics::base::read_store_blob(tc.ctx.store.as_ref(), "fulgora", "_logistics_rail_direct:bus-a");
        let rec = &rail_blob["p1:rail"];
        assert_eq!(rec["elevated"], true);
        assert!(rec["field_box"].is_array(), "{rec}");
        let supply_blob = crate::logistics::base::read_store_blob(tc.ctx.store.as_ref(), "fulgora", "_logistics_supply:bus-a");
        assert!(supply_blob.get("p1:rail:mine").is_some(), "{supply_blob:?}");
        let check = crate::execution::mining::check(&tc.ctx, false, Some("instant")).unwrap();
        assert!(check["scrap_rail"].as_array().is_some_and(|rows| rows.is_empty()), "healthy rail mine must not trigger: {check}");
        let _ = std::fs::remove_dir_all(&tc._dir);
    }

    #[test]
    fn exhausted_rail_field_is_replaced_with_next_field() {
        let state = synth_world(false);
        let (dir, store) = temp_store("fulgora", &["bus-a"]);
        let tc = test_ctx(state.clone(), TechState::everything(), "bus-a", Some(store), dir);
        let ord = order(15.0);
        let mut plan1 = plan_for("p1", &ord, (10, 10), &[(20, 50), (24, 50)]);
        let first = crate::execution::rail_supply::submit(&tc.ctx, &mut plan1, 1, "instant").unwrap();
        assert_eq!(first["ok"], true, "{first}");
        let rail_blob = crate::logistics::base::read_store_blob(tc.ctx.store.as_ref(), "fulgora", "_logistics_rail_direct:bus-a");
        let old_box: Vec<f64> = rail_blob["p1:rail"]["field_box"].as_array().unwrap().iter().filter_map(|v| v.as_f64()).collect();
        assert_eq!(old_box[0], 145.0, "first field should be the nearer cluster A: {rail_blob:?}");
        // Persist the done plan record as run_locked would.
        let mut done_plan = plan1.clone();
        done_plan.steps[1].status = "done".into();
        let mut tx = WorldTransaction::new("done-plan");
        tx.upsert_plans.push(PlanRecord {
            plan_id: "p1".into(), product: "rail:scrap".into(), rate: 15.0,
            status: "done".into(), plan: done_plan, pending_hooks: vec![],
        });
        tc.ctx.store.as_ref().unwrap().commit(&tx, Some("fulgora")).unwrap();
        // Exhaust the first field's ore.
        {
            let mut ore = state.ore.lock().unwrap();
            for y in 420..480 {
                for x in 145..225 {
                    ore.insert((x, y), 0);
                }
            }
        }
        let check = crate::execution::mining::check(&tc.ctx, false, Some("instant")).unwrap();
        let rows = check["scrap_rail"].as_array().unwrap();
        let row = rows.iter().find(|r| r["district"] == "bus-a").unwrap_or_else(|| panic!("no scrap_rail row: {check}"));
        assert_eq!(row["state"], "ready", "{check}");
        assert_eq!(row["depleted"], true, "{check}");
        assert_eq!(row["rail_possible"], true, "{check}");
        // The replacement plan selection excludes the exhausted field instead of reusing p1.
        let existing = tc.ctx.store.as_ref().unwrap().plans(Some("fulgora")).unwrap();
        let (previous, excluded) = crate::execution::rail_supply::select_previous_line(
            &tc.ctx, &existing, "bus-a", "rail:scrap", "scrap", &ord,
        ).unwrap();
        assert!(previous.is_none(), "exhausted line must not be reused as previous: {previous:?}");
        assert!(excluded.iter().any(|b| b[0] == 145.0), "excluded={excluded:?}");
        let mut ord2 = ord.clone();
        ord2["exclude_fields"] = json!(excluded);
        let mut plan2 = plan_for("p2", &ord2, (30, 140), &[(40, 170), (44, 170)]);
        let second = crate::execution::rail_supply::submit(&tc.ctx, &mut plan2, 1, "instant").unwrap();
        assert_eq!(second["ok"], true, "{second}");
        let rail_blob2 = crate::logistics::base::read_store_blob(tc.ctx.store.as_ref(), "fulgora", "_logistics_rail_direct:bus-a");
        let new_box: Vec<f64> = rail_blob2["p2:rail"]["field_box"].as_array().unwrap().iter().filter_map(|v| v.as_f64()).collect();
        assert_eq!(new_box[0], 305.0, "replacement must use field B: {rail_blob2:?}");
        let _ = std::fs::remove_dir_all(&tc._dir);
    }

    #[test]
    fn both_districts_report_early_shortage_trigger() {
        let state = synth_world(false);
        // Short-lived belt scrap lines in two districts: reserve 100k < research need 527k.
        state.assume_powered.store(true, Ordering::SeqCst);
        let (dir, store) = temp_store("fulgora", &["bus-a", "bus-b"]);
        let mut supplies = Vec::new();
        for (did, x, load) in [("bus-a", 10, 19.5), ("bus-b", 50, 7.1)] {
            let mut ore = HashMap::new();
            for y in 10..20 {
                for x in x..x + 4 {
                    ore.insert((x, y), 5_000);
                }
            }
            let drills = vec![{
                let mut d = Entity::new("electric-mining-drill", x + 1, 10, 3, 3, S);
                d.role = "drill".into();
                d
            }];
            let rec = crate::logistics::mining::SupplyRec {
                id: format!("{did}:scrap:in"),
                items: vec!["scrap".into()],
                target: (x, 0),
                d: S,
                entities: drills,
                job: Some(1),
                mines: vec![json!({"item": "scrap", "drills": 1})],
                feeds: indexmap::IndexMap::from([("scrap".into(), crate::logistics::mining::Feed {
                    tiles: vec![(x, 0)], cap: 1.0, load, parent: None, tappable: true,
                })]),
                fluid: None,
            };
            supplies.push((did, rec));
            // Put the ore under these drills too.
            let mut all = state.ore.lock().unwrap();
            for (t, a) in ore {
                all.insert(t, a);
            }
        }
        let mut tx = WorldTransaction::new("seed-short-scrap");
        for (did, rec) in &supplies {
            tx.district_data_updates.insert(
                format!("_logistics_supply:{did}"),
                json!({rec.id.clone(): serde_json::to_value(rec).unwrap()}),
            );
        }
        store.commit(&tx, Some("fulgora")).unwrap();
        let tc = test_ctx(state, TechState::everything(), "bus-a", Some(store), dir);
        let result = crate::execution::mining::check(&tc.ctx, false, Some("instant")).unwrap();
        let rows = result["scrap_rail"].as_array().unwrap();
        for did in ["bus-a", "bus-b"] {
            let row = rows.iter().find(|r| r["district"] == did).unwrap_or_else(|| panic!("missing {did}: {result}"));
            assert_eq!(row["state"], "ready", "{result}");
            assert_eq!(row["resource"], "scrap");
            assert_eq!(row["needed_rate"], rows.iter().find(|r| r["district"] == did).unwrap()["needed_rate"]);
            assert!(row["reserve"].as_f64().unwrap() < row["remaining_need"].as_f64().unwrap(), "{row}");
        }
        let _ = std::fs::remove_dir_all(&tc._dir);
    }

    fn custom_cluster(b: [f64; 4], amount: f64, tiles: i64, dist: f64) -> Json {
        json!({
            "resource": "scrap",
            "center": {"x": (b[0] + b[2]) / 2.0, "y": (b[1] + b[3]) / 2.0},
            "amount": amount,
            "tiles": tiles,
            "box": b,
            "dist": dist,
        })
    }

    #[test]
    fn scrap_field_ranking_uses_reserve_tiles_radius_and_largest_fallback() {
        let state = synth_world_boxes(false, vec![]);
        let clusters = vec![
            custom_cluster([140.0, 400.0, 160.0, 420.0], 250_000.0, 50, 295.5),
            custom_cluster([200.0, 400.0, 240.0, 440.0], 2_600_000.0, 50, 338.4),
            custom_cluster([300.0, 400.0, 308.0, 408.0], 181_000.0, 1, 380.5),
            custom_cluster([320.0, 440.0, 400.0, 500.0], 23_000_000.0, 500, 466.7),
        ];
        *state.scan_override.lock().unwrap() = Some(clusters);
        let (dir, store) = temp_store("fulgora", &["bus-a"]);
        let tc = test_ctx(state.clone(), TechState::everything(), "bus-a", Some(store), dir);
        let rail = RailSupplier::new(tc.ctx.clone(), None).unwrap();
        let mut opts = RailOpts::default();
        opts.max_radius = 2048;
        opts.reserve_packs = Some(150_000.0);
        let required = rail.required_reserve("scrap", 15.0, opts.reserve_packs);
        // Mock production ratio 29739/170.6 ≈ 174.3 scrap/pack:
        // 1.25 * 150000 * 174.3 ≈ 32.7M > 23M -> no field meets reserve.
        assert!(required > 23_000_000.0, "required={required}");
        let ranked = rail.pick_clusters_for("scrap", (30, 140), opts.max_radius, 0.0, &[], 3, required).unwrap();
        assert!(ranked.iter().all(|c| c["tiles"].as_f64().unwrap_or(0.0) >= 3.0), "1-tile field must be skipped: {ranked:?}");
        assert_eq!(ranked[0]["amount"].as_f64().unwrap(), 23_000_000.0, "largest reachable field must win when reserve is unmet: {ranked:?}");
        {
            let calls = state.scan_calls.lock().unwrap();
            let last = calls.last().expect("scan_resources called");
            assert_eq!(last["radius"].as_i64(), Some(2048), "requested radius must be sent unclamped: {last}");
            assert!(last["limit"].as_i64().unwrap_or(0) >= 64, "scan must return enough clusters to see largest: {last}");
        }
        // Reserve-met fields prefer closer candidates over the far 23M field.
        let ranked2 = rail.pick_clusters_for("scrap", (30, 140), opts.max_radius, 0.0, &[], 3, 100_000.0).unwrap();
        assert_eq!(ranked2[0]["amount"].as_f64().unwrap(), 250_000.0, "nearer reserve-met field should rank first: {ranked2:?}");
        // Excluding a failed 23M field picks the next-largest 2.6M field, not the nearest tiny one.
        let d_box = [320.0, 440.0, 400.0, 500.0];
        let ranked3 = rail.pick_clusters_for("scrap", (30, 140), opts.max_radius, 0.0, &[d_box], 3, required).unwrap();
        assert!(ranked3.iter().all(|c| cluster_box(c) != Some(d_box)), "excluded field must not be returned: {ranked3:?}");
        assert_eq!(ranked3[0]["amount"].as_f64().unwrap(), 2_600_000.0, "failed/excluded field should choose next largest: {ranked3:?}");
        // Without controller-passed packs, fall back to active electromagnetic research need × 1.25.
        let fallback = rail.required_reserve("scrap", 15.0, None);
        assert!(fallback > 500_000.0 && fallback < required, "fallback={fallback}");
        let _ = std::fs::remove_dir_all(&tc._dir);
    }
}
