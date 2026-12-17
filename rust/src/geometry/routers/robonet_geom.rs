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
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};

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

fn entity_in_bounds(e: &Entity, bounds: Option<(i64, i64, i64, i64)>) -> bool {
    bounds.is_none_or(|(x0, y0, x1, y1)| {
        e.x >= x0 && e.x + e.w <= x1 && e.y >= y0 && e.y + e.h <= y1
    })
}

fn entities_overlap(a: &Entity, b: &Entity) -> bool {
    a.x < b.x + b.w && a.x + a.w > b.x && a.y < b.y + b.h && a.y + a.h > b.y
}

fn poles_wire_linked(data: &GameData, a: &Entity, b: &Entity) -> bool {
    let reach = wire(data, &a.name).min(wire(data, &b.name));
    dist(a.center(), b.center()) <= reach - 1e-6
}

#[derive(Clone, Copy)]
struct HeapEntry {
    f: f64,
    g: usize,
    idx: usize,
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.idx == other.idx && self.g == other.g && self.f.to_bits() == other.f.to_bits()
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .f
            .total_cmp(&self.f)
            .then_with(|| other.g.cmp(&self.g))
            .then_with(|| other.idx.cmp(&self.idx))
    }
}

fn collect_consumer_poles(
    data: &GameData,
    b: FBox,
    blocked: &HashSet<Tile>,
    pole: &str,
    bounds: Option<(i64, i64, i64, i64)>,
) -> Result<Vec<Entity>> {
    let (x0, y0, x1, y1) = (b.0 as i64, b.1 as i64, b.2 as i64, b.3 as i64);
    let mut cand: Vec<Tile> = Vec::new();
    for x in (x0 - 3)..=(x1 + 2) {
        for y in (y0 - 3)..=(y1 + 2) {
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
        ka.0.total_cmp(&kc.0).then_with(|| ka.1.cmp(&kc.1))
    });
    let mut out = Vec::new();
    for t in cand {
        let p = make(data, pole, t.0, t.1, N)?.role("robonet");
        if !entity_in_bounds(&p, bounds)
            || !pole_footprint_clear(&p, b, blocked)
            || !supplies(&p, b, data)
        {
            continue;
        }
        out.push(p);
    }
    Ok(out)
}

fn greedy_pole_bridge(
    data: &GameData,
    b: FBox,
    blocked: &HashSet<Tile>,
    targets: &[&Entity],
    start: Entity,
    hop_pole: &str,
    bounds: Option<(i64, i64, i64, i64)>,
) -> Result<Option<Vec<Entity>>> {
    let Some(&anchor) = targets.first() else {
        return Ok(None);
    };
    let goal_pt = anchor.center();
    let hop_wire = wire(data, hop_pole);
    let (pw, ph) = data.size_of(hop_pole)?;
    let mut chain = vec![start];
    let mut used: HashSet<Tile> = chain[0].tiles().collect();
    for _ in 0..20 {
        let cur_ent = chain.last().unwrap();
        if targets.iter().any(|q| poles_wire_linked(data, cur_ent, q)) {
            return Ok(Some(chain));
        }
        let cur = cur_ent.center();
        let cur_wire = wire(data, &cur_ent.name);
        let edge_reach = cur_wire.min(hop_wire);
        let radius = edge_reach.floor() as i64;
        let cur_dist = dist(cur, goal_pt);
        let mut best_next: Option<(f64, Entity)> = None;
        let (rx0, rx1, ry0, ry1) = if radius <= 12 {
            let cx = cur.0.floor() as i64;
            let cy = cur.1.floor() as i64;
            (cx - radius, cx + radius, cy - radius, cy + radius)
        } else {
            let step = (edge_reach - 1.0).max(1.0);
            let k = if cur_dist > 1e-6 { (step / cur_dist).min(1.0) } else { 0.0 };
            let (tx, ty) = (cur.0 + (goal_pt.0 - cur.0) * k, cur.1 + (goal_pt.1 - cur.1) * k);
            let ix = tx.floor() as i64;
            let iy = ty.floor() as i64;
            (ix - 6, ix + 6, iy - 6, iy + 6)
        };
        for x in rx0..=rx1 {
            for y in ry0..=ry1 {
                if let Some((bx0, by0, bx1, by1)) = bounds {
                    if x < bx0 || x + pw > bx1 || y < by0 || y + ph > by1 {
                        continue;
                    }
                }
                if blocked.contains(&(x, y)) || used.contains(&(x, y)) {
                    continue;
                }
                let nxt = make(data, hop_pole, x, y, N)?.role("robonet");
                if !entity_in_bounds(&nxt, bounds)
                    || !poles_wire_linked(data, cur_ent, &nxt)
                    || !pole_footprint_clear(&nxt, b, blocked)
                    || nxt.tiles().any(|tile| used.contains(&tile))
                    || targets.iter().any(|q| entities_overlap(&nxt, q))
                {
                    continue;
                }
                let sc = dist(nxt.center(), goal_pt);
                let direct_hit = targets.iter().any(|q| poles_wire_linked(data, &nxt, q));
                if (direct_hit || sc < cur_dist - 0.5)
                    && best_next.as_ref().is_none_or(|best| sc < best.0)
                {
                    best_next = Some((sc, nxt));
                }
            }
        }
        let Some((_, nxt)) = best_next else { break };
        used.extend(nxt.tiles());
        chain.push(nxt);
    }
    if targets.iter().any(|q| poles_wire_linked(data, chain.last().unwrap(), q)) {
        return Ok(Some(chain));
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn astar_pole_bridge(
    data: &GameData,
    b: FBox,
    blocked: &HashSet<Tile>,
    targets: &[&Entity],
    starts: &[Entity],
    hop_pole: &str,
    bounds: Option<(i64, i64, i64, i64)>,
) -> Result<Option<Vec<Entity>>> {
    if targets.is_empty() || starts.is_empty() {
        return Ok(None);
    }
    let hop_wire = wire(data, hop_pole);
    let (pw, ph) = data.size_of(hop_pole)?;
    let cell: i64 = if hop_wire >= 20.0 { 6 } else { 3 };
    let mx = (b.0 + b.2) / 2.0;
    let my = (b.1 + b.3) / 2.0;
    let max_box = (
        (mx - 176.0).floor() as i64,
        (my - 176.0).floor() as i64,
        (mx + 176.0).ceil() as i64,
        (my + 176.0).ceil() as i64,
    );
    let eff_bounds = match bounds {
        Some((x0, y0, x1, y1)) => (
            x0.max(max_box.0),
            y0.max(max_box.1),
            x1.min(max_box.2),
            y1.min(max_box.3),
        ),
        None => max_box,
    };

    struct PoleNode {
        ent: Entity,
        parent: Option<usize>,
        g: usize,
    }

    let heuristic = |pt: (f64, f64)| -> f64 {
        targets
            .iter()
            .map(|q| {
                let qw = wire(data, &q.name).min(hop_wire);
                (dist(pt, q.center()) - qw).max(0.0) / hop_wire.max(1.0)
            })
            .fold(f64::INFINITY, f64::min)
    };

    let mut nodes: Vec<PoleNode> = Vec::new();
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::new();
    let mut best_g: HashMap<(i64, i64), usize> = HashMap::new();

    for st in starts {
        if targets.iter().any(|q| poles_wire_linked(data, st, q)) {
            return Ok(Some(vec![st.clone()]));
        }
        let key = (st.x.div_euclid(cell), st.y.div_euclid(cell));
        if best_g.get(&key).is_some_and(|&prev| prev <= 1) {
            continue;
        }
        best_g.insert(key, 1);
        let idx = nodes.len();
        let f = 1.0 + 1.15 * heuristic(st.center());
        nodes.push(PoleNode {
            ent: st.clone(),
            parent: None,
            g: 1,
        });
        heap.push(HeapEntry { f, g: 1, idx });
    }

    let dirs_count: usize = 12;
    let radii_fracs: &[f64] = if hop_wire >= 20.0 {
        &[0.95, 0.58]
    } else {
        &[0.94, 0.62]
    };

    let (ex0, ey0, ex1, ey1) = eff_bounds;
    let (bx0, by0, bx1, by1) = (b.0 as i64, b.1 as i64, b.2 as i64, b.3 as i64);
    let half_w = pw as f64 / 2.0;
    let half_h = ph as f64 / 2.0;
    let footprint_ok = |tx: i64, ty: i64| -> bool {
        if tx < ex0 || tx + pw > ex1 || ty < ey0 || ty + ph > ey1 {
            return false;
        }
        if tx < bx1 && tx + pw > bx0 && ty < by1 && ty + ph > by0 {
            return false;
        }
        for ix in 0..pw {
            for iy in 0..ph {
                if blocked.contains(&(tx + ix, ty + iy)) {
                    return false;
                }
            }
        }
        true
    };
    let target_reach: Vec<((f64, f64), f64)> = targets
        .iter()
        .map(|q| (q.center(), hop_wire.min(wire(data, &q.name)) - 1e-6))
        .collect();

    let mut expansions = 0usize;
    const MAX_EXPANSIONS: usize = 160;
    const MAX_DEPTH: usize = 20;

    while let Some(cur_entry) = heap.pop() {
        let u_idx = cur_entry.idx;
        let u_g = nodes[u_idx].g;
        if u_g >= MAX_DEPTH {
            continue;
        }
        let u_key = (
            nodes[u_idx].ent.x.div_euclid(cell),
            nodes[u_idx].ent.y.div_euclid(cell),
        );
        if best_g.get(&u_key).is_some_and(|&bg| bg < u_g) {
            continue;
        }
        expansions += 1;
        if expansions > MAX_EXPANSIONS {
            break;
        }
        let uc = nodes[u_idx].ent.center();
        let uw = wire(data, &nodes[u_idx].ent.name);
        let edge_reach = uw.min(hop_wire);
        let next_g = u_g + 1;

        let overlaps_any_target = |tx: i64, ty: i64| -> bool {
            targets
                .iter()
                .any(|t| tx < t.x + t.w && tx + pw > t.x && ty < t.y + t.h && ty + ph > t.y)
        };
        let overlaps_ancestor = |tx: i64, ty: i64, nodes: &[PoleNode]| -> bool {
            let mut a = Some(u_idx);
            while let Some(ai) = a {
                let ae = &nodes[ai].ent;
                if tx < ae.x + ae.w && tx + pw > ae.x && ty < ae.y + ae.h && ty + ph > ae.y {
                    return true;
                }
                a = nodes[ai].parent;
            }
            false
        };

        // Direct step-down check toward any live pole reachable in 1 more hop.
        for &(qc, qw) in &target_reach {
            let dq = dist(uc, qc);
            if dq > edge_reach + qw + 1e-6 {
                continue;
            }
            let frac = if dq > 1e-6 {
                ((dq - (qw - 1.5).max(1.0)).max(0.0) / dq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let ideal_x = (uc.0 + (qc.0 - uc.0) * frac - half_w).round() as i64;
            let ideal_y = (uc.1 + (qc.1 - uc.1) * frac - half_h).round() as i64;
            let scan_r = (qw.ceil() as i64).min(6);
            for dx in -scan_r..=scan_r {
                for dy in -scan_r..=scan_r {
                    let tx = ideal_x + dx;
                    let ty = ideal_y + dy;
                    if !footprint_ok(tx, ty) {
                        continue;
                    }
                    let nc = (tx as f64 + half_w, ty as f64 + half_h);
                    if dist(uc, nc) > edge_reach - 1e-6
                        || dist(nc, qc) > qw
                        || overlaps_any_target(tx, ty)
                        || overlaps_ancestor(tx, ty, &nodes)
                    {
                        continue;
                    }
                    let nxt = make(data, hop_pole, tx, ty, N)?.role("robonet");
                    let mut chain = vec![nxt];
                    let mut a = Some(u_idx);
                    while let Some(ai) = a {
                        chain.push(nodes[ai].ent.clone());
                        a = nodes[ai].parent;
                    }
                    chain.reverse();
                    return Ok(Some(chain));
                }
            }
        }

        let nearest_target = target_reach
            .iter()
            .min_by(|a, c| dist(uc, a.0).total_cmp(&dist(uc, c.0)))
            .unwrap()
            .0;
        let base_ang = (nearest_target.1 - uc.1).atan2(nearest_target.0 - uc.0);

        for &rf in radii_fracs {
            let r = (edge_reach - 0.5).max(1.0) * rf;
            for k in 0..dirs_count {
                let ang = base_ang + (k as f64) * std::f64::consts::TAU / (dirs_count as f64);
                let px = (uc.0 + r * ang.cos() - half_w).round() as i64;
                let py = (uc.1 + r * ang.sin() - half_h).round() as i64;
                let mut placed: Option<(i64, i64, bool)> = None;
                for &(dx, dy) in &[(0_i64, 0_i64), (1, 0), (-1, 0), (0, 1), (0, -1)] {
                    let tx = px + dx;
                    let ty = py + dy;
                    if !footprint_ok(tx, ty) {
                        continue;
                    }
                    let nc = (tx as f64 + half_w, ty as f64 + half_h);
                    if dist(uc, nc) > edge_reach - 1e-6 {
                        continue;
                    }
                    let hits_target = target_reach
                        .iter()
                        .any(|&(qc, qw)| dist(nc, qc) <= qw);
                    if !hits_target {
                        let key = (tx.div_euclid(cell), ty.div_euclid(cell));
                        if best_g.get(&key).is_some_and(|&bg| bg <= next_g) {
                            continue;
                        }
                    }
                    if overlaps_any_target(tx, ty) || overlaps_ancestor(tx, ty, &nodes) {
                        continue;
                    }
                    placed = Some((tx, ty, hits_target));
                    break;
                }
                let Some((tx, ty, hits_target)) = placed else { continue };
                let nxt = make(data, hop_pole, tx, ty, N)?.role("robonet");
                if hits_target {
                    let mut chain = vec![nxt];
                    let mut a = Some(u_idx);
                    while let Some(ai) = a {
                        chain.push(nodes[ai].ent.clone());
                        a = nodes[ai].parent;
                    }
                    chain.reverse();
                    return Ok(Some(chain));
                }
                let key = (tx.div_euclid(cell), ty.div_euclid(cell));
                best_g.insert(key, next_g);
                let h = heuristic(nxt.center());
                let idx = nodes.len();
                nodes.push(PoleNode {
                    ent: nxt,
                    parent: Some(u_idx),
                    g: next_g,
                });
                heap.push(HeapEntry {
                    f: next_g as f64 + 1.15 * h,
                    g: next_g,
                    idx,
                });
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
fn power_for(
    data: &GameData,
    b: FBox,
    blocked: &HashSet<Tile>,
    poles: &[Entity],
    pole: &str,
) -> Result<Option<Vec<Entity>>> {
    power_for_ex(data, b, blocked, poles, pole, None, None, true)
}

#[allow(clippy::too_many_arguments)]
fn power_for_ex(
    data: &GameData,
    b: FBox,
    blocked: &HashSet<Tile>,
    poles: &[Entity],
    pole: &str,
    bridge_pole: Option<&str>,
    bounds: Option<(i64, i64, i64, i64)>,
    allow_astar: bool,
) -> Result<Option<Vec<Entity>>> {
    let mx = (b.0 + b.2) / 2.0;
    let my = (b.1 + b.3) / 2.0;
    let near: Vec<&Entity> = poles
        .iter()
        .filter(|p| (p.center().0 - mx).abs() < 20.0 && (p.center().1 - my).abs() < 20.0)
        .collect();
    if near.iter().any(|p| supplies(p, b, data)) {
        return Ok(Some(vec![]));
    }
    let sw = wire(data, pole);
    let active_bridge = bridge_pole.filter(|&bp| {
        bp != pole && data.poles.contains_key(bp) && wire(data, bp) > sw
    });
    let candidates = collect_consumer_poles(data, b, blocked, pole, bounds)?;
    for p in &candidates {
        if near.iter().any(|q| poles_wire_linked(data, p, q)) {
            return Ok(Some(vec![p.clone()]));
        }
    }
    let bridge_candidates = if let Some(bp) = active_bridge {
        let bw = wire(data, bp);
        let bc = collect_consumer_poles(data, b, blocked, bp, bounds)?;
        for p in &bc {
            if poles
                .iter()
                .filter(|q| dist(p.center(), q.center()) <= bw + 1.0)
                .any(|q| poles_wire_linked(data, p, q))
            {
                return Ok(Some(vec![p.clone()]));
            }
        }
        bc
    } else {
        Vec::new()
    };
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
                    if !entity_in_bounds(&relay, bounds)
                        || !poles_wire_linked(data, consumer, &relay)
                        || !pole_footprint_clear(&relay, b, blocked)
                        || relay.tiles().any(|tile| occupied.contains(&tile))
                    {
                        continue;
                    }
                    if near.iter().any(|q| poles_wire_linked(data, &relay, q)) {
                        return Ok(Some(vec![consumer.clone(), relay]));
                    }
                }
            }
        }
    }
    // Cross-district roboport chains may step up to ROBOPORT_LINK (50 tiles) across
    // unpowered terrain, lava pools, or cliff bands. Bridge power via greedy straight
    // line first, then bounded A* obstacle-avoidance routing.
    let mut targets: Vec<&Entity> = poles
        .iter()
        .filter(|p| dist(p.center(), (mx, my)) <= 160.0)
        .collect();
    if targets.is_empty() {
        return Ok(None);
    }
    targets.sort_by(|a, c| {
        dist(a.center(), (mx, my))
            .total_cmp(&dist(c.center(), (mx, my)))
            .then_with(|| (a.x, a.y).cmp(&(c.x, c.y)))
    });
    targets.truncate(48);

    let hop_pole = active_bridge.unwrap_or(pole);
    let mut starts: Vec<Entity> = Vec::new();
    if active_bridge.is_some() {
        starts.extend(bridge_candidates.iter().take(4).cloned());
        starts.extend(candidates.iter().take(2).cloned());
    } else {
        starts.extend(candidates.iter().take(4).cloned());
    }
    let greedy_starts = if allow_astar { starts.len() } else { starts.len().min(2) };
    for st in &starts[..greedy_starts] {
        if let Some(chain) = greedy_pole_bridge(data, b, blocked, &targets, st.clone(), hop_pole, bounds)? {
            return Ok(Some(chain));
        }
    }
    if !allow_astar {
        return Ok(None);
    }
    astar_pole_bridge(data, b, blocked, &targets, &starts, hop_pole, bounds)
}

fn roboport_cell_spots(
    cx: i64,
    cy: i64,
    cell: i64,
    w: i64,
    h: i64,
    blocked: &HashSet<Tile>,
    bounds: (i64, i64, i64, i64),
    limit: usize,
) -> Vec<(i64, i64)> {
    let (bx0, by0, bx1, by1) = bounds;
    let x0 = cx * cell;
    let y0 = cy * cell;
    let max_ox = cell - w;
    let max_oy = cell - h;
    if max_ox < 0 || max_oy < 0 {
        return Vec::new();
    }
    let mid_ox = max_ox / 2;
    let mid_oy = max_oy / 2;
    let mut offsets: Vec<(i64, i64)> = Vec::with_capacity(((max_ox + 1) * (max_oy + 1)) as usize);
    for ox in 0..=max_ox {
        for oy in 0..=max_oy {
            offsets.push((ox, oy));
        }
    }
    offsets.sort_by_key(|&(ox, oy)| ((ox - mid_ox).abs() + (oy - mid_oy).abs(), ox, oy));
    let mut out = Vec::new();
    for (ox, oy) in offsets {
        let rx = x0 + ox;
        let ry = y0 + oy;
        if rx < bx0 || rx + w > bx1 || ry < by0 || ry + h > by1 {
            continue;
        }
        if (0..w).any(|i| (0..h).any(|j| blocked.contains(&(rx + i, ry + j)))) {
            continue;
        }
        out.push((rx, ry));
        if out.len() >= limit {
            break;
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn astar_roboport_path(
    blocked: &HashSet<Tile>,
    power_failed: &HashSet<(i64, i64)>,
    cell_cache: &mut HashMap<(i64, i64), Option<(i64, i64)>>,
    start: (f64, f64),
    goal: FBox,
    joins: &[(f64, f64)],
    w: i64,
    h: i64,
    max_hops: usize,
    bounds: (i64, i64, i64, i64),
) -> Option<Vec<(i64, i64)>> {
    const CELL: i64 = 16;
    let link = ROBOPORT_LINK as f64;
    let rng = ROBOPORT_RANGE as f64;
    let goal_c = ((goal.0 + goal.2) / 2.0, (goal.1 + goal.3) / 2.0);
    let is_goal = |c: (f64, f64)| -> bool {
        covers(c, goal, rng) || joins.iter().any(|j| linked(c, *j, link))
    };
    let heuristic = |c: (f64, f64)| -> f64 {
        let mut best = (((goal_c.0 - c.0).abs().max((goal_c.1 - c.1).abs()) - rng).max(0.0)) / link;
        for j in joins {
            let h = (((j.0 - c.0).abs().max((j.1 - c.1).abs()) - link).max(0.0)) / link;
            if h < best {
                best = h;
            }
        }
        best
    };

    struct RpNode {
        pos: Option<(i64, i64)>,
        center: (f64, f64),
        cell: (i64, i64),
        parent: Option<usize>,
        g: usize,
        g_cost: f64,
    }

    let start_cell = (
        ((start.0 - w as f64 / 2.0).floor() as i64).div_euclid(CELL),
        ((start.1 - h as f64 / 2.0).floor() as i64).div_euclid(CELL),
    );
    let mut nodes: Vec<RpNode> = vec![RpNode {
        pos: None,
        center: start,
        cell: start_cell,
        parent: None,
        g: 0,
        g_cost: 0.0,
    }];
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::new();
    let mut best_cost: HashMap<(i64, i64), f64> = HashMap::new();
    heap.push(HeapEntry {
        f: 1.1 * heuristic(start),
        g: 0,
        idx: 0,
    });

    let (bx0, by0, bx1, by1) = bounds;
    let min_cx = bx0.div_euclid(CELL);
    let max_cx = (bx1 - w).div_euclid(CELL);
    let min_cy = by0.div_euclid(CELL);
    let max_cy = (by1 - h).div_euclid(CELL);

    let mut expansions = 0usize;
    const MAX_EXPANSIONS: usize = 4500;

    while let Some(entry) = heap.pop() {
        let u_idx = entry.idx;
        let u_g = nodes[u_idx].g;
        let u_g_cost = nodes[u_idx].g_cost;
        let u_cell = nodes[u_idx].cell;
        let uc = nodes[u_idx].center;
        if u_idx > 0 && best_cost.get(&u_cell).is_some_and(|&bc| bc + 1e-6 < u_g_cost) {
            continue;
        }
        if is_goal(uc) {
            let mut path = Vec::new();
            let mut a = Some(u_idx);
            while let Some(ai) = a {
                if let Some(pos) = nodes[ai].pos {
                    path.push(pos);
                }
                a = nodes[ai].parent;
            }
            path.reverse();
            return Some(path);
        }
        if u_g >= max_hops {
            continue;
        }
        expansions += 1;
        if expansions > MAX_EXPANSIONS {
            break;
        }

        // Direct finishing hop check when close enough to finish in 1 roboport.
        if heuristic(uc) <= 1.5 {
            let mut aim_pts: Vec<(f64, f64)> = vec![goal_c];
            aim_pts.extend(joins.iter().copied());
            for aim in aim_pts {
                let cd = (aim.0 - uc.0).abs().max((aim.1 - uc.1).abs());
                if cd > link + rng + 24.0 {
                    continue;
                }
                let mid_x = ((uc.0 + aim.0) * 0.5 - w as f64 / 2.0).round() as i64;
                let mid_y = ((uc.1 + aim.1) * 0.5 - h as f64 / 2.0).round() as i64;
                for dx in -12..=12_i64 {
                    for dy in -12..=12_i64 {
                        let rx = mid_x + dx;
                        let ry = mid_y + dy;
                        if rx < bx0 || rx + w > bx1 || ry < by0 || ry + h > by1 {
                            continue;
                        }
                        let rc = (rx as f64 + w as f64 / 2.0, ry as f64 + h as f64 / 2.0);
                        if !linked(rc, uc, link) || !is_goal(rc) {
                            continue;
                        }
                        if (0..w).any(|i| (0..h).any(|j| blocked.contains(&(rx + i, ry + j)))) {
                            continue;
                        }
                        let cell_key = (rx.div_euclid(CELL), ry.div_euclid(CELL));
                        if power_failed.contains(&cell_key) {
                            continue;
                        }
                        let mut overlaps = false;
                        let mut a = Some(u_idx);
                        while let Some(ai) = a {
                            if let Some((px, py)) = nodes[ai].pos {
                                if rx < px + w && rx + w > px && ry < py + h && ry + h > py {
                                    overlaps = true;
                                    break;
                                }
                            }
                            a = nodes[ai].parent;
                        }
                        if overlaps {
                            continue;
                        }
                        let mut path = vec![(rx, ry)];
                        let mut a = Some(u_idx);
                        while let Some(ai) = a {
                            if let Some(pos) = nodes[ai].pos {
                                path.push(pos);
                            }
                            a = nodes[ai].parent;
                        }
                        path.reverse();
                        return Some(path);
                    }
                }
            }
        }

        for dcx in -4..=4_i64 {
            let ncx = u_cell.0 + dcx;
            if ncx < min_cx || ncx > max_cx {
                continue;
            }
            for dcy in -4..=4_i64 {
                if dcx == 0 && dcy == 0 {
                    continue;
                }
                let ncy = u_cell.1 + dcy;
                if ncy < min_cy || ncy > max_cy {
                    continue;
                }
                let ncell = (ncx, ncy);
                if power_failed.contains(&ncell) {
                    continue;
                }
                let spot = *cell_cache.entry(ncell).or_insert_with(|| {
                    roboport_cell_spots(ncx, ncy, CELL, w, h, blocked, bounds, 1)
                        .into_iter()
                        .next()
                });
                let Some((rx, ry)) = spot else { continue };
                let rc = (rx as f64 + w as f64 / 2.0, ry as f64 + h as f64 / 2.0);
                if !linked(rc, uc, link) {
                    continue;
                }
                let next_g = u_g + 1;
                let step_tie = 0.002 * dist(uc, rc) / link;
                let next_g_cost = u_g_cost + 1.0 + step_tie;
                if best_cost.get(&ncell).is_some_and(|&bc| bc <= next_g_cost + 1e-6) {
                    continue;
                }
                best_cost.insert(ncell, next_g_cost);
                let idx = nodes.len();
                let h_val = heuristic(rc);
                nodes.push(RpNode {
                    pos: Some((rx, ry)),
                    center: rc,
                    cell: ncell,
                    parent: Some(u_idx),
                    g: next_g,
                    g_cost: next_g_cost,
                });
                heap.push(HeapEntry {
                    f: next_g_cost + 1.1 * h_val,
                    g: next_g,
                    idx,
                });
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn power_roboport_path(
    data: &GameData,
    blocked: &HashSet<Tile>,
    poles: &[Entity],
    start: (f64, f64),
    goal: FBox,
    joins: &[(f64, f64)],
    pole: &str,
    bridge_pole: Option<&str>,
    bounds: (i64, i64, i64, i64),
    w: i64,
    h: i64,
    path: &[(i64, i64)],
    reverse: bool,
) -> Result<std::result::Result<Vec<Entity>, (i64, i64)>> {
    const CELL: i64 = 16;
    let link = ROBOPORT_LINK as f64;
    let rng = ROBOPORT_RANGE as f64;
    let mut coords: Vec<(i64, i64)> = path.to_vec();
    let mut sim_blocked = blocked.clone();
    for &(rx, ry) in &coords {
        for i in 0..w {
            for j in 0..h {
                sim_blocked.insert((rx + i, ry + j));
            }
        }
    }
    let mut sim_poles = poles.to_vec();
    let mut out = Vec::new();
    let order: Vec<usize> = if reverse {
        (0..coords.len()).rev().collect()
    } else {
        (0..coords.len()).collect()
    };

    for idx in order {
        let (rx, ry) = coords[idx];
        let rp_box = (rx as f64, ry as f64, (rx + w) as f64, (ry + h) as f64);
        let center = (rx as f64 + w as f64 / 2.0, ry as f64 + h as f64 / 2.0);
        let local: Vec<Entity> = sim_poles
            .iter()
            .filter(|p| {
                (p.center().0 - center.0)
                    .abs()
                    .max((p.center().1 - center.1).abs())
                    <= 176.0
            })
            .cloned()
            .collect();
        let mut chosen_pos = (rx, ry);
        let mut pw_opt = power_for_ex(
            data,
            rp_box,
            &sim_blocked,
            &local,
            pole,
            bridge_pole,
            Some(bounds),
            true,
        )?;
        if pw_opt.is_none() {
            let cell = (rx.div_euclid(CELL), ry.div_euclid(CELL));
            let prev_c = if idx == 0 {
                start
            } else {
                let (px, py) = coords[idx - 1];
                (px as f64 + w as f64 / 2.0, py as f64 + h as f64 / 2.0)
            };
            let next_c = coords.get(idx + 1).map(|&(nx, ny)| {
                (nx as f64 + w as f64 / 2.0, ny as f64 + h as f64 / 2.0)
            });
            // Temporarily release this hop's reserved footprint while testing alternate spots.
            for i in 0..w {
                for j in 0..h {
                    if !blocked.contains(&(rx + i, ry + j)) {
                        sim_blocked.remove(&(rx + i, ry + j));
                    }
                }
            }
            for (ax, ay) in roboport_cell_spots(cell.0, cell.1, CELL, w, h, &sim_blocked, bounds, 4) {
                if (ax, ay) == (rx, ry) {
                    continue;
                }
                let ac = (ax as f64 + w as f64 / 2.0, ay as f64 + h as f64 / 2.0);
                if !linked(ac, prev_c, link) {
                    continue;
                }
                let next_ok = match next_c {
                    Some(nc) => linked(ac, nc, link),
                    None => covers(ac, goal, rng) || joins.iter().any(|j| linked(ac, *j, link)),
                };
                if !next_ok {
                    continue;
                }
                let alt_box = (ax as f64, ay as f64, (ax + w) as f64, (ay + h) as f64);
                if let Some(pw) = power_for_ex(
                    data,
                    alt_box,
                    &sim_blocked,
                    &local,
                    pole,
                    bridge_pole,
                    Some(bounds),
                    false,
                )? {
                    chosen_pos = (ax, ay);
                    pw_opt = Some(pw);
                    break;
                }
            }
            coords[idx] = chosen_pos;
            for i in 0..w {
                for j in 0..h {
                    sim_blocked.insert((chosen_pos.0 + i, chosen_pos.1 + j));
                }
            }
        }
        let Some(pw) = pw_opt else {
            return Ok(Err((chosen_pos.0.div_euclid(CELL), chosen_pos.1.div_euclid(CELL))));
        };
        let rp = make(data, ROBOPORT, chosen_pos.0, chosen_pos.1, N)?.role("robonet");
        for e in &pw {
            sim_blocked.extend(e.tiles());
            if data.poles.contains_key(&e.name) {
                sim_poles.push(e.clone());
            }
        }
        out.push(rp);
        out.extend(pw);
    }
    Ok(Ok(out))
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
    roboport_chain_ex(data, blocked, poles, start, goal, pole, None, search, max_hops, joins, None)
}

/// 扩展版指令平台链规划：支持可选长距桥接电杆（如 big-electric-pole）与边界约束，
/// 先执行快速直线贪心推进，受熔岩/悬崖阻挡时自动回退至有界 A* 绕障规划并逐跳补电。
#[allow(clippy::too_many_arguments)]
pub fn roboport_chain_ex(
    data: &GameData,
    blocked: &HashSet<Tile>,
    poles: &[Entity],
    start: (f64, f64),
    goal: FBox,
    pole: &str,
    bridge_pole: Option<&str>,
    search: i64,
    max_hops: usize,
    joins: &[(f64, f64)],
    bounds: Option<(i64, i64, i64, i64)>,
) -> Result<Option<Vec<Entity>>> {
    let link = ROBOPORT_LINK as f64;
    let rng = ROBOPORT_RANGE as f64;
    if covers(start, goal, rng) || joins.iter().any(|j| linked(start, *j, link)) {
        return Ok(Some(vec![]));
    }
    let (w, h) = data.size_of(ROBOPORT)?;
    let mut gc = ((goal.0 + goal.2) / 2.0, (goal.1 + goal.3) / 2.0);
    if !joins.is_empty() {
        let near = *joins
            .iter()
            .min_by(|a, b| dist(**a, start).total_cmp(&dist(**b, start)))
            .unwrap();
        if dist(near, start) < dist(gc, start) {
            gc = near;
        }
    }

    // Fast path: straight-line greedy chain (zero overhead on open terrain).
    {
        let mut out: Vec<Entity> = Vec::new();
        let mut sim_blocked = blocked.clone();
        let mut sim_poles = poles.to_vec();
        let mut cur = start;
        let mut greedy_ok = false;
        for _ in 0..max_hops {
            if covers(cur, goal, rng) || joins.iter().any(|j| linked(cur, *j, link)) {
                greedy_ok = true;
                break;
            }
            let d = (gc.0 - cur.0).abs().max((gc.1 - cur.1).abs());
            let k = if d > 0.0 { 1f64.min((link - 4.0) / d) } else { 0.0 };
            let (tx, ty) = (cur.0 + (gc.0 - cur.0) * k, cur.1 + (gc.1 - cur.1) * k);
            let mut best: Option<(f64, Vec<Entity>)> = None;
            let local: Vec<Entity> = sim_poles
                .iter()
                .filter(|p| {
                    (p.center().0 - tx)
                        .abs()
                        .max((p.center().1 - ty).abs())
                        < (search + ROBOPORT_LINK + 64) as f64
                })
                .cloned()
                .collect();
            let bx = (tx - w as f64 / 2.0) as i64;
            let by = (ty - h as f64 / 2.0) as i64;
            let mut spots: Vec<(f64, i64, i64)> = Vec::new();
            for x in (bx - search)..=(bx + search) {
                for y in (by - search)..=(by + search) {
                    if let Some((x0, y0, x1, y1)) = bounds {
                        if x < x0 || x + w > x1 || y < y0 || y + h > y1 {
                            continue;
                        }
                    }
                    let c = (x as f64 + w as f64 / 2.0, y as f64 + h as f64 / 2.0);
                    if !linked(c, cur, link) {
                        continue;
                    }
                    if (0..w).any(|i| (0..h).any(|j| sim_blocked.contains(&(x + i, y + j)))) {
                        continue;
                    }
                    let score = (gc.0 - c.0).abs().max((gc.1 - c.1).abs()) + 0.01 * dist(c, (tx, ty));
                    spots.push((score, x, y));
                }
            }
            spots.sort_by(|a, b| a.0.total_cmp(&b.0));
            // Greedy fast-path probes at most 24 coarse 4x4 buckets without running pole A*;
            // if blocked by oil sea / lava / cliffs, immediately hand off to bounded A* below.
            const MAX_GREEDY_SPOTS: usize = 24;
            let mut seen_buckets: HashSet<(i64, i64)> = HashSet::new();
            let mut tried_spots = 0usize;
            for (score, x, y) in spots {
                if !seen_buckets.insert((x.div_euclid(4), y.div_euclid(4))) {
                    continue;
                }
                tried_spots += 1;
                if tried_spots > MAX_GREEDY_SPOTS {
                    break;
                }
                let rp_box = (x as f64, y as f64, (x + w) as f64, (y + h) as f64);
                let Some(pw) = power_for_ex(
                    data,
                    rp_box,
                    &sim_blocked,
                    &local,
                    pole,
                    bridge_pole,
                    bounds,
                    false,
                )?
                else {
                    continue;
                };
                let mut v = vec![make(data, ROBOPORT, x, y, N)?.role("robonet")];
                v.extend(pw);
                best = Some((score, v));
                break;
            }
            let Some((_, ents)) = best else { break };
            for e in &ents {
                sim_blocked.extend(e.tiles());
                if data.poles.contains_key(&e.name) {
                    sim_poles.push(e.clone());
                }
            }
            cur = ents[0].center();
            out.extend(ents);
        }
        if greedy_ok || covers(cur, goal, rng) || joins.iter().any(|j| linked(cur, *j, link)) {
            return Ok(Some(out));
        }
    }

    // Fallback: bounded A* roboport router around lava lakes and cliff walls,
    // with per-hop power verification and retry on power-isolated cells.
    let eff_bounds = bounds.unwrap_or_else(|| {
        let mut x0 = start.0.min(goal.0).floor() as i64;
        let mut y0 = start.1.min(goal.1).floor() as i64;
        let mut x1 = start.0.max(goal.2).ceil() as i64;
        let mut y1 = start.1.max(goal.3).ceil() as i64;
        for j in joins {
            x0 = x0.min(j.0.floor() as i64);
            y0 = y0.min(j.1.floor() as i64);
            x1 = x1.max(j.0.ceil() as i64);
            y1 = y1.max(j.1.ceil() as i64);
        }
        for &(tx, ty) in blocked {
            x0 = x0.min(tx);
            y0 = y0.min(ty);
            x1 = x1.max(tx + 1);
            y1 = y1.max(ty + 1);
        }
        (x0 - 128, y0 - 128, x1 + 128, y1 + 128)
    });

    let mut power_failed: HashSet<(i64, i64)> = HashSet::new();
    let mut cell_cache: HashMap<(i64, i64), Option<(i64, i64)>> = HashMap::new();
    for _ in 0..8 {
        let Some(path) = astar_roboport_path(
            blocked,
            &power_failed,
            &mut cell_cache,
            start,
            goal,
            joins,
            w,
            h,
            max_hops,
            eff_bounds,
        ) else {
            return Ok(None);
        };
        if path.is_empty() {
            return Ok(Some(vec![]));
        }
        match power_roboport_path(
            data,
            blocked,
            poles,
            start,
            goal,
            joins,
            pole,
            bridge_pole,
            eff_bounds,
            w,
            h,
            &path,
            false,
        )? {
            Ok(ents) => return Ok(Some(ents)),
            Err(failed_cell) => {
                let tail_has_power = path.last().is_some_and(|&(lx, ly)| {
                    let lc = (lx as f64 + w as f64 / 2.0, ly as f64 + h as f64 / 2.0);
                    poles.iter().any(|p| dist(p.center(), lc) <= 160.0)
                });
                if tail_has_power {
                    if let Ok(ents) = power_roboport_path(
                        data,
                        blocked,
                        poles,
                        start,
                        goal,
                        joins,
                        pole,
                        bridge_pole,
                        eff_bounds,
                        w,
                        h,
                        &path,
                        true,
                    )? {
                        return Ok(Some(ents));
                    }
                }
                if !power_failed.insert(failed_cell) {
                    return Ok(None);
                }
            }
        }
    }
    Ok(None)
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
    // Aquilo multi-stage deliveries exceed the 80-slot cargo landing pad (Stage 16
    // holmium+supply = 85 slots; full pad overflow spills to the ground). One
    // cargo bay orthogonally attached behind the pad adds 20 slots (100 total).
    if aquilo_heat {
        let (bx, by) = match side {
            N => (pad_pos.0 + 2, pad_pos.1 - 4),
            S => (pad_pos.0 + 2, pad_pos.1 + 8),
            E => (pad_pos.0 + 8, pad_pos.1 + 2),
            W => (pad_pos.0 - 4, pad_pos.1 + 2),
            _ => return Err(Error::Value(format!("无效着陆台方向 {}", side))),
        };
        lay.place(data, "cargo-bay", bx, by, N, "landing-cargo-bay")?;
    }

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
        let bays: Vec<_> = aq.entities.iter().filter(|e| e.name == "cargo-bay").collect();
        assert_eq!(bays.len(), 1, "Aquilo landing feeder must add one cargo bay");
        let pad_tiles: HashSet<Tile> = aq.entities.iter().find(|e| e.name == LANDING_PAD)
            .unwrap().tiles().collect();
        assert!(
            bays[0].tiles().any(|(x, y)| pad_tiles.contains(&(x + 1, y))
                || pad_tiles.contains(&(x - 1, y))
                || pad_tiles.contains(&(x, y + 1))
                || pad_tiles.contains(&(x, y - 1))),
            "cargo bay must touch the landing pad orthogonally"
        );
        let mut seen = HashSet::new();
        for e in &aq.entities {
            for t in e.tiles() {
                assert!(seen.insert(t), "duplicate tile {t:?} on {}", e.name);
            }
        }
    }

    #[test]
    fn astar_roboport_chain_routes_960_tiles_around_lava_lakes_and_cliffs_with_big_poles() {
        let data = crate::rules::gamedata::bundled_space_age();
        let start = (637.0, 456.0);
        let join = (-178.0, -58.0);
        let goal = (join.0 - 2.0, join.1 - 2.0, join.0 + 2.0, join.1 + 2.0);
        let bounds = (-306, -186, 765, 584);

        // Build multiple 40-80 tile wide lava lakes and cliff walls straddling the direct
        // line from (637, 456) to (-178, -58) so straight-line greedy fails.
        let mut blocked: HashSet<Tile> = HashSet::new();
        let barriers: &[(i64, i64, i64, i64)] = &[
            // Wide lava lake 1 blocking the direct diagonal near (430, 320)
            (390, 260, 470, 390),
            // Wide lava lake 2 blocking the middle around (180, 160)
            (130, 90, 230, 230),
            // Cliff belt + lava channel blocking near (-40, 20)
            (-90, -40, 10, 95),
            // Smaller 26-tile lava strip right near the start path (bridgeable by big-electric-pole)
            (535, 340, 561, 490),
        ];
        for &(x0, y0, x1, y1) in barriers {
            for x in x0..x1 {
                for y in y0..y1 {
                    blocked.insert((x, y));
                }
            }
        }
        // Live powered pole anchored beside the start roboport (637, 456)
        let start_pole = make(&data, "medium-electric-pole", 640, 456, N).unwrap();
        blocked.extend(start_pole.tiles());
        let poles = vec![start_pole.clone()];

        // First verify pure straight-line greedy (simulated via small search without A* by checking
        // the direct line hits blocked terrain).
        let direct_blocked = (0..=20).any(|k| {
            let t = k as f64 / 20.0;
            let x = (start.0 + (join.0 - start.0) * t).round() as i64;
            let y = (start.1 + (join.1 - start.1) * t).round() as i64;
            blocked.contains(&(x, y))
        });
        assert!(direct_blocked, "test barriers must intersect direct start->join line");

        let chain = roboport_chain_ex(
            &data,
            &blocked,
            &poles,
            start,
            goal,
            "medium-electric-pole",
            Some("big-electric-pole"),
            24,
            96,
            &[join],
            Some(bounds),
        )
        .unwrap()
        .expect("A* roboport_chain_ex must find a powered path around lava lakes & cliffs");
        assert!(!chain.is_empty());

        // 1. Every entity stays within bounds, avoids blocked tiles, and has zero self-overlaps.
        let mut occupied: HashSet<Tile> = HashSet::new();
        let mut rps: Vec<(f64, f64)> = vec![start];
        for e in &chain {
            assert!(
                entity_in_bounds(e, Some(bounds)),
                "{} at ({},{}) outside scan bounds",
                e.name,
                e.x,
                e.y
            );
            for t in e.tiles() {
                assert!(!blocked.contains(&t), "{} collides with obstacle at {:?}", e.name, t);
                assert!(occupied.insert(t), "{} overlaps another chain entity at {:?}", e.name, t);
            }
            if e.name == ROBOPORT {
                rps.push(e.center());
            }
        }
        assert!(
            chain.iter().any(|e| e.name == "big-electric-pole"),
            "long cross-obstacle bridge should utilize unlocked big-electric-pole"
        );

        // 2. All roboports form a single connected logistic graph from start to join (Chebyshev <= 50).
        rps.push(join);
        let mut seen = vec![false; rps.len()];
        let mut q = VecDeque::from([0usize]);
        seen[0] = true;
        while let Some(u) = q.pop_front() {
            for v in 0..rps.len() {
                if !seen[v] && linked(rps[u], rps[v], ROBOPORT_LINK as f64) {
                    seen[v] = true;
                    q.push_back(v);
                }
            }
        }
        assert!(
            seen.iter().all(|&s| s),
            "every placed roboport and the destination join must form one linked logistic network"
        );

        // 3. check_power reports 0 unpowered entities and a single connected power component with start_pole.
        let lay = Layout {
            name: "astar_test".into(),
            entities: chain,
            ..Default::default()
        };
        let rep = check_power(&lay, &data, &poles);
        assert!(
            rep.unpowered.is_empty(),
            "all roboports must be powered, unpowered: {:?}",
            rep.unpowered
        );
        assert_eq!(
            rep.components, 1,
            "all poles must form 1 connected electric component with start_pole"
        );
    }

    #[test]
    fn astar_power_for_detours_around_wide_lava_moat() {
        let data = crate::rules::gamedata::bundled_space_age();
        let port = (50.0, 0.0, 54.0, 4.0);
        let anchor = make(&data, "medium-electric-pole", 4, 1, N).unwrap();
        // 38-tile-wide lava lake (too wide even for a single 32-tile big-electric-pole jump!)
        // spanning y in [-22, 22), forcing A* pole routing around the north/south edge.
        let mut blocked: HashSet<Tile> = HashSet::new();
        for x in 10..48 {
            for y in -22..22 {
                blocked.insert((x, y));
            }
        }
        let chain = power_for_ex(
            &data,
            port,
            &blocked,
            std::slice::from_ref(&anchor),
            "medium-electric-pole",
            Some("big-electric-pole"),
            Some((-40, -60, 90, 60)),
            true,
        )
        .unwrap()
        .expect("A* power_for_ex must route around a 38-tile lava moat");
        assert!(!chain.is_empty());
        assert!(chain.iter().any(|p| supplies(p, port, &data)));
        let mut seen: HashSet<Tile> = HashSet::new();
        for p in &chain {
            for t in p.tiles() {
                assert!(!blocked.contains(&t), "pole overlaps lava at {t:?}");
                assert!(seen.insert(t), "poles overlap each other at {t:?}");
            }
        }
        let mut ents = chain;
        ents.push(make(&data, ROBOPORT, 50, 0, N).unwrap());
        let lay = Layout {
            name: "moat_power_test".into(),
            entities: ents,
            ..Default::default()
        };
        let rep = check_power(&lay, &data, std::slice::from_ref(&anchor));
        assert!(rep.unpowered.is_empty(), "roboport must be powered");
        assert_eq!(rep.components, 1, "must connect to anchor in 1 electric component");
    }

    #[test]
    fn fulgora_oil_ocean_barrier_exits_greedy_immediately_without_astar_explosion() {
        let data = crate::rules::gamedata::bundled_space_age();
        let start = (0.0, 0.0);
        let join = (100.0, 0.0);
        let goal = (join.0 - 2.0, join.1 - 2.0, join.0 + 2.0, join.1 + 2.0);
        let bounds = (-64, -120, 164, 120);
        let anchor = make(&data, "medium-electric-pole", -3, 0, N).unwrap();
        let poles = vec![anchor.clone()];

        // 1) Completely severed oil sea (36 tiles wide, > 32-tile big-electric-pole wire reach)
        //    spanning the entire scan box height while leaving hundreds of linked dry spots at x in [44..52).
        let mut severed: HashSet<Tile> = HashSet::new();
        severed.extend(anchor.tiles());
        for x in 8..44 {
            for y in -120..120 {
                severed.insert((x, y));
            }
        }
        let t0 = std::time::Instant::now();
        let none_chain = roboport_chain_ex(
            &data,
            &severed,
            &poles,
            start,
            goal,
            "medium-electric-pole",
            Some("big-electric-pole"),
            24,
            96,
            &[join],
            Some(bounds),
        )
        .unwrap();
        let severed_ms = t0.elapsed().as_millis();
        assert!(none_chain.is_none(), "severed 36-tile oil sea must return None");
        assert!(
            severed_ms < 2000,
            "greedy cap must prevent thousands of pole-A* calls on oil sea (took {severed_ms}ms)"
        );

        // 2) Same 36-tile oil sea with a dry land bridge at y in [64..88): greedy exits
        //    immediately and bounded A* routes cleanly across the north causeway.
        let mut bridged = severed;
        for x in 8..44 {
            for y in 64..88 {
                bridged.remove(&(x, y));
            }
        }
        let t1 = std::time::Instant::now();
        let chain = roboport_chain_ex(
            &data,
            &bridged,
            &poles,
            start,
            goal,
            "medium-electric-pole",
            Some("big-electric-pole"),
            24,
            96,
            &[join],
            Some(bounds),
        )
        .unwrap()
        .expect("bounded A* must detour across the north land bridge after greedy exits");
        let bridged_ms = t1.elapsed().as_millis();
        assert!(
            bridged_ms < 2000,
            "greedy exit + A* detour must complete quickly (took {bridged_ms}ms)"
        );
        let mut occupied: HashSet<Tile> = HashSet::new();
        for e in &chain {
            for t in e.tiles() {
                assert!(!bridged.contains(&t), "{} collides with oil sea at {t:?}", e.name);
                assert!(occupied.insert(t), "{} self-overlaps at {t:?}", e.name);
            }
        }
        let lay = Layout {
            name: "fulgora_oil_bridge".into(),
            entities: chain,
            ..Default::default()
        };
        let rep = check_power(&lay, &data, &poles);
        assert!(rep.unpowered.is_empty(), "all roboports must be powered");
        assert_eq!(rep.components, 1, "all poles must connect to anchor");
    }
}
