//! L6 凸形蜂窝无人机网与补给站指令平台串联物流服务。

use super::base::{spatial_keepout_boxes, LogisticsContext};
use crate::core::utils::{lua_list, py_round, Error, Json, Result, Tile};
use crate::geometry::routers::robonet_geom::{
    build_landing_robot_feeder, build_robonet_grid, build_swarm_feeder, RobonetSubZone, LANDING_PAD,
};
use crate::geometry::templates::base::{make, Layout, E, N, S, W};
use crate::geometry::templates::platform::ROBOPORT;
use crate::geometry::templates::sa_machines::add_heat_pipes;
use crate::geometry::terrain_math::is_liquid_char;
use crate::rules::gamedata::GameData;
use crate::rules::surface_ctx::{canonical_planet, planet_profile};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

pub use crate::geometry::routers::robonet_geom::{covers, linked, roboport_chain};

fn add_clipped_boxes(blocked: &mut HashSet<Tile>, boxes: &[(f64, f64, f64, f64)], x0: i64, y0: i64, x1: i64, y1: i64) {
    for &(bx0, by0, bx1, by1) in boxes {
        let (cx0, cy0) = (x0.max(bx0.floor() as i64), y0.max(by0.floor() as i64));
        let (cx1, cy1) = (x1.min(bx1.ceil() as i64), y1.min(by1.ceil() as i64));
        if cx0 < cx1 && cy0 < cy1 {
            for y in cy0..cy1 {
                for x in cx0..cx1 {
                    blocked.insert((x, y));
                }
            }
        }
    }
}

/// plan_robonet_grid 的结果：JSON 摘要 + 主布局 + 可选补机模块布局。
pub struct RobonetPlan {
    pub summary: Json,
    pub layout: Layout,
    pub feeder_layout: Option<Layout>,
}

pub struct RoboLogistics {
    pub c: LogisticsContext,
}

pub struct GridOpts {
    pub spacing: i64,
    pub charging_cluster: i64,
    pub storage_chests: i64,
    pub include_feeder: bool,
    pub logistic_target: i64,
    pub construction_target: i64,
    pub exclude_districts: Vec<String>,
}

impl Default for GridOpts {
    fn default() -> Self {
        GridOpts { spacing: 48, charging_cluster: 2, storage_chests: 6, include_feeder: false, logistic_target: 200, construction_target: 100, exclude_districts: vec![] }
    }
}

fn add_layout_counts(bom: &mut BTreeMap<String, i64>, layout: &Layout) {
    for (name, cnt) in layout.count() {
        *bom.entry(name).or_insert(0) += cnt;
    }
}

impl RoboLogistics {
    pub fn new(c: LogisticsContext) -> Self {
        RoboLogistics { c }
    }

    pub fn plan_robonet_grid(&self, mut x0: i64, mut y0: i64, mut x1: i64, mut y1: i64, o: &GridOpts) -> Result<RobonetPlan> {
        if x1 <= x0 || y1 <= y0 {
            return Err(Error::Command(format!("无效矩形范围：({},{})..({},{})", x0, y0, x1, y1)));
        }
        let surf = self.c.surface();
        let planet = canonical_planet(&surf);
        let outer_planet = matches!(planet.as_str(), "vulcanus" | "fulgora" | "gleba" | "aquilo");
        let fulgora_vault_bootstrap = planet == "fulgora"
            && o.include_feeder
            && o.logistic_target == 0
            && o.construction_target > 0
            && x0 + x1 == 0
            && y0 + y1 == 0
            && !self.c.tech().researched("recycling");
        // When an outer-planet expedition passes an origin-centered landing box (e.g. [-24,-24,24,24])
        // after creating a district on a remote plateau/island (such as Fulgora), anchor the landing
        // robonet + cargo-landing-pad to the active district's bus origin so power_link stays on the
        // same island without crossing oil/lava/ammonia oceans. For Fulgora's pre-recycling vault
        // bootstrap (logistic_target == 0), anchor to the nearest fulgoran-ruin-vault island instead.
        let mut vault_keepout: Option<Tile> = None;
        if fulgora_vault_bootstrap {
            let center = self
                .c
                .bus_state(None)
                .map_or((0.0, 0.0), |bus| (bus.x0 as f64, bus.b as f64));
            let vault_pos = self
                .c
                .bridge()
                .call(
                    "satisfy_research_trigger",
                    json!({
                        "surface": surf,
                        "tech": "recycling",
                        "center": [center.0, center.1],
                        "radius": 512,
                        "dry_run": true
                    }),
                )
                .ok()
                .and_then(|res| {
                    let pos = res.get("target")?.get("position")?;
                    Some((pos.get("x")?.as_f64()?.round() as i64, pos.get("y")?.as_f64()?.round() as i64))
                });
            if let Some((vx, vy)) = vault_pos {
                vault_keepout = Some((vx, vy));
                let hw = ((x1 - x0) / 2).max(32);
                let hh = ((y1 - y0) / 2).max(32);
                x0 = vx - hw;
                x1 = vx + hw;
                y0 = vy - hh;
                y1 = vy + hh;
            } else if let Some(bus) = self.c.bus_state(None) {
                x0 += bus.x0;
                x1 += bus.x0;
                y0 += bus.b;
                y1 += bus.b;
            }
        } else if outer_planet && o.include_feeder && x0 + x1 == 0 && y0 + y1 == 0 {
            if let Some(bus) = self.c.bus_state(None) {
                if !(x0 <= bus.x0 && bus.x0 < x1 && y0 <= bus.b && bus.b < y1) {
                    x0 += bus.x0;
                    x1 += bus.x0;
                    y0 += bus.b;
                    y1 += bus.b;
                }
            }
        }
        let prof = planet_profile(&surf);
        let data = self.c.data();
        let margin = 2.max(self.c.s_margin());
        let pad = margin + if o.include_feeder { 16 } else { 0 };
        let (sx0, sy0, sx1, sy1) = (x0 - pad, y0 - pad, x1 + pad, y1 + pad);
        let grid = self.c.scan_grid(sx0, sy0, sx1, sy1)?;
        let mut blocked: HashSet<Tile> = grid.blocked_tiles(margin, None).into_iter().collect();
        let mut liquids: HashSet<Tile> = HashSet::new();
        for j in 0..grid.h as i64 {
            let wy = grid.y0 + j;
            for i in 0..grid.w as i64 {
                let t = (grid.x0 + i, wy);
                let ch = grid.at(t) as char;
                if is_liquid_char(ch) || ch == '~' {
                    blocked.insert(t);
                    if x0 <= t.0 && t.0 < x1 && y0 <= wy && wy < y1 {
                        liquids.insert(t);
                    }
                }
            }
        }
        let (_, no_ai) = self.c.zones()?;
        if !no_ai.is_empty() {
            add_clipped_boxes(&mut blocked, &no_ai, sx0, sy0, sx1, sy1);
        }
        let keep: Vec<(f64, f64, f64, f64)> = spatial_keepout_boxes(self.c.store.as_ref(), &surf, &o.exclude_districts).iter().map(|b| (b.0 as f64, b.1 as f64, b.2 as f64, b.3 as f64)).collect();
        if !keep.is_empty() {
            add_clipped_boxes(&mut blocked, &keep, sx0, sy0, sx1, sy1);
        }
        // Keep the fulgoran-ruin-vault footprint untouched so instant placement
        // cannot destroy the neutral vault before construction robots mine it.
        if let Some((vx, vy)) = vault_keepout {
            for dy in -8..=8 {
                for dx in -8..=8 {
                    blocked.insert((vx + dx, vy + dy));
                }
            }
        }
        let mut pole = self.c.tech().best("pole", &data, None);
        if !data.poles.contains_key(&pole) {
            pole = "medium-electric-pole".into();
        }
        let mut res = build_robonet_grid((x0 as f64, y0 as f64, x1 as f64, y1 as f64), &blocked, &[], &data, &surf, &liquids, &pole, o.spacing, o.charging_cluster, o.storage_chests, 0.15, 16, Some(prof.requires_heat))?;
        let mut warnings = res.warnings.clone();
        let mut effective_ok = res.ok;
        let mut layout = res.layout.clone();
        let mut bom: BTreeMap<String, i64> = res.bom.clone();
        let mut feeder: Option<Layout> = None;
        let mut feeder_kind: Option<&'static str> = None;
        let mut landing_pad_pos: Option<[i64; 2]> = None;
        let mut selected_sub_zone: Option<i64> = None;

        let mut relocated_landing_pad = false;
        if o.include_feeder {
            let inserter = self.c.tech().best("inserter", &data, None);
            let has_requester = self.c.tech().recipe_enabled("requester-chest");
            let has_pad_tech = self.c.tech().recipe_enabled(LANDING_PAD);
            let mut has_pad = if has_pad_tech && (outer_planet || !has_requester) {
                self.c
                    .bridge()
                    .call("landing_pads", json!({"surface": surf}))
                    .ok()
                    .map(|r| !lua_list(r.get("pads").unwrap_or(&Value::Null)).is_empty())
                    .unwrap_or(false)
            } else {
                true
            };
            if has_pad
                && planet == "fulgora"
                && o.logistic_target > 0
                && self.c.tech().researched("recycling")
            {
                let mut remote_pad: Option<(f64, f64, bool)> = None;
                let mut cleared_req = false;
                for attempt in 0..30 {
                    let pads_res = self.c.bridge().call("landing_pads", json!({"surface": surf})).ok();
                    let found = pads_res.as_ref().and_then(|r| {
                        lua_list(r.get("pads").unwrap_or(&Value::Null))
                            .iter()
                            .find_map(|p| {
                                if p.get("ai") != Some(&json!(true)) {
                                    return None;
                                }
                                let px = p.get("x")?.as_f64()?;
                                let py = p.get("y")?.as_f64()?;
                                let outside = px < (x0 - 32) as f64
                                    || px > (x1 + 32) as f64
                                    || py < (y0 - 32) as f64
                                    || py > (y1 + 32) as f64;
                                if !outside {
                                    return None;
                                }
                                let empty = p
                                    .get("items")
                                    .and_then(Value::as_object)
                                    .is_none_or(|m| m.is_empty());
                                Some((px, py, empty))
                            })
                    });
                    if let Some((px, py, _)) = found {
                        if !cleared_req {
                            let _ = self.c.bridge().call(
                                "landing_request",
                                json!({"surface": surf, "pads": [[px, py]], "planet": surf, "items": {}}),
                            );
                            cleared_req = true;
                        }
                    }
                    remote_pad = found;
                    match found {
                        Some((_, _, true)) | None => break,
                        Some((_, _, false)) if attempt < 29 => {
                            std::thread::sleep(std::time::Duration::from_millis(500));
                        }
                        _ => break,
                    }
                }
                if let Some((px, py, true)) = remote_pad {
                    let mode = self.c.perception.build_policy().0.as_str();
                    if let Ok(decon) = self.c.bridge().call(
                        "deconstruct_ai",
                        json!({
                            "surface": surf,
                            "area": [[px - 2.0, py - 2.0], [px + 2.0, py + 2.0]],
                            "mode": mode
                        }),
                    ) {
                        if decon.get("removed").and_then(Value::as_i64).unwrap_or(0) > 0 {
                            has_pad = false;
                            relocated_landing_pad = true;
                        }
                    }
                }
            }
            let needs_landing_pad = has_pad_tech && !has_pad && (outer_planet || !has_requester);
            let (full_bus_keep, lane_bus_keep) = self.c.active_bus_keepout_boxes();
            let mut tiers: Vec<HashSet<Tile>> = Vec::new();
            if !full_bus_keep.is_empty() {
                let mut b_full = blocked.clone();
                let fboxes: Vec<(f64, f64, f64, f64)> = full_bus_keep
                    .iter()
                    .map(|b| (b.0 as f64, b.1 as f64, b.2 as f64, b.3 as f64))
                    .collect();
                add_clipped_boxes(&mut b_full, &fboxes, sx0, sy0, sx1, sy1);
                tiers.push(b_full);
            }
            if !lane_bus_keep.is_empty() {
                let mut b_lanes = blocked.clone();
                let lboxes: Vec<(f64, f64, f64, f64)> = lane_bus_keep
                    .iter()
                    .map(|b| (b.0 as f64, b.1 as f64, b.2 as f64, b.3 as f64))
                    .collect();
                add_clipped_boxes(&mut b_lanes, &lboxes, sx0, sy0, sx1, sy1);
                tiers.push(b_lanes);
            }
            tiers.push(blocked.clone());

            let anchor = ((x0 + x1) / 2, (y0 + y1) / 2);
            let mut matched = false;
            for (tier_idx, tier_blocked) in tiers.iter().enumerate() {
                let is_last = tier_idx + 1 == tiers.len();
                let tier_res = if is_last {
                    res.clone()
                } else {
                    build_robonet_grid(
                        (x0 as f64, y0 as f64, x1 as f64, y1 as f64),
                        tier_blocked,
                        &[],
                        &data,
                        &surf,
                        &liquids,
                        &pole,
                        o.spacing,
                        o.charging_cluster,
                        o.storage_chests,
                        0.15,
                        16,
                        Some(prof.requires_heat),
                    )?
                };
                if let Some((used_subzone, zid, t_lay, t_feeder, t_kind, t_pad)) =
                    plan_feeder_for_tier(
                        &tier_res,
                        tier_blocked,
                        &data,
                        o,
                        &pole,
                        &inserter,
                        prof.requires_heat,
                        needs_landing_pad,
                        has_requester,
                        anchor,
                    )?
                {
                    let non_convex_fallback = !tier_res.ok;
                    res = tier_res;
                    warnings = res.warnings.clone();
                    effective_ok = true;
                    bom = t_lay.count();
                    if let Some(ref f_lay) = t_feeder {
                        add_layout_counts(&mut bom, f_lay);
                    }
                    layout = t_lay;
                    feeder = t_feeder;
                    feeder_kind = t_kind;
                    landing_pad_pos = t_pad;
                    selected_sub_zone = if used_subzone { zid } else { None };
                    if non_convex_fallback {
                        if let Some(id) = zid {
                            warnings.push(format!(
                                "目标区域含局部液体非凸，已自动在干地凸子区 #{id} 落地指令平台与补机模块"
                            ));
                        }
                    }
                    matched = true;
                    break;
                }
            }
            if !matched && effective_ok && feeder.is_none() {
                if needs_landing_pad {
                    warnings.push("指令平台周边空间被障碍物/液体或已有设施占用，无法附建货运着陆台与机器人补机".into());
                } else if has_requester {
                    warnings.push("指令平台下方空间被玩家安全边距/[NO_AI]/障碍物或已有蜂窝设施占用，跳过自动机器人补机".into());
                } else {
                    warnings.push("物流系统（logistic-system）尚未解锁且本星已有货运着陆台，跳过请求箱自动补机".into());
                }
            }
        }

        if fulgora_vault_bootstrap && effective_ok {
            let added = attach_fulgora_outpost_power(&mut layout, feeder.as_ref(), &blocked, &data, &pole);
            for (name, cnt) in added {
                *bom.entry(name).or_insert(0) += cnt;
            }
        }

        let rp: Vec<(i64, i64)> = layout.entities.iter().filter(|e| e.name == ROBOPORT).map(|e| (e.x, e.y)).collect();
        let mut summary = json!({
            "ok": effective_ok, "convex": res.convex, "surface": surf,
            "roboports": rp.iter().map(|p| json!([p.0, p.1])).collect::<Vec<_>>(),
            "liquid_fraction": py_round(res.liquid_fraction, 4), "max_internal_gap": res.max_internal_gap,
            "disconnected_islands": res.disconnected_islands,
            "sub_zones": res.sub_zones.iter().map(|z| json!({"zone_id": z.zone_id, "bbox": [z.bbox.0, z.bbox.1, z.bbox.2, z.bbox.3], "roboports": z.roboports, "entities": z.layout.entities.len()})).collect::<Vec<_>>(),
            "warnings": warnings, "recommendation": res.recommendation, "bom": bom,
        });
        if relocated_landing_pad {
            summary["relocated_landing_pad"] = json!(true);
        }
        if let Some(zid) = selected_sub_zone {
            summary["selected_sub_zone"] = json!(zid);
        }
        if let Some(kind) = feeder_kind {
            summary["feeder_kind"] = json!(kind);
        }
        if let Some(pos) = landing_pad_pos {
            summary["landing_pad"] = json!(pos);
        }
        Ok(RobonetPlan { summary, layout, feeder_layout: feeder })
    }
}

#[allow(clippy::too_many_arguments)]
fn attach_fulgora_outpost_power(
    layout: &mut Layout,
    feeder: Option<&Layout>,
    blocked: &HashSet<Tile>,
    data: &GameData,
    pole: &str,
) -> BTreeMap<String, i64> {
    let mut added = BTreeMap::new();
    let Some(pole_info) = data.poles.get(pole) else {
        return added;
    };
    let mut occ: HashSet<Tile> = layout.occupancy().keys().copied().collect();
    if let Some(f) = feeder {
        occ.extend(f.occupancy().keys().copied());
    }
    let existing_poles: Vec<(i64, i64)> = layout
        .entities
        .iter()
        .chain(feeder.into_iter().flat_map(|f| f.entities.iter()))
        .filter(|e| data.poles.contains_key(&e.name))
        .map(|e| (e.x, e.y))
        .collect();
    if existing_poles.is_empty() {
        return added;
    }
    let max_wire = (pole_info.wire_distance - 0.5).max(3.0);
    let max_r = (max_wire.floor() as i64).clamp(3, 12);
    let mut candidates: Vec<(i64, i64, i64)> = Vec::new();
    for &(px, py) in &existing_poles {
        for dy in -max_r..=max_r {
            for dx in -max_r..=max_r {
                let d2 = dx * dx + dy * dy;
                if d2 == 0 || (d2 as f64) > max_wire * max_wire {
                    continue;
                }
                candidates.push((d2, px + dx, py + dy));
            }
        }
    }
    candidates.sort_unstable();
    candidates.dedup_by(|a, b| a.1 == b.1 && a.2 == b.2);

    let tile_free = |t: Tile, extra: &HashSet<Tile>| !blocked.contains(&t) && !occ.contains(&t) && !extra.contains(&t);

    for &(_, kx, ky) in &candidates {
        let Ok(p_ent) = make(data, pole, kx, ky, N) else {
            continue;
        };
        let mut local_occ = HashSet::new();
        if p_ent.tiles().any(|t| !tile_free(t, &local_occ)) {
            continue;
        }
        local_occ.extend(p_ent.tiles());
        let rod_offsets = [(0, -1), (0, 1), (-1, 0), (1, 0)];
        let rod_ent = rod_offsets.iter().find_map(|&(rx, ry)| {
            let ent = make(data, "lightning-rod", kx + rx, ky + ry, N).ok()?;
            let ok = ent.tiles().all(|t| tile_free(t, &local_occ));
            ok.then_some(ent)
        });
        let Some(rod) = rod_ent else {
            continue;
        };
        local_occ.extend(rod.tiles());
        let acc_offsets = [(-2, -2), (1, -2), (-2, 1), (1, 1)];
        let mut accs = Vec::new();
        for &(ax, ay) in &acc_offsets {
            if let Ok(acc) = make(data, "accumulator", kx + ax, ky + ay, N) {
                if acc.tiles().all(|t| tile_free(t, &local_occ)) {
                    local_occ.extend(acc.tiles());
                    accs.push(acc);
                }
            }
        }
        if accs.len() >= 2 {
            *added.entry(p_ent.name.clone()).or_insert(0) += 1;
            *added.entry(rod.name.clone()).or_insert(0) += 1;
            *added.entry("accumulator".into()).or_insert(0) += accs.len() as i64;
            layout.entities.push(p_ent.role("robonet-power"));
            layout.entities.push(rod.role("robonet-power"));
            for acc in accs {
                layout.entities.push(acc.role("robonet-power"));
            }
            return added;
        }
    }
    added
}

#[allow(clippy::too_many_arguments)]
fn try_attach_feeder(
    layout: &Layout,
    blocked: &HashSet<Tile>,
    data: &GameData,
    o: &GridOpts,
    pole: &str,
    inserter: &str,
    requires_heat: bool,
    needs_landing_pad: bool,
    has_requester: bool,
) -> Result<(Option<Layout>, Option<&'static str>, Option<[i64; 2]>)> {
    let rp: Vec<(i64, i64)> = layout
        .entities
        .iter()
        .filter(|e| e.name == ROBOPORT)
        .map(|e| (e.x, e.y))
        .collect();
    if rp.is_empty() {
        return Ok((None, None, None));
    }
    let occ: HashSet<Tile> = layout.occupancy().keys().copied().collect();
    let existing_heat: HashSet<Tile> = layout
        .entities
        .iter()
        .filter(|e| e.name == "heat-pipe")
        .flat_map(|e| e.tiles())
        .collect();
    if needs_landing_pad {
        for &(rx, ry) in &rp {
            for side in [N, E, W, S] {
                let Ok(mut cand) = build_landing_robot_feeder(
                    (rx, ry),
                    data,
                    o.logistic_target,
                    o.construction_target,
                    "long-handed-inserter",
                    pole,
                    side,
                    requires_heat,
                ) else {
                    continue;
                };
                cand.entities.retain(|e| {
                    !(e.name == "heat-pipe" && existing_heat.contains(&(e.x, e.y)))
                });
                let ft: HashSet<Tile> = cand.occupancy().keys().copied().collect();
                if ft.is_disjoint(blocked) && ft.is_disjoint(&occ) {
                    let pos = cand
                        .entities
                        .iter()
                        .find(|e| e.name == LANDING_PAD)
                        .map(|e| [e.x, e.y]);
                    return Ok((Some(cand), Some("landing_pad"), pos));
                }
            }
        }
        return Ok((None, None, None));
    }
    if has_requester {
        for &(rx, ry) in &rp {
            let Ok(cand) = build_swarm_feeder(
                (rx, ry),
                data,
                o.logistic_target,
                o.construction_target,
                None,
                None,
                inserter,
                pole,
                false,
                requires_heat,
            ) else {
                continue;
            };
            let ft: HashSet<Tile> = cand.occupancy().keys().copied().collect();
            if ft.is_disjoint(blocked) && ft.is_disjoint(&occ) {
                return Ok((Some(cand), Some("swarm_feeder"), None));
            }
        }
    }
    Ok((None, None, None))
}

fn build_compact_roboport_anchor(
    rx: i64,
    ry: i64,
    blocked: &HashSet<Tile>,
    data: &GameData,
    pole: &str,
    storage_chests: i64,
    requires_heat: bool,
) -> Option<Layout> {
    let rp = make(data, ROBOPORT, rx, ry, N).ok()?.role("robonet");
    if rp.tiles().any(|t| blocked.contains(&t)) {
        return None;
    }
    let mut lay = Layout {
        name: "robonet_subzone_anchor".into(),
        ..Default::default()
    };
    let mut occ: HashSet<Tile> = rp.tiles().collect();
    lay.entities.push(rp);

    let mut pole_placed = false;
    for (px, py) in [
        (rx + 4, ry + 1),
        (rx - 1, ry + 1),
        (rx + 1, ry - 1),
        (rx + 1, ry + 4),
    ] {
        let Ok(p) = make(data, pole, px, py, N) else {
            continue;
        };
        if p.tiles().all(|t| !blocked.contains(&t) && !occ.contains(&t)) {
            occ.extend(p.tiles());
            lay.entities.push(p.role("power"));
            pole_placed = true;
            break;
        }
    }
    if !pole_placed {
        return None;
    }
    let mut placed_chests = 0;
    for (cx, cy) in [
        (rx - 1, ry),
        (rx - 1, ry + 2),
        (rx + 4, ry),
        (rx + 4, ry + 2),
        (rx, ry + 4),
        (rx + 2, ry + 4),
    ] {
        if placed_chests >= storage_chests {
            break;
        }
        let Ok(ch) = make(data, "storage-chest", cx, cy, N) else {
            continue;
        };
        if ch.tiles().all(|t| !blocked.contains(&t) && !occ.contains(&t)) {
            occ.extend(ch.tiles());
            lay.entities.push(ch.role("storage"));
            placed_chests += 1;
        }
    }
    if requires_heat {
        lay = add_heat_pipes(&lay, data).ok()?;
        if lay.entities.iter().any(|e| e.tiles().any(|t| blocked.contains(&t))) {
            return None;
        }
    }
    Some(lay)
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn plan_feeder_for_tier(
    res: &crate::geometry::routers::robonet_geom::RobonetGridResult,
    blocked: &HashSet<Tile>,
    data: &GameData,
    o: &GridOpts,
    pole: &str,
    inserter: &str,
    requires_heat: bool,
    needs_landing_pad: bool,
    has_requester: bool,
    anchor: Tile,
) -> Result<Option<(bool, Option<i64>, Layout, Option<Layout>, Option<&'static str>, Option<[i64; 2]>)>> {
    if res.ok {
        let (f, kind, pad_pos) = try_attach_feeder(
            &res.layout,
            blocked,
            data,
            o,
            pole,
            inserter,
            requires_heat,
            needs_landing_pad,
            has_requester,
        )?;
        if f.is_some() || (!needs_landing_pad && !has_requester) {
            return Ok(Some((false, None, res.layout.clone(), f, kind, pad_pos)));
        }
    }
    if !res.sub_zones.is_empty() {
        if let Some((zid, z_lay, z_feeder, z_kind, z_pad)) = select_dry_subzone_for_feeder(
            &res.sub_zones,
            blocked,
            data,
            o,
            pole,
            inserter,
            requires_heat,
            needs_landing_pad,
            has_requester,
            anchor,
        )? {
            return Ok(Some((true, Some(zid), z_lay, z_feeder, z_kind, z_pad)));
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn select_dry_subzone_for_feeder(
    sub_zones: &[RobonetSubZone],
    blocked: &HashSet<Tile>,
    data: &GameData,
    o: &GridOpts,
    pole: &str,
    inserter: &str,
    requires_heat: bool,
    needs_landing_pad: bool,
    has_requester: bool,
    anchor: Tile,
) -> Result<Option<(i64, Layout, Option<Layout>, Option<&'static str>, Option<[i64; 2]>)>> {
    let mut ranked: Vec<&RobonetSubZone> = sub_zones.iter().filter(|z| z.land_tiles >= 16).collect();
    ranked.sort_by(|a, b| {
        (b.roboports > 0)
            .cmp(&(a.roboports > 0))
            .then_with(|| b.land_tiles.cmp(&a.land_tiles))
            .then_with(|| a.liquid_fraction.total_cmp(&b.liquid_fraction))
            .then_with(|| a.zone_id.cmp(&b.zone_id))
    });

    // Pass 1: prefer a convex dry sub-zone whose existing roboport directly fits the feeder.
    for z in &ranked {
        if z.roboports <= 0 {
            continue;
        }
        let (feeder, kind, pad_pos) = try_attach_feeder(
            &z.layout,
            blocked,
            data,
            o,
            pole,
            inserter,
            requires_heat,
            needs_landing_pad,
            has_requester,
        )?;
        if feeder.is_some() {
            return Ok(Some((z.zone_id, z.layout.clone(), feeder, kind, pad_pos)));
        }
    }

    // Pass 2: if a sub-zone's default roboport sat too close to a liquid or bus keepout edge for
    // the 8x8 landing pad (or swarm feeder), search a 2-tile grid inside each dry sub-zone.
    if needs_landing_pad || has_requester {
        let mut best: Option<(i64, i64, Layout, Layout, &'static str, Option<[i64; 2]>)> = None;
        for z in &ranked {
            let (bx0, by0, bx1, by1) = z.bbox;
            let mut ry = by0;
            while ry + 4 <= by1 {
                let mut rx = bx0;
                while rx + 4 <= bx1 {
                    let dist2 = (rx + 2 - anchor.0).pow(2) + (ry + 2 - anchor.1).pow(2);
                    if best.as_ref().is_some_and(|b| dist2 >= b.0) {
                        rx += 2;
                        continue;
                    }
                    if let Some(cand_lay) = build_compact_roboport_anchor(
                        rx,
                        ry,
                        blocked,
                        data,
                        pole,
                        o.storage_chests,
                        requires_heat,
                    ) {
                        let (feeder, kind, pad_pos) = try_attach_feeder(
                            &cand_lay,
                            blocked,
                            data,
                            o,
                            pole,
                            inserter,
                            requires_heat,
                            needs_landing_pad,
                            has_requester,
                        )?;
                        if let (Some(f), Some(k)) = (feeder, kind) {
                            best = Some((dist2, z.zone_id, cand_lay, f, k, pad_pos));
                        }
                    }
                    rx += 2;
                }
                ry += 2;
            }
        }
        if let Some((_, zid, lay, f, k, pad_pos)) = best {
            return Ok(Some((zid, lay, Some(f), Some(k), pad_pos)));
        }
    }

    // Pass 3: when no feeder is required (e.g., landing pad already exists and requester-chest
    // is not yet unlocked), still land cleanly on the largest convex dry sub-zone.
    if !needs_landing_pad && !has_requester {
        if let Some(z) = ranked.into_iter().find(|z| z.roboports > 0) {
            return Ok(Some((z.zone_id, z.layout.clone(), None, None, None)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_convex_lava_bay_lands_landing_pad_in_dry_subzone() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut blocked = HashSet::new();
        let mut liquids = HashSet::new();
        // Carve a 28-tile-wide lava bay across the middle of [-24, 24] x [-24, 24],
        // mirroring a Vulcanus district origin with ~11% liquid fraction.
        for x in -14..14 {
            for y in -4..4 {
                blocked.insert((x, y));
                liquids.insert((x, y));
            }
        }
        let res = build_robonet_grid(
            (-24.0, -24.0, 24.0, 24.0),
            &blocked,
            &[],
            &data,
            "vulcanus",
            &liquids,
            "small-electric-pole",
            48,
            0,
            2,
            0.15,
            16,
            Some(false),
        )
        .unwrap();
        assert!(!res.ok && !res.convex, "base concave grid must still refuse cross-lava single net");
        assert!(!res.sub_zones.is_empty());

        let opts = GridOpts {
            spacing: 48,
            charging_cluster: 0,
            storage_chests: 2,
            include_feeder: true,
            logistic_target: 20,
            construction_target: 10,
            exclude_districts: vec![],
        };
        let picked = select_dry_subzone_for_feeder(
            &res.sub_zones,
            &blocked,
            &data,
            &opts,
            "small-electric-pole",
            "fast-inserter",
            false,
            true,
            false,
            (0, 0),
        )
        .unwrap()
        .expect("should land roboport + landing-pad in a dry convex sub-zone");
        let (_zid, lay, feeder, kind, pad_pos) = picked;
        assert_eq!(kind, Some("landing_pad"));
        assert!(pad_pos.is_some());
        let feeder = feeder.expect("landing pad feeder layout");
        let all_tiles: Vec<Tile> = lay
            .entities
            .iter()
            .chain(&feeder.entities)
            .flat_map(|e| e.tiles())
            .collect();
        assert!(all_tiles.iter().all(|t| !blocked.contains(t)), "no entity may touch lava/blocked tiles");
    }

    #[test]
    fn landing_pad_avoids_active_bus_keepout_and_lands_in_southwest_dry_pocket() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut blocked = HashSet::new();
        let mut liquids = HashSet::new();
        // Mirror a Vulcanus bus at (-160, -120) with a western lava band (x in -184..-176)
        // and the active bus keepout occupying northern lanes and eastern module slots.
        for x in -184..-176 {
            for y in -136..-106 {
                blocked.insert((x, y));
                liquids.insert((x, y));
            }
        }
        let full_bus_keep = [
            (-159.0, -156.0, 68.0, -60.0),
            (-172.0, -156.0, -159.0, -119.0),
        ];
        let mut blocked_full = blocked.clone();
        add_clipped_boxes(&mut blocked_full, &full_bus_keep, -202, -162, -118, -78);

        let res = build_robonet_grid(
            (-184.0, -144.0, -136.0, -96.0),
            &blocked_full,
            &[],
            &data,
            "vulcanus",
            &liquids,
            "small-electric-pole",
            48,
            0,
            2,
            0.15,
            16,
            Some(false),
        )
        .unwrap();
        let opts = GridOpts {
            spacing: 48,
            charging_cluster: 0,
            storage_chests: 2,
            include_feeder: true,
            logistic_target: 20,
            construction_target: 10,
            exclude_districts: vec![],
        };
        let (_, _, lay, feeder, kind, pad_pos) = plan_feeder_for_tier(
            &res,
            &blocked_full,
            &data,
            &opts,
            "small-electric-pole",
            "fast-inserter",
            false,
            true,
            false,
            (-160, -120),
        )
        .unwrap()
        .expect("should place roboport + landing pad in dry southwest pocket outside bus keepout");
        assert_eq!(kind, Some("landing_pad"));
        assert!(pad_pos.is_some());
        let feeder = feeder.expect("landing pad feeder");
        for e in lay.entities.iter().chain(&feeder.entities) {
            for t in e.tiles() {
                assert!(
                    !blocked_full.contains(&t),
                    "entity {} tile {t:?} must stay clear of lava and bus keepout",
                    e.name
                );
            }
        }
    }
}


#[cfg(test)]
mod bom_tests {
    use super::*;

    #[test]
    fn feeder_layout_entities_including_aquilo_cargo_bay_fold_into_bom() {
        let data = crate::rules::gamedata::bundled_space_age();
        let feeder = build_landing_robot_feeder(
            (0, 0),
            &data,
            200,
            100,
            "long-handed-inserter",
            "medium-electric-pole",
            N,
            true,
        )
        .unwrap();
        assert!(
            feeder.entities.iter().any(|e| e.name == "cargo-bay" && e.role == "landing-cargo-bay"),
            "Aquilo feeder must include its cargo bay"
        );
        let mut bom: BTreeMap<String, i64> = BTreeMap::new();
        let main = Layout { name: "main".into(), ..Default::default() };
        for (name, cnt) in main.count() {
            bom.insert(name, cnt);
        }
        add_layout_counts(&mut bom, &feeder);
        assert_eq!(bom.get("cargo-bay").copied(), Some(1));
        assert_eq!(bom.get("cargo-landing-pad").copied(), Some(1));
        assert!(bom.get("long-handed-inserter").copied().unwrap_or(0) >= 2);
        assert!(bom.get("heat-pipe").copied().unwrap_or(0) >= 1);
    }
}
