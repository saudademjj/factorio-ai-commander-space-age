//! 布局基础：实体模型、碰撞检查、传送带/机械臂物料流模拟、供电检查、ASCII 预览。
//!
//! 坐标约定：整数格子坐标，实体记左上角 (x, y) 与旋转后的宽高 (w, h)；y 向南增大。
//! 方向用游戏的 16 方向枚举：北 0、东 4、南 8、西 12。

use crate::core::utils::{Error, Json, Map, Result};
use crate::rules::gamedata::GameData;
use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub type Tile = (i64, i64);

pub const N: i64 = 0;
pub const E: i64 = 4;
pub const S: i64 = 8;
pub const W: i64 = 12;
pub const DIRS4: [i64; 4] = [N, E, S, W];

pub fn dirv(d: i64) -> (i64, i64) {
    match d {
        0 => (0, -1),
        4 => (1, 0),
        8 => (0, 1),
        12 => (-1, 0),
        _ => (0, 0),
    }
}
pub fn opposite(d: i64) -> i64 {
    match d {
        0 => 8,
        8 => 0,
        4 => 12,
        12 => 4,
        x => x,
    }
}
pub fn arrow(d: i64) -> char {
    match d {
        0 => '^',
        4 => '>',
        8 => 'v',
        _ => '<',
    }
}

pub const BELTS: [&str; 4] = ["transport-belt", "fast-transport-belt", "express-transport-belt", "turbo-transport-belt"];
pub const UNDERGROUNDS: [&str; 4] = ["underground-belt", "fast-underground-belt", "express-underground-belt", "turbo-underground-belt"];
pub const SPLITTERS: [&str; 4] = ["splitter", "fast-splitter", "express-splitter", "turbo-splitter"];
pub const INSERTERS: [&str; 6] = ["burner-inserter", "inserter", "long-handed-inserter", "fast-inserter", "bulk-inserter", "stack-inserter"];
pub const POLES: [&str; 4] = ["small-electric-pole", "medium-electric-pole", "big-electric-pole", "substation"];
pub const LOGISTIC_CHESTS: [&str; 5] = ["requester-chest", "passive-provider-chest", "active-provider-chest", "storage-chest", "buffer-chest"];
pub const MACHINE_TYPES: [&str; 6] = ["assembling-machine", "furnace", "lab", "rocket-silo", "agricultural-tower", "captive-biter-spawner"];
pub const SA_MACHINES: [&str; 10] = [
    "agricultural-tower", "captive-biter-spawner", "foundry", "electromagnetic-plant", "cryogenic-plant", "biochamber",
    "recycler", "crusher", "biolab", "big-mining-drill",
];

pub fn is_belt(n: &str) -> bool {
    BELTS.contains(&n)
}
pub fn is_ug(n: &str) -> bool {
    UNDERGROUNDS.contains(&n)
}
pub fn is_splitter(n: &str) -> bool {
    SPLITTERS.contains(&n)
}
pub fn is_inserter(n: &str) -> bool {
    INSERTERS.contains(&n)
}
pub fn is_pole(n: &str) -> bool {
    POLES.contains(&n)
}
pub fn is_logistic_chest(n: &str) -> bool {
    LOGISTIC_CHESTS.contains(&n)
}
pub fn is_chest(n: &str) -> bool {
    ["wooden-chest", "iron-chest", "steel-chest", "infinity-chest"].contains(&n) || is_logistic_chest(n)
}
pub fn is_belt_like(n: &str) -> bool {
    is_belt(n) || is_ug(n) || is_splitter(n)
}
pub fn is_sa_crafting(n: &str) -> bool {
    SA_MACHINES.contains(&n) && n != "big-mining-drill"
}

#[inline]
pub fn add(t: Tile, d: i64, k: i64) -> Tile {
    let (dx, dy) = dirv(d);
    (t.0 + dx * k, t.1 + dy * k)
}
#[inline]
pub fn add1(t: Tile, d: i64) -> Tile {
    add(t, d, 1)
}

pub fn axis(d: i64) -> i64 {
    if d == E || d == W {
        0
    } else {
        1
    }
}

type P2 = (f64, f64);

/// 出口限速器（令牌桶）的配置，挂在判断组合器上；坐标都是实体中心点。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MeterCfg {
    pub item: String,
    pub inc: i64,
    pub s: i64,
    pub cap: i64,
    pub belt: P2,
    #[serde(rename = "const")]
    pub const_: P2,
    pub mul: P2,
}

impl MeterCfg {
    pub fn moved(&self, dx: i64, dy: i64) -> MeterCfg {
        let mv = |p: P2| (p.0 + dx as f64, p.1 + dy as f64);
        MeterCfg { belt: mv(self.belt), const_: mv(self.const_), mul: mv(self.mul), ..self.clone() }
    }
}

/// 定额放行配置（templates/meter.py place_quota）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaCfg {
    pub item: String,
    pub grant: i64,
    #[serde(rename = "const")]
    pub const_: P2,
    pub gates: Vec<P2>,
    pub reads: Vec<P2>,
    pub wires: Vec<(P2, P2)>,
}

impl QuotaCfg {
    pub fn moved(&self, dx: i64, dy: i64) -> QuotaCfg {
        let mv = |p: &P2| (p.0 + dx as f64, p.1 + dy as f64);
        QuotaCfg {
            item: self.item.clone(),
            grant: self.grant,
            const_: mv(&self.const_),
            gates: self.gates.iter().map(mv).collect(),
            reads: self.reads.iter().map(mv).collect(),
            wires: self.wires.iter().map(|(a, b)| (mv(a), mv(b))).collect(),
        }
    }
}

fn one() -> i64 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Entity {
    pub name: String,
    pub x: i64,
    pub y: i64,
    #[serde(default = "one")]
    pub w: i64,
    #[serde(default = "one")]
    pub h: i64,
    #[serde(default)]
    pub d: i64,
    #[serde(default)]
    pub recipe: Option<String>,
    #[serde(default)]
    pub smelts: Option<String>,
    #[serde(default)]
    pub ug: Option<String>,
    #[serde(default)]
    pub in_prio: Option<String>,
    #[serde(default)]
    pub out_prio: Option<String>,
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default)]
    pub margin: Option<f64>,
    #[serde(default)]
    pub gate: Option<(i64, i64, String, i64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_cmp: Option<String>,
    #[serde(default)]
    pub modules: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_quality: Option<String>,
    #[serde(default)]
    pub meter: Option<MeterCfg>,
    #[serde(default)]
    pub quota: Option<QuotaCfg>,
    #[serde(default)]
    pub bar: Option<i64>,
    #[serde(default)]
    pub ammo: Option<(String, i64)>,
    #[serde(default)]
    pub fluid_in: Option<String>,
    #[serde(default)]
    pub station: Option<String>,
    #[serde(default)]
    pub trains_limit: Option<i64>,
    #[serde(default)]
    pub auto_launch: bool,
    #[serde(default)]
    pub spoil_priority: Option<String>,
    #[serde(default)]
    pub filters: Option<Vec<String>>,
    #[serde(default)]
    pub quality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_comparator: Option<String>,
    #[serde(default)]
    pub priority_targets: Option<Vec<String>>,
    #[serde(default)]
    pub ignore_unprioritized: bool,
    #[serde(default)]
    pub req: Option<IndexMap<String, i64>>,
    #[serde(default)]
    pub trash_unreq: bool,
    #[serde(default)]
    pub lcond: Option<(String, String, i64)>,
    #[serde(default)]
    pub circuit_limit: Option<(i64, i64, String, i64)>,
    #[serde(default)]
    pub circuit: Option<Map>,
    #[serde(default)]
    pub role: String,
}

fn shift_pt(pt: &Value, dx: i64, dy: i64) -> Value {
    match pt {
        Value::Array(a) if a.len() == 2 => {
            let sh = |v: &Value, d: i64| -> Value {
                if let Some(i) = v.as_i64() {
                    json!(i + d)
                } else if let Some(f) = v.as_f64() {
                    json!(f + d as f64)
                } else {
                    v.clone()
                }
            };
            json!([sh(&a[0], dx), sh(&a[1], dy)])
        }
        other => other.clone(),
    }
}

impl Entity {
    pub fn new(name: &str, x: i64, y: i64, w: i64, h: i64, d: i64) -> Entity {
        Entity { name: name.into(), x, y, w, h, d, ..Default::default() }
    }
    pub fn role(mut self, r: &str) -> Self {
        self.role = r.into();
        self
    }
    pub fn ug_kind(mut self, u: &str) -> Self {
        self.ug = Some(u.into());
        self
    }
    pub fn tiles(&self) -> impl Iterator<Item = Tile> + '_ {
        (0..self.h).flat_map(move |dy| (0..self.w).map(move |dx| (self.x + dx, self.y + dy)))
    }
    pub fn tile(&self) -> Tile {
        (self.x, self.y)
    }
    pub fn center(&self) -> P2 {
        (self.x as f64 + self.w as f64 / 2.0, self.y as f64 + self.h as f64 / 2.0)
    }
    pub fn is_ug_input(&self) -> bool {
        self.ug.as_deref() == Some("input")
    }
    pub fn is_ug_output(&self) -> bool {
        self.ug.as_deref() == Some("output")
    }

    pub fn moved(&self, dx: i64, dy: i64) -> Entity {
        let mut e = self.clone();
        e.x += dx;
        e.y += dy;
        if let Some((gx, gy, item, n)) = &self.gate {
            e.gate = Some((gx + dx, gy + dy, item.clone(), *n));
        }
        if let Some((cx, cy, sig, val)) = &self.circuit_limit {
            e.circuit_limit = Some((cx + dx, cy + dy, sig.clone(), *val));
        }
        if let Some(cc) = &self.circuit {
            let mut cc = cc.clone();
            if let Some(Value::Array(ws)) = cc.get("wires").cloned() {
                cc.insert("wires".into(), Value::Array(ws.iter().map(|p| shift_pt(p, dx, dy)).collect()));
            }
            if let Some(src @ Value::Array(_)) = cc.get("src").cloned() {
                cc.insert("src".into(), shift_pt(&src, dx, dy));
            }
            e.circuit = Some(cc);
        }
        if let Some(m) = &self.meter {
            e.meter = Some(m.moved(dx, dy));
        }
        if let Some(q) = &self.quota {
            e.quota = Some(q.moved(dx, dy));
        }
        e
    }

    /// 导出给 Mod 的实体规格（中心点坐标 + 缩写键）。
    pub fn to_spec(&self) -> Json {
        let (cx, cy) = self.center();
        let mut s = Map::new();
        s.insert("n".into(), json!(self.name));
        s.insert("x".into(), json!(cx));
        s.insert("y".into(), json!(cy));
        s.insert("d".into(), json!(self.d));
        let nonempty = |o: &Option<String>| o.as_ref().filter(|v| !v.is_empty()).cloned();
        if let Some(r) = nonempty(&self.recipe) {
            s.insert("r".into(), json!(r));
        }
        if let Some(u) = nonempty(&self.ug) {
            s.insert("u".into(), json!(u));
        }
        if let Some(v) = nonempty(&self.in_prio) {
            s.insert("ip".into(), json!(v));
        }
        if let Some(v) = nonempty(&self.out_prio) {
            s.insert("op".into(), json!(v));
        }
        if let Some(v) = nonempty(&self.filter) {
            s.insert("f".into(), json!(v));
        }
        if let Some(m) = self.margin {
            s.insert("m".into(), json!(m));
        }
        if let Some((gx, gy, item, n)) = &self.gate {
            let mut g = vec![json!(*gx as f64 + 0.5), json!(*gy as f64 + 0.5), json!(item), json!(n)];
            if let Some(cmp) = self.gate_cmp.as_ref().filter(|c| !c.is_empty()) {
                g.push(json!(cmp));
            }
            s.insert("g".into(), Value::Array(g));
        }
        if let Some(mo) = self.modules.as_ref().filter(|m| !m.is_empty()) {
            s.insert("mo".into(), json!(mo));
        }
        if let Some(b) = self.bar {
            s.insert("bar".into(), json!(b));
        }
        if let Some((i, n)) = &self.ammo {
            s.insert("am".into(), json!({"i": i, "n": n}));
        }
        if let Some(m) = &self.meter {
            s.insert(
                "mt".into(),
                json!({"i": m.item, "inc": m.inc, "s": m.s, "cap": m.cap, "b": [m.belt.0, m.belt.1], "c": [m.const_.0, m.const_.1], "a": [m.mul.0, m.mul.1]}),
            );
        }
        if let Some(q) = &self.quota {
            s.insert(
                "qt".into(),
                json!({"i": q.item, "g": q.grant, "c": [q.const_.0, q.const_.1],
                    "gates": q.gates.iter().map(|p| json!([p.0, p.1])).collect::<Vec<_>>(),
                    "reads": q.reads.iter().map(|p| json!([p.0, p.1])).collect::<Vec<_>>(),
                    "w": q.wires.iter().map(|(a, b)| json!([[a.0, a.1], [b.0, b.1]])).collect::<Vec<_>>()}),
            );
        }
        if let Some(st) = nonempty(&self.station) {
            s.insert("st".into(), json!(st));
        }
        if let Some(tl) = self.trains_limit {
            s.insert("tl".into(), json!(tl));
        }
        if self.auto_launch {
            s.insert("al".into(), json!(true));
        }
        if let Some(sp) = &self.spoil_priority {
            s.insert("sp".into(), json!(sp));
        }
        if let Some(fs) = &self.filters {
            s.insert("fs".into(), json!(fs));
        }
        if let Some(q) = &self.quality {
            s.insert("q".into(), json!(q));
        }
        if let Some(q) = &self.module_quality {
            s.insert("mq".into(), json!(q));
        }
        if let Some(cmp) = &self.quality_comparator {
            s.insert("qc".into(), json!(cmp));
        }
        if let Some(pt) = self.priority_targets.as_ref().filter(|p| !p.is_empty()) {
            s.insert("pt".into(), json!(pt));
        }
        if self.ignore_unprioritized {
            s.insert("iu".into(), json!(true));
        }
        if let Some(rq) = self.req.as_ref().filter(|r| !r.is_empty()) {
            s.insert("rq".into(), json!(rq));
        }
        if self.trash_unreq {
            s.insert("tu".into(), json!(true));
        }
        if let Some((a, b, c)) = &self.lcond {
            s.insert("lc".into(), json!([a, b, c]));
        }
        if let Some((x, y, sig, val)) = &self.circuit_limit {
            s.insert("cl".into(), json!([*x as f64 + 0.5, *y as f64 + 0.5, sig, val]));
        }
        if let Some(cc) = self.circuit.as_ref().filter(|c| !c.is_empty()) {
            let mut out = cc.clone();
            let half = |v: &Value| -> Value {
                if let Some(i) = v.as_i64().filter(|_| v.is_i64() || v.is_u64()) {
                    json!(i as f64 + 0.5)
                } else {
                    v.clone()
                }
            };
            if let Some(Value::Array(ws)) = cc.get("wires") {
                let w2: Vec<Value> = ws
                    .iter()
                    .map(|p| match p {
                        Value::Array(a) if a.len() == 2 => json!([half(&a[0]), half(&a[1])]),
                        o => o.clone(),
                    })
                    .collect();
                out.insert("wires".into(), Value::Array(w2));
            }
            if let Some(Value::Array(a)) = cc.get("src") {
                if a.len() == 2 {
                    out.insert("src".into(), json!([half(&a[0]), half(&a[1])]));
                }
            }
            s.insert("cc".into(), Value::Object(out));
        }
        Value::Object(s)
    }
}

/// 按游戏数据的尺寸造实体；东西朝向时宽高互换。
pub fn make(data: &GameData, name: &str, x: i64, y: i64, d: i64) -> Result<Entity> {
    let (mut w, mut h) = data.size_of(name)?;
    if d == E || d == W {
        std::mem::swap(&mut w, &mut h);
    }
    Ok(Entity::new(name, x, y, w, h, d))
}

/// 布局与外界的接口。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Port {
    pub kind: String,
    pub items: Vec<String>,
    pub x: i64,
    pub y: i64,
    pub d: i64,
    #[serde(default)]
    pub rate: f64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub split: IndexMap<String, f64>,
    #[serde(default)]
    pub external: bool,
}

impl Port {
    pub fn new(kind: &str, name: &str, items: Vec<String>, x: i64, y: i64, d: i64, rate: f64) -> Port {
        Port { kind: kind.into(), items, x, y, d, rate, name: name.into(), split: IndexMap::new(), external: false }
    }
    pub fn external(mut self) -> Port {
        self.external = true;
        self
    }
    pub fn moved(&self, dx: i64, dy: i64) -> Port {
        Port { x: self.x + dx, y: self.y + dy, ..self.clone() }
    }
    pub fn tile(&self) -> Tile {
        (self.x, self.y)
    }
    pub fn outside(&self) -> Tile {
        if self.kind == "in" {
            add1(self.tile(), opposite(self.d))
        } else {
            add1(self.tile(), self.d)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Layout {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub entities: Vec<Entity>,
    #[serde(default)]
    pub ports: Vec<Port>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub info: Map,
}

impl Layout {
    pub fn with_entities(entities: Vec<Entity>) -> Layout {
        Layout { entities, ..Default::default() }
    }
    pub fn add(&mut self, e: Entity) -> &Entity {
        self.entities.push(e);
        self.entities.last().unwrap()
    }
    pub fn place(&mut self, data: &GameData, name: &str, x: i64, y: i64, d: i64, role: &str) -> Result<Entity> {
        let e = make(data, name, x, y, d)?.role(role);
        self.entities.push(e.clone());
        Ok(e)
    }
    /// 放置并在入栈前改额外字段（recipe/modules/filter/...）。
    pub fn place_with(&mut self, data: &GameData, name: &str, x: i64, y: i64, d: i64, role: &str, f: impl FnOnce(&mut Entity)) -> Result<Entity> {
        let mut e = make(data, name, x, y, d)?.role(role);
        f(&mut e);
        self.entities.push(e.clone());
        Ok(e)
    }
    pub fn occupied(&self, t: Tile) -> bool {
        self.entities.iter().any(|e| t.0 >= e.x && t.0 < e.x + e.w && t.1 >= e.y && t.1 < e.y + e.h)
    }
    pub fn belt_line(&mut self, data: &GameData, belt: &str, tiles: &[Tile], d: i64, role: &str) -> Result<()> {
        for t in tiles {
            self.place(data, belt, t.0, t.1, d, role)?;
        }
        Ok(())
    }
    pub fn merge(&mut self, other: &Layout, dx: i64, dy: i64, with_ports: bool) {
        self.entities.extend(other.entities.iter().map(|e| e.moved(dx, dy)));
        if with_ports {
            self.ports.extend(other.ports.iter().map(|p| p.moved(dx, dy)));
        }
        self.warnings.extend(other.warnings.iter().cloned());
    }
    pub fn moved(&self, dx: i64, dy: i64) -> Layout {
        let mut out = Layout { name: self.name.clone(), info: self.info.clone(), ..Default::default() };
        out.merge(self, dx, dy, true);
        out.warnings = self.warnings.clone();
        out
    }

    /// 整体顺时针转 k 个 90°（绕格子原点）：格 (x, y) → (-y-1, x)，方向 +4。
    pub fn rotated(&self, k: i64) -> Result<Layout> {
        let k = k.rem_euclid(4);
        if k == 0 {
            return Ok(self.clone());
        }
        let mut out = self.clone();
        for _ in 0..k {
            let mut ents = Vec::with_capacity(out.entities.len());
            for e in &out.entities {
                if e.meter.is_some() || e.quota.is_some() {
                    return Err(Error::Value("出口限速器是接总线后才加的，布局不能再旋转".into()));
                }
                let mut n = e.clone();
                n.x = -(e.y + e.h);
                n.y = e.x;
                n.w = e.h;
                n.h = e.w;
                n.d = (e.d + 4) % 16;
                if let Some((gx, gy, item, c)) = &e.gate {
                    n.gate = Some((-gy - 1, *gx, item.clone(), *c));
                }
                if let Some((clx, cly, sig, val)) = &e.circuit_limit {
                    n.circuit_limit = Some((-cly - 1, *clx, sig.clone(), *val));
                }
                if let Some(cc) = &e.circuit {
                    let mut cc = cc.clone();
                    let rot = |p: &Value| -> Value {
                        match p {
                            Value::Array(a) if a.len() == 2 && a.iter().all(|v| v.is_i64()) => {
                                json!([-a[1].as_i64().unwrap() - 1, a[0].as_i64().unwrap()])
                            }
                            o => o.clone(),
                        }
                    };
                    if let Some(Value::Array(ws)) = cc.get("wires").cloned() {
                        cc.insert("wires".into(), Value::Array(ws.iter().map(rot).collect()));
                    }
                    if let Some(src) = cc.get("src").cloned() {
                        cc.insert("src".into(), rot(&src));
                    }
                    n.circuit = Some(cc);
                }
                ents.push(n);
            }
            let ports = out.ports.iter().map(|p| Port { x: -p.y - 1, y: p.x, d: (p.d + 4) % 16, ..p.clone() }).collect();
            out = Layout { name: out.name.clone(), entities: ents, ports, warnings: out.warnings.clone(), info: out.info.clone() };
        }
        out.info.insert("turn".into(), json!(k));
        Ok(out)
    }

    /// (x0, y0, x1, y1)，右下角不含。空布局返回全 0。
    pub fn bbox(&self) -> (i64, i64, i64, i64) {
        if self.entities.is_empty() {
            return (0, 0, 0, 0);
        }
        let x0 = self.entities.iter().map(|e| e.x).min().unwrap();
        let y0 = self.entities.iter().map(|e| e.y).min().unwrap();
        let x1 = self.entities.iter().map(|e| e.x + e.w).max().unwrap();
        let y1 = self.entities.iter().map(|e| e.y + e.h).max().unwrap();
        (x0, y0, x1, y1)
    }
    pub fn size(&self) -> (i64, i64) {
        let (x0, y0, x1, y1) = self.bbox();
        (x1 - x0, y1 - y0)
    }
    pub fn occupancy(&self) -> HashMap<Tile, usize> {
        let mut occ = HashMap::new();
        for (i, e) in self.entities.iter().enumerate() {
            for t in e.tiles() {
                occ.entry(t).or_insert(i);
            }
        }
        occ
    }
    pub fn collisions(&self) -> Vec<(Tile, usize, usize)> {
        let mut seen: HashMap<Tile, usize> = HashMap::new();
        let mut out = Vec::new();
        for (i, e) in self.entities.iter().enumerate() {
            for t in e.tiles() {
                if let Some(&j) = seen.get(&t) {
                    out.push((t, j, i));
                } else {
                    seen.insert(t, i);
                }
            }
        }
        out
    }
    pub fn count(&self) -> BTreeMap<String, i64> {
        let mut c = BTreeMap::new();
        for e in &self.entities {
            *c.entry(e.name.clone()).or_insert(0) += 1;
        }
        c
    }
    pub fn specs(&self) -> Vec<Json> {
        self.entities.iter().map(|e| e.to_spec()).collect()
    }
    pub fn ascii(&self, legend: bool, area: Option<(i64, i64, i64, i64)>) -> String {
        render_ascii(self, legend, area)
    }
}

fn machine_char(n: &str) -> Option<char> {
    Some(match n {
        "assembling-machine-1" | "assembling-machine-2" | "assembling-machine-3" => 'A',
        "stone-furnace" | "steel-furnace" | "electric-furnace" => 'F',
        "lab" | "biolab" => 'L',
        "boiler" => 'B',
        "steam-engine" | "steam-turbine" | "fusion-generator" => 'G',
        "offshore-pump" | "roboport" => 'P',
        "chemical-plant" | "centrifuge" => 'C',
        "oil-refinery" => 'R',
        "storage-tank" | "agricultural-tower" => 'T',
        "radar" => 'Q',
        "electric-mining-drill" | "burner-mining-drill" | "big-mining-drill" => 'M',
        "beacon" => 'K',
        "nuclear-reactor" | "fusion-reactor" => 'N',
        "heat-exchanger" | "heating-tower" => 'H',
        "foundry" => 'D',
        "electromagnetic-plant" => 'E',
        "cryogenic-plant" => 'Y',
        "biochamber" => 'O',
        "recycler" => 'X',
        "crusher" => 'U',
        "captive-biter-spawner" => 'W',
        "lightning-rod" | "lightning-collector" => 'Z',
        _ => return None,
    })
}

fn small_char(n: &str) -> Option<char> {
    Some(match n {
        "inserter" => 'i',
        "fast-inserter" => 'f',
        "long-handed-inserter" => 'l',
        "burner-inserter" => 'b',
        "bulk-inserter" => 'k',
        "stack-inserter" => 's',
        "small-electric-pole" | "medium-electric-pole" => '+',
        "big-electric-pole" | "substation" => '#',
        "wooden-chest" | "iron-chest" | "steel-chest" => 'c',
        "infinity-chest" => '$',
        "requester-chest" => 'r',
        "passive-provider-chest" => 'p',
        "active-provider-chest" => 'a',
        "storage-chest" => 'y',
        "buffer-chest" => 'g',
        "pipe" => '=',
        "pipe-to-ground" => '%',
        "heat-pipe" => 'h',
        _ => return None,
    })
}

fn recipe_code(n: &str) -> String {
    match n {
        "iron-gear-wheel" => "g",
        "copper-cable" => "w",
        "electronic-circuit" => "e",
        "automation-science-pack" => "r",
        "logistic-science-pack" => "s",
        "inserter" => "i",
        "transport-belt" => "t",
        "iron-plate" => "I",
        "copper-plate" => "C",
        "steel-plate" => "S",
        "stone-brick" => "B",
        _ => return n.chars().next().map(|c| c.to_string()).unwrap_or_default(),
    }
    .to_string()
}

pub fn render_ascii(lay: &Layout, legend: bool, area: Option<(i64, i64, i64, i64)>) -> String {
    let (mut x0, mut y0, mut x1, mut y1) = area.unwrap_or_else(|| lay.bbox());
    if area.is_none() {
        for p in &lay.ports {
            x0 = x0.min(p.x);
            y0 = y0.min(p.y);
            x1 = x1.max(p.x + 1);
            y1 = y1.max(p.y + 1);
        }
    }
    let (w, h) = ((x1 - x0).max(0) as usize, (y1 - y0).max(0) as usize);
    let mut grid = vec![vec!['.'; w]; h];
    let mut put = |t: Tile, ch: char, grid: &mut Vec<Vec<char>>| {
        if x0 <= t.0 && t.0 < x1 && y0 <= t.1 && t.1 < y1 {
            grid[(t.1 - y0) as usize][(t.0 - x0) as usize] = ch;
        }
    };
    let mut used: BTreeMap<String, String> = BTreeMap::new();
    for e in &lay.entities {
        if is_belt(&e.name) {
            put(e.tile(), arrow(e.d), &mut grid);
        } else if is_ug(&e.name) {
            let ch = if e.is_ug_input() { 'D' } else { 'U' };
            put(e.tile(), ch, &mut grid);
            used.insert(ch.to_string(), if ch == 'D' { "地下带入口".into() } else { "地下带出口".into() });
        } else if is_splitter(&e.name) {
            for t in e.tiles() {
                put(t, 'S', &mut grid);
            }
            used.insert("S".into(), "分流器".into());
        } else if let Some(c) = small_char(&e.name) {
            for t in e.tiles() {
                put(t, c, &mut grid);
            }
            used.insert(c.to_string(), e.name.clone());
        } else {
            let ch = machine_char(&e.name).unwrap_or('?');
            for t in e.tiles() {
                put(t, ch, &mut grid);
            }
            used.insert(ch.to_string(), e.name.clone());
            if let Some(r) = e.recipe.as_ref().or(e.smelts.as_ref()).filter(|r| !r.is_empty()) {
                if e.w >= 2 && e.h >= 2 {
                    let code = recipe_code(r);
                    let pos = if e.w == 3 { (e.x + e.w / 2, e.y + e.h / 2) } else { (e.x, e.y) };
                    put(pos, code.chars().next().unwrap_or('?'), &mut grid);
                    used.insert(format!("{}:{}", ch, code), r.clone());
                }
            }
        }
    }
    let mut lines: Vec<String> = grid.into_iter().map(|r| r.into_iter().collect()).collect();
    if legend {
        lines.push(String::new());
        let parts: Vec<String> = used.iter().map(|(k, v)| format!("{} {}", k, v)).collect();
        lines.push(format!("图例: ^>v< 传送带 | {}", parts.join(" | ")));
        lines.push(format!("范围: x {}..{}, y {}..{}（{}x{}）", x0, x1 - 1, y0, y1 - 1, x1 - x0, y1 - y0));
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// 离线检查：地下带配对、物料流、机械臂、供电
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Issue {
    pub kind: String,
    pub at: Option<Tile>,
    pub detail: String,
}

impl Issue {
    pub fn new(kind: &str, at: Option<Tile>, detail: String) -> Issue {
        Issue { kind: kind.into(), at, detail }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct FlowReport {
    pub issues: Vec<Issue>,
    pub port_items: IndexMap<String, Vec<String>>,
    pub machines_ok: i64,
    pub machines_total: i64,
    pub belt_items: IndexMap<String, Vec<String>>,
}

impl FlowReport {
    pub fn ok(&self) -> bool {
        self.issues.is_empty()
    }
}

/// 按游戏规则给地下带配对：入口沿方向找最近的同名地下带，必须是同向出口。
pub fn underground_pairs(lay: &Layout, data: &GameData) -> (IndexMap<usize, usize>, Vec<Issue>) {
    underground_pairs_ents(&lay.entities, data)
}

pub fn underground_pairs_ents(ents: &[Entity], data: &GameData) -> (IndexMap<usize, usize>, Vec<Issue>) {
    struct L<'a> {
        entities: &'a [Entity],
    }
    let lay = L { entities: ents };
    let mut ug_at: IndexMap<Tile, usize> = IndexMap::new();
    for (i, e) in lay.entities.iter().enumerate() {
        if is_ug(&e.name) {
            ug_at.insert(e.tile(), i);
        }
    }
    let mut pairs = IndexMap::new();
    let mut issues = Vec::new();
    let mut paired_out: HashSet<usize> = HashSet::new();
    for (t, &i) in &ug_at {
        let e = &lay.entities[i];
        if !e.is_ug_input() {
            continue;
        }
        let reach = data.undergrounds.get(&e.name).map(|u| u.max_distance).unwrap_or(5);
        let mut found: Option<i64> = None;
        for k in 1..=reach {
            let Some(&j) = ug_at.get(&add(*t, e.d, k)) else { continue };
            let o = &lay.entities[j];
            if o.name != e.name || axis(o.d) != axis(e.d) {
                continue;
            }
            if o.is_ug_output() && o.d == e.d {
                found = Some(j as i64);
            } else {
                issues.push(Issue::new("underground_blocked", Some(*t), format!("入口被 ({}, {}) 的同名地下带挡住", o.x, o.y)));
                found = Some(-1);
            }
            break;
        }
        match found {
            None => issues.push(Issue::new("underground_unpaired", Some(*t), format!("{} 格内没有出口", reach))),
            Some(j) if j >= 0 => {
                let j = j as usize;
                if paired_out.contains(&j) {
                    issues.push(Issue::new("underground_shared", Some(*t), "两个入口配到同一个出口".into()));
                }
                pairs.insert(i, j);
                paired_out.insert(j);
            }
            _ => {}
        }
    }
    for (t, &i) in &ug_at {
        if lay.entities[i].is_ug_output() && !paired_out.contains(&i) {
            issues.push(Issue::new("underground_unpaired", Some(*t), "出口没有入口".into()));
        }
    }
    (pairs, issues)
}

/// (取料格, 放料格)。方向指向取料一侧。
pub fn inserter_tiles(e: &Entity, data: &GameData) -> (Tile, Tile) {
    let reach = data.inserter_of(&e.name).map(|i| i.reach).unwrap_or(1);
    (add(e.tile(), e.d, reach), add(e.tile(), opposite(e.d), reach))
}

/// (需要的原料, 产出)。
pub fn machine_needs(e: &Entity, data: &GameData) -> (BTreeSet<String>, BTreeSet<String>) {
    let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<String>>();
    match e.name.as_str() {
        "lab" | "biolab" => return (BTreeSet::new(), BTreeSet::new()),
        "nuclear-reactor" => return (set(&["uranium-fuel-cell"]), set(&["depleted-uranium-fuel-cell"])),
        "fusion-reactor" => return (set(&["fusion-power-cell"]), BTreeSet::new()),
        "agricultural-tower" => {
            let crop = e.smelts.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "yumako".into());
            let seed = match crop.as_str() {
                "yumako" => "yumako-seed",
                "jellynut" => "jellynut-seed",
                "wood" => "tree-seed",
                _ => "yumako-seed",
            };
            return (set(&[seed]), set(&[&crop, "spoilage"]));
        }
        _ => {}
    }
    if e.name == "recycler" && e.recipe.as_deref().unwrap_or("").is_empty() {
        if let Some(sm) = e.smelts.as_ref().filter(|s| data.recipes.contains_key(*s)) {
            let r = &data.recipes[sm];
            return (set(&[sm]), r.ingredients.iter().filter(|a| a.kind == "item").map(|a| a.name.clone()).collect());
        }
    }
    let rname = e.recipe.clone().filter(|s| !s.is_empty()).or_else(|| e.smelts.clone().filter(|s| !s.is_empty()));
    let Some(rname) = rname else { return (BTreeSet::new(), BTreeSet::new()) };
    let Some(r) = data.recipes.get(&rname) else { return (BTreeSet::new(), BTreeSet::new()) };
    let mut need: BTreeSet<String> = r.ingredients.iter().filter(|a| a.kind == "item").map(|a| a.name.clone()).collect();
    if e.name == "rocket-silo" && e.auto_launch {
        need.insert("satellite".into());
    }
    if let Some(m) = data.machine_of(&e.name) {
        if m.energy == "burner" {
            if m.fuel_categories.iter().any(|c| c == "nutrients") {
                need.insert("nutrients".into());
            } else if m.fuel_categories.iter().any(|c| c == "food") {
                need.insert("bioflux".into());
            } else {
                need.insert("coal".into());
            }
        }
    }
    (need, r.products.iter().filter(|a| a.kind == "item").map(|a| a.name.clone()).collect())
}

fn splitter_left(e: &Entity) -> Tile {
    match e.d {
        N => (e.x, e.y),
        S => (e.x + 1, e.y),
        E => (e.x, e.y),
        _ => (e.x, e.y + 1),
    }
}

fn is_machine_entity(e: &Entity, data: &GameData) -> bool {
    data.machine_of(&e.name).map(|m| MACHINE_TYPES.contains(&m.kind.as_str())).unwrap_or(false)
        || ["lab", "biolab", "nuclear-reactor"].contains(&e.name.as_str())
        || (is_sa_crafting(&e.name) && (e.recipe.as_deref().map(|s| !s.is_empty()).unwrap_or(false) || e.smelts.as_deref().map(|s| !s.is_empty()).unwrap_or(false)))
}

/// 离线物料流：从输入口出发，沿传送带、地下带、分流器、机械臂、机器传播物品集合，直到不再变化。
pub fn simulate_flow(lay: &Layout, data: &GameData, external: Option<&IndexMap<String, Vec<String>>>) -> FlowReport {
    let mut rep = FlowReport::default();
    let occ = lay.occupancy();
    let ents = &lay.entities;
    let (pairs, ug_issues) = underground_pairs(lay, data);
    rep.issues.extend(ug_issues);
    let ent_at = |t: &Tile| -> Option<&Entity> { occ.get(t).map(|i| &ents[*i]) };
    let mut items: IndexMap<Tile, BTreeSet<String>> = IndexMap::new();
    let mut mach_in: HashMap<usize, BTreeSet<String>> = HashMap::new();
    let out_ports: HashMap<Tile, &Port> = lay.ports.iter().filter(|p| p.kind == "out").map(|p| (p.outside(), p)).collect();
    let mut port_got: HashMap<String, BTreeSet<String>> = HashMap::new();
    let port_key = |p: &Port, nt: Tile| if p.name.is_empty() { format!("({}, {})", nt.0, nt.1) } else { p.name.clone() };

    let accepts = |d: i64, dst: &Tile| -> bool {
        let Some(e) = ent_at(dst) else { return false };
        if !is_belt_like(&e.name) {
            return false;
        }
        if is_belt(&e.name) {
            return e.d != opposite(d);
        }
        if is_ug(&e.name) {
            if e.is_ug_input() {
                return e.d != opposite(d);
            }
            return e.d != d && e.d != opposite(d);
        }
        e.d == d
    };
    let outputs_of = |t: &Tile| -> Vec<Tile> {
        let Some(e) = ent_at(t) else { return vec![] };
        if is_belt(&e.name) {
            return vec![add1(*t, e.d)];
        }
        if is_ug(&e.name) {
            if e.is_ug_input() {
                return pairs.get(&occ[t]).map(|j| vec![ents[*j].tile()]).unwrap_or_default();
            }
            return vec![add1(*t, e.d)];
        }
        if is_splitter(&e.name) {
            return e.tiles().map(|tt| add1(tt, e.d)).collect();
        }
        vec![]
    };

    let mut queue: Vec<Tile> = Vec::new();
    for p in &lay.ports {
        if p.kind == "in" {
            items.entry(p.tile()).or_default().extend(p.items.iter().cloned());
            queue.push(p.tile());
        }
    }
    if let Some(ext) = external {
        for (key, its) in ext {
            let mut sp = key.split(',');
            let x: i64 = sp.next().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
            let y: i64 = sp.next().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
            items.entry((x, y)).or_default().extend(its.iter().cloned());
            queue.push((x, y));
        }
    }
    for e in ents {
        if let Some(rq) = e.req.as_ref().filter(|r| !r.is_empty()) {
            if is_logistic_chest(&e.name) {
                items.entry(e.tile()).or_default().extend(rq.keys().cloned());
                queue.push(e.tile());
            }
        }
    }
    let inserters: Vec<(usize, &Entity)> = ents.iter().enumerate().filter(|(_, e)| is_inserter(&e.name)).collect();
    let machines: IndexMap<usize, &Entity> = ents.iter().enumerate().filter(|(_, e)| is_machine_entity(e, data)).collect();
    let lab_inputs: BTreeSet<String> = data.lab_inputs.iter().cloned().collect();

    let mut changed = true;
    while changed {
        changed = false;
        while let Some(t) = queue.pop() {
            let Some(e) = ent_at(&t) else { continue };
            let src_items = items.get(&t).cloned().unwrap_or_default();
            if is_splitter(&e.name) {
                for tt in e.tiles() {
                    let cur = items.entry(tt).or_default();
                    if !src_items.is_subset(cur) {
                        cur.extend(src_items.iter().cloned());
                        queue.push(tt);
                    }
                }
                let left_t = splitter_left(e);
                let filt_t = match (&e.filter, e.out_prio.as_deref()) {
                    (Some(f), Some(p @ ("left" | "right"))) if !f.is_empty() => {
                        Some(if p == "left" { left_t } else { e.tiles().find(|tt| *tt != left_t).unwrap_or(left_t) })
                    }
                    _ => None,
                };
                for tt in e.tiles().collect::<Vec<_>>() {
                    let nt = add1(tt, e.d);
                    let push: BTreeSet<String> = match (filt_t, &e.filter) {
                        (Some(ft), Some(f)) => {
                            if tt == ft {
                                src_items.iter().filter(|i| *i == f).cloned().collect()
                            } else {
                                src_items.iter().filter(|i| *i != f).cloned().collect()
                            }
                        }
                        _ => src_items.clone(),
                    };
                    if push.is_empty() {
                        continue;
                    }
                    let ok = accepts(e.d, &nt);
                    if let Some(p) = out_ports.get(&nt) {
                        if ent_at(&nt).is_none() {
                            port_got.entry(port_key(p, nt)).or_default().extend(push.iter().cloned());
                        }
                    }
                    let cur = items.entry(nt).or_default();
                    if ok && !push.is_subset(cur) {
                        cur.extend(push.iter().cloned());
                        queue.push(nt);
                    }
                }
                continue;
            }
            for nt in outputs_of(&t) {
                let ok = if is_ug(&e.name) && e.is_ug_input() { true } else { accepts(e.d, &nt) };
                if let Some(p) = out_ports.get(&nt) {
                    if ent_at(&nt).is_none() {
                        port_got.entry(port_key(p, nt)).or_default().extend(src_items.iter().cloned());
                    }
                }
                let cur = items.entry(nt).or_default();
                if ok && !src_items.is_subset(cur) {
                    cur.extend(src_items.iter().cloned());
                    queue.push(nt);
                }
            }
        }
        for (_, ins) in &inserters {
            let (pick, drop) = inserter_tiles(ins, data);
            let (Some(pe), Some(de)) = (ent_at(&pick), ent_at(&drop)) else { continue };
            let pi = occ[&pick];
            let mut avail: BTreeSet<String> = if is_belt_like(&pe.name) || is_chest(&pe.name) {
                items.get(&pick).cloned().unwrap_or_default()
            } else if pe.name == "cargo-landing-pad" {
                // Filtered inserters unloading a cargo-landing-pad source the orbital items
                // they are configured to extract onto bus export lanes (e.g. carbon-fiber).
                if let Some(fs) = &ins.filters {
                    fs.iter().cloned().collect()
                } else if let Some(f) = ins.filter.as_ref().filter(|f| !f.is_empty()) {
                    BTreeSet::from([f.clone()])
                } else {
                    BTreeSet::new()
                }
            } else if machines.contains_key(&pi) && (pe.name == "lab" || pe.name == "biolab") {
                mach_in.get(&pi).cloned().unwrap_or_default()
            } else if machines.contains_key(&pi) {
                let (need, mut out) = machine_needs(pe, data);
                if need.is_subset(mach_in.get(&pi).unwrap_or(&BTreeSet::new())) {
                    if pe.name == "biochamber" && ins.role == "spoilage" {
                        out.insert("spoilage".into());
                    }
                    out
                } else {
                    BTreeSet::new()
                }
            } else {
                BTreeSet::new()
            };
            if let Some(fs) = &ins.filters {
                avail = avail.into_iter().filter(|i| fs.contains(i)).collect();
            } else if let Some(f) = ins.filter.as_ref().filter(|f| !f.is_empty()) {
                avail = avail.into_iter().filter(|i| i == f).collect();
            }
            if avail.is_empty() {
                continue;
            }
            let di = occ[&drop];
            if machines.contains_key(&di) {
                let need = if de.name != "lab" && de.name != "biolab" { machine_needs(de, data).0 } else { lab_inputs.clone() };
                let got: BTreeSet<String> = avail.intersection(&need).cloned().collect();
                let cur = mach_in.entry(di).or_default();
                if !got.is_subset(cur) {
                    cur.extend(got);
                    changed = true;
                }
            } else if is_belt_like(&de.name) || is_chest(&de.name) {
                let cur = items.entry(drop).or_default();
                if is_chest(&de.name) {
                    // Factorio Space Age bacteria naturally spoil into ore inside spoil-buffer chests (60s).
                    if avail.contains("iron-bacteria") {
                        avail.insert("iron-ore".into());
                    }
                    if avail.contains("copper-bacteria") {
                        avail.insert("copper-ore".into());
                    }
                }
                if !avail.is_subset(cur) {
                    cur.extend(avail);
                    queue.push(drop);
                    changed = true;
                }
            }
        }
        for (mi, m) in &machines {
            if m.name != "recycler" {
                continue;
            }
            let (need, out_items) = machine_needs(m, data);
            if out_items.is_empty() || !need.is_subset(mach_in.get(mi).unwrap_or(&BTreeSet::new())) {
                continue;
            }
            let mouths = match m.d {
                S => [(m.x, m.y + m.h), (m.x + m.w - 1, m.y + m.h)],
                N => [(m.x, m.y - 1), (m.x + m.w - 1, m.y - 1)],
                E => [(m.x + m.w, m.y), (m.x + m.w, m.y + m.h - 1)],
                _ => [(m.x - 1, m.y), (m.x - 1, m.y + m.h - 1)],
            };
            for mt in mouths {
                if let Some(me) = ent_at(&mt) {
                    if is_belt_like(&me.name) || is_chest(&me.name) {
                        let cur = items.entry(mt).or_default();
                        if !out_items.is_subset(cur) {
                            cur.extend(out_items.iter().cloned());
                            queue.push(mt);
                            changed = true;
                        }
                        break;
                    }
                }
            }
        }
    }
    for (_, ins) in &inserters {
        let (pick, drop) = inserter_tiles(ins, data);
        if ent_at(&pick).is_none() {
            rep.issues.push(Issue::new("inserter_pick_empty", Some(ins.tile()), format!("取料格 ({}, {}) 没有东西", pick.0, pick.1)));
        }
        if ent_at(&drop).is_none() {
            rep.issues.push(Issue::new("inserter_drop_empty", Some(ins.tile()), format!("放料格 ({}, {}) 没有东西", drop.0, drop.1)));
        }
    }
    let empty = BTreeSet::new();
    for (i, m) in &machines {
        let got = mach_in.get(i).unwrap_or(&empty);
        rep.machines_total += 1;
        if m.name == "lab" || m.name == "biolab" {
            if !got.is_empty() {
                rep.machines_ok += 1;
            } else {
                rep.issues.push(Issue::new("machine_starved", Some(m.tile()), "研究中心收不到科技包".into()));
            }
            continue;
        }
        let (need, _) = machine_needs(m, data);
        if need.is_subset(got) {
            rep.machines_ok += 1;
        } else {
            let missing: Vec<String> = need.difference(got).map(|s| format!("'{}'", s)).collect();
            rep.issues.push(Issue::new(
                "machine_starved",
                Some(m.tile()),
                format!("{} 缺 [{}]", m.recipe.clone().or(m.smelts.clone()).unwrap_or_else(|| "None".into()), missing.join(", ")),
            ));
        }
    }
    for p in &lay.ports {
        if p.kind != "out" || (p.external && p.items.iter().all(|i| data.is_fluid(i))) {
            continue;
        }
        let got = port_got.get(&port_key(p, p.outside())).cloned().unwrap_or_default();
        rep.port_items.insert(p.name.clone(), got.iter().cloned().collect());
        let want: BTreeSet<String> = p.items.iter().cloned().collect();
        let fmt = |v: &[String]| format!("[{}]", v.iter().map(|s| format!("'{}'", s)).collect::<Vec<_>>().join(", "));
        if !want.is_subset(&got) {
            rep.issues.push(Issue::new(
                "port_missing",
                Some(p.tile()),
                format!("输出口 {} 应出 {}，实际 {}", p.name, fmt(&p.items), fmt(&got.iter().cloned().collect::<Vec<_>>())),
            ));
        }
        let extra: Vec<String> = got.difference(&want).cloned().collect();
        if !extra.is_empty() {
            rep.issues.push(Issue::new("port_polluted", Some(p.tile()), format!("输出口 {} 混入 {}", p.name, fmt(&extra))));
        }
    }
    rep.belt_items = items.iter().filter(|(_, v)| !v.is_empty()).map(|(t, v)| (format!("{},{}", t.0, t.1), v.iter().cloned().collect())).collect();
    rep
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PowerReport {
    pub unpowered: Vec<Tile>,
    pub poles: i64,
    pub components: i64,
}

impl PowerReport {
    pub fn ok(&self) -> bool {
        self.unpowered.is_empty() && self.components <= 1
    }
}

/// 供电：每个用电实体与某根电线杆的供电范围有正面积重叠；所有电线杆连成一张网。
pub fn check_power(lay: &Layout, data: &GameData, extra_poles: &[Entity]) -> PowerReport {
    let poles: Vec<&Entity> = lay.entities.iter().filter(|e| is_pole(&e.name)).chain(extra_poles.iter()).collect();
    let mut rep = PowerReport { poles: poles.len() as i64, ..Default::default() };
    let areas: Vec<(f64, f64, f64, f64)> = poles
        .iter()
        .map(|p| {
            let (cx, cy) = p.center();
            let s = data.poles.get(&p.name).map(|x| x.supply_distance).unwrap_or(2.5);
            (cx - s, cy - s, cx + s, cy + s)
        })
        .collect();
    for e in &lay.entities {
        if !data.is_electric(&e.name) {
            continue;
        }
        let (ex0, ey0, ex1, ey1) = (e.x as f64, e.y as f64, (e.x + e.w) as f64, (e.y + e.h) as f64);
        if !areas.iter().any(|a| ex0.max(a.0) < ex1.min(a.2) && ey0.max(a.1) < ey1.min(a.3)) {
            rep.unpowered.push(e.tile());
        }
    }
    let mut parent: Vec<usize> = (0..poles.len()).collect();
    fn find(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i];
        }
        i
    }
    for i in 0..poles.len() {
        let ci = poles[i].center();
        for j in i + 1..poles.len() {
            let cj = poles[j].center();
            let wi = data.poles.get(&poles[i].name).map(|x| x.wire_distance).unwrap_or(7.5);
            let wj = data.poles.get(&poles[j].name).map(|x| x.wire_distance).unwrap_or(7.5);
            let reach = wi.min(wj);
            if (ci.0 - cj.0).powi(2) + (ci.1 - cj.1).powi(2) <= reach * reach + 1e-9 {
                let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                parent[a] = b;
            }
        }
    }
    let roots: HashSet<usize> = (0..poles.len()).map(|i| find(&mut parent, i)).collect();
    rep.components = if poles.is_empty() { 0 } else { roots.len() as i64 };
    rep
}

/// 在候选格子里按顺序挑空位放电线杆，相邻两根距离不超过电线长度。
pub fn place_poles_along(lay: &mut Layout, data: &GameData, tiles: &[Tile], pole: &str, max_gap: Option<f64>) -> Result<Vec<Entity>> {
    let occ = lay.occupancy();
    let reach = max_gap.unwrap_or_else(|| data.poles.get(pole).map(|p| p.wire_distance).unwrap_or(7.5));
    let free: Vec<Tile> = tiles.iter().copied().filter(|t| !occ.contains_key(t)).collect();
    let mut placed = Vec::new();
    let mut last: Option<Tile> = None;
    for (k, t) in free.iter().enumerate() {
        match last {
            None => {
                placed.push(lay.place(data, pole, t.0, t.1, N, "power")?);
                last = Some(*t);
            }
            Some(l) => {
                let nxt = free.get(k + 1);
                let dn = nxt.map(|n| (((n.0 - l.0).pow(2) + (n.1 - l.1).pow(2)) as f64).sqrt());
                if dn.map(|d| d > reach).unwrap_or(true) {
                    placed.push(lay.place(data, pole, t.0, t.1, N, "power")?);
                    last = Some(*t);
                }
            }
        }
    }
    Ok(placed)
}

/// 便捷集合：有序去重的格子集合。
pub type TileSet = IndexSet<Tile>;
