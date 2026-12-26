//! L6 跨领地物流层纯向下上下文、计划契约与 WorldStore 辅助。
//!
//! L6 只通过 `LogisticsContext` 向下依赖 L0（Settings/Bridge）、L1（GameData/TechState）、
//! L2（PerceptionEngine/CapabilityProfile）、L3（WorldStore/SpatialRegistry）与 L4 纯函数几何。

use crate::core::config::{BuildMode, Settings};
use crate::core::rcon::Bridge;
use crate::core::utils::{BoxI, Error, Json, Map, Result, Tile};
use crate::geometry::bus_layout::{BusManager, BusState};
use crate::geometry::routers::belt_router::FxSet;
use crate::geometry::templates::base::{add, make, Entity, E, N, S, W};
use crate::geometry::upgrade_math::retier;
use crate::perception::capability::CapabilityProfile;
use crate::perception::scanner::{is_free_ch, Grid, PerceptionEngine};
use crate::rules::gamedata::GameData;
use crate::rules::tech::TechState;
use crate::world::ledgers::{entities_to_asset_records, AssetRecord, EntLike};
use crate::world::{CorridorLease, DeferredHook, ExecUnit, ExternalPort, WorldSnapshot, WorldStore, WorldTransaction};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::sync::{Arc, RwLock};

/// L6 物流纯规划产出（待执行 ExecUnit 与可原子提交到 WorldStore 的租约/端口/资产补丁）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LogisticsPlan {
    pub plan_id: String,
    pub kind: String,
    #[serde(default)]
    pub units: Vec<ExecUnit>,
    #[serde(default)]
    pub corridors: Vec<CorridorLease>,
    #[serde(default)]
    pub connect_ports: IndexMap<String, String>,
    #[serde(default)]
    pub assets: Vec<AssetRecord>,
    #[serde(default)]
    pub hooks: Vec<DeferredHook>,
    #[serde(default)]
    pub district_data_updates: IndexMap<String, Json>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub metadata: Map,
}

impl LogisticsPlan {
    pub fn to_world_transaction(&self, description: &str) -> WorldTransaction {
        let mut tx = WorldTransaction::new(if description.is_empty() { format!("logistics_plan:{}:{}", self.kind, self.plan_id) } else { description.into() });
        tx.lease_corridors = self.corridors.clone();
        tx.connect_ports = self.connect_ports.clone();
        tx.upsert_assets = self.assets.clone();
        tx.upsert_hooks = self.hooks.clone();
        tx.district_data_updates = self.district_data_updates.clone();
        tx
    }
}

/// L4 Entity → L3 EntLike（资产台账用）。
pub fn entlikes(ents: &[Entity]) -> Vec<EntLike> {
    ents.iter().map(|e| EntLike { name: e.name.clone(), x: e.x, y: e.y, w: e.w, h: e.h, modules: e.modules.clone().unwrap_or_default(), margin: e.margin }).collect()
}

/// 两整数格之间的欧氏距离（sqrt 正确舍入）。
pub fn dist_i(a: Tile, b: Tile) -> f64 {
    let (dx, dy) = (a.0 - b.0, a.1 - b.1);
    ((dx * dx + dy * dy) as f64).sqrt()
}

pub fn dist_f(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// 2.1.24 抽水机放置规则：本格陆地，正前方及左右两格均为流体海。
pub fn pump_tile_ok(g: &Grid, t: Tile, d: i64) -> bool {
    if !is_free_ch(g.at(t)) {
        return false;
    }
    offshore_intake_tiles(t, d).into_iter()
        .all(|tile| matches!(g.at(tile), b'~' | b'L' | b'O' | b'D' | b'I' | b'W'))
}

pub(crate) fn offshore_intake_tiles(t: Tile, d: i64) -> [Tile; 3] {
    let front = add(t, d, 1);
    let side = if d == N || d == S { E } else { S };
    [front, add(front, side, 1), add(front, crate::geometry::templates::base::opposite(side), 1)]
}

pub type Box4 = (f64, f64, f64, f64);

pub fn is_tile_in_boxes(t: Tile, boxes: &[Box4]) -> bool {
    let (cx, cy) = (t.0 as f64 + 0.5, t.1 as f64 + 0.5);
    boxes.iter().any(|&(l, u, r, b)| l <= cx && cx <= r && u <= cy && cy <= b)
}

pub fn box_from_entities(entities: &[Entity], pad: i64) -> Option<BoxI> {
    if entities.is_empty() {
        return None;
    }
    Some(BoxI::new(
        entities.iter().map(|e| e.x).min().unwrap() - pad,
        entities.iter().map(|e| e.y).min().unwrap() - pad,
        entities.iter().map(|e| e.x + e.w).max().unwrap() + pad,
        entities.iter().map(|e| e.y + e.h).max().unwrap() + pad,
    ))
}

/// 把格子集合压缩成最小矩形条带列表（避免相邻外部走廊在 SpatialRegistry 里虚假重叠）。
pub fn merge_tiles_to_boxes(tiles: &HashSet<Tile>) -> Vec<BoxI> {
    if tiles.is_empty() {
        return vec![];
    }
    let mut by_row: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for &(x, y) in tiles {
        by_row.entry(y).or_default().push(x);
    }
    let mut runs: BTreeMap<(i64, i64), Vec<i64>> = BTreeMap::new();
    for (y, xs) in by_row.iter_mut() {
        xs.sort();
        let (mut start, mut prev) = (xs[0], xs[0]);
        for &x in &xs[1..] {
            if x == prev + 1 {
                prev = x;
            } else {
                runs.entry((start, prev + 1)).or_default().push(*y);
                start = x;
                prev = x;
            }
        }
        runs.entry((start, prev + 1)).or_default().push(*y);
    }
    let mut boxes = Vec::new();
    for ((x0, x1), mut ys) in runs {
        ys.sort();
        let (mut ys0, mut yp) = (ys[0], ys[0]);
        for &y in &ys[1..] {
            if y == yp + 1 {
                yp = y;
            } else {
                boxes.push(BoxI::new(x0, ys0, x1, yp + 1));
                ys0 = y;
                yp = y;
            }
        }
        boxes.push(BoxI::new(x0, ys0, x1, yp + 1));
    }
    boxes
}

/// 为外部干线构造满足 SpatialRegistry 零重叠不变式的 CorridorLease（只登记领地外、其它走廊外、避开玩家边距的格）。
pub fn build_corridor_lease(corridor_id: &str, kind: &str, entities: &[Entity], snapshot: Option<&WorldSnapshot>, metadata: Map) -> Option<CorridorLease> {
    let mut raw: HashSet<Tile> = entities.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
    if raw.is_empty() {
        return None;
    }
    if let Some(snap) = snapshot {
        let reg = snap.spatial_registry();
        let margin = 2.max(snap.spatial.human_margin);
        let mut blocked: Vec<BoxI> = Vec::new();
        for lease in snap.spatial.districts.values() {
            if !lease.allow_internal_traversal {
                blocked.push(lease.bounds);
            }
        }
        for (cid, cor) in &snap.spatial.corridors {
            if cid != corridor_id {
                blocked.extend(cor.boxes.iter().copied());
            }
        }
        blocked.extend(snap.spatial.hard_occupancy.iter().copied());
        blocked.extend(snap.spatial.no_ai_boxes.iter().copied());
        for (hx, hy) in reg.all_human_tiles(&[]) {
            blocked.push(BoxI::new(hx - margin, hy - margin, hx + margin + 1, hy + margin + 1));
        }
        if !blocked.is_empty() {
            raw.retain(|t| !blocked.iter().any(|b| b.contains_tile(*t)));
        }
    }
    if raw.is_empty() {
        return None;
    }
    let boxes = merge_tiles_to_boxes(&raw);
    if boxes.is_empty() {
        return None;
    }
    Some(CorridorLease { corridor_id: corridor_id.into(), kind: kind.into(), boxes, metadata })
}

/// 查询待接通的 ExternalPort，匹配物流线路接入的领地外缘端口。
pub fn match_district_ports(snapshot: Option<&WorldSnapshot>, district_id: Option<&str>, kind: &str, flow: &str, resources: &[String], target: Option<Tile>) -> Vec<ExternalPort> {
    let Some(snap) = snapshot else { return vec![] };
    let reg = snap.spatial_registry();
    let res_set: HashSet<&str> = resources.iter().filter(|r| !r.is_empty()).map(|s| s.as_str()).collect();
    let mut cands = reg.get_unconnected_ports(Some(kind), Some(flow), None, district_id);
    if cands.is_empty() && district_id.is_some() {
        cands = reg.get_unconnected_ports(Some(kind), Some(flow), None, None);
    }
    let mut out = Vec::new();
    for port in cands {
        let mut p_items: HashSet<String> = port.metadata.get("items").and_then(|v| v.as_array()).map(|a| a.iter().map(crate::core::utils::as_str_lossy).collect()).unwrap_or_default();
        p_items.insert(port.resource.clone());
        if !res_set.is_empty() && !res_set.iter().any(|r| p_items.contains(*r)) {
            continue;
        }
        let Some(t) = target else {
            out.push(port);
            continue;
        };
        let pt = |k: &str| -> Option<(i64, i64)> {
            let a = port.metadata.get(k)?.as_array()?;
            if a.len() != 2 {
                return None;
            }
            Some((crate::core::utils::as_i64(&a[0])?, crate::core::utils::as_i64(&a[1])?))
        };
        let itile = pt("internal_tile");
        let ptile = pt("port_tile");
        if port.tile == t || itile == Some(t) || ptile == Some(t) {
            out.push(port);
            continue;
        }
        let rf = itile.unwrap_or(port.tile);
        if (rf.0 - t.0).abs() + (rf.1 - t.1).abs() <= 2 {
            out.push(port);
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
struct Fo(f64);
impl Eq for Fo {}
impl PartialOrd for Fo {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Fo {
    fn cmp(&self, o: &Self) -> Ordering {
        self.0.total_cmp(&o.0)
    }
}

#[derive(Default)]
pub(crate) struct RefillClock {
    pub id: String,
    pub next: Option<std::time::Instant>,
    pub quiet_until: Option<std::time::Instant>,
    pub failures: u32,
    pub error: Option<String>,
    pub running: Option<Arc<crate::core::taskctl::Control>>,
}

/// L6 跨领地物流层纯向下上下文（只持有 L0 Settings、L2 PerceptionEngine、L3 WorldStore）。
#[derive(Clone)]
pub struct LogisticsContext {
    pub(crate) refill: Arc<std::sync::Mutex<RefillClock>>,
    pub s: Arc<RwLock<Settings>>,
    pub perception: Arc<PerceptionEngine>,
    pub store: Option<Arc<WorldStore>>,
    district_id: Option<String>,
    power_tiles: Arc<RwLock<HashSet<Tile>>>,
}

impl LogisticsContext {
    pub fn new(s: Arc<RwLock<Settings>>, perception: Arc<PerceptionEngine>, store: Option<Arc<WorldStore>>, district_id: Option<String>, power_tiles: Option<Arc<RwLock<HashSet<Tile>>>>) -> Self {
        LogisticsContext { refill: Default::default(), s, perception, store, district_id, power_tiles: power_tiles.unwrap_or_default() }
    }
    pub fn settings(&self) -> Settings {
        self.s.read().unwrap().clone()
    }
    pub fn bridge(&self) -> Arc<dyn Bridge> {
        self.perception.bridge()
    }
    pub fn data(&self) -> Arc<GameData> {
        self.perception.data()
    }
    pub fn tech(&self) -> Arc<TechState> {
        self.perception.tech()
    }
    pub fn data_and_tech(&self) -> (Arc<GameData>, Arc<TechState>) {
        self.perception.data_and_tech()
    }
    pub fn surface(&self) -> String {
        let s = self.s.read().unwrap().surface.trim().to_string();
        if s.is_empty() {
            "nauvis".into()
        } else {
            s
        }
    }
    pub fn active_district_id(&self) -> String {
        if let Some(d) = self.district_id.as_ref().filter(|d| !d.is_empty()) {
            return d.clone();
        }
        if let Some(st) = &self.store {
            if let Ok(a) = st.with_snapshot(Some(&self.surface()), |s| s.active_district.clone()) {
                return a;
            }
        }
        "bus-main".into()
    }
    pub fn set_active_district(&mut self, d: Option<String>) {
        self.district_id = d;
    }
    pub fn power_tiles(&self) -> HashSet<Tile> {
        self.power_tiles.read().unwrap().clone()
    }
    pub fn power_tiles_handle(&self) -> Arc<RwLock<HashSet<Tile>>> {
        self.power_tiles.clone()
    }
    pub fn snapshot(&self) -> Option<WorldSnapshot> {
        self.store.as_ref().and_then(|s| s.snapshot(Some(&self.surface())).ok())
    }
    pub fn snapshot_of(&self, surface: &str) -> Option<WorldSnapshot> {
        self.store.as_ref().and_then(|s| s.snapshot(Some(surface)).ok())
    }
    /// 只读访问快照（不拷贝）。
    pub fn with_snap<R>(&self, f: impl FnOnce(&WorldSnapshot) -> R) -> Option<R> {
        self.store.as_ref().and_then(|s| s.with_snapshot(Some(&self.surface()), f).ok())
    }

    /// A verified external port can reach the edge of its own bus reservation.
    /// Callers still apply terrain, entity and other district restrictions.
    pub fn district_port_access(&self, start: Tile, outward: Option<i64>) -> Option<FxSet<Tile>> {
        let district = self.active_district_id();
        let bounds = self.with_snap(|world| {
            world.spatial.districts.get(&district)
                .filter(|lease| lease.kind == "bus" && lease.bounds.contains_tile(start))
                .map(|lease| lease.bounds)
        }).flatten()?;
        let sides = [
            (N, start.1 - bounds.y0),
            (E, bounds.x1 - 1 - start.0),
            (S, bounds.y1 - 1 - start.1),
            (W, start.0 - bounds.x0),
        ];
        let (direction, distance) = sides.into_iter()
            .filter(|(direction, _)| outward.is_none_or(|d| d == *direction))
            .min_by_key(|&(_, distance)| distance)?;
        let side = (direction + 4) % 16;
        Some((0..=distance)
            .flat_map(|along| (-4..=4).map(move |across| add(add(start, direction, along), side, across)))
            .filter(|&tile| bounds.contains_tile(tile))
            .collect())
    }

    // ---- L2 感知与观测同步至 L3 ----

    pub fn sync_observed_human_tiles(&self, tiles: &HashSet<Tile>) -> Result<()> {
        let Some(store) = &self.store else { return Ok(()) };
        if tiles.is_empty() {
            return Ok(());
        }
        let surf = self.surface();
        let known: HashSet<Tile> = store.with_snapshot(Some(&surf), |s| {
            let mut k: HashSet<Tile> = s.spatial.human_tiles.iter().chain(s.assets.player_tiles.iter()).copied().collect();
            for a in s.assets.assets.values() {
                if a.owner == "ai" {
                    k.extend(a.tiles());
                }
            }
            k
        })?;
        let mut fresh: Vec<Tile> = tiles.difference(&known).copied().collect();
        if fresh.is_empty() {
            return Ok(());
        }
        fresh.sort();
        let mut tx = WorldTransaction::new(format!("observe_human_tiles:{}", fresh.len()));
        tx.add_human_tiles = fresh.clone();
        tx.record_player_tiles = fresh;
        store.commit_tx(&tx, Some(&surf))?;
        Ok(())
    }

    pub fn sync_observed_no_ai(&self, boxes: &[Box4]) -> Result<()> {
        let Some(store) = &self.store else { return Ok(()) };
        let mut new_boxes = Vec::new();
        for &(l, u, r, b) in boxes {
            let (bx0, by0, bx1, by1) = (l.floor() as i64, u.floor() as i64, r.ceil() as i64, b.ceil() as i64);
            if bx1 > bx0 && by1 > by0 {
                new_boxes.push(BoxI::new(bx0, by0, bx1, by1));
            }
        }
        if new_boxes.is_empty() {
            return Ok(());
        }
        let surf = self.surface();
        let existing: Vec<BoxI> = store.with_snapshot(Some(&surf), |s| s.spatial.no_ai_boxes.clone())?;
        let es: HashSet<(i64, i64, i64, i64)> = existing.iter().map(|b| b.as_tuple()).collect();
        let added: Vec<BoxI> = new_boxes.into_iter().filter(|b| !es.contains(&b.as_tuple())).collect();
        if added.is_empty() {
            return Ok(());
        }
        let mut tx = WorldTransaction::new(format!("observe_no_ai:{}", added.len()));
        let mut all = existing;
        all.extend(added);
        tx.set_no_ai_boxes = Some(all);
        store.commit_tx(&tx, Some(&surf))?;
        Ok(())
    }

    pub fn scan_grid(&self, x0: i64, y0: i64, x1: i64, y1: i64) -> Result<Grid> {
        let g = self.perception.scan_grid(x0, y0, x1, y1, Some(&self.surface()))?;
        let humans: HashSet<Tile> = g.human_tiles().into_iter().collect();
        if !humans.is_empty() {
            self.sync_observed_human_tiles(&humans)?;
        }
        Ok(g)
    }
    pub fn ensure_chunks(&self, x0: i64, y0: i64, x1: i64, y1: i64) -> i64 {
        self.perception.ensure_chunks(x0 as f64, y0 as f64, x1 as f64, y1 as f64, Some(&self.surface()))
    }
    pub fn s_margin(&self) -> i64 {
        self.perception.human_margin(false)
    }
    pub fn zones(&self) -> Result<(Vec<Box4>, Vec<Box4>)> {
        let (z, no_ai) = self.perception.zones(Some(&self.surface()))?;
        if !no_ai.is_empty() {
            self.sync_observed_no_ai(&no_ai)?;
        }
        Ok((z, no_ai))
    }
    pub fn demolisher_boxes(&self, center: Option<(f64, f64)>, radius: f64) -> Vec<Box4> {
        self.perception.demolisher_boxes(Some(&self.surface()), center, radius)
    }
    pub fn capability_profile(&self, surface: Option<&str>, build_mode: Option<&str>) -> CapabilityProfile {
        let surf = surface.map(String::from).unwrap_or_else(|| self.surface());
        self.perception.capability_profile(Some(&surf), build_mode.and_then(BuildMode::parse), None)
    }

    // ---- L3 只读视图 ----

    pub fn bus_state(&self, district_id: Option<&str>) -> Option<BusState> {
        let surface = self.surface();
        self.bus_state_on(&surface, district_id)
    }
    pub fn bus_state_on(&self, surface: &str, district_id: Option<&str>) -> Option<BusState> {
        let explicit = district_id
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(String::from)
            .or_else(|| self.district_id.as_ref().filter(|d| !d.is_empty()).cloned());
        self.store
            .as_ref()
            .and_then(|st| {
                st.with_snapshot(Some(surface), |s| {
                    let did = explicit.as_deref().unwrap_or(s.active_district.as_str());
                    s.district_data
                        .get(did)
                        .and_then(|b| b.get("bus_state"))
                        .cloned()
                })
                .ok()
            })
            .flatten()
            .and_then(|v| serde_json::from_value::<BusState>(v).ok())
    }
    pub fn bus_entities(&self, district_id: Option<&str>) -> Vec<Entity> {
        let Some(st) = self.bus_state(district_id) else { return vec![] };
        BusManager::new(st, self.data()).full_layout().map(|l| l.entities).unwrap_or_default()
    }
    pub fn bus_poles(&self, district_id: Option<&str>) -> Vec<Tile> {
        let Some(st) = self.bus_state(district_id) else { return vec![] };
        let data = self.data();
        let mut out: Vec<Tile> = st.poles.iter().map(|p| (p.x, p.y)).collect();
        if let Ok(l) = BusManager::new(st, data.clone()).full_layout() {
            for e in l.entities {
                if data.poles.contains_key(&e.name) && !out.contains(&e.tile()) {
                    out.push(e.tile());
                }
            }
        }
        out
    }
    pub fn tier_map(&self, district_id: Option<&str>) -> IndexMap<String, String> {
        self.bus_state(district_id).map(|s| s.tier_map).unwrap_or_default()
    }

    /// 固定边界领地与走廊禁区（零 slot_reserve / lane_reserve 猜测）。
    pub fn district_keepout_boxes(&self, include_active_interior_subzones: bool) -> Vec<(i64, i64, i64, i64)> {
        let did = self.active_district_id();
        let Some((other, lease)) = self.with_snap(|snap| {
            let reg = snap.spatial_registry();
            let other: Vec<(i64, i64, i64, i64)> = reg
                .query_obstacles(None, &[did.clone()], &[], false, true)
                .iter()
                .map(|b| b.as_tuple())
                .collect();
            let lease = snap.spatial.districts.get(&did).cloned();
            (other, lease)
        }) else {
            return vec![];
        };
        let Some(lease) = lease else { return other };
        if !include_active_interior_subzones || lease.kind != "bus" {
            let mut v = vec![lease.bounds.as_tuple()];
            v.extend(other);
            return v;
        }
        let b = lease.bounds;
        let Some(st) = self.bus_state(Some(&did)) else {
            let mut v = vec![b.as_tuple()];
            v.extend(other);
            return v;
        };
        let g = st.geom();
        let bm = BusManager::new(st.clone(), self.data());
        let end = bm.next_slot_x(&st, 0);
        let mut active = vec![(end, b.y0, (end + 1).max(b.x1), b.y1), (b.x0, b.y0, st.x0 + 1, g.b + 1)];
        if end > st.x0 {
            active.push((st.x0, b.y0, end, g.slot_y()));
        }
        active.extend(other);
        active
    }

    pub fn get_ports(&self, district_id: Option<&str>, kind: Option<&str>, flow: Option<&str>, resource: Option<&str>) -> Vec<ExternalPort> {
        self.with_snap(|s| s.spatial_registry().get_ports(district_id, kind, flow, resource)).unwrap_or_default()
    }
    pub fn get_unconnected_ports(&self, district_id: Option<&str>, kind: Option<&str>, flow: Option<&str>, resource: Option<&str>) -> Vec<ExternalPort> {
        self.with_snap(|s| s.spatial_registry().get_unconnected_ports(kind, flow, resource, district_id)).unwrap_or_default()
    }

    // ---- 纯 L0 / L4 辅助 ----

    pub fn to_specs(&self, ents: &[Entity]) -> Vec<Json> {
        retier(ents, &self.tier_map(None)).iter().map(|e| e.to_spec()).collect()
    }

    pub fn job_status(&self, job: i64) -> Result<Json> {
        match self.bridge().call("job_status", json!({"id": job})) {
            Err(Error::Bridge { err, .. }) if err.contains("找不到任务") => Ok(json!({"state":"gone","id":job})),
            result => result,
        }
    }

    pub fn wait_job(&self, job: i64, timeout_s: f64) -> Result<Json> {
        let _tg = crate::core::timing::stage("construction_wait");
        let started = std::time::Instant::now();
        loop {
            crate::core::taskctl::checkpoint()?;
            let state = self.job_status(job)?;
            if !matches!(state["state"].as_str(), Some("running" | "queued"))
                || started.elapsed().as_secs_f64() >= timeout_s
            {
                return Ok(state);
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    }

    pub fn pump_ok(g: &Grid, t: Tile, d: i64) -> bool {
        pump_tile_ok(g, t, d)
    }

    pub fn dispatch_agent_command(&self, action: &str, params: Json) -> Result<Json> {
        let id = self.s.read().unwrap().agent_id.clone();
        let r = self.bridge().call("control_agent", json!({"id": id, "action": action, "params": if params.is_null() { json!({}) } else { params }}))?;
        Ok(if r.is_null() { json!({}) } else { r })
    }

    /// 从杆子 a 拉一串杆子到杆子 b（L2 感知 + L3 SpatialRegistry + 跳数 A*）。
    pub fn pole_line(&self, a: Tile, b: Tile, pole: &str, avoid: Option<&HashSet<Tile>>, margin: i64, wire: Option<f64>) -> Result<Vec<Entity>> {
        let data = self.data();
        let (pw, ph) = data.poles.get(pole).map(|p| p.size).unwrap_or((1, 1));
        let from = (a.0 as f64 + pw as f64 / 2.0, a.1 as f64 + ph as f64 / 2.0);
        let to = (b.0 as f64 + pw as f64 / 2.0, b.1 as f64 + ph as f64 / 2.0);
        self.pole_route_centers(from, to, pole, avoid, margin, wire, None, None, false)
    }

    pub fn isolated_grid_link(&self, a: Tile, b: Tile, pole: &str, margin: i64, avoid: &HashSet<Tile>) -> Result<Vec<Entity>> {
        let from = (a.0 as f64 + 0.5, a.1 as f64 + 0.5);
        let to = (b.0 as f64 + 0.5, b.1 as f64 + 0.5);
        self.pole_route_centers(from, to, pole, Some(avoid), margin, None, None, None, true)
    }

    /// Connect two disconnected pole networks by their exact world center coordinates,
    /// respecting multi-tile pole footprints and endpoint wire reach limits.
    pub fn isolated_grid_link_between(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        pole: &str,
        margin: i64,
        avoid: &HashSet<Tile>,
        from_wire: Option<f64>,
        to_wire: Option<f64>,
    ) -> Result<Vec<Entity>> {
        self.pole_route_centers(from, to, pole, Some(avoid), margin, None, from_wire, to_wire, true)
    }

    fn pole_route_centers(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        pole: &str,
        avoid: Option<&HashSet<Tile>>,
        margin: i64,
        wire: Option<f64>,
        from_wire: Option<f64>,
        to_wire: Option<f64>,
        require_relay: bool,
    ) -> Result<Vec<Entity>> {
        let data = self.data();
        let ps = data.poles.get(pole).ok_or_else(|| Error::Key(pole.into()))?;
        let (pw, ph) = ps.size;
        let eff = ps.wire_distance.min(wire.unwrap_or(f64::INFINITY));
        let step_reach = (eff - 0.3).max(0.5);
        let first_reach = (from_wire.unwrap_or(eff).min(eff) - 0.3).max(0.5);
        let last_reach = (to_wire.unwrap_or(eff).min(eff) - 0.3).max(0.5);
        let direct_done = (from_wire.unwrap_or(eff).min(to_wire.unwrap_or(eff)).min(eff) - 0.5).max(0.5);
        if !require_relay && dist_f(from, to) <= direct_done {
            return Ok(vec![]);
        }
        let a: Tile = (from.0.floor() as i64, from.1.floor() as i64);
        let b: Tile = (to.0.floor() as i64, to.1.floor() as i64);
        let (mut x0, mut x1) = (a.0.min(b.0) - margin, a.0.max(b.0) + margin + pw);
        let (mut y0, mut y1) = (a.1.min(b.1) - margin, a.1.max(b.1) + margin + ph);
        let mut keep: Vec<(i64, i64, i64, i64)> = Vec::new();
        let st = self.bus_state(None);
        let active_did = self.active_district_id();
        let (lease, obstacles) = self
            .with_snap(|snap| {
                let lease = snap.spatial.districts.get(&active_did).cloned();
                let mut ex_d = vec![active_did.clone()];
                for (did, dlease) in &snap.spatial.districts {
                    if (dlease.bounds.contains_tile(a) || dlease.bounds.contains_tile(b)) && !ex_d.contains(did) {
                        ex_d.push(did.clone());
                    }
                }
                let obs: Vec<(i64, i64, i64, i64)> = snap
                    .spatial_registry()
                    .query_obstacles(None, &ex_d, &[], false, true)
                    .into_iter()
                    .map(|ob| ob.as_tuple())
                    .collect();
                (lease, obs)
            })
            .unwrap_or((None, Vec::new()));
        if let Some(st) = &st {
            let g0 = st.geom();
            let b_x0 = lease.as_ref().map(|l| l.bounds.x0).unwrap_or(st.x0 - 12);
            let b_y0 = pole_bus_keepout_y0(st, lease.as_ref().map(|l| l.bounds.y0));
            let b_x1 = lease.as_ref().map(|l| l.bounds.x1).unwrap_or(st.x0 + 228);
            let b_y1 = lease.as_ref().map(|l| l.bounds.y1).unwrap_or(g0.slot_y() + 54);
            let end = BusManager::new(st.clone(), data.clone()).next_slot_x(st, 0);
            keep = vec![(end, b_y0, (end + 1).max(b_x1), b_y1), (b_x0, b_y0, st.x0 + 1, g0.b + 1), (st.x0, b_y0, end, g0.b + 1)];
            let straddles_bus = (a.1 < g0.b && g0.b <= b.1) || (b.1 < g0.b && g0.b <= a.1);
            let overlaps_keep = keep.iter().any(|&(kx0, ky0, kx1, ky1)| x0 < kx1 && kx0 < x1 && y0 < ky1 && ky0 < y1);
            if (straddles_bus || overlaps_keep) && b_x0 - 8 < x0 {
                x0 = (b_x0 - 8).min(st.x0 - 18).max(a.0.min(b.0) - 256).min(x0);
            }
            if overlaps_keep && b_y0 - 8 < y0 && a.1.min(b.1) <= g0.b + 8 {
                y0 = (b_y0 - 8).max(a.1.min(b.1) - 256).min(y0);
            }
        }
        keep.extend(obstacles);
        x1 = x1.max(x0 + pw);
        y1 = y1.max(y0 + ph);
        let mut g = self.scan_grid(x0, y0, x1, y1)?;
        if crate::rules::surface_ctx::canonical_planet(&self.surface()) == "aquilo"
            && self.tech().recipe_enabled("concrete")
        {
            for cell in g.cells.iter_mut().filter(|c| **c == b'M') {
                *cell = b'.';
            }
        }
        let mut blocked: HashSet<Tile> = g.blocked_tiles(self.s_margin(), None).into_iter().collect();
        if let Some(av) = avoid {
            blocked.extend(av.iter().copied());
        }
        let (_, no_ai) = self.zones()?;
        if !no_ai.is_empty() {
            for x in x0..x1 {
                for y in y0..y1 {
                    if is_tile_in_boxes((x, y), &no_ai) {
                        blocked.insert((x, y));
                    }
                }
            }
        }
        for (kx0, ky0, kx1, ky1) in keep {
            let (cx0, cy0, cx1, cy1) = (x0.max(kx0), y0.max(ky0), x1.min(kx1), y1.min(ky1));
            if cx0 < cx1 && cy0 < cy1 {
                for x in cx0..cx1 {
                    for y in cy0..cy1 {
                        blocked.insert((x, y));
                    }
                }
            }
        }
        for e in self.bus_entities(None) {
            blocked.extend(e.tiles());
        }
        if let Some(pipes) = self.with_snap(|snap| {
            snap.assets
                .assets
                .values()
                .filter(|asset| {
                    asset.owner == "ai"
                        && matches!(asset.name.as_str(), "pipe" | "pipe-to-ground")
                        && asset.x < x1
                        && asset.x + asset.w > x0
                        && asset.y < y1
                        && asset.y + asset.h > y0
                })
                .flat_map(|asset| asset.tiles())
                .collect::<Vec<_>>()
        }) {
            blocked.extend(pipes);
        }
        // Keep existing endpoint pole footprints blocked so relay poles never collide with endpoints.
        for ep in [from, to] {
            let even_center = (ep.0 * 2.0).round() as i64 % 2 == 0 && (ep.1 * 2.0).round() as i64 % 2 == 0;
            if even_center {
                let cx = ep.0.round() as i64;
                let cy = ep.1.round() as i64;
                for dx in -1..=0 {
                    for dy in -1..=0 {
                        blocked.insert((cx + dx, cy + dy));
                    }
                }
            } else {
                blocked.insert((ep.0.floor() as i64, ep.1.floor() as i64));
            }
        }
        let center_of = |t: Tile| -> (f64, f64) {
            (t.0 as f64 + pw as f64 / 2.0, t.1 as f64 + ph as f64 / 2.0)
        };
        let can_place = |t: Tile| -> bool {
            x0 <= t.0
                && t.0 + pw <= x1
                && y0 <= t.1
                && t.1 + ph <= y1
                && (0..pw).all(|dx| (0..ph).all(|dy| !blocked.contains(&(t.0 + dx, t.1 + dy))))
        };
        let r = step_reach.floor() as i64;
        let mut offs: Vec<(i64, i64)> = Vec::new();
        for dx in -r..=r {
            for dy in -r..=r {
                if (dx, dy) == (0, 0) {
                    continue;
                }
                let d = dist_i((dx, dy), (0, 0));
                if d > step_reach {
                    continue;
                }
                if r > 12 && d > 8.0 && d < step_reach - 1.5 && (dx % 2 != 0 || dy % 2 != 0) {
                    continue;
                }
                offs.push((dx, dy));
            }
        }
        offs.sort_by(|p, q| dist_i(*q, (0, 0)).total_cmp(&dist_i(*p, (0, 0))));
        let h = |t: Tile| -> i64 {
            0.max(((dist_f(center_of(t), to) - last_reach) / step_reach).ceil() as i64)
        };
        let mut best: HashMap<Tile, i64> = HashMap::new();
        let mut prev: HashMap<Tile, Tile> = HashMap::new();
        let mut heap = BinaryHeap::new();
        let fr = first_reach.ceil() as i64;
        for dx in -(fr + pw)..=(fr + 1) {
            for dy in -(fr + ph)..=(fr + 1) {
                let q = (a.0 + dx, a.1 + dy);
                if can_place(q) && dist_f(from, center_of(q)) <= first_reach {
                    best.insert(q, 1);
                    heap.push(std::cmp::Reverse((1 + h(q), Fo(dist_f(center_of(q), to)), 1i64, q)));
                }
            }
        }
        let mut end_t = None;
        let mut pops = 0usize;
        const MAX_POPS: usize = 12_000;
        while let Some(std::cmp::Reverse((_, _, n, t))) = heap.pop() {
            if n > *best.get(&t).unwrap_or(&(1 << 30)) {
                continue;
            }
            if dist_f(center_of(t), to) <= last_reach {
                end_t = Some(t);
                break;
            }
            pops += 1;
            if pops >= MAX_POPS {
                break;
            }
            for &(dx, dy) in &offs {
                let q = (t.0 + dx, t.1 + dy);
                if !can_place(q) || n + 1 >= *best.get(&q).unwrap_or(&(1 << 30)) {
                    continue;
                }
                best.insert(q, n + 1);
                prev.insert(q, t);
                heap.push(std::cmp::Reverse((n + 1 + h(q), Fo(dist_f(center_of(q), to)), n + 1, q)));
            }
        }
        let Some(end_t) = end_t else {
            return Err(Error::Command(format!(
                "电线杆（{}）从 ({:.1}, {:.1}) 连不到 ({:.1}, {:.1})（外扩 {} 格内没有能落杆的路线，可能隔着水或建筑）",
                pole, from.0, from.1, to.0, to.1, margin
            )));
        };
        let mut out = Vec::new();
        let mut cur = end_t;
        loop {
            out.push(make(&data, pole, cur.0, cur.1, N)?.role("power"));
            match prev.get(&cur) {
                Some(&parent) => cur = parent,
                None => break,
            }
        }
        out.reverse();
        Ok(out)
    }

    /// Return `(full_keepout, lane_keepout)` boxes for the active bus district, matching the
    /// corridor guarded by `pole_route_centers` so permanent logistics hubs stay clear of future
    /// bus lanes, module slots, and power-link keepouts.
    pub(super) fn active_bus_keepout_boxes(
        &self,
    ) -> (Vec<(i64, i64, i64, i64)>, Vec<(i64, i64, i64, i64)>) {
        let Some(st) = self.bus_state(None) else {
            return (vec![], vec![]);
        };
        let data = self.data();
        let g0 = st.geom();
        let active_did = self.active_district_id();
        let lease = self
            .with_snap(|s| s.spatial.districts.get(&active_did).cloned())
            .flatten();
        let b_x0 = lease.as_ref().map(|l| l.bounds.x0).unwrap_or(st.x0 - 12);
        let b_y0 = pole_bus_keepout_y0(&st, lease.as_ref().map(|l| l.bounds.y0));
        let b_x1 = lease.as_ref().map(|l| l.bounds.x1).unwrap_or(st.x0 + 228);
        let b_y1 = lease.as_ref().map(|l| l.bounds.y1).unwrap_or(g0.slot_y() + 54);
        let end = BusManager::new(st.clone(), data).next_slot_x(&st, 0);
        let full = vec![
            (end, b_y0, (end + 1).max(b_x1), b_y1),
            (b_x0, b_y0, st.x0 + 1, g0.b + 1),
            (st.x0, b_y0, end, g0.b + 1),
        ];
        let lanes = vec![(b_x0, b_y0, (end + 1).max(b_x1), g0.b + 1)];
        (full, lanes)
    }

    /// 绑定到指定领地 ID 的轻量视图（不改调用方的 active_district_id）。
    pub fn with_district(&self, district_id: &str) -> LogisticsContext {
        if self.district_id.as_deref() == Some(district_id) {
            return self.clone();
        }
        LogisticsContext { district_id: Some(district_id.into()), ..self.clone() }
    }

    /// 绑定到指定地表与领地 ID 的独立视图（不改调用方的 surface / active_district_id）。
    pub fn with_surface_and_district(&self, surface: &str, district_id: &str) -> LogisticsContext {
        let mut settings = self.settings();
        settings.surface = surface.into();
        let mut view = LogisticsContext::new(
            Arc::new(RwLock::new(settings)),
            self.perception.clone(),
            self.store.clone(),
            Some(district_id.into()),
            Some(self.power_tiles.clone()),
        );
        view.refill = self.refill.clone();
        view
    }

    /// 把 L6 产出的走廊租约、端口接通、AI 资产与钩子一次性原子提交到 WorldStore。
    pub fn commit_logistics_artifacts(&self, a: CommitArgs) -> Result<Json> {
        let Some(store) = &self.store else { return Ok(json!({"corridor": null, "connected_ports": [], "assets": 0})) };
        let surf = self.surface();
        let did = a.district_id.clone().unwrap_or_else(|| self.active_district_id());
        let (corridors, connect) = store.with_snapshot(Some(&surf), |snap| {
            let mut corridors = Vec::new();
            if let (Some(cid), Some(kind)) = (&a.corridor_id, &a.corridor_kind) {
                let md = crate::world::store::map_from(json!({"district_id": did, "connector_id": if a.connector_id.is_empty() { cid.clone() } else { a.connector_id.clone() }}));
                if let Some(c) = build_corridor_lease(cid, kind, &a.corridor_entities, Some(snap), md) {
                    corridors.push(c);
                }
            }
            let mut connect: IndexMap<String, String> = IndexMap::new();
            if let (Some(pk), false) = (&a.port_kind, a.connector_id.is_empty()) {
                for p in match_district_ports(Some(snap), Some(&did), pk, "in", &a.port_resources, a.port_target) {
                    connect.insert(p.port_id.clone(), a.connector_id.clone());
                }
            }
            (corridors, connect)
        })?;
        let assets = entities_to_asset_records(&entlikes(&a.built_entities), "ai", &did, if a.module_id.is_empty() { &a.connector_id } else { &a.module_id }, "ai", false);
        if corridors.is_empty() && connect.is_empty() && assets.is_empty() && a.hooks.is_empty() && a.district_data_updates.is_empty() {
            return Ok(json!({"corridor": null, "connected_ports": [], "assets": 0}));
        }
        let mut tx = WorldTransaction::new(a.description.clone());
        tx.lease_corridors = corridors.clone();
        tx.connect_ports = connect.clone();
        tx.upsert_assets = assets.clone();
        if !a.trunk_changes.is_empty() {
            store.with_snapshot(Some(&surf), |snap| -> Result<()> {
                for (root,old,splitter,trunk) in &a.trunk_changes {
                    let removed = snap.assets.assets.values().find(|r|
                        r.owner=="ai" && r.district_id==did && r.module_id==*root &&
                        r.name==old.name && (r.x,r.y)==old.tile())
                        .ok_or_else(||Error::Command(format!("{root} 分流器原直带归属不符")))?;
                    tx.remove_assets.push(removed.asset_id.clone());
                    tx.upsert_assets.extend(entities_to_asset_records(
                        &entlikes(std::slice::from_ref(splitter)), "ai", &did, root, "ai", false));
                    let cid=format!("cor:belt:{root}");
                    let md=crate::world::store::map_from(json!({"district_id":did,"connector_id":cid}));
                    if let Some(c)=build_corridor_lease(&cid,"belt_trunk",trunk,Some(snap),md) {
                        tx.lease_corridors.push(c);
                    }
                }
                Ok(())
            })??;
        }
        tx.upsert_hooks = a.hooks.clone();
        tx.district_data_updates = a.district_data_updates.clone();
        store.commit_tx(&tx, Some(&surf))?;
        let mut cp: Vec<String> = connect.keys().cloned().collect();
        cp.sort();
        Ok(json!({"corridor": corridors.first().map(|c| c.corridor_id.clone()), "connected_ports": cp, "assets": assets.len()}))
    }
}

/// commit_logistics_artifacts 的关键字参数。
#[derive(Default, Clone)]
pub struct CommitArgs {
    pub description: String,
    pub district_id: Option<String>,
    pub corridor_id: Option<String>,
    pub corridor_kind: Option<String>,
    pub corridor_entities: Vec<Entity>,
    pub port_kind: Option<String>,
    pub port_resources: Vec<String>,
    pub port_target: Option<Tile>,
    pub connector_id: String,
    pub built_entities: Vec<Entity>,
    // (root id, replaced belt, splitter, updated trunk). The branch never
    // owns the splitter, even if it was the reason for the replacement.
    pub trunk_changes: Vec<(String, Entity, Entity, Vec<Entity>)>,
    pub module_id: String,
    pub hooks: Vec<DeferredHook>,
    pub district_data_updates: IndexMap<String, Json>,
}

/// 统一通过 L2 CapabilityProfile 解析执行能力。
pub fn host_capability(ctx: &LogisticsContext, build_mode: Option<&str>, surface: Option<&str>) -> CapabilityProfile {
    let surf = surface.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| ctx.surface());
    ctx.capability_profile(Some(&surf), build_mode)
}

/// 只读 SpatialRegistry 获取全部领地固定边界与走廊禁区。
pub fn spatial_keepout_boxes(store: Option<&Arc<WorldStore>>, surface: &str, exclude_districts: &[String]) -> Vec<(i64, i64, i64, i64)> {
    let Some(store) = store else { return vec![] };
    store.with_snapshot(Some(surface), |s| s.spatial_registry().query_obstacles(None, exclude_districts, &[], false, true).iter().map(|b| b.as_tuple()).collect()).unwrap_or_default()
}

pub fn read_store_blob(store: Option<&Arc<WorldStore>>, surface: &str, key: &str) -> Map {
    let Some(store) = store else { return Map::new() };
    store.with_snapshot(Some(surface), |s| s.district_data.get(key).and_then(|v| v.as_object().cloned())).ok().flatten().unwrap_or_default()
}

pub fn write_store_blob(store: Option<&Arc<WorldStore>>, surface: &str, key: &str, payload: Json, description: &str) -> Result<()> {
    let Some(store) = store else { return Ok(()) };
    let mut tx = WorldTransaction::new(if description.is_empty() { format!("logistics:{}", key) } else { description.into() });
    tx.district_data_updates.insert(key.into(), payload);
    store.commit_tx(&tx, Some(surface))?;
    Ok(())
}

/// 把 L6 产出的声明式完工钩子登记进 WorldSnapshot.hooks。
pub fn register_deferred_hook(store: Option<&Arc<WorldStore>>, surface: &str, hook: DeferredHook) -> Result<()> {
    let Some(store) = store else { return Ok(()) };
    let mut tx = WorldTransaction::new(format!("hook:{}", hook.hook_id));
    tx.upsert_hooks.push(hook);
    store.commit_tx(&tx, Some(surface))?;
    Ok(())
}

fn pole_bus_keepout_y0(
    st: &crate::geometry::bus_layout::BusState,
    lease_y0: Option<i64>,
) -> i64 {
    let north = st.geom().north_edge(st.rows() + 4) - 2;
    lease_y0.map_or(north, |y0| y0.min(north))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::Settings;
    use crate::core::rcon::Bridge;
    use std::sync::Arc;

    struct GridBridge {
        surface: String,
        tiles: HashMap<Tile, char>,
    }

    impl GridBridge {
        fn new(surface: &str, tiles: HashMap<Tile, char>) -> Self {
            Self { surface: surface.into(), tiles }
        }
    }

    impl Bridge for GridBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "generate_chunks" => Ok(json!({"missing": 0, "chunks": 1})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false})),
                "scan_area" => {
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let y0 = area[0][1].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let y1 = area[1][1].as_i64().unwrap();
                    let mut rows = Vec::with_capacity((y1 - y0) as usize);
                    for y in y0..y1 {
                        let mut line = String::with_capacity((x1 - x0) as usize);
                        for x in x0..x1 {
                            line.push(*self.tiles.get(&(x, y)).unwrap_or(&'.'));
                        }
                        rows.push(json!(line));
                    }
                    Ok(json!({"surface": self.surface, "x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows, "belts": []}))
                }
                other => Err(Error::Command(format!("unexpected bridge call: {other}"))),
            }
        }
    }

    fn test_ctx(tiles: HashMap<Tile, char>) -> LogisticsContext {
        let mut settings = Settings::default();
        settings.surface = "gleba".into();
        let settings = Arc::new(RwLock::new(settings));
        let bridge: Arc<dyn Bridge> = Arc::new(GridBridge::new("gleba", tiles));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::everything()),
        ));
        LogisticsContext::new(settings, perception, None, None, None)
    }

    #[test]
    fn merge_boxes_rows() {
        let t: HashSet<Tile> = [(0, 0), (1, 0), (2, 0), (0, 1), (1, 1), (2, 1), (5, 0)].into_iter().collect();
        let b = merge_tiles_to_boxes(&t);
        assert_eq!(b.iter().map(|b| b.as_tuple()).collect::<Vec<_>>(), vec![(0, 0, 3, 2), (5, 0, 6, 1)]);
    }

    #[test]
    fn multi_tile_big_pole_respects_full_2x2_footprint_and_endpoint_reach() {
        // Put a 16-tile Gleba wetland band across y = 6..22; small poles cannot jump it,
        // while big-electric-pole (2x2, wire=32) must land strictly on dry land and keep
        // first/last hops within small-electric-pole reach (7.5) of the 1x1 endpoints.
        let mut tiles = HashMap::new();
        for x in -40..=40 {
            for y in 6..22 {
                tiles.insert((x, y), 'W');
            }
        }
        // Also place scattered rock/water obstacles near the north shore so a 1x1-only check would collide.
        for x in -40..=40 {
            if x % 3 == 0 {
                tiles.insert((x, 5), 'W');
                tiles.insert((x, 22), 'W');
            }
        }
        let ctx = test_ctx(tiles.clone());
        let from = (0.5, 0.5);
        let to = (0.5, 28.5);
        let small = ctx.isolated_grid_link_between(from, to, "small-electric-pole", 16, &HashSet::new(), Some(7.5), Some(7.5));
        assert!(small.is_err(), "small pole should not cross 16-tile wetland");

        let big = ctx
            .isolated_grid_link_between(from, to, "big-electric-pole", 16, &HashSet::new(), Some(7.5), Some(7.5))
            .expect("big-electric-pole should bridge 16-tile wetland");
        assert!(!big.is_empty());
        // Every 2x2 footprint tile must be dry and never overlap endpoints.
        for pole in &big {
            assert_eq!((pole.w, pole.h), (2, 2));
            for tile in pole.tiles() {
                assert_ne!(tiles.get(&tile), Some(&'W'), "pole tile {tile:?} landed on wetland");
                assert_ne!(tile, (0, 0));
                assert_ne!(tile, (0, 28));
            }
        }
        assert!(dist_f(from, big[0].center()) <= 7.5);
        assert!(dist_f(big.last().unwrap().center(), to) <= 7.5);
        for pair in big.windows(2) {
            assert!(dist_f(pair[0].center(), pair[1].center()) <= 32.0);
        }
    }

    #[test]
    fn center_distance_between_1x1_and_2x2_substation_stays_within_small_pole_wire() {
        // Exact s6-gleba-agriculture-r10 endpoints: 1x1 pole (-14.5, 23.5) to 2x2 substation (-16.0, -18.0).
        let ctx = test_ctx(HashMap::new());
        let from = (-14.5, 23.5);
        let to = (-16.0, -18.0);
        let relay = ctx
            .isolated_grid_link_between(from, to, "small-electric-pole", 24, &HashSet::new(), Some(7.5), Some(18.0))
            .expect("relay should connect 1x1 pole to 2x2 substation");
        assert!(!relay.is_empty());
        assert!(dist_f(from, relay[0].center()) <= 7.5);
        assert!(dist_f(relay.last().unwrap().center(), to) <= 7.5);
        for pair in relay.windows(2) {
            assert!(dist_f(pair[0].center(), pair[1].center()) <= 7.5);
        }
        // None of the relay poles may collide with the 2x2 substation footprint (-17..-15, -19..-17).
        for pole in &relay {
            for (tx, ty) in pole.tiles() {
                assert!(!((-17..=-16).contains(&tx) && (-19..=-18).contains(&ty)));
            }
        }
    }

    #[test]
    fn pole_bus_keepout_y0_protects_north_expanded_lanes_and_four_lane_cushion() {
        let mut st = crate::geometry::bus_layout::BusState::new(0, -244);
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
        let g = st.geom();
        let y0 = pole_bus_keepout_y0(&st, Some(-280));
        assert!(y0 <= g.north_edge(st.rows() + 4) - 2);
        assert!(y0 <= g.lane_row(60), "y0={y0} must cover future lane 60 row={}", g.lane_row(60));
        assert_eq!(pole_bus_keepout_y0(&st, Some(-500)), -500);
        assert_eq!(pole_bus_keepout_y0(&st, None), g.north_edge(st.rows() + 4) - 2);
    }
}
