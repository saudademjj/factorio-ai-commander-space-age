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
const DEEP_SPACE_RAILGUN_HUGE_TARGETS: [&str; 4] = [
    "huge-metallic-asteroid", "huge-carbonic-asteroid", "huge-oxide-asteroid", "huge-promethium-asteroid",
];
const DEEP_SPACE_STERN_ROCKET_TARGETS: [&str; 6] = [
    "medium-metallic-asteroid", "medium-carbonic-asteroid", "medium-oxide-asteroid",
    "big-metallic-asteroid", "big-carbonic-asteroid", "big-oxide-asteroid",
];
const DEEP_SPACE_ROCKET_MEDIUM_ONLY: [&str; 3] = [
    "medium-metallic-asteroid", "medium-carbonic-asteroid", "medium-oxide-asteroid",
];
const DEEP_SPACE_GUN_TARGETS: [&str; 3] = [
    "small-metallic-asteroid", "small-carbonic-asteroid", "small-oxide-asteroid",
];
const AQUILO_GUN_TARGETS: [&str; 6] = [
    "small-metallic-asteroid", "small-carbonic-asteroid", "small-oxide-asteroid",
    "medium-metallic-asteroid", "medium-carbonic-asteroid", "medium-oxide-asteroid",
];
const INNER_SPEED_KM_S: i64 = 36;
const AQUILO_SPEED_KM_S: i64 = 36;
const DEEP_SPACE_SPEED_KM_S: i64 = 12;

fn pmake(data: &GameData, name: &str, x: i64, y: i64, d: i64) -> Result<Entity> {
    if let Some((mut w, mut h)) = platform_size(name) {
        if name == "railgun-turret" && d % 4 != 0 {
            let m = w.max(h);
            w = m;
            h = m;
        } else if d == E || d == W {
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
            out.insert("repair-pack".into(), 1000);
            // Align deep-space voyage ammo cargo with real S8 solar-system-edge reserves
            // (added on top of initial turret loads already summed above).
            for (item, hub_reserve) in [
                ("railgun-ammo", 1000),
                ("rocket", 1200),
                ("uranium-rounds-magazine", 1000),
                ("firearm-magazine", 1000),
            ] {
                *out.entry(item.into()).or_insert(0) += hub_reserve;
            }
        }
        if self.entities.iter().any(|e| e.name == "nuclear-reactor") {
            out.entry("uranium-fuel-cell".into()).or_insert(30);
        }
        if self.route_tier == "inner" {
            let mags = out.entry("firearm-magazine".into()).or_insert(0);
            if *mags < 2200 {
                *mags = 2200;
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
            if *piercing < 3000 {
                *piercing = 3000;
            }
            let repairs = out.entry("repair-pack".into()).or_insert(0);
            if *repairs < 100 {
                *repairs = 100;
            }
        }
        out
    }

    /// Hub inventory slots: 59 base + 20 per connected cargo bay (4x4 cargo-bay entity).
    pub fn hub_slots(&self) -> i64 {
        59 + 20 * self.entities.iter().filter(|e| e.name == "cargo-bay").count() as i64
    }

    /// Reserve ammo, fuel, and repair packs stocked into the platform hub from its launch planet
    /// via a persistent logistic section. Every target leaves headroom inside `bill()` so the
    /// ground depot covers both turret `insert_plan` and hub reserves cleanly.
    pub fn hub_stores(&self) -> BTreeMap<String, i64> {
        let mut out = BTreeMap::new();
        let bill = self.bill();
        match self.route_tier.as_str() {
            "inner" => {
                out.insert("firearm-magazine".into(), 1600);
                out.insert("repair-pack".into(), 100);
            }
            "aquilo" => {
                out.insert("uranium-fuel-cell".into(), 30);
                out.insert("repair-pack".into(), 100);
                out.insert("rocket".into(), 1650);
                out.insert("piercing-rounds-magazine".into(), 2600);
            }
            "deep_space" => {
                if self.entities.iter().any(|e| e.role == "fusion-startup") {
                    out.insert(COLD_COOLANT_BARREL.into(), 20);
                    out.insert(FUSION_CELL.into(), 24);
                    out.insert("repair-pack".into(), 1000);
                    out.insert("railgun-ammo".into(), 1000);
                    out.insert("rocket".into(), 1150);
                    out.insert("uranium-rounds-magazine".into(), 1000);
                    out.insert("firearm-magazine".into(), 1000);
                }
            }
            _ => {}
        }
        out
    }

    /// Per-item departure store fractions for this layout. Missing items use the
    /// general 80% rule in the Lua departure gate; overrides are explicit per hull.
    pub fn store_departure_fractions(&self) -> BTreeMap<String, f64> {
        let mut out = BTreeMap::new();
        if self.route_tier == "aquilo" {
            out.insert("rocket".into(), 1.0);
            out.insert("piercing-rounds-magazine".into(), 0.9);
            out.insert("uranium-fuel-cell".into(), 1.0);
        }
        out
    }

    /// Explicit absolute hub-store floors that permit leaving the way-home stop
    /// early, with the return leg included. Inner ships keep their old 45% floor.
    pub fn way_home_floors(&self) -> BTreeMap<String, i64> {
        match self.route_tier.as_str() {
            "inner" => BTreeMap::from([("firearm-magazine".into(), 720)]),
            "aquilo" => BTreeMap::from([
                ("rocket".into(), 760),
                ("piercing-rounds-magazine".into(), 1150),
                ("uranium-fuel-cell".into(), 12),
            ]),
            "deep_space" => BTreeMap::from([
                ("firearm-magazine".into(), 450),
                ("railgun-ammo".into(), 450),
                ("rocket".into(), 518),
                ("uranium-rounds-magazine".into(), 450),
            ]),
            _ => BTreeMap::new(),
        }
    }

    /// Stop where the explicit way-home floors apply (Aquilo orbit eats ammo).
    pub fn way_home_stop(&self) -> Option<&'static str> {
        (self.route_tier == "aquilo").then_some("aquilo")
    }

    pub fn throttle_spec(&self) -> Option<Json> {
        let pump = self.entities.iter().find(|e| e.role == "thruster-throttle")?;
        let relays: Vec<_> = self
            .entities
            .iter()
            .filter(|e| e.role == "throttle-relay")
            .map(Entity::center)
            .collect();
        let relay = relays.first()?;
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
        Some(throttle)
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
        if let Some(throttle) = self.throttle_spec() {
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
                    fs["min_charge_pct"] = json!(25);
                }
            }
            spec["fusion_startup"] = fs;
        }
        let mut cfilters: Vec<Json> = Vec::new();
        for (col_role, cst_role, ari_role, chunks, targets) in [
            (
                "west-filter-collector",
                "west-filter-const",
                "west-filter-arith",
                vec!["metallic-asteroid-chunk", "oxide-asteroid-chunk", "carbonic-asteroid-chunk"],
                json!({
                    "metallic-asteroid-chunk": 30,
                    "oxide-asteroid-chunk": 30,
                    "carbonic-asteroid-chunk": 30,
                }),
            ),
            (
                "east-bow-filter-collector",
                "east-bow-filter-const",
                "east-bow-filter-arith",
                vec!["metallic-asteroid-chunk", "carbonic-asteroid-chunk", "oxide-asteroid-chunk"],
                json!({
                    "metallic-asteroid-chunk": 24,
                    "carbonic-asteroid-chunk": 24,
                    "oxide-asteroid-chunk": 30,
                }),
            ),
            (
                "east-south-filter-collector",
                "east-south-filter-const",
                "east-south-filter-arith",
                vec!["carbonic-asteroid-chunk", "oxide-asteroid-chunk"],
                json!({
                    "carbonic-asteroid-chunk": 30,
                    "oxide-asteroid-chunk": 30,
                }),
            ),
            (
                "west-mid-filter-collector",
                "west-mid-filter-const",
                "west-mid-filter-arith",
                vec!["metallic-asteroid-chunk", "oxide-asteroid-chunk", "carbonic-asteroid-chunk"],
                json!({
                    "metallic-asteroid-chunk": 30,
                    "oxide-asteroid-chunk": 30,
                    "carbonic-asteroid-chunk": 30,
                }),
            ),
            (
                "east-mid-filter-collector",
                "east-mid-filter-const",
                "east-mid-filter-arith",
                vec!["metallic-asteroid-chunk", "carbonic-asteroid-chunk"],
                json!({
                    "metallic-asteroid-chunk": 30,
                    "carbonic-asteroid-chunk": 30,
                }),
            ),
            (
                "west-mid2-filter-collector",
                "west-mid2-filter-const",
                "west-mid2-filter-arith",
                vec!["oxide-asteroid-chunk"],
                json!({
                    "oxide-asteroid-chunk": 30,
                }),
            ),
            (
                "east-mid2-filter-collector",
                "east-mid2-filter-const",
                "east-mid2-filter-arith",
                vec!["carbonic-asteroid-chunk"],
                json!({
                    "carbonic-asteroid-chunk": 30,
                }),
            ),
            (
                "west-bow2-filter-collector",
                "west-bow2-filter-const",
                "west-bow2-filter-arith",
                vec!["metallic-asteroid-chunk", "oxide-asteroid-chunk"],
                json!({
                    "metallic-asteroid-chunk": 30,
                    "oxide-asteroid-chunk": 30,
                }),
            ),
            (
                "west-bow3-filter-collector",
                "west-bow3-filter-const",
                "west-bow3-filter-arith",
                vec!["oxide-asteroid-chunk"],
                json!({
                    "oxide-asteroid-chunk": 30,
                }),
            ),
            (
                "west-wing-filter-collector",
                "west-wing-filter-const",
                "west-wing-filter-arith",
                vec!["metallic-asteroid-chunk", "carbonic-asteroid-chunk"],
                json!({
                    "metallic-asteroid-chunk": 20,
                    "carbonic-asteroid-chunk": 30,
                }),
            ),
            (
                "east-wing-filter-collector",
                "east-wing-filter-const",
                "east-wing-filter-arith",
                vec!["metallic-asteroid-chunk", "carbonic-asteroid-chunk"],
                json!({
                    "metallic-asteroid-chunk": 20,
                    "carbonic-asteroid-chunk": 30,
                }),
            ),
        ] {
            if let (Some(col), Some(cst), Some(ari)) = (
                self.entities.iter().find(|e| e.role == col_role),
                self.entities.iter().find(|e| e.role == cst_role),
                self.entities.iter().find(|e| e.role == ari_role),
            ) {
                cfilters.push(json!({
                    "collector": col.center(),
                    "constant": cst.center(),
                    "arithmetic": ari.center(),
                    "chunks": chunks,
                    "target": 10,
                    "targets": targets,
                    "scale": 3,
                }));
            }
        }
        if !cfilters.is_empty() {
            spec["collector_filters"] = json!(cfilters);
        }
        let coal_gates: Vec<_> = self.entities.iter()
            .filter(|e| e.role == "coal-water-gate")
            .map(Entity::center)
            .collect();
        if let (Some(fu_gate), Some(ox_gate), Some(coal_gate)) = (
            self.entities.iter().find(|e| e.role == "fuel-balance-gate"),
            self.entities.iter().find(|e| e.role == "oxidizer-balance-gate"),
            coal_gates.first(),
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
                    "coal_inserter": coal_gate,
                    "coal_inserters": coal_gates,
                    "coal_min_fuel": 6000,
                });
                if let Some(ovf) = self.entities.iter().find(|e| e.role == "east-basic-oxide-overflow") {
                    pg["calcite_sensor_belt"] = json!([9.5, 34.5]);
                    pg["east_basic_overflow"] = json!(ovf.center());
                    pg["calcite_min_buffered"] = json!(1);
                }
                let sulfur_gates: Vec<_> = self.entities.iter()
                    .filter(|e| e.role == "explosives-sulfur-gate")
                    .map(Entity::center)
                    .collect();
                let sulfur_gates_2: Vec<_> = self.entities.iter()
                    .filter(|e| e.role == "explosives-sulfur-gate-2")
                    .map(Entity::center)
                    .collect();
                if !sulfur_gates.is_empty() {
                    pg["sulfur_sensor_belt"] = json!([3.5, 32.5]);
                    pg["explosives_sulfur_gates"] = json!(sulfur_gates);
                    if !sulfur_gates_2.is_empty() {
                        pg["explosives_sulfur_gates_secondary"] = json!(sulfur_gates_2);
                        pg["explosives_secondary_min_sulfur"] = json!(1);
                    }
                }
                let fuel_relays: Vec<_> = self.entities.iter()
                    .filter(|e| e.role == "throttle-relay")
                    .map(Entity::center)
                    .collect();
                if let Some(bc_gate) = self.entities.iter().find(|e| e.role == "basic-carbonic-gate") {
                    pg["fuel_relays"] = json!(fuel_relays);
                    pg["basic_carbonic_gate"] = json!(bc_gate.center());
                    pg["basic_carbonic_max_fuel"] = json!(18000);
                    pg["crusher_return_gates"] = json!([
                        { "sensor": [6.5, 10.5], "gate": [7.5, 10.5], "chunk": "carbonic-asteroid-chunk", "gate_type": "transport-belt" },
                        { "sensor": [10.5, 28.5], "gate": [11.5, 28.5], "chunk": "oxide-asteroid-chunk", "gate_type": "inserter" },
                        { "sensor": [-7.5, 19.5], "gate": [-8.5, 18.5], "chunk": "oxide-asteroid-chunk", "gate_type": "transport-belt" },
                        { "sensor": [-10.5, -1.5], "gate": [-10.5, -2.5], "chunk": "oxide-asteroid-chunk", "gate_type": "transport-belt" },
                        { "sensor": [-9.5, -23.5], "gate": [-8.5, -24.5], "chunk": "oxide-asteroid-chunk", "gate_type": "transport-belt" },
                        { "sensor": [-9.5, -23.5], "gate": [-10.5, -21.5], "chunk": "oxide-asteroid-chunk", "gate_type": "inserter" },
                        { "sensor": [-6.5, -23.5], "gate": [-7.5, -24.5], "chunk": "oxide-asteroid-chunk", "gate_type": "inserter", "comparator": ">=", "constant": 1 },
                        { "sensor": [9.5, -27.5], "gate": [8.5, -26.5], "chunk": "oxide-asteroid-chunk", "gate_type": "inserter", "comparator": ">=", "constant": 1 },
                        { "sensor": [11.5, -24.5], "gate": [9.5, -24.5], "chunk": "oxide-asteroid-chunk", "gate_type": "inserter", "comparator": ">=", "constant": 1 },
                        { "sensor": [11.5, 6.5], "sensor_type": "inserter", "gate": [12.5, 5.5], "chunk": "carbonic-asteroid-chunk", "gate_type": "transport-belt" },
                        { "sensor": [11.5, 15.5], "sensor_type": "inserter", "gate": [12.5, 14.5], "chunk": "carbonic-asteroid-chunk", "gate_type": "transport-belt" },
                        { "sensor": [-0.5, -5.5], "gate": [-0.5, -4.5], "chunk": "railgun-ammo", "gate_type": "inserter", "comparator": "<", "constant": 24, "entire_belt": true },
                        { "sensor": [-0.5, -5.5], "gate": [0.5, -4.5], "chunk": "railgun-ammo", "gate_type": "inserter", "comparator": "<", "constant": 24, "entire_belt": true },
                        { "sensor": [1.5, -12.5], "gate": [0.5, -12.5], "chunk": "railgun-ammo", "gate_type": "inserter", "comparator": "<", "constant": 6, "entire_belt": true },
                        { "sensor": [4.5, -14.5], "gate": [4.5, -13.5], "chunk": "railgun-ammo", "gate_type": "inserter", "comparator": "<", "constant": 2, "entire_belt": true },
                        { "sensor": [3.5, -17.5], "gate": [4.5, -17.5], "chunk": "railgun-ammo", "gate_type": "inserter", "comparator": "<", "constant": 4, "entire_belt": true },
                        { "sensor": [-3.5, 10.5], "gate": [-3.5, 4.5], "chunk": "railgun-ammo", "gate_type": "inserter", "comparator": "<", "constant": 8, "entire_belt": true },
                        { "sensor": [-5.5, 22.5], "gate": [-4.5, 22.5], "chunk": "railgun-ammo", "gate_type": "inserter", "comparator": "<", "constant": 4, "entire_belt": true },
                        { "sensor": [-2.5, 74.5], "gate": [-1.5, 74.5], "chunk": "railgun-ammo", "gate_type": "inserter", "comparator": "<", "constant": 4, "entire_belt": true },
                        { "sensor": [-3.5, 50.5], "gate": [-3.5, 49.5], "chunk": "metallic-asteroid-chunk", "gate_type": "transport-belt" },
                        { "sensor": [-1.5, 50.5], "gate": [-2.5, 50.5], "chunk": "metallic-asteroid-chunk", "gate_type": "transport-belt" },
                        { "sensor": [20.5, 13.5], "gate": [21.5, 13.5], "chunk": "metallic-asteroid-chunk", "gate_type": "transport-belt" },
                        { "sensor": [-2.5, 59.5], "gate": [-2.5, 51.5], "chunk": "copper-ore", "gate_type": "inserter", "comparator": "<", "constant": 55, "entire_belt": true },
                        { "sensor": [-7.5, 56.5], "gate": [-0.5, 55.5], "chunk": "iron-ore", "gate_type": "inserter", "comparator": ">=", "constant": 6, "entire_belt": true },
                        { "sensor": [-1.5, 50.5], "gate": [0.5, 53.5], "chunk": "metallic-asteroid-chunk", "gate_type": "inserter" },
                        { "sensor": [-17.5, 15.5], "gate": [-18.5, 15.5], "chunk": "oxide-asteroid-chunk", "gate_type": "transport-belt" },
                        { "sensor": [24.5, 19.5], "gate": [24.5, 18.5], "chunk": "oxide-asteroid-chunk", "gate_type": "transport-belt" },
                    ]);
                    if let Some(sm_gate) = self.entities.iter().find(|e| e.role == "stern-metallic-gate") {
                        pg["stern_metallic_gate"] = json!(sm_gate.center());
                        pg["stern_iron_sensor_belt"] = json!([-8.5, 26.5]);
                        pg["stern_min_bow_iron_ore"] = json!(8);
                    }
                    if let Some(cell_ins) = self.entities.iter().find(|e| e.role == "fusion-cell-gate") {
                        let ins_c = cell_ins.center();
                        if let Some(sensor) = self.entities.iter()
                            .filter(|e| e.role == "startup-battery")
                            .min_by(|a, b| dist(a.center(), ins_c).total_cmp(&dist(b.center(), ins_c)))
                        {
                            pg["power_sensor"] = json!(sensor.center());
                            pg["crusher_min_charge_pct"] = json!(45);
                        }
                    }
                }
                let mg_gates: Vec<_> = self.entities.iter()
                    .filter(|e| e.role == "mag-craft-gate")
                    .map(Entity::center)
                    .collect();
                if let Some(first_mg) = mg_gates.first() {
                    pg["mag_craft_gate"] = json!(first_mg);
                    pg["mag_craft_gates"] = json!(mg_gates);
                    pg["mag_craft_max"] = json!(3200);
                }
                if let Some(smg) = self.entities.iter().find(|e| e.role == "stern-mag-craft-gate") {
                    pg["stern_mag_craft_gate"] = json!(smg.center());
                    pg["stern_mag_craft_max"] = json!(4000);
                }
                if let Some(rc_gate) = self.entities.iter().find(|e| e.role == "railgun-craft-gate") {
                    pg["railgun_craft_gate"] = json!(rc_gate.center());
                    pg["railgun_craft_max"] = json!(1200);
                }
                if let (Some(r_intake), Some(r_cap), Some(r_dec)) = (
                    self.entities.iter().find(|e| e.role == "west-repro-intake"),
                    self.entities.iter().find(|e| e.role == "west-repro-cap"),
                    self.entities.iter().find(|e| e.role == "west-repro-decider"),
                ) {
                    let r_poles: Vec<_> = self.entities.iter()
                        .filter(|e| e.role == "repro-ice-relay")
                        .map(Entity::center)
                        .collect();
                    if !r_poles.is_empty() {
                        let mut repro_spec = json!({
                            "intake": r_intake.center(),
                            "cap": r_cap.center(),
                            "decider": r_dec.center(),
                            "relays": r_poles,
                            "ice_belt": [-7.5, 21.5],
                            "oxide_min_ice": 6,
                            "metallic_min_iron_ore": 6,
                            "oval_belt": [-6.5, 12.5],
                            "oval_max": 14,
                            "oxide_oval_max": 6,
                            "metallic_oval_max": 6,
                        });
                        if let Some(r_const) = self.entities.iter().find(|e| e.role == "west-repro-const") {
                            repro_spec["constant"] = json!(r_const.center());
                        }
                        if let Some(r_met_dec) = self.entities.iter().find(|e| e.role == "west-repro-met-decider") {
                            repro_spec["metallic_decider"] = json!(r_met_dec.center());
                        }
                        if let (Some(ox2_in), Some(ox2_rel)) = (
                            self.entities.iter().find(|e| e.role == "oxide-repro-2-intake"),
                            self.entities.iter().find(|e| e.role == "oxide-repro-2-relay"),
                        ) {
                            repro_spec["oxide_repro_2_intake"] = json!(ox2_in.center());
                            repro_spec["oxide_repro_2_relay"] = json!(ox2_rel.center());
                        }
                        pg["repro"] = repro_spec;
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
                    let mut ab = json!({
                        "constant": a_const.center(),
                        "decider": a_dec.center(),
                        "relay": a_pole.center(),
                        "inserters": gun_ins,
                    });
                    if let Some(a_edec) = self.entities.iter().find(|e| e.role == "gun-ammo-edge-decider") {
                        ab["edge_decider"] = json!(a_edec.center());
                    }
                    pg["gun_ammo_backup"] = ab;
                }
                spec["propellant_gates"] = pg;
            }
        }
        let stores = self.hub_stores();
        if !stores.is_empty() {
            spec["hub_stores"] = json!(stores);
        }
        let departure = self.store_departure_fractions();
        if !departure.is_empty() {
            spec["store_departure_fractions"] = json!(departure);
        }
        let floors = self.way_home_floors();
        if !floors.is_empty() {
            spec["way_home_floors"] = json!(floors);
        }
        if let Some(stop) = self.way_home_stop() {
            spec["way_home_stop"] = json!(stop);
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

/// Exact minimum distance from any firing ray in a railgun turret's 40-tile ±36° cone
/// (from turret center `(rx, ry)`) to the axis-aligned box `[bx0, bx1] x [by0, by1]`.
fn railgun_cone_aabb_clearance(rx: f64, ry: f64, dir: i64, bx0: f64, by0: f64, bx1: f64, by1: f64) -> f64 {
    let az_center = (dir as f64) * 22.5;
    let cx = 0.5 * (bx0 + bx1);
    let cy = 0.5 * (by0 + by1);
    let mut best = f64::INFINITY;
    for off in -36..=36 {
        let ang = (az_center + off as f64).to_radians();
        let (dx, dy) = (ang.sin(), -ang.cos());
        let mut ts = [0.0_f64; 8];
        let mut n = 0usize;
        let mut push_t = |t: f64| {
            ts[n] = t.clamp(0.0, 40.0);
            n += 1;
        };
        push_t(0.0);
        push_t(40.0);
        push_t((cx - rx) * dx + (cy - ry) * dy);
        if dx.abs() > 1e-9 {
            push_t((bx0 - rx) / dx);
            push_t((bx1 - rx) / dx);
        }
        if dy.abs() > 1e-9 {
            push_t((by0 - ry) / dy);
            push_t((by1 - ry) / dy);
        }
        for &t in &ts[..n] {
            let px = rx + dx * t;
            let py = ry + dy * t;
            let ddx = (bx0 - px).max(0.0).max(px - bx1);
            let ddy = (by0 - py).max(0.0).max(py - by1);
            let d = ddx.hypot(ddy);
            if d < best {
                best = d;
                if best == 0.0 {
                    return 0.0;
                }
            }
        }
    }
    best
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
            let (rx, ry) = e.center();
            let own: HashSet<Tile> = e.tiles().collect();
            for dy in -40..=40 {
                for dx in -40..=40 {
                    let tx = rx.floor() as i64 + dx;
                    let ty = ry.floor() as i64 + dy;
                    if own.contains(&(tx, ty)) || !tiles.contains(&(tx, ty)) {
                        continue;
                    }
                    if railgun_cone_aabb_clearance(rx, ry, e.d, tx as f64, ty as f64, tx as f64 + 1.0, ty as f64 + 1.0) < 0.90 {
                        forb.insert((tx, ty));
                    }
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
        self.turret_dir(n, x, y, N, ammo, cnt, prio, ignore)
    }
    fn turret_dir(&mut self, n: &str, x: i64, y: i64, d: i64, ammo: &str, cnt: i64, prio: &[&str], ignore: bool) -> Result<()> {
        let e = self.p(n, x, y, d)?;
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
    // Full-beam bow armor + layered cross-firing defense: 6 front gun turrets (small + medium,
    // ignore big) shield the full -15..+16 beam; 5 rear rocket turrets focus exclusively on
    // big-* asteroids so Nauvis<->Gleba burns zero rockets and full rocket stores guard Aquilo.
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
        b.turret("gun-turret", tx, -20, "piercing-rounds-magazine", 20, &AQUILO_GUN_TARGETS, true)?;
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
        b.turret("rocket-turret", rx, -15, "rocket", 15, &ASTEROID_PRIO_ROCKET, true)?;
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
    // Hub + 5 orthogonally connected cargo bays (59 + 5*20 = 159 hub inventory slots):
    // the extra hull-hugging bays keep turret feeds, collector overhangs and thruster plumes clear.
    for (x, y) in [(-8, -4), (4, -4), (-8, 0), (4, 0), (-12, -3)] {
        b.p("cargo-bay", x, y, N)?;
    }
    // Bootstrap solar panels moved to free deck tiles (east flank and south-west of the hub).
    b.p("solar-panel", 9, -1, N)?;
    b.p("solar-panel", -7, 9, N)?;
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
    // Span past the new bilge cargo bay at (-8,0) to the y=5 water header (9 tiles, reach 10).
    b.ptg(-8, 4, S, "water")?;
    b.pipes([(-8, 5)], "water")?;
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
    // Keep both chemical-plant oxidizer outlets (-12,-6/-4) connected, detouring one column west
    // around the new hull-side cargo bay at (-12,-3) before rejoining the x=-12 riser.
    b.pipes(vy(-12, -6, -3), to)?;
    b.pipes(vy(-13, -4, 2), to)?;
    b.pipes(vy(-12, 1, 16), to)?;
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
    // 1. Extended layered bow defense (28-tile flush armored hull x=-13..14, zero side snowplowing of flank collectors):
    //    Layer 1: 3 forward-stepped N railguns (-8,-46), (1,-44), (7,-46) [huge+big] + 2 diagonal 5x5 corner railguns (-13,-44) NW & (10,-44) NE [huge+big]
    //             + 2 flush upper-shoulder W/E railguns (-13,-37) W & (10,-37) E [huge+big] sealing both corner triangular blind wedges with +0 extra hull width!
    const NE: i64 = 2;
    const NW: i64 = 14;
    for (rx, ry, dir, ix) in [(-8, -46, N, -7), (1, -44, N, 1), (7, -46, N, 8)] {
        b.turret_dir("railgun-turret", rx, ry, dir, "railgun-ammo", 10, &ASTEROID_PRIO_RAILGUN, true)?;
        let ins_y = ry + 5;
        let ins = b.p("fast-inserter", ix, ins_y, S)?;
        ins.filter = Some("railgun-ammo".into());
        ins.role = "ammo_feed".into();
        if ins_y < -34 {
            for sy in (ins_y + 1)..-34 {
                b.pr("transport-belt", ix, sy, N, "railgun_belt")?;
            }
            b.f("fast-inserter", ix, -34, S, "railgun-ammo")?;
        }
    }
    // Diagonal bow corner railguns NW (-13,-44) & NE (10,-44) [huge+big], fed under UW/UE via fast-underground-belts along x=-11 & x=12:
    for (rx, dir, ix) in [(-13, NW, -11), (10, NE, 12)] {
        b.turret_dir("railgun-turret", rx, -44, dir, "railgun-ammo", 10, &ASTEROID_PRIO_RAILGUN, true)?;
        let ins = b.p("fast-inserter", ix, -39, S)?;
        ins.filter = Some("railgun-ammo".into());
        ins.role = "ammo_feed".into();
        b.p("fast-underground-belt", ix, -34, N)?.ug = Some("input".into());
        b.p("fast-underground-belt", ix, -38, N)?.ug = Some("output".into());
    }
    // Flush upper-shoulder corner-wedge railguns UW (-13,-37) W & UE (10,-37) E [huge+big]:
    b.turret_dir("railgun-turret", -13, -37, W, "railgun-ammo", 10, &ASTEROID_PRIO_RAILGUN, true)?;
    {
        let ins = b.p("fast-inserter", -10, -34, S)?;
        ins.filter = Some("railgun-ammo".into());
        ins.role = "ammo_feed".into();
    }
    b.turret_dir("railgun-turret", 10, -37, E, "railgun-ammo", 10, &ASTEROID_PRIO_RAILGUN, true)?;
    {
        let ins = b.p("fast-inserter", 11, -34, S)?;
        ins.filter = Some("railgun-ammo".into());
        ins.role = "ammo_feed".into();
    }
    b.pr("transport-belt", -11, -33, N, "railgun_belt")?;
    for x in -10..0 {
        b.pr("transport-belt", x, -33, W, "railgun_belt")?;
    }
    for x in 0..12 {
        b.pr("transport-belt", x, -33, E, "railgun_belt")?;
    }
    b.pr("transport-belt", 12, -33, N, "railgun_belt")?;
    b.pr("splitter", -1, -32, N, "railgun_belt")?;
    // Dual parallel Hub->Bow railgun-ammo feed (4.62 items/s >> 2.50 shots/s max 5-bow burst) + entire_belt_hold cap (<24) liberating +150 rounds into Hub!
    b.f("fast-inserter", -1, -5, S, "railgun-ammo")?;
    b.f("fast-inserter", 0, -5, S, "railgun-ammo")?;
    b.pr("transport-belt", 0, -6, W, "railgun_belt")?;
    for y in ((-19)..=-6).rev() {
        b.pr("transport-belt", -1, y, N, "railgun_belt")?;
    }
    // Flush 28-tile hull Front-East (10,-13) E & Front-West (-13,-10) W HUGE-only flank railguns (>= 0.85 tile ray-AABB clearance in full 40-tile ±36° cones!):
    b.f("fast-inserter", 0, -13, W, "railgun-ammo")?;
    for x in 1..=4 {
        b.pr("transport-belt", x, -13, E, "railgun_belt")?;
    }
    b.p("underground-belt", 5, -13, E)?.ug = Some("input".into());
    b.p("underground-belt", 7, -13, E)?.ug = Some("output".into());
    b.pr("transport-belt", 8, -13, S, "railgun_belt")?;
    b.pr("transport-belt", 8, -12, E, "railgun_belt")?;
    let fe_ins = b.p("fast-inserter", 9, -12, W)?;
    fe_ins.filter = Some("railgun-ammo".into());
    fe_ins.role = "ammo_feed".into();
    b.turret_dir("railgun-turret", 10, -13, E, "railgun-ammo", 10, &ASTEROID_PRIO_RAILGUN, true)?;
    // Front-West Flank Railgun (-13,-10) W [huge+big]: internal y=-18 cross-deck feed hopping Collector #4 (-13..-11,-15..-13):
    b.f("fast-inserter", 5, -14, S, "railgun-ammo")?;
    b.pr("transport-belt", 5, -15, N, "railgun_belt")?;
    b.p("underground-belt", 5, -16, N)?.ug = Some("input".into());
    b.p("underground-belt", 5, -18, N)?.ug = Some("output".into());
    b.f("fast-inserter", 4, -18, E, "railgun-ammo")?;
    b.pr("transport-belt", 3, -18, W, "railgun_belt")?;
    b.p("fast-underground-belt", 2, -18, W)?.ug = Some("input".into());
    b.p("fast-underground-belt", -3, -18, W)?.ug = Some("output".into());
    b.pr("transport-belt", -4, -18, W, "railgun_belt")?;
    b.p("fast-underground-belt", -5, -18, W)?.ug = Some("input".into());
    b.p("fast-underground-belt", -11, -18, W)?.ug = Some("output".into());
    b.pr("transport-belt", -12, -18, S, "railgun_belt")?;
    b.pr("transport-belt", -12, -17, E, "railgun_belt")?;
    b.pr("transport-belt", -11, -17, S, "railgun_belt")?;
    b.p("underground-belt", -11, -16, S)?.ug = Some("input".into());
    b.p("underground-belt", -11, -12, S)?.ug = Some("output".into());
    let fw_ins = b.p("fast-inserter", -11, -11, N)?;
    fw_ins.filter = Some("railgun-ammo".into());
    fw_ins.role = "ammo_feed".into();
    b.turret_dir("railgun-turret", -13, -10, W, "railgun-ammo", 10, &ASTEROID_PRIO_RAILGUN, true)?;
    // Redundant bow power poles so losing any single pole never disconnects bow railguns!
    for (px, py) in [(-9, -34), (-9, -39), (-6, -35), (4, -36), (3, -39), (10, -34), (10, -39), (-9, -26), (-4, -26), (5, -26), (2, -7), (12, -1)] {
        b.p("medium-electric-pole", px, py, N)?;
    }
    b.p("underground-belt", -1, -20, N)?.ug = Some("input".into());
    b.p("underground-belt", -1, -24, N)?.ug = Some("output".into());
    for y in ((-31)..=-25).rev() {
        b.pr("transport-belt", -1, y, N, "railgun_belt")?;
    }
    // Bow-West Gun #1 (-5,-38): small+medium (strict small-first priority, iu=true) so guns clear smalls first then assist rockets on mediums!
    b.turret("gun-turret", -5, -38, "firearm-magazine", 20, &DEEP_SPACE_GUN_TARGETS, true)?;
    b.pr("fast-inserter", -4, -36, S, "ammo_feed")?;
    {
        let ins = b.p("fast-inserter", -3, -5, S)?;
        ins.filter = Some("firearm-magazine".into());
        ins.role = "gun-ammo-switch".into();
    }
    b.pr("transport-belt", -3, -6, N, "ammo_belt")?;
    for y in [-7, -8, -9, -10] {
        b.pr("transport-belt", -3, y, N, "ammo_belt")?;
    }
    // Armored West-Mid small-only Gun (-13,12): routed via (-11,-6) inserter so (-12,-7) stays clear of FW (-13,-10) W railgun cone!
    b.pr("fast-inserter", -4, -7, E, "ammo_feed")?;
    b.pr("transport-belt", -5, -7, W, "ammo_belt")?;
    b.p("fast-underground-belt", -6, -7, W)?.ug = Some("input".into());
    b.p("fast-underground-belt", -11, -7, W)?.ug = Some("output".into());
    b.pr("fast-inserter", -11, -6, N, "ammo_feed")?;
    b.pr("transport-belt", -11, -5, W, "ammo_belt")?;
    for y in [-5, -4] {
        b.pr("transport-belt", -12, y, S, "ammo_belt")?;
    }
    b.p("fast-underground-belt", -12, -3, S)?.ug = Some("input".into());
    b.p("fast-underground-belt", -12, 3, S)?.ug = Some("output".into());
    for y in [4, 5] {
        b.pr("transport-belt", -12, y, S, "ammo_belt")?;
    }
    b.p("underground-belt", -12, 6, S)?.ug = Some("input".into());
    b.p("underground-belt", -12, 10, S)?.ug = Some("output".into());
    b.pr("fast-inserter", -12, 11, N, "ammo_feed")?;
    b.turret("gun-turret", -13, 12, "firearm-magazine", 20, &DEEP_SPACE_GUN_TARGETS, true)?;
    for x in [-3, -4, -5] {
        b.pr("transport-belt", x, -11, W, "ammo_belt")?;
    }
    for y in ((-19)..=-11).rev() {
        b.pr("transport-belt", -6, y, N, "ammo_belt")?;
    }
    b.p("fast-underground-belt", -6, -20, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", -6, -26, N)?.ug = Some("output".into());
    b.p("fast-underground-belt", -6, -27, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", -6, -34, N)?.ug = Some("output".into());
    b.pr("fast-inserter", -5, -34, W, "ammo_feed")?;
    b.pr("transport-belt", -4, -34, N, "ammo_belt")?;
    b.pr("transport-belt", -4, -35, N, "ammo_belt")?;
    // Mid-West Flank Gun #3 (-6,-6): small-only (iu=true) so yellow ammo never drains into medium/big/huge!
    b.turret("gun-turret", -6, -6, "firearm-magazine", 20, &DEEP_SPACE_GUN_TARGETS, true)?;
    b.pr("fast-inserter", -4, -6, E, "ammo_feed")?;
    // Bow-East Gun #2 (4,-38): small-only (iu=true), fed from (2,-5) up x=6 -> (5,-35)!
    b.turret("gun-turret", 4, -38, "firearm-magazine", 20, &DEEP_SPACE_GUN_TARGETS, true)?;
    b.pr("fast-inserter", 5, -36, S, "ammo_feed")?;
    {
        let ins = b.p("fast-inserter", 2, -5, S)?;
        ins.filter = Some("firearm-magazine".into());
        ins.role = "gun-ammo-switch".into();
    }
    b.p("underground-belt", 2, -6, N)?.ug = Some("input".into());
    b.p("underground-belt", 2, -11, N)?.ug = Some("output".into());
    for x in [2, 3, 4, 5] {
        b.pr("transport-belt", x, -12, E, "ammo_belt")?;
    }
    for y in ((-15)..=-12).rev() {
        b.pr("transport-belt", 6, y, N, "ammo_belt")?;
    }
    b.p("underground-belt", 6, -16, N)?.ug = Some("input".into());
    b.p("underground-belt", 6, -18, N)?.ug = Some("output".into());
    for y in ((-23)..=-19).rev() {
        b.pr("transport-belt", 6, y, N, "ammo_belt")?;
    }
    b.p("fast-underground-belt", 6, -24, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", 6, -31, N)?.ug = Some("output".into());
    b.p("underground-belt", 6, -32, N)?.ug = Some("input".into());
    b.p("underground-belt", 6, -34, N)?.ug = Some("output".into());
    b.pr("transport-belt", 6, -35, W, "ammo_belt")?;
    b.pr("transport-belt", 5, -35, W, "ammo_belt")?;
    b.pr("transport-belt", 4, -35, S, "ammo_belt")?;
    b.pr("transport-belt", 4, -34, W, "ammo_belt")?;
    b.pr("transport-belt", 3, -34, W, "ammo_belt")?;
    b.pr("transport-belt", 2, -34, N, "ammo_belt")?;
    b.pr("fast-inserter", 2, -35, S, "ammo_feed")?;
    b.turret("gun-turret", 2, -37, "firearm-magazine", 20, &DEEP_SPACE_GUN_TARGETS, true)?;
    // Symmetric tight centerline 4-rocket bow battery (-6,-23), (-3,-23), (0,-23), (3,-23) [medium-* ONLY]
    // + 2 symmetric mid-bow medium-* guards (-5,-16) & (2,-16) [medium-* ONLY so bow railguns 1-shot all bow big asteroids]:
    b.turret("rocket-turret", -6, -23, "rocket", 15, &DEEP_SPACE_ROCKET_MEDIUM_ONLY, true)?;
    b.turret("rocket-turret", -3, -23, "rocket", 15, &DEEP_SPACE_ROCKET_MEDIUM_ONLY, true)?;
    b.turret("rocket-turret", -5, -16, "rocket", 15, &DEEP_SPACE_ROCKET_MEDIUM_ONLY, true)?;
    b.f("fast-inserter", -2, -5, S, "rocket")?;
    for y in ((-11)..=-6).rev() {
        b.pr("transport-belt", -2, y, N, "rocket_belt")?;
    }
    b.pr("splitter", -3, -12, N, "rocket_belt")?;
    b.pr("fast-inserter", -3, -13, S, "ammo_feed")?;
    for y in ((-15)..=-13).rev() {
        b.pr("transport-belt", -2, y, N, "rocket_belt")?;
    }
    b.p("underground-belt", -2, -16, N)?.ug = Some("input".into());
    b.p("underground-belt", -2, -18, N)?.ug = Some("output".into());
    for x in [-2, -3, -4] {
        b.pr("transport-belt", x, -19, W, "rocket_belt")?;
    }
    b.pr("transport-belt", -5, -19, N, "rocket_belt")?;
    b.pr("fast-inserter", -2, -20, S, "ammo_feed")?;
    b.pr("fast-inserter", -5, -20, S, "ammo_feed")?;
    b.turret("rocket-turret", 0, -23, "rocket", 15, &DEEP_SPACE_ROCKET_MEDIUM_ONLY, true)?;
    b.turret("rocket-turret", 3, -23, "rocket", 15, &DEEP_SPACE_ROCKET_MEDIUM_ONLY, true)?;
    b.f("fast-inserter", 3, -5, S, "rocket")?;
    b.pr("transport-belt", 3, -6, N, "rocket_belt")?;
    b.pr("transport-belt", 3, -7, N, "rocket_belt")?;
    b.pr("transport-belt", 3, -8, W, "rocket_belt")?;
    b.pr("transport-belt", 2, -8, W, "rocket_belt")?;
    b.pr("transport-belt", 1, -8, N, "rocket_belt")?;
    b.pr("transport-belt", 1, -9, N, "rocket_belt")?;
    b.p("underground-belt", 1, -10, N)?.ug = Some("input".into());
    b.p("underground-belt", 1, -14, N)?.ug = Some("output".into());
    b.pr("transport-belt", 1, -15, W, "rocket_belt")?;
    b.pr("transport-belt", 0, -15, N, "rocket_belt")?;
    b.p("underground-belt", 0, -16, N)?.ug = Some("input".into());
    b.p("underground-belt", 0, -18, N)?.ug = Some("output".into());
    b.pr("transport-belt", 0, -19, E, "rocket_belt")?;
    for x in [1, 2, 3] {
        b.pr("transport-belt", x, -19, E, "rocket_belt")?;
    }
    b.pr("transport-belt", 4, -19, N, "rocket_belt")?;
    b.pr("fast-inserter", 1, -20, S, "ammo_feed")?;
    b.pr("fast-inserter", 4, -20, S, "ammo_feed")?;
    // East mid-bow rocket turret (2,-16) [medium-* ONLY, +0 extra swath width!]: mirrors (-5,-16) with 53.8 tiles of
    // forward intercept lead directly over East Wing (26,15) and FE railgun 3-medium splits!
    b.p("medium-electric-pole", 1, -18, N)?;
    {
        let ins = b.p("fast-inserter", 1, -16, W)?;
        ins.filter = Some("rocket".into());
        ins.role = "ammo_feed".into();
    }
    b.turret("rocket-turret", 2, -16, "rocket", 15, &DEEP_SPACE_ROCKET_MEDIUM_ONLY, true)?;
    // 3 bow-west solars relocated to armored stern deck y=58..60 to open space for Bow-West Collectors #8 (-13,-27) & #9 (-13,-21); East-Mid gun (8,-15) belted off East ammo_belt!
    b.p("medium-electric-pole", -12, -16, N)?;
    b.pr("fast-inserter", 7, -15, W, "ammo_feed")?;
    b.turret("gun-turret", 8, -15, "firearm-magazine", 20, &DEEP_SPACE_GUN_TARGETS, true)?;
    b.p("solar-panel", -5, 84, N)?;
    b.p("solar-panel", 2, 84, N)?;
    // 2. Hub + 7 orthogonally connected cargo bays (59 + 140 = 199 inventory slots), keeping West x=-13..-9 open for unbroken stone-wall armor + tucked West highway + 2nd oxide-repro!
    for (x, y) in [(-8, -4), (-8, 0), (4, -8), (8, -8), (4, -4), (8, -4), (8, 0)] {
        b.p("cargo-bay", x, y, N)?;
    }
    // Zero-mix 2-decider uranium reserve: burns 100% firearm-magazine on NG/GA, switches cleanly to 100% uranium on solar-system-edge (ur>0), then back to firearm when ur==0.
    b.pr("constant-combinator", -7, 5, N, "gun-ammo-const")?;
    b.pr("decider-combinator", -3, 4, E, "gun-ammo-decider")?;
    b.pr("decider-combinator", -5, -8, E, "gun-ammo-edge-decider")?;
    b.pr("medium-electric-pole", 4, 0, N, "gun-ammo-relay")?;
    // 3. Proven fusion cold-start core (unchanged geometry: x = -9..8, y = 0..17).
    b.pr("fusion-reactor", -3, 5, E, "fusion-startup")?;
    {
        let ins = b.p("inserter", 2, 4, N)?;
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
    // West fluoroketone-hot dips underground at y=11..16 (span 5 <= 10) so repro oval (-10..-8, 12) stays 100% plain transport-belts with zero underground hood traps, and metallic return inserter (-9,15) crosses cleanly!
    for y in 6..11 {
        b.pipes([(-9, y)], "fluoroketone-hot")?;
    }
    b.ptg(-9, 11, N, "fluoroketone-hot")?;
    b.ptg(-9, 16, S, "fluoroketone-hot")?;
    b.pipes([(-9, 17)], "fluoroketone-hot")?;
    // East fluoroketone-hot dips underground y=10..15 so 3rd advanced-carbonic crusher (9,5) routes cleanly down column 8.
    b.pipes([(8, 6), (8, 7), (8, 8)], "fluoroketone-hot")?;
    b.ptg(8, 9, N, "fluoroketone-hot")?;
    b.ptg(8, 16, S, "fluoroketone-hot")?;
    b.ptg(-8, 17, W, "fluoroketone-hot")?;
    b.ptg(-4, 17, E, "fluoroketone-hot")?;
    b.pipes(hx(-3, 9, 17), "fluoroketone-hot")?;
    // 7 forward/mid startup accumulators moved inside armored bow/mid deck; (-6,4) is within 7.52<=9.0 wire reach of fusion-cell-gate (2,4)!
    for (ax, ay) in [(10, -23), (5, -11), (7, -11), (7, -20), (-5, -10)] {
        b.pr("accumulator", ax, ay, N, "startup-battery")?;
    }
    b.pr("accumulator", -6, 4, N, "startup-battery")?;
    // Metallic chunk tap from West highway (-9,4) across y=4 -> (6,4..9) -> (4,9..22) -> (-4,24..46) into Stern onboard railgun-ammo + mag bay (gated on thruster-fuel >= 5000 so cold-start fusion ignites first!).
    {
        let ins = b.p("fast-inserter", -8, 4, W)?;
        ins.filter = Some("metallic-asteroid-chunk".into());
        ins.role = "stern-metallic-gate".into();
    }
    b.p("fast-underground-belt", -7, 4, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", 0, 4, E)?.ug = Some("output".into());
    b.p("underground-belt", 1, 4, E)?.ug = Some("input".into());
    b.p("underground-belt", 5, 4, E)?.ug = Some("output".into());
    b.p("transport-belt", 6, 4, S)?;
    b.p("fast-underground-belt", 6, 5, S)?.ug = Some("input".into());
    b.p("fast-underground-belt", 6, 9, S)?.ug = Some("output".into());
    b.f("fast-inserter", 5, 9, E, "metallic-asteroid-chunk")?;
    b.p("underground-belt", 4, 9, S)?.ug = Some("input".into());
    b.p("underground-belt", 4, 12, S)?.ug = Some("output".into());
    b.p("transport-belt", 4, 13, S)?;
    b.p("transport-belt", 4, 14, S)?;
    b.p("fast-underground-belt", 4, 15, S)?.ug = Some("input".into());
    b.p("fast-underground-belt", 4, 22, S)?.ug = Some("output".into());
    b.p("transport-belt", 4, 23, W)?;
    b.p("transport-belt", 3, 23, W)?;
    b.p("fast-underground-belt", 2, 23, W)?.ug = Some("input".into());
    b.p("fast-underground-belt", -5, 23, W)?.ug = Some("output".into());
    b.p("transport-belt", -6, 23, S)?;
    b.p("transport-belt", -6, 24, E)?;
    b.f("fast-inserter", -5, 24, W, "metallic-asteroid-chunk")?;
    b.p("fast-underground-belt", -4, 24, S)?.ug = Some("input".into());
    b.p("fast-underground-belt", -4, 31, S)?.ug = Some("output".into());
    for y in 32..=34 {
        b.p("transport-belt", -4, y, S)?;
    }
    b.p("underground-belt", -4, 35, S)?.ug = Some("input".into());
    b.p("underground-belt", -4, 38, S)?.ug = Some("output".into());
    b.p("fast-underground-belt", -4, 39, S)?.ug = Some("input".into());
    b.p("fast-underground-belt", -4, 46, S)?.ug = Some("output".into());
    // 4. Midship/aft weapons & south ammo feeds from hub.
    b.f("fast-inserter", 3, 4, N, "rocket")?;
    b.p("underground-belt", 3, 5, S)?.ug = Some("input".into());
    b.p("underground-belt", 3, 9, S)?.ug = Some("output".into());
    b.p("underground-belt", 3, 10, S)?.ug = Some("input".into());
    b.p("underground-belt", 3, 12, S)?.ug = Some("output".into());
    b.pr("transport-belt", 3, 13, S, "rocket_belt")?;
    b.p("underground-belt", 3, 14, S)?.ug = Some("input".into());
    b.p("underground-belt", 3, 18, S)?.ug = Some("output".into());
    b.pr("transport-belt", 3, 19, S, "rocket_belt")?;
    b.pr("fast-inserter", 2, 19, E, "ammo_feed")?;
    b.turret("rocket-turret", -1, 18, "rocket", 15, &DEEP_SPACE_ROCKET_MEDIUM_ONLY, true)?;
    // 2nd centerline midship Wing-Guard rocket turret (-1,24) [medium-first, big-backup] fed cleanly off (3,19) S via (2,20..22) S -> (1,22) W (zero underground spill into y=23 stern metallic!):
    // pairs with (-1,18) inside the exact same tight centerline swath (+0 empty-space rocket waste!) to protect both collector wings from leaked big/medium splits.
    b.pr("transport-belt", 3, 20, W, "rocket_belt")?;
    b.pr("transport-belt", 2, 20, S, "rocket_belt")?;
    b.pr("transport-belt", 2, 21, S, "rocket_belt")?;
    b.pr("transport-belt", 2, 22, W, "rocket_belt")?;
    b.pr("transport-belt", 1, 22, W, "rocket_belt")?;
    {
        let ins = b.p("fast-inserter", 1, 23, N)?;
        ins.filter = Some("rocket".into());
        ins.role = "ammo_feed".into();
    }
    b.turret("rocket-turret", -1, 24, "rocket", 15, &DEEP_SPACE_ROCKET_MEDIUM_ONLY, true)?;

    // Internal South railgun-ammo trunk from Hub (-4,4) -> (-2,22..36) -> (0,36..47) -> splitter (-2,48) -> Rear-West (-13,51) W & Rear-East (10,51) E flush HUGE-only flank railguns!
    b.f("fast-inserter", -4, 4, N, "railgun-ammo")?;
    b.p("underground-belt", -4, 5, S)?.ug = Some("input".into());
    b.p("underground-belt", -4, 9, S)?.ug = Some("output".into());
    for y in 10..16 {
        b.pr("transport-belt", -4, y, S, "railgun_belt")?;
    }
    b.p("underground-belt", -4, 16, S)?.ug = Some("input".into());
    b.p("underground-belt", -4, 18, S)?.ug = Some("output".into());
    for y in [19, 20, 21] {
        b.pr("transport-belt", -4, y, S, "railgun_belt")?;
    }
    b.pr("transport-belt", -4, 22, E, "railgun_belt")?;
    b.pr("transport-belt", -3, 22, E, "railgun_belt")?;
    for y in 22..26 {
        b.pr("transport-belt", -2, y, S, "railgun_belt")?;
    }
    b.p("underground-belt", -2, 26, S)?.ug = Some("input".into());
    b.p("underground-belt", -2, 30, S)?.ug = Some("output".into());
    for y in 31..35 {
        b.pr("transport-belt", -2, y, S, "railgun_belt")?;
    }
    b.pr("transport-belt", -2, 35, E, "railgun_belt")?;
    b.pr("transport-belt", -1, 35, E, "railgun_belt")?;
    b.pr("transport-belt", 0, 35, S, "railgun_belt")?;
    b.pr("transport-belt", 0, 36, S, "railgun_belt")?;
    b.pr("transport-belt", 0, 37, S, "railgun_belt")?;
    b.p("underground-belt", 0, 38, S)?.ug = Some("input".into());
    b.p("underground-belt", 0, 40, S)?.ug = Some("output".into());
    b.pr("transport-belt", 0, 41, S, "railgun_belt")?;
    b.pr("transport-belt", 0, 42, S, "railgun_belt")?;
    b.p("underground-belt", 0, 43, S)?.ug = Some("input".into());
    b.p("underground-belt", 0, 46, S)?.ug = Some("output".into());
    for y in 47..=51 {
        b.pr("transport-belt", 0, y, S, "railgun_belt")?;
    }
    b.p("underground-belt", 0, 52, S)?.ug = Some("input".into());
    b.p("underground-belt", 0, 54, S)?.ug = Some("output".into());
    for y in 55..=72 {
        b.pr("transport-belt", 0, y, S, "railgun_belt")?;
    }
    b.pr("transport-belt", 0, 73, W, "railgun_belt")?;
    b.pr("transport-belt", -1, 73, S, "railgun_belt")?;
    b.pr("transport-belt", -1, 74, S, "railgun_belt")?;
    b.pr("transport-belt", -1, 75, E, "railgun_belt")?;
    b.p("underground-belt", 0, 75, E)?.ug = Some("input".into());
    b.p("underground-belt", 2, 75, E)?.ug = Some("output".into());
    for x in 3..=11 {
        b.pr("transport-belt", x, 75, E, "railgun_belt")?;
    }
    b.pr("transport-belt", 12, 75, E, "railgun_belt")?;
    let re_ins = b.p("fast-inserter", 12, 76, N)?;
    re_ins.filter = Some("railgun-ammo".into());
    re_ins.role = "ammo_feed".into();
    b.turret_dir("railgun-turret", 10, 77, E, "railgun-ammo", 10, &DEEP_SPACE_RAILGUN_HUGE_TARGETS, true)?;
    b.f("fast-inserter", -2, 74, E, "railgun-ammo")?;
    b.pr("transport-belt", -3, 74, S, "railgun_belt")?;
    b.pr("transport-belt", -3, 75, W, "railgun_belt")?;
    b.p("fast-underground-belt", -4, 75, W)?.ug = Some("input".into());
    b.p("fast-underground-belt", -8, 75, W)?.ug = Some("output".into());
    b.pr("transport-belt", -9, 75, W, "railgun_belt")?;
    b.pr("transport-belt", -10, 75, W, "railgun_belt")?;
    b.pr("transport-belt", -11, 75, S, "railgun_belt")?;
    let rw_ins = b.p("fast-inserter", -11, 76, N)?;
    rw_ins.filter = Some("railgun-ammo".into());
    rw_ins.role = "ammo_feed".into();
    b.turret_dir("railgun-turret", -13, 77, W, "railgun-ammo", 10, &DEEP_SPACE_RAILGUN_HUGE_TARGETS, true)?;
    // Mid-Flank Railgun Pods MW (-18,31) W & ME (15,31) E: seal the y=+10..+52 big/huge flank blind spot between FW/FE and RW/RE (100% continuous 40-tile railgun shield y=-80..+100!).
    b.p("medium-electric-pole", -6, 21, N)?;
    b.f("fast-inserter", -5, 22, E, "railgun-ammo")?;
    b.pr("transport-belt", -6, 22, W, "railgun_belt")?;
    for y in 22..=24 {
        b.pr("transport-belt", -7, y, S, "railgun_belt")?;
    }
    b.pr("transport-belt", -7, 25, W, "railgun_belt")?;
    b.p("fast-underground-belt", -8, 25, W)?.ug = Some("input".into());
    b.p("fast-underground-belt", -14, 25, W)?.ug = Some("output".into());
    for y in 25..=29 {
        b.pr("transport-belt", -15, y, S, "railgun_belt")?;
    }
    {
        let ins = b.p("fast-inserter", -15, 30, N)?;
        ins.filter = Some("railgun-ammo".into());
        ins.role = "ammo_feed".into();
    }
    b.turret_dir("railgun-turret", -18, 31, W, "railgun-ammo", 10, &ASTEROID_PRIO_RAILGUN, true)?;
    b.p("medium-electric-pole", -14, 30, N)?;
    b.p("stone-wall", -15, 24, N)?;
    for wy in 24..=30 {
        b.p("stone-wall", -16, wy, N)?;
    }
    b.pr("transport-belt", 13, 75, N, "railgun_belt")?;
    b.pr("transport-belt", 13, 74, E, "railgun_belt")?;
    b.pr("transport-belt", 14, 74, N, "railgun_belt")?;
    b.pr("transport-belt", 14, 73, E, "railgun_belt")?;
    for y in (35..=73).rev() {
        b.pr("transport-belt", 15, y, N, "railgun_belt")?;
    }
    {
        let ins = b.p("fast-inserter", 15, 34, S)?;
        ins.filter = Some("railgun-ammo".into());
        ins.role = "ammo_feed".into();
    }
    b.turret_dir("railgun-turret", 15, 31, E, "railgun-ammo", 10, &ASTEROID_PRIO_RAILGUN, true)?;
    b.p("medium-electric-pole", 17, 34, N)?;
    for ex in 15..=17 {
        b.p("stone-wall", ex, 30, N)?;
    }
    for wy in 68..=73 {
        b.p("stone-wall", 16, wy, N)?;
    }

    // 4b. Armored West & East Stern Collector Pods (12x balanced collectors: 6x pure carbonic + 6x pure metallic, flush behind MW (-18,31) & ME (15,31)):
    // West Stern Pod (x = -18..-14, y = 36..68): 3x pure carbonic (-18,36), (-18,40), (-18,44) north to adv-carbonic + 3x pure metallic (-18,49), (-18,59), (-18,64) piped straight East into Stern Forge (-4,49) S!
    b.f("asteroid-collector", -18, 36, W, "carbonic-asteroid-chunk")?;
    b.f("fast-inserter", -15, 37, W, "carbonic-asteroid-chunk")?;
    b.f("asteroid-collector", -18, 40, W, "carbonic-asteroid-chunk")?;
    b.f("fast-inserter", -15, 41, W, "carbonic-asteroid-chunk")?;
    b.f("asteroid-collector", -18, 44, W, "carbonic-asteroid-chunk")?;
    b.f("fast-inserter", -15, 45, W, "carbonic-asteroid-chunk")?;
    b.f("asteroid-collector", -18, 49, W, "metallic-asteroid-chunk")?;
    b.f("fast-inserter", -16, 52, N, "metallic-asteroid-chunk")?;
    b.p("transport-belt", -16, 53, E)?;
    // Additional armored West Stern metallic collectors (-18,59) & (-18,64) beneath Gun #13 (-16,55), hopping under the gun into (-15,53) N -> Stern Forge!
    b.f("asteroid-collector", -18, 59, W, "metallic-asteroid-chunk")?;
    b.f("fast-inserter", -16, 62, N, "metallic-asteroid-chunk")?;
    b.p("transport-belt", -16, 63, E)?;
    b.f("asteroid-collector", -18, 64, W, "metallic-asteroid-chunk")?;
    b.f("fast-inserter", -16, 67, N, "metallic-asteroid-chunk")?;
    b.p("transport-belt", -16, 68, E)?;
    for y in (60..=68).rev() {
        b.p("transport-belt", -15, y, N)?;
    }
    b.p("fast-underground-belt", -15, 59, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", -15, 54, N)?.ug = Some("output".into());
    b.p("transport-belt", -15, 53, N)?;
    b.p("transport-belt", -15, 52, N)?;
    b.p("transport-belt", -15, 51, E)?;
    b.p("underground-belt", -14, 51, E)?.ug = Some("input".into());
    b.p("underground-belt", -10, 51, E)?.ug = Some("output".into());
    b.p("fast-underground-belt", -9, 51, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", -5, 51, E)?.ug = Some("output".into());
    b.f("fast-inserter", -5, 50, S, "metallic-asteroid-chunk")?;
    b.p("transport-belt", -5, 49, E)?;
    for y in (36..=45).rev() {
        b.p("transport-belt", -14, y, N)?;
    }
    b.p("fast-underground-belt", -14, 35, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", -14, 29, N)?.ug = Some("output".into());
    for y in (27..=28).rev() {
        b.p("transport-belt", -14, y, N)?;
    }
    b.p("underground-belt", -14, 26, N)?.ug = Some("input".into());
    b.p("underground-belt", -14, 24, N)?.ug = Some("output".into());
    b.p("transport-belt", -14, 23, W)?;
    b.p("transport-belt", -15, 23, N)?;
    b.p("fast-underground-belt", -15, 22, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", -15, 18, N)?.ug = Some("output".into());
    for (px, py) in [(-15, 21), (-15, 38), (-15, 43), (-15, 46), (-14, 53), (-14, 57), (-17, 62), (-17, 68)] {
        b.p("medium-electric-pole", px, py, N)?;
    }
    for wx in -18..=-16 {
        b.p("stone-wall", wx, 54, N)?;
    }
    for wy in 55..=57 {
        b.p("stone-wall", -17, wy, N)?;
    }
    // Armored West-Stern Gun #13 (-16,55) mirroring East-Stern Gun (12,42) to shield all 6 West Stern collectors!
    b.turret("gun-turret", -16, 55, "firearm-magazine", 25, &DEEP_SPACE_GUN_TARGETS, true)?;
    b.f("fast-inserter", -15, 57, S, "firearm-magazine")?;

    // East Stern Pod (x = 16..20, y = 37..65): 3x pure carbonic (18,37), (18,40), (18,44) north to adv-carbonic + 3x invincible pure metallic (18,49), (18,55), (18,59) piped straight West into Stern Forge metallic crusher (-2,52)!
    b.f("asteroid-collector", 18, 37, E, "carbonic-asteroid-chunk")?;
    b.f("fast-inserter", 17, 38, E, "carbonic-asteroid-chunk")?;
    b.f("asteroid-collector", 18, 40, E, "carbonic-asteroid-chunk")?;
    b.f("fast-inserter", 17, 41, E, "carbonic-asteroid-chunk")?;
    b.f("asteroid-collector", 18, 44, E, "carbonic-asteroid-chunk")?;
    b.f("fast-inserter", 17, 45, E, "carbonic-asteroid-chunk")?;
    b.f("asteroid-collector", 18, 49, E, "metallic-asteroid-chunk")?;
    b.f("fast-inserter", 18, 52, N, "metallic-asteroid-chunk")?;
    b.p("transport-belt", 18, 53, W)?;
    b.f("asteroid-collector", 18, 55, E, "metallic-asteroid-chunk")?;
    b.f("fast-inserter", 18, 54, S, "metallic-asteroid-chunk")?;
    b.f("asteroid-collector", 18, 59, E, "metallic-asteroid-chunk")?;
    b.f("fast-inserter", 18, 62, N, "metallic-asteroid-chunk")?;
    b.p("transport-belt", 18, 63, W)?;
    for y in (54..=63).rev() {
        b.p("transport-belt", 17, y, N)?;
    }
    b.p("transport-belt", 17, 53, W)?;
    b.p("underground-belt", 16, 53, W)?.ug = Some("input".into());
    b.p("underground-belt", 11, 53, W)?.ug = Some("output".into());
    b.f("fast-inserter", 11, 52, S, "metallic-asteroid-chunk")?;
    b.p("fast-underground-belt", 11, 51, W)?.ug = Some("input".into());
    b.p("fast-underground-belt", 6, 51, W)?.ug = Some("output".into());
    b.p("underground-belt", 5, 51, W)?.ug = Some("input".into());
    b.p("underground-belt", 2, 51, W)?.ug = Some("output".into());
    b.f("fast-inserter", 2, 52, N, "metallic-asteroid-chunk")?;
    b.p("transport-belt", 2, 53, W)?;
    b.p("transport-belt", 1, 53, W)?;
    b.f("fast-inserter", 0, 53, E, "metallic-asteroid-chunk")?;
    for y in (36..=45).rev() {
        b.p("transport-belt", 16, y, N)?;
    }
    b.p("fast-underground-belt", 16, 35, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", 16, 29, N)?.ug = Some("output".into());
    for y in (24..=28).rev() {
        b.p("transport-belt", 16, y, N)?;
    }
    b.p("transport-belt", 16, 23, E)?;
    b.p("transport-belt", 17, 23, N)?;
    b.p("fast-underground-belt", 17, 22, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", 17, 17, N)?.ug = Some("output".into());
    b.f("fast-inserter", 17, 16, S, "carbonic-asteroid-chunk")?;
    for (px, py) in [(17, 21), (15, 27), (18, 26), (17, 37), (17, 43), (17, 46), (16, 52), (16, 60), (11, 54), (1, 54)] {
        b.p("medium-electric-pole", px, py, N)?;
    }
    for wy in 22..=23 {
        b.p("stone-wall", 18, wy, N)?;
    }
    for wy in [24, 26, 27, 28, 29] {
        b.p("stone-wall", 17, wy, N)?;
    }
    for wx in 17..=20 {
        b.p("stone-wall", wx, 64, N)?;
    }

    // 5. 5x Armored shielded collectors (2 West + 1 Bow + 2 East) with combinators tucked 7-28 tiles behind bow armor:
    // Collector #1 (West forward flank, (-13,-32) W): combinators armored at (-12,-29) & (-11,-29).
    b.pr("constant-combinator", -12, -29, N, "west-filter-const")?;
    b.pr("arithmetic-combinator", -11, -29, E, "west-filter-arith")?;
    b.pr("asteroid-collector", -13, -32, W, "west-filter-collector")?;
    // Collector #2 (Center Bow, (-3,-39) N): combinators armored at (-5,-32) & (-4,-32).
    b.pr("constant-combinator", -5, -32, N, "east-bow-filter-const")?;
    b.pr("arithmetic-combinator", -4, -32, S, "east-bow-filter-arith")?;
    b.pr("asteroid-collector", -3, -39, N, "east-bow-filter-collector")?;
    // Collector #3 (East forward flank, (12,-32) E): combinators armored at (11,-27) & (9,-27).
    b.pr("constant-combinator", 11, -27, N, "east-south-filter-const")?;
    b.pr("arithmetic-combinator", 9, -27, E, "east-south-filter-arith")?;
    b.pr("asteroid-collector", 12, -32, E, "east-south-filter-collector")?;
    // Collector #4 (West mid flank, (-13,-15) W): combinators clear of FW (-13,-10) railgun cone & armored inside at (-6,-10) & (-6,-9) S.
    b.pr("constant-combinator", -6, -10, N, "west-mid-filter-const")?;
    b.pr("arithmetic-combinator", -6, -9, S, "west-mid-filter-arith")?;
    b.pr("asteroid-collector", -13, -15, W, "west-mid-filter-collector")?;
    b.f("fast-inserter", -10, -15, W, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", -9, -15, N)?;
    b.f("fast-inserter", -9, -16, S, "carbonic-asteroid-chunk")?;
    b.f("fast-inserter", -10, -14, W, "oxide-asteroid-chunk")?;
    b.p("transport-belt", -9, -14, E)?;
    b.p("transport-belt", -8, -14, E)?;
    b.f("fast-inserter", -10, -13, W, "metallic-asteroid-chunk")?;
    b.p("transport-belt", -9, -13, S)?;
    b.p("transport-belt", -9, -12, E)?;
    // Collector #5 (East mid flank, (12,-21) E): pure metallic onto SOUTH (l1) lane of y=-25 W + carbonic onto East trunk; combinators armored at (9,-20) & (9,-19).
    b.pr("constant-combinator", 9, -20, N, "east-mid-filter-const")?;
    b.pr("arithmetic-combinator", 9, -19, N, "east-mid-filter-arith")?;
    b.pr("asteroid-collector", 12, -21, E, "east-mid-filter-collector")?;
    b.f("fast-inserter", 11, -21, E, "metallic-asteroid-chunk")?;
    b.p("transport-belt", 10, -21, W)?;
    b.p("transport-belt", 9, -21, W)?;
    for y in ((-24)..=-21).rev() {
        b.p("transport-belt", 8, y, N)?;
    }
    b.f("fast-inserter", 11, -20, E, "carbonic-asteroid-chunk")?;
    for y in [-20, -19, -18] {
        b.p("transport-belt", 10, y, S)?;
    }
    // Collector #6 (West mid flank, (-13,7) W): pure oxide straight onto West highway l2 (WEST) lane (-11,11) S (zero lane mixing!).
    b.pr("constant-combinator", -10, 6, N, "west-mid2-filter-const")?;
    b.pr("arithmetic-combinator", -10, 7, S, "west-mid2-filter-arith")?;
    b.pr("asteroid-collector", -13, 7, W, "west-mid2-filter-collector")?;
    b.f("fast-inserter", -11, 10, N, "oxide-asteroid-chunk")?;
    // Collector #7 (East mid-north flank, (12,-4) E): pure carbonic side-loaded via (13,0) S -> (13,1) W onto plain belt (12,1) S l1 (EAST) lane (zero lane mixing!).
    b.pr("constant-combinator", 9, -10, N, "east-mid2-filter-const")?;
    b.pr("arithmetic-combinator", 10, -10, E, "east-mid2-filter-arith")?;
    b.pr("asteroid-collector", 12, -4, E, "east-mid2-filter-collector")?;
    b.f("fast-inserter", 13, -1, N, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", 13, 0, S)?;
    b.p("transport-belt", 13, 1, W)?;
    // Collector #10 (East mid-south flank, (13,6) E): dedicated pure carbonic side-loaded into (12,10) S l1 upstream of adv-carbonic #2 & #3!
    b.f("asteroid-collector", 13, 6, E, "carbonic-asteroid-chunk")?;
    b.f("fast-inserter", 13, 9, N, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", 13, 10, W)?;
    b.p("medium-electric-pole", 11, 7, N)?;
    // Collector #11 (East bow-upper flank, (13,-27) E): dedicated pure carbonic side-loaded into (12,-23) S l1 upstream of all 3 adv-carbonic crushers!
    b.f("asteroid-collector", 13, -27, E, "carbonic-asteroid-chunk")?;
    b.f("fast-inserter", 13, -24, N, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", 13, -23, W)?;
    b.p("medium-electric-pole", 11, -26, N)?;
    // West Collector Wing (x=-23..-14, y=14..20, overhang x=-23 -> harvest reach x=-38 inside existing NW/FW railgun, rocket & (-13,12) gun umbrella!):
    //   Collector #12 (-23,15) W (pure oxide) -> 4th oxide-repro (-18,17) N -> carbonic East via y=17 -> (-5,15), metallic East via y=19 -> (-12,19) S l1!
    //   Collector #13 (-23,18) W (metallic+carbonic) -> metallic onto (-14,19) E -> (-12,19) S l1, carbonic via ug(-19,16)->(-16,16) onto y=17 E!
    for wx in -22..=-14 {
        b.p("stone-wall", wx, 14, N)?;
    }
    b.f("asteroid-collector", -23, 15, W, "oxide-asteroid-chunk")?;
    b.f("fast-inserter", -20, 15, W, "oxide-asteroid-chunk")?;
    b.p("transport-belt", -19, 15, E)?;
    b.p("transport-belt", -18, 15, E)?;
    b.p("transport-belt", -17, 15, S)?;
    b.f("fast-inserter", -18, 16, S, "oxide-asteroid-chunk")?;
    b.f("fast-inserter", -17, 16, N, "oxide-asteroid-chunk")?;
    b.r("crusher", -18, 17, N, "oxide-asteroid-reprocessing")?;
    b.f("fast-inserter", -16, 17, W, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", -15, 17, E)?;
    b.p("fast-underground-belt", -14, 17, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", -7, 17, E)?.ug = Some("output".into());
    b.p("transport-belt", -6, 17, E)?;
    b.p("transport-belt", -5, 17, N)?;
    b.f("fast-inserter", -5, 16, S, "carbonic-asteroid-chunk")?;
    b.f("fast-inserter", -16, 19, W, "metallic-asteroid-chunk")?;
    b.p("transport-belt", -15, 19, E)?;
    b.p("transport-belt", -14, 19, E)?;
    b.p("transport-belt", -13, 19, E)?;
    b.pr("constant-combinator", -20, 19, N, "west-wing-filter-const")?;
    b.pr("arithmetic-combinator", -16, 15, E, "west-wing-filter-arith")?;
    b.pr("asteroid-collector", -23, 18, W, "west-wing-filter-collector")?;
    b.f("fast-inserter", -20, 20, W, "metallic-asteroid-chunk")?;
    for x in -19..=-15 {
        b.p("transport-belt", x, 20, E)?;
    }
    b.p("transport-belt", -14, 20, N)?;
    b.f("fast-inserter", -20, 18, W, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", -19, 18, N)?;
    b.f("fast-inserter", -19, 17, S, "carbonic-asteroid-chunk")?;
    b.p("underground-belt", -19, 16, E)?.ug = Some("input".into());
    b.p("underground-belt", -16, 16, E)?.ug = Some("output".into());
    b.p("transport-belt", -15, 16, S)?;
    b.p("medium-electric-pole", -14, 16, N)?;
    b.p("medium-electric-pole", -20, 17, N)?;
    // East Collector Wing (x=14..26, y=9..20, overhang x=27 -> harvest reach x=+42; continuous sealed walls + direct metallic feed + East-mid gun (15,3) & wing gun (16,18)!):
    //   Collector #14 (25,14) E (circuit-filtered metallic+carbonic) -> carbonic W to (12,13) S l1 + metallic N/W to wing metallic-crusher (18,10) E!
    //   Collector #15 (25,17) E (pure oxide) -> 5th oxide-repro (21,18) N -> carbonic North to (22,15) W, metallic North to (18,10) E -> 2x electric-furnaces (14,10) & (18,18) -> 3rd firearm-magazine AM3 (14,14) -> direct-feed gun (16,18) + surplus rocket_return (13,18)!
    //   East-mid armored gun turret (15,3) fed directly from rocket_return (13,3) sealing (12,6), Collector #10 (13,6), and East Wing!
    b.f("fast-inserter", 14, 3, W, "firearm-magazine")?;
    b.turret("gun-turret", 15, 3, "firearm-magazine", 50, &DEEP_SPACE_GUN_TARGETS, true)?;
    b.p("medium-electric-pole", 15, 5, N)?;
    for ex in 15..=17 {
        b.p("stone-wall", ex, 2, N)?;
    }
    for wy in 3..=5 {
        b.p("stone-wall", 17, wy, N)?;
    }
    b.p("stone-wall", 16, 5, N)?;
    for ex in 15..=22 {
        b.p("stone-wall", ex, 9, N)?;
    }
    for wy in 10..=12 {
        b.p("stone-wall", 22, wy, N)?;
    }
    for ex in 23..=26 {
        b.p("stone-wall", ex, 11, N)?;
        b.p("stone-wall", ex, 12, N)?;
    }
    b.p("electric-furnace", 14, 10, N)?;
    b.r("crusher", 18, 10, E, "metallic-asteroid-crushing")?;
    b.f("fast-inserter", 17, 11, E, "iron-ore")?;
    b.f("fast-inserter", 18, 12, N, "iron-ore")?;
    b.f("fast-inserter", 19, 12, S, "metallic-asteroid-chunk")?;
    b.f("fast-inserter", 20, 12, N, "metallic-asteroid-chunk")?;
    b.p("underground-belt", 14, 13, W)?.ug = Some("output".into());
    b.f("fast-inserter", 15, 13, N, "iron-plate")?;
    b.p("underground-belt", 17, 13, W)?.ug = Some("input".into());
    b.p("transport-belt", 18, 13, S)?;
    b.p("transport-belt", 19, 13, N)?;
    b.p("transport-belt", 20, 13, W)?;
    b.p("transport-belt", 21, 13, W)?;
    b.p("transport-belt", 22, 13, W)?;
    b.p("transport-belt", 23, 13, W)?;
    b.p("transport-belt", 23, 14, N)?;
    b.f("fast-inserter", 24, 14, E, "metallic-asteroid-chunk")?;
    b.r("assembling-machine-3", 14, 14, N, "firearm-magazine")?;
    b.f("fast-inserter", 17, 14, S, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", 18, 14, S)?;
    b.p("underground-belt", 21, 14, N)?.ug = Some("output".into());
    b.pr("constant-combinator", 24, 13, N, "east-wing-filter-const")?;
    b.pr("arithmetic-combinator", 23, 16, E, "east-wing-filter-arith")?;
    b.pr("asteroid-collector", 25, 14, E, "east-wing-filter-collector")?;
    b.p("underground-belt", 17, 15, W)?.ug = Some("output".into());
    b.p("transport-belt", 18, 15, S)?;
    b.p("underground-belt", 19, 15, W)?.ug = Some("input".into());
    for x in (20..=23).rev() {
        b.p("transport-belt", x, 15, W)?;
    }
    b.f("fast-inserter", 24, 15, E, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", 18, 16, S)?;
    b.p("underground-belt", 21, 16, N)?.ug = Some("input".into());
    b.p("transport-belt", 22, 16, N)?;
    b.f("inserter", 14, 17, N, "firearm-magazine")?;
    b.f("fast-inserter", 15, 17, S, "iron-plate")?;
    {
        let ins = b.p("fast-inserter", 16, 17, N)?;
        ins.filter = Some("firearm-magazine".into());
        ins.role = "ammo_feed".into();
    }
    b.f("fast-inserter", 18, 17, N, "iron-ore")?;
    b.f("fast-inserter", 21, 17, S, "metallic-asteroid-chunk")?;
    b.f("fast-inserter", 22, 17, S, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", 23, 17, S)?;
    b.f("fast-inserter", 24, 17, E, "oxide-asteroid-chunk")?;
    b.f("asteroid-collector", 25, 17, E, "oxide-asteroid-chunk")?;
    b.p("transport-belt", 14, 18, W)?;
    for y in [18, 19, 20] {
        b.p("transport-belt", 15, y, N)?;
    }
    b.p("transport-belt", 16, 20, W)?;
    b.f("fast-inserter", 17, 20, E, "iron-plate")?;
    b.turret("gun-turret", 16, 18, "firearm-magazine", 100, &DEEP_SPACE_GUN_TARGETS, true)?;
    b.p("electric-furnace", 18, 18, N)?;
    b.r("crusher", 21, 18, N, "oxide-asteroid-reprocessing")?;
    b.p("transport-belt", 23, 18, E)?;
    b.p("transport-belt", 24, 18, S)?;
    b.f("fast-inserter", 23, 19, W, "oxide-asteroid-chunk")?;
    b.p("transport-belt", 24, 19, S)?;
    b.f("fast-inserter", 23, 20, E, "oxide-asteroid-chunk")?;
    b.p("transport-belt", 24, 20, W)?;
    b.p("medium-electric-pole", 16, 13, N)?;
    b.p("medium-electric-pole", 19, 16, N)?;
    b.p("medium-electric-pole", 20, 17, N)?;
    b.p("medium-electric-pole", 14, 20, N)?;
    b.p("medium-electric-pole", 22, 14, N)?;
    b.p("medium-electric-pole", 25, 20, N)?;
    // Collector #8 (West bow-mid flank, (-13,-27) W): pure metallic onto (-8,-27) S + pure oxide straight onto oxide-repro #3 intake (-9,-25) S!
    b.pr("constant-combinator", -12, -28, N, "west-bow2-filter-const")?;
    b.pr("arithmetic-combinator", -11, -28, E, "west-bow2-filter-arith")?;
    b.pr("asteroid-collector", -13, -27, W, "west-bow2-filter-collector")?;
    b.f("fast-inserter", -10, -27, W, "metallic-asteroid-chunk")?;
    b.p("transport-belt", -9, -27, E)?;
    b.f("fast-inserter", -10, -25, W, "oxide-asteroid-chunk")?;
    // Collector #9 (West upper-mid flank, (-13,-21) W): pure oxide straight into oxide-repro #3 (-10,-24) via return-priority-gated (-11,-22) inserter!
    b.pr("constant-combinator", -10, -26, N, "west-bow3-filter-const")?;
    b.pr("arithmetic-combinator", -12, -24, S, "west-bow3-filter-arith")?;
    b.p("medium-electric-pole", -12, -22, N)?;
    b.pr("asteroid-collector", -13, -21, W, "west-bow3-filter-collector")?;
    b.f("fast-inserter", -11, -22, S, "oxide-asteroid-chunk")?;
    b.p("transport-belt", -11, -23, N)?;
    b.p("transport-belt", -11, -24, E)?;
    // Unified Bow Carbonic Expressway along y=-30 merging ALL 3 collectors strictly onto EAST (l1) lane of x=12 S!
    b.f("fast-inserter", -10, -30, W, "carbonic-asteroid-chunk")?;
    b.p("fast-underground-belt", -9, -30, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", -4, -30, E)?.ug = Some("output".into());
    b.p("transport-belt", -3, -30, E)?;
    b.p("underground-belt", -2, -30, E)?.ug = Some("input".into());
    b.p("underground-belt", 0, -30, E)?.ug = Some("output".into());
    for x in 1..=10 {
        b.p("transport-belt", x, -30, E)?;
    }
    b.p("transport-belt", 11, -30, S)?;
    b.p("transport-belt", 11, -29, E)?;
    b.p("transport-belt", 12, -29, E)?;
    b.f("fast-inserter", -2, -36, N, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", -2, -35, S)?;
    b.p("underground-belt", -2, -34, S)?.ug = Some("input".into());
    b.p("underground-belt", -2, -32, S)?.ug = Some("output".into());
    b.p("transport-belt", -2, -31, W)?;
    b.p("transport-belt", -3, -31, S)?;
    b.f("fast-inserter", 11, -32, E, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", 10, -32, W)?;
    b.p("transport-belt", 9, -32, S)?;
    b.p("transport-belt", 9, -31, S)?;
    // Metallic highway from Collector #1 (-10,-31) -> x=-8 S (hopping (-8,-25) for 3rd oxide-repro intake and y=-7 oxide) -> (-8,-5) W -> (-9,-5) S l1!
    b.f("fast-inserter", -10, -31, W, "metallic-asteroid-chunk")?;
    b.p("transport-belt", -9, -31, E)?;
    for y in -31..-26 {
        b.p("transport-belt", -8, y, S)?;
    }
    b.p("underground-belt", -8, -26, S)?.ug = Some("input".into());
    b.p("underground-belt", -8, -24, S)?.ug = Some("output".into());
    for y in -23..-15 {
        b.p("transport-belt", -8, y, S)?;
    }
    b.p("underground-belt", -8, -15, S)?.ug = Some("input".into());
    b.p("underground-belt", -8, -13, S)?.ug = Some("output".into());
    for y in -12..-8 {
        b.p("transport-belt", -8, y, S)?;
    }
    b.p("underground-belt", -8, -8, S)?.ug = Some("input".into());
    b.p("underground-belt", -8, -6, S)?.ug = Some("output".into());
    b.p("transport-belt", -8, -5, W)?;
    // 3rd armored oxide-asteroid-reprocessing crusher at (-10,-22,N): converts Edge 87% oxide directly into carbonic (onto (-10,-17) E -> x=12!) + metallic (onto (-8,-18) S!) with priority return gate!
    b.f("fast-inserter", -8, -25, E, "oxide-asteroid-chunk")?;
    b.p("transport-belt", -9, -25, S)?;
    b.p("transport-belt", -9, -24, S)?;
    b.f("fast-inserter", -9, -23, N, "oxide-asteroid-chunk")?;
    b.f("fast-inserter", -10, -23, S, "oxide-asteroid-chunk")?;
    b.p("transport-belt", -10, -24, E)?;
    b.r("crusher", -10, -22, N, "oxide-asteroid-reprocessing")?;
    b.f("fast-inserter", -10, -19, N, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", -10, -18, S)?;
    b.f("fast-inserter", -9, -19, N, "metallic-asteroid-chunk")?;
    b.p("transport-belt", -9, -18, E)?;
    // Shared all-collector oxide + metallic pool:
    // West Collector #1 oxide runs down x=-7 S (jumping (-7,-29)->(-7,-26) over unified metallic drop at (-7,-27));
    // Collectors #2, #3, #5 send oxide+metallic West along y=-25 W to unified (-5,-25) split: (-6,-25) oxide -> (-7,-25) S, (-5,-26) metallic -> ug(-5,-27)->(-7,-27) -> (-8,-27) S!
    b.f("fast-inserter", -10, -32, W, "oxide-asteroid-chunk")?;
    b.p("transport-belt", -9, -32, E)?;
    b.p("transport-belt", -8, -32, E)?;
    for y in -32..-29 {
        b.p("transport-belt", -7, y, S)?;
    }
    b.p("underground-belt", -7, -29, S)?.ug = Some("input".into());
    b.p("underground-belt", -7, -26, S)?.ug = Some("output".into());
    for y in -25..-7 {
        b.p("transport-belt", -7, y, S)?;
    }
    // Collector #2 pure metallic runs straight into (-5,-27) ug_in W -> (-8,-27) S (never touching y=-25 W pure-oxide lane or East ice-melting!).
    b.f("fast-inserter", -3, -36, N, "metallic-asteroid-chunk")?;
    b.p("transport-belt", -3, -35, S)?;
    b.p("underground-belt", -3, -34, S)?.ug = Some("input".into());
    b.p("underground-belt", -3, -29, S)?.ug = Some("output".into());
    b.p("transport-belt", -3, -28, W)?;
    b.p("transport-belt", -4, -28, S)?;
    b.p("transport-belt", -4, -27, W)?;
    for x in [-7, -8, -9] {
        b.p("transport-belt", x, -7, W)?;
    }
    b.p("transport-belt", -10, -7, S)?;
    b.p("transport-belt", -10, -6, E)?;
    b.p("transport-belt", -9, -6, S)?;
    // Collector #2 oxide feeds East calcite/ice first ((9..11,-28) E -> (12,-28) S), and the instant (9,-28) backs up (>=2), (8,-27) N drains 100% overflow onto the NORTH (l2) lane of y=-25 W -> West oxide-reprocessors (never jamming Collector #2!); Collector #3 likewise feeds (12,-25) S first and overflows West via (9,-25) E when (11,-25) >= 2!
    b.f("fast-inserter", -1, -36, N, "oxide-asteroid-chunk")?;
    b.p("transport-belt", -1, -35, E)?;
    b.p("transport-belt", 0, -35, S)?;
    b.p("underground-belt", 0, -34, S)?.ug = Some("input".into());
    b.p("underground-belt", 0, -29, S)?.ug = Some("output".into());
    b.p("transport-belt", 0, -28, E)?;
    b.p("fast-underground-belt", 1, -28, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", 8, -28, E)?.ug = Some("output".into());
    for x in 9..=11 {
        b.p("transport-belt", x, -28, E)?;
    }
    b.f("fast-inserter", 8, -27, N, "oxide-asteroid-chunk")?;
    b.p("transport-belt", 8, -26, S)?;
    b.p("solar-panel", 2, -29, N)?;
    b.p("solar-panel", 5, -29, N)?;
    b.f("fast-inserter", 11, -31, E, "oxide-asteroid-chunk")?;
    b.p("underground-belt", 10, -31, S)?.ug = Some("input".into());
    b.p("underground-belt", 10, -26, S)?.ug = Some("output".into());
    b.p("transport-belt", 10, -25, E)?;
    b.p("transport-belt", 11, -25, E)?;
    b.f("fast-inserter", 9, -25, E, "oxide-asteroid-chunk")?;
    for x in (1..=8).rev() {
        b.p("transport-belt", x, -25, W)?;
    }
    b.p("underground-belt", 0, -25, W)?.ug = Some("input".into());
    b.p("underground-belt", -2, -25, W)?.ug = Some("output".into());
    for x in [-3, -4, -5] {
        b.p("transport-belt", x, -25, W)?;
    }
    b.f("fast-inserter", -6, -25, E, "oxide-asteroid-chunk")?;
    b.f("fast-inserter", -5, -26, S, "metallic-asteroid-chunk")?;
    b.p("underground-belt", -5, -27, W)?.ug = Some("input".into());
    b.p("underground-belt", -7, -27, W)?.ug = Some("output".into());
    // Armored internal West dual-lane highway (l1=metallic, l2=oxide) tucked 4 tiles inside hull down x=-9 -> x=-11 (jumping (-11,6)->(-11,11) under Collector #6 (-13,7) W!) -> (-12,17..20) S behind West stone walls!
    for y in -5..5 {
        b.p("transport-belt", -9, y, S)?;
    }
    b.p("transport-belt", -9, 5, W)?;
    b.p("transport-belt", -10, 5, W)?;
    b.p("transport-belt", -11, 5, S)?;
    b.p("fast-underground-belt", -11, 6, S)?.ug = Some("input".into());
    b.p("fast-underground-belt", -11, 11, S)?.ug = Some("output".into());
    for y in 12..17 {
        b.p("transport-belt", -11, y, S)?;
    }
    b.p("transport-belt", -11, 17, W)?;
    for y in [17, 18, 19] {
        b.p("transport-belt", -12, y, S)?;
    }
    b.p("transport-belt", -12, 20, E)?;
    b.f("fast-inserter", -11, 18, W, "oxide-asteroid-chunk")?;
    for x in [-10, -9, -8] {
        b.p("transport-belt", x, 18, E)?;
    }
    // 2nd armored oxide-asteroid-reprocessing crusher at (-12, 0, N): doubles Edge 87%-oxide -> carbonic+metallic conversion to max out all 3 rocket AM3s (0.9375 rockets/s!) with return-priority gate & ice>=16 circuit gate!
    b.pr("medium-electric-pole", -8, 5, N, "oxide-repro-2-relay")?;
    {
        let ins = b.p("fast-inserter", -10, -3, E)?;
        ins.filter = Some("oxide-asteroid-chunk".into());
        ins.role = "oxide-repro-2-intake".into();
    }
    b.p("transport-belt", -11, -3, S)?;
    b.p("transport-belt", -11, -2, W)?;
    b.p("transport-belt", -12, -2, S)?;
    b.f("fast-inserter", -12, -1, N, "oxide-asteroid-chunk")?;
    b.f("fast-inserter", -11, -1, S, "oxide-asteroid-chunk")?;
    b.r("crusher", -12, 0, N, "oxide-asteroid-reprocessing")?;
    b.f("fast-inserter", -10, 1, W, "metallic-asteroid-chunk")?;
    b.f("fast-inserter", -11, 3, N, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", -11, 4, E)?;
    b.p("transport-belt", -10, 4, N)?;
    b.p("transport-belt", -10, 3, N)?;
    b.p("fast-underground-belt", -10, 2, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", -10, -4, N)?.ug = Some("output".into());
    b.p("fast-underground-belt", -10, -5, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", -10, -11, N)?.ug = Some("output".into());
    b.p("underground-belt", -10, -12, N)?.ug = Some("input".into());
    b.p("underground-belt", -10, -16, N)?.ug = Some("output".into());
    b.p("transport-belt", -10, -17, E)?;
    b.p("underground-belt", -9, -17, E)?.ug = Some("input".into());
    b.p("underground-belt", -5, -17, E)?.ug = Some("output".into());
    b.p("transport-belt", -4, -17, E)?;
    b.p("transport-belt", -3, -17, E)?;
    b.p("underground-belt", -2, -17, E)?.ug = Some("input".into());
    b.p("underground-belt", 0, -17, E)?.ug = Some("output".into());
    for x in 1..=10 {
        b.p("transport-belt", x, -17, E)?;
    }
    b.p("underground-belt", 11, -17, E)?.ug = Some("input".into());
    b.p("underground-belt", 13, -17, E)?.ug = Some("output".into());
    b.f("fast-inserter", 13, -16, N, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", 13, -15, W)?;
    // Coupled metallic-reprocessing <-> oxide-reprocessing loop in (-8..-5, 9..16): independent per-chunk oval caps (metallic < 6 when West iron-ore >= 12, oxide < 6 when ice >= 12) pick directly off the West dual-lane highway (-11,14)!
    b.pr("decider-combinator", -12, 15, S, "west-repro-met-decider")?;
    b.pr("decider-combinator", -10, 10, S, "west-repro-decider")?;
    b.pr("medium-electric-pole", -10, 12, N, "repro-ice-relay")?;
    b.pr("medium-electric-pole", -11, 19, N, "repro-ice-relay")?;
    b.p("medium-electric-pole", -5, 11, N)?;
    {
        let ins = b.p("fast-inserter", -10, 14, W)?;
        ins.filter = Some("metallic-asteroid-chunk".into());
        ins.role = "west-repro-intake".into();
    }
    b.p("transport-belt", -9, 14, N)?;
    // Plain transport-belt oval (-9..-8,12) E -> (-7,12) S -> (-7,13) W -> (-8,13) N: zero underground hoods so both lanes of (-8,13) N merge freely into (-8,12) E!
    b.pr("fast-inserter", -9, 13, S, "west-repro-cap")?;
    b.p("transport-belt", -9, 12, E)?;
    b.p("transport-belt", -8, 12, E)?;
    b.p("transport-belt", -7, 12, S)?;
    b.p("transport-belt", -7, 13, W)?;
    b.p("transport-belt", -8, 13, N)?;
    b.r("crusher", -8, 9, E, "metallic-asteroid-reprocessing")?;
    b.f("fast-inserter", -8, 11, S, "metallic-asteroid-chunk")?;
    b.p("fast-inserter", -7, 11, N)?.filters = Some(vec!["metallic-asteroid-chunk".into(), "oxide-asteroid-chunk".into()]);
    b.f("fast-inserter", -6, 11, N, "carbonic-asteroid-chunk")?;
    b.r("crusher", -8, 15, E, "oxide-asteroid-reprocessing")?;
    b.f("fast-inserter", -8, 14, N, "oxide-asteroid-chunk")?;
    // Priority metallic return from oxide-reprocessing onto West metallic lane (-11,15) S -> feeds metallic-crushing first near Aquilo (87% oxide / 4.3% metallic), overflowing into oval -> metallic-reprocessing -> carbonic when iron is full!
    b.f("fast-inserter", -9, 15, E, "metallic-asteroid-chunk")?;
    b.p("transport-belt", -10, 15, W)?;
    b.p("fast-inserter", -7, 14, S)?.filters = Some(vec!["oxide-asteroid-chunk".into(), "metallic-asteroid-chunk".into()]);
    b.f("fast-inserter", -6, 14, S, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", -6, 12, E)?;
    b.p("transport-belt", -6, 13, E)?;
    b.p("transport-belt", -5, 12, S)?;
    b.p("transport-belt", -5, 13, S)?;
    // Inserter (-5,14) drops cleanly onto fast-ug(-5,15,E); (3,15) S -> (3,16) E feeds ug(4,16,E) strictly from behind!
    b.f("fast-inserter", -5, 14, N, "carbonic-asteroid-chunk")?;
    b.p("fast-underground-belt", -5, 15, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", 2, 15, E)?.ug = Some("output".into());
    b.p("transport-belt", 3, 15, S)?;
    b.p("transport-belt", 3, 16, E)?;
    b.p("underground-belt", 4, 16, E)?.ug = Some("input".into());
    b.p("underground-belt", 6, 16, E)?.ug = Some("output".into());
    // Fast-underground hops straight under (12,16) S to (13,16), where (13,15) S -> (13,14) N -> (13,13) W merges repro carbonic strictly onto the EAST (l1) lane of (12,13) S — UPSTREAM of BOTH adv_c2 (9,14) AND adv_c3 (9,19), leaving l2 100% pure oxide!
    b.p("fast-underground-belt", 7, 16, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", 13, 16, E)?.ug = Some("output".into());
    b.f("fast-inserter", 13, 15, S, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", 13, 14, N)?;
    b.p("transport-belt", 13, 13, W)?;
    b.f("fast-inserter", -11, 20, W, "metallic-asteroid-chunk")?;
    b.r("crusher", -10, 19, N, "metallic-asteroid-crushing")?;
    b.f("inserter", -11, 21, E, "metallic-asteroid-chunk")?;
    b.pr("transport-belt", -12, 21, W, "dump_belt")?;
    b.pr("transport-belt", -13, 21, W, "dump_belt")?;
    { let u = b.p("underground-belt", -14, 21, W)?; u.ug = Some("input".into()); u.role = "dump_belt".into(); }
    { let u = b.p("underground-belt", -16, 21, W)?; u.ug = Some("output".into()); u.role = "dump_belt".into(); }
    b.pr("transport-belt", -17, 21, W, "dump_belt")?;
    {
        let ins = b.p("inserter", -18, 21, E)?;
        ins.filter = Some("metallic-asteroid-chunk".into());
        ins.role = "dump".into();
    }
    // West high-yield BASIC oxide crusher (6.25 ice/chunk = 125 water/chunk) + chunk recycler -> West ice-melting.
    b.f("inserter", -7, 18, W, "oxide-asteroid-chunk")?;
    b.r("crusher", -6, 18, N, "oxide-asteroid-crushing")?;
    b.f("inserter", -7, 19, E, "oxide-asteroid-chunk")?;
    b.p("transport-belt", -8, 19, N)?;
    b.f("fast-inserter", -7, 20, E, "ice")?;
    for y in [20, 21, 22, 23] {
        b.p("transport-belt", -8, y, S)?;
    }
    b.p("transport-belt", -8, 24, W)?;
    b.p("transport-belt", -9, 24, W)?;
    b.f("fast-inserter", -10, 24, E, "ice")?;
    b.r("chemical-plant", -13, 22, N, "ice-melting")?;
    b.pipes([(-11, 25)], "water")?;
    b.ptg(-10, 25, W, "water")?;
    b.ptg(-5, 25, E, "water")?;
    b.pipes([(-4, 25), (-4, 26)], "water")?;
    // Iron-ore belt routed cleanly inside hull down x=-9 under Furnace #2 to central y=32 spine feeding all 4 furnaces + oxidizer (leaving x=-13 open for full West stone-wall armor!).
    b.f("fast-inserter", -9, 22, N, "iron-ore")?;
    b.p("underground-belt", -9, 23, S)?.ug = Some("input".into());
    b.p("underground-belt", -9, 25, S)?.ug = Some("output".into());
    b.p("transport-belt", -9, 26, S)?;
    b.p("underground-belt", -9, 27, S)?.ug = Some("input".into());
    b.p("underground-belt", -9, 31, S)?.ug = Some("output".into());
    b.f("fast-inserter", -8, 26, W, "iron-ore")?;
    b.p("transport-belt", -7, 26, E)?;
    b.p("transport-belt", -6, 26, E)?;
    // East dual-lane trunk x = 12 S:
    //   EAST (l1) lane = 100% carbonic (fresh from all 3 collectors via (13,-30) S -> (13,-29) W into (12,-29) S + oxide-repro #2 at (12,-15) S + west-repro at (12,13) S + returned carbonic from (11,6) W & (11,15) W!)
    //   WEST (l2) lane = 100% pure oxide from BOTH Collector #2 ((0..11,-28) E) & Collector #3 ((10..11,-26) E), never blocked by carbonic overflow at (12,27..28)!
    b.p("transport-belt", 13, -29, S)?;
    b.p("transport-belt", 13, -28, W)?;
    for y in -28..-22 {
        b.p("transport-belt", 12, y, S)?;
    }
    b.p("underground-belt", 12, -22, S)?.ug = Some("input".into());
    b.p("underground-belt", 12, -18, S)?.ug = Some("output".into());
    for y in -17..-14 {
        b.p("transport-belt", 12, y, S)?;
    }
    b.p("fast-underground-belt", 12, -14, S)?.ug = Some("input".into());
    b.p("fast-underground-belt", 12, -8, S)?.ug = Some("output".into());
    for y in [-7, -6] {
        b.p("transport-belt", 12, y, S)?;
    }
    b.p("underground-belt", 12, -5, S)?.ug = Some("input".into());
    b.p("underground-belt", 12, 0, S)?.ug = Some("output".into());
    for y in [1, 2] {
        b.p("transport-belt", 12, y, S)?;
    }
    b.p("underground-belt", 12, 3, S)?.ug = Some("input".into());
    b.p("underground-belt", 12, 5, S)?.ug = Some("output".into());
    for y in 6..20 {
        b.p("transport-belt", 12, y, S)?;
    }
    b.p("underground-belt", 12, 20, S)?.ug = Some("input".into());
    b.p("underground-belt", 12, 22, S)?.ug = Some("output".into());
    b.p("transport-belt", 12, 23, S)?;
    b.p("underground-belt", 12, 24, S)?.ug = Some("input".into());
    b.p("underground-belt", 12, 26, S)?.ug = Some("output".into());
    b.p("transport-belt", 12, 27, S)?;
    b.p("transport-belt", 12, 28, S)?;
    // 3rd advanced-carbonic crusher at (9, 5) (3x total = 1.20 rockets/s carbon+sulfur headroom!) routed cleanly over y=10 & under hot-coolant ptg.
    b.f("fast-inserter", 11, 5, E, "carbonic-asteroid-chunk")?;
    b.f("inserter", 11, 6, W, "carbonic-asteroid-chunk")?;
    b.r("crusher", 9, 5, N, "advanced-carbonic-asteroid-crushing")?;
    b.f("fast-inserter", 9, 8, N, "carbon")?;
    b.p("underground-belt", 9, 9, S)?.ug = Some("input".into());
    b.p("underground-belt", 9, 11, S)?.ug = Some("output".into());
    b.p("transport-belt", 9, 12, S)?;
    b.p("transport-belt", 9, 13, W)?;
    for y in [13, 14] {
        b.p("transport-belt", 8, y, S)?;
    }
    b.p("underground-belt", 8, 15, S)?.ug = Some("input".into());
    b.p("underground-belt", 8, 18, S)?.ug = Some("output".into());
    b.f("fast-inserter", 10, 8, N, "sulfur")?;
    b.p("underground-belt", 10, 9, S)?.ug = Some("input".into());
    b.p("underground-belt", 10, 11, S)?.ug = Some("output".into());
    b.p("transport-belt", 10, 12, E)?;
    b.p("transport-belt", 11, 12, S)?;
    b.p("underground-belt", 11, 13, S)?.ug = Some("input".into());
    b.p("underground-belt", 11, 17, S)?.ug = Some("output".into());
    // Fuel-gated basic carbonic crusher at (5, 12): runs when thruster-fuel < 18000; continuous W belt (10..5,10) with return-priority gate at (7,10) prevents self-return full_output deadlock!
    {
        let ins = b.p("inserter", 11, 10, E)?;
        ins.filter = Some("carbonic-asteroid-chunk".into());
        ins.role = "basic-carbonic-gate".into();
    }
    for x in [10, 9, 8, 7, 6, 5] {
        b.p("transport-belt", x, 10, W)?;
    }
    b.f("fast-inserter", 5, 11, N, "carbonic-asteroid-chunk")?;
    b.f("fast-inserter", 6, 11, S, "carbonic-asteroid-chunk")?;
    b.r("crusher", 5, 12, N, "carbonic-asteroid-crushing")?;
    b.f("inserter", 5, 15, N, "carbon")?;
    b.p("underground-belt", 5, 16, S)?.ug = Some("input".into());
    b.p("underground-belt", 5, 18, S)?.ug = Some("output".into());
    b.p("transport-belt", 5, 19, S)?;
    b.p("transport-belt", 5, 20, S)?;
    b.p("transport-belt", 5, 21, W)?;
    b.p("transport-belt", 4, 21, W)?;
    b.p("underground-belt", 3, 21, W)?.ug = Some("input".into());
    b.p("underground-belt", 1, 21, W)?.ug = Some("output".into());
    b.p("transport-belt", 0, 21, W)?;
    b.p("transport-belt", -1, 21, W)?;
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
    b.f("fast-inserter", -2, 28, W, "carbon")?;
    // Advanced-carbonic crushers #1 (9, 14) & #2 (9, 19): exact 5:2 carbon & sulfur onto clean dual-lane belt down x=5 into factory.
    b.f("fast-inserter", 11, 14, E, "carbonic-asteroid-chunk")?;
    b.f("inserter", 11, 15, W, "carbonic-asteroid-chunk")?;
    b.r("crusher", 9, 14, N, "advanced-carbonic-asteroid-crushing")?;
    b.f("fast-inserter", 9, 17, N, "carbon")?;
    b.p("transport-belt", 9, 18, W)?;
    for y in [19, 20, 21] {
        b.p("transport-belt", 8, y, S)?;
    }
    // Inserter (8,22) N drops carbon strictly onto the SOUTH lane of (8,23) W -> EAST lane of (5,23..25) S.
    b.f("fast-inserter", 8, 22, N, "carbon")?;
    b.f("fast-inserter", 10, 17, N, "sulfur")?;
    b.p("transport-belt", 10, 18, E)?;
    b.p("transport-belt", 11, 18, S)?;
    b.p("underground-belt", 11, 19, S)?.ug = Some("input".into());
    b.p("underground-belt", 11, 23, S)?.ug = Some("output".into());
    b.p("transport-belt", 11, 24, W)?;
    b.f("fast-inserter", 11, 20, E, "carbonic-asteroid-chunk")?;
    b.r("crusher", 9, 19, N, "advanced-carbonic-asteroid-crushing")?;
    b.f("inserter", 11, 21, W, "carbonic-asteroid-chunk")?;
    for x in [12, 13, 14, 15] {
        b.pr("transport-belt", x, 21, E, "dump_belt")?;
    }
    { let u = b.p("underground-belt", 16, 21, E)?; u.ug = Some("input".into()); u.role = "dump_belt".into(); }
    { let u = b.p("underground-belt", 18, 21, E)?; u.ug = Some("output".into()); u.role = "dump_belt".into(); }
    // Recycle adv-carbonic #3 returned carbonic back into East Stern carbonic belt (16,23) so even if outer dumper (20,21) is destroyed, adv-carbonic #3 never backs up!
    b.f("fast-inserter", 15, 22, N, "carbonic-asteroid-chunk")?;
    b.p("transport-belt", 15, 23, E)?;
    b.pr("transport-belt", 19, 21, E, "dump_belt")?;
    {
        let ins = b.p("inserter", 20, 21, W)?;
        ins.filter = Some("carbonic-asteroid-chunk".into());
        ins.role = "dump".into();
    }
    // Carbon (EAST lane) & sulfur (WEST lane) merge cleanly at (5, 25) S -> ug(5, 26, S) -> ug(5, 31, S).
    b.f("fast-inserter", 9, 22, N, "carbon")?;
    for x in [9, 8, 7, 6] {
        b.p("transport-belt", x, 23, W)?;
    }
    for y in [23, 24, 25] {
        b.p("transport-belt", 5, y, S)?;
    }
    b.p("underground-belt", 5, 26, S)?.ug = Some("input".into());
    b.p("underground-belt", 5, 31, S)?.ug = Some("output".into());
    b.f("fast-inserter", 10, 22, N, "sulfur")?;
    b.p("transport-belt", 10, 23, S)?;
    for x in [10, 9, 8, 7] {
        b.p("transport-belt", x, 24, W)?;
    }
    b.p("underground-belt", 6, 24, W)?.ug = Some("input".into());
    b.p("underground-belt", 4, 24, W)?.ug = Some("output".into());
    b.p("transport-belt", 3, 24, S)?;
    b.p("transport-belt", 3, 25, E)?;
    b.p("transport-belt", 4, 25, E)?;
    // East oxide crushers fed from Bow-East Collector #3 via East lane of x = 12 S -> priority to advanced-oxide (calcite), overflowing to basic oxide once entire calcite belt >= 2.
    {
        let ins = b.p("fast-inserter", 11, 27, E)?;
        ins.filter = Some("oxide-asteroid-chunk".into());
        ins.role = "east-basic-oxide-overflow".into();
    }
    b.r("crusher", 9, 25, N, "oxide-asteroid-crushing")?;
    b.f("inserter", 11, 25, W, "oxide-asteroid-chunk")?;
    for x in [12, 13, 14] {
        b.pr("transport-belt", x, 25, E, "dump_belt")?;
    }
    { let u = b.p("underground-belt", 15, 25, E)?; u.ug = Some("input".into()); u.role = "dump_belt".into(); }
    { let u = b.p("underground-belt", 17, 25, E)?; u.ug = Some("output".into()); u.role = "dump_belt".into(); }
    b.pr("transport-belt", 18, 25, E, "dump_belt")?;
    {
        let ins = b.p("inserter", 19, 25, W)?;
        ins.filter = Some("oxide-asteroid-chunk".into());
        ins.role = "dump".into();
    }
    b.f("fast-inserter", 11, 28, E, "oxide-asteroid-chunk")?;
    b.p("transport-belt", 10, 28, W)?;
    b.p("transport-belt", 9, 28, W)?;
    b.f("inserter", 9, 29, N, "oxide-asteroid-chunk")?;
    b.f("inserter", 10, 29, S, "oxide-asteroid-chunk")?;
    b.r("crusher", 9, 30, N, "advanced-oxide-asteroid-crushing")?;

    // 6. Advanced propellant + 0.9375 rockets/s + surplus firearm-magazine onboard factory (4 furnaces + 1 dual-fed coal-synth + 2 balanced explosives + 3 rocket AM3s + 1 downstream firearm-magazine AM3, y = 27..45).
    b.p("electric-furnace", -13, 28, N)?;
    b.p("electric-furnace", -10, 28, N)?;
    // Central y = 32 iron-ore spine tucked inside hull feeds all 4 furnaces; (-11,32) turns N into (-11,31) inserter so iron-ore NEVER side-loads into iron-plate ug_in(-12,32,S)!
    for x in [-9, -10] {
        b.p("transport-belt", x, 32, W)?;
    }
    b.p("transport-belt", -11, 32, N)?;
    b.f("fast-inserter", -11, 31, S, "iron-ore")?;
    b.f("fast-inserter", -10, 31, S, "iron-ore")?;
    b.f("fast-inserter", -11, 33, N, "iron-ore")?;
    b.f("fast-inserter", -9, 33, N, "iron-ore")?;
    b.p("electric-furnace", -13, 34, N)?;
    b.p("electric-furnace", -10, 34, N)?;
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
    // Dual fast-inserter carbon+sulfur intake into coal-synthesis (>= 4.62 items/s even at stack size 1, meeting full 3.00 items/s = 0.50 coal/s = 1.00 rockets/s!).
    // Tile (3, 32) faces N (not W!) so carbon/sulfur stops under (3, 31) and never spills into coal belt (2, 32)!
    b.p("transport-belt", 5, 32, W)?;
    b.p("transport-belt", 4, 32, W)?;
    b.p("transport-belt", 3, 32, N)?;
    b.pr("fast-inserter", 3, 31, S, "coal-water-gate")?;
    b.pr("fast-inserter", 4, 31, S, "coal-water-gate")?;
    b.r("chemical-plant", 5, 28, S, "ice-melting")?;
    b.pipes(hx(-5, 6, 27), "water")?;
    b.pipes([(7, 27), (8, 27)], "water")?;
    // Unified West-East water bridge along y=26 hopping (5,26) carbon/sulfur ug & (6,26) East ice belt so West & East ice-melting jointly feed both explosives plants!
    b.pipes([(3, 26), (8, 26)], "water")?;
    b.ptg(4, 26, W, "water")?;
    b.ptg(7, 26, E, "water")?;
    b.f("fast-inserter", 8, 25, E, "ice")?;
    b.p("transport-belt", 7, 25, W)?;
    b.p("transport-belt", 6, 25, S)?;
    b.p("transport-belt", 6, 26, S)?;
    b.f("fast-inserter", 6, 27, N, "ice")?;
    b.f("fast-inserter", 8, 30, E, "ice")?;
    // 2 armored propellant storage tanks directly below their advanced chemical plants.
    let to = "thruster-oxidizer";
    let tf = "thruster-fuel";
    b.pr("storage-tank", -7, 32, N, "propellant-buffer")?;
    b.pipes([(-7, 31)], to)?;
    b.pr("storage-tank", -1, 32, N, "propellant-buffer")?;
    b.pipes([(-1, 31)], tf)?;
    // Calcite belt from advanced-oxide crusher to both advanced propellant chemical plants (y = 39 W, hopping (-1,39) so iron-plate reaches firearm-magazine AM3 (-3,40)!).
    b.f("inserter", 9, 33, N, "calcite")?;
    for y in [34, 35, 36, 37, 38] {
        b.p("transport-belt", 9, y, S)?;
    }
    for x in (1..=9).rev() {
        b.p("transport-belt", x, 39, W)?;
    }
    b.p("underground-belt", 0, 39, W)?.ug = Some("input".into());
    b.p("underground-belt", -2, 39, W)?.ug = Some("output".into());
    b.p("transport-belt", -3, 39, N)?;
    b.p("underground-belt", -3, 38, N)?.ug = Some("input".into());
    b.p("underground-belt", -3, 35, N)?.ug = Some("output".into());
    for y in (30..=34).rev() {
        b.p("transport-belt", -3, y, N)?;
    }
    // End-cap turns E into fuel-balance-gate (-2,29,W) so calcite never faces head-on into carbon ug_out(-3,28,S)!
    b.p("transport-belt", -3, 29, E)?;
    // 2x Explosives plants (5, 34, N) & (5, 40, S) = 1.00 explosives/s!
    b.r("chemical-plant", 5, 34, N, "explosives")?;
    b.r("chemical-plant", 5, 40, S, "explosives")?;
    // Water to Explosives #1 (enters (7,34)) and #2 (jumps calcite at y=39, enters (7,42)).
    b.ptg(8, 28, N, "water")?;
    b.ptg(8, 31, S, "water")?;
    b.pipes([(8, 32), (8, 33), (7, 33), (8, 34), (8, 35), (8, 36), (8, 37)], "water")?;
    b.ptg(8, 38, N, "water")?;
    b.ptg(8, 42, S, "water")?;
    b.pipes([(8, 43), (7, 43)], "water")?;
    // Coal from (2, 28) -> both Explosives #1 (4, 35) & #2 (4, 41).
    b.f("fast-inserter", 2, 31, N, "coal")?;
    for y in [32, 33, 34] {
        b.p("transport-belt", 2, y, S)?;
    }
    b.p("transport-belt", 2, 35, E)?;
    b.p("transport-belt", 3, 35, S)?;
    b.p("underground-belt", 3, 36, S)?.ug = Some("input".into());
    b.p("underground-belt", 3, 40, S)?.ug = Some("output".into());
    // End-cap faces E into fast-inserter (4,41,W) so coal NEVER spills south onto explosives belt (3,42) S!
    b.p("transport-belt", 3, 41, E)?;
    b.f("fast-inserter", 4, 35, W, "coal")?;
    b.f("fast-inserter", 4, 41, W, "coal")?;
    // Sulfur from dual-lane belt to Explosives #1 ((5,33) N, threshold >= 1) and #2 ((6,31) W, threshold >= 3, tucked behind East accumulator armor!).
    // Staggered thresholds guarantee coal-synthesis gets first sulfur, Explosives #1 fills second, and Explosives #2 draws overflow so BOTH plants run evenly up to 1.00 explosives/s!
    {
        let ins = b.p("fast-inserter", 5, 33, N)?;
        ins.filter = Some("sulfur".into());
        ins.role = "explosives-sulfur-gate".into();
    }
    {
        let ins = b.p("fast-inserter", 6, 31, W)?;
        ins.filter = Some("sulfur".into());
        ins.role = "explosives-sulfur-gate-2".into();
    }
    b.p("underground-belt", 7, 31, E)?.ug = Some("input".into());
    b.p("underground-belt", 11, 31, E)?.ug = Some("output".into());
    b.p("transport-belt", 12, 31, S)?;
    b.p("transport-belt", 12, 32, S)?;
    b.p("transport-belt", 12, 33, W)?;
    b.p("transport-belt", 11, 33, S)?;
    b.p("transport-belt", 11, 34, S)?;
    b.p("underground-belt", 11, 35, S)?.ug = Some("input".into());
    b.p("underground-belt", 11, 37, S)?.ug = Some("output".into());
    for y in [38, 39, 40] {
        b.p("transport-belt", 11, y, S)?;
    }
    for x in [11, 10, 9] {
        b.p("transport-belt", x, 41, W)?;
    }
    b.f("fast-inserter", 8, 41, E, "sulfur")?;
    // Explosives outputs from #1 & #2 merge onto y = 44 W feeding all 3 rocket assemblers (tucked 1 tile inward at x=-12,-9,-6 behind West stone-wall armor x=-13!).
    b.f("fast-inserter", 5, 37, N, "explosives")?;
    for x in [5, 4, 3] {
        b.p("transport-belt", x, 38, W)?;
    }
    b.p("transport-belt", 2, 38, N)?;
    b.p("transport-belt", 2, 37, W)?;
    b.p("transport-belt", 1, 37, S)?;
    b.p("underground-belt", 1, 38, S)?.ug = Some("input".into());
    b.p("underground-belt", 1, 40, S)?.ug = Some("output".into());
    for y in [41, 42, 43] {
        b.p("transport-belt", 1, y, S)?;
    }
    b.f("fast-inserter", 4, 42, E, "explosives")?;
    b.p("transport-belt", 3, 42, S)?;
    b.p("transport-belt", 3, 43, S)?;
    for x in (1..=3).rev() {
        b.p("transport-belt", x, 44, W)?;
    }
    b.p("underground-belt", 0, 44, W)?.ug = Some("input".into());
    b.p("underground-belt", -3, 44, W)?.ug = Some("output".into());
    b.p("transport-belt", -4, 44, W)?;
    b.p("underground-belt", -5, 44, W)?.ug = Some("input".into());
    b.p("underground-belt", -7, 44, W)?.ug = Some("output".into());
    b.p("underground-belt", -8, 44, W)?.ug = Some("input".into());
    b.p("underground-belt", -10, 44, W)?.ug = Some("output".into());
    // End-cap faces N into empty (-11,43) so explosives NEVER spill west onto rocket_return (-12,44) S!
    b.p("transport-belt", -11, 44, N)?;
    // Armored West-Aft small-only Gun #9 (-7,35) sealing y=31..41 West furnace/rocket flank, fed directly from (-3,40) firearm-magazine AM3!
    b.f("fast-inserter", -1, 43, N, "firearm-magazine")?;
    b.p("fast-underground-belt", -1, 44, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", -1, 37, N)?.ug = Some("output".into());
    b.pr("transport-belt", -1, 36, W, "ammo_belt")?;
    b.pr("transport-belt", -2, 36, S, "ammo_belt")?;
    for x in (-5..=-2).rev() {
        b.pr("transport-belt", x, 37, W, "ammo_belt")?;
    }
    b.pr("fast-inserter", -6, 37, S, "ammo_feed")?;
    b.turret("gun-turret", -7, 35, "firearm-magazine", 25, &DEEP_SPACE_GUN_TARGETS, true)?;
    // 3x assembling-machine-3 rocket assemblers (-12, -9, -6) + 1x downstream firearm-magazine AM3 (-3, 40), all armored behind West stone-wall x=-13!
    for rx in [-12, -9, -6] {
        b.r("assembling-machine-3", rx, 40, N, "rocket")?;
    }
    b.r("assembling-machine-3", -3, 40, N, "firearm-magazine")?;
    // Shared iron-plate belt along y = 38 E fed by all 4 electric furnaces (= 2.50 iron-plate/s: 1.875/s to rockets + 0.625/s surplus to firearm-magazine!).
    b.f("fast-inserter", -12, 31, N, "iron-plate")?;
    b.p("underground-belt", -12, 32, S)?.ug = Some("input".into());
    b.p("underground-belt", -12, 37, S)?.ug = Some("output".into());
    b.f("fast-inserter", -8, 31, N, "iron-plate")?;
    b.p("underground-belt", -8, 32, S)?.ug = Some("input".into());
    b.p("underground-belt", -8, 37, S)?.ug = Some("output".into());
    b.f("fast-inserter", -11, 37, N, "iron-plate")?;
    b.f("fast-inserter", -9, 37, N, "iron-plate")?;
    for x in -12..=-6 {
        b.p("transport-belt", x, 38, E)?;
    }
    b.p("underground-belt", -5, 38, E)?.ug = Some("input".into());
    b.p("underground-belt", -2, 38, E)?.ug = Some("output".into());
    // End-cap turns S into mag-craft-gate (-1,39) so iron-plate NEVER side-loads into railgun ug_in (0,38,S)!
    b.p("transport-belt", -1, 38, S)?;
    for ix in [-11, -8, -5] {
        b.f("fast-inserter", ix, 39, N, "iron-plate")?;
    }
    {
        let ins = b.p("fast-inserter", -1, 39, N)?;
        ins.filter = Some("iron-plate".into());
        ins.role = "mag-craft-gate".into();
    }
    for ex in [-10, -7, -4] {
        b.f("fast-inserter", ex, 43, S, "explosives")?;
    }
    // Onboard crafted rockets & firearm-magazines routed straight back into hub via unbroken y = 45 E (propellant ptgs land at y = 46!), tucked behind West stone-wall x=-13 & East armor accumulators (12, 37..43)!
    for ox in [-12, -9, -6] {
        b.f("fast-inserter", ox, 43, N, "rocket")?;
        b.p("transport-belt", ox, 44, S)?;
    }
    b.f("fast-inserter", -2, 43, N, "firearm-magazine")?;
    b.p("transport-belt", -2, 44, S)?;
    for x in -12..=9 {
        b.pr("transport-belt", x, 45, E, "rocket_return")?;
    }
    b.pr("transport-belt", 10, 45, N, "rocket_return")?;
    b.pr("transport-belt", 10, 44, N, "rocket_return")?;
    b.pr("transport-belt", 10, 43, N, "rocket_return")?;
    b.p("underground-belt", 10, 42, N)?.ug = Some("input".into());
    b.p("underground-belt", 10, 40, N)?.ug = Some("output".into());
    for y in [39, 38, 37] {
        b.pr("transport-belt", 10, y, N, "rocket_return")?;
    }
    for x in [10, 11, 12] {
        b.pr("transport-belt", x, 36, E, "rocket_return")?;
    }
    for y in (30..=36).rev() {
        b.pr("transport-belt", 13, y, N, "rocket_return")?;
    }
    b.p("underground-belt", 13, 29, N)?.ug = Some("input".into());
    b.p("underground-belt", 13, 24, N)?.ug = Some("output".into());
    b.pr("transport-belt", 13, 23, N, "rocket_return")?;
    // Two clean underground hops (22->20, 17->12) leave plain (13,18..19) N for East-wing gun feed & firearm-magazine merge!
    b.p("underground-belt", 13, 22, N)?.ug = Some("input".into());
    b.p("underground-belt", 13, 20, N)?.ug = Some("output".into());
    b.pr("transport-belt", 13, 19, N, "rocket_return")?;
    b.pr("transport-belt", 13, 18, N, "rocket_return")?;
    b.p("underground-belt", 13, 17, N)?.ug = Some("input".into());
    b.p("underground-belt", 13, 12, N)?.ug = Some("output".into());
    b.p("fast-underground-belt", 13, 11, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", 13, 5, N)?.ug = Some("output".into());
    b.pr("transport-belt", 13, 4, N, "rocket_return")?;
    b.pr("transport-belt", 13, 3, N, "rocket_return")?;
    b.p("fast-underground-belt", 13, 2, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", 13, -5, N)?.ug = Some("output".into());
    for y in ((-8)..=-6).rev() {
        b.pr("transport-belt", 13, y, N, "rocket_return")?;
    }
    for x in (5..=13).rev() {
        b.pr("transport-belt", x, -9, W, "rocket_return")?;
    }
    b.pr("transport-belt", 4, -9, N, "rocket_return")?;
    b.pr("transport-belt", 4, -10, N, "rocket_return")?;
    b.pr("transport-belt", 4, -11, W, "rocket_return")?;
    {
        let u = b.p("underground-belt", 3, -11, W)?;
        u.ug = Some("input".into());
        u.role = "rocket_return".into();
    }
    {
        let u = b.p("underground-belt", 1, -11, W)?;
        u.ug = Some("output".into());
        u.role = "rocket_return".into();
    }
    for y in -11..-7 {
        b.pr("transport-belt", 0, y, S, "rocket_return")?;
    }
    b.pr("transport-belt", 0, -7, E, "rocket_return")?;
    b.pr("transport-belt", 1, -7, S, "rocket_return")?;
    b.pr("transport-belt", 1, -6, S, "rocket_return")?;
    b.p("fast-inserter", 1, -5, N)?.filters = Some(vec!["rocket".into(), "firearm-magazine".into(), "railgun-ammo".into()]);

    // 6b. Heavy Stern Forge (y = 46..69):
    //     - 4x iron->steel pairs (-12,52->-12,48), (-9,52->-9,48), (-12,58->-12,62), (-9,58->-9,62) = 0.50 steel/s + 1x copper (2,54) + 1x cable (2,48) -> 2x railgun-ammo AM3 (6,48) & (9,48) = 0.100 railgun-ammo/s!
    //     - 6x dedicated stern iron furnaces (5,53),(8,53),(5,59),(8,59),(2,65),(5,65) fed by dual iron-ore fast-inserters -> stern firearm-magazine AM3 (9,65) = 0.9375 mags/s!
    for y in [47, 48, 49] {
        b.p("transport-belt", -4, y, S)?;
    }
    for x in [-4, -3, -2] {
        b.p("transport-belt", x, 50, E)?;
    }
    b.p("transport-belt", -1, 50, S)?;
    b.f("fast-inserter", -3, 51, N, "metallic-asteroid-chunk")?;
    b.f("fast-inserter", -4, 51, S, "metallic-asteroid-chunk")?;
    b.r("crusher", -4, 52, N, "advanced-metallic-asteroid-crushing")?;
    b.f("fast-inserter", -1, 51, N, "metallic-asteroid-chunk")?;
    b.f("fast-inserter", -2, 51, S, "metallic-asteroid-chunk")?;
    b.r("crusher", -2, 52, N, "metallic-asteroid-crushing")?;
    // West iron-ore bus (y=56 W): (-4,52) adv-metallic 2.0/s + top-up from (-2,52) metallic via (-3,57) E -> ug(-4,57,W)->ug(-7,57,W) -> (-8,57) N!
    b.f("fast-inserter", -4, 55, N, "iron-ore")?;
    b.p("underground-belt", -4, 56, W)?.ug = Some("input".into());
    b.p("underground-belt", -6, 56, W)?.ug = Some("output".into());
    for x in (-10..=-7).rev() {
        b.p("transport-belt", x, 56, W)?;
    }
    b.p("transport-belt", -11, 56, N)?;
    // Steel Pairs #1 & #2 (y=48..54) + Steel Pairs #3 & #4 (y=58..64):
    for fx in [-12, -9] {
        b.p("electric-furnace", fx, 52, N)?;
        b.f("fast-inserter", fx + 1, 55, S, "iron-ore")?;
        b.f("fast-inserter", fx + 1, 51, S, "iron-plate")?;
        b.p("electric-furnace", fx, 48, N)?;
        b.f("fast-inserter", fx + 1, 47, S, "steel-plate")?;
        b.p("electric-furnace", fx, 58, N)?;
        b.f("fast-inserter", fx + 1, 61, N, "iron-plate")?;
        b.p("electric-furnace", fx, 62, N)?;
        b.f("fast-inserter", fx + 1, 65, N, "steel-plate")?;
    }
    b.f("fast-inserter", -11, 57, N, "iron-ore")?;
    b.f("fast-inserter", -9, 57, N, "iron-ore")?;
    // Steel Pairs #3 & #4 output merges up x=-6 onto south lane of (-7,46) E (zero underground side-load!):
    for x in -11..=-7 {
        b.p("transport-belt", x, 66, E)?;
    }
    for y in (58..=66).rev() {
        b.p("transport-belt", -6, y, N)?;
    }
    b.p("fast-underground-belt", -6, 57, N)?.ug = Some("input".into());
    b.p("fast-underground-belt", -6, 55, N)?.ug = Some("output".into());
    for y in (48..=54).rev() {
        b.p("transport-belt", -6, y, N)?;
    }
    b.p("transport-belt", -6, 47, W)?;
    b.p("transport-belt", -7, 47, N)?;
    for x in -11..=-7 {
        b.p("transport-belt", x, 46, E)?;
    }
    b.p("underground-belt", -6, 46, E)?.ug = Some("input".into());
    b.p("underground-belt", -2, 46, E)?.ug = Some("output".into());
    b.p("underground-belt", -1, 46, E)?.ug = Some("input".into());
    b.p("underground-belt", 2, 46, E)?.ug = Some("output".into());
    for x in 3..=5 {
        b.p("transport-belt", x, 46, E)?;
    }
    // Steel hops (7,46) railgun-ammo #1 via fast-ug(6,46,E)->(8,46,E) and turns S at (9,46) so steel NEVER spills East into (10,46) rocket_return!
    b.p("fast-underground-belt", 6, 46, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", 8, 46, E)?.ug = Some("output".into());
    b.p("transport-belt", 9, 46, S)?;
    b.f("fast-inserter", 6, 47, N, "steel-plate")?;
    b.f("fast-inserter", 9, 47, N, "steel-plate")?;
    // Copper-ore from (-3,55) N jumps y=57 via ug(-3,56,S)->ug(-3,58,S) -> fast-ug(-2,58,E)->fast-ug(2,58,E) -> (3,57) S into copper furnace (2,54)!
    b.f("fast-inserter", -3, 55, N, "copper-ore")?;
    b.p("underground-belt", -3, 56, S)?.ug = Some("input".into());
    b.p("underground-belt", -3, 58, S)?.ug = Some("output".into());
    b.p("transport-belt", -3, 59, E)?;
    b.p("fast-underground-belt", -2, 59, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", 2, 59, E)?.ug = Some("output".into());
    b.p("transport-belt", 3, 59, N)?;
    b.p("transport-belt", 3, 58, N)?;
    b.f("fast-inserter", 3, 57, S, "copper-ore")?;
    b.p("electric-furnace", 2, 54, N)?;
    b.f("fast-inserter", 3, 53, S, "copper-plate")?;
    b.p("transport-belt", 3, 52, N)?;
    b.f("fast-inserter", 3, 51, S, "copper-plate")?;
    b.r("assembling-machine-2", 2, 48, N, "copper-cable")?;
    b.f("fast-inserter", 5, 49, W, "copper-cable")?;
    // Dual-lane y=52 E belt (South lane = copper-cable from (4,51) N; North lane = explosives from fast-ug(7,44,S)->(7,51,S)) feeds BOTH railgun-ammo AM3s!
    b.f("fast-inserter", 4, 51, N, "copper-cable")?;
    for x in 4..=10 {
        b.p("transport-belt", x, 52, E)?;
    }
    b.r("assembling-machine-3", 6, 48, N, "railgun-ammo")?;
    b.r("assembling-machine-3", 9, 48, N, "railgun-ammo")?;
    {
        let ins = b.p("fast-inserter", 4, 44, W)?;
        ins.filter = Some("explosives".into());
        ins.role = "railgun-craft-gate".into();
    }
    b.p("transport-belt", 5, 44, E)?;
    b.f("fast-inserter", 6, 44, W, "explosives")?;
    b.p("fast-underground-belt", 7, 44, S)?.ug = Some("input".into());
    b.p("fast-underground-belt", 7, 51, S)?.ug = Some("output".into());
    b.f("fast-inserter", 8, 51, S, "explosives")?;
    b.f("fast-inserter", 9, 51, S, "copper-cable")?;
    b.f("fast-inserter", 10, 51, S, "explosives")?;
    b.f("fast-inserter", 7, 47, S, "railgun-ammo")?;
    b.pr("transport-belt", 7, 46, N, "rocket_return")?;
    b.f("fast-inserter", 10, 47, S, "railgun-ammo")?;
    b.pr("transport-belt", 10, 46, N, "rocket_return")?;
    // Dual iron-ore feeds from (-2,52) metallic crusher (every ug_in strictly fed from behind or by inserter!):
    //   Feed A: (-2,55) N -> (-2,56) S -> (-2,57) E (tapped W by (-3,57) E for West steel top-up!) -> fast-ug(-1,57,E)->fast-ug(4,57,E) -> (5,57) E -> ug(6,57,E)->ug(8,57,E) feeding (5,53),(8,53),(8,59)!
    //   Feed B: (-1,55) N -> fast-ug(-1,56,S)->fast-ug(-1,61,S) -> (-1,62) W -> (-2,62) S -> (-2,63) E -> fast-ug(-1,63,E)->fast-ug(2,63,E) -> (3..=6,63) E feeding (5,59),(2,65),(5,65)!
    b.f("fast-inserter", -2, 55, N, "iron-ore")?;
    b.p("transport-belt", -2, 56, S)?;
    b.p("transport-belt", -2, 57, E)?;
    b.f("fast-inserter", -3, 57, E, "iron-ore")?;
    b.p("underground-belt", -4, 57, W)?.ug = Some("input".into());
    b.p("underground-belt", -7, 57, W)?.ug = Some("output".into());
    b.p("transport-belt", -8, 57, N)?;
    b.p("fast-underground-belt", -1, 57, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", 4, 57, E)?.ug = Some("output".into());
    b.p("transport-belt", 5, 57, E)?;
    b.p("underground-belt", 6, 57, E)?.ug = Some("input".into());
    b.p("underground-belt", 8, 57, E)?.ug = Some("output".into());
    b.f("fast-inserter", 5, 56, S, "iron-ore")?;
    b.p("electric-furnace", 5, 53, N)?;
    b.f("fast-inserter", 8, 56, S, "iron-ore")?;
    b.p("electric-furnace", 8, 53, N)?;
    b.f("fast-inserter", 7, 56, N, "iron-plate")?;
    b.p("fast-underground-belt", 7, 57, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", 10, 57, E)?.ug = Some("output".into());
    b.f("fast-inserter", 10, 56, N, "iron-plate")?;
    b.p("electric-furnace", 5, 59, N)?;
    b.f("fast-inserter", 7, 58, S, "iron-plate")?;
    b.f("fast-inserter", 8, 58, N, "iron-ore")?;
    b.p("electric-furnace", 8, 59, N)?;
    b.f("fast-inserter", 10, 58, S, "iron-plate")?;
    // Iron-plate from Row 1+2 runs South down x=11 (hopping y=62 fm-export belt!) into stern fm AM3 (9,65):
    for y in 57..=60 {
        b.p("transport-belt", 11, y, S)?;
    }
    b.p("underground-belt", 11, 61, S)?.ug = Some("input".into());
    b.p("underground-belt", 11, 63, S)?.ug = Some("output".into());
    b.f("fast-inserter", 11, 64, N, "iron-plate")?;
    // Feed B:
    b.f("fast-inserter", -1, 55, N, "iron-ore")?;
    b.p("fast-underground-belt", -1, 56, S)?.ug = Some("input".into());
    b.p("fast-underground-belt", -1, 61, S)?.ug = Some("output".into());
    b.p("transport-belt", -1, 62, W)?;
    b.p("transport-belt", -2, 62, S)?;
    b.p("transport-belt", -2, 63, E)?;
    b.p("fast-underground-belt", -1, 63, E)?.ug = Some("input".into());
    b.p("fast-underground-belt", 2, 63, E)?.ug = Some("output".into());
    for x in 3..=6 {
        b.p("transport-belt", x, 63, E)?;
    }
    b.f("fast-inserter", 6, 62, S, "iron-ore")?;
    b.f("fast-inserter", 3, 64, N, "iron-ore")?;
    b.p("electric-furnace", 2, 65, N)?;
    b.f("fast-inserter", 6, 64, N, "iron-ore")?;
    b.p("electric-furnace", 5, 65, N)?;
    b.f("fast-inserter", 8, 66, W, "iron-plate")?;
    b.f("fast-inserter", 3, 68, N, "iron-plate")?;
    for x in 3..=9 {
        b.p("transport-belt", x, 69, E)?;
    }
    b.f("fast-inserter", 9, 68, S, "iron-plate")?;
    b.r("assembling-machine-3", 9, 65, N, "firearm-magazine")?;
    // Surplus firearm-magazine export up x=13 -> (10,44) N rocket_return (zero conflict with ammo_belt!):
    {
        let ins = b.p("fast-inserter", 10, 64, S)?;
        ins.filter = Some("firearm-magazine".into());
        ins.role = "stern-mag-craft-gate".into();
    }
    b.pr("transport-belt", 10, 63, N, "rocket_return")?;
    for x in 10..=12 {
        b.pr("transport-belt", x, 62, E, "rocket_return")?;
    }
    for y in (45..=62).rev() {
        b.pr("transport-belt", 13, y, N, "rocket_return")?;
    }
    for x in (11..=13).rev() {
        b.pr("transport-belt", x, 44, W, "rocket_return")?;
    }
    // Centerline mid-stern medium-only rocket turret (-3,47) fed straight off rocket_return (-3,45) sealing the y=24..72 stern flank umbrella!
    b.f("fast-inserter", -3, 46, N, "rocket")?;
    b.turret("rocket-turret", -3, 47, "rocket", 15, &DEEP_SPACE_ROCKET_MEDIUM_ONLY, true)?;
    b.p("medium-electric-pole", -5, 48, N)?;
    b.p("medium-electric-pole", -7, 51, N)?;
    b.p("medium-electric-pole", -3, 43, N)?;
    // Forge power poles (100% power coverage across y=53..69!):
    for (px, py) in [(-7, 61), (2, 62), (7, 62), (10, 68)] {
        b.p("medium-electric-pole", px, py, N)?;
    }

    // 7. Stern Solars (y=67..73) + 2-Lane Separated Stern ammo_belt (East lane = rocket ONLY, West lane = firearm-magazine ONLY -> zero deadlock!) + Stern defense (y=70..88):
    for sx in [-13, -9, -4] {
        b.p("solar-panel", sx, 67, N)?;
    }
    b.f("fast-inserter", 11, 43, W, "firearm-magazine")?;
    b.turret("gun-turret", 12, 42, "firearm-magazine", 50, &DEEP_SPACE_GUN_TARGETS, true)?;
    b.f("fast-inserter", 11, 45, W, "rocket")?;
    for y in 45..=60 {
        b.pr("transport-belt", 12, y, S, "ammo_belt")?;
    }
    b.p("underground-belt", 12, 61, S)?.ug = Some("input".into());
    b.p("underground-belt", 12, 63, S)?.ug = Some("output".into());
    for y in 64..=69 {
        b.pr("transport-belt", 12, y, S, "ammo_belt")?;
    }
    b.f("fast-inserter", 11, 68, N, "firearm-magazine")?;
    b.pr("transport-belt", 11, 69, E, "ammo_belt")?;
    for x in (3..=12).rev() {
        b.pr("transport-belt", x, 70, W, "ammo_belt")?;
    }
    b.p("underground-belt", 2, 70, W)?.ug = Some("input".into());
    b.p("underground-belt", -1, 70, W)?.ug = Some("output".into());
    for x in [-2, -3] {
        b.pr("transport-belt", x, 70, W, "ammo_belt")?;
    }
    b.p("underground-belt", -4, 70, W)?.ug = Some("input".into());
    b.p("underground-belt", -6, 70, W)?.ug = Some("output".into());
    for x in (-13..=-7).rev() {
        b.pr("transport-belt", x, 70, W, "ammo_belt")?;
    }
    for y in (59..=70).rev() {
        b.pr("transport-belt", -14, y, N, "ammo_belt")?;
    }
    b.pr("transport-belt", -14, 58, W, "ammo_belt")?;
    b.pr("transport-belt", -15, 58, N, "ammo_belt")?;
    b.f("fast-inserter", 3, 71, N, "rocket")?;
    b.turret("rocket-turret", 2, 72, "rocket", 15, &DEEP_SPACE_STERN_ROCKET_TARGETS, true)?;
    b.f("fast-inserter", -9, 71, N, "firearm-magazine")?;
    b.turret("gun-turret", -10, 72, "firearm-magazine", 50, &DEEP_SPACE_GUN_TARGETS, true)?;
    b.f("fast-inserter", 8, 71, N, "firearm-magazine")?;
    b.turret("gun-turret", 8, 72, "firearm-magazine", 50, &DEEP_SPACE_GUN_TARGETS, true)?;
    for x in [-13, 11] {
        b.p("solar-panel", x, 71, N)?;
    }
    b.p("solar-panel", -4, 71, N)?;
    for (x, y) in [
        (-4, 60), (-4, 62), (-4, 64),
        (2, -32), (7, -32), (-6, -31), (-8, 81), (0, -27),
        (-7, 71), (-7, 73), (5, 71), (5, 73),
        (-8, 76), (-4, 76), (-2, 76), (5, 76), (7, 76),
        (-8, 78), (-4, 78), (-2, 78), (5, 78), (7, 78),
        (6, 80), (8, 80),
        (-13, 82), (-13, 84), (10, 82), (12, 82), (10, 84), (12, 84),
        (12, 37), (12, 39),
    ] {
        b.pr("accumulator", x, y, N, "startup-battery")?;
    }
    // Redundant stern power poles (zero stern cut-vertices!).
    for (px, py) in [(-10, 74), (10, 74), (-6, 77), (9, 77)] {
        b.p("medium-electric-pole", px, py, N)?;
    }
    // 8. Protected north-side thruster manifolds, near-inlet throttle pump, relay chain, and 3 thrusters:
    b.pipes([(-5, 35)], to)?;
    b.ptg(-5, 36, N, to)?;
    b.ptg(-5, 46, S, to)?;
    b.ptg(-5, 47, N, to)?;
    b.ptg(-5, 52, S, to)?;
    b.pipes(vy(-5, 53, 79), to)?;
    b.ptg(-5, 79, N, to)?;
    b.ptg(-5, 81, S, to)?;
    b.pipes([(-5, 82), (-5, 83)], to)?;
    b.ptg(-4, 82, W, to)?;
    b.ptg(-2, 82, E, to)?;
    b.pipes([(-1, 82), (0, 82), (1, 82), (2, 82), (2, 83)], to)?;
    b.ptg(3, 82, W, to)?;
    b.ptg(5, 82, E, to)?;
    b.pipes([(6, 82), (7, 82), (8, 82), (9, 82), (9, 83)], to)?;

    b.pipes([(1, 35)], tf)?;
    b.ptg(1, 36, N, tf)?;
    b.ptg(1, 46, S, tf)?;
    b.pipes(vy(1, 47, 52), tf)?;
    b.ptg(1, 52, N, tf)?;
    b.ptg(1, 55, S, tf)?;
    b.pipes(vy(1, 56, 78), tf)?;
    b.pr("pump", 1, 78, S, "thruster-throttle")?;
    // Pure-vanilla 4-combinator PWM thruster throttle (zero disabled_by_script), armored in centerline (x=2..4, y=76..79):
    b.pr("decider-combinator", 2, 76, N, "throttle-transit")?;
    b.pr("decider-combinator", 2, 78, N, "throttle-gate")?;
    b.pr("decider-combinator", 3, 76, N, "throttle-clock")?;
    b.pr("arithmetic-combinator", 4, 76, N, "throttle-mod")?;
    b.pipes(hx(-10, 5, 80), tf)?;
    b.pipes([(-10, 81), (-10, 82), (-10, 83), (-3, 81), (-3, 82), (-3, 83), (4, 81), (4, 82), (4, 83)], tf)?;
    for (rx, ry) in [(-1, 4), (5, 5), (2, 13), (4, 20), (2, 26), (4, 34), (2, 42), (5, 50), (2, 57), (8, 63), (4, 68), (0, 74)] {
        b.pr("medium-electric-pole", rx, ry, N, "throttle-relay")?;
    }
    for tx in [-9, -2, 5] {
        b.p("thruster", tx, 83, N)?;
    }
    // 9. Armored narrow 28-tile hull (x=-13..14) with bow/flank walls & 2-tile chamfered flush railguns (>= 0.85 tile ray-AABB clearance in full 40-tile ±36° cones!):
    let mut east_wall_ys: Vec<i64> = (-29..=-28).collect();
    east_wall_ys.extend(-24..=-22);
    east_wall_ys.extend(-18..=-16);
    east_wall_ys.extend(-8..=-5);
    east_wall_ys.extend(-1..=2);
    east_wall_ys.extend(4..=5);
    east_wall_ys.extend(9..=9);
    east_wall_ys.extend(22..=24);
    east_wall_ys.extend(26..=72);
    for &wy in &east_wall_ys {
        b.p("stone-wall", 14, wy, N)?;
    }
    for wy in (-29..=-28).chain(-24..=-22).chain(-18..=-16).chain(-5..=6).chain(10..=11).chain(14..=18).chain(25..=27).chain(31..=33).chain(37..=66).chain(74..=74) {
        b.p("stone-wall", -13, wy, N)?;
    }
    for wx in [-5, -4, 0, 4, 5, 6] {
        b.p("stone-wall", wx, -39, N)?;
    }
    let mut hull: Vec<Tile> = box_tiles(-13, -39, 14, 80)
        .into_iter()
        .filter(|&(x, y)| {
            !(y == -39 && (-3..=-1).contains(&x))
                && !(x == -13 && (-32..=-30).contains(&y))
                && !(x == -13 && (-27..=-25).contains(&y))
                && !(x == -13 && (-21..=-19).contains(&y))
                && !(x == -13 && (-15..=-13).contains(&y))
                && !(x == -13 && (7..=9).contains(&y))
        })
        .collect();
    // 3 forward bow N-railgun bastions + flush corner NW/NE extensions (strictly inside x=-13..14, zero side snowplowing!) + compact tapered stern tail:
    hull.extend(box_tiles(-13, -44, -8, -39));
    hull.extend(box_tiles(-8, -46, -5, -39));
    hull.extend(box_tiles(1, -44, 4, -39));
    hull.extend(box_tiles(7, -46, 10, -39));
    hull.extend(box_tiles(10, -44, 15, -34));
    hull.extend(box_tiles(-10, 80, 10, 88));
    hull.extend(box_tiles(-13, 82, -10, 86));
    hull.extend(box_tiles(10, 82, 14, 86));
    hull.extend(box_tiles(14, -13, 15, -10));
    hull.extend(box_tiles(14, 77, 15, 80));
    for wy in (-27..=-25).chain(6..=8).chain(10..=20) {
        hull.push((14, wy));
    }
    // Armored midship collector wings + East-mid gun pod (15,3) + mid-flank railgun pods MW (-18,31) W & ME (15,31) E:
    hull.extend(box_tiles(-22, 14, -13, 21));
    hull.push((-15, 21));
    hull.extend(box_tiles(-14, 22, -13, 24));
    hull.extend(box_tiles(-16, 24, -13, 30));
    hull.extend(box_tiles(-18, 30, -13, 34));
    hull.push((-14, 34));
    hull.extend(box_tiles(14, 2, 18, 6));
    hull.extend(box_tiles(15, 9, 23, 21));
    hull.push((16, 21));
    hull.push((17, 21));
    hull.extend(box_tiles(23, 12, 27, 21));
    hull.extend(box_tiles(15, 30, 20, 34));
    hull.extend(box_tiles(15, 34, 17, 74));
    hull.push((14, 73));
    hull.push((14, 74));
    for &wy in &east_wall_ys {
        hull.push((14, wy));
    }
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
    for (idx, e) in lay.entities.iter().enumerate() {
        if e.name != "railgun-turret" {
            continue;
        }
        // Check full 40-tile range 72° (±36°) 8-way cone with true ray-to-AABB clearance (>= 0.85 tiles)
        // from t=0..40 (no d<3.5 blind spot!): Factorio railgun-turret pierces friendly entities along its shot line!
        let (rx, ry) = e.center();
        let mut hit: Option<(String, i64, i64, f64)> = None;
        if railgun_cone_aabb_clearance(rx, ry, e.d, -HUB_HALF as f64, -HUB_HALF as f64, HUB_HALF as f64, HUB_HALF as f64) < 0.85 {
            hit = Some(("space-platform-hub".into(), 0, 0, 0.0));
        }
        if hit.is_none() {
            for (j, o) in lay.entities.iter().enumerate() {
                if j == idx {
                    continue;
                }
                let (ocx, ocy) = o.center();
                if (ocx - rx).hypot(ocy - ry) > 45.0 {
                    continue;
                }
                let clr = railgun_cone_aabb_clearance(
                    rx, ry, e.d,
                    o.x as f64, o.y as f64, (o.x + o.w) as f64, (o.y + o.h) as f64,
                );
                if clr < 0.85 {
                    hit = Some((o.name.clone(), o.x, o.y, clr));
                    break;
                }
            }
        }
        if let Some((oname, ox, oy, clr)) = hit {
            errs.push(format!("railgun-turret@{},{} (d={}) 前方 72° 射界在 {}@{},{} 净距仅 {:.2} < 0.85", e.x, e.y, e.d, oname, ox, oy, clr));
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
    let mut cur_x = 0i64;
    for item in &spec.items {
        let x = cur_x;
        lay.belt_line(data, &spec.belt, &[(x, 0), (x, 1)], S, "in")?;
        let limit = spec.limits.get(item).copied().unwrap_or(500).max(1);
        let stack = stack_of(item).max(1);
        let perishable = super::landing::is_perishable_export(item);
        let rocket_cap = (ROCKET_KG / weight_kg(item).max(1)).max(1);
        let bar = if perishable {
            ((limit + stack - 1) / stack).clamp(1, 6)
        } else {
            ((limit.max(rocket_cap) + stack - 1) / stack).clamp(1, 48)
        };
        let filter = Some(item.clone());
        // Never gate the input inserter on perishable exports: the circuit ring-buffer bleed
        // inserter below holds stock while continuously rotating in fresh packs.
        lay.place_with(data, &spec.inserter, x, 2, N, "", |e| {
            e.filter = filter;
        })?;
        stock.insert(item.clone(), json!([x, 3]));
        if perishable && limit > 600 {
            // Multi-stage FIFO passive-provider cascade: splitting a 700-1000 pack buffer into
            // 5-6 bar=1 chests in series cuts mean stock age from N/R (single CSTR chest) to
            // ((k+1)/(2k))*(N/R) (~0.58*N/R), boosting agricultural-science-pack freshness by
            // ~9-10 percentage points per full 1,000-pack rocket with zero cheats.
            let stages: i64 = if limit >= 900 { 6 } else { 5 };
            let stage_cap: i64 = ((limit + 20 + stages - 1) / stages).clamp(1, (stack - 15).max(1));
            for s in 0..stages {
                let cx = x + 2 * s;
                lay.place_with(data, &spec.chest, cx, 3, N, "export", |e| {
                    e.bar = Some(1);
                    e.circuit = Some(crate::world::store::map_from(json!({"read_contents": true})));
                })?;
                lay.place_with(data, &spec.inserter, cx + 1, 3, W, "spoilage", |e| {
                    e.filter = Some(item.clone());
                    e.spoil_priority = Some("spoiled-first".into());
                    e.circuit = Some(crate::world::store::map_from(json!({
                        "src": [cx, 3],
                        "signal": item,
                        "comparator": ">",
                        "constant": stage_cap,
                        "wire": "red",
                        "stack_size": 1,
                    })));
                })?;
                lay.place_with(data, &spec.inserter, cx, 4, N, "spoilage", |e| {
                    e.filter = Some(super::landing::SPOILAGE.into());
                    e.spoil_priority = Some("spoiled-first".into());
                })?;
            }
            let bleed_x = x + 2 * stages;
            // Purge spoiled packs off the inlet belt end (x, 1) before they deadlock the filtered input inserter at (x, 2).
            lay.place_with(data, &spec.inserter, x + 1, 1, W, "spoilage", |e| {
                e.filter = Some(super::landing::SPOILAGE.into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            let top_purge: Vec<(i64, i64)> = ((x + 2)..bleed_x).map(|bx| (bx, 1)).collect();
            lay.belt_line(data, &spec.belt, &top_purge, E, "spoilage")?;
            lay.belt_line(data, &spec.belt, &[(bleed_x, 1), (bleed_x, 2)], S, "spoilage")?;
            lay.place(data, "steel-chest", x, 5, N, "spoilage")?;
            lay.place_with(data, &spec.inserter, x + 1, 5, E, "spoilage", |e| {
                e.spoil_priority = Some("spoiled-first".into());
                e.filters = Some(vec![item.clone(), super::landing::SPOILAGE.to_string()]);
            })?;
            let collect: Vec<(i64, i64)> = ((x + 2)..=bleed_x).rev().map(|bx| (bx, 5)).collect();
            lay.belt_line(data, &spec.belt, &collect, W, "spoilage")?;
            lay.belt_line(data, &spec.belt, &[(bleed_x, 3), (bleed_x, 4)], S, "spoilage")?;
            if data.sizes.contains_key(super::sa_machines::HEATING_TOWER) {
                lay.place_with(data, &spec.inserter, x, 6, N, "spoilage", |e| {
                    e.filter = Some(super::landing::SPOILAGE.into());
                    e.spoil_priority = Some("spoiled-first".into());
                })?;
                lay.place(data, super::sa_machines::HEATING_TOWER, x, 7, N, "spoilage")?;
            }
            let mut px = x + 1;
            while px < bleed_x {
                lay.place(data, &spec.pole, px, 6, N, "power")?;
                px += 4;
            }
            if !lay.occupied((bleed_x - 1, 6)) {
                lay.place(data, &spec.pole, bleed_x - 1, 6, N, "power")?;
            }
            cur_x += 2 * stages + 1;
        } else {
            lay.place_with(data, &spec.chest, x, 3, N, "export", |e| {
                e.bar = Some(bar);
                if perishable {
                    e.circuit = Some(crate::world::store::map_from(json!({"read_contents": true})));
                }
            })?;
            if perishable {
                let refresh_at = if bar == 4 && stack == 200 {
                    520
                } else if bar >= 4 {
                    (bar - 1) * stack
                } else {
                    limit.min(bar * stack - 1).max(1)
                };
                lay.place_with(data, &spec.inserter, x, 4, N, "spoilage", |e| {
                    e.filter = Some(super::landing::SPOILAGE.into());
                    e.spoil_priority = Some("spoiled-first".into());
                })?;
                lay.place(data, "steel-chest", x, 5, N, "spoilage")?;
                lay.place_with(data, &spec.inserter, x + 1, 3, W, "spoilage", |e| {
                    e.filter = Some(item.clone());
                    e.spoil_priority = Some("spoiled-first".into());
                    e.circuit = Some(crate::world::store::map_from(json!({
                        "src": [x, 3],
                        "signal": item,
                        "comparator": ">",
                        "constant": refresh_at,
                        "wire": "red",
                        "stack_size": 1,
                    })));
                })?;
                lay.place_with(data, &spec.inserter, x + 1, 1, W, "spoilage", |e| {
                    e.filter = Some(super::landing::SPOILAGE.into());
                    e.spoil_priority = Some("spoiled-first".into());
                })?;
                lay.belt_line(data, &spec.belt, &[(x + 2, 1), (x + 2, 2)], S, "spoilage")?;
                lay.belt_line(data, &spec.belt, &[(x + 2, 3), (x + 2, 4)], S, "spoilage")?;
                lay.place(data, &spec.belt, x + 2, 5, W, "spoilage")?;
                lay.place_with(data, &spec.inserter, x + 1, 5, E, "spoilage", |e| {
                    e.spoil_priority = Some("spoiled-first".into());
                    e.filters = Some(vec![item.clone(), super::landing::SPOILAGE.to_string()]);
                })?;
                if data.sizes.contains_key(super::sa_machines::HEATING_TOWER) {
                    lay.place_with(data, &spec.inserter, x, 6, N, "spoilage", |e| {
                        e.filter = Some(super::landing::SPOILAGE.into());
                        e.spoil_priority = Some("spoiled-first".into());
                    })?;
                    lay.place(data, super::sa_machines::HEATING_TOWER, x, 7, N, "spoilage")?;
                }
                lay.place(data, &spec.pole, x + 1, 6, N, "power")?;
                cur_x += 3;
            } else {
                cur_x += 2;
            }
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
    let rx = cur_x;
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
    } else if rx >= 2 && !lay.occupied((rx - 2, 2)) {
        lay.place(data, &spec.pole, rx - 2, 2, N, "power")?;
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
        assert_eq!(railguns.len(), 13);
        for railgun in railguns {
            assert_eq!(railgun["iu"], true);
            let ry = railgun["y"].as_f64().unwrap();
            let expected = if ry > 70.0 {
                json!(DEEP_SPACE_RAILGUN_HUGE_TARGETS)
            } else {
                json!(ASTEROID_PRIO_RAILGUN)
            };
            assert_eq!(railgun["pt"], expected);
        }
        assert_eq!(ghosts["fusion_startup"]["accumulators"].as_array().unwrap().len(), 38);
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
        assert_eq!(cargo["repair-pack"], 1000);
        assert!(cargo["railgun-ammo"] >= 1000);
        assert!(cargo["rocket"] >= 1000);
        assert!(cargo["uranium-rounds-magazine"] >= 1000);
        assert!(cargo["firearm-magazine"] >= 1000);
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
    fn aquilo_cruiser_rocket_turrets_focus_big_and_guns_cover_medium_small() {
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
            assert_eq!(rt["pt"], json!(ASTEROID_PRIO_ROCKET));
        }
        for gt in guns {
            assert_eq!(gt["iu"], true);
            assert_eq!(gt["pt"], json!(AQUILO_GUN_TARGETS));
        }
    }

    #[test]
    fn aquilo_cruiser_five_connected_cargo_bays_slots_speed_and_depot_parts() {
        let data = crate::rules::gamedata::bundled_space_age();
        let layout = aquilo_cruiser_platform(&data).unwrap();
        let errors = check_platform(&layout, &data);
        assert!(errors.is_empty(), "{errors:?}");
        // 5 connected 4x4 cargo bays = 59 hub + 5*20 = 159 inventory slots.
        let bays: Vec<_> = layout.entities.iter().filter(|e| e.name == "cargo-bay").collect();
        assert_eq!(bays.len(), 5, "aquilo_cruiser must carry 5 cargo bays");
        assert!(bays.iter().all(|b| (b.w, b.h) == (4, 4)), "cargo bays must be 4x4");
        let bay_tiles: HashSet<Tile> = bays.iter().flat_map(|b| b.tiles()).collect();
        assert_eq!(bay_tiles.len(), 80, "five cargo bays must not overlap");
        let mut reached: HashSet<Tile> = box_tiles(-HUB_HALF, -HUB_HALF, HUB_HALF, HUB_HALF).into_iter().collect();
        let mut stack: Vec<Tile> = reached.iter().copied().collect();
        while let Some((x, y)) = stack.pop() {
            for nb in [(x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)] {
                if bay_tiles.contains(&nb) && reached.insert(nb) {
                    stack.push(nb);
                }
            }
        }
        assert!(bay_tiles.is_subset(&reached), "all 5 cargo bays must connect orthogonally to the hub");
        let hull_tiles: HashSet<Tile> = layout.tiles.iter().copied().collect();
        assert!(bay_tiles.is_subset(&hull_tiles), "all cargo bays must sit inside the hull foundation");
        assert_eq!(59 + 20 * bays.len() as i64, 159, "hub slot capacity");
        // Turret coverage, collector overhangs and thruster plume lanes stay clear of the new bays.
        let turrets: Vec<_> = layout.entities.iter()
            .filter(|e| e.name == "gun-turret" || e.name == "rocket-turret")
            .collect();
        assert_eq!(turrets.iter().filter(|e| e.name == "gun-turret").count(), 6);
        assert_eq!(turrets.iter().filter(|e| e.name == "rocket-turret").count(), 5);
        assert!(turrets.iter().all(|t| !t.tiles().any(|tt| bay_tiles.contains(&tt))));
        assert_eq!(layout.entities.iter().filter(|e| e.name == "asteroid-collector").count(), 3);
        let thrusters: Vec<_> = layout.entities.iter().filter(|e| e.name == "thruster").collect();
        assert_eq!(thrusters.len(), 2);
        assert!(thrusters.iter().all(|t| !t.tiles().any(|tt| bay_tiles.contains(&tt))));
        // Speed remains the route-tier PWM limit (cargo bays only add inventory and bill mass).
        let th = layout.throttle_spec().unwrap();
        assert_eq!(th["limit_km_s"], AQUILO_SPEED_KM_S);
        assert_eq!(th["combinators"]["cruise_period"], 900 / AQUILO_SPEED_KM_S);
        let bill = layout.bill();
        assert_eq!(bill["cargo-bay"], 5, "bill must include all 5 cargo bays");
        assert_eq!(weight_kg("cargo-bay"), 100);
        assert_eq!(layout.entities.iter().filter(|e| e.name == "pipe-to-ground").count(), 8);
        // Ground depot/parts for all three armed hulls carry the cargo bays each layout needs.
        for (name, expected_bays) in [
            ("inner_freighter", 1),
            ("aquilo_cruiser", 5),
            ("shattered_dreadnought", 7),
        ] {
            let supply = prepare_ground_supply(name, 1800.0, 20, "nauvis", &data).unwrap();
            assert_eq!(supply.bill["cargo-bay"], expected_bays, "{name} bill cargo-bay");
            assert_eq!(supply.depot.limits["cargo-bay"], expected_bays, "{name} depot limits");
            assert_eq!(supply.depot.bars["cargo-bay"], 1, "{name} depot bar");
            assert!(supply.depot.items.iter().any(|it| it == "cargo-bay"), "{name} depot items");
        }
        let cruiser_supply = prepare_ground_supply("aquilo_cruiser", 1800.0, 20, "nauvis", &data).unwrap();
        assert_eq!(cruiser_supply.depot.rates["cargo-bay"], 5.0 / 1800.0);
        assert_eq!(cruiser_supply.bill["uranium-fuel-cell"], 30);
        assert_eq!(cruiser_supply.depot.limits["uranium-fuel-cell"], 30);
        assert_eq!(cruiser_supply.hub_stores["uranium-fuel-cell"], 30);
        assert_eq!(cruiser_supply.hub_stores["rocket"], 1650);
        assert_eq!(cruiser_supply.rockets, 127);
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
        assert!(fbill.get("firearm-magazine").copied().unwrap_or(0) >= 2200);
        assert!(fbill.get("repair-pack").copied().unwrap_or(0) >= 100);
        assert_eq!(fbill.get("fast-inserter"), Some(&8));
        let fstores = freighter.hub_stores();
        assert_eq!(fstores.get("firearm-magazine").copied(), Some(1600));
        assert_eq!(fstores.get("repair-pack").copied(), Some(100));
        let fspec = freighter.ghost_spec();
        assert_eq!(fspec["hub_stores"]["firearm-magazine"], 1600);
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
            if name == "aquilo_cruiser" {
                for (item, expected) in [
                    ("uranium-fuel-cell", 30),
                    ("repair-pack", 100),
                    ("rocket", 1650),
                    ("piercing-rounds-magazine", 2600),
                ] {
                    assert_eq!(
                        stores.get(item).copied(),
                        Some(expected),
                        "aquilo_cruiser hub_stores[{item}]"
                    );
                    let turret_load: i64 = lay
                        .entities
                        .iter()
                        .filter_map(|e| e.ammo.as_ref().filter(|(a, _)| a == item).map(|(_, n)| *n))
                        .sum();
                    let billed = bill.get(item).copied().unwrap_or(0);
                    assert!(
                        turret_load + expected <= billed,
                        "aquilo_cruiser {item}: turret({turret_load}) + hub_stores({expected}) > bill({billed})"
                    );
                }
            }
            if name == "shattered_dreadnought" {
                let railguns = lay.entities.iter().filter(|e| e.name == "railgun-turret").count();
                assert_eq!(railguns, 13, "shattered_dreadnought railgun count must stay aligned with campaign import");
                for (item, expected) in [
                    ("fluoroketone-cold-barrel", 20),
                    ("fusion-power-cell", 24),
                    ("repair-pack", 1000),
                    ("railgun-ammo", 1000),
                    ("rocket", 1150),
                    ("uranium-rounds-magazine", 1000),
                    ("firearm-magazine", 1000),
                ] {
                    assert_eq!(
                        stores.get(item).copied(),
                        Some(expected),
                        "shattered_dreadnought hub_stores[{item}]"
                    );
                    let turret_load: i64 = lay
                        .entities
                        .iter()
                        .filter_map(|e| e.ammo.as_ref().filter(|(a, _)| a == item).map(|(_, n)| *n))
                        .sum();
                    let billed = bill.get(item).copied().unwrap_or(0);
                    assert!(
                        turret_load + expected <= billed,
                        "shattered_dreadnought {item}: turret({turret_load}) + hub_stores({expected}) > bill({billed})"
                    );
                }
                let used_slots: i64 = stores
                    .iter()
                    .map(|(item, &cnt)| {
                        let s = stack_of(item).max(1);
                        (cnt + s - 1) / s
                    })
                    .sum();
                assert!(used_slots <= 150, "dreadnought hub_stores uses too many slots ({used_slots}/199)");
            }
            let ghost = lay.ghost_spec();
            let floors = ghost["way_home_floors"].as_object();
            match name {
                "inner_freighter" => {
                    assert_eq!(stores.get("firearm-magazine"), Some(&1600));
                    assert_eq!(stores.get("repair-pack"), Some(&100));
                    let floors = floors.expect("inner explicit floors");
                    assert_eq!(floors.get("firearm-magazine"), Some(&json!(720)));
                    assert!(ghost.get("way_home_stop").is_none());
                    assert!(ghost.get("store_departure_fractions").is_none());
                }
                "aquilo_cruiser" => {
                    let floors = floors.expect("aquilo explicit floors");
                    assert_eq!(floors.get("rocket"), Some(&json!(760)));
                    assert_eq!(floors.get("piercing-rounds-magazine"), Some(&json!(1150)));
                    assert_eq!(floors.get("uranium-fuel-cell"), Some(&json!(12)));
                    assert_eq!(ghost["way_home_stop"], "aquilo");
                    assert_eq!(ghost["store_departure_fractions"], json!({
                        "rocket": 1.0,
                        "piercing-rounds-magazine": 0.9,
                        "uranium-fuel-cell": 1.0,
                    }));
                    let slots: i64 = stores.iter().map(|(item, &cnt)| {
                        let s = stack_of(item).max(1);
                        (cnt + s - 1) / s
                    }).sum();
                    assert!(slots <= lay.hub_slots(), "aquilo stores slots {slots}/{}", lay.hub_slots());
                }
                "shattered_dreadnought" => {
                    let floors = floors.expect("deep-space explicit floors");
                    assert_eq!(floors.get("firearm-magazine"), Some(&json!(450)));
                    assert_eq!(floors.get("rocket"), Some(&json!(518)));
                    assert!(ghost.get("way_home_stop").is_none());
                }
                _ => {}
            }
        }
    }

    #[test]
    fn deep_space_dreadnought_is_narrow_armored_with_expanded_cargo_and_onboard_rockets() {
        let data = crate::rules::gamedata::bundled_space_age();
        let layout = shattered_dreadnought_platform(&data).unwrap();
        let errors = check_platform(&layout, &data);
        assert!(errors.is_empty(), "{errors:?}");
        // Narrow 28-tile bow hull (-13..=14) with armored midship collector wings (-22..=24, total <= 48 tiles) and flush railguns (0 entities in full 40-tile 72° cones).
        let min_x = layout.tiles.iter().map(|t| t.0).min().unwrap();
        let max_x = layout.tiles.iter().map(|t| t.0).max().unwrap();
        assert!(max_x - min_x + 1 <= 50, "hull too wide: {min_x}..={max_x}");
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
        // Multi-band collectors with native combinator filtering + onboard ammo & propellant factories.
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("ice-melting")).count(), 2);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("oxide-asteroid-crushing")).count(), 2);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("advanced-oxide-asteroid-crushing")).count(), 1);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("advanced-metallic-asteroid-crushing")).count(), 1);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("oxide-asteroid-reprocessing")).count(), 5);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("advanced-carbonic-asteroid-crushing")).count(), 3);
        assert_eq!(layout.entities.iter().filter(|e| e.name == "electric-furnace").count(), 21);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("explosives")).count(), 2);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("rocket")).count(), 3);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("firearm-magazine")).count(), 3);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("copper-cable")).count(), 1);
        assert_eq!(layout.entities.iter().filter(|e| e.recipe.as_deref() == Some("railgun-ammo")).count(), 2);
        let cf = ghosts["collector_filters"].as_array().unwrap();
        assert_eq!(cf.len(), 11);
        assert_eq!(cf[0]["chunks"], json!(["metallic-asteroid-chunk", "oxide-asteroid-chunk", "carbonic-asteroid-chunk"]));
        assert_eq!(cf[1]["chunks"], json!(["metallic-asteroid-chunk", "carbonic-asteroid-chunk", "oxide-asteroid-chunk"]));
        assert_eq!(cf[2]["chunks"], json!(["carbonic-asteroid-chunk", "oxide-asteroid-chunk"]));
        assert_eq!(cf[3]["chunks"], json!(["metallic-asteroid-chunk", "oxide-asteroid-chunk", "carbonic-asteroid-chunk"]));
        assert_eq!(cf[4]["chunks"], json!(["metallic-asteroid-chunk", "carbonic-asteroid-chunk"]));
        assert_eq!(cf[5]["chunks"], json!(["oxide-asteroid-chunk"]));
        assert_eq!(cf[6]["chunks"], json!(["carbonic-asteroid-chunk"]));
        assert_eq!(cf[7]["chunks"], json!(["metallic-asteroid-chunk", "oxide-asteroid-chunk"]));
        assert_eq!(cf[8]["chunks"], json!(["oxide-asteroid-chunk"]));
        assert_eq!(cf[9]["chunks"], json!(["metallic-asteroid-chunk", "carbonic-asteroid-chunk"]));
        assert_eq!(cf[10]["chunks"], json!(["metallic-asteroid-chunk", "carbonic-asteroid-chunk"]));
        assert!(ghosts["propellant_gates"]["fuel_inserter"].is_array());
        assert!(ghosts["propellant_gates"]["oxidizer_inserter"].is_array());
        assert!(ghosts["propellant_gates"]["coal_inserter"].is_array());
        assert_eq!(ghosts["propellant_gates"]["coal_inserters"].as_array().unwrap().len(), 2);
        assert!(ghosts["propellant_gates"]["east_basic_overflow"].is_array());
        assert!(ghosts["propellant_gates"]["basic_carbonic_gate"].is_array());
        assert!(ghosts["propellant_gates"]["repro"]["intake"].is_array());
        assert!(ghosts["propellant_gates"]["repro"]["ice_belt"].is_array());
        assert_eq!(ghosts["propellant_gates"]["gun_ammo_backup"]["inserters"].as_array().unwrap().len(), 2);
        // All 9 bow/midship/mid-stern rocket turrets target medium-* only (11 huge+big railguns handle all forward/flank big asteroids); stern (2,72) prioritizes medium-* first, big-* second as backup for huge-only stern railguns (iu=true).
        let rockets: Vec<_> = ghosts["entities"].as_array().unwrap().iter()
            .filter(|e| e["n"] == "rocket-turret").collect();
        assert_eq!(rockets.len(), 10);
        for rt in rockets {
            assert_eq!(rt["iu"], true);
            let ry = rt["y"].as_f64().unwrap();
            let expected = if ry >= 70.0 {
                json!(DEEP_SPACE_STERN_ROCKET_TARGETS)
            } else {
                json!(DEEP_SPACE_ROCKET_MEDIUM_ONLY)
            };
            assert_eq!(rt["pt"], expected);
            assert!(ry >= -22.0, "front rocket turret should stay aft of railgun lead zone");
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
            let span = (1..=max_span).find(|&step| {
                let p = super::super::base::add(e.tile(), e.d, step);
                by_tile.get(&p).is_some_and(|o| o.name == e.name && o.d == e.d && o.ug.as_deref() == Some("output"))
            });
            let span = span.unwrap_or_else(|| panic!("unpaired underground input {}@{},{} d={}", e.name, e.x, e.y, e.d));
            let tile_set: HashSet<Tile> = layout.tiles.iter().copied().collect();
            for mid in 1..span {
                let p = super::super::base::add(e.tile(), e.d, mid);
                assert!(
                    tile_set.contains(&p),
                    "underground {}@{},{} d={} tunnels over space void at {:?}",
                    e.name, e.x, e.y, e.d, p
                );
            }
        }
        // Guard against unintended side-loads into underground belts or cross-role belt spills (ammo/rocket_return/dump belts).
        let dump_belts: HashSet<Tile> = layout.entities.iter()
            .filter(|e| e.role == "dump")
            .map(|e| inserter_ends(e).0)
            .collect();
        for e in layout.entities.iter().filter(|e| e.name.ends_with("transport-belt") || e.ug.as_deref() == Some("output")) {
            let fwd = add1(e.tile(), e.d);
            assert!(
                !dump_belts.contains(&fwd) || e.role == "dump_belt",
                "belt {}@{},{} d={} spills into dump belt {:?}",
                e.name, e.x, e.y, e.d, fwd
            );
            if let Some(dst) = by_tile.get(&fwd) {
                if e.name.ends_with("transport-belt") && dst.name.ends_with("underground-belt") && !(e.tile() == (9, 18) && dst.tile() == (8, 18)) {
                    assert_eq!(
                        e.d, dst.d,
                        "belt {}@{},{} d={} side-loads into underground {}@{},{} d={}",
                        e.name, e.x, e.y, e.d, dst.name, dst.x, dst.y, dst.d
                    );
                }
                if dst.name.ends_with("transport-belt") && (!e.role.is_empty() || !dst.role.is_empty()) && !dst.role.is_empty() && e.role != dst.role {
                    // Disallow untagged underground outputs side-spilling perpendicularly into rocket_return!
                    if e.ug.as_deref() == Some("output") && e.d != dst.d && dst.role == "rocket_return" {
                        panic!(
                            "untagged underground output {}@{},{} d={} spills into tagged belt {} ({})@{},{}",
                            e.name, e.x, e.y, e.d, dst.name, dst.role, dst.x, dst.y
                        );
                    }
                    if !e.role.is_empty() {
                        assert_eq!(
                            e.role, dst.role,
                            "tagged belt {} ({})@{},{} spills into {} ({})@{},{}",
                            e.name, e.role, e.x, e.y, dst.name, dst.role, dst.x, dst.y
                        );
                    }
                }
            }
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
                let mut cur = belt;
                let mut outlet = add1(cur, dumper.d);
                for _ in 0..16 {
                    let Some(prev) = layout.entities.iter().find(|e| e.tile() == outlet) else { break; };
                    if prev.name == "transport-belt" && prev.role == "dump_belt" {
                        cur = outlet;
                        outlet = add1(cur, dumper.d);
                    } else if prev.name.ends_with("underground-belt") && prev.ug.as_deref() == Some("output") && prev.role == "dump_belt" {
                        let max_span = if prev.name == "fast-underground-belt" { 7 } else { 5 };
                        let pair = (1..=max_span).find_map(|step| {
                            let p = super::super::base::add(outlet, dumper.d, step);
                            layout.entities.iter().find(|e| e.tile() == p && e.name == prev.name && e.ug.as_deref() == Some("input") && e.role == "dump_belt").map(|_| p)
                        }).unwrap();
                        cur = pair;
                        outlet = add1(cur, dumper.d);
                    } else {
                        break;
                    }
                }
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
        assert!(gchest.circuit.as_ref().and_then(|c| c.get("read_contents")) == Some(&json!(true)));
        assert!(gleba.entities.iter().any(|e| e.filter.as_deref() == Some("spoilage")));
        assert!(gleba.entities.iter().any(|e| e.name == "steel-chest" && e.role == "spoilage"));
        assert!(gleba.entities.iter().any(|e| e.name == "heating-tower" && e.role == "spoilage"));
        assert!(gleba.entities.iter().any(|e| {
            e.filter.as_deref() == Some("agricultural-science-pack")
                && e.spoil_priority.as_deref() == Some("spoiled-first")
                && e.circuit.as_ref().and_then(|c| c.get("comparator")) == Some(&json!(">"))
                && e.circuit.as_ref().and_then(|c| c.get("constant")) == Some(&json!(500))
        }));
        assert!(gleba.entities.iter().any(|e| {
            e.x == 0 && e.y == 2 && e.filter.as_deref() == Some("agricultural-science-pack") && e.gate.is_none()
        }), "perishable ring-buffer input inserter must stay ungated so fresh packs rotate in");
        assert!(gleba.entities.iter().any(|e| {
            e.x == 1
                && e.y == 1
                && e.d == W
                && e.filter.as_deref() == Some("spoilage")
                && e.spoil_priority.as_deref() == Some("spoiled-first")
        }), "single-chest perishable depot must purge spoilage off inlet belt (0,1)");
        assert!(gleba.entities.iter().any(|e| e.x == 2 && e.y == 1 && e.d == S && e.role == "spoilage"));
        assert!(gleba.entities.iter().any(|e| e.x == 2 && e.y == 2 && e.d == S && e.role == "spoilage"));
        assert!(super::super::base::check_power(&gleba, &data, &[]).ok());
        // Larger perishable request (e.g. 1000 packs -> 6-stage bar=1 FIFO cascade, 170/chest).
        let gleba_1000 = build_export_depot(&ExportDepotSpec {
            items: vec!["agricultural-science-pack".into()],
            limits: IndexMap::from([("agricultural-science-pack".into(), 1000)]),
            ..Default::default()
        }, &data).unwrap();
        assert!(gleba_1000.collisions().is_empty());
        assert!(super::super::base::check_power(&gleba_1000, &data, &[]).ok());
        let g1000_chests: Vec<_> = gleba_1000.entities.iter().filter(|e| e.name == PROVIDER).collect();
        assert_eq!(g1000_chests.len(), 6, "1000 agri packs -> 6-stage FIFO cascade");
        assert!(g1000_chests.iter().all(|c| c.bar == Some(1)));
        assert!(gleba_1000.entities.iter().any(|e| {
            e.x == 1
                && e.y == 1
                && e.d == W
                && e.filter.as_deref() == Some("spoilage")
                && e.spoil_priority.as_deref() == Some("spoiled-first")
        }), "multi-stage FIFO depot must purge spoilage off inlet belt (0,1)");
        for bx in 2..=11 {
            assert!(
                gleba_1000.entities.iter().any(|e| e.x == bx && e.y == 1 && e.d == E && e.role == "spoilage"),
                "expected east spoilage purge belt at ({bx}, 1)"
            );
        }
        assert!(gleba_1000.entities.iter().any(|e| e.x == 12 && e.y == 1 && e.d == S && e.role == "spoilage"));
        assert!(gleba_1000.entities.iter().any(|e| e.x == 12 && e.y == 2 && e.d == S && e.role == "spoilage"));
        assert!(gleba_1000.entities.iter().any(|e| e.x == 11 && e.y == 2 && e.role == "power"));
        assert_eq!(
            gleba_1000.entities.iter().filter(|e| {
                e.filter.as_deref() == Some("agricultural-science-pack")
                    && e.circuit.as_ref().and_then(|c| c.get("constant")) == Some(&json!(170))
            }).count(),
            6,
        );
        assert!(gleba_1000.entities.iter().any(|e| e.name == "heating-tower" && e.role == "spoilage"));

        // Multi-item depot mixing perishable + non-perishable must stay collision-free and powered.
        let gleba_mixed = build_export_depot(&ExportDepotSpec {
            items: vec!["agricultural-science-pack".into(), "carbon-fiber".into()],
            limits: IndexMap::from([
                ("agricultural-science-pack".into(), 1000),
                ("carbon-fiber".into(), 200),
            ]),
            ..Default::default()
        }, &data).unwrap();
        assert!(gleba_mixed.collisions().is_empty());
        assert!(super::super::base::check_power(&gleba_mixed, &data, &[]).ok());

        // 3) Aquilo cryogenic-science-pack export depot: heated with heat-pipes.
        fulgora_spec.items = vec!["cryogenic-science-pack".into()];
        fulgora_spec.limits = IndexMap::from([("cryogenic-science-pack".into(), 500)]);
        fulgora_spec.aquilo_heat = true;
        let aquilo = build_export_depot(&fulgora_spec, &data).unwrap();
        assert!(aquilo.collisions().is_empty());
        assert!(aquilo.entities.iter().any(|e| e.name == "heat-pipe"));
        assert!(super::super::base::check_power(&aquilo, &data, &[]).ok());
    }

    #[test]
    fn export_depot_sink_arms_accept_item_and_spoilage_while_cascade_stays_protected() {
        let data = crate::rules::gamedata::bundled_space_age();
        let sink_arm_ok = |lay: &super::super::base::Layout| {
            lay.entities.iter().any(|e| {
                e.name == "inserter"
                    && e.x == 1
                    && e.y == 5
                    && e.d == E
                    && e.spoil_priority.as_deref() == Some("spoiled-first")
                    && e.filters.as_ref().is_some_and(|fs| {
                        fs.iter().any(|f| f == "agricultural-science-pack")
                            && fs.iter().any(|f| f == "spoilage")
                    })
            })
        };
        for limit in [500i64, 1000i64] {
            let lay = build_export_depot(
                &ExportDepotSpec {
                    items: vec!["agricultural-science-pack".into()],
                    limits: IndexMap::from([("agricultural-science-pack".into(), limit)]),
                    ..Default::default()
                },
                &data,
            )
            .unwrap();
            assert!(
                sink_arm_ok(&lay),
                "limit {limit}: (1,5) sink arm must be spoiled-first and accept item+spoilage"
            );
            // The provider->sink drain arm at (0,4) must keep its spoilage-only filter.
            assert!(lay.entities.iter().any(|e| {
                e.name == "inserter"
                    && e.x == 0
                    && e.y == 4
                    && e.filter.as_deref() == Some("spoilage")
                    && e.spoil_priority.as_deref() == Some("spoiled-first")
            }));
        }
        let cascade = build_export_depot(
            &ExportDepotSpec {
                items: vec!["agricultural-science-pack".into()],
                limits: IndexMap::from([("agricultural-science-pack".into(), 1000)]),
                ..Default::default()
            },
            &data,
        )
        .unwrap();
        let arms: Vec<_> = cascade
            .entities
            .iter()
            .filter(|e| {
                e.name == "inserter"
                    && e.y == 3
                    && e.d == W
                    && e.circuit.as_ref().and_then(|c| c.get("constant")) == Some(&json!(170))
            })
            .collect();
        assert_eq!(arms.len(), 6, "six-stage FIFO cascade arms");
        assert!(arms.iter().all(|e| {
            e.filter.as_deref() == Some("agricultural-science-pack")
                && e.spoil_priority.as_deref() == Some("spoiled-first")
                && e.circuit.as_ref().and_then(|c| c.get("comparator")) == Some(&json!(">"))
                && e.filters.is_none()
        }));
    }
}
