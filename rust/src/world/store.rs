//! L3 单一事实源世界账本：统一持久化 + 串行事务锁 + 不变式守卫。
//!
//! 每个表面一个原子快照文件 `<state_root>/worlds/<surface>.world.json`。
//! 防并发覆盖：
//! - 提交时额外持有跨进程文件锁 `<file>.lock`（MCP 服务与常驻 agent 同时运行时不会互相覆盖）；
//! - 读取前比对文件修改时间与长度。提交前在文件锁内重新读取内容，校验相同才复用已解析账本。

use super::ledgers::*;
use super::migration::{collect_legacy_surface, discover_legacy_surfaces, LegacyMigrationBundle};
use super::plans::{DeferredHook, Plan, PlanRecord};
use super::spatial::*;
use crate::core::utils::{dumps_indent, BoxI, Error, Json, Map, Result, Tile};
use crate::rules::surface_ctx::{canonical_planet, sanitize_surface_name, world_snapshot_path, DEFAULT_SURFACE};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

struct Sha256Writer<W: Write> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> Sha256Writer<W> {
    fn new(inner: W) -> Self {
        Self { inner, hasher: Sha256::new() }
    }
    fn finish(mut self) -> std::io::Result<[u8; 32]> {
        self.inner.flush()?;
        Ok(self.hasher.finalize().into())
    }
}

impl<W: Write> Write for Sha256Writer<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct TrialMeta {
    spatial: SpatialRegistryState,
    flow: FlowLedgerState,
    power: PowerLedgerState,
    swarm: SwarmLedgerState,
}

pub fn world_invariant(invariant: &str, msg: &str) -> Error {
    Error::Command(format!("[{}] {}", invariant, msg))
}

fn two() -> i64 {
    2
}
fn nauvis() -> String {
    DEFAULT_SURFACE.into()
}
fn bus_main() -> String {
    "bus-main".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorldSnapshot {
    #[serde(default = "two")]
    pub schema_version: i64,
    #[serde(default = "nauvis")]
    pub surface: String,
    #[serde(default = "nauvis")]
    pub planet: String,
    #[serde(default = "bus_main")]
    pub active_district: String,
    #[serde(default)]
    pub spatial: SpatialRegistryState,
    #[serde(default)]
    pub flow: FlowLedgerState,
    #[serde(default)]
    pub power: PowerLedgerState,
    #[serde(default)]
    pub assets: AssetLedgerState,
    #[serde(default)]
    pub plans: IndexMap<String, PlanRecord>,
    #[serde(default)]
    pub hooks: IndexMap<String, DeferredHook>,
    #[serde(default)]
    pub swarm: SwarmLedgerState,
    #[serde(default)]
    pub district_data: IndexMap<String, Json>,
    #[serde(default)]
    pub starter_handoff_done: bool,
}

impl Default for WorldSnapshot {
    fn default() -> Self {
        WorldSnapshot {
            schema_version: 2,
            surface: DEFAULT_SURFACE.into(),
            planet: DEFAULT_SURFACE.into(),
            active_district: "bus-main".into(),
            spatial: Default::default(),
            flow: Default::default(),
            power: Default::default(),
            assets: Default::default(),
            plans: IndexMap::new(),
            hooks: IndexMap::new(),
            swarm: Default::default(),
            district_data: IndexMap::new(),
            starter_handoff_done: false,
        }
    }
}

impl WorldSnapshot {
    pub fn spatial_registry(&self) -> SpatialRegistry<'_> {
        SpatialRegistry::new(&self.spatial, AssetLedger::new(&self.assets).player_tile_set())
    }
    pub fn flow_ledger(&self) -> FlowLedger<'_> {
        FlowLedger::new(&self.flow)
    }
    pub fn power_ledger(&self) -> PowerLedger<'_> {
        PowerLedger::new(&self.power)
    }
    pub fn asset_ledger(&self) -> AssetLedger<'_> {
        AssetLedger::new(&self.assets)
    }
    pub fn to_json_text(&self) -> String {
        dumps_indent(&serde_json::to_value(self).unwrap_or(Value::Null), 2)
    }
}

/// 原子状态变更事务批次（唯一合法写入路径）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorldTransaction {
    pub description: String,
    pub set_active_district: Option<String>,
    pub set_starter_handoff_done: Option<bool>,
    pub lease_districts: Vec<DistrictLease>,
    pub release_districts: Vec<String>,
    pub add_ports: Vec<ExternalPort>,
    pub connect_ports: IndexMap<String, String>,
    pub lease_corridors: Vec<CorridorLease>,
    pub release_corridors: Vec<String>,
    pub add_hard_occupancy: Vec<BoxI>,
    pub set_no_ai_boxes: Option<Vec<BoxI>>,
    pub add_human_tiles: Vec<Tile>,
    pub human_margin: Option<i64>,
    pub upsert_contracts: Vec<FlowContract>,
    pub remove_contracts: Vec<String>,
    pub can_use_circuit_meters: Option<bool>,
    pub power_network_id: String,
    pub upsert_generators_mw: IndexMap<String, f64>,
    pub remove_generators: Vec<String>,
    pub upsert_loads_mw: IndexMap<String, f64>,
    pub remove_loads: Vec<String>,
    pub set_installed_capacity_mw: Option<f64>,
    pub set_peak_demand_mw: Option<f64>,
    pub has_prerequisite_power_step: bool,
    pub allow_cold_start: bool,
    pub upsert_assets: Vec<AssetRecord>,
    pub remove_assets: Vec<String>,
    pub record_player_tiles: Vec<Tile>,
    pub mutate_asset_ids: Vec<String>,
    pub mutate_tiles: Vec<Tile>,
    pub upsert_plans: Vec<PlanRecord>,
    pub expected_plans: IndexMap<String, Option<PlanRecord>>,
    pub remove_plans: Vec<String>,
    pub update_hooks: IndexMap<String, Vec<DeferredHook>>,
    pub upsert_hooks: Vec<DeferredHook>,
    pub remove_hooks: Vec<String>,
    pub upsert_engineers: Vec<EngineerSpec>,
    pub remove_engineers: Vec<String>,
    pub upsert_locks: Vec<SwarmLockRecord>,
    pub release_locks: Vec<String>,
    pub set_swarm_authorized: Option<bool>,
    pub district_data_updates: IndexMap<String, Json>,
    #[serde(default)]
    pub expected_district_data: IndexMap<String, Option<Json>>,
    pub remove_district_data: Vec<String>,
}

impl WorldTransaction {
    pub fn new(desc: impl Into<String>) -> Self {
        WorldTransaction { description: desc.into(), power_network_id: "main".into(), ..Default::default() }
    }
    fn power_touched(&self) -> bool {
        !self.upsert_generators_mw.is_empty()
            || !self.remove_generators.is_empty()
            || !self.upsert_loads_mw.is_empty()
            || !self.remove_loads.is_empty()
            || self.set_installed_capacity_mw.is_some()
            || self.set_peak_demand_mw.is_some()
    }
}

#[derive(Clone)]
struct Cached {
    snap: WorldSnapshot,
    stamp: Option<(SystemTime, u64)>,
    digest: Option<[u8; 32]>,
}

/// 状态读写计时（性能报告用）。
#[derive(Debug, Clone, Default)]
pub struct StoreStats {
    pub commits: u64,
    pub commit_s: f64,
    pub loads: u64,
    pub load_s: f64,
    pub reloads_external: u64,
}

/// 线程安全的单一事实源世界账本管理器。
pub struct WorldStore {
    pub state_root: PathBuf,
    pub default_surface: String,
    inner: Mutex<HashMap<String, Cached>>,
    pub stats: Mutex<StoreStats>,
}

fn file_stamp(p: &Path) -> Option<(SystemTime, u64)> {
    let md = std::fs::metadata(p).ok()?;
    Some((md.modified().ok()?, md.len()))
}

pub(crate) fn lock_file(p: &Path) -> Result<std::fs::File> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let lp = p.with_file_name(format!("{}.lock", p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()));
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(lp)?;
    f.lock()?;
    Ok(f)
}

pub(crate) fn try_lock_file(p: &Path) -> Result<Option<std::fs::File>> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let lp = p.with_file_name(format!("{}.lock", p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()));
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(lp)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err.into()),
    }
}

impl WorldStore {
    pub fn new(state_root: &Path, default_surface: &str) -> Arc<WorldStore> {
        Arc::new(WorldStore {
            state_root: state_root.to_path_buf(),
            default_surface: default_surface.to_string(),
            inner: Mutex::new(HashMap::new()),
            stats: Mutex::new(StoreStats::default()),
        })
    }

    fn surf(&self, surface: Option<&str>) -> String {
        let s = surface.unwrap_or(&self.default_surface).trim().to_string();
        if s.is_empty() {
            self.default_surface.clone()
        } else {
            s
        }
    }

    fn cache_key(&self, surface: &str) -> String {
        sanitize_surface_name(surface).to_lowercase()
    }

    pub fn path_for(&self, surface: Option<&str>) -> PathBuf {
        world_snapshot_path(&self.state_root, &self.surf(surface))
    }

    /// Serialize planning + game mutation across Rust processes sharing this ledger.
    /// The separate lock lets the holder commit the WorldStore while it owns this lease.
    pub fn lock_game_mutation(&self, surface: Option<&str>) -> Result<std::fs::File> {
        lock_file(&self.path_for(surface).with_extension("json.game-mutation"))
    }

    /// Non-blocking attempt to acquire the per-surface game mutation lease.
    /// Returns `Ok(None)` immediately when another writer holds the lock.
    pub fn try_lock_game_mutation(&self, surface: Option<&str>) -> Result<Option<std::fs::File>> {
        try_lock_file(&self.path_for(surface).with_extension("json.game-mutation"))
    }

    fn snapshot_from_bundle(b: &LegacyMigrationBundle) -> WorldSnapshot {
        WorldSnapshot {
            schema_version: 2,
            surface: b.surface.clone(),
            planet: b.planet.clone(),
            active_district: b.active_district.clone(),
            spatial: SpatialRegistryState { districts: b.districts.clone(), ..Default::default() },
            assets: AssetLedgerState { assets: b.assets.clone(), player_tiles: vec![] },
            plans: b.plans.clone(),
            hooks: b.hooks.clone(),
            swarm: b.swarm.clone(),
            district_data: b.district_data.clone(),
            ..Default::default()
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Cached>> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn read_file(
        &self, p: &Path, stamp: Option<(SystemTime, u64)>, previous: Option<[u8; 32]>,
    ) -> Result<Option<Cached>> {
        let _timer = crate::core::timing::stage("state_read");
        let t0 = std::time::Instant::now();
        let mut file = std::fs::File::open(p)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let digest = Some(hasher.finalize().into());
        if digest == previous {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(0))?;
        let snap: WorldSnapshot = serde_json::from_reader(BufReader::with_capacity(64 * 1024, file))
            .map_err(|e| Error::Value(format!("世界账本 {} 解析失败：{}", p.display(), e)))?;
        let mut st = self.stats.lock().unwrap();
        st.loads += 1;
        st.load_s += t0.elapsed().as_secs_f64();
        Ok(Some(Cached { snap, stamp, digest }))
    }

    fn write_snapshot(&self, p: &Path, snap: &WorldSnapshot) -> Result<[u8; 32]> {
        let _timer = crate::core::timing::stage("state_write");
        if let Some(parent) = p.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let tid = format!("{:?}", std::thread::current().id())
            .replace(|c: char| !c.is_ascii_alphanumeric(), "");
        let tmp = p.with_file_name(format!("{}.{}.{}.tmp", name, std::process::id(), tid));
        let digest = (|| -> Result<[u8; 32]> {
            let file = std::fs::File::create(&tmp)?;
            let mut writer = Sha256Writer::new(BufWriter::with_capacity(64 * 1024, file));
            serde_json::to_writer(&mut writer, snap)?;
            Ok(writer.finish()?)
        })();
        let digest = match digest {
            Ok(d) => d,
            Err(err) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(err);
            }
        };
        let mut last = None;
        for _ in 0..20 {
            match std::fs::rename(&tmp, p) {
                Ok(()) => return Ok(digest),
                Err(e) => {
                    last = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
        }
        let _ = std::fs::remove_file(&tmp);
        Err(last.map(Error::from).unwrap_or_else(|| Error::Io("rename failed".into())))
    }

    /// 加载（含外部修改检测）；返回缓存条目的可变引用。
    fn load_or_init<'a>(
        &self, map: &'a mut HashMap<String, Cached>, surface: &str, already_locked: bool,
    ) -> Result<&'a mut Cached> {
        let key = self.cache_key(surface);
        let p = self.path_for(Some(surface));
        let stamp = file_stamp(&p);
        let need_reload = match map.get(&key) {
            Some(c) => already_locked || c.stamp != stamp,
            None => true,
        };
        if need_reload {
            let reloading = map.contains_key(&key);
            let cached = if stamp.is_some() {
                self.read_file(&p, stamp, map.get(&key).and_then(|entry| entry.digest))?
            } else if let Some(bundle) = collect_legacy_surface(&self.state_root, surface) {
                let _g = if already_locked { None } else { Some(lock_file(&p)?) };
                let stamp = file_stamp(&p);
                if stamp.is_some() {
                    self.read_file(&p, stamp, None)?
                } else {
                    let snap = Self::snapshot_from_bundle(&bundle);
                    Self::validate_invariants(&snap, &WorldTransaction::new(format!("migrate_legacy:{}", surface)), None)?;
                    let digest = Some(self.write_snapshot(&p, &snap)?);
                    Some(Cached { snap, stamp: file_stamp(&p), digest })
                }
            } else {
                let snap = WorldSnapshot {
                    surface: surface.to_string(), planet: canonical_planet(surface), ..Default::default()
                };
                Some(Cached { snap, stamp: None, digest: None })
            };
            if let Some(cached) = cached {
                if reloading {
                    self.stats.lock().unwrap().reloads_external += 1;
                }
                map.insert(key.clone(), cached);
            } else if let Some(entry) = map.get_mut(&key) {
                entry.stamp = stamp;
            }
        }
        Ok(map.get_mut(&key).unwrap())
    }

    pub fn migrate_legacy(&self, surface: Option<&str>, all_surfaces: bool, overwrite: bool) -> Result<Json> {
        let mut map = self.lock();
        let targets = if all_surfaces { discover_legacy_surfaces(&self.state_root) } else { vec![self.surf(surface)] };
        let (mut migrated, mut skipped) = (Vec::new(), Vec::new());
        let mut sources = serde_json::Map::new();
        for surf in targets {
            let p = self.path_for(Some(&surf));
            let _g = lock_file(&p)?;
            if p.exists() && !overwrite {
                skipped.push(surf);
                continue;
            }
            let Some(bundle) = collect_legacy_surface(&self.state_root, &surf) else {
                skipped.push(surf);
                continue;
            };
            let snap = Self::snapshot_from_bundle(&bundle);
            Self::validate_invariants(&snap, &WorldTransaction::new(format!("migrate_legacy:{}", surf)), None)?;
            let digest = Some(self.write_snapshot(&p, &snap)?);
            map.insert(self.cache_key(&surf), Cached { snap, stamp: file_stamp(&p), digest });
            sources.insert(surf.clone(), json!(bundle.sources));
            migrated.push(surf);
        }
        Ok(json!({"ok": true, "migrated": migrated, "skipped": skipped, "sources": sources}))
    }

    /// 返回指定表面的只读快照副本。
    pub fn snapshot(&self, surface: Option<&str>) -> Result<WorldSnapshot> {
        let surf = self.surf(surface);
        let mut map = self.lock();
        Ok(self.load_or_init(&mut map, &surf, false)?.snap.clone())
    }

    /// 只读访问（不拷贝整本快照）。
    pub fn with_snapshot<R>(&self, surface: Option<&str>, f: impl FnOnce(&WorldSnapshot) -> R) -> Result<R> {
        let surf = self.surf(surface);
        let mut map = self.lock();
        Ok(f(&self.load_or_init(&mut map, &surf, false)?.snap))
    }

    pub fn plans(&self, surface: Option<&str>) -> Result<IndexMap<String, PlanRecord>> {
        self.with_snapshot(surface, |s| s.plans.clone())
    }

    pub fn list_known_surfaces(&self) -> Vec<String> {
        let map = self.lock();
        let mut seen: HashSet<String> = HashSet::new();
        let mut names = Vec::new();
        for (k, c) in map.iter() {
            if seen.insert(k.clone()) {
                names.push(c.snap.surface.clone());
            }
        }
        drop(map);
        let wdir = self.state_root.join("worlds");
        if wdir.is_dir() {
            let mut files: Vec<String> = std::fs::read_dir(&wdir)
                .map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.ends_with(".world.json")).collect())
                .unwrap_or_default();
            files.sort();
            for f in files {
                let s = f[..f.len() - ".world.json".len()].to_string();
                if !s.is_empty() && seen.insert(s.to_lowercase()) {
                    names.push(s);
                }
            }
        }
        for s in discover_legacy_surfaces(&self.state_root) {
            if seen.insert(self.cache_key(&s)) {
                names.push(s);
            }
        }
        if !seen.contains(&self.cache_key(&self.default_surface)) {
            names.insert(0, self.default_surface.clone());
        }
        names
    }

    pub fn is_cold_start(&self, surface: Option<&str>) -> Result<bool> {
        self.with_snapshot(surface, |s| {
            if s.starter_handoff_done {
                return false;
            }
            let has_power = s.power_ledger().total_capacity_mw(None) > 0.0;
            let has_auto = s.spatial.districts.values().any(|d| d.kind != "starter" && d.kind != "defense");
            !has_power && !has_auto
        })
    }

    /// 在串行锁（进程内 + 跨进程文件锁）保护下原地应用事务、校验全部不变式，
    /// 失败时无损回滚，通过后流式原子落盘并按需投影返回结果（避免深拷贝整本大账本）。
    pub fn commit_with<R>(
        &self,
        tx: &WorldTransaction,
        surface: Option<&str>,
        project: impl FnOnce(&WorldSnapshot) -> R,
    ) -> Result<R> {
        let _tg = crate::core::timing::stage("state_io");
        let t0 = std::time::Instant::now();
        let surf = self.surf(surface);
        let p = self.path_for(Some(&surf));
        let mut map = self.lock();
        let _flock = lock_file(&p)?;
        // Under the writer lock, refresh even if a same-size replacement has the same timestamp.
        let cur = self.load_or_init(&mut map, &surf, true)?;
        for (key, expected) in &tx.expected_plans {
            if cur.snap.plans.get(key) != expected.as_ref() {
                return Err(Error::Command(format!("计划 {key} 已被其他进程修改；请重新读取再继续")));
            }
        }
        for (key, expected) in &tx.expected_district_data {
            if cur.snap.district_data.get(key) != expected.as_ref() {
                return Err(Error::Command(format!("工业区 {key} 状态已变化，施工账本需要核对")));
            }
        }
        for r in &tx.upsert_assets {
            if let Some(pr) = cur.snap.assets.assets.get(&r.asset_id) {
                if pr.owner == "player"
                    && (r.owner != "player"
                        || (r.name.as_str(), r.x, r.y, r.w, r.h)
                            != (pr.name.as_str(), pr.x, pr.y, pr.w, pr.h))
                {
                    return Err(world_invariant(
                        "assets",
                        &format!(
                            "禁止覆盖、缩小或修改既有玩家资产 {}（{} @ ({},{}) {}×{}）",
                            r.asset_id, pr.name, pr.x, pr.y, pr.w, pr.h
                        ),
                    ));
                }
            }
        }
        let mut trial_meta = TrialMeta {
            spatial: cur.snap.spatial.clone(),
            flow: cur.snap.flow.clone(),
            power: cur.snap.power.clone(),
            swarm: cur.snap.swarm.clone(),
        };
        Self::apply_tx_meta(&mut trial_meta, tx);
        let prev_player_tiles_len = cur.snap.assets.player_tiles.len();
        let mut undo_assets: Vec<(String, Option<AssetRecord>)> = Vec::with_capacity(tx.upsert_assets.len());
        if !tx.record_player_tiles.is_empty() {
            let mut ex: HashSet<Tile> = cur.snap.assets.player_tiles.iter().copied().collect();
            for t in &tx.record_player_tiles {
                if ex.insert(*t) {
                    cur.snap.assets.player_tiles.push(*t);
                }
            }
        }
        for r in &tx.upsert_assets {
            if let Some(prev) = cur.snap.assets.assets.get(&r.asset_id) {
                if prev.owner == "player" {
                    continue;
                }
            }
            let prev = cur.snap.assets.assets.insert(r.asset_id.clone(), r.clone());
            undo_assets.push((r.asset_id.clone(), prev));
        }
        if let Err(err) = Self::validate_invariants_parts(&trial_meta, &cur.snap.assets, tx, Some(&cur.snap.spatial)) {
            cur.snap.assets.player_tiles.truncate(prev_player_tiles_len);
            for (aid, prev) in undo_assets.into_iter().rev() {
                match prev {
                    Some(rec) => {
                        cur.snap.assets.assets.insert(aid, rec);
                    }
                    None => {
                        cur.snap.assets.assets.shift_remove(&aid);
                    }
                }
            }
            return Err(err);
        }
        cur.snap.spatial = trial_meta.spatial;
        cur.snap.flow = trial_meta.flow;
        cur.snap.power = trial_meta.power;
        cur.snap.swarm = trial_meta.swarm;
        Self::apply_tx_tail(&mut cur.snap, tx);
        Self::finish_removals(&mut cur.snap, tx);
        match self.write_snapshot(&p, &cur.snap) {
            Ok(digest) => {
                cur.digest = Some(digest);
                cur.stamp = file_stamp(&p);
            }
            Err(err) => {
                cur.digest = None;
                cur.stamp = None;
                return Err(err);
            }
        }
        let mut st = self.stats.lock().unwrap();
        st.commits += 1;
        st.commit_s += t0.elapsed().as_secs_f64();
        Ok(project(&cur.snap))
    }

    /// 原子提交事务且不拷贝整本快照（热路径零 1 GB 克隆）。
    pub fn commit_tx(&self, tx: &WorldTransaction, surface: Option<&str>) -> Result<()> {
        self.commit_with(tx, surface, |_| ())
    }

    /// 原子提交事务并仅返回单个计划记录。
    pub fn commit_plan(&self, tx: &WorldTransaction, plan_id: &str, surface: Option<&str>) -> Result<PlanRecord> {
        self.commit_with(tx, surface, |snap| snap.plans.get(plan_id).cloned())?
            .ok_or_else(|| Error::Command(format!("提交后找不到计划 {plan_id}")))
    }

    /// 在串行锁（进程内 + 跨进程文件锁）保护下应用事务、校验全部不变式，通过后原子落盘并返回最新快照。
    pub fn commit(&self, tx: &WorldTransaction, surface: Option<&str>) -> Result<WorldSnapshot> {
        self.commit_with(tx, surface, Clone::clone)
    }

    fn apply_tx_meta(meta: &mut TrialMeta, tx: &WorldTransaction) {
        for did in &tx.release_districts {
            meta.spatial.districts.shift_remove(did);
        }
        for l in &tx.lease_districts {
            meta.spatial.districts.insert(l.district_id.clone(), l.clone());
        }
        for port in &tx.add_ports {
            if let Some(d) = meta.spatial.districts.get_mut(&port.district_id) {
                d.ports.retain(|p| p.port_id != port.port_id);
                d.ports.push(port.clone());
            }
        }
        for (pid, conn) in &tx.connect_ports {
            for d in meta.spatial.districts.values_mut() {
                for p in d.ports.iter_mut() {
                    if &p.port_id == pid {
                        p.connected_by = Some(conn.clone());
                    }
                }
            }
        }
        for cid in &tx.release_corridors {
            meta.spatial.corridors.shift_remove(cid);
        }
        for c in &tx.lease_corridors {
            meta.spatial.corridors.insert(c.corridor_id.clone(), c.clone());
        }
        meta.spatial.hard_occupancy.extend(tx.add_hard_occupancy.iter().copied());
        if let Some(b) = &tx.set_no_ai_boxes {
            meta.spatial.no_ai_boxes = b.clone();
        }
        if !tx.add_human_tiles.is_empty() {
            let mut ex: HashSet<Tile> = meta.spatial.human_tiles.iter().copied().collect();
            for t in &tx.add_human_tiles {
                if ex.insert(*t) {
                    meta.spatial.human_tiles.push(*t);
                }
            }
        }
        if let Some(m) = tx.human_margin {
            meta.spatial.human_margin = m.max(2);
        }
        if let Some(c) = tx.can_use_circuit_meters {
            meta.flow.can_use_circuit_meters = c;
        }
        for cid in &tx.remove_contracts {
            meta.flow.contracts.shift_remove(cid);
        }
        for c in &tx.upsert_contracts {
            meta.flow.contracts.insert(c.contract_id.clone(), c.clone());
        }
        if tx.power_touched() {
            let nid = if tx.power_network_id.is_empty() { "main".to_string() } else { tx.power_network_id.clone() };
            let net = meta.power.networks.entry(nid.clone()).or_insert_with(|| PowerNetworkRecord::new(&nid));
            for g in &tx.remove_generators {
                net.generators.shift_remove(g);
            }
            for (g, mw) in &tx.upsert_generators_mw {
                net.generators.insert(g.clone(), *mw);
            }
            for l in &tx.remove_loads {
                net.loads.shift_remove(l);
            }
            for (l, mw) in &tx.upsert_loads_mw {
                net.loads.insert(l.clone(), *mw);
            }
            net.recompute_totals(
                !tx.upsert_generators_mw.is_empty() || !tx.remove_generators.is_empty(),
                !tx.upsert_loads_mw.is_empty() || !tx.remove_loads.is_empty(),
            );
            if let Some(v) = tx.set_installed_capacity_mw {
                net.installed_capacity_mw = v;
            }
            if let Some(v) = tx.set_peak_demand_mw {
                net.peak_demand_mw = v;
            }
        }
        if let Some(a) = tx.set_swarm_authorized {
            meta.swarm.player_authorized = a;
        }
        for e in &tx.remove_engineers {
            meta.swarm.engineers.shift_remove(e);
        }
        for s in &tx.upsert_engineers {
            meta.swarm.engineers.insert(s.id.clone(), s.clone());
        }
        for l in &tx.release_locks {
            meta.swarm.locks.shift_remove(l);
        }
        for l in &tx.upsert_locks {
            meta.swarm.locks.insert(l.task_key.clone(), l.clone());
        }
    }

    fn apply_tx_tail(snap: &mut WorldSnapshot, tx: &WorldTransaction) {
        if let Some(d) = &tx.set_active_district {
            snap.active_district = d.clone();
        }
        if let Some(b) = tx.set_starter_handoff_done {
            snap.starter_handoff_done = b;
        }
        for pid in &tx.remove_plans {
            snap.plans.shift_remove(pid);
        }
        for pr in &tx.upsert_plans {
            snap.plans.insert(pr.plan_id.clone(), pr.clone());
            for hk in &pr.pending_hooks {
                snap.hooks.insert(hk.hook_id.clone(), hk.clone());
            }
        }
        for (pid, hooks) in &tx.update_hooks {
            if let Some(p) = snap.plans.get_mut(pid) {
                p.pending_hooks = hooks.clone();
                p.plan.pending_hooks = hooks.clone();
            }
            for hk in hooks {
                snap.hooks.insert(hk.hook_id.clone(), hk.clone());
            }
        }
        for hid in &tx.remove_hooks {
            snap.hooks.shift_remove(hid);
        }
        for hk in &tx.upsert_hooks {
            snap.hooks.insert(hk.hook_id.clone(), hk.clone());
            for pr in snap.plans.values_mut() {
                for ph in pr.pending_hooks.iter_mut() {
                    if ph.hook_id == hk.hook_id {
                        *ph = hk.clone();
                    }
                }
                for ph in pr.plan.pending_hooks.iter_mut() {
                    if ph.hook_id == hk.hook_id {
                        *ph = hk.clone();
                    }
                }
            }
        }
        for k in &tx.remove_district_data {
            snap.district_data.shift_remove(k);
        }
        for (k, v) in &tx.district_data_updates {
            snap.district_data.insert(k.clone(), v.clone());
        }
    }

    fn validate_invariants_parts(
        meta: &TrialMeta,
        assets: &AssetLedgerState,
        tx: &WorldTransaction,
        previous_spatial: Option<&SpatialRegistryState>,
    ) -> Result<()> {
        let mut new_d: HashSet<String> = HashSet::new();
        for l in &tx.lease_districts {
            let prev = previous_spatial.and_then(|p| p.districts.get(&l.district_id));
            if prev.map(|p| p.bounds != l.bounds).unwrap_or(true) {
                new_d.insert(l.district_id.clone());
            }
        }
        let previous_bounds: HashMap<String, BoxI> = new_d
            .iter()
            .filter_map(|id| Some((id.clone(), previous_spatial?.districts.get(id)?.bounds)))
            .collect();
        let mut new_c: HashSet<String> = HashSet::new();
        for c in &tx.lease_corridors {
            let prev = previous_spatial.and_then(|p| p.corridors.get(&c.corridor_id));
            if prev.map(|p| p.boxes != c.boxes).unwrap_or(true) {
                new_c.insert(c.corridor_id.clone());
            }
        }
        for port in &tx.add_ports {
            if !meta.spatial.districts.contains_key(&port.district_id) {
                return Err(world_invariant("spatial", &format!("无法为不存在的领地 {} 注册外部端口 {}", port.district_id, port.port_id)));
            }
        }
        SpatialRegistry::new(&meta.spatial, AssetLedger::new(assets).player_tile_set())
            .assert_no_overlap(&[], &[], Some(meta.spatial.human_margin), Some(&new_d), Some(&new_c), &previous_bounds)
            .map_err(|e| world_invariant("spatial", &e.to_string()))?;
        FlowLedger::new(&meta.flow)
            .assert_contracts_balanced(Some(meta.flow.can_use_circuit_meters), 1e-3)
            .map_err(|e| world_invariant("flow", &e.to_string()))?;
        if tx.power_touched() {
            PowerLedger::new(&meta.power)
                .assert_margin_ok(tx.has_prerequisite_power_step, tx.allow_cold_start, 1e-6)
                .map_err(|e| world_invariant("power", &e.to_string()))?;
        }
        let mut target_ids: Vec<String> = tx.mutate_asset_ids.clone();
        target_ids.extend(tx.remove_assets.iter().cloned());
        target_ids.extend(tx.upsert_assets.iter().filter(|r| r.owner == "ai").map(|r| r.asset_id.clone()));
        let mut target_tiles: Vec<Tile> = tx.mutate_tiles.clone();
        let mut tap: HashSet<Tile> = HashSet::new();
        for r in &tx.upsert_assets {
            if r.owner == "ai" {
                let ts = r.tiles();
                if r.tap_authorized {
                    tap.extend(ts.iter().copied());
                }
                target_tiles.extend(ts);
            }
        }
        AssetLedger::new(assets)
            .assert_ai_ownership_only(&target_ids, &target_tiles, &meta.spatial.human_tiles, &meta.spatial.no_ai_boxes, meta.spatial.human_margin, &tap)
            .map_err(|e| world_invariant("assets", &e.to_string()))?;
        if !tx.upsert_engineers.is_empty() && !meta.swarm.player_authorized {
            return Err(world_invariant("swarm", "违反 C5 玩家主权约束：未获玩家显式授权（player_authorized=False），严禁创建或静默自增虚拟工程师"));
        }
        Ok(())
    }

    fn validate_invariants(trial: &WorldSnapshot, tx: &WorldTransaction, previous: Option<&WorldSnapshot>) -> Result<()> {
        let meta = TrialMeta {
            spatial: trial.spatial.clone(),
            flow: trial.flow.clone(),
            power: trial.power.clone(),
            swarm: trial.swarm.clone(),
        };
        Self::validate_invariants_parts(&meta, &trial.assets, tx, previous.map(|p| &p.spatial))
    }

    fn finish_removals(trial: &mut WorldSnapshot, tx: &WorldTransaction) {
        let up: HashSet<&String> = tx.upsert_assets.iter().map(|r| &r.asset_id).collect();
        for aid in &tx.remove_assets {
            if !up.contains(aid) {
                trial.assets.assets.shift_remove(aid);
            }
        }
    }

    /// Update a single plan only if the previously observed record still matches.
    pub fn replace_plan(&self, expected: &PlanRecord, plan: &Plan, surface: Option<&str>) -> Result<WorldSnapshot> {
        if expected.plan_id != plan.id {
            return Err(Error::Command("不能用不同 ID 的计划覆盖现有计划".into()));
        }
        let mut tx = WorldTransaction::new(format!("replace_plan:{}", plan.id));
        Self::stage_plan_update(&mut tx, expected, plan);
        self.commit(&tx, surface)
    }

    pub(crate) fn stage_plan_update(tx: &mut WorldTransaction, expected: &PlanRecord, plan: &Plan) {
        tx.expected_plans.insert(expected.plan_id.clone(), Some(expected.clone()));
        tx.upsert_plans.push(PlanRecord {
            plan_id: plan.id.clone(),
            product: plan.product.clone(),
            rate: plan.rate,
            status: if plan.steps.iter().any(|s| s.status == "failed") {
                "failed"
            } else if plan.steps.iter().all(|s| matches!(s.status.as_str(), "done" | "skipped")) {
                "done"
            } else {
                "running"
            }.into(),
            plan: plan.clone(),
            pending_hooks: plan.pending_hooks.clone(),
        });
    }

    pub fn save_plan(&self, plan: &Plan, surface: Option<&str>, status: &str) -> Result<WorldSnapshot> {
        let rec = PlanRecord {
            plan_id: plan.id.clone(),
            product: plan.product.clone(),
            rate: plan.rate,
            status: status.into(),
            plan: plan.clone(),
            pending_hooks: plan.pending_hooks.clone(),
        };
        let mut tx = WorldTransaction::new(format!("save_plan:{}", plan.id));
        tx.upsert_plans.push(rec);
        self.commit(&tx, surface)
    }
}

pub fn map_from(v: Json) -> Map {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_writers_do_not_lose_a_cold_snapshot_update() {
        let dir = std::env::temp_dir().join(format!("fai-ws-cold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for key in ["a", "b"] {
                let store = WorldStore::new(&dir, "nauvis");
                let barrier = &barrier;
                scope.spawn(move || {
                    assert!(store.snapshot(None).unwrap().district_data.is_empty());
                    barrier.wait();
                    let mut tx = WorldTransaction::new(key);
                    tx.district_data_updates.insert(key.into(), json!(key));
                    store.commit(&tx, None).unwrap();
                });
            }
        });
        let reopened = WorldStore::new(&dir, "nauvis").snapshot(None).unwrap();
        assert_eq!(reopened.district_data["a"], json!("a"));
        assert_eq!(reopened.district_data["b"], json!("b"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_player_building_inside_a_district_only_blocks_new_ground() {
        let dir = std::env::temp_dir().join(format!("fai-ws-grow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = WorldStore::new(&dir, "nauvis");
        let lease = |x1: i64| crate::world::DistrictLease {
            district_id: "bus-main".into(),
            kind: "bus".into(),
            bounds: BoxI::new(0, 0, x1, 96),
            ports: vec![],
            allow_internal_traversal: false,
            metadata: Default::default(),
        };
        let commit = |x1: i64, human: Option<Tile>| {
            let mut tx = WorldTransaction::new("grow");
            tx.lease_districts.push(lease(x1));
            tx.add_human_tiles.extend(human);
            store.commit(&tx, None)
        };
        commit(240, None).unwrap();
        // The player puts a chest down well inside the district; the district can still grow.
        commit(240, Some((50, 40))).unwrap();
        commit(300, None).unwrap();
        // A chest right by the east edge: growing over its safety margin is refused.
        commit(300, Some((298, 40))).unwrap();
        let err = commit(360, None).unwrap_err().to_string();
        assert!(err.contains("298"), "{err}");
        // A brand-new district over a player building is refused as before.
        let mut tx = WorldTransaction::new("new");
        tx.lease_districts.push(crate::world::DistrictLease { district_id: "bus-b".into(), bounds: BoxI::new(40, 200, 80, 260), ..lease(0) });
        tx.add_human_tiles.push((60, 230));
        assert!(store.commit(&tx, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_failure_aborts_the_write() {
        let dir = std::env::temp_dir().join(format!("fai-ws-no-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = WorldStore::new(&dir, "nauvis");
        let path = store.path_for(None);
        let lock = path.with_file_name("nauvis.world.json.lock");
        std::fs::create_dir_all(lock).unwrap();
        let mut tx = WorldTransaction::new("must-not-write");
        tx.district_data_updates.insert("x".into(), json!(1));
        assert!(store.commit(&tx, None).is_err());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replacing_a_stale_plan_does_not_overwrite_other_changes() {
        let dir = std::env::temp_dir().join(format!("fai-ws-plan-cas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = WorldStore::new(&dir, "nauvis");
        let b = WorldStore::new(&dir, "nauvis");
        let plan = Plan::new("p9", "iron-plate", 1.0);
        let before = a.save_plan(&plan, None, "planned").unwrap();
        let mut other = plan.clone();
        other.warnings.push("other edit".into());
        b.replace_plan(&before.plans["p9"], &other, None).unwrap();
        let mut stale = plan.clone();
        stale.warnings.push("stale edit".into());
        assert!(a.replace_plan(&before.plans["p9"], &stale, None).is_err());
        assert_eq!(a.snapshot(None).unwrap().plans["p9"].plan.warnings, ["other edit"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrip_and_external_reload() {
        let dir = std::env::temp_dir().join(format!("fai-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = WorldStore::new(&dir, "nauvis");
        let b = WorldStore::new(&dir, "nauvis");
        let mut tx = WorldTransaction::new("t1");
        tx.district_data_updates.insert("x".into(), json!({"v": 1}));
        a.commit(&tx, None).unwrap();
        // b 进程视角：读到 a 写入的内容
        assert_eq!(b.snapshot(None).unwrap().district_data["x"], json!({"v": 1}));
        let mut tx2 = WorldTransaction::new("t2");
        tx2.district_data_updates.insert("y".into(), json!(2));
        b.commit(&tx2, None).unwrap();
        // a 再提交时不能覆盖 b 的记录
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut tx3 = WorldTransaction::new("t3");
        tx3.district_data_updates.insert("z".into(), json!(3));
        let s = a.commit(&tx3, None).unwrap();
        assert!(s.district_data.contains_key("y"), "并发写不应覆盖别的进程的记录");
        assert!(s.district_data.contains_key("x") && s.district_data.contains_key("z"));
        // A replacement may preserve both fields in the fast metadata stamp.
        let path = a.path_for(None);
        let stamp = file_stamp(&path).unwrap();
        let mut replace = WorldTransaction::new("same-size replacement");
        replace.district_data_updates.insert("x".into(), json!({"v": 4}));
        b.commit(&replace, None).unwrap();
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(stamp.0).unwrap();
        assert_eq!(file_stamp(&path), Some(stamp));
        let merged = a.commit(&tx3, None).unwrap();
        assert_eq!(merged.district_data["x"], json!({"v": 4}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn try_lock_game_mutation_returns_none_when_contended() {
        let dir = std::env::temp_dir().join(format!("fai-ws-trylock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = WorldStore::new(&dir, "nauvis");
        let b = WorldStore::new(&dir, "nauvis");
        let guard = a.lock_game_mutation(Some("nauvis")).unwrap();
        assert!(
            b.try_lock_game_mutation(Some("nauvis")).unwrap().is_none(),
            "contended surface lock must return Ok(None) immediately"
        );
        drop(guard);
        let acquired = b.try_lock_game_mutation(Some("nauvis")).unwrap();
        assert!(acquired.is_some(), "released surface lock must be acquirable");
        drop(acquired);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_invariant_commit_rolls_back_assets_and_player_tiles_in_place() {
        let dir = std::env::temp_dir().join(format!("fai-ws-rollback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = WorldStore::new(&dir, "nauvis");

        let mut seed = WorldTransaction::new("seed");
        seed.set_no_ai_boxes = Some(vec![BoxI::new(100, 100, 110, 110)]);
        seed.upsert_assets.push(AssetRecord {
            asset_id: "ai:belt:1:1".into(),
            name: "transport-belt".into(),
            x: 1,
            y: 1,
            w: 1,
            h: 1,
            owner: "ai".into(),
            district_id: "bus-main".into(),
            module_id: "m1".into(),
            tier: "transport-belt".into(),
            modules: vec![],
            meter_config: None,
            tap_authorized: false,
        });
        store.commit_tx(&seed, None).unwrap();

        // Violate NO_AI box while also mutating an existing asset, adding a new asset, and adding player tiles.
        let mut bad = WorldTransaction::new("bad");
        bad.record_player_tiles.push((50, 50));
        bad.upsert_assets.push(AssetRecord {
            asset_id: "ai:belt:1:1".into(),
            name: "fast-transport-belt".into(),
            x: 1,
            y: 1,
            w: 1,
            h: 1,
            owner: "ai".into(),
            district_id: "bus-main".into(),
            module_id: "m1".into(),
            tier: "fast-transport-belt".into(),
            modules: vec![],
            meter_config: None,
            tap_authorized: false,
        });
        bad.upsert_assets.push(AssetRecord {
            asset_id: "ai:belt:105:105".into(),
            name: "transport-belt".into(),
            x: 105,
            y: 105,
            w: 1,
            h: 1,
            owner: "ai".into(),
            district_id: "bus-main".into(),
            module_id: "m2".into(),
            tier: "transport-belt".into(),
            modules: vec![],
            meter_config: None,
            tap_authorized: false,
        });
        assert!(store.commit_tx(&bad, None).is_err());

        // In-place validation rollback must leave cached state byte-for-byte untouched.
        store
            .with_snapshot(None, |snap| {
                assert!(snap.assets.player_tiles.is_empty());
                assert_eq!(snap.assets.assets.len(), 1);
                assert_eq!(snap.assets.assets["ai:belt:1:1"].name, "transport-belt");
                assert!(!snap.assets.assets.contains_key("ai:belt:105:105"));
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
