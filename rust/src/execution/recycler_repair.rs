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
    bus_layout::BusManager,
    templates::{
        base::Entity,
        planetary::{self, ScrapSort},
        production::Tiers,
    },
};
use crate::logistics::{base::entlikes, LogisticsContext};
use crate::world::{ledgers::entities_to_asset_records, WorldTransaction};
use serde_json::json;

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

/// Inspect and repair legacy `sa_scrap_recycler` modules in the active district.
/// Returns one row per attempted module rebuild.
pub(crate) fn repair_district(ctx: &LogisticsContext, mode: &str) -> Result<Vec<Json>> {
    let Some(mut state) = ctx.bus_state(None) else {
        return Ok(Vec::new());
    };
    let did = ctx.active_district_id();
    let surface = ctx.surface();
    let data = ctx.data();
    let store = district::store(ctx)?;
    let mut out = Vec::new();
    let module_ids: Vec<String> = state
        .modules
        .iter()
        .filter(|m| {
            m.kind == "sa_scrap_recycler"
                && m.info.get("flow_control").and_then(Json::as_str) != Some("void_gate")
        })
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
        let (needed_void, work) = if input == planetary::SCRAP {
            let work = planetary::void_work_per_input(&input).unwrap_or(0.0);
            ((rate * work - 1e-9).ceil().max(2.0) as i64, work)
        } else {
            let work = planetary::void_work_per_input(&input).unwrap_or(0.0);
            (((rate * work - 1e-9).ceil() as i64).clamp(1, 4), work)
        };
        let live = match live_locked_status(ctx, &module) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let (locked, live_report) = live;
        let capacity_short = old_void < needed_void;
        if !locked && !capacity_short {
            continue;
        }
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
        let mut void_recyclers = needed_void.max(1);
        if input != planetary::SCRAP {
            void_recyclers = old_void.max(1);
        }
        let spec = ScrapSort {
            recyclers,
            input_item: input.clone(),
            in_rate: Some(rate),
            outputs: outputs.clone(),
            tiers: infer_tiers(ctx, &module),
            void_recyclers,
            modules: Vec::new(),
            aquilo_heat: false,
            both_lanes: false,
        };
        let layout = match planetary::recycler(&spec, &data) {
            Ok(l) => l,
            Err(ex) => {
                out.push(json!({"ok": false, "district": did, "module": mid, "reason": ex.to_string()}));
                continue;
            }
        };
        let mut bus = BusManager::new(state.clone(), data.clone());
        let replaced = match bus.replace_module(&mid, &layout) {
            Ok(r) => r,
            Err(ex) => {
                out.push(json!({"ok": false, "district": did, "module": mid, "reason": ex.to_string()}));
                continue;
            }
        };
        let label = format!("recycle-repair:{did}:{mid}");
        let mut diff = replaced.diff;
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
        let remove_n = diff.remove.iter().filter(|e| !diff.add.contains(e)).count();
        let add_n = diff.add.len();
        let mut tx = WorldTransaction::new(&label);
        district::bus_delta(ctx, &bus, district::lease_in(ctx, &did, &bus, None)?, &mut tx)?;
        let tiles: Vec<_> = diff.remove.iter().flat_map(Entity::tiles).collect();
        let mut gone = store.with_snapshot(Some(&surface), |snap| snap.asset_ledger().ai_asset_ids_at_tiles(&tiles))?;
        gone.sort();
        gone.dedup();
        tx.remove_assets = gone;
        tx.upsert_assets = entities_to_asset_records(&entlikes(&diff.add), "ai", &did, &mid, &mid, false);
        let request = placement::request(ctx, &diff, &surface, &label, mode);
        let reply = ctx.bridge().call("build", request)?;
        if reply["accepted"] != true {
            out.push(json!({
                "ok": false, "district": did, "module": mid,
                "reason": reply.get("reason").cloned().unwrap_or_else(|| json!("build rejected")),
                "conflicts": reply.get("conflicts").cloned().unwrap_or(Json::Null),
            }));
            continue;
        }
        store.commit(&tx, Some(&surface))?;
        // Later modules in the same district must build on the state that includes every
        // earlier replacement; reusing the pre-loop snapshot would write the old record back.
        state = bus.state.clone();
        let mut module_tiles: Vec<Tile> = replaced.module.entities.iter().flat_map(Entity::tiles).collect();
        module_tiles.sort_unstable();
        module_tiles.dedup();
        let lightning_shield = match super::power::shield_tiles_lightning(ctx, &module_tiles, mode, true) {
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
        };
        out.push(json!({
            "ok": true,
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
            "removed": remove_n,
            "added": add_n,
            "live": live_report,
            "lightning_shield": lightning_shield,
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
    use std::sync::{Arc, RwLock};

    struct RepairBridge {
        accept_build: bool,
    }

    impl Bridge for RepairBridge {
        fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 1})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "inspect_entities" => Ok(json!({"entities": []})),
                "lightning_coverage" => Ok(json!({
                    "attractors": [{"name": "lightning-rod", "x": 0.0, "y": 0.0, "range": 1000000.0}]
                })),
                "build" => Ok(if self.accept_build {
                    json!({"accepted": true, "job": 77})
                } else {
                    json!({"accepted": false, "reason": "blocked by test"})
                }),
                "job_status" => Ok(json!({"id": 77, "label": "test", "state": "done"})),
                other => Err(Error::Command(format!("unexpected recycler_repair mock call: {other}"))),
            }
        }
    }

    fn seeded_context(dir: &std::path::Path, accept_build: bool) -> LogisticsContext {
        let raw: Json = serde_json::from_str(include_str!("../../tests/fixtures/fulgora-real-ledger.json")).unwrap();
        let mut blob = raw["district_data"]["bus-fulgora-recycling"].clone();
        // The fixture's two small recyclers are at their required void count; treat them
        // as legacy capacity-short modules too so all three are rebuilt in one pass.
        for m in blob["bus_state"]["modules"].as_array_mut().unwrap() {
            if m["id"] == "p2:s3-recycle" || m["id"] == "p2:s4-recycle" {
                m["info"]["void_recyclers"] = json!(0);
            }
        }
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
            Arc::new(RepairBridge { accept_build }),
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
}
