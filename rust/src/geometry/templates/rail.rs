//! Factorio 2.1 铁轨几何（含高架铁路）与 1-N-1 双向货运/流体车站模板。

use super::base::{dirv, make, opposite, Entity, Layout, Port, Tile, E, N, S, W};
use super::fluids::{fluid_role, PIPE};
use crate::core::utils::{Error, Json, JsonExt, Result};
use crate::rules::gamedata::GameData;
use serde_json::{json, Value};
use std::collections::HashSet;

pub const STRAIGHT_RAIL: &str = "straight-rail";
pub const CURVED_A: &str = "curved-rail-a";
pub const CURVED_B: &str = "curved-rail-b";
pub const ELEVATED_STRAIGHT: &str = "elevated-straight-rail";
pub const ELEVATED_CURVED_A: &str = "elevated-curved-rail-a";
pub const ELEVATED_CURVED_B: &str = "elevated-curved-rail-b";
pub const ELEVATED_HALF_DIAG: &str = "elevated-half-diagonal-rail";
pub const RAIL_RAMP: &str = "rail-ramp";
pub const RAIL_SUPPORT: &str = "rail-support";
pub const TRAIN_STOP: &str = "train-stop";
pub const RAIL_SIGNAL: &str = "rail-signal";
pub const RAIL_CHAIN_SIGNAL: &str = "rail-chain-signal";
pub const LOCOMOTIVE: &str = "locomotive";
pub const CARGO_WAGON: &str = "cargo-wagon";
pub const FLUID_WAGON: &str = "fluid-wagon";
pub const PUMP: &str = "pump";
pub const STORAGE_TANK: &str = "storage-tank";
pub const RAMP_LEN: i64 = 16;
pub const RAMP_WIDTH: i64 = 2;
pub const RAMP_CENTER_OFF: i64 = 9;
pub const RAMP_DELTA: i64 = 18;
pub const SUPPORT_MAX_SPAN: i64 = 24;
pub const SUPPORT_MIN_STEP: i64 = 10;
pub const TURN_ARC_SPAN: i64 = 20;

pub fn is_elevated_rail_entity(n: &str) -> bool {
    [ELEVATED_STRAIGHT, ELEVATED_CURVED_A, ELEVATED_CURVED_B, ELEVATED_HALF_DIAG, RAIL_RAMP, RAIL_SUPPORT].contains(&n)
}
pub fn is_rail_entity(n: &str) -> bool {
    [STRAIGHT_RAIL, CURVED_A, CURVED_B, "half-diagonal-rail", TRAIN_STOP, RAIL_SIGNAL, RAIL_CHAIN_SIGNAL].contains(&n) || is_elevated_rail_entity(n)
}
pub fn is_rolling_stock(n: &str) -> bool {
    [LOCOMOTIVE, CARGO_WAGON, FLUID_WAGON].contains(&n)
}

pub const SUPPORT_BUILDABLE_TILES: [&str; 21] = [
    "water", "deepwater", "water-green", "deepwater-green", "water-shallow", "water-mud", "gleba-deep-lake", "wetland-blue-slime",
    "wetland-light-green-slime", "wetland-green-slime", "wetland-light-dead-skin", "wetland-dead-skin", "wetland-pink-tentacle",
    "wetland-red-tentacle", "wetland-yumako", "wetland-jellynut", "oil-ocean-shallow", "oil-ocean-shallow-2", "ammoniacal-ocean",
    "ammoniacal-ocean-2", "brash-ice",
];
pub const FOUNDATION_REQUIRED_TILES: [&str; 4] = ["oil-ocean-deep", "oil-ocean-deep-2", "lava", "lava-hot"];

pub type TurnPiece = (&'static str, i64, i64, i64, (i64, i64, i64, i64));

/// 8 组 90° 弯道表：(终点直轨中心相对位移, 4 节弯轨)。
pub fn turn_90(d_in: i64, d_out: i64) -> Option<((i64, i64), [TurnPiece; 4])> {
    Some(match (d_in, d_out) {
        (E, S) => ((14, 14), [(CURVED_A, 3, 0, 6, (2, -3, 5, 3)), (CURVED_B, 8, 2, 6, (7, 0, 9, 5)), (CURVED_B, 12, 6, 0, (10, 3, 13, 9)), (CURVED_A, 14, 11, 0, (12, 7, 15, 13))]),
        (E, N) => ((14, -14), [(CURVED_A, 3, 0, 4, (2, -3, 5, 3)), (CURVED_B, 8, -2, 4, (7, -5, 9, 0)), (CURVED_B, 12, -6, 10, (10, -9, 13, -3)), (CURVED_A, 14, -11, 10, (12, -13, 15, -7))]),
        (W, N) => ((-14, -14), [(CURVED_A, -3, 0, 14, (-5, -3, -2, 3)), (CURVED_B, -8, -2, 14, (-9, -5, -7, 0)), (CURVED_B, -12, -6, 8, (-13, -9, -10, -3)), (CURVED_A, -14, -11, 8, (-15, -13, -12, -7))]),
        (W, S) => ((-14, 14), [(CURVED_A, -3, 0, 12, (-5, -3, -2, 3)), (CURVED_B, -8, 2, 12, (-9, 0, -7, 5)), (CURVED_B, -12, 6, 2, (-13, 3, -10, 9)), (CURVED_A, -14, 11, 2, (-15, 7, -12, 13))]),
        (N, E) => ((14, -14), [(CURVED_A, 0, -3, 2, (-1, -7, 2, -1)), (CURVED_B, 2, -8, 2, (1, -11, 4, -5)), (CURVED_B, 6, -12, 12, (5, -14, 7, -9)), (CURVED_A, 11, -14, 12, (9, -17, 12, -11))]),
        (N, W) => ((-14, -14), [(CURVED_A, 0, -3, 0, (-2, -7, 1, -1)), (CURVED_B, -2, -8, 0, (-4, -11, -1, -5)), (CURVED_B, -6, -12, 6, (-7, -14, -5, -9)), (CURVED_A, -11, -14, 6, (-12, -17, -9, -11))]),
        (S, W) => ((-14, 14), [(CURVED_A, 0, 3, 10, (-2, 1, 1, 7)), (CURVED_B, -2, 8, 10, (-4, 5, -1, 11)), (CURVED_B, -6, 12, 4, (-7, 9, -5, 14)), (CURVED_A, -11, 14, 4, (-12, 11, -9, 17))]),
        (S, E) => ((14, 14), [(CURVED_A, 0, 3, 8, (-1, 1, 2, 7)), (CURVED_B, 2, 8, 8, (1, 5, 4, 11)), (CURVED_B, 6, 12, 14, (5, 9, 7, 14)), (CURVED_A, 11, 14, 14, (9, 11, 12, 17))]),
        _ => return None,
    })
}

fn elevated_of(name: &str) -> &'static str {
    match name {
        STRAIGHT_RAIL => ELEVATED_STRAIGHT,
        CURVED_A => ELEVATED_CURVED_A,
        _ => ELEVATED_CURVED_B,
    }
}

pub fn rail_entity(name: &str, cx: i64, cy: i64, d: i64, role: &str) -> Entity {
    if name == STRAIGHT_RAIL || name == ELEVATED_STRAIGHT {
        return Entity::new(name, cx - 1, cy - 1, 2, 2, if d == N || d == S { N } else { E }).role(role);
    }
    Entity::new(name, cx - 2, cy - 2, 4, 4, d).role(role)
}

pub fn turn_footprint(ox: i64, oy: i64, d_in: i64, d_out: i64) -> Vec<Tile> {
    let Some(((edx, edy), pieces)) = turn_90(d_in, d_out) else { return vec![] };
    let mut tiles: Vec<Tile> = Vec::new();
    let mut seen: HashSet<Tile> = HashSet::new();
    for (_, _, _, _, (x0, y0, x1, y1)) in pieces {
        for y in (oy + y0)..(oy + y1) {
            for x in (ox + x0)..(ox + x1) {
                if seen.insert((x, y)) {
                    tiles.push((x, y));
                }
            }
        }
    }
    let (ex, ey) = (ox + edx, oy + edy);
    for dy in [-1, 0] {
        for dx in [-1, 0] {
            if seen.insert((ex + dx, ey + dy)) {
                tiles.push((ex + dx, ey + dy));
            }
        }
    }
    tiles
}

pub fn build_turn(ox: i64, oy: i64, d_in: i64, d_out: i64, role: &str, elevated: bool) -> (Vec<Entity>, Tile) {
    let ((edx, edy), pieces) = turn_90(d_in, d_out).expect("非法转向");
    let mut ents: Vec<Entity> = pieces.iter().map(|(n, dx, dy, d, _)| rail_entity(if elevated { elevated_of(n) } else { n }, ox + dx, oy + dy, *d, role)).collect();
    let (ex, ey) = (ox + edx, oy + edy);
    ents.push(rail_entity(if elevated { ELEVATED_STRAIGHT } else { STRAIGHT_RAIL }, ex, ey, d_out, role));
    (ents, (ex, ey))
}

pub fn build_ramp(ox: i64, oy: i64, d: i64, up: bool, role: &str) -> (Entity, Tile) {
    let (dx, dy) = dirv(d);
    let (rcx, rcy) = (ox + RAMP_CENTER_OFF * dx, oy + RAMP_CENTER_OFF * dy);
    let (w, h) = if d == N || d == S { (RAMP_WIDTH, RAMP_LEN) } else { (RAMP_LEN, RAMP_WIDTH) };
    let rd = if up { d } else { opposite(d) };
    (Entity::new(RAIL_RAMP, rcx - w / 2, rcy - h / 2, w, h, rd).role(role), (ox + RAMP_DELTA * dx, oy + RAMP_DELTA * dy))
}

pub fn ramp_footprint(ox: i64, oy: i64, d: i64, up: bool) -> (Vec<Tile>, Vec<Tile>) {
    let (e, (ex, ey)) = build_ramp(ox, oy, d, up, "rail");
    let body: Vec<Tile> = e.tiles().collect();
    let exit = vec![(ex - 1, ey - 1), (ex - 1, ey), (ex, ey - 1), (ex, ey)];
    (body, exit)
}

pub fn build_support(cx: i64, cy: i64, d: i64, role: &str) -> Entity {
    Entity::new(RAIL_SUPPORT, cx - 2, cy - 2, 4, 4, if d == N || d == S { N } else { E }).role(role)
}

pub fn support_footprint(cx: i64, cy: i64) -> Vec<Tile> {
    let mut v = Vec::with_capacity(16);
    for dx in [-2, -1, 0, 1] {
        for dy in [-2, -1, 0, 1] {
            v.push((cx + dx, cy + dy));
        }
    }
    v
}

#[derive(Debug, Clone)]
pub struct StationSpec {
    pub mode: String,
    pub item: String,
    pub station: String,
    pub wagons: i64,
    pub facing: i64,
    pub belt: String,
    pub inserter: String,
    pub pole: String,
    pub chest: String,
    pub bar: i64,
}

impl StationSpec {
    pub fn new(mode: &str, item: &str, station: &str) -> StationSpec {
        StationSpec {
            mode: mode.into(),
            item: item.into(),
            station: station.into(),
            wagons: 2,
            facing: W,
            belt: "fast-transport-belt".into(),
            inserter: "fast-inserter".into(),
            pole: "small-electric-pole".into(),
            chest: "steel-chest".into(),
            bar: 8,
        }
    }
    pub fn validate(&self) -> Result<()> {
        if !(1..=2).contains(&self.wagons) || !(1..=40).contains(&self.bar) || (self.facing != 4 && self.facing != 12) || (self.mode != "load" && self.mode != "unload") {
            return Err(Error::Value(format!("StationSpec 参数非法：wagons={} bar={} facing={} mode={}", self.wagons, self.bar, self.facing, self.mode)));
        }
        Ok(())
    }
}

fn rotate_station(ents: Vec<Entity>, ports: Vec<Port>, train_local: Vec<Json>, rail_exit: Json, width: i64, height: i64) -> (Vec<Entity>, Vec<Port>, Vec<Json>, Json) {
    let rot = |d: i64| match d {
        N => S,
        S => N,
        E => W,
        W => E,
        x => x,
    };
    let ents = ents
        .into_iter()
        .map(|mut e| {
            let nx = width - e.x - e.w;
            let ny = height - e.y - e.h;
            if e.name != STRAIGHT_RAIL {
                e.d = rot(e.d);
            }
            e.x = nx;
            e.y = ny;
            e
        })
        .collect();
    let ports = ports.into_iter().map(|p| Port { x: width - 1 - p.x, y: height - 1 - p.y, d: rot(p.d), ..p }).collect();
    let tl = train_local
        .into_iter()
        .map(|c| json!({"name": c["name"], "cx": width - c.i64_or("cx", 0), "cy": height - c.i64_or("cy", 0), "d": rot(c.i64_or("d", 0))}))
        .collect();
    let re = json!({"cx": width - rail_exit.i64_or("cx", 0), "cy": height - rail_exit.i64_or("cy", 0), "d": W});
    (ents, ports, tl, re)
}

/// 生成水平向 1-N-1 双向装/卸车站。
pub fn build_train_station(spec: &StationSpec, data: &GameData) -> Result<Layout> {
    spec.validate()?;
    let n_wag = spec.wagons;
    let n_rails = if n_wag == 1 { 13 } else { 16 };
    let width = n_rails * 2;
    let mut height = 11;
    let splitter = data.splitter_for(&spec.belt)?;
    let small_pole = data.poles.get(&spec.pole).map(|p| p.supply_distance < 3.0).unwrap_or(true);
    let mut ents: Vec<Entity> = Vec::new();
    for k in 0..n_rails {
        ents.push(rail_entity(STRAIGHT_RAIL, 2 * k + 1, 5, E, "rail"));
    }
    let mut stop = Entity::new(TRAIN_STOP, 2, 2, 2, 2, W).role("station");
    stop.station = Some(spec.station.clone());
    stop.trains_limit = Some(1);
    ents.push(stop);
    let ins_dir = if spec.mode == "load" { S } else { N };
    let wagon_xs: Vec<i64> = (0..n_wag).map(|i| 10 + 7 * i).collect();
    let mut pole_xs: Vec<i64> = Vec::new();
    for &wx0 in &wagon_xs {
        let skip_x = if small_pole { wx0 + 2 } else { -1 };
        for x in wx0..wx0 + 6 {
            if x == skip_x {
                pole_xs.push(x);
                continue;
            }
            ents.push(make(data, &spec.inserter, x, 6, ins_dir)?.role("wag_ins"));
            let mut ch = make(data, &spec.chest, x, 7, N)?.role("buffer");
            ch.bar = Some(spec.bar);
            ents.push(ch);
            ents.push(make(data, &spec.inserter, x, 8, ins_dir)?.role("belt_ins"));
        }
        if !small_pole {
            pole_xs.push(wx0 - 1);
        }
    }
    pole_xs.push(wagon_xs.last().unwrap() + 6);
    if small_pole {
        for i in 0..(n_wag - 1) as usize {
            pole_xs.push(wagon_xs[i] + 6);
        }
    }
    pole_xs.sort();
    pole_xs.dedup();
    for px in &pole_xs {
        ents.push(make(data, &spec.pole, *px, 7, N)?.role("power"));
    }
    let rate = data.belts.get(&spec.belt).map(|b| b.items_per_s).unwrap_or(30.0);
    let port = |kind: &str, d: i64| Port { kind: kind.into(), items: vec![spec.item.clone()], x: 7, y: 9, d, rate, name: if kind == "in" { "in".into() } else { "out".into() }, split: Default::default(), external: true };
    let mut ports = Vec::new();
    let chain = |pts: &[(i64, i64, i64)], ents: &mut Vec<Entity>| -> Result<()> {
        for (x, y, d) in pts {
            ents.push(make(data, &spec.belt, *x, *y, *d)?.role("belt"));
        }
        Ok(())
    };
    if n_wag == 1 {
        let wx0 = wagon_xs[0];
        if spec.mode == "unload" {
            let pts: Vec<_> = ((7..=wx0 + 5).rev()).map(|x| (x, 9, W)).collect();
            chain(&pts, &mut ents)?;
            ports.push(port("out", W));
        } else {
            let pts: Vec<_> = (7..wx0 + 6).map(|x| (x, 9, E)).collect();
            chain(&pts, &mut ents)?;
            ports.push(port("in", E));
        }
    } else {
        let (w0, w1) = (wagon_xs[0], wagon_xs[1]);
        if spec.mode == "unload" {
            let mut pts: Vec<_> = ((10..=w0 + 5).rev()).map(|x| (x, 9, W)).collect();
            pts.extend(((w1 - 1 + 1..=w1 + 5).rev()).map(|x| (x, 9, W)));
            pts.push((w1 - 1, 9, S));
            pts.extend(((10..=w1 - 1).rev()).map(|x| (x, 10, W)));
            // Inserters fill only the far lane. One belt behind the splitter joins the other from
            // the side, so that both lanes are filled, and both wagons feed each of them.
            pts.extend([(8, 9, S), (8, 10, W), (7, 10, N), (7, 9, W)]);
            chain(&pts, &mut ents)?;
            ents.push(make(data, &splitter, 9, 9, W)?.role("balance"));
            ports.push(port("out", W));
        } else {
            ents.push(make(data, &spec.belt, 7, 9, E)?.role("belt"));
            ents.push(make(data, &splitter, 8, 9, E)?.role("balance"));
            let mut pts: Vec<_> = (9..w0 + 6).map(|x| (x, 9, E)).collect();
            pts.extend((9..w1 - 1).map(|x| (x, 10, E)));
            pts.push((w1 - 1, 10, N));
            pts.extend((w1 - 1..w1 + 6).map(|x| (x, 9, E)));
            chain(&pts, &mut ents)?;
            ports.push(port("in", E));
        }
    }
    let rear_cx = 13 + 7 * n_wag;
    if spec.mode == "unload" {
        for lx in [6, rear_cx] {
            let mut ch = make(data, &spec.chest, lx, 2, N)?.role("fuel_chest");
            ch.bar = Some(2);
            ents.push(ch);
            ents.push(make(data, &spec.inserter, lx, 3, N)?.role("fuel_ins"));
        }
        let mut np: Vec<i64> = if n_wag == 2 { vec![8, 15, 22, rear_cx - 1] } else { vec![8, 15, rear_cx - 1] };
        np.sort();
        np.dedup();
        for px in np {
            ents.push(make(data, &spec.pole, px, 3, N)?.role(if px == 8 { "link" } else { "power" }));
        }
    } else {
        ents.push(make(data, &spec.pole, pole_xs[0], 3, N)?.role("link"));
    }
    let mut train_local = vec![json!({"name": LOCOMOTIVE, "cx": 6, "cy": 5, "d": W})];
    for i in 0..n_wag {
        train_local.push(json!({"name": CARGO_WAGON, "cx": 13 + 7 * i, "cy": 5, "d": E}));
    }
    train_local.push(json!({"name": LOCOMOTIVE, "cx": rear_cx, "cy": 5, "d": E}));
    let mut rail_exit = json!({"cx": width - 1, "cy": 5, "d": E});
    if spec.facing == E {
        height = 12;
        let r = rotate_station(ents, ports, train_local, rail_exit, width, height);
        ents = r.0;
        ports = r.1;
        train_local = r.2;
        rail_exit = r.3;
    }
    for e in &ents {
        if (e.name == STRAIGHT_RAIL || e.name == TRAIN_STOP) && (e.x.rem_euclid(2) != 0 || e.y.rem_euclid(2) != 0) {
            return Err(Error::Named("AssertionError".into(), format!("铁轨/车站未对齐偶数格: {:?}", e)));
        }
    }
    let _ = height;
    Ok(Layout {
        name: format!("train-{}-{}", spec.mode, spec.item),
        entities: ents,
        ports,
        warnings: vec![],
        info: crate::world::store::map_from(json!({"mode": spec.mode, "item": spec.item, "station": spec.station, "wagons": n_wag,
            "facing": spec.facing, "rail_exit": rail_exit, "train_local": train_local})),
    })
}

pub fn rolling_stock_entities(info: &crate::core::utils::Map, ox: i64, oy: i64) -> Vec<Entity> {
    let mut out = Vec::new();
    for c in info.get("train_local").map(crate::core::utils::lua_list).unwrap_or(&[]) {
        let (cx, cy, d) = (ox + c.i64_or("cx", 0), oy + c.i64_or("cy", 0), c.i64_or("d", 0));
        let (w, h) = if d == E || d == W { (6, 2) } else { (2, 6) };
        out.push(Entity::new(&c.string_or("name", ""), cx - w / 2, cy - h / 2, w, h, d).role("train"));
    }
    out
}

#[derive(Debug, Clone)]
pub struct FluidStationSpec {
    pub mode: String,
    pub fluid: String,
    pub station: String,
    pub wagons: i64,
    pub facing: i64,
    pub pole: String,
    pub inserter: String,
    pub chest: String,
}

impl FluidStationSpec {
    pub fn new(mode: &str, fluid: &str, station: &str) -> Self {
        FluidStationSpec { mode: mode.into(), fluid: fluid.into(), station: station.into(), wagons: 2, facing: W, pole: "small-electric-pole".into(), inserter: "fast-inserter".into(), chest: "steel-chest".into() }
    }
}

pub fn build_fluid_station(spec: &FluidStationSpec, data: &GameData) -> Result<Layout> {
    if !(1..=2).contains(&spec.wagons) || (spec.facing != 4 && spec.facing != 12) {
        return Err(Error::Value("FluidStationSpec 参数非法".into()));
    }
    let n_wag = spec.wagons;
    let n_rails = if n_wag == 1 { 13 } else { 16 };
    let width = n_rails * 2;
    let height = 12;
    let frole = fluid_role(&spec.fluid);
    let mut ents = Vec::new();
    for k in 0..n_rails {
        ents.push(rail_entity(STRAIGHT_RAIL, 2 * k + 1, 5, E, "rail"));
    }
    let mut stop = Entity::new(TRAIN_STOP, 2, 2, 2, 2, W).role("station");
    stop.station = Some(spec.station.clone());
    stop.trains_limit = Some(1);
    ents.push(stop);
    let pump_dir = if spec.mode == "load" { N } else { S };
    let wagon_xs: Vec<i64> = (0..n_wag).map(|i| 10 + 7 * i).collect();
    for &wx0 in &wagon_xs {
        for off in [1, 4] {
            ents.push(make(data, PUMP, wx0 + off, 6, pump_dir)?.role(&frole));
            ents.push(make(data, STORAGE_TANK, wx0 + off, 8, N)?.role(&frole));
        }
        ents.push(make(data, &spec.pole, wx0 + 2, 7, N)?.role("power"));
    }
    for x in 7..=wagon_xs.last().unwrap() + 6 {
        ents.push(make(data, PIPE, x, 11, N)?.role(&frole));
    }
    let rate_cap = 2400.0 * n_wag as f64;
    let mut ports = vec![if spec.mode == "unload" {
        Port { kind: "out".into(), name: "out".into(), items: vec![spec.fluid.clone()], x: 7, y: 11, d: W, rate: rate_cap, split: Default::default(), external: true }
    } else {
        Port { kind: "in".into(), name: "in".into(), items: vec![spec.fluid.clone()], x: 7, y: 11, d: E, rate: rate_cap, split: Default::default(), external: true }
    }];
    let rear_cx = 13 + 7 * n_wag;
    if spec.mode == "unload" {
        for lx in [6, rear_cx] {
            let mut ch = make(data, &spec.chest, lx, 2, N)?.role("fuel_chest");
            ch.bar = Some(2);
            ents.push(ch);
            ents.push(make(data, &spec.inserter, lx, 3, N)?.role("fuel_ins"));
        }
        let mut np: Vec<i64> = if n_wag == 2 { vec![7, 13, 19, rear_cx - 1] } else { vec![7, 13, rear_cx - 1] };
        np.sort();
        np.dedup();
        for px in np {
            ents.push(make(data, &spec.pole, px, 3, N)?.role(if px == 7 { "link" } else { "power" }));
        }
    } else {
        ents.push(make(data, &spec.pole, wagon_xs[0] + 2, 3, N)?.role("link"));
    }
    let mut train_local = vec![json!({"name": LOCOMOTIVE, "cx": 6, "cy": 5, "d": W})];
    for i in 0..n_wag {
        train_local.push(json!({"name": FLUID_WAGON, "cx": 13 + 7 * i, "cy": 5, "d": E}));
    }
    train_local.push(json!({"name": LOCOMOTIVE, "cx": rear_cx, "cy": 5, "d": E}));
    let mut rail_exit = json!({"cx": width - 1, "cy": 5, "d": E});
    if spec.facing == E {
        let r = rotate_station(ents, ports, train_local, rail_exit, width, height);
        ents = r.0;
        ports = r.1;
        train_local = r.2;
        rail_exit = r.3;
    }
    Ok(Layout {
        name: format!("fluid-train-{}-{}", spec.mode, spec.fluid),
        entities: ents,
        ports,
        warnings: vec![],
        info: crate::world::store::map_from(json!({"mode": spec.mode, "fluid": spec.fluid, "item": spec.fluid, "is_fluid": true,
            "station": spec.station, "wagons": n_wag, "facing": spec.facing, "rail_exit": rail_exit, "train_local": train_local})),
    })
}

pub fn _unused(_: Value) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_wagons_unload_onto_both_lanes() {
        let data = crate::rules::gamedata::bundled_space_age();
        for facing in [W, E] {
            let mut spec = StationSpec::new("unload", "scrap", "drop");
            spec.facing = facing;
            let lay = build_train_station(&spec, &data).unwrap();
            assert!(lay.collisions().is_empty());
            let belts: std::collections::HashMap<_, _> = lay.entities.iter().filter(|e| e.role == "belt").map(|e| (e.tile(), e.d)).collect();
            let step = |(x, y): (i64, i64), d: i64| match d { N => (x, y - 1), E => (x + 1, y), S => (x, y + 1), _ => (x - 1, y) };
            let splitter = lay.entities.iter().find(|e| e.role == "balance").unwrap();
            // Follows a lane until the belts end; -1 is the lane left of the belt's direction.
            let follow = |mut at: (i64, i64), mut lane: i64| {
                while let Some(&nd) = belts.get(&step(at, belts[&at])) {
                    let d = belts[&at];
                    let next = step(at, d);
                    // Belts and the splitter alike keep the next belt straight.
                    let behind = belts.iter().map(|(&t, &td)| (t, td)).chain(splitter.tiles().map(|t| (t, splitter.d)));
                    if nd != d && behind.into_iter().any(|(t, td)| td == nd && step(t, td) == next) {
                        lane = if (nd + 12) % 16 == d { 1 } else { -1 };
                    }
                    at = next;
                }
                (step(at, belts[&at]), lane)
            };
            let inputs: std::collections::HashSet<_> = lay.entities.iter().filter(|e| e.role == "belt_ins").map(|arm| {
                // An inserter points at the chest it takes from and drops on the far lane.
                let into = (arm.d + 8) % 16;
                let at = step(arm.tile(), into);
                follow(at, if (belts[&at] + 12) % 16 == into { -1 } else { 1 })
            }).collect();
            // Each wagon has its own input of the splitter, and both use the same lane there.
            assert_eq!(inputs.iter().map(|i| i.0).collect::<std::collections::HashSet<_>>(), splitter.tiles().collect(), "facing {facing}");
            let lane = inputs.iter().next().unwrap().1;
            assert!(inputs.iter().all(|i| i.1 == lane));
            let port = step((lay.ports[0].x, lay.ports[0].y), lay.ports[0].d);
            let ends: std::collections::HashSet<_> = splitter.tiles().map(|t| follow(step(t, splitter.d), lane)).collect();
            assert_eq!(ends, [(port, -1), (port, 1)].into(), "facing {facing}");
        }
    }
}
