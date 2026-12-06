//! 机器人指令网规划：指令平台链、凸形蜂窝指令网（防跨海飞死）与集群自动补机馈送器。

use crate::core::utils::{py_round, py_round0, Error, Json, Map, Result};
use crate::geometry::templates::base::{check_power, make, Entity, Layout, Tile, E, N, S, W};
use crate::geometry::templates::platform::{ROBOPORT, ROBOPORT_LINK, ROBOPORT_RANGE};
use crate::geometry::templates::sa_machines::{add_heat_pipes, add_heat_pipes_ex, ensure_connected_power};
use crate::geometry::terrain_math::is_liquid_char;
use crate::rules::gamedata::GameData;
use crate::rules::surface_ctx::{canonical_planet, planet_profile};
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet, VecDeque};

pub type FBox = (f64, f64, f64, f64);
pub const REQUESTER: &str = "requester-chest";
pub const STORAGE: &str = "storage-chest";
pub const LANDING_PAD: &str = "cargo-landing-pad";
pub const LOGISTIC_ROBOT: &str = "logistic-robot";
pub const CONSTRUCTION_ROBOT: &str = "construction-robot";

fn dist(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

pub fn covers(c: (f64, f64), b: FBox, rng: f64) -> bool {
    b.0 < c.0 + rng && b.2 > c.0 - rng && b.1 < c.1 + rng && b.3 > c.1 - rng
}

pub fn linked(a: (f64, f64), b: (f64, f64), link: f64) -> bool {
    (a.0 - b.0).abs().max((a.1 - b.1).abs()) <= link
}

fn supplies(p: &Entity, b: FBox, data: &GameData) -> bool {
    let sd = data.poles.get(&p.name).map(|x| x.supply_distance).unwrap_or(2.5);
    let (cx, cy) = p.center();
    b.0 < cx + sd && b.2 > cx - sd && b.1 < cy + sd && b.3 > cy - sd
}

fn wire(data: &GameData, n: &str) -> f64 {
    data.poles.get(n).map(|p| p.wire_distance).unwrap_or(7.5)
}

fn pole_footprint_clear(pole: &Entity, roboport: FBox, blocked: &HashSet<Tile>) -> bool {
    let (x0, y0, x1, y1) = roboport;
    pole.tiles().all(|(x, y)| {
        let (px, py) = (x as f64, y as f64);
        !(blocked.contains(&(x, y)) || (x0 <= px && px < x1 && y0 <= py && py < y1))
    })
}

fn power_for(data: &GameData, b: FBox, blocked: &HashSet<Tile>, poles: &[Entity], pole: &str) -> Result<Option<Vec<Entity>>> {
    let near: Vec<&Entity> = poles.iter().filter(|p| (p.center().0 - (b.0 + b.2) / 2.0).abs() < 20.0 && (p.center().1 - (b.1 + b.3) / 2.0).abs() < 20.0).collect();
    if near.iter().any(|p| supplies(p, b, data)) {
        return Ok(Some(vec![]));
    }
    let sw = wire(data, pole);
    let (x0, y0, x1, y1) = (b.0 as i64, b.1 as i64, b.2 as i64, b.3 as i64);
    let mut cand: Vec<Tile> = Vec::new();
    for x in (x0 - 2)..(x1 + 2) {
        for y in (y0 - 2)..(y1 + 2) {
            if !(x0 <= x && x < x1 && y0 <= y && y < y1) && !blocked.contains(&(x, y)) {
                cand.push((x, y));
            }
        }
    }
    let mx = (x0 + x1) as f64 / 2.0;
    let my = (y0 + y1) as f64 / 2.0;
    cand.sort_by(|a, c| {
        let ka = ((a.0 as f64 + 0.5 - mx).abs() + (a.1 as f64 + 0.5 - my).abs(), *a);
        let kc = ((c.0 as f64 + 0.5 - mx).abs() + (c.1 as f64 + 0.5 - my).abs(), *c);
        ka.partial_cmp(&kc).unwrap()
    });
    let mut candidates = Vec::new();
    for t in cand {
        let p = make(data, pole, t.0, t.1, N)?.role("robonet");
        if !pole_footprint_clear(&p, b, blocked) || !supplies(&p, b, data) {
            continue;
        }
        if near.iter().any(|q| dist(p.center(), q.center()) <= sw.min(wire(data, &q.name)) + 1e-9) {
            return Ok(Some(vec![p]));
        }
        candidates.push(p);
    }
    // A strand along the main bus may pass just beyond the reach of a single
    // new pole beside the roboport. Keep the port connected via one relay.
    let radius = sw.floor() as i64;
    if !near.is_empty() {
        for consumer in &candidates {
            let occupied: HashSet<_> = consumer.tiles().collect();
            for x in (consumer.x - radius)..=(consumer.x + radius) {
                for y in (consumer.y - radius)..=(consumer.y + radius) {
                    if blocked.contains(&(x, y)) || occupied.contains(&(x, y)) {
                        continue;
                    }
                    let relay = make(data, pole, x, y, N)?.role("robonet");
                    if dist(consumer.center(), relay.center()) > sw + 1e-9
                        || !pole_footprint_clear(&relay, b, blocked)
                        || relay.tiles().any(|tile| occupied.contains(&tile))
                    {
                        continue;
                    }
                    if near.iter().any(|q| dist(relay.center(), q.center()) <= sw.min(wire(data, &q.name)) + 1e-9) {
                        return Ok(Some(vec![consumer.clone(), relay]));
                    }
                }
            }
        }
    }
    // Cross-district roboport chains may step up to ROBOPORT_LINK (50 tiles) across
    // unpowered open ground. Bridge power greedily from the nearest live pole.
    if let Some(anchor) = poles
        .iter()
        .filter(|p| dist(p.center(), (mx, my)) <= (ROBOPORT_LINK + 24) as f64)
        .min_by(|a, c| dist(a.center(), (mx, my)).total_cmp(&dist(c.center(), (mx, my))))
    {
        let goal_pt = anchor.center();
        for consumer in candidates.into_iter().take(4) {
            let mut chain = vec![consumer];
            let mut used: HashSet<Tile> = chain[0].tiles().collect();
            let mut ok = false;
            for _ in 0..16 {
                let cur = chain.last().unwrap().center();
                if poles
                    .iter()
                    .any(|q| dist(cur, q.center()) <= sw.min(wire(data, &q.name)) + 1e-9)
                {
                    ok = true;
                    break;
                }
                let mut best_next: Option<(f64, Entity)> = None;
                let cx = cur.0.floor() as i64;
                let cy = cur.1.floor() as i64;
                for x in (cx - radius)..=(cx + radius) {
                    for y in (cy - radius)..=(cy + radius) {
                        if blocked.contains(&(x, y)) || used.contains(&(x, y)) {
                            continue;
                        }
                        let nxt = make(data, pole, x, y, N)?.role("robonet");
                        if dist(cur, nxt.center()) > sw - 1e-6
                            || !pole_footprint_clear(&nxt, b, blocked)
                            || nxt.tiles().any(|tile| used.contains(&tile))
                        {
                            continue;
                        }
                        let sc = dist(nxt.center(), goal_pt);
                        if sc < dist(cur, goal_pt) - 0.5 && best_next.as_ref().is_none_or(|b| sc < b.0) {
                            best_next = Some((sc, nxt));
                        }
                    }
                }
                let Some((_, nxt)) = best_next else { break };
                used.extend(nxt.tiles());
                chain.push(nxt);
            }
            if ok {
                return Ok(Some(chain));
            }
        }
    }
    Ok(None)
}

/// 从中心在 start 的指令平台连到盖住 goal 为止。已盖住返回 []，连不过去返回 None。
pub fn roboport_chain(
    data: &GameData,
    blocked: &HashSet<Tile>,
    poles: &[Entity],
    start: (f64, f64),
    goal: FBox,
    pole: &str,
    search: i64,
    max_hops: usize,
    joins: &[(f64, f64)],
) -> Result<Option<Vec<Entity>>> {
    let mut out: Vec<Entity> = Vec::new();
    let mut blocked = blocked.clone();
    let mut poles = poles.to_vec();
    let mut cur = start;
    let link = ROBOPORT_LINK as f64;
    let rng = ROBOPORT_RANGE as f64;
    let mut gc = ((goal.0 + goal.2) / 2.0, (goal.1 + goal.3) / 2.0);
    if !joins.is_empty() {
        let near = *joins.iter().min_by(|a, b| dist(**a, start).partial_cmp(&dist(**b, start)).unwrap()).unwrap();
        if dist(near, start) < dist(gc, start) {
            gc = near;
        }
    }
    let (w, h) = data.size_of(ROBOPORT)?;
    for _ in 0..max_hops {
        if covers(cur, goal, rng) || joins.iter().any(|j| linked(cur, *j, link)) {
            return Ok(Some(out));
        }
        let d = (gc.0 - cur.0).abs().max((gc.1 - cur.1).abs());
        let k = if d > 0.0 { 1f64.min((link - 4.0) / d) } else { 0.0 };
        let (tx, ty) = (cur.0 + (gc.0 - cur.0) * k, cur.1 + (gc.1 - cur.1) * k);
        let mut best: Option<(f64, Vec<Entity>)> = None;
        let local: Vec<Entity> = poles
            .iter()
            .filter(|p| (p.center().0 - tx).abs().max((p.center().1 - ty).abs()) < (search + ROBOPORT_LINK + 24) as f64)
            .cloned()
            .collect();
        let bx = (tx - w as f64 / 2.0) as i64;
        let by = (ty - h as f64 / 2.0) as i64;
        let mut spots: Vec<(f64, i64, i64)> = Vec::new();
        for x in (bx - search)..=(bx + search) {
            for y in (by - search)..=(by + search) {
                let c = (x as f64 + w as f64 / 2.0, y as f64 + h as f64 / 2.0);
                if !linked(c, cur, link) {
                    continue;
                }
                if (0..w).any(|i| (0..h).any(|j| blocked.contains(&(x + i, y + j)))) {
                    continue;
                }
                let score = (gc.0 - c.0).abs().max((gc.1 - c.1).abs()) + 0.01 * dist(c, (tx, ty));
                spots.push((score, x, y));
            }
        }
        spots.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (score, x, y) in spots {
            let Some(pw) = power_for(data, (x as f64, y as f64, (x + w) as f64, (y + h) as f64), &blocked, &local, pole)? else { continue };
            let mut v = vec![make(data, ROBOPORT, x, y, N)?.role("robonet")];
            v.extend(pw);
            best = Some((score, v));
            break;
        }
        let Some((_, ents)) = best else { return Ok(None) };
        for e in &ents {
            blocked.extend(e.tiles());
            if data.poles.contains_key(&e.name) {
                poles.push(e.clone());
            }
        }
        cur = ents[0].center();
        out.extend(ents);
    }
    Ok(if covers(cur, goal, rng) || joins.iter().any(|j| linked(cur, *j, link)) { Some(out) } else { None })
}

#[derive(Debug, Clone)]
pub struct RobonetSubZone {
    pub zone_id: i64,
    pub bbox: (i64, i64, i64, i64),
    pub land_tiles: i64,
    pub liquid_fraction: f64,
    pub roboports: i64,
    pub layout: Layout,
}

#[derive(Debug, Clone, Default)]
pub struct RobonetGridResult {
    pub ok: bool,
    pub convex: bool,
    pub surface: String,
    pub liquid_fraction: f64,
    pub max_internal_gap: i64,
    pub disconnected_islands: i64,
    pub layout: Layout,
    pub sub_zones: Vec<RobonetSubZone>,
    pub recommendation: String,
    pub warnings: Vec<String>,
    pub bom: BTreeMap<String, i64>,
}

pub fn extract_liquid_set(tiles: &[(Tile, Option<String>)]) -> HashSet<Tile> {
    tiles
        .iter()
        .filter(|(_, ch)| match ch {
            None => true,
            Some(c) => c.chars().count() == 1 && is_liquid_char(c.chars().next().unwrap()) || ["void", "empty-space", "water", "lava", "oil", "ammonia"].contains(&c.to_lowercase().as_str()),
        })
        .map(|(t, _)| *t)
        .collect()
}

fn analyze_convexity(x0: i64, y0: i64, x1: i64, y1: i64, liq: &HashSet<Tile>, cs: i64) -> (Vec<Vec<(i64, i64)>>, i64, (i64, i64), f64) {
    let area = 1.max((x1 - x0) * (y1 - y0));
    let lf = liq.len() as f64 / area as f64;
    let nx = 1.max((x1 - x0 + cs - 1).div_euclid(cs));
    let ny = 1.max((y1 - y0 + cs - 1).div_euclid(cs));
    let mut lc: std::collections::HashMap<(i64, i64), i64> = Default::default();
    for (tx, ty) in liq {
        *lc.entry(((tx - x0).div_euclid(cs), (ty - y0).div_euclid(cs))).or_insert(0) += 1;
    }
    let mut land: HashSet<(i64, i64)> = HashSet::new();
    for cy in 0..ny {
        let ty0 = y0 + cy * cs;
        let ch = cs.min(y1 - ty0);
        for cx in 0..nx {
            let tx0 = x0 + cx * cs;
            let cw = cs.min(x1 - tx0);
            let ctot = 1.max(cw * ch);
            if lc.get(&(cx, cy)).copied().unwrap_or(0) * 2 < ctot {
                land.insert((cx, cy));
            }
        }
    }
    let mut sorted_land: Vec<(i64, i64)> = land.iter().copied().collect();
    sorted_land.sort();
    let mut visited: HashSet<(i64, i64)> = HashSet::new();
    let mut islands: Vec<Vec<(i64, i64)>> = Vec::new();
    for cell in sorted_land {
        if visited.contains(&cell) {
            continue;
        }
        let mut comp = Vec::new();
        let mut q = VecDeque::from([cell]);
        visited.insert(cell);
        while let Some(u) = q.pop_front() {
            comp.push(u);
            for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                let nb = (u.0 + dx, u.1 + dy);
                if land.contains(&nb) && visited.insert(nb) {
                    q.push_back(nb);
                }
            }
        }
        islands.push(comp);
    }
    islands.sort_by(|a, b| b.len().cmp(&a.len()));
    let mut by_row: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    let mut by_col: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    let mut d1: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    let mut d2: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    // 按排序的键遍历；结果只取最大值，严格大于才更新，
    // 并列时可能取到不同的段，但最大宽度相同
    for &(cx, cy) in &land {
        by_row.entry(cy).or_default().push(cx);
        by_col.entry(cx).or_default().push(cy);
        d1.entry(cx - cy).or_default().push(cx);
        d2.entry(cx + cy).or_default().push(cx);
    }
    let (mut bh, mut bh_mid) = (0, (x0 + x1).div_euclid(2));
    for xs in by_row.values() {
        let mut s = xs.clone();
        s.sort();
        for w in s.windows(2) {
            let g = w[1] - w[0] - 1;
            if g > bh {
                bh = g;
                bh_mid = x0 + ((w[0] + w[1] + 1) * cs).div_euclid(2);
            }
        }
    }
    let (mut bv, mut bv_mid) = (0, (y0 + y1).div_euclid(2));
    for ys in by_col.values() {
        let mut s = ys.clone();
        s.sort();
        for w in s.windows(2) {
            let g = w[1] - w[0] - 1;
            if g > bv {
                bv = g;
                bv_mid = y0 + ((w[0] + w[1] + 1) * cs).div_euclid(2);
            }
        }
    }
    let mut bd = 0i64;
    let mut bd_cut = (0, (x0 + x1).div_euclid(2));
    let mid_x = (x0 + x1) as f64 / 2.0;
    let pick = |a: i64, b: i64| -> i64 {
        let lx = x0 + (a + 1) * cs;
        let rx = x0 + b * cs;
        let margin = (cs * 2).max((x1 - x0).div_euclid(5));
        if lx >= x0 + margin && rx <= x1 - margin {
            return (lx + rx).div_euclid(2);
        }
        if (lx as f64 - mid_x).abs() <= (rx as f64 - mid_x).abs() {
            lx
        } else {
            rx
        }
    };
    for m in [&d1, &d2] {
        for xs in m.values() {
            let mut s = xs.clone();
            s.sort();
            for w in s.windows(2) {
                let g = w[1] - w[0] - 1;
                if g <= 0 {
                    continue;
                }
                let gt = py_round0(g as f64 * cs as f64 * std::f64::consts::SQRT_2);
                if gt > bd {
                    bd = gt;
                    bd_cut = (0, pick(w[0], w[1]));
                }
            }
        }
    }
    let (ht, vt) = (bh * cs, bv * cs);
    let (mg, cut) = if ht >= vt && ht >= bd {
        (ht, (0, bh_mid))
    } else if vt >= bd {
        (vt, (1, bv_mid))
    } else {
        (bd, bd_cut)
    };
    (islands, mg, cut, lf)
}

fn find_free_slot(tx: i64, ty: i64, w: i64, h: i64, occ: &HashSet<Tile>, b: (i64, i64, i64, i64), radius: i64, must: Option<&[(f64, f64)]>, avoid: Option<&[(f64, f64)]>) -> Option<(i64, i64)> {
    let (bx0, by0, bx1, by1) = b;
    let link = ROBOPORT_LINK as f64;
    let mut cands: Vec<(i64, i64, i64)> = Vec::new();
    for dy in -radius..=radius {
        let py = ty + dy;
        if py < by0 || py + h > by1 {
            continue;
        }
        for dx in -radius..=radius {
            let px = tx + dx;
            if px < bx0 || px + w > bx1 {
                continue;
            }
            cands.push((dx * dx + dy * dy, px, py));
        }
    }
    cands.sort();
    for (_, px, py) in cands {
        if (0..w).any(|i| (0..h).any(|j| occ.contains(&(px + i, py + j)))) {
            continue;
        }
        let c = (px as f64 + w as f64 / 2.0, py as f64 + h as f64 / 2.0);
        if let Some(m) = must.filter(|m| !m.is_empty()) {
            if !m.iter().any(|o| linked(c, *o, link)) {
                continue;
            }
        }
        if let Some(a) = avoid.filter(|a| !a.is_empty()) {
            if a.iter().any(|o| linked(c, *o, link)) {
                continue;
            }
        }
        return Some((px, py));
    }
    None
}

fn power_zone_layout(lay: &mut Layout, data: &GameData, occ_base: &HashSet<Tile>, existing: &[Entity], pole: &str, bounds: Option<(i64, i64, i64, i64)>, isolated: bool) -> Result<()> {
    let ps = data.poles.get(pole).ok_or_else(|| Error::Key(pole.into()))?;
    let (pw, ph) = ps.size;
    let (sd, wr) = (ps.supply_distance, ps.wire_distance);
    let can_put = |px: i64, py: i64, occ: &HashSet<Tile>| (0..pw).all(|dx| (0..ph).all(|dy| !occ.contains(&(px + dx, py + dy))));
    let in_bounds = |px: i64, py: i64| bounds.map(|b| b.0 <= px && px + pw <= b.2 && b.1 <= py && py + ph <= b.3).unwrap_or(true);
    let covers_ent = |px: i64, py: i64, e: &Entity| {
        let (cx, cy) = (px as f64 + pw as f64 / 2.0, py as f64 + ph as f64 / 2.0);
        (e.x as f64).max(cx - sd) < ((e.x + e.w) as f64).min(cx + sd) && (e.y as f64).max(cy - sd) < ((e.y + e.h) as f64).min(cy + sd)
    };
    let ext_pool: Vec<Entity> = match (isolated, bounds) {
        (true, Some(b)) => existing
            .iter()
            .filter(|p| (b.0 - 2) as f64 <= p.center().0 && p.center().0 <= (b.2 + 2) as f64 && (b.1 - 2) as f64 <= p.center().1 && p.center().1 <= (b.3 + 2) as f64)
            .cloned()
            .collect(),
        _ => existing.to_vec(),
    };
    let mut occ: HashSet<Tile> = occ_base.clone();
    occ.extend(lay.occupancy().keys().copied());
    let snapshot: Vec<Entity> = lay.entities.clone();
    for e in &snapshot {
        if !data.is_electric(&e.name) {
            continue;
        }
        let poles_now: Vec<Entity> = lay.entities.iter().filter(|p| data.poles.contains_key(&p.name)).cloned().chain(ext_pool.iter().cloned()).collect();
        let eb = (e.x as f64, e.y as f64, (e.x + e.w) as f64, (e.y + e.h) as f64);
        if poles_now.iter().any(|p| supplies(p, eb, data)) {
            continue;
        }
        let rs = sd.ceil() as i64 + 1;
        let mut best: Option<(i64, f64, i64, i64)> = None;
        let ec = e.center();
        for dy in -rs..=(e.h + rs) {
            for dx in -rs..=(e.w + rs) {
                let (px, py) = (e.x + dx, e.y + dy);
                if !can_put(px, py, &occ) || !covers_ent(px, py, e) {
                    continue;
                }
                let pc = (px as f64 + pw as f64 / 2.0, py as f64 + ph as f64 / 2.0);
                let k = (if in_bounds(px, py) { 0 } else { 1 }, dist(pc, ec), px, py);
                if best.map(|b| k.partial_cmp(&b) == Some(std::cmp::Ordering::Less)).unwrap_or(true) {
                    best = Some(k);
                }
            }
        }
        if let Some((_, _, px, py)) = best {
            let p = lay.place(data, pole, px, py, N, "robonet")?;
            occ.extend(p.tiles());
        }
    }
    let (bx0, by0, bx1, by1) = lay.bbox();
    let local_ext: Vec<Entity> = ext_pool
        .iter()
        .filter(|p| (bx0 - 32) as f64 <= p.center().0 && p.center().0 <= (bx1 + 32) as f64 && (by0 - 32) as f64 <= p.center().1 && p.center().1 <= (by1 + 32) as f64)
        .cloned()
        .collect();
    for _ in 0..300 {
        if check_power(lay, data, &local_ext).components <= 1 {
            break;
        }
        let pl: Vec<Entity> = lay.entities.iter().filter(|e| data.poles.contains_key(&e.name)).cloned().chain(local_ext.iter().cloned()).collect();
        let mut parent: Vec<usize> = (0..pl.len()).collect();
        fn find(p: &mut [usize], mut i: usize) -> usize {
            while p[i] != i {
                p[i] = p[p[i]];
                i = p[i];
            }
            i
        }
        for i in 0..pl.len() {
            let ci = pl[i].center();
            for j in i + 1..pl.len() {
                let cj = pl[j].center();
                let r = wire(data, &pl[i].name).min(wire(data, &pl[j].name));
                if (ci.0 - cj.0).powi(2) + (ci.1 - cj.1).powi(2) <= r * r + 1e-9 {
                    let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                    parent[a] = b;
                }
            }
        }
        let mut groups: IndexMap<usize, Vec<usize>> = IndexMap::new();
        for i in 0..pl.len() {
            let r = find(&mut parent, i);
            groups.entry(r).or_default().push(i);
        }
        if groups.len() <= 1 {
            break;
        }
        let gl: Vec<Vec<usize>> = groups.into_values().collect();
        let mut pair: Option<(usize, usize, f64)> = None;
        for gi in 0..gl.len() {
            for gj in gi + 1..gl.len() {
                for &i in &gl[gi] {
                    for &j in &gl[gj] {
                        let d = dist(pl[i].center(), pl[j].center());
                        if pair.map(|p| d < p.2).unwrap_or(true) {
                            pair = Some((i, j, d));
                        }
                    }
                }
            }
        }
        let (ai, bi, dd) = pair.unwrap();
        let (ca, cb) = (pl[ai].center(), pl[bi].center());
        let max_r = wr.min(wire(data, &pl[ai].name));
        let step = 1f64.max(max_r - 0.5);
        let frac = 1f64.min(step / dd.max(1e-6));
        let tx = py_round0(ca.0 + (cb.0 - ca.0) * frac - pw as f64 / 2.0);
        let ty = py_round0(ca.1 + (cb.1 - ca.1) * frac - ph as f64 / 2.0);
        let sr = 4.max(max_r.ceil() as i64);
        let mut bs: Option<(f64, i64, i64)> = None;
        for dy in -sr..=sr {
            for dx in -sr..=sr {
                let (px, py) = (tx + dx, ty + dy);
                if !can_put(px, py, &occ) {
                    continue;
                }
                let pc = (px as f64 + pw as f64 / 2.0, py as f64 + ph as f64 / 2.0);
                if dist(pc, ca) <= max_r - 1e-6 && dist(pc, cb) < dd - 0.5 {
                    let sc = (dist(pc, cb), px, py);
                    if bs.map(|b| sc.partial_cmp(&b) == Some(std::cmp::Ordering::Less)).unwrap_or(true) {
                        bs = Some(sc);
                    }
                }
            }
        }
        let Some((_, px, py)) = bs else { break };
        let p = lay.place(data, pole, px, py, N, "robonet")?;
        occ.extend(p.tiles());
    }
    Ok(())
}

fn honeycomb_targets(x0: i64, y0: i64, x1: i64, y1: i64, spacing: i64) -> Vec<(i64, i64)> {
    let sx = 8.max(spacing.min(ROBOPORT_LINK));
    let sy = sx.min(44);
    let (rw, rh) = (4, 4);
    if x1 - x0 < rw || y1 - y0 < rh {
        return vec![];
    }
    let rng = ROBOPORT_RANGE;
    let axis = |lo: i64, hi: i64, step: i64, span: i64| -> Vec<i64> {
        if hi - lo <= 2 * rng {
            return vec![lo.max((hi - span).min((lo + hi - span).div_euclid(2)))];
        }
        let first = lo.max((hi - span).min(lo + rng - span.div_euclid(2)));
        let last = lo.max((hi - span).min(hi - rng - span.div_euclid(2)));
        if last - first < span + 2 {
            let mid = (lo + hi - span).div_euclid(2);
            let a = lo.max(first.min(mid - (span + 2).div_euclid(2)));
            let b = (hi - span).min(last.max(a + span + 2));
            return if a == b { vec![a] } else { vec![a, b] };
        }
        let k = 1.max(((last - first) as f64 / step as f64).ceil() as i64);
        (0..=k).map(|i| py_round0(first as f64 + i as f64 * (last - first) as f64 / k as f64)).collect()
    };
    let ys = axis(y0, y1, sy, rh);
    let ex = axis(x0, x1, sx, rw);
    let min_sep = rw + 2;
    let mut t: Vec<(i64, i64)> = Vec::new();
    for (ri, y) in ys.iter().enumerate() {
        let row: Vec<i64> = if ri % 2 == 0 || ex.len() <= 1 || (ex.last().unwrap() - ex[0]) < 2 * min_sep {
            ex.clone()
        } else {
            let st = min_sep.max((ex.last().unwrap() - ex[0]).div_euclid(1.max(ex.len() as i64 - 1)));
            let shift = st.div_euclid(2);
            let mut raw = vec![ex[0]];
            raw.extend(ex.iter().map(|x| (x1 - rw).min(x + shift)));
            if *raw.last().unwrap() < *ex.last().unwrap() {
                raw.push(*ex.last().unwrap());
            }
            let mut sr: Vec<i64> = raw.into_iter().collect::<std::collections::BTreeSet<_>>().into_iter().collect();
            let mut out = Vec::new();
            for rx in sr.drain(..) {
                if out.last().map(|l: &i64| rx - l >= min_sep).unwrap_or(true) {
                    out.push(rx);
                }
            }
            out
        };
        for x in row {
            t.push((x, *y));
        }
    }
    let (cx, cy) = ((x0 + x1) as f64 / 2.0, (y0 + y1) as f64 / 2.0);
    t.sort_by(|a, b| {
        let ka = ((a.0 as f64 + 2.0 - cx).powi(2) + (a.1 as f64 + 2.0 - cy).powi(2), a.1, a.0);
        let kb = ((b.0 as f64 + 2.0 - cx).powi(2) + (b.1 as f64 + 2.0 - cy).powi(2), b.1, b.0);
        ka.partial_cmp(&kb).unwrap()
    });
    t
}

fn stats_circuit() -> Map {
    crate::world::store::map_from(json!({"read_robot_stats": true, "available_logistic_output_signal": "signal-X",
        "total_logistic_output_signal": "signal-Y", "available_construction_output_signal": "signal-Z", "total_construction_output_signal": "signal-T"}))
}

fn build_single_zone(
    zone_id: i64,
    bounds: (i64, i64, i64, i64),
    occ_base: &HashSet<Tile>,
    existing: &[Entity],
    data: &GameData,
    pole: &str,
    spacing: i64,
    charging: i64,
    storage: i64,
    heat: bool,
    avoid_rp: Option<&[(f64, f64)]>,
) -> Result<(Layout, Vec<(f64, f64)>, Vec<String>)> {
    let (x0, y0, x1, y1) = bounds;
    let mut lay = Layout { name: format!("robonet_zone:{}", zone_id), ..Default::default() };
    let mut warns = Vec::new();
    let mut occ = occ_base.clone();
    let (rw, rh) = data.size_of(ROBOPORT)?;
    let targets = honeycomb_targets(x0, y0, x1, y1, spacing);
    let mut placed: Vec<Entity> = Vec::new();
    let mut centers: Vec<(f64, f64)> = Vec::new();
    let avoid: Vec<(f64, f64)> = avoid_rp.map(|a| a.to_vec()).unwrap_or_default();
    let link = ROBOPORT_LINK as f64;
    let mut remaining = targets.clone();
    let mut progress = true;
    while !remaining.is_empty() && progress {
        progress = false;
        let mut nxt = Vec::new();
        for (tx, ty) in remaining {
            let must = if centers.is_empty() { None } else { Some(&centers[..]) };
            let Some((rx, ry)) = find_free_slot(tx, ty, rw, rh, &occ, bounds, 12, must, if avoid.is_empty() { None } else { Some(&avoid[..]) }) else {
                nxt.push((tx, ty));
                continue;
            };
            let is_center = placed.is_empty();
            let mut rp = make(data, ROBOPORT, rx, ry, N)?.role(if is_center { "robonet-center" } else { "robonet" });
            if is_center {
                rp.circuit = Some(stats_circuit());
            }
            lay.entities.push(rp.clone());
            centers.push(rp.center());
            occ.extend(rp.tiles());
            placed.push(rp);
            progress = true;
        }
        remaining = nxt;
    }
    if placed.is_empty() && !targets.is_empty() {
        let (tx, ty) = targets[0];
        if let Some((rx, ry)) = find_free_slot(tx, ty, rw, rh, &occ, bounds, 14, None, None) {
            let mut rp = make(data, ROBOPORT, rx, ry, N)?.role("robonet-center");
            rp.circuit = Some(stats_circuit());
            lay.entities.push(rp.clone());
            centers.push(rp.center());
            occ.extend(rp.tiles());
            if !avoid.is_empty() && avoid.iter().any(|a| linked(rp.center(), *a, link)) {
                warns.push(format!("子区 {} 与相邻岛屿距离不足 {} 格，请向岸线内缩放置指令平台防止合并成跨海单网", zone_id, ROBOPORT_LINK));
            }
            placed.push(rp);
        }
    }
    if !placed.is_empty() && charging > 0 {
        let c0 = placed[0].clone();
        let mut added = 0;
        for (dx, dy) in [(5, 0), (-5, 0), (0, 5), (0, -5), (5, 5), (-5, 5), (5, -5), (-5, -5)] {
            if added >= charging {
                break;
            }
            let (cx, cy) = (c0.x + dx, c0.y + dy);
            if cx < x0 || cx + rw > x1 || cy < y0 || cy + rh > y1 {
                continue;
            }
            if (0..rw).any(|i| (0..rh).any(|j| occ.contains(&(cx + i, cy + j)))) {
                continue;
            }
            let ctr = (cx as f64 + rw as f64 / 2.0, cy as f64 + rh as f64 / 2.0);
            if !avoid.is_empty() && avoid.iter().any(|a| linked(ctr, *a, link)) {
                continue;
            }
            let rp = lay.place(data, ROBOPORT, cx, cy, N, "robonet-charger")?;
            occ.extend(rp.tiles());
            placed.push(rp);
            centers.push(ctr);
            added += 1;
        }
    }
    if !placed.is_empty() && storage > 0 {
        let c0 = placed[0].clone();
        let mut sc: Vec<Tile> = Vec::new();
        for dy in [4, -2, 5, -3] {
            for dx in -2..(rw + 4) {
                sc.push((c0.x + dx, c0.y + dy));
            }
        }
        for dx in [4, -2, 5, -3] {
            for dy in 0..(rh + 2) {
                sc.push((c0.x + dx, c0.y + dy));
            }
        }
        let mut added = 0;
        for (sx, sy) in sc {
            if added >= storage {
                break;
            }
            if !(x0 <= sx && sx < x1 && y0 <= sy && sy < y1) || occ.contains(&(sx, sy)) {
                continue;
            }
            lay.place(data, STORAGE, sx, sy, N, "robonet-storage")?;
            occ.insert((sx, sy));
            added += 1;
        }
    }
    if !placed.is_empty() {
        power_zone_layout(&mut lay, data, occ_base, existing, pole, Some(bounds), avoid_rp.is_some())?;
        if heat {
            lay = add_heat_pipes(&lay, data)?;
        }
    }
    let np = lay.entities.iter().filter(|e| data.poles.contains_key(&e.name)).count();
    let ns = lay.entities.iter().filter(|e| e.name == STORAGE).count();
    lay.info.insert("kind".into(), json!("robonet_grid"));
    lay.info.insert("zone_id".into(), json!(zone_id));
    lay.info.insert("bbox".into(), json!([x0, y0, x1, y1]));
    lay.info.insert("roboports".into(), json!(placed.len()));
    lay.info.insert("storage_chests".into(), json!(ns));
    lay.info.insert("poles".into(), json!(np));
    Ok((lay, centers, warns))
}

fn pct0(x: f64) -> String {
    format!("{:.0}%", x * 100.0)
}

fn elevated_rail_advice(surface: &str, islands: usize, lf: f64, gap: i64) -> String {
    let label = match canonical_planet(surface).as_str() {
        "vulcanus" => "熔岩湖",
        "fulgora" => "油海",
        "gleba" => "湿地水域",
        "aquilo" => "氨海",
        _ => "水域",
    };
    if islands > 1 {
        return format!(
            "检测到 {} 个被{}隔开的分离陆地岛屿（液体占比 {}，最大跨距 {} 格）：已拒绝铺设跨海凹形单网（机器人直线飞行会在海面耗尽电量死锁）。请为各岛分别部署独立凸形蜂窝子网（见 sub_zones），跨海物料运输请使用高架铁路（elevated-rail：rail-ramp + rail-support + elevated-straight-rail）。",
            islands,
            label,
            pct0(lf),
            gap
        );
    }
    format!(
        "检测到内凹{}海湾或高液体占比（液体占比 {}，最大内部跨距 {} 格）：已拒绝构建跨海凹形单网，已自动拆分为独立凸形子区（sub_zones）；跨区连接请使用高架铁路（elevated-rail）或先填海后再合并网络。",
        label,
        pct0(lf),
        gap
    )
}

/// 为指定矩形工业区 / 孤岛铺设凸形蜂窝指令平台网（间距 ≤ 48 格），严格拒绝跨海凹形单网。
pub fn build_robonet_grid(
    bx: FBox,
    blocked: &HashSet<Tile>,
    poles: &[Entity],
    data: &GameData,
    surface: &str,
    liquid: &HashSet<Tile>,
    pole: &str,
    spacing: i64,
    charging_cluster: i64,
    storage_chests: i64,
    max_liquid_fraction: f64,
    min_gap_width: i64,
    aquilo_heat: Option<bool>,
) -> Result<RobonetGridResult> {
    let (x0, y0) = (bx.0.floor() as i64, bx.1.floor() as i64);
    let (x1, y1) = (bx.2.ceil() as i64, bx.3.ceil() as i64);
    if x1 <= x0 || y1 <= y0 {
        return Err(Error::Value(format!("无效区域框 ({}, {}, {}, {})", bx.0, bx.1, bx.2, bx.3)));
    }
    if !data.poles.contains_key(pole) {
        return Err(Error::Value(format!("未知电线杆 {}", pole)));
    }
    let heat = aquilo_heat.unwrap_or_else(|| planet_profile(surface).requires_heat);
    let liq_in: HashSet<Tile> = liquid.iter().copied().filter(|t| x0 <= t.0 && t.0 < x1 && y0 <= t.1 && t.1 < y1).collect();
    let mut occ_base = blocked.clone();
    occ_base.extend(liquid.iter().copied());
    let area = 1.max((x1 - x0) * (y1 - y0));
    let cs = 4;
    let (islands, max_gap, (cut_axis, cut_coord), lf) = analyze_convexity(x0, y0, x1, y1, &liq_in, cs);
    if islands.is_empty() {
        return Ok(RobonetGridResult {
            ok: false,
            convex: false,
            surface: surface.into(),
            liquid_fraction: py_round(lf, 4),
            max_internal_gap: max_gap,
            disconnected_islands: 0,
            recommendation: "目标区域全部为水域/油海/熔岩/氨海或虚空，无法放置指令平台；请先选陆地主岛或铺设填海/地基。".into(),
            warnings: vec!["目标区域内无可用陆地".into()],
            ..Default::default()
        });
    }
    let convex = islands.len() == 1 && lf <= max_liquid_fraction && max_gap < min_gap_width;
    if convex {
        let (lay, _, warns) = build_single_zone(0, (x0, y0, x1, y1), &occ_base, poles, data, pole, spacing, charging_cluster, storage_chests, heat, None)?;
        let n_rp = lay.entities.iter().filter(|e| e.name == ROBOPORT).count() as i64;
        let bom = lay.count();
        let sub = RobonetSubZone { zone_id: 0, bbox: (x0, y0, x1, y1), land_tiles: 0.max(area - liq_in.len() as i64), liquid_fraction: py_round(lf, 4), roboports: n_rp, layout: lay.clone() };
        let mut w = warns;
        if n_rp == 0 {
            w.push("区域内全被障碍物占满，无法放置指令平台".into());
        }
        return Ok(RobonetGridResult {
            ok: n_rp > 0,
            convex: true,
            surface: surface.into(),
            liquid_fraction: py_round(lf, 4),
            max_internal_gap: max_gap,
            disconnected_islands: 1,
            layout: lay,
            sub_zones: vec![sub],
            warnings: w,
            bom,
            ..Default::default()
        });
    }
    let mut sub_boxes: Vec<(i64, i64, i64, i64, i64)> = Vec::new();
    if islands.len() > 1 {
        for isl in &islands {
            let ix0 = x0 + isl.iter().map(|c| c.0).min().unwrap() * cs;
            let iy0 = y0 + isl.iter().map(|c| c.1).min().unwrap() * cs;
            let ix1 = x1.min(x0 + (isl.iter().map(|c| c.0).max().unwrap() + 1) * cs);
            let iy1 = y1.min(y0 + (isl.iter().map(|c| c.1).max().unwrap() + 1) * cs);
            if ix1 - ix0 >= 4 && iy1 - iy0 >= 4 {
                sub_boxes.push((ix0, iy0, ix1, iy1, isl.len() as i64 * cs * cs));
            }
        }
    } else {
        let halves = if cut_axis == 0 && x0 + 4 <= cut_coord && cut_coord <= x1 - 4 {
            vec![(x0, y0, cut_coord, y1), (cut_coord, y0, x1, y1)]
        } else if y0 + 4 <= cut_coord && cut_coord <= y1 - 4 {
            vec![(x0, y0, x1, cut_coord), (x0, cut_coord, x1, y1)]
        } else {
            let mx = (x0 + x1).div_euclid(2);
            vec![(x0, y0, mx, y1), (mx, y0, x1, y1)]
        };
        for (hx0, hy0, hx1, hy1) in halves {
            let lc: Vec<&(i64, i64)> = islands[0].iter().filter(|c| hx0 <= x0 + c.0 * cs && x0 + c.0 * cs < hx1 && hy0 <= y0 + c.1 * cs && y0 + c.1 * cs < hy1).collect();
            let (tx0, ty0, tx1, ty1) = if !lc.is_empty() {
                (
                    hx0.max(x0 + lc.iter().map(|c| c.0).min().unwrap() * cs),
                    hy0.max(y0 + lc.iter().map(|c| c.1).min().unwrap() * cs),
                    hx1.min(x0 + (lc.iter().map(|c| c.0).max().unwrap() + 1) * cs),
                    hy1.min(y0 + (lc.iter().map(|c| c.1).max().unwrap() + 1) * cs),
                )
            } else {
                (hx0, hy0, hx1, hy1)
            };
            let hl = liq_in.iter().filter(|t| tx0 <= t.0 && t.0 < tx1 && ty0 <= t.1 && t.1 < ty1).count() as i64;
            let ha = 1.max((tx1 - tx0) * (ty1 - ty0));
            if tx1 - tx0 >= 4 && ty1 - ty0 >= 4 && ha - hl >= 16 {
                sub_boxes.push((tx0, ty0, tx1, ty1, ha - hl));
            }
        }
    }
    let mut subs = Vec::new();
    let mut all_w: Vec<String> = Vec::new();
    let mut bom: BTreeMap<String, i64> = BTreeMap::new();
    let mut prev: Vec<(f64, f64)> = Vec::new();
    for (zid, (sx0, sy0, sx1, sy1, est)) in sub_boxes.into_iter().enumerate() {
        let sa = 1.max((sx1 - sx0) * (sy1 - sy0));
        let sl = liq_in.iter().filter(|t| sx0 <= t.0 && t.0 < sx1 && sy0 <= t.1 && t.1 < sy1).count() as i64;
        let (sl_lay, ctrs, w) = build_single_zone(zid as i64, (sx0, sy0, sx1, sy1), &occ_base, poles, data, pole, spacing, charging_cluster.min(1), storage_chests.min(4), heat, Some(&prev))?;
        prev.extend(ctrs);
        all_w.extend(w);
        for (k, v) in sl_lay.count() {
            *bom.entry(k).or_insert(0) += v;
        }
        subs.push(RobonetSubZone {
            zone_id: zid as i64,
            bbox: (sx0, sy0, sx1, sy1),
            land_tiles: 0.max(est.min(sa - sl)),
            liquid_fraction: py_round(sl as f64 / sa as f64, 4),
            roboports: sl_lay.entities.iter().filter(|e| e.name == ROBOPORT).count() as i64,
            layout: sl_lay,
        });
    }
    let advice = elevated_rail_advice(surface, islands.len(), lf, max_gap);
    all_w.insert(0, advice.clone());
    Ok(RobonetGridResult {
        ok: false,
        convex: false,
        surface: surface.into(),
        liquid_fraction: py_round(lf, 4),
        max_internal_gap: max_gap,
        disconnected_islands: islands.len() as i64,
        layout: Layout { name: "robonet_refused_concave".into(), ..Default::default() },
        sub_zones: subs,
        recommendation: advice,
        warnings: all_w,
        bom,
    })
}

/// 机器人集群自扩编馈送模块。
pub fn build_swarm_feeder(
    pos: (i64, i64),
    data: &GameData,
    logistic_target: i64,
    construction_target: i64,
    min_idle_logistic: Option<i64>,
    min_idle_construction: Option<i64>,
    inserter: &str,
    pole: &str,
    include_roboport: bool,
    aquilo_heat: bool,
) -> Result<Layout> {
    let (rx, ry) = pos;
    if logistic_target < 0 || construction_target < 0 {
        return Err(Error::Value("logistic_target 与 construction_target 不能为负数".into()));
    }
    if min_idle_logistic.map(|v| v < 0).unwrap_or(false) || min_idle_construction.map(|v| v < 0).unwrap_or(false) {
        return Err(Error::Value("min_idle_logistic 与 min_idle_construction 不能为负数".into()));
    }
    let use_log = min_idle_logistic.map(|v| v > 0).unwrap_or(logistic_target > 0);
    let use_con = min_idle_construction.map(|v| v > 0).unwrap_or(construction_target > 0);
    if !use_log && !use_con {
        return Err(Error::Value("logistic_target 与 construction_target 不能同时为 0".into()));
    }
    if !data.poles.contains_key(pole) {
        return Err(Error::Value(format!("未知电线杆 {}", pole)));
    }
    let ins = data.inserter_of(inserter).ok_or_else(|| Error::Value(format!("未知机械臂 {}", inserter)))?;
    if ins.reach != 1 {
        return Err(Error::Value(format!("build_swarm_feeder 需要臂长为 1 的机械臂，{} 臂长为 {}", inserter, ins.reach)));
    }
    let mut lay = Layout { name: "swarm_feeder".into(), ..Default::default() };
    let mut rp = make(data, ROBOPORT, rx, ry, N)?.role(if include_roboport { "swarm-roboport" } else { "_temp_existing_roboport" });
    rp.circuit = Some(stats_circuit());
    lay.entities.push(rp);
    let (sig_log, val_log, stat_log) = match min_idle_logistic {
        Some(v) => ("signal-X", v, "available_logistic"),
        None => ("signal-Y", logistic_target, "total_logistic"),
    };
    let (sig_con, val_con, stat_con) = match min_idle_construction {
        Some(v) => ("signal-Z", v, "available_construction"),
        None => ("signal-T", construction_target, "total_construction"),
    };
    let mut gate = |x: i64, src: (i64, i64), sig: &str, val: i64, stat: &str, role: &str, item: &str, req_role: &str, lay: &mut Layout| -> Result<()> {
        let mut e = make(data, inserter, x, ry + 4, S)?.role(role);
        e.circuit_limit = Some((src.0, src.1, sig.into(), val));
        e.circuit = Some(crate::world::store::map_from(json!({"src": [src.0, src.1], "signal": sig, "comparator": "<", "constant": val, "stat": stat, "wire": "red", "stack_size": 1})));
        lay.entities.push(e);
        let mut r = make(data, REQUESTER, x, ry + 5, N)?.role(req_role);
        let mut rq = IndexMap::new();
        rq.insert(item.to_string(), 50.min(10.max(val)));
        r.req = Some(rq);
        lay.entities.push(r);
        Ok(())
    };
    if use_log {
        gate(rx, (rx + 1, ry + 2), sig_log, val_log, stat_log, "swarm-log-in", LOGISTIC_ROBOT, "swarm-log-req", &mut lay)?;
    }
    if use_con {
        gate(rx + 2, (rx + 2, ry + 2), sig_con, val_con, stat_con, "swarm-con-in", CONSTRUCTION_ROBOT, "swarm-con-req", &mut lay)?;
    }
    let (pw, ph) = data.size_of(pole)?;
    if pw == 1 && ph == 1 {
        lay.place(data, pole, rx + 1, ry + 4, N, "power")?;
    } else if pw == 2 && ph == 2 {
        lay.place(data, pole, rx + 4, ry + 4, N, "power")?;
    }
    ensure_connected_power(&mut lay, data, pole)?;
    if aquilo_heat {
        lay = add_heat_pipes(&lay, data)?;
    }
    if !include_roboport {
        lay.entities.retain(|e| e.role != "_temp_existing_roboport");
    }
    let (w, h) = lay.size();
    let info = json!({"kind": "swarm_feeder", "roboport_pos": [rx, ry], "logistic_target": logistic_target, "construction_target": construction_target,
        "min_idle_logistic": min_idle_logistic, "min_idle_construction": min_idle_construction,
        "logistic_signal": if use_log { Value::from(sig_log) } else { Value::Null },
        "construction_signal": if use_con { Value::from(sig_con) } else { Value::Null },
        "include_roboport": include_roboport, "aquilo_heat": aquilo_heat, "width": w, "height": h});
    for (k, v) in crate::world::store::map_from(info) {
        lay.info.insert(k, v);
    }
    Ok(lay)
}

/// 零作弊外星着陆机器人补给模块：在指令平台旁建造货运着陆台（cargo-landing-pad）并用过滤长臂机械臂直接将轨道空投的机器人装入指令平台。
/// 不依赖 requester-chest（无需 logistic-system 科技）；cargo-landing-pad 严格对齐 Factorio 2.x 偶数 2×2 网格，Aquilo 自动加伴热管与加热塔。
#[allow(clippy::too_many_arguments)]
pub fn build_landing_robot_feeder(
    pos: (i64, i64),
    data: &GameData,
    logistic_target: i64,
    construction_target: i64,
    inserter: &str,
    pole: &str,
    side: i64,
    aquilo_heat: bool,
) -> Result<Layout> {
    let (rx, ry) = pos;
    if logistic_target < 0 || construction_target < 0 {
        return Err(Error::Value("logistic_target 与 construction_target 不能为负数".into()));
    }
    let use_log = logistic_target > 0;
    let use_con = construction_target > 0;
    if !use_log && !use_con {
        return Err(Error::Value("logistic_target 与 construction_target 不能同时为 0".into()));
    }
    if !data.poles.contains_key(pole) {
        return Err(Error::Value(format!("未知电线杆 {}", pole)));
    }
    let ins = data
        .inserter_of(inserter)
        .ok_or_else(|| Error::Value(format!("未知机械臂 {}", inserter)))?;
    if ins.reach != 2 {
        return Err(Error::Value(format!(
            "build_landing_robot_feeder 需要臂长为 2 的长臂机械臂（兼容着陆台 2×2 网格对齐），{} 臂长为 {}",
            inserter, ins.reach
        )));
    }
    let even_floor = |v: i64| v - v.rem_euclid(2);
    let even_ceil = |v: i64| v + v.rem_euclid(2);
    let (pad_pos, log_ins, con_ins, pole_1x1, pole_2x2) = match side {
        N => (
            (even_floor(rx - 2), even_floor(ry - 9)),
            (rx, ry - 1),
            (rx + 2, ry - 1),
            (rx + 1, ry - 1),
            (rx + 4, ry - 1),
        ),
        S => (
            (even_floor(rx - 2), even_ceil(ry + 5)),
            (rx, ry + 4),
            (rx + 2, ry + 4),
            (rx + 1, ry + 4),
            (rx + 4, ry + 3),
        ),
        E => (
            (even_ceil(rx + 5), even_floor(ry - 2)),
            (rx + 4, ry),
            (rx + 4, ry + 2),
            (rx + 4, ry + 1),
            (rx + 3, ry + 4),
        ),
        W => (
            (even_floor(rx - 9), even_floor(ry - 2)),
            (rx - 1, ry),
            (rx - 1, ry + 2),
            (rx - 1, ry + 1),
            (rx - 1, ry + 4),
        ),
        _ => return Err(Error::Value(format!("无效着陆台方向 {}", side))),
    };
    let mut lay = Layout {
        name: "landing_robot_feeder".into(),
        ..Default::default()
    };
    let mut rp = make(data, ROBOPORT, rx, ry, N)?.role("_temp_existing_roboport");
    rp.circuit = Some(stats_circuit());
    lay.entities.push(rp);

    lay.place(data, LANDING_PAD, pad_pos.0, pad_pos.1, N, "landing-pad")?;

    let mut add_arm = |at: (i64, i64), src: (i64, i64), sig: &str, val: i64, stat: &str, role: &str, item: &str| -> Result<()> {
        let mut e = make(data, inserter, at.0, at.1, side)?.role(role);
        e.filter = Some(item.into());
        e.circuit_limit = Some((src.0, src.1, sig.into(), val));
        e.circuit = Some(crate::world::store::map_from(json!({
            "src": [src.0, src.1],
            "signal": sig,
            "comparator": "<",
            "constant": val,
            "stat": stat,
            "wire": "red",
            "stack_size": 1
        })));
        lay.entities.push(e);
        Ok(())
    };
    if use_log {
        add_arm(
            log_ins,
            (rx + 1, ry + 2),
            "signal-Y",
            logistic_target,
            "total_logistic",
            "landing-log-in",
            LOGISTIC_ROBOT,
        )?;
    }
    if use_con {
        add_arm(
            con_ins,
            (rx + 2, ry + 2),
            "signal-T",
            construction_target,
            "total_construction",
            "landing-con-in",
            CONSTRUCTION_ROBOT,
        )?;
    }
    let (pw, ph) = data.size_of(pole)?;
    if pw == 1 && ph == 1 {
        lay.place(data, pole, pole_1x1.0, pole_1x1.1, N, "power")?;
    } else if pw == 2 && ph == 2 {
        lay.place(data, pole, pole_2x2.0, pole_2x2.1, N, "power")?;
    }
    ensure_connected_power(&mut lay, data, pole)?;
    if aquilo_heat {
        lay = add_heat_pipes_ex(&lay, data, true)?;
    }
    lay.entities.retain(|e| e.role != "_temp_existing_roboport");
    let (w, h) = lay.size();
    let info = json!({
        "kind": "landing_robot_feeder",
        "roboport_pos": [rx, ry],
        "landing_pad_pos": [pad_pos.0, pad_pos.1],
        "side": side,
        "logistic_target": logistic_target,
        "construction_target": construction_target,
        "aquilo_heat": aquilo_heat,
        "width": w,
        "height": h,
    });
    for (k, v) in crate::world::store::map_from(info) {
        lay.info.insert(k, v);
    }
    Ok(lay)
}

pub fn _unused(_: Json) {}

#[cfg(test)]
mod depot_chain_tests {
    use super::*;

    #[test]
    fn a_relay_pole_can_reach_the_existing_grid() {
        let data = crate::rules::gamedata::bundled_space_age();
        let port = (0.0, 0.0, 4.0, 4.0);
        let pole = "small-electric-pole";
        let anchor = make(&data, pole, 16, 2, N).unwrap();
        let extensions = power_for(&data, port, &HashSet::new(),
            std::slice::from_ref(&anchor), pole).unwrap().unwrap();
        let [consumer, relay] = extensions.as_slice() else { panic!("a pair of poles is required") };
        assert!(supplies(consumer, port, &data));
        assert!(dist(consumer.center(), relay.center()) <= wire(&data, pole));
        assert!(dist(relay.center(), anchor.center()) <= wire(&data, pole));
    }

    #[test]
    fn a_large_pole_must_clear_the_entire_footprint() {
        let data = crate::rules::gamedata::bundled_space_age();
        let bounds = (0.0, 0.0, 4.0, 4.0);
        let overlapping = make(&data, "big-electric-pole", -1, 0, N).unwrap();
        assert!(!pole_footprint_clear(&overlapping, bounds, &HashSet::new()));

        let adjacent = make(&data, "big-electric-pole", -2, 0, N).unwrap();
        assert!(pole_footprint_clear(&adjacent, bounds, &HashSet::new()));
        assert!(!pole_footprint_clear(
            &adjacent,
            bounds,
            &HashSet::from([(-1, 1)]),
        ));
    }

    #[test]
    fn landing_robot_feeder_avoids_requester_chest_and_heats_on_aquilo() {
        let data = crate::rules::gamedata::bundled_space_age();
        for pos in [(10, 10), (11, 11), (-2, -2), (-3, -3)] {
            for side in [N, S, E, W] {
                let lay = build_landing_robot_feeder(
                    pos,
                    &data,
                    0,
                    10,
                    "long-handed-inserter",
                    "medium-electric-pole",
                    side,
                    false,
                )
                .unwrap();
                let pad = lay
                    .entities
                    .iter()
                    .find(|e| e.name == LANDING_PAD)
                    .expect("cargo-landing-pad");
                assert_eq!(pad.x.rem_euclid(2), 0, "pad x must align to 2x2 grid");
                assert_eq!(pad.y.rem_euclid(2), 0, "pad y must align to 2x2 grid");
                assert!(lay.entities.iter().all(|e| e.name != REQUESTER));
                let arm = lay
                    .entities
                    .iter()
                    .find(|e| e.role == "landing-con-in")
                    .expect("construction robot inserter");
                assert_eq!(arm.filter.as_deref(), Some(CONSTRUCTION_ROBOT));
                assert_eq!(arm.d, side);
                // Must not overlap the existing roboport footprint
                let rp_tiles: HashSet<Tile> = (pos.0..pos.0 + 4)
                    .flat_map(|x| (pos.1..pos.1 + 4).map(move |y| (x, y)))
                    .collect();
                for e in &lay.entities {
                    assert!(e.tiles().all(|t| !rp_tiles.contains(&t)), "pos {pos:?} side {side}: {} overlaps roboport", e.name);
                }
                // Must have zero internal tile overlaps
                let mut seen = HashSet::new();
                for e in &lay.entities {
                    for t in e.tiles() {
                        assert!(seen.insert(t), "pos {pos:?} side {side}: duplicate tile {t:?} on {}", e.name);
                    }
                }
            }
        }
        let aq = build_landing_robot_feeder(
            (-2, -2),
            &data,
            0,
            10,
            "long-handed-inserter",
            "medium-electric-pole",
            N,
            true,
        )
        .unwrap();
        assert_eq!(aq.entities.iter().filter(|e| e.name == LANDING_PAD).count(), 1);
        assert!(aq.entities.iter().any(|e| e.name == "heat-pipe"));
        assert!(aq.entities.iter().any(|e| e.name == "heating-tower"));
    }
}
