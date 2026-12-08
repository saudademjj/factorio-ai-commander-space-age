//! 主总线几何：车道、优先分流取料口（tap）、汇入口（feed）、穿越口。

use super::base::{make, Entity, Tile, E, N, S};
use super::fluids::{fluid_role, PIPE, PTG, PTG_REACH};
use crate::core::utils::{Error, Result};
use crate::rules::gamedata::GameData;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const GROUP: i64 = 4;
pub const GROUP_PITCH: i64 = 6;
pub const CROSS_STUB_GROUPS: i64 = 3;
pub const STUB: i64 = GROUP_PITCH * CROSS_STUB_GROUPS;

pub fn geom_err(msg: String) -> Error {
    Error::Named("BusGeometryError".into(), msg)
}

pub fn is_geom_err(e: &Error) -> bool {
    matches!(e, Error::Named(n, _) if n == "BusGeometryError")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BusGeom {
    pub x0: i64,
    #[serde(rename = "B")]
    pub b: i64,
    pub corridor: i64,
    pub belt: String,
}

impl BusGeom {
    pub fn lane_row(&self, k: i64) -> i64 {
        let (g, j) = (k.div_euclid(GROUP), k.rem_euclid(GROUP));
        self.b - 1 - (GROUP_PITCH * g + j)
    }
    pub fn corridor_rows(&self) -> (i64, i64) {
        (self.b + 1, self.b + self.corridor - 1)
    }
    pub fn slot_y(&self) -> i64 {
        self.b + self.corridor
    }
    pub fn north_edge(&self, lanes: i64) -> i64 {
        if lanes > 0 {
            self.lane_row(lanes - 1)
        } else {
            self.b
        }
    }
}

#[derive(Debug, Clone)]
pub struct Window {
    pub lane: i64,
    pub a: i64,
    pub b: i64,
}

#[derive(Debug, Clone)]
pub struct Structure {
    pub kind: &'static str,
    pub lane: i64,
    pub col: i64,
    pub entities: Vec<Entity>,
    pub windows: Vec<Window>,
    pub corridor_tile: Tile,
    pub corridor_dir: i64,
    pub splitter_col: Option<i64>,
}

pub fn tap_structure(g: &BusGeom, data: &GameData, k: i64, x: i64) -> Result<Structure> {
    let (gi, j) = (k.div_euclid(GROUP), k.rem_euclid(GROUP));
    let y = g.lane_row(k);
    let b = g.b;
    let ug = data.underground_for(&g.belt)?;
    let mut ents = vec![{
        let mut e = make(data, &data.splitter_for(&g.belt)?, x, y, E)?.role("bus-tap");
        e.out_prio = Some("right".into());
        e
    }];
    let col = x + 1;
    let bottom = if gi == 0 { b } else { b - GROUP_PITCH * gi };
    for yy in (y + 1)..=bottom {
        ents.push(make(data, &g.belt, col, yy, S)?.role("bus-tap"));
    }
    for gg in (0..gi).rev() {
        ents.push(make(data, &ug, col, b - GROUP_PITCH * gg - 5, S)?.ug_kind("input").role("bus-tap"));
        ents.push(make(data, &ug, col, b - GROUP_PITCH * gg, S)?.ug_kind("output").role("bus-tap"));
    }
    let windows = (0..j).map(|jj| Window { lane: gi * GROUP + jj, a: x, b: x + 1 }).collect();
    Ok(Structure { kind: "tap", lane: k, col: x, entities: ents, windows, corridor_tile: (col, b + 1), corridor_dir: S, splitter_col: Some(x) })
}

/// Northward mirror of `tap_structure`: taps lane `k` via an East-facing splitter at `(x, y - 1)`
/// (bottom/right half on lane `k`, top/left half exiting north into `col = x + 1`), then jumps
/// across all higher 4-lane groups `(gi + 1)..groups` with `underground-belt` pairs to emerge at
/// `(x + 1, b - GROUP_PITCH * (groups - 1) - 5)` facing `N`.
pub fn north_tap_structure(g: &BusGeom, data: &GameData, k: i64, x: i64, groups: i64) -> Result<Structure> {
    let (gi, j) = (k.div_euclid(GROUP), k.rem_euclid(GROUP));
    let total_groups = groups.max(gi + 1);
    let y = g.lane_row(k);
    let b = g.b;
    let ug = data.underground_for(&g.belt)?;
    let mut ents = vec![{
        let mut e = make(data, &data.splitter_for(&g.belt)?, x, y - 1, E)?.role("bus-tap");
        e.out_prio = Some("left".into());
        e
    }];
    let col = x + 1;
    let top_of_group = b - GROUP_PITCH * gi - 5;
    for yy in (top_of_group..=(y - 1)).rev() {
        ents.push(make(data, &g.belt, col, yy, N)?.role("bus-tap"));
    }
    for gg in (gi + 1)..total_groups {
        ents.push(make(data, &ug, col, b - GROUP_PITCH * gg, N)?.ug_kind("input").role("bus-tap"));
        ents.push(make(data, &ug, col, b - GROUP_PITCH * gg - 5, N)?.ug_kind("output").role("bus-tap"));
    }
    let mut windows = Vec::new();
    for jj in (j + 1)..GROUP {
        let a = if jj == j + 1 { x } else { col };
        windows.push(Window { lane: gi * GROUP + jj, a, b: col });
    }
    let exit_y = b - GROUP_PITCH * (total_groups - 1) - 5;
    Ok(Structure {
        kind: "tap_north",
        lane: k,
        col: x,
        entities: ents,
        windows,
        corridor_tile: (col, exit_y),
        corridor_dir: N,
        splitter_col: Some(x),
    })
}

pub fn feed_structure(g: &BusGeom, data: &GameData, k: i64, c: i64) -> Result<Structure> {
    let (gi, j) = (k.div_euclid(GROUP), k.rem_euclid(GROUP));
    let y = g.lane_row(k);
    let b = g.b;
    let ug = data.underground_for(&g.belt)?;
    let mut ents = Vec::new();
    for gg in 0..gi {
        ents.push(make(data, &ug, c, b - GROUP_PITCH * gg, N)?.ug_kind("input").role("bus-feed"));
        ents.push(make(data, &ug, c, b - GROUP_PITCH * gg - 5, N)?.ug_kind("output").role("bus-feed"));
    }
    let top = if gi == 0 { b } else { b - GROUP_PITCH * gi };
    let mut yy = top;
    while yy > y {
        ents.push(make(data, &g.belt, c, yy, N)?.role("bus-feed"));
        yy -= 1;
    }
    let windows = (0..j).map(|jj| Window { lane: gi * GROUP + jj, a: c, b: c }).collect();
    Ok(Structure { kind: "feed", lane: k, col: c, entities: ents, windows, corridor_tile: (c, b + 1), corridor_dir: N, splitter_col: None })
}

pub fn merge_windows(windows: &[(i64, i64)], max_between: i64) -> Result<Vec<(i64, i64)>> {
    let mut w = windows.to_vec();
    w.sort();
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (a, b) in w {
        if let Some(last) = out.last_mut() {
            if a < last.1 + 3 {
                last.1 = last.1.max(b);
                continue;
            }
        }
        out.push((a, b));
    }
    for (a, b) in &out {
        if b - a + 1 > max_between {
            return Err(geom_err(format!("车道窗口 [{},{}] 长 {} 格，超过地下带最大间隔 {}", a, b, b - a + 1, max_between)));
        }
    }
    Ok(out)
}

pub fn lane_entities(
    g: &BusGeom,
    data: &GameData,
    k: i64,
    fc: i64,
    end: i64,
    windows: &[(i64, i64)],
    splitter_cols: &[i64],
    from_west: bool,
) -> Result<Vec<Entity>> {
    lane_entities_window(g, data, k, fc, end, windows, splitter_cols, &[], &[], from_west, None)
}

/// Validates full-lane geometry (windows, splitters, side-feed belt columns, and detour
/// skip spans) across `[fc, end]`, while emitting `Entity` structs only within `x_range`
/// when bounded (expanding to include any straddling underground-belt pair).
#[allow(clippy::too_many_arguments)]
pub fn lane_entities_window(
    g: &BusGeom,
    data: &GameData,
    k: i64,
    fc: i64,
    end: i64,
    windows: &[(i64, i64)],
    splitter_cols: &[i64],
    side_feed_cols: &[i64],
    detour_skips: &[(i64, i64)],
    from_west: bool,
    x_range: Option<(i64, i64)>,
) -> Result<Vec<Entity>> {
    let y = g.lane_row(k);
    let ug = data.underground_for(&g.belt)?;
    let max_between = data.undergrounds.get(&ug).map(|u| u.max_distance).unwrap_or(5) - 1;
    let in_detour = |x: i64| detour_skips.iter().any(|&(s0, s1)| s0 <= x && x <= s1);
    let live: Vec<(i64, i64)> = windows
        .iter()
        .copied()
        .filter(|&(a, b)| b >= fc && !detour_skips.iter().any(|&(s0, s1)| s0 <= a && b <= s1))
        .collect();
    let merged = merge_windows(&live, max_between)?;
    for (a, b) in &merged {
        let lo = if from_west { fc } else { fc + 1 };
        if a - 1 < lo {
            return Err(geom_err(format!("车道 {} 的窗口 [{},{}] 压到了车道起点 {}", k, a, b, fc)));
        }
        if b + 1 > end {
            return Err(geom_err(format!("车道 {} 的窗口 [{},{}] 超出总线末端 {}", k, a, b, end)));
        }
        if detour_skips.iter().any(|&(s0, s1)| a - 1 <= s1 && s0 <= b + 1) {
            return Err(geom_err(format!("车道 {} 的窗口 [{},{}] 与绕障段重叠", k, a, b)));
        }
    }
    for &x in splitter_cols {
        if x - 1 < fc {
            return Err(geom_err(format!("车道 {} 的分流器在第 {} 列，车道从第 {} 列才开始", k, x, fc)));
        }
        if in_detour(x) {
            return Err(geom_err(format!("车道 {} 的分流器第 {} 列落在绕障段里", k, x)));
        }
        for (a, b) in &merged {
            if a - 1 <= x && x <= b + 1 {
                return Err(geom_err(format!("车道 {} 的分流器第 {} 列落在窗口 [{},{}] 里", k, x, a, b)));
            }
        }
    }
    let skip: HashSet<i64> = splitter_cols.iter().copied().collect();
    for &c in side_feed_cols {
        let is_plain_belt = c >= fc
            && c <= end
            && !skip.contains(&c)
            && !in_detour(c)
            && !merged.iter().any(|&(a, b)| a - 1 <= c && c <= b + 1);
        if !is_plain_belt {
            return Err(geom_err(format!("车道 {} 第 {} 列不是普通传送带，不能从侧面汇入", k, c)));
        }
    }
    let (mut x_lo, mut x_hi) = match x_range {
        Some((lo, hi)) if lo > hi => return Ok(Vec::new()),
        Some((lo, hi)) => (fc.max(lo), end.min(hi)),
        None => (fc, end),
    };
    if x_lo > x_hi {
        return Ok(Vec::new());
    }
    if x_range.is_some() {
        for &(a, b) in &merged {
            if a - 1 <= x_lo && x_lo <= b + 1 {
                x_lo = x_lo.min(a - 1);
            }
            if a - 1 <= x_hi && x_hi <= b + 1 {
                x_hi = x_hi.max(b + 1);
            }
        }
    }
    let ent_in: HashSet<i64> = merged.iter().map(|(a, _)| a - 1).filter(|&x| x >= x_lo && x <= x_hi).collect();
    let ent_out: HashSet<i64> = merged.iter().map(|(_, b)| b + 1).filter(|&x| x >= x_lo && x <= x_hi).collect();
    let mut hole: HashSet<i64> = merged
        .iter()
        .flat_map(|&(a, b)| a.max(x_lo)..=b.min(x_hi))
        .collect();
    for &(s0, s1) in detour_skips {
        let lo = s0.max(x_lo);
        let hi = s1.min(x_hi);
        if lo <= hi {
            hole.extend(lo..=hi);
        }
    }
    let mut out = Vec::with_capacity((x_hi - x_lo + 1).max(0) as usize);
    for x in x_lo..=x_hi {
        if skip.contains(&x) || hole.contains(&x) {
            continue;
        }
        if ent_in.contains(&x) {
            out.push(make(data, &ug, x, y, E)?.ug_kind("input").role("bus-lane"));
        } else if ent_out.contains(&x) {
            out.push(make(data, &ug, x, y, E)?.ug_kind("output").role("bus-lane"));
        } else {
            out.push(make(data, &g.belt, x, y, E)?.role("bus-lane"));
        }
    }
    Ok(out)
}

/// 送料带在第 c 列从北向南钻过总线（不含电线杆）。返回 (实体, 北侧最后一节格, 南侧第一节格)。
pub fn cross_entities(g: &BusGeom, data: &GameData, c: i64, groups: i64, stub: i64) -> Result<(Vec<Entity>, Tile, Tile)> {
    let b = g.b;
    let ug = data.underground_for(&g.belt)?;
    let reach = data.undergrounds.get(&ug).map(|u| u.max_distance).unwrap_or(5);
    if g.corridor - 1 > reach {
        return Err(geom_err(format!("走廊 {} 行，{} 一跳最远 {} 格，跳不过去", g.corridor, ug, reach)));
    }
    if groups < 1 {
        return Err(geom_err("总线还没有车道，不用穿越".into()));
    }
    let top = b - GROUP_PITCH * (groups - 1) - 5;
    let mut ents = Vec::new();
    for y in (top - stub)..top {
        ents.push(make(data, &g.belt, c, y, S)?.role("bus-cross"));
    }
    for gi in (0..groups).rev() {
        ents.push(make(data, &ug, c, b - GROUP_PITCH * gi - 5, S)?.ug_kind("input").role("bus-cross"));
        ents.push(make(data, &ug, c, b - GROUP_PITCH * gi, S)?.ug_kind("output").role("bus-cross"));
    }
    ents.push(make(data, &ug, c, b + 1, S)?.ug_kind("input").role("bus-cross"));
    ents.push(make(data, &ug, c, g.slot_y(), S)?.ug_kind("output").role("bus-cross"));
    Ok((ents, (c, top - stub - 1), (c, g.slot_y() + 1)))
}

/// 流体管线在第 c 列用地下管道从北向南钻过总线（不含电线杆）。
pub fn pipe_cross_entities(g: &BusGeom, data: &GameData, c: i64, groups: i64, fluid: &str, stub: i64) -> Result<(Vec<Entity>, Tile, Tile)> {
    let b = g.b;
    if g.corridor - 1 > PTG_REACH {
        return Err(geom_err(format!("走廊 {} 行，地下管道一跳最远 {} 格，跳不过去", g.corridor, PTG_REACH)));
    }
    if groups < 1 {
        return Err(geom_err("总线还没有车道，不用管线穿越".into()));
    }
    let top = b - GROUP_PITCH * (groups - 1) - 5;
    let role = fluid_role(fluid);
    let mut ents = Vec::new();
    for y in (top - stub)..top {
        ents.push(make(data, PIPE, c, y, N)?.role(&role));
    }
    for gi in (0..groups).rev() {
        ents.push(make(data, PTG, c, b - GROUP_PITCH * gi - 5, N)?.role(&role));
        ents.push(make(data, PTG, c, b - GROUP_PITCH * gi, S)?.role(&role));
    }
    ents.push(make(data, PTG, c, b + 1, N)?.role(&role));
    ents.push(make(data, PTG, c, g.slot_y(), S)?.role(&role));
    Ok((ents, (c, top - stub - 1), (c, g.slot_y() + 1)))
}
