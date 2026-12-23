//! Space Age 大型采矿机阵列模板（5×5 big-mining-drill，对应 templates/sa_mining.py）。

use super::base::{Entity, Layout, Port, Tile, E, N, S, W};
use super::fluids::{fluid_role, PIPE};
use super::mining::{orient, square_area};
use super::sa_machines::{add_heat_pipes, ensure_connected_power};
use crate::core::utils::{py_round, Result};
use crate::rules::gamedata::GameData;
use serde_json::json;

pub const BIG_DRILL: &str = "big-mining-drill";
pub const BIG_DRILL_KW: f64 = 300.0;
pub const BIG_DRILL_SPEED: f64 = 2.5;
pub const BIG_DRILL_RADIUS: f64 = 6.49;
pub const BIG_DRILL_DRAIN: f64 = 0.5;
pub const BELT_ROW: i64 = 5;

#[derive(Debug, Clone)]
pub struct BigMineSpec {
    pub resource: String,
    pub drills: i64,
    pub drill: String,
    pub belt: String,
    pub pole: String,
    pub modules: Vec<String>,
    pub req_fluid: Option<String>,
    pub fluid_amount: f64,
    pub aquilo_heat: bool,
}

impl BigMineSpec {
    pub fn new(resource: &str) -> Self {
        BigMineSpec {
            resource: resource.into(),
            drills: 2,
            drill: BIG_DRILL.into(),
            belt: "fast-transport-belt".into(),
            pole: "medium-electric-pole".into(),
            modules: vec![],
            req_fluid: None,
            fluid_amount: 10.0,
            aquilo_heat: false,
        }
    }
}

/// 单台大型采矿机每秒出矿速率（不含采矿产能科技加成）。
pub fn big_drill_rate(resource: &str, data: &GameData) -> f64 {
    let spd = data.machine_of(BIG_DRILL).map(|m| m.speed).unwrap_or(BIG_DRILL_SPEED);
    let Some(res) = data.resources.get(resource) else { return spd };
    let s: f64 = res.products.iter().filter(|(_, n, _)| n == resource).map(|(_, _, a)| *a).sum();
    let amount = if s == 0.0 { 1.0 } else { s };
    spd / res.time.max(1e-6) * amount
}

pub fn big_drills_for(resource: &str, rate: f64, data: &GameData) -> i64 {
    1.max((rate / big_drill_rate(resource, data) - 1e-9).ceil() as i64)
}

/// 大型采矿机覆盖的 13×13 格子集合。
pub fn big_mining_area(e: &Entity, data: Option<&GameData>) -> Vec<Tile> {
    let mut r = BIG_DRILL_RADIUS;
    if let Some(d) = data {
        if let Some(mr) = d.machine_of(&e.name).and_then(|m| m.mining_radius).filter(|v| *v != 0.0) {
            r = mr;
        }
    }
    square_area(e, r)
}

/// 一排 5×5 大型采矿机（pitch=6，朝南出矿到 y=5 收集带），兼容硬矿、废料与需流体矿脉。
pub fn build_big_mine(spec: &BigMineSpec, data: &GameData) -> Result<Layout> {
    let res = data.resources.get(&spec.resource);
    let req_fluid = spec.req_fluid.clone().or_else(|| res.and_then(|r| r.fluid.clone()));
    let fluid_amt = res.map(|r| r.fluid_amount).unwrap_or(spec.fluid_amount);
    let mut lay = Layout { name: format!("big_mine:{}", spec.resource), ..Default::default() };
    let pitch = 6;
    let pole_y = if spec.aquilo_heat && req_fluid.is_some() { 6 } else { 1 };
    for i in 0..spec.drills {
        let x = 1 + pitch * i;
        let rf = req_fluid.clone();
        let mods = if spec.modules.is_empty() { None } else { Some(spec.modules.clone()) };
        lay.place_with(data, &spec.drill, x, 0, S, "drill", |e| {
            e.fluid_in = rf;
            e.modules = mods;
        })?;
        lay.place(data, &spec.pole, x + 5, pole_y, N, "power")?;
        if let Some(f) = &req_fluid {
            if i + 1 < spec.drills {
                lay.place(data, PIPE, x + 5, 3, 0, &fluid_role(f))?;
            }
        }
    }
    // 西侧补一根电线杆确保第一台大型采矿机完整覆盖
    lay.place(data, &spec.pole, 0, pole_y, N, "power")?;
    let east = 1 + pitch * (spec.drills - 1) + 2;
    let tiles: Vec<Tile> = (0..=east).rev().map(|x| (x, BELT_ROW)).collect();
    lay.belt_line(data, &spec.belt, &tiles, W, "mine")?;
    let rate = spec.drills as f64 * big_drill_rate(&spec.resource, data);
    lay.ports.push(Port::new("out", "out", vec![spec.resource.clone()], 0, BELT_ROW, W, rate));
    let mut fluid_rate = 0.0;
    if let Some(f) = &req_fluid {
        fluid_rate = rate * (fluid_amt / 10.0);
        lay.place(data, PIPE, 0, 3, 0, &fluid_role(f))?;
        lay.ports.push(Port::new("in", "fluid", vec![f.clone()], 0, 3, E, fluid_rate).external());
    }
    ensure_connected_power(&mut lay, data, &spec.pole)?;
    if spec.aquilo_heat {
        lay = add_heat_pipes(&lay, data)?;
    }
    let mut upd = json!({
        "kind": "sa_big_mine", "resource": spec.resource, "drill": spec.drill, "drills": spec.drills,
        "resource_drain": BIG_DRILL_DRAIN, "rate": py_round(rate, 3), "power_kw": spec.drills as f64 * BIG_DRILL_KW,
    });
    if let Some(f) = &req_fluid {
        upd["fluid"] = json!(f);
        upd["fluid_rate"] = json!(py_round(fluid_rate, 3));
    }
    for (k, v) in upd.as_object().unwrap() {
        lay.info.insert(k.clone(), v.clone());
    }
    Ok(lay)
}

/// Two rows of big drills on both sides of one belt, so that both of its lanes are filled.
/// Only for ores that need no fluid.
pub(crate) fn build_two_row_big_mine(spec: &BigMineSpec, data: &GameData) -> Result<Layout> {
    let (mut north, mut south) = (spec.clone(), spec.clone());
    south.drills = spec.drills / 2;
    north.drills -= south.drills;
    let mut lay = build_big_mine(&north, data)?;
    let mut opposite = orient(&build_big_mine(&south, data)?, 2, true);
    opposite.entities.retain(|e| e.role != "mine");
    lay.merge(&opposite, 0, 2 * BELT_ROW + 1, false);
    ensure_connected_power(&mut lay, data, &spec.pole)?;
    let rate = spec.drills as f64 * big_drill_rate(&spec.resource, data);
    lay.ports[0].rate = rate;
    lay.info.insert("rate".into(), json!(py_round(rate, 3)));
    lay.info.insert("drills".into(), json!(spec.drills));
    lay.info.insert("power_kw".into(), json!(spec.drills as f64 * BIG_DRILL_KW));
    Ok(lay)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::templates::base::check_power;

    #[test]
    fn two_rows_of_big_drills_fill_both_lanes_of_one_belt() {
        let data = crate::rules::gamedata::bundled_space_age();
        for pole in ["small-electric-pole", "medium-electric-pole"] {
            for drills in 2..=7 {
                let spec = BigMineSpec { drills, pole: pole.into(), ..BigMineSpec::new("scrap") };
                let lay = build_two_row_big_mine(&spec, &data).unwrap();
                assert!(lay.collisions().is_empty(), "{pole} {drills}");
                assert!(check_power(&lay, &data, &[]).ok(), "{pole} {drills}");
                let side = |d: i64, y: i64| lay.entities.iter()
                    .filter(|e| e.role == "drill" && e.d == d && e.y == y).count() as i64;
                assert_eq!((side(S, 0), side(N, BELT_ROW + 1)), (drills - drills / 2, drills / 2));
                assert!(lay.entities.iter().filter(|e| e.role == "mine").all(|e| e.y == BELT_ROW));
                assert_eq!(lay.ports.len(), 1);
                assert_eq!(lay.ports[0].rate, drills as f64 * big_drill_rate("scrap", &data));
            }
        }
    }
}
