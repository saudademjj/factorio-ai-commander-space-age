//! L3 流率合同账本、电网预算账本、资产归属账本、多工程师集群状态。

use crate::core::utils::{as_f64, as_i64, as_str_lossy, fmt_g, truthy, BoxI, Error, Json, JsonExt, Map, Result, Tile};
use crate::rules::gamedata::bundled;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

// ---------------------------------------------------------------------------
// FlowLedger
// ---------------------------------------------------------------------------

pub const METER_OVERCAPACITY_RATIO: f64 = 1.15;

fn bus_main() -> String {
    "bus-main".into()
}
fn supply() -> String {
    "supply".into()
}
fn t_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FlowContract {
    pub contract_id: String,
    pub producer_module: String,
    pub consumer_target: String,
    pub item: String,
    pub contract_rate: f64,
    pub machine_capacity: f64,
    #[serde(default)]
    pub meter_enforced: bool,
    #[serde(default)]
    pub quota_limit: Option<i64>,
    #[serde(default)]
    pub quota_delivered: i64,
    #[serde(default = "bus_main")]
    pub district_id: String,
    #[serde(default = "supply")]
    pub direction: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FlowLedgerState {
    #[serde(default)]
    pub contracts: IndexMap<String, FlowContract>,
    #[serde(default = "t_true")]
    pub can_use_circuit_meters: bool,
}

impl Default for FlowLedgerState {
    fn default() -> Self {
        FlowLedgerState { contracts: IndexMap::new(), can_use_circuit_meters: true }
    }
}

pub struct FlowLedger<'a> {
    pub state: &'a FlowLedgerState,
}

impl<'a> FlowLedger<'a> {
    pub fn new(state: &'a FlowLedgerState) -> Self {
        FlowLedger { state }
    }
    pub fn supply_rate(&self, item: &str, district_id: Option<&str>, public_only: bool) -> f64 {
        self.state
            .contracts
            .values()
            .filter(|c| {
                c.item == item
                    && c.direction == "supply"
                    && c.quota_limit.is_none()
                    && (!public_only || c.consumer_target == "bus_public")
                    && district_id.map(|d| c.district_id == d).unwrap_or(true)
            })
            .map(|c| c.contract_rate)
            .sum()
    }
    pub fn demand_rate(&self, item: &str, district_id: Option<&str>, public_only: bool) -> f64 {
        self.state
            .contracts
            .values()
            .filter(|c| {
                c.item == item
                    && c.direction == "consume"
                    && (!public_only || c.producer_module == "bus_public")
                    && district_id.map(|d| c.district_id == d).unwrap_or(true)
            })
            .map(|c| c.contract_rate)
            .sum()
    }
    pub fn spare_rate(&self, item: &str, district_id: Option<&str>) -> f64 {
        (self.supply_rate(item, district_id, true) - self.demand_rate(item, district_id, true)).max(0.0)
    }
    pub fn quota_contracts(&self) -> Vec<FlowContract> {
        self.state.contracts.values().filter(|c| c.quota_limit.is_some()).cloned().collect()
    }
    pub fn contracts_needing_meter(&self, can_use: Option<bool>, tol: f64) -> Vec<FlowContract> {
        if !can_use.unwrap_or(self.state.can_use_circuit_meters) {
            return vec![];
        }
        self.state
            .contracts
            .values()
            .filter(|c| c.contract_rate > 0.0 && c.machine_capacity > METER_OVERCAPACITY_RATIO * c.contract_rate + tol && !c.meter_enforced)
            .cloned()
            .collect()
    }

    pub fn assert_contracts_balanced(&self, can_use: Option<bool>, tol: f64) -> Result<()> {
        let meters_ok = can_use.unwrap_or(self.state.can_use_circuit_meters);
        let mut pub_supply: IndexMap<(String, String), f64> = IndexMap::new();
        let mut pub_demand: IndexMap<(String, String), f64> = IndexMap::new();
        let pyf = |x: f64| crate::core::utils::py_float_str(x);
        for (cid, c) in &self.state.contracts {
            if !c.contract_rate.is_finite() || !c.machine_capacity.is_finite() || c.contract_rate < 0.0 || c.machine_capacity < 0.0 {
                return Err(Error::Command(format!(
                    "流率合同 {} 存在非法速率（必须为非负有限数）：rate={}, cap={}",
                    cid,
                    pyf(c.contract_rate),
                    pyf(c.machine_capacity)
                )));
            }
            if c.contract_rate > c.machine_capacity + tol {
                return Err(Error::Command(format!(
                    "流率合同 {}（{} -> {}）合同承诺速率 {}/s 超过机器理论满速 {}/s",
                    cid,
                    c.producer_module,
                    c.item,
                    fmt_g(c.contract_rate, 3),
                    fmt_g(c.machine_capacity, 3)
                )));
            }
            if c.quota_delivered < 0 {
                return Err(Error::Command(format!("流率合同 {} 已交付定额不能为负：{}", cid, c.quota_delivered)));
            }
            if let Some(q) = c.quota_limit {
                if q < 0 {
                    return Err(Error::Command(format!("流率合同 {} 定额上限不能为负：{}", cid, q)));
                }
                if c.quota_delivered > q {
                    return Err(Error::Command(format!("流率合同 {} 已交付定额 {} 超过定额上限 {}", cid, c.quota_delivered, q)));
                }
            }
            if meters_ok && c.contract_rate > 0.0 && c.machine_capacity > METER_OVERCAPACITY_RATIO * c.contract_rate + tol && !c.meter_enforced {
                return Err(Error::Command(format!(
                    "流率合同 {}（{} -> {}）机器满速 {}/s 超过合同速率 {}/s 的 1.15 倍，且未启用限速器（meter_enforced=False），会截断下游共线物料",
                    cid,
                    c.producer_module,
                    c.item,
                    fmt_g(c.machine_capacity, 3),
                    fmt_g(c.contract_rate, 3)
                )));
            }
            let key = (c.district_id.clone(), c.item.clone());
            if c.direction == "supply" && c.consumer_target == "bus_public" && c.quota_limit.is_none() {
                *pub_supply.entry(key).or_insert(0.0) += c.contract_rate;
            } else if c.direction == "consume" && c.producer_module == "bus_public" {
                *pub_demand.entry(key).or_insert(0.0) += c.contract_rate;
            }
        }
        for ((did, item), dem) in &pub_demand {
            let sup = pub_supply.get(&(did.clone(), item.clone())).copied().unwrap_or(0.0);
            if *dem > sup + tol {
                return Err(Error::Command(format!(
                    "领地 {} 物品 {} 流率失衡：公共总线消费合同 {}/s 超过供给合同 {}/s",
                    did,
                    item,
                    fmt_g(*dem, 3),
                    fmt_g(sup, 3)
                )));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// PowerLedger
// ---------------------------------------------------------------------------

pub const POWER_MARGIN_LIMIT: f64 = 0.95;

fn main_s() -> String {
    "main".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PowerNetworkRecord {
    #[serde(default = "main_s")]
    pub network_id: String,
    #[serde(default)]
    pub installed_capacity_mw: f64,
    #[serde(default)]
    pub peak_demand_mw: f64,
    #[serde(default)]
    pub generators: IndexMap<String, f64>,
    #[serde(default)]
    pub loads: IndexMap<String, f64>,
}

impl PowerNetworkRecord {
    pub fn new(id: &str) -> Self {
        PowerNetworkRecord { network_id: id.into(), installed_capacity_mw: 0.0, peak_demand_mw: 0.0, generators: IndexMap::new(), loads: IndexMap::new() }
    }
    pub fn recompute_totals(&mut self, force_generators: bool, force_loads: bool) {
        if !self.generators.is_empty() || force_generators {
            self.installed_capacity_mw = crate::core::utils::py_round(self.generators.values().sum(), 6);
        }
        if !self.loads.is_empty() || force_loads {
            self.peak_demand_mw = crate::core::utils::py_round(self.loads.values().sum(), 6);
        }
    }
    pub fn utilization(&self) -> f64 {
        if self.installed_capacity_mw <= 0.0 {
            return if self.peak_demand_mw > 0.0 { f64::INFINITY } else { 0.0 };
        }
        self.peak_demand_mw / self.installed_capacity_mw
    }
    pub fn headroom_mw(&self) -> f64 {
        self.installed_capacity_mw * POWER_MARGIN_LIMIT - self.peak_demand_mw
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct PowerLedgerState {
    #[serde(default)]
    pub networks: IndexMap<String, PowerNetworkRecord>,
}

pub struct PowerLedger<'a> {
    pub state: &'a PowerLedgerState,
}

impl<'a> PowerLedger<'a> {
    pub fn new(state: &'a PowerLedgerState) -> Self {
        PowerLedger { state }
    }
    pub fn network(&self, id: &str) -> PowerNetworkRecord {
        self.state.networks.get(id).cloned().unwrap_or_else(|| PowerNetworkRecord::new(id))
    }
    pub fn total_capacity_mw(&self, id: Option<&str>) -> f64 {
        match id {
            Some(i) => self.network(i).installed_capacity_mw,
            None => self.state.networks.values().map(|n| n.installed_capacity_mw).sum(),
        }
    }
    pub fn total_demand_mw(&self, id: Option<&str>) -> f64 {
        match id {
            Some(i) => self.network(i).peak_demand_mw,
            None => self.state.networks.values().map(|n| n.peak_demand_mw).sum(),
        }
    }
    pub fn deficit_for_delta_mw(&self, delta: f64, id: &str) -> f64 {
        let net = self.network(id);
        let projected = net.peak_demand_mw + delta.max(0.0);
        let need = if projected > 0.0 { projected / POWER_MARGIN_LIMIT } else { 0.0 };
        (need - net.installed_capacity_mw).max(0.0)
    }
    pub fn assert_margin_ok(&self, has_prereq: bool, allow_cold_start: bool, tol: f64) -> Result<()> {
        let pyf = crate::core::utils::py_float_str;
        for (nid, net) in &self.state.networks {
            for (gid, mw) in &net.generators {
                if !mw.is_finite() || *mw < 0.0 {
                    return Err(Error::Command(format!("电网 {} 发电单元 {} 功率非法（必须为非负有限数）：{} MW", nid, gid, pyf(*mw))));
                }
            }
            for (lid, mw) in &net.loads {
                if !mw.is_finite() || *mw < 0.0 {
                    return Err(Error::Command(format!("电网 {} 负载单元 {} 功率非法（必须为非负有限数）：{} MW", nid, lid, pyf(*mw))));
                }
            }
            if !net.installed_capacity_mw.is_finite() || !net.peak_demand_mw.is_finite() || net.installed_capacity_mw < 0.0 || net.peak_demand_mw < 0.0 {
                return Err(Error::Command(format!(
                    "电网 {} 数据非法：installed={} MW, demand={} MW",
                    nid,
                    pyf(net.installed_capacity_mw),
                    pyf(net.peak_demand_mw)
                )));
            }
            if net.peak_demand_mw <= tol {
                continue;
            }
            let limit = net.installed_capacity_mw * POWER_MARGIN_LIMIT;
            if net.peak_demand_mw > limit + tol {
                if has_prereq || (allow_cold_start && net.installed_capacity_mw <= tol) {
                    continue;
                }
                return Err(Error::Command(format!(
                    "电网 {} 欠容：满载需求 {:.2} MW 超过装机 {:.2} MW 的 95% 安全线（{:.2} MW），请先补电或在计划中前置补电步骤",
                    nid, net.peak_demand_mw, net.installed_capacity_mw, limit
                )));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// AssetLedger
// ---------------------------------------------------------------------------

fn one() -> i64 {
    1
}
fn ai() -> String {
    "ai".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AssetRecord {
    pub asset_id: String,
    pub name: String,
    pub x: i64,
    pub y: i64,
    #[serde(default = "one")]
    pub w: i64,
    #[serde(default = "one")]
    pub h: i64,
    #[serde(default = "ai")]
    pub owner: String,
    #[serde(default)]
    pub district_id: String,
    #[serde(default)]
    pub module_id: String,
    #[serde(default)]
    pub tier: String,
    #[serde(default)]
    pub modules: Vec<String>,
    #[serde(default)]
    pub meter_config: Option<Map>,
    #[serde(default)]
    pub tap_authorized: bool,
}

impl AssetRecord {
    pub fn tiles(&self) -> Vec<Tile> {
        let mut v = Vec::with_capacity((self.w * self.h) as usize);
        for dx in 0..self.w {
            for dy in 0..self.h {
                v.push((self.x + dx, self.y + dy));
            }
        }
        v
    }
}

/// 实体或规格字典的统一视图（L3 不导入 L4：调用方把 Entity 转成这个结构）。
#[derive(Debug, Clone, Default)]
pub struct EntLike {
    pub name: String,
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
    pub modules: Vec<String>,
    pub margin: Option<f64>,
}

/// 字典规格（含 Mod 精简 spec：n/x/y 中心坐标，或 position 字典）转 EntLike。
pub fn entlike_from_json(ent: &Json) -> Option<EntLike> {
    let gd = bundled();
    let name = ent.or_else("name", ent.key("n").unwrap_or(&Value::Null));
    let name = as_str_lossy(name).trim().to_string();
    if name.is_empty() || name == "None" {
        return None;
    }
    let pos = ent.key("position").filter(|p| p.is_object());
    let has_pos = pos.is_some();
    let raw_x = match pos {
        Some(p) => p.key("x").or(ent.key("x")).cloned().unwrap_or(Value::from(0)),
        None => ent.key("x").cloned().unwrap_or(Value::from(0)),
    };
    let raw_y = match pos {
        Some(p) => p.key("y").or(ent.key("y")).cloned().unwrap_or(Value::from(0)),
        None => ent.key("y").cloned().unwrap_or(Value::from(0)),
    };
    let raw_w = ent.key("w").filter(|v| truthy(v)).and_then(as_i64);
    let raw_h = ent.key("h").filter(|v| truthy(v)).and_then(as_i64);
    let (w, h) = match (raw_w, raw_h) {
        (Some(w), Some(h)) => (w.max(1), h.max(1)),
        _ => {
            let (mut sw, mut sh) = if gd.sizes.contains_key(&name) { gd.size_of(&name).unwrap_or((1, 1)) } else { (1, 1) };
            let raw_d = ent.key("d").or(ent.key("dir")).or(ent.key("direction")).cloned().unwrap_or(Value::from(0));
            let is_ew = matches!(raw_d.as_i64(), Some(4) | Some(12)) || matches!(raw_d.as_str(), Some("E") | Some("W"));
            if is_ew && sw != sh {
                std::mem::swap(&mut sw, &mut sh);
            }
            (raw_w.map(|w| w.max(1)).unwrap_or(sw.max(1)), raw_h.map(|h| h.max(1)).unwrap_or(sh.max(1)))
        }
    };
    let is_center = (ent.key("n").is_some() && ent.key("name").is_none()) || has_pos;
    let fx = as_f64(&raw_x).unwrap_or(0.0);
    let fy = as_f64(&raw_y).unwrap_or(0.0);
    let (x, y) = if is_center {
        ((fx - w as f64 / 2.0 + 1e-6).floor() as i64, (fy - h as f64 / 2.0 + 1e-6).floor() as i64)
    } else {
        (fx.floor() as i64, fy.floor() as i64)
    };
    let mods_v = ent.or_else("modules", ent.key("mo").unwrap_or(&Value::Null));
    let modules: Vec<String> = crate::core::utils::lua_list(mods_v).iter().filter(|m| truthy(m)).map(as_str_lossy).collect();
    let margin = if ent.key("margin").is_some() { ent.key("margin") } else { ent.key("m") };
    Some(EntLike { name, x, y, w, h, modules, margin: margin.and_then(as_f64) })
}

pub fn entities_to_asset_records(ents: &[EntLike], owner: &str, district_id: &str, module_id: &str, prefix: &str, tap_authorized: bool) -> Vec<AssetRecord> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for e in ents {
        if e.name.is_empty() {
            continue;
        }
        let aid = format!("{}:{}:{}:{}", prefix, e.name, e.x, e.y);
        if !seen.insert(aid.clone()) {
            continue;
        }
        let tap_ok = tap_authorized || e.margin.map(|m| m <= 0.0).unwrap_or(false);
        out.push(AssetRecord {
            asset_id: aid,
            name: e.name.clone(),
            x: e.x,
            y: e.y,
            w: e.w.max(1),
            h: e.h.max(1),
            owner: owner.into(),
            district_id: district_id.into(),
            module_id: module_id.into(),
            tier: e.name.clone(),
            modules: e.modules.clone(),
            meter_config: None,
            tap_authorized: tap_ok,
        });
    }
    out
}

pub fn json_entities_to_asset_records(ents: &[Json], owner: &str, district_id: &str, module_id: &str) -> Vec<AssetRecord> {
    let el: Vec<EntLike> = ents.iter().filter_map(entlike_from_json).collect();
    entities_to_asset_records(&el, owner, district_id, module_id, "ai", false)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct AssetLedgerState {
    #[serde(default)]
    pub assets: IndexMap<String, AssetRecord>,
    #[serde(default)]
    pub player_tiles: Vec<Tile>,
}

pub struct AssetLedger<'a> {
    pub state: &'a AssetLedgerState,
}

impl<'a> AssetLedger<'a> {
    pub fn new(state: &'a AssetLedgerState) -> Self {
        AssetLedger { state }
    }
    pub fn is_ai_owned(&self, id: &str) -> bool {
        self.state.assets.get(id).map(|r| r.owner == "ai").unwrap_or(false)
    }
    pub fn ai_asset_ids_at_tiles(&self, tiles: &[Tile]) -> Vec<String> {
        let wanted: HashSet<Tile> = tiles.iter().copied().collect();
        if wanted.is_empty() {
            return vec![];
        }
        self.state.assets.iter().filter(|(_, r)| r.owner == "ai" && r.tiles().iter().any(|t| wanted.contains(t))).map(|(k, _)| k.clone()).collect()
    }
    /// Each AI pipe on record as its tile and module. A branch cleared with a demolished
    /// cell is gone from here while its manifold's saved topology still lists it.
    pub fn standing_pipes(&self) -> HashSet<(Tile, &'a str)> {
        self.state.assets.values()
            .filter(|r| r.owner == "ai" && matches!(r.name.as_str(), "pipe" | "pipe-to-ground" | "pump"))
            .map(|r| ((r.x, r.y), r.module_id.as_str()))
            .collect()
    }
    pub fn player_tile_set(&self) -> HashSet<Tile> {
        let mut out: HashSet<Tile> = self.state.player_tiles.iter().copied().collect();
        for r in self.state.assets.values() {
            if r.owner == "player" {
                out.extend(r.tiles());
            }
        }
        out
    }
    pub fn assert_ai_ownership_only(
        &self,
        target_asset_ids: &[String],
        target_tiles: &[Tile],
        extra_human_tiles: &[Tile],
        no_ai_boxes: &[BoxI],
        human_margin: i64,
        tap_authorized_tiles: &HashSet<Tile>,
    ) -> Result<()> {
        for aid in target_asset_ids {
            if let Some(r) = self.state.assets.get(aid) {
                if r.owner != "ai" {
                    return Err(Error::Command(format!("禁止修改或拆除玩家资产 {}（{} @ ({},{})，owner={}）", aid, r.name, r.x, r.y, r.owner)));
                }
            }
        }
        if !no_ai_boxes.is_empty() {
            for t in target_tiles {
                for nb in no_ai_boxes {
                    if nb.contains_tile(*t) {
                        return Err(Error::Command(format!(
                            "禁止在 [NO_AI] 禁区 ({}, {}, {}, {}) 内放置或变更 AI 资产（目标格 ({}, {})）",
                            nb.x0, nb.y0, nb.x1, nb.y1, t.0, t.1
                        )));
                    }
                }
            }
        }
        let mut ptiles = self.player_tile_set();
        ptiles.extend(extra_human_tiles.iter().copied());
        for r in self.state.assets.values() {
            if r.owner == "ai" {
                for t in r.tiles() {
                    ptiles.remove(&t);
                }
            }
        }
        if ptiles.is_empty() {
            return Ok(());
        }
        let margin = 2.max(human_margin);
        // 用格子索引代替 O(目标格 × 玩家格) 的两重循环（结论相同）
        for t in target_tiles {
            if ptiles.contains(t) {
                return Err(Error::Command(format!("禁止变更或覆盖玩家建筑占用格 ({}, {})", t.0, t.1)));
            }
            if tap_authorized_tiles.contains(t) {
                continue;
            }
            let (tx, ty) = *t;
            if (ptiles.len() as i64) < (2 * margin + 1) * (2 * margin + 1) {
                for &(hx, hy) in &ptiles {
                    if (tx - hx).abs() <= margin && (ty - hy).abs() <= margin {
                        return Err(Error::Command(format!(
                            "禁止在玩家建筑 ({},{}) 安全边距 {} 格内放置或变更 AI 资产（目标格 ({}, {})）",
                            hx, hy, margin, tx, ty
                        )));
                    }
                }
            } else {
                for dx in -margin..=margin {
                    for dy in -margin..=margin {
                        if ptiles.contains(&(tx + dx, ty + dy)) {
                            return Err(Error::Command(format!(
                                "禁止在玩家建筑 ({},{}) 安全边距 {} 格内放置或变更 AI 资产（目标格 ({}, {})）",
                                tx + dx,
                                ty + dy,
                                margin,
                                tx,
                                ty
                            )));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// SwarmLedger
// ---------------------------------------------------------------------------

pub const VALID_ROLES: [&str; 5] = ["builder", "defender", "logistics", "explorer", "custom"];

pub fn role_display_name(role: &str) -> &'static str {
    match role {
        "builder" => "建造工程师",
        "defender" => "防御工程师",
        "logistics" => "物流工程师",
        "explorer" => "探索工程师",
        _ => "专职工程师",
    }
}

fn nauvis() -> String {
    "nauvis".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EngineerSpec {
    pub id: String,
    pub role: String,
    #[serde(default)]
    pub task: String,
    #[serde(default)]
    pub zone: Option<String>,
    #[serde(default)]
    pub area: Option<(f64, f64, f64, f64)>,
    #[serde(default = "nauvis")]
    pub surface: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "t_true")]
    pub active: bool,
    #[serde(default)]
    pub home: Option<(f64, f64)>,
    #[serde(default)]
    pub display_name: String,
}

impl EngineerSpec {
    pub fn contains_point(&self, x: f64, y: f64) -> bool {
        match self.area {
            None => true,
            Some((x0, y0, x1, y1)) => x0 <= x && x <= x1 && y0 <= y && y <= y1,
        }
    }
    pub fn area_distance(&self, x: f64, y: f64) -> f64 {
        match self.area {
            None => self.home.map(|h| (x - h.0).hypot(y - h.1)).unwrap_or(0.0),
            Some((x0, y0, x1, y1)) => {
                let dx = (x0 - x).max(0.0).max(x - x1);
                let dy = (y0 - y).max(0.0).max(y - y1);
                dx.hypot(dy)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SwarmLockRecord {
    pub task_key: String,
    pub agent_id: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub metadata: Map,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct SwarmLedgerState {
    #[serde(default)]
    pub engineers: IndexMap<String, EngineerSpec>,
    #[serde(default)]
    pub locks: IndexMap<String, SwarmLockRecord>,
    #[serde(default)]
    pub player_authorized: bool,
}
