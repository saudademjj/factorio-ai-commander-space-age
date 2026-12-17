//! Repair legacy scrap-recycling modules whose shared void loop can deadlock.
//!
//! The original module returned void-recycler products straight into the same
//! belt that fed new scrap products. Once the silo was full, heavy products
//! multiplied inside that closed loop until every belt was saturated and the
//! two void recyclers were blocked by their own return belt. The updated
//! template buffers returns in steel chests, gates the new-item entry belt on
//! the buffered item count, and sizes the void bank for the complete recursive
//! workload. This pass finds legacy modules in the active district, verifies
//! live recycler state, rebuilds the module in place through the normal build
//! tool (remove_ai + placement) and records the new ledger module.

use super::{district, placement};
use crate::core::{Json, JsonExt, Result, Tile};
use crate::geometry::{
    bus_layout::{BusManager, BusState, ModuleRec, ReplaceResult},
    templates::{
        base::Entity,
        planetary::{self, ScrapSort},
        production::Tiers,
    },
};
use crate::logistics::{base::entlikes, LogisticsContext};
use crate::world::{ledgers::entities_to_asset_records, WorldTransaction, WorldStore};
use serde_json::json;

const REPAIR_KEY: &str = "recycler_repair";

fn module_recyclers(module: &crate::geometry::bus_layout::ModuleRec, role: &str) -> Vec<(f64, f64)> {
    module
        .entities
        .iter()
        .filter(|e| e.name == "recycler" && e.role == role)
        .map(|e| (e.x as f64 + e.w as f64 / 2.0, e.y as f64 + e.h as f64 / 2.0))
        .collect()
}

fn live_locked_status(ctx: &LogisticsContext, module: &crate::geometry::bus_layout::ModuleRec) -> Result<(bool, Json)> {
    let reply = ctx.bridge().call(
        "inspect_entities",
        json!({
            "surface": ctx.surface(),
            "area": [[module.x, module.y], [module.x + module.width, module.y + module.height]],
            "types": ["furnace"],
            "machine_state": true,
            "limit": 500
        }),
    )?;
    let rows = reply.list_of("entities");
    let scrap = module_recyclers(module, "recycler");
    let voids = module_recyclers(module, "overflow");
    let near = |pos: &(f64, f64)| -> Option<&Json> {
        rows.iter().find(|row| {
            row["x"].as_f64().is_some_and(|x| (x - pos.0).abs() < 0.75)
                && row["y"].as_f64().is_some_and(|y| (y - pos.1).abs() < 0.75)
        })
    };
    let status_of = |row: &Json| row["status_name"].as_str().unwrap_or("").to_owned();
    let mut scrap_waiting = 0usize;
    let mut scrap_seen = 0usize;
    let mut void_blocked = 0usize;
    let mut void_seen = 0usize;
    let mut statuses = Vec::new();
    for pos in &scrap {
        let Some(row) = near(pos) else { continue };
        scrap_seen += 1;
        let status = status_of(row);
        if matches!(status.as_str(), "waiting_for_space_in_destination" | "full_output" | "not_enough_space_in_output") {
            scrap_waiting += 1;
        }
        statuses.push(json!({"kind": "scrap", "x": pos.0, "y": pos.1, "status": status, "products_finished": row["products_finished"]}));
    }
    for pos in &voids {
        let Some(row) = near(pos) else { continue };
        void_seen += 1;
        let status = status_of(row);
        let has_output = row["output"].as_object().is_some_and(|m| !m.is_empty());
        if matches!(status.as_str(), "waiting_for_space_in_destination" | "full_output" | "not_enough_space_in_output")
            || (status == "no_ingredients" && has_output)
        {
            void_blocked += 1;
        }
        statuses.push(json!({"kind": "void", "x": pos.0, "y": pos.1, "status": status, "products_finished": row["products_finished"], "has_output": has_output}));
    }
    let locked = !scrap.is_empty()
        && scrap_seen == scrap.len()
        && scrap_waiting == scrap.len()
        && (voids.is_empty() || void_blocked == void_seen)
        && void_seen == voids.len();
    Ok((
        locked,
        json!({
            "scrap_total": scrap.len(),
            "scrap_waiting": scrap_waiting,
            "void_total": voids.len(),
            "void_blocked": void_blocked,
            "recyclers": statuses,
        }),
    ))
}

fn infer_tiers(ctx: &LogisticsContext, module: &crate::geometry::bus_layout::ModuleRec) -> Tiers {
    let data = ctx.data();
    let mut tiers = Tiers {
        belt: "fast-transport-belt".into(),
        inserter: "fast-inserter".into(),
        pole: "small-electric-pole".into(),
    };
    if let Some(e) = module.entities.iter().find(|e| data.belts.contains_key(&e.name)) {
        tiers.belt = e.name.clone();
    }
    if let Some(e) = module.entities.iter().find(|e| e.name.contains("inserter")) {
        tiers.inserter = e.name.clone();
    }
    if let Some(e) = module.entities.iter().find(|e| data.poles.contains_key(&e.name)) {
        tiers.pole = e.name.clone();
    }
    tiers
}

fn repair_marker(module: &ModuleRec) -> Option<&Json> {
    module.info.get(REPAIR_KEY)
}

fn repair_marker_state(module: &ModuleRec) -> Option<&str> {
    repair_marker(module).and_then(|m| m.get("state")).and_then(Json::as_str)
}

fn repair_marker_job(module: &ModuleRec) -> Option<i64> {
    repair_marker(module).and_then(|m| m.get("job")).and_then(Json::as_i64)
}

fn preflight_counts(check: &Json) -> (usize, usize, usize, usize) {
    let p = &check["preflight"];
    (
        p["conflict"].as_u64().unwrap_or(0) as usize,
        p["player_block"].as_u64().unwrap_or(0) as usize,
        p["self_block"].as_u64().unwrap_or(0) as usize,
        p["exists"].as_u64().unwrap_or(0) as usize,
    )
}

fn verify_target(
    ctx: &LogisticsContext,
    surface: &str,
    mode: &str,
    label: &str,
    entities: &[Entity],
) -> Result<Json> {
    let specs = ctx.to_specs(entities);
    let total = specs.len();
    let check = ctx.bridge().call(
        "check_placement",
        json!({
            "surface": surface,
            "mode": mode,
            "label": label,
            "entities": specs,
            "atomic": true,
        }),
    )?;
    let (conflict, player_block, self_block, exists) = preflight_counts(&check);
    Ok(json!({
        "complete": total > 0 && exists == total,
        "total": total,
        "exists": exists,
        "conflict": conflict,
        "player_block": player_block,
        "self_block": self_block,
    }))
}

fn commit_pending(
    ctx: &LogisticsContext,
    store: &WorldStore,
    surface: &str,
    did: &str,
    state: &BusState,
    mid: &str,
    job: Option<i64>,
    meta: &Json,
) -> Result<BusState> {
    let mut pending = state.clone();
    if let Some(module) = pending.modules.iter_mut().find(|m| m.id == mid) {
        // A pending repair is not repaired yet: never leave the old premature
        // `void_gate` claim in the ledger while the new entities are not verified.
        module.info.remove("flow_control");
        let mut marker = meta.as_object().cloned().unwrap_or_default();
        marker.insert("state".into(), json!("pending"));
        marker.insert("job".into(), json!(job));
        module.info.insert(REPAIR_KEY.into(), Json::Object(marker));
    }
    let bm = BusManager::new(pending.clone(), ctx.data());
    let mut tx = WorldTransaction::new(format!("recycler-repair-pending:{did}:{mid}"));
    district::bus_delta(ctx, &bm, district::lease_in(ctx, did, &bm, None)?, &mut tx)?;
    store.commit(&tx, Some(surface))?;
    Ok(pending)
}

fn commit_repaired_marker(
    ctx: &LogisticsContext,
    store: &WorldStore,
    surface: &str,
    did: &str,
    state: &BusState,
    mid: &str,
) -> Result<BusState> {
    let mut next = state.clone();
    if let Some(module) = next.modules.iter_mut().find(|m| m.id == mid) {
        module.info.insert(REPAIR_KEY.into(), json!({"state": "repaired"}));
    }
    let bm = BusManager::new(next.clone(), ctx.data());
    let mut tx = WorldTransaction::new(format!("recycler-repair-verified:{did}:{mid}"));
    district::bus_delta(ctx, &bm, district::lease_in(ctx, did, &bm, None)?, &mut tx)?;
    store.commit(&tx, Some(surface))?;
    Ok(next)
}

fn commit_replacement(
    ctx: &LogisticsContext,
    store: &WorldStore,
    surface: &str,
    did: &str,
    mid: &str,
    label: &str,
    bus: &BusManager,
    diff: &crate::geometry::bus_layout::Diff,
) -> Result<()> {
    let mut tx = WorldTransaction::new(label);
    district::bus_delta(ctx, bus, district::lease_in(ctx, did, bus, None)?, &mut tx)?;
    let tiles: Vec<_> = diff.remove.iter().flat_map(Entity::tiles).collect();
    let mut gone = store.with_snapshot(Some(surface), |snap| snap.asset_ledger().ai_asset_ids_at_tiles(&tiles))?;
    gone.sort();
    gone.dedup();
    tx.remove_assets = gone;
    tx.upsert_assets = entities_to_asset_records(&entlikes(&diff.add), "ai", did, mid, mid, false);
    store.commit(&tx, Some(surface))?;
    Ok(())
}

fn build_replacement(
    ctx: &LogisticsContext,
    state: &BusState,
    module: &ModuleRec,
    input: &str,
    rate: f64,
    void_recyclers: i64,
) -> Result<(BusManager, ReplaceResult, crate::geometry::bus_layout::Diff)> {
    let data = ctx.data();
    let outputs: Vec<String> = module
        .ports
        .iter()
        .filter(|p| p.kind == "out" && !p.external && p.items.len() == 1)
        .map(|p| p.items[0].clone())
        .collect();
    let recyclers = module
        .info
        .get("recyclers")
        .and_then(Json::as_i64)
        .unwrap_or_else(|| module.entities.iter().filter(|e| e.role == "recycler" && e.name == "recycler").count() as i64);
    let spec = ScrapSort {
        recyclers,
        input_item: input.to_owned(),
        in_rate: Some(rate),
        outputs,
        tiers: infer_tiers(ctx, module),
        void_recyclers,
        modules: Vec::new(),
        aquilo_heat: false,
    };
    let tech = ctx.tech();
    let mut layout = planetary::recycler_with_enabled(&spec, &data, &|name| {
        tech.entity_enabled(name, &data)
    })?;
    // Only a committed, live-verified replacement carries the repaired marker.
    layout.info.insert(REPAIR_KEY.into(), json!({"state": "repaired"}));
    let mut bus = BusManager::new(state.clone(), data.clone());
    let replaced = bus.replace_module(&module.id, &layout)?;
    let mut diff = replaced.diff.clone();
    // The generic entity diff key does not include circuit/gate configuration.
    // If a legacy belt sits on the new admission-gate tile it would be reused
    // without the new circuit condition, so force remove+re-add for any entity
    // whose configuration changed in place.
    for new_e in &replaced.module.entities {
        let configured = new_e.gate.is_some() || new_e.circuit.is_some() || new_e.modules.is_some();
        if !configured || diff.add.iter().any(|e| e.name == new_e.name && e.x == new_e.x && e.y == new_e.y) {
            continue;
        }
        let Some(old_e) = replaced.old.entities.iter().find(|e| e.name == new_e.name && e.x == new_e.x && e.y == new_e.y) else {
            continue;
        };
        let changed = old_e.gate != new_e.gate || old_e.circuit != new_e.circuit || old_e.modules != new_e.modules;
        if changed {
            if !diff.remove.iter().any(|e| e.name == old_e.name && e.x == old_e.x && e.y == old_e.y) {
                diff.remove.push(old_e.clone());
            }
            diff.add.push(new_e.clone());
        }
    }
    Ok((bus, replaced, diff))
}

fn build_request(
    ctx: &LogisticsContext,
    replaced: &ReplaceResult,
    diff: &crate::geometry::bus_layout::Diff,
    surface: &str,
    label: &str,
    mode: &str,
) -> Json {
    if diff.add.is_empty() && diff.remove.is_empty() {
        // The ledger already records the target layout (for example an incomplete
        // job recorded by an older version). Re-requesting every module entity lets
        // the builder classify the live ones as `exists` and create only the missing ones.
        json!({
            "entities": ctx.to_specs(&replaced.module.entities),
            "remove_ai": [],
            "label": label,
            "mode": mode,
            "surface": surface,
            "atomic": true,
        })
    } else {
        placement::request(ctx, diff, surface, label, mode)
    }
}

fn lightning_report(ctx: &LogisticsContext, module: &ModuleRec, mode: &str) -> Json {
    let mut module_tiles: Vec<Tile> = module.entities.iter().flat_map(Entity::tiles).collect();
    module_tiles.sort_unstable();
    module_tiles.dedup();
    match super::power::shield_tiles_lightning(ctx, &module_tiles, mode, true) {
        Ok(report) => report,
        Err(ex) => json!({
            "ok": false,
            "tiles": module_tiles.len(),
            "rods_built": 0,
            "uncovered_count": module_tiles.len(),
            "uncovered_tiles": module_tiles.iter().take(32).map(|t| json!([t.0, t.1])).collect::<Vec<_>>(),
            "uncovered_tiles_truncated": module_tiles.len() > 32,
            "error": ex.to_string(),
        }),
    }
}

fn target_void_recyclers(input: &str, old_void: i64, needed_void: i64) -> i64 {
    if input == planetary::SCRAP {
        needed_void.max(1)
    } else {
        // Non-scrap modules must receive at least the required capacity; never shrink
        // an existing larger bank while rebuilding for a locked loop.
        old_void.max(needed_void).max(1)
    }
}

/// Inspect and repair legacy `sa_scrap_recycler` modules in the active district.
/// Returns one row per attempted module rebuild.
pub(crate) fn repair_district(ctx: &LogisticsContext, mode: &str) -> Result<Vec<Json>> {
    let Some(mut state) = ctx.bus_state(None) else {
        return Ok(Vec::new());
    };
    let did = ctx.active_district_id();
    let surface = ctx.surface();
    let store = district::store(ctx)?;
    let mut out = Vec::new();
    let module_ids: Vec<String> = state
        .modules
        .iter()
        .filter(|m| m.kind == "sa_scrap_recycler")
        .map(|m| m.id.clone())
        .collect();
    for mid in module_ids {
        let module = match state.module(&mid) {
            Some(m) => m.clone(),
            None => continue,
        };
        let input = module.info.get("input").and_then(Json::as_str).unwrap_or("").to_owned();
        let old_void = module.info.get("void_recyclers").and_then(Json::as_i64).unwrap_or(0);
        let rate = module
            .info
            .get("in_rate")
            .and_then(Json::as_f64)
            .unwrap_or_else(|| old_void as f64);
        let work = planetary::void_work_per_input(&input).unwrap_or(0.0);
        let needed_void = if input == planetary::SCRAP {
            (rate * work - 1e-9).ceil().max(2.0) as i64
        } else {
            ((rate * work - 1e-9).ceil() as i64).clamp(1, 4)
        };
        let void_recyclers = target_void_recyclers(&input, old_void, needed_void);
        let capacity_short = old_void < needed_void;
        let label = format!("recycle-repair:{did}:{mid}");
        let pending_kind = repair_marker_state(&module).map(str::to_owned);
        let pending_job = repair_marker_job(&module);
        let marker_meta = repair_marker(&module).cloned().unwrap_or_else(|| json!({}));
        let pending = pending_kind.as_deref() == Some("pending");

        if pending {
            if let Some(job_id) = pending_job {
                let status = ctx.job_status(job_id)?;
                if matches!(status["state"].as_str(), Some("running" | "queued" | "blocked")) {
                    out.push(json!({
                        "ok": false,
                        "pending": true,
                        "state": status["state"],
                        "district": did,
                        "module": mid,
                        "job": job_id,
                        "locked": marker_meta.get("locked").cloned().unwrap_or(json!(false)),
                        "capacity_short": capacity_short,
                        "reason": "build_job_running",
                    }));
                    continue;
                }
            }
        }

        let mut locked = marker_meta.get("locked").and_then(Json::as_bool).unwrap_or(false);
        let mut live_report = Json::Null;

        if !pending {
            if module.info.get("flow_control").and_then(Json::as_str) == Some("void_gate")
                && !capacity_short
                && repair_marker_state(&module) == Some("repaired")
            {
                continue;
            }
            if module.info.get("flow_control").and_then(Json::as_str) == Some("void_gate") && !capacity_short {
                // A ledger claiming flow_control must be backed by the live module.
                // Verify already-repaired modules once, including saves written by
                // versions that committed the ledger before the build job completed.
                let check = verify_target(ctx, &surface, mode, &label, &module.entities)?;
                if check["complete"] == true {
                    state = commit_repaired_marker(ctx, store, &surface, &did, &state, &mid)?;
                    continue;
                }
            } else if module.info.get("flow_control").and_then(Json::as_str) != Some("void_gate") {
                let live = match live_locked_status(ctx, &module) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                locked = live.0;
                live_report = live.1;
                if !locked && !capacity_short {
                    continue;
                }
            }
        }
        // Pending repairs and unverified flow_control modules fall through here:
        // recompute the intended layout and see whether the live entities are complete.
        let (bus, replaced, diff) =
            match build_replacement(ctx, &state, &module, &input, rate, void_recyclers) {
                Ok(v) => v,
                Err(ex) => {
                    out.push(json!({"ok": false, "district": did, "module": mid, "reason": ex.to_string()}));
                    continue;
                }
            };

        if pending {
            let check = verify_target(ctx, &surface, mode, &label, &replaced.module.entities)?;
            if check["complete"] == true {
                commit_replacement(ctx, store, &surface, &did, &mid, &label, &bus, &diff)?;
                state = bus.state.clone();
                out.push(json!({
                    "ok": true,
                    "state": "repaired",
                    "district": did,
                    "module": mid,
                    "job": pending_job,
                    "locked": locked,
                    "capacity_short": capacity_short,
                    "reason": if locked { "locked_return_loop" } else { "void_capacity_and_gate" },
                    "from_void_recyclers": old_void,
                    "to_void_recyclers": void_recyclers,
                    "required_work_recyclers": work,
                    "flow_control": "void_gate",
                    "removed": diff.remove.iter().filter(|e| !diff.add.contains(e)).count(),
                    "added": diff.add.len(),
                    "live": live_report,
                    "lightning_shield": lightning_report(ctx, &replaced.module, mode),
                }));
                continue;
            }
        }

        let request = build_request(ctx, &replaced, &diff, &surface, &label, mode);
        let preflight = ctx.bridge().call("check_placement", request.clone())?;
        let (conflict, player_block, self_block, exists) = preflight_counts(&preflight);
        let target_total = ctx.to_specs(&replaced.module.entities).len();
        let already_complete = diff.add.is_empty() && diff.remove.is_empty() && exists == target_total;
        if conflict > 0 || player_block > 0 || self_block > 0 || already_complete {
            if already_complete {
                commit_replacement(ctx, store, &surface, &did, &mid, &label, &bus, &diff)?;
                state = bus.state.clone();
                out.push(json!({
                    "ok": true,
                    "state": "repaired",
                    "district": did,
                    "module": mid,
                    "job": pending_job,
                    "locked": locked,
                    "capacity_short": capacity_short,
                    "reason": if locked { "locked_return_loop" } else { "void_capacity_and_gate" },
                    "from_void_recyclers": old_void,
                    "to_void_recyclers": void_recyclers,
                    "required_work_recyclers": work,
                    "flow_control": "void_gate",
                    "removed": diff.remove.iter().filter(|e| !diff.add.contains(e)).count(),
                    "added": diff.add.len(),
                    "live": live_report,
                    "lightning_shield": lightning_report(ctx, &replaced.module, mode),
                }));
                continue;
            }
            out.push(json!({
                "ok": false,
                "district": did,
                "module": mid,
                "reason": "placement_blocked",
                "pending": pending,
                "conflict": conflict,
                "player_block": player_block,
                "self_block": self_block,
                "conflicts": preflight.get("conflicts").cloned().unwrap_or(Json::Null),
            }));
            continue;
        }
        let reply = ctx.bridge().call("build", request)?;
        if reply["accepted"] != true {
            out.push(json!({
                "ok": false, "district": did, "module": mid,
                "reason": reply.get("reason").cloned().unwrap_or_else(|| json!("build rejected")),
                "conflicts": reply.get("conflicts").cloned().unwrap_or(Json::Null),
            }));
            continue;
        }
        let job = reply["job"].as_i64();
        let status = match job {
            Some(id) => Some((id, ctx.job_status(id)?)),
            None => None,
        };
        let in_progress = status
            .as_ref()
            .is_some_and(|(_, s)| matches!(s["state"].as_str(), Some("running" | "queued" | "blocked")));
        if in_progress {
            // Persist the job id in the old ledger record (without claiming repaired)
            // so the next call observes this job instead of issuing a duplicate build.
            let mut meta = marker_meta.clone();
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("locked".into(), json!(locked));
                obj.insert("capacity_short".into(), json!(capacity_short));
            } else {
                meta = json!({
                    "locked": locked,
                    "capacity_short": capacity_short,
                });
            }
            state = commit_pending(ctx, store, &surface, &did, &state, &mid, job, &meta)?;
            let st = status.as_ref().map(|(_, s)| s["state"].clone()).unwrap_or(json!("running"));
            out.push(json!({
                "ok": false,
                "pending": true,
                "state": st,
                "district": did,
                "module": mid,
                "job": job,
                "locked": locked,
                "capacity_short": capacity_short,
                "reason": "build_job_running",
            }));
            continue;
        }
        // Job finished (or returned no id): only the live entities decide whether
        // the module is repaired.
        let check = verify_target(ctx, &surface, mode, &label, &replaced.module.entities)?;
        if check["complete"] == true {
            commit_replacement(ctx, store, &surface, &did, &mid, &label, &bus, &diff)?;
            state = bus.state.clone();
            out.push(json!({
                "ok": true,
                "state": "repaired",
                "district": did,
                "module": mid,
                "job": reply["job"].clone(),
                "locked": locked,
                "capacity_short": capacity_short,
                "reason": if locked { "locked_return_loop" } else { "void_capacity_and_gate" },
                "from_void_recyclers": old_void,
                "to_void_recyclers": void_recyclers,
                "required_work_recyclers": work,
                "flow_control": "void_gate",
                "removed": diff.remove.iter().filter(|e| !diff.add.contains(e)).count(),
                "added": diff.add.len(),
                "live": live_report,
                "lightning_shield": lightning_report(ctx, &replaced.module, mode),
            }));
            continue;
        }
        // Terminal but incomplete: keep a pending marker so the next call verifies
        // and tries the build again instead of skipping the module forever.
        let mut meta = marker_meta.clone();
        if let Some(obj) = meta.as_object_mut() {
            obj.insert("locked".into(), json!(locked));
            obj.insert("capacity_short".into(), json!(capacity_short));
        } else {
            meta = json!({
                "locked": locked,
                "capacity_short": capacity_short,
            });
        }
        state = commit_pending(ctx, store, &surface, &did, &state, &mid, job, &meta)?;
        let st = status.as_ref().map(|(_, s)| s["state"].clone()).unwrap_or(json!("incomplete"));
        out.push(json!({
            "ok": false,
            "pending": true,
            "state": st,
            "district": did,
            "module": mid,
            "job": job,
            "locked": locked,
            "capacity_short": capacity_short,
            "reason": "build_incomplete",
        }));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Bridge, Error, Settings};
    use crate::logistics::base::LogisticsContext;
    use crate::world::{WorldStore, WorldTransaction};
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, RwLock,
    };

    struct RepairBridge {
        accept_build: bool,
        job_state: Mutex<String>,
        verification_complete: AtomicBool,
        block_preflight: AtomicBool,
        build_calls: AtomicUsize,
    }

    impl RepairBridge {
        fn new(accept_build: bool) -> Arc<Self> {
            Arc::new(Self {
                accept_build,
                job_state: Mutex::new("done".into()),
                verification_complete: AtomicBool::new(true),
                block_preflight: AtomicBool::new(false),
                build_calls: AtomicUsize::new(0),
            })
        }
        fn set_job_state(&self, state: &str) {
            *self.job_state.lock().unwrap() = state.into();
        }
        fn set_verification_complete(&self, complete: bool) {
            self.verification_complete.store(complete, Ordering::SeqCst);
        }
    }

    impl Bridge for RepairBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 9747})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "inspect_entities" => Ok(json!({"entities": []})),
                "lightning_coverage" => Ok(json!({
                    "attractors": [{"name": "lightning-rod", "x": 0.0, "y": 0.0, "range": 1000000.0}]
                })),
                "check_placement" => {
                    // Build preflight requests carry `remove_ai`; live verification
                    // checks only the target entities.
                    if args.get("remove_ai").is_some() {
                        if self.block_preflight.load(Ordering::SeqCst) {
                            return Ok(json!({
                                "preflight": {"conflict": 0, "player_block": 1, "self_block": 0, "exists": 0, "ok": 0},
                                "conflicts": [{"reason": "player_block"}],
                            }));
                        }
                        Ok(json!({
                            "preflight": {"conflict": 0, "player_block": 0, "self_block": 0, "exists": 0, "ok": args["entities"].as_array().map_or(0, Vec::len)},
                            "conflicts": [],
                        }))
                    } else {
                        let len = args["entities"].as_array().map_or(0, Vec::len);
                        let exists = if self.verification_complete.load(Ordering::SeqCst) { len } else { 0 };
                        Ok(json!({
                            "preflight": {"conflict": 0, "player_block": 0, "self_block": 0, "exists": exists, "ok": len - exists},
                            "conflicts": [],
                        }))
                    }
                }
                "build" => {
                    self.build_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(if self.accept_build {
                        json!({"accepted": true, "job": 77})
                    } else {
                        json!({"accepted": false, "reason": "blocked by test"})
                    })
                }
                "job_status" => {
                    let state = self.job_state.lock().unwrap().clone();
                    let id = args["id"].as_i64().unwrap_or(77);
                    Ok(json!({"id": id, "label": "test", "state": state}))
                }
                other => Err(Error::Command(format!("unexpected recycler_repair mock call: {other}"))),
            }
        }
    }

    fn seeded_with_bridge(
        dir: &std::path::Path,
        bridge: Arc<RepairBridge>,
        transform: impl FnOnce(&mut Json),
    ) -> LogisticsContext {
        let raw: Json = serde_json::from_str(include_str!("../../tests/fixtures/fulgora-real-ledger.json")).unwrap();
        let mut blob = raw["district_data"]["bus-fulgora-recycling"].clone();
        transform(&mut blob);
        let store = WorldStore::new(dir, "fulgora");
        let mut tx = WorldTransaction::new("seed-legacy-recyclers");
        tx.district_data_updates.insert("bus-fulgora-recycling".into(), blob);
        store.commit(&tx, Some("fulgora")).unwrap();
        let data = crate::rules::gamedata::bundled_space_age();
        let settings = Arc::new(RwLock::new(Settings {
            surface: "fulgora".into(),
            ..Settings::default()
        }));
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(data),
            Some(crate::rules::TechState::everything()),
        ));
        LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-fulgora-recycling".into()),
            None,
        )
    }

    fn default_seed(blob: &mut Json) {
        // The fixture's two small recyclers are at their required void count; treat them
        // as legacy capacity-short modules too so all three are rebuilt in one pass.
        for m in blob["bus_state"]["modules"].as_array_mut().unwrap() {
            if m["id"] == "p2:s3-recycle" || m["id"] == "p2:s4-recycle" {
                m["info"]["void_recyclers"] = json!(0);
            }
        }
    }

    fn seeded_context(dir: &std::path::Path, accept_build: bool) -> LogisticsContext {
        seeded_with_bridge(dir, RepairBridge::new(accept_build), default_seed)
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-recycler-{tag}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn two_legacy_modules_in_one_district_both_keep_void_gate_in_ledger() {
        let dir = temp_dir("two");
        let ctx = seeded_context(&dir, true);
        let rows = repair_district(&ctx, "instant").unwrap();
        assert_eq!(rows.len(), 3, "{rows:?}");
        for row in &rows {
            assert_eq!(row["ok"], true, "{row}");
            assert_eq!(row["flow_control"], "void_gate", "{row}");
            assert!(
                row["lightning_shield"]["ok"] == true,
                "rebuilt module tiles must carry a fulfilled lightning shield report: {row}"
            );
        }
        let state = ctx.bus_state(None).expect("repaired bus state");
        for id in ["p2:s1-recycle", "p2:s3-recycle", "p2:s4-recycle"] {
            let module = state.module(id).unwrap_or_else(|| panic!("missing {id} after repair"));
            assert_eq!(
                module.info.get("flow_control").and_then(Json::as_str),
                Some("void_gate"),
                "{id} ledger record was overwritten by an older bus snapshot"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refused_rebuild_is_reported_and_leaves_legacy_ledger_unchanged() {
        let dir = temp_dir("refused");
        let ctx = seeded_context(&dir, false);
        let start = std::time::Instant::now();
        let rows = repair_district(&ctx, "instant").unwrap();
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!("refused legacy recycler repair attempt elapsed_ms={elapsed_ms:.1}");
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(rows.iter().all(|row| row["ok"] == false), "{rows:?}");
        let state = ctx.bus_state(None).expect("bus state");
        for id in ["p2:s1-recycle", "p2:s3-recycle", "p2:s4-recycle"] {
            let module = state.module(id).unwrap();
            assert!(module.info.get("flow_control").is_none(), "{id} must stay legacy after refusal");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn running_job_is_rechecked_next_call_and_ledger_waits_for_live_entities() {
        let dir = temp_dir("running");
        let bridge = RepairBridge::new(true);
        bridge.set_job_state("running");
        bridge.set_verification_complete(false);
        let ctx = seeded_with_bridge(&dir, bridge.clone(), default_seed);
        let before = ctx.bus_state(None).unwrap();

        let first = repair_district(&ctx, "instant").unwrap();
        assert_eq!(first.len(), 3, "{first:?}");
        assert!(first.iter().all(|row| row["ok"] == false && row["pending"] == true), "{first:?}");
        let after_first = ctx.bus_state(None).unwrap();
        for id in ["p2:s1-recycle", "p2:s3-recycle", "p2:s4-recycle"] {
            let module = after_first.module(id).unwrap();
            assert!(module.info.get("flow_control").is_none(), "{id} must not claim repaired while job runs");
            assert_eq!(repair_marker_state(module), Some("pending"), "{id} pending marker");
            assert_eq!(repair_marker_job(module), Some(77), "{id} pending job id");
            assert_eq!(
                module.entities.len(),
                before.module(id).unwrap().entities.len(),
                "{id} old ledger layout must stay while job runs"
            );
        }
        assert_eq!(bridge.build_calls.load(Ordering::SeqCst), 3, "one build per module");

        // The game finishes the jobs later; the next call verifies the live entities.
        bridge.set_job_state("done");
        bridge.set_verification_complete(true);
        let second = repair_district(&ctx, "instant").unwrap();
        assert_eq!(second.len(), 3, "{second:?}");
        assert!(second.iter().all(|row| row["ok"] == true && row["flow_control"] == "void_gate"), "{second:?}");
        assert_eq!(
            bridge.build_calls.load(Ordering::SeqCst),
            3,
            "a finished job must not be rebuilt, only rechecked"
        );
        let after_second = ctx.bus_state(None).unwrap();
        for id in ["p2:s1-recycle", "p2:s3-recycle", "p2:s4-recycle"] {
            let module = after_second.module(id).unwrap();
            assert_eq!(module.info.get("flow_control").and_then(Json::as_str), Some("void_gate"), "{id}");
            assert_eq!(repair_marker_state(module), Some("repaired"), "{id}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn incomplete_job_is_retried_and_never_skipped_forever() {
        let dir = temp_dir("incomplete");
        let bridge = RepairBridge::new(true);
        bridge.set_job_state("done");
        bridge.set_verification_complete(false);
        let ctx = seeded_with_bridge(&dir, bridge.clone(), default_seed);

        let first = repair_district(&ctx, "instant").unwrap();
        assert_eq!(first.len(), 3, "{first:?}");
        assert!(
            first.iter().all(|row| row["ok"] == false && row["pending"] == true && row["reason"] == "build_incomplete"),
            "{first:?}"
        );
        assert_eq!(bridge.build_calls.load(Ordering::SeqCst), 3);
        let after_first = ctx.bus_state(None).unwrap();
        for id in ["p2:s1-recycle", "p2:s3-recycle", "p2:s4-recycle"] {
            let module = after_first.module(id).unwrap();
            assert!(module.info.get("flow_control").is_none(), "{id} incomplete job must not be marked repaired");
            assert_eq!(repair_marker_state(module), Some("pending"), "{id}");
        }

        // Terminal-but-incomplete job: the next call must issue a new build again
        // instead of skipping the module forever.
        let second = repair_district(&ctx, "instant").unwrap();
        assert_eq!(second.len(), 3, "{second:?}");
        assert!(second.iter().all(|row| row["ok"] == false && row["pending"] == true), "{second:?}");
        assert_eq!(
            bridge.build_calls.load(Ordering::SeqCst),
            6,
            "incomplete modules must be tried again on the next call"
        );

        bridge.set_verification_complete(true);
        let third = repair_district(&ctx, "instant").unwrap();
        assert_eq!(third.len(), 3, "{third:?}");
        assert!(third.iter().all(|row| row["ok"] == true), "{third:?}");
        assert_eq!(
            bridge.build_calls.load(Ordering::SeqCst),
            6,
            "verified modules must not build again"
        );
        let after_third = ctx.bus_state(None).unwrap();
        for id in ["p2:s1-recycle", "p2:s3-recycle", "p2:s4-recycle"] {
            let module = after_third.module(id).unwrap();
            assert_eq!(module.info.get("flow_control").and_then(Json::as_str), Some("void_gate"), "{id}");
            assert_eq!(repair_marker_state(module), Some("repaired"), "{id}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn blocked_preflight_refuses_replacement_and_keeps_working_module() {
        let dir = temp_dir("blocked");
        let bridge = RepairBridge::new(true);
        bridge.block_preflight.store(true, Ordering::SeqCst);
        let ctx = seeded_with_bridge(&dir, bridge.clone(), default_seed);
        let before = ctx.bus_state(None).unwrap();

        let rows = repair_district(&ctx, "instant").unwrap();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(
            rows.iter().all(|row| row["ok"] == false && row["reason"] == "placement_blocked"),
            "{rows:?}"
        );
        assert_eq!(
            bridge.build_calls.load(Ordering::SeqCst),
            0,
            "a blocked preflight must not submit a build job that destroys the old module"
        );
        let after = ctx.bus_state(None).unwrap();
        for id in ["p2:s1-recycle", "p2:s3-recycle", "p2:s4-recycle"] {
            let old = before.module(id).unwrap();
            let module = after.module(id).unwrap();
            assert_eq!(module.entities, old.entities, "{id} working module ledger must stay");
            assert!(module.info.get("flow_control").is_none(), "{id}");
            assert!(module.info.get(REPAIR_KEY).is_none(), "{id} refused repair must not leave a pending marker");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bc9dad9_void_gate_ledger_on_incomplete_module_is_found_and_repaired() {
        let dir = temp_dir("legacy-gate");
        let data = crate::rules::gamedata::bundled_space_age();
        let bridge = RepairBridge::new(true);
        bridge.set_job_state("done");
        bridge.set_verification_complete(false);
        let layout = {
            let raw: Json = serde_json::from_str(include_str!("../../tests/fixtures/fulgora-real-ledger.json")).unwrap();
            let blob = raw["district_data"]["bus-fulgora-recycling"].clone();
            let m = blob["bus_state"]["modules"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == "p2:s3-recycle")
                .unwrap();
            let module: ModuleRec = serde_json::from_value(m.clone()).unwrap();
            let rate = module.info.get("in_rate").and_then(Json::as_f64).unwrap();
            let spec = ScrapSort {
                recyclers: 1,
                input_item: "low-density-structure".into(),
                in_rate: Some(rate),
                outputs: vec!["copper-plate".into(), "plastic-bar".into()],
                tiers: Tiers {
                    belt: "fast-transport-belt".into(),
                    inserter: "fast-inserter".into(),
                    pole: "small-electric-pole".into(),
                },
                void_recyclers: 1,
                modules: Vec::new(),
                aquilo_heat: false,
            };
            crate::geometry::bus_layout::normalize(&planetary::recycler(&spec, &data).unwrap())
                .moved(module.x, module.y)
        };
        let layout_clone = layout.clone();
        let ctx = seeded_with_bridge(&dir, bridge.clone(), move |blob| {
            for m in blob["bus_state"]["modules"].as_array_mut().unwrap() {
                if m["id"] == "p2:s3-recycle" {
                    m["entities"] = serde_json::to_value(&layout_clone.entities).unwrap();
                    m["ports"] = serde_json::to_value(&layout_clone.ports).unwrap();
                    let (w, h) = layout_clone.size();
                    m["width"] = json!(w);
                    m["height"] = json!(h);
                    m["info"] = serde_json::to_value(&layout_clone.info).unwrap();
                    assert_eq!(m["info"]["flow_control"], "void_gate");
                    m["info"].as_object_mut().unwrap().remove(REPAIR_KEY);
                } else if m["id"] == "p2:s4-recycle" {
                    m["info"]["void_recyclers"] = json!(1);
                    m["info"]["flow_control"] = json!("void_gate");
                    m["info"]["recycler_repair"] = json!({"state": "repaired"});
                } else if m["id"] == "p2:s1-recycle" {
                    m["info"]["void_recyclers"] = json!(9);
                    m["info"]["flow_control"] = json!("void_gate");
                    m["info"]["recycler_repair"] = json!({"state": "repaired"});
                }
            }
        });

        let first = repair_district(&ctx, "instant").unwrap();
        assert_eq!(first.len(), 1, "only the incomplete void_gate module needs work: {first:?}");
        assert_eq!(first[0]["module"], "p2:s3-recycle", "{first:?}");
        assert_eq!(first[0]["ok"], false, "{first:?}");
        assert_eq!(first[0]["pending"], true, "{first:?}");
        assert_eq!(bridge.build_calls.load(Ordering::SeqCst), 1);
        let pending = ctx.bus_state(None).unwrap();
        let module = pending.module("p2:s3-recycle").unwrap();
        assert!(module.info.get("flow_control").is_none(), "incomplete module must not keep void_gate");
        assert_eq!(repair_marker_state(module), Some("pending"));

        bridge.set_verification_complete(true);
        let second = repair_district(&ctx, "instant").unwrap();
        assert_eq!(second.len(), 1, "{second:?}");
        assert_eq!(second[0]["ok"], true, "{second:?}");
        assert_eq!(bridge.build_calls.load(Ordering::SeqCst), 1, "completed retry must not rebuild");
        let repaired = ctx.bus_state(None).unwrap();
        let module = repaired.module("p2:s3-recycle").unwrap();
        assert_eq!(module.info.get("flow_control").and_then(Json::as_str), Some("void_gate"));
        assert_eq!(repair_marker_state(module), Some("repaired"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn non_scrap_target_void_recyclers_never_stays_below_needed_capacity() {
        assert_eq!(target_void_recyclers("low-density-structure", 1, 2), 2);
        assert_eq!(target_void_recyclers("low-density-structure", 0, 1), 1);
        assert_eq!(target_void_recyclers("low-density-structure", 3, 2), 3);
        assert_eq!(target_void_recyclers(planetary::SCRAP, 4, 9), 9);
    }
}
