//! Unlimited spoilage drain repair for existing `lab_chain` and `sa_biolab` modules.
//!
//! The lab-chain template initially ended its spoilage drain belt in a single steel chest.
//! That chest has a finite capacity (48 stacks; 9,600 spoilage), so when it fills the drain
//! belt backs up, spoilage stays inside the labs, and agricultural science packs cannot be
//! delivered. The template now pairs the chest with an inserter into a heating tower; this
//! module retrofits existing worlds by adding the same chest -> inserter -> heating-tower
//! chain next to the recorded drain chest, without removing anything or touching players.

use super::{district, plan_run};
use crate::core::{BuildMode, Error, Json, JsonExt, Result, Tile};
use crate::geometry::bus_layout::BusState;
use crate::geometry::templates::base::{add, opposite, Entity, N};
use crate::geometry::templates::sa_machines::HEATING_TOWER;
use crate::logistics::LogisticsContext;
use crate::world::{Plan, PlanStep};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

fn short_hash(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    let hex = format!("{:x}", h.finalize());
    hex[..12].to_string()
}

fn is_spoilage_chest(e: &Entity) -> bool {
    e.role == "spoilage"
        && matches!(e.name.as_str(), "steel-chest" | "iron-chest" | "wooden-chest")
}

#[derive(Clone, Copy)]
struct LivePole {
    cx: f64,
    cy: f64,
    supply: f64,
    wire: f64,
}

fn live_pole_covers(pole: LivePole, tile: Tile) -> bool {
    let ex0 = tile.0 as f64;
    let ey0 = tile.1 as f64;
    let ex1 = ex0 + 1.0;
    let ey1 = ey0 + 1.0;
    ex0.max(pole.cx - pole.supply) < ex1.min(pole.cx + pole.supply) - 1e-9
        && ey0.max(pole.cy - pole.supply) < ey1.min(pole.cy + pole.supply) - 1e-9
}

fn drain_plan_id(src: &str, district: &str, module_id: &str, chest: Tile) -> String {
    format!(
        "lab-spoilage-burn-{src}-{}",
        short_hash(&[src, district, module_id, &chest.0.to_string(), &chest.1.to_string()])
    )
}

fn probe_args(
    module: &crate::geometry::bus_layout::ModuleRec,
    chest: Tile,
    surface: &str,
) -> Json {
    json!({
        "surface": surface,
        "module_area": [
            [module.x, module.y],
            [module.x + module.width.max(1), module.y + module.height.max(1)]
        ],
        "probe_area": [
            [chest.0 - 16, chest.1 - 16],
            [chest.0 + 17, chest.1 + 17]
        ],
    })
}

fn probe_networks(probe: &Json) -> HashSet<u64> {
    probe["module_networks"]
        .as_object()
        .map(|m| {
            m.keys()
                .filter_map(|k| k.parse::<u64>().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn probe_live_poles(
    probe: &Json,
    networks: &HashSet<u64>,
    data: &crate::rules::gamedata::GameData,
) -> Vec<LivePole> {
    probe["poles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let net = row["network"].as_u64()?;
            if !networks.contains(&net) {
                return None;
            }
            let name = row["name"].as_str()?;
            let proto = data.poles.get(name)?;
            Some(LivePole {
                cx: row["x"].as_f64()?,
                cy: row["y"].as_f64()?,
                supply: proto.supply_distance,
                wire: proto.wire_distance,
            })
        })
        .collect()
}

fn find_inserter(probe: &Json, tile: Tile) -> Option<Json> {
    let cx = tile.0 as f64 + 0.5;
    let cy = tile.1 as f64 + 0.5;
    probe["inserters"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| {
            row["x"].as_f64().is_some_and(|x| (x - cx).abs() <= 0.2)
                && row["y"].as_f64().is_some_and(|y| (y - cy).abs() <= 0.2)
        })
        .cloned()
}

fn find_tower(probe: &Json, origin: Tile) -> Option<Json> {
    let cx = origin.0 as f64 + 1.5;
    let cy = origin.1 as f64 + 1.5;
    probe["towers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| {
            row["x"].as_f64().is_some_and(|x| (x - cx).abs() <= 0.25)
                && row["y"].as_f64().is_some_and(|y| (y - cy).abs() <= 0.25)
        })
        .cloned()
}

fn tower_burns(row: &Json) -> bool {
    if row["burning"] == json!(true) {
        return true;
    }
    if matches!(row["status"].as_str(), Some("working" | "normal")) {
        return true;
    }
    if row["fuel"]["spoilage"].as_f64().unwrap_or(0.0) > 0.0 {
        return true;
    }
    // Spoilage burns in 0.375 ticks at 40 MW (250 kJ each), so a just-built tower
    // usually has an empty fuel slot and status "no_fuel" between inserter swings.
    // Heat above ambient proves it already burned spoilage.
    row["temp"].as_f64().is_some_and(|t| t > 20.0)
}

/// Add a burner chain for every existing lab_chain spoilage drain that still ends at a
/// finite chest. Idempotent: a finished standalone plan is skipped on later passes.
pub(crate) fn repair_spoilage_drains(
    ctx: &LogisticsContext,
    mode: &str,
) -> Result<Json> {
    let src = ctx.surface();
    let build_mode = BuildMode::parse(mode).unwrap_or(BuildMode::Instant);
    if build_mode == BuildMode::Ghost {
        return Ok(json!({"surface":src,"district":ctx.active_district_id(),"skipped":"ghost_mode","drains":[],"repaired":[],"blocked":[],"warnings":[]}));
    }
    let did = ctx.active_district_id();
    let store = district::store(ctx)?;
    let bus_val = store.with_snapshot(Some(&src), |snap| {
        snap.district_data
            .get(&did)
            .and_then(|b| b.get("bus_state"))
            .cloned()
    })?;
    let Some(bus_val) = bus_val else {
        return Ok(json!({"surface":src,"district":did,"skipped":"no_bus_state","drains":[],"repaired":[],"blocked":[],"warnings":[]}));
    };
    let bus: BusState = serde_json::from_value(bus_val)
        .map_err(|e| Error::Command(format!("领地 {did} 总线账本无法解析：{e}")))?;
    let data = ctx.data();
    let banned = ctx.zones()?.1;

    // Occupancy/ground checks use every AI asset on this surface (not only the active
    // district), so a candidate never lands on another district's recorded ground.
    let asset_tiles: HashSet<Tile> = store.with_snapshot(Some(&src), |snap| {
        let mut tiles: HashSet<Tile> = HashSet::new();
        for a in snap.assets.assets.values() {
            if a.owner != "ai" {
                continue;
            }
            for dx in 0..a.w.max(1) {
                for dy in 0..a.h.max(1) {
                    tiles.insert((a.x + dx, a.y + dy));
                }
            }
        }
        tiles
    })?;
    let mut occupied_bus_tiles: HashSet<Tile> = HashSet::new();
    for m in bus.modules.iter().chain(&bus.detached) {
        for e in &m.entities {
            occupied_bus_tiles.extend(e.tiles());
        }
    }
    for e in &bus.poles {
        occupied_bus_tiles.extend(e.tiles());
    }
    let tech = ctx.tech();
    let pole_name = ["medium-electric-pole", bus.pole.as_str(), "small-electric-pole"]
        .into_iter()
        .find(|name| data.poles.contains_key(*name) && tech.entity_enabled(name, &data))
        .map(str::to_owned)
        .or_else(|| {
            data.poles
                .keys()
                .find(|name| tech.entity_enabled(name, &data))
                .cloned()
        })
        .unwrap_or_else(|| "small-electric-pole".to_string());
    let pole_proto = data.poles.get(&pole_name).cloned();
    let inserter_name = if data.inserters.contains_key("fast-inserter")
        && ctx.tech().entity_enabled("fast-inserter", &data)
    {
        "fast-inserter".to_string()
    } else {
        ctx.tech().best("inserter", &data, None)
    };

    let mut drains = Vec::new();
    let mut repaired = Vec::new();
    let mut blocked = Vec::new();
    let mut warnings = Vec::new();

    for m in bus
        .modules
        .iter()
        .chain(&bus.detached)
        .filter(|m| matches!(m.kind.as_str(), "lab_chain" | "sa_biolab"))
    {
        let chests: Vec<Tile> = m
            .entities
            .iter()
            .filter(|e| is_spoilage_chest(e))
            .map(|e| e.tile())
            .collect();
        if chests.is_empty() {
            continue;
        }
        if m.entities.iter().any(|e| e.name == HEATING_TOWER) {
            continue;
        }
        for chest in chests {
            let plan_id = drain_plan_id(&src, &did, &m.id, chest);
            let mut recorded = store.with_snapshot(Some(&src), |s| s.plans.get(&plan_id).cloned())?;
            let done = recorded.as_ref().is_some_and(|r| {
                r.status == "done"
                    || (!r.plan.steps.is_empty() && r.plan.steps.iter().all(|s| s.status == "done"))
            });
            drains.push(json!({
                "module": m.id,
                "district": did,
                "chest": [chest.0, chest.1],
                "plan": plan_id,
                "already_burned": done,
            }));
            if done {
                continue;
            }
            if !data.has_size(HEATING_TOWER) || !tech.entity_enabled(HEATING_TOWER, &data) {
                let reason = format!("{HEATING_TOWER}_not_unlocked");
                warnings.push(format!(
                    "{src} 模块 {} 腐料排渣补装受阻：{HEATING_TOWER} 未解锁（{reason}）",
                    m.id
                ));
                blocked.push(json!({
                    "module": m.id,
                    "district": did,
                    "chest": [chest.0, chest.1],
                    "reason": reason,
                }));
                continue;
            }
            if recorded.as_ref().is_none_or(|r| r.status == "abandoned") {
                let initial_probe = ctx
                    .bridge()
                    .call("spoilage_drain_probe", probe_args(m, chest, &src))?;
                let module_nets = probe_networks(&initial_probe);
                if module_nets.is_empty() {
                    let reason = "module_has_no_live_power_network".to_string();
                    warnings.push(format!(
                        "{src} 模块 {} 腐料排渣补装受阻：模块没有可用带电电网（{reason}）",
                        m.id
                    ));
                    blocked.push(json!({
                        "module": m.id,
                        "district": did,
                        "chest": [chest.0, chest.1],
                        "reason": reason,
                    }));
                    continue;
                }
                let live_poles = probe_live_poles(&initial_probe, &module_nets, &data);
                if live_poles.is_empty() {
                    let reason = "module_grid_has_no_live_poles".to_string();
                    warnings.push(format!(
                        "{src} 模块 {} 腐料排渣补装受阻：模块电网上没有带电电线杆（{reason}）",
                        m.id
                    ));
                    blocked.push(json!({
                        "module": m.id,
                        "district": did,
                        "chest": [chest.0, chest.1],
                        "reason": reason,
                    }));
                    continue;
                }
                let radius = 12i64;
                let g = ctx.scan_grid(chest.0 - radius, chest.1 - radius, chest.0 + radius + 1, chest.1 + radius + 1)?;
                let is_free = |t: Tile| {
                    crate::perception::scanner::is_free_ch(g.at(t))
                        && !occupied_bus_tiles.contains(&t)
                        && !asset_tiles.contains(&t)
                        && !crate::logistics::base::is_tile_in_boxes(t, &banned)
                };
                let is_ore = |t: Tile| g.at(t) == b'R';
                // (contains_ore, distance_score, tower_origin). Prefer sites without ore.
                let mut candidates: Vec<(bool, i64, (i64, i64))> = Vec::new();
                for d in [N, crate::geometry::templates::base::E, crate::geometry::templates::base::S, crate::geometry::templates::base::W] {
                    let out_dir = opposite(d);
                    let ins_tile = add(chest, out_dir, 1);
                    let drop_tile = add(chest, out_dir, 2);
                    if !is_free(ins_tile) {
                        continue;
                    }
                    for ox in 0..3i64 {
                        for oy in 0..3i64 {
                            let origin = (drop_tile.0 - ox, drop_tile.1 - oy);
                            let mut clash = false;
                            let mut has_ore = is_ore(ins_tile);
                            for dy in 0..3 {
                                for dx in 0..3 {
                                    let t = (origin.0 + dx, origin.1 + dy);
                                    if t == ins_tile || !is_free(t) {
                                        clash = true;
                                    }
                                    has_ore |= is_ore(t);
                                }
                            }
                            if clash {
                                continue;
                            }
                            let score = (origin.0 + 1 - chest.0).abs() + (origin.1 + 1 - chest.1).abs();
                            candidates.push((has_ore, score, origin));
                        }
                    }
                }
                candidates.sort_by_key(|c| (c.0, c.1, c.2 .1, c.2 .0));
                let mut seen_origins: HashSet<(i64, i64)> = HashSet::new();
                candidates.retain(|c| seen_origins.insert(c.2));
                let mut chosen: Option<(Vec<Entity>, Tile, Tile)> = None;
                let mut already_live = false;
                let mut last_reason = if candidates.is_empty() {
                    "no_free_ground_for_3x3_heating_tower_and_inserter".to_string()
                } else {
                    "no_power_cover_for_inserter".to_string()
                };
                'cand: for (_, _, origin) in candidates {
                    let mut matched_dir: Option<(i64, Tile, Tile)> = None;
                    for d in [N, crate::geometry::templates::base::E, crate::geometry::templates::base::S, crate::geometry::templates::base::W] {
                        let out_dir = opposite(d);
                        let ins_tile = add(chest, out_dir, 1);
                        let drop_tile = add(chest, out_dir, 2);
                        if origin.0 <= drop_tile.0 && drop_tile.0 < origin.0 + 3
                            && origin.1 <= drop_tile.1 && drop_tile.1 < origin.1 + 3
                        {
                            matched_dir = Some((d, ins_tile, drop_tile));
                            break;
                        }
                    }
                    let Some((d, ins_tile, _)) = matched_dir else {
                        continue;
                    };
                    let mut cand: Vec<Entity> = Vec::new();
                    let mut ins = Entity::new(&inserter_name, ins_tile.0, ins_tile.1, 1, 1, d);
                    ins.role = "spoilage".into();
                    ins.filter = Some("spoilage".into());
                    ins.spoil_priority = Some("spoiled-first".into());
                    cand.push(ins);
                    let tower = Entity::new(HEATING_TOWER, origin.0, origin.1, 3, 3, N).role("spoilage");
                    let tower_tiles: HashSet<Tile> = tower.tiles().collect();
                    cand.push(tower);
                    let covered = live_poles.iter().any(|&p| live_pole_covers(p, ins_tile));
                    if !covered {
                        let Some(proto) = pole_proto.as_ref() else {
                            last_reason = "no_power_pole_available".into();
                            continue;
                        };
                        let (pw, ph) = proto.size;
                        let wire = proto.wire_distance;
                        let mut added_pole: Option<Entity> = None;
                        'pole: for dy in -6..=6i64 {
                            for dx in -6..=6i64 {
                                let p = (ins_tile.0 + dx, ins_tile.1 + dy);
                                let mut ok = true;
                                for oy in 0..ph {
                                    for ox in 0..pw {
                                        let t = (p.0 + ox, p.1 + oy);
                                        if !is_free(t)
                                            || tower_tiles.contains(&t)
                                            || t == ins_tile
                                            || t == chest
                                        {
                                            ok = false;
                                        }
                                    }
                                }
                                if !ok {
                                    continue;
                                }
                                let new_pole = LivePole {
                                    cx: p.0 as f64 + pw as f64 / 2.0,
                                    cy: p.1 as f64 + ph as f64 / 2.0,
                                    supply: proto.supply_distance,
                                    wire,
                                };
                                if !live_pole_covers(new_pole, ins_tile) {
                                    continue;
                                }
                                let linked = live_poles.iter().any(|lp| {
                                    let d = ((new_pole.cx - lp.cx).powi(2)
                                        + (new_pole.cy - lp.cy).powi(2))
                                    .sqrt();
                                    d <= new_pole.wire.min(lp.wire) - 0.1
                                });
                                if linked {
                                    added_pole =
                                        Some(Entity::new(&pole_name, p.0, p.1, pw, ph, N).role("power"));
                                    break 'pole;
                                }
                            }
                        }
                        let Some(pole) = added_pole else {
                            last_reason = "no_reachable_power_spot_on_free_ground".into();
                            continue 'cand;
                        };
                        cand.push(pole);
                    }
                    let check = ctx.bridge().call(
                        "check_placement",
                        json!({
                            "surface": src,
                            "mode": build_mode.as_str(),
                            "entities": ctx.to_specs(&cand),
                        }),
                    )?;
                    let conflict = check["preflight"]["conflict"].as_u64().unwrap_or(0);
                    let pblock = check["preflight"]["player_block"].as_u64().unwrap_or(0);
                    let exists = check["preflight"]["exists"].as_u64().unwrap_or(0);
                    if conflict == 0 && pblock == 0 {
                        if exists as usize == cand.len() {
                            already_live = true;
                        } else {
                            chosen = Some((cand, ins_tile, origin));
                        }
                        break 'cand;
                    }
                    last_reason = if pblock > 0 {
                        "player_entities_block_free_ground".into()
                    } else {
                        format!("placement_conflict:{conflict}")
                    };
                }
                if already_live {
                    continue;
                }
                let Some((entities, _ins_tile, _tower_origin)) = chosen else {
                    let reason = last_reason;
                    warnings.push(format!(
                        "{src} 模块 {} 腐料排渣补装受阻：({},{}) 旁没有可放置加热塔和机械臂的空地及供电（{reason}）",
                        m.id, chest.0, chest.1
                    ));
                    blocked.push(json!({
                        "module": m.id,
                        "district": did,
                        "chest": [chest.0, chest.1],
                        "reason": reason,
                    }));
                    continue;
                };
                let mut plan = Plan::new(&plan_id, &format!("lab-spoilage-burn:{src}"), 0.0);
                plan.district_id = did.clone();
                let mut step = PlanStep::new(
                    "burn_spoilage",
                    "standalone",
                    &format!(
                        "为 {src} 模块 {} 腐料条 ({},{}) 铺设加热塔排渣",
                        m.id, chest.0, chest.1
                    ),
                );
                step.params
                    .insert("entities".into(), serde_json::to_value(&entities)?);
                step.params.insert("_skip_follow_up".into(), json!(true));
                plan.steps.push(step);
                let snap = store.save_plan(&plan, Some(&src), "pending")?;
                recorded = snap.plans.get(&plan_id).cloned();
            }
            let Some(rec) = recorded else {
                continue;
            };
            let placed_entities: Vec<Entity> = rec
                .plan
                .steps
                .first()
                .and_then(|s| s.params.get("entities"))
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            match plan_run::run_locked(
                ctx,
                rec.clone(),
                plan_run::Options {
                    mode: Some(build_mode),
                    max_steps: 1,
                    wait: true,
                    timeout: 120.0,
                },
            ) {
                Ok(progress) if progress.list_of("left").is_empty() => {
                    let ins_ent = placed_entities.iter().find(|e| e.name.ends_with("inserter")).cloned();
                    let tower_ent = placed_entities.iter().find(|e| e.name == HEATING_TOWER).cloned();
                    let mut verified = json!({"ok": false, "reason": "missing_built_entities"});
                    if let (Some(ins), Some(tower)) = (ins_ent, tower_ent) {
                        let ins_tile = ins.tile();
                        let tower_origin = tower.tile();
                        let mut check_probe = None;
                        for attempt in 0..15 {
                            let probe = ctx.bridge().call(
                                "spoilage_drain_probe",
                                probe_args(m, chest, &src),
                            )?;
                            let nets = probe_networks(&probe);
                            let ins_row = find_inserter(&probe, ins_tile);
                            let tower_row = find_tower(&probe, tower_origin);
                            let powered = ins_row.as_ref().is_some_and(|r| {
                                r["network"]
                                    .as_u64()
                                    .is_some_and(|n| nets.contains(&n))
                                    && r["status"].as_str() != Some("no_power")
                            });
                            let burns = tower_row.as_ref().is_some_and(tower_burns);
                            check_probe = Some(json!({
                                "ok": powered && burns,
                                "module_networks": nets.into_iter().collect::<Vec<_>>(),
                                "inserter": ins_row,
                                "tower": tower_row,
                                "inserter_powered": powered,
                                "tower_burns": burns,
                                "attempt": attempt + 1,
                            }));
                            if powered && burns {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(100));
                        }
                        verified = check_probe.unwrap_or(verified);
                    }
                    if verified["ok"] != json!(true) {
                        warnings.push(format!(
                            "{src} 模块 {} 腐料加热塔补装后未确认通电/燃烧：{verified}",
                            m.id
                        ));
                    }
                    repaired.push(json!({
                        "module": m.id,
                        "district": did,
                        "chest": [chest.0, chest.1],
                        "plan": plan_id,
                        "verification": verified,
                    }));
                }
                Ok(progress) => {
                    let _ = store.save_plan(&rec.plan, Some(&src), "abandoned");
                    warnings.push(format!(
                        "{src} 模块 {} 腐料加热塔补装未完成（{plan_id}）：{progress}",
                        m.id
                    ));
                }
                Err(err) => {
                    let _ = store.save_plan(&rec.plan, Some(&src), "abandoned");
                    warnings.push(format!(
                        "{src} 模块 {} 腐料加热塔补装失败（{plan_id}）：{err}",
                        m.id
                    ));
                }
            }
        }
    }

    Ok(json!({
        "surface": src,
        "district": did,
        "drains": drains,
        "repaired": repaired,
        "blocked": blocked,
        "warnings": warnings,
    }))
}

#[cfg(test)]
mod tests {
    use crate::core::{Bridge, Error, Json, Result, Settings};
    use crate::logistics::LogisticsContext;
    use crate::perception::PerceptionEngine;
    use crate::rules::TechState;
    use crate::world::WorldStore;
    use serde_json::json;
    use std::sync::{Arc, Mutex, RwLock};

    const FIXTURE: &str = include_str!("../../tests/fixtures/nauvis-spoilage-lab.json");

    #[derive(Clone, Copy)]
    enum TerrainMode {
        Free,
        OreNear,
        OnlyOre,
        Blocked,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ProbeMode {
        Normal,
        OffNetworkPoleOnly,
        HotNoFuelTower,
    }

    struct LabSpoilageBridge {
        terrain: TerrainMode,
        probe_mode: ProbeMode,
        existing: Arc<std::collections::HashSet<(String, i64, i64)>>,
        built: Mutex<Vec<Vec<Json>>>,
        jobs: Mutex<Vec<Json>>,
    }

    impl LabSpoilageBridge {
        fn built_rows(&self, name: &str) -> Vec<Json> {
            self.built
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .filter(|e| e["n"] == name)
                .cloned()
                .collect()
        }
    }

    impl Bridge for LabSpoilageBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 1})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "job_status" => {
                    let jobs = self.jobs.lock().unwrap();
                    if let Some(id) = args["id"].as_u64() {
                        Ok(jobs.iter().find(|j| j["id"].as_u64() == Some(id)).cloned()
                            .unwrap_or_else(|| json!({"id": id, "state": "gone"})))
                    } else {
                        Ok(json!(jobs.clone()))
                    }
                }
                "resource_grid" => Ok(json!({"rows": []})),
                "resource_entities" => Ok(json!({"entities": []})),
                "export_prototypes" => match args["kind"].as_str() {
                    Some("recipes") => Ok(json!({
                        "fast-transport-belt": {"e": true},
                        "fast-inserter": {"e": true},
                        "medium-electric-pole": {"e": true},
                        "small-electric-pole": {"e": true},
                        "heating-tower": {"e": true},
                    })),
                    Some("technologies") => Ok(json!({
                        "electric-energy-distribution-1": {"r": true},
                    })),
                    _ => Ok(json!({})),
                },
                "set_config" => Ok(json!({"ok": true})),
                "get_config" => Ok(json!({
                    "human_margin": 2,
                    "build_mode": "instant",
                    "build_mode_from_game": true,
                    "free_materials": false,
                    "auto_craft": false,
                })),
                "generate_chunks" => Ok(json!({"ok": true, "requested": 0})),
                "pole_networks" => Ok(json!({"networks": []})),
                "spoilage_drain_probe" => {
                    let towers = self.built_rows("heating-tower");
                    let arms = self.built_rows("fast-inserter");
                    let poles = if self.probe_mode == ProbeMode::OffNetworkPoleOnly {
                        json!([{"name":"medium-electric-pole","x":3512.5,"y":-228.5,"network":999}])
                    } else {
                        json!([{"name":"medium-electric-pole","x":3512.5,"y":-228.5,"network":77}])
                    };
                    let mut out = json!({
                        "tick": 1,
                        "module_networks": {"77": 3},
                        "poles": poles,
                        "inserters": [],
                        "towers": [],
                    });
                    if let Some(arm) = arms.first() {
                        out["inserters"].as_array_mut().unwrap().push(json!({
                            "name": "fast-inserter",
                            "x": arm["x"],
                            "y": arm["y"],
                            "status": "working",
                            "network": 77,
                            "held": 1,
                        }));
                    }
                    if let Some(tower) = towers.first() {
                        let (status, temp, fuel, burning) = if self.probe_mode == ProbeMode::HotNoFuelTower {
                            ("no_fuel", 40.0, json!({}), false)
                        } else {
                            ("working", 120.0, json!({"spoilage": 1}), true)
                        };
                        out["towers"].as_array_mut().unwrap().push(json!({
                            "name": "heating-tower",
                            "x": tower["x"],
                            "y": tower["y"],
                            "status": status,
                            "temp": temp,
                            "fuel": fuel,
                            "burning": burning,
                        }));
                    }
                    Ok(out)
                }
                "scan_area" => {
                    let a = args["area"].as_array().unwrap();
                    let x0 = a[0][0].as_i64().unwrap();
                    let y0 = a[0][1].as_i64().unwrap();
                    let x1 = a[1][0].as_i64().unwrap();
                    let y1 = a[1][1].as_i64().unwrap();
                    assert!(
                        (x1 - x0) <= 320 && (y1 - y0) <= 320,
                        "scan_area must stay local (got {}x{})",
                        x1 - x0,
                        y1 - y0
                    );
                    let mut rows = Vec::with_capacity((y1 - y0).max(1) as usize);
                    for y in y0..y1 {
                        let mut row = String::new();
                        for x in x0..x1 {
                            let ch = match self.terrain {
                                TerrainMode::Free => '.',
                                TerrainMode::Blocked => 'X',
                                TerrainMode::OnlyOre => 'R',
                                TerrainMode::OreNear => {
                                    if x >= 3513 && y >= -228 { 'R' } else { '.' }
                                }
                            };
                            row.push(ch);
                        }
                        rows.push(row);
                    }
                    Ok(json!({"x0": x0, "y0": y0, "rows": rows}))
                }
                "check_placement" => {
                    let ents = args["entities"].as_array().cloned().unwrap_or_default();
                    let exists = ents
                        .iter()
                        .filter(|e| {
                            let n = e["n"].as_str().unwrap_or("");
                            let x = (e["x"].as_f64().unwrap_or(0.0) * 2.0).round() as i64;
                            let y = (e["y"].as_f64().unwrap_or(0.0) * 2.0).round() as i64;
                            self.existing.contains(&(n.to_string(), x, y))
                        })
                        .count();
                    Ok(json!({
                        "preflight": {
                            "conflict": 0,
                            "player_block": 0,
                            "self_block": 0,
                            "exists": exists,
                            "ok": ents.len(),
                        },
                        "conflicts": [],
                    }))
                }
                "build" => {
                    let ents = args["entities"].as_array().cloned().unwrap_or_default();
                    let n = ents.len();
                    self.built.lock().unwrap().push(ents);
                    let mut jobs = self.jobs.lock().unwrap();
                    let jid = (jobs.len() + 1) as u64;
                    let label = args["label"].as_str().unwrap_or("").to_string();
                    jobs.push(json!({
                        "id": jid,
                        "state": "done",
                        "label": label,
                        "mode": args["mode"].as_str().unwrap_or("instant"),
                        "placed": n,
                        "built": n,
                        "failed": 0,
                        "counts": {"ok": n, "exists": 0, "conflict": 0},
                    }));
                    Ok(json!({"ok": true, "accepted": true, "job": jid, "state": "done", "built": n, "placed": n}))
                }
                other => Err(Error::Command(format!("unexpected lab spoilage mock call: {other}"))),
            }
        }
    }

    fn fixture_existing() -> Arc<std::collections::HashSet<(String, i64, i64)>> {
        let snap: Json = serde_json::from_str(FIXTURE).unwrap();
        let mut set = std::collections::HashSet::new();
        if let Some(bs) = snap["district_data"]["bus-nauvis-orbit"].get("bus_state") {
            for m in bs["modules"].as_array().into_iter().flatten() {
                for e in m["entities"].as_array().into_iter().flatten() {
                    let n = e["name"].as_str().unwrap_or("").to_string();
                    let x = (e["x"].as_f64().unwrap_or(0.0) + e["w"].as_f64().unwrap_or(1.0) / 2.0) * 2.0;
                    let y = (e["y"].as_f64().unwrap_or(0.0) + e["h"].as_f64().unwrap_or(1.0) / 2.0) * 2.0;
                    set.insert((n, x.round() as i64, y.round() as i64));
                }
            }
        }
        for a in snap["assets"]["assets"].as_object().into_iter().flat_map(|m| m.values()) {
            let n = a["name"].as_str().unwrap_or("").to_string();
            let x = (a["x"].as_f64().unwrap_or(0.0) + a["w"].as_f64().unwrap_or(1.0) / 2.0) * 2.0;
            let y = (a["y"].as_f64().unwrap_or(0.0) + a["h"].as_f64().unwrap_or(1.0) / 2.0) * 2.0;
            set.insert((n, x.round() as i64, y.round() as i64));
        }
        Arc::new(set)
    }

    fn fixture_context(bridge: Arc<LabSpoilageBridge>) -> (LogisticsContext, std::path::PathBuf) {
        fixture_context_with(bridge, FIXTURE)
    }

    fn fixture_context_with(
        bridge: Arc<LabSpoilageBridge>,
        fixture: &str,
    ) -> (LogisticsContext, std::path::PathBuf) {
        fixture_context_with_tech(bridge, fixture, TechState::everything())
    }

    fn fixture_context_with_tech(
        bridge: Arc<LabSpoilageBridge>,
        fixture: &str,
        tech: TechState,
    ) -> (LogisticsContext, std::path::PathBuf) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fai-nauvis-spoilage-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(dir.join("worlds")).unwrap();
        std::fs::write(dir.join("worlds").join("nauvis.world.json"), fixture).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            state_file: dir.join("base_state.json"),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(tech),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-nauvis-orbit".into()),
            None,
        );
        (ctx, dir)
    }

    #[test]
    fn legacy_sa_biolab_module_also_gets_spoilage_burner() {
        let fixture: Json = serde_json::from_str(FIXTURE).unwrap();
        let mut converted = fixture.clone();
        let mut found = false;
        for m in converted["district_data"]["bus-nauvis-orbit"]["bus_state"]["modules"]
            .as_array_mut()
            .unwrap()
        {
            if m["kind"] == "lab_chain" {
                m["kind"] = json!("sa_biolab");
                found = true;
            }
        }
        assert!(found, "fixture must contain a lab_chain module to convert");
        let raw = serde_json::to_string(&converted).unwrap();
        let existing = fixture_existing();
        let bridge = Arc::new(LabSpoilageBridge {
            terrain: TerrainMode::Free,
            probe_mode: ProbeMode::Normal,
            existing,
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let (ctx, dir) = fixture_context_with(bridge.clone(), &raw);
        let report = super::repair_spoilage_drains(&ctx, "instant").unwrap();
        assert_eq!(
            report["repaired"].as_array().map(|a| a.len()),
            Some(1),
            "legacy sa_biolab drain must be repaired: {report}"
        );
        assert_eq!(report["repaired"][0]["module"], "p20:s12-labs");
        assert_eq!(report["drains"][0]["module"], "p20:s12-labs");
        assert_eq!(bridge.built.lock().unwrap().len(), 1);
        assert!(bridge.built.lock().unwrap()[0]
            .iter()
            .any(|e| e["n"] == "heating-tower"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_nauvis_ledger_lab_drain_gets_burner_once_and_blocked_ground_reports_reason() {
        let existing = fixture_existing();
        let bridge = Arc::new(LabSpoilageBridge {
            terrain: TerrainMode::Free,
            probe_mode: ProbeMode::Normal,
            existing: existing.clone(),
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let (ctx, dir) = fixture_context(bridge.clone());
        let first = super::super::plan_supply::run(
            &ctx,
            "p20",
            Some("instant"),
            true,
            true,
            30.0,
        )
        .unwrap();
        let report = &first["lab_spoilage_repairs"];
        assert_eq!(
            report["repaired"].as_array().map(|a| a.len()),
            Some(1),
            "real lab drain must be repaired: {first}"
        );
        assert_eq!(report["repaired"][0]["module"], "p20:s12-labs");
        assert_eq!(report["drains"][0]["chest"], json!([3513, -228]));
        assert_eq!(
            report["repaired"][0]["verification"]["inserter_powered"],
            json!(true),
            "{report}"
        );
        assert_eq!(
            report["repaired"][0]["verification"]["tower_burns"],
            json!(true),
            "{report}"
        );
        let batches_out = bridge
            .built
            .lock()
            .unwrap()
            .iter()
            .map(|b| {
                b.iter()
                    .map(|e| {
                        (
                            e["n"].as_str().unwrap_or("").to_string(),
                            e["x"].as_f64().unwrap_or(0.0),
                            e["y"].as_f64().unwrap_or(0.0),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            batches_out.len(),
            1,
            "expected only the drain repair build batch, got {batches_out:?}"
        );
        let batch = bridge.built.lock().unwrap()[0].clone();
        let tower = batch
            .iter()
            .find(|e| e["n"] == "heating-tower")
            .expect("repair must place a heating tower");
        let arm = batch
            .iter()
            .find(|e| e["n"] == "fast-inserter")
            .expect("repair must place a chest->tower inserter");
        let arm_tile = (
            arm["x"].as_f64().unwrap().floor() as i64,
            arm["y"].as_f64().unwrap().floor() as i64,
        );
        let tower_origin = (
            (tower["x"].as_f64().unwrap() - 1.5) as i64,
            (tower["y"].as_f64().unwrap() - 1.5) as i64,
        );
        let chest = (3513, -228);
        assert_eq!(
            (arm_tile.0 - chest.0).abs() + (arm_tile.1 - chest.1).abs(),
            1,
            "inserter must be adjacent to the drain chest"
        );
        let drop = (chest.0 + 2 * (arm_tile.0 - chest.0), chest.1 + 2 * (arm_tile.1 - chest.1));
        assert!(
            (tower_origin.0..tower_origin.0 + 3).contains(&drop.0)
                && (tower_origin.1..tower_origin.1 + 3).contains(&drop.1),
            "heating tower at {tower_origin:?} must cover inserter drop tile {drop:?}"
        );
        assert_eq!(arm["f"].as_str(), Some("spoilage"));
        assert!(batch.iter().all(|e| e["remove"].is_null()));
        // Ledger records the plan as done and the added entities as AI assets.
        let store = crate::execution::district::store(&ctx).unwrap();
        let snap = store.snapshot(Some("nauvis")).unwrap();
        let plan_id = report["drains"][0]["plan"].as_str().unwrap();
        assert_eq!(snap.plans.get(plan_id).unwrap().status, "done");
        assert!(snap.assets.assets.values().any(|a| a.name == "heating-tower"
            && a.x == tower_origin.0 && a.y == tower_origin.1));
        assert!(snap.assets.assets.values().any(|a| a.name == "fast-inserter"
            && a.x == arm_tile.0 && a.y == arm_tile.1));

        // Second pass does nothing.
        let second = super::super::plan_supply::run(
            &ctx,
            "p20",
            Some("instant"),
            true,
            true,
            30.0,
        )
        .unwrap();
        assert_eq!(second["lab_spoilage_repairs"]["repaired"], json!([]));
        assert_eq!(bridge.built.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);

        // Blocked ground must build nothing and explain why.
        let blocked_bridge = Arc::new(LabSpoilageBridge {
            terrain: TerrainMode::Blocked,
            probe_mode: ProbeMode::Normal,
            existing,
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let (ctx2, dir2) = fixture_context(blocked_bridge.clone());
        let blocked = super::super::plan_supply::run(
            &ctx2,
            "p20",
            Some("instant"),
            true,
            true,
            30.0,
        )
        .unwrap();
        let blocked_report = &blocked["lab_spoilage_repairs"];
        assert_eq!(blocked_bridge.built.lock().unwrap().len(), 0, "blocked ground must not build");
        assert_eq!(blocked_report["repaired"], json!([]));
        assert_eq!(
            blocked_report["blocked"][0]["reason"],
            "no_free_ground_for_3x3_heating_tower_and_inserter",
            "{blocked}"
        );
        assert!(
            blocked_report["warnings"][0].as_str().unwrap().contains("没有可放置加热塔"),
            "{blocked}"
        );
        let _ = std::fs::remove_dir_all(&dir2);
    }
    #[test]
    fn ore_near_chest_prefers_ore_free_site_and_only_ore_still_builds() {
        let existing = fixture_existing();
        // Ore next to the chest: both ore and ore-free sites exist; prefer ore-free.
        let ore_near = Arc::new(LabSpoilageBridge {
            terrain: TerrainMode::OreNear,
            probe_mode: ProbeMode::Normal,
            existing: existing.clone(),
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let (ctx, dir) = fixture_context(ore_near.clone());
        let res = super::super::plan_supply::run(
            &ctx, "p20", Some("instant"), true, true, 30.0,
        )
        .unwrap();
        assert_eq!(
            res["lab_spoilage_repairs"]["repaired"].as_array().map(|a| a.len()),
            Some(1),
            "{res}"
        );
        assert_eq!(ore_near.built.lock().unwrap().len(), 1);
        let batch = ore_near.built.lock().unwrap()[0].clone();
        let tower = batch.iter().find(|e| e["n"] == "heating-tower").unwrap();
        let arm = batch.iter().find(|e| e["n"] == "fast-inserter").unwrap();
        let ty = (tower["y"].as_f64().unwrap() - 1.5) as i64;
        let ay = arm["y"].as_f64().unwrap().floor() as i64;
        assert!(
            ty + 2 < -228 && ay < -228,
            "ore-free site north of the chest must be preferred over ore sites: tower_y={ty} arm_y={ay}"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Only ore around the chest: ore is still allowable ground for burner + inserter.
        let only_ore = Arc::new(LabSpoilageBridge {
            terrain: TerrainMode::OnlyOre,
            probe_mode: ProbeMode::Normal,
            existing,
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let (ctx2, dir2) = fixture_context(only_ore.clone());
        let res2 = super::super::plan_supply::run(
            &ctx2, "p20", Some("instant"), true, true, 30.0,
        )
        .unwrap();
        assert_eq!(
            res2["lab_spoilage_repairs"]["repaired"].as_array().map(|a| a.len()),
            Some(1),
            "only-ore ground must still accept the burner: {res2}"
        );
        assert_eq!(
            res2["lab_spoilage_repairs"]["repaired"][0]["verification"]["inserter_powered"],
            json!(true)
        );
        assert_eq!(
            res2["lab_spoilage_repairs"]["repaired"][0]["verification"]["tower_burns"],
            json!(true)
        );
        assert_eq!(only_ore.built.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn drain_plan_id_includes_chest_coordinates_and_stays_stable() {
        let a = super::drain_plan_id("nauvis", "bus-nauvis-orbit", "p20:s12-labs", (3513, -228));
        let b = super::drain_plan_id("nauvis", "bus-nauvis-orbit", "p20:s12-labs", (3514, -228));
        let c = super::drain_plan_id("nauvis", "bus-nauvis-orbit", "p20:s12-labs", (3513, -228));
        assert_ne!(a, b, "same module with a different chest must get a different plan id");
        assert_eq!(a, c, "plan id must be stable for idempotent second pass");
        assert!(a.contains("lab-spoilage-burn-nauvis-"), "{a}");
    }

    #[test]
    fn off_network_pole_does_not_cover_and_hot_no_fuel_tower_verifies() {
        let existing = fixture_existing();
        // A pole on another electrical network may geometrically cover the chest, but must
        // not be accepted as module power: no live pole on the module network => blocked.
        let off_network = Arc::new(LabSpoilageBridge {
            terrain: TerrainMode::Free,
            probe_mode: ProbeMode::OffNetworkPoleOnly,
            existing: existing.clone(),
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let (ctx, dir) = fixture_context(off_network.clone());
        let res = super::super::plan_supply::run(&ctx, "p20", Some("instant"), true, true, 30.0)
            .unwrap();
        let report = &res["lab_spoilage_repairs"];
        assert_eq!(report["repaired"], json!([]), "{report}");
        assert_eq!(report["blocked"][0]["reason"], "module_grid_has_no_live_poles", "{report}");
        assert_eq!(off_network.built.lock().unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&dir);

        // Between spoilage inserter swings the tower can be "no_fuel" with an empty fuel slot
        // even though it already burned spoilage and its temperature rose above ambient.
        let hot = Arc::new(LabSpoilageBridge {
            terrain: TerrainMode::Free,
            probe_mode: ProbeMode::HotNoFuelTower,
            existing,
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let (ctx2, dir2) = fixture_context(hot.clone());
        let res2 = super::super::plan_supply::run(&ctx2, "p20", Some("instant"), true, true, 30.0)
            .unwrap();
        let r = &res2["lab_spoilage_repairs"]["repaired"][0]["verification"];
        assert_eq!(r["inserter_powered"], json!(true), "{r}");
        assert_eq!(r["tower_burns"], json!(true), "{r}");
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(hot.built.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir2);
    }


    #[test]
    fn locked_heating_tower_leaves_legacy_drain_unbuilt_with_warning() {
        let existing = fixture_existing();
        let bridge = Arc::new(LabSpoilageBridge {
            terrain: TerrainMode::Free,
            probe_mode: ProbeMode::Normal,
            existing,
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let tech = TechState::from_export(
            &json!({}),
            &json!({
                "steel-chest": {"e": true},
                "fast-inserter": {"e": true},
                "medium-electric-pole": {"e": true},
                "small-electric-pole": {"e": true},
                "heating-tower": {"e": false},
            }),
        );
        let (ctx, dir) = fixture_context_with_tech(bridge.clone(), FIXTURE, tech);
        let report = super::repair_spoilage_drains(&ctx, "instant").unwrap();
        assert_eq!(report["repaired"], json!([]), "{report}");
        assert_eq!(
            report["blocked"][0]["reason"],
            "heating-tower_not_unlocked",
            "{report}"
        );
        assert!(
            report["warnings"][0].as_str().unwrap().contains("heating-tower"),
            "{report}"
        );
        assert_eq!(bridge.built.lock().unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
