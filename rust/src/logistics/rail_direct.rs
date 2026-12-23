//! 火车采矿送料（含高架铁路多行星适配）：从远矿（最远 2048 格）用 1-N-1 双向列车运矿回总线。

use super::base::{dist_f, dist_i, host_capability, read_store_blob, register_deferred_hook, write_store_blob, Box4, CommitArgs, LogisticsContext};
use super::fluid::{FluidSupplier, FIRST_WATER};
use super::mining::{is_supply_err, supply_err, Supplier, SupplyOpts, SupplyRec};
use crate::core::utils::{as_f64, as_i64, lua_list, py_repr, py_round, py_round0, py_tuple_repr, truthy, Error, Json, Map, Result, Tile};
use crate::geometry::routers::belt_router::FxSet;
use crate::geometry::routers::rail_router::{place_track_signals, poles_along_rail_checked, route_rail, RailPath, TileTerrain, RAIL_BUDGET};
use crate::geometry::templates::base::{make, opposite, Entity, Layout, E, N, W};
use crate::geometry::templates::mining::drill_kw;
use crate::geometry::templates::rail_network::train_cargo_capacity;
use crate::geometry::templates::rail::{build_fluid_station, build_train_station, rolling_stock_entities, FluidStationSpec, StationSpec, LOCOMOTIVE, RAIL_RAMP, STRAIGHT_RAIL};
use crate::geometry::upgrade_math::entity_kw;
use crate::perception::scanner::Grid;
use crate::rules::surface_ctx::canonical_planet;
use crate::world::DeferredHook;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

pub const RAIL_MAX_RADIUS: i64 = 2048;
/// A field with less is not worth a railway while a better one exists.
const THIN_FIELD: f64 = 50000.0;
/// A field with this many times the wanted reserve is worth a longer way: it saves the next railway.
const RICH_FIELD: f64 = 4.0;
/// The nearest fields looked at for one railway, most of them too small to last.
const FIELDS_SCANNED: usize = 48;
/// Fields tried for one railway, counted apart for rich ones and others. Many islands on Fulgora are
/// too small for a station.
const FIELDS_TRIED: usize = 8;
/// A loading station on Fulgora has no other source, so 5 MJ have to last for the two minutes
/// without lightning.
const OUTPOST_KW_PER_ACCUMULATOR: f64 = 40.0;
pub const RAIL_TECHS: [&str; 2] = ["railway", "automated-rail-transportation"];
pub const ELEVATED_TECH: &str = "elevated-rail";
pub const FOUNDATION_TECH: &str = "foundation";
pub const CHUNK_SCAN: i64 = 128;

fn d_two() -> i64 {
    2
}
fn d_true() -> bool {
    true
}
fn d_coal() -> String {
    "coal".into()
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

/// supply() 的可选关键字参数。
#[derive(Clone)]
pub struct RailOpts {
    pub drill: String,
    pub max_radius: i64,
    pub wagons: i64,
    pub min_dist: f64,
    /// Accept only a field that lasts at the wanted rate. Otherwise such a field is just preferred.
    pub lasting: bool,
    pub fuel: String,
    pub extra_avoid: Option<HashSet<Tile>>,
    pub elevated: String,
    pub allow_foundation: bool,
    pub signals: bool,
}

impl Default for RailOpts {
    fn default() -> Self {
        RailOpts { drill: "electric-mining-drill".into(), max_radius: RAIL_MAX_RADIUS, wagons: 2, min_dist: 0.0, lasting: false, fuel: "auto".into(), extra_avoid: None, elevated: "auto".into(), allow_foundation: false, signals: false }
    }
}

/// A belt line whose drills all ran dry and whose belts were removed, with what is needed to put it back.
struct RetiredLine {
    rec: SupplyRec,
    removed: Vec<Entity>,
    undo: crate::world::WorldTransaction,
}

/// How long a line is left alone after no railway could be built for it.
const REPLACE_RETRY_S: u64 = 3600;

/// Lines without a possible railway, by state directory, surface and id.
fn replace_failures() -> &'static std::sync::Mutex<HashMap<String, std::time::Instant>> {
    static C: std::sync::OnceLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

pub struct RailSupplier {
    pub c: LogisticsContext,
    pub sup: Supplier,
    pub recs: IndexMap<String, RailLineRec>,
}

impl RailSupplier {
    pub fn new(c: LogisticsContext, supplier: Option<Supplier>) -> Result<Self> {
        let sup = match supplier {
            Some(s) => s,
            None => Supplier::new(c.clone())?,
        };
        let mut r = RailSupplier { c, sup, recs: IndexMap::new() };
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

    /// Take down a railway that failed before its train was placed, so that another route can use
    /// the port. Returns false and changes nothing when a job may still be running, or when the
    /// ledger does not say what was built.
    pub(crate) fn abandon(&mut self, sid: &str, mode: &str) -> Result<bool> {
        let Some(store) = self.c.store.clone() else { return Ok(false) };
        let Some(rec) = self.recs.get(sid) else { return Ok(false) };
        let Some(progress) = rec.rust_progress else { return Ok(false) };
        if mode != "instant" || rec.train_pos.is_some() || progress.job_infra.is_none()
            || !matches!(progress.phase, RailPhase::Infrastructure | RailPhase::Mine)
        {
            return Ok(false);
        }
        let mine_sid = format!("{sid}:mine");
        let mine = self.sup.recs.get(&mine_sid);
        let settled = |state: &Json| matches!(state["state"].as_str(), Some("done" | "done_with_conflicts" | "failed" | "cancelled" | "gone"));
        for job in [progress.job_infra, mine.and_then(|m| m.job)].into_iter().flatten() {
            if !settled(&self.c.job_status(job)?) {
                return Ok(false);
            }
        }
        let jobs = self.c.bridge().call("job_status", json!({}))?;
        for job in lua_list(&jobs) {
            let unknown = job["label"] == format!("train:{sid}") || (mine.is_none() && job["label"] == format!("supply:{mine_sid}"));
            if unknown && !matches!(job["state"].as_str(), Some("failed" | "cancelled")) {
                return Ok(false);
            }
        }
        let mut built = rec.entities.clone();
        built.extend(mine.iter().flat_map(|m| m.entities.iter().cloned()));
        let surface = self.c.surface();
        // An elevated rail may pass over a belt of the factory. The game removes everything in a
        // box, so a piece above something else stays.
        let others: HashSet<Tile> = store.with_snapshot(Some(&surface), |snap| {
            snap.assets.assets.values().filter(|a| a.module_id != sid && a.module_id != mine_sid).flat_map(|a| a.tiles()).collect()
        })?;
        built.retain(|e| !e.tiles().any(|t| others.contains(&t)));
        let boxes: Vec<Json> = built.iter().map(|e| json!([
            [e.x as f64 + 0.1, e.y as f64 + 0.1], [(e.x + e.w) as f64 - 0.1, (e.y + e.h) as f64 - 0.1]
        ])).collect();
        let reply = self.c.bridge().call("build", json!({"entities": [], "remove_ai": boxes, "mode": mode,
            "label": format!("rail-abandon:{sid}"), "atomic": true, "surface": surface}))?;
        if reply["accepted"] != true {
            return Ok(false);
        }
        let tiles: Vec<Tile> = built.iter().flat_map(Entity::tiles).collect();
        let mut tx = crate::world::WorldTransaction::new(format!("rail_abandon:{sid}"));
        tx.remove_assets = store.with_snapshot(Some(&surface), |snap| snap.asset_ledger().ai_asset_ids_at_tiles(&tiles))?;
        tx.remove_assets.sort();
        tx.remove_assets.dedup();
        let line = format!("cor:rail:{sid}");
        tx.connect_ports = store.with_snapshot(Some(&surface), |snap| {
            snap.spatial.districts.values().flat_map(|d| &d.ports).filter(|p| p.connected_by.as_deref() == Some(line.as_str()))
                .map(|p| (p.port_id.clone(), String::new())).collect()
        })?;
        tx.release_corridors = vec![line, format!("cor:belt:{mine_sid}")];
        self.recs.shift_remove(sid);
        self.sup.forget(&mine_sid);
        self.sup.stage_records(&mut tx.district_data_updates)?;
        tx.district_data_updates.insert(self.store_key(), self.recs_json());
        store.commit_tx(&tx, Some(&surface))?;
        let journal = crate::world::journal::StepJournal::new(&store.path_for(Some(&surface)), sid, "rail-direct");
        if journal.pending()?.is_some() {
            journal.clear_after_reconciliation()?;
        }
        Ok(true)
    }

    /// Feed the port of a line that ran dry by railway from a field that lasts. The old belts make
    /// room for the station and its belt, and come back when no railway can be built.
    pub(crate) fn replace_exhausted(&mut self, sid: &str, item: &str, anchors: &[Tile], mode: &str, belt: &str, drill: &str) -> Result<Json> {
        let refuse = |why: String| Ok(json!({"ok": false, "id": sid, "item": item, "untouched": true, "reason": why}));
        let tech = self.c.tech();
        if !self.c.settings().rail_fallback || RAIL_TECHS.iter().any(|t| !tech.researched(t)) {
            return refuse("铁路不可用".into());
        }
        if self.recs.contains_key(sid) || self.recs.values().any(|r| r.mine_sid == sid) {
            return refuse("这条线已经用铁路".into());
        }
        let Some((target, d, rate)) = self.sup.recs.get(sid)
            .and_then(|r| Some((r.target, r.d, r.feeds.get(item)?.load))) else { return refuse("没有这条送料线".into()) };
        let root = self.c.store.as_ref().map(|s| s.state_root.to_string_lossy().to_string()).unwrap_or_default();
        let key = format!("{root}|{}|{sid}", self.c.surface());
        if replace_failures().lock().unwrap().get(&key).is_some_and(|at| at.elapsed().as_secs() < REPLACE_RETRY_S) {
            return refuse("不久前已试过，修不成铁路".into());
        }
        let opts = RailOpts { drill: drill.into(), lasting: true, ..Default::default() };
        match self.pick_fields(item, target, rate, &opts) {
            Err(e) if is_supply_err(&e) => return refuse(e.to_string()),
            other => other?,
        };
        let Some(line) = self.retire(sid, item, mode)? else {
            return refuse("旧送料线仍在使用、被别的线分接，或施工状态不明".into());
        };
        let mut out = match self.supply(sid, item, target, d, rate, anchors, mode, belt, &opts) {
            Err(e) if is_supply_err(&e) => json!({"ok": false, "id": sid, "item": item, "reason": e.to_string()}),
            other => other?,
        };
        if out["ok"] == true {
            out["retired_entities"] = json!(line.removed.len() + self.clear_dry_drills(sid, mode)?);
            return Ok(out);
        }
        if out["state"].is_null() && self.recs.contains_key(sid) && !self.abandon(sid, mode)? {
            // Part of the railway stands. A belt to the same port would get in its way.
            out["state"] = json!("needs_reconciliation");
        }
        if !out["state"].is_null() {
            return Ok(out);
        }
        replace_failures().lock().unwrap().insert(key, std::time::Instant::now());
        // An earlier check may have taken the belts away already.
        if line.removed.is_empty() {
            return Ok(out);
        }
        let why = out["reason"].as_str().unwrap_or_default().to_owned();
        out["restored"] = json!(self.restore(line, mode)?);
        out["reason"] = json!(format!("{why}；{}", if out["restored"] == true { "旧送料线已放回" } else { "旧送料线没能放回" }));
        Ok(out)
    }

    /// Take up the change to a railway where an earlier check stopped. None when no railway is on
    /// record for this dry line, or when the line still has belts of its own.
    pub(crate) fn resume_replacement(&mut self, sid: &str, item: &str, mode: &str) -> Result<Option<Json>> {
        let Some(railway) = self.recs.get(sid).filter(|r| r.item == item) else { return Ok(None) };
        if !railway.fully_submitted() {
            // Once its jobs have ended, the half-built railway is taken down and the line starts afresh.
            if self.abandon(sid, mode)? {
                return Ok(None);
            }
            return Ok(Some(json!({"ok": false, "id": sid, "item": item, "state": "needs_reconciliation",
                "reason": "铁路只修了一部分，没有另接传送带；请先核对它的施工任务"})));
        }
        if !self.sup.recs.get(sid).and_then(|r| r.feeds.get(item)).is_some_and(|f| f.tiles.is_empty()) {
            return Ok(None);
        }
        let removed = self.clear_dry_drills(sid, mode)?;
        Ok(Some(json!({"ok": true, "id": sid, "item": item, "skipped": "已改由铁路供料", "retired_entities": removed})))
    }

    /// Whether a railway took over from a belt line. Only the poles stay in the record of the line.
    pub(crate) fn replaced(&self, sid: &str) -> bool {
        self.recs.get(sid).is_some_and(|r| r.fully_submitted())
            && self.sup.recs.get(sid).is_some_and(|r| r.fluid.is_none() && r.feeds.is_empty())
    }

    /// The pieces that nothing else in the ledger stands on or passes over. The game removes
    /// everything in a box, so the others have to stay.
    fn only_theirs(&self, sid: &str, pieces: Vec<Entity>) -> Result<Vec<Entity>> {
        let Some(store) = &self.c.store else { return Ok(vec![]) };
        let others: HashSet<Tile> = store.with_snapshot(Some(&self.c.surface()), |snap| {
            snap.assets.assets.values().filter(|a| a.module_id != sid).flat_map(|a| a.tiles()).collect()
        })?;
        Ok(pieces.into_iter().filter(|e| !e.tiles().any(|t| others.contains(&t))).collect())
    }

    fn remove_from_game(&self, pieces: &[Entity], label: String, mode: &str) -> Result<bool> {
        if pieces.is_empty() {
            return Ok(true);
        }
        let boxes: Vec<Json> = pieces.iter().map(|e| json!([
            [e.x as f64 + 0.1, e.y as f64 + 0.1], [(e.x + e.w) as f64 - 0.1, (e.y + e.h) as f64 - 0.1]
        ])).collect();
        let reply = self.c.bridge().call("build", json!({"entities": [], "remove_ai": boxes, "mode": mode,
            "label": label, "atomic": true, "surface": self.c.surface()}))?;
        Ok(reply["accepted"] == true)
    }

    /// The railway runs: take away the drills of the old line and keep only its poles on record.
    /// Returns how many drills were removed.
    fn clear_dry_drills(&mut self, sid: &str, mode: &str) -> Result<usize> {
        let Some(store) = self.c.store.clone() else { return Ok(0) };
        let surface = self.c.surface();
        let drills = self.sup.recs[sid].entities.iter().filter(|e| e.role == "drill").cloned().collect();
        let mut drills = self.only_theirs(sid, drills)?;
        if !self.remove_from_game(&drills, format!("line-retire:{sid}"), mode)? {
            drills.clear();
        }
        let tiles: Vec<Tile> = drills.iter().flat_map(Entity::tiles).collect();
        let gone: HashSet<Tile> = tiles.iter().copied().collect();
        let rec = self.sup.recs.get_mut(sid).unwrap();
        rec.entities.retain(|e| !gone.contains(&e.tile()));
        rec.feeds.clear();
        rec.mines.clear();
        let mut tx = crate::world::WorldTransaction::new(format!("clear_dry_drills:{sid}"));
        tx.remove_assets = store.with_snapshot(Some(&surface), |snap| snap.asset_ledger().ai_asset_ids_at_tiles(&tiles))?;
        tx.remove_assets.sort();
        tx.remove_assets.dedup();
        self.sup.stage_records(&mut tx.district_data_updates)?;
        store.commit_tx(&tx, Some(&surface))?;
        self.sup.clear_caches();
        Ok(drills.len())
    }

    /// Remove the belts of a line that has no ore left. Its poles stay, since others may draw power
    /// through them, and so do its drills: the game allows none where the ore is gone, so they could
    /// not be put back. Returns None and changes nothing when the line is still in use.
    fn retire(&mut self, sid: &str, item: &str, mode: &str) -> Result<Option<RetiredLine>> {
        let (Some(store), Some(rec)) = (self.c.store.clone(), self.sup.recs.get(sid).cloned()) else { return Ok(None) };
        let own_feed = rec.feeds.get(item).is_some_and(|f| f.parent.is_none());
        if mode != "instant" || rec.fluid.is_some() || rec.items != [item] || !own_feed {
            return Ok(None);
        }
        for (_, drills) in Supplier::legs(&rec) {
            if self.sup.ore_left(&drills, item)? > 0 {
                return Ok(None);
            }
        }
        if let Some(job) = rec.job {
            if !matches!(self.c.job_status(job)?["state"].as_str(), Some("done" | "done_with_conflicts" | "failed" | "cancelled" | "gone")) {
                return Ok(None);
            }
        }
        let surface = self.c.surface();
        let data = self.c.data();
        let (kept, removed): (Vec<Entity>, Vec<Entity>) = rec.entities.iter().cloned()
            .partition(|e| e.role == "drill" || data.poles.contains_key(&e.name));
        let removed = self.only_theirs(sid, removed)?;
        let mut undo = crate::world::WorldTransaction::new(format!("restore_line:{sid}"));
        let line = format!("cor:belt:{sid}");
        let extra = format!("{line}:ext:");
        let tapped = store.with_snapshot(Some(&surface), |snap| {
            let tapped = snap.district_data.iter().filter(|(k, _)| k.starts_with("_logistics_supply:"))
                .flat_map(|(_, lines)| lines.as_object().into_iter().flat_map(|m| m.values()))
                .flat_map(|r| r["feeds"].as_object().into_iter().flat_map(|m| m.values()))
                .any(|f| f["parent"][0] == sid);
            undo.lease_corridors = snap.spatial.corridors.values()
                .filter(|c| c.corridor_id == line || c.corridor_id.starts_with(&extra)).cloned().collect();
            undo.connect_ports = snap.spatial.districts.values().flat_map(|d| &d.ports)
                .filter(|p| p.connected_by.as_deref() == Some(line.as_str())).map(|p| (p.port_id.clone(), line.clone())).collect();
            tapped
        })?;
        if tapped {
            return Ok(None);
        }
        let tiles: HashSet<Tile> = removed.iter().flat_map(Entity::tiles).collect();
        undo.upsert_assets = store.with_snapshot(Some(&surface), |snap| {
            snap.assets.assets.values().filter(|a| a.module_id == sid && a.tiles().iter().any(|t| tiles.contains(t))).cloned().collect()
        })?;
        if !self.remove_from_game(&removed, format!("line-retire:{sid}"), mode)? {
            return Ok(None);
        }
        // The dry drills and `mines` stay until the railway runs: the line still counts as exhausted,
        // so an interrupted change is taken up by the next check.
        let left = self.sup.recs.get_mut(sid).unwrap();
        left.entities = kept;
        for feed in left.feeds.values_mut() {
            feed.tiles.clear();
            feed.cap = 0.0;
        }
        let mut tx = crate::world::WorldTransaction::new(format!("retire_line:{sid}"));
        tx.remove_assets = undo.upsert_assets.iter().map(|a| a.asset_id.clone()).collect();
        tx.release_corridors = undo.lease_corridors.iter().map(|c| c.corridor_id.clone()).collect();
        tx.connect_ports = undo.connect_ports.keys().map(|p| (p.clone(), String::new())).collect();
        self.sup.stage_records(&mut tx.district_data_updates)?;
        store.commit_tx(&tx, Some(&surface))?;
        self.sup.clear_caches();
        Ok(Some(RetiredLine { rec, removed, undo }))
    }

    /// Put a retired line back as it stood.
    fn restore(&mut self, line: RetiredLine, mode: &str) -> Result<bool> {
        let RetiredLine { mut rec, removed, mut undo } = line;
        let Some(store) = self.c.store.clone() else { return Ok(false) };
        let surface = self.c.surface();
        if !removed.is_empty() {
            let reply = self.c.bridge().call("build", json!({"entities": self.c.to_specs(&removed), "mode": mode,
                "label": format!("supply:{}", rec.id), "atomic": true, "surface": surface}))?;
            let Some(job) = reply["job"].as_i64().filter(|_| reply["accepted"] == true) else { return Ok(false) };
            if self.c.wait_job(job, 30.0)?["state"] != "done" {
                return Ok(false);
            }
            rec.job = Some(job);
        }
        self.sup.recs.insert(rec.id.clone(), rec);
        self.sup.stage_records(&mut undo.district_data_updates)?;
        store.commit_tx(&undo, Some(&surface))?;
        self.sup.clear_caches();
        Ok(true)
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

    /// 在 max_radius 格内挑选候选矿簇：避虫巢、避毁灭者领地、优先储量充足与总线同侧。
    fn pick_clusters(&self, resource: &str, near: Tile, max_radius: i64, min_dist: f64, needed: f64) -> Result<Vec<Json>> {
        let res = self.c.bridge().call("scan_resources", json!({"center": {"x": near.0, "y": near.1}, "radius": max_radius, "names": [resource], "limit": FIELDS_SCANNED, "surface": self.c.surface()}))?;
        let clusters: Vec<Json> = lua_list(res.get("clusters").unwrap_or(&Value::Null)).iter().filter(|c| c.get("resource").and_then(|v| v.as_str()) == Some(resource)).cloned().collect();
        if clusters.is_empty() {
            return Err(supply_err(format!("{} 格内找不到 {} 矿", max_radius, resource)));
        }
        let ko = self.sup.keepout();
        let active: Vec<(i64, i64, i64, i64)> = if ko.len() > 3 { ko[..3].to_vec() } else { ko.clone() };
        let min_south = active.iter().map(|b| b.3).max().unwrap_or(near.1) as f64;
        let cxy = |c: &Json| (c["center"]["x"].as_f64().unwrap_or(0.0), c["center"]["y"].as_f64().unwrap_or(0.0));
        let mut usable: Vec<Json> = Vec::new();
        for c in &clusters {
            let (cx, cy) = cxy(c);
            if ko.iter().any(|k| (k.0 as f64) <= cx && cx <= k.2 as f64 && (k.1 as f64) <= cy && cy <= k.3 as f64) {
                continue;
            }
            if min_dist > 0.0 && c.get("dist").and_then(as_f64).unwrap_or(0.0) < min_dist {
                continue;
            }
            usable.push(c.clone());
        }
        if usable.is_empty() {
            if min_dist > 0.0 {
                return Err(supply_err(format!("{:.0}..{} 格内找不到 {} 矿", min_dist, max_radius, resource)));
            }
            usable = clusters;
        }
        let clear = self.c.s.read().unwrap().nest_clear as f64;
        let nests = if clear > 0.0 { self.sup.enemy_nests(near, max_radius as f64 + clear + 64.0) } else { vec![] };
        let demo = self.c.demolisher_boxes(Some((near.0 as f64, near.1 as f64)), max_radius as f64 + 128.0);
        let in_demo = |b: Box4| demo.iter().any(|d| b.0 - 16.0 <= d.2 && d.0 <= b.2 + 16.0 && b.1 - 16.0 <= d.3 && d.1 <= b.3 + 16.0);
        let score = |c: &Json| -> (i64, i64, f64) {
            let b = lua_list(c.get("box").unwrap_or(&Value::Null));
            let f = |i: usize| b.get(i).and_then(as_f64).unwrap_or(0.0);
            let bx = (f(0), f(1), f(2), f(3));
            let nd = if nests.is_empty() { f64::INFINITY } else { Supplier::nest_dist(bx, &nests) };
            let warn = if nd < clear { 1 } else { 0 };
            let demo_pen = if !demo.is_empty() && in_demo(bx) { 4 } else { 0 };
            let thin = if c.get("amount").and_then(as_f64).unwrap_or(0.0) < needed { 1 } else { 0 };
            let north = if cxy(c).1 < min_south - 20.0 { 1 } else { 0 };
            (demo_pen + warn * 2 + thin, north, c.get("dist").and_then(as_f64).unwrap_or(0.0))
        };
        usable.sort_by(|a, b| score(a).partial_cmp(&score(b)).unwrap_or(std::cmp::Ordering::Equal));
        Ok(usable)
    }

    /// Fields for a railway that has to carry `rate`, the best first.
    fn pick_fields(&self, item: &str, near: Tile, rate: f64, o: &RailOpts) -> Result<Vec<Json>> {
        let needed = self.sup.required_reserve_for_rate(item, rate).max(THIN_FIELD);
        let wanted = if o.lasting { needed * RICH_FIELD } else { needed };
        let mut fields = self.pick_clusters(item, near, o.max_radius, o.min_dist, wanted)?;
        let (mut rich, mut others) = (0, 0);
        fields.retain(|field| {
            let amount = field["amount"].as_f64().unwrap_or(0.0);
            let count = if amount >= wanted { &mut rich } else { &mut others };
            if o.lasting && amount < needed || *count >= FIELDS_TRIED {
                return false;
            }
            *count += 1;
            true
        });
        if fields.is_empty() {
            return Err(supply_err(format!("{} 格内没有储量达到 {needed:.0} 的 {item} 矿", o.max_radius)));
        }
        Ok(fields)
    }

    fn pick_fluid_sources(&mut self, fluid: &str, near: Tile, max_radius: i64, min_dist: f64) -> Result<Vec<Json>> {
        let ctx = self.c.clone();
        let fl = FluidSupplier::new(ctx, &mut self.sup);
        let vent = fl.vent_resource(fluid);
        let offshore = fl.is_offshore_fluid(fluid) || ["water", "lava", "heavy-oil", "ammoniacal-solution"].contains(&fluid);
        drop(fl);
        if let Some(v) = vent {
            return self.pick_clusters(&v, near, max_radius, min_dist, THIN_FIELD);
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
        let mut missing: Vec<String> = RAIL_TECHS.iter().filter(|t| !tech.researched(t)).map(|s| s.to_string()).collect();
        if is_fluid && tech.techs.contains_key("fluid-wagon") && !tech.researched("fluid-wagon") {
            missing.push("fluid-wagon".into());
        }
        if !missing.is_empty() {
            return Err(supply_err(format!("还没研究铁路科技：{}", missing.join(", "))));
        }
        if !["auto", "always", "never"].contains(&elevated) {
            return Err(supply_err(format!("elevated 只能是 auto / always / never，不能是 {}", crate::core::utils::py_str_repr(elevated))));
        }
        if elevated == "always" && !self.has_elevated_tech() {
            return Err(supply_err("elevated='always' 需要先研究 elevated-rail 科技"));
        }
        Ok(())
    }

    /// 用 1-N-1 双向货运/液罐列车把远矿或远距流体 item 运到总线目标口 target。
    pub fn supply(&mut self, sid: &str, item: &str, target: Tile, target_d: i64, rate: f64, anchors: &[Tile], mode: &str, belt: &str, o: &RailOpts) -> Result<Json> {
        let _timer = crate::core::timing::stage("rail_supply");
        let surface = self.c.surface();
        let journal = self.c.store.as_ref().map(|s| crate::world::journal::StepJournal::new(
            &s.path_for(Some(&surface)), sid, "rail-direct"
        ));
        if let Some(j) = &journal {
            if let Some(intent)=j.pending()? {
                let label=format!("rail:{sid}");
                let jobs=self.c.bridge().call("job_status",json!({}))?;
                let known:Vec<_>=lua_list(&jobs).iter().filter(|job|
                    job["label"]==label && job["mode"]==intent.mode).cloned().collect();
                return Ok(json!({"ok":false,"id":sid,"state":"needs_reconciliation",
                    "reason":"之前的铁路请求可能已下发；未重复施工",
                    "jobs":known,"progress":self.recs.get(sid).and_then(|r|r.rust_progress)}));
            }
        }
        if let Some(r) = self.recs.get(sid) {
            if !r.fully_submitted() {
                return Ok(json!({"ok":false,"id":sid,"state":"needs_reconciliation",
                    "reason":"既有铁路只提交了部分阶段；未重复下发，请先核对游戏施工任务",
                    "progress":r.rust_progress}));
            }
            return Ok(json!({"ok": true, "id": sid, "skipped": "已建过", "load_station": r.load_station, "unload_station": r.unload_station, "is_fluid": r.is_fluid,
                "job_infra":r.rust_progress.and_then(|p|p.job_infra),"job":r.rust_progress.and_then(|p|p.job_mine),"job_train":r.rust_progress.and_then(|p|p.job_train)}));
        }
        self.validate_supply(item, &o.elevated)?;
        let data = self.c.data();
        let tech = self.c.tech();
        let is_fluid = data.is_fluid(item);
        let pole = self.rail_pole();
        let use_fuel = self.default_fuel(&o.fuel);
        let mut inserter = tech.best("inserter", &data, None);
        if inserter == "inserter" && tech.recipe_enabled("fast-inserter") {
            inserter = "fast-inserter".into();
        }
        // The train mostly waits for its inserters, and a bulk inserter moves twice as much.
        if !is_fluid && data.inserters.contains_key("bulk-inserter") && tech.entity_enabled("bulk-inserter", &data) {
            inserter = "bulk-inserter".into();
        }
        let surf = self.c.surface().to_lowercase();
        let can_elev = o.elevated != "never" && self.has_elevated_tech();
        let prefer_elev = o.elevated == "always" || (o.elevated == "auto" && can_elev && ["fulgora", "vulcanus", "aquilo"].contains(&surf.as_str()));
        let clusters = if is_fluid { self.pick_fluid_sources(item, target, o.max_radius, o.min_dist)?.into_iter().take(3).collect() } else {
            self.pick_fields(item, target, rate, o)?
        };
        let idx = self.recs.len() + 1;
        let load_name = format!("FAI-{}-装-{}", item, idx);
        let unload_name = format!("FAI-{}-卸-{}", item, idx);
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
        let mut errors: Vec<String> = Vec::new();
        'clusters: for cluster in &clusters {
            let mut tried: Vec<String> = Vec::new();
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
                let (ux, uy) = match self.find_station_site(&unload_lay, ua, mode, &ko_boxes, &HashSet::new(), 140, 6) {
                    Ok(v) => v,
                    Err(e) if is_supply_err(&e) => {
                        tried.push(e.to_string());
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
                            tried.push(e.to_string());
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
                            Err(e) if is_rail_err(&e) => tried.push(format!("地面铁轨寻路失败：{}", e)),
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
                            Err(e) if is_rail_err(&e) => tried.push(format!("高架铁轨寻路失败：{}", e)),
                            Err(e) => return Err(e),
                        }
                    }
                    if let Some(rp) = rpath {
                        chosen = Some(Chosen { cluster: cluster.clone(), unload_lay: unload_lay.clone(), unload_world, ux, uy, unload_tiles: unload_tiles.clone(), load_world, lx, ly, load_tiles, rpath: rp, station_obs });
                        break 'clusters;
                    }
                }
            }
            let mut seen = HashSet::new();
            tried.retain(|why| seen.insert(why.clone()));
            if !tried.is_empty() {
                errors.push(format!("矿 ({ore_cx}, {ore_cy})：{}", tried.join("，")));
            }
        }
        let Some(ch) = chosen else {
            return Err(supply_err(if errors.is_empty() { "找不到可铺设铁轨的车站与路线".to_string() } else { errors.join("；") }));
        };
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
        let mut train_rate = None;
        if !is_fluid {
            let arms = ch.load_world.entities.iter().filter(|e| e.role == "wag_ins").count() as f64;
            let hand = if inserter == "bulk-inserter" { 2 } else { 1 };
            let per_s = arms * data.inserter_of(&inserter).map_or(0.0, |arm| arm.items_per_s(hand));
            let carried = train_rate_of(train_cargo_capacity(item, o.wagons, &data, None)? as f64, per_s, rpath.length_tiles as f64);
            if carried < rate {
                warnings.push(format!("火车每秒约运 {carried:.1} 件，少于需要的 {rate:.1} 件（未计机械臂容量研究）"));
            }
            train_rate = Some(py_round(carried, 1));
        }
        let is_elev = rpath.elevated_pieces > 0;
        let rail_tiles: HashSet<Tile> = rpath.rails.iter().flat_map(occupied_tiles).collect();
        let u_poles: Vec<Tile> = ch.unload_world.entities.iter().filter(|e| data.poles.contains_key(&e.name)).map(|e| e.tile()).collect();
        let l_poles: Vec<Tile> = ch.load_world.entities.iter().filter(|e| data.poles.contains_key(&e.name)).map(|e| e.tile()).collect();
        let u_port = ch.unload_world.ports[0].clone();
        let l_port = ch.load_world.ports[0].clone();
        let port_keep: HashSet<Tile> = [u_port.outside(), l_port.outside(), target].into_iter().collect();
        let track_pole = self.track_pole(is_elev);
        let extra_avoid: HashSet<Tile> = o.extra_avoid.clone().unwrap_or_default();
        let pole_blocked = |t: Tile| rail_tiles.contains(&t) || ch.unload_tiles.contains(&t) || ch.load_tiles.contains(&t) || port_keep.contains(&t) || extra_avoid.contains(&t) || blocker.is_blocked(t);
        let (track_poles, power_ok) = poles_along_rail_checked(&rpath.centers, &u_poles, &l_poles, &track_pole, &data, &pole_blocked)?;
        blocker.take_err()?;
        let mut remote_power_ents: Vec<Entity> = Vec::new();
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
                let refused: RefCell<HashSet<Tile>> = RefCell::default();
                let mut blocked_power = |t: Tile| {
                    refused.borrow().contains(&t)
                        || pole_blocked(t)
                        || ((t.0 - l_out.0).abs() <= 2 && (t.1 - l_out.1).abs() <= 2)
                        || cluster_box.is_some_and(|(x0, y0, x1, y1)| {
                            t.0 >= x0 && t.0 <= x1 && t.1 >= y0 && t.1 <= y1
                        })
                };
                let each_kw = if o.drill == "big-mining-drill" { 300.0 } else { drill_kw(&o.drill) };
                let drills = if is_fluid { 0 } else { self.sup.drills_for(item, rate, &o.drill)? };
                let load_kw = drills as f64 * each_kw
                    + ch.load_world.entities.iter().map(|e| match e.name.as_str() {
                        "bulk-inserter" => 66.0, // 130 kW while it swings, about half of the time
                        name => entity_kw(name, &data),
                    }).sum::<f64>();
                let needed = ((load_kw / OUTPOST_KW_PER_ACCUMULATOR).ceil() as usize).max(16);
                // The edge of a cliff reaches into tiles that a scan shows as free, so ask the game.
                for _ in 0..8 {
                    remote_power_ents = build_fulgora_load_power(
                        &l_poles,
                        &pole,
                        &data,
                        &mut blocked_power,
                        needed,
                    );
                    blocker.take_err()?;
                    let check = self.c.bridge().call("check_placement", json!({
                        "entities": self.c.to_specs(&remote_power_ents), "mode": mode, "surface": self.c.surface()}))?;
                    let bad = conflicting_tiles(&remote_power_ents, &check);
                    if bad.is_empty() {
                        break;
                    }
                    refused.borrow_mut().extend(bad);
                }
                let placed = remote_power_ents.iter().filter(|e| e.name == "accumulator").count();
                if (1..needed).contains(&placed) {
                    warnings.push(format!("装货站需要 {needed} 个蓄电池，只放下 {placed} 个，无闪电时会停电"));
                }
            }
            if remote_power_ents.is_empty() {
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
        let mut planned_infra: Vec<Entity> = ch.unload_world.entities.clone();
        planned_infra.extend(ch.load_world.entities.iter().cloned());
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
            self.sup.route(belt, u_port.outside(), u_port.d, target, target_d, &planned_infra, &av, true, true, None, false, None, None)?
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
        let cap = host_capability(&self.c, Some(mode), None);
        let intent=crate::world::journal::Intent{plan:sid.into(),step:"rail-direct".into(),
            surface:surface.clone(),mode:mode.into(),payload:Some(json!({
                "item":item,"target":target,"job_label":format!("rail:{sid}"),"total":phase1.len()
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
        let sub1 = self.c.bridge().call("build", json!({"entities": specs1, "mode": mode, "label": format!("rail:{}", sid), "atomic": true, "surface": self.c.surface()}))?;
        if !sub1.get("accepted").map(truthy).unwrap_or(false) {
            if !terraform_first && sub1["accepted"]==false {if let Some(j) = &journal {j.clear_after_reconciliation()?;}}
            return Err(supply_err(format!("游戏拒绝建铁路：{}", sub1.get("reason").map(py_str).unwrap_or_else(|| "None".into()))));
        }
        let job1 = sub1.get("job").and_then(as_i64);
        let rec = RailLineRec {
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
            rust_progress: Some(RailProgress { phase: RailPhase::Infrastructure, job_infra: job1, job_mine:None, job_train:None }),
        };
        self.recs.insert(sid.into(), rec);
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
        let mine_sid = format!("{}:mine", sid);
        let mine_res = if is_fluid {
            let lo = l_port.outside();
            let keys: Vec<String> = self.sup.recs.iter().filter(|(_, r)| r.fluid.as_ref().map(|f| f.fluid == item).unwrap_or(false) && dist_i(r.target, lo) > 256.0).map(|(k, _)| k.clone()).collect();
            let mut stashed: Vec<(String, super::mining::SupplyRec)> = Vec::new();
            let mut stashed_ents: Vec<Entity> = Vec::new();
            for k in keys {
                if let Some(r) = self.sup.recs.shift_remove(&k) {
                    stashed_ents.extend(r.entities.iter().cloned());
                    stashed.push((k, r));
                }
            }
            let ctx = self.c.clone();
            let res = {
                let mut fl = FluidSupplier::new(ctx, &mut self.sup);
                fl.supply(&mine_sid, item, lo, rate, &l_poles, mode, &pole, 0.0, 3, &stashed_ents, true)
            };
            if !stashed.is_empty() {
                for (k, r) in stashed {
                    self.sup.recs.insert(k, r);
                }
                self.sup.save()?;
            }
            let res = res?;
            if !res.get("ok").map(truthy).unwrap_or(false) {
                return Err(supply_err(format!("远距流体装货站取液管线失败：{}", res.get("reason").map(py_str).unwrap_or_else(|| "None".into()))));
            }
            res
        } else {
            let res = self.sup.supply(&mine_sid, &[item.to_string()], l_port.outside(), l_port.d, rate, None, &l_poles, mode, belt, &pole, SupplyOpts { drill: o.drill.clone(), tappable: false, share: false, ..Default::default() })?;
            if !res.get("ok").map(truthy).unwrap_or(false) {
                return Err(supply_err(format!("远矿装货站采矿送料失败：{}", res.get("reason").map(py_str).unwrap_or_else(|| "None".into()))));
            }
            res
        };
        let fluid_ports: Vec<Json> = mine_res.get("fluid_ports").filter(|v| truthy(v)).and_then(|v| v.as_array()).cloned().unwrap_or_default();
        {
            let r = self.recs.get_mut(sid).unwrap();
            r.mine_sid = mine_sid.clone();
            r.fluid_ports = fluid_ports.clone();
            if let Some(p) = &mut r.rust_progress {
                p.phase = RailPhase::Mine;
                p.job_mine = mine_res.get("job").and_then(as_i64);
            }
        }
        self.save()?;
        let stock = rolling_stock_entities(&ch.unload_lay.info, ch.ux, ch.uy);
        let sub2 = self.c.bridge().call("build", json!({"entities": self.c.to_specs(&stock), "mode": mode, "label": format!("train:{}", sid), "atomic": true, "surface": self.c.surface()}))?;
        if !sub2.get("accepted").map(truthy).unwrap_or(false) {
            let conflicts: Vec<_> = lua_list(&sub2["conflicts"]).iter().take(3).collect();
            return Err(supply_err(format!("游戏拒绝放列车车厢：{}；冲突 {:?}",
                sub2.get("reason").map(py_str).unwrap_or_else(|| "None".into()), conflicts)));
        }
        let job2 = sub2.get("job").and_then(as_i64);
        let front = stock[0].center();
        {
            let r = self.recs.get_mut(sid).unwrap();
            r.train_pos = Some(front);
            if let Some(p) = &mut r.rust_progress {
                p.phase = RailPhase::Stock;
                p.job_train = job2;
            }
        }
        self.save()?;
        let schedule = json!([
            {"station": load_name, "wait_conditions": [{"type": "full", "compare_type": "and"}, {"type": "inactivity", "compare_type": "or", "ticks": 300}]},
            {"station": unload_name, "wait_conditions": [{"type": "empty", "compare_type": "and"}, {"type": "inactivity", "compare_type": "or", "ticks": 300}]},
        ]);
        let train_info: Json;
        if cap.can_spawn_rolling_stock_directly {
            let id = job2.ok_or_else(|| supply_err("列车施工缺少游戏任务号"))?;
            let status = self.c.wait_job(id, 15.0)?;
            if status["state"] != "done" {
                return Err(supply_err(format!("列车施工未核实完成：{}", status["state"])));
            }
            let ti = self.c.bridge().call("setup_train", json!({"pos": [front.0, front.1], "records": schedule, "fuel_item": use_fuel, "fuel_count": 150, "insert_fuel": true, "request_fuel": false, "auto": true, "surface": self.c.surface()}))?;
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
            let try_res = self
                .c
                .bridge()
                .call(
                    "setup_train",
                    json!({"pos": [front.0, front.1], "records": schedule, "fuel_item": use_fuel, "fuel_count": 150, "insert_fuel": false,
                           "request_fuel": !cap.can_spawn_rolling_stock_directly && !cap.requires_walkable_corridor, "auto": true, "surface": self.c.surface()}),
                )
                .unwrap_or(json!({}));
            if try_res.get("ok").map(truthy).unwrap_or(false) {
                if cap.requires_walkable_corridor {
                    self.dispatch_character_refuel(front, &use_fuel);
                }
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
        if let Some(p) = &mut self.recs.get_mut(sid).unwrap().rust_progress {
            p.phase = RailPhase::Submitted;
        }
        self.save()?;
        if let Some(j)=&journal {j.clear_after_reconciliation()?;}
        let mut out = json!({
            "ok": true, "id": sid, "item": item, "is_fluid": is_fluid, "transport": if is_elev { "elevated-rail" } else { "rail" },
            "load_station": load_name, "unload_station": unload_name, "load_at": [ch.lx, ch.ly], "unload_at": [ch.ux, ch.uy],
            "ore_dist": py_round(ch.cluster.get("dist").and_then(as_f64).unwrap_or(0.0), 1), "rail_length": rpath.length_tiles, "rail_turns": rpath.turns,
            "rail_pieces": rpath.rails.len(), "signals": track_signals.len(), "elevated_pieces": rpath.elevated_pieces, "ramps": rpath.ramps,
            "supports": rpath.supports, "foundation_tiles": rpath.foundation_tiles.len(), "track_poles": track_poles.len(), "link_poles": link_poles.len(),
            "unload_belts": if is_fluid { 0 } else { u_conn.len() },
        });
        if is_fluid {
            out["unload_pipes"] = json!(u_conn.len());
        }
        if let Some(carried) = train_rate {
            out["train_rate"] = json!(carried);
        }
        out["mine"] = mine_res;
        out["train"] = train_info;
        out["job_infra"] = job1.map(|j| json!(j)).unwrap_or(Value::Null);
        out["job_train"] = job2.map(|j| json!(j)).unwrap_or(Value::Null);
        if !warnings.is_empty() {
            out["warnings"] = json!(warnings);
        }
        if !fluid_ports.is_empty() {
            out["fluid_ports"] = json!(fluid_ports);
        }
        Ok(out)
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

/// Items per second one train delivers: it is filled and emptied at `per_s`, and drives the
/// track twice.
fn train_rate_of(cargo: f64, per_s: f64, track: f64) -> f64 {
    cargo / (2.0 * cargo / per_s + 2.0 * (5.0 + track / 45.0))
}

/// Tiles no other building can use. A ramp is 3.2 tiles wide, although its track takes two.
fn occupied_tiles(e: &Entity) -> Vec<Tile> {
    let side = i64::from(e.name == RAIL_RAMP);
    let (sx, sy) = if e.w > e.h { (0, side) } else { (side, 0) };
    (e.x - sx..e.x + e.w + sx).flat_map(|x| (e.y - sy..e.y + e.h + sy).map(move |y| (x, y))).collect()
}

/// Tiles of the entities that a `check_placement` reply refuses.
fn conflicting_tiles(entities: &[Entity], reply: &Json) -> Vec<Tile> {
    lua_list(&reply["conflicts"]).iter()
        .filter_map(|c| entities.get(c["i"].as_u64()?.checked_sub(1)? as usize))
        .flat_map(|e| e.tiles())
        .collect()
}

/// Build local Fulgora lightning-rod + accumulator power clusters, until they hold
/// `accumulators` or no ground is left, wired into an isolated remote rail loading station's poles so drills
/// and station inserters run without cross-ocean electric pole links.
fn build_fulgora_load_power(
    station_poles: &[Tile],
    pole: &str,
    data: &crate::rules::GameData,
    is_blocked: &mut impl FnMut(Tile) -> bool,
    accumulators: usize,
) -> Vec<Entity> {
    let Some(ps) = data.poles.get(pole) else {
        return Vec::new();
    };
    let wire_r = (ps.wire_distance - 0.5).min(7.0).max(3.0);
    let max_d = wire_r.floor() as i64;
    let mut anchors: Vec<Tile> = station_poles.to_vec();
    let mut local_occ: HashSet<Tile> = HashSet::new();
    let mut out: Vec<Entity> = Vec::new();
    let rod_offsets = [(0, -1), (0, 1), (-1, 0), (1, 0)];
    let acc_offsets = [(-2, -2), (1, -2), (-2, 1), (1, 1)];

    while out.iter().filter(|e| e.name == "accumulator").count() < accumulators {
        let mut cands: Vec<(i64, Tile)> = Vec::new();
        let mut seen: HashSet<Tile> = HashSet::new();
        for &(ax, ay) in &anchors {
            for dx in -max_d..=max_d {
                for dy in -max_d..=max_d {
                    let d2 = dx * dx + dy * dy;
                    if d2 < 9 || (d2 as f64).sqrt() > wire_r {
                        continue;
                    }
                    let t = (ax + dx, ay + dy);
                    if seen.insert(t) {
                        cands.push((d2, t));
                    }
                }
            }
        }
        cands.sort_unstable_by_key(|&(d2, t)| (d2, t.0, t.1));

        let mut placed_cluster = false;
        for (_, (kx, ky)) in cands {
            let Ok(p_ent) = make(data, pole, kx, ky, N) else {
                continue;
            };
            let p_tiles: Vec<Tile> = p_ent.tiles().collect();
            if p_tiles.iter().any(|&t| local_occ.contains(&t) || is_blocked(t)) {
                continue;
            }
            let mut trial_occ = local_occ.clone();
            trial_occ.extend(p_tiles.iter().copied());

            let rod = rod_offsets.iter().find_map(|&(rx, ry)| {
                let ent = make(data, "lightning-rod", kx + rx, ky + ry, N).ok()?;
                let ok = ent.tiles().all(|t| !trial_occ.contains(&t) && !is_blocked(t));
                ok.then_some(ent)
            });
            let Some(rod) = rod else {
                continue;
            };
            trial_occ.extend(rod.tiles());

            let mut accs = Vec::new();
            for &(ax, ay) in &acc_offsets {
                if let Ok(acc) = make(data, "accumulator", kx + ax, ky + ay, N) {
                    if acc.tiles().all(|t| !trial_occ.contains(&t) && !is_blocked(t)) {
                        trial_occ.extend(acc.tiles());
                        accs.push(acc);
                    }
                }
            }
            if accs.len() < 2 {
                continue;
            }
            local_occ = trial_occ;
            anchors.push((kx, ky));
            out.push(p_ent.role("rail-remote-power"));
            out.push(rod.role("rail-remote-power"));
            for acc in accs {
                out.push(acc.role("rail-remote-power"));
            }
            placed_cluster = true;
            break;
        }
        if !placed_cluster {
            break;
        }
    }
    out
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
            if cmd == "scan_resources" {
                let field = |x: i64, amount: i64| json!({"resource":"scrap","amount":amount,"dist":x,
                    "center":{"x":x,"y":0},"box":[x-9,-9,x+9,9]});
                return Ok(json!({"clusters":[field(100,60_000),field(300,900_000),field(500,2_000_000)]}));
            }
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

    /// Answers for one game in which job 7 built the railway and job 8 its mine.
    struct Failed { state: &'static str, extra: Option<Json>, built: std::sync::Mutex<Vec<Json>> }
    impl Bridge for Failed {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            Ok(match cmd {
                "job_status" if args["id"].is_null() => json!(self.extra.iter().collect::<Vec<_>>()),
                "job_status" => json!({"id":args["id"],"state":self.state}),
                "build" => {
                    self.built.lock().unwrap().push(args);
                    json!({"accepted":true,"job":9})
                }
                _ => json!({}),
            })
        }
    }

    #[test]
    fn a_railway_that_failed_half_built_is_taken_down() {
        let cases = [
            ("done_with_conflicts", RailPhase::Infrastructure, None, "instant", true),
            ("done", RailPhase::Mine, None, "instant", true),
            ("running", RailPhase::Infrastructure, None, "instant", false),
            ("done", RailPhase::Stock, None, "instant", false),
            ("done", RailPhase::Submitted, None, "instant", false),
            ("done_with_conflicts", RailPhase::Infrastructure, None, "ghost", false),
            ("done", RailPhase::Mine, Some(json!({"label":"train:p1:s1","state":"running"})), "instant", false),
            ("done", RailPhase::Infrastructure, Some(json!({"label":"supply:p1:s1:mine","state":"done"})), "instant", false),
        ];
        for (n, (state, phase, extra, mode, taken_down)) in cases.into_iter().enumerate() {
            let dir = std::env::temp_dir().join(format!("fai-rail-abandon-{n}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let store = crate::world::WorldStore::new(&dir, "nauvis");
            let game = Arc::new(Failed { state, extra, built: Default::default() });
            let settings = Arc::new(RwLock::new(Settings::default()));
            let perception = Arc::new(PerceptionEngine::new(settings.clone(), game.clone(), None, None));
            let ctx = LogisticsContext::new(settings, perception, Some(store.clone()), None, None);
            let mut rail = RailSupplier::new(ctx.clone(), None).unwrap();
            let track = vec![Entity::new(STRAIGHT_RAIL, 0, 0, 2, 2, N), Entity::new("elevated-straight-rail", 10, 0, 2, 2, N)];
            for (module, entities) in [("p1:s1", track.clone()), ("factory", vec![Entity::new("transport-belt", 11, 1, 1, 1, N)])] {
                ctx.commit_logistics_artifacts(CommitArgs { description: module.into(), connector_id: module.into(),
                    module_id: module.into(), built_entities: entities, ..Default::default() }).unwrap();
            }
            let mut line: RailLineRec = serde_json::from_value(json!({"id":"p1:s1","item":"scrap","load_station":"load",
                "unload_station":"unload","load_at":[1,2],"unload_at":[3,4]})).unwrap();
            line.entities = track;
            line.rust_progress = Some(RailProgress { phase, job_infra: Some(7), job_mine: None, job_train: None });
            rail.recs.insert("p1:s1".into(), line);
            rail.save().unwrap();
            let journal = crate::world::journal::StepJournal::new(&store.path_for(Some(&ctx.surface())), "p1:s1", "rail-direct");
            journal.begin(&crate::world::journal::Intent { plan: "p1:s1".into(), step: "rail-direct".into(),
                surface: ctx.surface(), mode: mode.into(), payload: None }).unwrap();

            assert_eq!(rail.abandon("p1:s1", mode).unwrap(), taken_down, "case {n}");
            let built = game.built.lock().unwrap();
            assert_eq!(rail.recs.contains_key("p1:s1"), !taken_down, "case {n}");
            assert_eq!(journal.pending().unwrap().is_some(), !taken_down, "case {n}");
            assert_eq!(RailSupplier::new(ctx.clone(), None).unwrap().recs.len(), usize::from(!taken_down), "case {n}");
            if taken_down {
                // The elevated piece passes over a belt of the factory and stays.
                assert_eq!(built.len(), 1);
                assert_eq!(built[0]["remove_ai"], json!([[[0.1, 0.1], [1.9, 1.9]]]));
                let left = store.with_snapshot(Some(&ctx.surface()), |snap| snap.assets.assets.values()
                    .map(|a| a.name.clone()).collect::<std::collections::BTreeSet<_>>()).unwrap();
                assert!(left.contains("transport-belt") && !left.contains(STRAIGHT_RAIL), "{left:?}");
            } else {
                assert!(built.is_empty(), "case {n}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Answers for a line built by job 5, with the ore left below its drill and the fields around.
    struct Worn { state: &'static str, rows: Vec<&'static str>, fields: Vec<Json>, built: std::sync::Mutex<Vec<Json>> }
    impl Bridge for Worn {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            Ok(match cmd {
                "job_status" => json!({"id":args["id"],"state":if args["id"] == 5 { self.state } else { "done" }}),
                "resource_grid" => json!({"rows": self.rows}),
                "scan_resources" => json!({"clusters": self.fields, "total_clusters": self.fields.len()}),
                "build" => {
                    self.built.lock().unwrap().push(args);
                    json!({"accepted":true,"job":9})
                }
                _ => json!({}),
            })
        }
    }

    #[test]
    fn an_exhausted_line_makes_room_and_comes_back_unchanged() {
        let cases = [("done", "", false, "instant", true), ("gone", "", false, "instant", true), ("running", "", false, "instant", false),
            ("done", "", true, "instant", false), ("done", "", false, "ghost", false), ("done", "OOO", false, "instant", false)];
        for (n, (state, ore, tapped, mode, retired)) in cases.into_iter().enumerate() {
            let dir = std::env::temp_dir().join(format!("fai-rail-retire-{n}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let store = crate::world::WorldStore::new(&dir, "nauvis");
            let game = Arc::new(Worn { state, rows: vec![ore; 3], fields: vec![], built: Default::default() });
            let settings = Arc::new(RwLock::new(Settings::default()));
            let perception = Arc::new(PerceptionEngine::new(settings.clone(), game.clone(), None, None));
            let ctx = LogisticsContext::new(settings, perception, Some(store.clone()), None, None);
            let mut rail = RailSupplier::new(ctx.clone(), None).unwrap();
            let mut drill = Entity::new("electric-mining-drill", 19, 0, 3, 3, N);
            drill.role = "drill".into();
            let mut entities: Vec<Entity> = (0..6).map(|y| Entity::new("fast-transport-belt", 0, y, 1, 1, N)).collect();
            entities.extend([drill, Entity::new("small-electric-pole", 1, 0, 1, 1, N)]);
            let line: SupplyRec = serde_json::from_value(json!({"id":"p1:s1:in","items":["scrap"],"target":[0,0],"d":0,
                "entities":entities,"job":5,"mines":[{"item":"scrap","drills":1}],
                "feeds":{"scrap":{"tiles":[[0,3]],"cap":1.0,"load":0.5,"parent":null,"tappable":true}}})).unwrap();
            rail.sup.recs.insert("p1:s1:in".into(), line);
            if tapped {
                let tap: SupplyRec = serde_json::from_value(json!({"id":"p2:s1:in","items":["scrap"],"target":[9,0],"d":0,"job":5,
                    "feeds":{"scrap":{"tiles":[],"cap":1.0,"load":0.5,"parent":["p1:s1:in","scrap"],"tappable":true}}})).unwrap();
                rail.sup.recs.insert("p2:s1:in".into(), tap);
            }
            rail.sup.save().unwrap();
            for (cor, part) in [("cor:belt:p1:s1:in", &entities[..3]), ("cor:belt:p1:s1:in:ext:2", &entities[3..])] {
                ctx.commit_logistics_artifacts(CommitArgs { description: cor.into(), connector_id: cor.into(), module_id: "p1:s1:in".into(),
                    corridor_id: Some(cor.into()), corridor_kind: Some("belt_trunk".into()), corridor_entities: part.to_vec(),
                    built_entities: part.to_vec(), ..Default::default() }).unwrap();
            }
            let ledger = || store.with_snapshot(Some(&ctx.surface()), |s| {
                let assets: std::collections::BTreeMap<_, _> = s.assets.assets.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                let corridors: std::collections::BTreeMap<_, _> = s.spatial.corridors.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                json!([assets, corridors])
            }).unwrap();
            let before = ledger();
            assert_eq!(before[1].as_object().unwrap().len(), 2);
            let old = rail.sup.recs["p1:s1:in"].clone();
            let taken = rail.retire("p1:s1:in", "scrap", mode).unwrap();
            assert_eq!(taken.is_some(), retired, "case {n}");
            assert_eq!(game.built.lock().unwrap().len(), usize::from(retired), "case {n}");
            let Some(taken) = taken else {
                assert_eq!(ledger(), before, "case {n}");
                let _ = std::fs::remove_dir_all(&dir);
                continue;
            };
            assert_eq!(game.built.lock().unwrap()[0]["remove_ai"].as_array().unwrap().len(), 6, "the pole and the drill stay");
            let left = store.with_snapshot(Some(&ctx.surface()), |s| s.assets.assets.values().map(|a| a.name.clone()).collect::<std::collections::BTreeSet<_>>()).unwrap();
            assert_eq!(left.into_iter().collect::<Vec<_>>(), ["electric-mining-drill", "small-electric-pole"]);
            assert_eq!(ledger()[1], json!({}), "the way of the old belts is free");
            // A change that stops here is found by the next check.
            assert_eq!(rail.sup.depleted().unwrap().len(), 1);

            assert!(rail.restore(taken, mode).unwrap());
            assert_eq!(game.built.lock().unwrap()[1]["entities"].as_array().unwrap().len(), 6);
            assert_eq!(ledger(), before);
            let back = &RailSupplier::new(ctx.clone(), None).unwrap().sup.recs["p1:s1:in"];
            assert_eq!((back.entities.len(), back.job, &back.feeds["scrap"].tiles), (old.entities.len(), Some(9), &old.feeds["scrap"].tiles));

            // With the railway running only the pole stays on record.
            let railway: RailLineRec = serde_json::from_value(json!({"id":"p1:s1:in","item":"scrap","load_station":"load","unload_station":"unload",
                "load_at":[1,2],"unload_at":[3,4],"mine_sid":"p1:s1:in:mine","train_pos":[0.0,0.0]})).unwrap();
            rail.recs.insert("p1:s1:in".into(), railway);
            assert!(!rail.replaced("p1:s1:in"));
            assert!(rail.resume_replacement("p1:s1:in", "scrap", mode).unwrap().is_none(), "the belts still stand");
            rail.retire("p1:s1:in", "scrap", mode).unwrap().unwrap();
            // A check that stopped before the train was ordered leaves the line alone, one that
            // stopped later is finished.
            let train = rail.recs["p1:s1:in"].train_pos.take();
            let half = rail.resume_replacement("p1:s1:in", "scrap", mode).unwrap().unwrap();
            assert_eq!((&half["ok"], &half["state"]), (&json!(false), &json!("needs_reconciliation")));
            assert_eq!(rail.sup.depleted().unwrap().len(), 1);
            rail.recs["p1:s1:in"].train_pos = train;
            assert!(rail.resume_replacement("p1:s1:in", "coal", mode).unwrap().is_none());
            let done = rail.resume_replacement("p1:s1:in", "scrap", mode).unwrap().unwrap();
            assert_eq!((&done["ok"], &done["retired_entities"]), (&json!(true), &json!(1)));
            let rec = &RailSupplier::new(ctx.clone(), None).unwrap().sup.recs["p1:s1:in"];
            assert!(rec.entities.len() == 1 && rec.feeds.is_empty() && rec.mines.is_empty());
            assert!(rail.sup.depleted().unwrap().is_empty() && rail.replaced("p1:s1:in"));
            let left = store.with_snapshot(Some(&ctx.surface()), |s| s.assets.assets.values().map(|a| a.name.clone()).collect::<Vec<_>>()).unwrap();
            assert_eq!(left, ["small-electric-pole"]);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_railway_goes_to_a_rich_field_before_a_near_one() {
        let field = |x: i64, amount: i64| json!({"resource":"scrap","amount":amount,"dist":x,"center":{"x":x,"y":0},"box":[x - 9, -9, x + 9, 9]});
        let game = Arc::new(Worn { state: "done", rows: vec![], built: Default::default(),
            fields: vec![field(100, 60_000), field(200, 20_000), field(300, 900_000), field(400, 90_000_000)] });
        let settings = Arc::new(RwLock::new(Settings::default()));
        let perception = Arc::new(PerceptionEngine::new(settings.clone(), game, Some(crate::rules::gamedata::bundled_space_age()), None));
        let rail = RailSupplier::new(LogisticsContext::new(settings, perception, None, None, None), None).unwrap();
        let order = |lasting: bool| rail.pick_fields("scrap", (0, 0), 0.01, &RailOpts { lasting, ..Default::default() }).unwrap()
            .iter().map(|f| f["center"]["x"].as_i64().unwrap()).collect::<Vec<_>>();
        assert_eq!(order(true), [300, 400, 100]);
        assert_eq!(order(false), [100, 300, 400, 200]);
        // Rich fields that no railway reaches do not use up the tries of the others.
        let fields = (1..=12).map(|n| field(n * 100, if n % 6 == 0 { 60_000 } else { 900_000 })).collect();
        let game = Arc::new(Worn { state: "done", rows: vec![], built: Default::default(), fields });
        let settings = Arc::new(RwLock::new(Settings::default()));
        let perception = Arc::new(PerceptionEngine::new(settings.clone(), game, Some(crate::rules::gamedata::bundled_space_age()), None));
        let rail = RailSupplier::new(LogisticsContext::new(settings, perception, None, None, None), None).unwrap();
        let fields = rail.pick_fields("scrap", (0, 0), 0.01, &RailOpts { lasting: true, ..Default::default() }).unwrap();
        assert_eq!(fields.iter().map(|f| f["dist"].as_i64().unwrap()).collect::<Vec<_>>(), [100, 200, 300, 400, 500, 700, 800, 900, 600, 1200]);
    }

    #[test]
    fn a_line_stays_when_no_lasting_field_is_known() {
        let thin = json!({"resource":"scrap","amount":40000,"dist":90.0,"center":{"x":90,"y":0},"box":[80,-10,100,10]});
        for fields in [vec![], vec![thin]] {
            let game = Arc::new(Worn { state: "done", rows: vec![], fields, built: Default::default() });
            let settings = Arc::new(RwLock::new(Settings::default()));
            let perception = Arc::new(PerceptionEngine::new(settings.clone(), game.clone(),
                Some(crate::rules::gamedata::bundled_space_age()), Some(crate::rules::TechState::everything())));
            let mut rail = RailSupplier::new(LogisticsContext::new(settings, perception, None, None, None), None).unwrap();
            rail.sup.recs.insert("p1:s1:in".into(), serde_json::from_value(json!({"id":"p1:s1:in","items":["scrap"],"target":[0,0],"d":0,"job":5,
                "feeds":{"scrap":{"tiles":[[0,3]],"cap":1.0,"load":0.5,"parent":null,"tappable":true}}})).unwrap());
            let out = rail.replace_exhausted("p1:s1:in", "scrap", &[], "instant", "transport-belt", "electric-mining-drill").unwrap();
            assert_eq!(out["untouched"], true, "{out}");
            assert!(out["reason"].as_str().unwrap().contains("格内"), "{out}");
            assert!(rail.sup.recs["p1:s1:in"].feeds["scrap"].tiles == [(0, 3)] && game.built.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn a_train_is_as_fast_as_its_inserters() {
        // Measured with twelve fast inserters, 4000 scrap and 230 tiles of track: 13.9 per second.
        let fast = train_rate_of(4000.0, 28.8, 230.0);
        assert!((13.0..14.5).contains(&fast), "{fast}");
        assert!((24.0..26.0).contains(&train_rate_of(4000.0, 57.6, 230.0)));
    }

    #[test]
    fn a_ramp_keeps_the_tiles_beside_its_track() {
        let flat = occupied_tiles(&Entity::new(RAIL_RAMP, 364, 340, 16, 2, E));
        assert_eq!(flat.len(), 64);
        assert!(flat.contains(&(368, 339)) && flat.contains(&(368, 342)) && !flat.contains(&(363, 340)));
        let upright = occupied_tiles(&Entity::new(RAIL_RAMP, 10, 0, 2, 16, N));
        assert!(upright.contains(&(9, 0)) && upright.contains(&(12, 15)) && !upright.contains(&(10, 16)));
        assert_eq!(occupied_tiles(&Entity::new(STRAIGHT_RAIL, 0, 0, 2, 2, N)).len(), 4);
    }

    #[test]
    fn a_railway_goes_to_the_nearest_field_that_lasts() {
        let settings=Arc::new(RwLock::new(Settings::default()));
        let perception=Arc::new(PerceptionEngine::new(settings.clone(),Arc::new(Scans::default()),None,None));
        let rail=RailSupplier::new(LogisticsContext::new(settings,perception,None,None,None),None).unwrap();
        let order=|needed| rail.pick_clusters("scrap",(0,0),RAIL_MAX_RADIUS,0.0,needed).unwrap()
            .iter().map(|field|field["dist"].as_i64().unwrap()).collect::<Vec<_>>();
        assert_eq!(order(THIN_FIELD),[100,300,500]);
        assert_eq!(order(rail.sup.required_reserve_for_rate("scrap",27.8)),[300,500,100]);
    }

    #[test]
    fn fulgora_remote_load_power_wires_rods_and_accumulators_to_station_poles() {
        let data = crate::rules::gamedata::bundled_space_age();
        let station_poles = vec![(0, 0), (6, 0)];
        let blocked_set: HashSet<Tile> = [
            (0, 0), (6, 0), (1, 0), (2, 0), (3, 0), (4, 0), (5, 0),
        ].into_iter().collect();
        let mut is_blocked = |t: Tile| blocked_set.contains(&t);
        let ents = build_fulgora_load_power(&station_poles, "small-electric-pole", &data, &mut is_blocked, 16);
        let rods = ents.iter().filter(|e| e.name == "lightning-rod").count();
        let accs = ents.iter().filter(|e| e.name == "accumulator").count();
        let poles = ents.iter().filter(|e| e.name == "small-electric-pole").count();
        assert_eq!(rods, poles);
        assert!((16..20).contains(&accs), "{accs}");
        let large = build_fulgora_load_power(&station_poles, "small-electric-pole", &data, &mut |t| blocked_set.contains(&t), 73);
        assert!((73..77).contains(&large.iter().filter(|e| e.name == "accumulator").count()));
        // What the game refuses is given up as a whole, the rest is kept.
        let i = large.iter().position(|e| e.name == "accumulator").unwrap();
        let refused = conflicting_tiles(&large, &json!({"conflicts":[{"i":i + 1,"reason":"cliff"}]}));
        assert_eq!(refused, large[i].tiles().collect::<Vec<_>>());
        assert_eq!(refused.len(), 4);
        assert!(conflicting_tiles(&large, &json!({"conflicts":{}})).is_empty());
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
