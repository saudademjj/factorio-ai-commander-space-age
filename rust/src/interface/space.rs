use super::registry::Parsed;
use crate::core::{BuildMode, Error, Json, JsonExt, Result};
use crate::execution::{district, plan_run, Runtime};
use crate::geometry::{
    bus_layout::{BusManager, BusState},
    routers::robonet_geom::{covers, linked, roboport_chain_ex, FBox},
    terrain_math::is_liquid_char,
    templates::{
        base::{Entity, E, N, S, W},
        bus_tap::tap_structure,
        landing::{is_perishable_export, SPOILAGE},
        platform::{
            stack_of, weight_kg, PROVIDER, ROBOPORT, ROBOPORT_LINK, ROBOPORT_RANGE, ROCKET_KG,
            STARTER_PACK,
        },
    },
};
use crate::logistics::{
    interplanetary::{InterplanetaryLogistics, VALID_PLANETS},
    LogisticsContext,
};
use crate::world::{Plan, PlanStep, WorldTransaction};
use serde_json::json;

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub(super) const ACTIONS: &[&str] = &[
    "plan_platform",
    "launch_platform",
    "status",
    "set_schedule",
    "setup_route",
    "quotas",
    "quota_add",
];

pub(super) fn run(rt: &Runtime, args: &Parsed) -> Result<Json> {
    let ctx = &rt.logistics;
    ctx.perception.ensure_live()?;
    let logistics = InterplanetaryLogistics::new(ctx.clone());
    let surface = ctx.surface();
    let action = args.get("action").as_str().unwrap();
    if !ACTIONS.contains(&action) {
        return Err(Error::Command(format!(
            "暂不支持太空规划分支 {action}"
        )));
    }
    if action == "plan_platform" {
        // The planner acquires and releases the same surface lease itself.
        return crate::execution::planning::plan(ctx, "platform", &Json::Object(args.payload.clone()));
    }
    let mut lock_guards = Vec::new();
    if !matches!(action, "status" | "quotas") {
        let mut lock_surfaces = BTreeSet::new();
        lock_surfaces.insert(surface.clone());
        if action == "setup_route" {
            lock_surfaces.insert("nauvis".into());
            for key in ["from_planet", "to_planet"] {
                if let Some(p) = args.p(key).as_str() {
                    let p = p.trim().to_lowercase();
                    if VALID_PLANETS.contains(&p.as_str()) {
                        lock_surfaces.insert(p);
                    }
                }
            }
        }
        let store = district::store(ctx)?;
        for surf_name in lock_surfaces {
            lock_guards.push(store.lock_game_mutation(Some(&surf_name))?);
        }
    }
    let _guard = lock_guards;
    let name = args.p("name").as_str().unwrap_or("AI 平台 1");
    match action {
        "status" | "launch_platform" => {
            let bus = ctx.bus_state(None);
            let modules = bus
                .iter()
                .flat_map(|b| b.modules.iter().chain(&b.detached))
                .collect::<Vec<_>>();
            let centers = |kind: &str, name: &str| -> Vec<Vec<f64>> {
                modules
                    .iter()
                    .filter(|m| m.kind == kind)
                    .flat_map(|m| m.entities.iter())
                    .filter(|e| e.name == name)
                    .map(center)
                    .collect()
            };
            let silo_entities: Vec<_> = modules
                .iter()
                .filter(|m| m.kind == "silo")
                .flat_map(|m| m.entities.iter())
                .filter(|e| e.name == "rocket-silo")
                .collect();
            let silos: Vec<_> = silo_entities.iter().map(|e| center(e)).collect();
            // Cargo belongs to the newest depot. A different network reaching
            // the silo is usable only if the newest depot links into it.
            let depot = bus
                .as_ref()
                .and_then(|b| b.modules.iter().rev().find(|m| m.kind == "depot"
                    && m.info.get("mall") != Some(&Json::Bool(true))));
            let latest: Vec<_> = depot
                .into_iter()
                .flat_map(|m| m.entities.iter())
                .filter_map(depot_intake)
                .collect();
            let ports: Vec<_> = latest.iter().map(|&(x, y)| vec![x, y]).collect();
            if action == "status" {
                let mut status = logistics.platform_status(name, &silos, &ports)?;
                if let Ok(Some(sync)) = sync_construction_tail(ctx, name, &status) {
                    status["construction_tail_sync"] = sync;
                }
                match sync_docked_hull_repair_quotas(ctx, name, None, &status) {
                    Ok(Some(rep)) => {
                        status["hull_repair_quotas"] = rep;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        status["hull_repair_quotas_error"] = json!(err.to_string());
                    }
                }
                let mut shared_quota_taps_ok = true;
                let waiting_ghosts = status["exists"] == true
                    && status["hub"] == true
                    && status["ai_owned"] == true
                    && status["connection"].is_null()
                    && status["location"].as_str() == Some(surface.as_str())
                    && (status["entity_ghosts"].as_u64().unwrap_or(0) > 0
                        || status["tile_ghosts"].as_u64().unwrap_or(0) > 0);
                if waiting_ghosts {
                    let missing = missing_platform_items(&status);
                    let missing_scope = (!missing.is_empty()).then_some(&missing);
                    if let Some(bus) = &bus {
                        if !quota_shared_taps_scoped(bus, missing_scope).is_empty() {
                            match district::store(ctx)
                                .and_then(|s| s.try_lock_game_mutation(Some(&surface)))
                            {
                                Ok(Some(_guard)) => {
                                    match share_launch_bus_taps(ctx, false, missing_scope) {
                                        Ok(shared) if shared > 0 => {
                                            status["shared_quota_taps"] = shared.into();
                                        }
                                        Ok(_) => {}
                                        Err(err) => {
                                            shared_quota_taps_ok = false;
                                            status["shared_quota_taps_error"] =
                                                json!(err.to_string());
                                        }
                                    }
                                }
                                Ok(None) => {
                                    shared_quota_taps_ok = false;
                                    status["shared_quota_taps_status"] = json!("lock_busy");
                                }
                                Err(err) => {
                                    shared_quota_taps_ok = false;
                                    status["shared_quota_taps_error"] = json!(err.to_string());
                                }
                            }
                        }
                    }
                }
                status["shared_quota_taps_ok"] = json!(shared_quota_taps_ok);
                return Ok(status);
            }
            if silos.is_empty() || latest.is_empty() {
                return Err(Error::Command(
                    "需要先建完带指令平台的 AI 补给站和火箭发射井".into(),
                ));
            }
            // Relays can outlive the depot's receiving roboport. Start at
            // the port that can actually accept the depot's logistic robots.
            let mut live_intakes = Vec::new();
            let mut intake_checks = Vec::new();
            for &p in &latest {
                let rows = probe_network(ctx, &[p])?;
                if one_live_network(&rows, 1) {
                    live_intakes.push(p);
                }
                intake_checks.extend_from_slice(crate::core::utils::lua_list(&rows));
            }
            if live_intakes.is_empty() {
                return Ok(json!({"ok":false,"stage":"connect_depot","ports":intake_checks,
                    "reason":"补给站接收物流机器人的指令平台尚未加入实际物流网：请检查缺失和供电"}));
            }
            let all_ports: Vec<_> = modules
                .iter()
                .filter(|m| {
                    matches!(m.kind.as_str(), "depot" | "export_depot" | "silo")
                        && m.info.get("mall") != Some(&Json::Bool(true))
                })
                .flat_map(|m| m.entities.iter())
                .filter(|e| e.name == ROBOPORT)
                .map(Entity::center)
                .collect();
            let bounds: Vec<_> = silo_entities
                .iter()
                .map(|e| {
                    (
                        e.x as f64,
                        e.y as f64,
                        (e.x + e.w) as f64,
                        (e.y + e.h) as f64,
                    )
                })
                .collect();
            if !depot_reaches_silo(&live_intakes, &all_ports, &bounds) {
                // Validate the launch request before any construction is queued.
                let target = args
                    .p("planet")
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| crate::rules::surface_ctx::canonical_planet(&surface));
                if target == "space-platform" {
                    return Err(Error::Command("请先切换到行星表面再发射平台".into()));
                }
                crate::geometry::templates::platform::platform_layout(
                    args.p("layout").as_str().unwrap(),
                    &ctx.data(),
                )
                .map_err(|e| Error::Command(e.to_string()))?;
                let mode = args
                    .p("build_mode")
                    .as_str()
                    .and_then(BuildMode::parse)
                    .unwrap_or_else(|| ctx.perception.build_policy().0);
                let depot = depot.ok_or_else(|| Error::Command("请先建造 AI 补给站".into()))?;
                return connect_depot(ctx, &depot.id, &live_intakes, &all_ports, &bounds, mode);
            }
            // Geometry alone is not sufficient: destroyed or unpowered relay
            // ports are present in the ledger but do not form a live network.
            let live_silos = live_depot_silos(ctx, &live_intakes, &all_ports, &bounds)?;
            if live_silos.is_empty() {
                return Ok(json!({"ok":false,"stage":"connect_depot",
                    "reason":"补给站的实际物流网未覆盖发射井：请检查供电和缺失的指令平台"}));
            }
            let launch_silos: Vec<_> = live_silos.into_iter().map(|i| silos[i].clone()).collect();
            let pads = centers("landing", "cargo-landing-pad");
            let mut result = logistics.launch_platform_stage(
                name,
                args.p("layout").as_str().unwrap(),
                args.p("planet").as_str(),
                &launch_silos,
                &pads,
                json!({"ok":true,"linked":true,"added":0}),
                &ports,
            )?;
            if let Some(depot_mod) = depot {
                if let Some(q) = ensure_launch_platform_quotas(
                    ctx,
                    &depot_mod.id,
                    name,
                    args.p("layout").as_str().unwrap(),
                    &result,
                )? {
                    result["launch_quotas"] = q;
                }
            }
            if bus.is_some() {
                let waiting_starter = result["platform"]["state"] == "waiting_for_starter_pack";
                match share_launch_bus_taps(ctx, waiting_starter, None) {
                    Ok(shared) if shared > 0 || waiting_starter => {
                        result["shared_steel_taps"] = shared.into();
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let mut warnings = result.list_of("warnings").to_vec();
                        warnings.push(json!(format!("平台供料分流配置未完成：{error}")));
                        result["warnings"] = json!(warnings);
                    }
                }
            }
            if let Ok(Some(sync)) = sync_construction_tail(ctx, name, &result["status"]) {
                result["construction_tail_sync"] = sync;
            }
            Ok(result)
        }
        "set_schedule" => {
            let cleaned: Vec<_> = args
                .p("schedule")
                .as_array()
                .unwrap()
                .iter()
                .cloned()
                .map(|mut entry| {
                    entry.as_object_mut().unwrap().retain(|_, v| !v.is_null());
                    entry
                })
                .collect();
            let live_layout = logistics
                .platform_status(name, &[], &[])
                .ok()
                .and_then(|st| {
                    st.get("layout")
                        .and_then(Json::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            let refreshed_layout = live_layout.as_deref().and_then(|lay_name| {
                let data = ctx.data();
                crate::geometry::templates::platform::platform_layout(lay_name, &data).ok()
            });
            let refreshed_stores = refreshed_layout
                .as_ref()
                .map(|lay| lay.hub_stores())
                .filter(|s| !s.is_empty());
            let refreshed_throttle = refreshed_layout
                .as_ref()
                .and_then(|lay| lay.throttle_spec())
                .and_then(|th| {
                    let limit = th.get("limit_km_s")?.as_i64()?;
                    let mut out = json!({"limit_km_s": limit});
                    if let Some(combs) = th.get("combinators").and_then(Json::as_object) {
                        let mut c = crate::core::utils::Map::new();
                        if let Some(cp) = combs.get("cruise_period").and_then(Json::as_i64) {
                            c.insert("cruise_period".into(), json!(cp));
                        }
                        if let Some(dp) = combs.get("dock_period").and_then(Json::as_i64) {
                            c.insert("dock_period".into(), json!(dp));
                        }
                        if !c.is_empty() {
                            out["combinators"] = Json::Object(c);
                        }
                    }
                    Some(out)
                });
            let mut result = logistics.set_platform_schedule_with_stores(
                name,
                &json!(cleaned),
                args.p("paused").as_bool(),
                live_layout.as_deref(),
                refreshed_stores.as_ref(),
                refreshed_throttle.as_ref(),
            )?;
            sync_prepare_departure_hull_repair(ctx, name, None, &mut result);
            ensure_prepare_departure_silo_hub_supply(ctx, name, &mut result);
            crate::execution::silo_fuel::ensure_prepare_departure_silo_fuel(ctx, name, &mut result);
            Ok(result)
        }
        "setup_route" => {
            let from = args.p("from_planet").as_str().unwrap();
            let to = args.p("to_planet").as_str().unwrap();
            let src = from.trim().to_lowercase();
            let dst = to.trim().to_lowercase();
            let wait_ticks = args.p("wait_ticks").as_i64().unwrap();
            let route_items = parse_route_items(args.p("items"));
            let valid_route = !name.trim().is_empty()
                && VALID_PLANETS.contains(&src.as_str())
                && VALID_PLANETS.contains(&dst.as_str())
                && src != dst
                && !route_items.is_empty()
                && wait_ticks >= 0;
            let mut src_silos = Vec::new();
            let mut source_export = None;
            let mut source_robot_replenish = None;
            let mut replenish_src_robots = 0i64;
            let mut landing_unloaders = None;
            let mut replaced_stranded = None;
            let mut extra_warnings: Vec<String> = Vec::new();
            if valid_route {
                let mode = ctx.perception.build_policy().0;
                replaced_stranded = replace_stranded_platform_if_needed(
                    ctx,
                    name,
                    "nauvis",
                    args.p("layout_hint").as_str(),
                    mode,
                    900,
                    2000,
                )?;
                let (silos, src_summary, src_warns) =
                    ensure_route_source_export(ctx, &src, &route_items, mode)?;
                src_silos = silos;
                extra_warnings.extend(src_warns);
                source_export = Some(src_summary);
                let (rep_bots, rep_summary, rep_warns) =
                    ensure_source_silo_logistic_robots(ctx, &src, &dst, &src_silos, &route_items)?;
                replenish_src_robots = rep_bots;
                source_robot_replenish = rep_summary;
                extra_warnings.extend(rep_warns);
                let (dst_summary, dst_warns) =
                    ensure_route_landing_unloaders(ctx, &dst, &route_items, mode)?;
                extra_warnings.extend(dst_warns);
                landing_unloaders = Some(dst_summary);
            }
            let pads = district::store(ctx)?.with_snapshot(Some(to), |snap| {
                let mut out = Vec::new();
                for blob in snap.district_data.values() {
                    let Some(bus) = blob.get("bus_state") else { continue };
                    for key in ["modules", "detached"] {
                        let Some(mods) = bus.get(key).and_then(Json::as_array) else { continue };
                        for m in mods {
                            if m.get("kind").and_then(Json::as_str) != Some("landing") {
                                continue;
                            }
                            let Some(ents) = m.get("entities").and_then(Json::as_array) else { continue };
                            for e in ents {
                                if e.get("name").and_then(Json::as_str) == Some("cargo-landing-pad") {
                                    if let Some(c) = json_entity_center(e) {
                                        out.push(c);
                                    }
                                }
                            }
                        }
                    }
                }
                out
            })?;
            let mut result = logistics.setup_interplanetary_route_with_robot_replenish(
                name,
                from,
                to,
                args.p("items"),
                args.p("layout_hint").as_str(),
                wait_ticks,
                args.p("paused") == true,
                &pads,
                &src_silos,
                replenish_src_robots,
            )?;
            sync_prepare_departure_hull_repair(
                ctx,
                name,
                args.p("layout_hint").as_str(),
                &mut result,
            );
            ensure_prepare_departure_silo_hub_supply(ctx, name, &mut result);
            crate::execution::silo_fuel::ensure_prepare_departure_silo_fuel(ctx, name, &mut result);
            let robonet_failed = source_export
                .as_ref()
                .is_some_and(|s| s["robonet_link_ok"] == false);
            if let Some(rep) = replaced_stranded {
                result["replaced_stranded"] = json!(true);
                if rep["rebuilt_destroyed"] == true {
                    result["rebuilt_destroyed"] = json!(true);
                }
                result["stranded_replacement"] = rep;
            }
            if let Some(src_summary) = source_export {
                result["source_export"] = src_summary;
            }
            if let Some(rep_summary) = source_robot_replenish {
                result["source_robot_replenish"] = rep_summary;
            }
            if let Some(dst_summary) = landing_unloaders {
                result["landing_unloaders"] = dst_summary;
            }
            if !extra_warnings.is_empty() {
                let mut warnings = result.list_of("warnings").to_vec();
                for w in extra_warnings {
                    warnings.push(json!(w));
                }
                result["warnings"] = json!(warnings);
            }
            if robonet_failed {
                result["ok"] = json!(false);
                result["error"] = json!(format!(
                    "{src} 发射井出口物流网未能连通到含可用物流机器人的地表网络，请先排查供电或障碍后重试"
                ));
            }
            Ok(result)
        }
        "quotas" => quotas(ctx),
        "quota_add" => quota_add(
            ctx,
            args.p("module_id").as_str().unwrap(),
            args.p("n").as_i64().unwrap(),
        ),
        _ => unreachable!(),
    }
}

type Point = (f64, f64);

const ROCKET_CAPACITY_GRAMS: i64 = 1_000_000;

#[derive(Debug, PartialEq, Eq)]
enum TailSync {
    Clear {
        index: u64,
        group: String,
    },
    Set {
        index: u64,
        group: String,
        planet: String,
        #[cfg_attr(not(test), allow(dead_code))]
        items: BTreeMap<String, i64>,
        #[cfg_attr(not(test), allow(dead_code))]
        mdc: BTreeMap<String, i64>,
    },
}

/// Factorio 2.1.24's automatic construction section (`request_missing_construction_materials`)
/// never packs distinct item types into one rocket: it only auto-launches when a single item's
/// remaining deficit reaches at least 1.00t (1,000,000 weight). Multiple items each below 1.00t
/// stall forever even if their combined weight exceeds 1.00t. Synchronize a per-platform manual
/// logistic section (`fai:tail:<index>`) containing only per-item `<1.00t` remainders with
/// `minimum_delivery_count`, leaving any single item `>=1.00t` to native full-rocket delivery,
/// and remove the section as soon as no sub-ton remainders exist or the platform departs.
///
/// The actual write uses the dedicated `platform_tail_sync` RPC so Lua atomically re-verifies
/// `(name, index)` ownership, docked planet, `request_missing`, and live ghost/hub demand in
/// the same game tick rather than blindly writing stale items by display name.
fn plan_construction_tail_sync(name: &str, status: &Json) -> Option<TailSync> {
    if status["exists"] != true || status["hub"] != true || status["ai_owned"] != true {
        return None;
    }
    let index = status["index"].as_u64().filter(|&i| i > 0)?;
    let group = format!("fai:tail:{index}");
    let has_tail = status["has_tail_section"] == true;
    let valid_planet = status["location"]
        .as_str()
        .filter(|p| VALID_PLANETS.contains(p));
    let in_transit = status
        .get("connection")
        .and_then(Json::as_str)
        .is_some();
    if in_transit || valid_planet.is_none() || status["request_missing"] != true {
        return has_tail.then_some(TailSync::Clear { index, group });
    }
    let planet = valid_planet.unwrap();
    let ghost_items = status.get("ghost_items").and_then(Json::as_object);
    let ghost_weights = status.get("ghost_weights").and_then(Json::as_object);
    let hub_items = status.get("hub_items").and_then(Json::as_object);
    let mut items = BTreeMap::new();
    let mut mdc = BTreeMap::new();
    if let Some(ghosts) = ghost_items {
        for (item, cnt_val) in ghosts {
            let ghost_cnt = cnt_val.as_i64().unwrap_or(0);
            if ghost_cnt <= 0 {
                continue;
            }
            let hub_cnt = hub_items
                .and_then(|h| h.get(item))
                .and_then(Json::as_i64)
                .unwrap_or(0);
            let rem = ghost_cnt - hub_cnt;
            if rem <= 0 {
                continue;
            }
            let w = ghost_weights
                .and_then(|gw| gw.get(item))
                .and_then(Json::as_i64)
                .filter(|&w| w > 0)
                .unwrap_or_else(|| weight_kg(item).max(1) * 1000);
            let rem_weight = rem.saturating_mul(w);
            if rem_weight >= ROCKET_CAPACITY_GRAMS {
                continue;
            }
            let cap = (ROCKET_CAPACITY_GRAMS / w).max(1);
            items.insert(item.clone(), ghost_cnt);
            mdc.insert(item.clone(), rem.min(cap).max(1));
        }
    }
    if items.is_empty() {
        return has_tail.then_some(TailSync::Clear { index, group });
    }
    if has_tail {
        if let Some(cur) = status.get("tail_requests").and_then(Json::as_object) {
            let unchanged = cur.len() == items.len()
                && items.iter().all(|(k, &want_min)| {
                    cur.get(k).is_some_and(|entry| {
                        entry["min"].as_i64() == Some(want_min)
                            && entry["mdc"].as_i64() == mdc.get(k).copied()
                            && entry["from"].as_str() == Some(planet)
                    })
                });
            if unchanged {
                return None;
            }
        }
    } else {
        let silo_busy = status
            .list_of("silos")
            .iter()
            .any(|s| s["target"].as_str() == Some(name));
        if silo_busy {
            return None;
        }
    }
    Some(TailSync::Set {
        index,
        group,
        planet: planet.into(),
        items,
        mdc,
    })
}

fn sync_construction_tail(
    ctx: &LogisticsContext,
    name: &str,
    status: &Json,
) -> Result<Option<Json>> {
    let plan = match plan_construction_tail_sync(name, status) {
        None => return Ok(None),
        Some(plan) => plan,
    };
    let silos: Vec<[f64; 2]> = status
        .list_of("silos")
        .iter()
        .filter_map(|s| Some([s["x"].as_f64()?, s["y"].as_f64()?]))
        .collect();
    let surface = ctx.surface();
    let target_surface = status["location"]
        .as_str()
        .filter(|p| VALID_PLANETS.contains(p))
        .unwrap_or(&surface);
    // Distinct RCON command: an older bridge must fail closed instead of
    // mutating by display name via `platform_requests`.
    match plan {
        TailSync::Clear { index, group } => ctx
            .bridge()
            .call(
                "platform_tail_sync",
                json!({
                    "name": name,
                    "index": index,
                    "group": group,
                    "expected_action": "clear",
                    "surface": target_surface,
                    "silos": silos,
                }),
            )
            .map(Some),
        TailSync::Set {
            index,
            group,
            planet,
            ..
        } => ctx
            .bridge()
            .call(
                "platform_tail_sync",
                json!({
                    "name": name,
                    "index": index,
                    "group": group,
                    "expected_action": "set",
                    "expected_planet": planet,
                    "surface": planet,
                    "silos": silos,
                }),
            )
            .map(Some),
    }
}

fn starter_steel_taps(bus: &BusState) -> Vec<usize> {
    let steel: HashSet<_> = bus.lanes.iter()
        .filter(|lane| lane.item == "steel-plate")
        .map(|lane| lane.index)
        .collect();
    let consumers = |product: &str| {
        bus.modules.iter().filter(|module| module.info.get("product").and_then(Json::as_str) == Some(product))
            .map(|module| module.id.as_str()).collect::<HashSet<_>>()
    };
    let foundations = consumers("space-platform-foundation");
    let starter_packs = consumers(STARTER_PACK);
    // A priority drop for foundations can absorb all steel before the
    // starter pack's next drop. Keep both branches supplied during launch.
    bus.taps.iter().enumerate().filter(|(_, tap)| {
        !tap.share_output && steel.contains(&tap.lane) && foundations.contains(tap.module.as_str())
            && bus.taps.iter().any(|other| {
                other.lane == tap.lane && other.x > tap.x && starter_packs.contains(other.module.as_str())
            })
    }).map(|(index, _)| index).collect()
}

fn active_depot_plan(bus: &BusState) -> Option<&str> {
    bus.modules
        .iter()
        .rev()
        .find(|m| m.kind == "depot" && m.info.get("mall") != Some(&Json::Bool(true)))
        .and_then(|m| m.id.split_once(':').map(|(p, _)| p))
}

fn same_plan_prefix(module_id: &str, plan: Option<&str>) -> bool {
    match plan {
        Some(prefix) => module_id
            .split_once(':')
            .is_some_and(|(p, _)| p == prefix),
        None => true,
    }
}

fn module_product_name(m: &crate::geometry::bus_layout::ModuleRec) -> Option<&str> {
    m.info
        .get("product")
        .and_then(Json::as_str)
        .or_else(|| {
            m.info
                .get("quota")
                .and_then(|q| q.get("item"))
                .and_then(Json::as_str)
        })
        .or_else(|| m.entities.iter().find_map(|e| e.recipe.as_deref()))
}

fn missing_platform_items(status: &Json) -> HashSet<String> {
    let mut missing = HashSet::new();
    let hub = status.get("hub_items").and_then(Json::as_object);
    if let Some(ghosts) = status.get("ghost_items").and_then(Json::as_object) {
        for (item, cnt_val) in ghosts {
            let ghost_cnt = cnt_val.as_i64().unwrap_or(0);
            let hub_cnt = hub
                .and_then(|h| h.get(item))
                .and_then(Json::as_i64)
                .unwrap_or(0);
            if ghost_cnt > hub_cnt {
                missing.insert(item.clone());
            }
        }
    }
    if status["tile_ghosts"].as_u64().unwrap_or(0) > 0 {
        missing.insert("space-platform-foundation".into());
    }
    missing
}

/// Narrow legacy priority-splitter migration to the active depot plan's supply
/// chain: when `missing_items` is known (platform waiting on ghosts), target only
/// unshared same-plan taps directly upstream of modules producing those missing
/// items (and east of the lane's latest same-plan producer); otherwise target the
/// active depot plan's quota modules without touching unrelated earlier plans.
fn quota_shared_taps_scoped(
    bus: &BusState,
    missing_items: Option<&HashSet<String>>,
) -> Vec<usize> {
    let active_depot_id = bus
        .modules
        .iter()
        .rev()
        .find(|m| m.kind == "depot" && m.info.get("mall") != Some(&Json::Bool(true)))
        .map(|m| m.id.as_str());
    let active_plan = active_depot_plan(bus);
    let unkeyed: HashMap<i64, &str> = bus
        .lanes
        .iter()
        .filter(|lane| !lane.has_key())
        .map(|lane| (lane.index, lane.item.as_str()))
        .collect();
    let keyed: HashMap<i64, &str> = bus
        .lanes
        .iter()
        .filter(|lane| lane.has_key())
        .map(|lane| (lane.index, lane.item.as_str()))
        .collect();
    let quota_mods: HashSet<&str> = bus
        .modules
        .iter()
        .filter(|m| {
            same_plan_prefix(&m.id, active_plan)
                && m.info.get("quota").is_some_and(Json::is_object)
        })
        .map(|m| m.id.as_str())
        .collect();
    let seed_mods: HashSet<&str> = match missing_items.filter(|items| !items.is_empty()) {
        Some(missing) => bus
            .modules
            .iter()
            .filter(|m| {
                same_plan_prefix(&m.id, active_plan)
                    && module_product_name(m).is_some_and(|item| missing.contains(item))
            })
            .map(|m| m.id.as_str())
            .collect(),
        None => quota_mods.clone(),
    };
    let mut selected = BTreeSet::new();
    if !seed_mods.is_empty() {
        for consumer in &bus.taps {
            if !seed_mods.contains(consumer.module.as_str()) {
                continue;
            }
            let Some(&lane_item) = unkeyed.get(&consumer.lane) else {
                continue;
            };
            let latest_producer_x = bus
                .modules
                .iter()
                .filter(|m| {
                    same_plan_prefix(&m.id, active_plan)
                        && module_product_name(m) == Some(lane_item)
                        && m.x < consumer.x
                })
                .map(|m| m.x)
                .max();
            for (index, up) in bus.taps.iter().enumerate() {
                if !up.share_output
                    && up.lane == consumer.lane
                    && up.x < consumer.x
                    && same_plan_prefix(&up.module, active_plan)
                    && latest_producer_x.is_none_or(|px| up.x >= px)
                {
                    selected.insert(index);
                }
            }
        }
        for (index, tap) in bus.taps.iter().enumerate() {
            if !tap.share_output
                && unkeyed.contains_key(&tap.lane)
                && quota_mods.contains(tap.module.as_str())
                && seed_mods.contains(tap.module.as_str())
                && bus.taps.iter().any(|other| {
                    other.lane == tap.lane
                        && other.x > tap.x
                        && same_plan_prefix(&other.module, active_plan)
                })
            {
                selected.insert(index);
            }
        }
    }
    // A keyed depot lane that also feeds upstream intermediate recipes (e.g.
    // transport-belt -> splitter/underground-belt -> depot) must not let those
    // upstream priority splitters swallow hundreds of items before depot intake.
    if let Some(depot_id) = active_depot_id {
        for depot_tap in bus.taps.iter().filter(|t| t.module == depot_id) {
            let Some(&lane_item) = keyed.get(&depot_tap.lane) else {
                continue;
            };
            if let Some(missing) = missing_items.filter(|items| !items.is_empty()) {
                if !missing.contains(lane_item) {
                    continue;
                }
            }
            for (index, up) in bus.taps.iter().enumerate() {
                if !up.share_output
                    && up.lane == depot_tap.lane
                    && up.x < depot_tap.x
                    && up.module != depot_id
                    && same_plan_prefix(&up.module, active_plan)
                {
                    selected.insert(index);
                }
            }
        }
    }
    let north_mods: HashSet<&str> = bus
        .detached
        .iter()
        .filter(|m| m.info.get("north_tap_groups").is_some())
        .map(|m| m.id.as_str())
        .collect();
    selected
        .into_iter()
        .filter(|&index| !north_mods.contains(bus.taps[index].module.as_str()))
        .collect()
}

#[cfg_attr(not(test), allow(dead_code))]
fn quota_shared_taps(bus: &BusState) -> Vec<usize> {
    quota_shared_taps_scoped(bus, None)
}

/// Caller must hold the per-surface game mutation lock. Reads `district_data`
/// and `bus_state` from the same live snapshot inside the lock so concurrent
/// commits by other writers can never be overwritten with a stale pre-lock bus.
fn share_launch_bus_taps(
    ctx: &LogisticsContext,
    include_starter_steel: bool,
    missing_items: Option<&HashSet<String>>,
) -> Result<usize> {
    let surface = ctx.surface();
    let district_id = ctx.active_district_id();
    let store = district::store(ctx)?;
    let old = store
        .with_snapshot(Some(&surface), |snapshot| {
            snapshot.district_data.get(&district_id).cloned()
        })?
        .ok_or_else(|| Error::Command("找不到发射补给站所属的总线登记".into()))?;
    let bus: BusState = serde_json::from_value(
        old.get("bus_state")
            .cloned()
            .ok_or_else(|| Error::Command("工业区账本缺少 bus_state".into()))?,
    )?;
    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    if include_starter_steel {
        for index in starter_steel_taps(&bus) {
            if seen.insert(index) {
                targets.push(index);
            }
        }
    }
    for index in quota_shared_taps_scoped(&bus, missing_items) {
        if seen.insert(index) {
            targets.push(index);
        }
    }
    if targets.is_empty() {
        return Ok(0);
    }
    let (_, protected) = ctx.zones()?;
    let data = ctx.data();
    let mut splitters = Vec::new();
    let mut revised = bus.clone();
    for index in &targets {
        let tap = &bus.taps[*index];
        let structure = tap_structure(&bus.geom(), &data, tap.lane, tap.x)?;
        let splitter = &structure.entities[0];
        if splitter
            .tiles()
            .any(|tile| crate::logistics::base::is_tile_in_boxes(tile, &protected))
        {
            return Err(Error::Command("发射供料分流器位于保护区域".into()));
        }
        let (x, y) = splitter.center();
        splitters.push(json!({"name":splitter.name,"position":{"x":x,"y":y},"direction":splitter.d}));
        revised.taps[*index].share_output = true;
    }
    let changed = ctx
        .bridge()
        .call("share_bus_splitters", json!({"surface":surface,"splitters":splitters}))?;
    if changed["shared"].as_u64() != Some(targets.len() as u64) {
        return Err(Error::Command("游戏未确认发射供料分流器的配置".into()));
    }
    let mut district_data = old.clone();
    district_data["bus_state"] = serde_json::to_value(revised)?;
    let mut tx = WorldTransaction::new("share-launch-bus-taps");
    tx.expected_district_data.insert(district_id.clone(), Some(old));
    tx.district_data_updates.insert(district_id, district_data);
    store.commit(&tx, Some(&surface))?;
    Ok(targets.len())
}

fn depot_intake(entity: &Entity) -> Option<Point> {
    (entity.name == ROBOPORT && entity.role != "robonet").then(|| entity.center())
}

fn probe_network(ctx: &LogisticsContext, ports: &[Point]) -> Result<Json> {
    ctx.bridge().call("platform_network", json!({"surface":ctx.surface(),"roboports":ports}))
}

fn depot_component(seed: &[Point], candidates: &[Point]) -> Vec<Point> {
    let mut component = seed.to_vec();
    let mut seen = vec![false; candidates.len()];
    let mut i = 0;
    while let Some(&port) = component.get(i) {
        for (j, &candidate) in candidates.iter().enumerate() {
            if !seen[j] && linked(port, candidate, ROBOPORT_LINK as f64) {
                seen[j] = true;
                if !component.contains(&candidate) {
                    component.push(candidate);
                }
            }
        }
        i += 1;
    }
    component
}

fn covers_silo(port: Point, silos: &[FBox]) -> bool {
    silos
        .iter()
        .any(|&b| covers(port, b, ROBOPORT_RANGE as f64))
}

fn depot_reaches_silo(seed: &[Point], candidates: &[Point], silos: &[FBox]) -> bool {
    depot_component(seed, candidates)
        .into_iter()
        .any(|p| covers_silo(p, silos))
}

fn depot_link_anchors(from: &[Point], joins: &[Point], silos: &[FBox]) -> Option<(Point, Point, FBox)> {
    let middle = |b: FBox| ((b.0 + b.2) / 2.0, (b.1 + b.3) / 2.0);
    let distance = |a: Point, b: Point| (a.0 - b.0).hypot(a.1 - b.1);
    let targets: Vec<_> = silos.iter().copied().map(middle).chain(joins.iter().copied()).collect();
    let (start, end) = from.iter().copied()
        .flat_map(|p| targets.iter().copied().map(move |q| (p, q)))
        .min_by(|&(p, q), &(r, s)| distance(p, q).total_cmp(&distance(r, s)))?;
    let goal = silos.iter().copied()
        .min_by(|&a, &b| distance(start, middle(a)).total_cmp(&distance(start, middle(b))))?;
    Some((start, end, goal))
}

// A single probe can be the depot port itself; two probes must be deduplicated
// by the bridge as members of one network, not returned as two network rows.
fn one_live_network(rows: &Json, probes: usize) -> bool {
    match crate::core::utils::lua_list(rows) {
        [row] => row["cells"]
            .as_u64()
            .is_some_and(|cells| probes > 0 && cells >= probes as u64),
        _ => false,
    }
}

fn live_depot_silos(
    ctx: &LogisticsContext,
    seed: &[Point],
    candidates: &[Point],
    silos: &[FBox],
) -> Result<Vec<usize>> {
    let mut available = vec![false; silos.len()];
    for end in depot_component(seed, candidates) {
        let served: Vec<_> = silos
            .iter()
            .enumerate()
            .filter(|&(i, &b)| !available[i] && covers(end, b, ROBOPORT_RANGE as f64))
            .map(|(i, _)| i)
            .collect();
        if served.is_empty() {
            continue;
        }
        for &start in seed {
            // Lua reports each live network once and explicitly returns a row
            // for each missing or disconnected roboport.
            let probes = if start == end {
                vec![start]
            } else {
                vec![start, end]
            };
            let rows = probe_network(ctx, &probes)?;
            if one_live_network(&rows, probes.len()) {
                for &i in &served {
                    available[i] = true;
                }
                break;
            }
        }
    }
    Ok(available
        .into_iter()
        .enumerate()
        .filter_map(|(i, live)| live.then_some(i))
        .collect())
}

fn depot_link_conflict_tiles(
    cand: &[Entity],
    probe: &Json,
    fill_route: bool,
) -> HashSet<crate::core::Tile> {
    let mut out = HashSet::new();
    for row in probe.list_of("conflicts") {
        if fill_route && matches!(row["reason"].as_str(), Some("water" | "meltable")) {
            continue;
        }
        if let Some(idx) = row["i"].as_u64().and_then(|v| v.checked_sub(1)) {
            if let Some(ent) = cand.get(idx as usize) {
                out.extend(ent.tiles());
            }
        }
        if let Some((ax, ay)) = row["at"]["x"].as_f64().zip(row["at"]["y"].as_f64()) {
            let (tx, ty) = (ax.floor() as i64, ay.floor() as i64);
            for dy in -1..=1 {
                for dx in -1..=1 {
                    out.insert((tx + dx, ty + dy));
                }
            }
        }
    }
    out
}

fn connect_depot(
    ctx: &LogisticsContext,
    depot: &str,
    latest: &[Point],
    all: &[Point],
    silos: &[FBox],
    mode: BuildMode,
) -> Result<Json> {
    if mode == BuildMode::Ghost {
        return Ok(
            json!({"ok":false,"stage":"connect_depot","reason":"要先建成补给站物流网；仅放虚影不能发射"}),
        );
    }
    let surface = ctx.surface();
    let district_id = ctx.active_district_id();
    let store = district::store(ctx)?;
    let key = serde_json::to_vec(&(&district_id, depot))?;
    let id = format!("depot-link-{:x}", Sha256::digest(key));
    let mut recorded = store.with_snapshot(Some(&surface), |s| s.plans.get(&id).cloned())?;
    if let Some(plan) = &recorded {
        let step = plan
            .plan
            .steps
            .first()
            .ok_or_else(|| Error::Command("补给站物流网计划缺少施工步骤".into()))?;
        if matches!(step.status.as_str(), "failed" | "done" | "skipped") {
            return Ok(json!({"ok":false,"stage":"connect_depot","plan":id,
                "reason":"请先核对上一次施工和账本，再重试补给站联网",
                "state":step.status,"job":step.job,"note":step.note}));
        }
    } else {
        let from = depot_component(latest, all);
        let to: Vec<_> = all
            .iter()
            .copied()
            .filter(|&p| covers_silo(p, silos))
            .collect();
        let joins = depot_component(&to, all);
        // An existing silo network can reach far beyond the silo itself.
        // Bound the scan by the gap to the network, not by its total length.
        let Some((start, end, goal)) = depot_link_anchors(&from, &joins, silos) else {
            return Err(Error::Command("需要补给站和发射井才能连接物流网".into()));
        };
        const PAD: i64 = 128;
        let x0 = (start.0.min(end.0).floor() as i64) - PAD;
        let y0 = (start.1.min(end.1).floor() as i64) - PAD;
        let x1 = (start.0.max(end.0).ceil() as i64) + PAD;
        let y1 = (start.1.max(end.1).ceil() as i64) + PAD;
        if x1 - x0 > 4096 || y1 - y0 > 4096 {
            return Ok(
                json!({"ok":false,"stage":"connect_depot","reason":"补给站离发射井太远，无法一次自动联网"}),
            );
        }
        let grid = ctx.scan_grid(x0, y0, x1, y1)?;
        let banned = ctx.zones()?.1;
        let mut blocked: HashSet<_> = grid
            .blocked_tiles(ctx.s_margin(), None)
            .into_iter()
            .collect();
        for x in x0..x1 {
            for y in y0..y1 {
                if crate::logistics::base::is_tile_in_boxes((x, y), &banned) {
                    blocked.insert((x, y));
                }
            }
        }
        let data = ctx.data();
        let view = ctx
            .bridge()
            .call("pole_networks", json!({"surface":surface}))?;
        let live: Vec<_> = view
            .list_of("networks")
            .iter()
            .filter(|net| net["gen_ready"].as_u64().is_some_and(|count| count > 0))
            .flat_map(|net| net.list_of("poles").iter())
            .filter_map(|p| Some((p[0].as_f64()?, p[1].as_f64()?)))
            .collect();
        let poles: Vec<_> = ctx
            .bus_entities(None)
            .into_iter()
            .filter(|e| data.poles.contains_key(&e.name) && live.contains(&e.center()))
            .collect();
        let (pole, bridge_pole) = choose_robonet_poles(ctx, &data);
        // Only join relays within the scanned corridor.
        let joins: Vec<_> = joins
            .into_iter()
            .filter(|&(x, y)| x >= x0 as f64 && x < x1 as f64 && y >= y0 as f64 && y < y1 as f64)
            .collect();
        let scan_bounds = Some((x0, y0, x1, y1));
        let find = |obstacles: &HashSet<_>, search| -> Result<_> {
            Ok(roboport_chain_ex(
                &data,
                obstacles,
                &poles,
                start,
                goal,
                &pole,
                bridge_pole,
                search,
                96,
                &joins,
                scan_bounds,
            )?
            .filter(|chain| {
                !chain.is_empty()
                    && chain.iter().all(|e| {
                        e.tiles()
                            .all(|(x, y)| x >= x0 && x < x1 && y >= y0 && y < y1)
                    })
            }))
        };
        let mut chain = find(&blocked, 24)?;
        let mut fill_route = false;
        let allow_water_fill = mode == BuildMode::Instant
            && ctx.tech().recipe_enabled("landfill")
            && matches!(
                crate::rules::surface_ctx::canonical_planet(&surface).as_str(),
                "nauvis" | "gleba"
            );
        let fill_zone = if allow_water_fill {
            store
                .with_snapshot(Some(&surface), |snapshot| {
                    snapshot.spatial.districts.get(&district_id).map(|row| row.bounds)
                })?
                .map(|lease| lease.expanded(PAD))
        } else {
            None
        };
        let mut water_unblocked = false;
        let mut hard_blocked: HashSet<crate::core::Tile> = HashSet::new();
        let unblock_water = |blocked: &mut HashSet<crate::core::Tile>,
                             hard: &HashSet<crate::core::Tile>,
                             unblocked: &mut bool| {
            if *unblocked {
                return false;
            }
            if let Some(zone) = fill_zone {
                let margin = ctx.s_margin().max(2);
                blocked.retain(|&tile| {
                    hard.contains(&tile)
                        || !zone.contains_tile(tile)
                        || !is_liquid_char(grid.at_char(tile))
                        || crate::execution::terrain::protected_tile(&grid, &banned, tile, margin)
                });
                *unblocked = true;
                true
            } else {
                false
            }
        };
        if chain.is_none() && unblock_water(&mut blocked, &hard_blocked, &mut water_unblocked) {
            chain = find(&blocked, 24)?;
            fill_route = chain.is_some();
        }
        // Verify candidate roboport chain against Factorio's physical check_placement
        // (rotated cliffs or uncached obstacles) before persisting the depot-link plan.
        let mut verified = None;
        for _attempt in 0..4 {
            let Some(cand) = chain.take() else {
                break;
            };
            let probe = ctx.bridge().call(
                "check_placement",
                json!({
                    "surface": surface,
                    "mode": mode.as_str(),
                    "entities": ctx.to_specs(&cand),
                    "atomic": true,
                }),
            )?;
            let bad_tiles = depot_link_conflict_tiles(&cand, &probe, fill_route);
            if bad_tiles.is_empty() && probe["preflight"]["exists"].as_u64().unwrap_or(0) == 0 {
                verified = Some(cand);
                break;
            }
            let before = blocked.len();
            hard_blocked.extend(bad_tiles.iter().copied());
            blocked.extend(bad_tiles);
            if blocked.len() == before {
                verified = Some(cand);
                break;
            }
            chain = find(&blocked, 24)?;
            if chain.is_none() && unblock_water(&mut blocked, &hard_blocked, &mut water_unblocked) {
                chain = find(&blocked, 24)?;
                fill_route = chain.is_some();
            }
        }
        let Some(chain) = verified else {
            return Ok(
                json!({"ok":false,"stage":"connect_depot","reason":"扫描范围内没找到可供电且能施工的指令平台链"}),
            );
        };
        let mut plan = Plan::new(&id, "depot-link", 0.0);
        plan.district_id = district_id;
        let mut step = PlanStep::new("link", "robonet", "将补给站物流网连到发射井");
        step.params.insert("depot".into(), json!(depot));
        step.params.insert("allow_landfill".into(), json!(fill_route));
        step.params
            .insert("entities".into(), serde_json::to_value(chain)?);
        plan.steps.push(step);
        let snap = store.save_plan(&plan, Some(&surface), "pending")?;
        recorded = snap.plans.get(&id).cloned();
    }
    let recorded = recorded.ok_or_else(|| Error::Command("找不到已保存的补给站联网计划".into()))?;
    let progress = plan_run::run_locked(
        ctx,
        recorded,
        plan_run::Options {
            mode: Some(mode),
            max_steps: 1,
            wait: false,
            timeout: 60.0,
        },
    )?;
    // Always wait for another request to re-read both bus and live game state
    // before sending a platform-create command, including instant construction.
    Ok(
        json!({"ok":false,"stage":"connect_depot","plan":id,"construction":progress,
        "reason":"请再次调用发射，确认物流网实际连通后才会创建平台"}),
    )
}

fn parse_route_items(items: &Json) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    let Some(obj) = items.as_object() else {
        return out;
    };
    for (k, v) in obj {
        let key = k.trim();
        if key.is_empty() {
            return BTreeMap::new();
        }
        let n = match v {
            Json::Number(_) => crate::core::utils::as_f64(v).map(|f| f.trunc() as i64),
            Json::String(s) => s.trim().parse::<i64>().ok(),
            Json::Bool(b) => Some(*b as i64),
            _ => None,
        };
        let Some(n) = n.filter(|&n| n > 0) else {
            return BTreeMap::new();
        };
        out.insert(key.to_string(), n);
    }
    out
}

fn short_hash(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    let hex = format!("{:x}", h.finalize());
    hex[..12].to_string()
}

fn exported_items_on_bus(bus: &BusState) -> HashSet<String> {
    let mut exported = HashSet::new();
    for m in &bus.modules {
        if m.kind != "export_depot" {
            continue;
        }
        if let Some(arr) = m.info.get("export_items").and_then(Json::as_array) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    exported.insert(s.to_string());
                }
            }
        }
        for p in &m.ports {
            if p.kind == "in" && p.items.len() == 1 {
                exported.insert(p.items[0].clone());
            }
        }
    }
    exported
}

fn near_point(a: Point, b: Point) -> bool {
    (a.0 - b.0).abs() <= 0.5 && (a.1 - b.1).abs() <= 0.5
}

fn choose_robonet_poles(
    ctx: &LogisticsContext,
    data: &crate::rules::gamedata::GameData,
) -> (String, Option<&'static str>) {
    let pole = if ctx.tech().entity_enabled("medium-electric-pole", data)
        && data.poles.contains_key("medium-electric-pole")
    {
        "medium-electric-pole".to_owned()
    } else {
        ctx.tech().best("pole", data, None)
    };
    let bridge_pole = (ctx.tech().entity_enabled("big-electric-pole", data)
        && data.poles.contains_key("big-electric-pole"))
    .then_some("big-electric-pole");
    (pole, bridge_pole)
}

fn pick_robonet_target(
    ctx: &LogisticsContext,
    surface: &str,
    seed: Point,
    external_ports: &[Point],
) -> Option<Point> {
    if external_ports.is_empty() {
        return None;
    }
    let mut sorted = external_ports.to_vec();
    sorted.sort_by(|a, b| {
        let da = (a.0 - seed.0).hypot(a.1 - seed.1);
        let db = (b.0 - seed.0).hypot(b.1 - seed.1);
        da.total_cmp(&db)
    });
    let coords: Vec<[f64; 2]> = sorted.iter().map(|&(x, y)| [x, y]).collect();
    if let Ok(val) = ctx
        .bridge()
        .call("platform_network", json!({"surface": surface, "roboports": coords}))
    {
        for row in crate::core::utils::lua_list(&val) {
            if row["robots"].as_u64().is_some_and(|n| n > 0) {
                if let (Some(rx), Some(ry)) = (row["x"].as_f64(), row["y"].as_f64()) {
                    if let Some(&matched) = sorted.iter().find(|&&p| near_point(p, (rx, ry))) {
                        return Some(matched);
                    }
                    return Some((rx, ry));
                }
            }
        }
    }
    sorted.first().copied()
}

/// On Fulgora, attach one `lightning-rod` beside each newly planned relay `roboport`
/// in `chain` that is not already covered by an existing or newly added lightning rod
/// or collector. Placed strictly inside `bounds`, outside `blocked` and `chain`
/// footprints, so rods flow through the same `check_placement` + `build` pipeline.
fn attach_fulgora_relay_lightning_rods(
    ctx: &LogisticsContext,
    data: &crate::rules::gamedata::GameData,
    surface: &str,
    chain: &mut Vec<Entity>,
    blocked: &HashSet<(i64, i64)>,
    bounds: (i64, i64, i64, i64),
) -> Result<usize> {
    if crate::rules::surface_ctx::canonical_planet(surface) != "fulgora"
        || !ctx.tech().entity_enabled("lightning-rod", data)
    {
        return Ok(0);
    }
    let (x0, y0, x1, y1) = bounds;
    let mut protectors: Vec<(Point, f64)> = Vec::new();
    let store = district::store(ctx)?;
    let asset_prot = store.with_snapshot(Some(surface), |snap| {
        snap.assets
            .assets
            .values()
            .filter(|a| a.owner == "ai" && matches!(a.name.as_str(), "lightning-rod" | "lightning-collector"))
            .map(|a| {
                let r = if a.name == "lightning-collector" { 22.0 } else { 12.0 };
                ((a.x as f64 + a.w as f64 / 2.0, a.y as f64 + a.h as f64 / 2.0), r)
            })
            .collect::<Vec<_>>()
    })?;
    protectors.extend(asset_prot);
    for e in ctx.bus_entities(None) {
        if matches!(e.name.as_str(), "lightning-rod" | "lightning-collector") {
            let r = if e.name == "lightning-collector" { 22.0 } else { 12.0 };
            protectors.push((e.center(), r));
        }
    }
    let mut occupied: HashSet<(i64, i64)> = HashSet::new();
    let mut roboports: Vec<(i64, i64, i64, i64)> = Vec::new();
    for e in chain.iter() {
        occupied.extend(e.tiles());
        if e.name == ROBOPORT {
            roboports.push((e.x, e.y, e.w, e.h));
        } else if matches!(e.name.as_str(), "lightning-rod" | "lightning-collector") {
            let r = if e.name == "lightning-collector" { 22.0 } else { 12.0 };
            protectors.push((e.center(), r));
        }
    }
    let mut added: Vec<Entity> = Vec::new();
    for (rx, ry, rw, rh) in roboports {
        let rcx = rx as f64 + rw as f64 / 2.0;
        let rcy = ry as f64 + rh as f64 / 2.0;
        if protectors
            .iter()
            .any(|&(pc, rad)| (rcx - pc.0).hypot(rcy - pc.1) <= rad)
        {
            continue;
        }
        let mut cands: Vec<(f64, i64, i64)> = Vec::new();
        for tx in (rx - 6)..=(rx + rw + 5) {
            if tx < x0 || tx >= x1 {
                continue;
            }
            for ty in (ry - 6)..=(ry + rh + 5) {
                if ty < y0 || ty >= y1 {
                    continue;
                }
                if blocked.contains(&(tx, ty)) || occupied.contains(&(tx, ty)) {
                    continue;
                }
                let d = (tx as f64 + 0.5 - rcx).hypot(ty as f64 + 0.5 - rcy);
                if d <= 12.0 {
                    cands.push((d, tx, ty));
                }
            }
        }
        cands.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| (a.1, a.2).cmp(&(b.1, b.2))));
        if let Some((_, tx, ty)) = cands.first().copied() {
            let rod = crate::geometry::templates::base::make(data, "lightning-rod", tx, ty, N)?
                .role("robonet");
            occupied.extend(rod.tiles());
            protectors.push((rod.center(), 12.0));
            added.push(rod);
        }
    }
    let count = added.len();
    chain.extend(added);
    Ok(count)
}

#[allow(clippy::too_many_arguments)]
fn link_export_roboports(
    ctx: &LogisticsContext,
    depot_id: &str,
    seeds: &[Point],
    all_ports: &[Point],
    target_boxes: &[FBox],
    extra_joins: &[Point],
    mode: BuildMode,
    tag: &str,
) -> Result<(bool, Option<String>)> {
    link_export_roboports_with_keepout(
        ctx,
        depot_id,
        seeds,
        all_ports,
        target_boxes,
        extra_joins,
        0,
        false,
        mode,
        tag,
    )
}

#[allow(clippy::too_many_arguments)]
fn link_export_roboports_with_keepout(
    ctx: &LogisticsContext,
    depot_id: &str,
    seeds: &[Point],
    all_ports: &[Point],
    target_boxes: &[FBox],
    extra_joins: &[Point],
    target_keepout_pad: i64,
    standalone: bool,
    mode: BuildMode,
    tag: &str,
) -> Result<(bool, Option<String>)> {
    if mode == BuildMode::Ghost {
        return Ok((false, Some(format!("虚影模式下跳过 {depot_id} 的 {tag} 物流网串联"))));
    }
    let surface = ctx.surface();
    let district_id = ctx.active_district_id();
    let store = district::store(ctx)?;
    let from = depot_component(seeds, all_ports);
    let mut joins: Vec<Point> = all_ports
        .iter()
        .copied()
        .filter(|&p| covers_silo(p, target_boxes))
        .collect();
    for &p in extra_joins {
        if !joins.iter().any(|&q| near_point(p, q)) {
            joins.push(p);
        }
    }
    let joins = depot_component(&joins, all_ports);
    let Some((start, end, goal)) = depot_link_anchors(&from, &joins, target_boxes) else {
        return Ok((false, Some(format!("{depot_id} 缺少 {tag} 目标，跳过物流网串联"))));
    };
    const PAD: i64 = 128;
    let x0 = (start.0.min(end.0).floor() as i64) - PAD;
    let y0 = (start.1.min(end.1).floor() as i64) - PAD;
    let x1 = (start.0.max(end.0).ceil() as i64) + PAD;
    let y1 = (start.1.max(end.1).ceil() as i64) + PAD;
    if x1 - x0 > 4096 || y1 - y0 > 4096 {
        return Ok((
            false,
            Some(format!(
                "{depot_id} 距 {tag} 目标过远（{}×{}），无法自动串联物流网",
                x1 - x0,
                y1 - y0
            )),
        ));
    }
    let grid = ctx.scan_grid(x0, y0, x1, y1)?;
    let banned = ctx.zones()?.1;
    let mut blocked: HashSet<_> = grid
        .blocked_tiles(ctx.s_margin(), None)
        .into_iter()
        .collect();
    let margin = ctx.s_margin();
    let ledger_human = store.with_snapshot(Some(&surface), |snap| {
        snap.assets.player_tiles.clone()
    })?;
    for (hx, hy) in ledger_human {
        for dy in -margin..=margin {
            for dx in -margin..=margin {
                let t = (hx + dx, hy + dy);
                if t.0 >= x0 && t.0 < x1 && t.1 >= y0 && t.1 < y1 {
                    blocked.insert(t);
                }
            }
        }
    }
    for x in x0..x1 {
        for y in y0..y1 {
            if crate::logistics::base::is_tile_in_boxes((x, y), &banned) {
                blocked.insert((x, y));
            }
        }
    }
    let mut target_keepout: HashSet<(i64, i64)> = HashSet::new();
    if target_keepout_pad > 0 {
        for &(tx0, ty0, tx1, ty1) in target_boxes {
            let kx0 = (tx0.floor() as i64 - target_keepout_pad).max(x0);
            let ky0 = (ty0.floor() as i64 - target_keepout_pad).max(y0);
            let kx1 = (tx1.ceil() as i64 + target_keepout_pad).min(x1 - 1);
            let ky1 = (ty1.ceil() as i64 + target_keepout_pad).min(y1 - 1);
            for x in kx0..=kx1 {
                for y in ky0..=ky1 {
                    target_keepout.insert((x, y));
                    blocked.insert((x, y));
                }
            }
        }
    }
    let data = ctx.data();
    let view = ctx
        .bridge()
        .call("pole_networks", json!({"surface": surface}))?;
    let live: Vec<Point> = view
        .list_of("networks")
        .iter()
        .filter(|net| net["gen_ready"].as_u64().is_some_and(|count| count > 0))
        .flat_map(|net| net.list_of("poles").iter())
        .filter_map(|p| Some((p[0].as_f64()?, p[1].as_f64()?)))
        .collect();
    let mut seen_poles: HashSet<(String, i64, i64)> = HashSet::new();
    let mut poles: Vec<Entity> = Vec::new();
    for e in ctx.bus_entities(None) {
        if data.poles.contains_key(&e.name)
            && live.iter().any(|&lp| near_point(lp, e.center()))
            && seen_poles.insert((e.name.clone(), e.x, e.y))
        {
            poles.push(e);
        }
    }
    let asset_poles = store.with_snapshot(Some(&surface), |snap| {
        snap.assets
            .assets
            .values()
            .filter(|a| a.owner == "ai" && data.poles.contains_key(&a.name))
            .map(|a| Entity::new(&a.name, a.x, a.y, a.w, a.h, 0))
            .collect::<Vec<_>>()
    })?;
    for e in asset_poles {
        if live.iter().any(|&lp| near_point(lp, e.center()))
            && seen_poles.insert((e.name.clone(), e.x, e.y))
        {
            poles.push(e);
        }
    }
    for &lp in &live {
        let half_x = (lp.0 - lp.0.floor() - 0.5).abs() < 0.25;
        let half_y = (lp.1 - lp.1.floor() - 0.5).abs() < 0.25;
        if half_x
            && half_y
            && lp.0 >= x0 as f64
            && lp.0 < x1 as f64
            && lp.1 >= y0 as f64
            && lp.1 < y1 as f64
            && !poles.iter().any(|p| near_point(lp, p.center()))
        {
            let tx = lp.0.floor() as i64;
            let ty = lp.1.floor() as i64;
            if seen_poles.insert(("small-electric-pole".to_owned(), tx, ty)) {
                poles.push(Entity::new("small-electric-pole", tx, ty, 1, 1, 0));
            }
        }
    }
    let (pole, bridge_pole) = choose_robonet_poles(ctx, &data);
    let joins: Vec<_> = joins
        .into_iter()
        .filter(|&(x, y)| x >= x0 as f64 && x < x1 as f64 && y >= y0 as f64 && y < y1 as f64)
        .collect();
    let scan_bounds = Some((x0, y0, x1, y1));
    let find = |obstacles: &HashSet<_>, search| -> Result<_> {
        Ok(roboport_chain_ex(
            &data,
            obstacles,
            &poles,
            start,
            goal,
            &pole,
            bridge_pole,
            search,
            96,
            &joins,
            scan_bounds,
        )?
        .filter(|chain| {
            chain.iter().all(|e| {
                e.tiles()
                    .all(|(x, y)| x >= x0 && x < x1 && y >= y0 && y < y1)
            })
        }))
    };
    let mut chain = find(&blocked, 24)?;
    let mut fill_route = false;
    let planet = crate::rules::surface_ctx::canonical_planet(&surface);
    let can_fill = match planet.as_str() {
        "nauvis" | "gleba" => ctx.tech().recipe_enabled("landfill"),
        "aquilo" => ctx.tech().recipe_enabled("concrete") && ctx.tech().recipe_enabled("ice-platform"),
        _ => false,
    };
    if chain.is_none() && mode == BuildMode::Instant && can_fill {
        let margin = ctx.s_margin().max(2);
        blocked.retain(|&tile| {
            target_keepout.contains(&tile)
                || !is_liquid_char(grid.at_char(tile))
                || crate::execution::terrain::protected_tile(&grid, &banned, tile, margin)
        });
        chain = find(&blocked, 24)?;
        fill_route = chain.is_some();
    }
    let Some(mut chain) = chain else {
        return Ok((
            false,
            Some(format!(
                "{surface} 扫描范围内未找到从 {depot_id} 到 {tag} 的可供电指令平台链"
            )),
        ));
    };
    if chain.is_empty() {
        return Ok((true, None));
    }
    if planet == "fulgora" {
        attach_fulgora_relay_lightning_rods(ctx, &data, &surface, &mut chain, &blocked, (x0, y0, x1, y1))?;
    }
    if !fill_route {
        for _ in 0..8 {
            let check = ctx.bridge().call(
                "check_placement",
                json!({
                    "surface": surface,
                    "mode": mode.as_str(),
                    "entities": ctx.to_specs(&chain),
                }),
            )?;
            let conflict = check["preflight"]["conflict"].as_u64().unwrap_or(0);
            let pblock = check["preflight"]["player_block"].as_u64().unwrap_or(0);
            if conflict == 0 && pblock == 0 {
                break;
            }
            let mut added = false;
            for row in check.list_of("conflicts") {
                if let Some(idx) = row["i"].as_u64().and_then(|v| v.checked_sub(1)).map(|v| v as usize) {
                    if let Some(ent) = chain.get(idx) {
                        for t in ent.tiles() {
                            added |= blocked.insert(t);
                        }
                    }
                }
                if let (Some(rx), Some(ry)) = (row["x"].as_f64(), row["y"].as_f64()) {
                    let (cx, cy) = (rx.floor() as i64, ry.floor() as i64);
                    for dx in -2..=2 {
                        for dy in -2..=2 {
                            added |= blocked.insert((cx + dx, cy + dy));
                        }
                    }
                }
                if let (Some(ax), Some(ay)) = (row["at"]["x"].as_f64(), row["at"]["y"].as_f64()) {
                    let (cx, cy) = (ax.floor() as i64, ay.floor() as i64);
                    for dx in -2..=2 {
                        for dy in -2..=2 {
                            added |= blocked.insert((cx + dx, cy + dy));
                        }
                    }
                }
            }
            if !added {
                break;
            }
            match find(&blocked, 24)? {
                Some(mut next) if !next.is_empty() => {
                    if planet == "fulgora" {
                        attach_fulgora_relay_lightning_rods(
                            ctx,
                            &data,
                            &surface,
                            &mut next,
                            &blocked,
                            (x0, y0, x1, y1),
                        )?;
                    }
                    chain = next;
                }
                _ => break,
            }
        }
    }
    let id = format!(
        "export-link-{}-{}",
        tag,
        short_hash(&[&surface, &district_id, depot_id, tag])
    );
    let mut recorded = store.with_snapshot(Some(&surface), |s| s.plans.get(&id).cloned())?;
    if recorded.as_ref().is_none_or(|r| r.status == "abandoned") {
        let mut plan = Plan::new(&id, &format!("export-link:{tag}"), 0.0);
        plan.district_id = district_id;
        let mut step = PlanStep::new("link", "robonet", &format!("串联 {depot_id} 到 {tag} 物流网"));
        step.params.insert("depot".into(), json!(depot_id));
        step.params.insert("allow_landfill".into(), json!(fill_route));
        if standalone {
            step.params.insert("standalone".into(), json!(true));
        }
        step.params.insert("entities".into(), serde_json::to_value(&chain)?);
        plan.steps.push(step);
        if planet == "aquilo" {
            crate::execution::fluid_step::append_surface_feeds(&mut plan, &surface, &data, true)?;
        }
        let snap = store.save_plan(&plan, Some(&surface), "pending")?;
        recorded = snap.plans.get(&id).cloned();
    }
    let recorded = recorded.ok_or_else(|| Error::Command("找不到已保存的出口联网计划".into()))?;
    if recorded.plan.steps.iter().all(|s| s.status == "done") {
        return Ok((true, None));
    }
    let max_steps = recorded.plan.steps.len().max(1);
    let progress = plan_run::run_locked(
        ctx,
        recorded,
        plan_run::Options {
            mode: Some(mode),
            max_steps,
            wait: true,
            timeout: 120.0,
        },
    )?;
    if !progress.list_of("left").is_empty() {
        return Err(Error::Command(format!(
            "{surface} 出口物流网串联未完成（{id}）：{progress}"
        )));
    }
    if planet == "fulgora" {
        crate::execution::power::shield_fulgora_logistics(ctx, mode.as_str(), false)?;
    }
    Ok((true, None))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn link_roboports_to_target(
    ctx: &LogisticsContext,
    depot_id: &str,
    seeds: &[Point],
    target: Point,
    target_keepout_pad: i64,
    mode: BuildMode,
    tag: &str,
) -> Result<(bool, Option<String>)> {
    let target_box = (target.0 - 2.0, target.1 - 2.0, target.0 + 2.0, target.1 + 2.0);
    link_export_roboports_with_keepout(
        ctx,
        depot_id,
        seeds,
        seeds,
        &[target_box],
        &[],
        target_keepout_pad,
        true,
        mode,
        tag,
    )
}

/// Pick a clear, powered 4×7 site next to `silo_box` for a silo-side export relay
/// (`roboport` + `passive-provider-chest` + filtered `fast-inserter` + pole) so a
/// cross-district `belt_link` delivers cargo to within ~12 tiles of the rocket silo
/// instead of forcing logistic robots to fly hundreds of tiles per pack.
fn find_silo_export_relay_site(
    ctx: &LogisticsContext,
    src: &str,
    silo_box: FBox,
    item: &str,
    limit: i64,
    inserter: &str,
    pole: &str,
) -> Result<Option<(Vec<Entity>, (i64, i64), Point)>> {
    let scx = (silo_box.0 + silo_box.2) * 0.5;
    let scy = (silo_box.1 + silo_box.3) * 0.5;
    let x0 = scx.floor() as i64 - 26;
    let y0 = scy.floor() as i64 - 26;
    let x1 = scx.ceil() as i64 + 26;
    let y1 = scy.ceil() as i64 + 26;
    let grid = ctx.scan_grid(x0, y0, x1, y1)?;
    let banned = ctx.zones()?.1;
    let data = ctx.data();
    let view = ctx.bridge().call("pole_networks", json!({"surface": src}))?;
    let live_poles: Vec<(i64, i64)> = view
        .list_of("networks")
        .iter()
        .filter(|net| net["gen_ready"].as_u64().is_some_and(|c| c > 0))
        .flat_map(|net| net.list_of("poles").iter())
        .filter_map(|p| Some((p[0].as_f64()?.floor() as i64, p[1].as_f64()?.floor() as i64)))
        .collect();
    let wire_reach = data.poles.get(pole).map(|p| p.wire_distance).unwrap_or(7.5);
    let stack = stack_of(item).max(1);
    let rocket_cap = (ROCKET_KG / weight_kg(item).max(1)).max(1);
    let bar = ((limit.max(rocket_cap) + stack - 1) / stack).clamp(1, 48);

    let mut candidates: Vec<(i64, i64, i64)> = Vec::new();
    for dy in (-20..=16).step_by(2) {
        for dx in (-20..=16).step_by(2) {
            let rx = scx.floor() as i64 + dx;
            let ry = scy.floor() as i64 + dy;
            let rcx = rx as f64 + 2.0;
            let rcy = ry as f64 + 2.0;
            if !covers((rcx, rcy), silo_box, ROBOPORT_RANGE as f64) {
                continue;
            }
            let dist2 = ((rcx - scx).powi(2) + (rcy - scy).powi(2)) as i64;
            if dist2 < 36 {
                continue;
            }
            candidates.push((dist2, rx, ry));
        }
    }
    candidates.sort_unstable();

    for (_, rx, ry) in candidates.into_iter().take(120) {
        let mut ents = Vec::new();
        let rp = Entity::new(ROBOPORT, rx, ry, 4, 4, N);
        let mut chest = Entity::new("passive-provider-chest", rx, ry + 4, 1, 1, N);
        chest.bar = Some(bar);
        let mut arm = Entity::new(inserter, rx, ry + 5, 1, 1, S);
        arm.filter = Some(item.to_string());
        let relay_pole = Entity::new(pole, rx + 1, ry + 4, 1, 1, N);
        let inlet = (rx, ry + 6);
        ents.extend([rp, chest, arm, relay_pole]);

        let occupied: HashSet<(i64, i64)> = ents
            .iter()
            .flat_map(Entity::tiles)
            .chain([inlet, (rx, ry + 7)])
            .collect();
        if occupied.iter().any(|&t| {
            !crate::perception::scanner::is_site_free_ch(grid.at(t))
                || crate::logistics::base::is_tile_in_boxes(t, &banned)
        }) {
            continue;
        }
        if let Some(&nearest) = live_poles
            .iter()
            .min_by_key(|&&(px, py)| (px - (rx + 1)).pow(2) + (py - (ry + 4)).pow(2))
        {
            let d = ((nearest.0 - (rx + 1)) as f64).hypot((nearest.1 - (ry + 4)) as f64);
            if d > wire_reach - 0.1 {
                match ctx.pole_line(nearest, (rx + 1, ry + 4), pole, Some(&occupied), 24, Some(wire_reach)) {
                    Ok(line) => ents.extend(line),
                    Err(_) => continue,
                }
            }
        }
        let diff = crate::geometry::bus_layout::Diff {
            add: ents.clone(),
            remove: vec![],
        };
        let req = crate::execution::placement::request(ctx, &diff, src, "silo_export_relay_probe", "instant");
        let checked = ctx.bridge().call("check_placement", req)?;
        if checked["preflight"]["conflict"] == 0 && checked["preflight"]["exists"] == 0 {
            return Ok(Some((ents, inlet, (rx as f64 + 2.0, ry as f64 + 2.0))));
        }
    }
    Ok(None)
}

fn ensure_route_source_export(
    ctx: &LogisticsContext,
    src: &str,
    items: &BTreeMap<String, i64>,
    mode: BuildMode,
) -> Result<(Vec<Vec<f64>>, Json, Vec<String>)> {
    let store = district::store(ctx)?;
    let (all_silos, all_silo_bounds, candidate) = store.with_snapshot(Some(src), |snap| {
        let mut silos = Vec::new();
        let mut silo_bounds: Vec<FBox> = Vec::new();
        let mut buses: Vec<(String, BusState)> = Vec::new();
        for (did, blob) in &snap.district_data {
            let Some(raw) = blob.get("bus_state") else {
                continue;
            };
            let Ok(bus) = serde_json::from_value::<BusState>(raw.clone()) else {
                continue;
            };
            for m in bus.modules.iter().chain(&bus.detached) {
                if m.kind == "silo" {
                    for e in &m.entities {
                        if e.name == "rocket-silo" {
                            silos.push(center(e));
                            silo_bounds.push((
                                e.x as f64,
                                e.y as f64,
                                (e.x + e.w) as f64,
                                (e.y + e.h) as f64,
                            ));
                        }
                    }
                }
            }
            buses.push((did.clone(), bus));
        }
        buses.sort_by(|a, b| a.0.cmp(&b.0));
        let chosen = buses.into_iter().max_by(|(da, ba), (db, bb)| {
            let score = |b: &BusState| {
                let has_silo = b
                    .modules
                    .iter()
                    .chain(&b.detached)
                    .any(|m| m.kind == "silo" && m.entities.iter().any(|e| e.name == "rocket-silo"));
                let exported = exported_items_on_bus(b);
                let matched = items
                    .keys()
                    .filter(|it| {
                        exported.contains(*it)
                            || b.lanes
                                .iter()
                                .any(|ln| ln.item == **it && !ln.has_key() && !ln.quota)
                    })
                    .count();
                (matched > 0, matched, has_silo, !b.modules.is_empty())
            };
            score(ba).cmp(&score(bb)).then_with(|| db.cmp(da))
        });
        (silos, silo_bounds, chosen)
    })?;
    let Some((district_id, bus)) = candidate else {
        return Ok((
            all_silos,
            json!({"ok": true, "skipped": "no_bus_district"}),
            vec![],
        ));
    };
    let already = exported_items_on_bus(&bus);
    let mut missing: Vec<String> = Vec::new();
    for item in items.keys() {
        if already.contains(item) {
            continue;
        }
        if bus
            .lanes
            .iter()
            .any(|ln| ln.item == *item && !ln.has_key() && !ln.quota)
        {
            missing.push(item.clone());
        }
    }
    let src_ctx = ctx.with_surface_and_district(src, &district_id);
    let data = src_ctx.data();
    let planet = crate::rules::surface_ctx::canonical_planet(src);
    let mut warnings = Vec::new();
    let mut built_plan: Option<String> = None;
    let mut relay_seeds: Vec<Point> = Vec::new();
    let mut relay_depot_id: Option<String> = None;
    let mut used_silo_relay = false;

    if !missing.is_empty() {
        if mode == BuildMode::Ghost {
            warnings.push(format!(
                "{src} 虚影模式下跳过星际出口装箱站建造（待装箱：{}）",
                missing.join(", ")
            ));
        } else {
            let mut key_parts: Vec<&str> = vec![src, &district_id];
            for it in &missing {
                key_parts.push(it.as_str());
            }
            let nearest_silo = all_silo_bounds.iter().copied().min_by(|a, b| {
                let bx = bus.end_x as f64;
                let by = bus.geom().slot_y() as f64;
                let da = ((a.0 + a.2) * 0.5 - bx).hypot((a.1 + a.3) * 0.5 - by);
                let db = ((b.0 + b.2) * 0.5 - bx).hypot((b.1 + b.3) * 0.5 - by);
                da.total_cmp(&db)
            });
            let silo_dist = nearest_silo.map(|s| {
                ((s.0 + s.2) * 0.5 - bus.end_x as f64).hypot((s.1 + s.3) * 0.5 - bus.geom().slot_y() as f64)
            });
            let relay_plan_id = format!("route-relay-{src}-{}", short_hash(&key_parts));
            let existing_relay =
                store.with_snapshot(Some(src), |s| s.plans.get(&relay_plan_id).cloned())?;
            if let Some(rec) = &existing_relay {
                if rec.status == "done" {
                    used_silo_relay = true;
                    built_plan = Some(relay_plan_id.clone());
                    relay_depot_id = Some(format!("{relay_plan_id}:export"));
                    if let Some(arr) = rec
                        .plan
                        .step("relay")
                        .and_then(|s| s.params.get("_relay_roboport"))
                        .and_then(Json::as_array)
                    {
                        if let (Some(x), Some(y)) = (arr.first().and_then(Json::as_f64), arr.get(1).and_then(Json::as_f64)) {
                            relay_seeds.push((x, y));
                        }
                    }
                }
            }
            if !used_silo_relay
                && mode == BuildMode::Instant
                && missing.len() == 1
                && silo_dist.is_some_and(|d| d > 120.0)
                && !crate::geometry::templates::landing::is_perishable_export(&missing[0])
                && planet != "aquilo"
            {
                if let Some(sbox) = nearest_silo {
                    let item = &missing[0];
                    let limit = items.get(item).copied().unwrap_or(500);
                    let inserter = src_ctx.tech().best("inserter", &data, None);
                    let pole = src_ctx.tech().best("pole", &data, None);
                    if let Ok(Some((relay_ents, inlet, rp_center))) =
                        find_silo_export_relay_site(&src_ctx, src, sbox, item, limit, &inserter, &pole)
                    {
                        let mut plan = Plan::new(&relay_plan_id, &format!("route-relay:{src}"), 0.0);
                        plan.district_id = district_id.clone();
                        let mut export = PlanStep::new("export", "bus_export", &format!("从总线导出 {item}"));
                        export.params = district::map(json!({
                            "item": item,
                            "rate": 0.5,
                            "belt": bus.belt_now(),
                            "pole": bus.pole,
                        }));
                        export.inputs.insert(item.clone(), 0.5);
                        let mut relay = PlanStep::new("relay", "standalone", &format!("发射井旁建造 {item} 出口中继站"));
                        relay.params = district::map(json!({
                            "entities": relay_ents,
                            "_relay_roboport": [rp_center.0, rp_center.1],
                        }));
                        let mut belt = PlanStep::new("belt", "belt_link", &format!("传送带运送 {item} 至发射井中继站"));
                        belt.params = district::map(json!({
                            "from": "export",
                            "from_port": "out",
                            "to": "relay",
                            "to_port": "in",
                            "_to_at": [inlet.0, inlet.1],
                            "_to_dir": N,
                            "belt": bus.belt_now(),
                        }));
                        belt.needs = vec!["export".into(), "relay".into()];
                        plan.steps = vec![export, relay, belt];
                        if let Ok(snap) = store.save_plan(&plan, Some(src), "pending") {
                            if let Some(rec) = snap.plans.get(&relay_plan_id).cloned() {
                                let run_res = plan_run::run_locked(
                                    &src_ctx,
                                    rec,
                                    plan_run::Options {
                                        mode: Some(mode),
                                        max_steps: 4,
                                        wait: true,
                                        timeout: 120.0,
                                    },
                                );
                                match run_res {
                                    Ok(progress) if progress.list_of("left").is_empty() => {
                                        used_silo_relay = true;
                                        built_plan = Some(relay_plan_id.clone());
                                        relay_depot_id = Some(format!("{relay_plan_id}:export"));
                                        relay_seeds.push(rp_center);
                                    }
                                    _ => {
                                        let _ = store.save_plan(&plan, Some(src), "abandoned");
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !used_silo_relay {
            let plan_id = format!("route-export-{src}-{}", short_hash(&key_parts));
            let mut recorded =
                store.with_snapshot(Some(src), |s| s.plans.get(&plan_id).cloned())?;
            if recorded.is_none() {
                let mut plan = Plan::new(&plan_id, &format!("route-export:{src}"), 0.0);
                plan.district_id = district_id.clone();
                let mut step = PlanStep::new(
                    "export",
                    "export_depot",
                    &format!("建造 {src} 星际出口装箱站"),
                );
                let limits: serde_json::Map<String, Json> = missing
                    .iter()
                    .map(|it| {
                        let req = items.get(it).copied().unwrap_or(500);
                        let limit = if data.items.get(it).is_some_and(|proto| proto.spoil_ticks > 0) {
                            if req > 600 {
                                req
                            } else {
                                let stack = stack_of(it).max(1);
                                let slots = ((req + stack - 1) / stack + 1).clamp(1, 6);
                                slots * stack
                            }
                        } else {
                            req
                        };
                        (it.clone(), json!(limit))
                    })
                    .collect();
                step.params.insert("items".into(), json!(missing));
                step.params.insert("limits".into(), Json::Object(limits));
                step.params.insert("belt".into(), json!(bus.belt_now()));
                step.params
                    .insert("inserter".into(), json!(src_ctx.tech().best("inserter", &data, None)));
                step.params.insert("pole".into(), json!(bus.pole));
                step.params
                    .insert("aquilo_heat".into(), json!(planet == "aquilo"));
                plan.steps.push(step);
                if planet == "aquilo" {
                    crate::execution::fluid_step::append_surface_feeds(&mut plan, src, &data, true)?;
                }
                let snap = store.save_plan(&plan, Some(src), "pending")?;
                recorded = snap.plans.get(&plan_id).cloned();
            }
            let recorded =
                recorded.ok_or_else(|| Error::Command("找不到已保存的星际出口装箱计划".into()))?;
            if !recorded.plan.steps.iter().all(|s| s.status == "done") {
                let max_steps = recorded.plan.steps.len().max(1);
                let progress = plan_run::run_locked(
                    &src_ctx,
                    recorded,
                    plan_run::Options {
                        mode: Some(mode),
                        max_steps,
                        wait: true,
                        timeout: 120.0,
                    },
                )?;
                if !progress.list_of("left").is_empty() {
                    return Err(Error::Command(format!(
                        "{src} 星际出口装箱站施工未完成（{plan_id}）：{progress}"
                    )));
                }
                if planet == "fulgora" {
                    crate::execution::power::shield_fulgora_logistics(
                        &src_ctx,
                        mode.as_str(),
                        false,
                    )?;
                }
            }
            built_plan = Some(plan_id);
            }
        }
    }

    // Reload fresh bus & assets to link every export_depot to silos and (on outer planets)
    // to the landing-pad robonet feeder that holds logistic robots.
    let mut linked_silos = 0usize;
    let mut linked_robonet = 0usize;
    let mut retrofitted_inlet_spoilage = 0usize;
    let mut retrofitted_seed_burners = 0usize;
    let mut retrofitted_spoilage_drains = 0usize;
    let mut retrofitted_lava_sinks = 0usize;
    let mut gleba_kickstart: Option<Json> = None;
    let mut robonet_link_ok = true;
    let load_ports = |store: &crate::world::WorldStore| -> Result<(Option<BusState>, Vec<Point>)> {
        store.with_snapshot(Some(src), |snap| {
            let bus = snap
                .district_data
                .get(&district_id)
                .and_then(|blob| blob.get("bus_state"))
                .and_then(|raw| serde_json::from_value::<BusState>(raw.clone()).ok());
            let mut ext = Vec::new();
            for a in snap.assets.assets.values() {
                if a.owner == "ai" && a.name == ROBOPORT {
                    let pt = (a.x as f64 + a.w as f64 / 2.0, a.y as f64 + a.h as f64 / 2.0);
                    if !ext.iter().any(|&q| near_point(pt, q)) {
                        ext.push(pt);
                    }
                }
            }
            (bus, ext)
        })
    };

    if let (Some(mut fresh_bus), mut asset_ports) = load_ports(store)? {
        if mode != BuildMode::Ghost {
            let (added_purge, purge_warns) = ensure_export_depot_inlet_spoilage_purge(
                &src_ctx,
                src,
                &district_id,
                &fresh_bus,
                items,
                mode,
            )?;
            retrofitted_inlet_spoilage = added_purge;
            warnings.extend(purge_warns);
            if planet == "gleba" {
                let (added_burners, burner_warns) = ensure_gleba_farm_seed_overflow_burner(
                    &src_ctx,
                    src,
                    &district_id,
                    &fresh_bus,
                    mode,
                )?;
                retrofitted_seed_burners = added_burners;
                warnings.extend(burner_warns);
                let (added_drains, drain_warns) = ensure_gleba_input_spoilage_drain_throughput(
                    &src_ctx,
                    src,
                    &district_id,
                    &fresh_bus,
                    mode,
                )?;
                retrofitted_spoilage_drains = added_drains;
                warnings.extend(drain_warns);
                let (ks, ks_warn) = ensure_gleba_biochambers_running(
                    &src_ctx,
                    src,
                    &fresh_bus,
                    items,
                    mode,
                    src,
                    120,
                );
                gleba_kickstart = ks;
                if let Some(w) = ks_warn {
                    warnings.push(w);
                }
            } else if planet == "vulcanus" {
                let (added_sinks, sink_warns) = ensure_vulcanus_stone_lava_sink(
                    &src_ctx,
                    src,
                    &district_id,
                    &fresh_bus,
                    mode,
                )?;
                retrofitted_lava_sinks = added_sinks;
                warnings.extend(sink_warns);
            }
        }
        let silo_bounds: Vec<FBox> = all_silo_bounds;
        let export_ids: Vec<String> = fresh_bus
            .modules
            .iter()
            .filter(|m| m.kind == "export_depot")
            .map(|m| m.id.clone())
            .collect();

        if !relay_seeds.is_empty() {
            let all_ports = collect_all_roboports(&fresh_bus, &asset_ports);
            let comp = depot_component(&relay_seeds, &all_ports);
            let external_ports: Vec<Point> = asset_ports
                .iter()
                .copied()
                .filter(|&p| !relay_seeds.iter().any(|&s| near_point(p, s)))
                .collect();
            let external_connected = external_ports
                .iter()
                .any(|&p| comp.iter().any(|&c| near_point(p, c)));
            if !external_connected && !external_ports.is_empty() {
                let seed0 = relay_seeds[0];
                if let Some(ext) = pick_robonet_target(&src_ctx, src, seed0, &external_ports) {
                    let target_box = (ext.0 - 2.0, ext.1 - 2.0, ext.0 + 2.0, ext.1 + 2.0);
                    let relay_dep = relay_depot_id.as_deref().unwrap_or("silo-export-relay");
                    let (ok, warn) = link_export_roboports(
                        &src_ctx,
                        relay_dep,
                        &relay_seeds,
                        &all_ports,
                        &[target_box],
                        &[ext],
                        mode,
                        "robonet",
                    )?;
                    if let Some(w) = warn {
                        warnings.push(w);
                    }
                    if ok {
                        linked_robonet += 1;
                        if let (Some(b), ap) = load_ports(store)? {
                            fresh_bus = b;
                            asset_ports = ap;
                        }
                    } else if mode != BuildMode::Ghost {
                        robonet_link_ok = false;
                    }
                }
            }
        }

        for dep_id in &export_ids {
            let all_ports = collect_all_roboports(&fresh_bus, &asset_ports);
            let seeds: Vec<Point> = fresh_bus
                .modules
                .iter()
                .find(|m| m.id == *dep_id)
                .into_iter()
                .flat_map(|m| m.entities.iter())
                .filter_map(depot_intake)
                .collect();
            if seeds.is_empty() {
                continue;
            }
            if !silo_bounds.is_empty() && !depot_reaches_silo(&seeds, &all_ports, &silo_bounds) {
                let (ok, warn) = link_export_roboports(
                    &src_ctx,
                    dep_id,
                    &seeds,
                    &all_ports,
                    &silo_bounds,
                    &[],
                    mode,
                    "silo",
                )?;
                if let Some(w) = warn {
                    warnings.push(w);
                }
                if ok {
                    linked_silos += 1;
                    if let (Some(b), ap) = load_ports(store)? {
                        fresh_bus = b;
                        asset_ports = ap;
                    }
                }
            }

            let all_ports = collect_all_roboports(&fresh_bus, &asset_ports);
            let bus_ports = collect_bus_roboports(&fresh_bus);
            let comp = depot_component(&seeds, &all_ports);
            let has_bus_robot_depot = fresh_bus.modules.iter().any(|m| {
                m.kind == "depot"
                    && m.info.get("mall") != Some(&Json::Bool(true))
                    && m.info.get("robots").and_then(Json::as_i64).unwrap_or(0) > 0
                    && m.entities
                        .iter()
                        .filter_map(depot_intake)
                        .any(|pt| comp.iter().any(|&c| near_point(pt, c)))
            });
            if !has_bus_robot_depot {
                let external_ports: Vec<Point> = asset_ports
                    .iter()
                    .copied()
                    .filter(|&p| !bus_ports.iter().any(|&bp| near_point(p, bp)))
                    .collect();
                let external_connected = external_ports
                    .iter()
                    .any(|&p| comp.iter().any(|&c| near_point(p, c)));
                if !external_connected && !external_ports.is_empty() {
                    let seed0 = seeds[0];
                    if let Some(ext) = pick_robonet_target(&src_ctx, src, seed0, &external_ports) {
                        let target_box = (ext.0 - 2.0, ext.1 - 2.0, ext.0 + 2.0, ext.1 + 2.0);
                        let (ok, warn) = link_export_roboports(
                            &src_ctx,
                            dep_id,
                            &seeds,
                            &all_ports,
                            &[target_box],
                            &[ext],
                            mode,
                            "robonet",
                        )?;
                        if let Some(w) = warn {
                            warnings.push(w);
                        }
                        if ok {
                            linked_robonet += 1;
                            if let (Some(b), ap) = load_ports(store)? {
                                fresh_bus = b;
                                asset_ports = ap;
                            }
                        } else if mode != BuildMode::Ghost {
                            robonet_link_ok = false;
                        }
                    }
                }
            }
        }
        // If any route item is forwarded from a landing pad (not on a public bus lane),
        // verify the landing pad shares a roboport network with the planet's silos.
        let pad_forwarded = items.keys().any(|it| {
            !already.contains(it)
                && !fresh_bus
                    .lanes
                    .iter()
                    .any(|ln| ln.item == *it && !ln.has_key() && !ln.quota)
        });
        if pad_forwarded && !silo_bounds.is_empty() {
            let pad_boxes: Vec<FBox> = fresh_bus
                .modules
                .iter()
                .filter(|m| m.kind == "landing")
                .flat_map(|m| m.entities.iter())
                .filter(|e| e.name == "cargo-landing-pad")
                .map(|e| (e.x as f64, e.y as f64, (e.x + e.w) as f64, (e.y + e.h) as f64))
                .collect();
            if !pad_boxes.is_empty() {
                let all_ports = collect_all_roboports(&fresh_bus, &asset_ports);
                let pad_ports: Vec<Point> = all_ports
                    .iter()
                    .copied()
                    .filter(|&p| pad_boxes.iter().any(|&b| covers(p, b, ROBOPORT_RANGE as f64)))
                    .collect();
                if pad_ports.is_empty() {
                    warnings.push(format!(
                        "{src} 货运着陆台尚未被指令平台物流范围覆盖，中转物资可能无法直供发射井"
                    ));
                } else if !depot_reaches_silo(&pad_ports, &all_ports, &silo_bounds) {
                    if let Some(anchor_id) = fresh_bus
                        .modules
                        .iter()
                        .find(|m| {
                            matches!(m.kind.as_str(), "depot" | "export_depot")
                                && m.info.get("mall") != Some(&Json::Bool(true))
                        })
                        .map(|m| m.id.clone())
                    {
                        let (ok, warn) = link_export_roboports(
                            &src_ctx,
                            &anchor_id,
                            &pad_ports,
                            &all_ports,
                            &silo_bounds,
                            &[],
                            mode,
                            "pad-silo",
                        )?;
                        if let Some(w) = warn {
                            warnings.push(w);
                        }
                        if ok {
                            linked_silos += 1;
                        }
                    }
                }
            }
        }
        if mode != BuildMode::Ghost {
            let all_ports = collect_all_roboports(&fresh_bus, &asset_ports);
            let mut silo_export_ports: Vec<Point> = relay_seeds.clone();
            for dep_id in &export_ids {
                for pt in fresh_bus
                    .modules
                    .iter()
                    .find(|m| m.id == *dep_id)
                    .into_iter()
                    .flat_map(|m| m.entities.iter())
                    .filter_map(depot_intake)
                {
                    if !silo_export_ports.iter().any(|&q| near_point(pt, q)) {
                        silo_export_ports.push(pt);
                    }
                }
            }
            for &pt in &all_ports {
                if covers_silo(pt, &silo_bounds)
                    && !silo_export_ports.iter().any(|&q| near_point(pt, q))
                {
                    silo_export_ports.push(pt);
                }
            }
            let other_ports: Vec<Point> = all_ports
                .iter()
                .copied()
                .filter(|&p| !silo_export_ports.iter().any(|&s| near_point(p, s)))
                .collect();
            if !silo_export_ports.is_empty() && !other_ports.is_empty() {
                let coords: Vec<[f64; 2]> = silo_export_ports
                    .iter()
                    .chain(&other_ports)
                    .map(|&(x, y)| [x, y])
                    .collect();
                if let Ok(val) = src_ctx
                    .bridge()
                    .call("platform_network", json!({"surface": src, "roboports": coords}))
                {
                    let mut saw_silo = false;
                    let mut silo_robots = 0u64;
                    let mut other_robots = 0u64;
                    for row in crate::core::utils::lua_list(&val) {
                        let Some((rx, ry)) = row["x"].as_f64().zip(row["y"].as_f64()) else {
                            continue;
                        };
                        let bots = row["robots"].as_u64().unwrap_or(0);
                        if silo_export_ports.iter().any(|&s| near_point(s, (rx, ry))) {
                            saw_silo = true;
                            silo_robots = silo_robots.max(bots);
                        } else if row["robots"].as_u64().is_some() {
                            other_robots = other_robots.max(bots);
                        }
                    }
                    if saw_silo && silo_robots == 0 && other_robots > 0 {
                        robonet_link_ok = false;
                        warnings.push(format!(
                            "{src} 发射井出口物流网含 0 台物流机器人，但地表其他物流网有 {other_robots} 台物流机器人尚未连通"
                        ));
                    }
                }
            }
        }
    }

    let mut summary = json!({
        "ok": true,
        "surface": src,
        "district": district_id,
        "added_items": missing,
        "plan": built_plan,
        "linked_silos": linked_silos,
        "linked_robonet": linked_robonet,
        "retrofitted_inlet_spoilage": retrofitted_inlet_spoilage,
        "retrofitted_seed_burners": retrofitted_seed_burners,
        "retrofitted_spoilage_drains": retrofitted_spoilage_drains,
        "retrofitted_lava_sinks": retrofitted_lava_sinks,
        "robonet_link_ok": robonet_link_ok,
        "silos": all_silos.len(),
    });
    if let Some(ks) = gleba_kickstart {
        summary["gleba_kickstart"] = ks;
    }
    Ok((all_silos, summary, warnings))
}

fn gleba_seed_from_hint(text: &str) -> Option<&'static str> {
    if text.contains("yumako") {
        Some("yumako-seed")
    } else if text.contains("jellynut") {
        Some("jellynut-seed")
    } else if text.contains("tree-seed") || text == "wood" || text == "farm:wood" {
        Some("tree-seed")
    } else {
        None
    }
}

/// Retrofits legacy Gleba agricultural towers whose seed-return belt dead-ends at `(tx+1, ty-2)`
/// without an overflow `heating-tower`, preventing +50% biochamber seed surplus from permanently
/// backing up `yumako-processing` / `jellynut-processing` into `full_output`.
/// Runs idempotently under the caller's surface lock, with automatic shallow-wetland landfill.
fn ensure_gleba_farm_seed_overflow_burner(
    ctx: &LogisticsContext,
    src: &str,
    district_id: &str,
    bus: &BusState,
    mode: BuildMode,
) -> Result<(usize, Vec<String>)> {
    if mode == BuildMode::Ghost || crate::rules::surface_ctx::canonical_planet(src) != "gleba" {
        return Ok((0, vec![]));
    }
    let data = ctx.data();
    if !data.sizes.contains_key("heating-tower")
        || !ctx.tech().entity_enabled("heating-tower", &data)
    {
        return Ok((0, vec![]));
    }
    let store = district::store(ctx)?;
    let (asset_towers, asset_burners, asset_inserters, asset_belts, asset_poles, asset_tiles, plan_crops) =
        store.with_snapshot(Some(src), |snap| {
            let mut towers: Vec<(i64, i64, String)> = Vec::new();
            let mut burners: Vec<(i64, i64)> = Vec::new();
            let mut inserters: HashMap<(i64, i64), String> = HashMap::new();
            let mut belts: HashMap<(i64, i64), String> = HashMap::new();
            let mut poles: HashMap<(i64, i64), String> = HashMap::new();
            let mut tiles: HashSet<(i64, i64)> = HashSet::new();
            for a in snap.assets.assets.values() {
                if a.owner != "ai" {
                    continue;
                }
                for dx in 0..a.w.max(1) {
                    for dy in 0..a.h.max(1) {
                        tiles.insert((a.x + dx, a.y + dy));
                    }
                }
                if a.name == "agricultural-tower" {
                    towers.push((a.x, a.y, a.module_id.clone()));
                } else if a.name == "heating-tower" {
                    burners.push((a.x, a.y));
                } else if data.inserters.contains_key(&a.name) {
                    inserters.insert((a.x, a.y), a.name.clone());
                } else if data.belts.contains_key(&a.name) {
                    belts.insert((a.x, a.y), a.name.clone());
                } else if data.poles.contains_key(&a.name) {
                    poles.insert((a.x, a.y), a.name.clone());
                }
            }
            let mut crops: HashMap<String, String> = HashMap::new();
            for (pid, rec) in &snap.plans {
                for step in &rec.plan.steps {
                    if let Some(crop) = step.params.get("crop").and_then(Json::as_str) {
                        crops.insert(format!("{pid}:{}", step.id), crop.to_string());
                    }
                }
            }
            (towers, burners, inserters, belts, poles, tiles, crops)
        })?;

    struct TowerSite {
        x: i64,
        y: i64,
        seed: Option<&'static str>,
        belt: String,
        inserter: String,
        pole: String,
    }
    let default_belt = bus.belt_now();
    let default_inserter = ctx.tech().best("inserter", &data, None);
    let default_pole = bus.pole.clone();

    let mut sites: Vec<TowerSite> = Vec::new();
    let mut seen_towers: HashSet<(i64, i64)> = HashSet::new();
    let mut occupied_bus_tiles: HashSet<(i64, i64)> = HashSet::new();
    let mut bus_burners: Vec<(i64, i64)> = Vec::new();
    let mut bus_inserters: HashSet<(i64, i64)> = HashSet::new();
    for m in bus.modules.iter().chain(&bus.detached) {
        for e in &m.entities {
            occupied_bus_tiles.extend(e.tiles());
            if e.name == "heating-tower" {
                bus_burners.push((e.x, e.y));
            } else if data.inserters.contains_key(&e.name) {
                bus_inserters.insert((e.x, e.y));
            }
        }
        let mod_seed = m
            .info
            .get("seed")
            .and_then(Json::as_str)
            .and_then(gleba_seed_from_hint)
            .or_else(|| {
                m.info
                    .get("crop")
                    .and_then(Json::as_str)
                    .and_then(gleba_seed_from_hint)
            })
            .or_else(|| gleba_seed_from_hint(&m.name));
        let mod_pole = m
            .entities
            .iter()
            .find(|e| data.poles.contains_key(&e.name))
            .map(|e| e.name.clone())
            .unwrap_or_else(|| default_pole.clone());
        for e in m.entities.iter().filter(|e| e.name == "agricultural-tower") {
            if !seen_towers.insert((e.x, e.y)) {
                continue;
            }
            let ins_ent = m.entities.iter().find(|i| {
                i.x == e.x + 1 && i.y == e.y - 1 && data.inserters.contains_key(&i.name)
            });
            let seed = mod_seed
                .or_else(|| e.smelts.as_deref().and_then(gleba_seed_from_hint))
                .or_else(|| {
                    ins_ent
                        .and_then(|i| i.filter.as_deref())
                        .and_then(gleba_seed_from_hint)
                });
            let belt = m
                .entities
                .iter()
                .find(|b| b.x == e.x + 1 && b.y == e.y - 2 && data.belts.contains_key(&b.name))
                .map(|b| b.name.clone())
                .unwrap_or_else(|| default_belt.clone());
            let inserter = ins_ent
                .map(|i| i.name.clone())
                .unwrap_or_else(|| default_inserter.clone());
            sites.push(TowerSite {
                x: e.x,
                y: e.y,
                seed,
                belt,
                inserter,
                pole: mod_pole.clone(),
            });
        }
    }
    for e in &bus.poles {
        occupied_bus_tiles.extend(e.tiles());
    }
    occupied_bus_tiles.extend(asset_tiles);
    for (ax, ay, mid) in asset_towers {
        if !seen_towers.insert((ax, ay)) {
            continue;
        }
        let seed = plan_crops
            .get(&mid)
            .and_then(|c| gleba_seed_from_hint(c))
            .or_else(|| gleba_seed_from_hint(&mid));
        let belt = asset_belts
            .get(&(ax + 1, ay - 2))
            .cloned()
            .unwrap_or_else(|| default_belt.clone());
        let inserter = asset_inserters
            .get(&(ax + 1, ay - 1))
            .cloned()
            .unwrap_or_else(|| default_inserter.clone());
        let pole = asset_poles
            .get(&(ax + 3, ay - 1))
            .cloned()
            .unwrap_or_else(|| default_pole.clone());
        sites.push(TowerSite {
            x: ax,
            y: ay,
            seed,
            belt,
            inserter,
            pole,
        });
    }
    if sites.is_empty() {
        return Ok((0, vec![]));
    }
    sites.sort_by_key(|s| (s.x, s.y));
    let all_tower_coords: Vec<(i64, i64)> = sites.iter().map(|s| (s.x, s.y)).collect();
    let all_burners: Vec<(i64, i64)> = bus_burners.into_iter().chain(asset_burners).collect();
    let banned = ctx.zones()?.1;

    let mut retrofitted = 0usize;
    let mut warnings = Vec::new();
    for site in &sites {
        let (tx, ty) = (site.x, site.y);
        // Multi-tower farm: only retrofit the eastmost tower of each row.
        if all_tower_coords
            .iter()
            .any(|&(ox, oy)| ox > tx && ox <= tx + 24 && (oy - ty).abs() <= 1)
        {
            continue;
        }
        // Skip if seed belt already continues east (downstream tower or already-upgraded template).
        if occupied_bus_tiles.contains(&(tx + 2, ty - 2))
            || asset_belts.contains_key(&(tx + 2, ty - 2))
        {
            continue;
        }
        // Idempotent guard: already has overflow inserter or nearby heating-tower.
        if bus_inserters.contains(&(tx + 3, ty - 2))
            || asset_inserters.contains_key(&(tx + 3, ty - 2))
            || bus_inserters.contains(&(tx + 2, ty - 3))
            || asset_inserters.contains_key(&(tx + 2, ty - 3))
            || all_burners
                .iter()
                .any(|&(bx, by)| bx >= tx && bx <= tx + 6 && by >= ty - 7 && by <= ty + 1)
        {
            continue;
        }
        let Some(seed) = site.seed else {
            continue;
        };
        let plan_id = format!(
            "gleba-seed-overflow-{src}-{}",
            short_hash(&[src, district_id, &tx.to_string(), &ty.to_string(), seed])
        );
        let mut recorded = store.with_snapshot(Some(src), |s| s.plans.get(&plan_id).cloned())?;
        if recorded.as_ref().is_some_and(|r| {
            r.status == "done"
                || (!r.plan.steps.is_empty() && r.plan.steps.iter().all(|s| s.status == "done"))
        }) {
            continue;
        }
        if recorded.as_ref().is_none_or(|r| r.status == "abandoned") {
            let mut ins_east =
                Entity::new(&site.inserter, tx + 3, ty - 2, 1, 1, W).role("seed-overflow");
            ins_east.filter = Some(seed.into());
            let mut ins_north =
                Entity::new(&site.inserter, tx + 2, ty - 3, 1, 1, S).role("seed-overflow");
            ins_north.filter = Some(seed.into());

            let candidates = vec![
                // Candidate 1 (aligned with planetary::farm): east of (tx+1, ty-2), powered by existing pole (tx+3, ty-1).
                vec![
                    Entity::new(&site.belt, tx + 2, ty - 2, 1, 1, E).role("seed-overflow"),
                    ins_east.clone(),
                    Entity::new("heating-tower", tx + 4, ty - 2, 3, 3, N).role("seed-overflow"),
                ],
                // Candidate 2 (fallback): shift heating-tower 2 tiles north so (tx+4, ty-2) receives the drop.
                vec![
                    Entity::new(&site.belt, tx + 2, ty - 2, 1, 1, E).role("seed-overflow"),
                    ins_east,
                    Entity::new("heating-tower", tx + 4, ty - 4, 3, 3, N).role("seed-overflow"),
                ],
                // Candidate 3 (fallback): turn north into a north-side heating-tower with dedicated pole.
                vec![
                    Entity::new(&site.belt, tx + 2, ty - 2, 1, 1, N).role("seed-overflow"),
                    ins_north,
                    Entity::new("heating-tower", tx + 1, ty - 6, 3, 3, N).role("seed-overflow"),
                    Entity::new(&site.pole, tx + 3, ty - 3, 1, 1, N).role("power"),
                ],
            ];

            let mut chosen: Option<Vec<Entity>> = None;
            let mut already_live = false;
            for cand in candidates {
                if cand.iter().any(|e| {
                    e.tiles().any(|t| {
                        occupied_bus_tiles.contains(&t)
                            || crate::logistics::base::is_tile_in_boxes(t, &banned)
                    })
                }) {
                    continue;
                }
                let mut check = ctx.bridge().call(
                    "check_placement",
                    json!({
                        "surface": src,
                        "mode": mode.as_str(),
                        "entities": ctx.to_specs(&cand),
                    }),
                )?;
                let mut conflict = check["preflight"]["conflict"].as_u64().unwrap_or(0);
                let mut pblock = check["preflight"]["player_block"].as_u64().unwrap_or(0);
                let mut exists = check["preflight"]["exists"].as_u64().unwrap_or(0);
                let has_water = check.list_of("conflicts").iter().any(|row| {
                    matches!(row["reason"].as_str(), Some("water" | "meltable"))
                });
                if mode == BuildMode::Instant && conflict > 0 && pblock == 0 && has_water {
                    let mut diff = crate::geometry::bus_layout::Diff {
                        add: cand.clone(),
                        remove: vec![],
                    };
                    if crate::execution::terrain::fill_blocking_water(
                        ctx,
                        &plan_id,
                        &mut check,
                        &mut diff,
                        false,
                    )? {
                        check = ctx.bridge().call(
                            "check_placement",
                            json!({
                                "surface": src,
                                "mode": mode.as_str(),
                                "entities": ctx.to_specs(&cand),
                            }),
                        )?;
                        conflict = check["preflight"]["conflict"].as_u64().unwrap_or(0);
                        pblock = check["preflight"]["player_block"].as_u64().unwrap_or(0);
                        exists = check["preflight"]["exists"].as_u64().unwrap_or(0);
                    }
                }
                if conflict == 0 && pblock == 0 {
                    if exists as usize == cand.len() {
                        already_live = true;
                    } else {
                        chosen = Some(cand);
                    }
                    break;
                }
            }
            if already_live {
                continue;
            }
            let Some(entities) = chosen else {
                warnings.push(format!(
                    "{src} 农业塔 ({tx},{ty}) 补装 {seed} 溢出焚烧塔受阻（冲突或禁建区）"
                ));
                continue;
            };
            for e in &entities {
                occupied_bus_tiles.extend(e.tiles());
            }
            let mut plan = Plan::new(&plan_id, &format!("gleba-seed-overflow:{src}"), 0.0);
            plan.district_id = district_id.to_string();
            let mut step = PlanStep::new(
                "burner",
                "standalone",
                &format!("为 {src} 农业塔 ({tx},{ty}) 补装 {seed} 溢出焚烧塔"),
            );
            step.params
                .insert("entities".into(), serde_json::to_value(&entities)?);
            step.params.insert("_skip_follow_up".into(), json!(true));
            plan.steps.push(step);
            let snap = store.save_plan(&plan, Some(src), "pending")?;
            recorded = snap.plans.get(&plan_id).cloned();
        }
        let recorded =
            recorded.ok_or_else(|| Error::Command("找不到已保存的农业塔种子溢出焚烧补装计划".into()))?;
        let progress = plan_run::run_locked(
            ctx,
            recorded,
            plan_run::Options {
                mode: Some(mode),
                max_steps: 1,
                wait: true,
                timeout: 120.0,
            },
        )?;
        if !progress.list_of("left").is_empty() {
            return Err(Error::Command(format!(
                "{src} 农业塔 ({tx},{ty}) 种子溢出焚烧补装未完成（{plan_id}）：{progress}"
            )));
        }
        retrofitted += 1;
    }
    Ok((retrofitted, warnings))
}

/// Retrofits legacy Gleba biochamber / bacteria modules whose perishable input belt runs south
/// along `(hx - 2, hy..=hy+2)` beside a 3x3 spoilage `heating-tower` at `(hx, hy)` with only a
/// single drain inserter at `(hx - 1, hy + 2)`. Long perishable belts (e.g. 340-tile `jelly` at
/// 4 min shelf life = ~11.3 spoilage/s) overwhelm one `fast-inserter` (~4.6/s) and permanently
/// deadlock downstream `rocket-fuel-from-jelly` / bacteria / plastic. Adds high-throughput
/// `spoilage`-filtered inserters (`bulk-inserter` when unlocked) at `(hx - 1, hy)` and
/// `(hx - 1, hy + 1)` (plus a grid-connected pole if uncovered), skipping modules that intentionally
/// consume `spoilage` as an ingredient (e.g. `biosulfur`). Idempotent and non-fatal.
fn ensure_gleba_input_spoilage_drain_throughput(
    ctx: &LogisticsContext,
    src: &str,
    district_id: &str,
    bus: &BusState,
    mode: BuildMode,
) -> Result<(usize, Vec<String>)> {
    if mode == BuildMode::Ghost || crate::rules::surface_ctx::canonical_planet(src) != "gleba" {
        return Ok((0, vec![]));
    }
    let data = ctx.data();
    if !data.sizes.contains_key("heating-tower") {
        return Ok((0, vec![]));
    }
    let drain_inserter = if data.inserters.contains_key("bulk-inserter")
        && ctx.tech().entity_enabled("bulk-inserter", &data)
    {
        "bulk-inserter".to_string()
    } else {
        ctx.tech().best("inserter", &data, None)
    };
    let pole_name = if data.poles.contains_key(&bus.pole) {
        bus.pole.clone()
    } else {
        "small-electric-pole".to_string()
    };
    let pole_proto = data.poles.get(&pole_name).cloned();

    #[derive(Clone, Copy)]
    struct PoleCov {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        supply: f64,
        wire: f64,
    }
    let make_cov = |name: &str, x: i64, y: i64| -> Option<PoleCov> {
        let p = data.poles.get(name)?;
        Some(PoleCov {
            x,
            y,
            w: p.size.0.max(1),
            h: p.size.1.max(1),
            supply: p.supply_distance,
            wire: p.wire_distance,
        })
    };
    let tile_covered = |t: (i64, i64), poles: &[PoleCov]| -> bool {
        let tx = t.0 as f64 + 0.5;
        let ty = t.1 as f64 + 0.5;
        poles.iter().any(|p| {
            let cx = p.x as f64 + p.w as f64 / 2.0;
            let cy = p.y as f64 + p.h as f64 / 2.0;
            (tx - cx).abs() <= p.supply + 1e-6 && (ty - cy).abs() <= p.supply + 1e-6
        })
    };
    let wire_reaches_any = |cand: PoleCov, poles: &[PoleCov]| -> bool {
        let ax = cand.x as f64 + cand.w as f64 / 2.0;
        let ay = cand.y as f64 + cand.h as f64 / 2.0;
        poles.iter().any(|p| {
            let bx = p.x as f64 + p.w as f64 / 2.0;
            let by = p.y as f64 + p.h as f64 / 2.0;
            (ax - bx).hypot(ay - by) <= cand.wire.min(p.wire) + 1e-6
        })
    };

    let store = district::store(ctx)?;
    let (mut asset_inserters, mut asset_tiles, mut all_poles) =
        store.with_snapshot(Some(src), |snap| {
            let mut ins: HashSet<(i64, i64)> = HashSet::new();
            let mut tiles: HashSet<(i64, i64)> = HashSet::new();
            let mut poles: Vec<PoleCov> = Vec::new();
            for a in snap.assets.assets.values() {
                if a.owner != "ai" {
                    continue;
                }
                for dx in 0..a.w.max(1) {
                    for dy in 0..a.h.max(1) {
                        tiles.insert((a.x + dx, a.y + dy));
                    }
                }
                if data.inserters.contains_key(&a.name) {
                    ins.insert((a.x, a.y));
                }
                if let Some(cov) = make_cov(&a.name, a.x, a.y) {
                    poles.push(cov);
                }
            }
            (ins, tiles, poles)
        })?;

    let banned = ctx.zones()?.1;
    let mut occupied_bus_tiles: HashSet<(i64, i64)> = HashSet::new();
    for m in bus.modules.iter().chain(&bus.detached) {
        for e in &m.entities {
            occupied_bus_tiles.extend(e.tiles());
            if let Some(cov) = make_cov(&e.name, e.x, e.y) {
                all_poles.push(cov);
            }
        }
    }
    for e in &bus.poles {
        occupied_bus_tiles.extend(e.tiles());
        if let Some(cov) = make_cov(&e.name, e.x, e.y) {
            all_poles.push(cov);
        }
    }

    let is_perishable = |it: &str| {
        it != SPOILAGE
            && (is_perishable_export(it) || data.items.get(it).is_some_and(|p| p.spoil_ticks > 0))
    };

    let mut retrofitted = 0usize;
    let mut warnings = Vec::new();

    for m in &bus.modules {
        if !m.entities.iter().any(|e| e.name == "biochamber") {
            continue;
        }
        // Never drain spoilage off input lanes of recipes that intentionally consume spoilage.
        if m.ports
            .iter()
            .any(|p| p.kind == "in" && p.items.iter().any(|it| it == SPOILAGE))
        {
            continue;
        }
        for ht in m
            .entities
            .iter()
            .filter(|e| e.name == "heating-tower" && e.role == "spoilage")
        {
            let (hx, hy) = (ht.x, ht.y);
            let has_perishable_drop_port = m.ports.iter().any(|p| {
                p.kind == "in"
                    && p.x == hx - 2
                    && p.y == hy
                    && p.items.iter().any(|it| is_perishable(it))
            });
            if !has_perishable_drop_port {
                continue;
            }
            let has_belt_at = |x: i64, y: i64| {
                m.entities
                    .iter()
                    .any(|e| e.x == x && e.y == y && e.role == "in" && data.belts.contains_key(&e.name))
            };
            let has_ins_at = |x: i64, y: i64, asset_ins: &HashSet<(i64, i64)>| {
                asset_ins.contains(&(x, y))
                    || m.entities
                        .iter()
                        .any(|e| e.x == x && e.y == y && data.inserters.contains_key(&e.name))
            };
            if !has_belt_at(hx - 2, hy)
                || !has_belt_at(hx - 2, hy + 1)
                || !has_belt_at(hx - 2, hy + 2)
                || !has_ins_at(hx - 1, hy + 2, &asset_inserters)
            {
                continue;
            }
            let slot_top = (hx - 1, hy);
            let slot_mid = (hx - 1, hy + 1);
            let need_top = !has_ins_at(slot_top.0, slot_top.1, &asset_inserters);
            let need_mid = !has_ins_at(slot_mid.0, slot_mid.1, &asset_inserters);
            if !need_top && !need_mid {
                continue;
            }

            let plan_id = format!(
                "gleba-spoilage-drain-{src}-{}",
                short_hash(&[src, district_id, &m.id, &hx.to_string(), &hy.to_string()])
            );
            let mut recorded =
                store.with_snapshot(Some(src), |s| s.plans.get(&plan_id).cloned())?;
            if recorded.as_ref().is_some_and(|r| {
                r.status == "done"
                    || (!r.plan.steps.is_empty() && r.plan.steps.iter().all(|s| s.status == "done"))
            }) {
                continue;
            }

            if recorded.as_ref().is_none_or(|r| r.status == "abandoned") {
                let make_ins = |(ix, iy): (i64, i64)| {
                    let mut e = Entity::new(&drain_inserter, ix, iy, 1, 1, W).role("spoilage");
                    e.filter = Some(SPOILAGE.into());
                    e.spoil_priority = Some("spoiled-first".into());
                    e
                };
                let mut candidates: Vec<Vec<Entity>> = Vec::new();
                let mut push_slots = |slots: &[(i64, i64)]| {
                    if slots.is_empty() {
                        return;
                    }
                    let uncovered: Vec<(i64, i64)> = slots
                        .iter()
                        .copied()
                        .filter(|&s| !tile_covered(s, &all_poles))
                        .collect();
                    if uncovered.is_empty() {
                        candidates.push(slots.iter().copied().map(make_ins).collect());
                    } else if let Some(ref pp) = pole_proto {
                        let pw = pp.size.0.max(1);
                        let ph = pp.size.1.max(1);
                        let pole_spots = [
                            (hx - 1, hy - ph),
                            (hx, hy - ph),
                            (hx + 1, hy - ph),
                            (hx - 1, hy + 3),
                            (hx, hy + 3),
                        ];
                        for (px, py) in pole_spots {
                            let cov = PoleCov {
                                x: px,
                                y: py,
                                w: pw,
                                h: ph,
                                supply: pp.supply_distance,
                                wire: pp.wire_distance,
                            };
                            if !uncovered.iter().all(|&s| tile_covered(s, &[cov])) {
                                continue;
                            }
                            if !all_poles.is_empty() && !wire_reaches_any(cov, &all_poles) {
                                continue;
                            }
                            let mut batch: Vec<Entity> = slots.iter().copied().map(make_ins).collect();
                            batch.push(Entity::new(&pole_name, px, py, pw, ph, N).role("power"));
                            candidates.push(batch);
                        }
                    }
                };

                let mut full_slots = Vec::new();
                if need_top {
                    full_slots.push(slot_top);
                }
                if need_mid {
                    full_slots.push(slot_mid);
                }
                push_slots(&full_slots);
                if need_top && need_mid {
                    push_slots(&[slot_mid]);
                }

                let mut chosen: Option<Vec<Entity>> = None;
                let mut already_live = false;
                for cand in candidates {
                    if cand.iter().any(|e| {
                        e.tiles().any(|t| {
                            occupied_bus_tiles.contains(&t)
                                || asset_tiles.contains(&t)
                                || crate::logistics::base::is_tile_in_boxes(t, &banned)
                        })
                    }) {
                        continue;
                    }
                    let mut check = ctx.bridge().call(
                        "check_placement",
                        json!({
                            "surface": src,
                            "mode": mode.as_str(),
                            "entities": ctx.to_specs(&cand),
                        }),
                    )?;
                    let mut conflict = check["preflight"]["conflict"].as_u64().unwrap_or(0);
                    let mut pblock = check["preflight"]["player_block"].as_u64().unwrap_or(0);
                    let mut exists = check["preflight"]["exists"].as_u64().unwrap_or(0);
                    let has_water = check.list_of("conflicts").iter().any(|row| {
                        matches!(row["reason"].as_str(), Some("water" | "meltable"))
                    });
                    if mode == BuildMode::Instant && conflict > 0 && pblock == 0 && has_water {
                        let mut diff = crate::geometry::bus_layout::Diff {
                            add: cand.clone(),
                            remove: vec![],
                        };
                        if crate::execution::terrain::fill_blocking_water(
                            ctx,
                            &plan_id,
                            &mut check,
                            &mut diff,
                            false,
                        )? {
                            check = ctx.bridge().call(
                                "check_placement",
                                json!({
                                    "surface": src,
                                    "mode": mode.as_str(),
                                    "entities": ctx.to_specs(&cand),
                                }),
                            )?;
                            conflict = check["preflight"]["conflict"].as_u64().unwrap_or(0);
                            pblock = check["preflight"]["player_block"].as_u64().unwrap_or(0);
                            exists = check["preflight"]["exists"].as_u64().unwrap_or(0);
                        }
                    }
                    if conflict == 0 && pblock == 0 {
                        if exists as usize == cand.len() {
                            already_live = true;
                        } else {
                            chosen = Some(cand);
                        }
                        break;
                    }
                }
                if already_live {
                    continue;
                }
                let Some(entities) = chosen else {
                    warnings.push(format!(
                        "{src} 模块 {} 焚烧塔 ({hx},{hy}) 加装高吞吐排腐臂受阻（冲突或供电不足）",
                        m.id
                    ));
                    continue;
                };
                let mut plan = Plan::new(&plan_id, &format!("gleba-spoilage-drain:{src}"), 0.0);
                plan.district_id = district_id.to_string();
                let mut step = PlanStep::new(
                    "drain",
                    "standalone",
                    &format!("为 {src} 模块 {} 焚烧塔 ({hx},{hy}) 加装高吞吐排腐臂", m.id),
                );
                step.params
                    .insert("entities".into(), serde_json::to_value(&entities)?);
                step.params.insert("_skip_follow_up".into(), json!(true));
                plan.steps.push(step);
                let snap = store.save_plan(&plan, Some(src), "pending")?;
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
                    mode: Some(mode),
                    max_steps: 1,
                    wait: true,
                    timeout: 120.0,
                },
            ) {
                Ok(progress) if progress.list_of("left").is_empty() => {
                    for e in &placed_entities {
                        occupied_bus_tiles.extend(e.tiles());
                        asset_tiles.extend(e.tiles());
                        if data.inserters.contains_key(&e.name) {
                            asset_inserters.insert((e.x, e.y));
                        }
                        if let Some(cov) = make_cov(&e.name, e.x, e.y) {
                            all_poles.push(cov);
                        }
                    }
                    retrofitted += 1;
                }
                Ok(progress) => {
                    let _ = store.save_plan(&rec.plan, Some(src), "abandoned");
                    warnings.push(format!(
                        "{src} 模块 {} 高吞吐排腐臂补装未完成（{plan_id}）：{progress}",
                        m.id
                    ));
                }
                Err(err) => {
                    let _ = store.save_plan(&rec.plan, Some(src), "abandoned");
                    warnings.push(format!(
                        "{src} 模块 {} 高吞吐排腐臂补装失败（{plan_id}）：{err}",
                        m.id
                    ));
                }
            }
        }
    }
    Ok((retrofitted, warnings))
}

/// Retrofits Vulcanus `byproduct_buffer` stone sinks so finite steel chests never fill up.
fn ensure_vulcanus_stone_lava_sink(
    ctx: &LogisticsContext,
    src: &str,
    district_id: &str,
    bus: &BusState,
    mode: BuildMode,
) -> Result<(usize, Vec<String>)> {
    crate::execution::byproduct_sink::ensure_vulcanus_stone_lava_sink(
        ctx,
        src,
        district_id,
        bus,
        mode,
    )
}

fn gleba_kickstart_cooldowns(
) -> &'static std::sync::Mutex<HashMap<String, std::time::Instant>> {
    static COOLDOWNS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> =
        std::sync::OnceLock::new();
    COOLDOWNS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Detects a cold-stalled Gleba biochamber bus (nutrients burned out or pentapod-egg seeds
/// spoiled after an upstream clog) during `setup_route` and invokes pure-vanilla
/// `plan_run::gleba_kickstart_bus` with a per-planet wall-clock cooldown.
fn ensure_gleba_biochambers_running(
    ctx: &LogisticsContext,
    src: &str,
    bus: &BusState,
    items: &BTreeMap<String, i64>,
    mode: BuildMode,
    cooldown_key: &str,
    cooldown_secs: u64,
) -> (Option<Json>, Option<String>) {
    if mode == BuildMode::Ghost || crate::rules::surface_ctx::canonical_planet(src) != "gleba" {
        return (None, None);
    }
    let data = ctx.data();
    let has_perishable = items.keys().any(|it| {
        is_perishable_export(it) || data.items.get(it).is_some_and(|p| p.spoil_ticks > 0)
    });
    if !has_perishable {
        return (None, None);
    }
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    let mut has_bio = false;
    for e in bus.modules.iter().flat_map(|m| m.entities.iter()) {
        if e.name == "biochamber" {
            has_bio = true;
            min_x = min_x.min(e.x);
            min_y = min_y.min(e.y);
            max_x = max_x.max(e.x + e.w);
            max_y = max_y.max(e.y + e.h);
        }
    }
    if !has_bio {
        return (None, None);
    }
    if cooldown_secs > 0 {
        let map = gleba_kickstart_cooldowns()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map
            .get(cooldown_key)
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(cooldown_secs))
        {
            return (None, None);
        }
    }
    let audit = match ctx.bridge().call(
        "audit_existing_factory",
        json!({
            "surface": src,
            "area": [[min_x - 2, min_y - 2], [max_x + 2, max_y + 2]],
        }),
    ) {
        Ok(v) => v,
        Err(err) => {
            return (
                None,
                Some(format!("{src} 生物室状态巡检失败：{err}")),
            );
        }
    };
    let rec_stat = |name: &str, key: &str| -> u64 {
        audit["recipes"][name]["status"][key].as_u64().unwrap_or(0)
    };
    if rec_stat("agricultural-science-pack", "working") > 0
        || rec_stat("agricultural-science-pack", "blocked") > 0
    {
        return (None, None);
    }
    let core_no_fuel = [
        "yumako-processing",
        "jellynut-processing",
        "bioflux",
        "nutrients-from-bioflux",
        "nutrients-from-yumako-mash",
        "agricultural-science-pack",
    ]
    .iter()
    .any(|r| rec_stat(r, "other") > 0);
    let egg_machines = audit["recipes"]["pentapod-egg"]["machines"]
        .as_u64()
        .unwrap_or(0);
    let egg_dead = egg_machines > 0
        && rec_stat("pentapod-egg", "working") == 0
        && rec_stat("pentapod-egg", "blocked") == 0;
    if !core_no_fuel && !egg_dead {
        return (None, None);
    }
    if cooldown_secs > 0 {
        gleba_kickstart_cooldowns()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cooldown_key.to_string(), std::time::Instant::now());
    }
    match plan_run::gleba_kickstart_bus(ctx, egg_dead) {
        Ok(info) => (Some(info), None),
        Err(err) => (
            Some(json!({"ok": false, "reason": err.to_string()})),
            Some(format!("{src} 生物室冷重启失败：{err}")),
        ),
    }
}

fn underground_for_belt(belt: &str) -> &'static str {
    match belt {
        "fast-transport-belt" => "fast-underground-belt",
        "express-transport-belt" => "express-underground-belt",
        "turbo-transport-belt" => "turbo-underground-belt",
        _ => "underground-belt",
    }
}

/// Retrofits legacy perishable `export_depot` modules that lack a `spoilage`-filtered purge
/// inserter at inlet belt end `(ox, oy+1)`, preventing spoiled packs on the bus from deadlocking
/// the filtered input inserter at `(ox, oy+2)`. Runs idempotently under the caller's surface lock.
fn ensure_export_depot_inlet_spoilage_purge(
    ctx: &LogisticsContext,
    src: &str,
    district_id: &str,
    bus: &BusState,
    items: &BTreeMap<String, i64>,
    mode: BuildMode,
) -> Result<(usize, Vec<String>)> {
    if mode == BuildMode::Ghost {
        return Ok((0, vec![]));
    }
    let data = ctx.data();
    let is_perishable = |it: &str| {
        is_perishable_export(it) || data.items.get(it).is_some_and(|p| p.spoil_ticks > 0)
    };
    if !items.keys().any(|it| is_perishable(it)) {
        return Ok((0, vec![]));
    }
    let store = district::store(ctx)?;
    let banned = ctx.zones()?.1;
    let mut occupied_bus_tiles: HashSet<(i64, i64)> = HashSet::new();
    for m in bus.modules.iter().chain(&bus.detached) {
        for e in &m.entities {
            occupied_bus_tiles.extend(e.tiles());
        }
    }
    for e in &bus.poles {
        occupied_bus_tiles.extend(e.tiles());
    }
    let mut retrofitted = 0usize;
    let mut warnings = Vec::new();
    for m in bus.modules.iter().filter(|m| m.kind == "export_depot") {
        for p in &m.ports {
            if p.kind != "in" || p.items.len() != 1 {
                continue;
            }
            let item = &p.items[0];
            if !items.contains_key(item) || !is_perishable(item) {
                continue;
            }
            let (ox, oy) = (p.x, p.y);
            if !m
                .entities
                .iter()
                .any(|e| e.name == "steel-chest" && e.x == ox && e.y == oy + 5)
            {
                continue;
            }
            let has_inlet_purge_in_mod = m.entities.iter().any(|e| {
                ((e.x == ox + 1 && e.y == oy + 1) || (e.x == ox - 1 && e.y == oy + 1))
                    && e.filter.as_deref() == Some(SPOILAGE)
            });
            if has_inlet_purge_in_mod {
                continue;
            }
            let plan_id = format!(
                "export-inlet-spoilage-{src}-{}",
                short_hash(&[src, district_id, &m.id, item])
            );
            let mut recorded =
                store.with_snapshot(Some(src), |s| s.plans.get(&plan_id).cloned())?;
            if recorded.as_ref().is_some_and(|r| {
                r.status == "done"
                    || (!r.plan.steps.is_empty()
                        && r.plan.steps.iter().all(|s| s.status == "done"))
            }) {
                continue;
            }
            if recorded.as_ref().is_none_or(|r| r.status == "abandoned") {
                let already_asset = store.with_snapshot(Some(src), |snap| {
                    snap.assets.assets.values().any(|a| {
                        a.owner == "ai"
                            && data.inserters.contains_key(&a.name)
                            && ((a.x == ox + 1 && a.y == oy + 1)
                                || (a.x == ox - 1 && a.y == oy + 1))
                    })
                })?;
                if already_asset {
                    continue;
                }
                let mut stages = 0i64;
                while m.entities.iter().any(|e| {
                    e.name == PROVIDER && e.x == ox + 2 * stages && e.y == oy + 3
                }) {
                    stages += 1;
                }
                let belt_name = m
                    .entities
                    .iter()
                    .find(|e| e.x == ox && e.y == oy + 1 && data.belts.contains_key(&e.name))
                    .map(|e| e.name.clone())
                    .unwrap_or_else(|| bus.belt_now());
                let inserter_name = m
                    .entities
                    .iter()
                    .find(|e| e.x == ox && e.y == oy + 2 && data.inserters.contains_key(&e.name))
                    .map(|e| e.name.clone())
                    .unwrap_or_else(|| ctx.tech().best("inserter", &data, None));
                let pole_name = m
                    .entities
                    .iter()
                    .find(|e| data.poles.contains_key(&e.name))
                    .map(|e| e.name.clone())
                    .unwrap_or_else(|| bus.pole.clone());
                let preferred_ug = underground_for_belt(&belt_name);
                let ug_name = if data.undergrounds.contains_key(preferred_ug)
                    && ctx.tech().entity_enabled(preferred_ug, &data)
                {
                    Some(preferred_ug)
                } else if data.undergrounds.contains_key("underground-belt")
                    && ctx.tech().entity_enabled("underground-belt", &data)
                {
                    Some("underground-belt")
                } else {
                    None
                };

                let mut candidates: Vec<Vec<Entity>> = Vec::new();
                // Candidate 1 (multi-stage FIFO): 5-entity internal underground drop under (ox+3, oy+3)
                // into existing collect belt (ox+3, oy+5), avoiding the legacy pole at (ox+bleed_x, oy+2)
                // and avoiding perpendicular side-loading into an underground belt hood.
                if stages >= 2
                    && m.entities.iter().any(|e| {
                        e.x == ox + 3 && e.y == oy + 5 && data.belts.contains_key(&e.name)
                    })
                {
                    if let Some(ug) = ug_name {
                        let mut arm = Entity::new(&inserter_name, ox + 1, oy + 1, 1, 1, W)
                            .role("spoilage");
                        arm.filter = Some(SPOILAGE.into());
                        arm.spoil_priority = Some("spoiled-first".into());
                        candidates.push(vec![
                            arm,
                            Entity::new(&belt_name, ox + 2, oy + 1, 1, 1, E).role("spoilage"),
                            Entity::new(&belt_name, ox + 3, oy + 1, 1, 1, S).role("spoilage"),
                            Entity::new(ug, ox + 3, oy + 2, 1, 1, S)
                                .ug_kind("input")
                                .role("spoilage"),
                            Entity::new(ug, ox + 3, oy + 4, 1, 1, S)
                                .ug_kind("output")
                                .role("spoilage"),
                        ]);
                    }
                }
                // Candidate 2 (single-chest or fallback): 8-entity west-side bypass directly into
                // existing steel-chest (ox, oy+5) + dedicated pole at (ox-1, oy+3).
                {
                    let mut west_pick = Entity::new(&inserter_name, ox - 1, oy + 1, 1, 1, E)
                        .role("spoilage");
                    west_pick.filter = Some(SPOILAGE.into());
                    west_pick.spoil_priority = Some("spoiled-first".into());
                    let mut west_drop = Entity::new(&inserter_name, ox - 1, oy + 5, 1, 1, W)
                        .role("spoilage");
                    west_drop.filter = Some(SPOILAGE.into());
                    west_drop.spoil_priority = Some("spoiled-first".into());
                    let mut west = vec![west_pick];
                    for dy in 1..=5 {
                        west.push(Entity::new(&belt_name, ox - 2, oy + dy, 1, 1, S).role("spoilage"));
                    }
                    west.push(west_drop);
                    west.push(Entity::new(&pole_name, ox - 1, oy + 3, 1, 1, N).role("power"));
                    candidates.push(west);
                }

                let mut chosen: Option<Vec<Entity>> = None;
                let mut already_live = false;
                for cand in candidates {
                    if cand.iter().any(|e| {
                        e.tiles().any(|t| {
                            occupied_bus_tiles.contains(&t)
                                || crate::logistics::base::is_tile_in_boxes(t, &banned)
                        })
                    }) {
                        continue;
                    }
                    let mut check = ctx.bridge().call(
                        "check_placement",
                        json!({
                            "surface": src,
                            "mode": mode.as_str(),
                            "entities": ctx.to_specs(&cand),
                        }),
                    )?;
                    let mut conflict = check["preflight"]["conflict"].as_u64().unwrap_or(0);
                    let mut pblock = check["preflight"]["player_block"].as_u64().unwrap_or(0);
                    let mut exists = check["preflight"]["exists"].as_u64().unwrap_or(0);
                    let has_water = check.list_of("conflicts").iter().any(|row| {
                        matches!(row["reason"].as_str(), Some("water" | "meltable"))
                    });
                    if mode == BuildMode::Instant && conflict > 0 && pblock == 0 && has_water {
                        let mut diff = crate::geometry::bus_layout::Diff {
                            add: cand.clone(),
                            remove: vec![],
                        };
                        if crate::execution::terrain::fill_blocking_water(
                            ctx,
                            &plan_id,
                            &mut check,
                            &mut diff,
                            false,
                        )? {
                            check = ctx.bridge().call(
                                "check_placement",
                                json!({
                                    "surface": src,
                                    "mode": mode.as_str(),
                                    "entities": ctx.to_specs(&cand),
                                }),
                            )?;
                            conflict = check["preflight"]["conflict"].as_u64().unwrap_or(0);
                            pblock = check["preflight"]["player_block"].as_u64().unwrap_or(0);
                            exists = check["preflight"]["exists"].as_u64().unwrap_or(0);
                        }
                    }
                    if conflict == 0 && pblock == 0 {
                        if exists as usize == cand.len() {
                            already_live = true;
                        } else {
                            chosen = Some(cand);
                        }
                        break;
                    }
                }
                if already_live {
                    continue;
                }
                let Some(entities) = chosen else {
                    warnings.push(format!(
                        "{src} 出口站 {} 的 {item} 入料口补装排腐臂受阻（冲突或禁建区）",
                        m.id
                    ));
                    continue;
                };
                for e in &entities {
                    occupied_bus_tiles.extend(e.tiles());
                }
                let mut plan = Plan::new(&plan_id, &format!("export-inlet-spoilage:{src}"), 0.0);
                plan.district_id = district_id.to_string();
                let mut step = PlanStep::new(
                    "purge",
                    "standalone",
                    &format!("为 {src} 出口站 {item} 入料口补装排腐臂"),
                );
                step.params
                    .insert("entities".into(), serde_json::to_value(&entities)?);
                step.params.insert("_skip_follow_up".into(), json!(true));
                plan.steps.push(step);
                let snap = store.save_plan(&plan, Some(src), "pending")?;
                recorded = snap.plans.get(&plan_id).cloned();
            }
            let recorded = recorded
                .ok_or_else(|| Error::Command("找不到已保存的出口站入料口排腐补装计划".into()))?;
            let progress = plan_run::run_locked(
                ctx,
                recorded,
                plan_run::Options {
                    mode: Some(mode),
                    max_steps: 1,
                    wait: true,
                    timeout: 120.0,
                },
            )?;
            if !progress.list_of("left").is_empty() {
                return Err(Error::Command(format!(
                    "{src} 出口站入料口排腐补装未完成（{plan_id}）：{progress}"
                )));
            }
            retrofitted += 1;
        }
    }
    Ok((retrofitted, warnings))
}

fn collect_bus_roboports(bus: &BusState) -> Vec<Point> {
    let mut out = Vec::new();
    for m in bus.modules.iter().chain(&bus.detached) {
        if !matches!(m.kind.as_str(), "depot" | "export_depot")
            || m.info.get("mall") == Some(&Json::Bool(true))
        {
            continue;
        }
        for e in &m.entities {
            if e.name == ROBOPORT {
                let pt = e.center();
                if !out.iter().any(|&q| near_point(pt, q)) {
                    out.push(pt);
                }
            }
        }
    }
    out
}

fn collect_all_roboports(bus: &BusState, asset_ports: &[Point]) -> Vec<Point> {
    let mut out = collect_bus_roboports(bus);
    for &pt in asset_ports {
        if !out.iter().any(|&q| near_point(pt, q)) {
            out.push(pt);
        }
    }
    out
}

/// Items that should remain inside the destination `cargo-landing-pad` (which acts as
/// a native Factorio 2.0 passive provider chest in its logistic network) rather than
/// consuming Nauvis `p10:s63-landing`'s 6 finite north belt-unloader slots:
/// - Robots (`construction-robot`, `logistic-robot`)
/// - Transit intermediates forwarded Nauvis -> Aquilo (`tungsten-plate`, `tungsten-carbide`)
/// - Aquilo-only finished platform equipment for `shattered_dreadnought`
pub(crate) fn keep_in_landing_pad(item: &str) -> bool {
    matches!(
        item,
        "construction-robot"
            | "logistic-robot"
            | "tungsten-plate"
            | "tungsten-carbide"
            | "cryogenic-plant"
            | "fusion-reactor"
            | "fusion-generator"
            | "fusion-power-cell"
            | "fluoroketone-cold-barrel"
            | "railgun-turret"
    )
}

fn ensure_route_landing_unloaders(
    ctx: &LogisticsContext,
    dst: &str,
    items: &BTreeMap<String, i64>,
    mode: BuildMode,
) -> Result<(Json, Vec<String>)> {
    let unload_items: Vec<String> = items
        .keys()
        .filter(|it| !keep_in_landing_pad(it.as_str()))
        .cloned()
        .collect();
    if unload_items.is_empty() {
        return Ok((json!({"ok": true, "skipped": "kept_in_landing_pad"}), vec![]));
    }
    let store = district::store(ctx)?;
    let found = store.with_snapshot(Some(dst), |snap| {
        let mut cands: Vec<(String, String, String, HashSet<String>)> = Vec::new();
        for (did, blob) in &snap.district_data {
            let Some(bus) = blob.get("bus_state") else {
                continue;
            };
            let Some(mods) = bus.get("modules").and_then(Json::as_array) else {
                continue;
            };
            if let Some(m) = mods.iter().find(|m| {
                m.get("kind").and_then(Json::as_str) == Some("landing")
                    && m.get("entities")
                        .and_then(Json::as_array)
                        .is_some_and(|ents| {
                            ents.iter()
                                .any(|e| e.get("name").and_then(Json::as_str) == Some("cargo-landing-pad"))
                        })
            }) {
                let Some(mid) = m.get("id").and_then(Json::as_str) else {
                    continue;
                };
                let pole = bus
                    .get("pole")
                    .and_then(Json::as_str)
                    .unwrap_or("small-electric-pole")
                    .to_string();
                let exports: HashSet<String> = m
                    .get("ports")
                    .and_then(Json::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|p| p.get("kind").and_then(Json::as_str) == Some("out"))
                    .filter_map(|p| {
                        let items = p.get("items")?.as_array()?;
                        if items.len() == 1 {
                            items[0].as_str().map(str::to_owned)
                        } else {
                            None
                        }
                    })
                    .collect();
                cands.push((did.clone(), mid.to_string(), pole, exports));
            }
        }
        cands.sort_by(|a, b| a.0.cmp(&b.0));
        cands.into_iter().next()
    })?;
    let Some((district_id, module_id, pole, existing_exports)) = found else {
        return Ok((
            json!({"ok": true, "skipped": "no_bus_landing_module"}),
            vec![],
        ));
    };
    let missing: Vec<String> = unload_items
        .iter()
        .filter(|it| !existing_exports.contains(*it))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok((
            json!({
                "ok": true,
                "surface": dst,
                "district": district_id,
                "module": module_id,
                "added": [],
                "skipped": "already_exported",
            }),
            vec![],
        ));
    }
    if mode == BuildMode::Ghost {
        return Ok((
            json!({
                "ok": true,
                "surface": dst,
                "district": district_id,
                "module": module_id,
                "skipped": "ghost_mode",
                "missing": missing,
            }),
            vec![format!(
                "{dst} 虚影模式下跳过着陆台 {module_id} 卸货口增补（待增补：{}）",
                missing.join(", ")
            )],
        ));
    }
    let dst_ctx = ctx.with_surface_and_district(dst, &district_id);
    let _ = dst_ctx.perception.refresh_game_data();
    let data = dst_ctx.data();
    let tech = dst_ctx.tech();
    let default_inserter = tech.best("inserter", &data, None);
    let bulk_ready =
        tech.entity_enabled("bulk-inserter", &data) && data.inserters.contains_key("bulk-inserter");
    let mut key_parts: Vec<&str> = vec![dst, &district_id, &module_id];
    for it in &missing {
        key_parts.push(it.as_str());
    }
    let plan_id = format!("landing-export-{dst}-{}", short_hash(&key_parts));
    let mut recorded = store.with_snapshot(Some(dst), |s| s.plans.get(&plan_id).cloned())?;
    if recorded.is_none() {
        let mut plan = Plan::new(&plan_id, &format!("landing-export:{dst}"), 0.0);
        plan.district_id = district_id.clone();
        let mut prev_id: Option<String> = None;
        for (i, item) in missing.iter().enumerate() {
            let sid = format!("u{}-{}", i + 1, item);
            let mut step = PlanStep::new(
                &sid,
                "landing_export",
                &format!("着陆台 {module_id} 增补 {item} 卸货口"),
            );
            if let Some(prev) = &prev_id {
                step.needs.push(prev.clone());
            }
            let item_inserter = if item == "agricultural-science-pack" && bulk_ready {
                "bulk-inserter"
            } else {
                default_inserter.as_str()
            };
            step.params.insert("module_id".into(), json!(module_id));
            step.params.insert("item".into(), json!(item));
            step.params.insert("rate".into(), json!(0.5));
            step.params.insert("inserter".into(), json!(item_inserter));
            step.params.insert("pole".into(), json!(pole));
            plan.steps.push(step);
            prev_id = Some(sid);
        }
        let snap = store.save_plan(&plan, Some(dst), "pending")?;
        recorded = snap.plans.get(&plan_id).cloned();
    }
    let recorded =
        recorded.ok_or_else(|| Error::Command("找不到已保存的着陆台卸货升级计划".into()))?;
    let max_steps = recorded.plan.steps.len().max(1);
    let progress = plan_run::run_locked(
        &dst_ctx,
        recorded,
        plan_run::Options {
            mode: Some(mode),
            max_steps,
            wait: true,
            timeout: 120.0,
        },
    )?;
    if !progress.list_of("left").is_empty() {
        return Err(Error::Command(format!(
            "{dst} 着陆台 {module_id} 卸货升级未完成（{plan_id}）：{progress}"
        )));
    }
    Ok((
        json!({
            "ok": true,
            "surface": dst,
            "district": district_id,
            "module": module_id,
            "added": missing,
            "plan": plan_id,
        }),
        vec![],
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QuotaTopUp {
    module_id: String,
    item: String,
    const_pos: Json,
    expected: i64,
    delta: i64,
    target: i64,
}

fn depot_quota_targets(
    bus: &BusState,
    depot_id: &str,
    bill: &BTreeMap<String, i64>,
) -> Result<Vec<QuotaTopUp>> {
    let mut seen_mods = HashSet::new();
    let mut out = Vec::new();
    for tap in bus.taps.iter().filter(|t| t.module == depot_id) {
        let Some(lane) = bus
            .lanes
            .iter()
            .find(|l| l.index == tap.lane && l.quota)
        else {
            continue;
        };
        let Some(&delta) = bill.get(&lane.item).filter(|&&n| n > 0) else {
            continue;
        };
        let mut sources = bus
            .feeds
            .iter()
            .filter(|f| f.lane == tap.lane && f.c == lane.fc);
        let Some(source_id) = sources
            .next()
            .filter(|_| sources.next().is_none())
            .map(|f| f.module.as_str())
        else {
            continue;
        };
        if !seen_mods.insert(source_id.to_string()) {
            continue;
        }
        let Some(quota) = bus
            .module(source_id)
            .and_then(|m| m.info.get("quota"))
            .filter(|q| q.is_object() && q["item"] == lane.item && q["const"].is_array())
        else {
            continue;
        };
        let expected = quota["grant"]
            .as_i64()
            .filter(|&n| i32::try_from(n).is_ok())
            .ok_or_else(|| Error::Command(format!("产线 {source_id} 的账本定额无效")))?;
        let target = expected
            .checked_add(delta)
            .filter(|&n| i32::try_from(n).is_ok())
            .ok_or_else(|| Error::Command(format!("产线 {source_id} 的追加定额超出组合器范围")))?;
        out.push(QuotaTopUp {
            module_id: source_id.to_string(),
            item: lane.item.clone(),
            const_pos: quota["const"].clone(),
            expected,
            delta,
            target,
        });
    }
    out.sort_by(|a, b| a.module_id.cmp(&b.module_id));
    Ok(out)
}

fn network_item_totals_from_list(list: &[Json]) -> HashMap<String, i64> {
    let mut totals = HashMap::new();
    for net in list {
        if let Some(items) = net.get("items").and_then(Json::as_object) {
            for (k, v) in items {
                if let Some(n) = v.as_i64() {
                    *totals.entry(k.clone()).or_insert(0) += n;
                }
            }
        }
    }
    totals
}

fn network_item_totals(launch_result: &Json) -> HashMap<String, i64> {
    network_item_totals_from_list(crate::core::utils::lua_list(
        &launch_result["status"]["network"],
    ))
}

/// 当补给站账本尚未记录 `funded_platforms`（例如首艘船在升级到本版本前已发射），
/// 判定首船初始定额是否已被旧船消耗：
/// - 起步包与平台基座均达上限且库存耗尽，或
/// - 起步包已达上限且至少 2 类核心船体部件组合器均已达上限但物流网库存为 0（覆盖起步包/基座因传送带滞留多产 1 份仍需追补其余部件的场景）。
fn initial_depot_grant_spent(
    targets: &[QuotaTopUp],
    live_list: &[Json],
    net_items: &HashMap<String, i64>,
) -> bool {
    let mut starter_passed = false;
    let mut starter_spent = false;
    let mut has_foundation = false;
    let mut foundation_spent = false;
    let mut spent_components = 0usize;
    for (idx, u) in targets.iter().enumerate() {
        let Some(st) = live_list.get(idx).filter(|s| s["ok"] == true) else {
            continue;
        };
        let (Some(g), Some(passed)) = (st["g"].as_i64(), st["passed"].as_i64()) else {
            continue;
        };
        let avail = net_items.get(&u.item).copied().unwrap_or(0);
        if u.item == STARTER_PACK {
            starter_passed = passed >= g;
            starter_spent = passed >= g && avail == 0;
        } else if u.item == crate::geometry::templates::platform::FOUNDATION {
            has_foundation = true;
            foundation_spent = passed >= g && avail < u.delta / 2;
        } else if passed >= g && avail == 0 {
            spent_components += 1;
        }
    }
    (starter_spent && (!has_foundation || foundation_spent))
        || (starter_passed && spent_components >= 2)
}

/// 同一补给站复用发射第 2、3 艘同型太空平台（如 Stage 13 `Fulgora freighter`、Stage 14 `Gleba freighter`、
/// Stage 15 第二艘 `Aquilo holmium cruiser`）时，按平台清单通过幂等 `quota_cas` 自动追补各定额产线，
/// 并在账本 `depot.info["funded_platforms"]` 原子登记已资助平台名：
/// - 首艘船认领 `plan_platform` 建站初始定额（不重复翻倍）；
/// - 同一平台名重试（`retry_safe`）幂等零增量；
/// - 中途断线重试依托 `quota_cas`（`g == target` 直接成功）不双倍放行。
fn ensure_launch_platform_quotas(
    ctx: &LogisticsContext,
    depot_id: &str,
    platform_name: &str,
    layout_name: &str,
    launch_result: &Json,
) -> Result<Option<Json>> {
    ensure_launch_platform_quotas_for_key(
        ctx,
        depot_id,
        platform_name,
        platform_name,
        layout_name,
        launch_result,
    )
}

fn ensure_launch_platform_quotas_for_key(
    ctx: &LogisticsContext,
    depot_id: &str,
    platform_name: &str,
    funding_key: &str,
    layout_name: &str,
    launch_result: &Json,
) -> Result<Option<Json>> {
    let Some(state) = ctx.bus_state(None) else {
        return Ok(None);
    };
    if state.module(depot_id).is_none() {
        return Ok(None);
    }
    let lay = crate::geometry::templates::platform::platform_layout(layout_name, &ctx.data())
        .map_err(|e| Error::Command(e.to_string()))?;
    let mut bill = lay.bill();
    bill.insert(STARTER_PACK.into(), 1);
    let mut funded: Vec<String> = state
        .module(depot_id)
        .and_then(|m| m.info.get("funded_platforms"))
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter_map(Json::as_str)
        .map(str::to_owned)
        .collect();
    if funded.iter().any(|p| p == funding_key) {
        return Ok(Some(json!({
            "depot": depot_id,
            "already_funded": true,
            "top_up": false,
            "updated": 0,
            "funded_platforms": funded,
        })));
    }
    let targets = depot_quota_targets(&state, depot_id, &bill)?;
    if targets.is_empty() {
        return Ok(None);
    }
    let surface = ctx.surface();
    let needs_top_up = if !funded.is_empty() {
        true
    } else if launch_result["platform"]["state"] == "waiting_for_starter_pack"
        && targets.iter().any(|u| u.item == STARTER_PACK)
    {
        let units: Vec<_> = targets
            .iter()
            .map(|u| json!({"c": u.const_pos, "i": u.item}))
            .collect();
        let live = ctx.bridge().call(
            "quota_status",
            json!({"list": units, "surface": surface}),
        )?;
        let net_items = network_item_totals(launch_result);
        initial_depot_grant_spent(&targets, live.list_of("list"), &net_items)
    } else {
        false
    };

    let mut bus = BusManager::new(state, ctx.data());
    let mut updated = 0usize;
    if needs_top_up {
        for u in &targets {
            let args = json!({
                "c": u.const_pos,
                "i": u.item,
                "expected": u.expected,
                "target": u.target,
                "surface": surface,
            });
            let res = ctx.bridge().call("quota_cas", args)?;
            if res["reason"] == "grant_changed" {
                return Err(Error::Command(format!(
                    "发射平台 {platform_name} 追补产线 {}（{}）定额失败：游戏内定额已变动（当前 {:?}，期望 {}）",
                    u.module_id, u.item, res["g"], u.expected
                )));
            }
            if res["ok"] != true || res["g"] != u.target {
                return Err(Error::Command(format!(
                    "发射平台 {platform_name} 无法安全确认产线 {}（{}）追补定额至 {}",
                    u.module_id, u.item, u.target
                )));
            }
            if let Some(q) = bus
                .state
                .module_mut(&u.module_id)
                .and_then(|m| m.info.get_mut("quota"))
                .filter(|q| q.is_object())
            {
                q["grant"] = json!(u.target);
            }
            updated += 1;
        }
    }
    funded.push(funding_key.to_string());
    if let Some(depot) = bus.state.module_mut(depot_id) {
        depot
            .info
            .insert("funded_platforms".into(), json!(funded.clone()));
    }
    let mut tx = WorldTransaction::new(format!("launch_quota:{funding_key}"));
    district::bus_delta(ctx, &bus, district::lease(ctx, &bus, None)?, &mut tx)?;
    district::store(ctx)?.commit(&tx, Some(&surface))?;
    Ok(Some(json!({
        "depot": depot_id,
        "already_funded": false,
        "top_up": needs_top_up,
        "updated": updated,
        "funded_platforms": funded,
    })))
}

fn find_home_launch_district(ctx: &LogisticsContext, home: &str) -> Result<Option<String>> {
    let store = district::store(ctx)?;
    store.with_snapshot(Some(home), |snap| {
        let mut cands: Vec<(usize, String)> = Vec::new();
        for (did, blob) in &snap.district_data {
            let Some(raw) = blob.get("bus_state") else {
                continue;
            };
            let Ok(bus) = serde_json::from_value::<BusState>(raw.clone()) else {
                continue;
            };
            let silo_count = bus
                .modules
                .iter()
                .chain(&bus.detached)
                .filter(|m| m.kind == "silo")
                .flat_map(|m| m.entities.iter())
                .filter(|e| e.name == "rocket-silo")
                .count();
            let has_depot = bus.modules.iter().any(|m| {
                m.kind == "depot"
                    && m.info.get("mall") != Some(&Json::Bool(true))
                    && m.entities.iter().any(|e| depot_intake(e).is_some())
            });
            if silo_count > 0 && has_depot {
                cands.push((silo_count, did.clone()));
            }
        }
        cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        cands.into_iter().next().map(|(_, d)| d)
    })
}

fn mark_platform_draw_hook_done(ctx: &LogisticsContext, surface: &str, name: &str) {
    let Ok(store) = district::store(ctx) else {
        return;
    };
    let hid = format!("platform:{name}:draw_ghosts");
    let pending = store
        .with_snapshot(Some(surface), |snap| {
            snap.hooks.get(&hid).filter(|h| h.status == "pending").cloned()
        })
        .ok()
        .flatten();
    if let Some(mut hook) = pending {
        hook.status = "done".into();
        let mut tx = WorldTransaction::new(format!("hook_done:{hid}"));
        tx.upsert_hooks.push(hook);
        let _ = store.commit(&tx, Some(surface));
    }
}

/// Pure-vanilla replacement of a permanently stranded OR already-destroyed AI platform:
/// - When `exists == true`: strictly requires `stranded_remote == true` & `ai_owned == true`,
///   verifies the home shipyard is ready, retires the wreck via `platform_retire_stranded`
///   (vanilla `p.destroy`, zero refunded materials), then launches and builds a fresh ship.
/// - When `exists != true`: verifies the home shipyard is ready and calls
///   `platform_retire_stranded` to verify the name was an AI-owned platform whose hull was
///   destroyed (`already_destroyed == true`, rejecting unregistered names and player ships),
///   recovers the exact `previous_index` for idempotent quota funding (`{name}#r{prev_index}`),
///   and launches & completes the replacement ship on `home` using normal rockets.
#[allow(clippy::too_many_arguments)]
fn replace_stranded_platform_if_needed(
    ctx: &LogisticsContext,
    name: &str,
    home: &str,
    layout_hint: Option<&str>,
    mode: BuildMode,
    max_wait_s: u64,
    poll_sleep_ms: u64,
) -> Result<Option<Json>> {
    if mode == BuildMode::Ghost {
        return Ok(None);
    }
    let Some(layout_name) = layout_hint.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lay = match crate::geometry::templates::platform::platform_layout(layout_name, &ctx.data()) {
        Ok(l) => l,
        Err(_) => return Ok(None),
    };
    let status = ctx.bridge().call(
        "platform_status",
        json!({"name": name, "surface": home, "home": home, "silos": []}),
    )?;
    let exists = status["exists"] == true;
    if exists
        && (status["stranded_remote"] != true || status["ai_owned"] != true)
    {
        return Ok(None);
    }

    // Verify the home shipyard (silos + depot + live logistic network) BEFORE retiring/clearing.
    let home_district = match find_home_launch_district(ctx, home)? {
        Some(d) => d,
        None if !exists => return Ok(None),
        None => {
            return Err(Error::Command(format!(
                "平台 {name} 在外星轨道永久搁浅，但母星 {home} 缺少含发射井与补给站的发射区，无法建造替补船"
            )));
        }
    };
    let home_ctx = ctx.with_surface_and_district(home, &home_district);
    let Some(bus) = home_ctx.bus_state(None) else {
        return Err(Error::Command(format!(
            "母星发射区 {home_district} 缺少总线状态，无法建造替补平台 {name}"
        )));
    };
    let modules: Vec<_> = bus.modules.iter().chain(&bus.detached).collect();
    let silo_entities: Vec<_> = modules
        .iter()
        .filter(|m| m.kind == "silo")
        .flat_map(|m| m.entities.iter())
        .filter(|e| e.name == "rocket-silo")
        .collect();
    let silos: Vec<_> = silo_entities.iter().map(|e| center(e)).collect();
    let depot = bus
        .modules
        .iter()
        .rev()
        .find(|m| m.kind == "depot" && m.info.get("mall") != Some(&Json::Bool(true)));
    let latest: Vec<_> = depot
        .into_iter()
        .flat_map(|m| m.entities.iter())
        .filter_map(depot_intake)
        .collect();
    if silos.is_empty() || latest.is_empty() {
        return Err(Error::Command(format!(
            "母星发射区 {home_district} 缺少可用发射井或补给站，无法建造替补平台 {name}"
        )));
    }
    let mut live_intakes = Vec::new();
    for &p in &latest {
        let rows = probe_network(&home_ctx, &[p])?;
        if one_live_network(&rows, 1) {
            live_intakes.push(p);
        }
    }
    if live_intakes.is_empty() {
        return Err(Error::Command(format!(
            "母星发射区 {home_district} 补给站未接入实际物流网，拒绝重建平台 {name}"
        )));
    }
    let all_ports: Vec<_> = modules
        .iter()
        .filter(|m| {
            matches!(m.kind.as_str(), "depot" | "export_depot")
                && m.info.get("mall") != Some(&Json::Bool(true))
        })
        .flat_map(|m| m.entities.iter())
        .filter(|e| e.name == ROBOPORT)
        .map(Entity::center)
        .collect();
    let bounds: Vec<_> = silo_entities
        .iter()
        .map(|e| (e.x as f64, e.y as f64, (e.x + e.w) as f64, (e.y + e.h) as f64))
        .collect();
    if !depot_reaches_silo(&live_intakes, &all_ports, &bounds) {
        return Err(Error::Command(format!(
            "母星发射区 {home_district} 补给站未与发射井连通，拒绝重建平台 {name}"
        )));
    }
    let live_silos = live_depot_silos(&home_ctx, &live_intakes, &all_ports, &bounds)?;
    if live_silos.is_empty() {
        return Err(Error::Command(format!(
            "母星发射区 {home_district} 发射井未在补给站物流网覆盖内，拒绝重建平台 {name}"
        )));
    }
    let launch_silos: Vec<_> = live_silos.into_iter().map(|i| silos[i].clone()).collect();
    let ports: Vec<_> = latest.iter().map(|&(x, y)| vec![x, y]).collect();
    let pads: Vec<_> = modules
        .iter()
        .filter(|m| m.kind == "landing")
        .flat_map(|m| m.entities.iter())
        .filter(|e| e.name == "cargo-landing-pad")
        .map(center)
        .collect();

    // 1) Retire stranded wreck OR clear stale AI owner entry for an already-destroyed hull.
    let retired = home_ctx.bridge().call(
        "platform_retire_stranded",
        json!({"name": name, "home": home}),
    )?;
    if retired["ok"] != true {
        if !exists {
            return Ok(None);
        }
        return Err(Error::Command(format!(
            "退役外星永久搁浅平台 {name} 失败：{retired}"
        )));
    }
    let already_destroyed = retired["already_destroyed"] == true;
    let prev_index = retired["previous_index"].as_u64().unwrap_or(0);
    if !exists && !already_destroyed {
        return Ok(None);
    }

    // 2) If a live wreck was just retired, wait for Factorio's 1-tick deletion to finish.
    if !already_destroyed {
        let delete_deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut deleted = false;
        while std::time::Instant::now() < delete_deadline {
            let probe = home_ctx.bridge().call(
                "platform_status",
                json!({"name": name, "surface": home, "home": home, "silos": []}),
            )?;
            if probe["exists"] == false {
                deleted = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(poll_sleep_ms.clamp(1, 250)));
        }
        if !deleted {
            return Err(Error::Command(format!(
                "旧搁浅平台 {name}（index={prev_index}）在 15s 内未完成销毁，取消重建以防重名冲突"
            )));
        }
    }

    // 3) Launch a fresh replacement platform on home and top up depot quotas with a unique key.
    let home_logistics = InterplanetaryLogistics::new(home_ctx.clone());
    let launch_res = home_logistics.launch_platform_stage(
        name,
        layout_name,
        Some(home),
        &launch_silos,
        &pads,
        json!({"ok": true, "linked": true, "added": 0}),
        &ports,
    )?;
    let new_index = launch_res["platform"]["index"]
        .as_u64()
        .filter(|&i| i > 0)
        .ok_or_else(|| Error::Command(format!("替补平台 {name} 未返回有效编号")))?;
    let funding_key = if prev_index > 0 {
        format!("{name}#r{prev_index}")
    } else {
        let prefix = format!("{name}#rebuild");
        let next_n = depot
            .and_then(|m| m.info.get("funded_platforms"))
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
            .filter_map(Json::as_str)
            .filter_map(|s| s.strip_prefix(&prefix).and_then(|t| t.parse::<u64>().ok()))
            .max()
            .unwrap_or(0)
            + 1;
        format!("{prefix}{next_n}")
    };
    let quotas_res = if let Some(depot_mod) = depot {
        ensure_launch_platform_quotas_for_key(
            &home_ctx,
            &depot_mod.id,
            name,
            &funding_key,
            layout_name,
            &launch_res,
        )?
    } else {
        None
    };
    let waiting_starter = launch_res["platform"]["state"] == "waiting_for_starter_pack";
    let _ = share_launch_bus_taps(&home_ctx, waiting_starter, None);

    // 4) Wait for starter pack -> hub ready -> draw ghosts -> finish construction in home orbit.
    let mut ghosts_drawn = launch_res["ghosts"]["ready"] == true;
    let mut hub_ready = launch_res["status"]["hub"] == true;
    let mut built_complete = false;
    let build_deadline = std::time::Instant::now() + std::time::Duration::from_secs(max_wait_s);
    while std::time::Instant::now() < build_deadline {
        let cur = home_ctx.bridge().call(
            "platform_status_owned",
            json!({"name": name, "index": new_index, "surface": home, "home": home, "silos": launch_silos}),
        )?;
        if cur["exists"] != true {
            return Err(Error::Command(format!(
                "替补平台 {name}（index={new_index}）在建造阶段意外消失"
            )));
        }
        if cur["hub"] == true {
            hub_ready = true;
            if !ghosts_drawn {
                let mut gargs = json!({"name": name, "index": new_index, "layout": layout_name});
                if let serde_json::Value::Object(m) = lay.ghost_spec() {
                    for (k, v) in m {
                        gargs[k] = v;
                    }
                }
                let gh = home_ctx.bridge().call("platform_ghosts_owned", gargs)?;
                if gh["ready"] == true {
                    ghosts_drawn = true;
                    mark_platform_draw_hook_done(&home_ctx, home, name);
                    continue;
                }
            } else {
                let _ = sync_construction_tail(&home_ctx, name, &cur);
                let _ = sync_docked_hull_repair_quotas(&home_ctx, name, Some(layout_name), &cur);
                let missing = missing_platform_items(&cur);
                if !missing.is_empty() {
                    let _ = share_launch_bus_taps(&home_ctx, false, Some(&missing));
                }
                let eg = cur["entity_ghosts"].as_u64().unwrap_or(0);
                let tg = cur["tile_ghosts"].as_u64().unwrap_or(0);
                let thr = cur["thrusters"].as_u64().unwrap_or(0);
                if eg == 0 && tg == 0 && thr > 0 {
                    built_complete = true;
                    break;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(poll_sleep_ms.max(1)));
    }
    if !hub_ready || !ghosts_drawn {
        return Err(Error::Command(format!(
            "替补平台 {name}（index={new_index}）在 {max_wait_s}s 内未完成起步包发射与虚影绘制（hub_ready={hub_ready}, ghosts_drawn={ghosts_drawn}）"
        )));
    }
    Ok(Some(json!({
        "replaced": true,
        "rebuilt_destroyed": already_destroyed,
        "previous_index": prev_index,
        "new_index": new_index,
        "home": home,
        "district": home_district,
        "layout": layout_name,
        "built_complete": built_complete,
        "retired": retired,
        "launch_quotas": quotas_res,
    })))
}

fn ghost_repair_demand(status: &Json) -> BTreeMap<String, i64> {
    let mut demand = BTreeMap::new();
    if let Some(ghosts) = status.get("ghost_items").and_then(Json::as_object) {
        for (item, cnt_val) in ghosts {
            let cnt = cnt_val.as_i64().unwrap_or(0);
            if cnt > 0 {
                *demand.entry(item.clone()).or_insert(0) += cnt;
            }
        }
    }
    let tile_ghosts = status["tile_ghosts"].as_i64().unwrap_or(0);
    if tile_ghosts > 0
        && !demand.contains_key(crate::geometry::templates::platform::FOUNDATION)
    {
        demand.insert(
            crate::geometry::templates::platform::FOUNDATION.into(),
            tile_ghosts,
        );
    }
    demand
}

fn json_entity_center(e: &Json) -> Option<Vec<f64>> {
    let x = e.get("x")?.as_f64()?;
    let y = e.get("y")?.as_f64()?;
    let w = e.get("w").and_then(Json::as_f64).unwrap_or(1.0);
    let h = e.get("h").and_then(Json::as_f64).unwrap_or(1.0);
    Some(vec![x + w / 2.0, y + h / 2.0])
}

fn collect_surface_silos(
    store: &crate::world::WorldStore,
    surface: &str,
) -> Result<Vec<Vec<f64>>> {
    store.with_snapshot(Some(surface), |snap| {
        let mut out = Vec::new();
        let mut dids: Vec<&String> = snap.district_data.keys().collect();
        dids.sort();
        for did in dids {
            let Some(bus) = snap
                .district_data
                .get(did)
                .and_then(|blob| blob.get("bus_state"))
            else {
                continue;
            };
            for key in ["modules", "detached"] {
                let Some(mods) = bus.get(key).and_then(Json::as_array) else {
                    continue;
                };
                for m in mods {
                    let Some(ents) = m.get("entities").and_then(Json::as_array) else {
                        continue;
                    };
                    for e in ents {
                        if e.get("name").and_then(Json::as_str) == Some("rocket-silo") {
                            if let Some(c) = json_entity_center(e) {
                                out.push(c);
                            }
                        }
                    }
                }
            }
        }
        out
    })
}

/// Locate the home-surface quota depot serving `platform_name` for hull repairs.
/// Searches every district on `home_surface` (so calls from remote surfaces such as Vulcanus
/// still resolve `bus-nauvis-orbit` depots): prefers an exact `funded_platforms` registration,
/// then highest overlap with `ghost_demand` (and optional `layout_hint` bill), breaking ties by
/// newest depot module index.
fn find_home_depot_for_repair(
    ctx: &LogisticsContext,
    home_surface: &str,
    platform_name: &str,
    layout_hint: Option<&str>,
    ghost_demand: &BTreeMap<String, i64>,
) -> Result<Option<(String, String)>> {
    let store = district::store(ctx)?;
    let hint_bill: Option<BTreeMap<String, i64>> = layout_hint
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .and_then(|h| {
            crate::geometry::templates::platform::platform_layout(h, &ctx.data())
                .ok()
                .map(|lay| lay.bill())
        });
    store.with_snapshot(Some(home_surface), |snap| {
        let mut dids: Vec<&String> = snap.district_data.keys().collect();
        dids.sort();
        // Score tuple: (funded_match, ghost_overlap, bill_overlap, quota_taps, module_idx, district_id, depot_id)
        let mut best: Option<(bool, usize, usize, usize, usize, String, String)> = None;
        for did in dids {
            let Some(bus) = snap
                .district_data
                .get(did)
                .and_then(|blob| blob.get("bus_state"))
            else {
                continue;
            };
            let Some(mods) = bus.get("modules").and_then(Json::as_array) else {
                continue;
            };
            let quota_lanes: HashMap<i64, &str> = bus
                .get("lanes")
                .and_then(Json::as_array)
                .into_iter()
                .flatten()
                .filter(|l| l.get("quota").and_then(Json::as_bool) == Some(true))
                .filter_map(|l| Some((l.get("index")?.as_i64()?, l.get("item")?.as_str()?)))
                .collect();
            let taps = bus.get("taps").and_then(Json::as_array);
            for (midx, m) in mods.iter().enumerate() {
                if m.get("kind").and_then(Json::as_str) != Some("depot")
                    || m.get("info").and_then(|i| i.get("mall")) == Some(&Json::Bool(true))
                {
                    continue;
                }
                let Some(mid) = m.get("id").and_then(Json::as_str) else {
                    continue;
                };
                let quota_items: HashSet<&str> = taps
                    .into_iter()
                    .flatten()
                    .filter(|t| t.get("module").and_then(Json::as_str) == Some(mid))
                    .filter_map(|t| t.get("lane").and_then(Json::as_i64))
                    .filter_map(|idx| quota_lanes.get(&idx).copied())
                    .collect();
                if quota_items.is_empty() {
                    continue;
                }
                let funded_match = m
                    .get("info")
                    .and_then(|i| i.get("funded_platforms"))
                    .and_then(Json::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|v| v.as_str() == Some(platform_name))
                    });
                let ghost_overlap = ghost_demand
                    .keys()
                    .filter(|it| quota_items.contains(it.as_str()))
                    .count();
                let bill_overlap = hint_bill
                    .as_ref()
                    .map(|bill| {
                        bill.keys()
                            .filter(|it| quota_items.contains(it.as_str()))
                            .count()
                    })
                    .unwrap_or(0);
                if !funded_match && ghost_overlap == 0 && bill_overlap == 0 {
                    continue;
                }
                let cand = (
                    funded_match,
                    ghost_overlap,
                    bill_overlap,
                    quota_items.len(),
                    midx,
                    did.clone(),
                    mid.to_string(),
                );
                if best.as_ref().is_none_or(|cur| cand > *cur) {
                    best = Some(cand);
                }
            }
        }
        best.map(|(_, _, _, _, _, did, dep)| (did, dep))
    })
}

fn clear_hull_repair_grants_on_surface(
    ctx: &LogisticsContext,
    home_surface: &str,
    platform_name: &str,
) -> Result<()> {
    let store = district::store(ctx)?;
    let to_clear: Vec<(String, Json, Vec<String>)> = store.with_snapshot(Some(home_surface), |snap| {
        let mut out = Vec::new();
        for (did, blob) in &snap.district_data {
            let Some(mods) = blob
                .get("bus_state")
                .and_then(|v| v.get("modules"))
                .and_then(Json::as_array)
            else {
                continue;
            };
            let depot_ids: Vec<String> = mods
                .iter()
                .filter(|m| {
                    m.get("kind").and_then(Json::as_str) == Some("depot")
                        && m.get("info")
                            .and_then(|i| i.get("repair_grants"))
                            .and_then(Json::as_object)
                            .is_some_and(|rg| rg.contains_key(platform_name))
                })
                .filter_map(|m| m.get("id").and_then(Json::as_str).map(str::to_owned))
                .collect();
            if !depot_ids.is_empty() {
                out.push((did.clone(), blob.clone(), depot_ids));
            }
        }
        out
    })?;
    for (did, old, depot_ids) in to_clear {
        let mut bus: BusState = serde_json::from_value(
            old.get("bus_state")
                .cloned()
                .ok_or_else(|| Error::Command("工业区账本缺少 bus_state".into()))?,
        )?;
        for dep_id in depot_ids {
            if let Some(rg) = bus
                .module_mut(&dep_id)
                .and_then(|m| m.info.get_mut("repair_grants"))
                .and_then(Json::as_object_mut)
            {
                rg.remove(platform_name);
            }
        }
        let mut district_data = old.clone();
        district_data["bus_state"] = serde_json::to_value(&bus)?;
        let mut tx = WorldTransaction::new(format!("hull_repair_clear:{platform_name}"));
        tx.expected_district_data.insert(did.clone(), Some(old));
        tx.district_data_updates.insert(did, district_data);
        store.commit(&tx, Some(home_surface))?;
    }
    Ok(())
}

/// Strictly idempotent hull-repair quota top-up for a platform docked at its home planet with
/// unrepaired entity/tile ghosts:
/// - Matches missing ghost items against `depot_id`'s quota producer modules (`depot_quota_targets`);
/// - Computes `missing = (ghost_count - hub_count - net_avail).max(0)` and tracks both live
///   unfulfilled quota `(live.g - live.passed).max(0)` and in-flight items already released during
///   the current repair episode (`depot.info["repair_grants"][platform][item]`), preventing
///   duplicate grants while items are crafting, riding belts, or in rocket transit;
/// - Updates combinators via `quota_cas(expected = live.g, target = live.g + add)` and commits
///   ledger `grant` + `repair_grants` atomically in a `WorldTransaction`.
fn ensure_hull_repair_quotas(
    ctx: &LogisticsContext,
    depot_id: &str,
    platform_name: &str,
    status: &Json,
) -> Result<Option<Json>> {
    let surface = ctx.surface();
    let district_id = ctx.active_district_id();
    ensure_hull_repair_quotas_in(ctx, &surface, &district_id, depot_id, platform_name, status)
}

fn ensure_hull_repair_quotas_in(
    ctx: &LogisticsContext,
    home_surface: &str,
    district_id: &str,
    depot_id: &str,
    platform_name: &str,
    status: &Json,
) -> Result<Option<Json>> {
    if status["exists"] != true
        || status["hub"] != true
        || status["ai_owned"] != true
        || !status["connection"].is_null()
    {
        return Ok(None);
    }
    let home = status["stores_planet"].as_str().unwrap_or("nauvis");
    if status["location"].as_str() != Some(home) || home != home_surface {
        return Ok(None);
    }
    let store = district::store(ctx)?;
    let Some(old) = store.with_snapshot(Some(home_surface), |snap| {
        snap.district_data.get(district_id).cloned()
    })?
    else {
        return Ok(None);
    };
    let state: BusState = serde_json::from_value(
        old.get("bus_state")
            .cloned()
            .ok_or_else(|| Error::Command("工业区账本缺少 bus_state".into()))?,
    )?;
    let Some(depot_mod) = state.module(depot_id) else {
        return Ok(None);
    };

    let demand = ghost_repair_demand(status);
    if demand.is_empty() {
        let has_record = depot_mod
            .info
            .get("repair_grants")
            .and_then(Json::as_object)
            .is_some_and(|rg| rg.contains_key(platform_name));
        if has_record {
            let mut revised = state;
            if let Some(rg) = revised
                .module_mut(depot_id)
                .and_then(|m| m.info.get_mut("repair_grants"))
                .and_then(Json::as_object_mut)
            {
                rg.remove(platform_name);
            }
            let mut district_data = old.clone();
            district_data["bus_state"] = serde_json::to_value(&revised)?;
            let mut tx = WorldTransaction::new(format!("hull_repair_clear:{platform_name}"));
            tx.expected_district_data
                .insert(district_id.to_string(), Some(old));
            tx.district_data_updates
                .insert(district_id.to_string(), district_data);
            store.commit(&tx, Some(home_surface))?;
        }
        return Ok(None);
    }

    let targets = depot_quota_targets(&state, depot_id, &demand)?;
    if targets.is_empty() {
        return Ok(None);
    }
    let units: Vec<_> = targets
        .iter()
        .map(|u| json!({"c": u.const_pos, "i": u.item}))
        .collect();
    let live_resp = ctx.bridge().call(
        "quota_status",
        json!({"list": units, "surface": home_surface}),
    )?;
    let live_list = live_resp.list_of("list");

    let depot_ports: Vec<Point> = depot_mod
        .entities
        .iter()
        .filter_map(depot_intake)
        .collect();
    let net_items = if !depot_ports.is_empty()
        && (home_surface != ctx.surface()
            || district_id != ctx.active_district_id()
            || crate::core::utils::lua_list(&status["network"]).is_empty())
    {
        let net_raw = ctx.bridge().call(
            "platform_network",
            json!({"surface": home_surface, "roboports": depot_ports}),
        )?;
        network_item_totals_from_list(crate::core::utils::lua_list(&net_raw))
    } else {
        network_item_totals_from_list(crate::core::utils::lua_list(&status["network"]))
    };

    let hub_items = status.get("hub_items").and_then(Json::as_object);
    let mut repair_map: serde_json::Map<String, Json> = depot_mod
        .info
        .get("repair_grants")
        .and_then(Json::as_object)
        .and_then(|rg| rg.get(platform_name))
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();

    let mut bus = BusManager::new(state, ctx.data());
    let mut updated = 0usize;
    let mut repair_map_dirty = false;
    let mut topped_up: Vec<Json> = Vec::new();
    for (idx, u) in targets.iter().enumerate() {
        let Some(st) = live_list.get(idx).filter(|s| s["ok"] == true) else {
            continue;
        };
        let (Some(live_g), Some(live_passed)) = (st["g"].as_i64(), st["passed"].as_i64()) else {
            continue;
        };
        let ghost_count = u.delta;
        let hub_count = hub_items
            .and_then(|h| h.get(&u.item))
            .and_then(Json::as_i64)
            .unwrap_or(0);
        let net_avail = net_items.get(&u.item).copied().unwrap_or(0);
        let missing = (ghost_count - hub_count - net_avail).max(0);
        let pending_quota = (live_g - live_passed).max(0);
        let recorded = repair_map.get(&u.item).and_then(|row| {
            let b = row["baseline"].as_i64()?;
            let g = row["grant"].as_i64()?;
            let gh = row["ghosts"].as_i64()?;
            let f = row["funded"].as_i64().unwrap_or((g - b).max(0));
            (live_passed >= b && live_g >= g && gh > 0 && f > 0).then_some((b, g, f, gh))
        });
        let (effective_pending, cur_funded, cur_ghosts) =
            if let Some((b, g, rec_funded, rec_ghosts)) = recorded {
                let repaired_since = (rec_ghosts - ghost_count).max(0);
                let rem_funded = (rec_funded - repaired_since).max(0);
                if ghost_count < rec_ghosts {
                    repair_map.insert(
                        u.item.clone(),
                        json!({
                            "baseline": b,
                            "grant": g,
                            "funded": rem_funded,
                            "ghosts": ghost_count,
                        }),
                    );
                    repair_map_dirty = true;
                }
                (rem_funded, rem_funded, ghost_count.min(rec_ghosts))
            } else {
                (pending_quota, 0, ghost_count)
            };
        if missing <= 0 {
            continue;
        }
        let need_add = (missing - effective_pending).max(0);
        if need_add <= 0 {
            continue;
        }
        let expected = i32::try_from(live_g)
            .map(|v| v as i64)
            .map_err(|_| Error::Command(format!("产线 {} 的实时定额超出范围", u.module_id)))?;
        let base_grant = expected.max(live_passed);
        let target = base_grant
            .checked_add(need_add)
            .filter(|&n| i32::try_from(n).is_ok())
            .ok_or_else(|| {
                Error::Command(format!("产线 {} 的维修追补定额超出组合器范围", u.module_id))
            })?;
        let res = ctx.bridge().call(
            "quota_cas",
            json!({
                "c": u.const_pos,
                "i": u.item,
                "expected": expected,
                "target": target,
                "surface": home_surface,
            }),
        )?;
        if res["reason"] == "grant_changed" {
            return Err(Error::Command(format!(
                "平台 {platform_name} 船体维修追补产线 {}（{}）定额失败：游戏内定额已变动（当前 {:?}，期望 {}）",
                u.module_id, u.item, res["g"], expected
            )));
        }
        if res["ok"] != true || res["g"] != target {
            return Err(Error::Command(format!(
                "平台 {platform_name} 无法安全确认产线 {}（{}）维修定额至 {}",
                u.module_id, u.item, target
            )));
        }
        if let Some(q) = bus
            .state
            .module_mut(&u.module_id)
            .and_then(|m| m.info.get_mut("quota"))
            .filter(|q| q.is_object())
        {
            q["grant"] = json!(target);
        }
        let (baseline, total_funded, peak_ghosts) = match recorded {
            Some((b, _, _, _)) => (b, cur_funded + need_add, cur_ghosts.max(ghost_count)),
            None => (live_passed, need_add, ghost_count),
        };
        repair_map.insert(
            u.item.clone(),
            json!({
                "baseline": baseline,
                "grant": target,
                "funded": total_funded,
                "ghosts": peak_ghosts,
            }),
        );
        repair_map_dirty = true;
        topped_up.push(json!({
            "module": u.module_id,
            "item": u.item,
            "from": expected,
            "to": target,
            "added": need_add,
        }));
        updated += 1;
    }

    if updated > 0 || repair_map_dirty {
        if let Some(depot) = bus.state.module_mut(depot_id) {
            let entry = depot
                .info
                .entry("repair_grants")
                .or_insert_with(|| json!({}));
            if !entry.is_object() {
                *entry = json!({});
            }
            if let Some(obj) = entry.as_object_mut() {
                obj.insert(platform_name.to_string(), Json::Object(repair_map));
            }
        }
        let mut district_data = old.clone();
        district_data["bus_state"] = serde_json::to_value(&bus.state)?;
        let mut tx = WorldTransaction::new(format!("hull_repair_quota:{platform_name}"));
        tx.expected_district_data
            .insert(district_id.to_string(), Some(old));
        tx.district_data_updates
            .insert(district_id.to_string(), district_data);
        store.commit(&tx, Some(home_surface))?;
    }

    Ok(Some(json!({
        "depot": depot_id,
        "district": district_id,
        "surface": home_surface,
        "updated": updated,
        "items": topped_up,
    })))
}

fn sync_docked_hull_repair_quotas(
    ctx: &LogisticsContext,
    platform_name: &str,
    layout_hint: Option<&str>,
    status: &Json,
) -> Result<Option<Json>> {
    if status["exists"] != true
        || status["hub"] != true
        || status["ai_owned"] != true
        || !status["connection"].is_null()
    {
        return Ok(None);
    }
    let home = status["stores_planet"].as_str().unwrap_or("nauvis");
    if status["location"].as_str() != Some(home) {
        return Ok(None);
    }
    let demand = ghost_repair_demand(status);
    if demand.is_empty() {
        clear_hull_repair_grants_on_surface(ctx, home, platform_name)?;
        return Ok(None);
    }
    let Some((district_id, depot_id)) =
        find_home_depot_for_repair(ctx, home, platform_name, layout_hint, &demand)?
    else {
        return Ok(None);
    };
    if home == ctx.surface() && district_id == ctx.active_district_id() {
        ensure_hull_repair_quotas(ctx, &depot_id, platform_name, status)
    } else {
        ensure_hull_repair_quotas_in(ctx, home, &district_id, &depot_id, platform_name, status)
    }
}

/// During `prepare_departure` (from `setup_route` or `set_schedule`), when the platform is parked
/// at its home planet with unrepaired entity/tile ghosts, top up damaged component quotas on the
/// matching home depot and synchronize `<1.0t` repair remainders into `fai:tail:<index>`.
/// Once ghosts drop to 0, clear any lingering tail section and repair grant records.
fn sync_prepare_departure_hull_repair(
    ctx: &LogisticsContext,
    name: &str,
    layout_hint: Option<&str>,
    result: &mut Json,
) {
    if result.get("stage").and_then(Json::as_str) != Some("prepare_departure") {
        return;
    }
    let Ok(store) = district::store(ctx) else {
        return;
    };
    let initial_surface = "nauvis";
    let initial_silos = collect_surface_silos(store, initial_surface).unwrap_or_default();
    let Ok(mut status) = ctx.bridge().call(
        "platform_status",
        json!({"name": name, "surface": initial_surface, "silos": initial_silos}),
    ) else {
        return;
    };
    if status["exists"] != true
        || status["hub"] != true
        || status["ai_owned"] != true
        || !status["connection"].is_null()
    {
        return;
    }
    let home = status["stores_planet"].as_str().unwrap_or("nauvis").to_string();
    if status["location"].as_str() != Some(home.as_str()) {
        return;
    }
    if home != initial_surface {
        let home_silos = collect_surface_silos(store, &home).unwrap_or_default();
        if let Ok(refreshed) = ctx.bridge().call(
            "platform_status",
            json!({"name": name, "surface": home, "silos": home_silos}),
        ) {
            status = refreshed;
        }
    }
    let has_ghosts = status["entity_ghosts"].as_u64().unwrap_or(0) > 0
        || status["tile_ghosts"].as_u64().unwrap_or(0) > 0;
    if has_ghosts {
        match sync_docked_hull_repair_quotas(ctx, name, layout_hint, &status) {
            Ok(Some(rep)) => {
                result["hull_repair_quotas"] = rep;
            }
            Ok(None) => {}
            Err(err) => {
                result["hull_repair_quotas_error"] = json!(err.to_string());
            }
        }
        if let Ok(Some(sync)) = sync_construction_tail(ctx, name, &status) {
            result["construction_tail_sync"] = sync;
        }
    } else {
        if let Ok(Some(sync)) = sync_construction_tail(ctx, name, &status) {
            result["construction_tail_sync"] = sync;
        }
        let _ = clear_hull_repair_grants_on_surface(ctx, &home, name);
    }
}

const SILO_HUB_SUPPLY_STATE_KEY: &str = "_silo_hub_supply";
const SILO_HUB_SUPPLY_RETRY_COOLDOWN_S: u64 = 900;
const SILO_HUB_SUPPLY_RATE: f64 = 1.0;
const SILO_HUB_MIN_SOURCE_RATE: f64 = 0.05;
const SILO_HUB_SOURCE_MAX_DIST: f64 = 400.0;
const SILO_HUB_PENDING_MAX_AGE_S: u64 = 900;

#[derive(Clone)]
struct HomeSilo {
    center: Point,
    bbox: FBox,
    district: Option<String>,
}

#[derive(Clone)]
struct HomeSupplyModule {
    module: crate::geometry::bus_layout::ModuleRec,
}

#[derive(Clone)]
struct HomeLaneSource {
    item: String,
    district: String,
    lane_index: i64,
    supply: f64,
    spare: f64,
    belt: String,
    pole: String,
    end_x: i64,
    slot_y: i64,
}

struct HomeSupplyView {
    silos: Vec<HomeSilo>,
    roboports: Vec<Point>,
    modules: Vec<HomeSupplyModule>,
    lanes: Vec<HomeLaneSource>,
    plans: Vec<crate::world::PlanRecord>,
}

fn is_logistic_supply_module(m: &crate::geometry::bus_layout::ModuleRec) -> bool {
    matches!(m.kind.as_str(), "depot" | "export_depot")
        || m.info
            .get("kind")
            .and_then(Json::as_str)
            .is_some_and(|k| matches!(k, "depot" | "export_depot"))
}

fn collect_home_supply_view(store: &crate::world::WorldStore, surface: &str) -> Result<HomeSupplyView> {
    store.with_snapshot(Some(surface), |snap| {
        let mut view = HomeSupplyView {
            silos: Vec::new(),
            roboports: Vec::new(),
            modules: Vec::new(),
            lanes: Vec::new(),
            plans: snap.plans.values().cloned().collect(),
        };
        let push_port = |list: &mut Vec<Point>, pt: Point| {
            if !list.iter().any(|&p| near_point(p, pt)) {
                list.push(pt);
            }
        };
        let push_silo = |list: &mut Vec<HomeSilo>, center: Point, bbox: FBox, district: Option<String>| {
            if let Some(existing) = list.iter_mut().find(|s| near_point(s.center, center)) {
                if existing.district.is_none() {
                    existing.district = district;
                }
            } else {
                list.push(HomeSilo { center, bbox, district });
            }
        };
        for asset in snap.assets.assets.values() {
            if asset.owner != "ai" {
                continue;
            }
            let pt = (
                asset.x as f64 + asset.w.max(1) as f64 / 2.0,
                asset.y as f64 + asset.h.max(1) as f64 / 2.0,
            );
            if asset.name == ROBOPORT {
                push_port(&mut view.roboports, pt);
            } else if asset.name == "rocket-silo" {
                let bbox = (
                    asset.x as f64,
                    asset.y as f64,
                    (asset.x + asset.w.max(1)) as f64,
                    (asset.y + asset.h.max(1)) as f64,
                );
                push_silo(&mut view.silos, pt, bbox, None);
            }
        }
        let mut dids: Vec<&String> = snap.district_data.keys().collect();
        dids.sort();
        for did in dids {
            let Some(blob) = snap.district_data.get(did) else { continue };
            let Some(raw) = blob.get("bus_state") else { continue };
            let Ok(bus) = serde_json::from_value::<BusState>(raw.clone()) else { continue };
            let belt = bus.belt_now();
            let slot_y = bus.geom().slot_y();
            for ln in &bus.lanes {
                if ln.has_key() || ln.quota || ln.supply <= 1e-6 {
                    continue;
                }
                let spare = ln.supply - ln.demand;
                view.lanes.push(HomeLaneSource {
                    item: ln.item.clone(),
                    district: did.clone(),
                    lane_index: ln.index,
                    supply: ln.supply,
                    spare,
                    belt: belt.clone(),
                    pole: bus.pole.clone(),
                    end_x: bus.end_x,
                    slot_y,
                });
            }
            for m in bus.modules.iter().chain(&bus.detached) {
                if is_logistic_supply_module(m) {
                    view.modules.push(HomeSupplyModule { module: m.clone() });
                }
                for e in &m.entities {
                    if e.name == ROBOPORT {
                        push_port(&mut view.roboports, e.center());
                    } else if e.name == "rocket-silo" {
                        let bbox = (
                            e.x as f64,
                            e.y as f64,
                            (e.x + e.w) as f64,
                            (e.y + e.h) as f64,
                        );
                        push_silo(&mut view.silos, e.center(), bbox, Some(did.clone()));
                    }
                }
            }
        }
        view.silos.sort_by(|a, b| {
            (a.center.0, a.center.1)
                .partial_cmp(&(b.center.0, b.center.1))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        view
    })
}

fn required_silo_hub_items(
    departure: &Json,
    status: &Json,
    data: &crate::rules::gamedata::GameData,
) -> BTreeMap<String, i64> {
    let mut out: BTreeMap<String, i64> = BTreeMap::new();
    let hub_stores = status
        .get("layout")
        .and_then(Json::as_str)
        .and_then(|lay| crate::geometry::templates::platform::platform_layout(lay, data).ok())
        .map(|lay| lay.hub_stores())
        .unwrap_or_default();
    for (item, target) in &hub_stores {
        out.insert(item.clone(), (*target).max(1));
    }
    if let Some(missing) = departure.get("missing").and_then(Json::as_object) {
        for (item, row) in missing {
            if item == "logistic-robot" {
                continue;
            }
            if !hub_stores.is_empty() && !hub_stores.contains_key(item) {
                continue;
            }
            let target = row
                .get("target")
                .and_then(Json::as_i64)
                .or_else(|| row.get("need").and_then(Json::as_i64))
                .unwrap_or_else(|| hub_stores.get(item).copied().unwrap_or(1))
                .max(1);
            out.entry(item.clone())
                .and_modify(|v| *v = (*v).max(target))
                .or_insert(target);
        }
    }
    out
}

fn status_row_for_silo(status: &Json, center: Point) -> Option<Json> {
    status
        .get("silos")
        .and_then(Json::as_array)
        .and_then(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let x = row.get("x").and_then(Json::as_f64)?;
                    let y = row.get("y").and_then(Json::as_f64)?;
                    Some(((x - center.0).abs().max((y - center.1).abs()), row.clone()))
                })
                .filter(|(d, _)| *d <= 3.0)
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, row)| row)
        })
}

fn network_items_for_silo(
    ctx: &LogisticsContext,
    surface: &str,
    ports: &[Point],
) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    if ports.is_empty() {
        return out;
    }
    let pts: Vec<[f64; 2]> = ports.iter().map(|&(x, y)| [x, y]).collect();
    let resp = match ctx
        .bridge()
        .call("platform_network", json!({"surface": surface, "roboports": pts}))
    {
        Ok(v) => v,
        Err(_) => return out,
    };
    let rows: Vec<Json> = if let Some(arr) = resp.as_array() {
        arr.clone()
    } else if let Some(arr) = resp.get("networks").and_then(Json::as_array) {
        arr.clone()
    } else {
        vec![]
    };
    for row in rows {
        let Some(items) = row.get("items").and_then(Json::as_object) else {
            continue;
        };
        for (item, count) in items {
            let n = count.as_i64().or_else(|| count.as_f64().map(|f| f.floor() as i64)).unwrap_or(0);
            if n > 0 {
                *out.entry(item.clone()).or_insert(0) += n;
            }
        }
    }
    out
}

fn module_mentions_item(m: &crate::geometry::bus_layout::ModuleRec, item: &str) -> bool {
    let has_in = |key: &str| {
        m.info
            .get(key)
            .and_then(Json::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(item)))
    };
    if has_in("export_items") || has_in("items") {
        return true;
    }
    if m.info.get("product").and_then(Json::as_str) == Some(item) {
        return true;
    }
    if m.info
        .get("stock")
        .and_then(Json::as_object)
        .is_some_and(|o| o.contains_key(item))
    {
        return true;
    }
    m.ports.iter().any(|p| p.items.iter().any(|it| it == item))
        || m.entities.iter().any(|e| e.filter.as_deref() == Some(item))
}

fn module_in_silo_network(
    m: &crate::geometry::bus_layout::ModuleRec,
    bbox: FBox,
    component: &[Point],
) -> bool {
    let connected_port = m.entities.iter().any(|e| {
        if e.name != ROBOPORT {
            return false;
        }
        let c = e.center();
        covers(c, bbox, ROBOPORT_RANGE as f64)
            || component
                .iter()
                .any(|&p| linked(c, p, ROBOPORT_LINK as f64))
    });
    let covered_chest = m.entities.iter().any(|e| {
        if e.name == ROBOPORT {
            return false;
        }
        let c = e.center();
        covers(c, bbox, ROBOPORT_RANGE as f64)
            || component
                .iter()
                .any(|&p| covers(p, (c.0, c.1, c.0, c.1), ROBOPORT_RANGE as f64))
    });
    let r = ROBOPORT_RANGE as f64;
    let box_near = (m.x as f64) <= bbox.2 + r
        && ((m.x + m.width) as f64) >= bbox.0 - r
        && (m.y as f64) <= bbox.3 + r
        && ((m.y + m.height) as f64) >= bbox.1 - r;
    connected_port || covered_chest || box_near
}

fn step_mentions_item(s: &PlanStep, item: &str) -> bool {
    if s.item.as_deref() == Some(item) {
        return true;
    }
    if s.inputs.contains_key(item) || s.outputs.contains_key(item) {
        return true;
    }
    if s.params.get("item").and_then(Json::as_str) == Some(item) {
        return true;
    }
    let contains = |key: &str| {
        s.params
            .get(key)
            .and_then(Json::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(item)))
    };
    if contains("items") || contains("export_items") {
        return true;
    }
    s.params
        .get("entities")
        .and_then(Json::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|e| e.get("filter").and_then(Json::as_str) == Some(item))
        })
}

fn json_entity_roboport_center(v: &Json) -> Option<Point> {
    if v.get("name").and_then(Json::as_str) != Some(ROBOPORT) {
        return None;
    }
    let x = v.get("x").and_then(Json::as_f64)?;
    let y = v.get("y").and_then(Json::as_f64)?;
    let w = v.get("w").and_then(Json::as_f64).unwrap_or(4.0);
    let h = v.get("h").and_then(Json::as_f64).unwrap_or(4.0);
    Some((x + w / 2.0, y + h / 2.0))
}

fn step_targets_silo(s: &PlanStep, bbox: FBox, component: &[Point]) -> bool {
    let near_network = |c: Point, extra: f64| {
        covers(c, bbox, ROBOPORT_RANGE as f64 + extra)
            || component
                .iter()
                .any(|&p| linked(c, p, ROBOPORT_LINK as f64 + extra))
    };
    if let Some(arr) = s.params.get("_relay_roboport").and_then(Json::as_array) {
        if let (Some(x), Some(y)) = (
            arr.first().and_then(Json::as_f64),
            arr.get(1).and_then(Json::as_f64),
        ) {
            if near_network((x, y), 0.0) {
                return true;
            }
        }
    }
    if let Some(arr) = s.params.get("_to_at").and_then(Json::as_array) {
        if let (Some(x), Some(y)) = (
            arr.first().and_then(Json::as_f64),
            arr.get(1).and_then(Json::as_f64),
        ) {
            if near_network((x + 0.5, y + 0.5), 10.0) {
                return true;
            }
        }
    }
    s.params
        .get("entities")
        .and_then(Json::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(json_entity_roboport_center)
                .any(|c| near_network(c, 0.0))
        })
}

fn silo_ledger_planned_supply(view: &HomeSupplyView, silo: &HomeSilo, item: &str) -> bool {
    let covering: Vec<Point> = view
        .roboports
        .iter()
        .copied()
        .filter(|&p| covers(p, silo.bbox, ROBOPORT_RANGE as f64))
        .collect();
    let component = depot_component(&covering, &view.roboports);
    for hm in &view.modules {
        if module_mentions_item(&hm.module, item)
            && module_in_silo_network(&hm.module, silo.bbox, &component)
        {
            return true;
        }
    }
    view.plans.iter().any(|rec| {
        rec.status != "abandoned"
            && rec.plan.steps.iter().any(|s| step_mentions_item(s, item))
            && rec
                .plan
                .steps
                .iter()
                .any(|s| step_targets_silo(s, silo.bbox, &component))
    })
}

fn silo_key(silo: &HomeSilo) -> String {
    format!("{},{}", silo.center.0.round() as i64, silo.center.1.round() as i64)
}

fn unix_now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
fn mark_silo_hub_failed(
    entries: &mut crate::core::Map,
    report: &mut Json,
    key: &str,
    plan_id: &str,
    silo_pos: &Json,
    item: &str,
    reason: String,
    now: u64,
) {
    entries.insert(
        key.to_string(),
        json!({
            "status": "failed",
            "reason": reason,
            "plan": plan_id,
            "at": now,
            "retry_after": now.saturating_add(SILO_HUB_SUPPLY_RETRY_COOLDOWN_S),
        }),
    );
    report["skipped"].as_array_mut().unwrap().push(json!({
        "silo": silo_pos,
        "item": item,
        "plan": plan_id,
        "reason": reason,
    }));
}

fn load_silo_hub_state(
    store: &crate::world::WorldStore,
    surface: &str,
) -> crate::core::Map {
    store
        .with_snapshot(Some(surface), |snap| {
            snap.district_data
                .get(SILO_HUB_SUPPLY_STATE_KEY)
                .and_then(|v| v.get("entries"))
                .and_then(Json::as_object)
                .cloned()
        })
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn save_silo_hub_state(
    store: &crate::world::WorldStore,
    surface: &str,
    entries: &crate::core::Map,
) -> Result<()> {
    let old = store.with_snapshot(Some(surface), |snap| {
        snap.district_data
            .get(SILO_HUB_SUPPLY_STATE_KEY)
            .cloned()
    })?;
    let fresh = json!({"entries": Json::Object(entries.clone())});
    if old.as_ref() == Some(&fresh) {
        return Ok(());
    }
    let mut tx = WorldTransaction::new("silo_hub_supply");
    tx.expected_district_data
        .insert(SILO_HUB_SUPPLY_STATE_KEY.into(), old);
    tx.district_data_updates
        .insert(SILO_HUB_SUPPLY_STATE_KEY.into(), fresh);
    store.commit(&tx, Some(surface))?;
    Ok(())
}

enum SeedModuleResult {
    Seeded { plan_id: String },
    Failed(String),
    NotPossible,
}

fn try_seed_small_module(
    ctx: &LogisticsContext,
    store: &crate::world::WorldStore,
    home: &str,
    silo: &HomeSilo,
    item: &str,
) -> SeedModuleResult {
    const SEED_RATE: f64 = 0.1;
    let data = ctx.data();
    let Some(recipe) = data.recipes.get(item) else {
        return SeedModuleResult::NotPossible;
    };
    if recipe.products.len() != 1
        || recipe.products[0].name != item
        || recipe.ingredients.is_empty()
        || recipe.ingredients.iter().any(|a| a.kind != "item")
        || !ctx.tech().recipe_enabled(item)
    {
        return SeedModuleResult::NotPossible;
    }
    let mut buses: Vec<(f64, String, BusState)> = store
        .with_snapshot(Some(home), |snap| {
            let mut out = Vec::new();
            for (did, blob) in &snap.district_data {
                let Some(raw) = blob.get("bus_state") else { continue };
                let Ok(bus) = serde_json::from_value::<BusState>(raw.clone()) else { continue };
                let dist = (bus.end_x as f64 - silo.center.0)
                    .hypot(bus.geom().slot_y() as f64 - silo.center.1);
                if dist <= SILO_HUB_SOURCE_MAX_DIST {
                    out.push((dist, did.clone(), bus));
                }
            }
            out
        })
        .unwrap_or_default();
    if buses.is_empty() {
        return SeedModuleResult::NotPossible;
    }
    buses.sort_by(|a, b| {
        let same_a = silo.district.as_deref() == Some(a.1.as_str());
        let same_b = silo.district.as_deref() == Some(b.1.as_str());
        a.0.total_cmp(&b.0)
            .then_with(|| same_b.cmp(&same_a))
            .then_with(|| a.1.cmp(&b.1))
    });
    let (_, did, bus) = buses.remove(0);
    let ingredients_ok = recipe.ingredients.iter().all(|ing| {
        let need = ing.amount * SEED_RATE;
        bus.lanes.iter().any(|l| {
            l.item == ing.name
                && !l.has_key()
                && !l.quota
                && l.supply - l.demand + 1e-9 >= need
        })
    });
    if !ingredients_ok {
        return SeedModuleResult::NotPossible;
    }
    let _ = ctx.perception.refresh_tech_if_stale(5.0);
    let bus_ctx = ctx.with_surface_and_district(home, &did);
    let spec = json!({
        "product": item,
        "target_rate": SEED_RATE,
        "district": did,
        "mine": false,
        "reuse": true,
        "measure": false,
    });
    let brief = match crate::execution::planning::plan_locked(&bus_ctx, "module", &spec, None) {
        Ok(brief) => brief,
        Err(_) => return SeedModuleResult::NotPossible,
    };
    let plan_id = brief["id"].as_str().unwrap_or("").to_string();
    if plan_id.is_empty() {
        return SeedModuleResult::NotPossible;
    }
    let rec = store
        .with_snapshot(Some(home), |s| s.plans.get(&plan_id).cloned())
        .ok()
        .flatten();
    let Some(rec) = rec else {
        return SeedModuleResult::NotPossible;
    };
    if rec.plan.steps.is_empty()
        || !rec.plan.steps.iter().any(|s| {
            s.kind == "module"
                && (s.item.as_deref() == Some(item) || s.outputs.contains_key(item))
        })
    {
        let _ = store.save_plan(&rec.plan, Some(home), "abandoned");
        return SeedModuleResult::NotPossible;
    }
    match plan_run::run_locked(
        &bus_ctx,
        rec.clone(),
        plan_run::Options {
            mode: Some(BuildMode::Instant),
            max_steps: rec.plan.steps.len().max(1),
            wait: true,
            timeout: 120.0,
        },
    ) {
        Ok(progress)
            if progress.get("ok") != Some(&Json::Bool(false))
                && progress.list_of("left").is_empty() =>
        {
            SeedModuleResult::Seeded { plan_id }
        }
        Ok(progress) => {
            let _ = store.save_plan(&rec.plan, Some(home), "abandoned");
            let detail = progress
                .list_of("results")
                .iter()
                .filter_map(|r| r["reason"].as_str())
                .find(|r| !r.is_empty())
                .unwrap_or("plan_pending");
            SeedModuleResult::Failed(format!("module_build_failed: {detail}"))
        }
        Err(err) => {
            let _ = store.save_plan(&rec.plan, Some(home), "abandoned");
            SeedModuleResult::Failed(format!("module_build_failed: {err}"))
        }
    }
}

enum HomeSourcePick {
    Found {
        source: HomeLaneSource,
        spare: f64,
        distance: f64,
    },
    TooFar {
        source: HomeLaneSource,
        spare: f64,
        distance: f64,
    },
    None,
}

fn pick_home_surplus_source(
    ctx: &LogisticsContext,
    home: &str,
    view: &HomeSupplyView,
    silo: &HomeSilo,
    item: &str,
) -> HomeSourcePick {
    let mut measured: HashMap<String, Option<BTreeMap<i64, crate::execution::lane_measure::LaneReal>>> =
        HashMap::new();
    let mut cands: Vec<(f64, HomeLaneSource, f64)> = Vec::new();
    for lane in view.lanes.iter().filter(|l| l.item == item) {
        let mut effective = lane.spare.max(0.0);
        if effective + 1e-9 < SILO_HUB_MIN_SOURCE_RATE {
            let m = measured.entry(lane.district.clone()).or_insert_with(|| {
                crate::execution::lane_measure::measure_once(
                    &ctx.with_surface_and_district(home, &lane.district),
                )
                .ok()
            });
            let blocked = m
                .as_ref()
                .and_then(|map| map.get(&lane.lane_index))
                .and_then(|row| row.spare)
                .unwrap_or(0.0)
                .max(0.0)
                .min(lane.supply);
            effective = effective.max(blocked);
        }
        if effective + 1e-9 < SILO_HUB_MIN_SOURCE_RATE {
            continue;
        }
        let distance =
            (lane.end_x as f64 - silo.center.0).hypot(lane.slot_y as f64 - silo.center.1);
        cands.push((distance, lane.clone(), effective));
    }
    if cands.is_empty() {
        return HomeSourcePick::None;
    }
    cands.sort_by(|a, b| {
        let same_a = silo.district.as_deref() == Some(a.1.district.as_str());
        let same_b = silo.district.as_deref() == Some(b.1.district.as_str());
        a.0.total_cmp(&b.0)
            .then_with(|| same_b.cmp(&same_a))
            .then_with(|| b.2.total_cmp(&a.2))
            .then_with(|| a.1.district.cmp(&b.1.district))
            .then_with(|| a.1.lane_index.cmp(&b.1.lane_index))
    });
    let (distance, source, spare) = cands.remove(0);
    if distance > SILO_HUB_SOURCE_MAX_DIST {
        HomeSourcePick::TooFar {
            source,
            spare,
            distance,
        }
    } else {
        HomeSourcePick::Found {
            source,
            spare,
            distance,
        }
    }
}

fn ensure_prepare_departure_silo_hub_supply(
    ctx: &LogisticsContext,
    name: &str,
    result: &mut Json,
) {
    if result.get("stage").and_then(Json::as_str) != Some("prepare_departure") {
        return;
    }
    let reason = result
        .get("departure")
        .and_then(|d| d.get("reason"))
        .and_then(Json::as_str);
    let awaiting = matches!(reason, Some("awaiting_hub_stores" | "ammo_low"));
    if !awaiting {
        return;
    }
    let report = match run_prepare_departure_silo_hub_supply(ctx, name, result) {
        Ok(report) => report,
        Err(err) => json!({"ok": false, "error": err.to_string()}),
    };
    if let Some(dep) = result.get_mut("departure").and_then(Json::as_object_mut) {
        dep.insert("silo_hub_supply".into(), report);
    }
}

fn run_prepare_departure_silo_hub_supply(
    ctx: &LogisticsContext,
    name: &str,
    result: &Json,
) -> Result<Json> {
    let departure = result.get("departure").cloned().unwrap_or(Json::Null);
    let store = district::store(ctx)?;
    let initial_surface = ctx.surface();
    let initial_silos = collect_surface_silos(store, &initial_surface).unwrap_or_default();
    let mut status = match ctx.bridge().call(
        "platform_status",
        json!({"name": name, "surface": initial_surface, "silos": initial_silos}),
    ) {
        Ok(v) => v,
        Err(_) => Json::Null,
    };
    let home = status
        .get("stores_planet")
        .and_then(Json::as_str)
        .map(|s| s.trim().to_lowercase())
        .filter(|s| VALID_PLANETS.contains(&s.as_str()))
        .unwrap_or_else(|| initial_surface.clone());
    let view = collect_home_supply_view(store, &home)?;
    if home != initial_surface {
        let centers: Vec<Vec<f64>> = view
            .silos
            .iter()
            .map(|s| vec![s.center.0, s.center.1])
            .collect();
        if let Ok(refreshed) = ctx.bridge().call(
            "platform_status",
            json!({"name": name, "surface": home, "silos": centers}),
        ) {
            status = refreshed;
        }
    }
    let data = ctx.data();
    let required = required_silo_hub_items(&departure, &status, &data);
    let mut report = json!({
        "ok": true,
        "surface": home,
        "checked": 0,
        "built": [],
        "seeded": [],
        "missing": [],
        "skipped": [],
        "supplied": [],
    });
    if view.silos.is_empty() {
        report["skipped"] = json!([{"reason": "no_home_silos"}]);
        return Ok(report);
    }
    if required.is_empty() {
        report["skipped"] = json!([{"reason": "no_required_items"}]);
        return Ok(report);
    }
    let mode = ctx.perception.build_policy().0;
    if mode != BuildMode::Instant {
        report["skipped"] = json!([{"reason": "mode_not_instant"}]);
        return Ok(report);
    }
    let mut entries = load_silo_hub_state(store, &home);
    let now = unix_now_s();
    let mut missing_work: Vec<(HomeSilo, String, i64, i64)> = Vec::new();
    let mut pending_work: Vec<(HomeSilo, String, String, u64)> = Vec::new();
    for silo in &view.silos {
        report["checked"] = json!(report["checked"].as_u64().unwrap_or(0) + 1);
        let silo_pos = json!([silo.center.0, silo.center.1]);
        if let Some(row) = status_row_for_silo(&status, silo.center) {
            if row.get("logistic_coverage") == Some(&Json::Bool(false)) {
                report["skipped"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"silo": silo_pos, "reason": "no_logistic_coverage"}));
                continue;
            }
        }
        let covering: Vec<Point> = view
            .roboports
            .iter()
            .copied()
            .filter(|&p| covers(p, silo.bbox, ROBOPORT_RANGE as f64))
            .collect();
        let mut net_items: Option<BTreeMap<String, i64>> = None;
        for (item, target) in &required {
            let key = format!("{}|{}", silo_key(silo), item);
            if let Some(entry) = entries.get(&key) {
                let st = entry.get("status").and_then(Json::as_str).unwrap_or("");
                if st == "built" {
                    report["supplied"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"silo": silo_pos, "item": item, "via": "state"}));
                    continue;
                }
                if st == "pending" {
                    pending_work.push((
                        silo.clone(),
                        item.clone(),
                        entry
                            .get("plan")
                            .and_then(Json::as_str)
                            .unwrap_or("")
                            .to_string(),
                        entry.get("at").and_then(Json::as_u64).unwrap_or(0),
                    ));
                    continue;
                }
            }
            if net_items.is_none() {
                net_items = Some(network_items_for_silo(ctx, &home, &covering));
            }
            let have = net_items
                .as_ref()
                .and_then(|m| m.get(item).copied())
                .unwrap_or(0);
            if have >= 1 {
                report["supplied"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"silo": silo_pos, "item": item, "via": "network", "have": have}));
                continue;
            }
            if silo_ledger_planned_supply(&view, silo, item) {
                report["supplied"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"silo": silo_pos, "item": item, "via": "ledger"}));
                continue;
            }
            if let Some(entry) = entries.get(&key) {
                let st = entry.get("status").and_then(Json::as_str).unwrap_or("");
                let retry_after = entry.get("retry_after").and_then(Json::as_u64).unwrap_or(0);
                if st == "failed" && now < retry_after {
                    let reason = entry
                        .get("reason")
                        .and_then(Json::as_str)
                        .unwrap_or("cooldown");
                    report["skipped"].as_array_mut().unwrap().push(json!({
                        "silo": silo_pos,
                        "item": item,
                        "reason": reason,
                        "cooldown": true,
                    }));
                    continue;
                }
            }
            report["missing"].as_array_mut().unwrap().push(json!({
                "silo": silo_pos,
                "item": item,
                "have": have,
                "target": target,
            }));
            missing_work.push((silo.clone(), item.clone(), have, *target));
        }
    }

    let mut attempted_site = !pending_work.is_empty();
    for (silo, item, plan_id, at) in pending_work {
        let silo_pos = json!([silo.center.0, silo.center.1]);
        let key = format!("{}|{}", silo_key(&silo), item);
        if plan_id.is_empty() {
            mark_silo_hub_failed(&mut entries, &mut report, &key, &plan_id, &silo_pos, &item, "plan_missing".into(), now);
            continue;
        }
        if now.saturating_sub(at) > SILO_HUB_PENDING_MAX_AGE_S {
            mark_silo_hub_failed(&mut entries, &mut report, &key, &plan_id, &silo_pos, &item, "pending_timeout".into(), now);
            continue;
        }
        let rec = store.with_snapshot(Some(&home), |s| s.plans.get(&plan_id).cloned())?;
        let Some(rec) = rec else {
            mark_silo_hub_failed(&mut entries, &mut report, &key, &plan_id, &silo_pos, &item, "plan_missing".into(), now);
            continue;
        };
        if rec.status == "abandoned" {
            mark_silo_hub_failed(&mut entries, &mut report, &key, &plan_id, &silo_pos, &item, "plan_abandoned".into(), now);
            continue;
        }
        let already_done = rec
            .plan
            .steps
            .iter()
            .all(|s| matches!(s.status.as_str(), "done" | "skipped"));
        let finished = if already_done {
            Ok(())
        } else {
            let src_ctx = ctx.with_surface_and_district(&home, &rec.plan.district_id);
            match plan_run::run_locked(
                &src_ctx,
                rec.clone(),
                plan_run::Options {
                    mode: Some(BuildMode::Instant),
                    max_steps: rec.plan.steps.len().max(1),
                    wait: true,
                    timeout: 120.0,
                },
            ) {
                Ok(progress) if progress.get("ok") != Some(&Json::Bool(false))
                    && progress.list_of("left").is_empty() => Ok(()),
                Ok(progress) if progress.get("ok") == Some(&Json::Bool(false)) => {
                    let _ = store.save_plan(&rec.plan, Some(&home), "abandoned");
                    let detail = progress
                        .list_of("results")
                        .iter()
                        .filter_map(|r| r["reason"].as_str())
                        .find(|r| !r.is_empty())
                        .unwrap_or("step failed");
                    Err(format!("build_failed: {detail}"))
                }
                Ok(_) => {
                    let _ = store.save_plan(&rec.plan, Some(&home), "abandoned");
                    Err("plan_pending".into())
                }
                Err(err) => {
                    let _ = store.save_plan(&rec.plan, Some(&home), "abandoned");
                    Err(format!("build_failed: {err}"))
                }
            }
        };
        match finished {
            Ok(()) => {
                entries.insert(
                    key,
                    json!({
                        "status": "built",
                        "plan": plan_id,
                        "item": item,
                        "silo": [silo.center.0, silo.center.1],
                        "at": now,
                    }),
                );
                report["built"].as_array_mut().unwrap().push(json!({
                    "silo": silo_pos,
                    "item": item,
                    "plan": plan_id,
                    "resumed": true,
                }));
            }
            Err(reason) => {
                mark_silo_hub_failed(&mut entries, &mut report, &key, &plan_id, &silo_pos, &item, reason, now)
            }
        }
    }

    for (silo, item, have, target) in missing_work {
        let silo_pos = json!([silo.center.0, silo.center.1]);
        let key = format!("{}|{}", silo_key(&silo), item);
        if attempted_site {
            report["skipped"].as_array_mut().unwrap().push(json!({
                "silo": silo_pos,
                "item": item,
                "reason": "attempt_budget",
            }));
            continue;
        }
        let (source, spare, source_distance) = match pick_home_surplus_source(ctx, &home, &view, &silo, &item) {
            HomeSourcePick::Found {
                source,
                spare,
                distance,
            } => (source, spare, distance),
            HomeSourcePick::TooFar {
                source,
                spare,
                distance,
            } => {
                let reason = "source_too_far";
                entries.insert(
                    key,
                    json!({
                        "status": "failed",
                        "reason": reason,
                        "source": {"district": source.district, "lane": source.lane_index, "spare": spare, "distance": distance},
                        "at": now,
                        "retry_after": now.saturating_add(SILO_HUB_SUPPLY_RETRY_COOLDOWN_S),
                    }),
                );
                report["skipped"].as_array_mut().unwrap().push(json!({
                    "silo": silo_pos,
                    "item": item,
                    "have": have,
                    "reason": reason,
                    "source": {"district": source.district, "lane": source.lane_index, "spare": spare, "distance": distance},
                }));
                continue;
            }
            HomeSourcePick::None => {
                let already_seeded = entries
                    .get(&key)
                    .and_then(|e| e.get("status"))
                    .and_then(Json::as_str)
                    == Some("seeded");
                if !already_seeded {
                    match try_seed_small_module(ctx, store, &home, &silo, &item) {
                        SeedModuleResult::Seeded { plan_id } => {
                            attempted_site = true;
                            entries.insert(
                                key,
                                json!({
                                    "status": "seeded",
                                    "plan": plan_id,
                                    "item": item,
                                    "silo": [silo.center.0, silo.center.1],
                                    "at": now,
                                }),
                            );
                            report["seeded"].as_array_mut().unwrap().push(json!({
                                "silo": silo_pos,
                                "item": item,
                                "plan": plan_id,
                            }));
                            continue;
                        }
                        SeedModuleResult::Failed(reason) => {
                            attempted_site = true;
                            entries.insert(
                                key,
                                json!({
                                    "status": "failed",
                                    "reason": reason,
                                    "at": now,
                                    "retry_after": now.saturating_add(SILO_HUB_SUPPLY_RETRY_COOLDOWN_S),
                                }),
                            );
                            report["skipped"].as_array_mut().unwrap().push(json!({
                                "silo": silo_pos,
                                "item": item,
                                "have": have,
                                "reason": reason,
                            }));
                            continue;
                        }
                        SeedModuleResult::NotPossible => {}
                    }
                }
                entries.insert(
                    key,
                    json!({
                        "status": "failed",
                        "reason": "no_surplus",
                        "at": now,
                        "retry_after": now.saturating_add(SILO_HUB_SUPPLY_RETRY_COOLDOWN_S),
                    }),
                );
                report["skipped"].as_array_mut().unwrap().push(json!({
                    "silo": silo_pos,
                    "item": item,
                    "have": have,
                    "reason": "no_surplus",
                }));
                continue;
            }
        };
        let rate = spare.min(SILO_HUB_SUPPLY_RATE);
        if rate <= 1e-6 {
            entries.insert(
                key,
                json!({
                    "status": "failed",
                    "reason": "no_surplus",
                    "at": now,
                    "retry_after": now.saturating_add(SILO_HUB_SUPPLY_RETRY_COOLDOWN_S),
                }),
            );
            report["skipped"].as_array_mut().unwrap().push(json!({
                "silo": silo_pos,
                "item": item,
                "reason": "no_surplus",
            }));
            continue;
        }
        let src_ctx = ctx.with_surface_and_district(&home, &source.district);
        let src_data = src_ctx.data();
        let inserter = src_ctx.tech().best("inserter", &src_data, None);
        let pole = src_ctx.tech().best("pole", &src_data, None);
        let limit = target.max(1);
        attempted_site = true;
        let relay = match find_silo_export_relay_site(
            &src_ctx,
            &home,
            silo.bbox,
            &item,
            limit,
            &inserter,
            &pole,
        ) {
            Ok(found) => found,
            Err(err) => {
                let reason = format!("relay_site_error: {err}");
                entries.insert(
                    key,
                    json!({
                        "status": "failed",
                        "reason": reason,
                        "at": now,
                        "retry_after": now.saturating_add(SILO_HUB_SUPPLY_RETRY_COOLDOWN_S),
                    }),
                );
                report["skipped"].as_array_mut().unwrap().push(json!({
                    "silo": silo_pos,
                    "item": item,
                    "reason": reason,
                }));
                continue;
            }
        };
        let Some((relay_ents, inlet, rp_center)) = relay else {
            entries.insert(
                key,
                json!({
                    "status": "failed",
                    "reason": "no_relay_site",
                    "at": now,
                    "retry_after": now.saturating_add(SILO_HUB_SUPPLY_RETRY_COOLDOWN_S),
                }),
            );
            report["skipped"].as_array_mut().unwrap().push(json!({
                "silo": silo_pos,
                "item": item,
                "reason": "no_relay_site",
            }));
            continue;
        };
        let plan_id = format!(
            "silo-hub-{home}-{}",
            short_hash(&[&home, &silo_key(&silo), &item])
        );
        let existing = store
            .with_snapshot(Some(&home), |s| s.plans.get(&plan_id).cloned())?;
        if let Some(rec) = existing {
            if rec.status == "abandoned" {
                let reason = "plan_abandoned";
                entries.insert(
                    key,
                    json!({
                        "status": "failed",
                        "reason": reason,
                        "plan": plan_id,
                        "at": now,
                        "retry_after": now.saturating_add(SILO_HUB_SUPPLY_RETRY_COOLDOWN_S),
                    }),
                );
                report["skipped"].as_array_mut().unwrap().push(json!({
                    "silo": silo_pos,
                    "item": item,
                    "plan": plan_id,
                    "reason": reason,
                }));
                continue;
            }
            entries.insert(
                key,
                json!({"status": "pending", "plan": plan_id, "at": now}),
            );
            report["skipped"].as_array_mut().unwrap().push(json!({
                "silo": silo_pos,
                "item": item,
                "plan": plan_id,
                "reason": "already_planned",
            }));
            continue;
        }
        let mut plan = Plan::new(&plan_id, "silo-hub-supply", 0.0);
        plan.district_id = source.district.clone();
        let mut export = PlanStep::new("export", "bus_export", &format!("从总线导出 {item} 供给发射井网络"));
        export.params = district::map(json!({
            "item": item,
            "rate": rate,
            "belt": source.belt,
            "pole": source.pole,
            "_tap_from": { item.clone(): {"lane": source.lane_index} },
            "_tap_priority": "old",
        }));
        export.inputs.insert(item.clone(), rate);
        let mut relay_step = PlanStep::new("relay", "standalone", &format!("发射井旁建造 {item} 出口中继站"));
        relay_step.params = district::map(json!({
            "entities": relay_ents,
            "_relay_roboport": [rp_center.0, rp_center.1],
        }));
        let mut belt_step = PlanStep::new("belt", "belt_link", &format!("传送带运送 {item} 至发射井中继站"));
        belt_step.params = district::map(json!({
            "from": "export",
            "from_port": "out",
            "to": "relay",
            "to_port": "in",
            "_to_at": [inlet.0, inlet.1],
            "_to_dir": N,
            "belt": source.belt,
        }));
        belt_step.needs = vec!["export".into(), "relay".into()];
        plan.steps = vec![export, relay_step, belt_step];
        let saved = store.save_plan(&plan, Some(&home), "pending")?;
        let Some(rec) = saved.plans.get(&plan_id).cloned() else {
            let reason = "plan_save_missing";
            entries.insert(
                key,
                json!({
                    "status": "failed",
                    "reason": reason,
                    "at": now,
                    "retry_after": now.saturating_add(SILO_HUB_SUPPLY_RETRY_COOLDOWN_S),
                }),
            );
            report["skipped"].as_array_mut().unwrap().push(json!({
                "silo": silo_pos,
                "item": item,
                "reason": reason,
            }));
            continue;
        };
        match plan_run::run_locked(
            &src_ctx,
            rec,
            plan_run::Options {
                mode: Some(BuildMode::Instant),
                max_steps: 4,
                wait: true,
                timeout: 120.0,
            },
        ) {
            Ok(progress) if progress.get("ok") == Some(&Json::Bool(false)) => {
                let _ = store.save_plan(&plan, Some(&home), "abandoned");
                let detail = progress
                    .list_of("results")
                    .iter()
                    .filter_map(|r| r["reason"].as_str())
                    .find(|r| !r.is_empty())
                    .unwrap_or("step failed");
                let reason = format!("build_failed: {detail}");
                entries.insert(
                    key,
                    json!({
                        "status": "failed",
                        "reason": reason,
                        "plan": plan_id,
                        "at": now,
                        "retry_after": now.saturating_add(SILO_HUB_SUPPLY_RETRY_COOLDOWN_S),
                    }),
                );
                report["skipped"].as_array_mut().unwrap().push(json!({
                    "silo": silo_pos,
                    "item": item,
                    "plan": plan_id,
                    "reason": reason,
                }));
            }
            Ok(progress) if progress.list_of("left").is_empty() => {
                entries.insert(
                    key,
                    json!({
                        "status": "built",
                        "plan": plan_id,
                        "item": item,
                        "silo": [silo.center.0, silo.center.1],
                        "source": {"district": source.district, "lane": source.lane_index, "rate": rate, "distance": source_distance},
                        "at": now,
                    }),
                );
                report["built"].as_array_mut().unwrap().push(json!({
                    "silo": silo_pos,
                    "item": item,
                    "plan": plan_id,
                    "source": {"district": source.district, "lane": source.lane_index, "rate": rate, "distance": source_distance},
                    "have": have,
                    "target": target,
                }));
            }
            Ok(_) => {
                entries.insert(
                    key,
                    json!({
                        "status": "pending",
                        "plan": plan_id,
                        "item": item,
                        "silo": [silo.center.0, silo.center.1],
                        "at": now,
                    }),
                );
                report["built"].as_array_mut().unwrap().push(json!({
                    "silo": silo_pos,
                    "item": item,
                    "plan": plan_id,
                    "pending": true,
                    "source": {"district": source.district, "lane": source.lane_index, "rate": rate, "distance": source_distance},
                }));
            }
            Err(err) => {
                let _ = store.save_plan(&plan, Some(&home), "abandoned");
                let reason = format!("build_failed: {err}");
                entries.insert(
                    key,
                    json!({
                        "status": "failed",
                        "reason": reason,
                        "plan": plan_id,
                        "at": now,
                        "retry_after": now.saturating_add(SILO_HUB_SUPPLY_RETRY_COOLDOWN_S),
                    }),
                );
                report["skipped"].as_array_mut().unwrap().push(json!({
                    "silo": silo_pos,
                    "item": item,
                    "plan": plan_id,
                    "reason": reason,
                }));
            }
        }
    }
    if let Err(err) = save_silo_hub_state(store, &home, &entries) {
        report["state_save_error"] = json!(err.to_string());
    }
    Ok(report)
}

const MIN_SILO_LOGISTIC_ROBOTS: i64 = 10;
const SILO_LOGISTIC_ROBOT_REPLENISH_TARGET: i64 = 20;
const SILO_LOGISTIC_ROBOT_REPLENISH_MIN_HOME: i64 = 5;

fn collect_surface_roboports_and_silos(
    ctx: &LogisticsContext,
    surface: &str,
) -> Result<(Vec<Point>, Vec<Point>)> {
    let store = district::store(ctx)?;
    store.with_snapshot(Some(surface), |snap| {
        let mut ports = Vec::new();
        let mut silos = Vec::new();
        let push_unique = |list: &mut Vec<Point>, pt: Point| {
            if !list.iter().any(|&p| near_point(p, pt)) {
                list.push(pt);
            }
        };
        for asset in snap.assets.assets.values() {
            if asset.owner != "ai" {
                continue;
            }
            let pt = (
                asset.x as f64 + asset.w.max(1) as f64 / 2.0,
                asset.y as f64 + asset.h.max(1) as f64 / 2.0,
            );
            if asset.name == ROBOPORT {
                push_unique(&mut ports, pt);
            } else if asset.name == "rocket-silo" {
                push_unique(&mut silos, pt);
            }
        }
        for blob in snap.district_data.values() {
            let Some(bus) = blob.get("bus_state") else { continue };
            for key in ["modules", "detached"] {
                let Some(mods) = bus.get(key).and_then(Json::as_array) else { continue };
                for m in mods {
                    let Some(ents) = m.get("entities").and_then(Json::as_array) else { continue };
                    for e in ents {
                        let Some(en) = e.get("name").and_then(Json::as_str) else { continue };
                        if en != ROBOPORT && en != "rocket-silo" {
                            continue;
                        }
                        if let Some(c) = json_entity_center(e) {
                            if c.len() == 2 {
                                let pt = (c[0], c[1]);
                                if en == ROBOPORT {
                                    push_unique(&mut ports, pt);
                                } else {
                                    push_unique(&mut silos, pt);
                                }
                            }
                        }
                    }
                }
            }
        }
        (ports, silos)
    })
}

fn pick_silo_covering_roboports(ports: &[Point], silos: &[Point]) -> Vec<Point> {
    let reach = ROBOPORT_RANGE as f64 + 6.0;
    let near: Vec<Point> = ports
        .iter()
        .copied()
        .filter(|&(px, py)| {
            silos
                .iter()
                .any(|&(sx, sy)| (px - sx).abs() <= reach && (py - sy).abs() <= reach)
        })
        .collect();
    if near.is_empty() {
        ports.to_vec()
    } else {
        near
    }
}

fn update_feeder_ledger_target(
    store: &crate::world::WorldStore,
    surface: &str,
    new_target: i64,
) -> Result<Vec<Json>> {
    let mut district_updates: indexmap::IndexMap<String, Json> = indexmap::IndexMap::new();
    let mut changed: Vec<Json> = Vec::new();
    store.with_snapshot(Some(surface), |snap| {
        for (did, blob) in &snap.district_data {
            let Some(mut copy) = blob.as_object().cloned().map(Json::Object) else { continue };
            let Some(bs) = copy.get_mut("bus_state") else { continue };
            let mut did_change = false;
            for key in ["modules", "detached"] {
                let Some(mods) = bs.get_mut(key).and_then(Json::as_array_mut) else { continue };
                for m in mods {
                    let kind = m.pointer("/info/kind").and_then(Json::as_str);
                    if kind != Some("landing_robot_feeder") {
                        continue;
                    }
                    let Some(info) = m.get_mut("info").and_then(Json::as_object_mut) else { continue };
                    let old = info.get("logistic_target").and_then(Json::as_i64).unwrap_or(0);
                    if old > 0 && old < new_target {
                        info.insert("logistic_target".into(), json!(new_target));
                        changed.push(json!({
                            "district": did,
                            "module": m.get("id").cloned().unwrap_or(Json::Null),
                            "old_target": old,
                            "new_target": new_target,
                        }));
                        did_change = true;
                    }
                }
            }
            if did_change {
                district_updates.insert(did.clone(), copy);
            }
        }
    })?;
    if !district_updates.is_empty() {
        let mut tx = crate::world::WorldTransaction::new("raise source landing robot feeder target");
        tx.district_data_updates = district_updates;
        store.commit(&tx, Some(surface))?;
    }
    Ok(changed)
}

/// Detect off-world export silo logistic networks depleted of logistic robots (e.g. Fulgora
/// lightning attrition across inter-island corridors) and schedule pure-vanilla replacement
/// delivery from `dst` (`nauvis`) via the route's freighter and source AI landing pad.
fn ensure_source_silo_logistic_robots(
    ctx: &LogisticsContext,
    src: &str,
    dst: &str,
    src_silos: &[Vec<f64>],
    route_items: &std::collections::BTreeMap<String, i64>,
) -> Result<(i64, Option<Json>, Vec<String>)> {
    const SOURCE_LOAD_TARGET_TICKS: f64 = 30_000.0;
    const ROBOT_CHARGE_OVERHEAD: f64 = 1.2;
    const ROBOT_CHARGE_TIME_TICKS: f64 = 180.0;
    const ROBOPORT_ROBOT_SLOTS: i64 = 7 * 50;
    const ROBOPORT_CHARGE_SLOTS: i64 = 4;
    if src == "nauvis" || dst != "nauvis" || src_silos.is_empty() {
        return Ok((0, None, Vec::new()));
    }
    let mut warnings = Vec::new();
    let (src_ports, stored_src_silos) = collect_surface_roboports_and_silos(ctx, src)?;
    let mut silo_pts: Vec<Point> = src_silos
        .iter()
        .filter(|s| s.len() >= 2)
        .map(|s| (s[0], s[1]))
        .collect();
    if silo_pts.is_empty() {
        silo_pts = stored_src_silos;
    }
    let src_probe = pick_silo_covering_roboports(&src_ports, &silo_pts);
    if src_probe.is_empty() {
        return Ok((0, None, warnings));
    }
    let src_coords: Vec<[f64; 2]> = src_probe.iter().map(|&(x, y)| [x, y]).collect();
    let src_net_val = match ctx.bridge().call(
        "platform_network",
        json!({
            "surface": src,
            "roboports": src_coords,
            "silos": silo_pts.iter().map(|&(x, y)| json!([x, y])).collect::<Vec<_>>(),
            "route_items": route_items,
        }),
    ) {
        Ok(v) => v,
        Err(err) => {
            warnings.push(format!("{src} 发射井物流机器人巡检失败：{err}"));
            return Ok((0, None, warnings));
        }
    };
    let mut min_src_robots: Option<i64> = None;
    let mut target_robots: Option<i64> = None;
    let mut metrics = json!({});
    let requested_items: i64 = route_items.values().copied().sum();
    let min_weight_kg = route_items
        .keys()
        .map(|it| crate::geometry::templates::platform::weight_kg(it))
        .filter(|&w| w > 0)
        .min()
        .unwrap_or(1);
    let rocket_items = (1000 / min_weight_kg).max(1);
    let items_to_load = requested_items.max(rocket_items);
    for row in crate::core::utils::lua_list(&src_net_val) {
        if row["missing"] == true || row["no_network"] == true {
            continue;
        }
        let Some(n) = row["robots"].as_i64() else { continue };
        min_src_robots = Some(min_src_robots.map_or(n, |cur| cur.min(n)));
        let distance = row["load_distance"].as_f64().unwrap_or(0.0).max(0.0);
        let speed = row["robot_speed"].as_f64().unwrap_or(0.05).max(0.01);
        let cargo = row["robot_cargo"].as_f64().unwrap_or(1.0).max(1.0);
        let roboports = row["roboports"].as_i64().unwrap_or(1).max(1);
        let round_trip = (2.0 * distance / speed) * ROBOT_CHARGE_OVERHEAD;
        let computed = if items_to_load > 0 && round_trip > 0.0 {
            ((items_to_load as f64) * round_trip / (SOURCE_LOAD_TARGET_TICKS * cargo)).ceil() as i64
        } else {
            0
        };
        let hold_cap = roboports.saturating_mul(ROBOPORT_ROBOT_SLOTS);
        let charge_cap = (roboports.saturating_mul(ROBOPORT_CHARGE_SLOTS) as f64
            * (round_trip / ROBOT_CHARGE_TIME_TICKS).max(1.0))
            .floor() as i64;
        let capped = computed
            .max(MIN_SILO_LOGISTIC_ROBOTS)
            .min(hold_cap)
            .min(charge_cap);
        target_robots = Some(target_robots.map_or(capped, |cur: i64| cur.max(capped)));
        metrics = json!({
            "items_to_load": items_to_load,
            "distance": distance,
            "robot_speed": speed,
            "robot_cargo": cargo,
            "roboports": roboports,
            "round_trip_ticks": round_trip.ceil() as i64,
            "computed_target": computed,
            "target_robots": capped,
        });
    }
    let Some(src_robots) = min_src_robots else {
        return Ok((0, None, warnings));
    };
    let target_robots = target_robots.unwrap_or(SILO_LOGISTIC_ROBOT_REPLENISH_TARGET)
        .max(SILO_LOGISTIC_ROBOT_REPLENISH_TARGET);
    let one_rocket_robots = (1_000_000
        / (crate::geometry::templates::platform::weight_kg("logistic-robot").max(1) * 1000))
        .max(1);
    let needed = (target_robots - src_robots).max(0).min(one_rocket_robots);
    if needed <= 0 {
        return Ok((
            0,
            Some(json!({
                "needed": false,
                "src_robots": src_robots,
                "target_robots": target_robots,
                "one_rocket_robots": one_rocket_robots,
                "metrics": metrics,
            })),
            warnings,
        ));
    }
    let pads_val = match ctx.bridge().call("landing_pads", json!({"surface": src})) {
        Ok(v) => v,
        Err(err) => {
            warnings.push(format!("{src} 查着陆台失败，跳过自动补机：{err}"));
            return Ok((
                0,
                Some(json!({"needed": true, "src_robots": src_robots, "skipped": "landing_pads_error"})),
                warnings,
            ));
        }
    };
    let src_pad_coords: Vec<Vec<f64>> = crate::core::utils::lua_list(
        pads_val.get("pads").unwrap_or(&Json::Null),
    )
    .iter()
    .filter(|p| p["ai"] == true)
    .filter_map(|p| Some(vec![p["x"].as_f64()?, p["y"].as_f64()?]))
    .collect();
    if src_pad_coords.is_empty() {
        warnings.push(format!(
            "{src} 发射井物流网仅剩 {src_robots} 台物流机器人，但未找到 AI 货运着陆台，无法自动跨星补机"
        ));
        return Ok((
            0,
            Some(json!({"needed": true, "src_robots": src_robots, "skipped": "no_ai_landing_pad"})),
            warnings,
        ));
    }
    let (dst_ports, dst_silos) = collect_surface_roboports_and_silos(ctx, dst)?;
    let dst_probe = pick_silo_covering_roboports(&dst_ports, &dst_silos);
    if dst_probe.is_empty() {
        return Ok((
            0,
            Some(json!({"needed": true, "src_robots": src_robots, "home_available": 0, "replenish": 0})),
            warnings,
        ));
    }
    let dst_coords: Vec<[f64; 2]> = dst_probe.iter().map(|&(x, y)| [x, y]).collect();
    let dst_net_val = match ctx
        .bridge()
        .call("platform_network", json!({"surface": dst, "roboports": dst_coords}))
    {
        Ok(v) => v,
        Err(err) => {
            warnings.push(format!("{dst} 发射井物流网库存巡检失败，跳过自动补机：{err}"));
            return Ok((
                0,
                Some(json!({"needed": true, "src_robots": src_robots, "skipped": "home_network_error"})),
                warnings,
            ));
        }
    };
    let mut home_available = 0i64;
    for row in crate::core::utils::lua_list(&dst_net_val) {
        if row["missing"] == true || row["no_network"] == true {
            continue;
        }
        let n = row["items"]["logistic-robot"].as_i64().unwrap_or(0);
        if n > home_available {
            home_available = n;
        }
    }
    let replenish = if home_available >= SILO_LOGISTIC_ROBOT_REPLENISH_MIN_HOME {
        home_available.min(needed)
    } else {
        0
    };
    if replenish == 0 {
        warnings.push(format!(
            "{src} 发射井物流网仅剩 {src_robots} 台物流机器人，但 {dst} 发射井物流网可用库存仅 {home_available}（低于 {SILO_LOGISTIC_ROBOT_REPLENISH_MIN_HOME}），暂跳过自动补机"
        ));
        return Ok((
            0,
            Some(json!({
                "needed": true,
                "src_robots": src_robots,
                "home_available": home_available,
                "min_home_robots": SILO_LOGISTIC_ROBOT_REPLENISH_MIN_HOME,
                "replenish": 0,
                "reason": "home_robots_below_min",
                "target_robots": target_robots,
                "one_rocket_robots": one_rocket_robots,
                "metrics": metrics,
            })),
            warnings,
        ));
    }
    let feeder_val = match ctx.bridge().call(
        "source_robot_feeder",
        json!({
            "surface": src,
            "roboports": src_coords.iter().map(|p| json!([p[0], p[1]])).collect::<Vec<_>>(),
            "silos": silo_pts.iter().map(|&(x, y)| json!([x, y])).collect::<Vec<_>>(),
            "target_robots": target_robots,
        }),
    ) {
        Ok(v) => v,
        Err(err) => {
            warnings.push(format!("{src} 着陆台机器人馈送臂巡检失败：{err}"));
            json!({"ok": false, "error": err.to_string()})
        }
    };
    let feeder_found = feeder_val.get("found").and_then(Json::as_i64).unwrap_or(0);
    if feeder_found <= 0 {
        let reason = feeder_val
            .get("warning")
            .and_then(Json::as_str)
            .unwrap_or("no_ai_logistic_robot_feeder");
        warnings.push(format!(
            "{src} 未找到可提高目标的 AI 着陆台机器人馈送臂（{reason}），跳过跨星补机"
        ));
        return Ok((
            0,
            Some(json!({
                "needed": true,
                "src_robots": src_robots,
                "home_available": home_available,
                "replenish": 0,
                "skipped": reason,
                "target_robots": target_robots,
                "one_rocket_robots": one_rocket_robots,
                "metrics": metrics,
                "feeder": feeder_val,
            })),
            warnings,
        ));
    }
    let ledger_updates = match ctx.store.as_deref() {
        Some(store) => update_feeder_ledger_target(store, src, target_robots).unwrap_or_else(|err| {
            warnings.push(format!("{src} 着陆台馈送臂账本目标更新失败：{err}"));
            Vec::new()
        }),
        None => Vec::new(),
    };
    if let Err(err) = ctx.bridge().call(
        "landing_request",
        json!({
            "surface": src,
            "pads": src_pad_coords,
            "planet": src,
            "items": {"logistic-robot": replenish},
        }),
    ) {
        warnings.push(format!("{src} 着陆台设置补机请求失败：{err}"));
        return Ok((
            0,
            Some(json!({"needed": true, "src_robots": src_robots, "home_available": home_available, "replenish": 0,
                        "target_robots": target_robots, "feeder": feeder_val, "ledger": ledger_updates})),
            warnings,
        ));
    }
    warnings.push(format!(
        "{src} 发射井物流网仅剩 {src_robots} 台物流机器人，已自动挂接货船从 {dst} 补运 {replenish} 台 logistic-robot"
    ));
    Ok((
        replenish,
        Some(json!({
            "needed": true,
            "src_robots": src_robots,
            "home_available": home_available,
            "replenish": replenish,
            "target_robots": target_robots,
            "one_rocket_robots": one_rocket_robots,
            "metrics": metrics,
            "pads": src_pad_coords.len(),
            "feeder": feeder_val,
            "ledger": ledger_updates,
        })),
        warnings,
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        depot_intake, depot_link_anchors, depot_reaches_silo, one_live_network,
        plan_construction_tail_sync, quota_shared_taps, starter_steel_taps, BusState, Entity,
        TailSync, ROBOPORT, STARTER_PACK,
    };
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn construction_tail_sync_triggers_below_one_ton_and_clears_when_done() {
        let sub_ton = json!({
            "exists": true, "hub": true, "ai_owned": true, "index": 1,
            "location": "nauvis", "request_missing": true,
            "ghost_items": {"transport-belt": 11, "inserter": 16, "solar-panel": 16},
            "ghost_weights": {"transport-belt": 10000, "inserter": 20000, "solar-panel": 20000},
            "hub_items": {},
            "silos": [{"x": 10.5, "y": 20.5, "status": "rocket_ready", "target": null}]
        });
        assert_eq!(
            plan_construction_tail_sync("Nauvis orbital lab", &sub_ton),
            Some(TailSync::Set {
                index: 1,
                group: "fai:tail:1".into(),
                planet: "nauvis".into(),
                items: BTreeMap::from([
                    ("inserter".into(), 16),
                    ("solar-panel".into(), 16),
                    ("transport-belt".into(), 11),
                ]),
                mdc: BTreeMap::from([
                    ("inserter".into(), 16),
                    ("solar-panel".into(), 16),
                    ("transport-belt".into(), 11),
                ]),
            })
        );

        // Identical live tail section must be a no-op so in-flight robots are not interrupted.
        let mut synced = sub_ton.clone();
        synced["has_tail_section"] = json!(true);
        synced["tail_requests"] = json!({
            "transport-belt": {"min": 11, "mdc": 11, "from": "nauvis"},
            "inserter": {"min": 16, "mdc": 16, "from": "nauvis"},
            "solar-panel": {"min": 16, "mdc": 16, "from": "nauvis"}
        });
        assert_eq!(plan_construction_tail_sync("Nauvis orbital lab", &synced), None);

        // Partial hub inventory keeps min=ghost_cnt while lowering mdc to remaining deficit.
        let mut with_hub = sub_ton.clone();
        with_hub["hub_items"] = json!({"solar-panel": 4});
        let TailSync::Set { index, items, mdc, .. } =
            plan_construction_tail_sync("Nauvis orbital lab", &with_hub).unwrap()
        else {
            panic!("expected TailSync::Set");
        };
        assert_eq!(index, 1);
        assert_eq!(items["solar-panel"], 16);
        assert_eq!(mdc["solar-panel"], 12);

        // Full >= 1.00t single-item workload leaves native Factorio full-rocket delivery untouched.
        let mut full_ton = sub_ton.clone();
        full_ton["ghost_items"] = json!({"solar-panel": 50});
        assert_eq!(plan_construction_tail_sync("Nauvis orbital lab", &full_ton), None);

        // Busy silo while not yet synced waits for the active rocket first.
        let mut busy = sub_ton.clone();
        busy["silos"] = json!([{"x": 10.5, "y": 20.5, "status": "rocket_ready", "target": "Nauvis orbital lab"}]);
        assert_eq!(plan_construction_tail_sync("Nauvis orbital lab", &busy), None);

        // Non-AI player platforms are never touched.
        let mut human = sub_ton.clone();
        human["ai_owned"] = json!(false);
        assert_eq!(plan_construction_tail_sync("Player ship", &human), None);

        // Once ghosts are built (or platform departs), remove the temporary section.
        let done = json!({
            "exists": true, "hub": true, "ai_owned": true, "index": 1,
            "location": "nauvis", "request_missing": true,
            "has_tail_section": true, "hub_items": {}
        });
        assert_eq!(
            plan_construction_tail_sync("Nauvis orbital lab", &done),
            Some(TailSync::Clear { index: 1, group: "fai:tail:1".into() })
        );

        let mut departed = synced;
        departed["connection"] = json!("nauvis-vulcanus");
        assert_eq!(
            plan_construction_tail_sync("Nauvis orbital lab", &departed),
            Some(TailSync::Clear { index: 1, group: "fai:tail:1".into() })
        );
    }

    #[test]
    fn construction_tail_sync_handles_multi_item_over_one_ton_when_each_item_is_sub_ton() {
        // Live Windows direct-go-noenemy-v83 deadlock case: 7 items totaling 1.75t,
        // each individually < 1.00t so native request_missing never launches any rocket.
        let live_v83 = json!({
            "exists": true, "hub": true, "ai_owned": true, "index": 1,
            "location": "nauvis", "request_missing": true,
            "ghost_items": {
                "asteroid-collector": 4,
                "inserter": 16,
                "solar-panel": 16,
                "crusher": 3,
                "medium-electric-pole": 12,
                "transport-belt": 15,
                "assembling-machine-2": 1
            },
            "ghost_weights": {
                "asteroid-collector": 100000,
                "inserter": 20000,
                "solar-panel": 20000,
                "crusher": 100000,
                "medium-electric-pole": 20000,
                "transport-belt": 10000,
                "assembling-machine-2": 20000
            },
            "hub_items": {},
            "silos": [{"x": 10.5, "y": 20.5, "status": "rocket_ready", "target": null}]
        });
        assert_eq!(
            plan_construction_tail_sync("Nauvis orbital lab", &live_v83),
            Some(TailSync::Set {
                index: 1,
                group: "fai:tail:1".into(),
                planet: "nauvis".into(),
                items: BTreeMap::from([
                    ("assembling-machine-2".into(), 1),
                    ("asteroid-collector".into(), 4),
                    ("crusher".into(), 3),
                    ("inserter".into(), 16),
                    ("medium-electric-pole".into(), 12),
                    ("solar-panel".into(), 16),
                    ("transport-belt".into(), 15),
                ]),
                mdc: BTreeMap::from([
                    ("assembling-machine-2".into(), 1),
                    ("asteroid-collector".into(), 4),
                    ("crusher".into(), 3),
                    ("inserter".into(), 16),
                    ("medium-electric-pole".into(), 12),
                    ("solar-panel".into(), 16),
                    ("transport-belt".into(), 15),
                ]),
            })
        );

        // Mixed workload: >= 1.00t items stay with native full-rocket delivery while
        // per-item < 1.00t items enter fai:tail:1 (even when sub-ton items sum >= 1.00t).
        let mixed = json!({
            "exists": true, "hub": true, "ai_owned": true, "index": 1,
            "location": "nauvis", "request_missing": true,
            "ghost_items": {
                "space-platform-foundation": 260,
                "solar-panel": 50,
                "asteroid-collector": 4,
                "crusher": 3,
                "inserter": 16,
                "transport-belt": 15
            },
            "ghost_weights": {
                "space-platform-foundation": 20000,
                "solar-panel": 20000,
                "asteroid-collector": 100000,
                "crusher": 100000,
                "inserter": 20000,
                "transport-belt": 10000
            },
            "hub_items": {},
            "silos": [{"x": 10.5, "y": 20.5, "status": "rocket_ready", "target": null}]
        });
        let TailSync::Set { items, mdc, .. } =
            plan_construction_tail_sync("Nauvis orbital lab", &mixed).unwrap()
        else {
            panic!("expected TailSync::Set for sub-ton items in mixed workload");
        };
        assert!(!items.contains_key("space-platform-foundation"));
        assert!(!items.contains_key("solar-panel"));
        assert_eq!(items.len(), 4);
        assert_eq!(mdc["asteroid-collector"], 4);
        assert_eq!(mdc["crusher"], 3);
        assert_eq!(mdc["inserter"], 16);
        assert_eq!(mdc["transport-belt"], 15);

        // Once 50 solar-panels drop to 46 remaining via hub_items (920kg < 1.00t),
        // solar-panel joins fai:tail:1 with min=50, mdc=46.
        let mut partial_full = mixed.clone();
        partial_full["hub_items"] = json!({"solar-panel": 4});
        let TailSync::Set { items, mdc, .. } =
            plan_construction_tail_sync("Nauvis orbital lab", &partial_full).unwrap()
        else {
            panic!("expected TailSync::Set when hub drops item deficit below 1.00t");
        };
        assert_eq!(items["solar-panel"], 50);
        assert_eq!(mdc["solar-panel"], 46);
        assert!(!items.contains_key("space-platform-foundation"));

        // If only >= 1.00t items remain while a stale tail section exists, clear it.
        let only_full = json!({
            "exists": true, "hub": true, "ai_owned": true, "index": 1,
            "location": "nauvis", "request_missing": true,
            "has_tail_section": true,
            "ghost_items": {"space-platform-foundation": 100},
            "ghost_weights": {"space-platform-foundation": 20000},
            "hub_items": {}
        });
        assert_eq!(
            plan_construction_tail_sync("Nauvis orbital lab", &only_full),
            Some(TailSync::Clear { index: 1, group: "fai:tail:1".into() })
        );
    }

    #[test]
    fn construction_tail_sync_rpc_payload_and_race_guards() {
        use super::sync_construction_tail;
        use crate::core::{Bridge, Error, Json, Result, Settings};
        use crate::logistics::LogisticsContext;
        use crate::perception::PerceptionEngine;
        use crate::rules::{gamedata::bundled_space_age, TechState};
        use crate::world::WorldStore;
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex, RwLock};

        #[derive(Clone)]
        struct LivePlatform {
            index: u64,
            name: String,
            location: Option<String>,
            connection: Option<String>,
            request_missing: bool,
            ghosts: BTreeMap<String, i64>,
            weights: BTreeMap<String, i64>,
            hub_items: BTreeMap<String, i64>,
            sections: BTreeMap<String, BTreeMap<String, (i64, i64, String)>>,
        }

        struct LiveWorld {
            owners: HashMap<String, u64>,
            platforms: Vec<LivePlatform>,
            calls: Vec<(String, Json)>,
        }

        struct TailSyncMockBridge {
            world: Mutex<LiveWorld>,
        }

        impl TailSyncMockBridge {
            fn new(owners: HashMap<String, u64>, platforms: Vec<LivePlatform>) -> Self {
                Self {
                    world: Mutex::new(LiveWorld {
                        owners,
                        platforms,
                        calls: Vec::new(),
                    }),
                }
            }
        }

        impl Bridge for TailSyncMockBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                let mut w = self.world.lock().unwrap();
                w.calls.push((cmd.to_owned(), args.clone()));
                if cmd != "platform_tail_sync" {
                    return Err(Error::Command(format!("unexpected cmd: {cmd}")));
                }
                let name = args["name"].as_str().unwrap_or("");
                let index = args["index"].as_u64().unwrap_or(0);
                let tail_group = format!("fai:tail:{index}");
                if args.get("group").and_then(Json::as_str) != Some(tail_group.as_str()) {
                    return Ok(json!({"ok": false, "applied": false, "stale": true, "reason": "group_mismatch"}));
                }
                if w.owners.get(name).copied() != Some(index) {
                    return Ok(json!({"ok": false, "applied": false, "stale": true, "reason": "ownership_mismatch"}));
                }
                let Some(p) = w.platforms.iter_mut().find(|p| p.index == index) else {
                    return Ok(json!({"ok": false, "applied": false, "stale": true, "reason": "platform_not_found"}));
                };
                if p.name != name {
                    return Ok(json!({"ok": false, "applied": false, "stale": true, "reason": "platform_renamed"}));
                }
                let expected_action = args.get("expected_action").and_then(Json::as_str);
                let expected_planet = args.get("expected_planet").and_then(Json::as_str);
                let in_transit = p.connection.is_some();
                let valid_planet = p.location.as_deref().filter(|loc| {
                    ["nauvis", "vulcanus", "fulgora", "gleba", "aquilo"].contains(loc)
                });
                if in_transit || valid_planet.is_none() || !p.request_missing {
                    let reason = if in_transit {
                        "in_transit"
                    } else if valid_planet.is_none() {
                        "invalid_planet"
                    } else {
                        "request_missing_disabled"
                    };
                    let removed = p.sections.remove(&tail_group).is_some();
                    if expected_action == Some("set") {
                        return Ok(json!({
                            "ok": removed, "applied": removed, "stale": true,
                            "action": if removed { "cleared" } else { "rejected" },
                            "removed": removed, "reason": reason
                        }));
                    }
                    return Ok(json!({
                        "ok": true, "applied": removed, "stale": false,
                        "action": if removed { "cleared" } else { "noop" },
                        "removed": removed, "reason": reason
                    }));
                }
                let loc = valid_planet.unwrap().to_owned();
                let mut want = BTreeMap::new();
                for (item, &ghost_cnt) in &p.ghosts {
                    let hub_cnt = p.hub_items.get(item).copied().unwrap_or(0);
                    let rem = ghost_cnt - hub_cnt;
                    let weight = p.weights.get(item).copied().unwrap_or(1000).max(1);
                    if ghost_cnt > 0 && rem > 0 && rem.saturating_mul(weight) < 1_000_000 {
                        let cap = (1_000_000 / weight).max(1);
                        want.insert(item.clone(), (ghost_cnt, rem.min(cap).max(1), loc.clone()));
                    }
                }
                if want.is_empty() {
                    let removed = p.sections.remove(&tail_group).is_some();
                    if expected_action == Some("set") {
                        return Ok(json!({
                            "ok": removed, "applied": removed, "stale": true,
                            "action": if removed { "cleared" } else { "rejected" },
                            "removed": removed, "reason": "no_sub_ton_tail"
                        }));
                    }
                    return Ok(json!({
                        "ok": true, "applied": removed, "stale": false,
                        "action": if removed { "cleared" } else { "noop" },
                        "removed": removed
                    }));
                }
                if expected_action == Some("clear") {
                    return Ok(json!({
                        "ok": false, "applied": false, "stale": true,
                        "action": "rejected", "removed": false, "reason": "live_tail_needed"
                    }));
                }
                if expected_planet.is_some_and(|ep| ep != loc) {
                    return Ok(json!({
                        "ok": false, "applied": false, "stale": true,
                        "action": "rejected", "removed": false, "reason": "planet_changed"
                    }));
                }
                if p.sections.get(&tail_group) == Some(&want) {
                    return Ok(json!({"ok": true, "applied": false, "stale": false, "action": "noop"}));
                }
                p.sections.insert(tail_group, want);
                Ok(json!({"ok": true, "applied": true, "stale": false, "action": "set"}))
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "fai-tail-sync-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let route_group = "fai:nauvis->vulcanus".to_owned();
        let route_items = BTreeMap::from([(
            "steel-plate".to_owned(),
            (100, 100, "nauvis".to_owned()),
        )]);
        let bridge = Arc::new(TailSyncMockBridge::new(
            HashMap::from([("Nauvis orbital lab".to_owned(), 1)]),
            vec![LivePlatform {
                index: 1,
                name: "Nauvis orbital lab".into(),
                location: Some("nauvis".into()),
                connection: None,
                request_missing: true,
                ghosts: BTreeMap::from([("asteroid-collector".into(), 4)]),
                weights: BTreeMap::from([("asteroid-collector".into(), 100_000)]),
                hub_items: BTreeMap::new(),
                sections: BTreeMap::from([(route_group.clone(), route_items.clone())]),
            }],
        ));
        let store = WorldStore::new(&dir, "nauvis");
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            ..Default::default()
        }));
        let bridge_dyn: Arc<dyn Bridge> = bridge.clone();
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge_dyn,
            Some(bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store), None, None);

        // 1) Initial Set uses dedicated `platform_tail_sync` with index/group/expected_action/silos.
        let status_need = json!({
            "exists": true, "hub": true, "ai_owned": true, "index": 1,
            "location": "nauvis", "request_missing": true,
            "ghost_items": {"asteroid-collector": 4},
            "ghost_weights": {"asteroid-collector": 100000},
            "hub_items": {},
            "silos": [{"x": 12.5, "y": -4.5, "status": "rocket_ready", "target": null}]
        });
        let res_set = sync_construction_tail(&ctx, "Nauvis orbital lab", &status_need)
            .unwrap()
            .expect("expected platform_tail_sync Set");
        assert_eq!(res_set["ok"], true);
        assert_eq!(res_set["action"], "set");
        {
            let w = bridge.world.lock().unwrap();
            assert_eq!(w.calls.len(), 1);
            assert_eq!(w.calls[0].0, "platform_tail_sync");
            assert_eq!(w.calls[0].1["index"], 1);
            assert_eq!(w.calls[0].1["group"], "fai:tail:1");
            assert_eq!(w.calls[0].1["expected_action"], "set");
            assert_eq!(w.calls[0].1["expected_planet"], "nauvis");
            assert_eq!(w.calls[0].1["surface"], "nauvis");
            assert_eq!(w.calls[0].1["silos"], json!([[12.5, -4.5]]));
            assert!(w.platforms[0].sections.contains_key("fai:tail:1"));
            assert_eq!(w.platforms[0].sections.get(&route_group), Some(&route_items));
        }

        // 2) Repeated identical state short-circuits in Rust (zero additional bridge calls).
        let mut status_synced = status_need.clone();
        status_synced["has_tail_section"] = json!(true);
        status_synced["tail_requests"] = json!({
            "asteroid-collector": {"min": 4, "mdc": 4, "from": "nauvis"}
        });
        assert_eq!(
            sync_construction_tail(&ctx, "Nauvis orbital lab", &status_synced).unwrap(),
            None
        );
        assert_eq!(bridge.world.lock().unwrap().calls.len(), 1);

        // 3) Same-ship same-port race (old Set arriving after new Clear):
        // Collectors arrive, newer poll B clears `fai:tail:1`, then stale poll A's Set arrives.
        bridge.world.lock().unwrap().platforms[0].ghosts.clear();
        let status_done = json!({
            "exists": true, "hub": true, "ai_owned": true, "index": 1,
            "location": "nauvis", "request_missing": true,
            "has_tail_section": true, "hub_items": {}
        });
        let res_clear = sync_construction_tail(&ctx, "Nauvis orbital lab", &status_done)
            .unwrap()
            .expect("expected platform_tail_sync Clear");
        assert_eq!(res_clear["ok"], true);
        assert_eq!(res_clear["action"], "cleared");
        assert!(!bridge.world.lock().unwrap().platforms[0].sections.contains_key("fai:tail:1"));

        let res_stale_set = sync_construction_tail(&ctx, "Nauvis orbital lab", &status_need)
            .unwrap()
            .expect("stale Set reaches atomic guard");
        assert_eq!(res_stale_set["ok"], false);
        assert_eq!(res_stale_set["stale"], true);
        assert_eq!(res_stale_set["reason"], "no_sub_ton_tail");
        assert!(
            !bridge.world.lock().unwrap().platforms[0].sections.contains_key("fai:tail:1"),
            "stale Set must never re-create fai:tail:1 after newer Clear"
        );

        // 4) Reverse race (old Clear arriving after new Set on same index/port):
        bridge.world.lock().unwrap().platforms[0]
            .ghosts
            .insert("asteroid-collector".into(), 4);
        let res_new_set = sync_construction_tail(&ctx, "Nauvis orbital lab", &status_need)
            .unwrap()
            .expect("new Set creates live fai:tail:1");
        assert_eq!(res_new_set["ok"], true);
        let res_stale_clear = sync_construction_tail(&ctx, "Nauvis orbital lab", &status_done)
            .unwrap()
            .expect("stale Clear reaches atomic guard");
        assert_eq!(res_stale_clear["ok"], false);
        assert_eq!(res_stale_clear["stale"], true);
        assert_eq!(res_stale_clear["reason"], "live_tail_needed");
        assert!(
            bridge.world.lock().unwrap().platforms[0].sections.contains_key("fai:tail:1"),
            "stale Clear must not wipe live fai:tail:1"
        );

        // 5) In-transit / departure switch: Clear on same verified index cleans fai:tail:1
        // while preserving route section; stale Set in transit is rejected.
        bridge.world.lock().unwrap().platforms[0].connection = Some("nauvis-vulcanus".into());
        let mut status_departed = status_synced.clone();
        status_departed["connection"] = json!("nauvis-vulcanus");
        let res_dep_clear = sync_construction_tail(&ctx, "Nauvis orbital lab", &status_departed)
            .unwrap()
            .expect("in-transit Clear allowed for same index");
        assert_eq!(res_dep_clear["ok"], true);
        assert_eq!(res_dep_clear["action"], "cleared");
        assert_eq!(res_dep_clear["removed"], true);
        {
            let w = bridge.world.lock().unwrap();
            assert!(!w.platforms[0].sections.contains_key("fai:tail:1"));
            assert_eq!(w.platforms[0].sections.get(&route_group), Some(&route_items));
        }
        let res_transit_set = sync_construction_tail(&ctx, "Nauvis orbital lab", &status_need)
            .unwrap()
            .expect("stale Set while in transit reaches guard");
        assert_eq!(res_transit_set["ok"], false);
        assert_eq!(res_transit_set["stale"], true);
        assert_eq!(res_transit_set["reason"], "in_transit");
        assert!(!bridge.world.lock().unwrap().platforms[0].sections.contains_key("fai:tail:1"));

        // Planet change rejects stale Nauvis Set without mutating.
        {
            let mut w = bridge.world.lock().unwrap();
            w.platforms[0].connection = None;
            w.platforms[0].location = Some("vulcanus".into());
        }
        let res_planet_chg = sync_construction_tail(&ctx, "Nauvis orbital lab", &status_need)
            .unwrap()
            .expect("stale Nauvis Set on Vulcanus reaches guard");
        assert_eq!(res_planet_chg["ok"], false);
        assert_eq!(res_planet_chg["stale"], true);
        assert_eq!(res_planet_chg["reason"], "planet_changed");
        assert!(!bridge.world.lock().unwrap().platforms[0].sections.contains_key("fai:tail:1"));

        // 6) Same display name, different index (同名异号): never mutates platform #2.
        {
            let mut w = bridge.world.lock().unwrap();
            w.owners.insert("Nauvis orbital lab".into(), 2);
            w.platforms = vec![LivePlatform {
                index: 2,
                name: "Nauvis orbital lab".into(),
                location: Some("nauvis".into()),
                connection: None,
                request_missing: true,
                ghosts: BTreeMap::from([("asteroid-collector".into(), 4)]),
                weights: BTreeMap::from([("asteroid-collector".into(), 100_000)]),
                hub_items: BTreeMap::new(),
                sections: BTreeMap::from([(route_group.clone(), route_items.clone())]),
            }];
        }
        let res_wrong_idx = sync_construction_tail(&ctx, "Nauvis orbital lab", &status_need)
            .unwrap()
            .expect("stale index=1 reaches ownership guard");
        assert_eq!(res_wrong_idx["ok"], false);
        assert_eq!(res_wrong_idx["stale"], true);
        assert_eq!(res_wrong_idx["reason"], "ownership_mismatch");
        {
            let w = bridge.world.lock().unwrap();
            assert!(!w.platforms[0].sections.contains_key("fai:tail:1"));
            assert!(!w.platforms[0].sections.contains_key("fai:tail:2"));
            assert_eq!(w.platforms[0].sections.get(&route_group), Some(&route_items));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quota_shared_taps_relieves_legacy_unkeyed_upstream_splitters() {
        let bus: BusState = serde_json::from_value(json!({
            "x0": 0, "B": 0, "end_x": 200,
            "lanes": [
                {"index": 18, "item": "electric-engine-unit", "fc": 0},
                {"index": 19, "item": "crusher", "fc": 0, "key": "p10:platform:crusher"}
            ],
            "modules": [
                {"id": "p10:s38-crusher", "name": "crusher", "x": 10, "y": 0, "width": 1, "height": 1, "entities": [], "ports": [], "info": {"quota": {"grant": 3}}},
                {"id": "p10:s48-frame", "name": "frame", "x": 50, "y": 0, "width": 1, "height": 1, "entities": [], "ports": [], "info": {}},
                {"id": "p10:s62-depot", "name": "depot", "x": 90, "y": 0, "width": 1, "height": 1, "entities": [], "ports": [], "info": {}}
            ],
            "taps": [
                {"lane": 18, "x": 12, "module": "p10:s38-crusher", "port": "in"},
                {"lane": 18, "x": 52, "module": "p10:s48-frame", "port": "in"},
                {"lane": 19, "x": 14, "module": "p10:s38-crusher", "port": "in"},
                {"lane": 19, "x": 92, "module": "p10:s62-depot", "port": "in"}
            ]
        })).unwrap();
        assert_eq!(quota_shared_taps(&bus), vec![0]);
    }

    #[test]
    fn foundation_tap_shares_only_the_steel_lane_feeding_pack_assembly() {
        let module = |id, product| json!({
            "id":id,"name":id,"x":0,"y":0,"width":1,"height":1,
            "entities":[],"ports":[],"info":{"product":product}
        });
        let mut bus: BusState = serde_json::from_value(json!({
            "x0":0,"B":0,"end_x":50,
            "lanes":[{"index":0,"item":"steel-plate","fc":0},{"index":1,"item":"steel-plate","fc":0}],
            "modules":[module("foundation","space-platform-foundation"), module("pack",STARTER_PACK)],
            "taps":[
                {"lane":0,"x":10,"module":"foundation","port":"in"},
                {"lane":0,"x":20,"module":"pack","port":"in"},
                {"lane":1,"x":30,"module":"foundation","port":"in"}
            ]
        })).unwrap();
        assert_eq!(starter_steel_taps(&bus), vec![0]);
        bus.taps[0].share_output = true;
        assert!(starter_steel_taps(&bus).is_empty());
    }

    #[test]
    fn relay_cannot_substitute_for_the_depot_intake() {
        let port = Entity { name: ROBOPORT.into(), x: 8, y: 12, w: 4, h: 4, ..Entity::default() };
        assert_eq!(depot_intake(&port), Some((10.0, 14.0)));
        assert_eq!(depot_intake(&port.role("robonet")), None);
    }

    #[test]
    fn depot_link_scans_only_the_gap_to_an_existing_silo_network() {
        let silo = (1597.0, 488.0, 1606.0, 497.0);
        let new_depot = [(2510.0, 491.0)];
        let old_network = [(1966.0, 491.0), (1918.0, 491.0)];
        assert_eq!(
            depot_link_anchors(&new_depot, &old_network, &[silo]),
            Some((new_depot[0], old_network[0], silo)),
        );
        assert_eq!(
            depot_link_anchors(&new_depot, &[], &[silo]),
            Some((new_depot[0], (1601.5, 492.5), silo)),
        );
    }

    #[test]
    fn live_link_probes_reject_split_missing_or_unpowered_networks() {
        assert!(one_live_network(&json!([{"cells":1}]), 1));
        assert!(one_live_network(&json!([{"cells":2}]), 2));
        assert!(!one_live_network(&json!([{"cells":1}]), 2));
        assert!(!one_live_network(&json!([{"cells":5},{"cells":5}]), 2));
        assert!(!one_live_network(&json!([{"cells":5},{"missing":true}]), 2));
        assert!(!one_live_network(&json!([{"no_network":true}]), 1));
        assert!(!one_live_network(&json!([]), 2));
    }

    #[test]
    fn silo_must_be_connected_to_the_latest_depot_not_an_unrelated_old_one() {
        let latest = [(0.0, 0.0)];
        let silo = [(195.5, -4.5, 204.5, 4.5)];
        assert!(!depot_reaches_silo(&latest, &[(200.0, 0.0)], &silo));
        assert!(!depot_reaches_silo(&[], &[(200.0, 0.0)], &silo));
        assert!(depot_reaches_silo(
            &latest,
            &[
                (200.0, 0.0),
                (144.0, 0.0),
                (96.0, 0.0),
                (48.0, 0.0),
                (192.0, 0.0)
            ],
            &silo,
        ));
        assert!(depot_reaches_silo(&[(192.0, 0.0)], &[], &silo));
        assert!(!depot_reaches_silo(
            &latest,
            &[(48.1, 0.0), (96.1, 0.0), (144.1, 0.0), (192.1, 0.0)],
            &silo
        ));
    }

    #[test]
    fn quota_shared_taps_includes_unquoted_intermediate_upstream_of_quota_consumer() {
        use crate::geometry::bus_layout::{BusState, Lane, ModuleRec, TapRec};
        let mut bus = BusState::new(0, 0);
        bus.lanes.push(Lane {
            index: 18,
            item: "electric-engine-unit".into(),
            fc: 1000,
            from_west: false,
            supply: 0.2,
            demand: 0.2,
            key: None,
            to_end: false,
            quota: false,
        });
        bus.lanes.push(Lane {
            index: 41,
            item: "asteroid-collector".into(),
            fc: 1220,
            from_west: false,
            supply: 0.01,
            demand: 0.01,
            key: Some("p10:platform:asteroid-collector".into()),
            to_end: false,
            quota: true,
        });
        let mk_mod = |id: &str, quota: Option<i64>| {
            let mut info = crate::core::Map::new();
            if let Some(g) = quota {
                info.insert("quota".into(), json!({"grant": g, "item": id}));
            }
            ModuleRec {
                id: id.into(),
                name: id.into(),
                kind: if id.ends_with("-depot") { "depot" } else { "module" }.into(),
                x: 0,
                y: 0,
                width: 10,
                height: 6,
                entities: vec![],
                ports: vec![],
                external: vec![],
                warnings: vec![],
                info,
            }
        };
        bus.modules.push(mk_mod("p10:s48-flying-robot-frame", None));
        bus.modules.push(mk_mod("p10:s52-asteroid-collector", Some(4)));
        bus.modules.push(mk_mod("p10:s62-depot", None));
        bus.taps.push(TapRec {
            lane: 18,
            x: 1169,
            module: "p10:s48-flying-robot-frame".into(),
            port: "in:electric-engine-unit".into(),
            rate: 0.05,
            share_output: false,
        });
        bus.taps.push(TapRec {
            lane: 18,
            x: 1226,
            module: "p10:s52-asteroid-collector".into(),
            port: "in:electric-engine-unit".into(),
            rate: 0.05,
            share_output: true,
        });
        bus.taps.push(TapRec {
            lane: 41,
            x: 1263,
            module: "p10:s62-depot".into(),
            port: "in:asteroid-collector".into(),
            rate: 0.01,
            share_output: false,
        });
        // Tap 0 (unquoted flying-robot-frame upstream of quota asteroid-collector) must be shared;
        // Tap 2 (keyed private depot lane) must NOT be touched.
        assert_eq!(quota_shared_taps(&bus), vec![0]);

        // Keyed depot lane with an upstream intermediate consumer (e.g. splitter on transport-belt)
        // must share ONLY the upstream consumer tap and still leave the depot tap untouched.
        bus.lanes.push(Lane {
            index: 136,
            item: "transport-belt".into(),
            fc: 3046,
            from_west: false,
            supply: 0.02,
            demand: 0.02,
            key: Some("p10:platform:transport-belt".into()),
            to_end: false,
            quota: false,
        });
        bus.modules.push(mk_mod("p10:s66-splitter", Some(1)));
        bus.taps.push(TapRec {
            lane: 136,
            x: 3069,
            module: "p10:s66-splitter".into(),
            port: "y".into(),
            rate: 0.01,
            share_output: false,
        });
        bus.taps.push(TapRec {
            lane: 136,
            x: 3140,
            module: "p10:s62-depot".into(),
            port: "transport-belt".into(),
            rate: 0.01,
            share_output: false,
        });
        use super::quota_shared_taps_scoped;
        use std::collections::HashSet;
        let missing = HashSet::from(["transport-belt".to_string()]);
        assert_eq!(quota_shared_taps_scoped(&bus, Some(&missing)), vec![3]);
        assert_eq!(quota_shared_taps(&bus), vec![0, 3]);
    }

    #[test]
    fn quota_shared_taps_scoped_narrows_to_active_depot_missing_supply_chain() {
        use super::quota_shared_taps_scoped;
        use crate::geometry::bus_layout::{BusState, Lane, ModuleRec, TapRec};
        use std::collections::HashSet;
        let mut bus = BusState::new(0, 0);
        bus.lanes.push(Lane {
            index: 10, item: "low-density-structure".into(), fc: 197,
            from_west: false, supply: 1.0, demand: 1.0, key: None, to_end: false, quota: false,
        });
        bus.lanes.push(Lane {
            index: 18, item: "electric-engine-unit".into(), fc: 521,
            from_west: false, supply: 1.0, demand: 1.0, key: None, to_end: false, quota: false,
        });
        let mk_mod = |id: &str, kind: &str, x: i64, product: Option<&str>, quota: Option<(&str, i64)>| {
            let mut info = crate::core::Map::new();
            if let Some(p) = product {
                info.insert("product".into(), json!(p));
            }
            if let Some((item, g)) = quota {
                info.insert("quota".into(), json!({"grant": g, "item": item}));
            }
            ModuleRec {
                id: id.into(), name: id.into(), kind: kind.into(),
                x, y: 0, width: 10, height: 6,
                entities: vec![], ports: vec![], external: vec![], warnings: vec![], info,
            }
        };
        bus.modules.push(mk_mod("p8:s33-silo", "silo", 280, None, None));
        bus.modules.push(mk_mod("p9:s26-flying-robot-frame", "module", 585, Some("flying-robot-frame"), None));
        bus.modules.push(mk_mod("p9:s37-depot", "depot", 640, None, None));
        bus.modules.push(mk_mod("p10:s36-chemical", "chemical_cell", 1006, Some("electric-engine-unit"), None));
        bus.modules.push(mk_mod("p10:s37-lds", "module", 1019, Some("low-density-structure"), None));
        bus.modules.push(mk_mod("p10:s38-crusher", "module", 1043, Some("crusher"), Some(("crusher", 3))));
        bus.modules.push(mk_mod("p10:s48-flying-robot-frame", "module", 1165, Some("flying-robot-frame"), None));
        bus.modules.push(mk_mod("p10:s52-asteroid-collector", "module", 1220, Some("asteroid-collector"), Some(("asteroid-collector", 4))));
        bus.modules.push(mk_mod("p10:s62-depot", "depot", 1260, None, None));

        // tap 0: p8 unrelated silo on lane 10
        bus.taps.push(TapRec { lane: 10, x: 288, module: "p8:s33-silo".into(), port: "in".into(), rate: 0.1, share_output: false });
        // tap 1: p9 unrelated frame on lane 18 (west of p10:s36-chemical)
        bus.taps.push(TapRec { lane: 18, x: 591, module: "p9:s26-flying-robot-frame".into(), port: "in".into(), rate: 0.1, share_output: false });
        // tap 2: p10 crusher already shared
        bus.taps.push(TapRec { lane: 18, x: 1047, module: "p10:s38-crusher".into(), port: "in".into(), rate: 0.1, share_output: true });
        // tap 3: p10 frame unshared upstream of p10 asteroid-collector -> MUST be selected!
        bus.taps.push(TapRec { lane: 18, x: 1169, module: "p10:s48-flying-robot-frame".into(), port: "in".into(), rate: 0.1, share_output: false });
        // tap 4: p10 asteroid-collector on lane 18
        bus.taps.push(TapRec { lane: 18, x: 1226, module: "p10:s52-asteroid-collector".into(), port: "in".into(), rate: 0.1, share_output: true });
        // tap 5: p10 asteroid-collector on lane 10
        bus.taps.push(TapRec { lane: 10, x: 1224, module: "p10:s52-asteroid-collector".into(), port: "in".into(), rate: 0.1, share_output: true });

        let missing = HashSet::from(["asteroid-collector".to_string()]);
        assert_eq!(
            quota_shared_taps_scoped(&bus, Some(&missing)),
            vec![3],
            "must target only p10:s48-flying-robot-frame without mutating p8/p9 taps"
        );
        assert_eq!(
            quota_shared_taps_scoped(&bus, None),
            vec![3],
            "launch-time fallback must also stay within active depot plan p10"
        );
    }

    #[test]
    fn share_launch_bus_taps_preserves_concurrent_module_commit() {
        use super::share_launch_bus_taps;
        use crate::core::{Bridge, Error, Json, Result, Settings};
        use crate::geometry::bus_layout::{BusState, Lane, ModuleRec, TapRec};
        use crate::logistics::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{WorldStore, WorldTransaction};
        use std::collections::HashSet;
        use std::sync::{Arc, Mutex, RwLock};

        struct TapMockBridge {
            calls: Mutex<Vec<Json>>,
        }
        impl Bridge for TapMockBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "share_bus_splitters" => {
                        let count = args["splitters"].as_array().map(Vec::len).unwrap_or(0);
                        self.calls.lock().unwrap().push(args);
                        Ok(json!({"ok": true, "shared": count}))
                    }
                    "read_map_tags" => Ok(json!({"tags": []})),
                    other => Err(Error::Command(format!("unexpected tap mock call: {other}"))),
                }
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "fai-space-concurrent-taps-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store_a = WorldStore::new(&dir, "nauvis");
        let store_b = WorldStore::new(&dir, "nauvis");
        let district_id = "bus-nauvis-orbit".to_string();

        let mk_mod = |id: &str, kind: &str, x: i64, product: Option<&str>, quota: Option<(&str, i64)>| {
            let mut info = crate::core::Map::new();
            if let Some(p) = product {
                info.insert("product".into(), json!(p));
            }
            if let Some((item, g)) = quota {
                info.insert("quota".into(), json!({"grant": g, "item": item}));
            }
            ModuleRec {
                id: id.into(), name: id.into(), kind: kind.into(),
                x, y: 0, width: 10, height: 6,
                entities: vec![], ports: vec![], external: vec![], warnings: vec![], info,
            }
        };
        let mut bus_a = BusState::new(0, 0);
        bus_a.lanes.push(Lane {
            index: 0, item: "electric-engine-unit".into(), fc: 0,
            from_west: false, supply: 1.0, demand: 1.0, key: None, to_end: false, quota: false,
        });
        bus_a.modules.push(mk_mod("p10:s48-flying-robot-frame", "module", 20, Some("flying-robot-frame"), None));
        bus_a.modules.push(mk_mod("p10:s52-asteroid-collector", "module", 60, Some("asteroid-collector"), Some(("asteroid-collector", 4))));
        bus_a.modules.push(mk_mod("p10:s62-depot", "depot", 90, None, None));
        bus_a.taps.push(TapRec { lane: 0, x: 24, module: "p10:s48-flying-robot-frame".into(), port: "in".into(), rate: 0.1, share_output: false });
        bus_a.taps.push(TapRec { lane: 0, x: 64, module: "p10:s52-asteroid-collector".into(), port: "in".into(), rate: 0.1, share_output: true });

        let mut init_tx = WorldTransaction::new("seed-bus-a");
        init_tx.district_data_updates.insert(
            district_id.clone(),
            json!({"bus_state": serde_json::to_value(&bus_a).unwrap()}),
        );
        store_a.commit(&init_tx, Some("nauvis")).unwrap();

        let bridge = Arc::new(TapMockBridge { calls: Mutex::new(Vec::new()) });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            ..Settings::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store_a.clone()),
            Some(district_id.clone()),
            None,
        );

        // Process A takes a stale pre-lock read (simulating space_ops status before lock).
        let stale_prelock_bus = ctx.bus_state(None).unwrap();
        assert_eq!(stale_prelock_bus.modules.len(), 3);

        // Concurrent writer B commits a new module between A's read and A's lock acquisition!
        let mut bus_b = bus_a.clone();
        bus_b.modules.push(mk_mod("p10:s99-concurrent-module", "module", 120, Some("radar"), None));
        let mut tx_b = WorldTransaction::new("concurrent-writer-b");
        tx_b.district_data_updates.insert(
            district_id.clone(),
            json!({"bus_state": serde_json::to_value(&bus_b).unwrap()}),
        );
        store_b.commit(&tx_b, Some("nauvis")).unwrap();

        // Now A acquires lock and runs share_launch_bus_taps: it MUST read live B inside the lock
        // and preserve p10:s99-concurrent-module while setting tap[0].share_output = true!
        let _guard = store_a.try_lock_game_mutation(Some("nauvis")).unwrap().unwrap();
        let missing = HashSet::from(["asteroid-collector".to_string()]);
        let shared = share_launch_bus_taps(&ctx, false, Some(&missing)).unwrap();
        assert_eq!(shared, 1);
        assert_eq!(bridge.calls.lock().unwrap().len(), 1);

        let final_bus = ctx.bus_state(None).unwrap();
        assert!(
            final_bus.module("p10:s99-concurrent-module").is_some(),
            "concurrent writer's newly committed module must be preserved in ledger"
        );
        assert!(final_bus.taps[0].share_output, "target tap must be marked share_output=true");
        assert_eq!(
            share_launch_bus_taps(&ctx, false, Some(&missing)).unwrap(),
            0,
            "second run must be a no-op once tap is shared"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn setup_route_builds_source_export_links_robonet_and_upgrades_nauvis_landing_idempotently() {
        use super::{ensure_route_landing_unloaders, ensure_route_source_export};
        use crate::core::{Bridge, BuildMode, Error, Json, JsonExt, Result, Settings};
        use crate::geometry::bus_layout::BusManager;
        use crate::geometry::templates::{
            landing::{build_landing, LandingSpec},
            production,
        };
        use crate::logistics::{base::entlikes, interplanetary::InterplanetaryLogistics, LogisticsContext};
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{ledgers::entities_to_asset_records, WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex, RwLock};

        struct RouteMockBridge {
            calls: Mutex<Vec<(String, Json)>>,
            jobs: Mutex<Vec<Json>>,
            vulcanus_poles: Mutex<Vec<[f64; 2]>>,
        }
        impl Bridge for RouteMockBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                self.calls.lock().unwrap().push((cmd.to_string(), args.clone()));
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 100})),
                    "export_prototypes" => Ok(json!({})),
                    "set_config" => Ok(json!({"ok": true})),
                    "get_config" => Ok(json!({
                        "human_margin": 2,
                        "build_mode": "instant",
                        "build_mode_from_game": true,
                        "free_materials": false,
                        "auto_craft": false
                    })),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "enemy_bases" => Ok(json!({"bases": [], "demolishers": []})),
                    "job_status" => {
                        let jobs = self.jobs.lock().unwrap();
                        if let Some(id) = args["id"].as_u64() {
                            Ok(jobs
                                .iter()
                                .find(|j| j["id"].as_u64() == Some(id))
                                .cloned()
                                .unwrap_or_else(|| json!({"id": id, "state": "gone"})))
                        } else {
                            Ok(json!(jobs.clone()))
                        }
                    }
                    "check_placement" => {
                        let n = args.list_of("entities").len();
                        Ok(json!({"preflight": {"conflict": 0, "exists": 0, "ok": n}, "conflicts": []}))
                    }
                    "build" => {
                        let mut jobs = self.jobs.lock().unwrap();
                        let jid = (jobs.len() + 1) as u64;
                        let n = args.list_of("entities").len();
                        if args["surface"].as_str() == Some("vulcanus") {
                            let mut poles = self.vulcanus_poles.lock().unwrap();
                            for e in args.list_of("entities") {
                                if e["name"].as_str().is_some_and(|s| s.contains("pole")) {
                                    if let (Some(x), Some(y)) = (e["x"].as_f64(), e["y"].as_f64()) {
                                        poles.push([x, y]);
                                    }
                                }
                            }
                        }
                        jobs.push(json!({
                            "id": jid,
                            "label": args["label"],
                            "state": "done",
                            "placed": n,
                            "built": n,
                            "failed": 0
                        }));
                        Ok(json!({"ok": true, "accepted": true, "job": jid, "state": "done", "placed": n, "built": n}))
                    }
                    "pole_networks" => {
                        if args["surface"].as_str() == Some("vulcanus") {
                            let poles = self.vulcanus_poles.lock().unwrap().clone();
                            Ok(json!({"networks": [{"id": 1, "gen_ready": 1, "poles": poles}]}))
                        } else {
                            Ok(json!({"networks": [{"id": 1, "gen_ready": 1, "poles": []}]}))
                        }
                    }
                    "scan_area" => {
                        let a = args["area"].as_array().unwrap();
                        let x0 = a[0][0].as_i64().unwrap();
                        let y0 = a[0][1].as_i64().unwrap();
                        let x1 = a[1][0].as_i64().unwrap();
                        let y1 = a[1][1].as_i64().unwrap();
                        let w = (x1 - x0).max(1) as usize;
                        let h = (y1 - y0).max(1) as usize;
                        let row = ".".repeat(w);
                        Ok(json!({"x0": x0, "y0": y0, "rows": vec![row; h]}))
                    }
                    "platform_status" => Ok(json!({
                        "exists": true, "hub": true, "ai_owned": true, "index": 7,
                        "thrusters": 2, "turrets": {"gun": 6}
                    })),
                    "platform_requests" => Ok(json!({"ok": true, "count": 1, "silos": {"updated": 1}})),
                    "landing_pads" => Ok(json!({"pads": [{"x": 6.0, "y": 14.0, "ai": true}]})),
                    "landing_request" => Ok(json!({"ok": true, "pads": [{"x": 6.0, "y": 14.0}]})),
                    "platform_schedule" => Ok(json!({"ok": true, "records_set": 2, "paused": false})),
                    other => Err(Error::Command(format!("unexpected route mock call: {other}"))),
                }
            }
        }

        let data = crate::rules::gamedata::bundled_space_age();
        let dir = std::env::temp_dir().join(format!(
            "fai-setup-route-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "vulcanus");

        // 1) Seed Vulcanus bus with metallurgic-science-pack public lane + rocket-silo + standalone
        //    robonet feeder roboport 64 tiles away (with a powered pole line between them).
        let vulc_items = vec!["metallurgic-science-pack".to_string()];
        let vulc_supply = IndexMap::from([("metallurgic-science-pack".to_string(), 0.5)]);
        let mut vulc_bus = BusManager::create(
            0, 0, &vulc_items, "transport-belt", 6, 4, "medium-electric-pole", &vulc_supply, data.clone(), true,
        )
        .unwrap();
        let silo_lay = production::layout(
            "silo",
            &json!({
                "items": ["low-density-structure", "processing-unit", "rocket-fuel"],
                "recipe": "rocket-part",
                "belt": "transport-belt",
                "inserter": "fast-inserter",
                "pole": "medium-electric-pole"
            }),
            &data,
        )
        .unwrap();
        vulc_bus.add_module(&silo_lay, Some("p1:silo"), "silo", Some(0)).unwrap();
        let mut vulc_poles: Vec<[f64; 2]> = vulc_bus
            .full_layout()
            .unwrap()
            .entities
            .iter()
            .filter(|e| data.poles.contains_key(&e.name))
            .map(|e| {
                let (cx, cy) = e.center();
                [cx, cy]
            })
            .collect();
        let mut vtx = WorldTransaction::new("seed-vulcanus");
        vtx.district_data_updates.insert(
            "bus-vulcanus-metallurgy".into(),
            json!({"bus_state": serde_json::to_value(&vulc_bus.state).unwrap()}),
        );
        // Standalone robonet feeder roboport at (0, -68) + powered medium poles every 6 tiles down to bus.
        let mut robonet_ents = vec![Entity::new(ROBOPORT, 0, -68, 4, 4, 0)];
        for py in (-68..=6).step_by(6) {
            robonet_ents.push(Entity::new("medium-electric-pole", 8, py, 1, 1, 0));
            vulc_poles.push([8.5, py as f64 + 0.5]);
        }
        vtx.upsert_assets = entities_to_asset_records(
            &entlikes(&robonet_ents),
            "ai",
            "bus-vulcanus-metallurgy",
            "robonet",
            "robonet",
            false,
        );
        store.commit(&vtx, Some("vulcanus")).unwrap();

        // 2) Seed Nauvis bus with v83-style p10:s63-landing (only space-science-pack).
        let nauv_items = vec!["automation-science-pack".to_string()];
        let nauv_supply = IndexMap::from([("automation-science-pack".to_string(), 1.0)]);
        let mut nauv_bus = BusManager::create(
            0, 0, &nauv_items, "transport-belt", 6, 4, "small-electric-pole", &nauv_supply, data.clone(), true,
        )
        .unwrap();
        let landing_lay = build_landing(&LandingSpec::new("space-science-pack", 0.25), &data).unwrap();
        nauv_bus.add_module(&landing_lay, Some("p10:s63-landing"), "landing", Some(0)).unwrap();
        let mut ntx = WorldTransaction::new("seed-nauvis");
        ntx.district_data_updates.insert(
            "bus-nauvis-orbit".into(),
            json!({"bus_state": serde_json::to_value(&nauv_bus.state).unwrap()}),
        );
        store.commit(&ntx, Some("nauvis")).unwrap();

        let bridge = Arc::new(RouteMockBridge {
            calls: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
            vulcanus_poles: Mutex::new(vulc_poles),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "vulcanus".into(),
            ..Default::default()
        }));
        let bridge_dyn: Arc<dyn Bridge> = bridge.clone();
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge_dyn,
            Some(data.clone()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store.clone()),
            Some("bus-vulcanus-metallurgy".into()),
            None,
        );
        let route_items = BTreeMap::from([("metallurgic-science-pack".to_string(), 500)]);

        // Pass 1: builds Vulcanus export_depot, links to silo + robonet feeder, upgrades Nauvis landing pad,
        // and sends src_silos + auto_min_delivery + replace_routes to platform_requests.
        let (src_silos, src_sum, src_warns) =
            ensure_route_source_export(&ctx, "vulcanus", &route_items, BuildMode::Instant).unwrap();
        assert!(src_warns.is_empty(), "unexpected source warnings: {src_warns:?}");
        assert_eq!(src_silos.len(), 1);
        assert_eq!(src_sum["added_items"], json!(["metallurgic-science-pack"]));
        assert_eq!(src_sum["linked_robonet"], json!(1), "must link export_depot to standalone robonet feeder");

        let (dst_sum, dst_warns) =
            ensure_route_landing_unloaders(&ctx, "nauvis", &route_items, BuildMode::Instant).unwrap();
        assert!(dst_warns.is_empty(), "unexpected landing warnings: {dst_warns:?}");
        assert_eq!(dst_sum["added"], json!(["metallurgic-science-pack"]));

        let logistics = InterplanetaryLogistics::new(ctx.clone());
        let res = logistics
            .setup_interplanetary_route(
                "Vulcanus freighter",
                "vulcanus",
                "nauvis",
                &json!({"metallurgic-science-pack": 500}),
                Some("inner_freighter"),
                1800,
                false,
                &[],
                &src_silos,
            )
            .unwrap();
        assert_eq!(res["ok"], true);
        let req_call = bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .find(|(c, _)| c == "platform_requests")
            .unwrap()
            .1
            .clone();
        assert_eq!(req_call["auto_min_delivery"], true);
        assert_eq!(req_call["replace_routes"], true);
        assert_eq!(req_call["silos"], json!(src_silos));

        // Verify updated Nauvis bus has metallurgic-science-pack lane from p10:s63-landing.
        let nauv_after: BusState = store
            .with_snapshot(Some("nauvis"), |snap| {
                serde_json::from_value(snap.district_data["bus-nauvis-orbit"]["bus_state"].clone()).unwrap()
            })
            .unwrap();
        assert!(nauv_after.lanes.iter().any(|l| l.item == "metallurgic-science-pack"));

        // Pass 2: 100% idempotent (0 new build calls!).
        let builds_before = bridge.calls.lock().unwrap().iter().filter(|(c, _)| c == "build").count();
        let (src_silos2, src_sum2, src_warns2) =
            ensure_route_source_export(&ctx, "vulcanus", &route_items, BuildMode::Instant).unwrap();
        let (dst_sum2, dst_warns2) =
            ensure_route_landing_unloaders(&ctx, "nauvis", &route_items, BuildMode::Instant).unwrap();
        let builds_after = bridge.calls.lock().unwrap().iter().filter(|(c, _)| c == "build").count();
        assert_eq!(src_silos2.len(), 1);
        assert!(src_warns2.is_empty());
        assert!(dst_warns2.is_empty());
        assert_eq!(src_sum2["added_items"], json!([]));
        assert_eq!(src_sum2["linked_silos"], json!(0));
        assert_eq!(src_sum2["linked_robonet"], json!(0));
        assert_eq!(dst_sum2["skipped"], json!("already_exported"));
        assert_eq!(builds_before, builds_after, "second setup_route must place 0 new entities");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keep_in_landing_pad_preserves_nauvis_belt_slots_for_science_and_carbon_fiber() {
        use super::keep_in_landing_pad;
        for kept in [
            "construction-robot",
            "logistic-robot",
            "tungsten-plate",
            "tungsten-carbide",
            "cryogenic-plant",
            "fusion-reactor",
            "fusion-generator",
            "fusion-power-cell",
            "fluoroketone-cold-barrel",
            "railgun-turret",
        ] {
            assert!(keep_in_landing_pad(kept), "{kept} must remain in cargo-landing-pad passive provider");
        }
        let belt_unloaded = [
            "metallurgic-science-pack",
            "electromagnetic-science-pack",
            "agricultural-science-pack",
            "cryogenic-science-pack",
            "holmium-plate",
            "carbon-fiber",
        ];
        assert!(belt_unloaded.len() <= 6, "Nauvis p10:s63-landing has 6 north belt slots");
        for item in belt_unloaded {
            assert!(!keep_in_landing_pad(item), "{item} must unload onto Nauvis bus belt");
        }
    }

    #[test]
    fn launch_platform_auto_tops_up_repeat_ship_quotas_idempotently() {
        use super::ensure_launch_platform_quotas;
        use crate::core::{Bridge, Settings};
        use crate::geometry::bus_layout::{BusManager, FeedRec, Lane, ModuleRec, TapRec};
        use crate::geometry::templates::platform::{platform_layout, FOUNDATION};
        use crate::logistics::interplanetary::InterplanetaryLogistics;
        use crate::logistics::LogisticsContext;
        use crate::perception::PerceptionEngine;
        use crate::rules::{gamedata::bundled_space_age, tech::TechState};
        use crate::world::{WorldStore, WorldTransaction};
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex, RwLock};

        struct QuotaMockBridge {
            // (item) -> (grant, passed)
            state: Mutex<HashMap<String, (i64, i64)>>,
            cas_calls: Mutex<usize>,
            fail_on_item: Mutex<Option<String>>,
            // Mock owned platform table mirroring P.create_owned in platform.lua
            platforms: Mutex<HashMap<String, (u64, String, String)>>,
        }
        impl Bridge for QuotaMockBridge {
            fn call(&self, command: &str, args: crate::core::Json) -> crate::core::Result<crate::core::Json> {
                match command {
                    "platform_create_owned" => {
                        let name = args["name"].as_str().unwrap().to_string();
                        let layout = args["layout"].as_str().unwrap().to_string();
                        let planet = args["planet"].as_str().unwrap().to_string();
                        let mut plats = self.platforms.lock().unwrap();
                        if let Some((idx, p_planet, p_layout)) = plats.get(&name) {
                            assert_eq!(p_planet, &planet);
                            assert_eq!(p_layout, &layout);
                            return Ok(json!({
                                "index": *idx,
                                "name": name,
                                "state": "waiting_for_starter_pack",
                                "created": false,
                                "silos": []
                            }));
                        }
                        let idx = plats.len() as u64 + 1;
                        plats.insert(name.clone(), (idx, planet, layout));
                        Ok(json!({
                            "index": idx,
                            "name": name,
                            "state": "waiting_for_starter_pack",
                            "created": true,
                            "silos": []
                        }))
                    }
                    "platform_ghosts_owned" => Ok(json!({"ready": false, "state": "waiting_for_starter_pack"})),
                    "platform_status_owned" => Ok(json!({
                        "exists": true,
                        "hub": false,
                        "ai_owned": true,
                        "index": args["index"],
                        "state": "waiting_for_starter_pack",
                        "location": "nauvis"
                    })),
                    "platform_network" => Ok(json!([{"items": {}}])),
                    "landing_pads" => Ok(json!({"pads": []})),
                    "quota_status" => {
                        let st = self.state.lock().unwrap();
                        let list: Vec<_> = args["list"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(|row| {
                                let item = row["i"].as_str().unwrap_or("");
                                if let Some(&(g, p)) = st.get(item) {
                                    json!({"ok": true, "g": g, "passed": p})
                                } else {
                                    json!({"ok": false})
                                }
                            })
                            .collect();
                        Ok(json!({"list": list}))
                    }
                    "quota_cas" => {
                        *self.cas_calls.lock().unwrap() += 1;
                        let item = args["i"].as_str().unwrap().to_string();
                        if self.fail_on_item.lock().unwrap().as_deref() == Some(item.as_str()) {
                            return Err(crate::core::Error::Command("simulated transient rcon error".into()));
                        }
                        let expected = args["expected"].as_i64().unwrap();
                        let target = args["target"].as_i64().unwrap();
                        let mut st = self.state.lock().unwrap();
                        let entry = st.get_mut(&item).expect("mock item");
                        if entry.0 == target {
                            return Ok(json!({"ok": true, "g": target, "passed": entry.1}));
                        }
                        if entry.0 != expected {
                            return Ok(json!({"ok": false, "reason": "grant_changed", "g": entry.0, "passed": entry.1}));
                        }
                        entry.0 = target;
                        Ok(json!({"ok": true, "g": target, "passed": entry.1}))
                    }
                    other => panic!("unexpected RCON call: {other}"),
                }
            }
        }

        let data = bundled_space_age();
        let lay = platform_layout("inner_freighter", &data).unwrap();
        let mut bill = lay.bill();
        bill.insert(STARTER_PACK.into(), 1);
        let mag_n = bill["firearm-magazine"];
        let rep_n = bill["repair-pack"];
        let fnd_n = bill[FOUNDATION];
        assert!(mag_n >= 1200 && rep_n >= 100 && fnd_n > 0);

        let dir = std::env::temp_dir().join(format!(
            "fai-launch-quota-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");

        // Build a bus with an older science depot (p10) and newer inner_freighter depot (p14)
        // fed by quota producers for starter-pack, foundation, firearm-magazine, and repair-pack.
        let mut bus = BusManager::create(
            0, 0, &[], "transport-belt", 6, 4, "small-electric-pole",
            &indexmap::IndexMap::new(), data.clone(), true,
        )
        .unwrap();
        let mk_mod = |id: &str, kind: &str, x: i64, info: crate::core::Map| ModuleRec {
            id: id.into(), name: id.into(), kind: kind.into(),
            x, y: 0, width: 8, height: 8, entities: vec![], ports: vec![],
            external: vec![], warnings: vec![], info,
        };
        bus.state.modules.push(mk_mod("p10:s62-depot", "depot", 10, crate::core::Map::new()));
        let mut game_quotas = HashMap::new();
        for (i, (item, grant)) in [
            (STARTER_PACK, 1i64),
            (FOUNDATION, fnd_n),
            ("firearm-magazine", mag_n),
            ("repair-pack", rep_n),
        ]
        .into_iter()
        .enumerate()
        {
            let li = i as i64;
            let pid = format!("p14:s{i}-prod");
            let mut info = crate::core::Map::new();
            info.insert("quota".into(), json!({"item": item, "grant": grant, "const": [20 + li, 2]}));
            bus.state.modules.push(mk_mod(&pid, "production", 20 + li * 10, info));
            bus.state.lanes.push(Lane {
                index: li, item: item.into(), fc: 20 + li * 10, from_west: false,
                supply: 1.0, demand: 1.0, key: Some(format!("p14:{item}")), to_end: false, quota: true,
            });
            bus.state.feeds.push(FeedRec { lane: li, c: 20 + li * 10, module: pid, port: "out".into(), rate: 1.0 });
            bus.state.taps.push(TapRec {
                lane: li, x: 80 + li * 2, module: "p14:s99-depot".into(),
                port: item.into(), rate: 1.0, share_output: false,
            });
            // Fresh post-plan_platform state: 0 passed yet.
            game_quotas.insert(item.to_string(), (grant, 0i64));
        }
        bus.state.modules.push(mk_mod("p14:s99-depot", "depot", 80, crate::core::Map::new()));
        let depot_id = "p14:s99-depot";

        let mut tx = WorldTransaction::new("seed");
        tx.district_data_updates.insert(
            "bus-nauvis-orbit".into(),
            json!({"bus_state": serde_json::to_value(&bus.state).unwrap()}),
        );
        store.commit(&tx, Some("nauvis")).unwrap();

        let bridge = Arc::new(QuotaMockBridge {
            state: Mutex::new(game_quotas),
            cas_calls: Mutex::new(0),
            fail_on_item: Mutex::new(None),
            platforms: Mutex::new(HashMap::new()),
        });
        let settings = Arc::new(RwLock::new(Settings { surface: "nauvis".into(), ..Default::default() }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(), bridge.clone(), Some(data.clone()), Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store.clone()), Some("bus-nauvis-orbit".into()), None);
        let launch_waiting = json!({
            "platform": {"state": "waiting_for_starter_pack"},
            "status": {"network": [{"items": {}}]},
        });

        // 1) Ship 1 (Vulcanus freighter): claims initial plan_platform grant -> 0 quota_cas calls!
        let r1 = ensure_launch_platform_quotas(&ctx, depot_id, "Vulcanus freighter", "inner_freighter", &launch_waiting)
            .unwrap()
            .unwrap();
        assert_eq!(r1["top_up"], false);
        assert_eq!(r1["updated"], 0);
        assert_eq!(*bridge.cas_calls.lock().unwrap(), 0);

        // 2) Retry Ship 1: already_funded -> 0 quota_cas calls!
        let r1_retry = ensure_launch_platform_quotas(&ctx, depot_id, "Vulcanus freighter", "inner_freighter", &launch_waiting)
            .unwrap()
            .unwrap();
        assert_eq!(r1_retry["already_funded"], true);
        assert_eq!(*bridge.cas_calls.lock().unwrap(), 0);

        // 3) Ship 2 (Fulgora freighter): simulate mid-CAS transient error on repair-pack, then retry!
        *bridge.fail_on_item.lock().unwrap() = Some("repair-pack".into());
        assert!(ensure_launch_platform_quotas(&ctx, depot_id, "Fulgora freighter", "inner_freighter", &launch_waiting).is_err());
        // Retry after clearing error: already-updated combinators hit CAS idempotency (g == target), no double grant!
        *bridge.fail_on_item.lock().unwrap() = None;
        let r2 = ensure_launch_platform_quotas(&ctx, depot_id, "Fulgora freighter", "inner_freighter", &launch_waiting)
            .unwrap()
            .unwrap();
        assert_eq!(r2["top_up"], true);
        assert_eq!(r2["updated"], 4);
        {
            let st = bridge.state.lock().unwrap();
            assert_eq!(st[STARTER_PACK].0, 2);
            assert_eq!(st[FOUNDATION].0, fnd_n * 2);
            assert_eq!(st["firearm-magazine"].0, mag_n * 2);
            assert_eq!(st["repair-pack"].0, rep_n * 2);
        }

        // 4) Retry Ship 2 after commit: already_funded -> 0 additional CAS calls!
        let cas_before = *bridge.cas_calls.lock().unwrap();
        let r2_retry = ensure_launch_platform_quotas(&ctx, depot_id, "Fulgora freighter", "inner_freighter", &launch_waiting)
            .unwrap()
            .unwrap();
        assert_eq!(r2_retry["already_funded"], true);
        assert_eq!(*bridge.cas_calls.lock().unwrap(), cas_before);

        // 5) Ship 3 (Gleba freighter): tops up to 3x!
        let r3 = ensure_launch_platform_quotas(&ctx, depot_id, "Gleba freighter", "inner_freighter", &launch_waiting)
            .unwrap()
            .unwrap();
        assert_eq!(r3["top_up"], true);
        assert_eq!(r3["updated"], 4);
        {
            let st = bridge.state.lock().unwrap();
            assert_eq!(st[STARTER_PACK].0, 3);
            assert_eq!(st["firearm-magazine"].0, mag_n * 3);
            assert_eq!(st["repair-pack"].0, rep_n * 3);
        }

        // 6) Legacy pre-v86.2 upgrade case: clear funded_platforms while starter+foundation are spent
        //    (passed == g, network stock == 0) -> Ship 4 still detects spent initial grant and tops up!
        let mut st_bus = ctx.bus_state(None).unwrap();
        st_bus.module_mut(depot_id).unwrap().info.shift_remove("funded_platforms");
        let mut ltx = WorldTransaction::new("legacy-sim");
        ltx.district_data_updates.insert(
            "bus-nauvis-orbit".into(),
            json!({"bus_state": serde_json::to_value(&st_bus).unwrap()}),
        );
        store.commit(&ltx, Some("nauvis")).unwrap();
        {
            let mut st = bridge.state.lock().unwrap();
            for v in st.values_mut() {
                v.1 = v.0; // passed == grant (all prior ships consumed)
            }
        }
        let r4 = ensure_launch_platform_quotas(&ctx, depot_id, "Legacy ship 4", "inner_freighter", &launch_waiting)
            .unwrap()
            .unwrap();
        assert_eq!(r4["top_up"], true, "spent pre-v86.2 depot grant must top up cleanly");
        assert_eq!(bridge.state.lock().unwrap()[STARTER_PACK].0, 4);

        // 7) grant_changed fail-closed + same-name retry of launch_platform_stage:
        //    First attempt creates the platform once (`created: true`) and fails on `grant_changed`
        //    without recording `funded_platforms`; retrying with the SAME name reuses the existing
        //    platform (`created: false`, total platforms == 1) and completes the top-up cleanly!
        let logistics = InterplanetaryLogistics::new(ctx.clone());
        let saved_mag = bridge.state.lock().unwrap()["firearm-magazine"].0;
        bridge.state.lock().unwrap().get_mut("firearm-magazine").unwrap().0 = saved_mag + 77;
        let launch_a = logistics
            .launch_platform_stage(
                "Retry ship 5",
                "inner_freighter",
                Some("nauvis"),
                &[vec![0.0, 0.0]],
                &[],
                json!({"ok": true}),
                &[vec![10.0, 0.0]],
            )
            .unwrap();
        assert_eq!(launch_a["platform"]["created"], true);
        assert_eq!(bridge.platforms.lock().unwrap().len(), 1);
        let err = ensure_launch_platform_quotas(&ctx, depot_id, "Retry ship 5", "inner_freighter", &launch_a)
            .unwrap_err()
            .to_string();
        assert!(err.contains("定额已变动"), "expected grant_changed fail-closed error, got: {err}");
        assert!(
            !ctx.bus_state(None)
                .unwrap()
                .module(depot_id)
                .unwrap()
                .info["funded_platforms"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "Retry ship 5"),
            "failed grant_changed must not mark platform as funded"
        );
        // Reconcile drifted game grant and retry full launch_platform flow with the SAME platform name:
        bridge.state.lock().unwrap().get_mut("firearm-magazine").unwrap().0 = saved_mag;
        let launch_b = logistics
            .launch_platform_stage(
                "Retry ship 5",
                "inner_freighter",
                Some("nauvis"),
                &[vec![0.0, 0.0]],
                &[],
                json!({"ok": true}),
                &[vec![10.0, 0.0]],
            )
            .unwrap();
        assert_eq!(launch_b["platform"]["created"], false, "same-name retry must reuse existing platform");
        assert_eq!(launch_b["platform"]["index"], launch_a["platform"]["index"]);
        assert_eq!(bridge.platforms.lock().unwrap().len(), 1, "retry must NEVER create a second ship");
        let r5 = ensure_launch_platform_quotas(&ctx, depot_id, "Retry ship 5", "inner_freighter", &launch_b)
            .unwrap()
            .unwrap();
        assert_eq!(r5["top_up"], true);
        assert_eq!(r5["updated"], 4);
        assert_eq!(bridge.state.lock().unwrap()[STARTER_PACK].0, 5);
        assert_eq!(bridge.state.lock().unwrap()["firearm-magazine"].0, mag_n * 5);

        // 8) Legacy depot with over-delivered starter+foundation still in chests, while >=2 core
        //    component quotas hit cap and have 0 stock -> still triggers top-up cleanly.
        use super::{initial_depot_grant_spent, QuotaTopUp};
        let targets = vec![
            QuotaTopUp { module_id: "m1".into(), item: STARTER_PACK.into(), const_pos: json!([0, 0]), expected: 1, delta: 1, target: 2 },
            QuotaTopUp { module_id: "m2".into(), item: FOUNDATION.into(), const_pos: json!([1, 0]), expected: fnd_n, delta: fnd_n, target: fnd_n * 2 },
            QuotaTopUp { module_id: "m3".into(), item: "gun-turret".into(), const_pos: json!([2, 0]), expected: 6, delta: 6, target: 12 },
            QuotaTopUp { module_id: "m4".into(), item: "thruster".into(), const_pos: json!([3, 0]), expected: 2, delta: 2, target: 4 },
        ];
        let live = vec![
            json!({"ok": true, "g": 1, "passed": 2}),
            json!({"ok": true, "g": fnd_n, "passed": fnd_n}),
            json!({"ok": true, "g": 6, "passed": 6}),
            json!({"ok": true, "g": 2, "passed": 2}),
        ];
        let net_overdelivered = HashMap::from([
            (STARTER_PACK.to_string(), 1i64),
            (FOUNDATION.to_string(), fnd_n),
        ]);
        assert!(
            initial_depot_grant_spent(&targets, &live, &net_overdelivered),
            "spent component quotas with 0 stock must trigger top-up even if starter/foundation over-delivered"
        );
        let net_fresh = HashMap::from([
            (STARTER_PACK.to_string(), 1i64),
            (FOUNDATION.to_string(), fnd_n),
            ("gun-turret".to_string(), 6i64),
            ("thruster".to_string(), 2i64),
        ]);
        assert!(
            !initial_depot_grant_spent(&targets, &live, &net_fresh),
            "fresh unspent depot holding its initial stock must not double-grant"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hull_repair_quotas_idempotent_and_prepare_departure_tail_sync() {
        use super::{ensure_hull_repair_quotas, sync_prepare_departure_hull_repair};
        use crate::core::{Bridge, Settings};
        use crate::geometry::bus_layout::{BusManager, FeedRec, Lane, ModuleRec, TapRec};
        use crate::logistics::LogisticsContext;
        use crate::perception::PerceptionEngine;
        use crate::rules::{gamedata::bundled_space_age, tech::TechState};
        use crate::world::{WorldStore, WorldTransaction};
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex, RwLock};

        struct HullRepairBridge {
            // item -> (grant, passed)
            quotas: Mutex<HashMap<String, (i64, i64)>>,
            net_items: Mutex<HashMap<String, i64>>,
            status_reply: Mutex<crate::core::Json>,
            cas_calls: Mutex<Vec<(String, i64, i64, String)>>,
            tail_calls: Mutex<Vec<crate::core::Json>>,
        }
        impl Bridge for HullRepairBridge {
            fn call(&self, command: &str, args: crate::core::Json) -> crate::core::Result<crate::core::Json> {
                match command {
                    "quota_status" => {
                        let st = self.quotas.lock().unwrap();
                        let list: Vec<_> = args["list"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(|row| {
                                let item = row["i"].as_str().unwrap_or("");
                                if let Some(&(g, p)) = st.get(item) {
                                    json!({"ok": true, "g": g, "passed": p})
                                } else {
                                    json!({"ok": false})
                                }
                            })
                            .collect();
                        Ok(json!({"list": list}))
                    }
                    "quota_cas" => {
                        let item = args["i"].as_str().unwrap().to_string();
                        let expected = args["expected"].as_i64().unwrap();
                        let target = args["target"].as_i64().unwrap();
                        let surf = args["surface"].as_str().unwrap_or("").to_string();
                        self.cas_calls
                            .lock()
                            .unwrap()
                            .push((item.clone(), expected, target, surf));
                        let mut st = self.quotas.lock().unwrap();
                        let entry = st.get_mut(&item).expect("mock quota item");
                        if entry.0 == target {
                            return Ok(json!({"ok": true, "g": target, "passed": entry.1}));
                        }
                        if entry.0 != expected {
                            return Ok(json!({"ok": false, "reason": "grant_changed", "g": entry.0, "passed": entry.1}));
                        }
                        entry.0 = target;
                        Ok(json!({"ok": true, "g": target, "passed": entry.1}))
                    }
                    "platform_network" => {
                        let items = self.net_items.lock().unwrap().clone();
                        Ok(json!([{"items": items}]))
                    }
                    "platform_status" => Ok(self.status_reply.lock().unwrap().clone()),
                    "platform_tail_sync" => {
                        self.tail_calls.lock().unwrap().push(args.clone());
                        Ok(json!({
                            "ok": true,
                            "applied": true,
                            "action": args["expected_action"],
                            "group": args["group"],
                            "planet": args["expected_planet"],
                        }))
                    }
                    other => panic!("unexpected bridge call: {other}"),
                }
            }
        }

        let data = bundled_space_age();
        let dir = std::env::temp_dir().join(format!(
            "fai-hull-repair-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");

        let mut bus = BusManager::create(
            0, 0, &[], "transport-belt", 6, 4, "small-electric-pole",
            &indexmap::IndexMap::new(), data.clone(), true,
        )
        .unwrap();
        let mk_mod = |id: &str, kind: &str, x: i64, info: crate::core::Map| ModuleRec {
            id: id.into(), name: id.into(), kind: kind.into(),
            x, y: 0, width: 8, height: 8, entities: vec![], ports: vec![],
            external: vec![], warnings: vec![], info,
        };
        let mut quotas = HashMap::new();
        for (i, (item, grant)) in [
            ("gun-turret", 6i64),
            ("stone-wall", 23i64),
            ("chemical-plant", 3i64),
        ]
        .into_iter()
        .enumerate()
        {
            let lane_idx = i as i64;
            let mod_id = format!("p18:s{}-{item}", 22 + i);
            let fc = 100 + i as i64 * 12;
            bus.state.lanes.push(Lane {
                index: lane_idx, item: item.into(), fc, from_west: false,
                supply: 0.1, demand: 0.1, key: Some(format!("p18:{item}")), to_end: false, quota: true,
            });
            let mut info = crate::core::Map::new();
            info.insert("product".into(), json!(item));
            info.insert("quota".into(), json!({"item": item, "grant": grant, "const": [100 + i as i64, 5]}));
            bus.state.modules.push(mk_mod(&mod_id, "production", fc, info));
            bus.state.feeds.push(FeedRec { lane: lane_idx, c: fc, module: mod_id, port: "out".into(), rate: 0.1 });
            bus.state.taps.push(TapRec {
                lane: lane_idx, x: 300, module: "p18:s80-depot".into(),
                port: item.into(), rate: 0.1, share_output: false,
            });
            quotas.insert(item.to_string(), (grant, grant));
        }
        let mut dep_info = crate::core::Map::new();
        dep_info.insert("funded_platforms".into(), json!(["Vulcanus freighter"]));
        let mut dep_mod = mk_mod("p18:s80-depot", "depot", 300, dep_info);
        dep_mod.entities.push(
            crate::geometry::templates::base::Entity::new("roboport", 300, 0, 4, 4, 0)
                .role("depot"),
        );
        bus.state.modules.push(dep_mod);

        let mut tx = WorldTransaction::new("seed-hull-repair-depot");
        tx.district_data_updates.insert(
            "bus-nauvis-orbit".into(),
            json!({"bus_state": serde_json::to_value(&bus.state).unwrap()}),
        );
        store.commit(&tx, Some("nauvis")).unwrap();

        let bridge = Arc::new(HullRepairBridge {
            quotas: Mutex::new(quotas),
            net_items: Mutex::new(HashMap::new()),
            status_reply: Mutex::new(json!({})),
            cas_calls: Mutex::new(Vec::new()),
            tail_calls: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(data.clone()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings.clone(),
            perception.clone(),
            Some(store.clone()),
            Some("bus-nauvis-orbit".into()),
            None,
        );

        let damaged_status = json!({
            "exists": true,
            "hub": true,
            "ai_owned": true,
            "index": 2,
            "location": "nauvis",
            "stores_planet": "nauvis",
            "connection": null,
            "request_missing": true,
            "entity_ghosts": 4,
            "tile_ghosts": 0,
            "ghost_items": {"gun-turret": 4},
            "ghost_weights": {"gun-turret": 50000},
            "hub_items": {},
            "network": [{"items": {}}],
            "silos": []
        });

        // 1) First poll: gun-turret g=6, passed=6, missing=4 -> tops up 6 -> 10.
        let r1 = ensure_hull_repair_quotas(&ctx, "p18:s80-depot", "Vulcanus freighter", &damaged_status)
            .unwrap()
            .expect("first repair top-up");
        assert_eq!(r1["updated"], 1);
        assert_eq!(bridge.quotas.lock().unwrap()["gun-turret"], (10, 6));
        assert_eq!(bridge.cas_calls.lock().unwrap().len(), 1);
        assert_eq!(bridge.cas_calls.lock().unwrap()[0], ("gun-turret".into(), 6, 10, "nauvis".into()));

        // 2) Second poll while crafting (passed=6, g=10): zero duplicate top-up.
        let r2 = ensure_hull_repair_quotas(&ctx, "p18:s80-depot", "Vulcanus freighter", &damaged_status)
            .unwrap()
            .expect("second repair poll");
        assert_eq!(r2["updated"], 0);
        assert_eq!(bridge.cas_calls.lock().unwrap().len(), 1);

        // 3) Third poll while crafted turrets are riding belt to depot (passed=10, g=10, net=0): zero runaway.
        bridge.quotas.lock().unwrap().insert("gun-turret".into(), (10, 10));
        let r3 = ensure_hull_repair_quotas(&ctx, "p18:s80-depot", "Vulcanus freighter", &damaged_status)
            .unwrap()
            .expect("belt-in-transit poll");
        assert_eq!(r3["updated"], 0);
        assert_eq!(bridge.cas_calls.lock().unwrap().len(), 1);

        // 4) In-stock / in-hub coverage on a separate damaged item (chemical-plant): zero top-up.
        let stocked_status = json!({
            "exists": true,
            "hub": true,
            "ai_owned": true,
            "index": 2,
            "location": "nauvis",
            "stores_planet": "nauvis",
            "connection": null,
            "request_missing": true,
            "entity_ghosts": 3,
            "tile_ghosts": 0,
            "ghost_items": {"chemical-plant": 3},
            "hub_items": {"chemical-plant": 1},
            "network": [{"items": {"chemical-plant": 2}}],
            "silos": []
        });
        let r4 = ensure_hull_repair_quotas(&ctx, "p18:s80-depot", "Vulcanus freighter", &stocked_status)
            .unwrap()
            .expect("stocked item poll");
        assert_eq!(r4["updated"], 0);
        assert_eq!(bridge.quotas.lock().unwrap()["chemical-plant"], (3, 3));
        assert_eq!(bridge.cas_calls.lock().unwrap().len(), 1);

        // 5) Repaired (ghost=0): zero top-up and clears repair_grants episode cleanly.
        let repaired_status = json!({
            "exists": true,
            "hub": true,
            "ai_owned": true,
            "index": 2,
            "location": "nauvis",
            "stores_planet": "nauvis",
            "connection": null,
            "request_missing": true,
            "entity_ghosts": 0,
            "tile_ghosts": 0,
            "hub_items": {},
            "network": [{"items": {}}],
            "silos": []
        });
        let r5 = ensure_hull_repair_quotas(&ctx, "p18:s80-depot", "Vulcanus freighter", &repaired_status)
            .unwrap();
        assert!(r5.is_none());
        assert_eq!(bridge.cas_calls.lock().unwrap().len(), 1);

        // 6) Cross-surface prepare_departure (ctx on vulcanus, ship docked at nauvis with <1.0t
        //    damaged walls & turrets, NO layout_hint): locates p18:s80-depot on nauvis, tops up
        //    quotas (stone-wall 23->33, gun-turret 10->12), and triggers platform_tail_sync!
        {
            let mut s = settings.write().unwrap();
            s.surface = "vulcanus".into();
        }
        let ctx_vulc = LogisticsContext::new(
            settings.clone(),
            perception,
            Some(store.clone()),
            Some("bus-vulcanus-metallurgy".into()),
            None,
        );
        *bridge.status_reply.lock().unwrap() = json!({
            "exists": true,
            "hub": true,
            "ai_owned": true,
            "index": 2,
            "location": "nauvis",
            "stores_planet": "nauvis",
            "connection": null,
            "request_missing": true,
            "entity_ghosts": 12,
            "tile_ghosts": 0,
            "ghost_items": {"gun-turret": 2, "stone-wall": 10},
            "ghost_weights": {"gun-turret": 50000, "stone-wall": 10000},
            "hub_items": {},
            "silos": []
        });
        let mut route_res = json!({
            "ok": true,
            "stage": "prepare_departure",
            "departure": {"ready": false, "reason": "awaiting_hull_repairs", "entity_ghosts": 12, "tile_ghosts": 0}
        });
        sync_prepare_departure_hull_repair(&ctx_vulc, "Vulcanus freighter", None, &mut route_res);
        assert_eq!(route_res["hull_repair_quotas"]["depot"], "p18:s80-depot");
        assert_eq!(route_res["hull_repair_quotas"]["surface"], "nauvis");
        assert_eq!(route_res["hull_repair_quotas"]["updated"], 2);
        assert_eq!(bridge.quotas.lock().unwrap()["gun-turret"], (12, 10));
        assert_eq!(bridge.quotas.lock().unwrap()["stone-wall"], (33, 23));
        assert_eq!(route_res["construction_tail_sync"]["applied"], true);
        let tcalls = bridge.tail_calls.lock().unwrap();
        assert_eq!(tcalls.len(), 1);
        assert_eq!(tcalls[0]["expected_action"], "set");
        assert_eq!(tcalls[0]["expected_planet"], "nauvis");
        assert_eq!(tcalls[0]["surface"], "nauvis");

        // 7) Overshoot regression (live_passed > live_g, e.g. fast-inserter hand size 3:
        //    g=12, passed=14, ghost=4 -> must target 14+4=18 so combinator actually releases 4,
        //    NOT 12+4=16 which would stall at 2 remaining ghosts). Also verify partial repair
        //    (ghost 4 -> 2) deducts repaired_since without double-granting or deadlocking.
        {
            let mut s = settings.write().unwrap();
            s.surface = "nauvis".into();
        }
        assert!(ensure_hull_repair_quotas(&ctx, "p18:s80-depot", "Vulcanus freighter", &repaired_status)
            .unwrap()
            .is_none());
        bridge.quotas.lock().unwrap().insert("gun-turret".into(), (12, 14));
        let r7 = ensure_hull_repair_quotas(&ctx, "p18:s80-depot", "Vulcanus freighter", &damaged_status)
            .unwrap()
            .expect("overshoot repair top-up");
        assert_eq!(r7["updated"], 1);
        assert_eq!(bridge.quotas.lock().unwrap()["gun-turret"], (18, 14));
        // Partial repair: 2 of 4 landed and built (ghost 4 -> 2), remaining 2 riding belt (passed=18).
        bridge.quotas.lock().unwrap().insert("gun-turret".into(), (18, 18));
        let partial_damaged = json!({
            "exists": true,
            "hub": true,
            "ai_owned": true,
            "index": 2,
            "location": "nauvis",
            "stores_planet": "nauvis",
            "connection": null,
            "request_missing": true,
            "entity_ghosts": 2,
            "tile_ghosts": 0,
            "ghost_items": {"gun-turret": 2},
            "hub_items": {},
            "network": [{"items": {}}],
            "silos": []
        });
        let r7_mid = ensure_hull_repair_quotas(&ctx, "p18:s80-depot", "Vulcanus freighter", &partial_damaged)
            .unwrap()
            .expect("partial repair poll");
        assert_eq!(r7_mid["updated"], 0);
        // Concurrent second ship tops up live_g 18 -> 24, and our ship takes +3 new ghosts (2 -> 5):
        // 2 turrets from our original 4 were already repaired in r7_mid (leaving 2 in flight), so
        // must release +3 for our ship (24 -> 27), never treating the other ship's +6 as ours.
        bridge.quotas.lock().unwrap().insert("gun-turret".into(), (24, 18));
        let more_damaged = json!({
            "exists": true,
            "hub": true,
            "ai_owned": true,
            "index": 2,
            "location": "nauvis",
            "stores_planet": "nauvis",
            "connection": null,
            "request_missing": true,
            "entity_ghosts": 5,
            "tile_ghosts": 0,
            "ghost_items": {"gun-turret": 5},
            "hub_items": {},
            "network": [{"items": {}}],
            "silos": []
        });
        let r7_more = ensure_hull_repair_quotas(&ctx, "p18:s80-depot", "Vulcanus freighter", &more_damaged)
            .unwrap()
            .expect("concurrent-ship isolated delta poll");
        assert_eq!(r7_more["updated"], 1);
        assert_eq!(bridge.quotas.lock().unwrap()["gun-turret"], (27, 18));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_route_source_export_reports_robonet_link_ok_false_when_isolated_silo_has_zero_robots() {
        use super::ensure_route_source_export;
        use crate::core::{Bridge, BuildMode, Error, Json, JsonExt, Result, Settings};
        use crate::geometry::bus_layout::BusManager;
        use crate::geometry::templates::production;
        use crate::logistics::{base::entlikes, LogisticsContext};
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{ledgers::entities_to_asset_records, WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex, RwLock};

        struct LavaBlockedBridge {
            jobs: Mutex<Vec<Json>>,
            vulcanus_poles: Mutex<Vec<[f64; 2]>>,
            block_corridor: bool,
        }
        impl Bridge for LavaBlockedBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 100})),
                    "export_prototypes" => Ok(json!({})),
                    "set_config" => Ok(json!({"ok": true})),
                    "get_config" => Ok(json!({
                        "human_margin": 2,
                        "build_mode": "instant",
                        "build_mode_from_game": true,
                        "free_materials": false,
                        "auto_craft": false
                    })),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "enemy_bases" => Ok(json!({"bases": [], "demolishers": []})),
                    "job_status" => {
                        let jobs = self.jobs.lock().unwrap();
                        if let Some(id) = args["id"].as_u64() {
                            Ok(jobs
                                .iter()
                                .find(|j| j["id"].as_u64() == Some(id))
                                .cloned()
                                .unwrap_or_else(|| json!({"id": id, "state": "gone"})))
                        } else {
                            Ok(json!(jobs.clone()))
                        }
                    }
                    "check_placement" => {
                        let n = args.list_of("entities").len();
                        Ok(json!({"preflight": {"conflict": 0, "exists": 0, "ok": n}, "conflicts": []}))
                    }
                    "build" => {
                        let mut jobs = self.jobs.lock().unwrap();
                        let jid = (jobs.len() + 1) as u64;
                        let n = args.list_of("entities").len();
                        let mut poles = self.vulcanus_poles.lock().unwrap();
                        for e in args.list_of("entities") {
                            if e["name"].as_str().is_some_and(|s| s.contains("pole")) {
                                if let (Some(x), Some(y)) = (e["x"].as_f64(), e["y"].as_f64()) {
                                    poles.push([x, y]);
                                }
                            }
                        }
                        jobs.push(json!({
                            "id": jid,
                            "label": args["label"],
                            "state": "done",
                            "placed": n,
                            "built": n,
                            "failed": 0
                        }));
                        Ok(json!({"ok": true, "accepted": true, "job": jid, "state": "done", "placed": n, "built": n}))
                    }
                    "pole_networks" => {
                        let poles = self.vulcanus_poles.lock().unwrap().clone();
                        Ok(json!({"networks": [{"id": 1, "gen_ready": 1, "poles": poles}]}))
                    }
                    "platform_network" => {
                        // Simulate isolated silo network (0 robots) vs external landing robonet (20 robots).
                        let mut out = Vec::new();
                        for pos in args.list_of("roboports") {
                            let (Some(x), Some(y)) = (pos[0].as_f64(), pos[1].as_f64()) else {
                                continue;
                            };
                            let robots = if y < -80.0 { 20 } else { 0 };
                            out.push(json!({"x": x, "y": y, "robots": robots, "idle": robots, "items": {}, "cells": 1}));
                        }
                        Ok(json!(out))
                    }
                    "scan_area" => {
                        let a = args["area"].as_array().unwrap();
                        let x0 = a[0][0].as_i64().unwrap();
                        let y0 = a[0][1].as_i64().unwrap();
                        let x1 = a[1][0].as_i64().unwrap();
                        let y1 = a[1][1].as_i64().unwrap();
                        let mut rows = Vec::with_capacity((y1 - y0).max(1) as usize);
                        for y in y0..y1 {
                            let mut row = String::with_capacity((x1 - x0).max(1) as usize);
                            for x in x0..x1 {
                                // Solid uncrossable lava band across y in [-75, -15) when block_corridor is true.
                                if self.block_corridor && (-75..-15).contains(&y) {
                                    row.push('~');
                                } else {
                                    let _ = x;
                                    row.push('.');
                                }
                            }
                            rows.push(row);
                        }
                        Ok(json!({"x0": x0, "y0": y0, "rows": rows}))
                    }
                    other => Err(Error::Command(format!("unexpected lava mock call: {other}"))),
                }
            }
        }

        let data = crate::rules::gamedata::bundled_space_age();
        let dir = std::env::temp_dir().join(format!(
            "fai-robonet-link-fail-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "vulcanus");

        let vulc_items = vec!["metallurgic-science-pack".to_string()];
        let vulc_supply = IndexMap::from([("metallurgic-science-pack".to_string(), 0.5)]);
        let mut vulc_bus = BusManager::create(
            0,
            0,
            &vulc_items,
            "transport-belt",
            6,
            4,
            "medium-electric-pole",
            &vulc_supply,
            data.clone(),
            true,
        )
        .unwrap();
        let silo_lay = production::layout(
            "silo",
            &json!({
                "items": ["low-density-structure", "processing-unit", "rocket-fuel"],
                "recipe": "rocket-part",
                "belt": "transport-belt",
                "inserter": "fast-inserter",
                "pole": "medium-electric-pole"
            }),
            &data,
        )
        .unwrap();
        vulc_bus
            .add_module(&silo_lay, Some("p1:silo"), "silo", Some(0))
            .unwrap();
        let vulc_poles: Vec<[f64; 2]> = vulc_bus
            .full_layout()
            .unwrap()
            .entities
            .iter()
            .filter(|e| data.poles.contains_key(&e.name))
            .map(|e| {
                let (cx, cy) = e.center();
                [cx, cy]
            })
            .collect();
        let mut vtx = WorldTransaction::new("seed-vulcanus-blocked");
        vtx.district_data_updates.insert(
            "bus-vulcanus-metallurgy".into(),
            json!({"bus_state": serde_json::to_value(&vulc_bus.state).unwrap()}),
        );
        // External robot-bearing roboport far across an impassable 60-tile lava sea.
        let robonet_ents = vec![Entity::new(ROBOPORT, 0, -110, 4, 4, 0)];
        vtx.upsert_assets = entities_to_asset_records(
            &entlikes(&robonet_ents),
            "ai",
            "bus-vulcanus-metallurgy",
            "robonet",
            "robonet",
            false,
        );
        store.commit(&vtx, Some("vulcanus")).unwrap();

        let bridge = Arc::new(LavaBlockedBridge {
            jobs: Mutex::new(Vec::new()),
            vulcanus_poles: Mutex::new(vulc_poles),
            block_corridor: true,
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "vulcanus".into(),
            ..Default::default()
        }));
        let bridge_dyn: Arc<dyn Bridge> = bridge.clone();
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge_dyn,
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-vulcanus-metallurgy".into()),
            None,
        );
        let route_items = BTreeMap::from([("metallurgic-science-pack".to_string(), 500)]);
        let (_silos, summary, warnings) =
            ensure_route_source_export(&ctx, "vulcanus", &route_items, BuildMode::Instant).unwrap();
        assert_eq!(
            summary["robonet_link_ok"],
            json!(false),
            "impassable lava wall + 0-robot silo network must report robonet_link_ok=false"
        );
        assert!(
            warnings.iter().any(|w| w.contains("0 台物流机器人")),
            "expected explicit 0-robot warning, got {warnings:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_stranded_platform_retires_remote_wreck_and_launches_nauvis_replacement() {
        use super::replace_stranded_platform_if_needed;
        use crate::core::{Bridge, BuildMode, Error, Json, Result, Settings};
        use crate::geometry::bus_layout::{BusManager, FeedRec, Lane, ModuleRec, TapRec};
        use crate::geometry::templates::production;
        use crate::logistics::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex, RwLock};

        struct ReplacementBridge {
            phase: Mutex<u8>,
            status_polls: Mutex<u32>,
            calls: Mutex<Vec<String>>,
            quotas: Mutex<BTreeMap<String, (i64, i64)>>,
        }
        impl Bridge for ReplacementBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                self.calls.lock().unwrap().push(cmd.to_string());
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 100})),
                    "export_prototypes" => Ok(json!({})),
                    "platform_network" => Ok(json!([{"x": 0.0, "y": 0.0, "robots": 20, "idle": 20, "items": {}, "cells": 2}])),
                    "landing_pads" => Ok(json!({"pads": []})),
                    "platform_status" => {
                        let ph = *self.phase.lock().unwrap();
                        if ph == 0 {
                            Ok(json!({
                                "exists": true,
                                "index": 4,
                                "hub": true,
                                "ai_owned": true,
                                "location": "vulcanus",
                                "paused": false,
                                "entity_ghosts": 33,
                                "tile_ghosts": 127,
                                "collectors": 0,
                                "thrusters": 2,
                                "thruster_fuel": 0.02,
                                "thruster_oxidizer": 0.0,
                                "stranded_remote": true
                            }))
                        } else {
                            Ok(json!({"exists": false}))
                        }
                    }
                    "platform_retire_stranded" => {
                        assert_eq!(args["name"], "Vulcanus freighter");
                        assert_eq!(args["home"], "nauvis");
                        *self.phase.lock().unwrap() = 1;
                        Ok(json!({"ok": true, "retired": "Vulcanus freighter", "previous_index": 4}))
                    }
                    "platform_create_owned" => {
                        assert_eq!(args["planet"], "nauvis");
                        assert_eq!(args["layout"], "inner_freighter");
                        *self.phase.lock().unwrap() = 2;
                        Ok(json!({"index": 5, "name": "Vulcanus freighter", "state": "waiting_for_starter_pack", "created": true}))
                    }
                    "platform_ghosts_owned" => {
                        let ph = *self.phase.lock().unwrap();
                        if ph < 3 {
                            Ok(json!({"ready": false, "state": "waiting_for_starter_pack"}))
                        } else {
                            *self.phase.lock().unwrap() = 4;
                            Ok(json!({"ready": true, "tiles": 200, "entities": 60}))
                        }
                    }
                    "platform_status_owned" => {
                        let mut polls = self.status_polls.lock().unwrap();
                        *polls += 1;
                        let mut ph = self.phase.lock().unwrap();
                        if *ph == 2 && *polls >= 2 {
                            *ph = 3; // starter pack arrived, hub ready!
                        }
                        if *ph == 4 {
                            // First poll after ghosts drawn shows 0 ghosts + 2 thrusters (built!).
                            Ok(json!({
                                "exists": true,
                                "index": 5,
                                "hub": true,
                                "ai_owned": true,
                                "location": "nauvis",
                                "entity_ghosts": 0,
                                "tile_ghosts": 0,
                                "thrusters": 2,
                                "collectors": 3,
                                "stranded_remote": false
                            }))
                        } else if *ph == 3 {
                            Ok(json!({
                                "exists": true,
                                "index": 5,
                                "hub": true,
                                "ai_owned": true,
                                "location": "nauvis",
                                "entity_ghosts": 0,
                                "tile_ghosts": 0,
                                "thrusters": 0,
                                "stranded_remote": false
                            }))
                        } else {
                            Ok(json!({
                                "exists": true,
                                "index": 5,
                                "hub": false,
                                "ai_owned": true,
                                "location": "nauvis",
                                "stranded_remote": false
                            }))
                        }
                    }
                    "quota_cas" => {
                        let item = args["i"].as_str().unwrap().to_string();
                        let target = args["target"].as_i64().unwrap();
                        self.quotas.lock().unwrap().insert(item, (args["expected"].as_i64().unwrap(), target));
                        Ok(json!({"ok": true, "g": target, "passed": 0}))
                    }
                    "share_bus_splitters" => Ok(json!({"ok": true, "updated": 0})),
                    other => Err(Error::Command(format!("unexpected replacement mock call: {other}"))),
                }
            }
        }

        let data = crate::rules::gamedata::bundled_space_age();
        let dir = std::env::temp_dir().join(format!(
            "fai-replace-stranded-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");

        let items = vec!["iron-plate".to_string()];
        let supply = IndexMap::from([("iron-plate".to_string(), 1.0)]);
        let mut bus = BusManager::create(
            0,
            0,
            &items,
            "transport-belt",
            6,
            4,
            "medium-electric-pole",
            &supply,
            data.clone(),
            true,
        )
        .unwrap();
        let silo_lay = production::layout(
            "silo",
            &json!({
                "items": ["low-density-structure", "processing-unit", "rocket-fuel"],
                "recipe": "rocket-part",
                "belt": "transport-belt",
                "inserter": "fast-inserter",
                "pole": "medium-electric-pole"
            }),
            &data,
        )
        .unwrap();
        bus.add_module(&silo_lay, Some("p18:silo"), "silo", Some(0)).unwrap();
        let silo_ent = bus
            .state
            .module("p18:silo")
            .unwrap()
            .entities
            .iter()
            .find(|e| e.name == "rocket-silo")
            .unwrap()
            .clone();
        // Place depot intake roboport right beside the silo so depot_reaches_silo holds.
        let mut depot_info = crate::core::Map::new();
        depot_info.insert("funded_platforms".into(), json!(["Vulcanus freighter"]));
        bus.state.modules.push(ModuleRec {
            id: "p18:s80-depot".into(),
            kind: "depot".into(),
            name: "depot".into(),
            x: silo_ent.x,
            y: silo_ent.y - 6,
            width: 8,
            height: 8,
            entities: vec![Entity::new(ROBOPORT, silo_ent.x, silo_ent.y - 6, 4, 4, 0)],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: depot_info,
        });
        // Add a quota module feeding space-platform-starter-pack into p18:s80-depot.
        let mut qinfo = crate::core::Map::new();
        qinfo.insert(
            "quota".into(),
            json!({"item": STARTER_PACK, "grant": 1, "const": [20, 2]}),
        );
        bus.state.modules.push(ModuleRec {
            id: "p18:s1-starter".into(),
            kind: "production".into(),
            name: "production".into(),
            x: 20,
            y: 0,
            width: 8,
            height: 8,
            entities: vec![],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: qinfo,
        });
        bus.state.lanes.push(Lane {
            index: 1,
            item: STARTER_PACK.into(),
            fc: 20,
            from_west: false,
            supply: 1.0,
            demand: 1.0,
            key: Some(format!("p18:{STARTER_PACK}")),
            to_end: false,
            quota: true,
        });
        bus.state.feeds.push(FeedRec {
            lane: 1,
            c: 20,
            module: "p18:s1-starter".into(),
            port: "out".into(),
            rate: 1.0,
        });
        bus.state.taps.push(TapRec {
            lane: 1,
            x: 80,
            module: "p18:s80-depot".into(),
            port: STARTER_PACK.into(),
            rate: 1.0,
            share_output: false,
        });

        let mut tx = WorldTransaction::new("seed-nauvis-shipyard");
        tx.district_data_updates.insert(
            "bus-nauvis-orbit".into(),
            json!({"bus_state": serde_json::to_value(&bus.state).unwrap()}),
        );
        store.commit(&tx, Some("nauvis")).unwrap();

        let bridge = Arc::new(ReplacementBridge {
            phase: Mutex::new(0),
            status_polls: Mutex::new(0),
            calls: Mutex::new(Vec::new()),
            quotas: Mutex::new(BTreeMap::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "vulcanus".into(),
            ..Default::default()
        }));
        let bridge_dyn: Arc<dyn Bridge> = bridge.clone();
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge_dyn,
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-vulcanus-metallurgy".into()),
            None,
        );

        let rep = replace_stranded_platform_if_needed(
            &ctx,
            "Vulcanus freighter",
            "nauvis",
            Some("inner_freighter"),
            BuildMode::Instant,
            5,
            1,
        )
        .unwrap()
        .expect("must retire stranded remote wreck and launch Nauvis replacement");
        assert_eq!(rep["replaced"], true);
        assert_eq!(rep["previous_index"], 4);
        assert_eq!(rep["new_index"], 5);
        assert_eq!(rep["built_complete"], true);
        assert_eq!(rep["district"], "bus-nauvis-orbit");
        assert_eq!(
            bridge.quotas.lock().unwrap().get("space-platform-starter-pack"),
            Some(&(1, 2)),
            "replacement must top up depot quota even when original platform name was already funded"
        );
        let calls = bridge.calls.lock().unwrap().clone();
        assert!(calls.contains(&"platform_retire_stranded".to_string()));
        assert!(calls.contains(&"platform_create_owned".to_string()));
        assert!(calls.contains(&"platform_ghosts_owned".to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_stranded_platform_refuses_healthy_home_or_non_ai_ships() {
        use super::replace_stranded_platform_if_needed;
        use crate::core::{Bridge, BuildMode, Error, Json, Result, Settings};
        use crate::logistics::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use std::sync::{Arc, Mutex, RwLock};

        struct GuardBridge {
            reply: Json,
            retire_called: Mutex<bool>,
        }
        impl Bridge for GuardBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                match cmd {
                    "platform_status" => Ok(self.reply.clone()),
                    "platform_retire_stranded" => {
                        *self.retire_called.lock().unwrap() = true;
                        Err(Error::Command("must never be called".into()))
                    }
                    other => Err(Error::Command(format!("unexpected guard call: {other}"))),
                }
            }
        }

        let cases = [
            // 1. Healthy remote ship
            json!({"exists": true, "hub": true, "ai_owned": true, "location": "vulcanus", "collectors": 3, "thrusters": 2, "stranded_remote": false}),
            // 2. Damaged ship in home (Nauvis) orbit
            json!({"exists": true, "hub": true, "ai_owned": true, "location": "nauvis", "entity_ghosts": 33, "collectors": 0, "thrusters": 2, "stranded_remote": false}),
            // 3. Stranded flag set but NOT AI-owned (player ship!)
            json!({"exists": true, "hub": true, "ai_owned": false, "location": "vulcanus", "entity_ghosts": 33, "collectors": 0, "stranded_remote": true}),
        ];
        let data = crate::rules::gamedata::bundled_space_age();
        for reply in cases {
            let bridge = Arc::new(GuardBridge {
                reply,
                retire_called: Mutex::new(false),
            });
            let settings = Arc::new(RwLock::new(Settings::default()));
            let perception = Arc::new(PerceptionEngine::new(
                settings.clone(),
                bridge.clone(),
                Some(data.clone()),
                Some(TechState::everything()),
            ));
            let ctx = LogisticsContext::new(settings, perception, None, None, None);
            let out = replace_stranded_platform_if_needed(
                &ctx,
                "Vulcanus freighter",
                "nauvis",
                Some("inner_freighter"),
                BuildMode::Instant,
                5,
                1,
            )
            .unwrap();
            assert!(out.is_none());
            assert!(!*bridge.retire_called.lock().unwrap());
        }
    }

    #[test]
    fn replace_stranded_platform_rebuilds_destroyed_freighter_with_idempotent_quota_key() {
        use super::replace_stranded_platform_if_needed;
        use crate::core::{Bridge, BuildMode, Error, Json, Result, Settings};
        use crate::geometry::bus_layout::{BusManager, FeedRec, Lane, ModuleRec, TapRec};
        use crate::geometry::templates::production;
        use crate::logistics::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex, RwLock};

        struct DestroyedBridge {
            phase: Mutex<u8>,
            polls: Mutex<u32>,
            registered: Mutex<bool>,
            quotas: Mutex<BTreeMap<String, (i64, i64)>>,
            cas_calls: Mutex<u32>,
            retire_calls: Mutex<u32>,
        }
        impl Bridge for DestroyedBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 100})),
                    "export_prototypes" => Ok(json!({})),
                    "platform_network" => Ok(json!([{"x": 0.0, "y": 0.0, "robots": 20, "idle": 20, "items": {}, "cells": 2}])),
                    "landing_pads" => Ok(json!({"pads": []})),
                    "platform_status" => {
                        let ph = *self.phase.lock().unwrap();
                        if ph == 0 {
                            Ok(json!({"exists": false}))
                        } else {
                            Ok(json!({
                                "exists": true,
                                "index": 6,
                                "hub": true,
                                "ai_owned": true,
                                "location": "nauvis",
                                "entity_ghosts": 0,
                                "tile_ghosts": 0,
                                "thrusters": 2,
                                "collectors": 3,
                                "stranded_remote": false
                            }))
                        }
                    }
                    "platform_retire_stranded" => {
                        *self.retire_calls.lock().unwrap() += 1;
                        if !*self.registered.lock().unwrap() {
                            return Ok(json!({"ok": false, "reason": "not_registered", "retired": args["name"]}));
                        }
                        *self.registered.lock().unwrap() = false;
                        Ok(json!({
                            "ok": true,
                            "retired": "Fulgora freighter",
                            "previous_index": 5,
                            "already_destroyed": true
                        }))
                    }
                    "platform_create_owned" => {
                        assert_eq!(args["name"], "Fulgora freighter");
                        assert_eq!(args["planet"], "nauvis");
                        *self.phase.lock().unwrap() = 1;
                        Ok(json!({"index": 6, "name": "Fulgora freighter", "state": "waiting_for_starter_pack", "created": true}))
                    }
                    "platform_ghosts_owned" => {
                        let mut ph = self.phase.lock().unwrap();
                        if *ph < 2 {
                            Ok(json!({"ready": false, "state": "waiting_for_starter_pack"}))
                        } else {
                            *ph = 3;
                            Ok(json!({"ready": true, "tiles": 200, "entities": 60}))
                        }
                    }
                    "platform_status_owned" => {
                        let mut p = self.polls.lock().unwrap();
                        *p += 1;
                        let mut ph = self.phase.lock().unwrap();
                        if *ph == 1 && *p >= 2 {
                            *ph = 2;
                        }
                        if *ph == 3 {
                            Ok(json!({
                                "exists": true, "index": 6, "hub": true, "ai_owned": true,
                                "location": "nauvis", "entity_ghosts": 0, "tile_ghosts": 0,
                                "thrusters": 2, "collectors": 3, "stranded_remote": false
                            }))
                        } else if *ph == 2 {
                            Ok(json!({
                                "exists": true, "index": 6, "hub": true, "ai_owned": true,
                                "location": "nauvis", "entity_ghosts": 0, "tile_ghosts": 0,
                                "thrusters": 0, "stranded_remote": false
                            }))
                        } else {
                            Ok(json!({
                                "exists": true, "index": 6, "hub": false, "ai_owned": true,
                                "location": "nauvis", "stranded_remote": false
                            }))
                        }
                    }
                    "quota_cas" => {
                        *self.cas_calls.lock().unwrap() += 1;
                        let item = args["i"].as_str().unwrap().to_string();
                        let target = args["target"].as_i64().unwrap();
                        self.quotas.lock().unwrap().insert(item, (args["expected"].as_i64().unwrap(), target));
                        Ok(json!({"ok": true, "g": target, "passed": 0}))
                    }
                    "share_bus_splitters" => Ok(json!({"ok": true, "updated": 0})),
                    other => Err(Error::Command(format!("unexpected destroyed mock call: {other}"))),
                }
            }
        }

        let data = crate::rules::gamedata::bundled_space_age();
        let dir = std::env::temp_dir().join(format!(
            "fai-rebuild-destroyed-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let items = vec!["iron-plate".to_string()];
        let supply = IndexMap::from([("iron-plate".to_string(), 1.0)]);
        let mut bus = BusManager::create(
            0, 0, &items, "transport-belt", 6, 4, "medium-electric-pole", &supply, data.clone(), true,
        )
        .unwrap();
        let silo_lay = production::layout(
            "silo",
            &json!({
                "items": ["low-density-structure", "processing-unit", "rocket-fuel"],
                "recipe": "rocket-part",
                "belt": "transport-belt",
                "inserter": "fast-inserter",
                "pole": "medium-electric-pole"
            }),
            &data,
        )
        .unwrap();
        bus.add_module(&silo_lay, Some("p18:silo"), "silo", Some(0)).unwrap();
        let silo_ent = bus.state.module("p18:silo").unwrap().entities.iter().find(|e| e.name == "rocket-silo").unwrap().clone();
        let mut depot_info = crate::core::Map::new();
        depot_info.insert("funded_platforms".into(), json!(["Fulgora freighter"]));
        bus.state.modules.push(ModuleRec {
            id: "p18:s80-depot".into(), kind: "depot".into(), name: "depot".into(),
            x: silo_ent.x, y: silo_ent.y - 6, width: 8, height: 8,
            entities: vec![Entity::new(ROBOPORT, silo_ent.x, silo_ent.y - 6, 4, 4, 0)],
            ports: vec![], external: vec![], warnings: vec![], info: depot_info,
        });
        let mut qinfo = crate::core::Map::new();
        qinfo.insert("quota".into(), json!({"item": STARTER_PACK, "grant": 1, "const": [20, 2]}));
        bus.state.modules.push(ModuleRec {
            id: "p18:s1-starter".into(), kind: "production".into(), name: "production".into(),
            x: 20, y: 0, width: 8, height: 8, entities: vec![], ports: vec![], external: vec![], warnings: vec![], info: qinfo,
        });
        bus.state.lanes.push(Lane {
            index: 1, item: STARTER_PACK.into(), fc: 20, from_west: false,
            supply: 1.0, demand: 1.0, key: Some(format!("p18:{STARTER_PACK}")), to_end: false, quota: true,
        });
        bus.state.feeds.push(FeedRec { lane: 1, c: 20, module: "p18:s1-starter".into(), port: "out".into(), rate: 1.0 });
        bus.state.taps.push(TapRec { lane: 1, x: 80, module: "p18:s80-depot".into(), port: STARTER_PACK.into(), rate: 1.0, share_output: false });
        let mut tx = WorldTransaction::new("seed-nauvis-rebuild");
        tx.district_data_updates.insert("bus-nauvis-orbit".into(), json!({"bus_state": serde_json::to_value(&bus.state).unwrap()}));
        store.commit(&tx, Some("nauvis")).unwrap();

        let bridge = Arc::new(DestroyedBridge {
            phase: Mutex::new(0),
            polls: Mutex::new(0),
            registered: Mutex::new(false),
            quotas: Mutex::new(BTreeMap::new()),
            cas_calls: Mutex::new(0),
            retire_calls: Mutex::new(0),
        });
        let settings = Arc::new(RwLock::new(Settings { surface: "fulgora".into(), ..Default::default() }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(), bridge.clone(), Some(data), Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store), Some("bus-fulgora-recycling".into()), None);

        // 1) Unregistered nonexistent name must return Ok(None) with 0 quota_cas calls.
        let unreg = replace_stranded_platform_if_needed(
            &ctx, "Unknown ship", "nauvis", Some("inner_freighter"), BuildMode::Instant, 5, 1,
        )
        .unwrap();
        assert!(unreg.is_none());
        assert_eq!(*bridge.cas_calls.lock().unwrap(), 0);

        // 2) Destroyed AI-registered Fulgora freighter clears stale owner & rebuilds cleanly.
        *bridge.registered.lock().unwrap() = true;
        let rep = replace_stranded_platform_if_needed(
            &ctx, "Fulgora freighter", "nauvis", Some("inner_freighter"), BuildMode::Instant, 5, 1,
        )
        .unwrap()
        .expect("destroyed AI freighter must rebuild on Nauvis");
        assert_eq!(rep["replaced"], true);
        assert_eq!(rep["rebuilt_destroyed"], true);
        assert_eq!(rep["previous_index"], 5);
        assert_eq!(rep["new_index"], 6);
        assert_eq!(bridge.quotas.lock().unwrap().get(STARTER_PACK), Some(&(1, 2)));
        let cas_after_rebuild = *bridge.cas_calls.lock().unwrap();
        let retire_after_rebuild = *bridge.retire_calls.lock().unwrap();

        // 3) Re-calling when replacement exists & is healthy must be a zero-op (no double quota!).
        let second = replace_stranded_platform_if_needed(
            &ctx, "Fulgora freighter", "nauvis", Some("inner_freighter"), BuildMode::Instant, 5, 1,
        )
        .unwrap();
        assert!(second.is_none());
        assert_eq!(*bridge.cas_calls.lock().unwrap(), cas_after_rebuild);
        assert_eq!(*bridge.retire_calls.lock().unwrap(), retire_after_rebuild);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn link_export_roboports_attaches_lightning_rods_on_fulgora() {
        use super::attach_fulgora_relay_lightning_rods;
        use crate::core::{Bridge, Error, Json, Result, Settings};
        use crate::logistics::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::WorldStore;
        use std::collections::HashSet;
        use std::sync::{Arc, RwLock};

        struct DummyBridge;
        impl Bridge for DummyBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                Err(Error::Command(format!("unexpected call {cmd}")))
            }
        }

        let data = crate::rules::gamedata::bundled_space_age();
        let dir = std::env::temp_dir().join(format!(
            "fai-fulgora-relay-rods-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "fulgora");
        let settings = Arc::new(RwLock::new(Settings { surface: "fulgora".into(), ..Default::default() }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(), Arc::new(DummyBridge), Some(data.clone()), Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store), Some("bus-fulgora-recycling".into()), None);

        let mut chain = vec![
            Entity::new(ROBOPORT, 10, 10, 4, 4, 0),
            Entity::new("big-electric-pole", 14, 11, 2, 2, 0),
            Entity::new(ROBOPORT, 56, 10, 4, 4, 0),
            Entity::new("big-electric-pole", 54, 11, 2, 2, 0),
        ];
        let mut blocked = HashSet::new();
        blocked.insert((9, 10)); // block one adjacent tile to verify collision avoidance
        let bounds = (0, 0, 80, 40);
        let added = attach_fulgora_relay_lightning_rods(&ctx, &data, "fulgora", &mut chain, &blocked, bounds).unwrap();
        assert_eq!(added, 2, "each unprotected Fulgora relay roboport should receive 1 lightning-rod");
        let rods: Vec<&Entity> = chain.iter().filter(|e| e.name == "lightning-rod").collect();
        assert_eq!(rods.len(), 2);

        // Verify zero collisions with blocked/chain and every roboport is within 12 tiles of a rod.
        let mut seen = HashSet::new();
        for e in &chain {
            for t in e.tiles() {
                assert!(!blocked.contains(&t), "{} overlaps blocked tile {t:?}", e.name);
                assert!(seen.insert(t), "{} overlaps another entity at {t:?}", e.name);
            }
        }
        for rp in chain.iter().filter(|e| e.name == ROBOPORT) {
            let rc = rp.center();
            assert!(
                rods.iter().any(|r| (rc.0 - r.center().0).hypot(rc.1 - r.center().1) <= 12.0),
                "roboport at {rc:?} not covered by any attached lightning-rod"
            );
        }
        // Calling again must be idempotent (0 extra rods once covered).
        let added2 = attach_fulgora_relay_lightning_rods(&ctx, &data, "fulgora", &mut chain, &blocked, bounds).unwrap();
        assert_eq!(added2, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_route_source_export_retrofits_legacy_perishable_depots_idempotently() {
        use super::ensure_route_source_export;
        use crate::core::{Bridge, BuildMode, Error, Json, JsonExt, Result, Settings};
        use crate::geometry::bus_layout::{BusState, ModuleRec};
        use crate::geometry::templates::base::{Entity, E, N, S, W};
        use crate::geometry::templates::landing::SPOILAGE;
        use crate::geometry::templates::platform::{build_export_depot, ExportDepotSpec};
        use crate::logistics::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{Plan, PlanStep, WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use std::collections::{BTreeMap, HashSet};
        use std::sync::{Arc, Mutex, RwLock};

        struct RetrofitBridge {
            built: Mutex<Vec<Vec<Json>>>,
            jobs: Mutex<Vec<Json>>,
            checks: Mutex<usize>,
        }
        impl Bridge for RetrofitBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "check_placement" => {
                        *self.checks.lock().unwrap() += 1;
                        let n = args.list_of("entities").len();
                        Ok(json!({"preflight": {"conflict": 0, "player_block": 0, "exists": 0, "ok": n}, "conflicts": []}))
                    }
                    "build" => {
                        let ents = args.list_of("entities").to_vec();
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
                        Ok(json!({"ok": true, "accepted": true, "job": jid, "state": "done", "placed": n, "built": n}))
                    }
                    "job_status" => {
                        let jobs = self.jobs.lock().unwrap();
                        if let Some(id) = args["id"].as_u64() {
                            Ok(jobs
                                .iter()
                                .find(|j| j["id"].as_u64() == Some(id))
                                .cloned()
                                .unwrap_or_else(|| json!({"id": id, "state": "gone"})))
                        } else {
                            Ok(json!(jobs.clone()))
                        }
                    }
                    "ping" => Ok(json!({"ok": true, "tick": 100})),
                    "export_prototypes" => Ok(json!({})),
                    "set_config" => Ok(json!({"ok": true})),
                    "get_config" => Ok(json!({
                        "human_margin": 2,
                        "build_mode": "instant",
                        "build_mode_from_game": true,
                        "free_materials": false,
                        "auto_craft": false
                    })),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "enemy_bases" => Ok(json!({"bases": [], "demolishers": []})),
                    "platform_network" => Ok(json!([])),
                    other => Err(Error::Command(format!("unexpected bridge call: {other}"))),
                }
            }
        }

        let data = crate::rules::gamedata::bundled_space_age();
        let run_case = |limit: i64, ox: i64, oy: i64, strip_inlet_purge: bool| {
            let dir = std::env::temp_dir().join(format!(
                "fai-export-spoilage-retrofit-{limit}-{strip_inlet_purge}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let store = WorldStore::new(&dir, "gleba");
            let mut lay = build_export_depot(
                &ExportDepotSpec {
                    items: vec!["agricultural-science-pack".into()],
                    limits: IndexMap::from([("agricultural-science-pack".into(), limit)]),
                    belt: "transport-belt".into(),
                    inserter: "fast-inserter".into(),
                    pole: "small-electric-pole".into(),
                    ..Default::default()
                },
                &data,
            )
            .unwrap();
            if strip_inlet_purge {
                // Simulate legacy fixed-v95 export_depot: no (1,1) purge inserter/top belt,
                // and a legacy pole sitting at (bleed_x, 2).
                let bleed_x = if limit > 600 { 12 } else { 2 };
                lay.entities.retain(|e| {
                    !(e.y == 1 && e.x >= 1) && !(e.x == bleed_x && e.y == 2)
                });
                lay.entities.push(Entity::new("small-electric-pole", bleed_x, 2, 1, 1, N).role("power"));
            }
            let shifted = lay.moved(ox, oy);
            let mut bus = BusState::new(0, 0);
            bus.modules.push(ModuleRec {
                id: "route-export-gleba:export".into(),
                name: "export_depot".into(),
                kind: "export_depot".into(),
                x: ox,
                y: oy,
                width: 17,
                height: 10,
                entities: shifted.entities.clone(),
                ports: shifted.ports.clone(),
                external: vec![],
                warnings: vec![],
                info: crate::world::store::map_from(json!({
                    "kind": "export_depot",
                    "export_items": ["agricultural-science-pack"],
                })),
            });
            // Place a rocket silo within roboport coverage so silo-linking is already satisfied.
            bus.modules.push(ModuleRec {
                id: "p4:s1-silo".into(),
                name: "silo".into(),
                kind: "silo".into(),
                x: ox + 10,
                y: oy + 12,
                width: 9,
                height: 9,
                entities: vec![Entity::new("rocket-silo", ox + 10, oy + 12, 9, 9, 0)],
                ports: vec![],
                external: vec![],
                warnings: vec![],
                info: Default::default(),
            });
            let mut seed_tx = WorldTransaction::new("seed-legacy-export");
            seed_tx.district_data_updates.insert(
                "bus-gleba-agriculture".into(),
                json!({"bus_state": serde_json::to_value(&bus).unwrap()}),
            );
            store.commit(&seed_tx, Some("gleba")).unwrap();
            // Mark legacy route-export plan as already done.
            let mut done_plan = Plan::new("route-export-gleba-legacy", "route-export:gleba", 0.0);
            done_plan.district_id = "bus-gleba-agriculture".into();
            let mut done_step = PlanStep::new("export", "export_depot", "legacy");
            done_step.status = "done".into();
            done_plan.steps.push(done_step);
            store.save_plan(&done_plan, Some("gleba"), "done").unwrap();

            let bridge = Arc::new(RetrofitBridge {
                built: Mutex::new(Vec::new()),
                jobs: Mutex::new(Vec::new()),
                checks: Mutex::new(0),
            });
            let settings = Arc::new(RwLock::new(Settings {
                surface: "gleba".into(),
                ..Default::default()
            }));
            let perception = Arc::new(PerceptionEngine::new(
                settings.clone(),
                bridge.clone(),
                Some(data.clone()),
                Some(TechState::everything()),
            ));
            let ctx = LogisticsContext::new(
                settings,
                perception,
                Some(store.clone()),
                Some("bus-gleba-agriculture".into()),
                None,
            );
            let items = BTreeMap::from([("agricultural-science-pack".to_string(), limit)]);
            let (_silos, sum1, warns1) =
                ensure_route_source_export(&ctx, "gleba", &items, BuildMode::Instant).unwrap();
            let (_silos2, sum2, warns2) =
                ensure_route_source_export(&ctx, "gleba", &items, BuildMode::Instant).unwrap();
            let built = bridge.built.lock().unwrap().clone();
            let checks = *bridge.checks.lock().unwrap();
            let assets: Vec<_> = store
                .with_snapshot(Some("gleba"), |snap| {
                    snap.assets.assets.values().cloned().collect::<Vec<_>>()
                })
                .unwrap();
            let mod_tiles: HashSet<(i64, i64)> =
                shifted.entities.iter().flat_map(Entity::tiles).collect();
            let _ = std::fs::remove_dir_all(&dir);
            (sum1, warns1, sum2, warns2, built, checks, assets, mod_tiles)
        };

        // 1) Legacy 6-stage FIFO depot at live coordinates (428, 26) with pole at (440, 28):
        //    must retrofit 5 internal entities (spoilage arm + 2 belts + 2 undergrounds), 0 overlaps,
        //    recorded in assets, and 100% idempotent on pass 2.
        let (sum1, warns1, sum2, warns2, built, _checks, assets, mod_tiles) =
            run_case(1000, 428, 26, true);
        assert!(warns1.is_empty(), "unexpected warnings: {warns1:?}");
        assert!(warns2.is_empty(), "unexpected pass-2 warnings: {warns2:?}");
        assert_eq!(sum1["retrofitted_inlet_spoilage"], json!(1));
        assert_eq!(sum2["retrofitted_inlet_spoilage"], json!(0));
        assert_eq!(built.len(), 1, "must build exactly once across 2 passes");
        let specs = &built[0];
        assert_eq!(specs.len(), 5);
        assert!(specs.iter().any(|s| {
            s["n"] == "fast-inserter"
                && s["x"] == 429.5
                && s["y"] == 27.5
                && s["d"] == W
                && s["f"] == SPOILAGE
                && s["sp"] == "spoiled-first"
        }));
        assert!(specs.iter().any(|s| s["n"] == "transport-belt" && s["x"] == 430.5 && s["y"] == 27.5 && s["d"] == E));
        assert!(specs.iter().any(|s| s["n"] == "transport-belt" && s["x"] == 431.5 && s["y"] == 27.5 && s["d"] == S));
        assert!(specs.iter().any(|s| s["n"] == "underground-belt" && s["x"] == 431.5 && s["y"] == 28.5 && s["d"] == S && s["u"] == "input"));
        assert!(specs.iter().any(|s| s["n"] == "underground-belt" && s["x"] == 431.5 && s["y"] == 30.5 && s["d"] == S && s["u"] == "output"));
        for s in specs {
            let tx = s["x"].as_f64().unwrap().floor() as i64;
            let ty = s["y"].as_f64().unwrap().floor() as i64;
            assert!(!mod_tiles.contains(&(tx, ty)), "retrofit entity overlaps legacy depot at ({tx},{ty})");
        }
        assert_eq!(assets.len(), 5, "all 5 retrofit entities must be recorded in asset ledger");

        // 2) Legacy single-chest perishable depot (limit=500): falls back to 8-entity west bypass.
        let (sum1, warns1, sum2, warns2, built, _checks, assets, mod_tiles) =
            run_case(500, 100, 20, true);
        assert!(warns1.is_empty(), "unexpected warnings: {warns1:?}");
        assert!(warns2.is_empty());
        assert_eq!(sum1["retrofitted_inlet_spoilage"], json!(1));
        assert_eq!(sum2["retrofitted_inlet_spoilage"], json!(0));
        assert_eq!(built.len(), 1);
        assert_eq!(built[0].len(), 8);
        assert!(built[0].iter().any(|s| s["n"] == "fast-inserter" && s["x"] == 99.5 && s["y"] == 21.5 && s["d"] == E && s["f"] == SPOILAGE));
        assert!(built[0].iter().any(|s| s["n"] == "fast-inserter" && s["x"] == 99.5 && s["y"] == 25.5 && s["d"] == W && s["f"] == SPOILAGE));
        assert!(built[0].iter().any(|s| s["n"] == "small-electric-pole" && s["x"] == 99.5 && s["y"] == 23.5));
        for s in &built[0] {
            let tx = s["x"].as_f64().unwrap().floor() as i64;
            let ty = s["y"].as_f64().unwrap().floor() as i64;
            assert!(!mod_tiles.contains(&(tx, ty)), "west bypass overlaps legacy depot at ({tx},{ty})");
        }
        assert_eq!(assets.len(), 8);

        // 3) New build_export_depot already includes (ox+1, oy+1) spoilage inserter: 0 retrofits, 0 RPC checks.
        let (sum1, warns1, _sum2, _warns2, built, checks, _assets, _mod_tiles) =
            run_case(1000, 428, 26, false);
        assert!(warns1.is_empty());
        assert_eq!(sum1["retrofitted_inlet_spoilage"], json!(0));
        assert!(built.is_empty());
        assert_eq!(checks, 0);
    }

    #[test]
    fn ensure_route_source_export_fills_wetland_before_retrofitting_legacy_gleba_depot() {
        use super::ensure_route_source_export;
        use crate::core::{Bridge, BuildMode, Error, Json, JsonExt, Result, Settings};
        use crate::geometry::bus_layout::{BusState, ModuleRec};
        use crate::geometry::templates::base::{Entity, N};
        use crate::geometry::templates::platform::{build_export_depot, ExportDepotSpec};
        use crate::logistics::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{Plan, PlanStep, WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use std::collections::{BTreeMap, HashSet};
        use std::sync::{Arc, Mutex, RwLock};

        struct WetlandRetrofitBridge {
            filled: Mutex<HashSet<(i64, i64)>>,
            terraform_calls: Mutex<Vec<Json>>,
            built: Mutex<Vec<Vec<Json>>>,
            jobs: Mutex<Vec<Json>>,
        }
        impl Bridge for WetlandRetrofitBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 100})),
                    "export_prototypes" => Ok(json!({})),
                    "set_config" => Ok(json!({"ok": true})),
                    "get_config" => Ok(json!({
                        "human_margin": 2,
                        "build_mode": "instant",
                        "build_mode_from_game": true,
                        "free_materials": false,
                        "auto_craft": false
                    })),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "enemy_bases" => Ok(json!({"bases": [], "demolishers": []})),
                    "platform_network" => Ok(json!([])),
                    "scan_area" => {
                        let a = args["area"].as_array().unwrap();
                        let x0 = a[0][0].as_i64().unwrap();
                        let y0 = a[0][1].as_i64().unwrap();
                        let x1 = a[1][0].as_i64().unwrap();
                        let y1 = a[1][1].as_i64().unwrap();
                        let filled = self.filled.lock().unwrap();
                        let mut rows = Vec::with_capacity((y1 - y0).max(1) as usize);
                        for y in y0..y1 {
                            let mut row = String::with_capacity((x1 - x0).max(1) as usize);
                            for x in x0..x1 {
                                row.push(if filled.contains(&(x, y)) { '.' } else { 'W' });
                            }
                            rows.push(row);
                        }
                        Ok(json!({"x0": x0, "y0": y0, "rows": rows}))
                    }
                    "terraform" => {
                        self.terraform_calls.lock().unwrap().push(args.clone());
                        let mut filled = self.filled.lock().unwrap();
                        let mut n = 0u64;
                        for tile in args.list_of("tiles") {
                            if let (Some(x), Some(y)) = (tile[0].as_i64(), tile[1].as_i64()) {
                                filled.insert((x, y));
                                n += 1;
                            }
                        }
                        Ok(json!({"ok": true, "tiles": n}))
                    }
                    "check_placement" => {
                        let filled = self.filled.lock().unwrap();
                        let ents = args.list_of("entities");
                        let mut conflicts = Vec::new();
                        for (idx, ent) in ents.iter().enumerate() {
                            let tx = ent["x"].as_f64().unwrap().floor() as i64;
                            let ty = ent["y"].as_f64().unwrap().floor() as i64;
                            if !filled.contains(&(tx, ty)) {
                                conflicts.push(json!({
                                    "i": idx + 1,
                                    "reason": "water",
                                    "what": "wetland-yumako",
                                    "at": {"x": ent["x"], "y": ent["y"]},
                                }));
                            }
                        }
                        let c = conflicts.len();
                        Ok(json!({
                            "preflight": {
                                "conflict": c,
                                "self_block": 0,
                                "player_block": 0,
                                "exists": 0,
                                "ok": ents.len() - c,
                            },
                            "conflicts": conflicts,
                        }))
                    }
                    "build" => {
                        let ents = args.list_of("entities").to_vec();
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
                        Ok(json!({"ok": true, "accepted": true, "job": jid, "state": "done", "placed": n, "built": n}))
                    }
                    "job_status" => {
                        let jobs = self.jobs.lock().unwrap();
                        if let Some(id) = args["id"].as_u64() {
                            Ok(jobs
                                .iter()
                                .find(|j| j["id"].as_u64() == Some(id))
                                .cloned()
                                .unwrap_or_else(|| json!({"id": id, "state": "gone"})))
                        } else {
                            Ok(json!(jobs.clone()))
                        }
                    }
                    other => Err(Error::Command(format!("unexpected wetland bridge call: {other}"))),
                }
            }
        }

        let data = crate::rules::gamedata::bundled_space_age();
        let dir = std::env::temp_dir().join(format!(
            "fai-export-spoilage-wetland-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "gleba");
        let mut lay = build_export_depot(
            &ExportDepotSpec {
                items: vec!["agricultural-science-pack".into()],
                limits: IndexMap::from([("agricultural-science-pack".into(), 1000)]),
                belt: "transport-belt".into(),
                inserter: "fast-inserter".into(),
                pole: "small-electric-pole".into(),
                ..Default::default()
            },
            &data,
        )
        .unwrap();
        // Strip inlet purge to simulate legacy fixed-v95 Gleba depot at (428, 26).
        lay.entities.retain(|e| !(e.y == 1 && e.x >= 1) && !(e.x == 12 && e.y == 2));
        lay.entities.push(Entity::new("small-electric-pole", 12, 2, 1, 1, N).role("power"));
        let shifted = lay.moved(428, 26);

        let mut bus = BusState::new(0, 0);
        bus.modules.push(ModuleRec {
            id: "route-export-gleba:export".into(),
            name: "export_depot".into(),
            kind: "export_depot".into(),
            x: 428,
            y: 26,
            width: 17,
            height: 10,
            entities: shifted.entities.clone(),
            ports: shifted.ports.clone(),
            external: vec![],
            warnings: vec![],
            info: crate::world::store::map_from(json!({
                "kind": "export_depot",
                "export_items": ["agricultural-science-pack"],
            })),
        });
        bus.modules.push(ModuleRec {
            id: "p4:s1-silo".into(),
            name: "silo".into(),
            kind: "silo".into(),
            x: 438,
            y: 38,
            width: 9,
            height: 9,
            entities: vec![Entity::new("rocket-silo", 438, 38, 9, 9, 0)],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });
        let mut seed_tx = WorldTransaction::new("seed-legacy-wetland-export");
        seed_tx.district_data_updates.insert(
            "bus-gleba-agriculture".into(),
            json!({"bus_state": serde_json::to_value(&bus).unwrap()}),
        );
        store.commit(&seed_tx, Some("gleba")).unwrap();
        let mut done_plan = Plan::new("route-export-gleba-legacy", "route-export:gleba", 0.0);
        done_plan.district_id = "bus-gleba-agriculture".into();
        let mut done_step = PlanStep::new("export", "export_depot", "legacy");
        done_step.status = "done".into();
        done_plan.steps.push(done_step);
        store.save_plan(&done_plan, Some("gleba"), "done").unwrap();

        let bridge = Arc::new(WetlandRetrofitBridge {
            filled: Mutex::new(HashSet::new()),
            terraform_calls: Mutex::new(Vec::new()),
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "gleba".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(data.clone()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store.clone()),
            Some("bus-gleba-agriculture".into()),
            None,
        );
        let items = BTreeMap::from([("agricultural-science-pack".to_string(), 1000)]);
        let (_silos, sum1, warns1) =
            ensure_route_source_export(&ctx, "gleba", &items, BuildMode::Instant).unwrap();
        assert!(warns1.is_empty(), "unexpected warnings: {warns1:?}");
        assert_eq!(sum1["retrofitted_inlet_spoilage"], json!(1));
        assert_eq!(bridge.terraform_calls.lock().unwrap().len(), 1, "must terraform 5 wetland tiles once");
        assert_eq!(
            bridge.filled.lock().unwrap().clone(),
            HashSet::from([(429, 27), (430, 27), (431, 27), (431, 28), (431, 30)]),
        );
        assert_eq!(bridge.built.lock().unwrap().len(), 1);
        assert_eq!(bridge.built.lock().unwrap()[0].len(), 5);

        // Pass 2 must be 100% idempotent (0 extra terraform or build calls).
        let (_silos2, sum2, warns2) =
            ensure_route_source_export(&ctx, "gleba", &items, BuildMode::Instant).unwrap();
        assert!(warns2.is_empty());
        assert_eq!(sum2["retrofitted_inlet_spoilage"], json!(0));
        assert_eq!(bridge.terraform_calls.lock().unwrap().len(), 1);
        assert_eq!(bridge.built.lock().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_gleba_biochambers_running_kickstarts_cold_stall_respects_cooldown_and_skips_healthy() {
        use super::ensure_gleba_biochambers_running;
        use crate::core::{Bridge, BuildMode, Error, Json, Result, Settings};
        use crate::geometry::bus_layout::{BusState, ModuleRec};
        use crate::geometry::templates::base::{Entity, N};
        use crate::logistics::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{WorldStore, WorldTransaction};
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex, RwLock};

        struct KickstartBridge {
            audit: Mutex<Json>,
            actions: Mutex<Vec<(String, Json)>>,
            inventory: Mutex<BTreeMap<String, i64>>,
        }
        impl Bridge for KickstartBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "audit_existing_factory" => Ok(self.audit.lock().unwrap().clone()),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "generate_chunks" => Ok(json!({"ok": true, "requested": 0})),
                    "control_agent" => {
                        let action = args["action"].as_str().unwrap_or("").to_string();
                        if action == "status" {
                            return Ok(json!({
                                "ok": true,
                                "alive": true,
                                "surface": "gleba",
                                "state": "IDLE",
                                "queue": 0,
                                "task": null,
                            }));
                        }
                        if action == "inventory" {
                            let inv = self.inventory.lock().unwrap().clone();
                            return Ok(json!({"ok": true, "items": inv}));
                        }
                        self.actions.lock().unwrap().push((action.clone(), args["params"].clone()));
                        let mut inv = self.inventory.lock().unwrap();
                        match action.as_str() {
                            "mine" => {
                                let want = args["params"]["until_count"].as_i64().unwrap_or(400);
                                *inv.entry("spoilage".into()).or_insert(0) += want;
                            }
                            "craft" => {
                                let cnt = args["params"]["count"].as_i64().unwrap_or(20);
                                *inv.entry("nutrients".into()).or_insert(0) += cnt;
                            }
                            "harvest_egg_raft" => {
                                *inv.entry("pentapod-egg".into()).or_insert(0) += 3;
                            }
                            "put" => {
                                if let Some(obj) = args["params"]["items"].as_object() {
                                    for (k, v) in obj {
                                        if let Some(n) = v.as_i64() {
                                            let e = inv.entry(k.clone()).or_insert(0);
                                            *e = (*e - n).max(0);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                        Ok(json!({"ok": true}))
                    }
                    other => Err(Error::Command(format!("unexpected kickstart mock call: {other}"))),
                }
            }
        }

        let data = crate::rules::gamedata::bundled_space_age();
        let dir = std::env::temp_dir().join(format!(
            "fai-gleba-route-kickstart-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "gleba");

        let mut entities = Vec::new();
        // 6 AM2 igniters across core + east bacteria wing (only westmost 4 must be primed).
        for x in [16, 32, 48, 64, 240, 300] {
            let mut ig = Entity::new("assembling-machine-2", x, 26, 3, 3, N);
            ig.recipe = Some("nutrients-from-spoilage".into());
            entities.push(ig);
        }
        // 12 core chain biochambers (x <= 160) + 6 east bacteria biochambers (x >= 260).
        for (x, rec) in [
            (20, "yumako-processing"),
            (24, "yumako-processing"),
            (36, "jellynut-processing"),
            (40, "jellynut-processing"),
            (52, "bioflux"),
            (56, "bioflux"),
            (68, "nutrients-from-bioflux"),
            (72, "nutrients-from-bioflux"),
            (84, "pentapod-egg"),
            (88, "pentapod-egg"),
            (104, "agricultural-science-pack"),
            (108, "agricultural-science-pack"),
            (260, "iron-bacteria-cultivation"),
            (264, "iron-bacteria-cultivation"),
            (268, "iron-bacteria-cultivation"),
            (300, "copper-bacteria-cultivation"),
            (304, "copper-bacteria-cultivation"),
            (308, "copper-bacteria-cultivation"),
        ] {
            let mut b = Entity::new("biochamber", x, 26, 3, 3, N);
            b.recipe = Some(rec.into());
            entities.push(b);
        }

        let mut bus = BusState::new(0, 0);
        bus.end_x = 340;
        bus.modules.push(ModuleRec {
            id: "p3:s1-bio".into(),
            name: "sa_biochamber".into(),
            kind: "sa_biochamber".into(),
            x: 16,
            y: 26,
            width: 300,
            height: 6,
            entities,
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });
        let mut tx = WorldTransaction::new("seed-gleba-bio");
        tx.district_data_updates.insert(
            "bus-gleba-agriculture".into(),
            json!({"bus_state": serde_json::to_value(&bus).unwrap()}),
        );
        store.commit(&tx, Some("gleba")).unwrap();

        let bridge = Arc::new(KickstartBridge {
            audit: Mutex::new(json!({
                "recipes": {
                    "agricultural-science-pack": {"machines": 1, "status": {"working": 1}},
                    "yumako-processing": {"machines": 1, "status": {"working": 1}},
                    "pentapod-egg": {"machines": 1, "status": {"working": 1}},
                }
            })),
            actions: Mutex::new(Vec::new()),
            inventory: Mutex::new(BTreeMap::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "gleba".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-gleba-agriculture".into()),
            None,
        );
        let items = BTreeMap::from([("agricultural-science-pack".to_string(), 1000)]);
        let key = format!("gleba-test-{}", std::process::id());

        // 1) Healthy running bus: 0 kickstarts triggered.
        let (ks0, warn0) = ensure_gleba_biochambers_running(
            &ctx, "gleba", &bus, &items, BuildMode::Instant, &key, 120,
        );
        assert!(ks0.is_none() && warn0.is_none());
        assert!(bridge.actions.lock().unwrap().is_empty());

        // 2) Cold-stalled bus (no_fuel -> status.other > 0, pentapod-egg dead):
        //    must kickstart with fuel/refuel BEFORE harvest_egg_raft!
        *bridge.audit.lock().unwrap() = json!({
            "recipes": {
                "agricultural-science-pack": {"machines": 1, "status": {"starved": 1}},
                "yumako-processing": {"machines": 1, "status": {"other": 1}},
                "pentapod-egg": {"machines": 1, "status": {"starved": 1}},
            }
        });
        let (ks1, warn1) = ensure_gleba_biochambers_running(
            &ctx, "gleba", &bus, &items, BuildMode::Instant, &key, 120,
        );
        assert!(warn1.is_none(), "unexpected kickstart warning: {warn1:?}");
        let ks1 = ks1.expect("cold-stalled Gleba bus must trigger kickstart");
        assert_eq!(ks1["ok"], true);
        assert_eq!(ks1["egg_seeded"], true);
        let acts = bridge.actions.lock().unwrap().clone();
        let mine_params = acts
            .iter()
            .find(|(a, _)| a == "mine")
            .map(|(_, p)| p)
            .expect("must mine spoilage trees");
        assert_eq!(
            mine_params["until_count"].as_i64(),
            Some(1840),
            "core-chain kickstart must size spoilage demand to 4*100 + 12*12*10 = 1840"
        );
        let igniter_puts: Vec<_> = acts
            .iter()
            .filter(|(a, p)| a == "put" && p["entity_name"] == "assembling-machine-2")
            .collect();
        assert_eq!(igniter_puts.len(), 4, "must prime only the westmost 4 core AM2 igniters");
        let mine_pos = acts.iter().position(|(a, _)| a == "mine").expect("must mine spoilage");
        let egg_pos = acts.iter().position(|(a, _)| a == "harvest_egg_raft").expect("must harvest fresh eggs");
        let am2_pos = acts
            .iter()
            .position(|(a, p)| a == "put" && p["entity_name"] == "assembling-machine-2")
            .expect("must prime AM2 igniter");
        let craft_pos = acts.iter().position(|(a, _)| a == "craft").expect("must craft nutrients");
        let fuel_puts: Vec<(usize, f64)> = acts
            .iter()
            .enumerate()
            .filter(|(_, (a, p))| {
                a == "put" && p["entity_name"] == "biochamber" && p["slot"] == "fuel"
            })
            .map(|(i, (_, p))| {
                assert_eq!(p["fill_to"], true);
                assert_eq!(p["items"]["nutrients"], 12);
                (i, p["position"]["x"].as_f64().unwrap())
            })
            .collect();
        let fuel_xs: Vec<f64> = fuel_puts.iter().map(|(_, x)| *x).collect();
        assert_eq!(
            fuel_xs,
            vec![37.5, 41.5, 21.5, 25.5, 53.5, 57.5, 69.5, 73.5, 85.5, 89.5, 105.5, 109.5],
            "must fuel 12 core biochambers in jellynut -> yumako -> bioflux -> nutrients -> egg -> ag-sci order without leaking to east bacteria"
        );
        let fuel_first = fuel_puts.first().unwrap().0;
        let fuel_last = fuel_puts.last().unwrap().0;
        let egg_put_pos = acts
            .iter()
            .position(|(a, p)| a == "put" && p["entity_name"] == "biochamber" && p["slot"] == "input")
            .expect("must put harvested eggs straight into fueled egg biochamber");
        assert!(
            mine_pos < egg_pos
                && egg_pos < am2_pos
                && am2_pos < craft_pos
                && craft_pos < fuel_first
                && fuel_last < egg_put_pos,
            "15x ordering: mine -> harvest_egg_raft -> put(AM2) -> craft -> put(fuel x12) -> put(egg) ({acts:?})"
        );

        // 3) Re-entering within 120s cooldown must NOT trigger a second kickstart.
        let count_after_first = acts.len();
        let (ks2, warn2) = ensure_gleba_biochambers_running(
            &ctx, "gleba", &bus, &items, BuildMode::Instant, &key, 120,
        );
        assert!(ks2.is_none() && warn2.is_none());
        assert_eq!(bridge.actions.lock().unwrap().len(), count_after_first);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_gleba_farm_seed_overflow_burner_retrofits_dry_and_wetland_skips_non_last_and_is_idempotent() {
        use super::ensure_gleba_farm_seed_overflow_burner;
        use crate::core::{Bridge, BuildMode, Error, Json, Result, Settings};
        use crate::geometry::bus_layout::{BusState, ModuleRec};
        use crate::geometry::templates::base::{Entity, E, N};
        use crate::logistics::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{Plan, PlanStep, WorldStore, WorldTransaction};
        use std::collections::HashSet;
        use std::sync::{Arc, Mutex, RwLock};

        struct SeedBurnerBridge {
            wet_tiles: HashSet<(i64, i64)>,
            filled: Mutex<HashSet<(i64, i64)>>,
            terraform_calls: Mutex<Vec<Vec<(i64, i64)>>>,
            built: Mutex<Vec<Vec<Json>>>,
            jobs: Mutex<Vec<Json>>,
        }
        impl Bridge for SeedBurnerBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "export_prototypes" => match args["kind"].as_str() {
                        Some("recipes") => Ok(json!({
                            "landfill": {"e": true},
                            "heating-tower": {"e": true},
                            "fast-transport-belt": {"e": true},
                            "fast-inserter": {"e": true},
                            "medium-electric-pole": {"e": true},
                        })),
                        Some("technologies") => Ok(json!({
                            "landfill": {"r": true},
                            "heating-tower": {"r": true},
                        })),
                        _ => Ok(json!({})),
                    },
                    "set_config" => Ok(json!({"ok": true})),
                    "get_config" => Ok(json!({
                        "human_margin": 2,
                        "build_mode": "instant",
                        "build_mode_from_game": true,
                        "free_materials": false,
                        "auto_craft": false
                    })),
                    "generate_chunks" => Ok(json!({"ok": true, "requested": 0})),
                    "pole_networks" => Ok(json!({"networks": []})),
                    "scan_area" => {
                        let a = args["area"].as_array().unwrap();
                        let x0 = a[0][0].as_i64().unwrap();
                        let y0 = a[0][1].as_i64().unwrap();
                        let x1 = a[1][0].as_i64().unwrap();
                        let y1 = a[1][1].as_i64().unwrap();
                        let filled = self.filled.lock().unwrap();
                        let mut rows = Vec::with_capacity((y1 - y0).max(1) as usize);
                        for y in y0..y1 {
                            let mut row = String::with_capacity((x1 - x0).max(1) as usize);
                            for x in x0..x1 {
                                let wet = self.wet_tiles.contains(&(x, y)) && !filled.contains(&(x, y));
                                row.push(if wet { 'W' } else { '.' });
                            }
                            rows.push(row);
                        }
                        Ok(json!({"x0": x0, "y0": y0, "rows": rows}))
                    }
                    "check_placement" => {
                        let ents = args["entities"].as_array().cloned().unwrap_or_default();
                        let filled = self.filled.lock().unwrap();
                        let mut conflicts = Vec::new();
                        for (idx, e) in ents.iter().enumerate() {
                            let name = e["n"].as_str().unwrap_or("");
                            let (w, h) = if name == "heating-tower" { (3, 3) } else { (1, 1) };
                            let cx = e["x"].as_f64().unwrap_or(0.0);
                            let cy = e["y"].as_f64().unwrap_or(0.0);
                            let x0 = (cx - (w as f64) / 2.0).round() as i64;
                            let y0 = (cy - (h as f64) / 2.0).round() as i64;
                            let mut blocked = false;
                            for dx in 0..w {
                                for dy in 0..h {
                                    let t = (x0 + dx, y0 + dy);
                                    if self.wet_tiles.contains(&t) && !filled.contains(&t) {
                                        blocked = true;
                                    }
                                }
                            }
                            if blocked {
                                conflicts.push(json!({
                                    "i": idx + 1,
                                    "reason": "water",
                                    "what": "wetland-jellynut",
                                    "at": {"x": cx, "y": cy},
                                }));
                            }
                        }
                        let c = conflicts.len();
                        Ok(json!({
                            "preflight": {
                                "conflict": c,
                                "player_block": 0,
                                "self_block": 0,
                                "exists": 0,
                                "ok": ents.len().saturating_sub(c),
                            },
                            "conflicts": conflicts,
                        }))
                    }
                    "terraform" => {
                        let mut batch = Vec::new();
                        let mut filled = self.filled.lock().unwrap();
                        if let Some(tiles) = args["tiles"].as_array() {
                            for t in tiles {
                                if let (Some(x), Some(y)) = (t[0].as_i64(), t[1].as_i64()) {
                                    filled.insert((x, y));
                                    batch.push((x, y));
                                }
                            }
                        }
                        let n = batch.len();
                        self.terraform_calls.lock().unwrap().push(batch);
                        Ok(json!({"ok": true, "tiles": n}))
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
                    "job_status" => {
                        let jobs = self.jobs.lock().unwrap();
                        if let Some(id) = args["id"].as_u64() {
                            Ok(jobs
                                .iter()
                                .find(|j| j["id"].as_u64() == Some(id))
                                .cloned()
                                .unwrap_or_else(|| json!({"id": id, "state": "gone"})))
                        } else {
                            Ok(json!(jobs.clone()))
                        }
                    }
                    other => Err(Error::Command(format!("unexpected seed burner mock call: {other}"))),
                }
            }
        }

        let data = crate::rules::gamedata::bundled_space_age();
        let dir = std::env::temp_dir().join(format!(
            "fai-gleba-seed-burner-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "gleba");

        // 1) Field-outpost 1-tower Jellynut farm at (172, 141) recorded only in snap.assets + snap.plans
        //    (matching live _field_outpost placement) with 7 wetland tiles east at (176..178, 139..141).
        let j_tower = Entity::new("agricultural-tower", 172, 141, 3, 3, N);
        let j_seed_belt = Entity::new("fast-transport-belt", 173, 139, 1, 1, E);
        let j_seed_ins = Entity::new("fast-inserter", 173, 140, 1, 1, N);
        let j_pole = Entity::new("medium-electric-pole", 175, 140, 1, 1, N);
        let mut jelly_plan = Plan::new("p3", "gleba-ag", 0.0);
        jelly_plan.district_id = "bus-gleba-agriculture".into();
        let mut jelly_step = PlanStep::new("s1-jelly", "sa_ag_farm", "jellynut field outpost");
        jelly_step.status = "done".into();
        jelly_step.params.insert("crop".into(), json!("jellynut"));
        jelly_plan.steps.push(jelly_step);
        store.save_plan(&jelly_plan, Some("gleba"), "done").unwrap();

        // 2) Detached 2-tower Yumako farm at (-172, -162) and (-151, -162) on dry land:
        //    only the eastmost tower (-151, -162) must be retrofitted; west tower (-172, -162) skipped!
        let mut y_west = Entity::new("agricultural-tower", -172, -162, 3, 3, N);
        y_west.smelts = Some("yumako".into());
        let y_west_cont = Entity::new("fast-transport-belt", -170, -164, 1, 1, E);
        let mut y_east = Entity::new("agricultural-tower", -151, -162, 3, 3, N);
        y_east.smelts = Some("yumako".into());
        let y_east_belt = Entity::new("fast-transport-belt", -150, -164, 1, 1, E);
        let mut y_east_ins = Entity::new("fast-inserter", -150, -163, 1, 1, N);
        y_east_ins.filter = Some("yumako-seed".into());
        let y_east_pole = Entity::new("medium-electric-pole", -148, -163, 1, 1, N);

        let mut bus = BusState::new(0, 0);
        bus.detached.push(ModuleRec {
            id: "p3:s2-yumako".into(),
            name: "farm:yumako".into(),
            kind: "sa_ag_farm".into(),
            x: -175,
            y: -165,
            width: 30,
            height: 10,
            entities: vec![y_west, y_west_cont, y_east, y_east_belt, y_east_ins, y_east_pole],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: crate::world::store::map_from(json!({"crop": "yumako", "seed": "yumako-seed"})),
        });
        let mut tx = WorldTransaction::new("seed-gleba-farms");
        tx.district_data_updates.insert(
            "bus-gleba-agriculture".into(),
            json!({"bus_state": serde_json::to_value(&bus).unwrap()}),
        );
        tx.upsert_assets = crate::world::entities_to_asset_records(
            &crate::logistics::base::entlikes(&[j_tower, j_seed_belt, j_seed_ins, j_pole]),
            "ai",
            "bus-gleba-agriculture",
            "p3:s1-jelly",
            "p3:s1-jelly",
            false,
        );
        store.commit(&tx, Some("gleba")).unwrap();

        let wet_tiles: HashSet<(i64, i64)> = [
            (176, 139), (177, 139), (178, 139),
            (176, 140), (177, 140), (178, 140),
            (177, 141),
        ]
        .into_iter()
        .collect();
        let bridge = Arc::new(SeedBurnerBridge {
            wet_tiles: wet_tiles.clone(),
            filled: Mutex::new(HashSet::new()),
            terraform_calls: Mutex::new(Vec::new()),
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "gleba".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-gleba-agriculture".into()),
            None,
        );

        // Pass 1: retrofits east Yumako (dry) + Jellynut (7 wetland tiles landfilled), skips west Yumako.
        let (added1, warns1) = ensure_gleba_farm_seed_overflow_burner(
            &ctx, "gleba", "bus-gleba-agriculture", &bus, BuildMode::Instant,
        )
        .unwrap();
        assert!(warns1.is_empty(), "unexpected burner retrofit warnings: {warns1:?}");
        assert_eq!(added1, 2, "must retrofit exactly 2 eastmost towers (skipping west tower of 2-tower farm)");
        assert_eq!(bridge.terraform_calls.lock().unwrap().len(), 1);
        assert_eq!(bridge.filled.lock().unwrap().clone(), wet_tiles);
        let built = bridge.built.lock().unwrap().clone();
        assert_eq!(built.len(), 2);
        for batch in &built {
            assert_eq!(batch.len(), 3, "each burner retrofit places 3 entities (belt + inserter + heating-tower)");
            assert!(batch.iter().any(|e| e["n"] == "heating-tower"));
        }

        // Pass 2: 100% idempotent (0 extra terraform or build calls).
        let (added2, warns2) = ensure_gleba_farm_seed_overflow_burner(
            &ctx, "gleba", "bus-gleba-agriculture", &bus, BuildMode::Instant,
        )
        .unwrap();
        assert!(warns2.is_empty());
        assert_eq!(added2, 0);
        assert_eq!(bridge.terraform_calls.lock().unwrap().len(), 1);
        assert_eq!(bridge.built.lock().unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_gleba_input_spoilage_drain_throughput_retrofits_rocket_fuel_skips_biosulfur_and_is_idempotent() {
        use super::ensure_gleba_input_spoilage_drain_throughput;
        use crate::core::{Bridge, BuildMode, Error, Json, Result, Settings};
        use crate::geometry::bus_layout::{BusState, ModuleRec};
        use crate::geometry::templates::base::{Entity, Port, E, N, S, W};
        use crate::logistics::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{WorldStore, WorldTransaction};
        use std::sync::{Arc, Mutex, RwLock};

        struct DrainBridge {
            built: Mutex<Vec<Vec<Json>>>,
            jobs: Mutex<Vec<Json>>,
        }
        impl Bridge for DrainBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "export_prototypes" => match args["kind"].as_str() {
                        Some("recipes") => Ok(json!({
                            "heating-tower": {"e": true},
                            "bulk-inserter": {"e": true},
                            "fast-inserter": {"e": true},
                            "small-electric-pole": {"e": true},
                        })),
                        Some("technologies") => Ok(json!({
                            "bulk-inserter": {"r": true},
                            "heating-tower": {"r": true},
                        })),
                        _ => Ok(json!({})),
                    },
                    "set_config" => Ok(json!({"ok": true})),
                    "get_config" => Ok(json!({
                        "human_margin": 2,
                        "build_mode": "instant",
                        "build_mode_from_game": true,
                        "free_materials": false,
                        "auto_craft": false
                    })),
                    "generate_chunks" => Ok(json!({"ok": true, "requested": 0})),
                    "pole_networks" => Ok(json!({"networks": []})),
                    "check_placement" => {
                        let ents = args["entities"].as_array().cloned().unwrap_or_default();
                        Ok(json!({
                            "preflight": {
                                "conflict": 0,
                                "player_block": 0,
                                "self_block": 0,
                                "exists": 0,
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
                    "job_status" => {
                        let jobs = self.jobs.lock().unwrap();
                        if let Some(id) = args["id"].as_u64() {
                            Ok(jobs
                                .iter()
                                .find(|j| j["id"].as_u64() == Some(id))
                                .cloned()
                                .unwrap_or_else(|| json!({"id": id, "state": "gone"})))
                        } else {
                            Ok(json!(jobs.clone()))
                        }
                    }
                    other => Err(Error::Command(format!("unexpected spoilage drain mock call: {other}"))),
                }
            }
        }

        let data = crate::rules::gamedata::bundled_space_age();
        let dir = std::env::temp_dir().join(format!(
            "fai-gleba-spoilage-drain-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "gleba");

        let rf_mod = ModuleRec {
            id: "p4:s11-rocket-fuel".into(),
            name: "rocket-fuel-from-jelly".into(),
            kind: "sa_biochamber".into(),
            x: 326,
            y: 26,
            width: 16,
            height: 12,
            entities: vec![
                Entity::new("biochamber", 328, 31, 3, 3, N).role("sa-biochamber"),
                Entity::new("heating-tower", 331, 26, 3, 3, N).role("spoilage"),
                Entity::new("fast-transport-belt", 329, 26, 1, 1, S).role("in"),
                Entity::new("fast-transport-belt", 329, 27, 1, 1, W).role("in"),
                Entity::new("fast-transport-belt", 329, 28, 1, 1, E).role("in"),
                Entity::new("fast-inserter", 330, 28, 1, 1, W).role("spoilage"),
                Entity::new("small-electric-pole", 332, 29, 1, 1, N).role("power"),
            ],
            ports: vec![
                Port { kind: "in".into(), name: "in_a".into(), items: vec!["bioflux".into()], x: 327, y: 26, d: S, rate: 0.2, split: Default::default(), external: false },
                Port { kind: "in".into(), name: "in_b".into(), items: vec!["jelly".into()], x: 329, y: 26, d: S, rate: 3.0, split: Default::default(), external: false },
            ],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        };
        let sulfur_mod = ModuleRec {
            id: "p4:s7-sulfur".into(),
            name: "biosulfur".into(),
            kind: "sa_biochamber".into(),
            x: 265,
            y: 26,
            width: 16,
            height: 12,
            entities: vec![
                Entity::new("biochamber", 267, 31, 3, 3, N).role("sa-biochamber"),
                Entity::new("heating-tower", 270, 26, 3, 3, N).role("spoilage"),
                Entity::new("fast-transport-belt", 268, 26, 1, 1, S).role("in"),
                Entity::new("fast-transport-belt", 268, 27, 1, 1, W).role("in"),
                Entity::new("fast-transport-belt", 268, 28, 1, 1, E).role("in"),
                Entity::new("fast-inserter", 269, 28, 1, 1, W).role("spoilage"),
                Entity::new("small-electric-pole", 271, 29, 1, 1, N).role("power"),
            ],
            ports: vec![
                Port { kind: "in".into(), name: "in_a".into(), items: vec!["spoilage".into()], x: 266, y: 26, d: S, rate: 2.5, split: Default::default(), external: false },
                Port { kind: "in".into(), name: "in_b".into(), items: vec!["bioflux".into()], x: 268, y: 26, d: S, rate: 0.5, split: Default::default(), external: false },
            ],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        };

        let mut bus = BusState::new(0, 0);
        bus.modules = vec![rf_mod, sulfur_mod];
        let mut tx = WorldTransaction::new("seed-gleba-spoilage-drain");
        tx.district_data_updates.insert(
            "bus-gleba-agriculture".into(),
            json!({"bus_state": serde_json::to_value(&bus).unwrap()}),
        );
        store.commit(&tx, Some("gleba")).unwrap();

        let bridge = Arc::new(DrainBridge {
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "gleba".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-gleba-agriculture".into()),
            None,
        );

        let (added1, warns1) = ensure_gleba_input_spoilage_drain_throughput(
            &ctx, "gleba", "bus-gleba-agriculture", &bus, BuildMode::Instant,
        )
        .unwrap();
        assert!(warns1.is_empty(), "unexpected drain retrofit warnings: {warns1:?}");
        assert_eq!(added1, 1, "must retrofit rocket-fuel-from-jelly and skip biosulfur");
        let built = bridge.built.lock().unwrap().clone();
        assert_eq!(built.len(), 1);
        let batch = &built[0];
        let bulks: Vec<_> = batch.iter().filter(|e| e["n"] == "bulk-inserter").collect();
        assert_eq!(bulks.len(), 2, "expected 2 bulk-inserter spoilage drains at (330,26) and (330,27), got {batch:?}");
        assert!(batch.iter().any(|e| e["n"] == "small-electric-pole"), "expected pole to cover (330,26)");

        // Pass 2: strictly idempotent (0 new builds).
        let (added2, warns2) = ensure_gleba_input_spoilage_drain_throughput(
            &ctx, "gleba", "bus-gleba-agriculture", &bus, BuildMode::Instant,
        )
        .unwrap();
        assert!(warns2.is_empty());
        assert_eq!(added2, 0);
        assert_eq!(bridge.built.lock().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_vulcanus_stone_lava_sink_routes_to_lava_shore_and_is_idempotent() {
        use super::ensure_vulcanus_stone_lava_sink;
        use crate::core::{Bridge, BuildMode, Error, Json, Result, Settings};
        use crate::geometry::bus_layout::{BusState, ModuleRec};
        use crate::geometry::templates::base::{Entity, Port, N, S, W};
        use crate::logistics::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{WorldStore, WorldTransaction};
        use std::sync::{Arc, Mutex, RwLock};

        struct LavaSinkBridge {
            built: Mutex<Vec<Vec<Json>>>,
            jobs: Mutex<Vec<Json>>,
        }
        impl Bridge for LavaSinkBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "export_prototypes" => match args["kind"].as_str() {
                        Some("recipes") => Ok(json!({
                            "fast-transport-belt": {"e": true},
                            "fast-underground-belt": {"e": true},
                            "fast-inserter": {"e": true},
                            "medium-electric-pole": {"e": true},
                            "small-electric-pole": {"e": true},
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
                        "auto_craft": false
                    })),
                    "generate_chunks" => Ok(json!({"ok": true, "requested": 0})),
                    "pole_networks" => Ok(json!({"networks": []})),
                    "scan_area" => {
                        let a = args["area"].as_array().unwrap();
                        let x0 = a[0][0].as_i64().unwrap();
                        let y0 = a[0][1].as_i64().unwrap();
                        let x1 = a[1][0].as_i64().unwrap();
                        let y1 = a[1][1].as_i64().unwrap();
                        let mut rows = Vec::with_capacity((y1 - y0).max(1) as usize);
                        assert!(
                            (x1 - x0) <= 320 && (y1 - y0) <= 320,
                            "scan_area must stay local (got {}x{} for ({x0},{y0})..({x1},{y1}))",
                            x1 - x0,
                            y1 - y0
                        );
                        for y in y0..y1 {
                            let mut row = String::with_capacity((x1 - x0).max(1) as usize);
                            for x in x0..x1 {
                                // Lava pool ~45 tiles south-east of the stone buffer at x >= 485, y >= -405.
                                let ch = if x >= 485 && y >= -405 { 'L' } else { '.' };
                                row.push(ch);
                            }
                            rows.push(row);
                        }
                        Ok(json!({"x0": x0, "y0": y0, "rows": rows}))
                    }
                    "check_placement" => {
                        let ents = args["entities"].as_array().cloned().unwrap_or_default();
                        Ok(json!({
                            "preflight": {
                                "conflict": 0,
                                "player_block": 0,
                                "self_block": 0,
                                "exists": 0,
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
                    "job_status" => {
                        let jobs = self.jobs.lock().unwrap();
                        if let Some(id) = args["id"].as_u64() {
                            Ok(jobs
                                .iter()
                                .find(|j| j["id"].as_u64() == Some(id))
                                .cloned()
                                .unwrap_or_else(|| json!({"id": id, "state": "gone"})))
                        } else {
                            Ok(json!(jobs.clone()))
                        }
                    }
                    other => Err(Error::Command(format!("unexpected lava sink mock call: {other}"))),
                }
            }
        }

        let data = crate::rules::gamedata::bundled_space_age();
        let dir = std::env::temp_dir().join(format!(
            "fai-vulcanus-lava-sink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "vulcanus");

        let mut buf_ents = Vec::new();
        for y in -428..=-421 {
            buf_ents.push(Entity::new("fast-transport-belt", 450, y, 1, 1, S).role("buffer"));
            buf_ents.push(Entity::new("fast-inserter", 451, y, 1, 1, W).role("buffer"));
            buf_ents.push(Entity::new("steel-chest", 452, y, 1, 1, N).role("buffer"));
        }
        buf_ents.push(Entity::new("medium-electric-pole", 453, -422, 1, 1, N).role("power"));

        let buf_mod = ModuleRec {
            id: "p7:s17-stone-buffer".into(),
            name: "buffer:stone".into(),
            kind: "byproduct_buffer".into(),
            x: 450,
            y: -428,
            width: 4,
            height: 8,
            entities: buf_ents,
            ports: vec![Port {
                kind: "in".into(),
                name: "in".into(),
                items: vec!["stone".into()],
                x: 450,
                y: -428,
                d: S,
                rate: 4.18,
                split: Default::default(),
                external: false,
            }],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        };
        let mut bus = BusState::new(320, -450);
        bus.belt = "fast-transport-belt".into();
        bus.pole = "medium-electric-pole".into();
        bus.modules = vec![buf_mod];
        // Add a distant unrelated pole to verify anchor filtering keeps scan_area local.
        bus.poles.push(Entity::new("medium-electric-pole", -400, 300, 1, 1, N).role("power"));
        let mut tx = WorldTransaction::new("seed-vulcanus-stone-buffer");
        tx.district_data_updates.insert(
            "bus-vulcanus-science".into(),
            json!({"bus_state": serde_json::to_value(&bus).unwrap()}),
        );
        store.commit(&tx, Some("vulcanus")).unwrap();

        let bridge = Arc::new(LavaSinkBridge {
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "vulcanus".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-vulcanus-science".into()),
            None,
        );

        let (added1, warns1) = ensure_vulcanus_stone_lava_sink(
            &ctx, "vulcanus", "bus-vulcanus-science", &bus, BuildMode::Instant,
        )
        .unwrap();
        assert!(warns1.is_empty(), "unexpected lava sink warnings: {warns1:?}");
        assert_eq!(added1, 1, "must retrofit vulcanus stone buffer with lava sink");
        let built = bridge.built.lock().unwrap().clone();
        assert_eq!(built.len(), 1);
        let batch = &built[0];
        let inserters: Vec<_> = batch.iter().filter(|e| e["n"] == "fast-inserter").collect();
        assert_eq!(inserters.len(), 2, "expected 2 parallel shore inserters dumping into lava, got {batch:?}");
        let poles: Vec<_> = batch.iter().filter(|e| e["n"] == "medium-electric-pole").collect();
        assert!(poles.len() >= 4, "expected chained medium-electric-poles spanning 45-tile lava sink, got {}", poles.len());

        // Pass 2: strictly idempotent (0 new builds).
        let (added2, warns2) = ensure_vulcanus_stone_lava_sink(
            &ctx, "vulcanus", "bus-vulcanus-science", &bus, BuildMode::Instant,
        )
        .unwrap();
        assert!(warns2.is_empty());
        assert_eq!(added2, 0);
        assert_eq!(bridge.built.lock().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn depot_link_conflict_tiles_blocks_cliff_entity_and_ignores_fillable_water() {
        let cand = vec![
            Entity::new(ROBOPORT, 4343, -229, 4, 4, 0).role("robonet"),
            Entity::new(ROBOPORT, 4151, -209, 4, 4, 0).role("robonet"),
        ];
        let probe = json!({
            "preflight": {"ok": 0, "exists": 0, "conflict": 2},
            "conflicts": [
                {"i": 1, "name": "roboport", "x": 4345, "y": -227, "reason": "cliff", "at": {"x": 4342.0, "y": -225.5}},
                {"i": 2, "name": "roboport", "x": 4153, "y": -207, "reason": "water"}
            ]
        });
        let with_fill = super::depot_link_conflict_tiles(&cand, &probe, true);
        assert!(with_fill.contains(&(4343, -229)));
        assert!(with_fill.contains(&(4342, -226)));
        assert!(!with_fill.contains(&(4151, -209)));

        let dry = super::depot_link_conflict_tiles(&cand, &probe, false);
        assert!(dry.contains(&(4343, -229)));
        assert!(dry.contains(&(4151, -209)));
    }

    #[test]
    fn ensure_source_silo_logistic_robots_replenishes_depleted_fulgora_and_skips_healthy_or_empty_home() {
        use super::ensure_source_silo_logistic_robots;
        use crate::core::{Bridge, Error, Json, Result, Settings};
        use crate::logistics::LogisticsContext;
        use crate::perception::PerceptionEngine;
        use crate::rules::{gamedata::bundled_space_age, TechState};
        use crate::world::{AssetRecord, WorldStore, WorldTransaction};
        use std::sync::{Arc, Mutex, RwLock};

        struct RobotReplenishBridge {
            fg_robots: Mutex<i64>,
            nau_stock: Mutex<i64>,
            landing_reqs: Mutex<Vec<Json>>,
        }
        impl Bridge for RobotReplenishBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "platform_network" => {
                        let surf = args["surface"].as_str().unwrap_or("");
                        if surf == "fulgora" {
                            let r = *self.fg_robots.lock().unwrap();
                            Ok(json!([{"x": 383.0, "y": 46.0, "robots": r, "idle": r, "cells": 8, "roboports": 8, "load_distance": 154.0, "robot_speed": 0.05, "robot_cargo": 1, "items": {"electromagnetic-science-pack": 771}}]))
                        } else if surf == "nauvis" {
                            let stock = *self.nau_stock.lock().unwrap();
                            Ok(json!([
                                {"x": 296.0, "y": -232.0, "robots": 20, "idle": 20, "cells": 22, "items": {}},
                                {"x": 3233.0, "y": -233.0, "robots": 20, "idle": 20, "cells": 3, "items": {"logistic-robot": stock}}
                            ]))
                        } else {
                            Ok(json!([]))
                        }
                    }
                    "source_robot_feeder" => Ok(json!({
                        "ok": true, "changed": 1, "found": 1, "target_robots": args["target_robots"],
                        "feeders": [{"x": 268.5, "y": 180.5, "old_limit": 20, "new_limit": args["target_robots"]}],
                    })),
                    "landing_pads" => Ok(json!({"pads": [{"x": 270.0, "y": 186.0, "ai": true}]})),
                    "landing_request" => {
                        self.landing_reqs.lock().unwrap().push(args);
                        Ok(json!({"pads": [{"x": 270.0, "y": 186.0, "ai": true}]}))
                    }
                    other => Err(Error::Command(format!("unexpected cmd: {other}"))),
                }
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "fai_silo_robot_replenish_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mk_asset = |id: &str, name: &str, x: i64, y: i64, w: i64, h: i64, dist: &str| AssetRecord {
            asset_id: id.into(),
            name: name.into(),
            x,
            y,
            w,
            h,
            owner: "ai".into(),
            district_id: dist.into(),
            module_id: "silo".into(),
            tier: String::new(),
            modules: Vec::new(),
            meter_config: None,
            tap_authorized: false,
        };
        let store = WorldStore::new(&dir, "fulgora");
        store
            .commit(
                &WorldTransaction {
                    upsert_assets: vec![mk_asset("fg-rp-silo", "roboport", 381, 44, 4, 4, "bus-fulgora-launch")],
                    ..Default::default()
                },
                Some("fulgora"),
            )
            .unwrap();
        store
            .commit(
                &WorldTransaction {
                    upsert_assets: vec![
                        mk_asset("nau-silo", "rocket-silo", 3242, -237, 9, 9, "bus-nauvis-orbit"),
                        mk_asset("nau-rp", "roboport", 3231, -235, 4, 4, "bus-nauvis-orbit"),
                    ],
                    ..Default::default()
                },
                Some("nauvis"),
            )
            .unwrap();

        let bridge = Arc::new(RobotReplenishBridge {
            fg_robots: Mutex::new(0),
            nau_stock: Mutex::new(50),
            landing_reqs: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            state_file: dir.join("world_state.json"),
            surface: "fulgora".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store), None, None);

        let route_items: std::collections::BTreeMap<String, i64> =
            [("electromagnetic-science-pack".to_string(), 500), ("holmium-plate".to_string(), 200)]
                .into_iter()
                .collect();
        // Case 1: far Fulgora silo network depleted (0 robots) -> demand-based target capped by one robot rocket (50).
        let (rep, summary, warns) = ensure_source_silo_logistic_robots(
            &ctx,
            "fulgora",
            "nauvis",
            &[vec![389.5, 46.5]],
            &route_items,
        )
        .unwrap();
        assert_eq!(rep, 50);
        assert_eq!(summary.as_ref().unwrap()["replenish"], 50);
        assert!(summary.as_ref().unwrap()["target_robots"].as_i64().unwrap() > 50);
        assert_eq!(
            summary.as_ref().unwrap()["feeder"]["feeders"][0]["new_limit"],
            summary.as_ref().unwrap()["target_robots"]
        );
        assert_eq!(warns.len(), 1);
        let lreqs = bridge.landing_reqs.lock().unwrap().clone();
        assert_eq!(lreqs.len(), 1);
        assert_eq!(lreqs[0]["surface"], "fulgora");
        assert_eq!(lreqs[0]["items"]["logistic-robot"], 50);

        // Case 2: source robot fleet at/above demand target -> healthy, no landing_request call.
        *bridge.fg_robots.lock().unwrap() = 500;
        let (rep2, summary2, warns2) = ensure_source_silo_logistic_robots(
            &ctx,
            "fulgora",
            "nauvis",
            &[vec![389.5, 46.5]],
            &route_items,
        )
        .unwrap();
        assert_eq!(rep2, 0);
        assert_eq!(summary2.as_ref().unwrap()["needed"], false);
        assert!(warns2.is_empty());
        assert_eq!(bridge.landing_reqs.lock().unwrap().len(), 1);

        // Case 3: source depleted (0 robots), Nauvis stock empty (0) -> replenish 0 with warning (no deadlock).
        *bridge.fg_robots.lock().unwrap() = 0;
        *bridge.nau_stock.lock().unwrap() = 0;
        let (rep3, summary3, warns3) = ensure_source_silo_logistic_robots(
            &ctx,
            "fulgora",
            "nauvis",
            &[vec![389.5, 46.5]],
            &route_items,
        )
        .unwrap();
        assert_eq!(rep3, 0);
        assert_eq!(summary3.as_ref().unwrap()["home_available"], 0);
        assert_eq!(summary3.as_ref().unwrap()["reason"], "home_robots_below_min");
        assert_eq!(summary3.as_ref().unwrap()["min_home_robots"], 5);
        assert_eq!(warns3.len(), 1);
        assert_eq!(bridge.landing_reqs.lock().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    mod silo_hub_supply_tests {
        use super::super::{ensure_prepare_departure_silo_hub_supply, ROBOPORT};
        use crate::core::{Bridge, Error, Json, JsonExt, Result, Settings};
        use crate::geometry::bus_layout::BusManager;
        use crate::geometry::templates::production;
        use crate::logistics::LogisticsContext;
        use crate::perception::PerceptionEngine;
        use crate::rules::{gamedata::bundled_space_age, TechState};
        use crate::world::{Plan, PlanStep, WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use serde_json::json;
        use std::collections::BTreeMap;
        use std::path::PathBuf;
        use std::sync::{Arc, Mutex, RwLock};

        struct SiloHubMockBridge {
            calls: Mutex<Vec<(String, Json)>>,
            jobs: Mutex<Vec<Json>>,
            silo_a: (f64, f64),
            silo_b: (f64, f64),
            items_a: BTreeMap<String, i64>,
            items_b: BTreeMap<String, i64>,
            full_output: bool,
        }

        impl Bridge for SiloHubMockBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                self.calls.lock().unwrap().push((cmd.to_string(), args.clone()));
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 100})),
                    "export_prototypes" => Ok(json!({})),
                    "set_config" => Ok(json!({"ok": true})),
                    "get_config" => Ok(json!({
                        "human_margin": 2,
                        "build_mode": "instant",
                        "build_mode_from_game": true,
                        "free_materials": false,
                        "auto_craft": false
                    })),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "enemy_bases" => Ok(json!({"bases": [], "demolishers": []})),
                    "enemy_mode" => Ok(json!({"no_enemies": true})),
                    "job_status" => {
                        let jobs = self.jobs.lock().unwrap();
                        if let Some(id) = args["id"].as_u64() {
                            Ok(jobs
                                .iter()
                                .find(|j| j["id"].as_u64() == Some(id))
                                .cloned()
                                .unwrap_or_else(|| json!({"id": id, "state": "gone"})))
                        } else {
                            Ok(json!(jobs.clone()))
                        }
                    }
                    "check_placement" => {
                        let n = args.list_of("entities").len();
                        Ok(json!({
                            "preflight": {"conflict": 0, "exists": 0, "ok": n},
                            "conflicts": []
                        }))
                    }
                    "build" => {
                        let mut jobs = self.jobs.lock().unwrap();
                        let jid = (jobs.len() + 1) as u64;
                        let n = args.list_of("entities").len();
                        jobs.push(json!({
                            "id": jid,
                            "label": args["label"],
                            "state": "done",
                            "placed": n,
                            "built": n,
                            "failed": 0
                        }));
                        Ok(json!({
                            "ok": true,
                            "accepted": true,
                            "job": jid,
                            "state": "done",
                            "placed": n,
                            "built": n
                        }))
                    }
                    "pole_networks" => {
                        Ok(json!({"networks": [{"id": 1, "gen_ready": 1, "poles": []}]}))
                    }
                    "scan_area" => {
                        let a = args["area"].as_array().unwrap();
                        let x0 = a[0][0].as_i64().unwrap();
                        let y0 = a[0][1].as_i64().unwrap();
                        let x1 = a[1][0].as_i64().unwrap();
                        let y1 = a[1][1].as_i64().unwrap();
                        let w = (x1 - x0).max(1) as usize;
                        let h = (y1 - y0).max(1) as usize;
                        let row = ".".repeat(w);
                        Ok(json!({"x0": x0, "y0": y0, "rows": vec![row; h]}))
                    }
                    "platform_status" => Ok(json!({
                        "exists": true,
                        "hub": true,
                        "ai_owned": true,
                        "index": 1,
                        "layout": "inner_freighter",
                        "stores_planet": "nauvis",
                        "location": "nauvis",
                        "connection": null,
                        "hub_items": {},
                        "silos": [
                            {
                                "x": self.silo_a.0,
                                "y": self.silo_a.1,
                                "status": "rocket_ready",
                                "logistic_coverage": true
                            },
                            {
                                "x": self.silo_b.0,
                                "y": self.silo_b.1,
                                "status": "rocket_ready",
                                "logistic_coverage": true
                            }
                        ]
                    })),
                    "platform_network" => {
                        let pts = args.list_of("roboports");
                        let mut sx = 0.0;
                        let mut sy = 0.0;
                        let mut n = 0usize;
                        for p in pts {
                            if let (Some(x), Some(y)) = (p[0].as_f64(), p[1].as_f64()) {
                                sx += x;
                                sy += y;
                                n += 1;
                            }
                        }
                        let (qx, qy) = if n > 0 {
                            (sx / n as f64, sy / n as f64)
                        } else {
                            (self.silo_a.0, self.silo_a.1)
                        };
                        let near_a = (qx - self.silo_a.0).hypot(qy - self.silo_a.1)
                            <= (qx - self.silo_b.0).hypot(qy - self.silo_b.1);
                        let items = if near_a { &self.items_a } else { &self.items_b };
                        Ok(json!([{
                            "x": qx,
                            "y": qy,
                            "robots": 50,
                            "idle": 50,
                            "items": items,
                            "cells": 1
                        }]))
                    }
                    "platform_requests" => {
                        Ok(json!({"ok": true, "count": 1, "silos": {"updated": 1}}))
                    }
                    "machine_flow" => {
                        let boxes = args.list_of("boxes");
                        let out: Vec<Json> = boxes
                            .iter()
                            .map(|b| {
                                let x0 = b[0].as_f64().unwrap_or(0.0);
                                let rate = if x0 > 500.0 { 0.06666666666666667 } else { 0.1 };
                                if self.full_output {
                                    json!({
                                        "firearm-magazine": {
                                            "cap": rate, "w": 0.0, "b": rate,
                                            "s": 0.0, "o": 0.0, "n": 1
                                        }
                                    })
                                } else {
                                    json!({})
                                }
                            })
                            .collect();
                        Ok(json!({"boxes": out}))
                    }
                    "landing_pads" => Ok(json!({"pads": []})),
                    "landing_request" => Ok(json!({"ok": true, "pads": []})),
                    "platform_schedule" => {
                        Ok(json!({"ok": true, "records_set": 0, "paused": false}))
                    }
                    other => Err(Error::Command(format!(
                        "unexpected silo hub mock call: {other}"
                    ))),
                }
            }
        }

        struct SiloHubFixture {
            dir: PathBuf,
            store: Arc<WorldStore>,
            bridge: Arc<SiloHubMockBridge>,
            ctx: LogisticsContext,
            silo_a: (f64, f64),
            silo_b: (f64, f64),
        }

        impl Drop for SiloHubFixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        fn fixture(
            demand: f64,
            items_a: BTreeMap<String, i64>,
            items_b: BTreeMap<String, i64>,
        ) -> SiloHubFixture {
            let data = bundled_space_age();
            let dir = std::env::temp_dir().join(format!(
                "fai-silo-hub-supply-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let store = WorldStore::new(&dir, "nauvis");

            let items = vec!["firearm-magazine".to_string()];
            let supply = IndexMap::from([("firearm-magazine".to_string(), 5.0)]);
            let mut bus_a = BusManager::create(
                0,
                0,
                &items,
                "transport-belt",
                6,
                4,
                "medium-electric-pole",
                &supply,
                data.clone(),
                true,
            )
            .unwrap();
            if demand != 0.0 {
                bus_a.state.lanes[0].demand = demand;
            }
            let silo_lay = production::layout(
                "silo",
                &json!({
                    "items": ["low-density-structure", "processing-unit", "rocket-fuel"],
                    "recipe": "rocket-part",
                    "roboport": true,
                    "belt": "transport-belt",
                    "inserter": "fast-inserter",
                    "pole": "medium-electric-pole"
                }),
                &data,
            )
            .unwrap();
            bus_a
                .add_module(&silo_lay, Some("a:silo"), "silo", Some(0))
                .unwrap();
            let silo_a_ent = bus_a
                .state
                .module("a:silo")
                .unwrap()
                .entities
                .iter()
                .find(|e| e.name == "rocket-silo")
                .expect("silo A entity");
            let silo_a = silo_a_ent.center();
            assert!(
                bus_a
                    .state
                    .module("a:silo")
                    .unwrap()
                    .entities
                    .iter()
                    .any(|e| e.name == ROBOPORT),
                "silo A module must contain its roboport"
            );

            let empty_items: Vec<String> = Vec::new();
            let empty_supply: IndexMap<String, f64> = IndexMap::new();
            let mut bus_b = BusManager::create(
                1000,
                0,
                &empty_items,
                "transport-belt",
                6,
                4,
                "medium-electric-pole",
                &empty_supply,
                data.clone(),
                true,
            )
            .unwrap();
            bus_b
                .add_module(&silo_lay, Some("b:silo"), "silo", Some(1000))
                .unwrap();
            let silo_b_ent = bus_b
                .state
                .module("b:silo")
                .unwrap()
                .entities
                .iter()
                .find(|e| e.name == "rocket-silo")
                .expect("silo B entity");
            let silo_b = silo_b_ent.center();
            assert!(
                bus_b
                    .state
                    .module("b:silo")
                    .unwrap()
                    .entities
                    .iter()
                    .any(|e| e.name == ROBOPORT),
                "silo B module must contain its roboport"
            );
            assert!(
                (silo_a.0 - silo_b.0).abs().max((silo_a.1 - silo_b.1).abs()) > 48.0,
                "home silos must be in separate roboport networks"
            );

            let mut tx = WorldTransaction::new("seed-silo-hub-supply");
            tx.district_data_updates.insert(
                "bus-a".into(),
                json!({"bus_state": serde_json::to_value(&bus_a.state).unwrap()}),
            );
            tx.district_data_updates.insert(
                "bus-b".into(),
                json!({"bus_state": serde_json::to_value(&bus_b.state).unwrap()}),
            );
            store.commit(&tx, Some("nauvis")).unwrap();

            let bridge = Arc::new(SiloHubMockBridge {
                calls: Mutex::new(Vec::new()),
                jobs: Mutex::new(Vec::new()),
                silo_a,
                silo_b,
                items_a,
                items_b,
                full_output: false,
            });
            let settings = Arc::new(RwLock::new(Settings {
                surface: "nauvis".into(),
                ..Default::default()
            }));
            let perception = Arc::new(PerceptionEngine::new(
                settings.clone(),
                bridge.clone(),
                Some(data),
                Some(TechState::everything()),
            ));
            let ctx = LogisticsContext::new(
                settings,
                perception,
                Some(store.clone()),
                Some("bus-a".into()),
                None,
            );
            SiloHubFixture {
                dir,
                store,
                bridge,
                ctx,
                silo_a,
                silo_b,
            }
        }

        fn measured_fixture() -> SiloHubFixture {
            let data = bundled_space_age();
            let dir = std::env::temp_dir().join(format!(
                "fai-silo-hub-measured-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let store = WorldStore::new(&dir, "nauvis");
            let producer = |rate: f64| {
                production::layout(
                    "module",
                    &json!({
                        "product": "firearm-magazine",
                        "rate": rate,
                        "stages": [{
                            "west": "firearm-magazine",
                            "east": null,
                            "n_west": 1,
                            "n_east": 0
                        }],
                        "x_items": ["iron-plate"],
                        "y_items": [],
                        "x_rates": {"iron-plate": rate * 4.0},
                        "y_rates": {},
                        "assembler": "assembling-machine-2",
                        "long_inserter": "fast-inserter",
                        "out_inserter": "fast-inserter",
                        "modules": {},
                        "beacons": false,
                        "beacon_modules": [],
                        "belt": "transport-belt",
                        "inserter": "fast-inserter",
                        "pole": "medium-electric-pole"
                    }),
                    &data,
                )
                .unwrap()
            };
            let silo_lay = production::layout(
                "silo",
                &json!({
                    "items": ["low-density-structure", "processing-unit", "rocket-fuel"],
                    "recipe": "rocket-part",
                    "roboport": true,
                    "belt": "transport-belt",
                    "inserter": "fast-inserter",
                    "pole": "medium-electric-pole"
                }),
                &data,
            )
            .unwrap();

            let mut bus_a = BusManager::create(
                -61,
                -144,
                &["iron-plate".to_string()],
                "transport-belt",
                6,
                4,
                "medium-electric-pole",
                &IndexMap::from([("iron-plate".to_string(), 2.0)]),
                data.clone(),
                true,
            )
            .unwrap();
            bus_a
                .add_module(&producer(0.1), Some("p7:s21-firearm-magazine"), "module", Some(132))
                .unwrap();
            bus_a
                .add_module(&silo_lay, Some("p8:s33-silo"), "silo", Some(289))
                .unwrap();
            let lane_a = bus_a
                .state
                .lanes
                .iter_mut()
                .find(|l| l.item == "firearm-magazine" && !l.has_key())
                .expect("military magazine lane");
            lane_a.supply = 0.1;
            lane_a.demand = 0.1;
            bus_a.state.end_x = 262;
            let silo_a = bus_a
                .state
                .module("p8:s33-silo")
                .unwrap()
                .entities
                .iter()
                .find(|e| e.name == "rocket-silo")
                .expect("silo A entity")
                .center();

            let supply_b = IndexMap::from([
                ("iron-plate".to_string(), 2.0),
                ("firearm-magazine".to_string(), 0.0),
            ]);
            let items_b = vec![
                "iron-plate".to_string(),
                "firearm-magazine".to_string(),
                "firearm-magazine".to_string(),
            ];
            let mut bus_b = BusManager::create(
                3000,
                -244,
                &items_b,
                "transport-belt",
                6,
                4,
                "medium-electric-pole",
                &supply_b,
                data.clone(),
                true,
            )
            .unwrap();
            bus_b.state.lanes[1].key = Some("p18:platform:firearm-magazine".into());
            bus_b.state.lanes[1].supply = 1.4444444444444444;
            bus_b.state.lanes[1].demand = 1.4444444444444444;
            bus_b.state.lanes[2].supply = 0.0;
            bus_b.state.lanes[2].demand = 0.0;
            bus_b
                .add_module(&silo_lay, Some("p18:s81-silo"), "silo", Some(3240))
                .unwrap();
            bus_b
                .add_module(&producer(0.06666666666666667), Some("p20:s1-firearm-magazine"), "module", Some(3271))
                .unwrap();
            let lane_b = bus_b
                .state
                .lanes
                .iter_mut()
                .filter(|l| l.item == "firearm-magazine" && !l.has_key())
                .last()
                .expect("orbit unkeyed magazine lane");
            lane_b.supply = 0.06666666666666667;
            lane_b.demand = 0.06666666666666667;
            bus_b.state.end_x = 3400;
            let silo_b = bus_b
                .state
                .module("p18:s81-silo")
                .unwrap()
                .entities
                .iter()
                .find(|e| e.name == "rocket-silo")
                .expect("silo B entity")
                .center();
            assert!(
                (silo_a.0 - silo_b.0).abs().max((silo_a.1 - silo_b.1).abs()) > 400.0,
                "regression silos must be far apart: {silo_a:?} {silo_b:?}"
            );

            let mut tx = WorldTransaction::new("seed-silo-hub-measured");
            tx.district_data_updates.insert(
                "bus-nauvis-military".into(),
                json!({"bus_state": serde_json::to_value(&bus_a.state).unwrap()}),
            );
            tx.district_data_updates.insert(
                "bus-nauvis-orbit".into(),
                json!({"bus_state": serde_json::to_value(&bus_b.state).unwrap()}),
            );
            store.commit(&tx, Some("nauvis")).unwrap();
            let bridge = Arc::new(SiloHubMockBridge {
                calls: Mutex::new(Vec::new()),
                jobs: Mutex::new(Vec::new()),
                silo_a,
                silo_b,
                items_a: BTreeMap::from([
                    ("firearm-magazine".to_string(), 0),
                    ("repair-pack".to_string(), 200),
                ]),
                items_b: BTreeMap::from([
                    ("firearm-magazine".to_string(), 2000),
                    ("repair-pack".to_string(), 200),
                ]),
                full_output: true,
            });
            let settings = Arc::new(RwLock::new(Settings {
                surface: "nauvis".into(),
                ..Default::default()
            }));
            let perception = Arc::new(PerceptionEngine::new(
                settings.clone(),
                bridge.clone(),
                Some(data),
                Some(TechState::everything()),
            ));
            let ctx = LogisticsContext::new(
                settings,
                perception,
                Some(store.clone()),
                Some("bus-nauvis-military".into()),
                None,
            );
            SiloHubFixture {
                dir,
                store,
                bridge,
                ctx,
                silo_a,
                silo_b,
            }
        }

        #[test]
        fn measured_full_output_military_lane_feeds_silo_a_not_keyed_orbit_lane() {
            let fx = measured_fixture();
            let mut result = prepare_result();
            ensure_prepare_departure_silo_hub_supply(&fx.ctx, "Test freighter", &mut result);
            let report = result["departure"]["silo_hub_supply"].clone();
            assert_eq!(report["ok"], true, "report: {report}");
            let built = report["built"].as_array().unwrap();
            assert_eq!(built.len(), 1, "built: {built:?} report: {report}");
            assert_eq!(built[0]["item"], "firearm-magazine");
            assert_eq!(built[0]["source"]["district"], "bus-nauvis-military");
            assert!((built[0]["source"]["rate"].as_f64().unwrap() - 0.1).abs() < 1e-6);
            let pos = built[0]["silo"].as_array().unwrap();
            assert!((pos[0].as_f64().unwrap() - fx.silo_a.0).abs() < 1e-6);
            assert!((pos[1].as_f64().unwrap() - fx.silo_a.1).abs() < 1e-6);
            let plans = fx.store.plans(Some("nauvis")).unwrap();
            let hub: Vec<_> = plans
                .values()
                .filter(|r| r.product == "silo-hub-supply")
                .collect();
            assert_eq!(hub.len(), 1, "exactly one supply plan");
            assert_eq!(hub[0].plan.district_id, "bus-nauvis-military");
            let export = hub[0].plan.step("export").unwrap();
            assert_eq!(export.params["item"], "firearm-magazine");
            assert_eq!(export.params["_tap_priority"], "old");
            let raw = fx
                .store
                .with_snapshot(Some("nauvis"), |snap| {
                    snap.district_data
                        .get("bus-nauvis-military")
                        .and_then(|b| b.get("bus_state"))
                        .cloned()
                })
                .unwrap()
                .expect("military bus state");
            let bus = BusManager::from_value(&raw, bundled_space_age()).unwrap();
            let export_id = format!("{}:export", hub[0].plan_id);
            assert_eq!(
                bus.state
                    .modules
                    .iter()
                    .find(|m| m.id == export_id)
                    .and_then(|m| m.info.get("tap_priority"))
                    .and_then(Json::as_str),
                Some("old")
            );
            let layout = bus.full_layout().unwrap();
            assert!(
                layout.entities.iter().any(|e| e.role == "bus-tap"
                    && e.name.contains("splitter")
                    && e.out_prio.as_deref() == Some("left")),
                "silo hub tap must prioritize the old lane (left output)"
            );
            let flow_calls = fx
                .bridge
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(c, _)| c == "machine_flow")
                .count();
            assert!(flow_calls >= 1, "measured surplus must query machine_flow");
        }

        fn prepare_result() -> Json {
            json!({
                "stage": "prepare_departure",
                "departure": {
                    "ready": false,
                    "reason": "awaiting_hub_stores",
                    "missing": {
                        "firearm-magazine": {"have": 0, "need": 1600, "target": 1600}
                    }
                }
            })
        }

        #[test]
        fn prepare_departure_silo_hub_supply_also_works_for_ammo_low_timeout() {
            let fx = fixture(
                0.0,
                BTreeMap::from([
                    ("firearm-magazine".to_string(), 0),
                    ("repair-pack".to_string(), 200),
                ]),
                BTreeMap::from([
                    ("firearm-magazine".to_string(), 2000),
                    ("repair-pack".to_string(), 200),
                ]),
            );
            let mut result = prepare_result();
            result["departure"]["reason"] = json!("ammo_low");
            result["departure"]["timed_out"] = json!(true);
            ensure_prepare_departure_silo_hub_supply(&fx.ctx, "Test freighter", &mut result);
            let report = result["departure"]["silo_hub_supply"].clone();
            assert_eq!(report["ok"], true, "report: {report}");
            let built = report["built"].as_array().unwrap();
            assert_eq!(built.len(), 1, "built: {built:?}");
            assert_eq!(built[0]["item"], "firearm-magazine");
        }

        #[test]
        fn prepare_departure_silo_hub_supply_builds_from_surplus_source_silo_only() {
            let fx = fixture(
                0.0,
                BTreeMap::from([
                    ("firearm-magazine".to_string(), 0),
                    ("repair-pack".to_string(), 200),
                ]),
                BTreeMap::from([
                    ("firearm-magazine".to_string(), 2000),
                    ("repair-pack".to_string(), 200),
                ]),
            );
            let mut result = prepare_result();
            ensure_prepare_departure_silo_hub_supply(&fx.ctx, "Test freighter", &mut result);
            let report = result["departure"]["silo_hub_supply"].clone();
            assert_eq!(report["ok"], true, "report: {report}");
            let built = report["built"].as_array().unwrap();
            assert_eq!(built.len(), 1, "built: {built:?}");
            assert_eq!(built[0]["item"], "firearm-magazine");
            let pos = built[0]["silo"].as_array().unwrap();
            assert!((pos[0].as_f64().unwrap() - fx.silo_a.0).abs() < 1e-6);
            assert!((pos[1].as_f64().unwrap() - fx.silo_a.1).abs() < 1e-6);

            let plans = fx.store.plans(Some("nauvis")).unwrap();
            let hub_plans: Vec<_> = plans
                .values()
                .filter(|r| r.product == "silo-hub-supply")
                .collect();
            assert_eq!(hub_plans.len(), 1, "expected exactly one silo-hub-supply plan");
            assert_eq!(hub_plans[0].status, "done");
            assert_eq!(hub_plans[0].plan.district_id, "bus-a");
            assert_eq!(built[0]["plan"], hub_plans[0].plan_id);
            let relay = hub_plans[0].plan.step("relay").expect("relay step");
            let rp = relay.params["_relay_roboport"].as_array().unwrap();
            let rx = rp[0].as_f64().unwrap();
            let ry = rp[1].as_f64().unwrap();
            let da = (rx - fx.silo_a.0).hypot(ry - fx.silo_a.1);
            let db = (rx - fx.silo_b.0).hypot(ry - fx.silo_b.1);
            assert!(da < 48.0, "relay must target silo A, dist={da}");
            assert!(db > 48.0 && da < db, "silo-hub plan must not target silo B");
            assert!(
                fx.bridge
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(c, _)| c == "platform_network"),
                "expected platform_network query"
            );

            // Planned/built ledger state counts as supplied even if the chest is
            // momentarily empty, so the next departure poll does not build again.
            let mut again = prepare_result();
            ensure_prepare_departure_silo_hub_supply(&fx.ctx, "Test freighter", &mut again);
            let report_again = again["departure"]["silo_hub_supply"].clone();
            assert_eq!(report_again["ok"], true, "report: {report_again}");
            assert!(
                report_again["built"].as_array().unwrap().is_empty(),
                "built again: {report_again}"
            );
            assert!(
                report_again["supplied"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["item"] == "firearm-magazine" && r["via"] == "state"),
                "expected built state to count as supplied: {report_again}"
            );
            let plans_again = fx.store.plans(Some("nauvis")).unwrap();
            assert_eq!(
                plans_again
                    .values()
                    .filter(|r| r.product == "silo-hub-supply")
                    .count(),
                1
            );
        }

        #[test]
        fn prepare_departure_silo_hub_supply_skips_when_both_networks_stocked() {
            let stocked = BTreeMap::from([
                ("firearm-magazine".to_string(), 2000),
                ("repair-pack".to_string(), 200),
            ]);
            let fx = fixture(0.0, stocked.clone(), stocked);
            let mut result = prepare_result();
            ensure_prepare_departure_silo_hub_supply(&fx.ctx, "Test freighter", &mut result);
            let report = result["departure"]["silo_hub_supply"].clone();
            assert_eq!(report["ok"], true, "report: {report}");
            assert!(report["built"].as_array().unwrap().is_empty(), "built: {report}");
            assert!(report["missing"].as_array().unwrap().is_empty(), "missing: {report}");
            let plans = fx.store.plans(Some("nauvis")).unwrap();
            assert!(
                plans.values().all(|r| r.product != "silo-hub-supply"),
                "no silo-hub-supply plan should be built when networks are stocked"
            );
        }

        #[test]
        fn prepare_departure_silo_hub_supply_skips_no_surplus_and_cools_down() {
            let fx = fixture(
                5.0,
                BTreeMap::from([
                    ("firearm-magazine".to_string(), 0),
                    ("repair-pack".to_string(), 200),
                ]),
                BTreeMap::from([
                    ("firearm-magazine".to_string(), 2000),
                    ("repair-pack".to_string(), 200),
                ]),
            );
            let mut result = prepare_result();
            ensure_prepare_departure_silo_hub_supply(&fx.ctx, "Test freighter", &mut result);
            let report = result["departure"]["silo_hub_supply"].clone();
            assert_eq!(report["ok"], true, "report: {report}");
            assert!(report["built"].as_array().unwrap().is_empty(), "built: {report}");
            let skipped = report["skipped"].as_array().unwrap();
            assert!(
                skipped.iter().any(|r| r["reason"] == "no_surplus"),
                "expected no_surplus skip, got {skipped:?}"
            );
            let plans = fx.store.plans(Some("nauvis")).unwrap();
            assert!(plans.values().all(|r| r.product != "silo-hub-supply"));

            let saved = fx
                .store
                .with_snapshot(Some("nauvis"), |snap| {
                    snap.district_data.get("_silo_hub_supply").cloned()
                })
                .unwrap()
                .expect("silo hub state should be saved");
            let entries = saved["entries"].as_object().unwrap();
            let (key, entry) = entries
                .iter()
                .find(|(k, _)| k.ends_with("|firearm-magazine"))
                .expect("missing firearm-magazine cooldown entry");
            assert!(key.starts_with(silo_key_for(fx.silo_a).as_str()));
            assert_eq!(entry["status"], "failed");
            assert_eq!(entry["reason"], "no_surplus");
            assert!(entry["retry_after"].as_u64().unwrap() > entry["at"].as_u64().unwrap());

            let mut result2 = prepare_result();
            ensure_prepare_departure_silo_hub_supply(&fx.ctx, "Test freighter", &mut result2);
            let report2 = result2["departure"]["silo_hub_supply"].clone();
            assert_eq!(report2["ok"], true, "report2: {report2}");
            assert!(report2["built"].as_array().unwrap().is_empty());
            let skipped2 = report2["skipped"].as_array().unwrap();
            assert!(
                skipped2
                    .iter()
                    .any(|r| r["reason"] == "no_surplus" && r["cooldown"] == true),
                "expected cooldown skip, got {skipped2:?}"
            );
            let plans2 = fx.store.plans(Some("nauvis")).unwrap();
            assert!(plans2.values().all(|r| r.product != "silo-hub-supply"));
        }

        #[test]
        fn pending_state_resolves_next_call_instead_of_counting_supplied_forever() {
            let fx = fixture(
                0.0,
                BTreeMap::from([
                    ("firearm-magazine".to_string(), 0),
                    ("repair-pack".to_string(), 200),
                ]),
                BTreeMap::from([
                    ("firearm-magazine".to_string(), 2000),
                    ("repair-pack".to_string(), 200),
                ]),
            );
            let plan_id = "p-silo-pending-resume";
            let mut plan = Plan::new(plan_id, "silo-hub-supply", 0.0);
            let mut step = PlanStep::new("export", "bus_export", "stub completed export");
            step.status = "done".into();
            plan.steps.push(step);
            fx.store.save_plan(&plan, Some("nauvis"), "pending").unwrap();
            let key = format!("{}|firearm-magazine", silo_key_for(fx.silo_a));
            let mut entries = crate::core::Map::new();
            entries.insert(
                key.clone(),
                json!({
                    "status": "pending",
                    "plan": plan_id,
                    "item": "firearm-magazine",
                    "silo": [fx.silo_a.0, fx.silo_a.1],
                    "at": super::super::unix_now_s(),
                }),
            );
            let mut tx = WorldTransaction::new("seed-pending-silo-hub");
            tx.district_data_updates.insert(
                "_silo_hub_supply".into(),
                json!({"entries": Json::Object(entries)}),
            );
            fx.store.commit(&tx, Some("nauvis")).unwrap();

            let mut result = prepare_result();
            ensure_prepare_departure_silo_hub_supply(&fx.ctx, "Test freighter", &mut result);
            let report = result["departure"]["silo_hub_supply"].clone();
            assert_eq!(report["ok"], true, "report: {report}");
            let built = report["built"].as_array().unwrap();
            assert_eq!(built.len(), 1, "built: {built:?}");
            assert_eq!(built[0]["plan"], plan_id);
            assert_eq!(built[0]["resumed"], true);
            assert!(
                !report["supplied"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["via"] == "state"),
                "pending must not be reported as supplied state: {report}"
            );
            let saved = fx
                .store
                .with_snapshot(Some("nauvis"), |snap| {
                    snap.district_data.get("_silo_hub_supply").cloned()
                })
                .unwrap()
                .expect("state");
            assert_eq!(saved["entries"][key.as_str()]["status"], "built");
        }

        fn silo_key_for(center: (f64, f64)) -> String {
            format!("{},{}", center.0.round() as i64, center.1.round() as i64)
        }
    }
}

fn center(e: &Entity) -> Vec<f64> {
    let (x, y) = e.center();
    vec![x, y]
}

fn quotas(ctx: &LogisticsContext) -> Result<Json> {
    let bus = ctx
        .bus_state(None)
        .ok_or_else(|| Error::Command("尚未初始化总线".into()))?;
    let entries: Vec<_> = bus
        .modules
        .iter()
        .filter_map(|m| {
            m.info
                .get("quota")
                .filter(|q| q.is_object())
                .map(|q| (m, q))
        })
        .collect();
    if entries.is_empty() {
        return Ok(json!([]));
    }
    let units: Vec<_> = entries
        .iter()
        .map(|(_, q)| json!({"c":q["const"],"i":q["item"]}))
        .collect();
    let game = ctx.bridge().call(
        "quota_status",
        json!({"list":units,"surface":ctx.surface()}),
    )?;
    let live = game.list_of("list");
    Ok(json!(entries.into_iter().enumerate().map(|(i,(m,q))| {
        let status=live.get(i).unwrap_or(&Json::Null);
        json!({"module":m.id,"item":q["item"],"grant":q["grant"],"game_grant":status["g"],"passed":status["passed"],"found":status["ok"]==true})
    }).collect::<Vec<_>>()))
}

fn quota_add(ctx: &LogisticsContext, id: &str, count: i64) -> Result<Json> {
    let state = ctx
        .bus_state(None)
        .ok_or_else(|| Error::Command("尚未初始化总线".into()))?;
    let mut bus = BusManager::new(state, ctx.data());
    let module = bus
        .state
        .module_mut(id)
        .ok_or_else(|| Error::Command(format!("没有产线 {id}")))?;
    let quota = module
        .info
        .get_mut("quota")
        .filter(|q| q.is_object())
        .ok_or_else(|| Error::Command(format!("产线 {id} 没有定额")))?;
    let expected = quota["grant"].as_i64().filter(|&n| i32::try_from(n).is_ok())
        .ok_or_else(|| Error::Command(format!("产线 {id} 的账本定额无效")))?;
    let grant = expected.checked_add(count).filter(|&n| i32::try_from(n).is_ok())
        .ok_or_else(|| Error::Command(format!("产线 {id} 的新定额超出组合器范围")))?;
    let item = quota["item"].as_str().filter(|v| !v.is_empty()).map(str::to_owned)
        .ok_or_else(|| Error::Command(format!("产线 {id} 缺少定额物品")))?;
    let surface = ctx.surface();
    let args = json!({"c":quota["const"],"i":item,"expected":expected,"target":grant,"surface":surface});
    quota["grant"] = json!(grant);
    let mut tx = WorldTransaction::new(format!("quota_add:{id}"));
    district::bus_delta(ctx, &bus, district::lease(ctx, &bus, None)?, &mut tx)?;

    // Distinct RCON command: an older bridge must fail closed instead of
    // ignoring the expected value and applying the legacy additive mutation.
    let result = ctx.bridge().call("quota_cas", args)?;
    if result["reason"] == "grant_changed" {
        return Err(Error::Command(format!("产线 {id} 的游戏定额已变动，未覆盖；请先核对 quotas")));
    }
    if result["ok"] != true || result["g"] != grant {
        return Err(Error::Command(format!("无法安全确认产线 {id} 的新定额")));
    }
    district::store(ctx)?.commit(&tx, Some(&ctx.surface()))?;
    Ok(
        json!({"module":id,"item":item,"grant":grant,"game_grant":result["g"],"passed":result["passed"]}),
    )
}
