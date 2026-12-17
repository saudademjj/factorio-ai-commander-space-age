//! 主总线管理：车道分配、南侧槽位、取料口/汇入口、走廊自动布线、
//! 供电主干、持久化与增量差异。状态（BusState）只记录“意图”，完整布局每次从状态确定性地重新生成。

use crate::core::utils::{dumps_indent, fmt_g, Error, Json, JsonExt, Map, Result};
use crate::geometry::routers::belt_router::{route_with_retry, FxSet, RouteResult};
use crate::geometry::templates::base::*;
use crate::geometry::templates::bus_tap::*;
use crate::geometry::templates::fluids::{check_fluids, check_sa_fluids, fluid_role, is_fluid_entity, is_sa_fluid_entity, PIPE};
use crate::geometry::templates::meter::{meter_rate, place_meter, place_quota};
use crate::rules::gamedata::GameData;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

pub const SEARCH_SPAN: i64 = 16;

pub fn bus_err(msg: String) -> Error {
    Error::Named("BusError".into(), msg)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Lane {
    pub index: i64,
    pub item: String,
    pub fc: i64,
    #[serde(default)]
    pub from_west: bool,
    #[serde(default)]
    pub supply: f64,
    #[serde(default)]
    pub demand: f64,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub to_end: bool,
    #[serde(default)]
    pub quota: bool,
}

impl Lane {
    pub fn has_key(&self) -> bool {
        self.key.as_deref().map(|k| !k.is_empty()).unwrap_or(false)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TapRec {
    pub lane: i64,
    pub x: i64,
    pub module: String,
    pub port: String,
    #[serde(default)]
    pub rate: f64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub share_output: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FeedRec {
    pub lane: i64,
    pub c: i64,
    pub module: String,
    pub port: String,
    #[serde(default)]
    pub rate: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModuleRec {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub kind: String,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
    pub entities: Vec<Entity>,
    pub ports: Vec<Port>,
    #[serde(default)]
    pub external: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub info: Map,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RouteRec {
    pub module: String,
    pub port: String,
    pub entities: Vec<Entity>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CrossRec {
    pub id: String,
    pub col: i64,
    pub groups: i64,
    pub entities: Vec<Entity>,
    pub top: Tile,
    pub exit: Tile,
    pub anchor: Tile,
    #[serde(default)]
    pub fluid: Option<String>,
}

fn d1() -> i64 {
    1
}
fn d6() -> i64 {
    6
}
fn d4() -> i64 {
    4
}
fn tb() -> String {
    "transport-belt".into()
}
fn sep() -> String {
    "small-electric-pole".into()
}
fn t_true() -> bool {
    true
}
fn csg() -> i64 {
    CROSS_STUB_GROUPS
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LaneDetour {
    /// Straight bus lane runs up to `x0` (inclusive), detours via `entities`, and resumes
    /// at `x1` (inclusive). Columns `(x0 + 1)..=(x1 - 1)` are omitted from the straight lane.
    pub x0: i64,
    pub x1: i64,
    pub entities: Vec<Entity>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BusState {
    #[serde(default = "d1")]
    pub version: i64,
    pub x0: i64,
    #[serde(rename = "B")]
    pub b: i64,
    #[serde(default = "d6")]
    pub corridor: i64,
    #[serde(default = "d4")]
    pub slot_gap: i64,
    #[serde(default = "tb")]
    pub belt: String,
    #[serde(default = "sep")]
    pub pole: String,
    pub end_x: i64,
    #[serde(default)]
    pub lanes: Vec<Lane>,
    #[serde(default)]
    pub taps: Vec<TapRec>,
    #[serde(default)]
    pub feeds: Vec<FeedRec>,
    #[serde(default)]
    pub modules: Vec<ModuleRec>,
    #[serde(default)]
    pub detached: Vec<ModuleRec>,
    #[serde(default)]
    pub routes: Vec<RouteRec>,
    #[serde(default)]
    pub poles: Vec<Entity>,
    #[serde(default)]
    pub crossings: Vec<CrossRec>,
    #[serde(default)]
    pub reserved: Vec<(i64, i64)>,
    #[serde(default)]
    pub gaps: Vec<(i64, i64)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lane_gaps: BTreeMap<i64, Vec<(i64, i64)>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lane_detours: BTreeMap<i64, Vec<LaneDetour>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lane_caps: BTreeMap<i64, i64>,
    #[serde(default)]
    pub tier_map: indexmap::IndexMap<String, String>,
    #[serde(default)]
    pub trim_shared: bool,
    #[serde(default = "t_true")]
    pub meter_out: bool,
    #[serde(default = "csg")]
    pub cross_stub_groups: i64,
    #[serde(default)]
    pub aquilo_heat: bool,
}

impl BusState {
    pub fn new(x0: i64, b: i64) -> BusState {
        BusState {
            version: 1,
            x0,
            b,
            corridor: 6,
            slot_gap: 4,
            belt: tb(),
            pole: sep(),
            end_x: x0 + 1,
            lanes: vec![],
            taps: vec![],
            feeds: vec![],
            modules: vec![],
            detached: vec![],
            routes: vec![],
            poles: vec![],
            crossings: vec![],
            reserved: vec![],
            gaps: vec![],
            lane_gaps: BTreeMap::new(),
            lane_detours: BTreeMap::new(),
            lane_caps: BTreeMap::new(),
            tier_map: Default::default(),
            trim_shared: false,
            meter_out: true,
            cross_stub_groups: CROSS_STUB_GROUPS,
            aquilo_heat: false,
        }
    }
    pub fn belt_now(&self) -> String {
        self.tier_map.get(&self.belt).cloned().unwrap_or_else(|| self.belt.clone())
    }
    pub fn geom(&self) -> BusGeom {
        BusGeom { x0: self.x0, b: self.b, corridor: self.corridor, belt: self.belt.clone() }
    }
    /// item 的第一条公用车道（返回下标）。
    pub fn lane_of(&self, item: &str) -> Option<usize> {
        self.lanes.iter().position(|ln| ln.item == item && !ln.has_key())
    }
    pub fn lanes_of(&self, item: &str, key: Option<&str>) -> Vec<usize> {
        self.lanes
            .iter()
            .enumerate()
            .filter(|(_, ln)| ln.item == item && ln.key.as_deref().filter(|k| !k.is_empty()) == key.filter(|k| !k.is_empty()))
            .map(|(i, _)| i)
            .collect()
    }
    /// 规划器记的车道引用：{"lane": 编号} 或 {"module": 开出这条车道的产线编号}。
    pub fn lane_by_ref(&self, rf: Option<&Json>, item: &str) -> Option<usize> {
        let rf = rf.filter(|r| crate::core::utils::truthy(r))?;
        if let Some(l) = rf.key("lane") {
            let li = crate::core::utils::as_i64(l);
            return self.lanes.iter().position(|ln| Some(ln.index) == li && ln.item == item && !ln.has_key());
        }
        let mid = rf.key("module").map(crate::core::utils::as_str_lossy);
        self.lanes.iter().position(|ln| {
            ln.item == item && !ln.has_key() && self.feeds.iter().any(|f| f.lane == ln.index && Some(&f.module) == mid.as_ref() && f.c == ln.fc)
        })
    }
    pub fn trimmed(&self, ln: &Lane) -> bool {
        ln.has_key() || (self.trim_shared && !ln.to_end)
    }
    pub fn key_end(&self, ln: &Lane) -> i64 {
        let active = std::iter::once(ln.fc)
            .chain(self.taps.iter().filter(|t| t.lane == ln.index).map(|t| t.x))
            .chain(self.feeds.iter().filter(|f| f.lane == ln.index).map(|f| f.c))
            .max()
            .unwrap();
        if !self.trimmed(ln) {
            return match self.lane_caps.get(&ln.index) {
                Some(&cap) => self.end_x.min(cap).max(active),
                None => self.end_x,
            };
        }
        active
    }
    pub fn merged(&self, ln: &Lane) -> f64 {
        self.feeds.iter().filter(|f| f.lane == ln.index && f.c != ln.fc).map(|f| f.rate).sum()
    }
    pub fn south_load(&self, ln: &Lane) -> f64 {
        let m = self.merged(ln);
        (ln.supply - m).max(0.0) / 2.0 + m
    }
    pub fn module(&self, mid: &str) -> Option<&ModuleRec> {
        self.modules.iter().chain(self.detached.iter()).find(|m| m.id == mid)
    }
    pub fn module_mut(&mut self, mid: &str) -> Option<&mut ModuleRec> {
        self.modules.iter_mut().chain(self.detached.iter_mut()).find(|m| m.id == mid)
    }
    pub fn lane_idx(&self, index: i64) -> Option<usize> {
        self.lanes.iter().position(|l| l.index == index)
    }
    /// Bus rows in use: one past the highest lane number. Equal to the lane count unless
    /// a demolished module's lane left its row empty.
    pub fn rows(&self) -> i64 {
        self.lanes.iter().map(|l| l.index + 1).max().unwrap_or(0)
    }
    /// Number for a new lane: the lowest free row, so a rebuilt module gets back the row
    /// its demolished predecessor used.
    pub fn next_lane_index(&self) -> i64 {
        self.next_lane_index_avoiding(&HashSet::new())
    }
    /// Number for a new lane, skipping both occupied rows and explicitly blocked row indices
    /// (for example rows occupied by a horizontal non-bus transport corridor).
    pub fn next_lane_index_avoiding(&self, avoid_lanes: &HashSet<i64>) -> i64 {
        (0i64..)
            .find(|i| {
                (!self.aquilo_heat || i.rem_euclid(4) == 0)
                    && !avoid_lanes.contains(i)
                    && !self.lanes.iter().any(|l| l.index == *i)
            })
            .unwrap()
    }
}

#[derive(Debug, Clone, Default)]
pub struct BusReport {
    pub collisions: Vec<(Tile, String, String)>,
    pub issues: Vec<Issue>,
    pub power: PowerReport,
    pub lane_items: indexmap::IndexMap<String, Vec<String>>,
    pub warnings: Vec<String>,
}

impl BusReport {
    pub fn ok(&self) -> bool {
        self.collisions.is_empty() && self.issues.is_empty() && self.power.ok()
    }
    pub fn fmt_collisions(&self, n: usize) -> String {
        let v: Vec<String> = self.collisions.iter().take(n).map(|(t, a, b)| format!("(({}, {}), '{}', '{}')", t.0, t.1, a, b)).collect();
        format!("[{}]", v.join(", "))
    }
    pub fn fmt_issues(&self, n: usize) -> String {
        let v: Vec<String> = self.issues.iter().take(n).map(|i| format!("'{}'", i.detail)).collect();
        format!("[{}]", v.join(", "))
    }
    pub fn fmt_unpowered(&self, n: usize) -> String {
        let v: Vec<String> = self.power.unpowered.iter().take(n).map(|t| format!("({}, {})", t.0, t.1)).collect();
        format!("[{}]", v.join(", "))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Diff {
    pub add: Vec<Entity>,
    pub remove: Vec<Entity>,
}

#[derive(Debug, Clone)]
pub struct RemoveResult {
    pub module: ModuleRec,
    pub diff: Diff,
    pub report: BusReport,
    pub taps: Vec<TapRec>,
    pub feeds: Vec<FeedRec>,
    pub dropped_lanes: Vec<Lane>,
}

#[derive(Debug, Clone)]
pub struct ReplaceResult {
    pub old: ModuleRec,
    pub module: ModuleRec,
    pub diff: Diff,
    pub report: BusReport,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct AddResult {
    pub module: ModuleRec,
    pub diff: Diff,
    pub report: BusReport,
    pub taps: Vec<TapRec>,
    pub feeds: Vec<FeedRec>,
    pub new_lanes: Vec<Lane>,
    pub warnings: Vec<String>,
}

type EKey = (String, i64, i64, i64, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>);

fn ekey(e: &Entity) -> EKey {
    (e.name.clone(), e.x, e.y, e.d, e.ug.clone(), e.recipe.clone(), e.in_prio.clone(), e.out_prio.clone(), e.filter.clone())
}

pub fn layout_diff(before: &Layout, after: &Layout) -> Diff {
    let mut old: indexmap::IndexMap<EKey, &Entity> = indexmap::IndexMap::new();
    for e in &before.entities {
        old.insert(ekey(e), e);
    }
    let mut new: indexmap::IndexMap<EKey, &Entity> = indexmap::IndexMap::new();
    for e in &after.entities {
        new.insert(ekey(e), e);
    }
    Diff {
        add: new.iter().filter(|(k, _)| !old.contains_key(*k)).map(|(_, e)| (*e).clone()).collect(),
        remove: old.iter().filter(|(k, _)| !new.contains_key(*k)).map(|(_, e)| (*e).clone()).collect(),
    }
}

/// 老存档迁移：电路条件格还是模块内坐标的，平移到世界坐标。
pub fn fix_module_gates(st: &mut BusState) -> Vec<(String, Tile)> {
    let mut fixed = Vec::new();
    for m in st.modules.iter_mut().chain(st.detached.iter_mut()) {
        let src: HashSet<Tile> = m.entities.iter().filter(|e| e.name == "storage-tank" || is_belt(&e.name)).flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        let (mx, my) = (m.x, m.y);
        for e in m.entities.iter_mut() {
            if let Some((gx, gy, item, n)) = e.gate.clone() {
                if !src.contains(&(gx, gy)) && src.contains(&(gx + mx, gy + my)) {
                    e.gate = Some((gx + mx, gy + my, item, n));
                    fixed.push((m.id.clone(), e.tile()));
                }
            }
        }
    }
    fixed
}

/// 把布局平移到左上角 (0, 0)（端口也算进包围盒）。
pub fn normalize(lay: &Layout) -> Layout {
    let (mut x0, mut y0, _, _) = lay.bbox();
    for p in &lay.ports {
        x0 = x0.min(p.x);
        y0 = y0.min(p.y);
    }
    if (x0, y0) != (0, 0) {
        lay.moved(-x0, -y0)
    } else {
        lay.clone()
    }
}

fn dist(a: Tile, b: Tile) -> f64 {
    (((a.0 - b.0) * (a.0 - b.0) + (a.1 - b.1) * (a.1 - b.1)) as f64).sqrt()
}

fn info_f64(info: &Map, k: &str) -> f64 {
    info.get(k).filter(|v| crate::core::utils::truthy(v)).and_then(crate::core::utils::as_f64).unwrap_or(0.0)
}

pub struct BusManager {
    pub state: BusState,
    pub data: Arc<GameData>,
}

impl BusManager {
    pub fn new(state: BusState, data: Arc<GameData>) -> Self {
        BusManager { state, data }
    }

    pub fn create(x0: i64, b: i64, items: &[String], belt: &str, corridor: i64, slot_gap: i64, pole: &str, supply: &indexmap::IndexMap<String, f64>, data: Arc<GameData>, trim_shared: bool) -> Result<BusManager> {
        if corridor < 4 {
            return Err(Error::Value("走廊至少 4 行（3 行可布线）".into()));
        }
        let mut st = BusState::new(x0, b);
        st.corridor = corridor;
        st.slot_gap = slot_gap;
        st.belt = belt.into();
        st.pole = pole.into();
        st.trim_shared = trim_shared;
        for (i, it) in items.iter().enumerate() {
            st.lanes.push(Lane { index: i as i64, item: it.clone(), fc: x0, from_west: true, supply: supply.get(it).copied().unwrap_or(0.0), demand: 0.0, key: None, to_end: false, quota: false });
        }
        Ok(BusManager::new(st, data))
    }

    pub fn from_value(v: &Json, data: Arc<GameData>) -> Result<BusManager> {
        let mut st: BusState = serde_json::from_value(v.clone()).map_err(|e| Error::Value(format!("总线状态解析失败：{}", e)))?;
        fix_module_gates(&mut st);
        Ok(BusManager::new(st, data))
    }

    pub fn from_json(raw: &str, data: Arc<GameData>) -> Result<BusManager> {
        let v: Json = serde_json::from_str(raw)?;
        Self::from_value(&v, data)
    }

    pub fn to_value(&self) -> Json {
        serde_json::to_value(&self.state).unwrap_or(Value::Null)
    }

    pub fn to_json(&self) -> String {
        dumps_indent(&self.to_value(), 1)
    }

    fn lane_geom(&self, g: &BusGeom, item: &str) -> BusGeom {
        let mut lg = g.clone();
        // Perishable science packs (agricultural-science-pack) lose ~38% freshness traversing
        // 2,500-tile yellow Nauvis buses; upgrade that single lane + feed/tap to red belt.
        if item == "agricultural-science-pack"
            && lg.belt == "transport-belt"
            && self.data.belts.contains_key("fast-transport-belt")
        {
            lg.belt = "fast-transport-belt".into();
        }
        lg
    }

    fn end_x_of(st: &BusState) -> i64 {
        let mut end = st.end_x;
        for t in &st.taps {
            end = end.max(t.x + 2);
        }
        for f in &st.feeds {
            end = end.max(f.c + 2);
        }
        for cr in &st.crossings {
            end = end.max(cr.col + 1);
        }
        end
    }

    fn structures(&self, st: &BusState) -> Result<Vec<Structure>> {
        self.structures_window(st, None)
    }

    fn structures_window(&self, st: &BusState, col_win: Option<(i64, i64)>) -> Result<Vec<Structure>> {
        let g = st.geom();
        let north_groups: HashMap<&str, i64> = st
            .detached
            .iter()
            .filter_map(|m| {
                m.info
                    .get("north_tap_groups")
                    .and_then(Json::as_i64)
                    .map(|grp| (m.id.as_str(), grp))
            })
            .collect();
        let mut out = Vec::new();
        let has_bio_bus = st.modules.iter().any(|m| {
            matches!(m.kind.as_str(), "sa_biochamber" | "sa_bacteria_ore")
        });
        let mut max_tap_x: HashMap<i64, i64> = HashMap::with_capacity(st.lanes.len());
        let mut lane_tap_xs: HashMap<i64, Vec<i64>> = HashMap::with_capacity(st.lanes.len());
        for t in &st.taps {
            max_tap_x
                .entry(t.lane)
                .and_modify(|mx| *mx = (*mx).max(t.x))
                .or_insert(t.x);
            lane_tap_xs.entry(t.lane).or_default().push(t.x);
        }
        let mut lane_feed_xs: HashMap<i64, Vec<i64>> = HashMap::with_capacity(st.lanes.len());
        for f in &st.feeds {
            lane_feed_xs.entry(f.lane).or_default().push(f.c);
        }
        let lane_items: HashMap<i64, &str> = st.lanes.iter().map(|ln| (ln.index, ln.item.as_str())).collect();
        let mod_recipes: HashMap<&str, &str> = st
            .modules
            .iter()
            .filter_map(|m| {
                m.info
                    .get("recipe")
                    .and_then(Json::as_str)
                    .map(|r| (m.id.as_str(), r))
            })
            .collect();
        let in_win = |col: i64| match col_win {
            Some((c0, c1)) => col + 2 >= c0 && col <= c1 + 2,
            None => true,
        };
        for t in &st.taps {
            if !in_win(t.x) {
                continue;
            }
            let lane_item = lane_items.get(&t.lane).copied().unwrap_or("");
            let lg = self.lane_geom(&g, lane_item);
            let has_east_tap = max_tap_x.get(&t.lane).is_some_and(|&mx| mx > t.x);
            if let Some(&groups) = north_groups.get(t.module.as_str()) {
                let mut structure = north_tap_structure(&lg, &self.data, t.lane, t.x, groups)?;
                if has_east_tap {
                    structure.entities[0].out_prio = Some("right".into());
                } else if t.share_output {
                    structure.entities[0].out_prio = None;
                }
                out.push(structure);
                continue;
            }
            let mut structure = tap_structure(&lg, &self.data, t.lane, t.x)?;
            let mod_recipe = mod_recipes.get(t.module.as_str()).copied().unwrap_or("");
            // Keep right-output tap priority for Gleba raw fruit processors, bioflux (mash/jelly),
            // and pentapod-egg (nutrients, capped at 2 machines <= 480/m so >= 350/m always overflows
            // east to downstream rocket-part fuel), while keeping downstream taps 50/50 balanced.
            let keep_prio = matches!(lane_item, "yumako" | "jellynut")
                || (mod_recipe == "bioflux" && matches!(lane_item, "yumako-mash" | "jelly"))
                || (mod_recipe == "pentapod-egg" && lane_item == "nutrients");
            let next_feed_x = lane_feed_xs
                .get(&t.lane)
                .and_then(|fs| fs.iter().copied().filter(|&fc| fc > t.x).min())
                .unwrap_or(i64::MAX);
            let has_segment_east_tap = lane_tap_xs
                .get(&t.lane)
                .is_some_and(|xs| xs.iter().any(|&ox| ox > t.x && ox < next_feed_x));
            if t.share_output || (has_bio_bus && has_segment_east_tap && !keep_prio) {
                structure.entities[0].out_prio = None;
            }
            out.push(structure);
        }
        for f in &st.feeds {
            if !in_win(f.c) {
                continue;
            }
            let lg = self.lane_geom(&g, lane_items.get(&f.lane).copied().unwrap_or(""));
            out.push(feed_structure(&lg, &self.data, f.lane, f.c)?);
        }
        Ok(out)
    }

    fn end(&self, st: &BusState, structs: &[Structure]) -> i64 {
        let mut end = Self::end_x_of(st);
        for s in structs {
            end = end.max(s.col + 2);
        }
        end
    }

    /// 车道 + 取料口 + 汇入口。几何不成立时返回 BusGeometryError。
    pub fn bus_entities(&self, st: &BusState, full: bool) -> Result<Vec<Entity>> {
        self.bus_entities_window(st, full, None)
    }

    /// Like `bus_entities`, validates every lane's windows/splitters/side-feeds/detours,
    /// while emitting `Entity` structs only within `x_win` when provided.
    fn bus_entities_window(&self, st: &BusState, full: bool, x_win: Option<(i64, i64)>) -> Result<Vec<Entity>> {
        self.bus_entities_window_ex(st, full, x_win, true)
    }

    fn bus_entities_window_ex(
        &self,
        st: &BusState,
        full: bool,
        x_win: Option<(i64, i64)>,
        emit: bool,
    ) -> Result<Vec<Entity>> {
        let g = st.geom();
        let d = &self.data;
        let col_win = x_win.and_then(|(wx0, wx1)| (wx0 <= wx1).then_some((wx0 - 16, wx1 + 16)));
        let structs = self.structures_window(st, col_win)?;
        let end = if col_win.is_some() { Self::end_x_of(st) } else { self.end(st, &structs) };
        let north_mods: HashSet<&str> = st
            .detached
            .iter()
            .filter(|m| m.info.get("north_tap_groups").and_then(Json::as_i64).is_some())
            .map(|m| m.id.as_str())
            .collect();
        let mut wins: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
        let mut taps_by_lane: HashMap<i64, Vec<i64>> = HashMap::new();
        for t in &st.taps {
            let (gi, j) = (t.lane.div_euclid(GROUP), t.lane.rem_euclid(GROUP));
            if north_mods.contains(t.module.as_str()) {
                let col = t.x + 1;
                for jj in (j + 1)..GROUP {
                    let a = if jj == j + 1 { t.x } else { col };
                    wins.entry(gi * GROUP + jj).or_default().push((a, col));
                }
            } else {
                for jj in 0..j {
                    wins.entry(gi * GROUP + jj).or_default().push((t.x, t.x + 1));
                }
            }
            if let Some((c0, c1)) = col_win {
                if t.x < c0 || t.x > c1 {
                    continue;
                }
            }
            taps_by_lane.entry(t.lane).or_default().push(t.x);
        }
        let mut feeds_by_lane: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut side_feeds_by_lane: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut fc_feeds: HashSet<(i64, i64)> = HashSet::new();
        for f in &st.feeds {
            fc_feeds.insert((f.lane, f.c));
            feeds_by_lane.entry(f.lane).or_default().push(f.c);
            let (gi, j) = (f.lane.div_euclid(GROUP), f.lane.rem_euclid(GROUP));
            for jj in 0..j {
                wins.entry(gi * GROUP + jj).or_default().push((f.c, f.c));
            }
            if let Some((c0, c1)) = col_win {
                if f.c < c0 || f.c > c1 {
                    continue;
                }
            }
            side_feeds_by_lane.entry(f.lane).or_default().push(f.c);
        }
        for cr in &st.crossings {
            if let Some((c0, c1)) = col_win {
                if cr.col < c0 || cr.col > c1 {
                    continue;
                }
            }
            for ln in &st.lanes {
                if ln.index.div_euclid(GROUP) >= cr.groups && ln.fc <= cr.col {
                    wins.entry(ln.index).or_default().push((cr.col, cr.col));
                }
            }
        }
        let lane_x_win = if emit { x_win } else { Some((1, 0)) };
        let mut ents = Vec::new();
        for ln in &st.lanes {
            let spl: &[i64] = taps_by_lane.get(&ln.index).map(Vec::as_slice).unwrap_or(&[]);
            if !ln.from_west && !fc_feeds.contains(&(ln.index, ln.fc)) {
                return Err(geom_err(format!("车道 {} 没有起点汇入口", ln.index)));
            }
            let lane_feeds = feeds_by_lane.get(&ln.index).map(Vec::as_slice).unwrap_or(&[]);
            let mut lend = end;
            let mut lwins: Vec<(i64, i64)> = wins.get(&ln.index).cloned().unwrap_or_default();
            let own_gaps = st.lane_gaps.get(&ln.index).into_iter().flatten();
            lwins.extend(st.gaps.iter().chain(own_gaps).copied().filter(|(a, b)| {
                if ln.fc >= a - 1 || b + 1 > end {
                    return false;
                }
                if let Some((c0, c1)) = col_win {
                    if *b < c0 || *a > c1 {
                        return false;
                    }
                }
                true
            }));
            if ln.has_key()
                || (st.trimmed(ln) && !full)
                || (st.lane_caps.contains_key(&ln.index) && !full)
            {
                lend = st.key_end(ln);
                let mut keep = Vec::new();
                let mut sorted = lwins.clone();
                sorted.sort();
                for (a, b) in sorted {
                    if b >= ln.fc && a <= lend {
                        keep.push((a, b));
                        lend = lend.max(b + 1);
                    }
                }
                lwins = keep;
            }
            if st.aquilo_heat {
                // On Aquilo, open aligned 1-tile underground crossing gates at x % 24 == 0
                // along bus lanes (matching PipeRouter and belt_link gates) so heat-pipes can
                // traverse north-south through east-west bus belts without detouring 100+ tiles.
                let feed_cols: HashSet<i64> = lane_feeds.iter().copied().collect();
                let lo = if ln.from_west { ln.fc + 1 } else { ln.fc + 2 };
                let gx_lo = col_win.map(|(c0, _)| lo.max(c0)).unwrap_or(lo);
                let gx_hi = col_win.map(|(_, c1)| lend.min(c1)).unwrap_or(lend);
                let mut gx = (gx_lo + 23).div_euclid(24) * 24;
                while gx + 1 <= gx_hi {
                    let clear = !spl.iter().any(|&sx| (sx - gx).abs() <= 2)
                        && !feed_cols.iter().any(|&fx| (fx - gx).abs() <= 2)
                        && !lwins.iter().any(|&(a, b)| gx + 2 >= a && gx - 2 <= b);
                    if clear {
                        lwins.push((gx, gx));
                    }
                    gx += 24;
                }
            }
            let side_feeds: Vec<i64> = side_feeds_by_lane
                .get(&ln.index)
                .map(|cols| cols.iter().copied().filter(|&c| c != ln.fc).collect())
                .unwrap_or_default();
            let active_detours: Vec<&LaneDetour> = st
                .lane_detours
                .get(&ln.index)
                .into_iter()
                .flatten()
                .filter(|dt| dt.x0 >= ln.fc && dt.x1 <= lend && dt.x0 + 1 < dt.x1)
                .collect();
            let detour_skips: Vec<(i64, i64)> = active_detours
                .iter()
                .map(|dt| (dt.x0 + 1, dt.x1 - 1))
                .collect();
            let lg = self.lane_geom(&g, &ln.item);
            let lane_ents = lane_entities_window(
                &lg,
                d,
                ln.index,
                ln.fc,
                lend,
                &lwins,
                spl,
                &side_feeds,
                &detour_skips,
                ln.from_west,
                lane_x_win,
            )?;
            ents.extend(lane_ents);
            if emit {
                for dt in active_detours {
                    for e in &dt.entities {
                        let in_win = match x_win {
                            Some((lo, hi)) => e.x + e.w > lo - 12 && e.x <= hi + 12,
                            None => true,
                        };
                        if in_win {
                            ents.push(e.clone());
                        }
                    }
                }
            }
        }
        if emit {
            for s in structs {
                if let Some((wx0, wx1)) = x_win {
                    if wx0 > wx1 || s.col < wx0 - 4 || s.col > wx1 + 4 {
                        continue;
                    }
                }
                ents.extend(s.entities);
            }
        }
        Ok(ents)
    }

    pub(crate) fn full_layout_window(&self, st: &BusState, full: bool, x_lo: i64, x_hi: i64) -> Result<Layout> {
        let mut lay = Layout { name: "base".into(), ..Default::default() };
        lay.entities = self.bus_entities_window(st, full, Some((x_lo, x_hi)))?;
        let pad_lo = x_lo - 12;
        let pad_hi = x_hi + 12;
        let overlaps = |e: &Entity| e.x + e.w > pad_lo && e.x <= pad_hi;
        for m in st.modules.iter().chain(st.detached.iter()) {
            if m.x + m.width > pad_lo && m.x <= pad_hi {
                lay.entities.extend(m.entities.iter().filter(|e| overlaps(e)).cloned());
            }
        }
        for r in &st.routes {
            lay.entities.extend(r.entities.iter().filter(|e| overlaps(e)).cloned());
        }
        lay.entities.extend(st.poles.iter().filter(|e| overlaps(e)).cloned());
        for cr in &st.crossings {
            if cr.col >= pad_lo && cr.col <= pad_hi {
                lay.entities.extend(cr.entities.iter().cloned());
            }
        }
        if !st.tier_map.is_empty() {
            for e in lay.entities.iter_mut() {
                if let Some(n) = st.tier_map.get(&e.name) {
                    e.name = n.clone();
                }
            }
        }
        Ok(lay)
    }

    fn full_layout_with_detached_gas_sink_spans(
        &self,
        st: &BusState,
        full: bool,
    ) -> Result<(Layout, Vec<(String, std::ops::Range<usize>)>)> {
        let mut lay = Layout { name: "base".into(), ..Default::default() };
        lay.entities = self.bus_entities(st, full)?;
        for m in &st.modules {
            lay.entities.extend(m.entities.iter().cloned());
        }
        let mut gas_sink_spans = Vec::new();
        for m in &st.detached {
            let start = lay.entities.len();
            lay.entities.extend(m.entities.iter().cloned());
            let end = lay.entities.len();
            if m.kind == "gas_sink" {
                gas_sink_spans.push((m.id.clone(), start..end));
            }
        }
        for r in &st.routes {
            lay.entities.extend(r.entities.iter().cloned());
        }
        lay.entities.extend(st.poles.iter().cloned());
        for cr in &st.crossings {
            lay.entities.extend(cr.entities.iter().cloned());
        }
        let g = st.geom();
        for ln in &st.lanes {
            if ln.from_west {
                lay.ports.push(Port {
                    kind: "in".into(),
                    items: vec![ln.item.clone()],
                    x: ln.fc,
                    y: g.lane_row(ln.index),
                    d: E,
                    rate: ln.supply,
                    name: format!("lane{}", ln.index),
                    split: Default::default(),
                    external: false,
                });
            }
        }
        for m in st.modules.iter().chain(st.detached.iter()) {
            for p in &m.ports {
                if m.external.contains(&p.name) {
                    let mut q = p.clone();
                    q.name = format!("{}:{}", m.id, p.name);
                    lay.ports.push(q);
                }
            }
        }
        if !st.tier_map.is_empty() {
            for e in lay.entities.iter_mut() {
                if let Some(n) = st.tier_map.get(&e.name) {
                    e.name = n.clone();
                }
            }
        }
        Ok((lay, gas_sink_spans))
    }

    pub fn full_layout_of(&self, st: &BusState, full: bool) -> Result<Layout> {
        Ok(self.full_layout_with_detached_gas_sink_spans(st, full)?.0)
    }

    pub fn full_layout(&self) -> Result<Layout> {
        self.full_layout_of(&self.state, false)
    }

    pub fn validate(&self, st: &BusState) -> BusReport {
        let mut rep = BusReport::default();
        let (lay, gas_sink_spans) = match self.full_layout_with_detached_gas_sink_spans(st, false) {
            Ok(res) => res,
            Err(e) if is_geom_err(&e) => {
                rep.issues.push(Issue::new("bus_geometry", None, e.to_string()));
                return rep;
            }
            Err(e) => {
                rep.issues.push(Issue::new("bus_geometry", None, e.to_string()));
                return rep;
            }
        };
        for (t, a, b) in lay.collisions() {
            rep.collisions.push((t, lay.entities[a].name.clone(), lay.entities[b].name.clone()));
        }
        let flow = simulate_flow(&lay, &self.data, None);
        rep.issues.extend(flow.issues.iter().cloned());
        let has_sa_only = lay.entities.iter().any(|e| is_sa_fluid_entity(&e.name) && !is_fluid_entity(&e.name));
        if has_sa_only {
            let fl: Vec<Entity> = lay.entities.iter().filter(|e| is_sa_fluid_entity(&e.name)).cloned().collect();
            rep.issues.extend(check_sa_fluids(&fl, &self.data, true).issues);
        } else if lay.entities.iter().any(|e| is_fluid_entity(&e.name)) {
            let fl: Vec<Entity> = lay.entities.iter().filter(|e| is_fluid_entity(&e.name)).cloned().collect();
            rep.issues.extend(check_fluids(&fl, &self.data, true).issues);
        }
        let in_gas_sink = |idx: usize| gas_sink_spans.iter().any(|(_, span)| span.contains(&idx));
        let pl = Layout {
            entities: lay
                .entities
                .iter()
                .enumerate()
                .filter(|(idx, e)| e.role != "robonet" && !in_gas_sink(*idx))
                .map(|(_, e)| e.clone())
                .collect(),
            ..Default::default()
        };
        rep.power = check_power(&pl, &self.data, &[]);
        for (mid, span) in &gas_sink_spans {
            let gl = Layout {
                entities: lay.entities[span.clone()]
                    .iter()
                    .filter(|e| e.role != "robonet")
                    .cloned()
                    .collect(),
                ..Default::default()
            };
            let gp = check_power(&gl, &self.data, &[]);
            rep.power.unpowered.extend(gp.unpowered);
            if gp.components > 1 {
                rep.issues.push(Issue::new(
                    "gas_sink_power",
                    None,
                    format!("余气发电模块 {} 内部电网分裂为 {} 个分量", mid, gp.components),
                ));
            }
        }
        let g = st.geom();
        let belt = st.belt_now();
        let cap = self.data.belts.get(&belt).map(|b| b.items_per_s).unwrap_or(15.0);
        for ln in &st.lanes {
            let y = g.lane_row(ln.index);
            let mut seen: std::collections::BTreeSet<String> = Default::default();
            for e in &lay.entities {
                if e.y == y && e.role == "bus-lane" {
                    if let Some(v) = flow.belt_items.get(&format!("{},{}", e.x, e.y)) {
                        seen.extend(v.iter().cloned());
                    }
                }
            }
            let extra: Vec<String> = seen.iter().filter(|s| **s != ln.item).cloned().collect();
            rep.lane_items.insert(format!("{}:{}", ln.index, ln.item), seen.iter().cloned().collect());
            if !extra.is_empty() {
                rep.issues.push(Issue::new("lane_polluted", Some((ln.fc, y)), format!("车道 {} 混入 {}", ln.index, crate::geometry::templates::fluids::py_str_list(&extra))));
            }
            if ln.supply != 0.0 && ln.demand > ln.supply + 1e-9 {
                rep.warnings.push(format!("车道 {}（{}）需求 {}/s 超过供给 {}/s", ln.index, ln.item, fmt_g(ln.demand, 6), fmt_g(ln.supply, 6)));
            }
            if ln.supply > cap + 1e-9 {
                rep.warnings.push(format!("车道 {}（{}）供给 {}/s 超过一条 {}（{}/s）", ln.index, ln.item, fmt_g(ln.supply, 6), belt, fmt_g(cap, 6)));
            } else if st.south_load(ln) > cap / 2.0 + 1e-9 {
                rep.warnings.push(format!(
                    "车道 {}（{}）侧挤进南侧的约 {}/s，超过半条 {}（{}/s），会堵汇入口",
                    ln.index,
                    ln.item,
                    fmt_g(st.south_load(ln), 3),
                    belt,
                    fmt_g(cap / 2.0, 6)
                ));
            }
        }
        rep
    }

    pub fn next_slot_x(&self, st: &BusState, width: i64) -> i64 {
        let mut x = if st.modules.is_empty() { st.x0 + 4 } else { st.modules.iter().map(|m| m.x + m.width).max().unwrap() + st.slot_gap };
        let mut res = st.reserved.clone();
        res.sort();
        let mut moved = true;
        while moved {
            moved = false;
            for (a, b) in &res {
                if x < b + st.slot_gap && a - st.slot_gap < x + width {
                    x = b + st.slot_gap;
                    moved = true;
                }
            }
        }
        x
    }

    /// Slot x positions between existing modules that leave room for a module `width`
    /// wide plus the usual gap on both sides, west to east. Reserved ranges are avoided.
    /// Slots east of the last module are not included; `next_slot_x` covers those.
    pub fn free_slots(&self, st: &BusState, width: i64) -> Vec<i64> {
        let mut spans: Vec<(i64, i64)> = st.modules.iter().map(|m| (m.x, m.x + m.width)).collect();
        spans.sort_unstable();
        let first = st.x0 + 4;
        let mut out = Vec::new();
        let mut start = first;
        for &(a, b) in &spans {
            let x = start;
            let fits = x + width + st.slot_gap <= a
                && !st.reserved.iter().any(|(r0, r1)| x < r1 + st.slot_gap && r0 - st.slot_gap < x + width);
            if fits {
                out.push(x);
            }
            start = start.max(b + st.slot_gap);
        }
        out
    }

    pub fn reserve(&mut self, a: i64, b: i64) -> Result<()> {
        if b <= a {
            return Err(Error::Value("保留区间为空".into()));
        }
        self.state.reserved.push((a, b));
        Ok(())
    }

    /// An imported lane for `item`: fed from outside at the bus head, so a district
    /// link can reach it. Only a lane that is already purely imported takes the extra
    /// supply; a lane a module here feeds gets nothing from outside, so raising its
    /// supply would only change the ledger.
    pub fn add_lane(&mut self, item: &str, supply: f64) -> Result<Lane> {
        let imported = self.state.lanes.iter().position(|ln| {
            ln.item == item && !ln.has_key() && ln.from_west
                && !self.state.feeds.iter().any(|f| f.lane == ln.index)
        });
        if let Some(i) = imported {
            self.state.lanes[i].supply += supply;
            return Ok(self.state.lanes[i].clone());
        }
        let mut st = self.state.clone();
        let lane = Lane { index: st.next_lane_index(), item: item.into(), fc: st.x0, from_west: true, supply, demand: 0.0, key: None, to_end: false, quota: false };
        st.lanes.push(lane.clone());
        let rep = self.validate(&st);
        if !rep.ok() {
            return Err(bus_err(format!("新增车道 {} 后校验不通过：{} {}", item, rep.fmt_issues(3), rep.fmt_collisions(3))));
        }
        self.state = st;
        Ok(lane)
    }

    pub fn add_module(&mut self, module: &Layout, module_id: Option<&str>, kind: &str, x: Option<i64>) -> Result<AddResult> {
        self.add_module_avoiding(module, module_id, kind, x, &HashSet::new())
    }

    pub fn add_module_avoiding(
        &mut self,
        module: &Layout,
        module_id: Option<&str>,
        kind: &str,
        x: Option<i64>,
        avoid_lanes: &HashSet<i64>,
    ) -> Result<AddResult> {
        self.add_module_avoiding_terrain(module, module_id, kind, x, avoid_lanes, &HashSet::new())
    }

    pub fn add_module_avoiding_terrain(
        &mut self,
        module: &Layout,
        module_id: Option<&str>,
        kind: &str,
        x: Option<i64>,
        avoid_lanes: &HashSet<i64>,
        blocked_tiles: &HashSet<Tile>,
    ) -> Result<AddResult> {
        let n_in = module.ports.iter().filter(|p| p.kind == "in").count();
        let mut first: Option<Error> = None;
        for order in 0..(if n_in >= 3 { 4 } else { 1 }) {
            match self.add_module_once(module, module_id, kind, x, order, avoid_lanes, blocked_tiles) {
                Ok(r) => return Ok(r),
                Err(e) => {
                    let stop = !e.to_string().contains("找不到可行的取料口");
                    if first.is_none() {
                        first = Some(e);
                    }
                    if stop {
                        break;
                    }
                }
            }
        }
        Err(first.unwrap())
    }

    fn in_order(ports: &[Port], order: usize) -> Vec<Port> {
        let mut ins: Vec<Port> = ports.iter().filter(|p| p.kind == "in").cloned().collect();
        if order == 0 || ins.is_empty() {
            return ins;
        }
        if order == 1 {
            let mid = ins.iter().map(|p| p.x as f64).sum::<f64>() / ins.len() as f64;
            ins.sort_by(|a, b| ((a.x as f64 - mid).abs(), a.x).partial_cmp(&((b.x as f64 - mid).abs(), b.x)).unwrap());
            return ins;
        }
        if order == 3 {
            // 稳定降序：相等键保持原序
            ins.sort_by(|a, b| b.x.cmp(&a.x));
        } else {
            ins.sort_by_key(|p| p.x);
        }
        ins
    }

    #[allow(clippy::too_many_arguments)]
    fn add_module_once(
        &mut self,
        module: &Layout,
        module_id: Option<&str>,
        kind: &str,
        x: Option<i64>,
        order: usize,
        avoid_lanes: &HashSet<i64>,
        blocked_tiles: &HashSet<Tile>,
    ) -> Result<AddResult> {
        let mut st = self.state.clone();
        let mut m0 = normalize(module);
        let (mut w, mut h) = m0.size();
        for p in &m0.ports {
            w = w.max(p.x + 1);
        }
        let mut sx = x.unwrap_or_else(|| self.next_slot_x(&st, w));
        let sy = st.geom().slot_y();
        if let Some(pi) = m0.entities.iter().position(|e| e.name == "cargo-landing-pad") {
            let pe = m0.entities[pi].clone();
            if (sx + pe.x).rem_euclid(2) != 0 {
                sx += 1;
            }
            let mut target_y = pe.y.max(2);
            if (sy + target_y).rem_euclid(2) != 0 {
                target_y += 1;
            }
            if target_y != pe.y {
                m0.entities[pi].y = target_y;
                h = h.max(target_y + pe.h);
            }
        }
        let placed = m0.moved(sx, sy);
        let mid = module_id.map(|s| s.to_string()).unwrap_or_else(|| format!("m{}", st.modules.len() + 1));
        if st.modules.iter().any(|m| m.id == mid) {
            return Err(bus_err(format!("产线编号 {} 已存在", mid)));
        }
        let mut info = m0.info.clone();
        info.shift_remove("spec");
        let mkind = if !kind.is_empty() { kind.to_string() } else { m0.info.get("kind").map(crate::core::utils::as_str_lossy).unwrap_or_default() };
        let rec = ModuleRec {
            id: mid.clone(),
            name: m0.name.clone(),
            kind: mkind.clone(),
            x: sx,
            y: sy,
            width: w,
            height: h,
            entities: placed.entities.clone(),
            ports: placed.ports.clone(),
            external: vec![],
            warnings: m0.warnings.clone(),
            info,
        };
        st.modules.push(rec);
        let ri = st.modules.len() - 1;
        let lanes_before = st.lanes.len();
        let (taps0, feeds0) = (st.taps.len(), st.feeds.len());
        let mut warnings: Vec<String> = Vec::new();
        let pending: Vec<Tile> = placed.ports.iter().map(|p| p.outside()).collect();
        let cap = self.lane_cap(&st);
        let minfo = &m0.info;
        let tap_keys: Map = minfo.get("tap_keys").and_then(|v| v.as_object().cloned()).unwrap_or_default();
        let tap_from: Map = minfo.get("tap_from").and_then(|v| v.as_object().cloned()).unwrap_or_default();
        let lane_key = minfo.get("lane_key").filter(|v| crate::core::utils::truthy(v)).map(crate::core::utils::as_str_lossy);
        let out_item = m0.ports.iter().find(|p| p.kind == "out" && p.items.len() == 1).map(|p| p.items[0].clone()).unwrap_or_default();
        let feed_to = st.lane_by_ref(minfo.get("feed_to"), &out_item).map(|i| st.lanes[i].index);
        let info_kind = minfo.get("kind").map(crate::core::utils::as_str_lossy).unwrap_or_default();
        let eff_kind = if !kind.is_empty() { kind.to_string() } else { info_kind.clone() };
        let has_quota = minfo.get("quota").map(|v| !v.is_null()).unwrap_or(false);
        let tap_span = if blocked_tiles.is_empty() { SEARCH_SPAN } else { SEARCH_SPAN + 8 };
        let ordered_inputs = Self::in_order(&placed.ports, order);
        // Fast O(lanes) reachability pre-check: reject candidate columns upstream of any required
        // input lane's first column BEFORE routing earlier ports (prevents multi-minute A* waste
        // when placing 10-pack lab_chains across long buses).
        for p in &ordered_inputs {
            if p.items.len() != 1 || p.external {
                continue;
            }
            let key = tap_keys.get(&p.items[0]).map(crate::core::utils::as_str_lossy);
            let mut candidates = st.lanes_of(&p.items[0], key.as_deref());
            if key.is_none() && minfo.get("protect_quota_inputs") == Some(&Value::Bool(true)) {
                candidates.retain(|i| !st.lanes[*i].quota);
            }
            if candidates.is_empty() {
                continue;
            }
            let pref = st.lane_by_ref(tap_from.get(&p.items[0]), &p.items[0]);
            if !(pref.map(|i| st.lanes[i].quota).unwrap_or(false)) && eff_kind != "depot" {
                let nq: Vec<usize> = candidates.iter().copied().filter(|i| !st.lanes[*i].quota).collect();
                if !nq.is_empty() {
                    candidates = nq;
                }
            }
            if !avoid_lanes.is_empty() {
                let allowed: Vec<usize> = candidates
                    .iter()
                    .copied()
                    .filter(|i| !avoid_lanes.contains(&st.lanes[*i].index))
                    .collect();
                if !allowed.is_empty() {
                    candidates = allowed;
                }
            }
            let reachable = candidates.iter().any(|&li| {
                let ln = &st.lanes[li];
                let lo = if ln.from_west { ln.fc + 1 } else { ln.fc + 2 };
                lo <= p.x - 1 + tap_span
            });
            if !reachable {
                return Err(bus_err(format!(
                    "产线 {} 的输入口 {}（{}）在第 {} 列附近找不到可行的取料口和路线",
                    mid, p.name, p.items[0], p.x
                )));
            }
        }
        for p in ordered_inputs {
            let mut lanes: Vec<usize> = if p.items.len() == 1 && !p.external {
                let key = tap_keys.get(&p.items[0]).map(crate::core::utils::as_str_lossy);
                let mut candidates = st.lanes_of(&p.items[0], key.as_deref());
                if key.is_none() && minfo.get("protect_quota_inputs") == Some(&Value::Bool(true)) {
                    candidates.retain(|i| !st.lanes[*i].quota);
                }
                if key.is_some() && candidates.is_empty()
                    && minfo.get("protect_quota_inputs") == Some(&Value::Bool(true))
                {
                    return Err(bus_err(format!("输入口 {} 找不到计划指定的专用车道", p.name)));
                }
                candidates
            } else {
                vec![]
            };
            if lanes.is_empty() {
                st.modules[ri].external.push(p.name.clone());
                let o = p.outside();
                warnings.push(format!("输入口 {}（{}）总线上没有，需外部供料，位置 ({}, {})", p.name, p.items.join("+"), o.0, o.1));
                continue;
            }
            if p.rate > cap + 1e-9 {
                warnings.push(format!("输入口 {}（{}）要 {}/s，超过一条 {}（{}/s）", p.name, p.items[0], fmt_g(p.rate, 6), st.belt_now(), fmt_g(cap, 6)));
            }
            let pref = st.lane_by_ref(tap_from.get(&p.items[0]), &p.items[0]);
            if !(pref.map(|i| st.lanes[i].quota).unwrap_or(false)) && eff_kind != "depot" {
                let nq: Vec<usize> = lanes.iter().copied().filter(|i| !st.lanes[*i].quota).collect();
                if !nq.is_empty() {
                    lanes = nq;
                }
            }
            let reserved: Vec<Tile> = pending.iter().copied().filter(|t| *t != p.outside()).collect();
            let share_inputs = has_quota || minfo.get("share_inputs").map(crate::core::utils::truthy).unwrap_or(false);
            let li = self.connect_tap_any(&mut st, ri, &p, &lanes, &reserved, pref, share_inputs, avoid_lanes, blocked_tiles)?;
            let ln = &st.lanes[li];
            if ln.supply != 0.0 && ln.supply - ln.demand < p.rate - 1e-9 {
                warnings.push(format!(
                    "输入口 {} 接在车道 {}（{}），余量 {}/s 不够 {}/s",
                    p.name,
                    ln.index,
                    ln.item,
                    fmt_g((ln.supply - ln.demand).max(0.0), 6),
                    fmt_g(p.rate, 6)
                ));
            }
            st.lanes[li].demand += p.rate;
        }
        let bus_outs: Vec<Port> = placed.ports.iter().filter(|p| p.kind == "out" && !p.external && p.items.len() == 1).cloned().collect();
        let no_meter = minfo.get("no_meter").map(crate::core::utils::truthy).unwrap_or(false);
        let want_quota = has_quota && !no_meter && bus_outs.len() == 1;
        let to_end = minfo.get("to_end").map(crate::core::utils::truthy).unwrap_or(false);
        for p in &placed.ports {
            if p.kind != "out" {
                continue;
            }
            if p.external {
                st.modules[ri].external.push(p.name.clone());
                continue;
            }
            if p.items.len() != 1 {
                st.modules[ri].external.push(p.name.clone());
                warnings.push(format!("输出口 {} 有多种产物 {}，没有接入总线", p.name, crate::geometry::templates::fluids::py_str_list(&p.items)));
                continue;
            }
            let item_key = lane_key.clone().filter(|k| k.ends_with(&format!(":{}", p.items[0])));
            let item_feed = feed_to.and_then(|idx| st.lane_idx(idx)).filter(|i| st.lanes[*i].item == p.items[0]);
            let reserved: Vec<Tile> = pending.iter().copied().filter(|t| *t != p.outside()).collect();
            self.connect_feed(&mut st, ri, p, &reserved, item_key.as_deref(), item_feed, to_end, want_quota, avoid_lanes)?;
        }
        let mut quota_done: HashSet<String> = HashSet::new();
        if has_quota && !no_meter {
            if bus_outs.len() == 1 {
                let p = &bus_outs[0];
                let grant = minfo.get("quota").and_then(crate::core::utils::as_i64).unwrap_or(0);
                if let Some(w) = self.add_quota(&mut st, ri, p, grant)? {
                    warnings.push(w);
                    st.modules[ri].info.shift_remove("quota");
                } else {
                    quota_done.insert(p.name.clone());
                }
            } else {
                warnings.push(format!("{} 有 {} 个总线输出口，不支持单一定额放行，已跳过", mid, bus_outs.len()));
                st.modules[ri].info.shift_remove("quota");
            }
        }
        let has_mr = minfo.get("meter_rate").map(crate::core::utils::truthy).unwrap_or(false) || minfo.get("meter_rates").map(crate::core::utils::truthy).unwrap_or(false);
        if st.meter_out && quota_done.is_empty() && !no_meter && (to_end || has_mr) {
            if let Some(Value::Object(mrm)) = minfo.get("meter_rates") {
                for p in &bus_outs {
                    let r = mrm.get(&p.items[0]).filter(|v| crate::core::utils::truthy(v)).and_then(crate::core::utils::as_f64).unwrap_or(0.0);
                    if r > 0.0 {
                        if let Some(w) = self.add_meter(&mut st, ri, p, None, Some(r))? {
                            warnings.push(w);
                        }
                    }
                }
            } else if bus_outs.len() == 1 {
                if let Some(w) = self.add_meter(&mut st, ri, &bus_outs[0], None, None)? {
                    warnings.push(w);
                }
            } else if st.modules[ri].info.get("kind").and_then(|v| v.as_str()) != Some("sa_scrap_recycler") {
                let target = minfo.get("product").map(crate::core::utils::as_str_lossy);
                for p in &bus_outs {
                    if target.as_deref().map(|t| !t.is_empty() && t == p.items[0]).unwrap_or(false) {
                        if let Some(w) = self.add_meter(&mut st, ri, p, None, None)? {
                            warnings.push(w);
                        }
                    }
                }
            }
        }
        self.extend_spine(&mut st)?;
        let rep = self.validate(&st);
        if !rep.ok() {
            return Err(bus_err(format!(
                "加入 {} 后校验不通过：碰撞 {}，问题 {}，未供电 {}，电网分量 {}",
                mid,
                rep.fmt_collisions(3),
                rep.fmt_issues(5),
                rep.fmt_unpowered(5),
                rep.power.components
            )));
        }
        let before = self.full_layout()?;
        let after = self.full_layout_of(&st, false)?;
        let structs = self.structures(&st)?;
        st.end_x = self.end(&st, &structs);
        let diff = layout_diff(&before, &after);
        let rec = st.modules[ri].clone();
        let res = AddResult {
            module: rec.clone(),
            diff,
            taps: st.taps[taps0..].to_vec(),
            feeds: st.feeds[feeds0..].to_vec(),
            new_lanes: st.lanes[lanes_before..].to_vec(),
            warnings: warnings.into_iter().chain(rec.warnings.iter().cloned()).chain(rep.warnings.iter().cloned()).collect(),
            report: rep,
        };
        self.state = st;
        Ok(res)
    }

    /// 纯原版无损升级既有着陆台模块（如既有正式局已建好的 `p10:s63-landing`）：
    /// 在 8×8 `cargo-landing-pad` 北沿空位原地增补过滤卸货机械臂 + 北出传送带 + 必要电杆，
    /// 通过标准 `connect_feed` + `validate` 汇入主总线新车道；不拆除已有着陆台，不外扩模块宽深。
    /// 若该物品已有出口则幂等返回空 diff。
    pub fn add_landing_export(
        &mut self,
        module_id: &str,
        item: &str,
        rate: f64,
        inserter: &str,
        pole: &str,
    ) -> Result<AddResult> {
        use crate::geometry::templates::landing;

        let Some(ri) = self
            .state
            .modules
            .iter()
            .position(|m| m.id == module_id && m.kind == "landing")
        else {
            return Err(bus_err(format!("总线上找不到着陆台模块 {module_id}")));
        };
        if self.state.modules[ri]
            .ports
            .iter()
            .any(|p| p.kind == "out" && p.items.len() == 1 && p.items[0] == item)
        {
            let rep = self.validate(&self.state);
            return Ok(AddResult {
                module: self.state.modules[ri].clone(),
                diff: Diff::default(),
                taps: vec![],
                feeds: vec![],
                new_lanes: vec![],
                warnings: vec![],
                report: rep,
            });
        }
        let Some(pad) = self.state.modules[ri]
            .entities
            .iter()
            .find(|e| e.name == landing::PAD)
            .cloned()
        else {
            return Err(bus_err(format!("着陆台模块 {module_id} 缺少 cargo-landing-pad")));
        };
        let slot_y = self.state.geom().slot_y();
        if pad.y < slot_y + 2 {
            return Err(bus_err(format!(
                "着陆台 {module_id} 北侧不足 2 行空位（pad.y={}，slot_y={}），无法原位增补北出卸货臂",
                pad.y, slot_y
            )));
        }
        let belt_name = self.state.belt.clone();
        let pole_name = if self.data.poles.contains_key(pole) {
            pole.to_string()
        } else {
            self.state.pole.clone()
        };
        let ins_name = if self.data.inserter_of(inserter).is_some() {
            inserter.to_string()
        } else {
            "inserter".to_string()
        };
        let before = self.full_layout()?;
        let base_occ: HashSet<Tile> = before.occupancy().keys().copied().collect();
        let mut last_err: Option<Error> = None;

        for offset in landing::landing_export_column_offsets() {
            let cx = pad.x + offset;
            if cx < pad.x || cx >= pad.x + pad.w {
                continue;
            }
            let ins_tile = (cx, pad.y - 1);
            if base_occ.contains(&ins_tile)
                || (slot_y..=(pad.y - 2)).any(|y| base_occ.contains(&(cx, y)))
            {
                continue;
            }
            let mut st = self.state.clone();
            let mut added_ents: Vec<Entity> = Vec::new();
            let mut ins = make(&self.data, &ins_name, cx, pad.y - 1, S)?.role("out");
            ins.filter = Some(item.to_string());
            added_ents.push(ins);
            for y in (slot_y..=(pad.y - 2)).rev() {
                added_ents.push(make(&self.data, &belt_name, cx, y, N)?.role("out"));
            }
            if landing::is_perishable_export(item)
                && !st.modules[ri].entities.iter().any(|e| e.role == "spoilage")
            {
                let sp_ins = (pad.x - 1, pad.y + 3);
                let sp_chest = (pad.x - 2, pad.y + 3);
                if sp_ins.1 < pad.y + pad.h
                    && !base_occ.contains(&sp_ins)
                    && !base_occ.contains(&sp_chest)
                {
                    let mut sp = make(&self.data, &ins_name, sp_ins.0, sp_ins.1, E)?.role("spoilage");
                    sp.filter = Some(landing::SPOILAGE.into());
                    sp.spoil_priority = Some("spoiled-first".into());
                    added_ents.push(sp);
                    added_ents.push(make(&self.data, "steel-chest", sp_chest.0, sp_chest.1, N)?.role("spoilage"));
                }
            }
            st.modules[ri].entities.extend(added_ents.iter().cloned());

            let port_name = format!("out:{item}");
            let port = Port::new("out", &port_name, vec![item.to_string()], cx, slot_y, N, rate);
            st.modules[ri].ports.push(port.clone());

            let lanes_before = st.lanes.len();
            let feeds0 = st.feeds.len();
            if let Err(e) = self.connect_feed(&mut st, ri, &port, &[], None, None, false, false, &HashSet::new()) {
                last_err = Some(e);
                continue;
            }
            if let Err(e) = self.extend_spine(&mut st) {
                last_err = Some(e);
                continue;
            }

            // 若新增机械臂尚未被既有电杆供电，在着陆台北沿空闲电杆位补 1–2 根电杆并入主电网。
            let mut rep = self.validate(&st);
            if !rep.power.ok() {
                let mut cur_occ: HashSet<Tile> = match self.full_layout_of(&st, false) {
                    Ok(lay) => lay.occupancy().keys().copied().collect(),
                    Err(e) => {
                        last_err = Some(e);
                        continue;
                    }
                };
                let mut pole_xs: Vec<i64> = landing::landing_pole_column_offsets()
                    .into_iter()
                    .map(|off| pad.x + off)
                    .chain(pad.x..(pad.x + pad.w))
                    .collect();
                let mut dedup = HashSet::new();
                pole_xs.retain(|x| dedup.insert(*x));
                let preferred_poles = landing::landing_pole_column_offsets();
                pole_xs.sort_by_key(|px| (!preferred_poles.contains(&(px - pad.x)), (px - cx).abs()));
                for px in pole_xs {
                    let pt = (px, pad.y - 1);
                    if cur_occ.contains(&pt) {
                        continue;
                    }
                    let Ok(pe) = make(&self.data, &pole_name, px, pad.y - 1, N) else {
                        continue;
                    };
                    if pe.tiles().any(|t| cur_occ.contains(&t)) {
                        continue;
                    }
                    let pe = pe.role("power");
                    st.modules[ri].entities.push(pe.clone());
                    cur_occ.extend(pe.tiles());
                    rep = self.validate(&st);
                    if rep.ok() {
                        break;
                    }
                    // 若未改善供电则撤回该电杆
                    if rep.power.unpowered.contains(&ins_tile) && rep.power.components > 1 {
                        st.modules[ri].entities.pop();
                        for t in pe.tiles() {
                            cur_occ.remove(&t);
                        }
                    }
                }
                if !rep.ok() {
                    rep = self.validate(&st);
                }
            }
            if !rep.ok() {
                last_err = Some(bus_err(format!(
                    "着陆台 {module_id} 增补 {item}（列 {cx}）后校验不通过：碰撞 {}，问题 {}，未供电 {}，电网分量 {}",
                    rep.fmt_collisions(3),
                    rep.fmt_issues(5),
                    rep.fmt_unpowered(5),
                    rep.power.components
                )));
                continue;
            }
            let after = self.full_layout_of(&st, false)?;
            let structs = self.structures(&st)?;
            st.end_x = self.end(&st, &structs);
            let diff = layout_diff(&before, &after);
            let rec = st.modules[ri].clone();
            let res = AddResult {
                module: rec.clone(),
                diff,
                taps: vec![],
                feeds: st.feeds[feeds0..].to_vec(),
                new_lanes: st.lanes[lanes_before..].to_vec(),
                warnings: rep.warnings.clone(),
                report: rep,
            };
            self.state = st;
            return Ok(res);
        }

        Err(last_err.unwrap_or_else(|| {
            bus_err(format!("着陆台 {module_id} 北沿已无可用空列供 {item} 增补卸货"))
        }))
    }

    /// Take a module off the bus: its record, the taps and feeds that served it, and their
    /// routes. Lane supply and demand drop by what the module gave or took. A lane that
    /// only this module fed goes too; its row stays free, and the next new lane (a rebuilt
    /// producer's) takes it back. Refused when another module still draws from such a
    /// lane, or feeds into a lane this module started.
    pub fn remove_module(&mut self, mid: &str) -> Result<RemoveResult> {
        let mut st = self.state.clone();
        let Some(ri) = st.modules.iter().position(|m| m.id == mid) else {
            let ids: Vec<&str> = st.modules.iter().map(|m| m.id.as_str()).collect();
            return Err(bus_err(format!("总线上没有产线 {}（现有：{}）", mid, ids.join(", "))));
        };
        let before = self.full_layout_of(&st, false)?;
        let was_ok = self.validate(&st).ok();
        let module = st.modules.remove(ri);
        let taps: Vec<TapRec> = st.taps.iter().filter(|t| t.module == mid).cloned().collect();
        let feeds: Vec<FeedRec> = st.feeds.iter().filter(|f| f.module == mid).cloned().collect();
        st.taps.retain(|t| t.module != mid);
        st.feeds.retain(|f| f.module != mid);
        st.routes.retain(|r| r.module != mid);
        for t in &taps {
            if let Some(i) = st.lane_idx(t.lane) {
                st.lanes[i].demand = (st.lanes[i].demand - t.rate).max(0.0);
            }
        }
        for f in &feeds {
            if let Some(i) = st.lane_idx(f.lane) {
                st.lanes[i].supply = (st.lanes[i].supply - f.rate).max(0.0);
            }
        }
        let mut dropped = HashSet::new();
        for ln in &st.lanes {
            if ln.from_west {
                continue;
            }
            let others_feed = st.feeds.iter().any(|f| f.lane == ln.index);
            if others_feed && feeds.iter().any(|f| f.lane == ln.index && f.c == ln.fc) {
                return Err(bus_err(format!(
                    "车道 {}（{}）由产线 {} 起头，后面还有别的产线汇入，暂不支持拆除它",
                    ln.index, ln.item, mid
                )));
            }
            if others_feed || !feeds.iter().any(|f| f.lane == ln.index) {
                continue;
            }
            let users: Vec<&str> = st.taps.iter().filter(|t| t.lane == ln.index).map(|t| t.module.as_str()).collect();
            if !users.is_empty() {
                return Err(bus_err(format!(
                    "车道 {}（{}）只有产线 {} 供料，产线 {} 还在取料；先拆这些下游产线",
                    ln.index, ln.item, mid, users.join(", ")
                )));
            }
            dropped.insert(ln.index);
        }
        let dropped_lanes: Vec<Lane> = st.lanes.iter().filter(|ln| dropped.contains(&ln.index)).cloned().collect();
        st.lanes.retain(|ln| !dropped.contains(&ln.index));
        let report = self.validate(&st);
        if was_ok && !report.ok() {
            return Err(bus_err(format!(
                "拆除 {} 后校验不通过：碰撞 {}，问题 {}，未供电 {}，电网分量 {}",
                mid,
                report.fmt_collisions(3),
                report.fmt_issues(5),
                report.fmt_unpowered(5),
                report.power.components
            )));
        }
        let after = self.full_layout_of(&st, false)?;
        let diff = layout_diff(&before, &after);
        self.state = st;
        Ok(RemoveResult { module, diff, report, taps, feeds, dropped_lanes })
    }

    /// Rebuild one module in its own slot: same id, same x, the same bus taps and feeds.
    /// Only the short routes between the module's ports and those tap and feed structures
    /// are drawn again, so no lane, lane start or other module moves. Each tap and feed needs
    /// a port of the same name and item on the new module.
    pub fn replace_module(&mut self, mid: &str, module: &Layout) -> Result<ReplaceResult> {
        let mut st = self.state.clone();
        let Some(ri) = st.modules.iter().position(|m| m.id == mid) else {
            let detached = st.detached.iter().any(|m| m.id == mid);
            return Err(bus_err(if detached {
                format!("{mid} 不在总线槽位上，不能原地改建")
            } else {
                format!("总线上没有产线 {mid}")
            }));
        };
        let old = st.modules[ri].clone();
        if old.info.get("quota").is_some_and(|v| !v.is_null()) {
            return Err(bus_err(format!("{mid} 带定额放行，暂不支持原地改建")));
        }
        let before = self.full_layout_of(&st, false)?;
        let was_ok = self.validate(&st).ok();
        let m0 = normalize(module);
        let (mut w, h) = m0.size();
        for p in &m0.ports {
            w = w.max(p.x + 1);
        }
        let placed = m0.moved(old.x, old.y);
        let port_for = |name: &str, kind: &str, item: &str| {
            placed.ports.iter().find(|p| p.name == name && p.kind == kind && !p.external && p.items.len() == 1 && p.items[0] == item).cloned()
        };
        let lane_item = |st: &BusState, lane: i64| st.lane_idx(lane).map(|i| st.lanes[i].item.clone()).unwrap_or_default();
        // A tap without a port on the new module (the fuel of a burner line) comes off the bus.
        let mut taps = Vec::new();
        let mut dropped = Vec::new();
        for (ti, t) in st.taps.iter().enumerate().filter(|(_, t)| t.module == mid) {
            let item = lane_item(&st, t.lane);
            match port_for(&t.port, "in", &item) {
                Some(p) => taps.push((ti, p)),
                None => dropped.push((t.clone(), item)),
            }
        }
        let mut feeds = Vec::new();
        for (fi, f) in st.feeds.iter().enumerate().filter(|(_, f)| f.module == mid) {
            let item = lane_item(&st, f.lane);
            let p = port_for(&f.port, "out", &item).ok_or_else(|| bus_err(format!("新的 {mid} 没有汇入 {item} 车道的输出口 {}", f.port)))?;
            feeds.push((fi, p));
        }
        // A meter took (feed rate - metered rate) off its lane's supply; give that back
        // before the new module's meter takes its own share.
        let mut metered: HashMap<String, f64> = HashMap::new();
        match (old.info.get("meters"), old.info.get("meter")) {
            (Some(Value::Object(ms)), _) => {
                for (port, m) in ms {
                    metered.insert(port.clone(), info_f64(m.as_object().unwrap_or(&Map::new()), "rate"));
                }
            }
            (_, Some(Value::Object(m))) => {
                metered.insert(m.get("port").map(crate::core::utils::as_str_lossy).unwrap_or_default(), info_f64(m, "rate"));
            }
            _ => {}
        }
        for (ti, p) in &taps {
            let t = &mut st.taps[*ti];
            let delta = p.rate - t.rate;
            t.rate = p.rate;
            let lane = t.lane;
            if let Some(i) = st.lane_idx(lane) {
                st.lanes[i].demand = (st.lanes[i].demand + delta).max(0.0);
            }
        }
        let taps: Vec<(TapRec, Port)> = taps.into_iter().map(|(ti, p)| (st.taps[ti].clone(), p)).collect();
        let mut warnings = Vec::new();
        for (t, item) in &dropped {
            if let Some(i) = st.lane_idx(t.lane) {
                st.lanes[i].demand = (st.lanes[i].demand - t.rate).max(0.0);
            }
            warnings.push(format!("{mid} 不再从车道 {}（{item}）取料，拆掉第 {} 列的取料口", t.lane, t.x));
        }
        st.taps.retain(|t| !(t.module == mid && dropped.iter().any(|(d, _)| d.port == t.port)));
        for (fi, p) in &feeds {
            let f = st.feeds[*fi].clone();
            let mut delta = p.rate - f.rate;
            if let Some(mr) = metered.get(&f.port) {
                delta += (f.rate - mr).max(0.0);
            }
            st.feeds[*fi].rate = p.rate;
            if let Some(i) = st.lane_idx(f.lane) {
                st.lanes[i].supply = (st.lanes[i].supply + delta).max(0.0);
            }
        }
        let mut info = m0.info.clone();
        info.shift_remove("spec");
        for key in ["meter_rate", "meter_rates"] {
            if let (Some(v), false) = (old.info.get(key), info.contains_key(key)) {
                info.insert(key.into(), v.clone());
            }
        }
        let linked: HashSet<&str> = taps.iter().map(|(_, p)| p.name.as_str()).chain(feeds.iter().map(|(_, p)| p.name.as_str())).collect();
        let external = placed.ports.iter().filter(|p| !linked.contains(p.name.as_str())).map(|p| p.name.clone()).collect();
        st.routes.retain(|r| r.module != mid);
        st.modules[ri] = ModuleRec {
            id: old.id.clone(),
            name: m0.name.clone(),
            kind: old.kind.clone(),
            x: old.x,
            y: old.y,
            width: w,
            height: h,
            entities: placed.entities.clone(),
            ports: placed.ports.clone(),
            external,
            warnings: m0.warnings.clone(),
            info,
        };
        let pending: Vec<Tile> = placed.ports.iter().map(|p| p.outside()).collect();
        let window = |a: i64, b: i64| (a.min(b) - SEARCH_SPAN - 24, a.max(b) + SEARCH_SPAN + 24);
        for (t, p) in &taps {
            let lg = self.lane_geom(&st.geom(), &lane_item(&st, t.lane));
            let s = tap_structure(&lg, &self.data, t.lane, t.x)?;
            let reserved: Vec<Tile> = pending.iter().copied().filter(|o| *o != p.outside()).collect();
            let (lo, hi) = window(t.x, p.x);
            let res = self
                .try_structure_window(&st, lo, hi)
                .and_then(|base| self.route(&st, &base, s.corridor_tile, S, p.outside(), S, &reserved))
                .ok_or_else(|| bus_err(format!("新的 {mid} 输入口 {} 接不回第 {} 列原来的取料口", p.name, t.x)))?;
            st.routes.push(RouteRec { module: mid.into(), port: p.name.clone(), entities: res.entities });
        }
        for (fi, p) in &feeds {
            let f = st.feeds[*fi].clone();
            let lg = self.lane_geom(&st.geom(), &lane_item(&st, f.lane));
            let s = feed_structure(&lg, &self.data, f.lane, f.c)?;
            let reserved: Vec<Tile> = pending.iter().copied().filter(|o| *o != p.outside()).collect();
            let (lo, hi) = window(f.c, p.x);
            let res = self
                .try_structure_window(&st, lo, hi)
                .and_then(|base| self.route(&st, &base, p.outside(), N, s.corridor_tile, N, &reserved))
                .ok_or_else(|| bus_err(format!("新的 {mid} 输出口 {} 接不回第 {} 列原来的汇入口", p.name, f.c)))?;
            st.routes.push(RouteRec { module: mid.into(), port: p.name.clone(), entities: res.entities });
        }
        for (_, p) in feeds.iter().filter(|(_, p)| metered.contains_key(&p.name)) {
            if let Some(w) = self.add_meter(&mut st, ri, p, None, None)? {
                warnings.push(w);
            }
        }
        self.extend_spine(&mut st)?;
        let rep = self.validate(&st);
        if was_ok && !rep.ok() {
            return Err(bus_err(format!(
                "原地改建 {} 后校验不通过：碰撞 {}，问题 {}，未供电 {}，电网分量 {}",
                mid,
                rep.fmt_collisions(3),
                rep.fmt_issues(5),
                rep.fmt_unpowered(5),
                rep.power.components
            )));
        }
        let after = self.full_layout_of(&st, false)?;
        let structs = self.structures(&st)?;
        st.end_x = self.end(&st, &structs);
        let diff = layout_diff(&before, &after);
        let module = st.modules[ri].clone();
        warnings.extend(module.warnings.iter().cloned());
        self.state = st;
        Ok(ReplaceResult { old, module, diff, report: rep, warnings })
    }

    /// 模块里定额放行要管的机械臂：(全部机械臂, 其中把 item 从机器放上传送带的出料机械臂)。
    pub fn quota_inserters(&self, rec: &ModuleRec, item: &str) -> (Vec<Entity>, Vec<Entity>) {
        let ins: Vec<Entity> = rec.entities.iter().filter(|e| self.data.inserter_of(&e.name).is_some() && e.gate.is_none() && e.role != "meter").cloned().collect();
        let mut at: HashMap<Tile, &Entity> = HashMap::new();
        for e in &rec.entities {
            for t in e.tiles() {
                at.insert(t, e);
            }
        }
        let mut reads = Vec::new();
        for e in &ins {
            let r = self.data.inserter_of(&e.name).map(|s| s.reach).unwrap_or(1);
            let (pick, drop) = (add(e.tile(), e.d, r), add(e.tile(), e.d, -r));
            let (Some(m), Some(b)) = (at.get(&pick), at.get(&drop)) else { continue };
            if !self.data.belts.contains_key(&b.name) {
                continue;
            }
            let rcp = m.recipe.as_ref().and_then(|r| self.data.recipes.get(r));
            if m.smelts.as_deref() == Some(item) || rcp.map(|r| r.products.iter().any(|p| p.name == item)).unwrap_or(false) {
                reads.push(e.clone());
            }
        }
        (ins, reads)
    }

    fn side_boxes(&self, st: &BusState, ri: usize) -> Vec<(i64, i64, i64, i64)> {
        let rec = &st.modules[ri];
        let mut boxes = vec![(rec.x, rec.y, rec.x + rec.width, rec.y + rec.height)];
        let gx0 = rec.x - st.slot_gap + 1;
        if gx0 < rec.x && !st.reserved.iter().any(|(a, b)| *a < rec.x && gx0 < *b) {
            boxes.push((gx0, rec.y, rec.x + rec.width, rec.y + rec.height));
        }
        let ex0 = rec.x + rec.width;
        let ex1 = ex0 + st.slot_gap - 1;
        if ex1 > ex0
            && !st.reserved.iter().any(|(a, b)| *a < ex1 && ex0 < *b)
            && !st.modules.iter().enumerate().any(|(i, m)| i != ri && m.x < ex1 + 1 && ex0 < m.x + m.width)
        {
            boxes.push((rec.x, rec.y, ex1, rec.y + rec.height));
        }
        boxes
    }

    pub fn add_quota(&self, st: &mut BusState, ri: usize, p: &Port, grant: i64) -> Result<Option<String>> {
        let rid = st.modules[ri].id.clone();
        let Some(fi) = st.feeds.iter().position(|f| f.module == rid && f.port == p.name) else {
            return Ok(Some(format!("{} 的 {} 口没接上总线，没装定额放行", rid, p.name)));
        };
        let item = p.items[0].clone();
        let (gates, reads) = self.quota_inserters(&st.modules[ri], &item);
        if reads.is_empty() {
            return Ok(Some(format!("{} 里没找到把 {} 放上带子的机械臂，没装定额放行", rid, item)));
        }
        let lay = self.full_layout_of(st, false)?;
        let occ: HashSet<Tile> = lay.entities.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        let poles: Vec<Entity> = lay.entities.iter().filter(|e| self.data.poles.contains_key(&e.name)).cloned().collect();
        let mut ents = None;
        for bx in self.side_boxes(st, ri) {
            ents = place_quota(&self.data, &occ, &poles, &gates, &reads, &item, grant, bx, &st.pole)?;
            if ents.is_some() {
                break;
            }
        }
        let Some(ents) = ents else {
            return Ok(Some(format!("{} 里摆不下定额放行的组合器（或机械臂之间电路线连不通），改按产率限速", rid)));
        };
        let rec = &mut st.modules[ri];
        rec.entities.extend(ents.iter().cloned());
        let mx = ents.iter().map(|e| e.x + e.w).max().unwrap();
        if mx > rec.x + rec.width {
            rec.width = mx - rec.x;
        }
        let cc = ents[1].center();
        rec.info.insert("quota".into(), json!({"port": p.name, "item": item, "grant": grant, "const": [cc.0, cc.1]}));
        let mr = info_f64(&rec.info, "meter_rate");
        let fr_lane = st.feeds[fi].lane;
        let fr_rate = st.feeds[fi].rate;
        if let Some(li) = st.lane_idx(fr_lane) {
            if mr > 0.0 && fr_rate > mr {
                st.lanes[li].supply = (st.lanes[li].supply - (fr_rate - mr)).max(0.0);
            }
            let lidx = st.lanes[li].index;
            if st.feeds.iter().all(|f| f.module == rid || f.lane != lidx) && !st.lanes[li].from_west {
                st.lanes[li].quota = true;
            }
        }
        if mr > 0.0 && fr_rate > mr {
            st.feeds[fi].rate = mr;
        }
        Ok(None)
    }

    pub fn add_meter(&self, st: &mut BusState, ri: usize, p: &Port, extra_occ: Option<&HashSet<Tile>>, rate: Option<f64>) -> Result<Option<String>> {
        let rid = st.modules[ri].id.clone();
        let Some(fi) = st.feeds.iter().position(|f| f.module == rid && f.port == p.name) else { return Ok(None) };
        let rec = &st.modules[ri];
        let bus_out_n = rec.ports.iter().filter(|q| q.kind == "out" && !q.external && q.items.len() == 1).count();
        let fr_rate = st.feeds[fi].rate;
        let rate = match rate {
            Some(r) => r,
            None => {
                if let Some(Value::Object(mm)) = rec.info.get("meter_rates").filter(|_| true) {
                    if mm.contains_key(&p.items[0]) {
                        mm.get(&p.items[0]).filter(|v| crate::core::utils::truthy(v)).and_then(crate::core::utils::as_f64).unwrap_or(0.0)
                    } else if bus_out_n <= 1 || rec.info.get("product").map(crate::core::utils::as_str_lossy).as_deref() == Some(p.items[0].as_str()) {
                        let mr = info_f64(&rec.info, "meter_rate");
                        if mr != 0.0 { mr } else { fr_rate }
                    } else {
                        fr_rate
                    }
                } else if bus_out_n <= 1 || rec.info.get("product").map(crate::core::utils::as_str_lossy).as_deref() == Some(p.items[0].as_str()) {
                    let mr = info_f64(&rec.info, "meter_rate");
                    if mr != 0.0 { mr } else { fr_rate }
                } else {
                    fr_rate
                }
            }
        };
        if rate <= 0.0 {
            return Ok(None);
        }
        let lay = self.full_layout_of(st, false)?;
        let mut at: HashMap<Tile, &Entity> = HashMap::new();
        for e in &lay.entities {
            for t in e.tiles() {
                at.insert(t, e);
            }
        }
        let gate = [add1(p.tile(), p.d), p.tile()].into_iter().find(|t| at.get(t).map(|e| self.data.belts.contains_key(&e.name)).unwrap_or(false));
        let Some(gate) = gate else {
            return Ok(Some(format!("{} 出口外没有普通传送带，没装限速器，出口按机器产能出货", rid)));
        };
        let poles: Vec<Entity> = lay.entities.iter().filter(|e| self.data.poles.contains_key(&e.name)).cloned().collect();
        let mut occ: HashSet<Tile> = at.keys().copied().collect();
        if let Some(x) = extra_occ {
            occ.extend(x.iter().copied());
        }
        let mut ents = None;
        for bx in self.side_boxes(st, ri) {
            ents = place_meter(&self.data, &occ, &poles, gate, &p.items[0], rate, bx, &st.pole)?;
            if ents.is_some() {
                break;
            }
        }
        let Some(ents) = ents else {
            return Ok(Some(format!("{} 模块里和两侧空隙里都没有空位放出口限速器，出口按机器产能出货", rid)));
        };
        let rec = &mut st.modules[ri];
        rec.entities.extend(ents.iter().cloned());
        let mx = ents.iter().map(|e| e.x + e.w).max().unwrap();
        if mx > rec.x + rec.width {
            rec.width = mx - rec.x;
        }
        let mr = meter_rate(ents[0].meter.as_ref().unwrap().inc);
        let entry = json!({"port": p.name, "rate": mr, "belt": [gate.0, gate.1]});
        let prev_meter = rec.info.get("meter").cloned();
        rec.info.insert("meter".into(), entry.clone());
        if bus_out_n > 1 || rec.info.contains_key("meters") {
            let mut meters: Map = rec.info.get("meters").and_then(|v| v.as_object().cloned()).unwrap_or_default();
            if let Some(pm) = prev_meter.filter(|v| v.is_object()) {
                let pp = pm.key("port").map(crate::core::utils::as_str_lossy).unwrap_or_default();
                if !meters.contains_key(&pp) {
                    meters.insert(pp, pm.clone());
                }
            }
            meters.insert(p.name.clone(), entry);
            rec.info.insert("meters".into(), Value::Object(meters));
        }
        if fr_rate > mr {
            let lane = st.feeds[fi].lane;
            if let Some(li) = st.lane_idx(lane) {
                st.lanes[li].supply = (st.lanes[li].supply - (fr_rate - mr)).max(0.0);
            }
            st.feeds[fi].rate = mr;
        }
        Ok(None)
    }

    pub fn add_detached(&mut self, module: &Layout, module_id: &str, kind: &str, x: i64, y: i64, extra: &[Entity]) -> Result<AddResult> {
        let mut st = self.state.clone();
        let m0 = normalize(module);
        let (mut w, mut h) = m0.size();
        for p in &m0.ports {
            w = w.max(p.x + 1);
            h = h.max(p.y + 1);
        }
        let placed = m0.moved(x, y);
        if st.modules.iter().chain(st.detached.iter()).any(|m| m.id == module_id) {
            return Err(bus_err(format!("产线编号 {} 已存在", module_id)));
        }
        let mut info = m0.info.clone();
        info.shift_remove("spec");
        info.insert("detached".into(), json!(true));
        let mut ents = placed.entities.clone();
        ents.extend(extra.iter().cloned());
        let rec = ModuleRec {
            id: module_id.into(),
            name: m0.name.clone(),
            kind: if !kind.is_empty() { kind.into() } else { m0.info.get("kind").map(crate::core::utils::as_str_lossy).unwrap_or_default() },
            x,
            y,
            width: w,
            height: h,
            entities: ents,
            ports: placed.ports.clone(),
            external: placed.ports.iter().map(|p| p.name.clone()).collect(),
            warnings: m0.warnings.clone(),
            info,
        };
        let before = self.full_layout()?;
        st.detached.push(rec.clone());
        let rep = self.validate(&st);
        if !rep.ok() {
            return Err(bus_err(format!(
                "总线外放 {} 校验不通过：碰撞 {}，问题 {}，未供电 {}，电网分量 {}",
                module_id,
                rep.fmt_collisions(3),
                rep.fmt_issues(5),
                rep.fmt_unpowered(5),
                rep.power.components
            )));
        }
        let diff = layout_diff(&before, &self.full_layout_of(&st, false)?);
        self.state = st;
        Ok(AddResult { warnings: rec.warnings.clone(), module: rec, diff, report: rep, taps: vec![], feeds: vec![], new_lanes: vec![] })
    }

    fn route_bounds(&self, st: &BusState, a: i64, b: i64, span: i64) -> (i64, i64, i64, i64) {
        let (r0, r1) = st.geom().corridor_rows();
        (a.min(b) - span, r0, a.max(b) + span, r1)
    }

    fn conflicts_with_old(
        &self,
        base: &Layout,
        old: &HashSet<(String, Option<Tile>)>,
        res: &RouteResult,
    ) -> Vec<Tile> {
        if res.entities.is_empty() {
            return vec![];
        }
        let mut ents = base.entities.clone();
        ents.extend(res.entities.iter().cloned());
        let lay = Layout::with_entities(ents);
        let n0 = base.entities.len();
        let mut bad: Vec<Tile> = lay
            .collisions()
            .into_iter()
            .filter(|(_, a, b)| *a >= n0 || *b >= n0)
            .map(|(t, _, _)| t)
            .collect();
        let (_, issues) = underground_pairs(&lay, &self.data);
        let route_tiles: HashSet<Tile> = res.entities.iter().map(|e| e.tile()).collect();
        for i in issues {
            if old.contains(&(i.kind.clone(), i.at)) || i.at.is_none() {
                continue;
            }
            let at = i.at.unwrap();
            if route_tiles.contains(&at) {
                bad.push(at);
            } else {
                bad.extend(
                    res.entities
                        .iter()
                        .filter(|e| is_ug(&e.name) && (e.x == at.0 || e.y == at.1))
                        .map(|e| e.tile()),
                );
            }
        }
        bad
    }

    pub(crate) fn try_structure_near(&self, st: &BusState, focus_x0: i64, focus_x1: i64) -> Option<Layout> {
        let pad = 32;
        self.try_structure_window(st, focus_x0 - pad, focus_x1 + pad)
    }

    pub(crate) fn try_structure_window(&self, st: &BusState, x_lo: i64, x_hi: i64) -> Option<Layout> {
        let lay = self.full_layout_window(st, true, x_lo, x_hi).ok()?;
        if st.trim_shared && self.bus_entities_window_ex(st, false, Some((x_lo, x_hi)), false).is_err() {
            return None;
        }
        if !lay.collisions().is_empty() {
            return None;
        }
        let (_, issues) = underground_pairs(&lay, &self.data);
        // Underground belts sliced at the window edges [x_lo, x_lo+12) or (x_hi-12, x_hi]
        // may have their existing valid mate outside the slice; any issue within the inner
        // band has its entire max-underground-reach neighborhood inside [x_lo, x_hi].
        let inner_lo = x_lo + 12;
        let inner_hi = x_hi - 12;
        if issues
            .iter()
            .any(|i| i.at.is_none_or(|(tx, _)| tx >= inner_lo && tx <= inner_hi))
        {
            None
        } else {
            Some(lay)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn route_with_blocked(
        &self,
        st: &BusState,
        base: &Layout,
        start: Tile,
        d_in: i64,
        goal: Tile,
        goal_dir: i64,
        reserved: &[Tile],
        blocked_tiles: &HashSet<Tile>,
    ) -> Option<RouteResult> {
        let span = if blocked_tiles.is_empty() { SEARCH_SPAN } else { SEARCH_SPAN + 8 };
        let bounds = self.route_bounds(st, start.0, goal.0, span);
        let mut blocked: FxSet<Tile> = reserved.iter().copied().collect();
        for &(tx, ty) in blocked_tiles {
            if tx >= bounds.0 && tx <= bounds.2 && ty >= bounds.1 && ty <= bounds.3 {
                blocked.insert((tx, ty));
            }
        }
        // Only entities within max underground reach of `bounds` can collide or form
        // underground pairs with a corridor route inside `bounds`.
        const LOCAL_PAD: i64 = 16;
        let local_base = Layout::with_entities(
            base.entities
                .iter()
                .filter(|e| {
                    e.x + e.w > bounds.0 - LOCAL_PAD
                        && e.x <= bounds.2 + LOCAL_PAD
                        && e.y + e.h > bounds.1 - LOCAL_PAD
                        && e.y <= bounds.3 + LOCAL_PAD
                })
                .cloned()
                .collect(),
        );
        let (_, before) = underground_pairs(&local_base, &self.data);
        let old: HashSet<(String, Option<Tile>)> =
            before.into_iter().map(|i| (i.kind, i.at)).collect();
        let v = |r: &RouteResult| self.conflicts_with_old(&local_base, &old, r);
        if st.aquilo_heat && st.corridor >= 8 {
            // Keep corridor rows b+2 (and ideally b+3) free of vertical tap/feed surface belts
            // so every Aquilo bus drop tunnels across with underground belts, preserving an
            // unbroken east-west heat-pipe highway that prevents fluid manifolds from sealing
            // themselves inside unheated pockets between adjacent vertical tap belts.
            for open_rows in [&[bounds.1 + 1, bounds.1 + 2][..], &[bounds.1 + 1][..]] {
                let mut heat_blocked = blocked.clone();
                for &hr in open_rows {
                    for tx in bounds.0..=bounds.2 {
                        let t = (tx, hr);
                        if t != start && t != goal {
                            heat_blocked.insert(t);
                        }
                    }
                }
                if let Ok(res) = route_with_retry(
                    &self.data,
                    &st.belt,
                    &local_base.entities,
                    bounds,
                    start,
                    d_in,
                    goal,
                    goal_dir,
                    &heat_blocked,
                    Some(&v),
                    8,
                    true,
                ) {
                    return Some(res);
                }
            }
        }
        route_with_retry(&self.data, &st.belt, &local_base.entities, bounds, start, d_in, goal, goal_dir, &blocked, Some(&v), 8, true).ok()
    }

    fn route(&self, st: &BusState, base: &Layout, start: Tile, d_in: i64, goal: Tile, goal_dir: i64, reserved: &[Tile]) -> Option<RouteResult> {
        self.route_with_blocked(st, base, start, d_in, goal, goal_dir, reserved, &HashSet::new())
    }

    pub fn lane_cap(&self, st: &BusState) -> f64 {
        self.data.belts.get(&st.belt_now()).map(|b| b.items_per_s).unwrap_or(15.0)
    }

    fn spare(ln: &Lane) -> f64 {
        if ln.supply == 0.0 {
            f64::INFINITY
        } else {
            ln.supply - ln.demand
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn connect_tap_any(
        &self,
        st: &mut BusState,
        ri: usize,
        p: &Port,
        lanes: &[usize],
        reserved: &[Tile],
        pref: Option<usize>,
        share_output: bool,
        avoid_lanes: &HashSet<i64>,
        blocked_tiles: &HashSet<Tile>,
    ) -> Result<usize> {
        let mut order: Vec<usize> = lanes.to_vec();
        if !avoid_lanes.is_empty() {
            let allowed: Vec<usize> = order
                .iter()
                .copied()
                .filter(|i| !avoid_lanes.contains(&st.lanes[*i].index))
                .collect();
            if !allowed.is_empty() {
                order = allowed;
            }
        }
        order.sort_by(|a, b| {
            let (la, lb) = (&st.lanes[*a], &st.lanes[*b]);
            let key = |l: &Lane| {
                let sp = Self::spare(l);
                if sp >= p.rate - 1e-9 {
                    (0u8, -sp, -l.supply, l.index)
                } else if sp > 1e-6 {
                    (1u8, -sp, -l.supply, l.index)
                } else {
                    (2u8, -l.supply, -sp, l.index)
                }
            };
            key(la).partial_cmp(&key(lb)).unwrap_or(std::cmp::Ordering::Equal)
        });
        if let Some(pf) = pref {
            if order.contains(&pf) && Self::spare(&st.lanes[pf]) >= p.rate - 1e-9 {
                order.retain(|x| *x != pf);
                order.insert(0, pf);
            }
        }
        let mut last = None;
        for li in order {
            match self.connect_tap(st, ri, p, li, reserved, share_output, blocked_tiles) {
                Ok(()) => return Ok(li),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap())
    }

    #[allow(clippy::too_many_arguments)]
    fn connect_tap(
        &self,
        st: &mut BusState,
        ri: usize,
        p: &Port,
        li: usize,
        reserved: &[Tile],
        share_output: bool,
        blocked_tiles: &HashSet<Tile>,
    ) -> Result<()> {
        let px = p.x;
        let lane = st.lanes[li].clone();
        let lo = if lane.from_west { lane.fc + 1 } else { lane.fc + 2 };
        let span = if blocked_tiles.is_empty() { SEARCH_SPAN } else { SEARCH_SPAN + 8 };
        let mut cands: Vec<i64> = ((px - 1 - span)..=(px - 1 + span)).filter(|x| *x >= lo).collect();
        cands.sort_by_key(|x| ((x + 1 - px).abs(), x + 1 > px));
        let rid = st.modules[ri].id.clone();
        let north_mods: HashSet<&str> = st
            .detached
            .iter()
            .filter(|m| m.info.get("north_tap_groups").and_then(Json::as_i64).is_some())
            .map(|m| m.id.as_str())
            .collect();
        let mut used_b_cols: HashSet<i64> = st
            .taps
            .iter()
            .filter(|t| !north_mods.contains(t.module.as_str()))
            .map(|t| t.x + 1)
            .collect();
        used_b_cols.extend(st.feeds.iter().map(|f| f.c));
        used_b_cols.extend(st.crossings.iter().map(|cr| cr.col));
        let mut used_corridor: HashSet<Tile> = reserved.iter().copied().collect();
        used_corridor.extend(blocked_tiles.iter().copied());
        for r in &st.routes {
            for e in &r.entities {
                used_corridor.insert(e.tile());
            }
        }
        for e in &st.poles {
            used_corridor.insert(e.tile());
        }
        let b_row = st.b;
        for x in cands {
            if used_b_cols.contains(&(x + 1))
                || used_corridor.contains(&(x + 1, b_row + 1))
                || st
                    .gaps
                    .iter()
                    .chain(st.lane_gaps.get(&lane.index).into_iter().flatten())
                    .any(|&(a, b)| a - 1 <= x && x <= b + 1)
            {
                continue;
            }
            let lg = self.lane_geom(&st.geom(), &lane.item);
            let s = tap_structure(&lg, &self.data, lane.index, x)?;
            if !blocked_tiles.is_empty()
                && s.entities
                    .iter()
                    .any(|e| e.tiles().into_iter().any(|t| blocked_tiles.contains(&t)))
            {
                continue;
            }
            st.taps.push(TapRec {
                lane: lane.index, x, module: rid.clone(), port: p.name.clone(),
                rate: p.rate, share_output: share_output || (!lane.has_key() && lane.supply > 0.0 && lane.supply < p.rate - 1e-9),
            });
            let win_lo = x.min(px) - span - 24;
            let win_hi = x.max(px) + span + 24;
            if let Some(base) = self.try_structure_window(st, win_lo, win_hi) {
                if let Some(res) = self.route_with_blocked(st, &base, s.corridor_tile, S, p.outside(), S, reserved, blocked_tiles) {
                    st.routes.push(RouteRec { module: rid.clone(), port: p.name.clone(), entities: res.entities });
                    return Ok(());
                }
            }
            st.taps.pop();
        }
        Err(bus_err(format!("产线 {} 的输入口 {}（{}）在第 {} 列附近找不到可行的取料口和路线", rid, p.name, p.items[0], px)))
    }

    #[allow(clippy::too_many_arguments)]
    fn connect_feed(
        &self,
        st: &mut BusState,
        ri: usize,
        p: &Port,
        reserved: &[Tile],
        key: Option<&str>,
        pref: Option<usize>,
        to_end: bool,
        quota: bool,
        avoid_lanes: &HashSet<i64>,
    ) -> Result<()> {
        let item = p.items[0].clone();
        let px = p.x;
        let cap = self.lane_cap(st);
        let mut fits: Vec<usize> = st
            .lanes_of(&item, key)
            .into_iter()
            .filter(|i| {
                let ln = &st.lanes[*i];
                !avoid_lanes.contains(&ln.index)
                    && !(pref != Some(*i)
                        && st.trimmed(ln)
                        && Self::spare(ln) <= 1e-9
                        && st.key_end(ln) < px)
                    && ln.supply + p.rate <= cap + 1e-9
                    && st.south_load(ln) + p.rate
                        <= if st.aquilo_heat { cap * 0.75 } else { cap / 2.0 } + 1e-9
            })
            .collect();
        if quota {
            fits.clear();
        } else {
            fits.retain(|i| !st.lanes[*i].quota);
        }
        fits.sort_by(|a, b| {
            let (la, lb) = (&st.lanes[*a], &st.lanes[*b]);
            (-Self::spare(la), la.index).partial_cmp(&(-Self::spare(lb), lb.index)).unwrap_or(std::cmp::Ordering::Equal)
        });
        if let Some(pf) = pref {
            if fits.contains(&pf) {
                fits.retain(|x| *x != pf);
                fits.insert(0, pf);
            }
        }
        let mut cands: Vec<i64> = ((px - SEARCH_SPAN)..=(px + SEARCH_SPAN)).collect();
        cands.sort_by_key(|c| ((c - px).abs(), *c > px));
        let mut attempts: Vec<(Option<usize>, i64)> = Vec::new();
        for li in &fits {
            let fc = st.lanes[*li].fc;
            attempts.extend(cands.iter().filter(|c| **c > fc).map(|c| (Some(*li), *c)));
        }
        attempts.extend(cands.iter().filter(|c| **c >= st.x0 + 2).map(|c| (None, *c)));
        let rid = st.modules[ri].id.clone();
        let north_mods: HashSet<&str> = st
            .detached
            .iter()
            .filter(|m| m.info.get("north_tap_groups").and_then(Json::as_i64).is_some())
            .map(|m| m.id.as_str())
            .collect();
        let mut used_b_cols: HashSet<i64> = st
            .taps
            .iter()
            .filter(|t| !north_mods.contains(t.module.as_str()))
            .map(|t| t.x + 1)
            .collect();
        used_b_cols.extend(st.feeds.iter().map(|f| f.c));
        used_b_cols.extend(st.crossings.iter().map(|cr| cr.col));
        let mut used_corridor: HashSet<Tile> = reserved.iter().copied().collect();
        for r in &st.routes {
            for e in &r.entities {
                used_corridor.insert(e.tile());
            }
        }
        for e in &st.poles {
            used_corridor.insert(e.tile());
        }
        let b_row = st.b;
        for (li, c) in attempts {
            let gap_hit = match li {
                Some(i) => {
                    let idx = st.lanes[i].index;
                    st.gaps.iter()
                        .chain(st.lane_gaps.get(&idx).into_iter().flatten())
                        .any(|&(a, b)| a - 1 <= c && c <= b + 1)
                }
                None => st.gaps.iter().any(|&(a, b)| a - 1 <= c && c <= b + 1),
            };
            if gap_hit || used_b_cols.contains(&c) || used_corridor.contains(&(c, b_row + 1)) {
                continue;
            }
            let target = match li {
                Some(i) => i,
                None => {
                    st.lanes.push(Lane { index: st.next_lane_index_avoiding(avoid_lanes), item: item.clone(), fc: c, from_west: false, supply: p.rate, demand: 0.0, key: key.map(|k| k.to_string()), to_end: false, quota: false });
                    st.lanes.len() - 1
                }
            };
            let tindex = st.lanes[target].index;
            st.feeds.push(FeedRec { lane: tindex, c, module: rid.clone(), port: p.name.clone(), rate: p.rate });
            let win_lo = c.min(px) - SEARCH_SPAN - 24;
            let win_hi = c.max(px) + SEARCH_SPAN + 24;
            if let Some(base) = self.try_structure_window(st, win_lo, win_hi) {
                let lg = self.lane_geom(&st.geom(), &item);
                let s = feed_structure(&lg, &self.data, tindex, c)?;
                if let Some(res) = self.route(st, &base, p.outside(), N, s.corridor_tile, N, reserved) {
                    st.routes.push(RouteRec { module: rid.clone(), port: p.name.clone(), entities: res.entities });
                    if li.is_some() {
                        st.lanes[target].supply += p.rate;
                    }
                    st.lanes[target].to_end = st.lanes[target].to_end || to_end;
                    return Ok(());
                }
            }
            st.feeds.pop();
            if li.is_none() {
                st.lanes.pop();
            }
        }
        Err(bus_err(format!("产线 {} 的输出口 {}（{}）找不到可行的汇入口和路线", rid, p.name, item)))
    }

    // ---- 穿越口 ----

    pub fn default_cross_stub(&self, st: &BusState) -> i64 {
        1.max(st.cross_stub_groups) * GROUP_PITCH
    }

    pub fn cross_candidates(&self, st: &BusState) -> Vec<i64> {
        if st.lanes.is_empty() {
            return vec![];
        }
        let mut mods: Vec<&ModuleRec> = st.modules.iter().collect();
        mods.sort_by_key(|m| m.x);
        let mut used: HashSet<i64> = st.crossings.iter().map(|c| c.col).collect();
        used.extend(st.taps.iter().map(|t| t.x));
        used.extend(st.taps.iter().map(|t| t.x + 1));
        used.extend(st.feeds.iter().map(|f| f.c));
        let gap_hit = |c: i64| {
            st.gaps
                .iter()
                .chain(st.lane_gaps.values().flatten())
                .any(|(a, b)| a - 1 <= c && c <= b + 1)
        };
        let ok = |c: i64| !used.contains(&c) && !st.reserved.iter().any(|(r0, r1)| *r0 <= c && c < *r1) && !gap_hit(c);
        let mut out = Vec::new();
        for w in mods.windows(2) {
            for c in (w[0].x + w[0].width)..w[1].x {
                if ok(c) {
                    out.push(c);
                }
            }
        }
        let first_x = mods.first().map(|m| m.x).unwrap_or_else(|| self.next_slot_x(st, 1));
        for c in (st.x0 + 1)..first_x {
            if ok(c) && !out.contains(&c) {
                out.push(c);
            }
        }
        out
    }

    pub fn crossing_stub_shortfalls(&self, st: &BusState, extra_lanes: i64) -> Vec<Json> {
        let total = st.rows() + extra_lanes.max(0);
        if total <= 0 || st.crossings.is_empty() {
            return vec![];
        }
        let max_group = (total - 1).div_euclid(GROUP);
        let b = st.b;
        let headroom = 1.max(st.cross_stub_groups);
        let mut out = Vec::new();
        for cr in &st.crossings {
            if max_group < cr.groups {
                continue;
            }
            let top_ug_y = b - GROUP_PITCH * (cr.groups - 1) - 5;
            let cur_stub = top_ug_y - (cr.top.1 + 1);
            let min_above = max_group - cr.groups + 1;
            let need_stub = min_above * GROUP_PITCH;
            if cur_stub < need_stub {
                let target_above = min_above + (headroom - 1).max(0);
                let target_stub = need_stub.max(target_above * GROUP_PITCH);
                out.push(json!({
                    "id": cr.id, "col": cr.col, "fluid": cr.fluid, "groups": cr.groups, "max_group": max_group,
                    "cur_stub": cur_stub, "need_stub": need_stub, "target_stub": target_stub, "deficit": need_stub - cur_stub,
                    "cur_top": [cr.top.0, cr.top.1], "need_top": [cr.col, top_ug_y - need_stub - 1], "target_top": [cr.col, top_ug_y - target_stub - 1],
                }));
            }
        }
        out
    }

    fn fluid_ok(&self, lay: &Layout) -> bool {
        let has_sa = lay.entities.iter().any(|e| is_sa_fluid_entity(&e.name) && !is_fluid_entity(&e.name));
        let fl = if has_sa {
            check_sa_fluids(&lay.entities.iter().filter(|e| is_sa_fluid_entity(&e.name)).cloned().collect::<Vec<_>>(), &self.data, false)
        } else {
            check_fluids(&lay.entities.iter().filter(|e| is_fluid_entity(&e.name)).cloned().collect::<Vec<_>>(), &self.data, false)
        };
        fl.issues.is_empty()
    }

    pub fn plan_extend_crossing(&self, col: i64, new_stub: i64) -> Result<Option<(CrossRec, Vec<Entity>)>> {
        let Some(idx) = self.state.crossings.iter().position(|c| c.col == col) else { return Ok(None) };
        let old = self.state.crossings[idx].clone();
        let mut st = self.state.clone();
        let g = st.geom();
        let b = g.b;
        let top_ug_y = b - GROUP_PITCH * (old.groups - 1) - 5;
        let cur_stub = top_ug_y - (old.top.1 + 1);
        if new_stub <= cur_stub {
            return Ok(Some((old, vec![])));
        }
        let new_top_y = top_ug_y - new_stub - 1;
        let mut added_line = Vec::new();
        for y in (new_top_y + 1)..=old.top.1 {
            if let Some(f) = &old.fluid {
                added_line.push(make(&self.data, PIPE, col, y, N)?.role(&fluid_role(f)));
            } else {
                added_line.push(make(&self.data, &g.belt, col, y, S)?.role("bus-cross"));
            }
        }
        let more = if new_stub > GROUP_PITCH { (new_stub - GROUP_PITCH + GROUP_PITCH - 1).div_euclid(GROUP_PITCH) } else { 0 };
        let have: HashSet<Tile> = old.entities.iter().filter(|e| self.data.poles.contains_key(&e.name)).map(|e| e.tile()).collect();
        let reach = self.data.poles.get(&st.pole).map(|p| p.wire_distance).unwrap_or(7.5) - 1e-9;
        let mut pcs = vec![old.anchor.0];
        pcs.extend([col + 1, col - 1, col + 2, col - 2].into_iter().filter(|p| *p != old.anchor.0));
        for pc in pcs {
            let want: Vec<Tile> = (0..(old.groups + 1 + more)).map(|gg| (pc, b - GROUP_PITCH * gg - 5)).collect();
            let newp: Vec<Tile> = want.into_iter().filter(|t| !have.contains(t) && t.1 < old.anchor.1).collect();
            if let Some(f) = newp.first() {
                if dist(*f, old.anchor) > reach {
                    continue;
                }
            }
            let mut added = added_line.clone();
            for t in &newp {
                added.push(make(&self.data, &st.pole, t.0, t.1, N)?.role("power"));
            }
            let mut cr = old.clone();
            cr.entities.extend(added.iter().cloned());
            cr.top = (col, new_top_y);
            cr.anchor = newp.last().copied().unwrap_or(old.anchor);
            st.crossings[idx] = cr.clone();
            let Some(trial) = self.try_structure_near(&st, col - 8, col + 8) else { continue };
            if old.fluid.is_some() && !self.fluid_ok(&trial) {
                continue;
            }
            return Ok(Some((cr, added)));
        }
        Ok(None)
    }

    pub fn update_crossing(&mut self, rec: CrossRec) -> Result<()> {
        for cr in self.state.crossings.iter_mut() {
            if cr.col == rec.col {
                *cr = rec;
                return Ok(());
            }
        }
        Err(bus_err(format!("第 {} 列没有已登记的穿越口", rec.col)))
    }

    fn plan_cross_generic(&self, c: i64, cid: &str, fluid: Option<&str>, stub: Option<i64>) -> Result<Option<CrossRec>> {
        let mut st = self.state.clone();
        if st.lanes.is_empty() || st.crossings.iter().any(|cr| cr.col == c) {
            return Ok(None);
        }
        if let Some(f) = fluid {
            if st.crossings.iter().any(|cr| (cr.col - c).abs() <= 1 && cr.fluid.as_deref().map(|x| !x.is_empty() && x != f).unwrap_or(false)) {
                return Ok(None);
            }
        }
        let g = st.geom();
        let groups = (st.rows() - 1).div_euclid(GROUP) + 1;
        let use_stub = stub.unwrap_or_else(|| self.default_cross_stub(&st));
        let built = match fluid {
            None => cross_entities(&g, &self.data, c, groups, use_stub),
            Some(f) => pipe_cross_entities(&g, &self.data, c, groups, f, use_stub),
        };
        let (body, top, exit) = match built {
            Ok(x) => x,
            Err(e) if is_geom_err(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let Ok(lay) = self.full_layout_window(&st, true, c - 12, c + 12) else { return Ok(None) };
        let mut occ: HashSet<Tile> = lay.occupancy().keys().copied().collect();
        occ.extend(body.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()));
        let reach = self.data.poles.get(&st.pole).map(|p| p.wire_distance).unwrap_or(7.5) - 1e-9;
        let spine: Vec<Tile> = st.poles.iter().map(|e| (e.x, e.y)).collect();
        let (r0, r1) = g.corridor_rows();
        let b = g.b;
        let more = if use_stub > GROUP_PITCH { (use_stub - GROUP_PITCH + GROUP_PITCH - 1).div_euclid(GROUP_PITCH) } else { 0 };
        for pc in [c + 1, c - 1, c + 2, c - 2] {
            let chain: Vec<Tile> = (0..(groups + 1 + more)).map(|gg| (pc, b - GROUP_PITCH * gg - 5)).collect();
            if chain.iter().any(|t| occ.contains(t)) {
                continue;
            }
            let low = chain[0];
            let mut link: Vec<Tile> = Vec::new();
            if !spine.is_empty() && !spine.iter().any(|p| dist(low, *p) <= reach) {
                let mut cands: Vec<Tile> = Vec::new();
                for x in (c - 4)..(c + 5) {
                    for r in r0..=r1 {
                        let t = (x, r);
                        if !occ.contains(&t) && dist(low, t) <= reach && spine.iter().any(|p| dist(t, *p) <= reach) {
                            cands.push(t);
                        }
                    }
                }
                let Some(best) = cands.into_iter().min_by(|a, b2| (dist(low, *a), *a).partial_cmp(&(dist(low, *b2), *b2)).unwrap()) else { continue };
                link.push(best);
            }
            let mut ents = body.clone();
            for t in chain.iter().chain(link.iter()) {
                ents.push(make(&self.data, &st.pole, t.0, t.1, N)?.role("power"));
            }
            let rec = CrossRec { id: cid.into(), col: c, groups, entities: ents, top, exit, anchor: *chain.last().unwrap(), fluid: fluid.map(|f| f.to_string()) };
            st.crossings.push(rec.clone());
            let Some(trial) = self.try_structure_near(&st, c - 8, c + 8) else {
                st.crossings.pop();
                continue;
            };
            if fluid.is_some() && !self.fluid_ok(&trial) {
                st.crossings.pop();
                continue;
            }
            return Ok(Some(rec));
        }
        Ok(None)
    }

    pub fn plan_crossing(&self, c: i64, cid: &str, stub: Option<i64>) -> Result<Option<CrossRec>> {
        self.plan_cross_generic(c, cid, None, stub)
    }

    pub fn plan_pipe_crossing(&self, c: i64, cid: &str, fluid: &str, stub: Option<i64>) -> Result<Option<CrossRec>> {
        self.plan_cross_generic(c, cid, Some(fluid), stub)
    }

    pub fn commit_crossing(&mut self, rec: CrossRec) -> Result<()> {
        if self.state.crossings.iter().any(|cr| cr.col == rec.col) {
            return Err(bus_err(format!("第 {} 列已经有穿越口", rec.col)));
        }
        self.state.crossings.push(rec);
        Ok(())
    }

    /// A lane detour around a cliff on another row may cross the row of a
    /// lane that is currently trimmed (keyed) or otherwise empty. Later the
    /// trimmed lane can be extended east past those detour portals. Open a
    /// tiny underground bridge on the newly active lane over every foreign
    /// detour entity tile instead of colliding with the portal.
    fn heal_detour_crossings(&self, st: &mut BusState) -> Result<()> {
        if st.lane_detours.is_empty() || st.lanes.is_empty() {
            return Ok(());
        }
        let geom = st.geom();
        let ug = self.data.underground_for(&geom.belt)?;
        let max_len = self.data.undergrounds.get(&ug).map(|u| u.max_distance - 1).unwrap_or(4).max(1);
        let mut rows: BTreeMap<i64, Vec<(i64, i64)>> = BTreeMap::new();
        for (&owner, detours) in &st.lane_detours {
            for dt in detours {
                for e in &dt.entities {
                    rows.entry(e.y).or_default().push((e.x, owner));
                }
            }
        }
        for ln in &st.lanes {
            let y = geom.lane_row(ln.index);
            let Some(ents) = rows.get(&y) else { continue };
            let mut blockers: Vec<i64> = ents
                .iter()
                .filter(|(_, owner)| *owner != ln.index)
                .map(|(x, _)| *x)
                .collect();
            blockers.sort_unstable();
            blockers.dedup();
            if blockers.is_empty() {
                continue;
            }
            let all_x: HashSet<i64> = ents.iter().map(|(x, _)| *x).collect();
            let mut stops: HashSet<i64> = st
                .taps
                .iter()
                .filter(|t| t.lane == ln.index)
                .map(|t| t.x)
                .chain(st.feeds.iter().filter(|f| f.lane == ln.index).map(|f| f.c))
                .collect();
            // Splitters / side feeds also occupy their lane columns and make
            // an underground portal there invalid.
            for t in st.taps.iter().filter(|t| t.lane == ln.index) {
                stops.extend((t.x - 1..=t.x + 1).filter(|x| *x != t.x));
            }
            let mut gaps: Vec<(i64, i64)> = Vec::new();
            let mut i = 0;
            while i < blockers.len() {
                let first = blockers[i];
                let mut b = first;
                i += 1;
                // merge_windows() also merges windows closer than 3 columns.
                while i < blockers.len() && blockers[i] < b + 3 {
                    b = blockers[i];
                    i += 1;
                }
                let mut a = first;
                let mut ok = false;
                for _ in 0..32 {
                    let left = a - 1;
                    let right = b + 1;
                    let bad_left = all_x.contains(&left) || stops.contains(&left);
                    let bad_right = all_x.contains(&right) || stops.contains(&right);
                    if !bad_left && !bad_right && left >= ln.fc {
                        ok = true;
                        break;
                    }
                    if b - a + 1 >= max_len {
                        break;
                    }
                    if bad_left && a - 1 >= ln.fc {
                        a -= 1;
                    } else if bad_right {
                        b += 1;
                    } else if a - 1 >= ln.fc {
                        a -= 1;
                    } else {
                        break;
                    }
                }
                if !ok || b - a + 1 > max_len {
                    return Err(bus_err(format!(
                        "车道 {} 在被其它车道绕障占用的 [{},{}] 处找不到合法地下桥位",
                        ln.index, first, b
                    )));
                }
                let covered = st
                    .lane_gaps
                    .get(&ln.index)
                    .is_some_and(|gs| gs.iter().any(|&(c, d)| c <= a && b <= d));
                if !covered {
                    gaps.push((a, b));
                }
            }
            for gap in gaps {
                let entry = st.lane_gaps.entry(ln.index).or_default();
                if !entry.contains(&gap) {
                    entry.push(gap);
                }
                entry.sort_unstable();
                entry.dedup();
            }
        }
        Ok(())
    }

    /// 沿走廊补电线杆，并保证每个产线的电网接到主干上。已有的杆不动。
    pub fn extend_spine(&self, st: &mut BusState) -> Result<()> {
        let d = &self.data;
        self.heal_detour_crossings(st)?;
        if st.modules.is_empty() {
            return Ok(());
        }
        let lay = self.full_layout_of(st, true)?;
        let mut occ: HashSet<Tile> = lay.occupancy().keys().copied().collect();
        let (r0, r1) = st.geom().corridor_rows();
        let mid = (r0 + r1).div_euclid(2);
        let mut rows: Vec<i64> = (r0..=r1).collect();
        let heat_row = (st.aquilo_heat && st.corridor >= 8).then_some(r0 + 1);
        rows.sort_by_key(|r| (i64::from(Some(*r) == heat_row), (r - mid).abs(), *r));
        let reach = d.poles.get(&st.pole).map(|p| p.wire_distance).unwrap_or(7.5);
        let x_lo = st.modules.iter().map(|m| m.x).min().unwrap();
        let x_hi = st.modules.iter().map(|m| m.x + m.width - 1).max().unwrap();
        let have: Vec<Tile> = st.poles.iter().map(|e| (e.x, e.y)).collect();
        let hole: HashSet<i64> = st.gaps.iter().flat_map(|(a, b)| *a..=*b).collect();
        let mut stations: Vec<(Tile, bool)> = Vec::new();
        for x in x_lo..=x_hi {
            if hole.contains(&x) {
                continue;
            }
            // 同列多根杆时取最先登记的那根，结果与哈希顺序无关
            if let Some(t) = have.iter().find(|t| t.0 == x) {
                stations.push((*t, true));
                continue;
            }
            if let Some(r) = rows.iter().find(|r| !occ.contains(&(x, **r))) {
                stations.push(((x, *r), false));
            }
        }
        let mut last: Option<Tile> = None;
        for i in 0..stations.len() {
            let (t, exists) = stations[i];
            if exists {
                last = Some(t);
                continue;
            }
            let nxt = stations.get(i + 1).map(|s| s.0);
            if last.is_none() || nxt.is_none() || dist(last.unwrap(), nxt.unwrap()) > reach - 1e-9 {
                st.poles.push(make(d, &st.pole, t.0, t.1, N)?.role("power"));
                occ.insert(t);
                last = Some(t);
            }
        }
        for mi in 0..st.modules.len() {
            let mpoles: Vec<Entity> = st.modules[mi].entities.iter().filter(|e| d.poles.contains_key(&e.name)).cloned().collect();
            if mpoles.is_empty() {
                continue;
            }
            let spine: Vec<Tile> = st.poles.iter().map(|e| (e.x, e.y)).collect();
            if mpoles.iter().any(|a| spine.iter().any(|b| dist((a.x, a.y), *b) <= reach.min(d.poles[&a.name].wire_distance))) {
                continue;
            }
            let top = mpoles.iter().min_by_key(|e| e.y).unwrap().clone();
            let mut cands: Vec<Tile> = Vec::new();
            for x in (top.x - 3)..(top.x + 4) {
                for r in r0..=r1 {
                    cands.push((x, r));
                }
            }
            cands.sort_by(|a, b| dist(*a, (top.x, top.y)).partial_cmp(&dist(*b, (top.x, top.y))).unwrap());
            for cand in cands {
                if occ.contains(&cand) {
                    continue;
                }
                if dist(cand, (top.x, top.y)) <= reach && spine.iter().any(|b| dist(cand, *b) <= reach) {
                    st.poles.push(make(d, &st.pole, cand.0, cand.1, N)?.role("power"));
                    occ.insert(cand);
                    break;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod demolish_tests {
    use super::*;
    use crate::geometry::templates::production;

    fn smelter(product: &str, data: &GameData) -> Layout {
        let spec = serde_json::json!({
            "product": product, "furnaces": 4, "furnace": "electric-furnace", "fuel": "",
            "modules": [], "beacons": false, "beacon_modules": [],
            "belt": "transport-belt", "inserter": "inserter", "pole": "small-electric-pole",
        });
        production::layout("smelting", &spec, data).unwrap()
    }

    fn two_smelters() -> (BusManager, Layout, Layout) {
        let data = crate::rules::gamedata::bundled();
        let items = ["iron-ore".to_string(), "copper-ore".to_string()];
        let supply: indexmap::IndexMap<String, f64> = items.iter().map(|i| (i.clone(), 15.0)).collect();
        let mut bus = BusManager::create(0, 0, &items, "transport-belt", 6, 4, "small-electric-pole", &supply, data.clone(), true).unwrap();
        let (iron, copper) = (smelter("iron-plate", &data), smelter("copper-plate", &data));
        bus.add_module(&iron, Some("iron"), "smelting", None).unwrap();
        bus.add_module(&copper, Some("copper"), "smelting", None).unwrap();
        (bus, iron, copper)
    }

    fn rates(st: &BusState) -> Vec<(i64, String, f64, f64)> {
        let mut out: Vec<_> = st.lanes.iter().map(|l| (l.index, l.item.clone(), (l.supply * 1e6).round() / 1e6, (l.demand * 1e6).round() / 1e6)).collect();
        out.sort_by_key(|r| r.0);
        out
    }

    #[test]
    fn extending_trimmed_lane_bridges_foreign_detour_portals() {
        let data = crate::rules::gamedata::bundled();
        let items = ["iron-plate".to_string(), "copper-plate".to_string()];
        let mut bus = BusManager::create(
            0, 0, &items, "transport-belt", 6, 4, "small-electric-pole",
            &Default::default(), data.clone(), true,
        ).unwrap();
        bus.state.end_x = 30;
        let y0 = bus.state.geom().lane_row(0);
        let portal = make(&data, "underground-belt", 10, y0, S)
            .unwrap().ug_kind("input").role("bus-lane-detour");
        bus.state.lane_detours.insert(1, vec![LaneDetour {
            x0: 8, x1: 12, entities: vec![portal],
        }]);
        bus.state.lanes[0].key = Some("reserved".into());
        bus.state.taps.push(TapRec {
            lane: 0, x: 20, module: "furnace".into(), port: "iron-plate".into(),
            rate: 1.0, share_output: false,
        });
        let mut st = bus.state.clone();
        bus.extend_spine(&mut st).unwrap();
        bus.state = st;
        assert_eq!(bus.state.lane_gaps.get(&0), Some(&vec![(10, 10)]));
        let lay = bus.full_layout_of(&bus.state, true).unwrap();
        let at = |x: i64| -> Vec<(String, Option<String>)> {
            lay.entities.iter()
                .filter(|e| e.x == x && e.y == y0 && e.role == "bus-lane")
                .map(|e| (e.name.clone(), e.ug.clone()))
                .collect()
        };
        assert!(at(9).iter().any(|(name, ug)| name == "underground-belt" && ug.as_deref() == Some("input")));
        assert!(at(11).iter().any(|(name, ug)| name == "underground-belt" && ug.as_deref() == Some("output")));
        assert!(at(10).is_empty());
        assert!(!lay.collisions().iter().any(|(t, _, _)| *t == (10, y0)));
    }

    #[test]
    fn a_gap_can_cross_a_pipe_beside_another_lanes_tap() {
        let data = crate::rules::gamedata::bundled();
        let items = ["iron-plate".into(), "copper-plate".into()];
        let mut bus = BusManager::create(0, 0, &items, "transport-belt", 6, 4,
            "small-electric-pole", &Default::default(), data, true).unwrap();
        bus.state.end_x = 24;
        bus.state.taps.push(TapRec { lane: 0, x: 10, module: "furnace".into(),
            port: "iron-plate".into(), rate: 1.0, share_output: false });
        let before = bus.bus_entities(&bus.state, true).unwrap();
        bus.state.lane_gaps.insert(1, vec![(10, 10)]);
        let after = bus.bus_entities(&bus.state, true).unwrap();
        let y = bus.state.geom().lane_row(1);
        let diff = layout_diff(&Layout::with_entities(before), &Layout::with_entities(after));
        assert_eq!(diff.add.iter().map(|entity| (entity.x, entity.y, entity.ug.as_deref())).collect::<Vec<_>>(),
            [(9, y, Some("input")), (11, y, Some("output"))]);
        assert_eq!(diff.remove.iter().map(Entity::tile).collect::<Vec<_>>(), [(9, y), (10, y), (11, y)]);
        // lane_gaps roundtrips via JSON and stays omitted when empty.
        let encoded = bus.to_value();
        assert_eq!(encoded["lane_gaps"]["1"], json!([[10, 10]]));
        let decoded = BusManager::from_value(&encoded, bus.data.clone()).unwrap();
        assert_eq!(decoded.state.lane_gaps, bus.state.lane_gaps);
        let empty = BusManager::create(0, 0, &items, "transport-belt", 6, 4,
            "small-electric-pole", &Default::default(), bus.data.clone(), true).unwrap();
        assert!(empty.to_value().get("lane_gaps").is_none());
        // cross_candidates must avoid lane_gaps and their underground belt endpoints (a-1..=b+1).
        let (mut crossed, _, _) = two_smelters();
        let between = crossed.cross_candidates(&crossed.state);
        assert!(between.contains(&18), "{between:?}");
        crossed.state.lane_gaps.insert(0, vec![(18, 18)]);
        let after_cross = crossed.cross_candidates(&crossed.state);
        for c in 17..=19 {
            assert!(!after_cross.contains(&c), "col {c} should be excluded by lane_gaps: {after_cross:?}");
        }
    }

    #[test]
    fn quota_module_taps_share_shared_lanes_without_starving_downstream() {
        let data = crate::rules::gamedata::bundled();
        let items = ["iron-plate".into()];
        let supply = indexmap::IndexMap::from([("iron-plate".into(), 15.0)]);
        let mut bus = BusManager::create(0, 0, &items, "transport-belt", 6, 4,
            "small-electric-pole", &supply, data.clone(), true).unwrap();
        let mut quota_mod = production::layout("smelting", &serde_json::json!({
            "product": "steel-plate", "furnaces": 4, "furnace": "electric-furnace", "fuel": "",
            "modules": [], "beacons": false, "beacon_modules": [], "bus_inputs": true
        }), &data).unwrap();
        quota_mod.info.insert("quota".into(), json!(10));
        let res = bus.add_module(&quota_mod, Some("q1"), "smelting", None).unwrap();
        assert!(!res.taps.is_empty());
        assert!(res.taps.iter().all(|t| t.share_output));
        let lay = bus.full_layout().unwrap();
        assert!(lay.entities.iter().filter(|e| e.role == "bus-tap" && e.name == "splitter").all(|e| e.out_prio.is_none()));
    }

    #[test]
    fn keyed_depot_lane_honors_explicit_share_inputs_for_intermediate_consumers() {
        let data = crate::rules::gamedata::bundled();
        let items = ["iron-plate".into()];
        let supply = indexmap::IndexMap::from([("iron-plate".into(), 15.0)]);
        let mut bus = BusManager::create(
            0, 0, &items, "transport-belt", 6, 4, "small-electric-pole", &supply, data.clone(), true,
        ).unwrap();
        bus.state.lanes.push(Lane {
            index: 1,
            item: "transport-belt".into(),
            fc: 0,
            from_west: true,
            supply: 1.0,
            demand: 0.0,
            key: Some("p18:platform:transport-belt".into()),
            to_end: false,
            quota: false,
        });
        let mut mid = Layout::default();
        mid.place(&data, "transport-belt", 0, 0, S, "").unwrap();
        mid.ports.push(Port {
            kind: "in".into(),
            items: vec!["transport-belt".into()],
            x: 0,
            y: 0,
            d: S,
            rate: 0.05,
            name: "in_tb".into(),
            split: Default::default(),
            external: false,
        });
        mid.info.insert("share_inputs".into(), json!(true));
        mid.info.insert("tap_keys".into(), json!({"transport-belt": "p18:platform:transport-belt"}));
        let mid_res = bus.add_module(&mid, Some("p18:s66-splitter"), "module", None).unwrap();
        assert_eq!(mid_res.taps.len(), 1);
        assert!(mid_res.taps[0].share_output, "intermediate consumer with share_inputs must share keyed lane");

        let mut dep = Layout::default();
        dep.place(&data, "transport-belt", 0, 0, S, "").unwrap();
        dep.ports.push(Port {
            kind: "in".into(),
            items: vec!["transport-belt".into()],
            x: 0,
            y: 0,
            d: S,
            rate: 0.05,
            name: "transport-belt".into(),
            split: Default::default(),
            external: false,
        });
        dep.info.insert("tap_keys".into(), json!({"transport-belt": "p18:platform:transport-belt"}));
        let dep_res = bus.add_module(&dep, Some("p18:s75-depot"), "depot", None).unwrap();
        assert_eq!(dep_res.taps.len(), 1);
        assert!(!dep_res.taps[0].share_output, "terminal depot tap keeps priority on keyed lane");
    }

    #[test]
    fn imported_lane_is_separate_from_a_lane_a_module_feeds() {
        let (mut bus, _, _) = two_smelters();
        let lanes = bus.state.lanes.len();
        // iron-ore already comes in from outside: the import only adds supply.
        let ore = bus.add_lane("iron-ore", 2.0).unwrap();
        assert_eq!((bus.state.lanes.len(), ore.index, ore.supply), (lanes, 0, 17.0));
        // iron-plate is made here, so the import gets a lane of its own at the head.
        let produced = bus.state.lanes.iter().find(|l| l.item == "iron-plate").unwrap().clone();
        let plate = bus.add_lane("iron-plate", 1.0).unwrap();
        assert_eq!(bus.state.lanes.len(), lanes + 1);
        assert!(plate.from_west && plate.index != produced.index && plate.supply == 1.0);
        assert_eq!(bus.state.lanes.iter().find(|l| l.index == produced.index).unwrap().supply, produced.supply);
    }

    #[test]
    fn processed_smelting_connects_iron_and_coal_to_both_banks() {
        let data = crate::rules::gamedata::bundled();
        let items = ["iron-plate".into(), "coal".into()];
        let supply = indexmap::IndexMap::from([("iron-plate".into(), 6.0), ("coal".into(), 1.0)]);
        let mut bus = BusManager::create(0, 0, &items, "transport-belt", 6, 4,
            "small-electric-pole", &supply, data.clone(), true).unwrap();
        let layout = production::layout("smelting", &serde_json::json!({
            "product":"steel-plate","furnaces":8,"furnace":"stone-furnace","fuel":"coal",
            "modules":[],"beacons":false,"beacon_modules":[],"bus_inputs":true
        }), &data).unwrap();
        let result = bus.add_module(&layout, Some("steel"), "smelting", None).unwrap();
        assert!(result.module.external.is_empty());
        assert_eq!(result.taps.len(), 4);
        assert_eq!(bus.state.taps.iter().filter(|tap| tap.lane == 0).count(), 2);
        assert_eq!(bus.state.taps.iter().filter(|tap| tap.lane == 1).count(), 2);
        assert!(bus.validate(&bus.state).ok());
    }

    /// Demolishing a module and rebuilding it in the slot it left must give back exactly
    /// the bus that was there before, for a module in the middle and for the last one.
    #[test]
    fn demolish_then_rebuild_in_place_restores_the_bus() {
        for (victim, pick) in [("iron", 0usize), ("copper", 1)] {
            let (mut bus, iron, copper) = two_smelters();
            let layout = [&iron, &copper][pick];
            let before = bus.full_layout().unwrap();
            let lanes = rates(&bus.state);
            let slot = bus.state.module(victim).unwrap().x;

            let removed = bus.remove_module(victim).unwrap();
            assert!(removed.diff.remove.iter().any(|e| e.name == "electric-furnace"));
            assert!(bus.state.module(victim).is_none());
            assert!(bus.state.taps.iter().all(|t| t.module != victim));
            assert!(bus.state.feeds.iter().all(|f| f.module != victim));
            assert!(bus.state.routes.iter().all(|r| r.module != victim));
            assert!(bus.validate(&bus.state).ok());
            assert_eq!(removed.dropped_lanes.len(), 1, "{victim}");
            assert_eq!(removed.dropped_lanes[0].item, format!("{victim}-plate"));
            if victim == "iron" {
                assert_eq!(bus.free_slots(&bus.state, layout.size().0), vec![slot]);
            } else {
                assert!(bus.free_slots(&bus.state, layout.size().0).is_empty());
            }

            bus.add_module(layout, Some(victim), "smelting", Some(slot)).unwrap();
            let after = bus.full_layout().unwrap();
            let diff = layout_diff(&before, &after);
            assert!(diff.add.is_empty() && diff.remove.is_empty(), "{victim}: {diff:?}");
            assert_eq!(rates(&bus.state), lanes, "{victim}");
        }
    }

    /// A burner smelter that starts its lane while a later module takes from that lane cannot
    /// be demolished, but it can be rebuilt as a one-column electric smelter in its own slot
    /// without moving the lane or touching the other module. A burner line that takes from
    /// the bus loses its fuel taps.
    #[test]
    fn burner_lane_head_is_rebuilt_electric_in_its_own_slot() {
        let data = crate::rules::gamedata::bundled();
        let items = ["coal".to_string()];
        let supply = indexmap::IndexMap::from([("coal".to_string(), 6.0)]);
        let mut bus = BusManager::create(0, 0, &items, "transport-belt", 6, 4, "small-electric-pole", &supply, data.clone(), true).unwrap();
        let smelt = |product: &str, furnace: &str, n: i64, bus_inputs: bool, one_side: bool| {
            production::layout("smelting", &json!({
                "product": product, "furnaces": n, "furnace": furnace, "fuel": "coal", "modules": [],
                "beacons": false, "beacon_modules": [], "bus_inputs": bus_inputs, "one_side": one_side
            }), &data).unwrap()
        };
        bus.add_module(&smelt("iron-plate", "steel-furnace", 6, false, false), Some("iron"), "smelting", None).unwrap();
        bus.add_module(&smelt("steel-plate", "stone-furnace", 4, true, false), Some("steel"), "smelting", None).unwrap();
        assert!(BusManager::new(bus.state.clone(), data.clone()).remove_module("iron").is_err(), "the lane head with a user cannot simply come off");
        let fcs = |st: &BusState| st.lanes.iter().map(|l| (l.index, l.item.clone(), l.fc)).collect::<Vec<_>>();
        let (lanes0, feeds0) = (fcs(&bus.state), bus.state.feeds.clone());
        let steel0 = (bus.state.module("steel").unwrap().clone(), bus.state.taps.iter().filter(|t| t.module == "steel").cloned().collect::<Vec<_>>());
        let steel_routes: Vec<_> = bus.state.routes.iter().filter(|r| r.module == "steel").cloned().collect();

        let r = bus.replace_module("iron", &smelt("iron-plate", "electric-furnace", 6, false, true)).unwrap();
        assert_eq!((r.module.id.as_str(), r.module.x, r.module.y), ("iron", r.old.x, r.old.y));
        assert!(r.module.width <= r.old.width, "{} > {}", r.module.width, r.old.width);
        assert_eq!(fcs(&bus.state), lanes0);
        assert_eq!(bus.state.feeds, feeds0);
        assert_eq!(bus.state.module("steel").unwrap(), &steel0.0);
        assert_eq!(bus.state.taps.iter().filter(|t| t.module == "steel").cloned().collect::<Vec<_>>(), steel0.1);
        assert_eq!(bus.state.routes.iter().filter(|r| r.module == "steel").cloned().collect::<Vec<_>>(), steel_routes);
        let count = |es: &[Entity], name: &str| es.iter().filter(|e| e.name == name).count();
        assert_eq!((count(&r.diff.remove, "steel-furnace"), count(&r.diff.add, "electric-furnace")), (6, 6));
        let s = &steel0.0;
        assert!(r.diff.remove.iter().all(|e| !(s.x <= e.x && e.x < s.x + s.width && s.y <= e.y && e.y < s.y + s.height)));
        assert!(bus.validate(&bus.state).ok());
        assert_eq!(bus.state.module("iron").unwrap().external, vec!["in_a".to_string()]);

        let coal_taps = |st: &BusState| st.taps.iter().filter(|t| t.module == "steel" && st.lanes.iter().any(|l| l.index == t.lane && l.item == "coal")).count();
        assert_eq!(coal_taps(&bus.state), 2);
        let r = bus.replace_module("steel", &smelt("steel-plate", "electric-furnace", 4, true, true)).unwrap();
        assert_eq!(coal_taps(&bus.state), 0);
        assert_eq!(bus.state.taps.iter().filter(|t| t.module == "steel").map(|t| t.port.as_str()).collect::<Vec<_>>(), vec!["in_a"]);
        assert_eq!(r.warnings.iter().filter(|w| w.contains("不再从车道")).count(), 3, "{:?}", r.warnings);
        assert!(bus.validate(&bus.state).ok());
    }

    #[test]
    fn demolish_unknown_module_lists_the_known_ones() {
        let (mut bus, _, _) = two_smelters();
        let err = bus.remove_module("nope").unwrap_err().to_string();
        assert!(err.contains("iron") && err.contains("copper"), "{err}");
    }

    #[test]
    fn detached_gas_sink_allows_subsequent_bus_modules_while_enforcing_internal_power() {
        let (mut bus, iron, _) = two_smelters();
        let plant = Entity::new("chemical-plant", 40, 120, 3, 3, N).role("gas-sink");
        let pole = Entity::new("small-electric-pole", 43, 121, 1, 1, N).role("power");
        let mut info = crate::core::Map::new();
        info.insert("detached".into(), json!(true));
        info.insert("parent_module".into(), json!("p10:s1-chemical"));
        bus.state.detached.push(ModuleRec {
            id: "p10:s1-chemical:gas-sink".into(),
            name: "gas-sink:p10:s1-chemical".into(),
            kind: "gas_sink".into(),
            x: 40,
            y: 120,
            width: 4,
            height: 3,
            entities: vec![plant.clone(), pole.clone()],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: info.clone(),
        });

        // 1) Remote healthy detached gas_sink (externally linked via power::link_anchors) must
        //    keep bus validation green and allow adding subsequent Stage 10+ bus modules.
        let rep = bus.validate(&bus.state);
        assert!(rep.ok(), "healthy detached gas_sink should validate: {rep:?}");
        assert_eq!(rep.power.components, 1);
        let added = bus
            .add_module(&iron, Some("p12:s1-extra-smelter"), "smelting", None)
            .expect("adding a bus module with detached gas_sink present must succeed");
        assert!(added.report.ok());
        assert_eq!(added.report.power.components, 1);

        // 2) An unpowered consumer inside detached gas_sink must still fail validation.
        bus.state.detached[0].entities = vec![plant.clone()];
        let rep_unpowered = bus.validate(&bus.state);
        assert!(!rep_unpowered.ok(), "unpowered detached gas_sink must fail");
        assert!(
            !rep_unpowered.power.unpowered.is_empty(),
            "unpowered tile inside detached gas_sink must be reported: {rep_unpowered:?}"
        );

        // 3) Internally disconnected poles inside detached gas_sink must still fail validation.
        let far_pole = Entity::new("small-electric-pole", 60, 121, 1, 1, N).role("power");
        bus.state.detached[0].entities = vec![plant.clone(), pole.clone(), far_pole];
        let rep_split = bus.validate(&bus.state);
        assert!(!rep_split.ok(), "split detached gas_sink pole network must fail");
        assert!(
            rep_split.issues.iter().any(|i| i.kind == "gas_sink_power"),
            "expected gas_sink_power issue: {rep_split:?}"
        );

        // 4) Non-gas_sink detached modules remain strictly checked against the main bus grid.
        bus.state.detached[0].kind = "other".into();
        bus.state.detached[0].entities = vec![plant, pole];
        let rep_other = bus.validate(&bus.state);
        assert!(!rep_other.ok(), "non-gas_sink isolated detached module must still fail");
        assert_eq!(rep_other.power.components, 2);
    }

    #[test]
    fn trimmed_exhausted_feed_opens_new_lane_instead_of_backfilling_dead_belt() {
        let (mut bus, iron, _) = two_smelters();
        assert!(bus.state.trim_shared);
        let old_lane_idx = bus.state.lane_of("iron-plate").unwrap();
        let old_lane_num = bus.state.lanes[old_lane_idx].index;
        // Mark the early trimmed iron-plate lane completely exhausted (spare == 0) far west.
        bus.state.lanes[old_lane_idx].demand = bus.state.lanes[old_lane_idx].supply;
        let old_end = bus.state.key_end(&bus.state.lanes[old_lane_idx]);
        let far_x = old_end + 48;

        let added = bus
            .add_module(&iron, Some("iron-far"), "smelting", Some(far_x))
            .expect("adding east producer should open a fresh lane instead of backfilling");
        assert!(added.report.ok());
        assert_eq!(added.new_lanes.len(), 1, "exhausted trimmed lane must not be backfilled");
        let new_lane = &added.new_lanes[0];
        assert_eq!(new_lane.item, "iron-plate");
        assert_ne!(new_lane.index, old_lane_num);
        assert!(
            new_lane.fc >= far_x - SEARCH_SPAN,
            "new lane fc={} should start near far_x={far_x}",
            new_lane.fc
        );
        let old_after = bus.state.lanes.iter().find(|l| l.index == old_lane_num).unwrap();
        assert_eq!(
            bus.state.key_end(old_after),
            old_end,
            "old exhausted trimmed lane must not be extended east"
        );
    }

    #[test]
    fn avoid_lanes_skips_blocked_trimmed_lanes_for_both_feed_and_tap() {
        let (mut bus, iron, _) = two_smelters();
        let data = bus.data.clone();
        // 1) Feed path: non-exhausted trimmed lane with spare > 0 in avoid_lanes must be skipped
        //    and a fresh lane opened instead.
        let l1_idx = bus.state.lane_of("iron-plate").unwrap();
        let l1_num = bus.state.lanes[l1_idx].index;
        bus.state.lanes[l1_idx].supply = 6.0;
        bus.state.lanes[l1_idx].demand = 2.0; // spare = 4.0 > 0
        let l1_end = bus.state.key_end(&bus.state.lanes[l1_idx]);
        let feed_x = l1_end + 44;

        let feed_res = bus
            .add_module_avoiding(&iron, Some("iron-2"), "smelting", Some(feed_x), &HashSet::from([l1_num]))
            .expect("avoid_lanes on feed should skip blocked trimmed lane and open a new one");
        assert_eq!(feed_res.new_lanes.len(), 1);
        let l2_num = feed_res.new_lanes[0].index;
        assert_ne!(l2_num, l1_num);
        assert_eq!(
            bus.state.key_end(bus.state.lanes.iter().find(|l| l.index == l1_num).unwrap()),
            l1_end
        );

        // 2) Tap path: l1 has HIGHER spare (10.0) than l2 (2.0), so normally l1 would win;
        //    with l1 in avoid_lanes, connect_tap_any must choose unobstructed l2 instead.
        let l1_pos = bus.state.lane_idx(l1_num).unwrap();
        let l2_pos = bus.state.lane_idx(l2_num).unwrap();
        bus.state.lanes[l1_pos].supply = 12.0;
        bus.state.lanes[l1_pos].demand = 2.0; // spare = 10.0
        bus.state.lanes[l2_pos].supply = 4.0;
        bus.state.lanes[l2_pos].demand = 2.0; // spare = 2.0

        let steel = production::layout(
            "smelting",
            &serde_json::json!({
                "product": "steel-plate",
                "furnaces": 4,
                "furnace": "electric-furnace",
                "fuel": "",
                "modules": [],
                "beacons": false,
                "beacon_modules": [],
                "bus_inputs": true,
                "belt": "transport-belt",
                "inserter": "inserter",
                "pole": "small-electric-pole"
            }),
            &data,
        )
        .unwrap();
        let tap_x = bus.next_slot_x(&bus.state, steel.size().0) + 12;
        let tap_res = bus
            .add_module_avoiding(&steel, Some("steel-1"), "smelting", Some(tap_x), &HashSet::from([l1_num]))
            .expect("avoid_lanes on tap should route to unobstructed l2");
        assert!(tap_res.report.ok());
        assert!(
            tap_res.taps.iter().all(|t| t.lane == l2_num),
            "expected all taps on unobstructed lane {l2_num}, got {:?}",
            tap_res.taps
        );
        assert_eq!(
            bus.state.key_end(bus.state.lanes.iter().find(|l| l.index == l1_num).unwrap()),
            l1_end,
            "blocked lane l1 must remain unextended"
        );

        // 3) Fallback safety: when ALL lanes of an item are in avoid_lanes, connect_tap_any
        //    must still fall back rather than panicking.
        let tap_x2 = bus.next_slot_x(&bus.state, steel.size().0);
        let fallback = bus.add_module_avoiding(
            &steel,
            Some("steel-fallback"),
            "smelting",
            Some(tap_x2),
            &HashSet::from([l1_num, l2_num]),
        );
        assert!(fallback.is_ok(), "sole/all-avoided tap must still fall back cleanly");
    }

    #[test]
    fn v83_landing_pad_lossless_upgrade_and_stage12_to_15_labs_on_bus() {
        use crate::geometry::templates::landing::{build_landing, LandingSpec};
        use indexmap::IndexMap;

        let data = crate::rules::gamedata::bundled_space_age();
        let nauvis_packs = vec![
            "automation-science-pack".to_string(),
            "logistic-science-pack".to_string(),
            "military-science-pack".to_string(),
            "chemical-science-pack".to_string(),
            "production-science-pack".to_string(),
            "utility-science-pack".to_string(),
        ];
        let supply: IndexMap<String, f64> =
            nauvis_packs.iter().map(|p| (p.clone(), 2.0)).collect();
        // Match real v83-nauvis-world-1826.json.gz bus-nauvis-orbit geometry:
        // x0=-61, B=-244, corridor=6 (slot_y=-238), trim_shared=true, meter_out=true.
        let mut bus = BusManager::create(
            -61,
            -244,
            &nauvis_packs,
            "transport-belt",
            6,
            4,
            "small-electric-pole",
            &supply,
            data.clone(),
            true,
        )
        .unwrap();
        bus.state.meter_out = true;

        // Place v83-style single-export landing pad (only space-science-pack on west side).
        let landing_lay = build_landing(&LandingSpec::new("space-science-pack", 0.25), &data).unwrap();
        let added_pad = bus
            .add_module(&landing_lay, Some("p10:s63-landing"), "landing", Some(0))
            .expect("initial landing pad must place cleanly");
        assert!(added_pad.report.ok());
        let pad_ent = bus
            .state
            .module("p10:s63-landing")
            .unwrap()
            .entities
            .iter()
            .find(|e| e.name == "cargo-landing-pad")
            .unwrap();
        assert!(
            pad_ent.y >= bus.state.geom().slot_y() + 2,
            "bus landing pad must keep >=2 clear north rows: pad_y={}, slot_y={}",
            pad_ent.y,
            bus.state.geom().slot_y()
        );

        // Sequentially upgrade p10:s63-landing in place for ALL 5 Stage 12-15 imports.
        let imports = [
            "metallurgic-science-pack",
            "electromagnetic-science-pack",
            "holmium-plate",
            "agricultural-science-pack",
            "cryogenic-science-pack",
        ];
        for item in imports {
            let up = bus
                .add_landing_export(
                    "p10:s63-landing",
                    item,
                    0.5,
                    "fast-inserter",
                    "small-electric-pole",
                )
                .unwrap_or_else(|e| panic!("add_landing_export({item}) failed: {e}"));
            assert!(up.report.ok(), "{item}: {:?}", up.report);
            assert_eq!(up.report.power.components, 1, "{item} must stay on single power grid");
            assert!(up.diff.remove.is_empty(), "{item} upgrade must be 100% lossless");
            assert!(!up.diff.add.is_empty(), "{item} upgrade must add unloader entities");
            assert_eq!(up.new_lanes.len(), 1, "{item} must open 1 bus lane");
            assert_eq!(up.new_lanes[0].item, item);
        }
        // Idempotent repeat call must produce empty diff and 0 new lanes.
        let repeat = bus
            .add_landing_export(
                "p10:s63-landing",
                "metallurgic-science-pack",
                0.5,
                "fast-inserter",
                "small-electric-pole",
            )
            .unwrap();
        assert!(repeat.diff.add.is_empty() && repeat.diff.remove.is_empty() && repeat.new_lanes.is_empty());
        // Spoilage purge arm + steel-chest must be attached once agricultural-science-pack is added.
        let pad_mod = bus.state.module("p10:s63-landing").unwrap();
        assert!(pad_mod.entities.iter().any(|e| e.filter.as_deref() == Some("spoilage")));
        assert!(pad_mod.entities.iter().any(|e| e.name == "steel-chest" && e.role == "spoilage"));

        // Place Stage 12 (5-pack), Stage 14 (10-pack), and Stage 15 (11-pack) 8-lab arrays onto
        // this exact upgraded bus and verify every pack taps cleanly with 0 external ports.
        let lab_stages: [(&str, &[&str]); 3] = [
            (
                "p12:labs-5",
                &[
                    "automation-science-pack",
                    "logistic-science-pack",
                    "chemical-science-pack",
                    "space-science-pack",
                    "metallurgic-science-pack",
                ],
            ),
            (
                "p14:labs-10",
                &[
                    "automation-science-pack",
                    "logistic-science-pack",
                    "military-science-pack",
                    "chemical-science-pack",
                    "production-science-pack",
                    "utility-science-pack",
                    "space-science-pack",
                    "metallurgic-science-pack",
                    "electromagnetic-science-pack",
                    "agricultural-science-pack",
                ],
            ),
            (
                "p15:labs-11",
                &[
                    "automation-science-pack",
                    "logistic-science-pack",
                    "military-science-pack",
                    "chemical-science-pack",
                    "production-science-pack",
                    "utility-science-pack",
                    "space-science-pack",
                    "metallurgic-science-pack",
                    "electromagnetic-science-pack",
                    "agricultural-science-pack",
                    "cryogenic-science-pack",
                ],
            ),
        ];
        for (mid, packs) in lab_stages {
            let rates: serde_json::Map<String, serde_json::Value> =
                packs.iter().map(|p| ((*p).to_string(), json!(0.2))).collect();
            let lab_lay = production::layout(
                "lab_chain",
                &json!({
                    "labs": 8,
                    "packs": packs,
                    "rates": rates,
                    "belt": "transport-belt",
                    "inserter": "fast-inserter",
                    "chain_inserter": "fast-inserter",
                    "pole": "small-electric-pole",
                }),
                &data,
            )
            .unwrap();
            let placed = bus
                .add_module(&lab_lay, Some(mid), "lab_chain", None)
                .unwrap_or_else(|e| panic!("placing {mid} failed: {e}"));
            assert!(placed.report.ok(), "{mid}: {:?}", placed.report);
            assert_eq!(placed.report.power.components, 1);
            assert!(
                placed.module.external.is_empty(),
                "{mid} had unconnected external ports: {:?}",
                placed.module.external
            );
            assert_eq!(placed.taps.len(), packs.len(), "{mid} tap count");
        }

        // Optional verification against a literal formal-run ledger BusState JSON when provided via env.
        if let Ok(path) = std::env::var("FAI_V83_BUS_JSON") {
            let raw = std::fs::read_to_string(&path).expect("read FAI_V83_BUS_JSON");
            let state: BusState = serde_json::from_str(&raw).expect("parse v83 BusState");
            let mut live_bus = BusManager::new(state, data.clone());
            for item in imports {
                let up = live_bus
                    .add_landing_export("p10:s63-landing", item, 0.5, "fast-inserter", "small-electric-pole")
                    .unwrap_or_else(|e| panic!("live v83 add_landing_export({item}) failed: {e}"));
                assert!(up.report.ok(), "live v83 {item}: {:?}", up.report);
                assert_eq!(up.report.power.components, 1);
                assert!(up.diff.remove.is_empty());
            }
            for extra_pack in [
                "automation-science-pack",
                "logistic-science-pack",
                "chemical-science-pack",
                "military-science-pack",
                "production-science-pack",
                "utility-science-pack",
            ] {
                if live_bus.state.lane_of(extra_pack).is_none() {
                    live_bus.add_lane(extra_pack, 1.0).unwrap();
                }
            }
            for (mid, packs) in lab_stages {
                let rates: serde_json::Map<String, serde_json::Value> =
                    packs.iter().map(|p| ((*p).to_string(), json!(0.2))).collect();
                let lab_lay = production::layout(
                    "lab_chain",
                    &json!({
                        "labs": 8,
                        "packs": packs,
                        "rates": rates,
                        "belt": live_bus.state.belt_now(),
                        "inserter": "fast-inserter",
                        "chain_inserter": "fast-inserter",
                        "pole": live_bus.state.pole.clone(),
                    }),
                    &data,
                )
                .unwrap();
                let placed = live_bus
                    .add_module(&lab_lay, Some(&format!("live-{mid}")), "lab_chain", None)
                    .unwrap_or_else(|e| panic!("live v83 placing {mid} failed: {e}"));
                assert!(placed.report.ok(), "live v83 {mid}: {:?}", placed.report);
                assert_eq!(placed.report.power.components, 1);
                assert!(placed.module.external.is_empty(), "live v83 {mid} external: {:?}", placed.module.external);
            }
        }
    }

    #[test]
    fn post_p12_landing_pad_lossless_six_item_upgrade_and_labs_on_63_lane_bus() {
        use crate::geometry::templates::landing::{build_landing, LandingSpec};
        use indexmap::IndexMap;

        let data = crate::rules::gamedata::bundled_space_age();
        let all_six_imports = [
            "metallurgic-science-pack",
            "electromagnetic-science-pack",
            "holmium-plate",
            "agricultural-science-pack",
            "cryogenic-science-pack",
            "carbon-fiber",
        ];

        // 1) Synthetic 63-lane post-p12 buses across all 4 lane-group alignments (mod 4 = 0..3):
        //    Verify all 6 Stage 12-15 imports (4 alien packs + holmium-plate + carbon-fiber)
        //    upgrade p10:s63-landing in place with ZERO removals even when every exported lane
        //    is immediately extended east to downstream labs/factories before the next export.
        for extra_pad_lanes in 0..4usize {
            let mut init_items: Vec<String> = vec![
                "automation-science-pack".into(),
                "logistic-science-pack".into(),
                "military-science-pack".into(),
                "chemical-science-pack".into(),
                "production-science-pack".into(),
                "utility-science-pack".into(),
            ];
            while init_items.len() < 44 {
                init_items.push(format!("p12-filler-{}", init_items.len()));
            }
            let supply: IndexMap<String, f64> = init_items.iter().map(|p| (p.clone(), 1.0)).collect();
            let mut bus = BusManager::create(
                -61,
                -244,
                &init_items,
                "transport-belt",
                6,
                4,
                "small-electric-pole",
                &supply,
                data.clone(),
                true,
            )
            .unwrap();
            bus.state.meter_out = true;
            let landing_lay = build_landing(&LandingSpec::new("space-science-pack", 0.25), &data).unwrap();
            let added_pad = bus
                .add_module(&landing_lay, Some("p10:s63-landing"), "landing", Some(0))
                .expect("initial landing pad must place cleanly");
            assert!(added_pad.report.ok(), "{:?}", added_pad.report);
            // Place p12-equivalent 4-pack 8-lab array east of the landing pad before upgrading.
            let p12_packs = [
                "automation-science-pack",
                "logistic-science-pack",
                "chemical-science-pack",
                "space-science-pack",
            ];
            let p12_rates: serde_json::Map<String, serde_json::Value> =
                p12_packs.iter().map(|p| ((*p).to_string(), json!(0.1333))).collect();
            let p12_labs = production::layout(
                "lab_chain",
                &json!({
                    "labs": 8,
                    "packs": p12_packs,
                    "rates": p12_rates,
                    "belt": "transport-belt",
                    "inserter": "fast-inserter",
                    "chain_inserter": "fast-inserter",
                    "pole": "small-electric-pole",
                }),
                &data,
            )
            .unwrap();
            let placed_p12 = bus
                .add_module(&p12_labs, Some("p12:s29-labs"), "lab_chain", None)
                .expect("p12:s29-labs must place cleanly");
            assert!(placed_p12.report.ok(), "{:?}", placed_p12.report);
            // Add downstream east-only lanes (like p12's lanes 45..62, spaced across modules) to hit all 4 mod-4 alignments.
            let pad_east = bus.state.end_x.max(40);
            for k in 0..(18 + extra_pad_lanes) {
                let idx = bus.state.next_lane_index();
                let col = pad_east + 4 + (k as i64) * 4;
                bus.state.lanes.push(Lane {
                    index: idx,
                    item: format!("east-only-p12-{k}"),
                    fc: col,
                    from_west: false,
                    supply: 0.2,
                    demand: 0.0,
                    key: None,
                    to_end: false,
                    quota: false,
                });
                bus.state.feeds.push(FeedRec {
                    lane: idx,
                    c: col,
                    module: "p12:s29-labs".into(),
                    port: format!("east-feed-{k}"),
                    rate: 0.2,
                });
            }
            let lanes0 = bus.state.lanes.len();
            for item in all_six_imports {
                let up = bus
                    .add_landing_export(
                        "p10:s63-landing",
                        item,
                        0.5,
                        "fast-inserter",
                        "small-electric-pole",
                    )
                    .unwrap_or_else(|e| panic!("align={extra_pad_lanes} add_landing_export({item}) failed: {e}"));
                assert!(
                    up.diff.remove.is_empty(),
                    "align={extra_pad_lanes} {item}: expected 0 removals, got {:?}",
                    up.diff.remove
                );
                assert!(up.report.ok(), "align={extra_pad_lanes} {item}: validate failed: {:?}", up.report);
                assert!(up.report.collisions.is_empty(), "align={extra_pad_lanes} {item}: collisions: {:?}", up.report.collisions);
                assert_eq!(up.report.power.components, 1, "align={extra_pad_lanes} {item}: power components != 1");
                assert_eq!(up.new_lanes.len(), 1, "align={extra_pad_lanes} {item}: expected 1 new lane");
                assert_eq!(up.new_lanes[0].item, item);
                // Extend each exported lane east immediately (interleaved Stage 12->13->14->15 consumer).
                let li = bus.state.lane_of(item).unwrap();
                bus.state.lanes[li].to_end = true;
                bus.state.lanes[li].demand = 0.25;
            }
            assert_eq!(bus.state.lanes.len(), lanes0 + 6);
        }

        // 2) Literal post-p12 formal-run ledger verification when FAI_POST_P12_BUS_JSON is provided.
        if let Ok(path) = std::env::var("FAI_POST_P12_BUS_JSON") {
            let raw = std::fs::read_to_string(&path).expect("read FAI_POST_P12_BUS_JSON");
            let state: BusState = serde_json::from_str(&raw).expect("parse post-p12 BusState");
            let lanes_before = state.lanes.len();
            assert!(lanes_before >= 63, "expected post-p12 bus with >=63 lanes, got {lanes_before}");
            assert!(state.module("p10:s63-landing").is_some(), "missing p10:s63-landing");
            assert!(state.module("p12:s29-labs").is_some(), "missing p12:s29-labs");

            // 2a) Interleaved Stage 12->13->14->15 starting directly from post-p12 (63 lanes):
            //     every exported lane is extended east before the next import is added.
            let mut interleaved = BusManager::new(state.clone(), data.clone());
            for item in all_six_imports {
                let up = interleaved
                    .add_landing_export(
                        "p10:s63-landing",
                        item,
                        0.5,
                        "fast-inserter",
                        "small-electric-pole",
                    )
                    .unwrap_or_else(|e| panic!("interleaved live post-p12 add_landing_export({item}) failed: {e}"));
                assert!(
                    up.diff.remove.is_empty(),
                    "interleaved live post-p12 {item}: expected 0 removals, got {:?}",
                    up.diff.remove
                );
                assert!(up.report.ok(), "interleaved live post-p12 {item}: {:?}", up.report);
                assert!(up.report.collisions.is_empty());
                assert_eq!(up.report.power.components, 1);
                if let Some(li) = interleaved.state.lane_of(item) {
                    interleaved.state.lanes[li].to_end = true;
                    interleaved.state.lanes[li].demand = 0.25;
                }
            }

            // 2b) Stage 14/15 full alignment: military/production/utility lanes added first (66 lanes)
            //     followed by all 6 landing exports + Stage 12 (5-pack) and Stage 15 (11-pack) 8-lab chains.
            let mut live_bus = BusManager::new(state, data.clone());
            for extra_pack in [
                "military-science-pack",
                "production-science-pack",
                "utility-science-pack",
            ] {
                if live_bus.state.lane_of(extra_pack).is_none() {
                    live_bus.add_lane(extra_pack, 0.5).unwrap();
                }
            }
            for item in all_six_imports {
                let up = live_bus
                    .add_landing_export(
                        "p10:s63-landing",
                        item,
                        0.5,
                        "fast-inserter",
                        "small-electric-pole",
                    )
                    .unwrap_or_else(|e| panic!("live post-p12 add_landing_export({item}) failed: {e}"));
                assert!(
                    up.diff.remove.is_empty(),
                    "live post-p12 {item}: non-empty diff.remove ({:?})",
                    up.diff.remove
                );
                assert!(up.report.ok(), "live post-p12 {item}: report failed: {:?}", up.report);
                assert!(up.report.collisions.is_empty(), "live post-p12 {item}: collisions: {:?}", up.report.collisions);
                assert_eq!(up.report.power.components, 1, "live post-p12 {item}: power.components != 1");
                assert_eq!(up.new_lanes.len(), 1, "live post-p12 {item}: new_lanes != 1");
                assert_eq!(up.new_lanes[0].item, item);
            }
            // Idempotent re-run on carbon-fiber must emit 0 adds and 0 removes.
            let idem = live_bus
                .add_landing_export(
                    "p10:s63-landing",
                    "carbon-fiber",
                    0.5,
                    "fast-inserter",
                    "small-electric-pole",
                )
                .unwrap();
            assert!(idem.diff.add.is_empty() && idem.diff.remove.is_empty() && idem.new_lanes.is_empty());
            assert!(idem.report.ok() && idem.report.power.components == 1);

            // Verify Stage 12 (5-pack) and Stage 15 (11-pack) 8-lab chains place cleanly east of p12:s29-labs.
            for extra_pack in [
                "military-science-pack",
                "production-science-pack",
                "utility-science-pack",
            ] {
                if live_bus.state.lane_of(extra_pack).is_none() {
                    live_bus.add_lane(extra_pack, 0.5).unwrap();
                }
            }
            for (mid, packs) in [
                (
                    "post-p12-s12-labs-5",
                    vec![
                        "automation-science-pack",
                        "logistic-science-pack",
                        "chemical-science-pack",
                        "space-science-pack",
                        "metallurgic-science-pack",
                    ],
                ),
                (
                    "post-p12-s15-labs-11",
                    vec![
                        "automation-science-pack",
                        "logistic-science-pack",
                        "military-science-pack",
                        "chemical-science-pack",
                        "production-science-pack",
                        "utility-science-pack",
                        "space-science-pack",
                        "metallurgic-science-pack",
                        "electromagnetic-science-pack",
                        "agricultural-science-pack",
                        "cryogenic-science-pack",
                    ],
                ),
            ] {
                let rates: serde_json::Map<String, serde_json::Value> =
                    packs.iter().map(|p| ((*p).to_string(), json!(0.1333))).collect();
                let lab_lay = production::layout(
                    "lab_chain",
                    &json!({
                        "labs": 8,
                        "packs": packs,
                        "rates": rates,
                        "belt": live_bus.state.belt_now(),
                        "inserter": "fast-inserter",
                        "chain_inserter": "fast-inserter",
                        "pole": live_bus.state.pole.clone(),
                    }),
                    &data,
                )
                .unwrap();
                let placed = live_bus
                    .add_module(&lab_lay, Some(mid), "lab_chain", None)
                    .unwrap_or_else(|e| panic!("live post-p12 placing {mid} failed: {e}"));
                assert!(placed.report.ok(), "live post-p12 {mid}: {:?}", placed.report);
                assert!(placed.report.collisions.is_empty(), "live post-p12 {mid} collisions");
                assert_eq!(placed.report.power.components, 1, "live post-p12 {mid} power");
                assert!(placed.module.external.is_empty(), "live post-p12 {mid} external: {:?}", placed.module.external);
            }
        }
    }

    #[test]
    fn fully_subscribed_bus_prefers_highest_supply_lane_over_tiny_side_lane() {
        let data = crate::rules::gamedata::bundled();
        let items = ["processing-unit".into()];
        let supply = indexmap::IndexMap::from([("processing-unit".into(), 0.2167)]);
        let mut mgr = BusManager::create(
            0, 0, &items, "transport-belt", 6, 4, "small-electric-pole", &supply, data.clone(), true,
        )
        .unwrap();
        mgr.state.lanes[0].demand = 0.2167;
        mgr.state.lanes.push(Lane {
            index: 1,
            item: "processing-unit".into(),
            fc: 0,
            from_west: true,
            supply: 0.03333334,
            demand: 0.03333333,
            key: None,
            to_end: false,
            quota: false,
        });
        let mut lay = Layout::default();
        lay.place(&data, "transport-belt", 0, 0, S, "").unwrap();
        lay.ports.push(Port {
            name: "processing-unit".into(),
            kind: "in".into(),
            items: vec!["processing-unit".into()],
            x: 0,
            y: 0,
            d: S,
            rate: 0.15,
            external: false,
            split: Default::default(),
        });
        let res = mgr.add_module(&lay, Some("consumer"), "module", None).unwrap();
        assert_eq!(res.taps.len(), 1);
        assert_eq!(
            res.taps[0].lane, 0,
            "fully subscribed consumer must share the 0.2167/s main lane instead of the 0.033/s side lane"
        );
    }

    #[test]
    fn dormant_lane_gap_never_collides_with_tap_when_bus_extends_east() {
        let data = crate::rules::gamedata::bundled();
        let items = ["iron-ore".into()];
        let supply = indexmap::IndexMap::from([("iron-ore".into(), 2.5)]);
        let mut mgr = BusManager::create(
            0, 0, &items, "transport-belt", 6, 4, "small-electric-pole", &supply, data.clone(), true,
        )
        .unwrap();
        // Record a lane_gap east of the current bus end_x (dormant until a later module extends end_x).
        mgr.state.lane_gaps.insert(0, vec![(24, 26)]);
        let mut consumer = Layout::default();
        consumer.place(&data, "transport-belt", 0, 0, S, "").unwrap();
        consumer.ports.push(Port {
            name: "in".into(),
            kind: "in".into(),
            items: vec!["iron-ore".into()],
            x: 0,
            y: 0,
            d: S,
            rate: 1.0,
            external: false,
            split: Default::default(),
        });
        let r1 = mgr.add_module(&consumer, Some("c1"), "module", Some(24)).unwrap();
        assert_ne!(
            r1.taps[0].x, 23,
            "tap must avoid dormant lane_gap entry column a-1=23 so extending bus east never fails"
        );
        // Extending the bus past b+1=27 activates lane_gap (24,26) and must validate cleanly.
        let r2 = mgr.add_module(&consumer, Some("c2"), "module", Some(32)).unwrap();
        assert!(r2.report.ok(), "extending bus past lane_gap failed: {:?}", r2.report);
    }

    #[test]
    fn perishable_agricultural_science_lane_upgrades_to_fast_belt_on_yellow_bus() {
        let data = crate::rules::gamedata::bundled_space_age();
        let items = ["iron-plate".into(), "agricultural-science-pack".into()];
        let supply = indexmap::IndexMap::from([
            ("iron-plate".into(), 5.0),
            ("agricultural-science-pack".into(), 0.5),
        ]);
        let mut mgr = BusManager::create(
            0, 0, &items, "transport-belt", 6, 4, "small-electric-pole", &supply, data.clone(), true,
        )
        .unwrap();
        let mut consumer = Layout::default();
        consumer.place(&data, "transport-belt", 0, 0, S, "").unwrap();
        consumer.ports.push(Port {
            name: "in".into(),
            kind: "in".into(),
            items: vec!["agricultural-science-pack".into()],
            x: 0,
            y: 0,
            d: S,
            rate: 0.25,
            external: false,
            split: Default::default(),
        });
        let r = mgr.add_module(&consumer, Some("labs"), "lab_chain", None).unwrap();
        assert!(r.report.ok(), "fast agri lane on yellow bus failed: {:?}", r.report);
        let bus_ents = mgr.bus_entities(&mgr.state, true).unwrap();
        assert!(
            bus_ents.iter().any(|e| e.name == "fast-transport-belt"),
            "agricultural-science-pack lane must upgrade to fast-transport-belt"
        );
        assert!(
            bus_ents.iter().any(|e| e.name == "fast-splitter" && e.role == "bus-tap"),
            "agricultural-science-pack tap must use fast-splitter"
        );
        assert!(
            bus_ents.iter().any(|e| e.name == "transport-belt"),
            "non-perishable iron-plate lane must stay transport-belt"
        );
    }

    #[test]
    fn connect_feed_skips_avoided_unallocated_lane_index() {
        let data = crate::rules::gamedata::bundled();
        let items = ["iron-plate".into()];
        let supply = indexmap::IndexMap::from([("iron-plate".into(), 15.0)]);
        let mut mgr = BusManager::create(
            0, 0, &items, "transport-belt", 6, 4, "small-electric-pole", &supply, data.clone(), true,
        )
        .unwrap();
        let mut prod = Layout::default();
        prod.place(&data, "transport-belt", 0, 0, N, "").unwrap();
        prod.ports.push(Port {
            name: "out".into(),
            kind: "out".into(),
            items: vec!["battery".into()],
            x: 0,
            y: 0,
            d: N,
            rate: 1.0,
            external: false,
            split: Default::default(),
        });
        let avoid = HashSet::from([1i64]);
        let res = mgr
            .add_module_avoiding(&prod, Some("producer"), "module", None, &avoid)
            .unwrap();
        assert_eq!(res.new_lanes.len(), 1);
        assert_eq!(
            res.new_lanes[0].index, 2,
            "blocked unallocated lane 1 must be skipped in favor of lane 2"
        );
        assert!(res.report.ok(), "{:?}", res.report);

        let mut cons = Layout::default();
        cons.place(&data, "transport-belt", 0, 0, S, "").unwrap();
        cons.ports.push(Port {
            name: "in".into(),
            kind: "in".into(),
            items: vec!["battery".into()],
            x: 0,
            y: 0,
            d: S,
            rate: 0.5,
            external: false,
            split: Default::default(),
        });
        let res2 = mgr
            .add_module_avoiding(&cons, Some("consumer"), "module", None, &avoid)
            .unwrap();
        assert_eq!(res2.taps.len(), 1);
        assert_eq!(res2.taps[0].lane, 2);
        assert!(res2.report.ok(), "{:?}", res2.report);
    }

    #[test]
    fn landing_pad_filtered_export_satisfies_downstream_assembler_flow_validation() {
        let data = crate::rules::gamedata::bundled_space_age();
        let items: Vec<String> = [
            "steel-plate",
            "iron-gear-wheel",
            "processing-unit",
            "rocket-launcher",
        ]
        .iter()
        .map(|s| (*s).into())
        .collect();
        let supply: indexmap::IndexMap<String, f64> =
            items.iter().map(|s| (s.clone(), 5.0)).collect();
        let mut mgr = BusManager::create(
            0, 0, &items, "transport-belt", 6, 4, "small-electric-pole", &supply, data.clone(), true,
        )
        .unwrap();
        let pad_lay = crate::geometry::templates::production::layout(
            "landing",
            &serde_json::json!({
                "item": "space-science-pack",
                "rate": 0.25,
                "belt": "transport-belt",
                "inserter": "fast-inserter",
                "pole": "small-electric-pole",
            }),
            &data,
        )
        .unwrap();
        mgr.add_module(&pad_lay, Some("p10:landing"), "landing", None).unwrap();
        mgr.add_landing_export("p10:landing", "carbon-fiber", 0.5, "fast-inserter", "small-electric-pole")
            .unwrap();
        let turret_lay = crate::geometry::templates::production::layout(
            "module",
            &serde_json::json!({
                "product": "rocket-turret",
                "rate": 0.01,
                "stages": [{"west": "rocket-turret", "east": null, "n_west": 1, "n_east": 0}],
                "x_items": ["steel-plate", "iron-gear-wheel"],
                "y_items": ["processing-unit", "carbon-fiber"],
                "z_items": ["rocket-launcher"],
                "x_rates": {"steel-plate": 0.2, "iron-gear-wheel": 0.2},
                "y_rates": {"processing-unit": 0.04, "carbon-fiber": 0.2},
                "z_rates": {"rocket-launcher": 0.04},
                "assembler": "assembling-machine-2",
                "long_inserter": "long-handed-inserter",
                "out_inserter": "fast-inserter",
                "modules": {"rocket-turret": []},
                "beacons": false,
                "beacon_modules": [],
                "belt": "transport-belt",
                "inserter": "fast-inserter",
                "pole": "small-electric-pole",
            }),
            &data,
        )
        .unwrap();
        let res = mgr.add_module(&turret_lay, Some("p21:rocket-turret"), "module", None).unwrap();
        assert!(
            res.report.ok(),
            "rocket-turret consuming carbon-fiber from cargo-landing-pad must validate cleanly: issues={}",
            res.report.fmt_issues(5)
        );
    }

    #[test]
    fn windowed_structure_ignores_boundary_split_undergrounds_and_connects_wide_depot() {
        let data = crate::rules::gamedata::bundled_space_age();
        let items: Vec<String> = (0..16)
            .map(|i| match i {
                0 => "iron-plate",
                1 => "copper-plate",
                2 => "steel-plate",
                3 => "electronic-circuit",
                4 => "advanced-circuit",
                5 => "processing-unit",
                6 => "pipe",
                7 => "pipe-to-ground",
                8 => "pump",
                9 => "solar-panel",
                10 => "gun-turret",
                11 => "rocket-turret",
                12 => "rocket",
                13 => "piercing-rounds-magazine",
                14 => "repair-pack",
                _ => "uranium-fuel-cell",
            })
            .map(String::from)
            .collect();
        let supply: indexmap::IndexMap<String, f64> =
            items.iter().map(|s| (s.clone(), 5.0)).collect();
        let mut mgr = BusManager::create(
            0, 0, &items, "transport-belt", 6, 4, "small-electric-pole", &supply, data.clone(), true,
        )
        .unwrap();
        // Add an existing gap right across the boundary of the windowed check so a valid
        // underground pair is split by x_lo.
        mgr.state.gaps.push((120, 121));
        mgr.state.end_x = 180;
        assert!(
            mgr.try_structure_window(&mgr.state, 121, 220).is_some(),
            "boundary-split existing underground pair must not cause a false rejection"
        );
        let depot_lay = crate::geometry::templates::production::layout(
            "depot",
            &serde_json::json!({
                "items": items,
                "robots": 0,
                "belt": "transport-belt",
                "inserter": "fast-inserter",
                "pole": "small-electric-pole",
            }),
            &data,
        )
        .unwrap();
        let res = mgr.add_module(&depot_lay, Some("p21:s96-depot"), "depot", Some(184)).unwrap();
        assert_eq!(res.taps.len(), items.len());
        assert!(res.report.ok(), "wide depot failed validation: {:?}", res.report);
    }

    #[test]
    fn aquilo_heated_lithium_cell_taps_group1_holmium_lane() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut st = BusState::new(-14, 0);
        st.corridor = 8;
        st.slot_gap = 4;
        st.belt = "express-transport-belt".into();
        st.pole = "small-electric-pole".into();
        st.end_x = 30;
        st.aquilo_heat = true;
        st.trim_shared = true;
        st.lanes.push(Lane {
            index: 0,
            item: "ice".into(),
            fc: -5,
            from_west: true,
            supply: 3.8,
            demand: 1.1,
            key: None,
            to_end: false,
            quota: false,
        });
        st.taps.push(TapRec { lane: 0, x: 11, module: "p2:s3-water".into(), port: "in".into(), rate: 1.1, share_output: false });

        let mut raw_holmium = Layout::default();
        raw_holmium.belt_line(&data, "express-transport-belt", &[(0, 3), (0, 2), (0, 1), (0, 0)], N, "raw").unwrap();
        raw_holmium.ports.push(Port::new("in", "in", vec!["holmium-plate".into()], 0, 3, N, 0.1).external());
        raw_holmium.ports.push(Port::new("out", "out", vec!["holmium-plate".into()], 0, 0, N, 0.1));

        let spec = crate::geometry::templates::chemical::ChemicalCell {
            recipe: "lithium".into(),
            machine: "chemical-plant".into(),
            inputs: indexmap::IndexMap::from([
                ("holmium-plate".into(), 0.05),
                ("lithium-brine".into(), 2.5),
                ("ammonia".into(), 2.5),
            ]),
            outputs: indexmap::IndexMap::from([("lithium".into(), 0.25)]),
            belt: "express-transport-belt".into(),
            inserter: "fast-inserter".into(),
            pole: "small-electric-pole".into(),
            modules: vec![],
        };
        let lay = crate::geometry::templates::chemical::build_heated(&spec, &data).unwrap();
        let norm = normalize(&lay);
        assert!(
            norm.ports.iter().filter(|p| !p.external).all(|p| p.y == 0),
            "heated lithium bus ports must stay at y=0 after normalize: {:?}",
            norm.ports
        );
        let mut mgr = BusManager::new(st, data);
        let raw_res = mgr.add_module(&raw_holmium, Some("p2:s4-raw"), "raw_lane", Some(28)).unwrap();
        assert!(raw_res.report.ok(), "raw holmium lane failed: {:?}", raw_res.report);
        let res = mgr.add_module(&lay, Some("p2:s7-chemical"), "chemical_cell", Some(35)).unwrap();
        assert!(res.report.ok(), "heated lithium cell failed bus validation: {:?}", res.report);
        assert_eq!(res.taps.len(), 1);
        assert_eq!(res.taps[0].lane, 4);
        assert_eq!(res.feeds.len(), 1);
        assert_eq!(res.feeds[0].lane, 8);
        let heat_row_hits: Vec<_> = mgr
            .state
            .routes
            .iter()
            .flat_map(|r| r.entities.iter())
            .filter(|e| e.y == 2)
            .map(|e| (e.name.clone(), e.x, e.y))
            .collect();
        assert!(
            heat_row_hits.is_empty(),
            "Aquilo bus corridor row b+2 (y=2) must stay open for east-west heat-pipes: {heat_row_hits:?}"
        );
    }
}
