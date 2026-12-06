//! 太空平台布局、小行星防线、物料清单、地面补给站模板。

use super::base::{add1, make, Entity, Layout, Port, Tile, E, N, S, W};
use crate::core::utils::{Error, Json, Map, Result};
use crate::rules::gamedata::GameData;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub const STARTER_PACK: &str = "space-platform-starter-pack";
pub const FOUNDATION: &str = "space-platform-foundation";
const COLD_COOLANT: &str = "fluoroketone-cold";
const COLD_COOLANT_BARREL: &str = "fluoroketone-cold-barrel";
const FUSION_CELL: &str = "fusion-power-cell";
pub const HUB_HALF: i64 = 4;
pub const START_HALF: i64 = 5;
pub const ROBOPORT: &str = "roboport";
pub const ROBOT: &str = "logistic-robot";
pub const PROVIDER: &str = "passive-provider-chest";
pub const ROBOPORT_RANGE: i64 = 25;
pub const ROBOPORT_LINK: i64 = 48;
pub const ROBOPORT_KW: f64 = 500.0;

fn platform_size(name: &str) -> Option<(i64, i64)> {
    Some(match name {
        "gun-turret" => (2, 2),
        "rocket-turret" => (3, 3),
        "railgun-turret" => (3, 5),
        "thruster" => (4, 5),
        "cargo-bay" => (4, 4),
        "fusion-reactor" => (6, 6),
        "fusion-generator" => (3, 5),
        "nuclear-reactor" => (5, 5),
        "heat-exchanger" => (3, 2),
        "steam-turbine" => (3, 5),
        "heat-pipe" | "pipe" => (1, 1),
        "chemical-plant" | "solar-panel" | "asteroid-collector" | "electric-furnace" | "assembling-machine-2" | "assembling-machine-3" => (3, 3),
        "accumulator" => (2, 2),
        "crusher" => (2, 3),
        _ => return None,
    })
}

pub const ASTEROID_PRIO_GUN: [&str; 6] = [
    "medium-metallic-asteroid", "medium-carbonic-asteroid", "medium-oxide-asteroid", "small-metallic-asteroid", "small-carbonic-asteroid", "small-oxide-asteroid",
];
pub const ASTEROID_PRIO_ROCKET: [&str; 3] = ["big-metallic-asteroid", "big-carbonic-asteroid", "big-oxide-asteroid"];
pub const ASTEROID_PRIO_RAILGUN: [&str; 7] = [
    "huge-metallic-asteroid", "huge-carbonic-asteroid", "huge-oxide-asteroid", "huge-promethium-asteroid",
    "big-metallic-asteroid", "big-carbonic-asteroid", "big-oxide-asteroid",
];
const DEEP_SPACE_ROCKET_TARGETS: [&str; 6] = [
    "big-metallic-asteroid", "big-carbonic-asteroid", "big-oxide-asteroid",
    "medium-metallic-asteroid", "medium-carbonic-asteroid", "medium-oxide-asteroid",
];
const AQUILO_GUN_TARGETS: [&str; 6] = [
    "small-metallic-asteroid", "small-carbonic-asteroid", "small-oxide-asteroid",
    "medium-metallic-asteroid", "medium-carbonic-asteroid", "medium-oxide-asteroid",
];
const INNER_SPEED_KM_S: i64 = 16;
const AQUILO_SPEED_KM_S: i64 = 16;
const DEEP_SPACE_SPEED_KM_S: i64 = 12;

fn pmake(data: &GameData, name: &str, x: i64, y: i64, d: i64) -> Result<Entity> {
    if let Some((mut w, mut h)) = platform_size(name) {
        if d == E || d == W {
            std::mem::swap(&mut w, &mut h);
        }
        return Ok(Entity::new(name, x, y, w, h, d));
    }
    make(data, name, x, y, d)
}

#[derive(Debug, Clone, Default)]
pub struct PlatformLayout {
    pub name: String,
    pub tiles: Vec<Tile>,
    pub entities: Vec<Entity>,
    pub exports: IndexMap<String, f64>,
    pub turret_priorities: IndexMap<String, Json>,
    pub route_tier: String,
}

impl PlatformLayout {
    pub fn bill(&self) -> BTreeMap<String, i64> {
        let mut out = BTreeMap::new();
        for e in &self.entities {
            *out.entry(e.name.clone()).or_insert(0) += 1;
            if let Some((ammo, count)) = &e.ammo {
                *out.entry(ammo.clone()).or_insert(0) += count;
            }
        }
        let new = self.tiles.iter().filter(|t| !(-START_HALF <= t.0 && t.0 < START_HALF && -START_HALF <= t.1 && t.1 < START_HALF)).count();
        if new > 0 {
            out.insert(FOUNDATION.into(), new as i64);
        }
        if self.entities.iter().any(|e| e.role == "fusion-startup") {
            out.insert(COLD_COOLANT_BARREL.into(), 20);
            out.insert(FUSION_CELL.into(), 24);
            out.insert("repair-pack".into(), 200);
        }
        if self.entities.iter().any(|e| e.name == "nuclear-reactor") {
            out.entry("uranium-fuel-cell".into()).or_insert(20);
        }
        if self.route_tier == "inner" {
            let mags = out.entry("firearm-magazine".into()).or_insert(0);
            if *mags < 2600 {
                *mags = 2600;
            }
            let repairs = out.entry("repair-pack".into()).or_insert(0);
            if *repairs < 100 {
                *repairs = 100;
            }
        }
        if self.route_tier == "aquilo" {
            let rockets = out.entry("rocket".into()).or_insert(0);
            if *rockets < 3000 {
                *rockets = 3000;
            }
            let piercing = out.entry("piercing-rounds-magazine".into()).or_insert(0);
            if *piercing < 2400 {
                *piercing = 2400;
            }
            let repairs = out.entry("repair-pack".into()).or_insert(0);
            if *repairs < 100 {
                *repairs = 100;
            }
        }
        out
    }

    /// Reserve ammo, fuel, and repair packs stocked into the platform hub from its launch planet
    /// via a persistent logistic section. Every target leaves headroom inside `bill()` so the
    /// ground depot covers both turret `insert_plan` and hub reserves cleanly.
    pub fn hub_stores(&self) -> BTreeMap<String, i64> {
        let mut out = BTreeMap::new();
        let bill = self.bill();
        let mut turret_ammo: BTreeMap<&str, i64> = BTreeMap::new();
        for e in &self.entities {
            if let Some((ammo, count)) = &e.ammo {
                *turret_ammo.entry(ammo.as_str()).or_insert(0) += count;
            }
        }
        match self.route_tier.as_str() {
            "inner" => {
                out.insert("firearm-magazine".into(), 2000);
                out.insert("repair-pack".into(), 100);
            }
            "aquilo" => {
                out.insert("uranium-fuel-cell".into(), 20);
                out.insert("repair-pack".into(), 100);
                let rockets = bill
                    .get("rocket")
                    .copied()
                    .unwrap_or(0)
                    .saturating_sub(turret_ammo.get("rocket").copied().unwrap_or(0) + 200)
                    .min(2000);
                if rockets >= 500 {
                    out.insert("rocket".into(), (rockets / 50) * 50);
                }
                let piercing = bill
                    .get("piercing-rounds-magazine")
                    .copied()
                    .unwrap_or(0)
                    .saturating_sub(
                        turret_ammo
                            .get("piercing-rounds-magazine")
                            .copied()
                            .unwrap_or(0)
                            + 100,
                    )
                    .min(2000);
                if piercing >= 500 {
                    out.insert("piercing-rounds-magazine".into(), (piercing / 100) * 100);
                }
            }
            "deep_space" => {
                if self.entities.iter().any(|e| e.role == "fusion-startup") {
                    out.insert(COLD_COOLANT_BARREL.into(), 20);
                    out.insert(FUSION_CELL.into(), 24);
                    out.insert("repair-pack".into(), 200);
                }
            }
            _ => {}
        }
        out
    }

    pub fn ghost_spec(&self) -> Json {
        let ents: Vec<Json> = self
            .entities
            .iter()
            .map(|e| {
                let mut sp = e.to_spec();
                if let Some(tp) = self.turret_priorities.get(&format!("{},{}", e.x, e.y)) {
                    if let Some(t) = tp.get("targets").filter(|v| crate::core::utils::truthy(v)) {
                        sp["pt"] = t.clone();
                    }
                    if tp.get("ignore_unprioritized").map(crate::core::utils::truthy).unwrap_or(false) {
                        sp["iu"] = json!(true);
                    }
                }
                sp
            })
            .collect();
        let mut spec = json!({"tiles":self.tiles,"entities":ents});
        let pump = self.entities.iter().find(|e| e.role == "thruster-throttle");
        let relays: Vec<_> = self.entities.iter().filter(|e| e.role == "throttle-relay").map(Entity::center).collect();
        if let (Some(pump), Some(relay)) = (pump, relays.first()) {
            let speed_limit = match self.route_tier.as_str() {
                "deep_space" => DEEP_SPACE_SPEED_KM_S,
                "aquilo" => AQUILO_SPEED_KM_S,
                "inner" => INNER_SPEED_KM_S,
                _ => 30,
            };
            let mut throttle = json!({
                "pump": pump.center(),
                "relay": relay,
                "relays": relays,
                "limit_km_s": speed_limit,
            });
            if let (Some(transit), Some(gate), Some(clock), Some(modulo)) = (
                self.entities.iter().find(|e| e.role == "throttle-transit"),
                self.entities.iter().find(|e| e.role == "throttle-gate"),
                self.entities.iter().find(|e| e.role == "throttle-clock"),
                self.entities.iter().find(|e| e.role == "throttle-mod"),
            ) {
                let cruise_period = (900 / speed_limit.max(1)).clamp(12, 90);
                throttle["combinators"] = json!({
                    "transit": transit.center(),
                    "gate": gate.center(),
                    "clock": clock.center(),
                    "modulo": modulo.center(),
                    "cruise_period": cruise_period,
                    "dock_period": 300,
                });
            }
            spec["throttle"] = throttle;
        }
        if let Some(reactor) = self.entities.iter().find(|e| e.role == "fusion-startup") {
            let positions = |role: &str| self.entities.iter().filter(|e| e.role == role)
                .map(Entity::center).collect::<Vec<_>>();
            let accumulators = positions("startup-battery");
            let mut fs = json!({
                "reactor": reactor.center(),
                "accumulators": accumulators,
                "fuel_tanks": positions("propellant-buffer"),
            });
            if let Some(cell_ins) = self.entities.iter().find(|e| e.role == "fusion-cell-gate") {
                let ins_c = cell_ins.center();
                if let Some(sensor) = self.entities.iter()
                    .filter(|e| e.role == "startup-battery")
                    .min_by(|a, b| dist(a.center(), ins_c).total_cmp(&dist(b.center(), ins_c)))
                {
                    fs["cell_inserter"] = json!(ins_c);
                    fs["charge_sensor"] = json!(sensor.center());
                    fs["min_charge_pct"] = json!(55);
                }
            }
            spec["fusion_startup"] = fs;
        }
        let mut cfilters: Vec<Json> = Vec::new();
        if let (Some(col), Some(cst), Some(ari)) = (
            self.entities.iter().find(|e| e.role == "west-filter-collector"),
            self.entities.iter().find(|e| e.role == "west-filter-const"),
            self.entities.iter().find(|e| e.role == "west-filter-arith"),
        ) {
            cfilters.push(json!({
                "collector": col.center(),
                "constant": cst.center(),
                "arithmetic": ari.center(),
                "chunks": ["metallic-asteroid-chunk", "oxide-asteroid-chunk", "carbonic-asteroid-chunk"],
                "target": 10,
                "scale": 3,
            }));
        }
        for (col_role, cst_role, chunk) in [
            ("east-bow-filter-collector", "east-bow-filter-const", "carbonic-asteroid-chunk"),
            ("east-south-filter-collector", "east-south-filter-const", "oxide-asteroid-chunk"),
        ] {
            if let (Some(col), Some(cst)) = (
                self.entities.iter().find(|e| e.role == col_role),
                self.entities.iter().find(|e| e.role == cst_role),
            ) {
                cfilters.push(json!({
                    "collector": col.center(),
                    "constant": cst.center(),
                    "chunks": [chunk],
                    "target": 1,
                }));
            }
        }
        if !cfilters.is_empty() {
            spec["collector_filters"] = json!(cfilters);
        }
        if let (Some(fu_gate), Some(ox_gate), Some(coal_gate)) = (
            self.entities.iter().find(|e| e.role == "fuel-balance-gate"),
            self.entities.iter().find(|e| e.role == "oxidizer-balance-gate"),
            self.entities.iter().find(|e| e.role == "coal-water-gate"),
        ) {
            let tanks: Vec<_> = self.entities.iter()
                .filter(|e| e.role == "propellant-buffer")
                .map(Entity::center)
                .collect();
            if tanks.len() == 2 {
                let mut pg = json!({
                    "oxidizer_tank": tanks[0],
                    "fuel_tank": tanks[1],
                    "fuel_inserter": fu_gate.center(),
                    "oxidizer_inserter": ox_gate.center(),
                    "coal_inserter": coal_gate.center(),
                    "coal_min_fuel": 4000,
                });
                if let Some(ovf) = self.entities.iter().find(|e| e.role == "east-basic-oxide-overflow") {
                    pg["calcite_sensor_belt"] = json!([9.5, 34.5]);
                    pg["east_basic_overflow"] = json!(ovf.center());
                    pg["calcite_min_buffered"] = json!(2);
                }
                let fuel_relays: Vec<_> = self.entities.iter()
                    .filter(|e| e.role == "throttle-relay")
                    .map(Entity::center)
                    .collect();
                if let Some(bc_gate) = self.entities.iter().find(|e| e.role == "basic-carbonic-gate") {
                    pg["fuel_relays"] = json!(fuel_relays);
                    pg["basic_carbonic_gate"] = json!(bc_gate.center());
                    pg["basic_carbonic_max_fuel"] = json!(14000);
                }
                if let (Some(r_intake), Some(r_cap), Some(r_const), Some(r_dec)) = (
                    self.entities.iter().find(|e| e.role == "west-repro-intake"),
                    self.entities.iter().find(|e| e.role == "west-repro-cap"),
                    self.entities.iter().find(|e| e.role == "west-repro-const"),
                    self.entities.iter().find(|e| e.role == "west-repro-decider"),
                ) {
                    let r_poles: Vec<_> = self.entities.iter()
                        .filter(|e| e.role == "repro-fuel-relay")
                        .map(Entity::center)
                        .collect();
                    if !r_poles.is_empty() {
                        pg["repro"] = json!({
                            "intake": r_intake.center(),
                            "cap": r_cap.center(),
                            "constant": r_const.center(),
                            "decider": r_dec.center(),
                            "relays": r_poles,
                            "oval_belt": [-6.5, 12.5],
                            "oval_max": 8,
                            "oxide_min_fuel": 15000,
                        });
                    }
                }
                if let (Some(a_const), Some(a_dec), Some(a_pole)) = (
                    self.entities.iter().find(|e| e.role == "gun-ammo-const"),
                    self.entities.iter().find(|e| e.role == "gun-ammo-decider"),
                    self.entities.iter().find(|e| e.role == "gun-ammo-relay"),
                ) {
                    let gun_ins: Vec<_> = self.entities.iter()
                        .filter(|e| e.role == "gun-ammo-switch")
                        .map(Entity::center)
                        .collect();
                    pg["gun_ammo_backup"] = json!({
                        "constant": a_const.center(),
                        "decider": a_dec.center(),
                        "relay": a_pole.center(),
                        "inserters": gun_ins,
                    });
                }
                spec["propellant_gates"] = pg;
            }
        }
        let stores = self.hub_stores();
        if !stores.is_empty() {
            spec["hub_stores"] = json!(stores);
        }
        spec
    }
}

pub fn box_tiles(x0: i64, y0: i64, x1: i64, y1: i64) -> Vec<Tile> {
    let mut v = Vec::new();
    for y in y0..y1 {
        for x in x0..x1 {
            v.push((x, y));
        }
    }
    v
}

pub fn holes(tiles: &HashSet<Tile>) -> HashSet<Tile> {
    if tiles.is_empty() {
        return HashSet::new();
    }
    let x0 = tiles.iter().map(|t| t.0).min().unwrap() - 1;
    let x1 = tiles.iter().map(|t| t.0).max().unwrap() + 1;
    let y0 = tiles.iter().map(|t| t.1).min().unwrap() - 1;
    let y1 = tiles.iter().map(|t| t.1).max().unwrap() + 1;
    let mut seen: HashSet<Tile> = [(x0, y0)].into_iter().collect();
    let mut todo = vec![(x0, y0)];
    while let Some((x, y)) = todo.pop() {
        for n in [(x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)] {
            if x0 <= n.0 && n.0 <= x1 && y0 <= n.1 && n.1 <= y1 && !tiles.contains(&n) && seen.insert(n) {
                todo.push(n);
            }
        }
    }
    let mut out = HashSet::new();
    for x in x0..=x1 {
        for y in y0..=y1 {
            if !tiles.contains(&(x, y)) && !seen.contains(&(x, y)) {
                out.insert((x, y));
            }
        }
    }
    out
}

pub fn overhang(e: &Entity) -> Vec<Tile> {
    if e.name != "asteroid-collector" {
        return vec![];
    }
    match e.d {
        E => (0..e.h).map(|j| (e.x + e.w - 1, e.y + j)).collect(),
        W => (0..e.h).map(|j| (e.x, e.y + j)).collect(),
        N => (0..e.w).map(|i| (e.x + i, e.y)).collect(),
        _ => (0..e.w).map(|i| (e.x + i, e.y + e.h - 1)).collect(),
    }
}

fn finish_tiles(ents: &[Entity], extra: &[Tile]) -> Vec<Tile> {
    let mut tiles: HashSet<Tile> = box_tiles(-START_HALF, -START_HALF, START_HALF, START_HALF).into_iter().collect();
    tiles.extend(extra.iter().copied());
    for e in ents {
        let oh: HashSet<Tile> = overhang(e).into_iter().collect();
        tiles.extend(e.tiles().filter(|t| !oh.contains(t)));
    }
    let h = holes(&tiles);
    tiles.extend(h);
    let mut v: Vec<Tile> = tiles.into_iter().collect();
    v.sort_by_key(|t| (t.1, t.0));
    v
}

pub const INSERTERS: [&str; 5] = ["inserter", "fast-inserter", "burner-inserter", "bulk-inserter", "stack-inserter"];
pub const POWERED: [&str; 16] = [
    "asteroid-collector", "inserter", "fast-inserter", "bulk-inserter", "stack-inserter", "crusher", "assembling-machine-2", "assembling-machine-3", "electric-furnace", "chemical-plant",
    "cryogenic-plant", "railgun-turret", "laser-turret", "tesla-turret", "fusion-reactor", "pump",
];
pub const GENERATORS: [&str; 4] = ["solar-panel", "accumulator", "steam-turbine", "fusion-generator"];

pub fn inserter_ends(e: &Entity) -> (Tile, Tile) {
    let (dx, dy) = super::base::dirv(e.d);
    ((e.x + dx, e.y + dy), (e.x - dx, e.y - dy))
}

fn covers(p: &Entity, e: &Entity, data: &GameData) -> bool {
    let sd = data.poles.get(&p.name).map(|x| x.supply_distance).unwrap_or(3.5);
    let (cx, cy) = p.center();
    (e.x as f64) < cx + sd && ((e.x + e.w) as f64) > cx - sd && (e.y as f64) < cy + sd && ((e.y + e.h) as f64) > cy - sd
}

fn dist(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

fn wire_platform_poles(ents: &[Entity], data: &GameData, tiles: &HashSet<Tile>) -> Result<Vec<Entity>> {
    let pole = "medium-electric-pole";
    let ps = data.poles.get(pole).ok_or_else(|| Error::Key(pole.into()))?;
    let sd = ps.supply_distance.floor() as i64;
    let wire = ps.wire_distance;
    let mut occ: HashSet<Tile> = ents.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
    occ.extend(box_tiles(-HUB_HALF, -HUB_HALF, HUB_HALF, HUB_HALF));
    let mut forb: HashSet<Tile> = HashSet::new();
    for e in ents {
        if e.name == "thruster" {
            for tx in e.x..e.x + e.w {
                for ty in (e.y + e.h)..(e.y + e.h + 20) {
                    forb.insert((tx, ty));
                }
            }
        }
        if INSERTERS.contains(&e.name.as_str()) && e.role == "dump" {
            forb.insert(inserter_ends(e).1);
        }
        if e.name == "railgun-turret" {
            for step in 1..12 {
                let sp = step / 2;
                for tx in (e.x - sp)..(e.x + e.w + sp) {
                    forb.insert((tx, e.y - step));
                }
            }
        }
    }
    let mut poles: Vec<Entity> = ents.iter().filter(|e| data.poles.contains_key(&e.name)).cloned().collect();
    let need: Vec<&Entity> = ents
        .iter()
        .filter(|e| !data.poles.contains_key(&e.name) && (data.is_electric(&e.name) || POWERED.contains(&e.name.as_str()) || GENERATORS.contains(&e.name.as_str())))
        .collect();
    let mut uncovered: Vec<Entity> = need.into_iter().filter(|e| !poles.iter().any(|p| covers(p, e, data))).cloned().collect();
    let can_put = |px: i64, py: i64, occ: &HashSet<Tile>| tiles.contains(&(px, py)) && !occ.contains(&(px, py)) && !forb.contains(&(px, py));
    let mut added = Vec::new();
    while !uncovered.is_empty() {
        let e0 = uncovered[0].clone();
        let cx = crate::core::utils::py_round0(e0.x as f64 + e0.w as f64 / 2.0);
        let cy = crate::core::utils::py_round0(e0.y as f64 + e0.h as f64 / 2.0);
        let mut best: Option<(i64, f64, i64, i64)> = None;
        for dy in -sd..=sd {
            for dx in -sd..=sd {
                let (px, py) = (cx + dx, cy + dy);
                if !can_put(px, py, &occ) {
                    continue;
                }
                let pe = make(data, pole, px, py, N)?.role("power");
                if !covers(&pe, &e0, data) {
                    continue;
                }
                let cov = uncovered.iter().filter(|u| covers(&pe, u, data)).count() as i64;
                let dn = poles.iter().map(|p| dist(pe.center(), p.center())).fold(f64::INFINITY, f64::min);
                let dn = if dn.is_infinite() { 0.0 } else { dn };
                let sc = (-cov, dn, px, py);
                if best.map(|b| sc.partial_cmp(&b) == Some(std::cmp::Ordering::Less)).unwrap_or(true) {
                    best = Some(sc);
                }
            }
        }
        let Some((_, _, px, py)) = best else {
            uncovered.remove(0);
            continue;
        };
        let pe = make(data, pole, px, py, N)?.role("power");
        occ.insert((px, py));
        uncovered.retain(|u| !covers(&pe, u, data));
        poles.push(pe.clone());
        added.push(pe);
    }
    let components = |poles: &[Entity]| -> Vec<Vec<usize>> {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut comps = Vec::new();
        for i in 0..poles.len() {
            if seen.contains(&i) {
                continue;
            }
            let mut comp = Vec::new();
            let mut st = vec![i];
            seen.insert(i);
            while let Some(u) = st.pop() {
                comp.push(u);
                for v in 0..poles.len() {
                    if !seen.contains(&v) && dist(poles[u].center(), poles[v].center()) <= wire - 1e-6 {
                        seen.insert(v);
                        st.push(v);
                    }
                }
            }
            comps.push(comp);
        }
        comps
    };
    let mut tl: Vec<Tile> = tiles.iter().copied().collect();
    tl.sort();
    for _ in 0..30 {
        let comps = components(&poles);
        if comps.len() <= 1 {
            break;
        }
        let a = &comps[0];
        let rest: Vec<usize> = comps[1..].iter().flatten().copied().collect();
        let mut pr: Option<(usize, usize, f64)> = None;
        for &u in a {
            for &v in &rest {
                let d = dist(poles[u].center(), poles[v].center());
                if pr.map(|p| d < p.2).unwrap_or(true) {
                    pr = Some((u, v, d));
                }
            }
        }
        let (ia, ib, _) = pr.unwrap();
        let (pa, pb) = (poles[ia].clone(), poles[ib].clone());
        let (mx, my) = ((pa.x + pb.x) as f64 / 2.0, (pa.y + pb.y) as f64 / 2.0);
        let mut bb: Option<(f64, i64, i64)> = None;
        for t in &tl {
            if !can_put(t.0, t.1, &occ) {
                continue;
            }
            let c0 = (t.0 as f64 + 0.5, t.1 as f64 + 0.5);
            if dist(pa.center(), c0) <= wire - 0.2 && dist(c0, pb.center()) < dist(pa.center(), pb.center()) - 0.5 {
                let sc = (dist(c0, pb.center()) + 0.2 * (t.0 as f64 - mx).hypot(t.1 as f64 - my), t.0, t.1);
                if bb.map(|b| sc.partial_cmp(&b) == Some(std::cmp::Ordering::Less)).unwrap_or(true) {
                    bb = Some(sc);
                }
            }
        }
        let Some((_, bx, by)) = bb else { break };
        let pe = make(data, pole, bx, by, N)?.role("power");
        occ.insert((bx, by));
        poles.push(pe.clone());
        added.push(pe);
    }
    Ok(added)
}

/// 平台实体构建器：减少逐行 push 的样板代码。
struct B<'a> {
    d: &'a GameData,
    v: Vec<Entity>,
    prios: IndexMap<String, Json>,
}

impl<'a> B<'a> {
    fn p(&mut self, n: &str, x: i64, y: i64, d: i64) -> Result<&mut Entity> {
        self.v.push(pmake(self.d, n, x, y, d)?);
        Ok(self.v.last_mut().unwrap())
    }
    fn pr(&mut self, n: &str, x: i64, y: i64, d: i64, role: &str) -> Result<()> {
        self.p(n, x, y, d)?.role = role.into();
        Ok(())
    }
    fn f(&mut self, n: &str, x: i64, y: i64, d: i64, filter: &str) -> Result<()> {
        self.p(n, x, y, d)?.filter = Some(filter.into());
        Ok(())
    }
    fn eject_chunk(&mut self, arm: Tile, outward: i64, chunk: &str) -> Result<()> {
        let (belt_x, belt_y) = add1(arm, outward);
        let (edge_x, edge_y) = add1((belt_x, belt_y), outward);
        let pickup = (outward + 8) % 16;
        self.f("inserter", arm.0, arm.1, pickup, chunk)?;
        self.p("transport-belt", belt_x, belt_y, outward)?;
        self.f("inserter", edge_x, edge_y, pickup, chunk)?;
        self.v.last_mut().unwrap().role = "dump".into();
        Ok(())
    }
    fn r(&mut self, n: &str, x: i64, y: i64, d: i64, recipe: &str) -> Result<()> {
        self.p(n, x, y, d)?.recipe = Some(recipe.into());
        Ok(())
    }
    fn turret(&mut self, n: &str, x: i64, y: i64, ammo: &str, cnt: i64, prio: &[&str], ignore: bool) -> Result<()> {
        let e = self.p(n, x, y, N)?;
        e.ammo = Some((ammo.into(), cnt));
        e.role = "defense".into();
        self.prios.insert(format!("{},{}", x, y), json!({"targets": prio, "ignore_unprioritized": ignore}));
        Ok(())
    }
    fn pipes(&mut self, pts: impl IntoIterator<Item = (i64, i64)>, fluid: &str) -> Result<()> {
        for (x, y) in pts {
            self.pr("pipe", x, y, N, &format!("fluid:{}", fluid))?;
        }
        Ok(())
    }
    fn ptg(&mut self, x: i64, y: i64, d: i64, fluid: &str) -> Result<()> {
        self.pr("pipe-to-ground", x, y, d, &format!("fluid:{}", fluid))
    }
}

fn hx(x0: i64, x1: i64, y: i64) -> Vec<(i64, i64)> {
    (x0..x1).map(|x| (x, y)).collect()
}
fn vy(x: i64, y0: i64, y1: i64) -> Vec<(i64, i64)> {
    (y0..y1).map(|y| (x, y)).collect()
}

pub fn basic_platform(data: &GameData) -> Result<PlatformLayout> {
    let mut ents = Vec::new();
    for y in [-3, 0] {
        ents.push(make(data, "asteroid-collector", 5, y, E)?);
        ents.push(make(data, "asteroid-collector", -8, y, W)?);
        ents.push(make(data, "inserter", HUB_HALF, y + 1, E)?);
        ents.push(make(data, "inserter", -HUB_HALF - 1, y + 1, W)?);
    }
    for x in [-5, -2, 1] {
        ents.push(make(data, "solar-panel", x, -8, N)?);
    }
    for (x, y) in [(HUB_HALF, -START_HALF), (HUB_HALF, HUB_HALF), (-START_HALF, -START_HALF), (-START_HALF, HUB_HALF)] {
        ents.push(make(data, "medium-electric-pole", x, y, N)?);
    }
    Ok(PlatformLayout { name: "basic".into(), tiles: finish_tiles(&ents, &[]), entities: ents, route_tier: "orbit".into(), ..Default::default() })
}

pub const SCIENCE_RATE: f64 = 0.25;

pub fn science_platform(data: &GameData) -> Result<PlatformLayout> {
    let mut ents = Vec::new();
    for x0 in [-8, -4, 0, 4] {
        ents.push(make(data, "asteroid-collector", x0, -18, N)?);
        ents.push(make(data, "inserter", x0 + 1, -15, N)?);
    }
    for x in -8..7 {
        ents.push(make(data, "transport-belt", x, -14, E)?);
    }
    ents.push(make(data, "inserter", 7, -14, W)?.role("dump"));
    for (a, recipe, chunk) in [(-5, "metallic-asteroid-crushing", "metallic-asteroid-chunk"), (-2, "carbonic-asteroid-crushing", "carbonic-asteroid-chunk"), (1, "oxide-asteroid-crushing", "oxide-asteroid-chunk")] {
        let mut input = make(data, "inserter", a, -13, N)?;
        input.filter = Some(chunk.into());
        ents.push(input);
        let mut discard = make(data, "inserter", a + 1, -13, S)?;
        discard.filter = Some(chunk.into());
        ents.push(discard);
        let mut c = make(data, "crusher", a, -12, N)?;
        c.recipe = Some(recipe.into());
        ents.push(c);
    }
    for x in [-4, -1, 1] {
        ents.push(make(data, "inserter", x, -9, N)?);
    }
    ents.push(make(data, "electric-furnace", -5, -8, N)?);
    let mut am = make(data, "assembling-machine-2", -1, -8, N)?;
    am.recipe = Some("space-science-pack".into());
    ents.push(am);
    ents.push(make(data, "inserter", -2, -7, W)?);
    ents.push(make(data, "inserter", 0, -5, N)?);
    for x in [-6, -3, 0, 3] {
        for y in [5, 8, 12, 15] {
            ents.push(make(data, "solar-panel", x, y, N)?);
        }
    }
    for (x, y) in [(-6, -13), (0, -13), (4, -13), (-2, -9), (3, -5), (4, 0), (-4, 4), (3, 4), (-4, 11), (3, 11), (-4, 18), (3, 18)] {
        ents.push(make(data, "medium-electric-pole", x, y, N)?);
    }
    let mut ex = IndexMap::new();
    ex.insert("space-science-pack".to_string(), SCIENCE_RATE);
    Ok(PlatformLayout { name: "science".into(), tiles: finish_tiles(&ents, &[]), entities: ents, exports: ex, route_tier: "orbit".into(), ..Default::default() })
}

fn finish(b: B, data: &GameData, hull: Vec<Tile>, name: &str, tier: &str) -> Result<PlatformLayout> {
    let mut ents = b.v;
    let tiles = finish_tiles(&ents, &hull);
    let ts: HashSet<Tile> = tiles.iter().copied().collect();
    let extra = wire_platform_poles(&ents, data, &ts)?;
    ents.extend(extra);
    Ok(PlatformLayout { name: name.into(), tiles, entities: ents, exports: IndexMap::new(), turret_priorities: b.prios, route_tier: tier.into() })
}

pub fn inner_freighter_platform(data: &GameData) -> Result<PlatformLayout> {
    let mut b = B { d: data, v: vec![], prios: IndexMap::new() };
    for x in -13..=10 {
        b.p("stone-wall", x, -18, N)?;
    }
    for (tx, ix) in [(-10, -9), (-6, -5), (-2, -1), (2, 3), (6, 7), (9, 10)] {
        b.turret("gun-turret", tx, -17, "firearm-magazine", 100, &ASTEROID_PRIO_GUN, false)?;
        b.pr("fast-inserter", ix, -15, S, "ammo_feed")?;
    }
    for x in -9..=0 {
        b.pr("transport-belt", x, -14, W, "ammo_belt")?;
    }
    for x in 1..=10 {
        b.pr("transport-belt", x, -14, E, "ammo_belt")?;
    }
    b.f("fast-inserter", 0, -5, S, "firearm-magazine")?;
    b.pr("transport-belt", 0, -6, E, "ammo_belt")?;
    b.f("fast-inserter", 1, -5, S, "firearm-magazine")?;
    b.pr("transport-belt", 1, -6, N, "ammo_belt")?;
    b.p("underground-belt", 1, -7, N)?.ug = Some("input".into());
    b.p("underground-belt", 1, -11, N)?.ug = Some("output".into());
    b.pr("transport-belt", 1, -12, N, "ammo_belt")?;
    b.pr("splitter", 0, -13, N, "ammo_belt")?;
    b.f("asteroid-collector", -14, -13, W, "metallic-asteroid-chunk")?;
    b.f("inserter", -11, -11, W, "metallic-asteroid-chunk")?;
    b.r("crusher", -10, -12, N, "metallic-asteroid-crushing")?;
    b.eject_chunk((-11, -10), W, "metallic-asteroid-chunk")?;
    b.f("inserter", -8, -11, W, "iron-ore")?;
    b.p("electric-furnace", -7, -12, N)?;
    b.p("inserter", -4, -11, W)?;
    b.r("assembling-machine-2", -3, -12, N, "firearm-magazine")?;
    b.f("inserter", 0, -12, W, "firearm-magazine")?;
    b.f("asteroid-collector", 9, -13, E, "carbonic-asteroid-chunk")?;
    b.f("inserter", 8, -11, E, "carbonic-asteroid-chunk")?;
    b.r("crusher", 6, -12, N, "carbonic-asteroid-crushing")?;
    b.eject_chunk((8, -10), E, "carbonic-asteroid-chunk")?;
    b.f("inserter", 5, -11, E, "carbon")?;
    b.r("chemical-plant", 2, -12, S, "thruster-fuel")?;
    b.f("asteroid-collector", 9, -7, E, "oxide-asteroid-chunk")?;
    b.f("inserter", 8, -7, E, "oxide-asteroid-chunk")?;
    b.r("crusher", 6, -8, N, "oxide-asteroid-crushing")?;
    b.eject_chunk((8, -8), E, "oxide-asteroid-chunk")?;
    b.f("inserter", 5, -7, E, "ice")?;
    b.r("chemical-plant", 2, -8, S, "ice-melting")?;
    b.f("inserter", -9, -9, N, "iron-ore")?;
    b.r("chemical-plant", -10, -8, E, "thruster-oxidizer")?;
    b.pipes(hx(-7, 5, -9), "water")?;
    b.pipes([(-7, -8)], "water")?;
    let tf = "thruster-fuel";
    b.pipes(hx(4, 9, -13), tf)?;
    b.ptg(8, -12, N, tf)?;
    b.ptg(8, -6, S, tf)?;
    b.pipes([(8, -5), (8, -4)], tf)?;
    b.pipes(vy(9, -4, 13), tf)?;
    b.pipes([(5, 12), (8, 12)], tf)?;
    b.pr("pump", 6, 12, W, "thruster-throttle")?;
    b.pipes([(0, 10)], tf)?;
    b.pipes(hx(-6, 1, 9), tf)?;
    b.pipes([(-6, 10)], tf)?;
    let to = "thruster-oxidizer";
    b.pipes(vy(-11, -8, 13), to)?;
    b.pipes(hx(-10, -5, 12), to)?;
    b.pipes([(-7, 13)], to)?;
    b.ptg(-6, 13, W, to)?;
    b.ptg(-1, 13, E, to)?;
    b.pipes([(0, 13), (0, 12)], to)?;
    b.p("cargo-bay", 4, -4, N)?;
    for x in [-10, -7, 4] {
        b.p("solar-panel", x, 0, N)?;
    }
    for x in [-9, -6, -3, 0, 3, 6] {
        b.p("solar-panel", x, 4, N)?;
    }
    b.p("solar-panel", -9, 7, N)?;
    b.p("accumulator", -3, 7, N)?;
    b.p("accumulator", 0, 7, N)?;
    b.pr("medium-electric-pole", 4, 7, N, "throttle-relay")?;
    // Pure-vanilla 4-combinator dual-rate PWM thruster throttle (zero disabled_by_script), same
    // circuit as the deep-space hull. A bare speed<limit pump lets the thruster buffers overshoot to
    // ~60 km/s on the Vulcanus leg; pulsing the pump keeps those buffers shallow.
    b.pr("decider-combinator", 5, 7, N, "throttle-transit")?;
    b.pr("decider-combinator", 6, 7, N, "throttle-clock")?;
    b.pr("arithmetic-combinator", 7, 7, N, "throttle-mod")?;
    b.pr("decider-combinator", 8, 7, N, "throttle-gate")?;
    b.p("thruster", -5, 10, N)?;
    b.p("thruster", 1, 10, N)?;
    let mut hull = box_tiles(-13, -18, 11, 10);
    hull.extend(box_tiles(-11, 10, 10, 15));
    finish(b, data, hull, "inner_freighter", "inner")
}

pub fn aquilo_cruiser_platform(data: &GameData) -> Result<PlatformLayout> {
    let mut b = B { d: data, v: vec![], prios: IndexMap::new() };
    // Full-beam bow armor + layered cross-firing defense: 6 front gun turrets (small first,
    // medium fallback, ignore big) shield the full -15..+16 beam inside rocket min_range;
    // 5 rear rocket turrets cover big+medium with cross-beam coverage over both side wings.
    for x in -15..=16 {
        b.p("stone-wall", x, -21, N)?;
    }
    for y in -7..=12 {
        b.p("stone-wall", -15, y, N)?;
    }
    for y in -1..=12 {
        b.p("stone-wall", 16, y, N)?;
    }
    for (tx, ix) in [(-14, -13), (-9, -8), (-4, -3), (2, 3), (7, 8), (12, 13)] {
        b.turret("gun-turret", tx, -20, "piercing-rounds-magazine", 50, &AQUILO_GUN_TARGETS, true)?;
        b.pr("fast-inserter", ix, -18, S, "ammo_feed")?;
    }
    for x in -13..-2 {
        b.pr("transport-belt", x, -17, W, "ammo_belt")?;
    }
    for x in 2..14 {
        b.pr("transport-belt", x, -17, E, "ammo_belt")?;
    }
    for col in [-3, 2] {
        b.f("fast-inserter", col, -5, S, "piercing-rounds-magazine")?;
        for y in ((-9)..=-6).rev() {
            b.pr("transport-belt", col, y, N, "ammo_belt")?;
        }
        b.p("underground-belt", col, -10, N)?.ug = Some("input".into());
        b.p("underground-belt", col, -12, N)?.ug = Some("output".into());
        for y in ((-16)..=-13).rev() {
            b.pr("transport-belt", col, y, N, "ammo_belt")?;
        }
    }
    for (rx, ix) in [(-11, -10), (-7, -6), (-2, -1), (4, 5), (8, 9)] {
        b.turret("rocket-turret", rx, -15, "rocket", 50, &DEEP_SPACE_ROCKET_TARGETS, true)?;
        b.pr("fast-inserter", ix, -12, S, "ammo_feed")?;
    }
    for x in -10..0 {
        b.pr("transport-belt", x, -11, W, "rocket_belt")?;
    }
    for x in 0..10 {
        b.pr("transport-belt", x, -11, E, "rocket_belt")?;
    }
    for col in [0, -1] {
        b.f("fast-inserter", col, -5, S, "rocket")?;
        for y in ((-10)..=-6).rev() {
            b.pr("transport-belt", col, y, N, "rocket_belt")?;
        }
    }
    b.f("asteroid-collector", 15, -11, E, "carbonic-asteroid-chunk")?;
    b.f("inserter", 14, -9, E, "carbonic-asteroid-chunk")?;
    b.r("crusher", 12, -10, N, "carbonic-asteroid-crushing")?;
    b.eject_chunk((14, -8), E, "carbonic-asteroid-chunk")?;
    b.f("inserter", 11, -9, E, "carbon")?;
    b.r("chemical-plant", 8, -10, S, "thruster-fuel")?;
    b.f("asteroid-collector", 15, -5, E, "oxide-asteroid-chunk")?;
    b.f("inserter", 14, -5, E, "oxide-asteroid-chunk")?;
    b.r("crusher", 12, -6, N, "oxide-asteroid-crushing")?;
    b.eject_chunk((14, -6), E, "oxide-asteroid-chunk")?;
    b.f("inserter", 11, -5, E, "ice")?;
    b.r("chemical-plant", 8, -6, S, "ice-melting")?;
    b.f("asteroid-collector", -16, -11, W, "metallic-asteroid-chunk")?;
    b.f("inserter", -13, -9, W, "metallic-asteroid-chunk")?;
    b.r("crusher", -12, -10, N, "metallic-asteroid-crushing")?;
    b.eject_chunk((-13, -8), W, "metallic-asteroid-chunk")?;
    b.f("inserter", -11, -7, N, "iron-ore")?;
    b.r("chemical-plant", -11, -6, E, "thruster-oxidizer")?;
    b.p("cargo-bay", -8, -4, N)?;
    b.p("cargo-bay", 4, -4, N)?;
    b.p("solar-panel", -7, 0, N)?;
    b.p("solar-panel", 4, 0, N)?;
    b.p("nuclear-reactor", -2, 5, N)?;
    b.f("inserter", 0, 4, N, "uranium-fuel-cell")?;
    b.p("heat-pipe", -3, 7, N)?;
    b.p("heat-exchanger", -5, 6, W)?;
    b.p("steam-turbine", -10, 6, W)?;
    b.p("heat-pipe", 3, 7, N)?;
    b.p("heat-exchanger", 4, 6, E)?;
    b.p("steam-turbine", 6, 6, E)?;
    b.pipes(hx(4, 11, -7), "water")?;
    b.ptg(3, -7, E, "water")?;
    b.ptg(-4, -7, W, "water")?;
    b.pipes(hx(-8, -4, -7), "water")?;
    b.pipes([(-8, -6)], "water")?;
    b.ptg(-8, -5, N, "water")?;
    b.ptg(-8, 0, S, "water")?;
    b.pipes(vy(-8, 1, 6), "water")?;
    b.pipes(hx(-7, -3, 5), "water")?;
    b.pipes([(-4, 9)], "water")?;
    b.pipes(hx(-4, 5, 10), "water")?;
    b.pipes([(4, 9)], "water")?;
    let tf = "thruster-fuel";
    b.pipes(hx(10, 15, -11), tf)?;
    b.ptg(14, -10, N, tf)?;
    b.ptg(14, -4, S, tf)?;
    // Thruster-fuel throttle: the pump splits the x=14 riser and is pulsed by the same pure-vanilla
    // 4-combinator PWM as the other hulls (zero disabled_by_script; was unthrottled -> 65 km/s).
    b.pipes(vy(14, -3, 2), tf)?;
    b.pr("pump", 14, 2, S, "thruster-throttle")?;
    b.pipes(vy(14, 4, 16), tf)?;
    b.pr("medium-electric-pole", 8, 0, N, "throttle-relay")?;
    b.pr("decider-combinator", 8, 2, N, "throttle-transit")?;
    b.pr("decider-combinator", 9, 2, N, "throttle-clock")?;
    b.pr("arithmetic-combinator", 10, 2, N, "throttle-mod")?;
    b.pr("decider-combinator", 11, 2, N, "throttle-gate")?;
    b.pipes(hx(5, 14, 15), tf)?;
    b.pipes([(0, 13)], tf)?;
    b.pipes(hx(-6, 1, 12), tf)?;
    b.pipes([(-6, 13)], tf)?;
    let to = "thruster-oxidizer";
    b.pipes(vy(-12, -6, 16), to)?;
    b.pipes(hx(-11, -5, 15), to)?;
    b.pipes([(-7, 16)], to)?;
    b.ptg(-6, 16, W, to)?;
    b.ptg(-1, 16, E, to)?;
    b.pipes([(0, 16), (0, 15)], to)?;
    b.p("thruster", -5, 13, N)?;
    b.p("thruster", 1, 13, N)?;
    let mut hull = box_tiles(-15, -21, 17, -10);
    hull.extend(box_tiles(-15, -10, 17, 13));
    hull.extend(box_tiles(-12, 13, 15, 18));
    finish(b, data, hull, "aquilo_cruiser", "aquilo")
}

pub fn shattered_dreadnought_platform(data: &GameData) -> Result<PlatformLayout> {
    let mut b = B { d: data, v: vec![], prios: IndexMap::new() };
    // 1. Forward bow weapons (narrow 27-tile armored hull: x = -13..13, zero exposed wings).
    // Railguns spaced to leave two clean bow collector pockets at (-6, -25) and (3, -25), both strictly outside ±36° firing cones.
    for (rx, ix) in [(-10, -9), (-1, 0), (7, 8)] {
        b.turret("railgun-turret", rx, -25, "railgun-ammo", 10, &ASTEROID_PRIO_RAILGUN, true)?;
        b.pr("inserter", ix, -20, S, "ammo_feed")?;
    }
    for x in -9..0 {
        b.pr("transport-belt", x, -19, W, "railgun_belt")?;
    }
    for x in 0..9 {
        b.pr("transport-belt", x, -19, E, "railgun_belt")?;
    }
    for col in [0, -1] {
        b.f("inserter", col, -5, S, "railgun-ammo")?;
        for y in ((-18)..=-6).rev() {
            b.pr("transport-belt", col, y, N, "railgun_belt")?;
        }
    }
    // 2 forward gun turrets shifted ahead to (-9, -16) & (7, -16): reach y=-33 (8 full tiles ahead of bow!) to shred small/medium asteroids with zero bow chipping.
    b.turret("gun-turret", -9, -16, "uranium-rounds-magazine", 50, &ASTEROID_PRIO_GUN, false)?;
    b.pr("inserter", -8, -14, S, "ammo_feed")?;
    for x in -8..=-3 {
        b.pr("transport-belt", x, -13, W, "ammo_belt")?;
    }
    b.turret("gun-turret", 7, -16, "uranium-rounds-magazine", 50, &ASTEROID_PRIO_GUN, false)?;
    b.pr("inserter", 7, -14, S, "ammo_feed")?;
    for x in 2..=7 {
        b.pr("transport-belt", x, -13, E, "ammo_belt")?;
    }
    for col in [-3, 2] {
        let ins = b.p("inserter", col, -5, S)?;
        ins.filter = Some("uranium-rounds-magazine".into());
        ins.role = "gun-ammo-switch".into();
        for y in ((-12)..=-6).rev() {
            b.pr("transport-belt", col, y, N, "ammo_belt")?;
        }
    }
    // 2 forward rocket turrets shifted aft to (-9, -10) & (5, -10): max range y=-44.5 (18 tiles behind railguns so railguns one-shot huge/big first!) and min_range y=-23.5 (zero bow deadzone!).
    b.turret("rocket-turret", -9, -10, "rocket", 50, &DEEP_SPACE_ROCKET_TARGETS, true)?;
    b.pr("inserter", -7, -11, N, "ammo_feed")?;
    b.f("inserter", -2, -5, S, "rocket")?;
    for y in ((-10)..=-6).rev() {
        b.pr("transport-belt", -2, y, N, "rocket_belt")?;
    }
    b.pr("fast-inserter", -2, -11, S, "rocket_belt")?;
    b.p("underground-belt", -2, -12, W)?.ug = Some("input".into());
    b.p("underground-belt", -6, -12, W)?.ug = Some("output".into());
    b.pr("transport-belt", -7, -12, W, "rocket_belt")?;
    b.turret("rocket-turret", 5, -10, "rocket", 50, &DEEP_SPACE_ROCKET_TARGETS, true)?;
    b.pr("inserter", 6, -11, N, "ammo_feed")?;
    b.f("inserter", 3, -5, S, "rocket")?;
    for y in ((-11)..=-6).rev() {
        b.pr("transport-belt", 3, y, N, "rocket_belt")?;
    }
    for x in 3..=6 {
        b.pr("transport-belt", x, -12, E, "rocket_belt")?;
    }
    // 10 bow-flank solar panels tucked inside armored hull behind the railgun line (East x=12 stays clear for bow carbonic belt).
    for y in [-21, -18, -15, -12, -9] {
        b.p("solar-panel", -13, y, N)?;
    }
    b.p("solar-panel", 10, -21, N)?;
    for y in [-18, -15, -12, -9] {
        b.p("solar-panel", 9, y, N)?;
    }
    // 2. Hub + 7 orthogonally connected cargo bays (59 + 140 = 199 inventory slots).
    for (x, y) in [(-8, -4), (-8, 0), (-12, -4), (-12, 0), (4, -4), (8, -4), (8, 0)] {
        b.p("cargo-bay", x, y, N)?;
    }
    // Backup firearm-magazine circuit: keeps gun turrets firing uranium first, auto-switching to backup firearm-magazine when uranium == 0.
    b.pr("constant-combinator", -3, 4, N, "gun-ammo-const")?;
    b.pr("decider-combinator", -2, 4, E, "gun-ammo-decider")?;
    b.pr("medium-electric-pole", 4, 0, N, "gun-ammo-relay")?;
    // 3. Proven fusion cold-start core (unchanged geometry: x = -9..8, y = 0..17).
    b.pr("fusion-reactor", -3, 5, E, "fusion-startup")?;
    {
        let ins = b.p("inserter", 0, 4, N)?;
        ins.filter = Some(FUSION_CELL.into());
        ins.role = "fusion-cell-gate".into();
    }
    b.p("fusion-generator", -8, 6, W)?;
    b.p("fusion-generator", 3, 6, E)?;
    b.r("cryogenic-plant", -3, 12, N, "fluoroketone-cooling")?;
    b.pipes(hx(-3, 4, 11), COLD_COOLANT)?;
    b.r("assembling-machine-2", 5, 0, N, "empty-fluoroketone-cold-barrel")?;
    b.f("inserter", 4, 1, W, COLD_COOLANT_BARREL)?;
    b.f("inserter", 4, 2, E, "barrel")?;
    b.pipes(hx(4, 7, 3), COLD_COOLANT)?;
    b.pipes([(4, 4), (4, 11)], COLD_COOLANT)?;
    b.ptg(4, 5, N, COLD_COOLANT)?;
    b.ptg(4, 10, S, COLD_COOLANT)?;
    for y in 6..18 {
        b.pipes([(-9, y), (8, y)], "fluoroketone-hot")?;
    }
    b.pipes(hx(-8, 8, 17), "fluoroketone-hot")?;
    // 12 forward/mid startup accumulators (West outer x=-13..-12 armors internal x=-11 highway; remaining 36 sit inline in stern).
    for y in [5, 7, 9, 11, 13, 15] {
        b.pr("accumulator", -13, y, N, "startup-battery")?;
    }
    for (x, y) in [(9, 4), (9, 6), (6, 4), (6, 37), (8, 37), (10, 37)] {
        b.pr("accumulator", x, y, N, "startup-battery")?;
    }
    // 4. Midship/aft weapons & south ammo feeds from hub.
    b.f("inserter", 3, 4, N, "rocket")?;
    b.p("underground-belt", 3, 5, S)?.ug = Some("input".into());
    b.p("underground-belt", 3, 9, S)?.ug = Some("output".into());
    b.p("underground-belt", 3, 10, S)?.ug = Some("input".into());
    b.p("underground-belt", 3, 12, S)?.ug = Some("output".into());
    b.pr("transport-belt", 3, 13, S, "rocket_belt")?;
    b.p("underground-belt", 3, 14, S)?.ug = Some("input".into());
    b.p("underground-belt", 3, 18, S)?.ug = Some("output".into());
    b.pr("transport-belt", 3, 19, S, "rocket_belt")?;
    b.pr("inserter", 2, 19, E, "ammo_feed")?;
    b.turret("rocket-turret", -1, 18, "rocket", 50, &DEEP_SPACE_ROCKET_TARGETS, true)?;

    {
        let ins = b.p("inserter", -4, 4, N)?;
        ins.filter = Some("uranium-rounds-magazine".into());
        ins.role = "gun-ammo-switch".into();
    }
    b.p("underground-belt", -4, 5, S)?.ug = Some("input".into());
    b.p("underground-belt", -4, 9, S)?.ug = Some("output".into());
    for y in 10..16 {
        b.pr("transport-belt", -4, y, S, "ammo_belt")?;
    }
    b.p("underground-belt", -4, 16, S)?.ug = Some("input".into());
    b.p("underground-belt", -4, 18, S)?.ug = Some("output".into());
    for y in [19, 20] {
        b.pr("transport-belt", -4, y, S, "ammo_belt")?;
    }
    for x in [-4, -5, -6] {
        b.pr("transport-belt", x, 21, W, "ammo_belt")?;
    }
    b.pr("transport-belt", -7, 21, S, "ammo_belt")?;
    for x in -7..6 {
        b.pr("transport-belt", x, 22, E, "ammo_belt")?;
    }
    b.pr("inserter", -6, 23, N, "ammo_feed")?;
    b.pr("inserter", 5, 23, N, "ammo_feed")?;
    b.turret("gun-turret", -7, 24, "uranium-rounds-magazine", 50, &ASTEROID_PRIO_GUN, false)?;
    b.turret("gun-turret", 5, 24, "uranium-rounds-magazine", 50, &ASTEROID_PRIO_GUN, false)?;

    // 5. Asteroid collectors & crushers (3 circuit-filtered collectors + 3 dumpers, dual bow sweep covering x=-12..+12 for ALL 3 chunk types!).
    // Collector #1 (Bow-West): metallic <= 10 + oxide <= 10 + carbonic <= 10 via native 2-combinator anti-clog circuit -> West highway + East carbonic bridge.
    b.pr("constant-combinator", -7, -25, N, "west-filter-const")?;
    b.pr("arithmetic-combinator", -7, -24, S, "west-filter-arith")?;
    b.pr("asteroid-collector", -6, -25, N, "west-filter-collector")?;
    // 9-tile Bow-West carbonic bridge merging directly into Bow-East carbonic trunk at (4, -21) E (2x bow carbonic capture!).
    b.f("inserter", -6, -22, N, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", -6, -21, W)?;
    b.p("transport-belt", -7, -21, S)?;
    b.p("transport-belt", -7, -20, E)?;
    b.p("underground-belt", -6, -20, E)?.ug = Some("input".into());
    b.p("underground-belt", -3, -20, E)?.ug = Some("output".into());
    b.p("underground-belt", -2, -20, E)?.ug = Some("input".into());
    b.p("underground-belt", 2, -20, E)?.ug = Some("output".into());
    b.p("transport-belt", 3, -20, E)?;
    b.p("transport-belt", 4, -20, N)?;
    // Metallic lane (enters (-9, -6) W from SOUTH -> left/north lane on (-12..-8, 18) E).
    b.f("inserter", -5, -22, N, "metallic-asteroid-chunk")?;
    b.p("transport-belt", -5, -21, S)?;
    b.p("underground-belt", -5, -20, S)?.ug = Some("input".into());
    b.p("underground-belt", -5, -18, S)?.ug = Some("output".into());
    for y in [-17, -16, -15] {
        b.p("transport-belt", -5, y, S)?;
    }
    b.p("underground-belt", -5, -14, S)?.ug = Some("input".into());
    b.p("underground-belt", -5, -12, S)?.ug = Some("output".into());
    for y in [-11, -10, -9] {
        b.p("transport-belt", -5, y, S)?;
    }
    b.p("underground-belt", -5, -8, S)?.ug = Some("input".into());
    b.p("underground-belt", -5, -6, S)?.ug = Some("output".into());
    for x in [-5, -6, -7, -8] {
        b.p("transport-belt", x, -5, W)?;
    }
    b.p("transport-belt", -9, -5, N)?;
    // Oxide lane (enters (-9, -6) W from NORTH -> right/south lane on (-12..-8, 18) E).
    b.f("inserter", -4, -22, N, "oxide-asteroid-chunk")?;
    b.p("transport-belt", -4, -21, S)?;
    b.p("underground-belt", -4, -20, S)?.ug = Some("input".into());
    b.p("underground-belt", -4, -18, S)?.ug = Some("output".into());
    for y in [-17, -16, -15] {
        b.p("transport-belt", -4, y, S)?;
    }
    b.p("underground-belt", -4, -14, S)?.ug = Some("input".into());
    b.p("underground-belt", -4, -12, S)?.ug = Some("output".into());
    for y in [-11, -10, -9, -8] {
        b.p("transport-belt", -4, y, S)?;
    }
    for x in [-4, -5, -6, -7, -8] {
        b.p("transport-belt", x, -7, W)?;
    }
    b.p("transport-belt", -9, -7, S)?;
    // Combined dual-lane West highway ducks 2 tiles inward to x=-11 behind outer accumulators (-13, 5..15) for full turret & armor protection!
    for x in [-9, -10, -11, -12] {
        b.p("transport-belt", x, -6, W)?;
    }
    for y in -6..4 {
        b.p("transport-belt", -13, y, S)?;
    }
    b.p("transport-belt", -13, 4, E)?;
    b.p("transport-belt", -12, 4, E)?;
    for y in 4..17 {
        b.p("transport-belt", -11, y, S)?;
    }
    b.p("transport-belt", -11, 17, W)?;
    b.p("transport-belt", -12, 17, W)?;
    for y in [17, 18, 19] {
        b.p("transport-belt", -13, y, S)?;
    }
    b.p("transport-belt", -13, 20, E)?;
    b.p("transport-belt", -12, 20, N)?;
    b.p("transport-belt", -12, 19, N)?;
    for x in [-12, -11, -10, -9, -8] {
        b.p("transport-belt", x, 18, E)?;
    }
    // Coupled metallic-reprocessing <-> oxide-reprocessing loop in (-8..-5, 9..16): converts surplus metallic (always) & surplus oxide (when fuel >= 15000) into 0.50 carbonic/chunk -> East rocket trunk!
    b.pr("constant-combinator", -10, 8, N, "west-repro-const")?;
    b.pr("decider-combinator", -10, 9, S, "west-repro-decider")?;
    b.pr("medium-electric-pole", 2, 12, N, "repro-fuel-relay")?;
    b.pr("medium-electric-pole", -5, 11, N, "repro-fuel-relay")?;
    {
        let ins = b.p("inserter", -10, 17, S)?;
        ins.filter = Some("metallic-asteroid-chunk".into());
        ins.role = "west-repro-intake".into();
    }
    for y in [16, 15, 14] {
        b.p("transport-belt", -10, y, N)?;
    }
    b.pr("inserter", -10, 13, S, "west-repro-cap")?;
    b.p("underground-belt", -10, 12, E)?.ug = Some("input".into());
    b.p("underground-belt", -8, 12, E)?.ug = Some("output".into());
    b.p("transport-belt", -7, 12, S)?;
    b.p("transport-belt", -7, 13, W)?;
    b.p("transport-belt", -8, 13, N)?;
    b.r("crusher", -8, 9, E, "metallic-asteroid-reprocessing")?;
    b.f("inserter", -8, 11, S, "metallic-asteroid-chunk")?;
    b.p("inserter", -7, 11, N)?.filters = Some(vec!["metallic-asteroid-chunk".into(), "oxide-asteroid-chunk".into()]);
    b.f("inserter", -6, 11, N, "carbonic-asteroid-chunk")?;
    b.r("crusher", -8, 15, E, "oxide-asteroid-reprocessing")?;
    b.f("inserter", -8, 14, N, "oxide-asteroid-chunk")?;
    b.p("inserter", -7, 14, S)?.filters = Some(vec!["oxide-asteroid-chunk".into(), "metallic-asteroid-chunk".into()]);
    b.f("inserter", -6, 14, S, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", -6, 12, E)?;
    b.p("transport-belt", -6, 13, E)?;
    b.p("transport-belt", -5, 12, S)?;
    b.p("transport-belt", -5, 13, S)?;
    // Inserter (-5,14) drops cleanly onto fast-ug(-5,15,E); (3,15) S -> (3,16) E feeds ug(4,16,E) strictly from behind!
    b.f("inserter", -5, 14, N, "carbonic-asteroid-chunk")?;
    b.p("fast-underground-belt", -5, 15, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", 2, 15, E)?.ug = Some("output".into());
    b.p("transport-belt", 3, 15, S)?;
    b.p("transport-belt", 3, 16, E)?;
    b.p("underground-belt", 4, 16, E)?.ug = Some("input".into());
    b.p("underground-belt", 6, 16, E)?.ug = Some("output".into());
    b.p("underground-belt", 7, 16, E)?.ug = Some("input".into());
    b.p("underground-belt", 11, 16, E)?.ug = Some("output".into());
    b.f("inserter", -11, 20, W, "metallic-asteroid-chunk")?;
    b.r("crusher", -10, 19, N, "metallic-asteroid-crushing")?;
    b.eject_chunk((-11, 21), W, "metallic-asteroid-chunk")?;
    // West high-yield BASIC oxide crusher (6.25 ice/chunk = 125 water/chunk) + chunk recycler -> West ice-melting.
    b.f("inserter", -7, 18, W, "oxide-asteroid-chunk")?;
    b.r("crusher", -6, 18, N, "oxide-asteroid-crushing")?;
    b.f("inserter", -7, 19, E, "oxide-asteroid-chunk")?;
    b.p("transport-belt", -8, 19, N)?;
    b.f("inserter", -7, 20, E, "ice")?;
    for y in [20, 21, 22, 23] {
        b.p("transport-belt", -8, y, S)?;
    }
    b.p("transport-belt", -8, 24, W)?;
    b.p("transport-belt", -9, 24, W)?;
    b.f("inserter", -10, 24, E, "ice")?;
    b.r("chemical-plant", -13, 22, N, "ice-melting")?;
    b.pipes([(-11, 25)], "water")?;
    b.ptg(-10, 25, W, "water")?;
    b.ptg(-5, 25, E, "water")?;
    b.pipes([(-4, 25), (-4, 26)], "water")?;
    // Iron-ore belt routed cleanly under West ice belt & over underground water pipe to furnaces & oxidizer.
    b.f("inserter", -9, 22, N, "iron-ore")?;
    b.p("underground-belt", -9, 23, S)?.ug = Some("input".into());
    b.p("underground-belt", -9, 25, S)?.ug = Some("output".into());
    for x in [-9, -10, -11, -12] {
        b.p("transport-belt", x, 26, W)?;
    }
    b.f("inserter", -8, 26, W, "iron-ore")?;
    b.p("transport-belt", -7, 26, E)?;
    b.p("transport-belt", -6, 26, E)?;
    // Collector #2 (Bow-East): pure carbonic via 1-tile constant-combinator circuit -> x=13/12 highway to East carbonic crushers.
    b.pr("constant-combinator", 2, -23, N, "east-bow-filter-const")?;
    b.pr("asteroid-collector", 3, -25, N, "east-bow-filter-collector")?;
    b.f("inserter", 4, -22, N, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", 4, -21, E)?;
    b.p("transport-belt", 5, -21, N)?;
    b.p("transport-belt", 5, -22, E)?;
    b.p("underground-belt", 6, -22, E)?.ug = Some("input".into());
    b.p("underground-belt", 10, -22, E)?.ug = Some("output".into());
    b.p("transport-belt", 11, -22, E)?;
    b.p("transport-belt", 12, -22, E)?;
    for y in -22..-18 {
        b.p("transport-belt", 13, y, S)?;
    }
    b.p("transport-belt", 13, -18, W)?;
    for y in -18..-7 {
        b.p("transport-belt", 12, y, S)?;
    }
    b.p("underground-belt", 12, -7, S)?.ug = Some("input".into());
    b.p("underground-belt", 12, -5, S)?.ug = Some("output".into());
    for y in -4..20 {
        b.p("transport-belt", 12, y, S)?;
    }
    b.p("transport-belt", 12, 20, W)?;
    // Fuel-gated basic carbonic crusher at (5, 12): runs ONLY when thruster-fuel < 14000 so rockets get ~100% of carbonic once fuel is healthy!
    {
        let ins = b.p("inserter", 11, 10, E)?;
        ins.filter = Some("carbonic-asteroid-chunk".into());
        ins.role = "basic-carbonic-gate".into();
    }
    b.p("transport-belt", 10, 10, W)?;
    b.p("underground-belt", 9, 10, W)?.ug = Some("input".into());
    b.p("underground-belt", 7, 10, W)?.ug = Some("output".into());
    b.p("transport-belt", 6, 10, W)?;
    b.p("transport-belt", 5, 10, E)?;
    b.f("inserter", 6, 11, N, "carbonic-asteroid-chunk")?;
    b.f("inserter", 5, 11, S, "carbonic-asteroid-chunk")?;
    b.r("crusher", 5, 12, N, "carbonic-asteroid-crushing")?;
    b.f("inserter", 5, 15, N, "carbon")?;
    b.p("underground-belt", 5, 16, S)?.ug = Some("input".into());
    b.p("underground-belt", 5, 18, S)?.ug = Some("output".into());
    b.p("transport-belt", 5, 19, S)?;
    b.p("transport-belt", 5, 20, S)?;
    b.p("transport-belt", 5, 21, W)?;
    for x in ((-1)..=4).rev() {
        b.p("transport-belt", x, 21, W)?;
    }
    b.p("transport-belt", -2, 21, N)?;
    b.p("transport-belt", -2, 20, W)?;
    b.p("transport-belt", -3, 20, S)?;
    b.p("underground-belt", -3, 21, S)?.ug = Some("input".into());
    b.p("underground-belt", -3, 23, S)?.ug = Some("output".into());
    for y in [24, 25] {
        b.p("transport-belt", -3, y, S)?;
    }
    b.p("underground-belt", -3, 26, S)?.ug = Some("input".into());
    b.p("underground-belt", -3, 28, S)?.ug = Some("output".into());
    b.f("inserter", -2, 28, W, "carbon")?;
    // 2x advanced-carbonic crushers (0.80 rockets/s capacity!) feeding exact 5:2 carbon & sulfur to coal & explosives.
    b.f("inserter", 11, 14, E, "carbonic-asteroid-chunk")?;
    b.f("inserter", 11, 15, W, "carbonic-asteroid-chunk")?;
    b.r("crusher", 9, 14, N, "advanced-carbonic-asteroid-crushing")?;
    b.f("inserter", 9, 17, N, "carbon")?;
    b.p("transport-belt", 9, 18, W)?;
    for y in [18, 19, 20, 21] {
        b.p("transport-belt", 8, y, S)?;
    }
    // Inserter (8,22) N drops carbon strictly onto the SOUTH lane of (8,23) W so the NORTH/sulfur lane stays 100% clear!
    b.f("inserter", 8, 22, N, "carbon")?;
    b.f("inserter", 10, 17, N, "sulfur")?;
    b.p("transport-belt", 10, 18, E)?;
    b.p("transport-belt", 11, 18, S)?;
    b.p("underground-belt", 11, 19, S)?.ug = Some("input".into());
    b.p("underground-belt", 11, 23, S)?.ug = Some("output".into());
    b.p("transport-belt", 11, 24, W)?;
    b.f("inserter", 11, 20, E, "carbonic-asteroid-chunk")?;
    b.r("crusher", 9, 19, N, "advanced-carbonic-asteroid-crushing")?;
    b.eject_chunk((11, 21), E, "carbonic-asteroid-chunk")?;
    // Carbon & sulfur from advanced-carbonic crusher (exact 5:2 stoichiometric split to coal & explosives).
    b.f("inserter", 9, 22, N, "carbon")?;
    for x in [9, 8, 7] {
        b.p("transport-belt", x, 23, W)?;
    }
    b.p("underground-belt", 6, 23, W)?.ug = Some("input".into());
    b.p("underground-belt", 4, 23, W)?.ug = Some("output".into());
    for y in [23, 24, 25] {
        b.p("transport-belt", 3, y, S)?;
    }
    b.p("underground-belt", 3, 26, S)?.ug = Some("input".into());
    b.p("underground-belt", 3, 31, S)?.ug = Some("output".into());
    b.p("transport-belt", 3, 32, E)?;
    b.p("transport-belt", 4, 32, E)?;
    b.p("transport-belt", 5, 32, N)?;
    b.p("transport-belt", 5, 31, E)?;
    b.p("transport-belt", 6, 31, E)?;
    b.f("inserter", 10, 22, N, "sulfur")?;
    b.p("transport-belt", 10, 23, S)?;
    for x in [10, 9, 8] {
        b.p("transport-belt", x, 24, W)?;
    }
    b.p("underground-belt", 7, 24, W)?.ug = Some("input".into());
    b.p("underground-belt", 2, 24, W)?.ug = Some("output".into());
    b.p("transport-belt", 1, 24, S)?;
    b.p("transport-belt", 1, 25, E)?;
    b.p("transport-belt", 2, 25, E)?;
    // Collector #3 (East-South): pure oxide via 1-tile constant-combinator circuit -> 100% priority to advanced-oxide (calcite), overflowing to basic oxide when >= 5 chunks buffered.
    b.pr("constant-combinator", 11, 26, N, "east-south-filter-const")?;
    b.pr("asteroid-collector", 12, 26, E, "east-south-filter-collector")?;
    {
        let ins = b.p("inserter", 11, 27, E)?;
        ins.filter = Some("oxide-asteroid-chunk".into());
        ins.role = "east-basic-oxide-overflow".into();
    }
    b.r("crusher", 9, 25, N, "oxide-asteroid-crushing")?;
    b.eject_chunk((11, 25), E, "oxide-asteroid-chunk")?;
    b.f("fast-inserter", 11, 28, E, "oxide-asteroid-chunk")?;
    b.p("transport-belt", 10, 28, W)?;
    b.p("transport-belt", 9, 28, W)?;
    b.f("inserter", 9, 29, N, "oxide-asteroid-chunk")?;
    b.f("inserter", 10, 29, S, "oxide-asteroid-chunk")?;
    b.r("crusher", 9, 30, N, "advanced-oxide-asteroid-crushing")?;

    // 6. Advanced propellant + onboard rocket factory (protected inside central core, y = 27..39).
    b.p("electric-furnace", -13, 28, N)?;
    b.f("inserter", -12, 27, N, "iron-ore")?;
    b.p("electric-furnace", -10, 28, N)?;
    b.f("inserter", -9, 27, N, "iron-ore")?;
    b.r("chemical-plant", -7, 28, N, "advanced-thruster-oxidizer")?;
    b.f("inserter", -6, 27, N, "iron-ore")?;
    {
        let ins = b.p("inserter", -4, 30, E)?;
        ins.filter = Some("calcite".into());
        ins.role = "oxidizer-balance-gate".into();
    }
    b.r("chemical-plant", -1, 28, N, "advanced-thruster-fuel")?;
    {
        let ins = b.p("inserter", -2, 29, W)?;
        ins.filter = Some("calcite".into());
        ins.role = "fuel-balance-gate".into();
    }
    b.r("chemical-plant", 2, 28, N, "coal-synthesis")?;
    b.pr("inserter", 4, 31, S, "coal-water-gate")?;
    b.r("chemical-plant", 5, 28, S, "ice-melting")?;
    b.pipes(hx(-5, 6, 27), "water")?;
    b.pipes([(7, 27), (8, 27)], "water")?;
    b.f("inserter", 8, 26, E, "ice")?;
    b.p("transport-belt", 7, 26, W)?;
    b.p("transport-belt", 6, 26, S)?;
    b.f("inserter", 6, 27, N, "ice")?;
    b.f("inserter", 8, 30, E, "ice")?;
    // 2 armored propellant storage tanks directly below their advanced chemical plants.
    let to = "thruster-oxidizer";
    let tf = "thruster-fuel";
    b.pr("storage-tank", -7, 32, N, "propellant-buffer")?;
    b.pipes([(-7, 31)], to)?;
    b.pr("storage-tank", -1, 32, N, "propellant-buffer")?;
    b.pipes([(-1, 31)], tf)?;
    // Calcite belt from advanced-oxide crusher to both advanced propellant chemical plants.
    b.f("inserter", 9, 33, N, "calcite")?;
    b.p("transport-belt", 9, 34, S)?;
    b.p("transport-belt", 9, 35, S)?;
    for x in ((-2)..=9).rev() {
        b.p("transport-belt", x, 36, W)?;
    }
    for y in (29..=36).rev() {
        b.p("transport-belt", -3, y, N)?;
    }
    // Explosives plant (water via ptg under ice inserter; coal + sulfur fed cleanly).
    b.r("chemical-plant", 5, 33, N, "explosives")?;
    b.ptg(8, 28, N, "water")?;
    b.ptg(8, 31, S, "water")?;
    b.pipes([(8, 32), (7, 32)], "water")?;
    b.f("inserter", 2, 31, N, "coal")?;
    b.p("transport-belt", 2, 32, S)?;
    b.p("transport-belt", 2, 33, E)?;
    b.p("transport-belt", 3, 33, E)?;
    b.f("inserter", 4, 33, W, "coal")?;
    b.f("inserter", 6, 32, N, "sulfur")?;
    // 2 high-speed onboard rocket assemblers (assembling-machine-3 = 0.625/s capacity, matching 2 furnaces & 0.5/s explosives).
    b.r("assembling-machine-3", -13, 32, N, "rocket")?;
    b.f("inserter", -12, 31, N, "iron-plate")?;
    b.r("assembling-machine-3", -10, 32, N, "rocket")?;
    b.f("inserter", -9, 31, N, "iron-plate")?;
    // Explosives belt to both rocket assemblers.
    b.f("inserter", 4, 34, E, "explosives")?;
    b.p("transport-belt", 3, 34, S)?;
    b.p("underground-belt", 3, 35, S)?.ug = Some("input".into());
    b.p("underground-belt", 3, 37, S)?.ug = Some("output".into());
    for x in ((-3)..=3).rev() {
        b.p("transport-belt", x, 38, W)?;
    }
    b.p("transport-belt", -4, 38, N)?;
    b.p("transport-belt", -4, 37, N)?;
    for x in [-4, -5, -6] {
        b.p("transport-belt", x, 36, W)?;
    }
    b.p("underground-belt", -7, 36, W)?.ug = Some("input".into());
    b.p("underground-belt", -9, 36, W)?.ug = Some("output".into());
    for x in [-10, -11, -12] {
        b.p("transport-belt", x, 36, W)?;
    }
    b.f("inserter", -12, 35, S, "explosives")?;
    b.f("inserter", -10, 35, S, "explosives")?;
    // Onboard crafted rockets routed straight back into the hub (1, -4) via east corridor x = 13.
    b.f("inserter", -13, 35, N, "rocket")?;
    for y in [36, 37, 38] {
        b.p("transport-belt", -13, y, S)?;
    }
    b.f("inserter", -8, 35, N, "rocket")?;
    for y in [36, 37, 38] {
        b.p("transport-belt", -8, y, S)?;
    }
    for x in -13..13 {
        b.pr("transport-belt", x, 39, E, "rocket_return")?;
    }
    for y in (30..=39).rev() {
        b.pr("transport-belt", 13, y, N, "rocket_return")?;
    }
    b.p("underground-belt", 13, 29, N)?.ug = Some("input".into());
    b.p("underground-belt", 13, 24, N)?.ug = Some("output".into());
    b.pr("transport-belt", 13, 23, N, "rocket_return")?;
    b.p("underground-belt", 13, 22, N)?.ug = Some("input".into());
    b.p("underground-belt", 13, 17, N)?.ug = Some("output".into());
    for y in ((-5)..=16).rev() {
        b.pr("transport-belt", 13, y, N, "rocket_return")?;
    }
    for x in (5..=13).rev() {
        b.pr("transport-belt", x, -6, W, "rocket_return")?;
    }
    b.p("underground-belt", 4, -6, W)?.ug = Some("input".into());
    b.p("underground-belt", 1, -6, W)?.ug = Some("output".into());
    b.f("inserter", 1, -5, N, "rocket")?;

    // 7. Remaining 14 solar panels + 36 stern startup accumulators (total 48, inline inside hull).
    for y in [40, 44] {
        for x in [-13, -10, -4, 2, 5, 8, 11] {
            b.p("solar-panel", x, y, N)?;
        }
    }
    for y in [47, 49] {
        for x in [-13, -11, -9, -7, -4, -2, 2, 4, 6, 8, 10, 12] {
            b.pr("accumulator", x, y, N, "startup-battery")?;
        }
    }
    for (x, y) in [(-7, 40), (-7, 42), (-7, 44), (-1, 40), (-1, 44), (-13, 51), (-13, 53), (-13, 55), (10, 51), (11, 53), (11, 55), (11, 57)] {
        b.pr("accumulator", x, y, N, "startup-battery")?;
    }
    // 8. Protected north-side thruster manifolds, near-inlet throttle pump, relay chain, and 3 thrusters.
    b.ptg(-5, 35, N, to)?;
    b.ptg(-5, 40, S, to)?;
    b.pipes(vy(-5, 41, 50), to)?;
    b.ptg(-5, 50, N, to)?;
    b.ptg(-5, 52, S, to)?;
    b.pipes([(-5, 53), (-5, 54)], to)?;
    b.ptg(-4, 53, W, to)?;
    b.ptg(-2, 53, E, to)?;
    b.pipes([(-1, 53), (0, 53), (1, 53), (2, 53), (2, 54)], to)?;
    b.ptg(3, 53, W, to)?;
    b.ptg(5, 53, E, to)?;
    b.pipes([(6, 53), (7, 53), (8, 53), (9, 53), (9, 54)], to)?;

    b.ptg(1, 35, N, tf)?;
    b.ptg(1, 40, S, tf)?;
    b.pipes(vy(1, 41, 49), tf)?;
    b.pr("pump", 1, 49, S, "thruster-throttle")?;
    // Pure-vanilla 4-combinator dual-rate PWM thruster throttle (zero disabled_by_script):
    // - throttle-transit (0,47) detects in-transit space-location == 2 -> signal-M = 1
    // - throttle-gate    (0,49) gates signal-P = 1 on (M>0 & S<limit & C<1) OR (M=0 & S<limit & T<1)
    // - throttle-clock   (5,51) self-wired 0..dock_period-1 counter -> signal-T
    // - throttle-mod     (6,51) computes T % cruise_period -> signal-C
    b.pr("decider-combinator", 0, 47, N, "throttle-transit")?;
    b.pr("decider-combinator", 0, 49, N, "throttle-gate")?;
    b.pr("decider-combinator", 5, 51, N, "throttle-clock")?;
    b.pr("arithmetic-combinator", 6, 51, N, "throttle-mod")?;
    b.pipes(hx(-10, 5, 51), tf)?;
    b.pipes([(-10, 52), (-10, 53), (-10, 54), (-3, 52), (-3, 53), (-3, 54), (4, 52), (4, 53), (4, 54)], tf)?;
    for (rx, ry) in [(5, 5), (4, 13), (4, 20), (1, 26), (2, 34), (0, 42)] {
        b.pr("medium-electric-pole", rx, ry, N, "throttle-relay")?;
    }
    for tx in [-9, -2, 5] {
        b.p("thruster", tx, 54, N)?;
    }
    let hull: Vec<Tile> = box_tiles(-13, -25, 14, 59)
        .into_iter()
        .filter(|&(x, y)| !(y == -25 && ((-6..=-4).contains(&x) || (3..=5).contains(&x))))
        .collect();
    finish(b, data, hull, "shattered_dreadnought", "deep_space")
}

pub const LAYOUT_NAMES: [&str; 5] = ["basic", "science", "inner_freighter", "aquilo_cruiser", "shattered_dreadnought"];

pub fn platform_layout(name: &str, data: &GameData) -> Result<PlatformLayout> {
    match name {
        "basic" => basic_platform(data),
        "science" => science_platform(data),
        "inner_freighter" => inner_freighter_platform(data),
        "aquilo_cruiser" => aquilo_cruiser_platform(data),
        "shattered_dreadnought" => shattered_dreadnought_platform(data),
        _ => {
            let mut v = LAYOUT_NAMES.to_vec();
            v.sort();
            Err(Error::Value(format!("没有平台布局 {}（可选：[{}]）", name, v.iter().map(|s| format!("'{}'", s)).collect::<Vec<_>>().join(", "))))
        }
    }
}

pub fn check_platform(lay: &PlatformLayout, data: &GameData) -> Vec<String> {
    let mut errs = Vec::new();
    let hub: HashSet<Tile> = box_tiles(-HUB_HALF, -HUB_HALF, HUB_HALF, HUB_HALF).into_iter().collect();
    let tiles: HashSet<Tile> = lay.tiles.iter().copied().collect();
    let mut seen: HashMap<Tile, String> = HashMap::new();
    for e in &lay.entities {
        let oh: HashSet<Tile> = overhang(e).into_iter().collect();
        if let Some(tile) = oh.iter().flat_map(|edge| (1..=3).map(move |step| {
            super::base::add(*edge, e.d, step)
        })).find(|tile| tiles.contains(tile)) {
            errs.push(format!("{}@{},{} 前方抓取区域 {:?} 必须留空", e.name, e.x, e.y, tile));
        }
        for t in e.tiles() {
            if hub.contains(&t) {
                errs.push(format!("{}@{},{} 压在枢纽上", e.name, e.x, e.y));
            }
            if let Some(o) = seen.get(&t) {
                errs.push(format!("{}@{},{} 和 {} 重叠", e.name, e.x, e.y, o));
            }
            let hang = oh.contains(&t);
            if hang && tiles.contains(&t) {
                errs.push(format!("{}@{},{} 朝外的 ({}, {}) 要悬空，不能铺地基", e.name, e.x, e.y, t.0, t.1));
            } else if !hang && !tiles.contains(&t) {
                errs.push(format!("{}@{},{} 的 ({}, {}) 没有地基", e.name, e.x, e.y, t.0, t.1));
            }
            seen.insert(t, e.name.clone());
        }
    }
    if !tiles.is_empty() {
        let start = *tiles.iter().min().unwrap();
        let mut got: HashSet<Tile> = [start].into_iter().collect();
        let mut todo = vec![start];
        while let Some((x, y)) = todo.pop() {
            for n in [(x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)] {
                if tiles.contains(&n) && got.insert(n) {
                    todo.push(n);
                }
            }
        }
        if got.len() != tiles.len() {
            errs.push(format!("地基没连成一片（{} 格是孤岛）", tiles.len() - got.len()));
        }
        let hs = holes(&tiles);
        if !hs.is_empty() {
            let s: BTreeSet<Tile> = hs.iter().copied().collect();
            let fmt: Vec<String> = s.iter().take(6).map(|t| format!("({}, {})", t.0, t.1)).collect();
            errs.push(format!("地基里围出了 {} 格空洞（游戏不建会围出洞的地基）：[{}]", hs.len(), fmt.join(", ")));
        }
    }
    let poles: Vec<&Entity> = lay.entities.iter().filter(|e| data.poles.contains_key(&e.name)).collect();
    for e in &lay.entities {
        if data.poles.contains_key(&e.name) || !(data.is_electric(&e.name) || POWERED.contains(&e.name.as_str())) {
            continue;
        }
        if !poles.iter().any(|p| covers(p, e, data)) {
            errs.push(format!("{}@{},{} 没电", e.name, e.x, e.y));
        }
    }
    if !poles.is_empty() {
        let mut got: HashSet<usize> = [0].into_iter().collect();
        let mut todo = vec![0];
        while let Some(i) = todo.pop() {
            for (j, q) in poles.iter().enumerate() {
                let r = data.poles[&poles[i].name].wire_distance.min(data.poles[&q.name].wire_distance);
                if !got.contains(&j) && dist(poles[i].center(), q.center()) <= r + 1e-9 {
                    got.insert(j);
                    todo.push(j);
                }
            }
        }
        if got.len() != poles.len() {
            errs.push("电线杆没连成一张网".into());
        }
    }
    for e in lay.entities.iter().filter(|e| GENERATORS.contains(&e.name.as_str())) {
        if !poles.iter().any(|p| covers(p, e, data)) {
            errs.push(format!("{}@{},{} 没接上电线杆", e.name, e.x, e.y));
        }
    }
    let mut at: HashMap<Tile, &Entity> = HashMap::new();
    for e in &lay.entities {
        for t in e.tiles() {
            at.insert(t, e);
        }
    }
    let mut drops: HashSet<Tile> = HashSet::new();
    for e in &lay.entities {
        if !INSERTERS.contains(&e.name.as_str()) {
            continue;
        }
        let (pick, drop) = inserter_ends(e);
        drops.insert(drop);
        if !at.contains_key(&pick) && !hub.contains(&pick) {
            errs.push(format!("{}@{},{} 取料那格 ({}, {}) 是空的", e.name, e.x, e.y, pick.0, pick.1));
        }
        if e.role == "dump" {
            if tiles.contains(&drop) || at.contains_key(&drop) {
                errs.push(format!("{}@{},{} 要往太空扔，放料那格 ({}, {}) 不能有地基/建筑", e.name, e.x, e.y, drop.0, drop.1));
            }
        } else if !at.contains_key(&drop) && !hub.contains(&drop) {
            errs.push(format!("{}@{},{} 放料那格 ({}, {}) 是空的", e.name, e.x, e.y, drop.0, drop.1));
        }
    }
    for e in lay.entities.iter().filter(|e| e.name == "thruster") {
        for tx in e.x..e.x + e.w {
            if ((e.y + e.h)..(e.y + e.h + 16)).any(|ty| tiles.contains(&(tx, ty)) || at.contains_key(&(tx, ty))) {
                errs.push(format!("thruster@{},{} 南侧尾焰列 x={} 被地基或建筑遮挡", e.x, e.y, tx));
                break;
            }
        }
    }
    for e in lay.entities.iter().filter(|e| e.name == "railgun-turret") {
        for step in 1..10 {
            let sp = step / 2;
            let cells: Vec<Tile> = match e.d {
                N => (-sp..e.w + sp).map(|i| (e.x + i, e.y - step)).collect(),
                S => (-sp..e.w + sp).map(|i| (e.x + i, e.y + e.h - 1 + step)).collect(),
                E => (-sp..e.h + sp).map(|j| (e.x + e.w - 1 + step, e.y + j)).collect(),
                _ => (-sp..e.h + sp).map(|j| (e.x - step, e.y + j)).collect(),
            };
            if let Some(h) = cells.iter().find(|c| at.contains_key(c) || hub.contains(c)) {
                errs.push(format!("railgun-turret@{},{} 前方 72° 射界在 ({}, {}) 命中友军建筑", e.x, e.y, h.0, h.1));
                break;
            }
        }
    }
    for e in lay.entities.iter().filter(|e| ["gun-turret", "rocket-turret", "railgun-turret"].contains(&e.name.as_str())) {
        if !e.tiles().any(|t| drops.contains(&t)) {
            errs.push(format!("{}@{},{} 没有供弹机械臂", e.name, e.x, e.y));
        }
    }
    errs
}

pub const SOLAR_KW_BASE: f64 = 60.0;
pub const SOLAR_KW_ORBIT: f64 = 180.0;

pub fn orbit_solar_mult(loc: &str) -> f64 {
    match loc.to_lowercase().as_str() {
        "nauvis" => 3.0,
        "vulcanus" => 6.0,
        "gleba" => 2.0,
        "fulgora" => 1.2,
        "aquilo" => 0.6,
        "solar-system-edge" => 0.01,
        _ => 3.0,
    }
}

fn platform_kw(n: &str) -> f64 {
    match n {
        "asteroid-collector" => 72.0,
        "crusher" => 540.0,
        "electric-furnace" => 180.0,
        "assembling-machine-2" => 150.0,
        "assembling-machine-3" => 375.0,
        "chemical-plant" => 210.0,
        "cryogenic-plant" => 1500.0,
        "inserter" => 14.7,
        "fast-inserter" => 58.8,
        "railgun-turret" => 1500.0,
        "fusion-reactor" => 10000.0,
        _ => 0.0,
    }
}

pub fn platform_power(lay: &PlatformLayout, location: &str) -> (f64, f64) {
    let use_ = lay.entities.iter().map(|e| platform_kw(&e.name)).sum();
    let sm = orbit_solar_mult(location);
    let cnt = |n: &str| lay.entities.iter().filter(|e| e.name == n).count() as f64;
    (use_, SOLAR_KW_BASE * sm * cnt("solar-panel") + 5820.0 * cnt("steam-turbine") + 50000.0 * cnt("fusion-generator"))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct DepotSpec {
    pub items: Vec<String>,
    pub rates: IndexMap<String, f64>,
    pub bars: IndexMap<String, i64>,
    pub limits: IndexMap<String, i64>,
    pub robots: i64,
    pub belt: String,
    pub inserter: String,
    pub pole: String,
    pub chest: String,
    pub mall: bool,
}

impl Default for DepotSpec {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl DepotSpec {
    pub fn new(items: Vec<String>) -> Self {
        DepotSpec {
            items,
            rates: IndexMap::new(),
            bars: IndexMap::new(),
            limits: IndexMap::new(),
            robots: 0,
            belt: "transport-belt".into(),
            inserter: "inserter".into(),
            pole: "small-electric-pole".into(),
            chest: PROVIDER.into(),
            mall: false,
        }
    }
}

pub fn build_depot(spec: &DepotSpec, data: &GameData) -> Result<Layout> {
    if spec.items.is_empty() {
        return Err(Error::Value("1 validation error for DepotSpec\nitems\n  List should have at least 1 item after validation, not 0".into()));
    }
    let mut lay = Layout { name: "depot".into(), ..Default::default() };
    let mut cols = spec.items.clone();
    if spec.robots > 0 {
        cols.push(ROBOT.into());
    }
    let mut stock = Map::new();
    for (i, item) in cols.iter().enumerate() {
        let x = 2 * i as i64;
        lay.belt_line(data, &spec.belt, &[(x, 0), (x, 1)], S, "in")?;
        let filter = Some(item.clone());
        if item == ROBOT && spec.robots > 0 {
            let r = spec.robots;
            lay.place_with(data, &spec.inserter, x, 2, N, "", |e| {
                e.filter = filter;
                e.gate = Some((x + 1, 4, "signal-Y".into(), r));
            })?;
            lay.place(data, ROBOPORT, x, 3, N, "")?;
        } else {
            let n = spec.limits.get(item).copied().filter(|v| *v != 0);
            let it = item.clone();
            lay.place_with(data, &spec.inserter, x, 2, N, "", |e| {
                e.filter = filter;
                e.gate = n.map(|nn| (x, 3, it, nn));
            })?;
            let bar = spec.bars.get(item).copied();
            lay.place_with(data, &spec.chest, x, 3, N, "", |e| e.bar = bar)?;
            stock.insert(item.clone(), json!([x, 3]));
        }
        lay.ports.push(Port { kind: "in".into(), items: vec![item.clone()], x, y: 0, d: S, rate: *spec.rates.get(item).unwrap_or(&0.0), name: item.clone(), split: Default::default(), external: false });
    }
    let occ = lay.occupancy();
    let mut x = 1;
    while x < 2 * cols.len() as i64 {
        if !occ.contains_key(&(x, 2)) {
            lay.place(data, &spec.pole, x, 2, N, "power")?;
        }
        x += 4;
    }
    if spec.robots > 0 {
        let rx = 2 * (cols.len() as i64 - 1);
        if !lay.occupied((rx + 1, 2)) {
            lay.place(data, &spec.pole, rx + 1, 2, N, "power")?;
        }
        // Wide depots (> 12 items) extend west past the single intake roboport's
        // 25-tile logistic radius; add powered relay roboports along y=4 so every
        // provider chest stays inside the depot's own logistic network.
        let mut prev_cx = rx + 2;
        while prev_cx - ROBOPORT_RANGE > 0 {
            let px = (prev_cx - 44).max(0);
            lay.place(data, ROBOPORT, px, 4, N, "robonet")?;
            if !lay.occupied((px + 4, 4)) {
                lay.place(data, &spec.pole, px + 4, 4, N, "power")?;
            }
            let next_cx = px + 2;
            if next_cx >= prev_cx {
                break;
            }
            prev_cx = next_cx;
        }
    }
    let width = lay.entities.iter().map(|e| e.x + e.w).max().unwrap_or(0);
    lay.info = crate::world::store::map_from(json!({"kind": "depot", "width": width, "items": spec.items, "robots": spec.robots}));
    if spec.mall {
        lay.info.insert("mall".into(), json!(true));
        lay.info.insert("stock".into(), Value::Object(stock));
    }
    Ok(lay)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ExportDepotSpec {
    pub items: Vec<String>,
    pub limits: IndexMap<String, i64>,
    pub belt: String,
    pub inserter: String,
    pub pole: String,
    pub chest: String,
    pub meters: bool,
    pub aquilo_heat: bool,
}

impl Default for ExportDepotSpec {
    fn default() -> Self {
        ExportDepotSpec {
            items: Vec::new(),
            limits: IndexMap::new(),
            belt: "transport-belt".into(),
            inserter: "inserter".into(),
            pole: "small-electric-pole".into(),
            chest: PROVIDER.into(),
            meters: true,
            aquilo_heat: false,
        }
    }
}

/// 纯原版星际出口装箱站：从总线公用车道取货装入被动供货箱（passive-provider-chest），
/// 附带一座指令平台（roboport）并入行星发射井物流网，零 requester-chest、零作弊。
/// 含易腐 `agricultural-science-pack` 时自带 `spoilage` 过滤排腐臂与缓存箱；Aquilo 自动加伴热管。
pub fn build_export_depot(spec: &ExportDepotSpec, data: &GameData) -> Result<Layout> {
    if spec.items.is_empty() {
        return Err(Error::Value("ExportDepotSpec.items 不能为空".into()));
    }
    let mut lay = Layout {
        name: "export_depot".into(),
        ..Default::default()
    };
    let mut stock = Map::new();
    for (i, item) in spec.items.iter().enumerate() {
        let x = 2 * i as i64;
        lay.belt_line(data, &spec.belt, &[(x, 0), (x, 1)], S, "in")?;
        let limit = spec.limits.get(item).copied().unwrap_or(500).max(1);
        let stack = stack_of(item).max(1);
        let perishable = super::landing::is_perishable_export(item);
        let rocket_cap = (ROCKET_KG / weight_kg(item).max(1)).max(1);
        let bar = if perishable {
            ((limit + stack - 1) / stack).clamp(1, 4)
        } else {
            ((limit.max(rocket_cap) + stack - 1) / stack).clamp(1, 48)
        };
        let filter = Some(item.clone());
        let use_gate = spec.meters && perishable && limit < bar * stack;
        let it = item.clone();
        lay.place_with(data, &spec.inserter, x, 2, N, "", |e| {
            e.filter = filter;
            if use_gate {
                e.gate = Some((x, 3, it, limit));
            }
        })?;
        lay.place_with(data, &spec.chest, x, 3, N, "export", |e| e.bar = Some(bar))?;
        stock.insert(item.clone(), json!([x, 3]));
        if super::landing::is_perishable_export(item) {
            lay.place_with(data, &spec.inserter, x, 4, N, "spoilage", |e| {
                e.filter = Some(super::landing::SPOILAGE.into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            lay.place(data, "steel-chest", x, 5, N, "spoilage")?;
        }
        lay.ports.push(Port {
            kind: "in".into(),
            items: vec![item.clone()],
            x,
            y: 0,
            d: S,
            rate: 0.0,
            name: item.clone(),
            split: Default::default(),
            external: false,
        });
    }
    let rx = 2 * spec.items.len() as i64;
    lay.place(data, ROBOPORT, rx, 2, N, "export-roboport")?;
    let mut x = 1;
    while x < rx {
        if !lay.occupied((x, 2)) {
            lay.place(data, &spec.pole, x, 2, N, "power")?;
        }
        x += 4;
    }
    if !lay.occupied((rx - 1, 2)) {
        lay.place(data, &spec.pole, rx - 1, 2, N, "power")?;
    }
    super::sa_machines::ensure_connected_power(&mut lay, data, &spec.pole)?;
    let power = super::base::check_power(&lay, data, &[]);
    if !power.ok() {
        return Err(Error::Command(format!(
            "export_depot 无法完整覆盖电网 {power:?}"
        )));
    }
    if spec.aquilo_heat {
        lay = super::sa_machines::add_heat_pipes(&lay, data)?;
    }
    let width = lay.entities.iter().map(|e| e.x + e.w).max().unwrap_or(0);
    lay.info = crate::world::store::map_from(json!({
        "kind": "export_depot",
        "width": width,
        "export_items": spec.items,
        "stock": Value::Object(stock),
        "share_inputs": true,
    }));
    Ok(lay)
}

pub fn stack_of(item: &str) -> i64 {
    match item {
        STARTER_PACK => 1,
        "automation-science-pack"
        | "logistic-science-pack"
        | "military-science-pack"
        | "chemical-science-pack"
        | "production-science-pack"
        | "utility-science-pack"
        | "space-science-pack"
        | "metallurgic-science-pack"
        | "electromagnetic-science-pack"
        | "agricultural-science-pack"
        | "cryogenic-science-pack"
        | "promethium-science-pack"
        | "superconductor" => 200,
        FOUNDATION | "transport-belt" | "pipe" | "firearm-magazine"
        | "piercing-rounds-magazine" | "uranium-rounds-magazine" | "rocket"
        | "repair-pack" | "holmium-plate" | "carbon-fiber" | "processing-unit"
        | "refined-concrete" => 100,
        "rocket-fuel" | "asteroid-collector" | "crusher" | "cargo-bay" | "thruster"
        | "chemical-plant" | "rocket-turret" | "railgun-turret" | "nuclear-reactor"
        | "steam-turbine" | "barrel" | "fluoroketone-cold-barrel" | "railgun-ammo" => 10,
        "cryogenic-plant" => 20,
        "fusion-reactor" => 1,
        "fusion-generator" => 5,
        _ => 50,
    }
}

pub fn weight_kg(item: &str) -> i64 {
    match item {
        STARTER_PACK | "nuclear-reactor" | "fusion-reactor" => 1000,
        "automation-science-pack"
        | "logistic-science-pack"
        | "military-science-pack"
        | "chemical-science-pack"
        | "production-science-pack"
        | "utility-science-pack"
        | "space-science-pack"
        | "metallurgic-science-pack"
        | "electromagnetic-science-pack"
        | "agricultural-science-pack"
        | "cryogenic-science-pack"
        | "promethium-science-pack"
        | "holmium-plate"
        | "superconductor" => 1,
        "carbon-fiber" | "tungsten-carbide" => 2,
        "processing-unit" => 3,
        FOUNDATION | "solar-panel" | "inserter" | "fast-inserter" | "medium-electric-pole" | "small-electric-pole" | "accumulator" | "electric-furnace" | "pipe-to-ground" | "heat-pipe"
        | "pump" | "decider-combinator" | "arithmetic-combinator" | "constant-combinator"
        | "construction-robot" | "logistic-robot" | "fusion-power-cell" => 20,
        "asteroid-collector" | "crusher" | "cargo-bay" | "chemical-plant" | "cryogenic-plant" | "rocket-turret" | "heat-exchanger" | "steam-turbine"
        | "uranium-fuel-cell" | "fluoroketone-cold-barrel" | "railgun-ammo" => 100,
        "transport-belt" | "firearm-magazine" | "rocket" | "repair-pack" | "rocket-fuel" | "tungsten-plate" | "refined-concrete" | "barrel" => 10,
        "piercing-rounds-magazine" => 20,
        "assembling-machine-3" | "uranium-rounds-magazine" => 40,
        "thruster" | "fusion-generator" => 200,
        "pipe" | "low-density-structure" => 5,
        "gun-turret" => 50,
        "railgun-turret" => 500,
        _ => 50,
    }
}

pub const ROCKET_KG: i64 = 1000;

pub fn depot_bars(bill: &IndexMap<String, i64>, extra: f64) -> IndexMap<String, i64> {
    bill.iter().map(|(it, n)| (it.clone(), 1.max((*n as f64 * extra / stack_of(it) as f64).ceil() as i64))).collect()
}

pub fn rockets_for(bill: &IndexMap<String, i64>) -> i64 {
    let packs = bill.get(STARTER_PACK).copied().unwrap_or(0);
    let rest: i64 = bill.iter().filter(|(it, _)| it.as_str() != STARTER_PACK).map(|(it, n)| weight_kg(it) * n).sum();
    packs + (rest + ROCKET_KG - 1) / ROCKET_KG
}

/// Ground-side requirements for supplying one platform blueprint.
#[derive(Debug)]
pub struct PlatformSupply {
    /// Items sent to orbit, excluding the ground depot's logistics robots.
    pub bill: IndexMap<String, i64>,
    /// Recurring consumable reserves stocked into the platform hub (ammo, fuel, repair packs).
    pub hub_stores: BTreeMap<String, i64>,
    pub depot: DepotSpec,
    pub exports: IndexMap<String, f64>,
    pub rockets: i64,
    pub draw_kw: f64,
    pub generation_kw: f64,
}

/// Prepare the legacy plan's exact cargo counts and nominal rates, without
/// scanning, reserving bus lanes, modifying a supply quota or constructing.
pub fn prepare_ground_supply(
    layout: &str, horizon_s: f64, robots: i64, orbit: &str, data: &GameData,
) -> Result<PlatformSupply> {
    validate_ground_supply(horizon_s, robots)?;
    let lay = platform_layout(layout, data)?;
    let errs = check_platform(&lay, data);
    if !errs.is_empty() {
        return Err(Error::Value(format!("平台布局 {layout} 未通过检查：{:?}", &errs[..errs.len().min(5)])));
    }
    ground_supply(lay, horizon_s, robots, orbit)
}

pub fn prepare_starter_ground_supply(
    layout: &str, horizon_s: f64, robots: i64, orbit: &str,
) -> Result<PlatformSupply> {
    validate_ground_supply(horizon_s, robots)?;
    if !LAYOUT_NAMES.contains(&layout) {
        return Err(Error::Value(format!("未知太空平台布局 {layout}")));
    }
    ground_supply(PlatformLayout::default(), horizon_s, robots, orbit)
}

fn validate_ground_supply(horizon_s: f64, robots: i64) -> Result<()> {
    if !horizon_s.is_finite() || horizon_s <= 0.0 || robots < 0 {
        return Err(Error::Value("horizon_s 要是有限正数，robots 不能小于 0".into()));
    }
    Ok(())
}

fn ground_supply(lay: PlatformLayout, horizon_s: f64, robots: i64, orbit: &str) -> Result<PlatformSupply> {
    let (draw_kw, generation_kw) = platform_power(&lay, orbit);
    let hub_stores = lay.hub_stores();
    let depot = ground_depot_spec(&lay, horizon_s, robots)?;
    let bill = depot.limits.clone();
    let rockets = rockets_for(&bill);
    Ok(PlatformSupply {
        bill, hub_stores, depot, exports: lay.exports, rockets, draw_kw, generation_kw,
    })
}

fn ground_depot_spec(lay: &PlatformLayout, horizon_s: f64, robots: i64) -> Result<DepotSpec> {
    let mut bill: IndexMap<String, i64> = lay.bill().into_iter().collect();
    bill.insert(STARTER_PACK.into(), 1);
    bill.sort_keys();
    let mut spec = DepotSpec::new(bill.keys().cloned().collect());
    for (it, n) in &bill {
        let rate = (*n as f64 / horizon_s).max(1e-4);
        if !rate.is_finite() {
            return Err(Error::Value("horizon_s 太小，无法计算有限的供货速率".into()));
        }
        spec.rates.insert(it.clone(), rate);
    }
    if robots > 0 {
        *spec.rates.entry(ROBOT.into()).or_default() += (robots as f64 / 3600.0).max(1e-4);
    }
    spec.bars = depot_bars(&bill, 1.0);
    spec.limits = bill;
    spec.robots = robots;
    Ok(spec)
}

#[cfg(test)]
mod ground_supply_tests {
    use super::*;

    #[test]
    fn first_launch_can_be_supplied_before_asteroid_equipment_unlocks() {
        let supply = prepare_starter_ground_supply("science", 600.0, 4, "nauvis").unwrap();
        assert_eq!(supply.bill, IndexMap::from([(STARTER_PACK.into(), 1)]));
        assert_eq!(supply.depot.rates[STARTER_PACK], 1.0 / 600.0);
        assert_eq!(supply.depot.robots, 4);
        assert!(supply.exports.is_empty());
        assert_eq!(supply.rockets, 1);
    }

    #[test]
    fn wide_depot_covers_every_provider_chest_with_connected_roboports() {
        let data = crate::rules::gamedata::bundled_space_age();
        let supply = prepare_ground_supply("inner_freighter", 1800.0, 20, "nauvis", &data).unwrap();
        let lay = build_depot(&supply.depot, &data).unwrap();
        let ports: Vec<(f64, f64)> = lay
            .entities
            .iter()
            .filter(|e| e.name == ROBOPORT)
            .map(|e| e.center())
            .collect();
        assert!(ports.len() >= 2, "26-item depot must add relay roboport(s): {ports:?}");
        for w in ports.windows(2) {
            assert!(
                (w[0].0 - w[1].0).abs().max((w[0].1 - w[1].1).abs()) <= ROBOPORT_LINK as f64,
                "depot roboports must link: {w:?}"
            );
        }
        for chest in lay.entities.iter().filter(|e| e.name == PROVIDER) {
            let (cx, cy) = chest.center();
            assert!(
                ports.iter().any(|&(px, py)| (cx - px).abs() <= ROBOPORT_RANGE as f64 && (cy - py).abs() <= ROBOPORT_RANGE as f64),
                "provider chest at ({cx}, {cy}) outside depot roboport coverage {ports:?}"
            );
        }
    }

    #[test]
    fn first_orbital_science_uses_early_assembly_and_routes_crusher_byproducts_out() {
        let data = crate::rules::gamedata::bundled_space_age();
        let layout = science_platform(&data).unwrap();
        let errors = check_platform(&layout, &data);
        assert!(errors.is_empty(), "{errors:?}");
        let (draw, generated) = platform_power(&layout, "nauvis");
        assert!(generated >= draw);
        assert_eq!(layout.bill()["assembling-machine-2"], 1);
        assert!(!layout.bill().contains_key("assembling-machine-3"));
        let recipe = &data.recipes["space-science-pack"];
        let speed = data.machines["assembling-machine-2"].speed;
        assert_eq!(layout.exports["space-science-pack"],
            recipe.products[0].amount * speed / recipe.time);
        for x in [-5, -2, 1] {
            let find = |x| layout.entities.iter().find(|e| e.x == x && e.y == -13).unwrap();
            let (feed, discard) = (find(x), find(x + 1));
            assert_eq!(inserter_ends(feed), ((x, -14), (x, -12)));
            assert_eq!(inserter_ends(discard), ((x + 1, -12), (x + 1, -14)));
            assert!(feed.filter.is_some() && feed.filter == discard.filter);
        }
    }

    #[test]
    fn deep_space_fusion_has_cargo_bootstrap_power_and_two_propellant_buffers() {
        let data = crate::rules::gamedata::bundled_space_age();
        let layout = shattered_dreadnought_platform(&data).unwrap();
        assert!(data.recipes.contains_key("empty-fluoroketone-cold-barrel"));
        let errors = check_platform(&layout, &data);
        assert!(errors.is_empty(), "{errors:?}");
        let ghosts = layout.ghost_spec();
        let railguns: Vec<_> = ghosts["entities"].as_array().unwrap().iter()
            .filter(|entity| entity["n"] == "railgun-turret").collect();
        assert_eq!(railguns.len(), 3);
        for railgun in railguns {
            assert_eq!(railgun["iu"], true);
            assert_eq!(railgun["pt"], json!([
                "huge-metallic-asteroid", "huge-carbonic-asteroid", "huge-oxide-asteroid", "huge-promethium-asteroid",
                "big-metallic-asteroid", "big-carbonic-asteroid", "big-oxide-asteroid",
            ]));
        }
        assert_eq!(ghosts["fusion_startup"]["accumulators"].as_array().unwrap().len(), 48);
        assert_eq!(ghosts["fusion_startup"]["fuel_tanks"].as_array().unwrap().len(), 2);
        assert_eq!(ghosts["throttle"]["limit_km_s"], DEEP_SPACE_SPEED_KM_S);
        assert!(ghosts["throttle"]["relays"].as_array().unwrap().len() >= 1);
        for (tile, fluid) in [
            ((6, 3), COLD_COOLANT),
            ((3, 11), COLD_COOLANT),
            ((-1, 31), "thruster-fuel"),
            ((-7, 31), "thruster-oxidizer"),
            ((5, 27), "water"),
            ((-11, 25), "water"),
        ] {
            assert!(layout.entities.iter().any(|e| e.name == "pipe" && e.tile() == tile
                && super::super::fluids::role_fluid(e).as_deref() == Some(fluid)),
                "missing pipe {fluid} at {tile:?}");
        }
        let cargo = layout.bill();
        assert_eq!(cargo[COLD_COOLANT_BARREL], 20);
        assert_eq!(cargo[FUSION_CELL], 24);
        assert_eq!(cargo["repair-pack"], 200);
        assert_eq!(cargo["cargo-bay"], 7);
        // Pure-vanilla fusion cold-start charge sensor & cell inserter must be within wire reach.
        let pt = |v: &Json| (v[0].as_f64().unwrap(), v[1].as_f64().unwrap());
        let ins_pt = pt(&ghosts["fusion_startup"]["cell_inserter"]);
        let sens_pt = pt(&ghosts["fusion_startup"]["charge_sensor"]);
        assert!(dist(ins_pt, sens_pt) <= 9.0, "fusion charge wire too far: {ins_pt:?} -> {sens_pt:?}");
        // Pure-vanilla 4-combinator PWM thruster throttle must be wired within reach (<= 9.0 tiles).
        let combs = &ghosts["throttle"]["combinators"];
        let tr_pt = pt(&combs["transit"]);
        let gt_pt = pt(&combs["gate"]);
        let ck_pt = pt(&combs["clock"]);
        let md_pt = pt(&combs["modulo"]);
        let pump_pt = pt(&ghosts["throttle"]["pump"]);
        let last_relay = pt(ghosts["throttle"]["relays"].as_array().unwrap().last().unwrap());
        for (label, a, b) in [
            ("relay->transit", last_relay, tr_pt),
            ("transit->gate", tr_pt, gt_pt),
            ("gate->pump", gt_pt, pump_pt),
            ("clock->modulo", ck_pt, md_pt),
            ("clock->gate", ck_pt, gt_pt),
            ("modulo->gate", md_pt, gt_pt),
        ] {
            assert!(dist(a, b) <= 9.0, "PWM throttle wire {label} too far: {a:?} -> {b:?}");
        }
    }

    #[test]
    fn aquilo_cruiser_rocket_turrets_cover_big_and_medium_asteroids() {
        let data = crate::rules::gamedata::bundled_space_age();
        let layout = aquilo_cruiser_platform(&data).unwrap();
        let errors = check_platform(&layout, &data);
        assert!(errors.is_empty(), "{errors:?}");
        let ghosts = layout.ghost_spec();
        let rockets: Vec<_> = ghosts["entities"].as_array().unwrap().iter()
            .filter(|e| e["n"] == "rocket-turret").collect();
        let guns: Vec<_> = ghosts["entities"].as_array().unwrap().iter()
            .filter(|e| e["n"] == "gun-turret").collect();
        assert_eq!(rockets.len(), 5);
        assert_eq!(guns.len(), 6);
        assert!(layout.bill()["piercing-rounds-magazine"] >= 2400);
        for rt in rockets {
            assert_eq!(rt["iu"], true);
            assert_eq!(rt["pt"], json!(DEEP_SPACE_ROCKET_TARGETS));
        }
    }

    #[test]
    fn non_dreadnought_platforms_preserve_throttle_and_layout_invariants() {
        let data = crate::rules::gamedata::bundled_space_age();
        let pt = |v: &Json| (v[0].as_f64().unwrap(), v[1].as_f64().unwrap());
        for (name, expect_limit) in [
            ("science", None),
            ("inner_freighter", Some((INNER_SPEED_KM_S, 900 / INNER_SPEED_KM_S))),
            ("aquilo_cruiser", Some((AQUILO_SPEED_KM_S, 900 / AQUILO_SPEED_KM_S))),
        ] {
            let layout = platform_layout(name, &data).unwrap();
            let errors = check_platform(&layout, &data);
            assert!(errors.is_empty(), "{name}: {errors:?}");
            let ghosts = layout.ghost_spec();
            assert!(ghosts.get("fusion_startup").is_none(), "{name} should not carry fusion_startup");
            if let Some((limit, period)) = expect_limit {
                let th = &ghosts["throttle"];
                assert!(th["pump"].is_array(), "{name} missing throttle pump");
                assert!(th["relays"].as_array().is_some_and(|r| !r.is_empty()), "{name} missing throttle relays");
                assert_eq!(th["limit_km_s"], limit, "{name} speed limit");
                // Same pure-vanilla 4-combinator PWM as the deep-space hull, every hop within wire reach.
                let combs = &th["combinators"];
                assert!(combs.is_object(), "{name} must carry the PWM throttle combinators");
                assert_eq!(combs["cruise_period"], period, "{name} cruise period");
                let (tr, gt, ck, md) = (pt(&combs["transit"]), pt(&combs["gate"]), pt(&combs["clock"]), pt(&combs["modulo"]));
                let pump = pt(&th["pump"]);
                let relay = pt(th["relays"].as_array().unwrap().last().unwrap());
                assert!(dist(relay, (0.0, 0.0)) <= 9.0, "{name} hub->relay wire too far: {relay:?}");
                for (label, a, b) in [
                    ("relay->transit", relay, tr),
                    ("transit->gate", tr, gt),
                    ("gate->pump", gt, pump),
                    ("clock->modulo", ck, md),
                    ("clock->gate", ck, gt),
                    ("modulo->gate", md, gt),
                ] {
                    assert!(dist(a, b) <= 9.0, "{name} PWM throttle wire {label} too far: {a:?} -> {b:?}");
                }
            } else {
                assert!(ghosts.get("throttle").is_none(), "{name} unexpectedly gained throttle spec");
            }
        }
        // Stage 12 inner_freighter must not require automation-3 (purple science, unavailable on Nauvis labs in Stage 12).
        let freighter = inner_freighter_platform(&data).unwrap();
        let fbill = freighter.bill();
        assert!(!fbill.contains_key("assembling-machine-3"));
        assert_eq!(fbill.get("assembling-machine-2"), Some(&1));
        assert!(fbill.get("stone-wall").copied().unwrap_or(0) >= 24);
        assert!(fbill.get("firearm-magazine").copied().unwrap_or(0) >= 2600);
        assert!(fbill.get("repair-pack").copied().unwrap_or(0) >= 100);
        assert_eq!(fbill.get("fast-inserter"), Some(&8));
        let fstores = freighter.hub_stores();
        assert_eq!(fstores.get("firearm-magazine").copied(), Some(2000));
        assert_eq!(fstores.get("repair-pack").copied(), Some(100));
        let fspec = freighter.ghost_spec();
        assert_eq!(fspec["hub_stores"]["firearm-magazine"], 2000);
        assert_eq!(fspec["hub_stores"]["repair-pack"], 100);
        let turret_mags: i64 = freighter
            .entities
            .iter()
            .filter_map(|e| e.ammo.as_ref().filter(|(a, _)| a == "firearm-magazine").map(|(_, n)| *n))
            .sum();
        assert!(turret_mags + fstores["firearm-magazine"] <= fbill["firearm-magazine"]);
        // The cruiser's pump must sit inside the thruster-fuel riser, fed from above and feeding below.
        let cruiser = aquilo_cruiser_platform(&data).unwrap();
        let fuel_at = |x: i64, y: i64| cruiser.entities.iter().any(|e| e.x == x && e.y == y && e.role == "fluid:thruster-fuel");
        let pump = cruiser.entities.iter().find(|e| e.role == "thruster-throttle").unwrap();
        assert_eq!((pump.x, pump.y, pump.w, pump.h), (14, 2, 1, 2));
        assert!(fuel_at(14, 1) && fuel_at(14, 4), "cruiser throttle pump is not spliced into the fuel riser");
    }

    #[test]
    fn armed_hulls_emit_consistent_hub_stores_within_depot_bills() {
        let data = crate::rules::gamedata::bundled_space_age();
        for name in ["inner_freighter", "aquilo_cruiser", "shattered_dreadnought"] {
            let lay = platform_layout(name, &data).unwrap();
            let bill = lay.bill();
            let stores = lay.hub_stores();
            assert!(!stores.is_empty(), "{name} should declare hub_stores");
            assert!(stores.get("repair-pack").copied().unwrap_or(0) >= 100);
            for (item, cnt) in &stores {
                let billed = bill.get(item).copied().unwrap_or(0);
                assert!(
                    *cnt <= billed,
                    "{name}: hub_stores[{item}]={cnt} exceeds bill={billed}"
                );
            }
        }
    }

    #[test]
    fn deep_space_dreadnought_is_narrow_armored_with_expanded_cargo_and_onboard_rockets() {
        let data = crate::rules::gamedata::bundled_space_age();
        let layout = shattered_dreadnought_platform(&data).unwrap();
        let errors = check_platform(&layout, &data);
        assert!(errors.is_empty(), "{errors:?}");
        // Narrow hull (<= 28 tiles wide, vs old 53-tile winged hull) slashes asteroid cross-section.
        let min_x = layout.tiles.iter().map(|t| t.0).min().unwrap();
        let max_x = layout.tiles.iter().map(|t| t.0).max().unwrap();
        assert!(max_x - min_x + 1 <= 28, "hull too wide: {min_x}..={max_x}");
        // 7 cargo bays orthogonally connected to hub (59 + 140 = 199 slots).
        let bays: Vec<_> = layout.entities.iter().filter(|e| e.name == "cargo-bay").collect();
        assert_eq!(bays.len(), 7);
        let bay_tiles: HashSet<Tile> = bays.iter().flat_map(|b| b.tiles()).collect();
        let mut reached: HashSet<Tile> = box_tiles(-HUB_HALF, -HUB_HALF, HUB_HALF, HUB_HALF).into_iter().collect();
        let mut stack: Vec<Tile> = reached.iter().copied().collect();
        while let Some((x, y)) = stack.pop() {
            for nb in [(x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)] {
                if bay_tiles.contains(&nb) && reached.insert(nb) {
                    stack.push(nb);
                }
            }
        }
        assert!(bay_tiles.is_subset(&reached), "every cargo-bay must link orthogonally to hub");
        // Advanced propellant + onboard rocket production + coupled reprocessing chain.
        for recipe in [
            "advanced-thruster-fuel",
            "advanced-thruster-oxidizer",
            "advanced-carbonic-asteroid-crushing",
            "advanced-oxide-asteroid-crushing",
            "metallic-asteroid-reprocessing",
            "oxide-asteroid-reprocessing",
            "coal-synthesis",
            "explosives",
            "rocket",
        ] {
            assert!(
                layout.entities.iter().any(|e| e.recipe.as_deref() == Some(recipe)),
                "missing onboard recipe {recipe}"
            );
        }
        // Throttle circuit relay chain hops must all stay within wire reach (<= 9.0 tiles).
        let ghosts = layout.ghost_spec();
        let relays = ghosts["throttle"]["relays"].as_array().unwrap();
        let pump = ghosts["throttle"]["pump"].as_array().unwrap();
        let mut prev = (0.0_f64, 0.0_f64);
        for r in relays {
            let cur = (r[0].as_f64().unwrap(), r[1].as_f64().unwrap());
            assert!(dist(prev, cur) <= 9.0, "relay hop too far: {prev:?} -> {cur:?}");
            prev = cur;
        }
        let pump_pt = (pump[0].as_f64().unwrap(), pump[1].as_f64().unwrap());
        assert!(dist(prev, pump_pt) <= 9.0, "last relay to pump too far: {prev:?} -> {pump_pt:?}");
        // Dual-bow collectors + East-South oxide collector, ALL 3 circuit-filtered via native combinators.
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("ice-melting")).count(), 2);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("oxide-asteroid-crushing")).count(), 2);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("advanced-oxide-asteroid-crushing")).count(), 1);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("advanced-carbonic-asteroid-crushing")).count(), 2);
        let cf = ghosts["collector_filters"].as_array().unwrap();
        assert_eq!(cf.len(), 3);
        assert_eq!(cf[0]["chunks"], json!(["metallic-asteroid-chunk", "oxide-asteroid-chunk", "carbonic-asteroid-chunk"]));
        assert_eq!(cf[1]["chunks"], json!(["carbonic-asteroid-chunk"]));
        assert_eq!(cf[2]["chunks"], json!(["oxide-asteroid-chunk"]));
        assert!(ghosts["propellant_gates"]["fuel_inserter"].is_array());
        assert!(ghosts["propellant_gates"]["oxidizer_inserter"].is_array());
        assert!(ghosts["propellant_gates"]["coal_inserter"].is_array());
        assert!(ghosts["propellant_gates"]["east_basic_overflow"].is_array());
        assert!(ghosts["propellant_gates"]["basic_carbonic_gate"].is_array());
        assert!(ghosts["propellant_gates"]["repro"]["intake"].is_array());
        assert_eq!(ghosts["propellant_gates"]["gun_ammo_backup"]["inserters"].as_array().unwrap().len(), 3);
        // Rocket turrets must retain all 6 targets (3 big + 3 medium) and sit aft of forward guns so railguns kill big/huge first.
        let rockets: Vec<_> = ghosts["entities"].as_array().unwrap().iter()
            .filter(|e| e["n"] == "rocket-turret").collect();
        assert_eq!(rockets.len(), 3);
        for rt in rockets {
            assert_eq!(rt["iu"], true);
            assert_eq!(rt["pt"], json!(DEEP_SPACE_ROCKET_TARGETS));
            assert!(rt["y"].as_f64().unwrap() >= -9.0, "front rocket turret should stay aft of railgun lead zone");
        }
        // Every underground-belt input must be fed strictly from behind (aligned belt/ug) or by an inserter drop — never side-loaded!
        let by_tile: HashMap<Tile, &Entity> = layout.entities.iter().map(|e| (e.tile(), e)).collect();
        let ins_drops: HashSet<Tile> = layout.entities.iter()
            .filter(|e| INSERTERS.contains(&e.name.as_str()))
            .map(|e| inserter_ends(e).1)
            .collect();
        for e in layout.entities.iter().filter(|e| e.ug.as_deref() == Some("input")) {
            let behind = add1(e.tile(), super::super::base::opposite(e.d));
            let fed_behind = by_tile.get(&behind).is_some_and(|b| {
                (b.name.ends_with("transport-belt") || b.name.ends_with("underground-belt")) && b.d == e.d
            });
            assert!(
                fed_behind || ins_drops.contains(&e.tile()),
                "underground input {}@{},{} d={} is not fed from behind or inserter (side-load trap!)",
                e.name, e.x, e.y, e.d
            );
            let max_span = if e.name == "fast-underground-belt" { 7 } else { 5 };
            let paired = (1..=max_span).any(|step| {
                let p = super::super::base::add(e.tile(), e.d, step);
                by_tile.get(&p).is_some_and(|o| o.name == e.name && o.d == e.d && o.ug.as_deref() == Some("output"))
            });
            assert!(paired, "unpaired underground input {}@{},{} d={}", e.name, e.x, e.y, e.d);
        }
    }

    #[test]
    fn travelling_platforms_send_returned_chunks_off_the_hull() {
        let data = crate::rules::gamedata::bundled_space_age();
        for name in ["inner_freighter", "aquilo_cruiser", "shattered_dreadnought"] {
            let layout = platform_layout(name, &data).unwrap();
            let errors = check_platform(&layout, &data);
            assert!(errors.is_empty(), "{name}: {errors:?}");
            let dumpers: Vec<_> = layout.entities.iter().filter(|e| e.role == "dump").collect();
            assert_eq!(dumpers.len(), 3, "{name}");
            for dumper in dumpers {
                let (belt, outside) = inserter_ends(dumper);
                assert!(!layout.tiles.contains(&outside), "{name}: {outside:?}");
                assert!(layout.entities.iter().any(|e| e.name == "transport-belt" && e.tile() == belt));
                let outlet = add1(belt, dumper.d);
                let arm = layout.entities.iter().find(|e| e.tile() == outlet).unwrap();
                assert_eq!(arm.name, "inserter");
                assert_eq!(arm.filter, dumper.filter);
                let (crusher, _) = inserter_ends(arm);
                assert!(layout.entities.iter().any(|e| e.name == "crusher" && e.tiles().any(|t| t == crusher)));
            }
        }
    }

    #[test]
    fn counts_exclude_builtin_foundation_and_do_not_send_ground_robots_to_orbit() {
        let lay = PlatformLayout {
            tiles: vec![(-5, -5), (4, 4), (5, 0), (-6, 0)],
            ..Default::default()
        };
        let spec = ground_depot_spec(&lay, 7200.0, 12).unwrap();
        assert_eq!(spec.limits[FOUNDATION], 2);
        assert_eq!(spec.limits[STARTER_PACK], 1);
        assert!(!spec.items.iter().any(|item| item == ROBOT));
        assert!(!spec.limits.contains_key(ROBOT));
        assert_eq!(spec.rates[FOUNDATION], 2.0 / 7200.0);
        assert_eq!(spec.rates[ROBOT], 12.0 / 3600.0);
        assert_eq!(spec.robots, 12);
        assert_eq!(spec.bars[STARTER_PACK], 1);
        assert_eq!(rockets_for(&spec.limits), 2);

        let dormant = ground_depot_spec(&lay, 1e8, 0).unwrap();
        assert!(!dormant.rates.contains_key(ROBOT));
        assert_eq!(dormant.rates[FOUNDATION], 1e-4);
    }

    #[test]
    fn invalid_horizons_and_robot_counts_fail_before_layout_generation() {
        let data = crate::rules::gamedata::bundled_space_age();
        for horizon in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
            assert!(prepare_ground_supply("basic", horizon, 10, "nauvis", &data).is_err());
        }
        assert!(prepare_ground_supply("basic", 3600.0, -1, "nauvis", &data).is_err());
    }

    #[test]
    fn export_depot_builds_vanilla_provider_chests_spoilage_and_aquilo_heat() {
        let data = crate::rules::gamedata::bundled_space_age();

        // 1) Vulcanus/Fulgora non-perishable export depot: buffers >= 1 full rocket cap.
        let mut fulgora_spec = ExportDepotSpec {
            items: vec!["electromagnetic-science-pack".into(), "holmium-plate".into()],
            limits: IndexMap::from([
                ("electromagnetic-science-pack".into(), 500),
                ("holmium-plate".into(), 200),
            ]),
            ..Default::default()
        };
        let fulg = build_export_depot(&fulgora_spec, &data).unwrap();
        assert!(fulg.collisions().is_empty());
        assert_eq!(fulg.info["kind"], json!("export_depot"));
        assert_eq!(fulg.info["share_inputs"], json!(true));
        assert_eq!(fulg.entities.iter().filter(|e| e.name == PROVIDER).count(), 2);
        assert_eq!(fulg.entities.iter().filter(|e| e.name == ROBOPORT).count(), 1);
        assert!(!fulg.entities.iter().any(|e| e.name == "requester-chest"));
        let bars: Vec<Option<i64>> = fulg
            .entities
            .iter()
            .filter(|e| e.name == PROVIDER)
            .map(|e| e.bar)
            .collect();
        assert_eq!(bars, vec![Some(5), Some(10)], "science=5 stacks(1000), holmium=10 stacks(1000)");
        assert!(super::super::base::check_power(&fulg, &data, &[]).ok());

        // 2) Gleba perishable agricultural-science-pack export depot: tight bar + spoilage purge.
        let gleba_spec = ExportDepotSpec {
            items: vec!["agricultural-science-pack".into()],
            limits: IndexMap::from([("agricultural-science-pack".into(), 500)]),
            ..Default::default()
        };
        let gleba = build_export_depot(&gleba_spec, &data).unwrap();
        assert!(gleba.collisions().is_empty());
        let gchest = gleba.entities.iter().find(|e| e.name == PROVIDER).unwrap();
        assert_eq!(gchest.bar, Some(3), "500 agri packs -> 3 stacks (600) fresh buffer");
        assert!(gleba.entities.iter().any(|e| e.filter.as_deref() == Some("spoilage")));
        assert!(gleba.entities.iter().any(|e| e.name == "steel-chest" && e.role == "spoilage"));

        // 3) Aquilo cryogenic-science-pack export depot: heated with heat-pipes.
        fulgora_spec.items = vec!["cryogenic-science-pack".into()];
        fulgora_spec.limits = IndexMap::from([("cryogenic-science-pack".into(), 500)]);
        fulgora_spec.aquilo_heat = true;
        let aquilo = build_export_depot(&fulgora_spec, &data).unwrap();
        assert!(aquilo.collisions().is_empty());
        assert!(aquilo.entities.iter().any(|e| e.name == "heat-pipe"));
        assert!(super::super::base::check_power(&aquilo, &data, &[]).ok());
    }
}
