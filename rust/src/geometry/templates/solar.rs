//! 太阳能场：太阳能板 + 蓄电池，变电站 18×18 格子。

use super::base::{Layout, N};
use crate::core::utils::{py_round, Error, Result};
use crate::rules::gamedata::GameData;
use serde_json::json;

pub const PANEL: &str = "solar-panel";
pub const ACC: &str = "accumulator";
pub const SUBSTATION: &str = "substation";
pub const PANEL_KW: f64 = 60.0;
pub const ACC_MJ: f64 = 5.0;
pub const CELL: i64 = 18;
pub const SUB_AT: i64 = 8;
pub const DAY_S: f64 = 25200.0 / 60.0;
pub const DUSK: f64 = 0.25;
pub const EVENING: f64 = 0.45;
pub const MORNING: f64 = 0.55;
pub const DAWN: f64 = 0.75;
pub const AVG: f64 = 0.7;
/// Largest field away from Nauvis: 54 x 36 tiles. Cliffs, lava and swamps seldom leave more.
pub const BLOCK_CELLS: i64 = 6;

pub fn light(t: f64) -> f64 {
    let t = t.rem_euclid(1.0);
    if t <= DUSK || t >= DAWN {
        return 1.0;
    }
    if t < EVENING {
        return 1.0 - (t - DUSK) / (EVENING - DUSK);
    }
    if t <= MORNING {
        return 0.0;
    }
    (t - MORNING) / (DAWN - MORNING)
}

pub fn storage_per_panel_mj(load: f64, steps: usize) -> f64 {
    let dt = DAY_S / steps as f64;
    let lack: f64 = (0..steps).map(|i| (load - light((i as f64 + 0.5) / steps as f64)).max(0.0)).sum::<f64>() * dt;
    lack * PANEL_KW / 1000.0
}

/// Sunlight on one planet, against Nauvis: strength, and length of a day and its night.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sun {
    pub strength: f64,
    pub day: f64,
}

impl Sun {
    pub fn on(surface: &str, data: &GameData) -> Sun {
        let props = data.surface_properties(surface);
        let share = |key: &str, nauvis: f64| props.get(key).copied().unwrap_or(nauvis) / nauvis;
        let day = share("day-night-cycle", DAY_S * 60.0);
        Sun { strength: share("solar-power", 100.0).max(0.0), day: if day > 0.0 { day } else { 1.0 } }
    }
}

/// Steady output. A stronger sun or a longer night both need more storage per panel.
pub fn sustain_kw(panels: i64, accs: i64, sun: Sun) -> f64 {
    if panels <= 0 || sun.strength <= 0.0 {
        return 0.0;
    }
    let (mut lo, mut hi) = (0.0, AVG);
    for _ in 0..40 {
        let mid = (lo + hi) / 2.0;
        if panels as f64 * sun.strength * sun.day * storage_per_panel_mj(mid, 840) <= accs as f64 * ACC_MJ + 1e-9 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    panels as f64 * PANEL_KW * sun.strength * lo
}

pub fn panels_for_kw(kw: f64) -> i64 {
    1.max((kw / (PANEL_KW * AVG) - 1e-9).ceil() as i64)
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct SolarSpec {
    pub panels: i64,
    pub accumulators: i64,
    pub pole: String,
    /// Sunlight and day length against Nauvis; plans made before these fields used 1.
    #[serde(default = "one")]
    pub sun: f64,
    #[serde(default = "one")]
    pub day: f64,
}

fn one() -> f64 {
    1.0
}

impl SolarSpec {
    pub fn new(panels: i64, accumulators: i64, pole: &str) -> Result<SolarSpec> {
        if panels <= 0 || panels > 4000 {
            return Err(Error::Value(format!("panels 必须在 1..4000，收到 {}", panels)));
        }
        if !(0..=4000).contains(&accumulators) {
            return Err(Error::Value(format!("accumulators 必须在 0..4000，收到 {}", accumulators)));
        }
        Ok(SolarSpec { panels, accumulators, pole: pole.into(), sun: 1.0, day: 1.0 })
    }
}

fn panel_slots() -> Vec<(i64, i64)> {
    let mut v = Vec::new();
    for y in (0..CELL).step_by(3) {
        for x in (0..CELL).step_by(3) {
            if !((6..=9).contains(&x) && (6..=9).contains(&y)) {
                v.push((x, y));
            }
        }
    }
    v
}
fn center_accs() -> Vec<(i64, i64)> {
    let mut v = Vec::new();
    for y in (6..12).step_by(2) {
        for x in (6..12).step_by(2) {
            if (x, y) != (SUB_AT, SUB_AT) {
                v.push((x, y));
            }
        }
    }
    v
}
fn acc_slots() -> Vec<(i64, i64)> {
    let mut v = Vec::new();
    for y in (0..CELL).step_by(2) {
        for x in (0..CELL).step_by(2) {
            if (x, y) != (SUB_AT, SUB_AT) {
                v.push((x, y));
            }
        }
    }
    v
}

pub fn cells_for(panels: i64, accs: i64) -> (i64, i64) {
    let ps = panel_slots().len() as i64;
    let pc = (panels + ps - 1) / ps;
    let rest = (accs - pc * center_accs().len() as i64).max(0);
    let asl = acc_slots().len() as i64;
    (pc, (rest + asl - 1) / asl)
}

pub fn build_solar(spec: &SolarSpec, data: &GameData) -> Result<Layout> {
    if spec.pole != SUBSTATION {
        return Err(Error::Value("太阳能场按变电站的 18×18 供电范围排，要先研究变电站（electric-energy-distribution-2）".into()));
    }
    let (pc, ac) = cells_for(spec.panels, spec.accumulators);
    let n = pc + ac;
    let cols = 1.max((n as f64).sqrt().ceil() as i64);
    let mut lay = Layout { name: "solar".into(), ..Default::default() };
    let (mut lp, mut la) = (spec.panels, spec.accumulators);
    let (ps, ca, asl) = (panel_slots(), center_accs(), acc_slots());
    for k in 0..n {
        let (ox, oy) = ((k % cols) * CELL, (k / cols) * CELL);
        lay.place(data, SUBSTATION, ox + SUB_AT, oy + SUB_AT, N, "power")?;
        let slots = if k < pc {
            for (x, y) in &ps {
                if lp <= 0 {
                    break;
                }
                lay.place(data, PANEL, ox + x, oy + y, N, "")?;
                lp -= 1;
            }
            &ca
        } else {
            &asl
        };
        for (x, y) in slots {
            if la <= 0 {
                break;
            }
            lay.place(data, ACC, ox + x, oy + y, N, "")?;
            la -= 1;
        }
    }
    lay.place(data, SUBSTATION, SUB_AT, SUB_AT - CELL, N, "link")?;
    let w = lay.entities.iter().map(|e| e.x + e.w).max().unwrap_or(0);
    lay.info = crate::world::store::map_from(json!({"kind": "solar", "panels": spec.panels, "accumulators": spec.accumulators, "cells": n,
        "avg_kw": py_round(sustain_kw(spec.panels, spec.accumulators, Sun { strength: spec.sun, day: spec.day }), 1), "width": w}));
    Ok(lay)
}

pub fn solar_spec_for_kw(kw: f64, pole: &str, sun: Sun) -> Result<SolarSpec> {
    if sun.strength <= 0.0 {
        return Err(Error::Value("这里没有阳光，不能用太阳能发电".into()));
    }
    let panels = panels_for_kw(kw / sun.strength);
    let storage = panels as f64 * sun.strength * sun.day * storage_per_panel_mj(AVG, 4200);
    let mut spec = SolarSpec::new(panels, (storage / ACC_MJ - 1e-9).ceil() as i64, pole)?;
    (spec.sun, spec.day) = (sun.strength, sun.day);
    Ok(spec)
}

/// How many equal fields to build for `kw`, so that each stays within `BLOCK_CELLS`.
pub fn solar_blocks(kw: f64, sun: Sun) -> Result<i64> {
    if sun.strength <= 0.0 {
        return solar_spec_for_kw(kw, SUBSTATION, sun).map(|_| 1);
    }
    for blocks in 1..=64 {
        // One field that is too large on its own can still fit once it is split.
        let Ok(spec) = solar_spec_for_kw(kw / blocks as f64, SUBSTATION, sun) else { continue };
        let (panels, storage) = cells_for(spec.panels, spec.accumulators);
        if panels + storage <= BLOCK_CELLS {
            return Ok(blocks);
        }
    }
    Err(Error::Value(format!("太阳能目标 {:.0} MW 过大，请拆小或换别的发电方式", kw / 1000.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solar_field_is_sized_for_the_sun_of_its_planet() {
        let data = crate::rules::gamedata::bundled_space_age();
        let field = |planet: &str, mw: f64| {
            let spec = solar_spec_for_kw(mw * 1000.0, SUBSTATION, Sun::on(planet, &data)).unwrap();
            let layout = build_solar(&spec, &data).unwrap();
            (spec.panels, spec.accumulators, layout.info["avg_kw"].as_f64().unwrap())
        };
        for (planet, panels, accs) in [("nauvis", 239, 203), ("vulcanus", 60, 44), ("gleba", 477, 289)] {
            let (p, a, kw) = field(planet, 10.0);
            assert_eq!((p, a), (panels, accs), "{planet}");
            assert!((9_990.0..10_200.0).contains(&kw), "{planet}: {kw}");
        }
        let blocks = |planet: &str, mw: f64| solar_blocks(mw * 1000.0, Sun::on(planet, &data)).unwrap();
        assert_eq!((blocks("vulcanus", 10.0), blocks("vulcanus", 60.0), blocks("gleba", 8.0)), (1, 3, 3));
        assert!(solar_spec_for_kw(100_000.0, SUBSTATION, Sun::on("gleba", &data)).is_err());
        assert_eq!(blocks("gleba", 100.0), 30, "too large for one field, but not for several");
        assert!(solar_blocks(1e6, Sun::on("aquilo", &data)).is_err());
        assert!(solar_spec_for_kw(1000.0, SUBSTATION, Sun { strength: 0.0, day: 1.0 }).is_err());
        // A plan stored without its planet keeps the numbers it was made with.
        let old: SolarSpec = serde_json::from_value(json!({"panels": 239, "accumulators": 203, "pole": SUBSTATION})).unwrap();
        assert_eq!((old.sun, old.day), (1.0, 1.0));
    }
}
