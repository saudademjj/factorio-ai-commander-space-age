//! 流体连接模型与离线检查。

use super::base::{add, dirv, opposite, Entity, Issue, Tile, E, N, S, W};
use crate::rules::gamedata::GameData;
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub const PIPE: &str = "pipe";
pub const PTG: &str = "pipe-to-ground";
pub const PTG_REACH: i64 = 10;
pub const EXTENT_MAX: i64 = 300;
pub const PUMPJACK_KW: f64 = 90.0;
pub const PUMP: &str = "pump";
pub const PUMP_KW: f64 = 30.0;
pub const TANK: &str = "storage-tank";
pub const FLUID_ENTITIES: [&str; 16] = [
    PIPE, PTG, "pumpjack", "offshore-pump", "oil-refinery", "chemical-plant", "storage-tank", "pump", "boiler", "steam-engine",
    "heat-exchanger", "steam-turbine", "electric-mining-drill", "assembling-machine-2", "assembling-machine-3", "__none__",
];
pub const SA_EXTRA_FLUID: [&str; 7] = ["foundry", "electromagnetic-plant", "biochamber", "cryogenic-plant", "big-mining-drill", "fusion-reactor", "fusion-generator"];
pub const OIL_RECIPES: [&str; 4] = [
    "basic-oil-processing",
    "advanced-oil-processing",
    "coal-liquefaction",
    "simple-coal-liquefaction",
];

pub fn is_fluid_entity(n: &str) -> bool {
    FLUID_ENTITIES[..15].contains(&n)
}
pub fn is_sa_fluid_entity(n: &str) -> bool {
    is_fluid_entity(n) || SA_EXTRA_FLUID.contains(&n)
}

fn refinery_in(f: &str) -> Option<(i64, i64)> {
    match f {
        "water" => Some((-1, 3)),
        "crude-oil" => Some((1, 3)),
        "heavy-oil" => Some((-1, 3)),
        "steam" => Some((1, 3)),
        "sulfuric-acid" => Some((-1, 3)),
        _ => None,
    }
}
fn refinery_out(f: &str) -> Option<(i64, i64)> {
    match f {
        "heavy-oil" => Some((-2, -3)),
        "light-oil" => Some((0, -3)),
        "petroleum-gas" => Some((2, -3)),
        _ => None,
    }
}
pub const TANK_POINTS: [(i64, i64); 4] = [(-1, -2), (1, 2), (2, 1), (-2, -1)];
pub const ASM_IN: (i64, i64) = (0, -2);
pub const ASM_OUT: (i64, i64) = (0, 2);
pub const CHEM_IN: [(i64, i64); 2] = [(-1, -2), (1, -2)];
pub const CHEM_OUT: [(i64, i64); 2] = [(-1, 2), (1, 2)];
type FP = (f64, f64, i64);
pub const BOILER_WATER: [FP; 2] = [(-1.0, 0.5, W), (1.0, 0.5, E)];
pub const BOILER_STEAM: [FP; 1] = [(0.0, -0.5, N)];
pub const ENGINE_STEAM: [FP; 2] = [(0.0, -2.0, N), (0.0, 2.0, S)];
pub const DRILL_FLUID: [(i64, i64); 3] = [(-2, 0), (2, 0), (0, 2)];
pub const FOUNDRY_IN: [FP; 2] = [(-1.0, 2.0, S), (1.0, 2.0, S)];
pub const FOUNDRY_OUT: [FP; 2] = [(-1.0, -2.0, N), (1.0, -2.0, N)];
pub const EMP_IN: [FP; 2] = [(-1.5, 0.5, W), (1.5, -0.5, E)];
pub const EMP_OUT: [FP; 2] = [(0.5, 1.5, S), (-0.5, -1.5, N)];
pub const BIO_IN: [FP; 2] = [(-1.0, -1.0, N), (1.0, -1.0, N)];
pub const BIO_OUT: [FP; 2] = [(1.0, 1.0, S), (-1.0, 1.0, S)];
pub const CRYO_IN: [FP; 3] = [(-2.0, 2.0, S), (0.0, 2.0, S), (2.0, 2.0, S)];
pub const CRYO_OUT: [FP; 3] = [(-2.0, -2.0, N), (0.0, -2.0, N), (2.0, -2.0, N)];
pub const BIG_DRILL_FLUID: [FP; 4] = [(-2.0, -1.0, W), (2.0, -1.0, E), (1.0, 2.0, S), (-1.0, 2.0, S)];
pub const FUSION_REACTOR_IN: [FP; 4] = [(-2.5, -1.5, W), (-2.5, 1.5, W), (2.5, -1.5, E), (2.5, 1.5, E)];
pub const FUSION_REACTOR_OUT: [FP; 4] = [(-1.5, 2.5, S), (1.5, 2.5, S), (-1.5, -2.5, N), (1.5, -2.5, N)];
pub const FUSION_GEN_IN: [FP; 7] = [(-1.0, 2.0, S), (1.0, 2.0, S), (0.0, -2.0, N), (-1.0, 0.0, W), (1.0, 0.0, E), (-1.0, -1.0, W), (1.0, -1.0, E)];
pub const FUSION_GEN_OUT: [FP; 2] = [(-1.0, -2.0, N), (1.0, -2.0, N)];

/// 朝北时的偏移转到朝向 d（顺时针）。
pub fn rot(off: (i64, i64), d: i64) -> (i64, i64) {
    let (dx, dy) = off;
    match d {
        N => (dx, dy),
        E => (-dy, dx),
        S => (-dx, -dy),
        _ => (dy, -dx),
    }
}
fn rotf(off: (f64, f64), d: i64) -> (f64, f64) {
    let (dx, dy) = off;
    match d {
        N => (dx, dy),
        E => (-dy, dx),
        S => (-dx, -dy),
        _ => (dy, -dx),
    }
}

pub fn fluid_role(fluid: &str) -> String {
    format!("fluid:{}", fluid)
}

pub fn role_fluid(e: &Entity) -> Option<String> {
    e.role.strip_prefix("fluid:").map(|s| s.to_string())
}

#[derive(Debug, Clone)]
pub struct FBox {
    pub fluid: Option<String>,
    pub kind: &'static str,
    pub points: Vec<(Tile, Tile)>,
}

pub fn center_tile(e: &Entity) -> Tile {
    (e.x + e.w / 2, e.y + e.h / 2)
}

pub fn machine_points(e: &Entity, offs: &[(i64, i64)]) -> Vec<(Tile, Tile)> {
    let (cx, cy) = center_tile(e);
    let tiles: HashSet<Tile> = e.tiles().collect();
    let mut out = Vec::new();
    for o in offs {
        let (dx, dy) = rot(*o, e.d);
        let tgt = (cx + dx, cy + dy);
        if let Some(own) = [N, E, S, W].iter().map(|d| add(tgt, *d, 1)).find(|t| tiles.contains(t)) {
            out.push((own, tgt));
        }
    }
    out
}

pub fn float_points(e: &Entity, ports: &[FP]) -> Vec<(Tile, Tile)> {
    let (cx, cy) = (e.x as f64 + e.w as f64 / 2.0, e.y as f64 + e.h as f64 / 2.0);
    ports
        .iter()
        .map(|(px, py, d)| {
            let (rx, ry) = rotf((*px, *py), e.d);
            let own = ((cx + rx).floor() as i64, (cy + ry).floor() as i64);
            (own, add(own, (d + e.d) % 16, 1))
        })
        .collect()
}

fn fb(fluid: Option<String>, kind: &'static str, points: Vec<(Tile, Tile)>) -> FBox {
    FBox { fluid, kind, points }
}

/// 实体的流体盒子。不是流体建筑返回 Some([])；是流体建筑但不认识接口返回 None。
pub fn fluid_boxes(e: &Entity, data: &GameData) -> Option<Vec<FBox>> {
    if !is_fluid_entity(&e.name) {
        return Some(vec![]);
    }
    let f = role_fluid(e);
    let t = e.tile();
    match e.name.as_str() {
        PIPE => return Some(vec![fb(f, "pipe", [N, E, S, W].iter().map(|d| (t, add(t, *d, 1))).collect())]),
        PTG => return Some(vec![fb(f, "pipe", vec![(t, add(t, e.d, 1))])]),
        "pumpjack" => return Some(vec![fb(Some(f.unwrap_or_else(|| "crude-oil".into())), "out", machine_points(e, &[(1, -2)]))]),
        PUMP => {
            let v = dirv(e.d);
            let mut tiles: Vec<Tile> = e.tiles().collect();
            tiles.sort_by_key(|t| t.0 * v.0 + t.1 * v.1);
            let (back, front) = (tiles[0], *tiles.last().unwrap());
            return Some(vec![fb(f.clone(), "out", vec![(front, add(front, e.d, 1))]), fb(f, "in", vec![(back, add(back, opposite(e.d), 1))])]);
        }
        "boiler" | "heat-exchanger" => {
            return Some(vec![fb(Some("water".into()), "in", float_points(e, &BOILER_WATER)), fb(Some("steam".into()), "out", float_points(e, &BOILER_STEAM))])
        }
        "steam-engine" | "steam-turbine" => return Some(vec![fb(Some("steam".into()), "in", float_points(e, &ENGINE_STEAM))]),
        "electric-mining-drill" => {
            return match &e.fluid_in {
                Some(fi) if !fi.is_empty() => Some(vec![fb(Some(fi.clone()), "in", machine_points(e, &DRILL_FLUID))]),
                _ => Some(vec![]),
            }
        }
        "offshore-pump" => return Some(vec![fb(Some(f.unwrap_or_else(|| "water".into())), "out", vec![(t, add(t, opposite(e.d), 1))])]),
        "oil-refinery" => {
            let rn = e.recipe.clone().unwrap_or_default();
            if !OIL_RECIPES.contains(&rn.as_str()) || !data.recipes.contains_key(&rn) {
                return None;
            }
            let r = &data.recipes[&rn];
            let mut out = Vec::new();
            for a in r.ingredients.iter().filter(|a| a.kind == "fluid") {
                out.push(fb(Some(a.name.clone()), "in", machine_points(e, &[refinery_in(&a.name).unwrap_or((0, 0))])));
            }
            for a in r.products.iter().filter(|a| a.kind == "fluid") {
                out.push(fb(Some(a.name.clone()), "out", machine_points(e, &[refinery_out(&a.name).unwrap_or((0, 0))])));
            }
            return Some(out);
        }
        TANK => return Some(vec![fb(f, "pipe", machine_points(e, &TANK_POINTS))]),
        _ => {}
    }
    if e.name.starts_with("assembling-machine") {
        let Some(r) = e.recipe.as_ref().and_then(|r| data.recipes.get(r)) else { return Some(vec![]) };
        let mut out = Vec::new();
        if let Some(a) = r.ingredients.iter().find(|a| a.kind == "fluid") {
            out.push(fb(Some(a.name.clone()), "in", machine_points(e, &[ASM_IN])));
        }
        if let Some(a) = r.products.iter().find(|a| a.kind == "fluid") {
            out.push(fb(Some(a.name.clone()), "out", machine_points(e, &[ASM_OUT])));
        }
        return Some(out);
    }
    if e.name == "chemical-plant" {
        let r = e.recipe.as_ref().and_then(|r| data.recipes.get(r))?;
        let ins: Vec<String> = r.ingredients.iter().filter(|a| a.kind == "fluid").map(|a| a.name.clone()).collect();
        let outs: Vec<String> = r.products.iter().filter(|a| a.kind == "fluid").map(|a| a.name.clone()).collect();
        let mut out = Vec::new();
        for (names, offs, kind) in [(&ins, &CHEM_IN, "in"), (&outs, &CHEM_OUT, "out")] {
            if names.len() == 1 {
                out.push(fb(Some(names[0].clone()), kind, machine_points(e, offs)));
            } else {
                for (nm, o) in names.iter().zip(offs.iter()) {
                    out.push(fb(Some(nm.clone()), kind, machine_points(e, &[*o])));
                }
            }
        }
        return Some(out);
    }
    None
}

/// Space Age 增强版流体盒子（其余委托 fluid_boxes）。
pub fn sa_fluid_boxes(e: &Entity, data: &GameData) -> Option<Vec<FBox>> {
    let rn = e.recipe.clone().unwrap_or_default();
    if e.name == "chemical-plant" && (rn == "acid-neutralisation" || rn == "acid-neutralization") && !data.recipes.contains_key(&rn) {
        return Some(vec![fb(Some("sulfuric-acid".into()), "in", machine_points(e, &CHEM_IN)), fb(Some("steam".into()), "out", machine_points(e, &CHEM_OUT))]);
    }
    if is_fluid_entity(&e.name) {
        return fluid_boxes(e, data);
    }
    match e.name.as_str() {
        "big-mining-drill" => {
            return match &e.fluid_in {
                Some(fi) if !fi.is_empty() => Some(vec![fb(Some(fi.clone()), "in", float_points(e, &BIG_DRILL_FLUID))]),
                _ => Some(vec![]),
            }
        }
        "fusion-reactor" => {
            return Some(vec![
                fb(Some("fluoroketone-cold".into()), "in", float_points(e, &FUSION_REACTOR_IN)),
                fb(Some("fusion-plasma".into()), "out", float_points(e, &FUSION_REACTOR_OUT)),
            ])
        }
        "fusion-generator" => {
            return Some(vec![
                fb(Some("fusion-plasma".into()), "in", float_points(e, &FUSION_GEN_IN)),
                fb(Some("fluoroketone-hot".into()), "out", float_points(e, &FUSION_GEN_OUT)),
            ])
        }
        _ => {}
    }
    let tbl: Option<(&[FP], &[FP])> = match e.name.as_str() {
        "foundry" => Some((&FOUNDRY_IN, &FOUNDRY_OUT)),
        "electromagnetic-plant" => Some((&EMP_IN, &EMP_OUT)),
        "biochamber" => Some((&BIO_IN, &BIO_OUT)),
        "cryogenic-plant" => Some((&CRYO_IN, &CRYO_OUT)),
        _ => None,
    };
    if let Some((ins, outs)) = tbl {
        let Some(r) = data.recipes.get(&rn) else { return Some(vec![]) };
        let mut out = Vec::new();
        let fl_ins: Vec<_> = r.ingredients.iter().filter(|a| a.kind == "fluid").collect();
        let in_slots: Vec<FP> = if e.name == "cryogenic-plant" && fl_ins.len() == 2 && ins.len() == 3 {
            vec![ins[0], ins[2]]
        } else {
            ins.to_vec()
        };
        for (i, a) in fl_ins.into_iter().enumerate() {
            if i < in_slots.len() {
                out.push(fb(Some(a.name.clone()), "in", float_points(e, &[in_slots[i]])));
            }
        }
        for (i, a) in r.products.iter().filter(|a| a.kind == "fluid").enumerate() {
            if i < outs.len() {
                out.push(fb(Some(a.name.clone()), "out", float_points(e, &[outs[i]])));
            }
        }
        return Some(out);
    }
    Some(vec![])
}

/// 地下管道配对。
pub fn ptg_pairs(ents: &[Entity]) -> (IndexMap<usize, usize>, Vec<Issue>) {
    let mut at: IndexMap<Tile, usize> = IndexMap::new();
    for (i, e) in ents.iter().enumerate() {
        if e.name == PTG {
            at.insert(e.tile(), i);
        }
    }
    let mut pairs = IndexMap::new();
    let mut issues = Vec::new();
    for (t, &i) in &at {
        let e = &ents[i];
        let u = opposite(e.d);
        let mut found: Option<i64> = None;
        for k in 1..=PTG_REACH {
            let Some(&j) = at.get(&add(*t, u, k)) else { continue };
            let o = &ents[j];
            if o.d != e.d && o.d != u {
                continue;
            }
            found = Some(if o.d == u { j as i64 } else { -1 });
            break;
        }
        match found {
            Some(j) if j >= 0 => {
                pairs.insert(i, j as usize);
            }
            other => issues.push(Issue::new(
                "ptg_unpaired",
                Some(*t),
                format!("地下管道配不上对{}", if other == Some(-1) { "（被挡）" } else { "" }),
            )),
        }
    }
    (pairs, issues)
}

pub fn ptg_spans(ents: &[Entity]) -> Vec<(i64, i64, i64, i64)> {
    let (pairs, _) = ptg_pairs(ents);
    let mut out = Vec::new();
    for (&i, &j) in &pairs {
        if i > j && pairs.get(&j) == Some(&i) {
            continue;
        }
        let (a, b) = (ents[i].tile(), ents[j].tile());
        if a.1 == b.1 {
            out.push((0, a.1, a.0.min(b.0), a.0.max(b.0)));
        } else {
            out.push((1, a.0, a.1.min(b.1), a.1.max(b.1)));
        }
    }
    out
}

#[derive(Debug, Clone, Default)]
pub struct FluidReport {
    pub issues: Vec<Issue>,
    pub networks: Vec<Value>,
}

impl FluidReport {
    pub fn ok(&self) -> bool {
        self.issues.is_empty()
    }
}

pub fn py_str_list(v: &[String]) -> String {
    format!("[{}]", v.iter().map(|s| format!("'{}'", s)).collect::<Vec<_>>().join(", "))
}

fn check_generic(ents: &[Entity], data: &GameData, fed: bool, sa: bool) -> FluidReport {
    let mut rep = FluidReport::default();
    let is_fe = |n: &str| if sa { is_sa_fluid_entity(n) } else { is_fluid_entity(n) };
    let mut occ: HashMap<Tile, usize> = HashMap::new();
    for (i, e) in ents.iter().enumerate() {
        if is_fe(&e.name) {
            for t in e.tiles() {
                occ.entry(t).or_insert(i);
            }
        }
    }
    let mut boxes: IndexMap<usize, Option<Vec<FBox>>> = IndexMap::new();
    for (i, e) in ents.iter().enumerate() {
        if is_fe(&e.name) {
            boxes.insert(i, if sa { sa_fluid_boxes(e, data) } else { fluid_boxes(e, data) });
        }
    }
    let mut parent: HashMap<(usize, usize), (usize, usize)> = HashMap::new();
    fn find(p: &mut HashMap<(usize, usize), (usize, usize)>, mut k: (usize, usize)) -> (usize, usize) {
        p.entry(k).or_insert(k);
        while p[&k] != k {
            let up = p[&p[&k]];
            p.insert(k, up);
            k = up;
        }
        k
    }
    let mut point_at: IndexMap<(Tile, Tile), (usize, usize)> = IndexMap::new();
    for (&i, bs) in &boxes {
        for (bi, b) in bs.iter().flatten().enumerate() {
            find(&mut parent, (i, bi));
            for p in &b.points {
                point_at.insert(*p, (i, bi));
            }
        }
    }
    let pts: Vec<((Tile, Tile), (usize, usize))> = point_at.iter().map(|(k, v)| (*k, *v)).collect();
    for ((own, tgt), key) in pts {
        if let Some(&other) = point_at.get(&(tgt, own)) {
            let a = find(&mut parent, key);
            let b = find(&mut parent, other);
            parent.insert(a, b);
        }
    }
    let (pairs, issues) = ptg_pairs(ents);
    rep.issues.extend(issues);
    for (i, j) in pairs {
        let a = find(&mut parent, (i, 0));
        let b = find(&mut parent, (j, 0));
        parent.insert(a, b);
    }
    for (&i, bs) in &boxes {
        if bs.is_some() {
            continue;
        }
        let e = &ents[i];
        for t in e.tiles() {
            for d in [N, E, S, W] {
                if let Some(&j) = occ.get(&add(t, d, 1)) {
                    if j != i && (ents[j].name == PIPE || ents[j].name == PTG) {
                        rep.issues.push(Issue::new("fluid_unknown_adjacent", Some(ents[j].tile()), format!("管道贴着接口未知的 {}", e.name)));
                    }
                }
            }
        }
    }
    struct Comp {
        fluids: BTreeSet<String>,
        size: i64,
        tiles: Vec<Tile>,
        machines: IndexMap<String, i64>,
        bb: [i64; 4],
    }
    let mut comp: IndexMap<(usize, usize), Comp> = IndexMap::new();
    for (&i, bs) in &boxes {
        for (bi, b) in bs.iter().flatten().enumerate() {
            let r = find(&mut parent, (i, bi));
            let c = comp.entry(r).or_insert_with(|| Comp { fluids: BTreeSet::new(), size: 0, tiles: vec![], machines: IndexMap::new(), bb: [1_000_000_000, 1_000_000_000, -1_000_000_000, -1_000_000_000] });
            for t in ents[i].tiles() {
                c.bb = [c.bb[0].min(t.0), c.bb[1].min(t.1), c.bb[2].max(t.0), c.bb[3].max(t.1)];
            }
            c.size += 1;
            if let Some(f) = b.fluid.as_ref().filter(|f| !f.is_empty()) {
                c.fluids.insert(f.clone());
            }
            if c.tiles.len() < 3 {
                c.tiles.push(ents[i].tile());
            }
            if ents[i].name != PIPE && ents[i].name != PTG {
                *c.machines.entry(ents[i].name.clone()).or_insert(0) += 1;
            }
        }
    }
    for c in comp.values() {
        let fl: Vec<String> = c.fluids.iter().cloned().collect();
        let extent = (c.bb[2] - c.bb[0]).max(c.bb[3] - c.bb[1]) + 1;
        rep.networks.push(json!({"fluids": fl, "size": c.size, "tiles": c.tiles, "machines": c.machines, "extent": extent}));
        if extent > EXTENT_MAX {
            let detail = if sa {
                format!("管网外包框 {} > 300", extent)
            } else {
                format!("一段管网外包框长边 {} 格，超过 {}，机器会拿不到流体（要加泵）", extent, EXTENT_MAX)
            };
            rep.issues.push(Issue::new("fluid_extent", Some((c.bb[0], c.bb[1])), detail));
        }
        if fl.len() > 1 {
            rep.issues.push(Issue::new("fluid_mixed", Some(c.tiles[0]), format!("一张网里混了 {}", py_str_list(&fl))));
        }
    }
    if fed {
        let mut out = Vec::new();
        for (&i, bs) in &boxes {
            for (bi, b) in bs.iter().flatten().enumerate() {
                if b.kind == "in" {
                    let r = find(&mut parent, (i, bi));
                    if comp.get(&r).map(|c| c.size).unwrap_or(0) == 1 {
                        let rec = ents[i].recipe.clone().unwrap_or_else(|| "None".into());
                        let fl = b.fluid.clone().unwrap_or_else(|| "None".into());
                        let detail = if sa { format!("{}({}) 的 {} 输入没接管子", ents[i].name, rec, fl) } else { format!("{}（{}）的 {} 输入没接管子", ents[i].name, rec, fl) };
                        out.push(Issue::new("fluid_unfed", Some(ents[i].tile()), detail));
                    }
                }
            }
        }
        rep.issues.extend(out);
    }
    rep
}

/// 算流体网络：混了两种流体、机器流体输入没接上、贴着不认识接口的流体建筑、地下管道配不上，都报出来。
pub fn check_fluids(ents: &[Entity], data: &GameData, fed: bool) -> FluidReport {
    check_generic(ents, data, fed, false)
}

/// SA 增强版流体网络校验。
pub fn check_sa_fluids(ents: &[Entity], data: &GameData, fed: bool) -> FluidReport {
    check_generic(ents, data, fed, true)
}

const SA_FLUID_MACHINES: [&str; 7] = ["foundry", "electromagnetic-plant", "biochamber", "cryogenic-plant", "big-mining-drill", "fusion-reactor", "fusion-generator"];

/// (同一种流体的管子/泵格, 其他所有流体建筑格)。
pub fn fluid_tiles(ents: &[Entity], fluid: Option<&str>) -> (HashSet<Tile>, HashSet<Tile>) {
    let mut own = HashSet::new();
    let mut foreign = HashSet::new();
    for e in ents {
        if !is_fluid_entity(&e.name) && !SA_FLUID_MACHINES.contains(&e.name.as_str()) {
            continue;
        }
        if (e.name == "electric-mining-drill" || e.name == "big-mining-drill") && e.fluid_in.as_deref().unwrap_or("").is_empty() {
            continue;
        }
        let mut f = role_fluid(e);
        if e.name == "pumpjack" {
            f = Some(f.unwrap_or_else(|| "crude-oil".into()));
        } else if e.name == "offshore-pump" {
            f = Some(f.unwrap_or_else(|| "water".into()));
        }
        if fluid.is_some() && f.as_deref() == fluid {
            own.extend(e.tiles());
        } else {
            foreign.extend(e.tiles());
        }
    }
    (own, foreign)
}

pub fn neighbours(tiles: &HashSet<Tile>) -> HashSet<Tile> {
    let mut out = HashSet::new();
    for t in tiles {
        for d in [N, E, S, W] {
            out.insert(add(*t, d, 1));
        }
    }
    out
}

/// 便于测试的排序工具。
pub fn sorted_tiles(s: &HashSet<Tile>) -> Vec<Tile> {
    let b: BTreeSet<Tile> = s.iter().copied().collect();
    b.into_iter().collect()
}

pub fn _unused(_: BTreeMap<i64, i64>) {}
