//! L2 实时世界感知引擎：地图网格扫描、原型热同步、
//! 资源/标记/灾害/电网态势与能力档案合成。只依赖 L0 与 L1。

use super::capability::{build_capability_profile, CapabilityProfile};
use crate::core::config::{BuildMode, Settings};
use crate::core::rcon::Bridge;
use crate::core::utils::{as_f64, as_i64, lua_list, py_round0, truthy, Json, JsonExt, Result};
use crate::geometry::routers::belt_router::FxSet;
use crate::rules::gamedata::{bundled, overlay_live, GameData, LiveExport};
use crate::rules::surface_ctx::{canonical_planet, is_platform_surface, planet_profile};
use crate::rules::tech::TechState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

pub type Tile = (i64, i64);
pub const GRID_CHUNK: i64 = 256;
pub const MARGIN_CACHE_TTL_S: f64 = 5.0;

/// 可以落脚：空地、矿（传送带可压矿）、树石（会被清掉）
pub fn is_free_ch(c: u8) -> bool {
    c == b'.' || c == b'R' || c == b'T'
}
/// 选总线原点：不压矿
pub fn is_site_free_ch(c: u8) -> bool {
    c == b'.' || c == b'T'
}

/// 地图格子（scan_area 结果拼接），坐标为世界整数格。
#[derive(Debug, Clone)]
pub struct Grid {
    pub x0: i64,
    pub y0: i64,
    pub x1: i64,
    pub y1: i64,
    pub w: usize,
    pub h: usize,
    pub cells: Vec<u8>,
    pub belts: Vec<Json>,
}

impl Grid {
    pub fn new(x0: i64, y0: i64, x1: i64, y1: i64) -> Grid {
        let w = (x1 - x0).max(0) as usize;
        let h = (y1 - y0).max(0) as usize;
        Grid { x0, y0, x1, y1, w, h, cells: vec![b'?'; w * h], belts: Vec::new() }
    }

    pub fn put_chunk(&mut self, cx0: i64, cy0: i64, rows: &[Json]) {
        for (j, row) in rows.iter().enumerate() {
            let y = cy0 + j as i64 - self.y0;
            if y < 0 || y as usize >= self.h {
                continue;
            }
            let owned;
            let s: &[u8] = match row {
                Value::String(s) => s.as_bytes(),
                other => {
                    owned = crate::core::utils::as_str_lossy(other);
                    owned.as_bytes()
                }
            };
            let row_off = y as usize * self.w;
            for (i, &ch) in s.iter().enumerate() {
                let x = cx0 + i as i64 - self.x0;
                if x >= 0 && (x as usize) < self.w {
                    self.cells[row_off + x as usize] = ch;
                }
            }
        }
    }

    #[inline]
    pub fn at(&self, t: Tile) -> u8 {
        let (x, y) = (t.0 - self.x0, t.1 - self.y0);
        if x >= 0 && y >= 0 && (x as usize) < self.w && (y as usize) < self.h {
            self.cells[y as usize * self.w + x as usize]
        } else {
            b'?'
        }
    }

    /// Tiles reachable from `from` without crossing water, lava, oil or unknown ground.
    /// Cliffs and buildings do not divide the land.
    pub fn land_around(&self, from: Tile) -> FxSet<Tile> {
        let dry = |t| !matches!(self.at(t), b'~' | b'L' | b'O' | b'D' | b'I' | b'W' | b'?');
        let mut land = FxSet::default();
        let mut queue = vec![from];
        while let Some(t) = queue.pop() {
            if dry(t) && land.insert(t) {
                queue.extend([(t.0 - 1, t.1), (t.0 + 1, t.1), (t.0, t.1 - 1), (t.0, t.1 + 1)]);
            }
        }
        land
    }

    pub fn at_char(&self, t: Tile) -> char {
        self.at(t) as char
    }

    /// 不能落脚的格子：水、悬崖、未知、AI/玩家建筑，以及玩家建筑周围 margin 格（allow 例外）。
    pub fn blocked_tiles(&self, margin: i64, allow: Option<&FxSet<Tile>>) -> FxSet<Tile> {
        let mut out: FxSet<Tile> = FxSet::default();
        out.reserve(self.cells.len() / 4);
        let mut humans = Vec::new();
        for j in 0..self.h {
            for i in 0..self.w {
                let ch = self.cells[j * self.w + i];
                let t = (self.x0 + i as i64, self.y0 + j as i64);
                if !is_free_ch(ch) {
                    out.insert(t);
                }
                if ch == b'H' {
                    humans.push(t);
                }
            }
        }
        for (hx, hy) in humans {
            for dx in -margin..=margin {
                for dy in -margin..=margin {
                    out.insert((hx + dx, hy + dy));
                }
            }
        }
        if let Some(a) = allow {
            for t in a {
                out.remove(t);
            }
        }
        out
    }

    pub fn human_tiles(&self) -> FxSet<Tile> {
        let mut out = FxSet::default();
        for j in 0..self.h {
            for i in 0..self.w {
                if self.cells[j * self.w + i] == b'H' {
                    out.insert((self.x0 + i as i64, self.y0 + j as i64));
                }
            }
        }
        out
    }

    pub(crate) fn underground_barriers(&self) -> FxSet<Tile> {
        self.cells.iter().enumerate().filter_map(|(index, &cell)| {
            (cell == b'L').then(|| {
                (self.x0 + (index % self.w) as i64, self.y0 + (index / self.w) as i64)
            })
        }).collect()
    }

    /// Belt footprints from the same game scan as the occupancy grid.
    pub(crate) fn belt_tiles(&self, data: &GameData) -> FxSet<Tile> {
        use crate::geometry::templates::base::make;

        let mut tiles = FxSet::default();
        for belt in &self.belts {
            let (Some(name), Some(x), Some(y), Some(dir)) = (
                belt["name"].as_str(), belt["x"].as_f64(), belt["y"].as_f64(), belt["dir"].as_i64(),
            ) else { continue };
            let Ok(mut entity) = make(data, name, 0, 0, dir) else { continue };
            let x0 = x - entity.w as f64 / 2.0;
            let y0 = y - entity.h as f64 / 2.0;
            if x0.fract() != 0.0 || y0.fract() != 0.0 { continue; }
            entity.x = x0 as i64;
            entity.y = y0 as i64;
            tiles.extend(entity.tiles());
        }
        tiles
    }

    /// 调试/测试：按行导出字符串。
    pub fn rows(&self) -> Vec<String> {
        (0..self.h).map(|j| String::from_utf8_lossy(&self.cells[j * self.w..(j + 1) * self.w]).to_string()).collect()
    }
}

pub type Box4 = (f64, f64, f64, f64);

struct MarginCache {
    value: Option<i64>,
    ts: f64,
}

/// 感知层计时（性能报告：地图扫描与游戏往返）。
#[derive(Debug, Clone, Default)]
pub struct ScanStats {
    pub scan_calls: u64,
    pub scan_s: f64,
    pub chunk_calls: u64,
    pub chunk_s: f64,
    pub cells: u64,
}

/// 静态原型缓存（按游戏版本 + Mod 列表 + 启动设置签名校验；动态字段如配方解锁/科技进度/地表每次同步增量覆盖）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StaticProtoCache {
    sig: String,
    recipes: Json,
    technologies: Json,
    machines: Json,
    logistics: Json,
    modules: Json,
    resources: Json,
    sa_entities: Json,
    items: Json,
    tiles: Json,
}

fn proto_cache_path() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("FAI_PROTO_CACHE_DIR") {
        let trimmed = dir.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") || trimmed == "0" || trimmed.eq_ignore_ascii_case("none") {
            return None;
        }
        return Some(PathBuf::from(trimmed).join("latest-v1.json"));
    }
    Some(std::env::temp_dir().join("fai-proto-cache-v1").join("latest-v1.json"))
}

fn load_disk_proto_cache() -> Option<StaticProtoCache> {
    let path = proto_cache_path()?;
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_disk_proto_cache(cache: &StaticProtoCache) {
    let Some(path) = proto_cache_path() else { return };
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(cache) else { return };
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!("latest-v1.{pid}.{nanos}.tmp"));
    if std::fs::write(&tmp, &bytes).is_ok() {
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn filter_enabled_techs(all_techs: &Json) -> Json {
    let mut out = serde_json::Map::new();
    if let Some(m) = all_techs.as_object() {
        for (name, val) in m {
            if val.get("en").and_then(Json::as_bool) == Some(false) {
                continue;
            }
            let mut rec = val.clone();
            if let Some(obj) = rec.as_object_mut() {
                obj.shift_remove("en");
            }
            out.insert(name.clone(), rec);
        }
    }
    Json::Object(out)
}

fn apply_sync_dynamic(base: &StaticProtoCache, resp: &Json) -> Option<(Json, Json, Json)> {
    let enabled_set: HashSet<&str> = lua_list(resp.key("recipe_enabled").unwrap_or(&Value::Null))
        .iter()
        .filter_map(Json::as_str)
        .collect();
    let pb_map = resp.key("recipe_pb").and_then(Json::as_object);

    let mut recipes = base.recipes.clone();
    if let Some(rmap) = recipes.as_object_mut() {
        for (name, r) in rmap.iter_mut() {
            if let Some(obj) = r.as_object_mut() {
                obj.insert("e".into(), Json::Bool(enabled_set.contains(name.as_str())));
                match pb_map.and_then(|m| m.get(name)) {
                    Some(v) if v.as_f64().is_some_and(|x| x != 0.0) => {
                        obj.insert("pb".into(), v.clone());
                    }
                    _ => {
                        obj.shift_remove("pb");
                    }
                }
            }
        }
    }

    let mut modules = base.modules.clone();
    if let Some(mmap) = modules.as_object_mut() {
        for (name, mo) in mmap.iter_mut() {
            if let Some(obj) = mo.as_object_mut() {
                obj.insert("e".into(), Json::Bool(enabled_set.contains(name.as_str())));
            }
        }
    }

    let base_techs = base.technologies.as_object()?;
    let mut techs_out = serde_json::Map::new();
    if let Some(tstate) = resp.key("tech_state").and_then(Json::as_object) {
        for (name, st) in tstate {
            let mut rec = base_techs.get(name)?.clone();
            let arr = lua_list(st);
            if let Some(obj) = rec.as_object_mut() {
                obj.shift_remove("en");
                if let Some(r) = arr.first() {
                    obj.insert("r".into(), r.clone());
                }
                if let Some(lv) = arr.get(1) {
                    obj.insert("lv".into(), lv.clone());
                }
                if let Some(n) = arr.get(2) {
                    obj.insert("n".into(), n.clone());
                }
            }
            techs_out.insert(name.clone(), rec);
        }
    }

    Some((recipes, Json::Object(techs_out), modules))
}

/// 只读世界感知与原型/科技热同步引擎。
pub struct PerceptionEngine {
    pub settings: Arc<RwLock<Settings>>,
    bridge: RwLock<Arc<dyn Bridge>>,
    game_state: RwLock<(Arc<GameData>, Arc<TechState>)>,
    refresh_lock: Mutex<()>,
    /// When the tech state was last read from the game; a pinned state (`set_tech`) is never re-read.
    tech_synced_at: Mutex<Option<f64>>,
    tech_pinned: AtomicBool,
    live: RwLock<bool>,
    margin: Mutex<MarginCache>,
    mode: Mutex<Option<(Instant, BuildMode, bool)>>,
    config_stamp: Mutex<Option<(std::time::SystemTime, u64)>>,
    margin_ttl_s: f64,
    chunk_size_set: AtomicBool,
    proto_cache: Mutex<Option<StaticProtoCache>>,
    generated_chunks: Mutex<HashSet<(String, i64, i64)>>,
    pub stats: Mutex<ScanStats>,
}

fn mono() -> f64 {
    crate::core::utils::mono_s()
}

impl PerceptionEngine {
    pub fn new(settings: Arc<RwLock<Settings>>, bridge: Arc<dyn Bridge>, data: Option<Arc<GameData>>, tech: Option<TechState>) -> Self {
        let initial_stamp = settings
            .read()
            .unwrap()
            .config_path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| Some((m.modified().ok()?, m.len())));
        PerceptionEngine {
            settings,
            bridge: RwLock::new(bridge),
            game_state: RwLock::new((
                data.unwrap_or_else(bundled),
                Arc::new(tech.unwrap_or_else(TechState::everything)),
            )),
            refresh_lock: Mutex::new(()),
            tech_synced_at: Mutex::new(None),
            tech_pinned: AtomicBool::new(false),
            live: RwLock::new(false),
            margin: Mutex::new(MarginCache { value: None, ts: 0.0 }),
            margin_ttl_s: MARGIN_CACHE_TTL_S,
            mode: Mutex::new(None),
            config_stamp: Mutex::new(initial_stamp),
            chunk_size_set: AtomicBool::new(false),
            proto_cache: Mutex::new(None),
            generated_chunks: Mutex::new(HashSet::new()),
            stats: Mutex::new(ScanStats::default()),
        }
    }

    pub fn bridge(&self) -> Arc<dyn Bridge> {
        self.bridge.read().unwrap().clone()
    }
    pub fn set_bridge(&self, b: Arc<dyn Bridge>) {
        *self.bridge.write().unwrap() = b;
        self.chunk_size_set.store(false, Ordering::Relaxed);
        *self.proto_cache.lock().unwrap() = None;
        self.generated_chunks.lock().unwrap().clear();
        self.invalidate_margin_cache();
    }
    pub fn data(&self) -> Arc<GameData> {
        self.game_state.read().unwrap().0.clone()
    }
    pub fn set_data(&self, d: Arc<GameData>) {
        self.game_state.write().unwrap().0 = d;
    }
    pub fn tech(&self) -> Arc<TechState> {
        self.game_state.read().unwrap().1.clone()
    }
    pub fn data_and_tech(&self) -> (Arc<GameData>, Arc<TechState>) {
        let state = self.game_state.read().unwrap();
        (state.0.clone(), state.1.clone())
    }
    pub fn set_tech(&self, t: TechState) {
        self.game_state.write().unwrap().1 = Arc::new(t);
        self.tech_pinned.store(true, Ordering::Relaxed);
    }
    fn store_synced_snapshot(&self, d: GameData, t: TechState) {
        let mut state = self.game_state.write().unwrap();
        state.0 = Arc::new(d);
        state.1 = Arc::new(t);
        self.tech_pinned.store(false, Ordering::Relaxed);
        *self.tech_synced_at.lock().unwrap() = Some(mono());
    }
    /// Re-read research from the game when the cached state is older than `max_age_s`.
    /// Research finishes between tool calls, and a plan compiled from the old state kept
    /// picking stone furnaces long after steel and electric furnaces were researched.
    pub fn refresh_tech_if_stale(&self, max_age_s: f64) -> Result<()> {
        if !self.is_live() {
            return self.refresh_game_data().map(|_| ());
        }
        if self.tech_pinned.load(Ordering::Relaxed) {
            return Ok(());
        }
        let fresh = self.tech_synced_at.lock().unwrap().is_some_and(|at| mono() - at <= max_age_s);
        if !fresh {
            if let Err(e) = self.refresh_game_data() {
                crate::log_debug!("fai.perception", "刷新科技状态失败，沿用旧状态：{}", e);
            }
        }
        Ok(())
    }
    pub fn is_live(&self) -> bool {
        *self.live.read().unwrap()
    }
    pub fn surface(&self) -> String {
        self.settings.read().unwrap().surface.clone()
    }
    fn surf(&self, surface: Option<&str>) -> String {
        let def = self.surface();
        let s = surface.unwrap_or(&def).trim().to_string();
        if s.is_empty() {
            def
        } else {
            s
        }
    }

    pub fn invalidate_margin_cache(&self) {
        let mut m = self.margin.lock().unwrap();
        m.value = None;
        m.ts = 0.0;
        *self.mode.lock().unwrap() = None;
    }

    pub fn set_config(&self, cfg: Json) -> Result<Json> {
        let r = self.bridge().call("set_config", cfg);
        self.invalidate_margin_cache();
        Ok(r?).map(|v| if truthy(&v) { v } else { json!({}) })
    }

    /// 从运行中的游戏读取真实配方/机器/物流/科技/行星元数据，覆盖内置静态表。
    /// 优先使用单次 `export_prototypes(kind="sync")` + 按 Mod/启动设置签名落盘的静态缓存；
    /// 对旧版 Mod 或测试假桥无缝回退到逐类导出。
    pub fn refresh_game_data(&self) -> Result<Json> {
        let _refresh_guard = self.refresh_lock.lock().unwrap();
        self.invalidate_margin_cache();
        let b = self.bridge();
        // The Mod splits replies above `out_chunk_size` (16 KB by default) and each piece
        // costs another game round trip. Configure once per session instead of every refresh.
        if !self.chunk_size_set.load(Ordering::Relaxed) {
            match b.call("set_config", json!({"out_chunk_size": crate::core::rcon::RESPONSE_CHUNK_BYTES})) {
                Ok(_) => self.chunk_size_set.store(true, Ordering::Relaxed),
                Err(e) => {
                    crate::log_debug!("fai.perception", "调大响应分片失败（沿用默认值）：{}", e);
                }
            }
        }
        let or_empty = |v: Json| if truthy(&v) { v } else { json!({}) };
        let non_empty = |v: Json| if truthy(&v) { Some(v) } else { None };
        let field_obj = |root: &Json, k: &str| -> Json {
            root.key(k).filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}))
        };

        // 优先尝试内存缓存，其次读盘缓存
        let cached_static = {
            let mut guard = self.proto_cache.lock().unwrap();
            if guard.is_none() {
                *guard = load_disk_proto_cache();
            }
            guard.clone()
        };
        let sync_req = match &cached_static {
            Some(c) => json!({"kind": "sync", "have_sig": c.sig}),
            None => json!({"kind": "sync"}),
        };

        let synced: Option<(Json, Json, LiveExport)> = match b.call("export_prototypes", sync_req) {
            Ok(resp) if resp.key("sig").and_then(Json::as_str).is_some_and(|s| !s.is_empty()) => {
                let sig = resp["sig"].as_str().unwrap().to_string();
                let is_cached = resp.key("cached").and_then(Json::as_bool) == Some(true);
                if is_cached {
                    if let Some(base) = cached_static.as_ref().filter(|c| c.sig == sig) {
                        if let Some((rec, techs, mods)) = apply_sync_dynamic(base, &resp) {
                            crate::core::timing::add("proto_sync_hit", 0.0);
                            let live = LiveExport {
                                recipes: Some(rec.clone()),
                                machines: Some(base.machines.clone()),
                                logistics: Some(base.logistics.clone()),
                                modules: Some(mods),
                                resources: non_empty(base.resources.clone()),
                                sa_entities: non_empty(base.sa_entities.clone()),
                                surfaces: non_empty(field_obj(&resp, "surfaces")),
                                items: non_empty(base.items.clone()),
                                tiles: non_empty(base.tiles.clone()),
                            };
                            Some((rec, techs, live))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    crate::core::timing::add("proto_sync_miss", 0.0);
                    let rec = field_obj(&resp, "recipes");
                    let all_techs = field_obj(&resp, "technologies");
                    let mach = field_obj(&resp, "machines");
                    let logi = field_obj(&resp, "logistics");
                    let mods = field_obj(&resp, "modules");
                    let resources = field_obj(&resp, "resources");
                    let sa_entities = field_obj(&resp, "sa_entities");
                    let surfaces = field_obj(&resp, "surfaces");
                    let items = field_obj(&resp, "items");
                    let tiles = field_obj(&resp, "tiles");
                    let new_cache = StaticProtoCache {
                        sig,
                        recipes: rec.clone(),
                        technologies: all_techs.clone(),
                        machines: mach.clone(),
                        logistics: logi.clone(),
                        modules: mods.clone(),
                        resources: resources.clone(),
                        sa_entities: sa_entities.clone(),
                        items: items.clone(),
                        tiles: tiles.clone(),
                    };
                    *self.proto_cache.lock().unwrap() = Some(new_cache.clone());
                    save_disk_proto_cache(&new_cache);
                    let techs = filter_enabled_techs(&all_techs);
                    let live = LiveExport {
                        recipes: Some(rec.clone()),
                        machines: Some(mach),
                        logistics: Some(logi),
                        modules: Some(mods),
                        resources: non_empty(resources),
                        sa_entities: non_empty(sa_entities),
                        surfaces: non_empty(surfaces),
                        items: non_empty(items),
                        tiles: non_empty(tiles),
                    };
                    Some((rec, techs, live))
                }
            }
            _ => None,
        };

        let (rec, techs, live) = match synced {
            Some(bundle) => bundle,
            None => {
                let rec = or_empty(b.call("export_prototypes", json!({"kind": "recipes"}))?);
                let mach = or_empty(b.call("export_prototypes", json!({"kind": "machines"}))?);
                let logi = or_empty(b.call("export_prototypes", json!({"kind": "logistics"}))?);
                let techs = or_empty(b.call("export_prototypes", json!({"kind": "technologies"}))?);
                let opt = |kind: &str| -> Json {
                    match b.call("export_prototypes", json!({"kind": kind})) {
                        Ok(v) if v.is_object() => v,
                        Ok(_) => json!({}),
                        Err(e) => {
                            crate::log_debug!("fai.perception", "导出 {} 跳过：{}", kind, e);
                            json!({})
                        }
                    }
                };
                let live = LiveExport {
                    recipes: Some(rec.clone()),
                    machines: Some(mach),
                    logistics: Some(logi),
                    modules: Some(opt("modules")),
                    resources: non_empty(opt("resources")),
                    sa_entities: non_empty(opt("sa_entities")),
                    surfaces: non_empty(opt("surfaces")),
                    items: non_empty(opt("items")),
                    tiles: non_empty(opt("tiles")),
                };
                (rec, techs, live)
            }
        };

        let d = overlay_live(&bundled(), &live);
        let t = TechState::from_export(&techs, &rec);
        let out = json!({
            "recipes": rec.as_object().map(|m| m.len()).unwrap_or(0),
            "enabled": t.enabled.len(),
            "techs": techs.as_object().map(|m| m.len()).unwrap_or(0),
            "researched": t.techs.values().filter(|x| x.researched).count(),
            "sa_machines": d.sa_machines.len(),
            "surfaces": d.surfaces.len(),
        });
        self.store_synced_snapshot(d, t);
        *self.live.write().unwrap() = true;
        Ok(out)
    }

    pub fn ensure_live(&self) -> Result<()> {
        if !self.is_live() {
            self.refresh_game_data()?;
        }
        Ok(())
    }

    fn parse_margin(raw: Option<&Json>) -> Option<i64> {
        match raw {
            None | Some(Value::Null) | Some(Value::Bool(_)) => None,
            Some(v) => as_f64(v).map(|f| f.trunc() as i64),
        }
    }

    /// 读取游戏内 Mod 配置的 human_margin（硬下限 >= 2 格），短 TTL 缓存。
    pub fn human_margin(&self, force_refresh: bool) -> i64 {
        let now = mono();
        {
            let m = self.margin.lock().unwrap();
            if !force_refresh && m.value.is_some() && self.margin_ttl_s > 0.0 && (now - m.ts) < self.margin_ttl_s {
                return m.value.unwrap();
            }
        }
        let b = self.bridge();
        let (mut mm, mut got, mut rpc_ok) = (2i64, false, false);
        if let Ok(cfg) = b.call("get_config", json!({})) {
            rpc_ok = true;
            if let Some(p) = Self::parse_margin(cfg.key("human_margin")) {
                mm = p;
                got = true;
            }
        }
        if !got {
            if let Ok(ping) = b.call("ping", json!({})) {
                rpc_ok = true;
                if let Some(p) = Self::parse_margin(ping.key("human_margin")) {
                    mm = p;
                    got = true;
                }
            }
        }
        let mut m = self.margin.lock().unwrap();
        if got || rpc_ok {
            m.value = Some(mm.max(2));
            m.ts = mono();
            return m.value.unwrap();
        }
        m.value.map(|v| v.max(2)).unwrap_or(2)
    }

    pub fn build_policy(&self) -> (BuildMode, bool) {
        let mut cached = self.mode.lock().unwrap();
        let (cfg_path, from_env) = {
            let s = self.settings.read().unwrap();
            (s.config_path.clone(), s.build_mode_from_env)
        };
        if !from_env {
            if let Some(ref path) = cfg_path {
                let current_stamp = std::fs::metadata(path)
                    .ok()
                    .and_then(|m| Some((m.modified().ok()?, m.len())));
                let mut last = self.config_stamp.lock().unwrap();
                if current_stamp.is_some() && current_stamp != *last {
                    *last = current_stamp;
                    if let Some((new_mode, new_free, new_ir)) =
                        crate::core::config::read_build_mode_from_toml(path)
                    {
                        {
                            let mut s = self.settings.write().unwrap();
                            s.build_mode = new_mode;
                            s.free_materials = new_free;
                            if let Some(ir) = new_ir {
                                s.instant_research = ir;
                            }
                        }
                        let bridge = self.bridge();
                        let _ = bridge.call(
                            "set_config",
                            json!({
                                "build_mode": new_mode.as_str(),
                                "free_materials": new_free,
                                "build_mode_from_game": false
                            }),
                        );
                        *cached = Some((Instant::now(), new_mode, new_free));
                        return (new_mode, new_free);
                    }
                }
            }
        }
        if let Some((at, mode, free)) = *cached {
            if at.elapsed().as_secs_f64() < self.margin_ttl_s { return (mode, free); }
        }
        let settings = self.settings.read().unwrap();
        let configured = (settings.build_mode, settings.free_materials);
        drop(settings);
        let bridge = self.bridge();
        let Ok(cfg) = bridge.call("get_config", json!({})) else {
            *cached = None;
            return configured;
        };
        let live_mode = cfg["build_mode"].as_str().and_then(|s| BuildMode::parse(&s.trim().to_ascii_lowercase()));
        let (mode, free) = match live_mode {
            Some(mode) if cfg["build_mode_from_game"] == true => (mode, cfg["free_materials"] == true),
            _ => {
                let mut sync = serde_json::Map::new();
                if live_mode.is_some() && live_mode != Some(configured.0) {
                    sync.insert("build_mode".into(), json!(configured.0.as_str()));
                }
                if cfg["free_materials"].as_bool().is_some_and(|free| free != configured.1) {
                    sync.insert("free_materials".into(), json!(configured.1));
                }
                if !sync.is_empty() {
                    if let Err(e) = bridge.call("set_config", Json::Object(sync)) {
                        crate::log_debug!("fai.perception", "同步建造模式设置失败：{}", e);
                    }
                }
                configured
            }
        };
        *cached = Some((Instant::now(), mode, free));
        (mode, free)
    }

    pub fn capability_profile(&self, surface: Option<&str>, build_mode: Option<BuildMode>, has_construction_network: Option<bool>) -> CapabilityProfile {
        let surf = self.surf(surface);
        let mode = build_mode.unwrap_or_else(|| self.build_policy().0);
        let (data, tech) = self.data_and_tech();
        build_capability_profile(&surf, mode, &tech, Some(&data), Some(&planet_profile(&surf)), has_construction_network)
    }

    pub fn ensure_chunks(&self, x0: f64, y0: f64, x1: f64, y1: f64, surface: Option<&str>) -> i64 {
        if x1 <= x0 || y1 <= y0 {
            return 0;
        }
        let surf = self.surf(surface);
        let cx_lo = (x0 / 32.0).floor() as i64;
        let cy_lo = (y0 / 32.0).floor() as i64;
        let cx_hi = ((x1 - 1e-6).max(x0) / 32.0).floor() as i64;
        let cy_hi = ((y1 - 1e-6).max(y0) / 32.0).floor() as i64;
        {
            let known = self.generated_chunks.lock().unwrap();
            let mut all_known = true;
            'chk: for cy in cy_lo..=cy_hi {
                for cx in cx_lo..=cx_hi {
                    if !known.contains(&(surf.clone(), cx, cy)) {
                        all_known = false;
                        break 'chk;
                    }
                }
            }
            if all_known {
                crate::core::timing::add("chunk_cache_hit", 0.0);
                return 0;
            }
        }
        let r = 1i64.max(16i64.min(((y1 - y0) / 64.0).ceil() as i64 + 1));
        let step = 32f64.max(((2 * r - 1) * 32) as f64);
        let mut ys = Vec::new();
        if y1 - y0 <= step {
            ys.push((y0 + y1) / 2.0);
        } else {
            let mut cy = y0 + (r * 32) as f64 - 32.0;
            loop {
                ys.push(cy);
                if cy + (r * 32) as f64 >= y1 {
                    break;
                }
                cy += step;
            }
        }
        let mut xs = Vec::new();
        let mut cx = x0 + (r * 32) as f64 - 32.0;
        loop {
            xs.push(cx);
            if cx + (r * 32) as f64 >= x1 {
                break;
            }
            cx += step;
        }
        let b = self.bridge();
        let t0 = Instant::now();
        let mut n = 0i64;
        let mut calls = 0u64;
        'outer: for cy in &ys {
            for cx in &xs {
                calls += 1;
                match b.call("generate_chunks", json!({"center": {"x": cx, "y": cy}, "chunks": r, "surface": surf})) {
                    Ok(res) => {
                        n += res.opt("missing").filter(|v| truthy(v)).and_then(as_i64).unwrap_or(0);
                        let mut known = self.generated_chunks.lock().unwrap();
                        if known.len() > 65536 {
                            known.clear();
                        }
                        let ccx = (*cx / 32.0).floor() as i64;
                        let ccy = (*cy / 32.0).floor() as i64;
                        for dx in -r..=r {
                            for dy in -r..=r {
                                known.insert((surf.clone(), ccx + dx, ccy + dy));
                            }
                        }
                    }
                    Err(e) => {
                        crate::log_debug!("fai.perception", "generate_chunks 跳过：{}", e);
                        break 'outer;
                    }
                }
            }
        }
        let mut st = self.stats.lock().unwrap();
        st.chunk_calls += calls;
        st.chunk_s += t0.elapsed().as_secs_f64();
        n
    }

    /// 分块扫描地图格子，非 Nauvis 自动开启 extended 模式。
    pub fn scan_grid(&self, x0: i64, y0: i64, x1: i64, y1: i64, surface: Option<&str>) -> Result<Grid> {
        let surf = self.surf(surface);
        let _tg = crate::core::timing::stage("map_scan");
        self.ensure_chunks(x0 as f64, y0 as f64, x1 as f64, y1 as f64, Some(&surf));
        let t0 = Instant::now();
        let mut g = {
            let _timer = crate::core::timing::stage("map_process");
            Grid::new(x0, y0, x1, y1)
        };
        let extended = canonical_planet(&surf) != "nauvis";
        let b = self.bridge();
        let mut calls = 0u64;
        let mut cy = y0;
        while cy < y1 {
            let mut cx = x0;
            while cx < x1 {
                let (ex, ey) = (x1.min(cx + GRID_CHUNK), y1.min(cy + GRID_CHUNK));
                let mut req = json!({"area": [[cx, cy], [ex, ey]], "surface": surf});
                if extended {
                    req["extended"] = json!(true);
                }
                calls += 1;
                let mut r = b.call("scan_area", req)?;
                let mut rows: Vec<Json> = {
                    let _timer = crate::core::timing::stage("map_process");
                    lua_list(r.key("rows").unwrap_or(&Value::Null)).to_vec()
                };
                let rlen = |v: &Json| crate::core::utils::as_str_lossy(v).chars().count();
                if extended && ((rows.len() as i64) < (ey - cy) || (!rows.is_empty() && (rlen(&rows[0]) as i64) < (ex - cx))) {
                    calls += 1;
                    let r2 = b.call("scan_area", json!({"area": [[cx, cy], [ex, ey]], "surface": surf}))?;
                    let _timer = crate::core::timing::stage("map_process");
                    let rows2: Vec<Json> = lua_list(r2.key("rows").unwrap_or(&Value::Null)).to_vec();
                    if rows2.iter().map(rlen).sum::<usize>() > rows.iter().map(rlen).sum::<usize>() {
                        r = r2;
                        rows = rows2;
                    }
                }
                let _timer = crate::core::timing::stage("map_process");
                g.put_chunk(r.opt("x0").and_then(as_i64).unwrap_or(cx), r.opt("y0").and_then(as_i64).unwrap_or(cy), &rows);
                g.belts.extend(lua_list(r.key("belts").unwrap_or(&Value::Null)).iter().cloned());
                cx += GRID_CHUNK;
            }
            cy += GRID_CHUNK;
        }
        let mut st = self.stats.lock().unwrap();
        st.scan_calls += calls;
        st.scan_s += t0.elapsed().as_secs_f64();
        st.cells += (g.w * g.h) as u64;
        Ok(g)
    }

    pub fn read_map_tags(&self, surface: Option<&str>) -> Result<Json> {
        let surf = self.surf(surface);
        let r = self.bridge().call("read_map_tags", json!({"surface": surf}))?;
        Ok(if truthy(&r) { r } else { json!({}) })
    }

    pub(crate) fn enemies_disabled(&self, surface: &str) -> bool {
        self.bridge().call("enemy_mode", json!({"surface":surface}))
            .is_ok_and(|reply| reply["no_enemies"] == true)
    }

    /// 读取玩家地图标记 [AI_ZONE] 施工区与 [NO_AI] 禁建区。
    pub fn zones(&self, surface: Option<&str>) -> Result<(Vec<Box4>, Vec<Box4>)> {
        let tags = self.read_map_tags(surface)?;
        let boxes = |key: &str| -> Vec<Box4> {
            tags.list_of(key)
                .iter()
                .filter_map(|z| {
                    let b = z.list_of("box");
                    if b.len() == 4 {
                        Some((as_f64(&b[0])?, as_f64(&b[1])?, as_f64(&b[2])?, as_f64(&b[3])?))
                    } else {
                        None
                    }
                })
                .collect()
        };
        Ok((boxes("zones"), boxes("no_ai")))
    }

    /// Vulcanus 毁灭者领地包围框列表（自动去重）。
    pub fn demolisher_boxes(&self, surface: Option<&str>, center: Option<(f64, f64)>, radius: f64) -> Vec<Box4> {
        let surf = self.surf(surface);
        if canonical_planet(&surf) != "vulcanus" {
            return vec![];
        }
        let mut req = json!({"surface": surf, "radius": radius});
        if let Some((cx, cy)) = center {
            req["center"] = json!({"x": cx, "y": cy});
        }
        let res = match self.bridge().call("demolisher_territories", req) {
            Ok(r) => r,
            Err(_) => return vec![],
        };
        let mut out: Vec<Box4> = Vec::new();
        let mut seen: Vec<Box4> = Vec::new();
        let mut push = |b: Box4, out: &mut Vec<Box4>| {
            if !seen.contains(&b) {
                seen.push(b);
                out.push(b);
            }
        };
        let to4 = |v: &[Json]| -> Option<Box4> {
            if v.len() == 4 {
                Some((as_f64(&v[0])?, as_f64(&v[1])?, as_f64(&v[2])?, as_f64(&v[3])?))
            } else {
                None
            }
        };
        let bbox_of = |t: &Json| -> Vec<Json> {
            let b = t.list_of("bbox");
            if !b.is_empty() {
                b.to_vec()
            } else {
                t.list_of("box").to_vec()
            }
        };
        let defeated = |t: &Json| t.key("status").and_then(|s| s.as_str()) == Some("defeated") || t.key("alive") == Some(&Value::Bool(false));
        let territories = res.list_of("territories");
        if !territories.is_empty() {
            for t in territories {
                if !t.is_object() || defeated(t) {
                    continue;
                }
                if let Some(b) = to4(&bbox_of(t)) {
                    push(b, &mut out);
                    continue;
                }
                let chunks = t.list_of("chunks");
                if !chunks.is_empty() {
                    let (mut xs, mut ys) = (Vec::new(), Vec::new());
                    for ch in chunks {
                        if let Value::Array(a) = ch {
                            if a.len() >= 2 {
                                xs.push(as_i64(&a[0]).unwrap_or(0) * 32);
                                ys.push(as_i64(&a[1]).unwrap_or(0) * 32);
                            }
                        } else if ch.key("x").is_some() && ch.key("y").is_some() {
                            xs.push(ch.i64_or("x", 0) * 32);
                            ys.push(ch.i64_or("y", 0) * 32);
                        }
                    }
                    if !xs.is_empty() && !ys.is_empty() {
                        let b = (
                            *xs.iter().min().unwrap() as f64,
                            *ys.iter().min().unwrap() as f64,
                            (*xs.iter().max().unwrap() + 32) as f64,
                            (*ys.iter().max().unwrap() + 32) as f64,
                        );
                        push(b, &mut out);
                    }
                }
            }
            let defeated_boxes: Vec<Box4> = territories.iter().filter(|t| t.is_object() && defeated(t)).filter_map(|t| to4(&bbox_of(t))).collect();
            for bb in res.list_of("danger_boxes") {
                if let Some(c) = to4(lua_list(bb)) {
                    if !defeated_boxes.contains(&c) {
                        push(c, &mut out);
                    }
                }
            }
        } else {
            for bb in res.list_of("danger_boxes") {
                if let Some(c) = to4(lua_list(bb)) {
                    push(c, &mut out);
                }
            }
        }
        out
    }

    pub fn agent_center(&self, surface: Option<&str>, fallback: (f64, f64)) -> (f64, f64) {
        let surf = self.surf(surface);
        let id = self.settings.read().unwrap().agent_id.clone();
        if let Ok(ag) = self.bridge().call("agent_status", json!({"id": id})) {
            if let Some(p) = ag.opt("pos").filter(|p| truthy(p)) {
                let ag_surf = ag.opt("surface").map(crate::core::utils::as_str_lossy).unwrap_or_default();
                if ag_surf.is_empty() || ag_surf.to_lowercase() == surf.to_lowercase() {
                    if let (Some(x), Some(y)) = (p.opt("x").and_then(as_f64), p.opt("y").and_then(as_f64)) {
                        return (x, y);
                    }
                }
            }
        }
        fallback
    }

    pub fn scan_nearby_resources(&self, radius: i64, center: Option<(f64, f64)>, origin: Option<(f64, f64)>, surface: Option<&str>) -> Result<Json> {
        let surf = self.surf(surface);
        let c = center.unwrap_or_else(|| self.agent_center(Some(&surf), (0.0, 0.0)));
        let org = origin.unwrap_or(c);
        let res = self.bridge().call(
            "scan_resources",
            json!({"center": {"x": c.0, "y": c.1}, "radius": radius, "origin": {"x": org.0, "y": org.1}, "surface": surf}),
        )?;
        let clusters: Vec<Json> = if res.is_object() { res.list_of("clusters").to_vec() } else { lua_list(&res).to_vec() };
        let out: Vec<Json> = clusters
            .iter()
            .take(12)
            .map(|cl| {
                let ctr = cl.key("center").cloned().unwrap_or(json!({}));
                json!({
                    "res": cl.key("resource").cloned().unwrap_or(Value::Null),
                    "at": [py_round0(ctr.f64_or("x", 0.0)), py_round0(ctr.f64_or("y", 0.0))],
                    "amount": cl.key("amount").cloned().unwrap_or(Value::Null),
                    "tiles": cl.key("tiles").cloned().unwrap_or(Value::Null),
                    "dist": py_round0(cl.f64_or("dist", 0.0)),
                })
            })
            .collect();
        Ok(json!({"center": [py_round0(c.0), py_round0(c.1)], "clusters": out}))
    }

    pub fn power_status(&self, surface: Option<&str>) -> Json {
        let surf = self.surf(surface);
        self.bridge().call("power", json!({"surface": surf})).ok().filter(|v| truthy(v)).unwrap_or(json!({}))
    }

    pub fn power_budget(&self, surface: Option<&str>) -> Json {
        let surf = self.surf(surface);
        self.bridge().call("power_budget", json!({"surface": surf})).ok().filter(|v| truthy(v)).unwrap_or(json!({}))
    }

    pub fn audit_existing_factory(&self, radius: Option<i64>, center: Option<(f64, f64)>, surface: Option<&str>) -> Result<Json> {
        let surf = self.surf(surface);
        let mut args = json!({"surface": surf});
        if let Some(r) = radius.filter(|r| *r != 0) {
            let c = center.unwrap_or_else(|| self.agent_center(Some(&surf), (0.0, 0.0)));
            let rf = r as f64;
            args["center"] = json!({"x": c.0, "y": c.1});
            args["radius"] = json!(r);
            args["area"] = json!([[c.0 - rf, c.1 - rf], [c.0 + rf, c.1 + rf]]);
        }
        let r = self.bridge().call("audit_existing_factory", args)?;
        Ok(if truthy(&r) { r } else { json!({}) })
    }

    pub fn find_supply_points(&self, item: &str, surface: Option<&str>) -> Result<Json> {
        let surf = self.surf(surface);
        let r = self.bridge().call("find_supply_points", json!({"item": item, "surface": surf}))?;
        Ok(if truthy(&r) { r } else { json!({}) })
    }

    pub fn list_raw_surfaces(&self, known: &[String]) -> Vec<Json> {
        let b = self.bridge();
        let mut raw: Vec<Json> = Vec::new();
        for cmd in ["list_surfaces", "surfaces_info"] {
            if let Ok(resp) = b.call(cmd, json!({})) {
                raw = resp.list_of("surfaces").to_vec();
                if !raw.is_empty() {
                    break;
                }
            }
        }
        if raw.is_empty() {
            let mut seen: Vec<String> = Vec::new();
            for s in std::iter::once(self.surface()).chain(known.iter().cloned()) {
                if !seen.contains(&s) {
                    seen.push(s);
                }
            }
            raw = seen.iter().map(|s| json!({"name": s, "is_platform": is_platform_surface(s)})).collect();
        }
        raw
    }

    pub fn hazard_status(&self, surface: Option<&str>) -> Json {
        let surf = self.surf(surface);
        let planet = canonical_planet(&surf);
        let prof = planet_profile(&surf);
        let mut out = json!({"surface": surf, "planet": planet, "hazards": prof.hazards, "pollutant": prof.pollutant, "wall_safe": prof.wall_safe});
        let b = self.bridge();
        let safe = |cmd: &str, args: Json| -> Option<Json> {
            match b.call(cmd, args) {
                Ok(r) => Some(if r.is_object() { r } else { json!({}) }),
                Err(e) => {
                    crate::log_debug!("fai.perception", "hazard_status {}({}) 跳过：{}", cmd, surf, e);
                    None
                }
            }
        };
        let ival = |v: &Json, k: &str| v.opt(k).filter(|x| truthy(x)).and_then(as_i64).unwrap_or(0);
        match planet.as_str() {
            "fulgora" => {
                if let Some(lc) = safe("lightning_coverage", json!({"surface": surf})) {
                    out["lightning"] = lc;
                }
            }
            "aquilo" => {
                if let Some(th) = safe("thermal_status", json!({"surface": surf})) {
                    out["thermal"] = th;
                }
            }
            "vulcanus" => {
                if let Some(dm) = safe("demolisher_territories", json!({"surface": surf})) {
                    out["demolishers"] = dm;
                }
            }
            "nauvis" | "gleba" => {
                if let Some(tur) = safe("turret_status", json!({"min": 10, "surface": surf})) {
                    out["defense"] = json!({
                        "turrets": tur.list_of("turrets").len(),
                        "by_type": tur.or_else("by_type", &json!({})).clone(),
                        "low": ival(&tur, "low"),
                        "damaged": ival(&tur, "damaged"),
                    });
                }
                if let Some(en) = safe("enemy_bases", json!({"surface": surf, "radius": 400})) {
                    let bases = en.list_of("bases");
                    let sum = |k: &str| bases.iter().map(|b| ival(b, k)).sum::<i64>();
                    let or = |a: i64, b: usize| if a != 0 { a } else { b as i64 };
                    out["enemies"] = json!({
                        "spawners": or(sum("spawners"), en.list_of("spawners").len()),
                        "worms": or(sum("worms"), en.list_of("worms").len()),
                        "spiders": sum("spiders"),
                        "clusters": or(bases.len() as i64, en.list_of("clusters").len()),
                        "evolution": en.key("evolution").cloned().unwrap_or(Value::Null),
                    });
                }
            }
            "space-platform" => {
                if let Some(tur) = safe("turret_status", json!({"min": 10, "surface": surf})) {
                    out["defense"] = json!({
                        "turrets": tur.list_of("turrets").len(),
                        "by_type": tur.or_else("by_type", &json!({})).clone(),
                        "low": ival(&tur, "low"),
                    });
                }
            }
            _ => {}
        }
        out
    }
}

pub fn tiles_set<I: IntoIterator<Item = Tile>>(it: I) -> HashSet<Tile> {
    it.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::utils::Error;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn land_around_stops_at_water_but_not_at_cliffs() {
        let mut grid = Grid::new(0, 0, 7, 1);
        grid.cells.copy_from_slice(b".X.R~..");
        let land = grid.land_around((0, 0));
        assert_eq!(land.len(), 4);
        assert!(land.contains(&(3, 0)) && !land.contains(&(5, 0)));
        assert!(grid.land_around((4, 0)).is_empty());
    }

    struct SyncMockBridge {
        sig: String,
        tech_researched: AtomicBool,
        calls: Mutex<Vec<(String, Json)>>,
        support_sync: bool,
        gen_calls: AtomicUsize,
    }

    impl Bridge for SyncMockBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            self.calls.lock().unwrap().push((cmd.to_string(), args.clone()));
            match cmd {
                "set_config" => Ok(json!({"changed": ["out_chunk_size"]})),
                "generate_chunks" => {
                    self.gen_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"missing": 0, "chunks": args["chunks"]}))
                }
                "export_prototypes" => {
                    let kind = args["kind"].as_str().unwrap_or("");
                    let researched = self.tech_researched.load(Ordering::SeqCst);
                    if kind == "sync" {
                        if !self.support_sync {
                            return Err(Error::Bridge { cmd: cmd.into(), err: "未知的原型类别 sync".into(), tick: None });
                        }
                        if args.get("have_sig").and_then(Json::as_str) == Some(self.sig.as_str()) {
                            return Ok(json!({
                                "sig": self.sig,
                                "cached": true,
                                "surfaces": {"nauvis": {"name": "nauvis", "gravity": 10, "pressure": 1000, "magnetic_field": 90, "solar_power": 100, "properties": {}}},
                                "recipe_enabled": if researched { json!(["iron-gear-wheel", "steel-plate"]) } else { json!(["iron-gear-wheel"]) },
                                "recipe_pb": if researched { json!({"steel-plate": 0.2}) } else { json!({}) },
                                "tech_state": {
                                    "steel-processing": [researched, 1, 50]
                                }
                            }));
                        }
                        return Ok(json!({
                            "sig": self.sig,
                            "cached": false,
                            "recipes": {
                                "iron-gear-wheel": {"t": 0.5, "i": [["item", "iron-plate", 2]], "p": [["item", "iron-gear-wheel", 1]], "c": ["crafting"], "e": true},
                                "steel-plate": {"t": 16.0, "i": [["item", "iron-plate", 5]], "p": [["item", "steel-plate", 1]], "c": ["smelting"], "e": researched}
                            },
                            "technologies": {
                                "steel-processing": {"r": researched, "p": [], "u": ["steel-plate"], "n": 50, "i": [["automation-science-pack", 1]], "s": 5.0, "lv": 1, "en": true},
                                "hidden-disabled": {"r": false, "p": [], "u": [], "n": 10, "i": [], "s": 5.0, "lv": 1, "en": false}
                            },
                            "machines": {},
                            "logistics": {},
                            "modules": {},
                            "resources": {},
                            "sa_entities": {},
                            "surfaces": {"nauvis": {"name": "nauvis", "gravity": 10, "pressure": 1000, "magnetic_field": 90, "solar_power": 100, "properties": {}}},
                            "items": {},
                            "tiles": {}
                        }));
                    }
                    match kind {
                        "recipes" => Ok(json!({
                            "iron-gear-wheel": {"t": 0.5, "i": [["item", "iron-plate", 2]], "p": [["item", "iron-gear-wheel", 1]], "c": ["crafting"], "e": true}
                        })),
                        "technologies" => Ok(json!({
                            "steel-processing": {"r": researched, "p": [], "u": ["steel-plate"], "n": 50, "i": [["automation-science-pack", 1]], "s": 5.0, "lv": 1}
                        })),
                        _ => Ok(json!({})),
                    }
                }
                _ => Ok(json!({})),
            }
        }
    }

    #[test]
    fn proto_sync_uses_single_call_and_updates_dynamic_state() {
        let _lock_guard = std::env::var("FAI_PROTO_CACHE_DIR").ok();
        let tmp = std::env::temp_dir().join(format!("fai-test-proto-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::env::set_var("FAI_PROTO_CACHE_DIR", &tmp);

        let bridge = Arc::new(SyncMockBridge {
            sig: "v1;base=2.1.24".into(),
            tech_researched: AtomicBool::new(false),
            calls: Mutex::new(Vec::new()),
            support_sync: true,
            gen_calls: AtomicUsize::new(0),
        });
        let engine = PerceptionEngine::new(Arc::new(RwLock::new(Settings::default())), bridge.clone(), None, None);
        let first = engine.refresh_game_data().unwrap();
        assert_eq!(first["techs"], 1);
        assert_eq!(first["researched"], 0);
        assert!(!engine.tech().recipe_enabled("steel-plate"));
        // Only 1 set_config + 1 export_prototypes(sync)
        assert_eq!(bridge.calls.lock().unwrap().len(), 2);

        // Simulate researching steel-processing + productivity bonus
        bridge.tech_researched.store(true, Ordering::SeqCst);
        let second = engine.refresh_game_data().unwrap();
        assert_eq!(second["techs"], 1);
        assert_eq!(second["researched"], 1);
        assert!(engine.tech().recipe_enabled("steel-plate"));
        assert!((engine.data().recipes["steel-plate"].prod_bonus - 0.2).abs() < 1e-9);
        // Second refresh sent ONLY 1 call (no repeat set_config!) with have_sig
        let calls = bridge.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2].0, "export_prototypes");
        assert_eq!(calls[2].1["have_sig"], "v1;base=2.1.24");
        drop(calls);

        // Fresh engine (simulating new fai-mcp process) hits disk cache on first call!
        let engine2 = PerceptionEngine::new(Arc::new(RwLock::new(Settings::default())), bridge.clone(), None, None);
        let third = engine2.refresh_game_data().unwrap();
        assert_eq!(third["researched"], 1);
        assert!(engine2.tech().recipe_enabled("steel-plate"));
        let calls = bridge.calls.lock().unwrap();
        assert_eq!(calls.last().unwrap().1["have_sig"], "v1;base=2.1.24");
        drop(calls);

        // Chunk generation cache skips repeat calls for same area
        engine.ensure_chunks(0.0, 0.0, 64.0, 64.0, Some("nauvis"));
        let g1 = bridge.gen_calls.load(Ordering::SeqCst);
        assert!(g1 >= 1);
        engine.ensure_chunks(0.0, 0.0, 64.0, 64.0, Some("nauvis"));
        assert_eq!(bridge.gen_calls.load(Ordering::SeqCst), g1);

        let _ = std::fs::remove_dir_all(&tmp);
        match _lock_guard {
            Some(v) => std::env::set_var("FAI_PROTO_CACHE_DIR", v),
            None => std::env::remove_var("FAI_PROTO_CACHE_DIR"),
        }
    }

    #[test]
    fn proto_sync_falls_back_to_legacy_bridge() {
        let bridge = Arc::new(SyncMockBridge {
            sig: "v1".into(),
            tech_researched: AtomicBool::new(true),
            calls: Mutex::new(Vec::new()),
            support_sync: false,
            gen_calls: AtomicUsize::new(0),
        });
        let engine = PerceptionEngine::new(Arc::new(RwLock::new(Settings::default())), bridge.clone(), None, None);
        let res = engine.refresh_game_data().unwrap();
        assert_eq!(res["recipes"], 1);
        assert_eq!(res["researched"], 1);
    }

    #[test]
    fn stale_research_is_reread_before_planning_unless_a_test_pinned_it() {
        let bridge = Arc::new(SyncMockBridge {
            sig: "v1".into(),
            tech_researched: AtomicBool::new(false),
            calls: Mutex::new(Vec::new()),
            support_sync: false,
            gen_calls: AtomicUsize::new(0),
        });
        let engine = PerceptionEngine::new(Arc::new(RwLock::new(Settings::default())), bridge.clone(), None, None);
        engine.refresh_tech_if_stale(600.0).unwrap();
        assert!(!engine.tech().researched("steel-processing"));
        bridge.tech_researched.store(true, Ordering::SeqCst);
        // Read moments ago: the cached state stands.
        engine.refresh_tech_if_stale(600.0).unwrap();
        assert!(!engine.tech().researched("steel-processing"));
        // Older than allowed: research finished since, so it is read again.
        engine.refresh_tech_if_stale(-1.0).unwrap();
        assert!(engine.tech().researched("steel-processing"));
        // A state a test sets by hand is never overwritten.
        engine.set_tech(TechState::default());
        engine.refresh_tech_if_stale(-1.0).unwrap();
        assert!(!engine.tech().researched("steel-processing"));
    }

    #[test]
    fn build_policy_syncs_mode_and_hot_reloads_config_toml() {
        struct ModeMockBridge {
            cfg: Mutex<Json>,
            sets: Mutex<Vec<Json>>,
        }
        impl Bridge for ModeMockBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "get_config" => Ok(self.cfg.lock().unwrap().clone()),
                    "set_config" => {
                        self.sets.lock().unwrap().push(args.clone());
                        let mut c = self.cfg.lock().unwrap();
                        if let (Some(dst), Some(src)) = (c.as_object_mut(), args.as_object()) {
                            for (k, v) in src {
                                dst.insert(k.clone(), v.clone());
                            }
                        }
                        Ok(json!({"ok": true}))
                    }
                    _ => Ok(json!({})),
                }
            }
        }
        let tmp = std::env::temp_dir().join(format!("fai-hot-reload-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&tmp).unwrap();
        let cfg_path = tmp.join("config.toml");
        std::fs::write(&cfg_path, "build_mode = \"instant\"\n").unwrap();
        let settings = crate::core::config::load_settings(Some(&cfg_path), Some(&std::collections::HashMap::new())).unwrap();
        let bridge = Arc::new(ModeMockBridge {
            cfg: Mutex::new(json!({"build_mode": "ghost", "free_materials": false, "build_mode_from_game": false})),
            sets: Mutex::new(Vec::new()),
        });
        let engine = PerceptionEngine::new(Arc::new(RwLock::new(settings)), bridge.clone(), None, None);

        // 1) Startup config (instant) syncs to Lua when build_mode_from_game == false
        assert_eq!(engine.build_policy(), (BuildMode::Instant, false));
        assert_eq!(bridge.cfg.lock().unwrap()["build_mode"], "instant");

        // 2) In-game change (build_mode_from_game=true) wins over startup config
        *bridge.cfg.lock().unwrap() = json!({"build_mode": "character", "free_materials": true, "build_mode_from_game": true});
        engine.invalidate_margin_cache();
        assert_eq!(engine.build_policy(), (BuildMode::Character, true));

        // 3) Editing config.toml on disk hot-reloads immediately and clears build_mode_from_game
        std::fs::write(&cfg_path, "build_mode = \"ghost\" # edited\n").unwrap();
        assert_eq!(engine.build_policy(), (BuildMode::Ghost, false));
        assert_eq!(bridge.cfg.lock().unwrap()["build_mode"], "ghost");
        assert_eq!(bridge.cfg.lock().unwrap()["build_mode_from_game"], false);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
