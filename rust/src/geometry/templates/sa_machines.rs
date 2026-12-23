//! Space Age 特种产线模板 + Aquilo 防冻热管叠加器 + 补电网。
//! SA 流体网络校验见 fluids.rs（check_sa_fluids）。

use super::base::*;
use super::fluids::{fluid_role, PIPE, PTG, PTG_REACH};
use crate::core::utils::{py_round, py_round0, Error, Json, Result};
use crate::rules::gamedata::{GameData, BEACON};
use indexmap::{IndexMap, IndexSet};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

pub const FOUNDRY: &str = "foundry";
pub const EMP: &str = "electromagnetic-plant";
pub const BIOCHAMBER: &str = "biochamber";
pub const CRYO: &str = "cryogenic-plant";
pub const HEAT_PIPE: &str = "heat-pipe";
pub const HEATING_TOWER: &str = "heating-tower";

pub fn sa_err(msg: String) -> Error {
    Error::Named("SAMachineError".into(), msg)
}

pub fn heating_kw_table(name: &str) -> f64 {
    match name {
        "transport-belt" | "fast-transport-belt" | "express-transport-belt" | "turbo-transport-belt" => 10.0,
        "underground-belt" | "fast-underground-belt" | "express-underground-belt" => 50.0,
        "turbo-underground-belt" => 200.0,
        "splitter" | "fast-splitter" | "express-splitter" | "turbo-splitter" => 40.0,
        "inserter" | "fast-inserter" | "long-handed-inserter" | "burner-inserter" => 30.0,
        "bulk-inserter" | "stack-inserter" => 50.0,
        "pipe" => 1.0,
        "pipe-to-ground" => 150.0,
        "pump" => 30.0,
        "storage-tank" => 100.0,
        "assembling-machine-1" | "assembling-machine-2" | "assembling-machine-3" | "chemical-plant" | "oil-refinery" | "centrifuge" => 100.0,
        "foundry" => 300.0,
        "electromagnetic-plant" | "biochamber" | "cryogenic-plant" | "recycler" | "agricultural-tower" | "electric-mining-drill" => 100.0,
        "big-mining-drill" => 200.0,
        // `offshore-pump` itself does not freeze on Aquilo, but keeping it in the table
        // anchors heat-pipes to the shoreline pump head so its outlet pipe / pipe-to-ground stays thawed.
        "offshore-pump" | "pumpjack" | "steam-engine" | "steam-turbine" => 50.0,
        "radar" | "roboport" | "rocket-silo" => 300.0,
        "beacon" => 400.0,
        "gun-turret" | "laser-turret" | "rocket-turret" | "railgun-turret" => 50.0,
        "artillery-turret" => 200.0,
        _ => 0.0,
    }
}

pub(super) type Amt = (String, f64);

pub(super) fn recipe_io(recipe: &str, data: &GameData) -> Result<(Vec<Amt>, Vec<Amt>, Vec<Amt>, Vec<Amt>, f64)> {
    let r = data.recipes.get(recipe).ok_or_else(|| sa_err(format!("没有配方 {}", recipe)))?;
    let f = |v: &[crate::rules::gamedata::Amount], k: &str| -> Vec<Amt> { v.iter().filter(|a| a.kind == k).map(|a| (a.name.clone(), a.amount)).collect() };
    Ok((f(&r.ingredients, "item"), f(&r.ingredients, "fluid"), f(&r.products, "item"), f(&r.products, "fluid"), r.time))
}

fn check_machine_recipe(machine: &str, recipe: &str, data: &GameData) -> Result<()> {
    let (Some(r), Some(m)) = (data.recipes.get(recipe), data.machine_of(machine)) else { return Ok(()) };
    if r.categories.is_empty() || m.categories.is_empty() {
        return Ok(());
    }
    if !r.categories.iter().any(|c| m.categories.contains(c)) {
        let mut mc = m.categories.clone();
        mc.sort();
        let fl = |v: &[String]| format!("[{}]", v.iter().map(|s| format!("'{}'", s)).collect::<Vec<_>>().join(", "));
        return Err(sa_err(format!("{} 不支持配方 {}（配方类别 {}，机器类别 {}）", machine, recipe, fl(&r.categories), fl(&mc))));
    }
    Ok(())
}

fn port(kind: &str, name: &str, item: &str, x: i64, y: i64, d: i64, rate: f64, external: bool) -> Port {
    Port { kind: kind.into(), items: vec![item.into()], x, y, d, rate, name: name.into(), split: Default::default(), external }
}

fn place_two_lane_entry(lay: &mut Layout, data: &GameData, belt: &str, solids: &[Amt], xm: i64, yt: i64, craft_s: f64, prefix: &str) -> Result<()> {
    if solids.is_empty() {
        return Ok(());
    }
    if solids.len() == 1 {
        let t: Vec<Tile> = (0..yt).map(|y| (xm, y)).collect();
        lay.belt_line(data, belt, &t, S, "in")?;
        lay.ports.push(port("in", prefix, &solids[0].0, xm, 0, S, craft_s * solids[0].1, false));
    } else {
        lay.place(data, belt, xm - 1, 0, S, "in")?;
        lay.place(data, belt, xm - 1, 1, E, "in")?;
        lay.place(data, belt, xm + 1, 0, S, "in")?;
        lay.place(data, belt, xm + 1, 1, W, "in")?;
        let t: Vec<Tile> = (1..yt).map(|y| (xm, y)).collect();
        lay.belt_line(data, belt, &t, S, "in")?;
        for ((item, amt), px, sfx) in [(&solids[0], xm - 1, "a"), (&solids[1], xm + 1, "b")].iter().map(|(a, p, s)| ((a.0.clone(), a.1), *p, *s)) {
            lay.ports.push(port("in", &format!("{}_{}", prefix, sfx), &item, px, 0, S, craft_s * amt, false));
        }
    }
    Ok(())
}

fn place_north_out_belt(lay: &mut Layout, data: &GameData, belt: &str, ug: &str, out_x_end: i64, y: i64, aq_gate: bool) -> Result<()> {
    if aq_gate && out_x_end >= 3 {
        if out_x_end >= 4 {
            let t: Vec<Tile> = ((4..=out_x_end).rev()).map(|x| (x, y)).collect();
            lay.belt_line(data, belt, &t, W, "out")?;
        }
        lay.place_with(data, ug, 3, y, W, "out", |e| e.ug = Some("input".into()))?;
        lay.place_with(data, ug, 1, y, W, "out", |e| e.ug = Some("output".into()))?;
    } else {
        let t: Vec<Tile> = ((1..=out_x_end).rev()).map(|x| (x, y)).collect();
        lay.belt_line(data, belt, &t, W, "out")?;
    }
    let t: Vec<Tile> = ((0..=y).rev()).map(|yy| (0, yy)).collect();
    lay.belt_line(data, belt, &t, N, "out")
}

fn route_south_headers(
    lay: &mut Layout,
    data: &GameData,
    order: &[String],
    conns: &IndexMap<String, Vec<Tile>>,
    h0: i64,
    x_end: i64,
    rates: &IndexMap<String, f64>,
    out_fluids: &HashSet<String>,
    aquilo_heat: bool,
) -> Result<i64> {
    if order.is_empty() {
        return Ok(h0);
    }
    let mut step = 2;
    if aquilo_heat && order.len() >= 2 {
        let min_drop = order.iter().flat_map(|f| conns[f].iter().map(|t| t.1)).min().unwrap_or(h0 - 1);
        if (h0 + 3 * (order.len() as i64 - 1) - 1) - min_drop <= PTG_REACH {
            step = 3;
        }
    }
    let row: IndexMap<&String, i64> = order.iter().enumerate().map(|(i, f)| (f, h0 + step * i as i64)).collect();
    for f in order {
        let h = row[f];
        let role = fluid_role(f);
        for (x, yd) in &conns[f] {
            if *yd == h - 1 {
                lay.place(data, PIPE, *x, *yd, N, &role)?;
            } else {
                if (h - 1) - yd > PTG_REACH {
                    return Err(sa_err(format!("{} 管口 ({},{}) 到总管 y={} 距离超过地下管道 {} 格", f, x, yd, h, PTG_REACH)));
                }
                lay.place(data, PTG, *x, *yd, N, &role)?;
                lay.place(data, PTG, *x, h - 1, S, &role)?;
            }
        }
    }
    let y_bot = h0 + step * (order.len() as i64 - 1) + 1;
    let max_x = order.iter().flat_map(|f| conns[f].iter().map(|t| t.0)).max().unwrap_or(x_end);
    let xs0 = x_end.max(max_x);
    let col: IndexMap<&String, i64> = order.iter().enumerate().map(|(i, f)| (f, xs0 + 2 * (order.len() as i64 - 1 - i as i64))).collect();
    for f in order {
        let xs: Vec<i64> = conns[f].iter().map(|t| t.0).collect();
        if xs.is_empty() {
            continue;
        }
        let role = fluid_role(f);
        for x in *xs.iter().min().unwrap()..=col[f] {
            lay.place(data, PIPE, x, row[f], N, &role)?;
        }
        for y in (row[f] + 1)..=y_bot {
            lay.place(data, PIPE, col[f], y, N, &role)?;
        }
        let is_out = out_fluids.contains(f);
        lay.ports.push(port(if is_out { "out" } else { "in" }, f, f, col[f], y_bot, if is_out { S } else { N }, *rates.get(f).unwrap_or(&0.0), true));
    }
    Ok(y_bot)
}

fn dist(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// 自动补齐未供电实体和断开的电网分量（零碰撞，保证 check_power(lay, data).ok）。
pub fn ensure_connected_power(lay: &mut Layout, data: &GameData, pole: &str) -> Result<()> {
    let ps = data.poles.get(pole).ok_or_else(|| Error::Key(pole.into()))?;
    let (pw, ph) = ps.size;
    let (sd, wire) = (ps.supply_distance, ps.wire_distance);
    let approaches: HashSet<_> = lay.ports.iter().map(Port::outside).collect();
    let keep_north = lay.ports.iter().any(|p| !p.external && p.y == 0);
    let can_put = |px: i64, py: i64, occ: &HashMap<Tile, usize>| {
        if keep_north && py < 0 {
            return false;
        }
        (0..pw).all(|dx| (0..ph).all(|dy| {
            let tile = (px + dx, py + dy);
            !occ.contains_key(&tile) && !approaches.contains(&tile)
        }))
    };
    let covers_box = |px: i64, py: i64, e: &Entity| {
        let (cx, cy) = (px as f64 + pw as f64 / 2.0, py as f64 + ph as f64 / 2.0);
        (e.x as f64).max(cx - sd) < ((e.x + e.w) as f64).min(cx + sd) && (e.y as f64).max(cy - sd) < ((e.y + e.h) as f64).min(cy + sd)
    };
    for _ in 0..120 {
        let rep = check_power(lay, data, &[]);
        if rep.unpowered.is_empty() {
            break;
        }
        let occ = lay.occupancy();
        let un: HashSet<Tile> = rep.unpowered.iter().copied().collect();
        let targets: Vec<Entity> = lay.entities.iter().filter(|e| un.contains(&e.tile()) && data.is_electric(&e.name)).cloned().collect();
        let Some(t0) = targets.first().cloned() else { break };
        let existing: Vec<(f64, f64)> = lay.entities.iter().filter(|e| data.poles.contains_key(&e.name)).map(|e| e.center()).collect();
        let mut best: Option<(i64, i64, f64, i64, i64)> = None;
        let r = sd.ceil() as i64 + 2;
        for dy in -r..=(t0.h + r) {
            for dx in -r..=(t0.w + r) {
                let (px, py) = (t0.x + dx, t0.y + dy);
                if !can_put(px, py, &occ) || !covers_box(px, py, &t0) {
                    continue;
                }
                let cov = targets.iter().filter(|u| covers_box(px, py, u)).count() as i64;
                let pc = (px as f64 + pw as f64 / 2.0, py as f64 + ph as f64 / 2.0);
                let dn = existing.iter().map(|q| dist(pc, *q)).fold(f64::INFINITY, f64::min);
                let dn = if dn.is_infinite() { 0.0 } else { dn };
                let in_wire = if existing.is_empty() || dn <= wire - 0.1 { 0 } else { 1 };
                let sc = (in_wire, -cov, py_round(dn, 3), py, px);
                if best.map(|b| sc.partial_cmp(&b) == Some(std::cmp::Ordering::Less)).unwrap_or(true) {
                    best = Some(sc);
                }
            }
        }
        let Some((_, _, _, py, px)) = best else { break };
        lay.place(data, pole, px, py, N, "power")?;
    }
    for _ in 0..80 {
        if check_power(lay, data, &[]).components <= 1 {
            break;
        }
        let poles: Vec<Entity> = lay.entities.iter().filter(|e| data.poles.contains_key(&e.name)).cloned().collect();
        let mut parent: Vec<usize> = (0..poles.len()).collect();
        fn find(p: &mut [usize], mut i: usize) -> usize {
            while p[i] != i {
                p[i] = p[p[i]];
                i = p[i];
            }
            i
        }
        let wr = |n: &str| data.poles.get(n).map(|p| p.wire_distance).unwrap_or(7.5);
        for i in 0..poles.len() {
            let ci = poles[i].center();
            for j in i + 1..poles.len() {
                let cj = poles[j].center();
                let r = wr(&poles[i].name).min(wr(&poles[j].name));
                if (ci.0 - cj.0).powi(2) + (ci.1 - cj.1).powi(2) <= r * r + 1e-9 {
                    let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                    parent[a] = b;
                }
            }
        }
        let mut groups: IndexMap<usize, Vec<usize>> = IndexMap::new();
        for i in 0..poles.len() {
            let r = find(&mut parent, i);
            groups.entry(r).or_default().push(i);
        }
        if groups.len() <= 1 {
            break;
        }
        let gl: Vec<Vec<usize>> = groups.into_values().collect();
        let mut pr: Option<(usize, usize, f64)> = None;
        for gi in 0..gl.len() {
            for gj in gi + 1..gl.len() {
                for &i in &gl[gi] {
                    for &j in &gl[gj] {
                        let d = dist(poles[i].center(), poles[j].center());
                        if pr.map(|p| d < p.2).unwrap_or(true) {
                            pr = Some((i, j, d));
                        }
                    }
                }
            }
        }
        let (ai, bi, dd) = pr.unwrap();
        let (ca, cb) = (poles[ai].center(), poles[bi].center());
        let rmax = wire.min(wr(&poles[ai].name));
        let step_r = rmax - 0.6;
        let frac = 0.5f64.min(step_r / dd.max(1e-6));
        let tx = py_round0(ca.0 + (cb.0 - ca.0) * frac - pw as f64 / 2.0);
        let ty = py_round0(ca.1 + (cb.1 - ca.1) * frac - ph as f64 / 2.0);
        let occ = lay.occupancy();
        let mut placed = false;
        'rad: for rad in 0..6 {
            let mut cands: Vec<(f64, i64, i64)> = Vec::new();
            for dx in -rad..=rad {
                for dy in -rad..=rad {
                    cands.push((dist(((tx + dx) as f64 + pw as f64 / 2.0, (ty + dy) as f64 + ph as f64 / 2.0), cb), tx + dx, ty + dy));
                }
            }
            cands.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            for (_, px, py) in cands {
                if !can_put(px, py, &occ) {
                    continue;
                }
                let pc = (px as f64 + pw as f64 / 2.0, py as f64 + ph as f64 / 2.0);
                if dist(pc, ca) <= rmax - 1e-6 {
                    lay.place(data, pole, px, py, N, "power")?;
                    placed = true;
                    break 'rad;
                }
            }
        }
        if !placed {
            break;
        }
    }
    Ok(())
}

pub fn entity_heating_kw(name: &str, data: &GameData) -> f64 {
    if let Some(m) = data.machine_of(name) {
        if m.heating_energy_w > 0.0 {
            return m.heating_energy_w / 1000.0;
        }
    }
    if let Some(i) = data.inserter_of(name) {
        if i.heating_energy_w > 0.0 {
            return i.heating_energy_w / 1000.0;
        }
    }
    if let Some(t) = data.sa_turrets.get(name) {
        if t.heating_energy_w > 0.0 {
            return t.heating_energy_w / 1000.0;
        }
    }
    heating_kw_table(name)
}

/// Aquilo 防冻叠加器：在空位铺一张连通的 heat-pipe 网络，每台会结冰的建筑至少有一格热管覆盖。
pub fn add_heat_pipes(layout: &Layout, data: &GameData) -> Result<Layout> {
    add_heat_pipes_ex(layout, data, false)
}

pub fn add_heat_pipes_ex(layout: &Layout, data: &GameData, attach_tower: bool) -> Result<Layout> {
    let mut out = layout.clone();
    if out.entities.is_empty() {
        return Ok(out);
    }
    let mut port_keep: HashSet<Tile> = HashSet::new();
    for p in &out.ports {
        let o = p.outside();
        port_keep.insert(o);
        if p.external {
            let sd = if p.kind == "out" { p.d } else { opposite(p.d) };
            port_keep.insert(add1(o, sd));
        }
    }
    let mut occ: HashSet<Tile> = out.occupancy().keys().copied().collect();
    occ.extend(port_keep.iter().copied());
    let (x0, y0, x1, y1) = out.bbox();
    let north = out.ports.iter().any(|p| !p.external && p.y == 0);
    let (bx0, by0, bx1, by1) = (x0 - 3, if north { 0 } else { y0 - 3 }, x1 + 3, y1 + 3);
    let inb = |t: Tile| bx0 <= t.0 && t.0 < bx1 && by0 <= t.1 && t.1 < by1;
    let flood = |seeds: Vec<Tile>, occ: &HashSet<Tile>, set: &mut HashSet<Tile>| {
        let mut q: VecDeque<Tile> = VecDeque::new();
        for s in seeds {
            if !occ.contains(&s) && set.insert(s) {
                q.push_back(s);
            }
        }
        while let Some(c) = q.pop_front() {
            for d in DIRS4 {
                let nb = add1(c, d);
                if inb(nb) && !occ.contains(&nb) && set.insert(nb) {
                    q.push_back(nb);
                }
            }
        }
    };
    let mut ext: HashSet<Tile> = HashSet::new();
    let mut seeds = Vec::new();
    let seed_ys: Vec<i64> = if north { vec![by1 - 1] } else { vec![by0, by1 - 1] };
    for x in bx0..bx1 {
        for &y in &seed_ys {
            seeds.push((x, y));
        }
    }
    for y in by0..by1 {
        for x in [bx0, bx1 - 1] {
            seeds.push((x, y));
        }
    }
    flood(seeds, &occ, &mut ext);
    // Factorio 2.0/2.1 `heating-tower` (3x3) only conducts heat at its 4 edge-center ports
    // (`(cx, cy±1)`, `(cx±1, cy)`), NOT its 4 corner tiles `(cx±1, cy±1)`. Excluding corners
    // from `existing` guarantees heat-pipes only attach to real conducting ports.
    let existing: HashSet<Tile> = out.entities.iter().flat_map(|e| {
        if e.name == HEATING_TOWER && e.w == 3 && e.h == 3 {
            let (cx, cy) = (e.x + 1, e.y + 1);
            vec![(cx, cy), (cx, cy - 1), (cx + 1, cy), (cx, cy + 1), (cx - 1, cy)]
        } else if e.name == HEAT_PIPE || e.name == HEATING_TOWER || e.name == "nuclear-reactor" {
            e.tiles().collect::<Vec<_>>()
        } else {
            vec![]
        }
    }).collect();
    let mut reach = ext.clone();
    let mut hseeds = Vec::new();
    for ht in &existing {
        for d in DIRS4 {
            let nb = add1(*ht, d);
            if inb(nb) {
                hseeds.push(nb);
            }
        }
    }
    flood(hseeds, &occ, &mut reach);
    let halo = |e: &Entity| -> HashSet<Tile> { e.tiles().flat_map(|(tx, ty)| (-1..=1).flat_map(move |dx| (-1..=1).map(move |dy| (tx + dx, ty + dy)))).collect() };
    let mut freezing: Vec<HashSet<Tile>> = Vec::new();
    let mut total_kw = 0.0;
    for e in &out.entities {
        let h = entity_heating_kw(&e.name, data);
        if h > 0.0 {
            total_kw += h;
            let adj = halo(e);
            if adj.is_disjoint(&existing) {
                freezing.push(adj);
            }
        }
    }
    let mut placed: HashSet<Tile> = existing.clone();
    let mut new_pipes: BTreeSet<Tile> = BTreeSet::new();
    let mut uncovered = freezing;
    while !uncovered.is_empty() {
        let mut cov: HashMap<Tile, i64> = HashMap::new();
        for adj in &uncovered {
            for t in adj {
                if !occ.contains(t) && !placed.contains(t) && inb(*t) {
                    *cov.entry(*t).or_insert(0) += 1;
                }
            }
        }
        if cov.is_empty() {
            break;
        }
        let key = |t: &Tile| {
            (
                reach.contains(t) as i64,
                (t.1 >= y0) as i64,
                cov[t],
                (x0 <= t.0 && t.0 < x1 && y0 <= t.1 && t.1 < y1) as i64,
                DIRS4.iter().any(|d| placed.contains(&add1(*t, *d))) as i64,
                -t.1,
                -t.0,
            )
        };
        let best = *cov.keys().max_by_key(|t| key(t)).unwrap();
        placed.insert(best);
        new_pipes.insert(best);
        uncovered.retain(|adj| !adj.contains(&best));
    }
    let components = |placed: &HashSet<Tile>| -> Vec<HashSet<Tile>> {
        let mut rem: BTreeSet<Tile> = placed.iter().copied().collect();
        let mut comps = Vec::new();
        while let Some(&s) = rem.iter().next() {
            rem.remove(&s);
            let mut c: HashSet<Tile> = [s].into_iter().collect();
            let mut q = VecDeque::from([s]);
            while let Some(cur) = q.pop_front() {
                for d in DIRS4 {
                    let nb = add1(cur, d);
                    if rem.remove(&nb) {
                        c.insert(nb);
                        q.push_back(nb);
                    }
                }
            }
            comps.push(c);
        }
        comps
    };
    let sy0 = if north { 0 } else { y0 };
    let mut boxes = vec![(x0 - 1, sy0, x1 + 1, y1 + 1), (x0 - 2, sy0, x1 + 2, y1 + 2), (bx0, by0, bx1, by1)];
    if north {
        boxes.push((bx0, y0 - 3, bx1, by1));
    }
    loop {
        let mut comps = components(&placed);
        if comps.len() <= 1 {
            break;
        }
        // 稳定降序：相等键保持原序
        comps.sort_by(|a, b| {
            let ka = (!a.is_disjoint(&reach) as i64, a.len());
            let kb = (!b.is_disjoint(&reach) as i64, b.len());
            kb.cmp(&ka)
        });
        let mut bridged = false;
        'outer: for (sx0, sy0b, sx1, sy1) in &boxes {
            for (ci, main) in comps.iter().enumerate() {
                let targets: HashSet<Tile> = comps.iter().enumerate().filter(|(j, _)| *j != ci).flat_map(|(_, c)| c.iter().copied()).collect();
                let mut prev: HashMap<Tile, Option<Tile>> = HashMap::new();
                let mut q = VecDeque::new();
                let mut mv: Vec<&Tile> = main.iter().collect();
                mv.sort();
                for t in mv {
                    prev.insert(*t, None);
                    q.push_back(*t);
                }
                let mut hit = None;
                while let Some(cur) = q.pop_front() {
                    if hit.is_some() {
                        break;
                    }
                    for d in DIRS4 {
                        let nb = add1(cur, d);
                        if prev.contains_key(&nb) || !(*sx0 <= nb.0 && nb.0 < *sx1 && *sy0b <= nb.1 && nb.1 < *sy1) {
                            continue;
                        }
                        if targets.contains(&nb) {
                            prev.insert(nb, Some(cur));
                            hit = Some(nb);
                            break;
                        }
                        if !occ.contains(&nb) {
                            prev.insert(nb, Some(cur));
                            q.push_back(nb);
                        }
                    }
                }
                if let Some(h) = hit {
                    let mut cur = prev[&h];
                    while let Some(c) = cur {
                        if main.contains(&c) {
                            break;
                        }
                        placed.insert(c);
                        new_pipes.insert(c);
                        cur = prev[&c];
                    }
                    bridged = true;
                    break 'outer;
                }
            }
        }
        if !bridged {
            break;
        }
    }
    for t in &new_pipes {
        out.place(data, HEAT_PIPE, t.0, t.1, N, "heat")?;
    }
    if attach_tower && !placed.is_empty() {
        let mut occ_all: HashSet<Tile> = out.occupancy().keys().copied().collect();
        occ_all.extend(port_keep.iter().copied());
        let mut anchors: Vec<Tile> = placed.iter().copied().collect();
        anchors.sort_by_key(|t| (-t.1, -t.0));
        'tw: for a in anchors {
            for (ox, oy) in [(1, -1), (1, 0), (1, -2), (-3, -1), (-3, 0), (-1, 1), (0, 1), (-2, 1), (-1, -3), (0, -3)] {
                let (tx, ty) = (a.0 + ox, a.1 + oy);
                if north && ty < 0 {
                    continue;
                }
                let tt: Vec<Tile> = (0..3).flat_map(|dx| (0..3).map(move |dy| (tx + dx, ty + dy))).collect();
                if !tt.iter().any(|t| occ_all.contains(t)) && tt.iter().any(|t| DIRS4.iter().any(|d| placed.contains(&add1(*t, *d)))) {
                    out.place(data, HEATING_TOWER, tx, ty, N, "heat")?;
                    placed.extend(tt);
                    break 'tw;
                }
            }
        }
    }
    let nc = components(&placed).len();
    out.info.insert("heat_pipes".into(), json!(new_pipes.len()));
    out.info.insert("heating_kw".into(), json!(py_round(total_kw, 1)));
    out.info.insert("unheated".into(), json!(uncovered.len()));
    out.info.insert("heat_components".into(), json!(nc));
    Ok(out)
}

/// 通用产线规格（铸造厂 / 电磁厂 / 生物室 / 低温厂 共用字段）。
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct SaSpec {
    pub recipe: String,
    pub machines: i64,
    pub rate: f64,
    pub target: Option<String>,
    pub belt: String,
    pub inserter: String,
    pub long_inserter: String,
    pub pole: String,
    pub inserter_stack: i64,
    pub modules: Vec<String>,
    pub beacons: bool,
    pub beacon_modules: Vec<String>,
    pub egg_burner: bool,
    pub aquilo_heat: bool,
    #[serde(default)]
    pub loop_return: bool,
    #[serde(default)]
    pub no_seed_return: bool,
}

impl SaSpec {
    pub fn new(recipe: &str) -> Self {
        SaSpec {
            recipe: recipe.into(),
            machines: 1,
            rate: 1.0,
            target: None,
            belt: "fast-transport-belt".into(),
            inserter: "fast-inserter".into(),
            long_inserter: "long-handed-inserter".into(),
            pole: "medium-electric-pole".into(),
            inserter_stack: 1,
            modules: vec![],
            beacons: false,
            beacon_modules: vec![],
            egg_burner: false,
            aquilo_heat: false,
            loop_return: false,
            no_seed_return: false,
        }
    }
    pub fn validate(&self) -> Result<()> {
        if !(1..=32).contains(&self.machines) || !(self.rate > 0.0) {
            return Err(Error::Value(format!("规格非法：machines={} rate={}", self.machines, self.rate)));
        }
        Ok(())
    }
    fn effect(&self, data: &GameData, machine: &str) -> Result<crate::rules::gamedata::Effect> {
        let b = self.beacons && !self.beacon_modules.is_empty();
        data.effect(&self.modules, Some(machine), Some(&self.recipe), if b { &self.beacon_modules } else { &[] }, None, if b { 1 } else { 0 })
    }
}

fn mods(spec: &SaSpec) -> Option<Vec<String>> {
    if spec.modules.is_empty() {
        None
    } else {
        Some(spec.modules.clone())
    }
}

fn row(x0: i64, x1_excl: i64, y: i64) -> Vec<Tile> {
    (x0..x1_excl).map(|x| (x, y)).collect()
}
fn row_rev(from: i64, to_incl: i64, y: i64) -> Vec<Tile> {
    ((to_incl..=from).rev()).map(|x| (x, y)).collect()
}
fn col(x: i64, y0: i64, y1_excl: i64) -> Vec<Tile> {
    (y0..y1_excl).map(|y| (x, y)).collect()
}

fn info_set(lay: &mut Layout, v: Json) {
    if let serde_json::Value::Object(m) = v {
        for (k, val) in m {
            lay.info.insert(k, val);
        }
    }
}

fn fluid_conns(fl_in: &[Amt], fl_out: &[Amt], craft_s: f64, out_mult: f64) -> (IndexMap<String, Vec<Tile>>, IndexMap<String, f64>) {
    let mut conns: IndexMap<String, Vec<Tile>> = fl_in.iter().map(|(f, _)| (f.clone(), vec![])).collect();
    for (f, _) in fl_out {
        conns.entry(f.clone()).or_default();
    }
    let mut rates: IndexMap<String, f64> = fl_in.iter().map(|(f, a)| (f.clone(), craft_s * a)).collect();
    for (f, a) in fl_out {
        rates.insert(f.clone(), craft_s * a * out_mult);
    }
    (conns, rates)
}

fn top_header(lay: &mut Layout, data: &GameData, name: &str, xs: &[i64], col_top: i64, y_bot: i64, rate: f64) -> Result<()> {
    let r = fluid_role(name);
    for x in *xs.iter().min().unwrap()..=col_top {
        if !lay.occupied((x, 1)) {
            lay.place(data, PIPE, x, 1, N, &r)?;
        }
    }
    for y in 2..=y_bot {
        lay.place(data, PIPE, col_top, y, N, &r)?;
    }
    lay.ports.push(port("out", name, name, col_top, y_bot, S, rate, true));
    Ok(())
}

/// 5×5 铸造厂产线。
/// Whether a row of `n` casting foundries must load both sides of its output belt.
/// Inserters only fill the far side, which carries half of what the belt can.
fn loads_both_sides(n: i64, rate: f64, belt: &str, data: &GameData) -> bool {
    n >= 2 && data.belts.get(belt).is_some_and(|b| rate > b.items_per_s / 2.0 + 1e-9)
}

/// Foundries the row needs so its output inserters and belt sides can carry `spec.rate`.
/// Smelting lava is left alone: its rate is that of the molten metal, not of the stone.
pub fn foundries_for_output(spec: &SaSpec, data: &GameData) -> Result<i64> {
    let (so_in, _, so_out, fl_out, _) = recipe_io(&spec.recipe, data)?;
    if so_out.is_empty() || spec.target.as_ref().is_some_and(|target| *target != so_out[0].0) {
        return Ok(spec.machines);
    }
    let (arms, inserter) = match fl_out.len() {
        _ if spec.aquilo_heat => (1, &spec.long_inserter),
        0 if so_in.is_empty() => (3, &spec.inserter),
        0 => (2, &spec.inserter),
        1 => (3, &spec.long_inserter),
        _ => (1, &spec.long_inserter),
    };
    let per_machine = arms as f64
        * data.inserter_of(inserter).ok_or_else(|| Error::Key(inserter.clone()))?.items_per_s(spec.inserter_stack);
    let mut n = spec.machines.max((spec.rate / per_machine - 1e-9).ceil() as i64);
    let casting = so_in.is_empty() && fl_out.is_empty() && !spec.aquilo_heat;
    if casting && n % 2 == 1 && loads_both_sides(n + 1, spec.rate, &spec.belt, data) {
        let side = data.belts[&spec.belt].items_per_s / 2.0;
        if spec.rate * (n - n / 2) as f64 / n as f64 > side + 1e-9 {
            n += 1;
        }
    }
    Ok(n)
}

/// Most machines one planned row holds; larger counts are split into several rows.
pub const ROW_MACHINES: i64 = 18;

/// Machines a row needs before its inserters can move `spec.rate`. These machines are fast,
/// but each has only a few inserters, so the recipe time alone promises too much. The
/// inserters are counted in the finished row, by the belt they take from.
pub fn machines_for_arms(
    spec: &SaSpec,
    machine: &str,
    data: &GameData,
    build: fn(&SaSpec, &GameData) -> Result<Layout>,
) -> Result<i64> {
    let (so_in, _, so_out, fl_out, _) = recipe_io(&spec.recipe, data)?;
    let mut made = so_out.iter().chain(&fl_out);
    let main = match &spec.target {
        Some(target) => made.find(|item| item.0 == *target),
        None => made.next(),
    };
    let Some(main) = main else { return Ok(spec.machines) };
    let effect = spec.effect(data, machine)?;
    let crafts = spec.rate / (main.1 * effect.out_mult()).max(1e-9);
    let loads: Vec<f64> = so_in.chunks(2).map(|belt| belt.iter().map(|item| item.1).sum()).collect();
    let unload = so_out.iter().map(|item| item.1).sum::<f64>() * effect.out_mult();
    let mut machines = spec.machines;
    // More machines mean less work for each, so some rows then place fewer output inserters.
    for _ in 0..8 {
        let mut row = spec.clone();
        row.machines = machines.min(ROW_MACHINES);
        row.rate = spec.rate * row.machines as f64 / machines as f64;
        let layout = build(&row, data)?;
        let mut feeds: BTreeMap<i64, f64> = BTreeMap::new();
        let mut unloading = 0.0;
        for arm in &layout.entities {
            let Some(inserter) = data.inserters.get(&arm.name) else { continue };
            let rate = inserter.items_per_s(spec.inserter_stack) / row.machines as f64;
            match arm.role.as_str() {
                "in" if arm.d == N => *feeds.entry(arm.y - inserter.reach).or_default() += rate,
                "in" if arm.d == S => *feeds.entry(arm.y + inserter.reach).or_default() += rate,
                "out" => unloading += rate,
                _ => {}
            }
        }
        debug_assert_eq!(feeds.len(), loads.len(), "{}: one feed belt for every two solids", spec.recipe);
        let mut need = machines;
        let work = feeds.values().copied().zip(loads.iter().copied()).chain((unload > 0.0).then_some((unloading, unload)));
        for (rate, load) in work {
            need = need.max((crafts * load / rate.max(1e-9) - 1e-9).ceil() as i64);
        }
        if need == machines {
            break;
        }
        machines = need;
    }
    Ok(machines)
}

pub fn build_foundry_row(spec: &SaSpec, data: &GameData) -> Result<Layout> {
    spec.validate()?;
    let (so_in, fl_in, so_out, fl_out, rtime) = recipe_io(&spec.recipe, data)?;
    check_machine_recipe(FOUNDRY, &spec.recipe, data)?;
    if so_in.len() > 4 {
        return Err(sa_err(format!("{} 需要 {} 种固体输入，铸造厂模板最多 4 种", spec.recipe, so_in.len())));
    }
    if fl_in.len() > 2 || fl_out.len() > 2 {
        return Err(sa_err(format!("{} 流体口超限（in={}, out={}，铸造厂最多 2 入 2 出）", spec.recipe, fl_in.len(), fl_out.len())));
    }
    let mut lay = Layout { name: format!("foundry:{}", spec.recipe), ..Default::default() };
    let belt = spec.belt.as_str();
    let ug = data.underground_for(belt)?;
    let n = spec.machines;
    let aq = spec.aquilo_heat;
    let s1: Vec<Amt> = so_in.iter().take(2).cloned().collect();
    let s2: Vec<Amt> = so_in.iter().skip(2).take(2).cloned().collect();
    let use_b = spec.beacons && !spec.beacon_modules.is_empty() && s2.is_empty();
    let has_out = !so_out.is_empty();
    let has_fo = !fl_out.is_empty();
    let pitch = if aq || fl_out.len() >= 2 { 7 } else if fl_out.len() == 1 { 6 } else { 5 };
    let (x_entry, mx0) = if aq {
        (if has_out { 3 } else { 2 }, 4)
    } else if s1.len() == 2 {
        (if has_out { 2 } else { 1 }, if has_out { if has_fo { 3 } else { 2 } } else if has_fo { 2 } else { 1 })
    } else if s1.len() == 1 {
        (if has_out { 1 } else { 0 }, if has_out { if has_fo { 2 } else { 1 } } else if has_fo { 1 } else { 0 })
    } else {
        (0, if has_out { if has_fo { 2 } else { 1 } } else if has_fo { 1 } else { 0 })
    };
    let ef = spec.effect(data, FOUNDRY)?;
    let spd = data.machine_of(FOUNDRY).map(|m| m.speed).unwrap_or(4.0);
    let cpm = spd * ef.speed_mult() / rtime;
    let main_amt = if has_out { so_out[0].1 } else { fl_out[0].1 };
    let craft_s = (spec.rate / (main_amt * ef.out_mult()).max(1e-9)).min(n as f64 * cpm);
    // The eastern foundries' belt side-loads onto the western ones' belt, one tile further on.
    let west = (s1.is_empty() && has_out && !has_fo && !aq
        && loads_both_sides(n, craft_s * main_amt * ef.out_mult(), belt, data)).then_some(n - n / 2);
    let mxs: Vec<i64> = (0..n).map(|k| mx0 + pitch * k + i64::from(west.is_some_and(|west| k >= west))).collect();
    let last = *mxs.last().unwrap();
    let (y_in_belt, y_out_belt, y_in_ins, y_out_ins, in_long, out_long, my);
    if s1.is_empty() && !has_out {
        (y_in_belt, y_out_belt, y_in_ins, y_out_ins, in_long, out_long) = (-1, -1, -1, -1, false, false);
        my = if has_fo { if aq { 2 } else { 1 } } else if aq { 1 } else { 0 };
    } else if s1.is_empty() && has_out && !has_fo && !aq {
        (y_in_belt, y_in_ins, y_out_belt, y_out_ins, in_long, out_long, my) = (-1, -1, 1, 2, false, false, 3);
    } else if !s1.is_empty() && !has_out && !has_fo && !aq {
        y_out_belt = -1;
        y_out_ins = -1;
        y_in_belt = if s1.len() == 1 { 1 } else { 2 };
        y_in_ins = y_in_belt + 1;
        in_long = false;
        out_long = false;
        my = y_in_ins + 1;
    } else if s1.len() == 1 && has_out && !aq {
        y_in_belt = 1;
        y_out_belt = 2;
        y_in_ins = 3;
        in_long = true;
        if has_fo {
            (y_out_ins, out_long, my) = (4, true, 5);
        } else {
            (y_out_ins, out_long, my) = (3, false, 4);
        }
    } else if s1.len() == 2 && has_out && !has_fo && !aq {
        (y_in_belt, y_out_belt, y_in_ins, in_long, y_out_ins, out_long, my) = (2, 3, 4, true, 4, false, 5);
    } else {
        (y_in_belt, y_out_belt, y_in_ins, in_long, y_out_ins, out_long, my) = (2, 3, 4, true, 5, true, 6);
    }
    if has_out {
        let oxe = last + if aq { 3 } else if fl_out.len() >= 2 { 2 } else { 4 };
        if let Some(west) = west {
            // The belt tile at `join` + 1 stays empty: without it the join would be a bend,
            // which keeps the items on the side they are already on.
            let join = mxs[west as usize] - 2;
            let y = y_out_belt;
            lay.belt_line(data, belt, &row_rev(oxe, join + 3, y), W, "out")?;
            lay.place(data, belt, join + 2, y, S, "out")?;
            lay.belt_line(data, belt, &[(join + 2, y + 1), (join + 1, y + 1)], W, "out")?;
            lay.place(data, belt, join, y + 1, N, "out")?;
            place_north_out_belt(&mut lay, data, belt, &ug, join + 1, y, false)?;
        } else {
            place_north_out_belt(&mut lay, data, belt, &ug, oxe, y_out_belt, aq && !s1.is_empty() && x_entry >= 3)?;
        }
        lay.ports.push(port("out", "out", &so_out[0].0, 0, 0, N, craft_s * so_out[0].1 * ef.out_mult(), false));
    }
    if !s1.is_empty() {
        place_two_lane_entry(&mut lay, data, belt, &s1, x_entry, y_in_belt, craft_s, "in")?;
        lay.belt_line(data, belt, &row(x_entry, last + 5, y_in_belt), E, "in")?;
    }
    let y_drop = my + 5;
    let y_s2 = if aq { my + 7 } else { my + 6 };
    let x_s2 = last + if aq || fl_out.len() >= 2 { 7 } else { 6 };
    if !s2.is_empty() {
        if y_in_belt >= 0 && my >= 5 {
            place_two_lane_entry(&mut lay, data, belt, &s2, x_s2, 4, craft_s, "in2")?;
            let yo = (my + 4).min(9);
            lay.place_with(data, &ug, x_s2, 4, S, "in", |e| e.ug = Some("input".into()))?;
            lay.place_with(data, &ug, x_s2, yo, S, "in", |e| e.ug = Some("output".into()))?;
            lay.belt_line(data, belt, &col(x_s2, yo + 1, y_s2), S, "in")?;
        } else {
            place_two_lane_entry(&mut lay, data, belt, &s2, x_s2, y_s2, craft_s, "in2")?;
        }
        lay.belt_line(data, belt, &row_rev(x_s2, mxs[0], y_s2), W, "in")?;
    }
    let (mut conns, rates) = fluid_conns(&fl_in, &fl_out, craft_s, ef.out_mult());
    let need_south = aq || !s2.is_empty() || use_b;
    for &mx in &mxs {
        lay.place_with(data, FOUNDRY, mx, my, N, "sa-foundry", |e| {
            e.recipe = Some(spec.recipe.clone());
            e.modules = mods(spec);
        })?;
        if !s1.is_empty() {
            let ii = if in_long { &spec.long_inserter } else { &spec.inserter };
            lay.place(data, ii, mx, y_in_ins, N, "in")?;
            lay.place(data, ii, mx + 4, y_in_ins, N, "in")?;
        }
        if has_out {
            let io = if out_long { &spec.long_inserter } else { &spec.inserter };
            lay.place(data, io, mx + 2, y_out_ins, S, "out")?;
            if !aq && fl_out.len() < 2 {
                if !lay.occupied((mx + 3, y_out_ins)) {
                    lay.place(data, io, mx + 3, y_out_ins, S, "out")?;
                }
                let third = if has_fo {
                    Some(mx + 4)
                } else if my == 3 && s1.is_empty() {
                    Some(mx + 1)
                } else {
                    None
                };
                if let Some(ox) = third {
                    if !lay.occupied((ox, y_out_ins)) {
                        lay.place(data, io, ox, y_out_ins, S, "out")?;
                    }
                }
            }
        }
        if !s2.is_empty() {
            let i2 = if aq { &spec.long_inserter } else { &spec.inserter };
            lay.place(data, i2, mx, y_drop, S, "in")?;
            lay.place(data, i2, mx + 4, y_drop, S, "in")?;
        }
        if use_b {
            lay.place_with(data, BEACON, mx + 1, my + 6, N, "beacon", |e| e.modules = Some(spec.beacon_modules.clone()))?;
        }
        if !fl_in.is_empty() {
            conns.get_mut(&fl_in[0].0).unwrap().push((mx + 1, y_drop));
        }
        if fl_in.len() >= 2 {
            conns.get_mut(&fl_in[1].0).unwrap().push((mx + 3, y_drop));
        }
        if !fl_out.is_empty() {
            let r0 = fluid_role(&fl_out[0].0);
            lay.place(data, PIPE, mx + 1, my - 1, N, &r0)?;
            lay.place(data, PIPE, mx, my - 1, N, &r0)?;
            if aq {
                lay.place(data, PIPE, mx - 1, my - 1, N, &r0)?;
                lay.place(data, PTG, mx - 1, my, N, &r0)?;
                lay.place(data, PTG, mx - 1, my + 4, S, &r0)?;
            } else {
                for y in (my - 1)..y_drop {
                    lay.place(data, PIPE, mx - 1, y, N, &r0)?;
                }
            }
            conns.get_mut(&fl_out[0].0).unwrap().push((mx - 1, y_drop));
        }
        if fl_out.len() >= 2 {
            let r1 = fluid_role(&fl_out[1].0);
            lay.place(data, PIPE, mx + 3, my - 1, N, &r1)?;
            lay.place(data, PIPE, mx + 4, my - 1, N, &r1)?;
            if aq {
                lay.place(data, PIPE, mx + 5, my - 1, N, &r1)?;
                lay.place(data, PTG, mx + 5, my, N, &r1)?;
                lay.place(data, PTG, mx + 5, my + 4, S, &r1)?;
            } else {
                for y in (my - 1)..y_drop {
                    lay.place(data, PIPE, mx + 5, y, N, &r1)?;
                }
            }
            conns.get_mut(&fl_out[1].0).unwrap().push((mx + 5, y_drop));
        }
        if aq {
            for (px, py) in [(mx + 2, 1), (mx + 5, my + 2), (mx + 2, y_drop)] {
                if !lay.occupied((px, py)) {
                    lay.place(data, &spec.pole, px, py, N, "power")?;
                }
            }
        } else {
            let cands = if my == 3 && s1.is_empty() && has_out { [(mx + 1, 0), (mx + 2, 0), (mx + 1, my - 1)] } else { [(mx + 1, my - 1), (mx + 2, my - 2), (mx + 2, my - 1)] };
            for (px, py) in cands {
                if py >= 0 && !lay.occupied((px, py)) {
                    lay.place(data, &spec.pole, px, py, N, "power")?;
                    break;
                }
            }
            if need_south && !lay.occupied((mx + 2, y_drop)) {
                lay.place(data, &spec.pole, mx + 2, y_drop, N, "power")?;
            }
        }
    }
    if aq && !lay.occupied((mxs[0] - 2, my + 2)) {
        lay.place(data, &spec.pole, mxs[0] - 2, my + 2, N, "power")?;
    }
    let fin: HashSet<String> = fl_in.iter().map(|x| x.0.clone()).collect();
    let mut order: Vec<String> = fl_in.iter().map(|x| x.0.clone()).collect();
    order.extend(fl_out.iter().filter(|x| !fin.contains(&x.0)).map(|x| x.0.clone()));
    let h0 = if use_b {
        my + 10
    } else if !s2.is_empty() {
        if aq { my + 10 } else { my + 8 }
    } else if aq {
        if n >= 2 || order.len() >= 2 { my + 8 } else { my + 7 }
    } else {
        my + 6
    };
    let x_f_end = if !s2.is_empty() { x_s2 + if aq { 2 } else { 1 } } else { last + if aq || fl_out.len() >= 2 { 6 } else { 5 } };
    let outs: HashSet<String> = fl_out.iter().map(|x| x.0.clone()).collect();
    route_south_headers(&mut lay, data, &order, &conns, h0, x_f_end, &rates, &outs, spec.aquilo_heat)?;
    ensure_connected_power(&mut lay, data, &spec.pole)?;
    if spec.aquilo_heat {
        lay = add_heat_pipes(&lay, data)?;
    }
    let (w, h) = lay.size();
    info_set(&mut lay, json!({"kind": "sa_foundry", "recipe": spec.recipe, "machine": FOUNDRY, "machines": n, "rate": craft_s * main_amt * ef.out_mult(), "width": w, "height": h}));
    Ok(lay)
}

/// 4×4 电磁厂产线。
pub fn build_emp_row(spec: &SaSpec, data: &GameData) -> Result<Layout> {
    spec.validate()?;
    let (so_in, fl_in, so_out, fl_out, rtime) = recipe_io(&spec.recipe, data)?;
    check_machine_recipe(EMP, &spec.recipe, data)?;
    if so_in.len() > 6 {
        return Err(sa_err(format!("{} 需要 {} 种固体输入，电磁厂模板最多 6 种", spec.recipe, so_in.len())));
    }
    if fl_in.len() > 2 || fl_out.len() > 2 {
        return Err(sa_err(format!("{} 流体口超限（电磁厂最多 2 入 2 出）", spec.recipe)));
    }
    let mut lay = Layout { name: format!("emp:{}", spec.recipe), ..Default::default() };
    let belt = spec.belt.as_str();
    let ug = data.underground_for(belt)?;
    let n = spec.machines;
    let aq = spec.aquilo_heat;
    let s1: Vec<Amt> = so_in.iter().take(2).cloned().collect();
    let s2: Vec<Amt> = so_in.iter().skip(2).take(2).cloned().collect();
    let s3: Vec<Amt> = so_in.iter().skip(4).take(2).cloned().collect();
    let use_b = spec.beacons && !spec.beacon_modules.is_empty() && s2.is_empty() && s3.is_empty();
    let has_out = !so_out.is_empty();
    let has_fi = !fl_in.is_empty();
    let pitch = if aq || fl_in.len() >= 2 { 7 } else if fl_in.len() == 1 { 5 } else { 4 };
    let (x_entry, mx0) = if aq {
        (if has_out { 3 } else { 2 }, 4)
    } else if s1.len() == 2 {
        (if has_out { 2 } else { 1 }, if has_out { 2 } else { 1 })
    } else if s1.len() == 1 {
        (if has_out { 1 } else { 0 }, if has_out { if has_fi { 2 } else { 1 } } else if has_fi { 1 } else { 0 })
    } else {
        (0, if has_out { if has_fi { 2 } else { 1 } } else if has_fi { 1 } else { 0 })
    };
    let mxs: Vec<i64> = (0..n).map(|k| mx0 + pitch * k).collect();
    let last = *mxs.last().unwrap();
    let (y_in_belt, y_out_belt, y_in_ins, y_out_ins, in_long, out_long, my);
    if !aq && fl_out.len() < 2 {
        if s1.is_empty() && !has_out {
            (y_in_belt, y_out_belt, y_in_ins, y_out_ins, in_long, out_long, my) = (-1, -1, -1, -1, false, false, 0);
        } else if s1.is_empty() && has_out {
            (y_in_belt, y_in_ins, y_out_belt, y_out_ins, in_long, out_long, my) = (-1, -1, 1, 2, false, false, 3);
        } else if !s1.is_empty() && !has_out {
            y_out_belt = -1;
            y_out_ins = -1;
            y_in_belt = if s1.len() == 1 { 1 } else { 2 };
            y_in_ins = y_in_belt + 1;
            in_long = false;
            out_long = false;
            my = y_in_ins + 1;
        } else if s1.len() == 1 {
            (y_in_belt, y_out_belt, y_in_ins, in_long, y_out_ins, out_long, my) = (1, 2, 3, true, 3, false, 4);
        } else {
            (y_in_belt, y_out_belt, y_in_ins, in_long, y_out_ins, out_long, my) = (2, 3, 4, true, 4, false, 5);
        }
    } else {
        (y_in_belt, y_out_belt, y_in_ins, in_long, y_out_ins, out_long, my) = (2, 3, 4, true, 5, true, 6);
    }
    let ef = spec.effect(data, EMP)?;
    let spd = data.machine_of(EMP).map(|m| m.speed).unwrap_or(2.0);
    let cpm = spd * ef.speed_mult() / rtime;
    let main_amt = if has_out { so_out[0].1 } else { fl_out[0].1 };
    let craft_s = (spec.rate / (main_amt * ef.out_mult()).max(1e-9)).min(n as f64 * cpm);
    if has_out {
        place_north_out_belt(&mut lay, data, belt, &ug, last + if aq { 3 } else { 2 }, y_out_belt, aq && !s1.is_empty() && x_entry >= 3)?;
        lay.ports.push(port("out", "out", &so_out[0].0, 0, 0, N, craft_s * so_out[0].1 * ef.out_mult(), false));
    }
    if !s1.is_empty() {
        place_two_lane_entry(&mut lay, data, belt, &s1, x_entry, y_in_belt, craft_s, "in")?;
        lay.belt_line(data, belt, &row(x_entry, last + 4, y_in_belt), E, "in")?;
    }
    let east_pipe = if fl_in.len() >= 2 { 1 } else { 0 };
    let x_s2 = last + if aq { 7 } else { 5 + east_pipe };
    let y_drop = my + 4;
    let y_s2 = if aq { my + 6 } else { my + 5 };
    let y_s3 = if aq { my + 7 } else { my + 6 };
    if !s2.is_empty() {
        if aq {
            place_two_lane_entry(&mut lay, data, belt, &s2, x_s2, 4, craft_s, "in2")?;
            lay.place_with(data, &ug, x_s2, 4, S, "in", |e| e.ug = Some("input".into()))?;
            lay.place_with(data, &ug, x_s2, my + 3, S, "in", |e| e.ug = Some("output".into()))?;
            lay.belt_line(data, belt, &col(x_s2, my + 4, y_s2), S, "in")?;
        } else {
            place_two_lane_entry(&mut lay, data, belt, &s2, x_s2, y_s2, craft_s, "in2")?;
        }
        lay.belt_line(data, belt, &row_rev(x_s2, mxs[0], y_s2), W, "in")?;
    }
    let x_s3 = x_s2 + if aq { 4 } else if s2.len() == 2 || s3.len() == 2 { 3 } else { 1 };
    if !s3.is_empty() {
        place_two_lane_entry(&mut lay, data, belt, &s3, x_s3, y_s3, craft_s, "in3")?;
        lay.belt_line(data, belt, &row_rev(x_s3, mxs[0] + 3, y_s3), W, "in")?;
    }
    let (mut conns, rates) = fluid_conns(&fl_in, &fl_out, craft_s, ef.out_mult());
    let mut top_xs: Vec<i64> = Vec::new();
    let need_south = !s2.is_empty() || !s3.is_empty() || use_b;
    for &mx in &mxs {
        lay.place_with(data, EMP, mx, my, N, "sa-emp", |e| {
            e.recipe = Some(spec.recipe.clone());
            e.modules = mods(spec);
        })?;
        if !s1.is_empty() {
            let ii = if in_long { &spec.long_inserter } else { &spec.inserter };
            lay.place(data, ii, mx, y_in_ins, N, "in")?;
            lay.place(data, ii, mx + if aq { 1 } else { 3 }, y_in_ins, N, "in")?;
        }
        if has_out {
            let io = if out_long { &spec.long_inserter } else { &spec.inserter };
            lay.place(data, io, mx + if aq { 3 } else { 2 }, y_out_ins, S, "out")?;
        }
        if !s2.is_empty() {
            let i2 = if aq { &spec.long_inserter } else { &spec.inserter };
            lay.place(data, i2, mx, y_drop, S, "in")?;
            if s3.is_empty() {
                lay.place(data, i2, mx + 3, y_drop, S, "in")?;
            }
        }
        if !s3.is_empty() {
            lay.place(data, &spec.long_inserter, mx + 3, if aq { my + 5 } else { y_drop }, S, "in")?;
        }
        if use_b {
            lay.place_with(data, BEACON, mx, my + 5, N, "beacon", |e| e.modules = Some(spec.beacon_modules.clone()))?;
        }
        if !fl_in.is_empty() {
            let r0 = fluid_role(&fl_in[0].0);
            lay.place(data, PIPE, mx - 1, my + 2, N, &r0)?;
            lay.place(data, PIPE, mx - 1, my + 3, N, &r0)?;
            conns.get_mut(&fl_in[0].0).unwrap().push((mx - 1, y_drop));
        }
        if fl_in.len() >= 2 {
            let r1 = fluid_role(&fl_in[1].0);
            for y in [my + 1, my + 2, my + 3] {
                lay.place(data, PIPE, mx + 4, y, N, &r1)?;
            }
            conns.get_mut(&fl_in[1].0).unwrap().push((mx + 4, y_drop));
        }
        if !fl_out.is_empty() {
            conns.get_mut(&fl_out[0].0).unwrap().push((mx + 2, y_drop));
        }
        if fl_out.len() >= 2 {
            let r3 = fluid_role(&fl_out[1].0);
            lay.place(data, PTG, mx + 1, my - 1, S, &r3)?;
            lay.place(data, PTG, mx + 1, 1, N, &r3)?;
            top_xs.push(mx + 1);
        }
        if aq {
            let pyt = if fl_out.len() >= 2 { 0 } else { 1 };
            if !lay.occupied((mx + 2, pyt)) {
                lay.place(data, &spec.pole, mx + 2, pyt, N, "power")?;
            }
            lay.place(data, &spec.pole, mx + 5, my + 1, N, "power")?;
        } else {
            for (px, py) in [(mx + 1, my - 1), (mx + 1, my - 2)] {
                if py >= 0 && !lay.occupied((px, py)) {
                    lay.place(data, &spec.pole, px, py, N, "power")?;
                    break;
                }
            }
            if need_south && !lay.occupied((mx + 1, y_drop)) {
                lay.place(data, &spec.pole, mx + 1, y_drop, N, "power")?;
            }
        }
    }
    if aq {
        lay.place(data, &spec.pole, mxs[0] - 2, my + 1, N, "power")?;
    }
    let top_name = if fl_out.len() >= 2 { Some(fl_out[1].0.clone()) } else { None };
    let mut south: Vec<String> = fl_in.iter().map(|x| x.0.clone()).collect();
    for (f, _) in &fl_out {
        if Some(f) != top_name.as_ref() && !south.contains(f) {
            south.push(f.clone());
        }
    }
    let h0 = if aq {
        my + if use_b || !s3.is_empty() { 10 } else if !s2.is_empty() { 9 } else if n >= 2 || south.len() >= 2 { 7 } else { 6 }
    } else {
        my + if use_b { 9 } else if !s3.is_empty() { 8 } else if !s2.is_empty() { 7 } else { 5 }
    };
    let x_f_end = if !s3.is_empty() {
        x_s3 + if aq { 2 } else { 1 }
    } else if !s2.is_empty() {
        x_s2 + if aq { 2 } else { 1 }
    } else {
        last + if aq { 6 } else if east_pipe == 1 { 5 } else { 4 }
    };
    let outs: HashSet<String> = fl_out.iter().map(|x| x.0.clone()).collect();
    let y_bot = route_south_headers(&mut lay, data, &south, &conns, h0, x_f_end, &rates, &outs, spec.aquilo_heat)?;
    if let Some(tn) = &top_name {
        if !top_xs.is_empty() {
            top_header(&mut lay, data, tn, &top_xs, x_f_end + 2 * south.len() as i64 + 2, y_bot, *rates.get(tn).unwrap_or(&0.0))?;
        }
    }
    ensure_connected_power(&mut lay, data, &spec.pole)?;
    if spec.aquilo_heat {
        lay = add_heat_pipes(&lay, data)?;
    }
    let (w, h) = lay.size();
    info_set(&mut lay, json!({"kind": "sa_emp", "recipe": spec.recipe, "machine": EMP, "machines": n, "rate": craft_s * main_amt * ef.out_mult(), "width": w, "height": h}));
    Ok(lay)
}

/// 3×3 生物室产线（营养物燃料带 + 腐败物清理臂）。
pub fn build_biochamber_row(spec: &SaSpec, data: &GameData) -> Result<Layout> {
    spec.validate()?;
    let (so_in, fl_in, so_out, fl_out, rtime) = recipe_io(&spec.recipe, data)?;
    check_machine_recipe(BIOCHAMBER, &spec.recipe, data)?;
    if so_in.len() > 2 {
        return Err(sa_err(format!("{} 需要 {} 种固体输入，生物室模板最多 2 种", spec.recipe, so_in.len())));
    }
    if fl_in.len() > 2 || fl_out.len() > 2 {
        return Err(sa_err(format!("{} 流体口超限（生物室最多 2 入 2 出）", spec.recipe)));
    }
    let main_so: Option<Amt> = if so_out.is_empty() { None } else { Some(so_out.iter().find(|(n, _)| Some(n) == spec.target.as_ref()).cloned().unwrap_or_else(|| so_out[0].clone())) };
    let mut lay = Layout { name: format!("biochamber:{}", spec.recipe), ..Default::default() };
    let belt = spec.belt.as_str();
    let ug = data.underground_for(belt)?;
    let n = spec.machines;
    let aq = spec.aquilo_heat;
    let fruit_multi = n >= 2
        && !aq
        && !spec.no_seed_return
        && !spec.egg_burner
        && super::planetary::fruit_processing_seed(&spec.recipe).is_some();
    let ag_multi = n >= 2 && !aq && !spec.egg_burner && spec.recipe == "agricultural-science-pack";
    let bioflux_multi = n >= 2 && !aq && !spec.egg_burner && spec.recipe == "bioflux";
    let direct = (n == 1 || fruit_multi || ag_multi || bioflux_multi) && !aq;
    let seed_return = super::planetary::fruit_processing_seed(&spec.recipe)
        .filter(|seed| !spec.no_seed_return && direct && main_so.as_ref().is_some_and(|main| main.0 != *seed))
        .and_then(|seed| so_out.iter().find(|(name, _)| name == seed));
    let by_so: Vec<String> = so_out.iter()
        .filter(|(name, _)| main_so.as_ref().is_some_and(|main| main.0 != *name)
            && seed_return.is_none_or(|seed| seed.0 != *name))
        .map(|(name, _)| name.clone()).collect();
    let has_main = main_so.is_some();
    let has_fo = !fl_out.is_empty();
    let pitch = if aq || has_fo { 6 } else { 5 };
    let has_igniter_recipe = matches!(
        spec.recipe.as_str(),
        "jellynut-processing"
            | "yumako-processing"
            | "bioflux"
            | "nutrients-from-bioflux"
            | "rocket-fuel-from-jelly"
    );
    let has_igniter = direct
        && has_igniter_recipe
        && fl_out.is_empty()
        && !spec.egg_burner
        && data.recipes.contains_key("nutrients-from-spoilage")
        && data.sizes.contains_key("assembling-machine-2");
    let nutrients_high_out = has_igniter && spec.recipe == "nutrients-from-bioflux" && has_main && so_in.len() == 1;
    let bioflux_3in = has_igniter && n == 1 && spec.recipe == "bioflux" && has_main && so_in.len() == 2;
    let ag_egg_burner = direct
        && spec.recipe == "agricultural-science-pack"
        && fl_out.is_empty()
        && !spec.egg_burner
        && data.sizes.contains_key(HEATING_TOWER);
    let fast_in_2 = !aq
        && fl_out.is_empty()
        && has_main
        && so_in.len() == 2
        && matches!(spec.recipe.as_str(), "bioflux" | "pentapod-egg");
    let (x_entry, mx0) = if aq {
        (if has_main { 3 } else { 2 }, 4)
    } else if so_in.len() == 2 {
        if fast_in_2 && spec.recipe == "pentapod-egg" {
            // Keep mx0 >= 4 so egg-return at (mx0, 4) reads the open output belt at (4, 2)
            // instead of the underground gate jumping x_entry = 2 at (3, 2)..(1, 2).
            (2, 4)
        } else {
            (if has_main { 2 } else { 1 }, if has_main { if has_fo { 3 } else { 2 } } else if has_fo { 2 } else { 1 })
        }
    } else if so_in.len() == 1 {
        if nutrients_high_out || (seed_return.is_some() && n >= 2) {
            (1, 2)
        } else {
            (if has_main { 1 } else { 0 }, if has_main { if has_fo { 2 } else { 1 } } else if has_fo { 1 } else { 0 })
        }
    } else {
        (0, if has_main { if has_fo { 2 } else { 1 } } else if has_fo { 1 } else { 0 })
    };
    let mxs: Vec<i64> = (0..n).map(|k| mx0 + pitch * k).collect();
    let last = *mxs.last().unwrap();
    let (y_in_belt, y_out_belt, y_in_ins, y_out_ins, in_long, out_long, my);
    if aq {
        (y_in_belt, y_out_belt, y_in_ins, in_long, y_out_ins, out_long, my) = (2, 3, 4, true, 5, true, 6);
    } else if fl_out.len() >= 2 {
        (y_in_belt, y_out_belt, y_in_ins, in_long, y_out_ins, out_long, my) = (2, 3, 4, true, 4, false, 5);
    } else if so_in.is_empty() && !has_main {
        (y_in_belt, y_out_belt, y_in_ins, y_out_ins, in_long, out_long, my) = (-1, -1, -1, -1, false, false, if has_fo { 1 } else { 0 });
    } else if so_in.is_empty() && has_main {
        (y_in_belt, y_in_ins, y_out_belt, y_out_ins, in_long, out_long, my) = (-1, -1, 1, 2, false, false, 3);
    } else if !so_in.is_empty() && !has_main {
        y_out_belt = -1;
        y_out_ins = -1;
        y_in_belt = if so_in.len() == 1 { 1 } else { 2 };
        y_in_ins = y_in_belt + 1;
        in_long = false;
        out_long = false;
        my = y_in_ins + 1;
    } else if so_in.len() == 1 {
        (y_in_belt, y_out_belt, y_in_ins, in_long, y_out_ins, out_long, my) = (1, 2, 3, true, 3, false, 4);
    } else if fast_in_2 {
        (y_out_belt, y_in_belt, y_in_ins, in_long, y_out_ins, out_long, my) = (2, 3, 4, false, 4, true, 5);
    } else {
        (y_in_belt, y_out_belt, y_in_ins, in_long, y_out_ins, out_long, my) = (2, 3, 4, true, 4, false, 5);
    }
    let ef = spec.effect(data, BIOCHAMBER)?;
    let spd = data.machine_of(BIOCHAMBER).map(|m| m.speed).unwrap_or(2.0);
    let cpm = spd * ef.speed_mult() / rtime;
    let main_amt = main_so.as_ref().map(|m| m.1).unwrap_or_else(|| fl_out[0].1);
    let craft_s = (spec.rate / (main_amt * ef.out_mult()).max(1e-9)).min(n as f64 * cpm);
    let nutrients_rate = n as f64 * 0.25 * ef.power_mult();
    let req_out_rate = craft_s * main_amt * ef.out_mult();
    let belt_cap = data.belts.get(belt).map(|b| b.items_per_s).unwrap_or(15.0);
    // Core Gleba intermediates run on single-biochamber lines with high innate capacity; report
    // installed single-half-belt capacity so follow-up reuse plans share the existing seed-return
    // fruit processors, bioflux line, and nutrients loop instead of building dead-end duplicates.
    let cap_out_rate = if spec.recipe == "nutrients-from-bioflux" {
        // Reserve 3.0/s on the south half-lane so nutrients-from-bioflux merges directly into
        // the existing raw:nutrients head lane (supply <= 3.0/s) instead of splitting a 2nd lane.
        (n as f64 * cpm * main_amt * ef.out_mult()).min((belt_cap * 0.5 - 3.0).max(req_out_rate))
    } else if matches!(
        spec.recipe.as_str(),
        "yumako-processing" | "jellynut-processing" | "bioflux"
    ) {
        (n as f64 * cpm * main_amt * ef.out_mult()).min((belt_cap * 0.5).max(req_out_rate))
    } else {
        req_out_rate
    };
    if let Some(ms) = &main_so {
        if bioflux_3in {
            let west_out: Vec<Tile> = (0..=(my + 1)).rev().map(|y| (0, y)).collect();
            lay.belt_line(data, belt, &west_out, N, "out")?;
        } else {
            let out_gate = fast_in_2 || (aq && !so_in.is_empty() && x_entry >= 3);
            place_north_out_belt(&mut lay, data, belt, &ug, last + 2, y_out_belt, out_gate)?;
        }
        lay.ports.push(port("out", "out", &ms.0, 0, 0, N, cap_out_rate, false));
    }
    let mut purge: Vec<String> = Vec::new();
    if main_so.as_ref().is_none_or(|m| m.0 != "spoilage") {
        purge.push("spoilage".into());
    }
    for b in &by_so {
        if !purge.contains(b) {
            purge.push(b.clone());
        }
        // Space Age bacteria byproducts spoil into ore inside the biochamber output slot.
        let spoiled_ore = match b.as_str() {
            "iron-bacteria" => Some("iron-ore"),
            "copper-bacteria" => Some("copper-ore"),
            _ => None,
        };
        if let Some(ore) = spoiled_ore {
            if main_so.as_ref().is_none_or(|m| m.0 != ore) && !purge.iter().any(|p| p == ore) {
                purge.push(ore.into());
            }
        }
    }
    let burn_spoilage = !aq && fl_out.is_empty() && !spec.egg_burner && data.sizes.contains_key(HEATING_TOWER);
    let purge_burnable = purge.len() == 1 && purge[0] == "spoilage";
    let mut top_ht_right: Option<i64> = None;
    if !so_in.is_empty() {
        place_two_lane_entry(&mut lay, data, belt, &so_in, x_entry, y_in_belt, craft_s, "in")?;
        if nutrients_high_out {
            // Buffer 1 stack (100) of 2-hour-shelf-life bioflux directly ahead of
            // nutrients-from-bioflux so Gleba's nutrient bus rides smoothly through any
            // fruit harvest wave gap (1,200 nutrients = 5+ min reserve) while letting
            // surplus bioflux overflow immediately to downstream agricultural-science-pack.
            lay.place(data, belt, x_entry, y_in_belt, E, "in")?;
            lay.place(data, &spec.inserter, x_entry + 1, y_in_belt, W, "in")?;
            lay.place_with(data, "steel-chest", x_entry + 2, y_in_belt, N, "in", |e| {
                e.bar = Some(1);
            })?;
            lay.place(data, &spec.pole, x_entry + 1, 0, N, "power")?;
        } else if bioflux_3in {
            lay.belt_line(data, belt, &row(x_entry, last + 3, y_in_belt), E, "in")?;
        } else if ag_egg_burner && y_in_belt >= 2 {
            // Extend input belt 1 tile past last + 1 so the east-end egg/spoilage burner
            // picks from (last + 2, y_in_belt) instead of racing the biochamber's
            // long-handed-inserter at (last + 1, y_in_ins) for the same belt tile.
            lay.belt_line(data, belt, &row(x_entry, last + 3, y_in_belt), E, "in")?;
        } else {
            lay.belt_line(data, belt, &row(x_entry, last + 2, y_in_belt), E, "in")?;
        }
        if !aq && fl_out.is_empty() && !spec.egg_burner {
            let sp_x = if bioflux_3in || (ag_egg_burner && y_in_belt >= 2) {
                last + 3
            } else {
                last + 2
            };
            if ag_egg_burner && y_in_belt >= 2 {
                // Burn excess pentapod-eggs and spoilage off the east end of the
                // agricultural-science-pack input belt so the upstream egg belt never backs up
                // and packs are always crafted from ~97%-fresh eggs instead of stale 14% eggs.
                lay.place_with(data, &spec.inserter, sp_x, y_in_belt, W, "spoilage", |e| {
                    e.filters = Some(vec!["spoilage".into(), "pentapod-egg".into()]);
                    e.spoil_priority = Some("spoiled-first".into());
                })?;
                lay.place(data, HEATING_TOWER, sp_x + 1, y_in_belt - 2, N, "spoilage")?;
                top_ht_right = Some(sp_x + 3);
            } else if burn_spoilage && y_in_belt >= 1 {
                // Incinerate input-belt spoilage in a heating-tower so finite chests never cap at 9,600.
                lay.place_with(data, &spec.inserter, sp_x, y_in_belt, W, "spoilage", |e| {
                    e.filter = Some("spoilage".into());
                    e.spoil_priority = Some("spoiled-first".into());
                })?;
                // On 2-input biochambers (e.g. rocket-fuel-from-jelly, bioplastic) whose in_b
                // drop runs vertically along (sp_x - 1, y_in_belt - 1) right beside the west face
                // of the heating-tower, add a parallel pre-merge spoilage purge inserter so long
                // perishable belts (jelly 4m / yumako-mash 3m) never overwhelm a single drain arm.
                if so_in.len() == 2
                    && sp_x == x_entry + 2
                    && !so_in.iter().any(|(it, _)| it == "spoilage")
                    && !lay.occupied((sp_x, y_in_belt - 1))
                {
                    lay.place_with(data, &spec.inserter, sp_x, y_in_belt - 1, W, "spoilage", |e| {
                        e.filter = Some("spoilage".into());
                        e.spoil_priority = Some("spoiled-first".into());
                    })?;
                }
                let ht_y = (y_in_belt - 2).max(0);
                lay.place(data, HEATING_TOWER, sp_x + 1, ht_y, N, "spoilage")?;
                top_ht_right = Some(sp_x + 3);
            } else {
                lay.place_with(data, &spec.inserter, sp_x, y_in_belt, W, "spoilage", |e| {
                    e.filter = Some("spoilage".into());
                    e.spoil_priority = Some("spoiled-first".into());
                })?;
                lay.place(data, "steel-chest", sp_x + 1, y_in_belt, N, "spoilage")?;
            }
            if y_out_belt >= 0 {
                let px = if bioflux_3in {
                    last + 3
                } else if has_igniter {
                    last + 4
                } else {
                    last + 3
                };
                if !lay.occupied((px, y_out_belt)) {
                    lay.place(data, &spec.pole, px, y_out_belt, N, "power")?;
                }
            }
        }
    }
    let y_out_row = my - 1;
    let y_in_row = my + 3;
    let (y_spoil, y_nut, x_nut);
    let use_bot_ht = burn_spoilage && direct && mx0 >= 1 && fl_in.len() <= 1;
    let y_spoil_bot = if seed_return.is_some() && n >= 2 { my + 7 } else { my + 6 };
    if direct {
        y_spoil = -1;
        y_nut = my + 4;
        if spec.egg_burner {
            lay.place(data, HEATING_TOWER, last + 4, my, N, "spoilage")?;
            x_nut = last + 7;
        } else if use_bot_ht && purge_burnable {
            // Route every biochamber's burnt/spoilage purge under y_nut onto the bottom collector -> heating-tower.
            for &mx in &mxs {
                lay.place(data, belt, mx + 4, my + 1, S, "spoilage")?;
                lay.place(data, belt, mx + 4, my + 2, S, "spoilage")?;
                lay.place_with(data, &ug, mx + 4, my + 3, S, "spoilage", |e| {
                    e.ug = Some("input".into());
                })?;
                lay.place_with(data, &ug, mx + 4, y_spoil_bot - 1, S, "spoilage", |e| {
                    e.ug = Some("output".into());
                })?;
            }
            x_nut = top_ht_right.map_or(last + 5, |r| (r + 1).max(last + 5));
        } else {
            for &mx in &mxs {
                lay.place(data, "steel-chest", mx + 4, my + 1, N, "spoilage")?;
            }
            x_nut = top_ht_right.map_or(last + 5, |r| (r + 1).max(last + 5));
        }
    } else {
        y_spoil = if aq { my + 8 } else { my + 4 };
        y_nut = my + 5;
        let xse = last + 4;
        let spoil_start = if burn_spoilage && mx0 >= 1 && fl_in.len() <= 1 {
            mx0 - 1
        } else {
            mxs[0] + 4
        };
        lay.belt_line(data, belt, &(spoil_start..=xse).map(|x| (x, y_spoil)).collect::<Vec<_>>(), E, "spoilage")?;
        lay.place(data, &spec.inserter, xse + 1, y_spoil, W, "spoilage")?;
        if spec.egg_burner || burn_spoilage {
            lay.place(data, HEATING_TOWER, xse + 2, y_spoil - if aq { 1 } else { 2 }, N, "spoilage")?;
            x_nut = (xse + if aq { 6 } else { 5 }).max(top_ht_right.map_or(0, |r| r + 1));
        } else {
            lay.place(data, "steel-chest", xse + 2, y_spoil, N, "spoilage")?;
            x_nut = (xse + if aq { 4 } else { 3 }).max(top_ht_right.map_or(0, |r| r + 1));
        }
    }
    lay.belt_line(data, belt, &col(x_nut, 0, y_nut), S, "fuel")?;
    lay.belt_line(data, belt, &((mxs[0] + 1..=x_nut).rev()).map(|x| (x, y_nut)).collect::<Vec<_>>(), W, "fuel")?;
    if !aq && mx0 >= 1 && fl_out.is_empty() && fl_in.len() <= 1 && !spec.egg_burner {
        if use_bot_ht && has_igniter {
            // Collect fuel-belt + biochamber spoilage onto y_spoil_bot: keep a 1-stack reserve
            // for the electric cold-start igniter and burn all overflow in a heating-tower.
            lay.place_with(data, &spec.inserter, mx0 + 1, y_nut + 1, N, "spoilage", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            if y_spoil_bot == y_nut + 3 {
                lay.place(data, belt, mx0 + 1, y_nut + 2, S, "spoilage")?;
            }
            lay.belt_line(data, belt, &row(mx0 + 1, x_nut + 4, y_spoil_bot), E, "nutrients-igniter")?;
            if y_spoil_bot == y_nut + 3 {
                lay.place_with(data, &spec.inserter, x_nut + 2, y_nut + 2, S, "nutrients-igniter", |e| {
                    e.filter = Some("spoilage".into());
                    e.spoil_priority = Some("spoiled-first".into());
                })?;
                lay.place_with(data, "steel-chest", x_nut + 2, y_nut + 1, N, "spoilage", |e| {
                    e.bar = Some(1);
                })?;
                lay.place_with(data, &spec.long_inserter, x_nut + 2, my + 3, S, "nutrients-igniter", |e| {
                    e.filter = Some("spoilage".into());
                    e.spoil_priority = Some("spoiled-first".into());
                })?;
            } else {
                lay.place_with(data, &spec.inserter, x_nut + 2, y_nut + 1, S, "nutrients-igniter", |e| {
                    e.filter = Some("spoilage".into());
                    e.spoil_priority = Some("spoiled-first".into());
                })?;
                lay.place_with(data, "steel-chest", x_nut + 2, y_nut, N, "spoilage", |e| {
                    e.bar = Some(1);
                })?;
                lay.place_with(data, &spec.inserter, x_nut + 2, my + 3, S, "nutrients-igniter", |e| {
                    e.filter = Some("spoilage".into());
                    e.spoil_priority = Some("spoiled-first".into());
                })?;
            }
            lay.place_with(data, &spec.inserter, x_nut + 4, y_spoil_bot, W, "spoilage", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            lay.place(data, HEATING_TOWER, x_nut + 5, y_spoil_bot - 2, N, "spoilage")?;
            if !lay.occupied((mx0 - 1, y_nut - 1)) {
                lay.place(data, &spec.pole, mx0 - 1, y_nut - 1, N, "power")?;
            }
        } else if use_bot_ht {
            // Non-igniter direct biochambers: merge fuel-belt + per-machine spoilage into a bottom heating-tower.
            lay.place_with(data, &spec.inserter, mx0 + 1, y_nut + 1, N, "spoilage", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            if y_spoil_bot == y_nut + 3 {
                lay.place(data, belt, mx0 + 1, y_nut + 2, S, "spoilage")?;
            }
            lay.belt_line(data, belt, &row(mx0 + 1, x_nut + 2, y_spoil_bot), E, "spoilage")?;
            lay.place_with(data, &spec.inserter, x_nut + 2, y_spoil_bot, W, "spoilage", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            lay.place(data, HEATING_TOWER, x_nut + 3, y_spoil_bot - 2, N, "spoilage")?;
            if !lay.occupied((mx0 - 1, y_nut - 1)) {
                lay.place(data, &spec.pole, mx0 - 1, y_nut - 1, N, "power")?;
            }
        } else if !direct && burn_spoilage {
            // Non-direct biochambers: feed fuel-belt west-end spoilage north into the shared y_spoil belt -> heating-tower.
            lay.place_with(data, &spec.inserter, mx0, y_nut, E, "spoilage", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            lay.place(data, belt, mx0 - 1, y_nut, N, "spoilage")?;
        } else if has_igniter {
            // Route fuel-belt west-end spoilage back into a 48-stack buffer chest that feeds the
            // electric igniter directly, so spoiled nutrients on the fuel belt never get stranded.
            lay.place_with(data, &spec.inserter, mx0 + 1, y_nut + 1, N, "spoilage", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            lay.belt_line(data, belt, &row(mx0 + 1, x_nut + 3, y_nut + 2), E, "nutrients-igniter")?;
            lay.place_with(data, &spec.inserter, x_nut + 2, y_nut + 1, S, "nutrients-igniter", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            lay.place(data, "steel-chest", x_nut + 2, y_nut, N, "spoilage")?;
            lay.place_with(data, &spec.inserter, x_nut + 2, my + 3, S, "nutrients-igniter", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            lay.place(data, &spec.pole, mx0 - 1, y_nut - 1, N, "power")?;
        } else {
            lay.place_with(data, &spec.inserter, mx0, y_nut, E, "spoilage", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            lay.place(data, "steel-chest", mx0 - 1, y_nut, N, "spoilage")?;
            lay.place(data, &spec.pole, mx0 - 1, y_nut - 1, N, "power")?;
        }
    }
    if has_igniter {
        // Electric cold-start igniter: converts input-belt chest, purge-chest, or fuel-belt
        // spoilage into fresh nutrients directly onto the fuel belt so core Gleba biochambers
        // self-recover from any harvest wave gap or cold start.
        lay.place_with(data, "assembling-machine-2", x_nut + 2, my, N, "nutrients-igniter", |e| {
            e.recipe = Some("nutrients-from-spoilage".into());
        })?;
        lay.place_with(data, &spec.inserter, x_nut + 1, my, W, "nutrients-igniter", |e| {
            e.filter = Some("spoilage".into());
            e.spoil_priority = Some("spoiled-first".into());
        })?;
        if !use_bot_ht {
            lay.place_with(data, &spec.long_inserter, x_nut + 1, my + 1, W, "nutrients-igniter", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
        }
        // Unfiltered output inserter: if nutrients spoil inside the igniter's output slot while
        // the fuel belt is backed up, eject spoilage back onto the fuel-belt return loop instead
        // of deadlocking the igniter in full_output.
        lay.place(data, &spec.inserter, x_nut + 1, my + 2, E, "nutrients-igniter")?;
        if !burn_spoilage && !so_in.is_empty() && y_in_belt == my - 3 {
            // Pull spoiled fruit/mash/jelly/bioflux out of the input-belt spoilage chest across
            // the fuel column directly into the electric igniter.
            lay.place_with(data, &spec.inserter, x_nut - 2, my - 2, N, "nutrients-igniter", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            lay.place(data, belt, x_nut - 2, my - 1, E, "nutrients-igniter")?;
            lay.place_with(data, &ug, x_nut - 1, my - 1, E, "nutrients-igniter", |e| {
                e.ug = Some("input".into());
            })?;
            lay.place_with(data, &ug, x_nut + 1, my - 1, E, "nutrients-igniter", |e| {
                e.ug = Some("output".into());
            })?;
            lay.place(data, belt, x_nut + 2, my - 1, N, "nutrients-igniter")?;
            lay.place(data, belt, x_nut + 2, my - 2, E, "nutrients-igniter")?;
            lay.place(data, belt, x_nut + 3, my - 2, S, "nutrients-igniter")?;
            lay.place_with(data, &spec.inserter, x_nut + 3, my - 1, N, "nutrients-igniter", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
        } else if !burn_spoilage && !so_in.is_empty() && y_in_belt == my - 2 && my >= 5 {
            // Swapped-belt bioflux layout: pull spoilage north across y = my - 4 over the fuel
            // column directly into the electric igniter.
            let chest_x = if bioflux_3in { x_nut - 1 } else { x_nut - 2 };
            lay.place_with(data, &spec.inserter, chest_x, my - 3, S, "nutrients-igniter", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            if !bioflux_3in {
                lay.place(data, belt, x_nut - 2, my - 4, E, "nutrients-igniter")?;
            }
            lay.place_with(data, &ug, x_nut - 1, my - 4, E, "nutrients-igniter", |e| {
                e.ug = Some("input".into());
            })?;
            lay.place_with(data, &ug, x_nut + 1, my - 4, E, "nutrients-igniter", |e| {
                e.ug = Some("output".into());
            })?;
            lay.place(data, belt, x_nut + 2, my - 4, E, "nutrients-igniter")?;
            lay.belt_line(data, belt, &col(x_nut + 3, my - 4, my - 1), S, "nutrients-igniter")?;
            lay.place_with(data, &spec.inserter, x_nut + 3, my - 1, N, "nutrients-igniter", |e| {
                e.filter = Some("spoilage".into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
        }
        lay.place(data, &spec.pole, x_nut + 1, my - 2, N, "power")?;
        lay.place(data, &spec.pole, x_nut + 1, my + 3, N, "power")?;
    }
    lay.ports.push(port("in", "in_nutrients", "nutrients", x_nut, 0, S, nutrients_rate, false));
    if let Some((seed, amount)) = seed_return {
        let seed_row = if has_igniter || n >= 2 { y_nut + 2 } else { y_nut + 1 };
        lay.place_with(data, &spec.long_inserter, mx0, my + 3, N, "seed-return", |e| e.filter = Some(seed.clone()))?;
        lay.belt_line(data, belt, &col(mx0, y_nut + 1, seed_row + 1), S, "seed-return")?;
        if n >= 2 && mx0 >= 2 {
            for &mx in &mxs[1..] {
                lay.place_with(data, &spec.long_inserter, mx, my + 3, N, "seed-return", |e| e.filter = Some(seed.clone()))?;
                if !lay.occupied((mx - 1, y_nut - 1)) {
                    lay.place(data, &spec.pole, mx - 1, y_nut - 1, N, "power")?;
                }
            }
            let run: Vec<Tile> = ((mx0 + 3)..=last).rev().map(|x| (x, y_nut + 1)).collect();
            if !run.is_empty() {
                lay.belt_line(data, belt, &run, W, "seed-return")?;
            }
            lay.place_with(data, &ug, mx0 + 2, y_nut + 1, W, "seed-return", |e| e.ug = Some("input".into()))?;
            lay.place_with(data, &ug, mx0 - 1, y_nut + 1, W, "seed-return", |e| e.ug = Some("output".into()))?;
            lay.place(data, belt, 0, y_nut + 1, S, "seed-return")?;
            lay.belt_line(data, belt, &row(0, mx0, seed_row), E, "seed-return")?;
        }
        lay.ports.push(port("out", "out_seed", seed, mx0, seed_row, S, craft_s * amount * ef.out_mult(), true));
    } else if spec.loop_return && direct {
        if let Some(ms) = &main_so {
            let loop_row = if has_igniter { y_nut + 2 } else { y_nut + 1 };
            lay.place_with(data, &spec.long_inserter, mx0, my + 3, N, "loop-return", |e| e.filter = Some(ms.0.clone()))?;
            lay.belt_line(data, belt, &col(mx0, y_nut + 1, loop_row + 1), S, "loop-return")?;
            lay.ports.push(port("out", "out_loop", &ms.0, mx0, loop_row, S, craft_s * ms.1 * ef.out_mult(), true));
        }
    }
    let (mut conns, rates) = fluid_conns(&fl_in, &fl_out, craft_s, ef.out_mult());
    let mut top_xs: Vec<i64> = Vec::new();
    for &mx in &mxs {
        lay.place_with(data, BIOCHAMBER, mx, my, S, "sa-biochamber", |e| {
            e.recipe = Some(spec.recipe.clone());
            e.modules = mods(spec);
        })?;
        if !so_in.is_empty() {
            let ii = if in_long { &spec.long_inserter } else { &spec.inserter };
            let fresh_in = spec.recipe == "agricultural-science-pack";
            lay.place_with(data, ii, mx + 1, y_in_ins, N, "in", |e| {
                if fresh_in {
                    e.spoil_priority = Some("fresh-first".into());
                }
            })?;
            if so_in.len() >= 2
                && !aq
                && fl_out.is_empty()
                && spec.recipe != "pentapod-egg"
                && !(spec.loop_return && direct)
            {
                // Double input inserter bandwidth for 2-solid Gleba recipes (bioflux, bioplastic,
                // agricultural-science-pack, rocket-fuel-from-jelly, biosulfur).
                lay.place_with(data, ii, mx, y_in_ins, N, "in", |e| {
                    if fresh_in {
                        e.spoil_priority = Some("fresh-first".into());
                    }
                })?;
                if mx == mx0 && mx >= 1 {
                    lay.place(data, &spec.pole, mx - 1, my, N, "power")?;
                }
            }
            if bioflux_3in {
                lay.place(data, ii, mx + 2, y_in_ins, N, "in")?;
            }
        }
        if let Some(ms) = &main_so {
            let io = if out_long { &spec.long_inserter } else { &spec.inserter };
            if bioflux_3in {
                lay.place_with(data, &spec.inserter, mx - 1, my + 1, E, "out", |e| {
                    e.filter = Some(ms.0.clone());
                })?;
            } else {
                lay.place_with(data, io, mx + 2, y_out_ins, S, "out", |e| {
                    e.filter = Some(ms.0.clone());
                    if spec.recipe == "pentapod-egg" {
                        e.spoil_priority = Some("fresh-first".into());
                    }
                })?;
            }
            if spec.recipe == "pentapod-egg" && !aq && y_out_ins >= 0 {
                let er = if out_long { &spec.long_inserter } else { &spec.inserter };
                lay.place_with(data, er, mx, y_out_ins, N, "egg-return", |e| {
                    e.filter = Some("pentapod-egg".into());
                    e.spoil_priority = Some("spoiled-first".into());
                })?;
                if mx == mx0 && mx >= 1 && fl_out.is_empty() {
                    lay.place(data, &spec.pole, mx - 1, my, N, "power")?;
                }
            } else if (spec.loop_return || matches!(spec.recipe.as_str(), "yumako-processing" | "jellynut-processing"))
                && direct
                && y_out_ins >= 0
                && fl_out.is_empty()
            {
                lay.place_with(data, io, mx, y_out_ins, S, "out", |e| e.filter = Some(ms.0.clone()))?;
                if mx >= 1 {
                    lay.place(data, &spec.pole, mx - 1, my, N, "power")?;
                }
            }
            if nutrients_high_out && mx == mx0 {
                // Feed the west half-lane of the north export belt (3 fast-inserters = 6.93/s east)
                // AND route a matching-speed west fast-inserter into out_loop (2.31 + 1.20 = 3.51/s
                // west to fruit processors & bioflux) plus a 1-tile direct self-fueling inserter so
                // 3x pentapod-egg + all downstream rocket-part biochambers stay fully fueled without
                // over-draining bioflux ahead of agricultural-science-pack.
                lay.place_with(data, &spec.inserter, mx - 1, my + 1, E, "out", |e| e.filter = Some(ms.0.clone()))?;
                let west_north: Vec<Tile> = ((y_out_belt + 1)..=(my + 1)).rev().map(|y| (0, y)).collect();
                lay.belt_line(data, belt, &west_north, N, "out")?;
                if spec.loop_return {
                    let loop_row = y_nut + 2;
                    lay.place_with(data, &spec.inserter, mx - 1, my + 2, E, "loop-return", |e| {
                        e.filter = Some(ms.0.clone());
                    })?;
                    lay.belt_line(data, belt, &col(0, my + 2, loop_row), S, "loop-return")?;
                    lay.belt_line(data, belt, &row(0, mx, loop_row), E, "loop-return")?;
                }
                lay.place_with(data, &spec.inserter, mx + 2, y_in_row, N, "fuel", |e| e.filter = Some("nutrients".into()))?;
            }
        }
        let fi = if direct { &spec.inserter } else { &spec.long_inserter };
        lay.place(data, fi, mx + 1, y_in_row, S, "fuel")?;
        if !purge.is_empty() {
            let pf = purge.clone();
            lay.place_with(data, &spec.inserter, mx + 3, my + 1, W, "spoilage", |e| {
                if pf.len() == 1 {
                    e.filter = Some(pf[0].clone());
                } else {
                    e.filters = Some(pf.clone());
                }
                e.spoil_priority = Some("spoiled-first".into());
            })?;
        }
        if !direct {
            if aq {
                lay.place(data, belt, mx + 4, my + 1, S, "spoilage")?;
                lay.place_with(data, &ug, mx + 4, my + 2, S, "spoilage", |e| e.ug = Some("input".into()))?;
                lay.place_with(data, &ug, mx + 4, y_spoil - 1, S, "spoilage", |e| e.ug = Some("output".into()))?;
            } else {
                lay.belt_line(data, belt, &col(mx + 4, my + 1, y_spoil), S, "spoilage")?;
            }
        }
        if !fl_in.is_empty() {
            conns.get_mut(&fl_in[0].0).unwrap().push((mx + 2, y_in_row));
        }
        if fl_in.len() >= 2 {
            conns.get_mut(&fl_in[1].0).unwrap().push((mx, y_in_row));
        }
        if !fl_out.is_empty() {
            let r0 = fluid_role(&fl_out[0].0);
            lay.place(data, PIPE, mx, y_out_row, N, &r0)?;
            if aq {
                lay.place(data, PIPE, mx - 1, y_out_row, N, &r0)?;
                lay.place(data, PTG, mx - 1, my, N, &r0)?;
                lay.place(data, PTG, mx - 1, my + 2, S, &r0)?;
            } else {
                for y in y_out_row..y_in_row {
                    lay.place(data, PIPE, mx - 1, y, N, &r0)?;
                }
            }
            conns.get_mut(&fl_out[0].0).unwrap().push((mx - 1, y_in_row));
        }
        if fl_out.len() >= 2 {
            let r1 = fluid_role(&fl_out[1].0);
            lay.place(data, PTG, mx + 2, y_out_row, S, &r1)?;
            lay.place(data, PTG, mx + 2, 1, N, &r1)?;
            top_xs.push(mx + 2);
        }
        lay.place(data, &spec.pole, mx + 3, if aq { my + 2 } else { my }, N, "power")?;
    }
    let top_name = if fl_out.len() >= 2 { Some(fl_out[1].0.clone()) } else { None };
    let mut south: Vec<String> = fl_in.iter().map(|x| x.0.clone()).collect();
    for (f, _) in &fl_out {
        if Some(f) != top_name.as_ref() && !south.contains(f) {
            south.push(f.clone());
        }
    }
    let h0 = if aq {
        my + 10
    } else if use_bot_ht {
        y_spoil_bot + 2
    } else if has_igniter {
        y_nut + 4
    } else {
        y_nut + 2
    };
    let x_f_end = if aq {
        x_nut + 2
    } else if use_bot_ht && has_igniter {
        x_nut + 8
    } else if use_bot_ht {
        x_nut + 6
    } else if has_igniter {
        x_nut + 5
    } else {
        x_nut + 1
    };
    let outs: HashSet<String> = fl_out.iter().map(|x| x.0.clone()).collect();
    let y_bot = route_south_headers(&mut lay, data, &south, &conns, h0, x_f_end, &rates, &outs, spec.aquilo_heat)?;
    if let Some(tn) = &top_name {
        if !top_xs.is_empty() {
            top_header(&mut lay, data, tn, &top_xs, x_f_end + 2 * south.len() as i64 + 2, y_bot, *rates.get(tn).unwrap_or(&0.0))?;
        }
    }
    ensure_connected_power(&mut lay, data, &spec.pole)?;
    if spec.aquilo_heat {
        lay = add_heat_pipes(&lay, data)?;
    }
    let (w, h) = lay.size();
    info_set(
        &mut lay,
        json!({"kind": "sa_biochamber", "recipe": spec.recipe, "machine": BIOCHAMBER, "machines": n, "rate": craft_s * main_amt * ef.out_mult(),
            "nutrients_rate": py_round(nutrients_rate, 3), "egg_burner": spec.egg_burner, "width": w, "height": h}),
    );
    Ok(lay)
}

/// 5×5 低温厂产线（aquilo_heat 默认由调用方传 true）。
pub fn build_cryogenic_row(spec: &SaSpec, data: &GameData) -> Result<Layout> {
    spec.validate()?;
    let (so_in, fl_in, so_out, fl_out, rtime) = recipe_io(&spec.recipe, data)?;
    check_machine_recipe(CRYO, &spec.recipe, data)?;
    if so_in.len() > 6 {
        return Err(sa_err(format!("{} 需要 {} 种固体输入，低温厂模板最多 6 种", spec.recipe, so_in.len())));
    }
    if fl_in.len() > 3 || fl_out.len() > 3 {
        return Err(sa_err(format!("{} 流体口超限（低温厂最多 3 入 3 出）", spec.recipe)));
    }
    let mut lay = Layout { name: format!("cryo:{}", spec.recipe), ..Default::default() };
    let belt = spec.belt.as_str();
    let ug = data.underground_for(belt)?;
    let n = spec.machines;
    let aq = spec.aquilo_heat;
    let s1: Vec<Amt> = so_in.iter().take(2).cloned().collect();
    let s2: Vec<Amt> = so_in.iter().skip(2).take(2).cloned().collect();
    let s3: Vec<Amt> = so_in.iter().skip(4).take(2).cloned().collect();
    let use_b = spec.beacons && !spec.beacon_modules.is_empty() && s2.is_empty() && s3.is_empty();
    let has_out = !so_out.is_empty();
    let has_fo = !fl_out.is_empty();
    let aq_wide = aq && n >= 2 && !s1.is_empty() && has_out;
    let ped = if fl_out.len() >= 3 || aq_wide { 6 } else { 5 };
    let pitch = if fl_out.len() >= 3 || aq_wide { 8 } else if has_fo || aq { 7 } else { 5 };
    let (x_entry, mx0) = if s1.is_empty() && !has_out {
        (0, if has_fo { 2 } else if aq { 1 } else { 0 })
    } else if !has_out && s1.len() == 1 {
        (if has_fo { 1 } else { 0 }, if has_fo { 2 } else if aq { 1 } else { 0 })
    } else if s1.is_empty() && has_out {
        (0, if has_fo { 2 } else { 1 })
    } else if s1.len() == 1 && has_out {
        (1, if aq || has_fo { 3 } else { 2 })
    } else {
        (if has_out { 3 } else { 2 }, if has_out && has_fo { 4 } else if has_out || has_fo { 3 } else { 2 })
    };
    let mxs: Vec<i64> = (0..n).map(|k| mx0 + pitch * k).collect();
    let last = *mxs.last().unwrap();
    let (y_in_belt, y_out_belt, y_in_ins, y_out_ins, my);
    if fl_out.len() < 2 && s1.is_empty() && !has_out {
        (y_in_belt, y_out_belt, y_in_ins, y_out_ins) = (-1, -1, -1, -1);
        my = if has_fo { 2 } else if aq { 1 } else { 0 };
    } else if fl_out.len() < 2 && s1.len() == 1 && !has_out {
        (y_in_belt, y_in_ins, y_out_belt, y_out_ins, my) = (1, 3, -1, -1, 4);
    } else if fl_out.len() < 2 && s1.len() == 2 && !has_out {
        (y_in_belt, y_in_ins, y_out_belt, y_out_ins, my) = (2, 4, -1, -1, 5);
    } else if fl_out.len() < 2 && s1.is_empty() && has_out {
        (y_in_belt, y_in_ins, y_out_belt, y_out_ins, my) = (-1, -1, 1, 3, 4);
    } else if fl_out.len() < 2 && s1.len() == 1 && has_out && !aq {
        (y_in_belt, y_out_belt, y_in_ins, y_out_ins, my) = (1, 2, 3, 4, 5);
    } else {
        (y_in_belt, y_out_belt, y_in_ins, y_out_ins, my) = (2, 3, 4, 5, 6);
    }
    let ef = spec.effect(data, CRYO)?;
    let spd = data.machine_of(CRYO).map(|m| m.speed).unwrap_or(2.0);
    let cpm = spd * ef.speed_mult() / rtime;
    let main_amt = if has_out { so_out[0].1 } else { fl_out[0].1 };
    let craft_s = (spec.rate / (main_amt * ef.out_mult()).max(1e-9)).min(n as f64 * cpm);
    if has_out {
        let odx = if fl_out.len() >= 3 { 3 } else { 4 };
        place_north_out_belt(&mut lay, data, belt, &ug, last + odx, y_out_belt, aq && !s1.is_empty() && x_entry >= 3)?;
        lay.ports.push(port("out", "out", &so_out[0].0, 0, 0, N, craft_s * so_out[0].1 * ef.out_mult(), false));
    }
    if !s1.is_empty() {
        place_two_lane_entry(&mut lay, data, belt, &s1, x_entry, y_in_belt, craft_s, "in")?;
        lay.belt_line(data, belt, &row(x_entry, last + 3, y_in_belt), E, "in")?;
    }
    let y_drop = my + 5;
    let dual = aq && !s2.is_empty() && !s3.is_empty();
    let y_s2 = if dual { my + 7 } else { my + 6 };
    let y_s3 = if dual { my + 8 } else { my + 7 };
    let x_s2 = last + ped + if s2.len() == 2 { 2 } else { 1 };
    if !s2.is_empty() {
        if my >= 5 {
            place_two_lane_entry(&mut lay, data, belt, &s2, x_s2, 4, craft_s, "in2")?;
            let yo = (my + 4).min(9);
            lay.place_with(data, &ug, x_s2, 4, S, "in", |e| e.ug = Some("input".into()))?;
            lay.place_with(data, &ug, x_s2, yo, S, "in", |e| e.ug = Some("output".into()))?;
            lay.belt_line(data, belt, &col(x_s2, yo + 1, y_s2), S, "in")?;
        } else {
            place_two_lane_entry(&mut lay, data, belt, &s2, x_s2, y_s2, craft_s, "in2")?;
        }
        lay.belt_line(data, belt, &row_rev(x_s2, mxs[0] + 1, y_s2), W, "in")?;
    }
    let two = s2.len() == 2 || s3.len() == 2;
    let x_s3 = x_s2 + if aq && two { 4 } else if two { 3 } else { 2 };
    if !s3.is_empty() {
        place_two_lane_entry(&mut lay, data, belt, &s3, x_s3, y_s3, craft_s, "in3")?;
        lay.belt_line(data, belt, &row_rev(x_s3, mxs[0] + 3, y_s3), W, "in")?;
    }
    let (mut conns, rates) = fluid_conns(&fl_in, &fl_out, craft_s, ef.out_mult());
    let mut mid_xs: Vec<i64> = Vec::new();
    for &mx in &mxs {
        lay.place_with(data, CRYO, mx, my, N, "sa-cryo", |e| {
            e.recipe = Some(spec.recipe.clone());
            e.modules = mods(spec);
        })?;
        if !s1.is_empty() {
            lay.place(data, &spec.long_inserter, mx + 2, y_in_ins, N, "in")?;
        }
        if has_out {
            let primary_ox = if fl_out.len() >= 3 { mx + 3 } else { mx + 4 };
            lay.place(data, &spec.long_inserter, primary_ox, y_out_ins, S, "out")?;
            let out_per_machine = craft_s * so_out[0].1 * ef.out_mult() / n as f64;
            let want_arms = ((out_per_machine / 1.05).ceil() as usize).clamp(1, 3);
            let mut placed_arms = 1usize;
            for ox in [mx + 3, mx + 2, mx + 1] {
                if placed_arms >= want_arms {
                    break;
                }
                if ox == primary_ox || lay.occupied((ox, y_out_ins)) {
                    continue;
                }
                // Avoid colliding with mid_xs top fluid pipe when 2+ fluid outputs exist.
                if fl_out.len() >= 2 && ox == mx + 2 {
                    continue;
                }
                lay.place(data, &spec.long_inserter, ox, y_out_ins, S, "out")?;
                placed_arms += 1;
            }
        }
        if !s2.is_empty() {
            lay.place(data, if dual { &spec.long_inserter } else { &spec.inserter }, mx + 1, y_drop, S, "in")?;
        }
        if !s3.is_empty() {
            lay.place(data, &spec.long_inserter, mx + 3, if dual { my + 6 } else { y_drop }, S, "in")?;
        }
        if use_b {
            lay.place_with(data, BEACON, mx + 1, my + 6, N, "beacon", |e| e.modules = Some(spec.beacon_modules.clone()))?;
        }
        // Factorio 2.0+ maps 2-fluid-input recipes on the 3-port cryogenic-plant
        // symmetrically to the outer input ports (`mx + 0` and `mx + 4`), skipping
        // the center port (`mx + 2`).
        let in_dxs: &[i64] = match fl_in.len() {
            1 => &[0],
            2 => &[0, 4],
            _ => &[0, 2, 4],
        };
        for (i, &dx) in in_dxs.iter().enumerate() {
            if fl_in.len() > i {
                conns.get_mut(&fl_in[i].0).unwrap().push((mx + dx, y_drop));
            }
        }
        if !fl_out.is_empty() {
            let r0 = fluid_role(&fl_out[0].0);
            lay.place(data, PIPE, mx, my - 1, N, &r0)?;
            lay.place(data, PIPE, mx - 1, my - 1, N, &r0)?;
            lay.place(data, PTG, mx - 1, my, N, &r0)?;
            lay.place(data, PTG, mx - 1, my + 4, S, &r0)?;
            conns.get_mut(&fl_out[0].0).unwrap().push((mx - 1, y_drop));
        }
        if fl_out.len() >= 2 {
            let r1 = fluid_role(&fl_out[1].0);
            lay.place(data, PTG, mx + 2, my - 1, S, &r1)?;
            lay.place(data, PTG, mx + 2, 1, N, &r1)?;
            mid_xs.push(mx + 2);
        }
        if fl_out.len() >= 3 {
            let r2 = fluid_role(&fl_out[2].0);
            lay.place(data, PIPE, mx + 4, my - 1, N, &r2)?;
            lay.place(data, PIPE, mx + 5, my - 1, N, &r2)?;
            lay.place(data, PTG, mx + 5, my, N, &r2)?;
            lay.place(data, PTG, mx + 5, my + 4, S, &r2)?;
            conns.get_mut(&fl_out[2].0).unwrap().push((mx + 5, y_drop));
        }
        let pyt = if fl_out.len() >= 2 || my <= 4 { 0 } else { 1 };
        if !lay.occupied((mx + 3, pyt)) {
            lay.place(data, &spec.pole, mx + 3, pyt, N, "power")?;
        }
        if aq_wide && !lay.occupied((mx + ped, my + 1)) {
            lay.place(data, &spec.pole, mx + ped, my + 1, N, "power")?;
        }
        if aq && use_b {
            if !lay.occupied((mx + 4, my + 6)) {
                lay.place(data, &spec.pole, mx + 4, my + 6, N, "power")?;
            }
        } else {
            let spy = if !s3.is_empty() { y_s3 + 1 } else if aq && !s2.is_empty() { y_s2 + 1 } else { y_drop };
            if !lay.occupied((mx + 3, spy)) {
                lay.place(data, &spec.pole, mx + 3, spy, N, "power")?;
            }
        }
    }
    if mxs[0] >= 2 && mxs.len() >= 2 && !lay.occupied((mxs[0] - 2, my + 1)) {
        lay.place(data, &spec.pole, mxs[0] - 2, my + 1, N, "power")?;
    }
    let mid_name = if fl_out.len() >= 2 { Some(fl_out[1].0.clone()) } else { None };
    let mut south: Vec<String> = fl_in.iter().map(|x| x.0.clone()).collect();
    for (f, _) in &fl_out {
        if Some(f) != mid_name.as_ref() && !south.contains(f) {
            south.push(f.clone());
        }
    }
    let h0 = if dual {
        my + 11
    } else if use_b || !s3.is_empty() {
        my + if aq { 10 } else { 9 }
    } else if !s2.is_empty() {
        my + if aq { 9 } else { 8 }
    } else {
        my + if aq && n >= 2 { 8 } else if aq { 7 } else { 6 }
    };
    let x_f_end = if !s3.is_empty() { x_s3 + 2 } else if !s2.is_empty() { x_s2 + 2 } else { last + ped + 1 };
    let outs: HashSet<String> = fl_out.iter().map(|x| x.0.clone()).collect();
    let y_bot = route_south_headers(&mut lay, data, &south, &conns, h0, x_f_end, &rates, &outs, spec.aquilo_heat)?;
    if let Some(mn) = &mid_name {
        if !mid_xs.is_empty() {
            top_header(&mut lay, data, mn, &mid_xs, x_f_end + 2 * south.len() as i64 + 2, y_bot, *rates.get(mn).unwrap_or(&0.0))?;
        }
    }
    ensure_connected_power(&mut lay, data, &spec.pole)?;
    if spec.aquilo_heat {
        lay = add_heat_pipes(&lay, data)?;
    }
    let (w, h) = lay.size();
    info_set(&mut lay, json!({"kind": "sa_cryo", "recipe": spec.recipe, "machine": CRYO, "machines": n, "rate": craft_s * main_amt * ef.out_mult(), "width": w, "height": h}));
    Ok(lay)
}

/// 3×3 化工厂（纯固体→流体，如 ice-melting）产线。
pub fn build_chem_fluid_row(spec: &SaSpec, data: &GameData) -> Result<Layout> {
    spec.validate()?;
    let (so_in, fl_in, so_out, fl_out, rtime) = recipe_io(&spec.recipe, data)?;
    check_machine_recipe("chemical-plant", &spec.recipe, data)?;
    if so_in.len() > 2 || fl_in.len() > 2 || fl_out.len() != 1 || !so_out.is_empty() {
        return Err(sa_err(format!("{} 不符合纯固体→单流体化工厂模板", spec.recipe)));
    }
    let mut lay = Layout { name: format!("chem_fluid:{}", spec.recipe), ..Default::default() };
    let belt = spec.belt.as_str();
    let n = spec.machines;
    let aq = spec.aquilo_heat;
    let has_fi = !fl_in.is_empty();
    let pitch = if !has_fi { 4 } else if fl_in.len() == 1 { 5 } else { 6 };
    let aq_long = aq && has_fi && !so_in.is_empty();
    let (x_entry, mx0, y_in_belt, my);
    if so_in.is_empty() {
        x_entry = 0;
        mx0 = if has_fi { if aq { 2 } else { 1 } } else if aq { 1 } else { 0 };
        y_in_belt = -1;
        my = if aq && has_fi { 4 } else if has_fi { 1 } else { 0 };
    } else if so_in.len() == 1 {
        x_entry = if has_fi || aq { 1 } else { 0 };
        mx0 = if has_fi { if aq { 2 } else { 1 } } else if aq { 1 } else { 0 };
        my = if aq_long { 4 } else { 3 };
        y_in_belt = 1;
    } else {
        x_entry = if has_fi || aq { 2 } else { 1 };
        mx0 = 2;
        y_in_belt = 2;
        my = if aq_long { 5 } else { 4 };
    }
    let mxs: Vec<i64> = (0..n).map(|k| mx0 + pitch * k).collect();
    let last = *mxs.last().unwrap();
    let ef = data.effect(&spec.modules, Some("chemical-plant"), Some(&spec.recipe), &[], None, 0)?;
    let spd = data.machine_of("chemical-plant").map(|m| m.speed).unwrap_or(1.0);
    let craft_s = (spec.rate / (fl_out[0].1 * ef.out_mult()).max(1e-9)).min(n as f64 * spd * ef.speed_mult() / rtime);
    if !so_in.is_empty() {
        place_two_lane_entry(&mut lay, data, belt, &so_in, x_entry, y_in_belt, craft_s, "in")?;
        lay.belt_line(data, belt, &row(x_entry, last + 2, y_in_belt), E, "in")?;
    }
    let mut conns: IndexMap<String, Vec<Tile>> = IndexMap::new();
    conns.insert(fl_out[0].0.clone(), vec![]);
    for (f, _) in &fl_in {
        conns.entry(f.clone()).or_default();
    }
    let mut rates: IndexMap<String, f64> = IndexMap::new();
    rates.insert(fl_out[0].0.clone(), craft_s * fl_out[0].1 * ef.out_mult());
    for (f, a) in &fl_in {
        rates.insert(f.clone(), craft_s * a);
    }
    let pdx = if fl_in.len() == 2 { 4 } else { 3 };
    let y_drop = my + 3;
    for &mx in &mxs {
        lay.place_with(data, "chemical-plant", mx, my, N, "chem-fluid", |e| {
            e.recipe = Some(spec.recipe.clone());
            e.modules = mods(spec);
        })?;
        if !so_in.is_empty() {
            lay.place(data, if aq_long { "long-handed-inserter" } else { &spec.inserter }, mx + 1, my - 1, N, "in")?;
        }
        conns.get_mut(&fl_out[0].0).unwrap().push((mx, y_drop));
        if !fl_in.is_empty() {
            let r0 = fluid_role(&fl_in[0].0);
            lay.place(data, PIPE, mx, my - 1, N, &r0)?;
            lay.place(data, PIPE, mx - 1, my - 1, N, &r0)?;
            for y in my..y_drop {
                lay.place(data, PIPE, mx - 1, y, N, &r0)?;
            }
            conns.get_mut(&fl_in[0].0).unwrap().push((mx - 1, y_drop));
        }
        if fl_in.len() >= 2 {
            let r1 = fluid_role(&fl_in[1].0);
            lay.place(data, PIPE, mx + 2, my - 1, N, &r1)?;
            lay.place(data, PIPE, mx + 3, my - 1, N, &r1)?;
            for y in my..y_drop {
                lay.place(data, PIPE, mx + 3, y, N, &r1)?;
            }
            conns.get_mut(&fl_in[1].0).unwrap().push((mx + 3, y_drop));
        }
        if aq {
            let py = if my <= 2 { 0 } else { 1 };
            if !lay.occupied((mx + pdx, py)) {
                lay.place(data, &spec.pole, mx + pdx, py, N, "power")?;
            }
        } else {
            lay.place(data, &spec.pole, mx + pdx, my + 1, N, "power")?;
        }
    }
    if aq && n >= 2 && mxs[0] >= 1 {
        let py = if my <= 2 { 0 } else { 1 };
        if !lay.occupied((mxs[0] - 1, py)) {
            lay.place(data, &spec.pole, mxs[0] - 1, py, N, "power")?;
        }
    }
    let fin: HashSet<String> = fl_in.iter().map(|x| x.0.clone()).collect();
    let mut order: Vec<String> = fl_in.iter().map(|x| x.0.clone()).collect();
    order.extend(fl_out.iter().filter(|x| !fin.contains(&x.0)).map(|x| x.0.clone()));
    let h0 = if aq && (n >= 2 || order.len() >= 2) { my + 6 } else { my + 4 };
    let x_f_end = last + if !aq || (n == 1 && order.len() == 1) { pdx } else { pdx + 1 };
    let outs: HashSet<String> = [fl_out[0].0.clone()].into_iter().collect();
    route_south_headers(&mut lay, data, &order, &conns, h0, x_f_end, &rates, &outs, spec.aquilo_heat)?;
    ensure_connected_power(&mut lay, data, &spec.pole)?;
    if spec.aquilo_heat {
        lay = add_heat_pipes(&lay, data)?;
    }
    let (w, h) = lay.size();
    info_set(&mut lay, json!({"kind": "sa_chem_fluid", "recipe": spec.recipe, "machine": "chemical-plant", "machines": n, "rate": craft_s * fl_out[0].1 * ef.out_mult(), "width": w, "height": h}));
    Ok(lay)
}

pub fn _unused(_: IndexSet<i64>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::templates::fluids::check_sa_fluids;

    #[test]
    fn emp_fulgora_recipes_do_not_sideload_s1_into_s2_and_flow_cleanly() {
        let data = crate::rules::gamedata::bundled_space_age();
        for recipe in ["superconductor", "supercapacitor", "electromagnetic-science-pack"] {
            let mut spec = SaSpec::new(recipe);
            spec.machines = 1;
            spec.rate = 0.08;
            let layout = build_emp_row(&spec, &data).unwrap_or_else(|e| panic!("{recipe}: {e}"));
            assert!(layout.collisions().is_empty(), "{recipe} collisions: {:?}", layout.collisions());
            let power = check_power(&layout, &data, &[]);
            assert_eq!(power.components, 1, "{recipe} power components");
            assert!(power.unpowered.is_empty(), "{recipe} unpowered: {:?}", power.unpowered);
            let fl = check_sa_fluids(&layout.entities, &data, false);
            assert!(fl.ok(), "{recipe} fluid issues: {:?}", fl);

            // Ensure no east-facing belt on s1 points directly into a south-going s2 belt.
            let belts: HashMap<Tile, i64> = layout
                .entities
                .iter()
                .filter(|e| e.name == spec.belt)
                .map(|e| ((e.x, e.y), e.d))
                .collect();
            for (&(x, y), &d) in &belts {
                if d == E && y >= 2 {
                    if let Some(&nd) = belts.get(&(x + 1, y)) {
                        assert_ne!(
                            nd, S,
                            "{recipe}: east belt ({x},{y}) side-loads into south belt ({},{y})",
                            x + 1
                        );
                    }
                }
            }

            let flow = simulate_flow(&layout, &data, None);
            assert!(flow.issues.is_empty(), "{recipe} flow issues: {:?}", flow.issues);
            let out = flow.port_items.get("out").cloned().unwrap_or_default();
            assert!(out.contains(&recipe.to_string()), "{recipe} out port missing product: {out:?}");
        }
    }

    #[test]
    fn fast_machines_get_enough_inserters_for_the_rate() {
        let data = crate::rules::gamedata::bundled_space_age();
        type Row = fn(&SaSpec, &GameData) -> Result<Layout>;
        let count = |recipe: &str, machine: &str, row: Row, machines: i64, rate: f64| {
            let mut spec = SaSpec::new(recipe);
            (spec.machines, spec.rate) = (machines, rate);
            machines_for_arms(&spec, machine, &data, row).unwrap()
        };
        // Two long-handed inserters bring 2.4 items per second, one fast inserter takes 2.4 away.
        for (recipe, rate, want) in [
            ("electronic-circuit", 0.9, 1), ("electronic-circuit", 2.0, 3), ("electronic-circuit", 6.0, 7),
            ("copper-cable", 2.4, 1), ("copper-cable", 12.0, 5),
            ("processing-unit", 0.15, 1), ("processing-unit", 0.3, 2), ("superconductor", 1.2, 1),
        ] {
            assert_eq!(count(recipe, EMP, build_emp_row, 1, rate), want, "{recipe} at {rate}/s");
        }
        assert_eq!(count("copper-cable", EMP, build_emp_row, 9, 12.0), 9, "never fewer than the recipe time needs");
        assert_eq!(count("plastic-bar", CRYO, build_cryogenic_row, 1, 1.0), 1);
        assert_eq!(count("plastic-bar", CRYO, build_cryogenic_row, 1, 4.0), 2);

        // Every recipe these rows can hold: each belt of ingredients has its own inserters.
        let mut checked = 0;
        for (machine, row) in [(EMP, build_emp_row as Row), (CRYO, build_cryogenic_row), ("chemical-plant", build_chem_fluid_row)] {
            for recipe in data.recipes.keys() {
                for aquilo in [false, true] {
                    let mut spec = SaSpec::new(recipe);
                    (spec.rate, spec.aquilo_heat) = (0.0001, aquilo);
                    if check_machine_recipe(machine, recipe, &data).is_err() || row(&spec, &data).is_err() {
                        continue;
                    }
                    assert_eq!(machines_for_arms(&spec, machine, &data, row).unwrap(), 1, "{machine} {recipe}");
                    checked += 1;
                }
            }
        }
        assert!(checked > 60, "{checked}");

        let mut spec = SaSpec::new("electronic-circuit");
        (spec.machines, spec.rate) = (3, 2.0);
        let layout = build_emp_row(&spec, &data).unwrap();
        assert!(layout.collisions().is_empty(), "{:?}", layout.collisions());
        assert!((layout.info["rate"].as_f64().unwrap() - 2.0).abs() < 1e-9);
        let flow = simulate_flow(&layout, &data, None);
        assert!(flow.issues.is_empty(), "{:?}", flow.issues);
    }

    #[test]
    fn casting_row_loads_both_sides_when_one_cannot_carry_the_rate() {
        let data = crate::rules::gamedata::bundled_space_age();
        let spec = |machines, rate, belt: &str| {
            let mut spec = SaSpec::new("casting-copper-cable");
            (spec.machines, spec.rate, spec.belt) = (machines, rate, belt.into());
            spec
        };
        let fast = "fast-transport-belt";
        // 7.2/s for the three inserters of one foundry, 15/s for one side of a fast belt.
        for (machines, rate, belt, want) in [
            (1, 7.0, fast, 1), (1, 8.0, fast, 2), (2, 14.0, fast, 2), (2, 19.17, fast, 3), (3, 14.0, "transport-belt", 4),
        ] {
            assert_eq!(foundries_for_output(&spec(machines, rate, belt), &data).unwrap(), want, "{machines} at {rate}/s");
        }
        let mut lava = SaSpec::new("molten-iron-from-lava");
        (lava.rate, lava.target) = (125.0, Some("molten-iron".into()));
        assert_eq!(foundries_for_output(&lava, &data).unwrap(), 1);
        for (machines, rate, both) in [(2, 14.0, false), (2, 16.0, true), (3, 19.17, true), (4, 28.0, true)] {
            let machines = foundries_for_output(&spec(machines, rate, fast), &data).unwrap();
            let layout = build_foundry_row(&spec(machines, rate, fast), &data).unwrap();
            assert!(layout.collisions().is_empty(), "{:?}", layout.collisions());
            let power = check_power(&layout, &data, &[]);
            assert!(power.components == 1 && power.unpowered.is_empty(), "{:?}", power.unpowered);
            let fluids = check_sa_fluids(&layout.entities, &data, false);
            assert!(fluids.ok(), "{fluids:?}");
            let flow = simulate_flow(&layout, &data, None);
            assert!(flow.issues.is_empty(), "{:?}", flow.issues);

            let belts: HashMap<Tile, i64> = layout.entities.iter().filter(|e| e.name == fast).map(|e| (e.tile(), e.d)).collect();
            let joins: Vec<_> = belts.iter().filter(|(&(x, y), &d)| {
                d == W && belts.get(&(x + 1, y)) == Some(&W) && belts.get(&(x, y + 1)) == Some(&N)
            }).map(|(&at, _)| at).collect();
            assert_eq!(joins.len(), usize::from(both), "{machines} at {rate}/s");
            for (x, y) in joins {
                assert_eq!(belts.get(&(x + 2, y)), Some(&S), "nothing may feed the tile behind the join");
                let west = layout.entities.iter().filter(|e| e.name == FOUNDRY && e.x < x).count() as i64;
                assert_eq!(west, machines - machines / 2);
            }
        }
    }

    #[test]
    fn aquilo_high_rate_cryo_recipes_scale_output_inserters_cleanly() {
        let data = crate::rules::gamedata::bundled_space_age();
        for (recipe, rate) in [
            ("ammoniacal-solution-separation", 2.2),
            ("solid-fuel-from-ammonia", 2.2),
        ] {
            let mut spec = SaSpec::new(recipe);
            spec.machines = 1;
            spec.rate = rate;
            spec.aquilo_heat = true;
            let layout = build_cryogenic_row(&spec, &data).unwrap_or_else(|e| panic!("{recipe}: {e}"));
            assert!(layout.collisions().is_empty(), "{recipe}: {:?}", layout.collisions());
            let power = check_power(&layout, &data, &[]);
            assert_eq!(power.components, 1, "{recipe} power components");
            assert!(power.unpowered.is_empty(), "{recipe} unpowered: {:?}", power.unpowered);
            let fl = check_sa_fluids(&layout.entities, &data, true);
            assert!(fl.ok(), "{recipe} fluids: {:?}", fl);
            assert_eq!(layout.info["unheated"], json!(0), "{recipe} unheated");
            assert_eq!(layout.info["heat_components"], json!(1), "{recipe} heat components");
            let out_arms = layout
                .entities
                .iter()
                .filter(|e| e.name == spec.long_inserter && e.role == "out")
                .count();
            assert!(out_arms >= 2, "{recipe} rate={rate} expected >=2 output inserters, got {out_arms}");
        }
    }

    #[test]
    fn cryogenic_two_fluid_inputs_use_outer_ports_0_and_4() {
        let data = crate::rules::gamedata::bundled_space_age();
        for recipe in ["solid-fuel-from-ammonia", "fluoroketone", "lithium"] {
            let mut spec = SaSpec::new(recipe);
            spec.machines = 2;
            spec.rate = 1.0;
            spec.aquilo_heat = true;
            let layout = build_cryogenic_row(&spec, &data).unwrap_or_else(|e| panic!("{recipe}: {e}"));
            assert!(layout.collisions().is_empty(), "{recipe}: {:?}", layout.collisions());
            assert!(check_power(&layout, &data, &[]).ok(), "{recipe} power");
            let fl = check_sa_fluids(&layout.entities, &data, true);
            assert!(fl.ok(), "{recipe} fluids: {:?}", fl);
            assert_eq!(layout.info["unheated"], json!(0), "{recipe} unheated");
            assert_eq!(layout.info["heat_components"], json!(1), "{recipe} heat components");
            for plant in layout.entities.iter().filter(|e| e.name == CRYO) {
                let y_drop = plant.y + 5;
                let has_pipe = |x: i64| {
                    layout
                        .entities
                        .iter()
                        .any(|e| matches!(e.name.as_str(), PIPE | PTG) && e.x == x && e.y == y_drop)
                };
                assert!(has_pipe(plant.x), "{recipe}: expected fluid input 0 at mx+0 ({}, {y_drop})", plant.x);
                assert!(has_pipe(plant.x + 4), "{recipe}: expected fluid input 1 at mx+4 ({}, {y_drop})", plant.x + 4);
                assert!(!has_pipe(plant.x + 2), "{recipe}: center port mx+2 must stay unused for 2-fluid cryo recipe");
            }
        }
    }

    #[test]
    fn offshore_pump_anchors_shoreline_aquilo_heat_routing() {
        let data = crate::rules::gamedata::bundled_space_age();
        assert!(
            entity_heating_kw("offshore-pump", &data) >= 50.0,
            "offshore-pump must stay in heating_kw_table so Aquilo heat-pipes anchor to shoreline outlet pipes"
        );
    }

    #[test]
    fn gleba_nutrients_biochamber_has_electric_spoilage_igniter_and_full_cap() {
        let data = crate::rules::gamedata::bundled_space_age();
        for pole in ["small-electric-pole", "medium-electric-pole"] {
            let mut spec = SaSpec::new("nutrients-from-bioflux");
            spec.machines = 1;
            spec.rate = 6.667;
            spec.belt = "fast-transport-belt".into();
            spec.pole = pole.into();
            spec.loop_return = true;
            let layout = build_biochamber_row(&spec, &data).unwrap();
            assert!(layout.collisions().is_empty(), "{pole} collisions: {:?}", layout.collisions());
            let power = check_power(&layout, &data, &[]);
            assert_eq!(power.components, 1, "{pole} power components");
            assert!(power.unpowered.is_empty(), "{pole} unpowered: {:?}", power.unpowered);
            let flow = simulate_flow(&layout, &data, None);
            assert!(flow.issues.is_empty(), "{pole} flow issues: {:?}", flow.issues);
            assert!(
                layout.entities.iter().any(|e| {
                    e.name == "assembling-machine-2"
                        && e.recipe.as_deref() == Some("nutrients-from-spoilage")
                }),
                "{pole} missing electric nutrients-from-spoilage igniter"
            );
            let out_port = layout.ports.iter().find(|p| p.name == "out").unwrap();
            assert!((out_port.rate - 12.0).abs() < 1e-6, "expected unified-lane cap 12.0, got {}", out_port.rate);
            let nut_outs = layout.entities.iter().filter(|e| e.role == "out" && e.name == "fast-inserter").count();
            assert_eq!(nut_outs, 3, "{pole} expected 3 fast-inserter east outputs on nutrients-from-bioflux");
            let loop_fast = layout
                .entities
                .iter()
                .filter(|e| e.role == "loop-return" && e.name == "fast-inserter")
                .count();
            assert_eq!(loop_fast, 1, "{pole} expected 1 fast-inserter feeding out_loop");
            assert!(
                layout
                    .entities
                    .iter()
                    .any(|e| e.name == "steel-chest" && e.role == "in" && e.bar == Some(1)),
                "{pole} expected 1-stack bioflux buffer chest on nutrients-from-bioflux input"
            );
            let self_fuel = layout
                .entities
                .iter()
                .filter(|e| e.role == "fuel" && e.name == "fast-inserter")
                .count();
            assert_eq!(self_fuel, 2, "{pole} expected fuel intake + direct self-fuel inserter");
            assert!(
                layout
                    .entities
                    .iter()
                    .any(|e| e.role == "nutrients-igniter" && e.name == "fast-inserter" && e.filter.is_none()),
                "{pole} igniter output inserter must be unfiltered so spoiled output self-clears"
            );
        }
        for pole in ["small-electric-pole", "medium-electric-pole"] {
            for (recipe, target, expected) in [
                ("jellynut-processing", "jelly", 12.0),
                ("yumako-processing", "yumako-mash", 6.0),
                ("bioflux", "bioflux", 2.0),
            ] {
                let mut spec = SaSpec::new(recipe);
                spec.machines = 1;
                spec.rate = 0.5;
                spec.target = Some(target.into());
                spec.belt = "fast-transport-belt".into();
                spec.pole = pole.into();
                let layout = build_biochamber_row(&spec, &data).unwrap();
                assert!(layout.collisions().is_empty(), "{recipe}/{pole} collisions: {:?}", layout.collisions());
                let pow = check_power(&layout, &data, &[]);
                assert!(pow.ok(), "{recipe}/{pole} power: {pow:?}");
                let (_, ug_issues) = underground_pairs(&layout, &data);
                assert!(ug_issues.is_empty(), "{recipe}/{pole} ug issues: {ug_issues:?}");
                let flow = simulate_flow(&layout, &data, None);
                assert!(flow.issues.is_empty(), "{recipe}/{pole} flow issues: {:?}", flow.issues);
                assert!(
                    layout.entities.iter().any(|e| {
                        e.name == "assembling-machine-2"
                            && e.recipe.as_deref() == Some("nutrients-from-spoilage")
                    }),
                    "{recipe}/{pole} missing electric nutrients-from-spoilage igniter"
                );
                let out_port = layout.ports.iter().find(|p| p.name == "out").unwrap();
                assert!(
                    (out_port.rate - expected).abs() < 1e-6,
                    "{recipe}/{pole} expected full installed cap {expected}, got {}",
                    out_port.rate
                );
                if recipe == "bioflux" {
                    let fast_ins = layout.entities.iter().filter(|e| e.role == "in" && e.name == "fast-inserter").count();
                    assert_eq!(fast_ins, 3, "{pole} bioflux must have 3 fast-inserter inputs");
                } else {
                    let fast_outs = layout.entities.iter().filter(|e| e.role == "out" && e.name == "fast-inserter").count();
                    assert_eq!(fast_outs, 2, "{recipe}/{pole} fruit processor must have 2 fast-inserter outputs");
                }
            }
        }
        // 2-input biochambers (agricultural-science-pack, bioplastic, rocket-fuel-from-jelly) get 2 input inserters.
        for (recipe, target) in [
            ("agricultural-science-pack", "agricultural-science-pack"),
            ("bioplastic", "plastic-bar"),
            ("rocket-fuel-from-jelly", "rocket-fuel"),
        ] {
            let mut spec = SaSpec::new(recipe);
            spec.machines = 1;
            spec.rate = 0.5;
            spec.target = Some(target.into());
            spec.belt = "fast-transport-belt".into();
            let layout = build_biochamber_row(&spec, &data).unwrap();
            assert!(layout.collisions().is_empty(), "{recipe} collisions: {:?}", layout.collisions());
            let pow = check_power(&layout, &data, &[]);
            assert!(pow.ok(), "{recipe} power: {pow:?}");
            let flow = simulate_flow(&layout, &data, None);
            assert!(flow.issues.is_empty(), "{recipe} flow issues: {:?}", flow.issues);
            let ins_in = layout.entities.iter().filter(|e| e.role == "in" && e.name == "long-handed-inserter").count();
            assert_eq!(ins_in, 2, "{recipe} expected 2 long-handed-inserter inputs");
            if recipe == "agricultural-science-pack" {
                for machines in [1, 2] {
                    let mut mspec = spec.clone();
                    mspec.machines = machines;
                    mspec.rate = 0.75 * machines as f64;
                    let mlay = build_biochamber_row(&mspec, &data).unwrap();
                    assert!(mlay.collisions().is_empty(), "ag({machines}) collisions: {:?}", mlay.collisions());
                    let mpow = check_power(&mlay, &data, &[]);
                    assert!(mpow.ok(), "ag({machines}) power: {mpow:?}");
                    let mflow = simulate_flow(&mlay, &data, None);
                    assert!(mflow.issues.is_empty(), "ag({machines}) flow issues: {:?}", mflow.issues);
                    assert!(mlay.entities.iter().any(|e| e.name == HEATING_TOWER && e.role == "spoilage"),
                        "agricultural-science-pack({machines}) must include a heating-tower egg burner");
                    let in_xs: Vec<i64> = mlay.entities.iter()
                        .filter(|e| e.role == "in" && e.name == "long-handed-inserter")
                        .map(|e| e.x)
                        .collect();
                    assert_eq!(in_xs.len(), (2 * machines) as usize);
                    assert!(mlay.entities.iter().filter(|e| e.role == "in" && e.name == "long-handed-inserter")
                        .all(|e| e.spoil_priority.as_deref() == Some("fresh-first")),
                        "agricultural-science-pack({machines}) input inserters must prefer fresh-first");
                    let burner = mlay.entities.iter()
                        .find(|e| e.role == "spoilage" && e.filters.as_ref().is_some_and(|f| f.iter().any(|x| x == "pentapod-egg")))
                        .expect("ag egg burner inserter");
                    // Burner faces W so it picks from (burner.x - 1); ensure it never shares a pickup tile with inputs.
                    assert!(!in_xs.contains(&(burner.x - 1)),
                        "ag({machines}) egg burner pickup x={} collides with input inserters {in_xs:?}", burner.x - 1);
                }
            }
        }
        // Multi-biochamber bioflux row keeps direct spoilage chests and electric igniter.
        let mut bf2 = SaSpec::new("bioflux");
        bf2.machines = 2;
        bf2.rate = 4.0;
        bf2.target = Some("bioflux".into());
        bf2.belt = "fast-transport-belt".into();
        let bf2_lay = build_biochamber_row(&bf2, &data).unwrap();
        assert!(bf2_lay.collisions().is_empty(), "bioflux(2) collisions: {:?}", bf2_lay.collisions());
        let bf2_pow = check_power(&bf2_lay, &data, &[]);
        assert!(bf2_pow.ok(), "bioflux(2) power: {bf2_pow:?}");
        let bf2_flow = simulate_flow(&bf2_lay, &data, None);
        assert!(bf2_flow.issues.is_empty(), "bioflux(2) flow issues: {:?}", bf2_flow.issues);
        assert!(bf2_lay.entities.iter().any(|e| e.name == "assembling-machine-2" && e.recipe.as_deref() == Some("nutrients-from-spoilage")),
            "bioflux(2) must include electric cold-start igniter");
        // Multi-biochamber pentapod-egg row must have fast-inserter nutrient feed, per-machine
        // egg-return, AND input/fuel belt spoilage purges.
        let mut egg_spec = SaSpec::new("pentapod-egg");
        egg_spec.machines = 2;
        egg_spec.rate = 0.556;
        egg_spec.target = Some("pentapod-egg".into());
        egg_spec.belt = "fast-transport-belt".into();
        let egg_lay = build_biochamber_row(&egg_spec, &data).unwrap();
        assert!(egg_lay.collisions().is_empty(), "pentapod-egg collisions: {:?}", egg_lay.collisions());
        let egg_pow = check_power(&egg_lay, &data, &[]);
        assert!(egg_pow.ok(), "pentapod-egg power: {egg_pow:?}");
        let egg_fl = check_sa_fluids(&egg_lay.entities, &data, false);
        assert!(egg_fl.ok(), "pentapod-egg fluids: {egg_fl:?}");
        let (_, egg_ug) = underground_pairs(&egg_lay, &data);
        assert!(egg_ug.is_empty(), "pentapod-egg ug issues: {egg_ug:?}");
        let egg_flow = simulate_flow(&egg_lay, &data, None);
        assert!(egg_flow.issues.is_empty(), "pentapod-egg flow: {:?}", egg_flow.issues);
        let egg_in_fast = egg_lay.entities.iter().filter(|e| e.role == "in" && e.name == "fast-inserter").count();
        assert_eq!(egg_in_fast, 2, "expected 2 fast-inserter nutrient inputs on 2-machine pentapod-egg row");
        let egg_returns = egg_lay.entities.iter().filter(|e| e.role == "egg-return").count();
        assert_eq!(egg_returns, 2, "expected 2 egg-return inserters on 2-machine pentapod-egg row");
        let spoil_chests = egg_lay
            .entities
            .iter()
            .filter(|e| e.name == "steel-chest" && e.role == "spoilage")
            .count();
        assert_eq!(spoil_chests, 0, "pentapod-egg row must incinerate spoilage in heating-towers (0 spoilage chests)");
        let spoil_hts = egg_lay
            .entities
            .iter()
            .filter(|e| e.name == HEATING_TOWER && e.role == "spoilage")
            .count();
        assert_eq!(spoil_hts, 2, "expected 2 heating-tower spoilage incinerators (input belt + shared machine/fuel belt)");
        // Spoilage-targeted iron-bacteria must also purge iron-ore so spoiled bacteria byproduct never jams output.
        let mut sp_spec = SaSpec::new("iron-bacteria");
        sp_spec.machines = 1;
        sp_spec.rate = 0.06;
        sp_spec.target = Some("spoilage".into());
        sp_spec.belt = "fast-transport-belt".into();
        let sp_lay = build_biochamber_row(&sp_spec, &data).unwrap();
        assert!(sp_lay.collisions().is_empty());
        assert!(
            sp_lay.entities.iter().any(|e| {
                e.role == "spoilage"
                    && e.filters
                        .as_ref()
                        .is_some_and(|fs| fs.iter().any(|f| f == "iron-bacteria") && fs.iter().any(|f| f == "iron-ore"))
            }),
            "spoilage-targeted iron-bacteria must purge both iron-bacteria and iron-ore"
        );
        // rocket-fuel-from-jelly (with water fluid input) must also support electric igniter cleanly.
        let mut rf_spec = SaSpec::new("rocket-fuel-from-jelly");
        rf_spec.machines = 1;
        rf_spec.rate = 0.1;
        rf_spec.target = Some("rocket-fuel".into());
        rf_spec.belt = "fast-transport-belt".into();
        let rf_lay = build_biochamber_row(&rf_spec, &data).unwrap();
        assert!(rf_lay.collisions().is_empty(), "rocket-fuel collisions: {:?}", rf_lay.collisions());
        assert!(check_power(&rf_lay, &data, &[]).ok(), "rocket-fuel power");
        assert!(check_sa_fluids(&rf_lay.entities, &data, false).ok(), "rocket-fuel fluids");
        assert!(simulate_flow(&rf_lay, &data, None).issues.is_empty(), "rocket-fuel flow");
        assert!(rf_lay.entities.iter().any(|e| e.recipe.as_deref() == Some("nutrients-from-spoilage")));
        let rf_in_spoil_arms = rf_lay
            .entities
            .iter()
            .filter(|e| e.role == "spoilage" && e.filter.as_deref() == Some("spoilage") && e.x == 4 && e.y <= 2)
            .count();
        assert_eq!(rf_in_spoil_arms, 2, "rocket-fuel-from-jelly must place 2 input spoilage purge inserters");
        // 2-biochamber yumako-processing must return seeds from BOTH machines to out_seed and expose 12.0/s cap.
        for pole in ["small-electric-pole", "medium-electric-pole"] {
            let mut y2_spec = SaSpec::new("yumako-processing");
            y2_spec.machines = 2;
            y2_spec.rate = 3.333;
            y2_spec.target = Some("yumako-mash".into());
            y2_spec.belt = "fast-transport-belt".into();
            y2_spec.pole = pole.into();
            let y2_lay = build_biochamber_row(&y2_spec, &data).unwrap();
            assert!(y2_lay.collisions().is_empty(), "yumako-2/{pole} collisions: {:?}", y2_lay.collisions());
            let y2_pow = check_power(&y2_lay, &data, &[]);
            assert!(y2_pow.ok(), "yumako-2/{pole} power: {y2_pow:?}");
            let (_, y2_ug) = underground_pairs(&y2_lay, &data);
            assert!(y2_ug.is_empty(), "yumako-2/{pole} ug issues: {y2_ug:?}");
            let y2_flow = simulate_flow(&y2_lay, &data, None);
            assert!(y2_flow.issues.is_empty(), "yumako-2/{pole} flow: {:?}", y2_flow.issues);
            let out_port = y2_lay.ports.iter().find(|p| p.name == "out").unwrap();
            assert!((out_port.rate - 12.0).abs() < 1e-6, "yumako-2/{pole} expected cap 12.0, got {}", out_port.rate);
            let seed_arms = y2_lay.entities.iter().filter(|e| e.role == "seed-return" && e.name == "long-handed-inserter").count();
            assert_eq!(seed_arms, 2, "yumako-2/{pole} must have 2 seed-return inserters");
            let seed_out = y2_flow.port_items.get("out_seed").cloned().unwrap_or_default();
            assert!(seed_out.contains(&"yumako-seed".to_string()), "yumako-2/{pole} out_seed missing yumako-seed: {seed_out:?}");
            assert!(
                !y2_lay.entities.iter().any(|e| e.name == "steel-chest" && e.role == "spoilage" && e.bar.is_none()),
                "yumako-2/{pole} must not have unbounded spoilage chests"
            );
            assert_eq!(
                y2_lay.entities.iter().filter(|e| e.name == HEATING_TOWER && e.role == "spoilage").count(),
                2,
                "yumako-2/{pole} expected 2 heating-tower spoilage incinerators"
            );
        }
    }
}
