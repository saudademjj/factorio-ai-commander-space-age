use crate::core::{
    utils::{lua_list, py_round},
    Error, Json, JsonExt, Result, Tile,
};
use crate::geometry::templates::{base::Layout, production};
use crate::logistics::{
    base::{dist_f, entlikes},
    LogisticsContext,
};
use crate::world::{entities_to_asset_records, PlanStep, WorldTransaction};
use crate::rules::gamedata::GameData;
use serde_json::json;
use std::collections::HashSet;
use super::character::{self, Character};

/// Factorio caps copper wire connections on any electric pole at 5.
/// A pole already at 5 copper wires cannot auto-connect to a newly placed pole
/// even when within `wire_distance`.
const MAX_POLE_COPPER_WIRES: i64 = 5;

fn all_network_poles(net: &Json) -> Vec<(f64, f64)> {
    net.list_of("poles")
        .iter()
        .filter_map(|p| Some((p[0].as_f64()?, p[1].as_f64()?)))
        .collect()
}

fn connectable_network_poles(net: &Json) -> Vec<(f64, f64)> {
    let free: Vec<(f64, f64)> = net
        .list_of("poles")
        .iter()
        .filter(|p| p.get(2).and_then(Json::as_i64).unwrap_or(0) < MAX_POLE_COPPER_WIRES)
        .filter_map(|p| Some((p[0].as_f64()?, p[1].as_f64()?)))
        .collect();
    if free.is_empty() {
        all_network_poles(net)
    } else {
        free
    }
}

pub(super) fn ready_poles_near(ctx: &LogisticsContext, target: Tile, radius: f64) -> Result<Vec<Tile>> {
    let view = ctx.bridge().call("pole_networks", json!({"surface":ctx.surface()}))?;
    let target = (target.0 as f64 + 0.5, target.1 as f64 + 0.5);
    let mut poles: Vec<_> = view.list_of("networks").iter()
        .filter(|n| n.i64_or("gen_ready", 0) > 0)
        .flat_map(connectable_network_poles)
        .filter_map(|pt| {
            (dist_f(pt,target) <= radius).then_some((pt.0.floor() as i64,pt.1.floor() as i64))
        }).collect();
    poles.sort_unstable();
    poles.dedup();
    Ok(poles)
}

/// Pole tiles of every AI bus district (the bus and every module on it). Used to limit
/// an automatic grid link to networks the AI built.
pub(super) fn district_pole_anchors(ctx: &LogisticsContext) -> Vec<Tile> {
    let data = ctx.data();
    let states: Vec<crate::geometry::bus_layout::BusState> = ctx
        .with_snap(|snap| {
            snap.district_data
                .values()
                .filter_map(|blob| serde_json::from_value(blob.get("bus_state")?.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    let mut tiles: Vec<Tile> = states
        .into_iter()
        .filter_map(|st| crate::geometry::bus_layout::BusManager::new(st, data.clone()).full_layout().ok())
        .flat_map(|layout| layout.entities)
        .filter(|e| data.poles.contains_key(&e.name))
        // Every tile a pole covers: the game reports a 2x2 pole by its centre.
        .flat_map(|e| e.tiles().collect::<Vec<_>>())
        .collect();
    tiles.sort_unstable();
    tiles.dedup();
    tiles
}

pub(super) fn is_generator_step(kind: &str) -> bool {
    matches!(kind, "power" | "solar" | "nuclear" | "vulcanus_acid_power" | "heating_tower_power"
        | "fulgora_lightning_power" | "fusion_power")
}

pub(crate) fn link(
    ctx: &LogisticsContext,
    mode: &str,
    max_gap: f64,
    dry_run: bool,
    wait: bool,
) -> Result<Json> {
    link_selected(ctx, mode, max_gap, dry_run, wait, None)
}

thread_local! {
    static DEFER_LINK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) struct DeferredPowerLinkGuard;

impl Drop for DeferredPowerLinkGuard {
    fn drop(&mut self) {
        DEFER_LINK_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// While active on the current thread, `link_anchors` skips automatic
/// end-of-plan pole-linking so `gas_sink` can run its own journaled synchronous
/// relay-link step (persisting intent before `build`, committing `grid_link`
/// assets on `done`, and verifying live power status).
pub(super) fn enter_deferred_link_scope() -> DeferredPowerLinkGuard {
    DEFER_LINK_DEPTH.with(|d| d.set(d.get() + 1));
    DeferredPowerLinkGuard
}

pub(super) fn link_anchors(
    ctx: &LogisticsContext,
    mode: &str,
    max_gap: f64,
    anchors: &[Tile],
) -> Result<Json> {
    if DEFER_LINK_DEPTH.with(|d| d.get() > 0) {
        return Ok(json!({"ok": true, "deferred": true, "links": [], "power_state": "deferred"}));
    }
    let anchors = anchors.iter().copied().collect();
    link_selected(ctx, mode, max_gap, false, true, Some(&anchors))
}

pub(super) struct PlannedAnchorLink {
    pub from_net: String,
    pub to_net: String,
    pub district_id: String,
    pub entities: Vec<crate::geometry::templates::base::Entity>,
}

pub(super) fn commit_grid_link_assets(
    ctx: &LogisticsContext,
    district_id: &str,
    name: &str,
    entities: &[crate::geometry::templates::base::Entity],
) -> Result<()> {
    if ctx.store.is_none() || entities.is_empty() {
        return Ok(());
    }
    let surface = ctx.surface();
    let mut tx = WorldTransaction::new("grid_link");
    tx.upsert_assets = entities_to_asset_records(
        &entlikes(entities),
        "ai",
        district_id,
        name,
        name,
        false,
    );
    super::district::store(ctx)?.commit_tx(&tx, Some(&surface))?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AnchorPowerStatus {
    /// Every network touching `anchors` has at least one `gen_ready > 0` generator.
    Powered,
    /// At least one anchor pole is present on a network with `gen_ready == 0`.
    Unpowered,
    /// None of `anchors` were observed in `pole_networks` yet.
    MissingPoles,
}

pub(super) fn anchors_power_status(
    ctx: &LogisticsContext,
    anchors: &[Tile],
) -> Result<AnchorPowerStatus> {
    if anchors.is_empty() {
        return Ok(AnchorPowerStatus::MissingPoles);
    }
    let anchor_set: HashSet<Tile> = anchors.iter().copied().collect();
    let view = ctx
        .bridge()
        .call("pole_networks", json!({"surface": ctx.surface()}))?;
    let mut matched_any = false;
    for net in view.list_of("networks") {
        let touches_anchor = net.list_of("poles").iter().any(|p| {
            p[0].as_f64()
                .zip(p[1].as_f64())
                .is_some_and(|(x, y)| anchor_set.contains(&(x.floor() as i64, y.floor() as i64)))
        });
        if !touches_anchor {
            continue;
        }
        matched_any = true;
        if net.i64_or("gen_ready", 0) <= 0 {
            return Ok(AnchorPowerStatus::Unpowered);
        }
    }
    Ok(if matched_any {
        AnchorPowerStatus::Powered
    } else {
        AnchorPowerStatus::MissingPoles
    })
}

fn can_support_grid(target: &Json, source: &Json) -> bool {
    target["id"] != source["id"]
        && source.i64_or("gen_ready", 0) > 0
        && (target.i64_or("gen_ready", 0) == 0 || source.i64_or("starved", 0) == 0)
}

fn endpoint_wire_reach(pos: (f64, f64), data: &GameData) -> f64 {
    let even_center = (pos.0 * 2.0).round() as i64 % 2 == 0
        && (pos.1 * 2.0).round() as i64 % 2 == 0;
    let target_size = if even_center { (2, 2) } else { (1, 1) };
    data.poles
        .values()
        .filter(|spec| spec.size == target_size)
        .map(|spec| spec.wire_distance)
        .reduce(f64::min)
        .unwrap_or(if even_center { 18.0 } else { 7.5 })
}

fn relay_pole_candidates(ctx: &LogisticsContext, data: &GameData) -> Vec<String> {
    let primary = ctx.tech().best("pole", data, None);
    let mut poles = Vec::new();
    if !primary.is_empty() && data.poles.contains_key(&primary) {
        poles.push(primary);
    }
    for candidate in ["medium-electric-pole", "big-electric-pole", "substation"] {
        if !poles.iter().any(|p| p == candidate)
            && data.poles.contains_key(candidate)
            && ctx.tech().entity_enabled(candidate, data)
        {
            poles.push(candidate.into());
        }
    }
    poles
}

fn plan_grid_relay(
    ctx: &LogisticsContext,
    from: (f64, f64),
    to: (f64, f64),
    pole: &str,
    margin: i64,
    mode: &str,
) -> Result<(Vec<crate::geometry::templates::base::Entity>, Json)> {
    let data = ctx.data();
    let from_wire = Some(endpoint_wire_reach(from, &data));
    let to_wire = Some(endpoint_wire_reach(to, &data));
    let mut avoid = HashSet::new();
    let mut previous_conflicts = None;
    for _ in 0..10 {
        let entities = match ctx.isolated_grid_link_between(
            from, to, pole, margin, &avoid, from_wire, to_wire,
        ) {
            Ok(entities) => entities,
            Err(Error::Command(_)) if previous_conflicts.is_some() => break,
            Err(error) => return Err(error),
        };
        let mut check = ctx.bridge().call("check_placement", json!({
            "surface": ctx.surface(), "mode": mode, "entities": ctx.to_specs(&entities),
        }))?;
        if mode == "instant"
            && check["preflight"]["conflict"] != 0
            && check["preflight"]["self_block"] == 0
            && check["preflight"]["player_block"] == 0
            && !check.list_of("conflicts").is_empty()
            && check.list_of("conflicts").iter().all(|row| matches!(row["reason"].as_str(), Some("meltable" | "water")))
        {
            let mut diff = crate::geometry::bus_layout::Diff { add: entities.clone(), remove: vec![] };
            if super::terrain::fill_blocking_water(ctx, "grid-relay", &mut check, &mut diff, false)? {
                check = ctx.bridge().call("check_placement", json!({
                    "surface": ctx.surface(), "mode": mode, "entities": ctx.to_specs(&entities),
                }))?;
            }
        }
        if check["preflight"]["conflict"] == 0 {
            return Ok((entities, check));
        }
        let before = avoid.len();
        for conflict in check.list_of("conflicts") {
            if let Some(index) = conflict["i"].as_u64().and_then(|i| i.checked_sub(1)) {
                if let Some(entity) = entities.get(index as usize) {
                    avoid.extend(entity.tiles());
                    continue;
                }
            }
            if let (Some(cx), Some(cy)) = (conflict["x"].as_f64(), conflict["y"].as_f64()) {
                avoid.insert((cx.floor() as i64, cy.floor() as i64));
            }
        }
        previous_conflicts = Some(check);
        if avoid.len() == before {
            break;
        }
    }
    Ok((vec![], previous_conflicts.expect("relay preflight recorded")))
}

fn select_candidate_pairs<'a>(
    net: &Json,
    from: &[(f64, f64)],
    sources: &'a [(&'a Json, Vec<(f64, f64)>)],
    max_gap: f64,
    limit: usize,
) -> (Option<(f64, (f64, f64), &'a Json, (f64, f64))>, Vec<(f64, (f64, f64), &'a Json, (f64, f64))>) {
    let mut all: Vec<(f64, (f64, f64), &'a Json, (f64, f64))> = sources
        .iter()
        .filter(|(source, _)| can_support_grid(net, source))
        .flat_map(|(source, poles)| {
            let id = &source["id"];
            from.iter().flat_map(move |&a| {
                poles.iter().map(move |&b| (dist_f(a, b), a, id, b))
            })
        })
        .collect();
    all.sort_by(|x, y| x.0.total_cmp(&y.0));
    let nearest = all.first().copied();
    let mut chosen: Vec<(f64, (f64, f64), &'a Json, (f64, f64))> = Vec::new();
    for cand in all.into_iter().filter(|c| c.0 <= max_gap) {
        if chosen.len() >= limit {
            break;
        }
        if chosen.iter().all(|prev| dist_f(prev.1, cand.1) >= 4.0 || dist_f(prev.3, cand.3) >= 4.0) {
            chosen.push(cand);
        }
    }
    (nearest, chosen)
}

enum RelaySearchResult<'a> {
    Planned {
        gap: f64,
        from: (f64, f64),
        to_net: &'a Json,
        to: (f64, f64),
        pole: String,
        entities: Vec<crate::geometry::templates::base::Entity>,
    },
    Conflict {
        gap: f64,
        from: (f64, f64),
        to_net: &'a Json,
        to: (f64, f64),
        pole: String,
        count: usize,
        checked: Json,
    },
    Error(String),
    None,
}

fn search_relay_candidates<'a>(
    ctx: &LogisticsContext,
    mode: &str,
    gap: f64,
    pole_candidates: &[String],
    candidate_pairs: &[(f64, (f64, f64), &'a Json, (f64, f64))],
) -> Result<RelaySearchResult<'a>> {
    let mut fallback_conflict = None;
    let mut fallback_error = None;
    let ordered_poles: Vec<String> =
        if gap > 64.0 && pole_candidates.iter().any(|p| p == "big-electric-pole") {
            let mut v = vec!["big-electric-pole".to_string()];
            v.extend(
                pole_candidates
                    .iter()
                    .filter(|p| p.as_str() != "big-electric-pole")
                    .cloned(),
            );
            v
        } else {
            pole_candidates.to_vec()
        };
    for wide in [false, true] {
        for pole in &ordered_poles {
            for &(cand_gap, cand_a, cand_id, cand_b) in candidate_pairs {
                let base_margin = if cand_gap < 64.0 { 24 } else { 64 };
                let margin = if wide {
                    if base_margin >= 96 {
                        continue;
                    }
                    96
                } else {
                    base_margin
                };
                match plan_grid_relay(ctx, cand_a, cand_b, pole, margin, mode) {
                    Ok((entities, checked)) if checked["preflight"]["conflict"] == 0 => {
                        return Ok(RelaySearchResult::Planned {
                            gap: cand_gap,
                            from: cand_a,
                            to_net: cand_id,
                            to: cand_b,
                            pole: pole.clone(),
                            entities,
                        });
                    }
                    Ok((entities, checked)) => {
                        if fallback_conflict.is_none() {
                            fallback_conflict = Some((
                                cand_gap,
                                cand_a,
                                cand_id,
                                cand_b,
                                pole.clone(),
                                entities.len(),
                                checked,
                            ));
                        }
                    }
                    Err(Error::Command(message)) => {
                        if fallback_error.is_none() {
                            fallback_error = Some(message);
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
        }
    }
    if let Some((cand_gap, cand_a, cand_id, cand_b, pole, count, checked)) = fallback_conflict {
        Ok(RelaySearchResult::Conflict {
            gap: cand_gap,
            from: cand_a,
            to_net: cand_id,
            to: cand_b,
            pole,
            count,
            checked,
        })
    } else if let Some(msg) = fallback_error {
        Ok(RelaySearchResult::Error(msg))
    } else {
        Ok(RelaySearchResult::None)
    }
}

/// Plan a single relay pole line for an unpowered anchored network without
/// submitting `build` yet so callers can persist their intent before building.
pub(super) fn plan_next_anchor_link(
    ctx: &LogisticsContext,
    mode: &str,
    max_gap: f64,
    anchors: &[Tile],
) -> Result<PlannedAnchorLink> {
    let anchor_set: HashSet<Tile> = anchors.iter().copied().collect();
    let surface = ctx.surface();
    let view = ctx
        .bridge()
        .call("pole_networks", json!({"surface": surface}))?;
    let networks = view.list_of("networks");
    let sources: Vec<_> = networks
        .iter()
        .filter(|n| n.i64_or("gen_ready", 0) > 0)
        .map(|n| (n, connectable_network_poles(n)))
        .filter(|(_, poles)| !poles.is_empty())
        .collect();
    if sources.is_empty() {
        return Err(Error::Command(
            "没有可用发电源，检查锅炉燃料和供水。".into(),
        ));
    }
    let data = ctx.data();
    let pole_candidates = relay_pole_candidates(ctx, &data);
    let tile = |(x, y): (f64, f64)| -> Tile { (x.floor() as i64, y.floor() as i64) };
    let mut last_reason = None;
    for net in networks
        .iter()
        .filter(|n| n.i64_or("gen_ready", 0) <= 0 || n.i64_or("starved", 0) > 0)
    {
        let all_from = all_network_poles(net);
        if !all_from.iter().any(|&p| anchor_set.contains(&tile(p))) {
            continue;
        }
        let from = connectable_network_poles(net);
        let (nearest, candidate_pairs) = select_candidate_pairs(net, &from, &sources, max_gap, 4);
        let Some((gap, _, _, _)) = nearest else {
            last_reason = Some("找不到可支援的正常电网".into());
            continue;
        };
        if candidate_pairs.is_empty() {
            last_reason = Some(format!("两网最近距离 {gap:.1} 格超过 max_gap={max_gap}"));
            continue;
        }
        match search_relay_candidates(ctx, mode, gap, &pole_candidates, &candidate_pairs)? {
            RelaySearchResult::Planned {
                to_net, entities, ..
            } if !entities.is_empty() => {
                return Ok(PlannedAnchorLink {
                    from_net: net["id"].to_string(),
                    to_net: to_net.to_string(),
                    district_id: ctx.active_district_id(),
                    entities,
                });
            }
            RelaySearchResult::Planned { .. } => {
                last_reason = Some("未生成需要施工的中继杆布局".into());
            }
            RelaySearchResult::Conflict { .. } => {
                last_reason = Some("中继杆现场预检有冲突，未施工".into());
            }
            RelaySearchResult::Error(msg) => {
                last_reason = Some(msg);
            }
            RelaySearchResult::None => {}
        }
    }
    Err(Error::Command(last_reason.unwrap_or_else(|| {
        "余气发电模块未找到可连接的有电电网".into()
    })))
}

fn link_selected(
    ctx: &LogisticsContext,
    mode: &str,
    max_gap: f64,
    dry_run: bool,
    wait: bool,
    anchors: Option<&HashSet<Tile>>,
) -> Result<Json> {
    let surface = ctx.surface();
    let view = ctx
        .bridge()
        .call("pole_networks", json!({"surface":surface}))?;
    let networks = view.list_of("networks");
    let sources: Vec<_> = networks
        .iter()
        .filter(|n| n.i64_or("gen_ready", 0) > 0)
        .map(|n| (n, connectable_network_poles(n)))
        .filter(|(_, poles)| !poles.is_empty())
        .collect();
    let summary:Vec<_>=networks.iter().map(|n|json!({"id":n["id"],"poles":n.list_of("poles").len(),
        "gen_ready":n.i64_or("gen_ready",0),"consumers":n.i64_or("consumers",0),"starved":n.i64_or("starved",0)})).collect();
    let mut links = Vec::new();
    let mut lacks_source = false;
    let mut overloaded_without_source = false;
    let data = ctx.data();
    let pole_candidates = relay_pole_candidates(ctx, &data);
    for net in networks.iter().filter(|n| {
        n.i64_or("starved", 0) > 0
            || (n.i64_or("consumers", 0) > 0
                && n.i64_or("gen_ready", 0) == 0
                && (anchors.is_some() || n.i64_or("gen_total", 0) == 0))
    }) {
        let all_from = all_network_poles(net);
        let tile = |(x, y): (f64, f64)| -> Tile { (x.floor() as i64, y.floor() as i64) };
        if anchors.is_some_and(|anchors| !all_from.iter().any(|&p| anchors.contains(&tile(p)))) {
            continue;
        }
        let from = connectable_network_poles(net);
        let (nearest, candidate_pairs) = select_candidate_pairs(net, &from, &sources, max_gap, 4);
        let Some((gap, a, id, b)) = nearest else {
            if net.i64_or("gen_ready", 0) == 0 {
                lacks_source = true;
            } else if matches!(
                crate::rules::surface_ctx::canonical_planet(&surface).as_str(),
                "fulgora" | "aquilo"
            ) && sources.len() == 1
            {
                // Fulgora lightning/accumulator grids charge during night storms, and Aquilo
                // black-start micro-solar briefly carries roboports while heating-towers warm
                // past 500°C; when this network is the sole power source, no other grid exists.
            } else {
                overloaded_without_source = true;
            }
            continue;
        };
        let mut row = json!({"from_net":net["id"],"to_net":id,"from":a,"to":b,"gap":py_round(gap,1),"starved":net["starved"]});
        if candidate_pairs.is_empty() {
            row["skipped"] = json!(format!("两网最近距离 {gap:.1} 格超过 max_gap={max_gap}"));
        } else {
            match search_relay_candidates(ctx, mode, gap, &pole_candidates, &candidate_pairs)? {
                RelaySearchResult::Planned {
                    gap: cand_gap,
                    from: cand_a,
                    to_net: cand_id,
                    to: cand_b,
                    pole: chosen_pole,
                    entities,
                } => {
                    row["to_net"] = cand_id.clone();
                    row["from"] = json!(cand_a);
                    row["to"] = json!(cand_b);
                    row["gap"] = json!(py_round(cand_gap, 1));
                    row["pole"] = json!(chosen_pole);
                    row["poles"] = json!(entities.len());
                    if !dry_run && !entities.is_empty() {
                        let name = format!("grid-link:{}:{}", net["id"], cand_id);
                        let build = ctx.bridge().call(
                            "build",
                            json!({"entities":ctx.to_specs(&entities),"surface":surface,
                            "mode":mode,"label":name,"atomic":true}),
                        )?;
                        row["accepted"] = build["accepted"].clone();
                        row["job"] = build["job"].clone();
                        if build["accepted"] != true {
                            row["reason"] =
                                build.get("reason").unwrap_or(&build["conflicts"]).clone();
                            row["conflicts"] = build["conflicts"].clone();
                        } else {
                            let job = build["job"].as_i64().expect("Factorio job ID");
                            let status = if wait {
                                ctx.wait_job(job, 600.0)?
                            } else {
                                ctx.job_status(job)?
                            };
                            row["state"] = status["state"].clone();
                            if status["state"] == "done" {
                                commit_grid_link_assets(
                                    ctx,
                                    &ctx.active_district_id(),
                                    &name,
                                    &entities,
                                )?;
                            }
                        }
                    }
                }
                RelaySearchResult::Conflict {
                    gap: cand_gap,
                    from: cand_a,
                    to_net: cand_id,
                    to: cand_b,
                    pole: chosen_pole,
                    count,
                    checked,
                } => {
                    row["to_net"] = cand_id.clone();
                    row["from"] = json!(cand_a);
                    row["to"] = json!(cand_b);
                    row["gap"] = json!(py_round(cand_gap, 1));
                    row["pole"] = json!(chosen_pole);
                    row["poles"] = json!(count);
                    row["reason"] = json!("中继杆现场预检有冲突，未施工");
                    row["conflicts"] = checked["conflicts"].clone();
                }
                RelaySearchResult::Error(message) => {
                    if crate::rules::surface_ctx::canonical_planet(&surface) == "fulgora"
                        && net.i64_or("gen_ready", 0) > 0
                    {
                        continue;
                    }
                    row["error"] = json!(message);
                }
                RelaySearchResult::None => {}
            }
        }
        links.push(row);
    }
    if !dry_run && mode != "ghost" && links.iter().any(|link| link["state"] == "done") {
        let after = ctx.bridge().call("pole_networks", json!({"surface":surface}))?;
        for row in links.iter_mut().filter(|r| r["state"] == "done") {
            let center = |key: &str| (row[key][0].as_f64().unwrap_or_default(), row[key][1].as_f64().unwrap_or_default());
            let (from, to) = (center("from"), center("to"));
            let connected = after.list_of("networks").iter().find(|net| {
                if net.i64_or("gen_ready", 0) <= 0 { return false; }
                let centers = all_network_poles(net);
                centers.iter().any(|&p| dist_f(p, from) < 0.25)
                    && centers.iter().any(|&p| dist_f(p, to) < 0.25)
            });
            match connected {
                Some(net) => row["observed_power_network"] = net["id"].clone(),
                None => {
                    row["state"] = json!("link_incomplete");
                    row["reason"] = json!("中继杆已施工，但两端尚未接入同一张有可用电源的电网");
                }
            }
        }
    }
    let ok = !lacks_source && !overloaded_without_source && links.iter().all(|r| {
        r["error"].is_null()
            && r["reason"].is_null()
            && r["skipped"].is_null()
            && !matches!(
                r["state"].as_str(),
                Some("blocked" | "failed" | "cancelled" | "gone" | "done_with_conflicts" | "link_incomplete")
            )
    });
    let outcome = if sources.is_empty() {
        "no_ready_source"
    } else if links.is_empty() && overloaded_without_source {
        "no_healthy_grid_to_link"
    } else if !ok {
        "needs_attention"
    } else if links.is_empty() {
        "no_isolated_power_network"
    } else if dry_run {
        "planned"
    } else if links.iter().any(|r| matches!(r["state"].as_str(), Some("running" | "queued"))) {
        "submitted"
    } else {
        "check_original_consumer"
    };
    let mut out = json!({"networks":summary,"links":links,"ok":ok,"power_state":outcome});
    if let Some(pending) = links
        .iter()
        .find(|r| matches!(r["state"].as_str(), Some("running" | "queued")))
    {
        out["in_progress"] = json!({"state":pending["state"],"job":pending["job"]});
    }
    if sources.is_empty() {
        out["note"] = json!("没有可用发电源，检查锅炉燃料和供水。");
    } else if overloaded_without_source {
        out["note"] = json!("部分电网已有电源但仍缺电，没有可支援的正常电网。请检查发电容量和燃料。");
    }
    Ok(out)
}

/// Unify newly constructed generator networks (e.g. Stage 11's standalone steam expansion)
/// with existing AI district power grids even when the existing grid currently reports
/// `starved == 0` (idle between research stages). Without this, expansion power stays on an
/// isolated pole network until brownout occurs.
pub(super) fn merge_generator_grids(
    ctx: &LogisticsContext,
    mode: &str,
    max_gap: f64,
    generator_anchors: &[Tile],
) -> Result<Json> {
    if mode == "ghost" || generator_anchors.is_empty() {
        return Ok(json!({"ok": true, "links": [], "power_state": "skipped"}));
    }
    let district_anchors: HashSet<Tile> = district_pole_anchors(ctx).into_iter().collect();
    if district_anchors.is_empty() {
        return Ok(json!({"ok": true, "links": [], "power_state": "no_district_grid"}));
    }
    let gen_anchor_set: HashSet<Tile> = generator_anchors.iter().copied().collect();
    let surface = ctx.surface();
    let view = ctx
        .bridge()
        .call("pole_networks", json!({"surface": surface}))?;
    let networks = view.list_of("networks");
    let tile = |(x, y): (f64, f64)| -> Tile { (x.floor() as i64, y.floor() as i64) };
    let mut target_sources: Vec<(&Json, Vec<(f64, f64)>)> = Vec::new();
    let mut gen_nets: Vec<(&Json, Vec<(f64, f64)>)> = Vec::new();
    for net in networks {
        let all_poles = all_network_poles(net);
        if all_poles.is_empty() {
            continue;
        }
        let touches_gen = all_poles.iter().any(|&p| gen_anchor_set.contains(&tile(p)));
        let touches_dist = all_poles.iter().any(|&p| district_anchors.contains(&tile(p)));
        let connectable = connectable_network_poles(net);
        if touches_dist {
            target_sources.push((net, connectable.clone()));
        }
        if touches_gen && !touches_dist {
            gen_nets.push((net, connectable));
        }
    }
    if gen_nets.is_empty() || target_sources.is_empty() {
        return Ok(json!({"ok": true, "links": [], "power_state": "already_unified"}));
    }
    let data = ctx.data();
    let pole_candidates = relay_pole_candidates(ctx, &data);
    let mut links = Vec::new();
    for (gen_net, from) in gen_nets {
        let mut all: Vec<(f64, (f64, f64), &Json, (f64, f64))> = target_sources
            .iter()
            .filter(|(dst, _)| dst["id"] != gen_net["id"])
            .flat_map(|(dst, poles)| {
                let id = &dst["id"];
                from.iter()
                    .flat_map(move |&a| poles.iter().map(move |&b| (dist_f(a, b), a, id, b)))
            })
            .collect();
        all.sort_by(|x, y| x.0.total_cmp(&y.0));
        let Some(&(gap, a, id, b)) = all.first() else {
            continue;
        };
        let mut chosen = Vec::new();
        for cand in all.into_iter().filter(|c| c.0 <= max_gap) {
            if chosen.len() >= 4 {
                break;
            }
            if chosen
                .iter()
                .all(|prev: &(f64, (f64, f64), &Json, (f64, f64))| {
                    dist_f(prev.1, cand.1) >= 4.0 || dist_f(prev.3, cand.3) >= 4.0
                })
            {
                chosen.push(cand);
            }
        }
        let mut row = json!({
            "from_net": gen_net["id"],
            "to_net": id,
            "from": a,
            "to": b,
            "gap": py_round(gap, 1),
            "merge_generator": true,
        });
        if chosen.is_empty() {
            row["skipped"] = json!(format!("新建电站距既有电网 {gap:.1} 格超过 max_gap={max_gap}"));
        } else {
            match search_relay_candidates(ctx, mode, gap, &pole_candidates, &chosen)? {
                RelaySearchResult::Planned {
                    gap: cand_gap,
                    from: cand_a,
                    to_net: cand_id,
                    to: cand_b,
                    pole: chosen_pole,
                    entities,
                } if !entities.is_empty() => {
                    row["to_net"] = cand_id.clone();
                    row["from"] = json!(cand_a);
                    row["to"] = json!(cand_b);
                    row["gap"] = json!(py_round(cand_gap, 1));
                    row["pole"] = json!(chosen_pole);
                    row["poles"] = json!(entities.len());
                    let name = format!("grid-merge:{}:{}", gen_net["id"], cand_id);
                    let build = ctx.bridge().call(
                        "build",
                        json!({"entities": ctx.to_specs(&entities), "surface": surface,
                               "mode": mode, "label": name, "atomic": true}),
                    )?;
                    row["accepted"] = build["accepted"].clone();
                    row["job"] = build["job"].clone();
                    if build["accepted"] == true {
                        if let Some(job) = build["job"].as_i64() {
                            let status = ctx.wait_job(job, 600.0)?;
                            row["state"] = status["state"].clone();
                            if status["state"] == "done" {
                                commit_grid_link_assets(
                                    ctx,
                                    &ctx.active_district_id(),
                                    &name,
                                    &entities,
                                )?;
                            }
                        }
                    } else {
                        row["reason"] = build.get("reason").unwrap_or(&build["conflicts"]).clone();
                    }
                }
                RelaySearchResult::Conflict { checked, .. } => {
                    row["reason"] = json!("并网中继杆现场预检有冲突，未施工");
                    row["conflicts"] = checked["conflicts"].clone();
                }
                RelaySearchResult::Error(msg) => row["error"] = json!(msg),
                _ => {}
            }
        }
        links.push(row);
    }
    let ok = links.iter().all(|r| {
        r["error"].is_null()
            && r["reason"].is_null()
            && r["skipped"].is_null()
            && !matches!(
                r["state"].as_str(),
                Some("blocked" | "failed" | "cancelled" | "gone" | "done_with_conflicts")
            )
    });
    Ok(json!({"ok": ok, "links": links, "power_state": if links.is_empty() { "already_unified" } else { "merged" }}))
}

fn surface_agent_id(ctx: &LogisticsContext) -> String {
    let base = ctx.settings().agent_id.clone();
    let planet = crate::rules::surface_ctx::canonical_planet(&ctx.surface());
    if planet == "nauvis" {
        base
    } else {
        format!("{base}-{planet}")
    }
}

pub(crate) fn kickstart(ctx: &LogisticsContext, power: &PlanStep, mode: &str) -> Result<Json> {
    if mode == "ghost" {
        return Ok(json!({"note":"电站虚影完工后给锅炉和烧煤机械臂加煤。"}));
    }
    if power.kind == "heating_tower_power" {
        return kickstart_heating_tower(ctx, power);
    }
    let layout = installed_layout("power", &json!(power.params), &ctx.data())?;
    let (x0, y0, x1, y1) = layout.bbox();
    let center = ((x0 + x1) as f64 / 2.0, (y0 + y1) as f64 / 2.0);
    let radius = (x1 - x0).max(y1 - y0) as f64 / 2.0 + 2.0;
    let burners = layout.entities.iter()
        .filter(|e| matches!(e.name.as_str(), "boiler" | "burner-inserter"))
        .count() as i64;
    if mode == "instant" {
        let config = ctx.bridge().call("get_config", json!({}))?;
        if config["allow_cheats"] == true || config["free_materials"] == true {
            let value = ctx.bridge().call(
                "kickstart_fuel",
                json!({"area":[[x0,y0],[x1,y1]],"item":"coal","count":5,"surface":ctx.surface()}),
            )?;
            return Ok(json!({"fueled":lua_list(&value["fueled"]).len()}));
        }
        let planet = crate::rules::surface_ctx::canonical_planet(&ctx.surface());
        let worker = Character::new(ctx, surface_agent_id(ctx), 120.0);
        worker.command("spawn", json!({
            "surface": ctx.surface(),
            "position": character::point(center),
            "no_starter_kit": planet != "nauvis",
        }))?;
        worker.idle()?;
        let bootstrap = character::state(ctx)?;
        worker.coal(&bootstrap, burners * 10 + 10)?;
        worker.fuel(center, radius, &["boiler", "burner-inserter"])?;
        return Ok(json!({"ok":true,"fuel_source":"engineer_inventory"}));
    }
    ctx.dispatch_agent_command("supply", json!({"items":{"coal":5*burners+5}}))?;
    ctx.dispatch_agent_command(
        "refuel",
        json!({"position":character::point(center),"radius":radius,"min":5,"fuel":"coal"}),
    )
}

/// Aquilo 加热塔冷启动点火（零作弊）：通过 AI 工程师角色从地表箱子/货运着陆台拾取真实可燃燃料并填入加热塔。
fn kickstart_heating_tower(ctx: &LogisticsContext, power: &PlanStep) -> Result<Json> {
    kickstart_heating_tower_for_plan(ctx, power, true, None)
}

pub(crate) fn kickstart_heating_tower_for_plan(
    ctx: &LogisticsContext,
    power: &PlanStep,
    ignite_power: bool,
    plan_id: Option<&str>,
) -> Result<Json> {
    let layout = installed_layout(&power.kind, &json!(power.params), &ctx.data())?;
    let (x0, y0, x1, y1) = layout.bbox();
    let center = ((x0 + x1) as f64 / 2.0, (y0 + y1) as f64 / 2.0);
    let power_chest = layout
        .entities
        .iter()
        .find(|e| e.name == "wooden-chest" && e.role == "fuel-buffer")
        .or_else(|| layout.entities.iter().find(|e| e.name == "wooden-chest"))
        .map(|e| e.center());
    let power_layout_chests: Vec<(f64, f64)> = layout
        .entities
        .iter()
        .filter(|e| e.name == "wooden-chest")
        .map(|e| e.center())
        .collect();
    let heat_prefix = plan_id.map(|pid| format!("aquilo_heat:{pid}:"));
    let (all_towers, all_chests): (Vec<(f64, f64)>, Vec<((f64, f64), String)>) = ctx
        .with_snap(|snap| {
            let tw = snap
                .assets
                .assets
                .values()
                .filter(|a| a.owner == "ai" && a.name == "heating-tower")
                .map(|a| (a.x as f64 + a.w as f64 / 2.0, a.y as f64 + a.h as f64 / 2.0))
                .collect::<Vec<_>>();
            let ch = snap
                .assets
                .assets
                .values()
                .filter(|a| a.owner == "ai" && a.name == "wooden-chest")
                .map(|a| ((a.x as f64 + 0.5, a.y as f64 + 0.5), a.module_id.clone()))
                .collect::<Vec<_>>();
            (tw, ch)
        })
        .unwrap_or_default();
    let mut bus_chests: Vec<(f64, f64)> = Vec::new();
    let mut outpost_chests: Vec<(f64, f64)> = Vec::new();
    let mut prior_booster_chests = 0usize;
    for (pos, mod_id) in &all_chests {
        if power_layout_chests
            .iter()
            .any(|pc| (pos.0 - pc.0).abs() + (pos.1 - pc.1).abs() <= 2.0)
        {
            continue;
        }
        if !ignite_power {
            if let Some(prefix) = &heat_prefix {
                if !mod_id.starts_with(prefix) {
                    prior_booster_chests += 1;
                    continue;
                }
            }
        }
        if mod_id.ends_with(":outpost") {
            outpost_chests.push(*pos);
        } else {
            bus_chests.push(*pos);
        }
    }
    let topup_power = !ignite_power && prior_booster_chests == 0 && !bus_chests.is_empty();
    let mut standalone_towers: Vec<(f64, f64)> = Vec::new();
    if ignite_power || topup_power {
        for &tpos in &all_towers {
            let in_power = tpos.0 >= x0 as f64 - 1.0
                && tpos.0 <= x1 as f64 + 1.0
                && tpos.1 >= y0 as f64 - 1.0
                && tpos.1 <= y1 as f64 + 1.0;
            if in_power {
                continue;
            }
            let has_chest = all_chests
                .iter()
                .any(|(cpos, _)| (cpos.0 - tpos.0).abs() + (cpos.1 - tpos.1).abs() <= 4.5);
            if !has_chest {
                standalone_towers.push(tpos);
            }
        }
        standalone_towers.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    }
    if !ignite_power && bus_chests.is_empty() && outpost_chests.is_empty() {
        return Ok(json!({
            "ok": true,
            "skipped": "no_new_boosters",
        }));
    }
    let agent_id = surface_agent_id(ctx);
    let worker = Character::new(ctx, agent_id.clone(), 120.0);
    worker.command("spawn", json!({
        "surface": ctx.surface(),
        "position": character::point(center),
        "name": "Aquilo Kickstart Engineer",
        "no_starter_kit": true,
    }))?;
    worker.idle()?;
    let power_direct_rf = if ignite_power {
        20i64
    } else if topup_power {
        10i64
    } else {
        0
    };
    let power_chest_rf = if power_chest.is_some() {
        if ignite_power {
            140i64
        } else if topup_power {
            20i64
        } else {
            0
        }
    } else {
        0
    };
    let standalone_per = if topup_power { 18i64 } else { 12i64 };
    let standalone_rf = standalone_per * standalone_towers.len() as i64;
    let per_bus_rf = if topup_power {
        (380 / (bus_chests.len() as i64).max(1)).clamp(40, 62)
    } else if ignite_power {
        40i64
    } else if bus_chests.len() >= 4 {
        34i64
    } else {
        (95 / (bus_chests.len() as i64).max(1)).clamp(30, 35)
    };
    let per_out_rf = if topup_power {
        28i64
    } else if ignite_power {
        25i64
    } else if bus_chests.len() >= 4 {
        26i64
    } else {
        22i64
    };
    let bus_rf = per_bus_rf * bus_chests.len() as i64;
    let outpost_rf = per_out_rf * outpost_chests.len() as i64;
    // Share the finite starter rocket-fuel by plan shape. With the 60°C starter-chest
    // thermostat, early plans only need enough RF to cross the 30°C freeze threshold (with
    // >=50% reserve) and heat their local solid-fuel plant; caps stop early stages from
    // hoarding fuel in chests that later expansions need. Extra landed cargo stays on the pad.
    let computed_rf = (power_direct_rf + power_chest_rf + standalone_rf + bus_rf + outpost_rf).max(20);
    let plan_quota = if ignite_power {
        175
    } else if topup_power {
        480
    } else {
        (bus_chests.len() as i64 * 24 + outpost_chests.len() as i64 * 4).clamp(200, 500)
    };
    let rf_budget = computed_rf.min(plan_quota);
    let budget_for = |fuel_name: &str| -> i64 {
        match fuel_name {
            "nuclear-fuel" => (rf_budget / 10).max(2),
            "rocket-fuel" => rf_budget,
            _ => (rf_budget * 4).min(960),
        }
    };
    let fuel_candidates = ["rocket-fuel", "solid-fuel", "nuclear-fuel", "coal", "carbon"];
    let mut inv = worker.inventory()?;
    let mut chosen_fuel = fuel_candidates
        .iter()
        .find(|&&item| inv.get(item).copied().unwrap_or(0) > 0)
        .copied();
    let need_collect = match chosen_fuel {
        None => true,
        Some(f) => inv.get(f).copied().unwrap_or(0) < budget_for(f),
    };
    if need_collect {
        let wanted: std::collections::BTreeMap<String, i64> = if let Some(f) = chosen_fuel {
            let delta = (budget_for(f) - inv.get(f).copied().unwrap_or(0)).max(1);
            std::collections::BTreeMap::from([(f.to_string(), delta)])
        } else {
            fuel_candidates
                .iter()
                .map(|&f| (f.to_string(), budget_for(f)))
                .collect()
        };
        let _ = worker.act("collect", json!({
            "position": character::point((0.0, 0.0)),
            "radius": 256.0,
            "entity_names": ["steel-chest", "iron-chest", "cargo-landing-pad", "passive-provider-chest", "storage-chest"],
            "slot": "chest",
            "items": wanted,
            "ai_only": false,
        }));
        inv = worker.inventory()?;
        chosen_fuel = fuel_candidates
            .iter()
            .find(|&&item| inv.get(item).copied().unwrap_or(0) > 0)
            .copied();
    }
    let Some(fuel) = chosen_fuel else {
        return Ok(json!({
            "ok": false,
            "fuel_source": "none",
            "note": "Aquilo 地表与工程师背包均无初始点火燃料，请先由太空平台空投 rocket-fuel / solid-fuel 以点燃加热塔"
        }));
    };
    let initial = inv.get(fuel).copied().unwrap_or(0);
    let mut buffered = 0i64;
    if ignite_power || topup_power {
        let local_amount = if fuel == "nuclear-fuel" {
            2
        } else if fuel == "rocket-fuel" {
            let cap = if ignite_power { 10 } else { 6 };
            cap.min((initial / 4).max(1))
        } else {
            20.min((initial / 4).max(1))
        };
        let _ = worker.act("refuel", json!({
            "position": character::point(center),
            "radius": 18.0,
            "entity_names": ["heating-tower"],
            "fuel": fuel,
            "min": local_amount.min(5),
            "amount": local_amount,
            "ai_only": true,
        }));
        let standalone_amt = if fuel == "nuclear-fuel" {
            2
        } else if fuel == "rocket-fuel" {
            standalone_per
        } else {
            40
        };
        for st in &standalone_towers {
            let have = worker.inventory()?.get(fuel).copied().unwrap_or(0);
            let amt = standalone_amt.min(have);
            if amt <= 0 {
                break;
            }
            let _ = worker.act("refuel", json!({
                "position": character::point(*st),
                "radius": 3.0,
                "entity_names": ["heating-tower"],
                "fuel": fuel,
                "min": (amt / 2).max(1),
                "amount": amt,
                "ai_only": true,
            }));
        }
    }
    let mut rem = worker.inventory()?.get(fuel).copied().unwrap_or(0).min(rf_budget);
    let has_boosters = !bus_chests.is_empty() || !outpost_chests.is_empty();
    // A plan that adds the top solid-fuel bus lane gets one seed tower near that lane's feed.
    let top_solid_lane: Option<(i64, i64, i64)> = ctx.bus_state(None).and_then(|st| {
        let idx = st
            .lanes
            .iter()
            .filter(|l| l.item == "solid-fuel")
            .map(|l| l.index)
            .max()?;
        let lane = st.lanes.iter().find(|l| l.index == idx)?;
        Some((st.geom().lane_row(idx), lane.fc, st.end_x))
    });
    let has_top_lane_seed = top_solid_lane.is_some_and(|(ly, _, _)| {
        bus_chests.iter().any(|p| (p.1 - ly as f64).abs() <= 4.5)
    });
    let p4_boost =
        fuel == "rocket-fuel" && has_top_lane_seed && !ignite_power && !topup_power;
    if ignite_power || topup_power {
        if let Some(pc) = power_chest {
            let chest_cap = if fuel == "rocket-fuel" {
                if ignite_power { 140 } else { 20 }
            } else if fuel == "nuclear-fuel" {
                if ignite_power { 12 } else { 5 }
            } else if ignite_power {
                400
            } else {
                180
            };
            let for_power = if !has_boosters {
                rem.min(chest_cap)
            } else if fuel == "rocket-fuel" {
                if ignite_power {
                    ((rem * 45) / 100).clamp(60, 140).min(rem)
                } else {
                    chest_cap.min(rem)
                }
            } else {
                (rem / 2).max(1).min(chest_cap).min(rem)
            };
            if for_power > 0 {
                let _ = worker.act("put", json!({
                    "position": character::point(pc),
                    "search_radius": 3.0,
                    "entity_name": "wooden-chest",
                    "slot": "chest",
                    "items": { fuel: for_power },
                }));
                buffered += for_power;
                rem -= for_power;
            }
        }
    }
    let outpost_reserve = if rem > 0 && !outpost_chests.is_empty() && !bus_chests.is_empty() {
        if p4_boost {
            // p4 outpost boosters sit on the already-live p3 fuel-spur tree; keep only a
            // light starter reserve and spend the p4 RF on the upper-bus ice-lane tower.
            (2i64 * outpost_chests.len() as i64).min(rem)
        } else {
            let per_out = if fuel == "rocket-fuel" {
                per_out_rf
            } else if fuel == "nuclear-fuel" {
                2
            } else {
                (rem / (outpost_chests.len() as i64 + bus_chests.len() as i64 * 2).max(1)).max(1)
            };
            (per_out * outpost_chests.len() as i64).min(rem / 2)
        }
    } else {
        0
    };
    let mut bus_budget = (rem - outpost_reserve).max(0);
    let per_bus_cap = if p4_boost {
        240
    } else if fuel == "rocket-fuel" {
        per_bus_rf
    } else if fuel == "nuclear-fuel" {
        3
    } else {
        120
    };
    if bus_budget > 0 && !bus_chests.is_empty() {
        bus_chests.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        let shift_east =
            fuel == "rocket-fuel" && !ignite_power && !topup_power && bus_chests.len() >= 4;
        let n = bus_chests.len() as i64;
        // p4's north solid-fuel lane is ignited by one fuse tower near the p4:s4 output.
        // Give that westernmost upper-lane tower chest almost the whole p4 starter share:
        // every later lane tower is kept warm by the preceding burning tower and needs no
        // starter fuel of its own.
        let p4_seed_idx: Option<usize> = if p4_boost {
            top_solid_lane.and_then(|(ly, fx, _)| {
                bus_chests
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, p)| {
                        ((p.0 - fx as f64).abs() + (p.1 - ly as f64).abs() * 1000.0) as i64
                    })
                    .map(|(i, _)| i)
            })
        } else {
            None
        };
        // Eastern main-row boosters lie south of the top lane and in the far half of the
        // lane's span; they are the ones whose fuel belt is last to warm, so share the
        // finite starter reserve with them (seed tower keeps the rest).
        let p4_east_idxs: HashSet<usize> = if p4_boost {
            top_solid_lane
                .map(|(ly, fx, ex)| {
                    let mid_x = fx as f64 + (ex - fx) as f64 / 2.0;
                    bus_chests
                        .iter()
                        .enumerate()
                        .filter(|(i, p)| {
                            Some(*i) != p4_seed_idx
                                && p.1 > ly as f64 + 8.0
                                && p.0 > mid_x
                        })
                        .map(|(i, _)| i)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            HashSet::new()
        };
        let p4_seed_budget = if p4_boost {
            (bus_budget - 6 * p4_east_idxs.len() as i64).max(0)
        } else {
            bus_budget
        };
        for (idx, pos) in bus_chests.iter().enumerate() {
            let rem_chests = (n - idx as i64).max(1);
            let share = if p4_boost {
                if Some(idx) == p4_seed_idx {
                    p4_seed_budget.min(per_bus_cap)
                } else if p4_east_idxs.contains(&idx) {
                    6.min(bus_budget)
                } else {
                    0
                }
            } else if shift_east && idx == 0 && bus_budget > rem_chests * 14 {
                // On p4+ expansions, the westernmost tower already sits inside p2/p3's live
                // solid-fuel thaw zone; give it a light starter charge so more RF goes to the
                // eastern cryogenic towers (`HT(180..296)`).
                14i64.min(per_bus_cap).min(bus_budget)
            } else if idx + 1 == bus_chests.len() {
                bus_budget.min(per_bus_cap)
            } else {
                (bus_budget / rem_chests).clamp(1, per_bus_cap).min(bus_budget)
            };
            if share <= 0 {
                if p4_boost {
                    continue;
                }
                break;
            }
            let _ = worker.act("put", json!({
                "position": character::point(*pos),
                "search_radius": 3.0,
                "entity_name": "wooden-chest",
                "slot": "chest",
                "items": { fuel: share },
            }));
            buffered += share;
            bus_budget -= share;
            rem -= share;
        }
    }
    let per_out_cap = if fuel == "rocket-fuel" {
        per_out_rf
    } else if fuel == "nuclear-fuel" {
        2
    } else {
        100
    };
    if rem > 0 && !outpost_chests.is_empty() {
        outpost_chests.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        let n = outpost_chests.len() as i64;
        for (idx, pos) in outpost_chests.iter().enumerate() {
            let share = if idx + 1 == outpost_chests.len() {
                rem.min(per_out_cap)
            } else {
                (rem / (n - idx as i64)).clamp(1, per_out_cap).min(rem)
            };
            if share <= 0 {
                break;
            }
            let _ = worker.act("put", json!({
                "position": character::point(*pos),
                "search_radius": 3.0,
                "entity_name": "wooden-chest",
                "slot": "chest",
                "items": { fuel: share },
            }));
            buffered += share;
            rem -= share;
        }
    }
    let mut starter_ice = 0i64;
    if ignite_power || topup_power {
        if let Some(pos) = layout
            .entities
            .iter()
            .find(|e| e.name == "chemical-plant")
            .map(|e| e.center())
        {
            let mut cur_ice = worker.inventory()?.get("ice").copied().unwrap_or(0);
            if cur_ice < 80 {
                let _ = worker.act("mine", json!({
                    "position": character::point(center),
                    "radius": 192.0,
                    "resource": "lithium-iceberg-big",
                    "until_item": "ice",
                    "until_count": 80,
                    "count": 80,
                    "exclude_areas": ctx.zones()?.1,
                }));
                cur_ice = worker.inventory()?.get("ice").copied().unwrap_or(0);
            }
            let n = cur_ice.min(80);
            if n > 0 {
                let _ = worker.act("put", json!({
                    "position": character::point(pos),
                    "search_radius": 3.0,
                    "entity_name": "chemical-plant",
                    "slot": "input",
                    "items": {"ice": n},
                }));
                starter_ice = n;
            }
        }
    }
    Ok(json!({
        "ok": true,
        "agent": agent_id,
        "fuel_source": "engineer_inventory",
        "fuel": fuel,
        "count": initial,
        "buffered": buffered,
        "standalone_towers": standalone_towers.len(),
        "bus_chests": bus_chests.len(),
        "outpost_chests": outpost_chests.len(),
        "starter_ice": starter_ice,
    }))
}

fn aquilo_booster_chests(
    ctx: &LogisticsContext,
    power_chests: &[(f64, f64)],
) -> (i64, Vec<(f64, f64)>, Vec<(f64, f64)>) {
    let (tower_cnt, all_chests): (i64, Vec<((f64, f64), bool)>) = ctx
        .with_snap(|snap| {
            let tc = snap
                .assets
                .assets
                .values()
                .filter(|a| a.owner == "ai" && a.name == "heating-tower")
                .count() as i64;
            let ch = snap
                .assets
                .assets
                .values()
                .filter(|a| a.owner == "ai" && a.name == "wooden-chest")
                .map(|a| ((a.x as f64 + 0.5, a.y as f64 + 0.5), a.module_id.ends_with(":outpost")))
                .collect::<Vec<_>>();
            (tc, ch)
        })
        .unwrap_or((0, Vec::new()));
    let mut bus_chests: Vec<(f64, f64)> = Vec::new();
    let mut outpost_chests: Vec<(f64, f64)> = Vec::new();
    for (pos, is_outpost) in all_chests {
        if power_chests
            .iter()
            .any(|pc| (pos.0 - pc.0).abs() <= 2.0 && (pos.1 - pc.1).abs() <= 2.0)
        {
            continue;
        }
        if is_outpost {
            outpost_chests.push(pos);
        } else {
            bus_chests.push(pos);
        }
    }
    (tower_cnt, bus_chests, outpost_chests)
}

fn distribute_aquilo_booster_fuel(
    worker: &Character,
    fuel: &str,
    mut rem: i64,
    bus_chests: &mut [(f64, f64)],
    outpost_chests: &[(f64, f64)],
) -> i64 {
    let mut buffered = 0i64;
    // Reserve ~24 RF per remote pumpjack/relay outpost (enough to hold >120°C for 25+ min),
    // keeping maximum fuel in the main bus / cryo-gap boosters so the whole production chain
    // stays well above 30°C during cold-start.
    let outpost_reserve = if rem > 0 && !outpost_chests.is_empty() && !bus_chests.is_empty() {
        let per_out = if fuel == "rocket-fuel" { 24 } else { (rem / (outpost_chests.len() as i64 + bus_chests.len() as i64 * 2).max(1)).max(1) };
        (per_out * outpost_chests.len() as i64).min(rem / 3)
    } else {
        0
    };
    let mut bus_budget = (rem - outpost_reserve).max(0);
    if bus_budget > 0 && !bus_chests.is_empty() {
        bus_chests.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        let n = bus_chests.len() as i64;
        for (idx, pos) in bus_chests.iter().enumerate() {
            let share = if idx + 1 == bus_chests.len() {
                bus_budget
            } else {
                (bus_budget / (n - idx as i64)).max(1).min(bus_budget)
            };
            if share <= 0 {
                break;
            }
            let _ = worker.act("put", json!({
                "position": character::point(*pos),
                "search_radius": 3.0,
                "entity_name": "wooden-chest",
                "slot": "chest",
                "items": { fuel: share },
            }));
            buffered += share;
            bus_budget -= share;
            rem -= share;
        }
    }
    if rem > 0 && !outpost_chests.is_empty() {
        let n = outpost_chests.len() as i64;
        for (idx, pos) in outpost_chests.iter().enumerate() {
            let share = if idx + 1 == outpost_chests.len() {
                rem
            } else {
                (rem / (n - idx as i64)).max(1).min(rem)
            };
            if share <= 0 {
                break;
            }
            let _ = worker.act("put", json!({
                "position": character::point(*pos),
                "search_radius": 3.0,
                "entity_name": "wooden-chest",
                "slot": "chest",
                "items": { fuel: share },
            }));
            buffered += share;
            rem -= share;
        }
    }
    buffered
}

/// Fuel Aquilo bus and remote outpost booster heating towers when a production plan reuses an
/// earlier standalone `heating_tower_power` plant (so `kickstart_heating_tower` did not re-run).
pub(crate) fn fuel_aquilo_boosters(ctx: &LogisticsContext, district_id: &str) -> Result<Json> {
    let ht_step = super::district::store(ctx)
        .ok()
        .and_then(|st| st.plans(Some(&ctx.surface())).ok())
        .and_then(|plans| {
            plans
                .values()
                .filter(|rec| rec.plan.district_id == district_id)
                .flat_map(|rec| rec.plan.steps.iter())
                .find(|s| s.kind == "heating_tower_power" && s.status == "done")
                .cloned()
        });
    let power_layout_chests: Vec<(f64, f64)> = ht_step
        .and_then(|s| installed_layout(&s.kind, &json!(s.params), &ctx.data()).ok())
        .map(|lay| {
            lay.entities
                .iter()
                .filter(|e| e.name == "wooden-chest")
                .map(|e| e.center())
                .collect()
        })
        .unwrap_or_default();
    let (_, mut bus_chests, outpost_chests) = aquilo_booster_chests(ctx, &power_layout_chests);
    let boosters = bus_chests.len() + outpost_chests.len();
    if boosters == 0 {
        return Ok(json!({"ok": true, "boosters": 0, "buffered": 0}));
    }
    let center = bus_chests
        .first()
        .or_else(|| outpost_chests.first())
        .copied()
        .unwrap_or((0.0, 0.0));
    let agent_id = surface_agent_id(ctx);
    let worker = Character::new(ctx, agent_id.clone(), 120.0);
    worker.command("spawn", json!({
        "surface": ctx.surface(),
        "position": character::point(center),
        "name": "Aquilo Kickstart Engineer",
        "no_starter_kit": true,
    }))?;
    worker.idle()?;
    let fuel_candidates = ["rocket-fuel", "solid-fuel", "nuclear-fuel", "coal", "carbon"];
    let wanted: std::collections::BTreeMap<String, i64> = fuel_candidates
        .iter()
        .map(|&f| (f.to_string(), 960))
        .collect();
    let _ = worker.act("collect", json!({
        "position": character::point((0.0, 0.0)),
        "radius": 256.0,
        "entity_names": ["steel-chest", "iron-chest", "cargo-landing-pad", "passive-provider-chest", "storage-chest"],
        "slot": "chest",
        "items": wanted,
        "ai_only": false,
    }));
    let inv = worker.inventory()?;
    let Some(fuel) = fuel_candidates
        .iter()
        .find(|&&item| inv.get(item).copied().unwrap_or(0) > 0)
        .copied()
    else {
        return Ok(json!({"ok": false, "boosters": boosters, "fuel_source": "none"}));
    };
    let rem = inv.get(fuel).copied().unwrap_or(0);
    let buffered = distribute_aquilo_booster_fuel(&worker, fuel, rem, &mut bus_chests, &outpost_chests);
    Ok(json!({
        "ok": buffered > 0,
        "agent": agent_id,
        "boosters": boosters,
        "fuel": fuel,
        "buffered": buffered,
    }))
}

/// Aquilo 低温产线首料导入（零作弊）：
/// 1. 从着陆补给箱取真实 holmium-plate 投入锂低温厂；
/// 2. 合法开采周边天然锂冰山（lithium-iceberg-big）获取真实 ice 与 lithium，投入融冰化工厂
///    （让 24 块黑启动太阳能板在十几秒内融出首批水灌满热交换器）及氟酮厂。
pub(crate) fn deliver_aquilo_starter_lithium(ctx: &LogisticsContext, plan: &crate::world::Plan) -> Result<Json> {
    let Some(bus) = ctx.bus_state(None) else {
        return Ok(json!({"ok": false, "reason": "no_bus"}));
    };
    let center = (bus.x0 as f64, bus.b as f64);
    let agent_id = surface_agent_id(ctx);
    let worker = Character::new(ctx, agent_id.clone(), 120.0);
    worker.command("spawn", json!({
        "surface": ctx.surface(),
        "position": character::point(center),
        "name": "Aquilo Kickstart Engineer",
        "no_starter_kit": true,
    }))?;
    worker.idle()?;
    let _ = worker.act("collect", json!({
        "position": character::point((0.0, 0.0)),
        "radius": 256.0,
        "entity_names": ["steel-chest", "iron-chest", "cargo-landing-pad", "passive-provider-chest", "storage-chest"],
        "slot": "chest",
        "items": {"holmium-plate": 50, "lithium": 50},
        "ai_only": false,
    }));
    let lithium_mod = plan.steps.iter().find(|s| {
        matches!(s.kind.as_str(), "sa_cryo" | "chemical_cell" | "sa_chem_fluid")
            && s.params.get("recipe").and_then(Json::as_str) == Some("lithium")
    }).and_then(|s| s.module_id.as_deref()).and_then(|id| bus.module(id));
    let fk_mod = plan.steps.iter().find(|s| {
        s.kind == "sa_cryo" && s.params.get("recipe").and_then(Json::as_str) == Some("fluoroketone")
    }).and_then(|s| s.module_id.as_deref()).and_then(|id| bus.module(id));
    let furnace_mod = plan.steps.iter().find(|s| {
        s.kind == "smelting" && s.params.get("product").and_then(Json::as_str) == Some("lithium-plate")
    }).and_then(|s| s.module_id.as_deref()).and_then(|id| bus.module(id));
    let water_mod = plan.steps.iter().find(|s| {
        matches!(s.kind.as_str(), "sa_chem_fluid" | "sa_cryo" | "chemical_cell")
            && s.params.get("recipe").and_then(Json::as_str) == Some("ice-melting")
    }).and_then(|s| s.module_id.as_deref()).and_then(|id| bus.module(id));
    if lithium_mod.is_none() && fk_mod.is_none() && furnace_mod.is_none() && water_mod.is_none() {
        return Ok(json!({"ok": true, "skipped": "no_starter_targets"}));
    }
    let inv = worker.inventory()?;
    let mut delivered_holmium = 0i64;
    let holmium = inv.get("holmium-plate").copied().unwrap_or(0);
    if holmium > 0 {
        if let Some(m) = lithium_mod {
            if let Some(plant) = m.entities.iter().find(|e| matches!(e.name.as_str(), "cryogenic-plant" | "chemical-plant")) {
                let n = holmium.min(50);
                worker.act("put", json!({
                    "position": character::point(plant.center()),
                    "search_radius": 3.0,
                    "entity_name": plant.name,
                    "slot": "input",
                    "items": {"holmium-plate": n},
                }))?;
                delivered_holmium = n;
            }
        }
    }
    let mut inv2 = worker.inventory()?;
    let mut ice = inv2.get("ice").copied().unwrap_or(0);
    let mut lithium = inv2.get("lithium").copied().unwrap_or(0);
    let target_lithium = match (furnace_mod.is_some(), fk_mod.is_some()) {
        (true, true) => 30,
        (true, false) => 24,
        (false, true) => 10,
        (false, false) => 0,
    };
    if target_lithium > 0 && lithium < target_lithium {
        let _ = worker.act("mine", json!({
            "position": character::point(center),
            "radius": 192.0,
            "resource": "lithium-iceberg-big",
            "until_item": "lithium",
            "until_count": target_lithium,
            "count": target_lithium,
            "exclude_areas": ctx.zones()?.1,
        }));
        inv2 = worker.inventory()?;
        ice = inv2.get("ice").copied().unwrap_or(0);
        lithium = inv2.get("lithium").copied().unwrap_or(0);
    }
    if water_mod.is_some() && ice < 80 {
        let _ = worker.act("mine", json!({
            "position": character::point(center),
            "radius": 192.0,
            "resource": "lithium-iceberg-big",
            "until_item": "ice",
            "until_count": 80,
            "count": 80,
            "exclude_areas": ctx.zones()?.1,
        }));
        inv2 = worker.inventory()?;
        ice = inv2.get("ice").copied().unwrap_or(0);
        lithium = inv2.get("lithium").copied().unwrap_or(0);
    }
    let mut delivered_ice = 0i64;
    if ice > 0 {
        let ht_step = plan
            .steps
            .iter()
            .find(|s| s.kind == "heating_tower_power" && s.status == "done")
            .cloned()
            .or_else(|| {
                super::district::store(ctx)
                    .ok()
                    .and_then(|st| st.plans(Some(&ctx.surface())).ok())
                    .and_then(|plans| {
                        plans
                            .values()
                            .filter(|rec| rec.plan.district_id == plan.district_id)
                            .flat_map(|rec| rec.plan.steps.iter())
                            .find(|s| s.kind == "heating_tower_power" && s.status == "done")
                            .cloned()
                    })
            });
        let power_plant_pos = ht_step
            .and_then(|s| installed_layout(&s.kind, &json!(s.params), &ctx.data()).ok())
            .and_then(|lay| {
                lay.entities
                    .iter()
                    .find(|e| e.name == "chemical-plant")
                    .map(|e| e.center())
            });
        let mut ice_rem = ice;
        if let Some(pos) = power_plant_pos {
            let n = ice_rem.min(80);
            if n > 0 {
                let _ = worker.act("put", json!({
                    "position": character::point(pos),
                    "search_radius": 3.0,
                    "entity_name": "chemical-plant",
                    "slot": "input",
                    "items": {"ice": n},
                }));
                delivered_ice += n;
                ice_rem -= n;
            }
        }
        if ice_rem > 0 {
            if let Some(plant) = water_mod.and_then(|m| {
                m.entities
                    .iter()
                    .find(|e| matches!(e.name.as_str(), "chemical-plant" | "cryogenic-plant"))
            }) {
                let n = ice_rem.min(40);
                let _ = worker.act("put", json!({
                    "position": character::point(plant.center()),
                    "search_radius": 3.0,
                    "entity_name": plant.name,
                    "slot": "input",
                    "items": {"ice": n},
                }));
                delivered_ice += n;
            }
        }
    }
    let mut delivered_lithium = 0i64;
    if lithium > 0 {
        let for_fk = if fk_mod.is_some() {
            if furnace_mod.is_some() {
                (lithium / 5).clamp(2, 6).min(lithium)
            } else {
                lithium.min(10)
            }
        } else {
            0
        };
        let mut delivered_fk = 0i64;
        if for_fk > 0 {
            if let Some(plant) = fk_mod.and_then(|m| m.entities.iter().find(|e| e.name == "cryogenic-plant")) {
                let _ = worker.act("put", json!({
                    "position": character::point(plant.center()),
                    "search_radius": 3.0,
                    "entity_name": "cryogenic-plant",
                    "slot": "input",
                    "items": {"lithium": for_fk},
                }));
                delivered_fk = for_fk;
                delivered_lithium += for_fk;
            }
        }
        let for_furnace = if furnace_mod.is_some() {
            (lithium - delivered_fk).max(0)
        } else {
            0
        };
        if for_furnace > 0 {
            if let Some(furnace) = furnace_mod.and_then(|m| m.entities.iter().find(|e| e.name == "electric-furnace")) {
                let _ = worker.act("put", json!({
                    "position": character::point(furnace.center()),
                    "search_radius": 3.0,
                    "entity_name": "electric-furnace",
                    "slot": "input",
                    "items": {"lithium": for_furnace},
                }));
                delivered_lithium += for_furnace;
            }
        }
    }
    Ok(json!({
        "ok": delivered_holmium > 0 || delivered_lithium > 0 || delivered_ice > 0,
        "agent": agent_id,
        "source": if delivered_holmium > 0 { "landing_supply+iceberg" } else { "lithium-iceberg-big" },
        "holmium_plate": delivered_holmium,
        "ice": delivered_ice,
        "lithium": delivered_lithium,
    }))
}

pub(super) fn installed_layout(kind: &str, params: &Json, data: &GameData) -> Result<Layout> {
    let (x, y): Tile = serde_json::from_value(params["_at"].clone())?;
    let layout = production::layout(kind, params, data)?;
    if kind == "power" {
        let rotation = params["_dir"].as_i64().unwrap_or(0) / 4;
        let layout = layout.rotated(rotation)?;
        let pump = layout.entities.iter().find(|entity| entity.name == "offshore-pump")
            .ok_or_else(|| Error::Command("蒸汽电站布局缺少抽水泵".into()))?;
        return Ok(layout.moved(x - pump.x, y - pump.y));
    }
    let (left, top, _, _) = layout.bbox();
    Ok(layout.moved(x - left, y - top))
}


fn build_verified_rods(
    ctx: &LogisticsContext,
    candidates: Vec<crate::geometry::templates::base::Entity>,
    mode: &str,
    label: &str,
) -> Result<()> {
    if candidates.is_empty() {
        return Ok(());
    }
    let surface = ctx.surface();
    let check = ctx.bridge().call("check_placement", json!({
        "surface": surface,
        "mode": mode,
        "entities": ctx.to_specs(&candidates),
    }))?;
    let mut bad = HashSet::new();
    for conflict in check.list_of("conflicts") {
        if let Some(i) = conflict["i"].as_u64().and_then(|v| v.checked_sub(1)) {
            bad.insert(i as usize);
        }
    }
    let ok_rods: Vec<_> = candidates
        .into_iter()
        .enumerate()
        .filter(|(idx, _)| !bad.contains(idx))
        .map(|(_, e)| e)
        .collect();
    if ok_rods.is_empty() {
        return Ok(());
    }
    let built = ctx.bridge().call("build", json!({
        "entities": ctx.to_specs(&ok_rods),
        "surface": surface,
        "mode": mode,
        "label": label,
        "atomic": true,
    }))?;
    if built["accepted"] == true {
        if let Some(job) = built["job"].as_i64() {
            let status = ctx.wait_job(job, 60.0)?;
            if status["state"] == "done" && ctx.store.is_some() {
                let mut tx = WorldTransaction::new(label);
                tx.upsert_assets = entities_to_asset_records(
                    &entlikes(&ok_rods),
                    "ai",
                    &ctx.active_district_id(),
                    label,
                    label,
                    false,
                );
                super::district::store(ctx)?.commit_tx(&tx, Some(&surface))?;
            }
        }
    }
    Ok(())
}

fn existing_fulgora_rods(ctx: &LogisticsContext) -> Result<Vec<((f64, f64), f64)>> {
    let cov = ctx.bridge().call("lightning_coverage", json!({"surface": ctx.surface()}))?;
    let mut out = Vec::new();
    for a in cov.list_of("attractors") {
        let name = a["name"].as_str().unwrap_or("");
        let fallback = match name {
            "lightning-collector" => 25.0,
            "lightning-rod" => 15.0,
            _ => continue,
        };
        let raw = a["range"]
            .as_f64()
            .or_else(|| a["radius"].as_f64())
            .filter(|&r| r > 0.0)
            .unwrap_or(fallback);
        let radius = (raw - 0.5).max(1.0);
        if let (Some(x), Some(y)) = (a["x"].as_f64(), a["y"].as_f64()) {
            out.push(((x, y), radius));
        }
    }
    Ok(out)
}

/// Shield a Fulgora bus footprint along its north and south edges before modules
/// are built so lightning storms cannot destroy poles, belts, or fluid stubs.
pub(super) fn shield_bus_lightning(ctx: &LogisticsContext, mode: &str) -> Result<()> {
    if mode == "ghost" || crate::rules::surface_ctx::canonical_planet(&ctx.surface()) != "fulgora" {
        return Ok(());
    }
    let data = ctx.data();
    if !ctx.tech().entity_enabled("lightning-rod", &data) {
        return Ok(());
    }
    let Some(bus) = ctx.bus_state(None) else {
        return Ok(());
    };
    let mut rods = existing_fulgora_rods(ctx)?;
    let x_start = bus.x0;
    let x_end = bus.end_x.max(bus.x0 + 168);
    let grid = ctx.scan_grid(x_start - 8, bus.b - 30, x_end + 12, bus.b + 30)?;
    let (_, banned) = ctx.zones()?;
    let mut taken: HashSet<Tile> = HashSet::new();
    let mut planned = Vec::new();
    let mut xs: Vec<i64> = (x_start..=x_end).step_by(12).collect();
    if xs.last().copied() != Some(x_end) {
        xs.push(x_end);
    }
    let rows: [&[i64]; 2] = [
        &[bus.b - 23, bus.b - 24, bus.b - 25],
        &[bus.b + 23, bus.b + 24, bus.b + 25],
    ];
    for &x in &xs {
        for &y_opts in &rows {
            let target = (x as f64 + 0.5, y_opts[0] as f64 + 0.5);
            if rods.iter().any(|&(pos, _)| dist_f(pos, target) <= 11.0) {
                continue;
            }
            let mut placed = None;
            'spot: for &ty in y_opts {
                for dx in [0, 1, -1, 2, -2, 3, -3] {
                    let tx = x + dx;
                    // Keep the scrap recycler south inlet approach clear.
                    if (tx - (bus.x0 + 4)).abs() <= 1 && (ty - (bus.b + 22)).abs() <= 1 {
                        continue;
                    }
                    let tile = (tx, ty);
                    if taken.contains(&tile)
                        || !crate::perception::scanner::is_site_free_ch(grid.at(tile))
                        || crate::logistics::base::is_tile_in_boxes(tile, &banned)
                    {
                        continue;
                    }
                    placed = Some(tile);
                    break 'spot;
                }
            }
            if let Some((tx, ty)) = placed {
                let ent = crate::geometry::templates::base::make(
                    &data,
                    "lightning-rod",
                    tx,
                    ty,
                    crate::geometry::templates::base::N,
                )?;
                taken.insert((tx, ty));
                rods.push(((tx as f64 + 0.5, ty as f64 + 0.5), 14.5));
                planned.push(ent);
            }
        }
    }
    build_verified_rods(ctx, planned, mode, "fulgora-bus-shield")
}

/// Protect a specific set of Fulgora tiles (e.g. newly built mines, belts,
/// pipes, pumps, or power relays) with nearby 1x1 lightning rods so every tile
/// stays strictly inside Factorio's 15-tile lightning-rod protection radius.
pub(super) fn shield_tiles_lightning(
    ctx: &LogisticsContext,
    tiles: &[Tile],
    mode: &str,
    avoid_future_bus: bool,
) -> Result<()> {
    if mode == "ghost"
        || tiles.is_empty()
        || crate::rules::surface_ctx::canonical_planet(&ctx.surface()) != "fulgora"
    {
        return Ok(());
    }
    let data = ctx.data();
    if !ctx.tech().entity_enabled("lightning-rod", &data) {
        return Ok(());
    }
    let (_, banned) = ctx.zones()?;
    let active_bus = if avoid_future_bus {
        ctx.bus_state(None)
    } else {
        None
    };
    let blocks_future_bus = |tile: Tile| -> bool {
        let Some(bus) = active_bus.as_ref() else {
            return false;
        };
        let future_x1 = bus.end_x.max(bus.x0 + 180) + 64;
        // Never place rods inside bus lanes or the tap/feed corridor.
        if tile.0 >= bus.x0 - 4
            && tile.0 < future_x1
            && tile.1 >= bus.b - 22
            && tile.1 < bus.b + bus.corridor
        {
            return true;
        }
        // In the module band, keep future eastward slots and inter-module holes clear,
        // while allowing 1x1 interior gaps inside already-built modules to shield the bus center.
        if tile.1 >= bus.b + bus.corridor && tile.1 < bus.b + 24 {
            if tile.0 > bus.end_x && tile.0 < future_x1 {
                return true;
            }
            if tile.0 >= bus.x0
                && tile.0 <= bus.end_x
                && !bus
                    .modules
                    .iter()
                    .any(|m| tile.0 >= m.x && tile.0 < m.x + m.width)
            {
                return true;
            }
        }
        false
    };
    let mut taken: HashSet<Tile> = tiles.iter().copied().collect();
    for _pass in 0..2 {
        let mut rods = existing_fulgora_rods(ctx)?;
        let mut exposed: Vec<(f64, f64)> = tiles
            .iter()
            .map(|&(x, y)| (x as f64 + 0.5, y as f64 + 0.5))
            .filter(|&pt| rods.iter().all(|&(pos, rad)| dist_f(pos, pt) > rad))
            .collect();
        if exposed.is_empty() {
            return Ok(());
        }
        let mut planned = Vec::new();
        while let Some(pt) = exposed.first().copied() {
            let (cx, cy) = (pt.0.floor() as i64, pt.1.floor() as i64);
            let grid = ctx.scan_grid(cx - 15, cy - 15, cx + 16, cy + 16)?;
            let mut best: Option<(usize, i64, Tile)> = None;
            for r in 1..=13_i64 {
                for dy in -r..=r {
                    for dx in -r..=r {
                        if dx.abs().max(dy.abs()) != r {
                            continue;
                        }
                        if (dx * dx + dy * dy) as f64 > 13.5 * 13.5 {
                            continue;
                        }
                        let tile = (cx + dx, cy + dy);
                        if taken.contains(&tile)
                            || !crate::perception::scanner::is_site_free_ch(grid.at(tile))
                            || crate::logistics::base::is_tile_in_boxes(tile, &banned)
                            || blocks_future_bus(tile)
                        {
                            continue;
                        }
                        let center = (tile.0 as f64 + 0.5, tile.1 as f64 + 0.5);
                        let cov_n = exposed.iter().filter(|&&q| dist_f(center, q) <= 13.5).count();
                        let d2 = dx * dx + dy * dy;
                        if best.is_none_or(|(bc, bd, _)| cov_n > bc || (cov_n == bc && d2 < bd)) {
                            best = Some((cov_n, d2, tile));
                        }
                    }
                }
                if best.is_some() && r >= 4 {
                    break;
                }
            }
            let Some((_, _, (tx, ty))) = best else {
                exposed.remove(0);
                continue;
            };
            let ent = crate::geometry::templates::base::make(
                &data,
                "lightning-rod",
                tx,
                ty,
                crate::geometry::templates::base::N,
            )?;
            let center = (tx as f64 + 0.5, ty as f64 + 0.5);
            taken.insert((tx, ty));
            rods.push((center, 14.5));
            planned.push(ent);
            exposed.retain(|&q| dist_f(center, q) > 13.5);
            if planned.len() >= 48 {
                break;
            }
        }
        if planned.is_empty() {
            break;
        }
        build_verified_rods(ctx, planned, mode, "fulgora-shield")?;
    }
    Ok(())
}

/// Shield all logistics supply records (mines, belts, pipes, pumps) and AI assets
/// for the active Fulgora district that lie outside existing lightning-rod coverage.
pub(crate) fn shield_fulgora_logistics(
    ctx: &LogisticsContext,
    mode: &str,
    avoid_future_bus: bool,
) -> Result<()> {
    if mode == "ghost" || crate::rules::surface_ctx::canonical_planet(&ctx.surface()) != "fulgora" {
        return Ok(());
    }
    let mut tiles: Vec<Tile> = Vec::new();
    if let Ok(sup) = crate::logistics::mining::Supplier::new(ctx.clone()) {
        for rec in sup.recs.values() {
            for e in &rec.entities {
                tiles.push(e.tile());
            }
        }
    }
    if let Some(extra) = ctx.with_snap(|snap| {
        snap.assets
            .assets
            .values()
            .filter(|a| a.owner == "ai" && a.name != "lightning-rod" && a.name != "lightning-collector")
            .map(|a| (a.x, a.y))
            .collect::<Vec<_>>()
    }) {
        tiles.extend(extra);
    }
    tiles.sort_unstable();
    tiles.dedup();
    shield_tiles_lightning(ctx, &tiles, mode, avoid_future_bus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::Settings;
    use crate::core::rcon::Bridge;
    use crate::perception::scanner::PerceptionEngine;
    use crate::rules::tech::TechState;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, RwLock};

    struct RelayMockBridge {
        surface: String,
        tiles: HashMap<Tile, char>,
        /// Hidden placement conflicts (not visible in scan_area, only in check_placement/build).
        hidden_conflicts: HashSet<Tile>,
        initial_networks: Json,
        built: Mutex<Vec<Json>>,
        check_calls: Mutex<usize>,
    }

    impl RelayMockBridge {
        fn new(
            tiles: HashMap<Tile, char>,
            hidden_conflicts: HashSet<Tile>,
            initial_networks: Json,
        ) -> Self {
            Self {
                surface: "gleba".into(),
                tiles,
                hidden_conflicts,
                initial_networks,
                built: Mutex::new(Vec::new()),
                check_calls: Mutex::new(0),
            }
        }
    }

    impl Bridge for RelayMockBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "generate_chunks" => Ok(json!({"missing": 0, "chunks": 1})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false})),
                "scan_area" => {
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let y0 = area[0][1].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let y1 = area[1][1].as_i64().unwrap();
                    let mut rows = Vec::with_capacity((y1 - y0) as usize);
                    for y in y0..y1 {
                        let mut line = String::with_capacity((x1 - x0) as usize);
                        for x in x0..x1 {
                            line.push(*self.tiles.get(&(x, y)).unwrap_or(&'.'));
                        }
                        rows.push(json!(line));
                    }
                    Ok(json!({"surface": self.surface, "x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows, "belts": []}))
                }
                "check_placement" => {
                    *self.check_calls.lock().unwrap() += 1;
                    let entities = args["entities"].as_array().cloned().unwrap_or_default();
                    let mut conflicts = Vec::new();
                    for (idx, spec) in entities.iter().enumerate() {
                        let name = spec["n"].as_str().or_else(|| spec["name"].as_str()).unwrap_or("");
                        let x = spec["x"].as_f64().unwrap();
                        let y = spec["y"].as_f64().unwrap();
                        let big = matches!(name, "big-electric-pole" | "substation");
                        let footprint: Vec<Tile> = if big {
                            let cx = x.round() as i64;
                            let cy = y.round() as i64;
                            vec![(cx - 1, cy - 1), (cx, cy - 1), (cx - 1, cy), (cx, cy)]
                        } else {
                            vec![(x.floor() as i64, y.floor() as i64)]
                        };
                        if footprint.iter().any(|t| self.hidden_conflicts.contains(t) || self.tiles.get(t) == Some(&'W')) {
                            conflicts.push(json!({"i": idx + 1, "name": name, "x": x, "y": y, "reason": "blocked"}));
                        }
                    }
                    Ok(json!({
                        "preflight": {"ok": entities.len() - conflicts.len(), "conflict": conflicts.len()},
                        "conflicts": conflicts,
                    }))
                }
                "build" => {
                    let entities = args["entities"].as_array().cloned().unwrap_or_default();
                    self.built.lock().unwrap().extend(entities);
                    Ok(json!({"accepted": true, "job": 901}))
                }
                "job_status" => Ok(json!({"id": 901, "state": "done"})),
                "pole_networks" => {
                    let built = self.built.lock().unwrap();
                    if built.is_empty() {
                        Ok(self.initial_networks.clone())
                    } else {
                        // Simulate all poles merged into powered network 107 once built.
                        let mut merged_poles = Vec::new();
                        for net in self.initial_networks.list_of("networks") {
                            merged_poles.extend(net.list_of("poles").iter().cloned());
                        }
                        for spec in built.iter() {
                            merged_poles.push(json!([spec["x"], spec["y"]]));
                        }
                        Ok(json!({"networks": [{
                            "id": 107, "poles": merged_poles, "gen_ready": 43, "consumers": 34, "starved": 0
                        }]}))
                    }
                }
                other => Err(Error::Command(format!("unexpected mock call: {other}"))),
            }
        }
    }

    fn mock_ctx(bridge: Arc<RelayMockBridge>, tech: TechState) -> LogisticsContext {
        let mut settings = Settings::default();
        settings.surface = "gleba".into();
        let settings = Arc::new(RwLock::new(settings));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(tech),
        ));
        LogisticsContext::new(settings, perception, None, None, None)
    }

    #[test]
    fn overloaded_grid_can_link_to_a_different_healthy_generator_network() {
        let main = json!({"id":1,"gen_ready":2,"starved":55});
        let steam = json!({"id":50,"gen_ready":40,"starved":0});
        let other_shortage = json!({"id":7,"gen_ready":4,"starved":2});
        let no_generation = json!({"id":8,"gen_ready":0,"starved":3});
        assert!(can_support_grid(&main, &steam));
        assert!(!can_support_grid(&main, &main));
        assert!(!can_support_grid(&main, &other_shortage));
        assert!(!can_support_grid(&main, &no_generation));
        assert!(can_support_grid(&no_generation, &main));
    }

    #[test]
    fn steam_repair_and_refueling_keep_the_recorded_shoreline_anchor() {
        let data = crate::rules::gamedata::bundled_space_age();
        for direction in [0, 4, 8, 12] {
            let layout = installed_layout("power", &json!({
                "boilers":2,"fuel":"coal","belt":"transport-belt","pole":"small-electric-pole",
                "inserter":"burner-inserter","_at":[1456,622],"_dir":direction
            }), &data).unwrap();
            let pump = layout.entities.iter().find(|e| e.name == "offshore-pump").unwrap();
            assert_eq!(pump.tile(), (1456, 622));
            assert_eq!(pump.d, direction);
            let fuel = layout.ports.iter().find(|p| p.name == "fuel").unwrap();
            assert_eq!(fuel.d, (12 + direction) % 16);
            assert!(!layout.occupied(fuel.outside()));
        }
    }

    #[test]
    fn plan_grid_relay_avoids_preflight_conflicts_and_links_r10_endpoints() {
        // Hidden preflight conflicts along x = -16..-14 at y = 0..10 (simulating unmapped edge blockers).
        let mut hidden = HashSet::new();
        for x in -17..=-13 {
            for y in 0..=10 {
                hidden.insert((x, y));
            }
        }
        let nets = json!({"networks": [
            {"id": 108, "poles": [[-14.5, 23.5]], "gen_ready": 0, "consumers": 34, "starved": 34},
            {"id": 107, "poles": [[-16.0, -18.0]], "gen_ready": 43, "consumers": 0, "starved": 0}
        ]});
        let bridge = Arc::new(RelayMockBridge::new(HashMap::new(), hidden.clone(), nets));
        let ctx = mock_ctx(bridge.clone(), TechState::everything());
        let res = link(&ctx, "instant", 400.0, false, true).unwrap();
        assert_eq!(res["ok"], true, "link result: {res}");
        assert_eq!(res["links"][0]["state"], "done");
        assert_eq!(res["links"][0]["observed_power_network"], 107);
        assert!(*bridge.check_calls.lock().unwrap() >= 2, "expected conflict retry");
        let built = bridge.built.lock().unwrap();
        assert!(!built.is_empty());
        for spec in built.iter() {
            let t = (spec["x"].as_f64().unwrap().floor() as i64, spec["y"].as_f64().unwrap().floor() as i64);
            assert!(!hidden.contains(&t), "placed pole on hidden conflict tile {t:?}");
        }
    }

    #[test]
    fn link_falls_back_to_big_electric_pole_across_gleba_wetland() {
        // 16-tile wetland barrier blocks small-electric-pole (7.5) and medium-electric-pole (9.0),
        // requiring automatic fallback to unlocked big-electric-pole (32.0).
        let mut tiles = HashMap::new();
        for x in -150..=150 {
            for y in 6..22 {
                tiles.insert((x, y), 'W');
            }
        }
        let nets = json!({"networks": [
            {"id": 201, "poles": [[0.5, 0.5]], "gen_ready": 0, "consumers": 5, "starved": 5},
            {"id": 202, "poles": [[0.5, 28.5]], "gen_ready": 10, "consumers": 0, "starved": 0}
        ]});
        let bridge = Arc::new(RelayMockBridge::new(tiles, HashSet::new(), nets));
        let ctx = mock_ctx(bridge.clone(), TechState::everything());
        let res = link(&ctx, "instant", 400.0, false, true).unwrap();
        assert_eq!(res["ok"], true, "wetland link result: {res}");
        assert_eq!(res["links"][0]["pole"], "big-electric-pole");
        assert_eq!(res["links"][0]["state"], "done");
        assert_eq!(res["links"][0]["observed_power_network"], 107);
    }

    #[test]
    fn link_falls_back_to_alternate_pole_pair_when_nearest_pair_is_walled_off() {
        // Box in the nearest pole (0.5, 0.5) with a huge wall of water so no pole can connect to it,
        // while a second pole (40.5, 0.5) on the same starved network has a clear path.
        let mut tiles = HashMap::new();
        for x in -15..=15 {
            for y in -15..=15 {
                tiles.insert((x, y), 'W');
            }
        }
        let nets = json!({"networks": [
            {"id": 301, "poles": [[0.5, 0.5], [40.5, 0.5]], "gen_ready": 0, "consumers": 5, "starved": 5},
            {"id": 302, "poles": [[0.5, 20.5], [40.5, 20.5]], "gen_ready": 10, "consumers": 0, "starved": 0}
        ]});
        let mut tech = TechState::default();
        tech.enabled.insert("small-electric-pole".into());
        let bridge = Arc::new(RelayMockBridge::new(tiles, HashSet::new(), nets));
        let ctx = mock_ctx(bridge, tech);
        let res = link(&ctx, "instant", 400.0, false, true).unwrap();
        assert_eq!(res["ok"], true, "alternate pair link result: {res}");
        assert_eq!(res["links"][0]["state"], "done");
        assert_eq!(res["links"][0]["from"], json!([40.5, 0.5]));
    }

    #[test]
    fn surface_agent_id_isolates_non_nauvis_planets_from_nauvis_main() {
        for (surf, expected) in [
            ("nauvis", "main"),
            ("aquilo", "main-aquilo"),
            ("gleba", "main-gleba"),
            ("fulgora", "main-fulgora"),
            ("vulcanus", "main-vulcanus"),
        ] {
            let bridge = Arc::new(RelayMockBridge::new(HashMap::new(), HashSet::new(), json!({"networks": []})));
            let settings = Arc::new(RwLock::new(Settings {
                surface: surf.into(),
                ..Settings::default()
            }));
            let perception = Arc::new(PerceptionEngine::new(
                settings.clone(),
                bridge,
                Some(crate::rules::gamedata::bundled_space_age()),
                Some(TechState::everything()),
            ));
            let ctx = LogisticsContext::new(settings, perception, None, None, None);
            assert_eq!(surface_agent_id(&ctx), expected, "surface={surf}");
        }
    }

    #[test]
    fn aquilo_kickstart_and_starter_lithium_do_not_collide_with_existing_nauvis_main() {
        struct CrossSurfaceAgentBridge {
            agents: Mutex<HashMap<String, String>>,
            spawns: Mutex<Vec<(String, String, bool)>>,
            inv: Mutex<HashMap<String, i64>>,
        }

        impl Bridge for CrossSurfaceAgentBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "allow_cheats": false, "free_materials": false})),
                    "control_agent" => {
                        let id = args["id"].as_str().unwrap_or("main").to_string();
                        let action = args["action"].as_str().unwrap_or("");
                        let params = &args["params"];
                        match action {
                            "spawn" => {
                                let surf = params["surface"].as_str().unwrap_or("nauvis").to_string();
                                let no_kit = params["no_starter_kit"].as_bool().unwrap_or(false);
                                let mut agents = self.agents.lock().unwrap();
                                if let Some(old_surf) = agents.get(&id) {
                                    if old_surf != &surf {
                                        return Err(Error::Command(format!(
                                            "AI 工程师 {id} 已存在于地表 {old_surf}，不能跨地表复用同一 ID"
                                        )));
                                    }
                                } else {
                                    agents.insert(id.clone(), surf.clone());
                                }
                                self.spawns.lock().unwrap().push((id, surf.clone(), no_kit));
                                Ok(json!({"ok": true, "surface": surf, "starter_kit_given": false}))
                            }
                            "status" => {
                                let surf = self.agents.lock().unwrap().get(&id).cloned().unwrap_or_default();
                                Ok(json!({"alive": true, "surface": surf, "state": "IDLE", "queue": 0, "task": null}))
                            }
                            "inventory" => {
                                let items: serde_json::Map<String, Json> = self
                                    .inv
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .filter(|(_, &n)| n > 0)
                                    .map(|(k, &v)| (k.clone(), json!(v)))
                                    .collect();
                                Ok(json!({"items": items}))
                            }
                            "collect" => {
                                if params["items"].get("rocket-fuel").is_some() {
                                    *self.inv.lock().unwrap().entry("rocket-fuel".into()).or_default() += 120;
                                }
                                Ok(json!({"ok": true}))
                            }
                            "mine" => {
                                if let Some(item) = params["until_item"].as_str() {
                                    let count = params["until_count"].as_i64().unwrap_or(1);
                                    *self.inv.lock().unwrap().entry(item.into()).or_default() += count;
                                }
                                Ok(json!({"ok": true}))
                            }
                            "refuel" => {
                                if let Some(fuel) = params["fuel"].as_str() {
                                    let amt = params["amount"].as_i64().unwrap_or(0);
                                    let mut inv = self.inv.lock().unwrap();
                                    let cur = inv.entry(fuel.into()).or_default();
                                    *cur = (*cur - amt).max(0);
                                }
                                Ok(json!({"ok": true}))
                            }
                            "put" => {
                                if let Some(obj) = params["items"].as_object() {
                                    let mut inv = self.inv.lock().unwrap();
                                    for (k, v) in obj {
                                        let cur = inv.entry(k.clone()).or_default();
                                        *cur = (*cur - v.as_i64().unwrap_or(0)).max(0);
                                    }
                                }
                                Ok(json!({"ok": true}))
                            }
                            other => Err(Error::Command(format!("unexpected control_agent action: {other}"))),
                        }
                    }
                    other => Err(Error::Command(format!("unexpected mock call: {other}"))),
                }
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "fai-r3-aquilo-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let store = crate::world::WorldStore::new(&tmp, "aquilo");
        let data = crate::rules::gamedata::bundled_space_age();
        let mut bus_state = crate::geometry::bus_layout::BusState::new(0, 0);
        let fk_ent = crate::geometry::templates::base::make(&data, "cryogenic-plant", 20, 10, 0).unwrap();
        let mut fur_ent = crate::geometry::templates::base::make(&data, "electric-furnace", 30, 10, 0).unwrap();
        fur_ent.recipe = Some("lithium-plate".into());
        bus_state.modules.push(crate::geometry::bus_layout::ModuleRec {
            id: "m-fk".into(),
            name: "fk".into(),
            kind: "sa_cryo".into(),
            x: 20,
            y: 10,
            width: 5,
            height: 5,
            entities: vec![fk_ent],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });
        bus_state.modules.push(crate::geometry::bus_layout::ModuleRec {
            id: "m-fur".into(),
            name: "fur".into(),
            kind: "smelting".into(),
            x: 30,
            y: 10,
            width: 3,
            height: 3,
            entities: vec![fur_ent],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });
        let mut init_tx = WorldTransaction::new("seed-aquilo-bus");
        init_tx.set_active_district = Some("bus-aquilo".into());
        init_tx.district_data_updates.insert(
            "bus-aquilo".into(),
            json!({"bus_state": serde_json::to_value(&bus_state).unwrap()}),
        );
        store.commit(&init_tx, Some("aquilo")).unwrap();

        let bridge = Arc::new(CrossSurfaceAgentBridge {
            agents: Mutex::new(HashMap::from([("main".into(), "nauvis".into())])),
            spawns: Mutex::new(Vec::new()),
            inv: Mutex::new(HashMap::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "aquilo".into(),
            agent_id: "main".into(),
            ..Settings::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store), Some("bus-aquilo".into()), None);

        let mut ht_step = PlanStep::new("s10-heating_tower_power", "heating_tower_power", "Aquilo HT");
        ht_step.status = "done".into();
        ht_step.params = crate::execution::district::map(json!({
            "target_mw": 9.6,
            "aquilo_heat": true,
            "use_collector": false,
            "fuel_item": "solid-fuel",
            "long_inserter": null,
            "acid_steam_engine": false,
            "acid_startup_solar": false,
            "tiers": {"belt": "fast-transport-belt", "inserter": "inserter", "pole": "small-electric-pole"},
            "_at": [-40, 10]
        }));
        let mut fk_step = PlanStep::new("s7-fluoroketone-hot", "sa_cryo", "fk");
        fk_step.module_id = Some("m-fk".into());
        fk_step.params = crate::execution::district::map(json!({"recipe": "fluoroketone"}));
        let mut fur_step = PlanStep::new("s5-lithium-plate", "smelting", "lp");
        fur_step.module_id = Some("m-fur".into());
        fur_step.params = crate::execution::district::map(json!({"product": "lithium-plate"}));
        let mut plan = crate::world::Plan::new("p1", "cryogenic-science-pack", 0.05);
        plan.steps = vec![ht_step.clone(), fk_step, fur_step];

        let ks = kickstart(&ctx, &ht_step, "instant").expect("Aquilo kickstart must not collide with Nauvis main");
        assert_eq!(ks["ok"], true, "kickstart result: {ks}");
        assert_eq!(ks["agent"], "main-aquilo");

        let li = deliver_aquilo_starter_lithium(&ctx, &plan)
            .expect("Aquilo starter lithium must not collide with Nauvis main");
        assert_eq!(li["ok"], true, "starter lithium result: {li}");
        assert_eq!(li["agent"], "main-aquilo");

        let agents = bridge.agents.lock().unwrap();
        assert_eq!(agents.get("main").map(String::as_str), Some("nauvis"));
        assert_eq!(agents.get("main-aquilo").map(String::as_str), Some("aquilo"));
        let spawns = bridge.spawns.lock().unwrap();
        assert_eq!(spawns.len(), 2);
        for (id, surf, no_kit) in spawns.iter() {
            assert_eq!(id, "main-aquilo");
            assert_eq!(surf, "aquilo");
            assert!(*no_kit, "Aquilo spawn must set no_starter_kit=true");
        }
        let inv = bridge.inv.lock().unwrap();
        assert_eq!(inv.get("pistol").copied().unwrap_or(0), 0);
        assert_eq!(inv.get("firearm-magazine").copied().unwrap_or(0), 0);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn link_anchors_links_unbootstrapped_generator_grid_and_commits_assets() {
        use crate::world::WorldStore;
        struct SyncPowerBridge {
            networks: Mutex<Json>,
            build_calls: Mutex<usize>,
            built_poles: Mutex<usize>,
        }
        impl Bridge for SyncPowerBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "generate_chunks" => Ok(json!({"missing": 0, "chunks": 1})),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false})),
                    "pole_networks" => Ok(self.networks.lock().unwrap().clone()),
                    "scan_area" => {
                        let area = args["area"].as_array().unwrap();
                        let x0 = area[0][0].as_i64().unwrap();
                        let y0 = area[0][1].as_i64().unwrap();
                        let x1 = area[1][0].as_i64().unwrap();
                        let y1 = area[1][1].as_i64().unwrap();
                        let rows = vec![json!(".".repeat((x1 - x0) as usize)); (y1 - y0) as usize];
                        Ok(json!({
                            "surface": "nauvis",
                            "x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0,
                            "rows": rows, "belts": []
                        }))
                    }
                    "check_placement" => Ok(json!({"preflight": {"conflict": 0, "exists": 0}, "conflicts": []})),
                    "build" => {
                        *self.build_calls.lock().unwrap() += 1;
                        *self.built_poles.lock().unwrap() +=
                            args["entities"].as_array().map(Vec::len).unwrap_or(0);
                        *self.networks.lock().unwrap() = json!({
                            "networks": [
                                {"id": 1, "poles": [[0.5, 0.5], [18.5, 0.5]], "gen_ready": 8, "gen_total": 10, "consumers": 23, "starved": 0}
                            ]
                        });
                        Ok(json!({"accepted": true, "job": 501}))
                    }
                    "job_status" => Ok(json!({"id": 501, "state": "done", "label": "grid-link:2:1"})),
                    other => Err(Error::Command(format!("unexpected cmd {other}"))),
                }
            }
        }

        // Unbootstrapped gas-sink grid: has its own steam engines (gen_total=2)
        // but gen_ready=0 and starved=0 on placement tick.
        let unpowered = json!({
            "networks": [
                {"id": 1, "poles": [[0.5, 0.5]], "gen_ready": 8, "gen_total": 8, "consumers": 20, "starved": 0},
                {"id": 2, "poles": [[18.5, 0.5]], "gen_ready": 0, "gen_total": 2, "consumers": 3, "starved": 0}
            ]
        });
        let bridge = Arc::new(SyncPowerBridge {
            networks: Mutex::new(unpowered),
            build_calls: Mutex::new(0),
            built_poles: Mutex::new(0),
        });
        let tmp = std::env::temp_dir().join(format!(
            "fai-power-sync-assets-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let store = WorldStore::new(&tmp, "nauvis");
        let data = crate::rules::gamedata::bundled_space_age();
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            ..Settings::default()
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
            Some("bus-nauvis-orbit".into()),
            None,
        );

        assert_eq!(anchors_power_status(&ctx, &[(18, 0)]).unwrap(), AnchorPowerStatus::Unpowered);
        assert_eq!(anchors_power_status(&ctx, &[(99, 99)]).unwrap(), AnchorPowerStatus::MissingPoles);

        // Inside deferred scope, link_anchors must not submit any build.
        {
            let _defer = enter_deferred_link_scope();
            let skipped = link_anchors(&ctx, "instant", 120.0, &[(18, 0)]).unwrap();
            assert_eq!(skipped["deferred"], true);
            assert_eq!(*bridge.build_calls.lock().unwrap(), 0);
        }

        // Synchronous link_anchors links the unbootstrapped grid and commits grid_link assets.
        let linked = link_anchors(&ctx, "instant", 120.0, &[(18, 0)]).unwrap();
        assert_eq!(linked["ok"], true);
        assert_eq!(*bridge.build_calls.lock().unwrap(), 1);
        let built_poles = *bridge.built_poles.lock().unwrap();
        assert!(built_poles > 0);
        let snap = store.snapshot(Some("nauvis")).unwrap();
        let grid_assets: Vec<_> = snap
            .assets
            .assets
            .values()
            .filter(|a| a.module_id == "grid-link:2:1")
            .collect();
        assert_eq!(grid_assets.len(), built_poles);
        assert!(grid_assets.iter().all(|a| a.owner == "ai" && a.district_id == "bus-nauvis-orbit"));
        assert_eq!(anchors_power_status(&ctx, &[(18, 0)]).unwrap(), AnchorPowerStatus::Powered);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn merge_generator_grids_unifies_new_steam_plant_with_idle_main_grid() {
        use crate::world::WorldStore;
        // Main Nauvis grid (net 1) is idle (`starved == 0`, `gen_ready == 14`) while newly built
        // Stage 11 steam plant (net 2) sits 24 tiles away (`starved == 0`, `gen_ready == 40`).
        // Standard `power::link` skips both; `merge_generator_grids` must bridge them into 1 grid.
        let tmp = std::env::temp_dir().join(format!(
            "fai-power-merge-idle-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let store = WorldStore::new(&tmp, "nauvis");
        let data = crate::rules::gamedata::bundled_space_age();
        let mut bus = crate::geometry::bus_layout::BusManager::create(
            0, 0, &[], "transport-belt", 6, 4, "small-electric-pole",
            &indexmap::IndexMap::new(), data.clone(), true,
        ).unwrap();
        bus.state.poles.push(crate::geometry::templates::base::make(&data, "small-electric-pole", 4, 4, 0).unwrap());
        let mut init_tx = WorldTransaction::new("seed-bus");
        init_tx.district_data_updates.insert(
            "bus-main".into(),
            json!({"bus_state": bus.to_value()}),
        );
        store.commit(&init_tx, Some("nauvis")).unwrap();

        let bus_pole = bus.full_layout().unwrap().entities.into_iter()
            .find(|e| data.poles.contains_key(&e.name))
            .expect("bus has pole");
        // Put net 1 pole on the actual bus pole tile so district_pole_anchors matches net 1.
        let (bx, by) = bus_pole.center();
        let nets = json!({
            "networks": [
                {"id": 1, "poles": [[bx, by]], "gen_ready": 14, "consumers": 200, "starved": 0},
                {"id": 2, "poles": [[bx + 24.0, by]], "gen_ready": 40, "consumers": 10, "starved": 0}
            ]
        });
        let bridge = Arc::new(RelayMockBridge::new(HashMap::new(), HashSet::new(), nets));
        let settings = Arc::new(RwLock::new(Settings { surface: "nauvis".into(), ..Settings::default() }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store), Some("bus-nauvis-late-science".into()), None);

        let standard = link(&ctx, "instant", 400.0, false, true).unwrap();
        assert!(standard.list_of("links").is_empty(), "idle grids are untouched by standard link");

        let gen_anchor = ((bx + 24.0).floor() as i64, by.floor() as i64);
        let merged = merge_generator_grids(&ctx, "instant", 512.0, &[gen_anchor]).unwrap();
        assert_eq!(merged["ok"], true, "merge failed: {merged}");
        assert_eq!(merged["power_state"], "merged");
        assert_eq!(merged.list_of("links").len(), 1);
        assert_eq!(merged["links"][0]["state"], "done");
        assert!(!bridge.built.lock().unwrap().is_empty(), "must place relay poles to unify idle grids");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn fulgora_sole_daytime_lightning_grid_does_not_fail_power_link() {
        let data = crate::rules::gamedata::bundled_space_age();
        let nets = json!({
            "networks": [
                {"id": 593, "poles": [[300.5, 174.5]], "gen_ready": 6, "consumers": 3, "starved": 3}
            ]
        });
        let bridge = Arc::new(RelayMockBridge::new(HashMap::new(), HashSet::new(), nets));
        let settings = Arc::new(RwLock::new(Settings { surface: "fulgora".into(), ..Settings::default() }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, None, Some("bus-fulgora-recycling".into()), None);
        let res = link(&ctx, "instant", 256.0, false, true).unwrap();
        assert_eq!(res["ok"], true, "sole daytime Fulgora lightning grid must pass power_link: {res}");
        assert_eq!(res["power_state"], "no_isolated_power_network");

        // Same invariant on Aquilo while heating_tower_power warms up on black-start solar.
        let aq_data = crate::rules::gamedata::bundled_space_age();
        let aq_nets = json!({
            "networks": [
                {"id": 3, "poles": [[-10.5, -10.5]], "gen_ready": 36, "consumers": 4, "starved": 4}
            ]
        });
        let aq_bridge = Arc::new(RelayMockBridge::new(HashMap::new(), HashSet::new(), aq_nets));
        let aq_settings = Arc::new(RwLock::new(Settings { surface: "aquilo".into(), ..Settings::default() }));
        let aq_perception = Arc::new(PerceptionEngine::new(
            aq_settings.clone(),
            aq_bridge,
            Some(aq_data),
            Some(TechState::everything()),
        ));
        let aq_ctx = LogisticsContext::new(aq_settings, aq_perception, None, Some("bus-aquilo-cryogenics".into()), None);
        let aq_res = link(&aq_ctx, "instant", 256.0, false, true).unwrap();
        assert_eq!(aq_res["ok"], true, "sole warming Aquilo grid must pass power_link: {aq_res}");
        assert_eq!(aq_res["power_state"], "no_isolated_power_network");
    }

    #[test]
    fn power_link_and_ready_poles_skip_five_wire_saturated_poles() {
        // Reproduces Stage 14 Nauvis p14 stone mine isolation: (-341.5,-18.5) on net 567 sat
        // 7.0 tiles from (-341.5,-11.5) on net 1, but (-341.5,-11.5) already had 5 copper wires
        // (Factorio's hard max). Both ready_poles_near and power::link must target the 4-wire
        // pole at (-339.5,-9.5) instead of the 5-wire saturated edge pole.
        let data = crate::rules::gamedata::bundled_space_age();
        let nets = json!({
            "networks": [
                {
                    "id": 1,
                    "poles": [[-341.5, -11.5, 5], [-346.5, -11.5, 5], [-339.5, -9.5, 4]],
                    "gen_ready": 40,
                    "gen_total": 40,
                    "consumers": 200,
                    "starved": 0
                },
                {
                    "id": 567,
                    "poles": [[-341.5, -18.5, 1], [-341.5, -20.5, 2]],
                    "gen_ready": 0,
                    "gen_total": 0,
                    "consumers": 8,
                    "starved": 8
                }
            ]
        });
        let bridge = Arc::new(RelayMockBridge::new(HashMap::new(), HashSet::new(), nets));
        let settings = Arc::new(RwLock::new(Settings { surface: "nauvis".into(), ..Settings::default() }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(data),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, None, Some("bus-nauvis-late-science".into()), None);

        let nearby = ready_poles_near(&ctx, (-342, -19), 32.0).unwrap();
        assert_eq!(nearby, vec![(-340, -10)], "must exclude 5-wire saturated poles");

        let res = link(&ctx, "instant", 256.0, false, true).unwrap();
        assert_eq!(res["ok"], true, "power_link failed: {res}");
        assert_eq!(res.list_of("links").len(), 1);
        assert_eq!(res["links"][0]["to"], json!([-339.5, -9.5]));
        assert_eq!(res["links"][0]["state"], "done");
        assert!(!bridge.built.lock().unwrap().is_empty(), "must place at least one relay pole");
    }

    #[test]
    fn aquilo_standalone_power_preserves_booster_reserve_and_pre_cryo_lithium_feeds_furnace() {
        struct AquiloBoosterBridge {
            pad: Mutex<HashMap<String, i64>>,
            inv: Mutex<HashMap<String, i64>>,
            puts: Mutex<Vec<(String, String, i64)>>,
        }
        impl Bridge for AquiloBoosterBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "control_agent" => {
                        let action = args["action"].as_str().unwrap_or("");
                        let params = &args["params"];
                        match action {
                            "spawn" => Ok(json!({"ok": true, "surface": "aquilo", "starter_kit_given": false})),
                            "status" => Ok(json!({"alive": true, "surface": "aquilo", "state": "IDLE", "queue": 0, "task": null})),
                            "inventory" => {
                                let items: serde_json::Map<String, Json> = self
                                    .inv
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .filter(|(_, &n)| n > 0)
                                    .map(|(k, &v)| (k.clone(), json!(v)))
                                    .collect();
                                Ok(json!({"items": items}))
                            }
                            "collect" => {
                                if let Some(wanted) = params["items"].as_object() {
                                    let mut pad = self.pad.lock().unwrap();
                                    let mut inv = self.inv.lock().unwrap();
                                    for (item, req) in wanted {
                                        let want = req.as_i64().unwrap_or(0);
                                        let avail = pad.get(item).copied().unwrap_or(0);
                                        let take = want.min(avail);
                                        if take > 0 {
                                            *pad.entry(item.clone()).or_default() -= take;
                                            *inv.entry(item.clone()).or_default() += take;
                                        }
                                    }
                                }
                                Ok(json!({"ok": true}))
                            }
                            "mine" => {
                                if let Some(item) = params["until_item"].as_str() {
                                    let count = params["until_count"].as_i64().unwrap_or(1);
                                    *self.inv.lock().unwrap().entry(item.into()).or_default() += count;
                                }
                                Ok(json!({"ok": true}))
                            }
                            "refuel" => {
                                if let Some(fuel) = params["fuel"].as_str() {
                                    let amt = params["amount"].as_i64().unwrap_or(0);
                                    let mut inv = self.inv.lock().unwrap();
                                    let cur = inv.entry(fuel.into()).or_default();
                                    *cur = (*cur - amt).max(0);
                                }
                                Ok(json!({"ok": true}))
                            }
                            "put" => {
                                let ename = params["entity_name"].as_str().unwrap_or("").to_string();
                                if let Some(obj) = params["items"].as_object() {
                                    let mut inv = self.inv.lock().unwrap();
                                    let mut puts = self.puts.lock().unwrap();
                                    for (k, v) in obj {
                                        let n = v.as_i64().unwrap_or(0);
                                        let cur = inv.entry(k.clone()).or_default();
                                        *cur = (*cur - n).max(0);
                                        puts.push((ename.clone(), k.clone(), n));
                                    }
                                }
                                Ok(json!({"ok": true}))
                            }
                            other => Err(Error::Command(format!("unexpected control_agent action: {other}"))),
                        }
                    }
                    other => Err(Error::Command(format!("unexpected mock call: {other}"))),
                }
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "fai-aquilo-booster-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let store = crate::world::WorldStore::new(&tmp, "aquilo");
        let data = crate::rules::gamedata::bundled_space_age();

        let mut ht_step = PlanStep::new("s1-ht", "heating_tower_power", "Aquilo HT");
        ht_step.status = "done".into();
        ht_step.params = crate::execution::district::map(json!({
            "target_mw": 9.6,
            "aquilo_heat": true,
            "use_collector": false,
            "fuel_item": "solid-fuel",
            "long_inserter": null,
            "acid_steam_engine": false,
            "acid_startup_solar": false,
            "tiers": {"belt": "fast-transport-belt", "inserter": "inserter", "pole": "small-electric-pole"},
            "_at": [-40, 10]
        }));
        let ht_layout = installed_layout(&ht_step.kind, &json!(ht_step.params), &data).unwrap();
        let ht_chests: Vec<_> = ht_layout
            .entities
            .iter()
            .filter(|e| e.name == "wooden-chest")
            .cloned()
            .collect();
        assert_eq!(ht_chests.len(), 2, "Aquilo heating-tower layout should contain power-reserve and fuel-buffer chests");

        let mut bus_state = crate::geometry::bus_layout::BusState::new(0, 0);
        let chem_li = crate::geometry::templates::base::make(&data, "chemical-plant", 16, 10, 0).unwrap();
        let mut fur_ent = crate::geometry::templates::base::make(&data, "electric-furnace", 30, 10, 0).unwrap();
        fur_ent.recipe = Some("lithium-plate".into());
        bus_state.modules.push(crate::geometry::bus_layout::ModuleRec {
            id: "m-li".into(),
            name: "li".into(),
            kind: "sa_chem_fluid".into(),
            x: 16,
            y: 10,
            width: 3,
            height: 3,
            entities: vec![chem_li],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });
        bus_state.modules.push(crate::geometry::bus_layout::ModuleRec {
            id: "m-fur".into(),
            name: "fur".into(),
            kind: "smelting".into(),
            x: 30,
            y: 10,
            width: 3,
            height: 3,
            entities: vec![fur_ent],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });

        let mut power_plan = crate::world::Plan::new("p-power", "power", 10.0);
        power_plan.district_id = "bus-aquilo".into();
        power_plan.steps = vec![ht_step.clone()];
        let mut init_tx = crate::world::WorldTransaction::new("init");
        init_tx.district_data_updates.insert(
            "bus-aquilo".into(),
            json!({"bus_state": serde_json::to_value(&bus_state).unwrap()}),
        );
        init_tx.upsert_assets = crate::world::entities_to_asset_records(
            &crate::logistics::base::entlikes(&ht_chests),
            "ai",
            "bus-aquilo",
            "p-power:s1-ht",
            "power",
            false,
        );
        init_tx.upsert_plans.push(crate::world::PlanRecord {
            plan_id: power_plan.id.clone(),
            product: power_plan.product.clone(),
            rate: power_plan.rate,
            status: "done".into(),
            plan: power_plan,
            pending_hooks: Vec::new(),
        });
        store.commit(&init_tx, Some("aquilo")).unwrap();

        let bridge = Arc::new(AquiloBoosterBridge {
            pad: Mutex::new(HashMap::from([
                ("rocket-fuel".into(), 300),
                ("holmium-plate".into(), 50),
            ])),
            inv: Mutex::new(HashMap::new()),
            puts: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "aquilo".into(),
            agent_id: "main".into(),
            ..Settings::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(data.clone()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store.clone()), Some("bus-aquilo".into()), None);

        // 1) Standalone heating_tower_power kickstart draws 160 RF from the 300 RF mock pad:
        // 20 direct + 140 power-reserve chest cap = 160 collected, so 300 - 160 = 140 remain.
        let ks = kickstart(&ctx, &ht_step, "instant").unwrap();
        assert_eq!(ks["ok"], true);
        let pad_left = bridge.pad.lock().unwrap().get("rocket-fuel").copied().unwrap_or(0);
        assert_eq!(pad_left, 140, "standalone power kickstart must leave 140 RF in landing pad");

        // 2) Later production plan adds a bus booster wooden-chest; fuel_aquilo_boosters ignites it
        // using the preserved landing-pad reserve without touching power_chest.
        let booster_chest = crate::geometry::templates::base::make(&data, "wooden-chest", 24, 16, 0).unwrap();
        let mut boost_tx = crate::world::WorldTransaction::new("add-booster");
        boost_tx.upsert_assets = crate::world::entities_to_asset_records(
            &crate::logistics::base::entlikes(&[booster_chest]),
            "ai",
            "bus-aquilo",
            "p-cryo:heat-booster",
            "heat",
            false,
        );
        store.commit(&boost_tx, Some("aquilo")).unwrap();
        let bf = fuel_aquilo_boosters(&ctx, "bus-aquilo").unwrap();
        assert_eq!(bf["ok"], true, "booster fueling failed: {bf}");
        assert_eq!(
            bf["boosters"], 1,
            "only the added bus booster chest should be counted; both heating-tower wooden chests (power-reserve and fuel-buffer) must be excluded"
        );
        // The booster pass collects the 140 RF left in the pad and combines it with the 10 RF
        // left in the engineer's inventory from kickstart (160 collected - 10 tower refuel - 140
        // power chest), putting all 150 into the single added bus booster chest: 140 + 10 = 150.
        assert_eq!(
            bf["buffered"], 150,
            "booster fueling should deliver the 140 RF pad reserve plus 10 RF carried inventory: {bf}"
        );

        // 3) Pre-cryogenic-plant waiting_research: lithium is in chemical-plant (not cryogenic-plant)
        // and fluoroketone is not yet built; starter lithium must feed both chemical-plant (holmium)
        // and electric-furnace (all 24 mined lithium) to unlock cryogenic-plant tech.
        let mut li_step = PlanStep::new("s3-lithium", "sa_chem_fluid", "li");
        li_step.status = "done".into();
        li_step.module_id = Some("m-li".into());
        li_step.params = crate::execution::district::map(json!({"recipe": "lithium"}));
        let mut fur_step = PlanStep::new("s4-lithium-plate", "smelting", "lp");
        fur_step.status = "done".into();
        fur_step.module_id = Some("m-fur".into());
        fur_step.params = crate::execution::district::map(json!({"product": "lithium-plate"}));
        let mut cryo_plan = crate::world::Plan::new("p-cryo", "cryogenic-science-pack", 0.5);
        cryo_plan.district_id = "bus-aquilo".into();
        cryo_plan.steps = vec![li_step, fur_step];

        let li = deliver_aquilo_starter_lithium(&ctx, &cryo_plan).unwrap();
        assert_eq!(li["ok"], true, "pre-cryo starter lithium failed: {li}");
        assert_eq!(li["holmium_plate"], 50);
        assert_eq!(li["lithium"], 24);
        let puts = bridge.puts.lock().unwrap();
        assert!(puts.iter().any(|(e, i, n)| e == "chemical-plant" && i == "holmium-plate" && *n == 50));
        assert!(puts.iter().any(|(e, i, n)| e == "electric-furnace" && i == "lithium" && *n == 24));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn aquilo_kickstart_lights_robonet_caps_pad_collect_and_primes_pre_cryo_lithium() {
        struct AquiloKickstartBridge {
            inv: Mutex<HashMap<String, i64>>,
            pad: Mutex<HashMap<String, i64>>,
            collects: Mutex<Vec<Json>>,
            refuels: Mutex<Vec<Json>>,
            puts: Mutex<Vec<Json>>,
        }

        impl Bridge for AquiloKickstartBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "allow_cheats": false, "free_materials": false})),
                    "control_agent" => {
                        let action = args["action"].as_str().unwrap_or("");
                        let params = &args["params"];
                        match action {
                            "spawn" => Ok(json!({"ok": true, "surface": "aquilo", "starter_kit_given": false})),
                            "status" => Ok(json!({"alive": true, "surface": "aquilo", "state": "IDLE", "queue": 0, "task": null})),
                            "inventory" => {
                                let items: serde_json::Map<String, Json> = self
                                    .inv
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .filter(|(_, &n)| n > 0)
                                    .map(|(k, &v)| (k.clone(), json!(v)))
                                    .collect();
                                Ok(json!({"items": items}))
                            }
                            "collect" => {
                                self.collects.lock().unwrap().push(params.clone());
                                if let Some(obj) = params["items"].as_object() {
                                    let mut pad = self.pad.lock().unwrap();
                                    let mut inv = self.inv.lock().unwrap();
                                    for (k, v) in obj {
                                        let want = v.as_i64().unwrap_or(0);
                                        let avail = pad.entry(k.clone()).or_default();
                                        let take = (*avail).min(want);
                                        *avail -= take;
                                        *inv.entry(k.clone()).or_default() += take;
                                    }
                                }
                                Ok(json!({"ok": true}))
                            }
                            "mine" => {
                                if let Some(item) = params["until_item"].as_str() {
                                    let count = params["until_count"].as_i64().unwrap_or(1);
                                    *self.inv.lock().unwrap().entry(item.into()).or_default() += count;
                                }
                                Ok(json!({"ok": true}))
                            }
                            "refuel" => {
                                self.refuels.lock().unwrap().push(params.clone());
                                if let Some(fuel) = params["fuel"].as_str() {
                                    let amt = params["amount"].as_i64().unwrap_or(0);
                                    let mut inv = self.inv.lock().unwrap();
                                    let cur = inv.entry(fuel.into()).or_default();
                                    *cur = (*cur - amt).max(0);
                                }
                                Ok(json!({"ok": true}))
                            }
                            "put" => {
                                self.puts.lock().unwrap().push(params.clone());
                                if let Some(obj) = params["items"].as_object() {
                                    let mut inv = self.inv.lock().unwrap();
                                    for (k, v) in obj {
                                        let cur = inv.entry(k.clone()).or_default();
                                        *cur = (*cur - v.as_i64().unwrap_or(0)).max(0);
                                    }
                                }
                                Ok(json!({"ok": true}))
                            }
                            other => Err(Error::Command(format!("unexpected control_agent action: {other}"))),
                        }
                    }
                    other => Err(Error::Command(format!("unexpected mock call: {other}"))),
                }
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "fai-s15-aquilo-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let store = crate::world::WorldStore::new(&tmp, "aquilo");
        let data = crate::rules::gamedata::bundled_space_age();
        let mut bus_state = crate::geometry::bus_layout::BusState::new(0, 0);
        let chem_ent = crate::geometry::templates::base::make(&data, "chemical-plant", 10, 10, 0).unwrap();
        let mut fur_ent = crate::geometry::templates::base::make(&data, "electric-furnace", 20, 10, 0).unwrap();
        fur_ent.recipe = Some("lithium-plate".into());
        bus_state.modules.push(crate::geometry::bus_layout::ModuleRec {
            id: "m-li".into(),
            name: "li".into(),
            kind: "chemical_cell".into(),
            x: 10,
            y: 10,
            width: 3,
            height: 3,
            entities: vec![chem_ent],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });
        bus_state.modules.push(crate::geometry::bus_layout::ModuleRec {
            id: "m-fur".into(),
            name: "fur".into(),
            kind: "smelting".into(),
            x: 20,
            y: 10,
            width: 3,
            height: 3,
            entities: vec![fur_ent],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });
        let mut init_tx = WorldTransaction::new("seed-aquilo-s15");
        init_tx.set_active_district = Some("bus-aquilo-cryogenics".into());
        init_tx.district_data_updates.insert(
            "bus-aquilo-cryogenics".into(),
            json!({"bus_state": serde_json::to_value(&bus_state).unwrap()}),
        );
        // Standalone robonet heating-tower far from heating_tower_power, plus a p2 booster chest.
        let robo_ht = crate::geometry::templates::base::make(&data, "heating-tower", 0, 21, 0).unwrap();
        let p2_chest = crate::geometry::templates::base::make(&data, "wooden-chest", 30, -5, 0).unwrap();
        init_tx.upsert_assets = crate::world::entities_to_asset_records(
            &crate::logistics::base::entlikes(&[robo_ht]),
            "ai",
            "bus-aquilo-cryogenics",
            "robonet:-24:-24:24:24",
            "robonet:-24:-24:24:24",
            false,
        );
        init_tx.upsert_assets.extend(crate::world::entities_to_asset_records(
            &crate::logistics::base::entlikes(&[p2_chest]),
            "ai",
            "bus-aquilo-cryogenics",
            "aquilo_heat:p2:s9-aquilo-heat",
            "aquilo_heat:p2:s9-aquilo-heat",
            false,
        ));
        store.commit(&init_tx, Some("aquilo")).unwrap();

        let bridge = Arc::new(AquiloKickstartBridge {
            inv: Mutex::new(HashMap::new()),
            pad: Mutex::new(HashMap::from([
                ("rocket-fuel".into(), 500),
                ("holmium-plate".into(), 400),
            ])),
            collects: Mutex::new(Vec::new()),
            refuels: Mutex::new(Vec::new()),
            puts: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "aquilo".into(),
            agent_id: "main".into(),
            ..Settings::default()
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
            Some("bus-aquilo-cryogenics".into()),
            None,
        );

        let mut ht_step = PlanStep::new("s1-heating_tower_power", "heating_tower_power", "Aquilo HT");
        ht_step.status = "done".into();
        ht_step.params = crate::execution::district::map(json!({
            "target_mw": 10.0,
            "aquilo_heat": true,
            "use_collector": false,
            "fuel_item": "solid-fuel",
            "long_inserter": null,
            "acid_steam_engine": false,
            "acid_startup_solar": false,
            "tiers": {"belt": "express-transport-belt", "inserter": "fast-inserter", "pole": "small-electric-pole"},
            "_at": [-12, -26]
        }));

        // 1) Initial power kickstart ignites heating_tower_power + standalone robonet tower + starter ice.
        //    The p1 shape quota caps the collect at 175 RF (20 direct + 140 power chest + 12 standalone
        //    robonet tower + 3 of the 40 RF planned for the p2 bus booster = 175), leaving 500 - 175 = 325
        //    RF in the pad for later plans; the remaining p2 booster share stays on the pad.
        let ks1 = kickstart_heating_tower_for_plan(&ctx, &ht_step, true, Some("p1")).unwrap();
        assert_eq!(ks1["ok"], true, "{ks1}");
        assert_eq!(ks1["standalone_towers"], 1, "must detect standalone robonet heating-tower");
        assert_eq!(ks1["starter_ice"], 80, "must prime black-start ice-melting plant");
        let pad_rf_after_p1 = *bridge.pad.lock().unwrap().get("rocket-fuel").unwrap_or(&0);
        assert_eq!(pad_rf_after_p1, 325, "p1 quota must cap collect at 175 of the 500 pad RF");
        assert!(
            bridge.refuels.lock().unwrap().iter().any(|r| r["radius"] == json!(3.0)),
            "must explicitly refuel standalone robonet heating-tower"
        );

        // 2) Subsequent plan with no new boosters skips cleanly; plan p2 fuels its new booster chest.
        let ks_skip = kickstart_heating_tower_for_plan(&ctx, &ht_step, false, Some("p3")).unwrap();
        assert_eq!(ks_skip["skipped"], "no_new_boosters");
        let ks2 = kickstart_heating_tower_for_plan(&ctx, &ht_step, false, Some("p2")).unwrap();
        assert_eq!(ks2["ok"], true, "{ks2}");
        assert_eq!(ks2["bus_chests"], 1);

        // 3) Pre-cryo lithium-plate plan delivers holmium-plate to chemical-plant and >=24 lithium to furnace.
        let mut li_step = PlanStep::new("s2-lithium", "chemical_cell", "lithium");
        li_step.module_id = Some("m-li".into());
        li_step.params = crate::execution::district::map(json!({"recipe": "lithium"}));
        let mut fur_step = PlanStep::new("s3-lithium-plate", "smelting", "lp");
        fur_step.module_id = Some("m-fur".into());
        fur_step.params = crate::execution::district::map(json!({"product": "lithium-plate"}));
        let mut plan = crate::world::Plan::new("p2", "lithium-plate", 0.5);
        plan.steps = vec![li_step, fur_step];
        let li = deliver_aquilo_starter_lithium(&ctx, &plan).unwrap();
        assert_eq!(li["ok"], true, "{li}");
        // 50 holmium-plate is the delivery cap for the pre-cryo chemical-plant; the furnace-only
        // plan target is 24 lithium (the (furnace=true, fluoroketone=false) arm), all put in.
        assert_eq!(li["holmium_plate"], 50, "must feed pre-cryo chemical-plant lithium");
        assert_eq!(li["lithium"], 24, "must feed exactly 24 lithium to electric-furnace: {li}");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
