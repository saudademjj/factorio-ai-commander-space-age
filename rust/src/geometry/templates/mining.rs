//! 采矿场：一排电动采矿机单侧出矿到一条收集带。
//!
//! 本地坐标（朝向 0：采矿机在北、带子向西流）：第 0..2 行采矿机（朝南出矿），偶数台后空一列放电线杆；
//! 第 3 行收集带一路向西到 x=0，出口 (0, 3)。orient(lay, k, flip) 旋转 k×90° 并可左右镜像。

use super::base::{Entity, Layout, Port, Tile, E, S, W};
use super::fluids::{fluid_role, PIPE};
use crate::core::utils::{Error, Result};
use crate::rules::gamedata::GameData;
use serde_json::json;

pub const BELT_ROW: i64 = 3;

pub fn drill_kw(drill: &str) -> f64 {
    if drill == "electric-mining-drill" {
        90.0
    } else {
        0.0
    }
}

#[derive(Debug, Clone)]
pub struct MineSpec {
    pub resource: String,
    pub drills: i64,
    pub drill: String,
    pub belt: String,
    pub pole: String,
    /// Required output rate (items/s) when this site was requested; `None` uses the
    /// capacity of `drills` electric drills. Drill-tier fallbacks keep the original target
    /// so a shorter row cannot make a short-lived field look adequate.
    pub target_rate: Option<f64>,
}

impl MineSpec {
    pub fn new(resource: &str, drills: i64) -> Self {
        MineSpec { resource: resource.into(), drills, drill: "electric-mining-drill".into(), belt: "transport-belt".into(), pole: "small-electric-pole".into(), target_rate: None }
    }
}

/// 单台采矿机每秒出矿（不算采矿产能加成，偏保守）。
pub fn drill_rate(resource: &str, drill: &str, data: &GameData) -> Result<f64> {
    let res = data.resources.get(resource).ok_or_else(|| Error::Key(resource.into()))?;
    let s: f64 = res.products.iter().filter(|(_, n, _)| n == resource).map(|(_, _, a)| *a).sum();
    let amount = if s == 0.0 { 1.0 } else { s };
    let m = data.machine_of(drill).ok_or_else(|| Error::Key(drill.into()))?;
    Ok(m.speed / res.time * amount)
}

pub fn drills_for(resource: &str, rate: f64, drill: &str, data: &GameData) -> Result<i64> {
    Ok(1.max((rate / drill_rate(resource, drill, data)? - 1e-9).ceil() as i64))
}

/// 第 i 台采矿机左上角的 x：第 0、2、4… 台后面空一列。
pub fn drill_x(i: i64) -> i64 {
    1 + 3 * i + (i + 1).div_euclid(2)
}

pub fn build_mine(spec: &MineSpec, data: &GameData) -> Result<Layout> {
    match data.machine_of(&spec.drill) {
        Some(m) if m.energy == "electric" => {}
        _ => return Err(Error::Value("采矿场模板只支持电动采矿机".into())),
    }
    let res = data.resources.get(&spec.resource).ok_or_else(|| Error::Key(spec.resource.clone()))?;
    let req_fluid = res.fluid.clone();
    let mut lay = Layout { name: format!("mine:{}", spec.resource), ..Default::default() };
    for i in 0..spec.drills {
        let x = drill_x(i);
        let rf = req_fluid.clone();
        lay.place_with(data, &spec.drill, x, 0, S, "drill", |e| e.fluid_in = rf)?;
        if i % 2 == 0 {
            if let Some(f) = &req_fluid {
                // 铀矿等需流体采矿机：电线杆挪到第 0 行，第 1 行空列放一节管道串联相邻两台采矿机的侧向流体口
                lay.place(data, &spec.pole, x + 3, 0, 0, "power")?;
                if i + 1 < spec.drills {
                    lay.place(data, PIPE, x + 3, 1, 0, &fluid_role(f))?;
                }
            } else {
                lay.place(data, &spec.pole, x + 3, 1, 0, "power")?;
            }
        }
    }
    let east = drill_x(spec.drills - 1) + 1;
    let tiles: Vec<Tile> = (0..=east).rev().map(|x| (x, BELT_ROW)).collect();
    lay.belt_line(data, &spec.belt, &tiles, W, "mine")?;
    let rate = spec.drills as f64 * drill_rate(&spec.resource, &spec.drill, data)?;
    lay.ports.push(Port::new("out", "out", vec![spec.resource.clone()], 0, BELT_ROW, W, rate));
    let mut fluid_rate = 0.0;
    if let Some(f) = &req_fluid {
        fluid_rate = rate * (res.fluid_amount / 10.0);
        // 入口短管放在最西采矿机西侧 (0,1)，外部管线从 (-1,1) 接上来，不贴采矿机本体
        lay.place(data, PIPE, 0, 1, 0, &fluid_role(f))?;
        lay.ports.push(Port::new("in", "fluid", vec![f.clone()], 0, 1, E, fluid_rate).external());
    }
    let mut info = json!({"kind": "mine", "resource": spec.resource, "drills": spec.drills, "rate": rate,
                          "power_kw": spec.drills as f64 * drill_kw(&spec.drill)});
    if let Some(f) = &req_fluid {
        info["fluid"] = json!(f);
        info["fluid_rate"] = json!(fluid_rate);
    }
    lay.info = crate::world::store::map_from(info);
    Ok(lay)
}

/// Two rows of drills face each other and share the same collection belt.
/// The caller only uses this layout for mines that do not require fluid.
pub(crate) fn build_two_row_mine(spec: &MineSpec, data: &GameData) -> Result<Layout> {
    let mut north = spec.clone();
    let mut south = spec.clone();
    south.drills = spec.drills / 2;
    north.drills -= south.drills;
    let mut layout = build_mine(&north, data)?;
    let mut opposite = orient(&build_mine(&south, data)?, 2, true);
    opposite.entities.retain(|entity| entity.role != "mine");
    layout.merge(&opposite, 0, 2 * BELT_ROW + 1, false);
    let rate = spec.drills as f64 * drill_rate(&spec.resource, &spec.drill, data)?;
    layout.ports[0].rate = rate;
    layout.info.insert("rate".into(), json!(rate));
    layout.info.insert("drills".into(), json!(spec.drills));
    layout.info.insert("power_kw".into(), json!(spec.drills as f64 * drill_kw(&spec.drill)));
    Ok(layout)
}

/// 采矿机覆盖的格子（以实体中心为圆心、边长 2r 的正方形）。
pub fn mining_area(e: &Entity, data: &GameData) -> Vec<Tile> {
    let r = data.machine_of(&e.name).and_then(|m| m.mining_radius).unwrap_or(0.0);
    square_area(e, r)
}

pub(crate) fn square_area(e: &Entity, r: f64) -> Vec<Tile> {
    let (cx, cy) = e.center();
    let (x0, x1) = ((cx - r).floor() as i64, (cx + r).ceil() as i64 - 1);
    let (y0, y1) = ((cy - r).floor() as i64, (cy + r).ceil() as i64 - 1);
    let mut v = Vec::new();
    for y in y0..=y1 {
        for x in x0..=x1 {
            v.push((x, y));
        }
    }
    v
}

// ---- 朝向变换 ----

pub fn rot_dir(d: i64, k: i64, flip: bool) -> i64 {
    let d = if flip && (d == E || d == W) { if d == E { W } else { E } } else { d };
    (d + 4 * k).rem_euclid(16)
}

fn rot_pt(x: i64, y: i64, k: i64, flip: bool) -> (i64, i64) {
    let (mut x, mut y) = (if flip { -x } else { x }, y);
    for _ in 0..k.rem_euclid(4) {
        let nx = -y;
        y = x;
        x = nx;
    }
    (x, y)
}

pub fn rot_rect(x: i64, y: i64, w: i64, h: i64, k: i64, flip: bool) -> (i64, i64, i64, i64) {
    let pts = [rot_pt(x, y, k, flip), rot_pt(x + w, y, k, flip), rot_pt(x, y + h, k, flip), rot_pt(x + w, y + h, k, flip)];
    let xmin = pts.iter().map(|p| p.0).min().unwrap();
    let xmax = pts.iter().map(|p| p.0).max().unwrap();
    let ymin = pts.iter().map(|p| p.1).min().unwrap();
    let ymax = pts.iter().map(|p| p.1).max().unwrap();
    (xmin, ymin, xmax - xmin, ymax - ymin)
}

/// 旋转 k×90°（顺时针）并可先左右镜像。实体包围盒、朝向、端口一起变换。
pub fn orient(lay: &Layout, k: i64, flip: bool) -> Layout {
    let mut out = Layout { name: lay.name.clone(), warnings: lay.warnings.clone(), info: lay.info.clone(), ..Default::default() };
    for e in &lay.entities {
        let (x, y, w, h) = rot_rect(e.x, e.y, e.w, e.h, k, flip);
        let d = if e.role == "power" || e.name == PIPE { e.d } else { rot_dir(e.d, k, flip) };
        let mut n = e.clone();
        n.x = x;
        n.y = y;
        n.w = w;
        n.h = h;
        n.d = d;
        out.entities.push(n);
    }
    for p in &lay.ports {
        let (x, y, _, _) = rot_rect(p.x, p.y, 1, 1, k, flip);
        let mut n = p.clone();
        n.x = x;
        n.y = y;
        n.d = rot_dir(p.d, k, flip);
        out.ports.push(n);
    }
    out
}

pub const ORIENTATIONS: [(i64, bool); 8] = [(0, false), (0, true), (1, false), (1, true), (2, false), (2, true), (3, false), (3, true)];

pub fn left_of(d: i64) -> i64 {
    (d - 4).rem_euclid(16)
}

pub fn right_of(d: i64) -> i64 {
    (d + 4).rem_euclid(16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::templates::base::N;

    #[test]
    fn both_drill_rows_output_to_the_shared_belt() {
        let data = crate::rules::gamedata::bundled_space_age();
        let layout = build_two_row_mine(&MineSpec::new("copper-ore", 5), &data).unwrap();
        assert!(layout.collisions().is_empty());
        let drills: Vec<_> = layout.entities.iter().filter(|e| e.role == "drill").collect();
        assert_eq!(drills.len(), 5);
        assert!(drills.iter().any(|e| e.d == N));
        assert!(drills.iter().any(|e| e.d == S));
        for drill in drills {
            let x = drill.x + drill.w / 2;
            let y = if drill.d == S { drill.y + drill.h } else { drill.y - 1 };
            assert!(layout.entities.iter().any(|e| e.role == "mine" && e.tile() == (x, y)));
        }
        assert_eq!(layout.ports[0].rate, 2.5);
    }
}
