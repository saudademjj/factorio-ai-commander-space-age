//! Repair perishable export-depot freshness configuration without replacing entities.
//!
//! Formal Gleba export depots buffer agricultural science packs in a FIFO cascade of
//! passive-provider chests and drain overflow into a spoilage steel chest that feeds a
//! heating tower. Older template builds left the overflow sink inserter without a filter or
//! spoil priority (and some drain arms lack spoiled-first), so old packs could linger or the
//! fresh pack flow could deadlock. This module finds those existing inserters in the bus
//! ledger and reconfigures them in place through the builder's `rc` support.

use super::{district, plan_run};
use crate::core::{BuildMode, Error, Json, JsonExt, Result};
use crate::geometry::bus_layout::{BusState, ModuleRec};
use crate::geometry::templates::base::{add, is_inserter, Entity};
use crate::geometry::templates::landing::SPOILAGE;
use crate::geometry::templates::sa_machines::HEATING_TOWER;
use crate::logistics::LogisticsContext;
use crate::rules::gamedata::GameData;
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

fn is_perishable_item(item: &str, data: &GameData) -> bool {
    item == "agricultural-science-pack"
        || data.items.get(item).is_some_and(|p| p.spoil_ticks > 0)
}

fn find_block_origin(m: &ModuleRec, item: &str) -> Option<(i64, i64)> {
    let stock = m.info.get("stock").and_then(Json::as_object);
    if let Some(arr) = stock.and_then(|s| s.get(item)).and_then(Json::as_array) {
        let coord = |v: &Json| -> Option<i64> {
            v.as_i64().or_else(|| v.as_f64().map(|f| f.floor() as i64))
        };
        if let (Some(sx), Some(sy)) = (arr.first().and_then(coord), arr.get(1).and_then(coord)) {
            return Some((m.x + sx, m.y + sy));
        }
    }
    m.entities
        .iter()
        .find(|e| e.role == "export")
        .map(|e| (e.x, e.y))
}

fn provider_tiles(m: &ModuleRec, ox: i64, oy: i64) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    let mut k = 0i64;
    loop {
        let x = ox + 2 * k;
        if m.entities
            .iter()
            .any(|e| e.role == "export" && e.x == x && e.y == oy)
        {
            out.push((x, oy));
            k += 1;
        } else {
            break;
        }
    }
    out
}

fn spoilage_only(e: &Entity) -> bool {
    if let Some(fs) = e.filters.as_ref().filter(|fs| !fs.is_empty()) {
        return fs.iter().all(|f| f == SPOILAGE);
    }
    e.filter.as_deref() == Some(SPOILAGE)
}

/// A cascade/provider arm must accept the exported item (plus optionally spoilage) and
/// must not whitelist unrelated items.
fn cascade_filter_ok(e: &Entity, item: &str) -> bool {
    if let Some(fs) = e.filters.as_ref().filter(|fs| !fs.is_empty()) {
        return fs.iter().any(|f| f == item)
            && fs.iter().all(|f| f == item || f == SPOILAGE);
    }
    e.filter.as_deref() == Some(item)
}

/// Overflow sink arms must accept both fresh packs and spoilage, and nothing else.
fn accepts_both(e: &Entity, item: &str) -> bool {
    let Some(fs) = e.filters.as_ref().filter(|fs| !fs.is_empty()) else {
        return false;
    };
    fs.iter().any(|f| f == item)
        && fs.iter().any(|f| f == SPOILAGE)
        && fs.iter().all(|f| f == item || f == SPOILAGE)
        && !e.filter.as_deref().is_some_and(|f| !f.is_empty())
}

fn desired_reconfigure(
    e: &Entity,
    item: &str,
    providers: &HashSet<(i64, i64)>,
    sink: Option<(i64, i64)>,
    data: &GameData,
) -> Option<Entity> {
    if !(data.inserters.contains_key(&e.name) || is_inserter(&e.name)) {
        return None;
    }
    let pickup = add((e.x, e.y), e.d, 1);
    let drop = add((e.x, e.y), e.d, -1);
    let pickup_provider = providers.contains(&pickup);
    let drop_sink = sink == Some(drop);
    let pickup_sink = sink == Some(pickup);
    let mut out = e.clone();
    let mut changed = false;

    if pickup_provider {
        if drop_sink {
            // Provider-to-sink drain arm: must only move spoilage, never fresh packs.
            if !spoilage_only(&out) {
                out.filter = Some(SPOILAGE.to_string());
                out.filters = None;
                changed = true;
            }
        } else if providers.contains(&drop) || pickup.1 == drop.1 {
            // Horizontal cascade/refresh arm between provider chests (or the overflow belt):
            // it must accept the exported item, keep spoilage if already allowed, and reject
            // unrelated filters.
            if !cascade_filter_ok(&out, item) {
                let keep_spoilage = out
                    .filters
                    .as_ref()
                    .is_some_and(|fs| fs.iter().any(|f| f == SPOILAGE))
                    || out.filter.as_deref() == Some(SPOILAGE);
                if keep_spoilage {
                    out.filter = None;
                    out.filters = Some(vec![item.to_string(), SPOILAGE.to_string()]);
                } else {
                    out.filter = Some(item.to_string());
                    out.filters = None;
                }
                changed = true;
            }
        } else {
            // Vertical provider drain arm onto the spoilage belt: spoilage-only.
            if !spoilage_only(&out) {
                out.filter = Some(SPOILAGE.to_string());
                out.filters = None;
                changed = true;
            }
        }
        if out.spoil_priority.as_deref() != Some("spoiled-first") {
            out.spoil_priority = Some("spoiled-first".into());
            changed = true;
        }
    } else if drop_sink {
        // Overflow/sink arm dropping into the spoilage steel chest must accept old packs
        // and spoilage alike, preferring spoilage.
        if out.spoil_priority.as_deref() != Some("spoiled-first") {
            out.spoil_priority = Some("spoiled-first".into());
            changed = true;
        }
        if !accepts_both(&out, item) {
            out.filter = None;
            out.filters = Some(vec![item.to_string(), SPOILAGE.to_string()]);
            changed = true;
        }
    }

    if pickup_sink {
        // Burner arm pulling from the spoilage chest into the heating tower.
        let spoilage_ok = if let Some(fs) = out.filters.as_ref().filter(|fs| !fs.is_empty()) {
            fs.len() == 1 && fs[0] == SPOILAGE
        } else {
            out.filter.as_deref() == Some(SPOILAGE)
        };
        if !spoilage_ok {
            out.filter = Some(SPOILAGE.to_string());
            out.filters = None;
            changed = true;
        }
        if out.spoil_priority.as_deref() != Some("spoiled-first") {
            out.spoil_priority = Some("spoiled-first".into());
            changed = true;
        }
    }

    // Any spoilage-only drain inserter must prefer spoiled items first.
    if spoilage_only(&out) && out.spoil_priority.as_deref() != Some("spoiled-first") {
        out.spoil_priority = Some("spoiled-first".into());
        changed = true;
    }

    if changed {
        out.reconfigure = true;
        Some(out)
    } else {
        None
    }
}

fn plan_done(record: &crate::world::PlanRecord) -> bool {
    record.status == "done"
        || (!record.plan.steps.is_empty() && record.plan.steps.iter().all(|s| s.status == "done"))
}

fn progress_reconfigured(ctx: &LogisticsContext, progress: &Json) -> Option<i64> {
    if let Some(n) = progress.get("inserters_reconfigured").and_then(Json::as_i64) {
        return Some(n);
    }
    let mut job_ids = Vec::new();
    if let Some(id) = progress.get("job").and_then(Json::as_i64) {
        job_ids.push(id);
    }
    if let Some(rows) = progress.get("results").and_then(Json::as_array) {
        for row in rows {
            if let Some(n) = row.get("inserters_reconfigured").and_then(Json::as_i64) {
                return Some(n);
            }
            if let Some(id) = row.get("job").and_then(Json::as_i64) {
                job_ids.push(id);
            }
        }
    }
    for id in job_ids {
        if let Ok(job) = ctx.job_status(id) {
            if let Some(n) = job.get("inserters_reconfigured").and_then(Json::as_i64) {
                return Some(n);
            }
        }
    }
    None
}

fn persist_reconfigured_entities(
    ctx: &LogisticsContext,
    district_id: &str,
    module_id: &str,
    changes: &[Entity],
) -> Result<()> {
    let src = ctx.surface();
    let store = district::store(ctx)?;
    let current = store.with_snapshot(Some(&src), |s| s.district_data.get(district_id).cloned())?;
    let Some(mut data) = current else {
        return Ok(());
    };
    let Some(bus) = data.get_mut("bus_state") else {
        return Ok(());
    };
    let mut updated = false;
    for key in ["modules", "detached"] {
        let Some(arr) = bus.get_mut(key).and_then(Json::as_array_mut) else {
            continue;
        };
        let Some(module) = arr
            .iter_mut()
            .find(|m| m.get("id").and_then(Json::as_str) == Some(module_id))
        else {
            continue;
        };
        let Some(entities) = module.get_mut("entities").and_then(Json::as_array_mut) else {
            continue;
        };
        for change in changes {
            let mut stored = change.clone();
            stored.reconfigure = false;
            let value = serde_json::to_value(&stored)?;
            if let Some(slot) = entities.iter_mut().find(|e| {
                e.get("name").and_then(Json::as_str) == Some(change.name.as_str())
                    && e.get("x").and_then(|v| v.as_i64()) == Some(change.x)
                    && e.get("y").and_then(|v| v.as_i64()) == Some(change.y)
            }) {
                *slot = value;
                updated = true;
            }
        }
    }
    if !updated {
        return Ok(());
    }
    let mut tx = crate::world::WorldTransaction::new(format!("export_freshness_ledger:{module_id}"));
    tx.district_data_updates.insert(district_id.to_string(), data);
    store.commit_tx(&tx, Some(&src))?;
    Ok(())
}

/// Reconfigure existing perishable export-depot inserters in `district_id`.
pub(crate) fn repair_district(
    ctx: &LogisticsContext,
    district_id: &str,
    mode: &str,
) -> Result<Json> {
    let src = ctx.surface();
    let did = district_id;
    let build_mode = BuildMode::parse(mode).unwrap_or(BuildMode::Instant);
    if build_mode == BuildMode::Ghost {
        return Ok(json!({
            "surface": src, "district": did, "skipped": "ghost_mode",
            "modules": [], "repaired": [], "already_fresh": [], "blocked": [], "warnings": [],
        }));
    }
    let store = district::store(ctx)?;
    let bus_val = store.with_snapshot(Some(&src), |snap| {
        snap.district_data
            .get(did)
            .and_then(|b| b.get("bus_state"))
            .cloned()
    })?;
    let Some(bus_val) = bus_val else {
        return Ok(json!({
            "surface": src, "district": did, "skipped": "no_bus_state",
            "modules": [], "repaired": [], "already_fresh": [], "blocked": [], "warnings": [],
        }));
    };
    let bus: BusState = serde_json::from_value(bus_val)
        .map_err(|e| Error::Command(format!("领地 {did} 总线账本无法解析：{e}")))?;
    let data = ctx.data();

    let mut modules = Vec::new();
    let mut repaired = Vec::new();
    let mut already_fresh = Vec::new();
    let blocked: Vec<Json> = Vec::new();
    let mut warnings = Vec::new();

    for m in bus
        .modules
        .iter()
        .chain(&bus.detached)
        .filter(|m| m.kind == "export_depot")
    {
        let items: Vec<String> = m
            .info
            .get("export_items")
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
            .filter_map(Json::as_str)
            .filter(|item| is_perishable_item(item, &data))
            .map(str::to_owned)
            .collect();
        for item in items {
            let Some((ox, oy)) = find_block_origin(m, &item) else {
                warnings.push(format!("{src} 模块 {} 出口 {} 找不到出口箱原点", m.id, item));
                continue;
            };
            let providers = provider_tiles(m, ox, oy);
            let provider_set: HashSet<(i64, i64)> = providers.iter().copied().collect();
            let sink = m
                .entities
                .iter()
                .find(|e| {
                    e.role == "spoilage" && e.name == "steel-chest" && e.x == ox && e.y == oy + 2
                })
                .map(|e| (e.x, e.y));
            if sink.is_none() {
                warnings.push(format!(
                    "{src} 模块 {} 出口 {} 在 ({},{}) 缺少腐料钢箱，未自动创建",
                    m.id, item, ox, oy + 2
                ));
            }
            if !m.entities.iter().any(|e| e.name == HEATING_TOWER) {
                warnings.push(format!("{src} 模块 {} 缺少加热塔，腐料无法焚烧", m.id));
            }
            for &(px, py) in &providers {
                let read_ok = m
                    .entities
                    .iter()
                    .find(|e| e.role == "export" && e.x == px && e.y == py)
                    .and_then(|e| e.circuit.as_ref())
                    .and_then(|c| c.get("read_contents"))
                    .and_then(Json::as_bool)
                    == Some(true);
                if !read_ok {
                    warnings.push(format!(
                        "{src} 模块 {} 出口箱 ({},{}) 未开启电路 read_contents",
                        m.id, px, py
                    ));
                }
            }

            let plan_id = format!(
                "export-freshness-{src}-{}",
                short_hash(&[&src, did, &m.id, &item])
            );
            let mut recorded =
                store.with_snapshot(Some(&src), |s| s.plans.get(&plan_id).cloned())?;
            let changes: Vec<Entity> = m
                .entities
                .iter()
                .filter_map(|e| desired_reconfigure(e, &item, &provider_set, sink, &data))
                .collect();
            if changes.is_empty() {
                if recorded.as_ref().is_some_and(plan_done) {
                    modules.push(json!({
                        "module": m.id, "item": item, "origin": [ox, oy],
                        "providers": providers.len(),
                        "sink": sink.map(|(x, y)| json!([x, y])),
                        "plan": plan_id, "state": "plan_done",
                    }));
                    already_fresh.push(json!({
                        "module": m.id, "item": item, "plan": plan_id, "reason": "plan_done",
                    }));
                } else {
                    modules.push(json!({
                        "module": m.id, "item": item, "origin": [ox, oy],
                        "providers": providers.len(),
                        "sink": sink.map(|(x, y)| json!([x, y])),
                        "plan": plan_id,
                        "needs_reconfigure": [],
                    }));
                    already_fresh.push(json!({
                        "module": m.id, "item": item, "plan": plan_id, "reason": "no_changes",
                    }));
                }
                continue;
            }
            modules.push(json!({
                "module": m.id, "item": item, "origin": [ox, oy],
                "providers": providers.len(),
                "sink": sink.map(|(x, y)| json!([x, y])),
                "plan": plan_id,
                "needs_reconfigure": changes.iter().map(|e| json!([e.x, e.y])).collect::<Vec<_>>(),
            }));

            if recorded
                .as_ref()
                .is_none_or(|r| r.status == "abandoned" || plan_done(r))
            {
                let mut plan = Plan::new(&plan_id, &format!("export-freshness:{src}"), 0.0);
                plan.district_id = did.to_string();
                let mut step = PlanStep::new(
                    "reconfigure_export_freshness",
                    "standalone",
                    &format!("为 {src} 模块 {} 出口 {} 重配保鲜机械臂", m.id, item),
                );
                step.params
                    .insert("entities".into(), serde_json::to_value(&changes)?);
                step.params.insert("_skip_follow_up".into(), json!(true));
                plan.steps.push(step);
                let snap = store.save_plan(&plan, Some(&src), "pending")?;
                recorded = snap.plans.get(&plan_id).cloned();
            }
            let Some(mut rec) = recorded else {
                continue;
            };
            let step_is_pending = rec
                .plan
                .steps
                .iter()
                .all(|s| s.status == "pending" && s.job.is_none());
            if rec.status == "pending" && step_is_pending {
                // A pending plan left by an earlier crash/version may carry only a
                // subset of the changes; refresh it so the real current changes
                // are what gets sent to the builder.
                if let Some(step) = rec.plan.steps.first_mut() {
                    let stored = step.params.get("entities").cloned();
                    let fresh = serde_json::to_value(&changes).ok();
                    if stored != fresh {
                        if let Some(fresh) = fresh {
                            step.params.insert("entities".into(), fresh);
                            store.save_plan(&rec.plan, Some(&src), "pending")?;
                        }
                    }
                }
            }
            let executed_changes: Vec<Entity> = rec
                .plan
                .steps
                .first()
                .and_then(|s| s.params.get("entities"))
                .cloned()
                .and_then(|v| serde_json::from_value::<Vec<Entity>>(v).ok())
                .filter(|rows| !rows.is_empty())
                .unwrap_or_else(|| changes.clone());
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
                    // A stale journal proposal may have been resumed instead of the
                    // refreshed plan step; persist only what the completed proposal/job
                    // actually touched, never unexecuted refreshed arms.
                    let executed_changes = plan_run::record(ctx, &plan_id)
                        .ok()
                        .and_then(|rec| rec.plan.steps.into_iter().next())
                        .and_then(|step| step.params.get("entities").cloned())
                        .and_then(|v| serde_json::from_value::<Vec<Entity>>(v).ok())
                        .filter(|rows| !rows.is_empty())
                        .unwrap_or(executed_changes);
                    persist_reconfigured_entities(ctx, did, &m.id, &executed_changes)?;
                    let mut row = json!({
                        "module": m.id,
                        "item": item,
                        "plan": plan_id,
                        "inserters": executed_changes.iter().map(|e| json!([e.x, e.y])).collect::<Vec<_>>(),
                    });
                    if let Some(n) = progress_reconfigured(ctx, &progress) {
                        row["inserters_reconfigured"] = json!(n);
                    }
                    repaired.push(row);
                }
                Ok(progress) => {
                    let _ = store.save_plan(&rec.plan, Some(&src), "abandoned");
                    warnings.push(format!(
                        "{src} 模块 {} 出口 {} 保鲜重配未完成（{plan_id}）：{progress}",
                        m.id, item
                    ));
                }
                Err(err) => {
                    let _ = store.save_plan(&rec.plan, Some(&src), "abandoned");
                    warnings.push(format!(
                        "{src} 模块 {} 出口 {} 保鲜重配失败（{plan_id}）：{err}",
                        m.id, item
                    ));
                }
            }
        }
    }

    Ok(json!({
        "surface": src,
        "district": did,
        "modules": modules,
        "repaired": repaired,
        "already_fresh": already_fresh,
        "blocked": blocked,
        "warnings": warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Bridge, Settings};
    use crate::execution::district;
    use crate::geometry::bus_layout::ModuleRec;
    use crate::geometry::templates::platform::{build_export_depot, ExportDepotSpec};
    use crate::perception::PerceptionEngine;
    use crate::rules::TechState;
    use crate::world::WorldStore;
    use indexmap::IndexMap;
    use std::sync::{Arc, Mutex, RwLock};

    struct FreshnessBridge {
        built: Mutex<Vec<Vec<Json>>>,
        jobs: Mutex<Vec<Json>>,
    }

    impl Bridge for FreshnessBridge {
        fn call(&self, cmd: &str, args: Json) -> crate::core::Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 1})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "resource_grid" | "resource_entities" | "pole_networks" => {
                    Ok(json!({"rows": [], "entities": [], "networks": []}))
                }
                "export_prototypes" => Ok(json!({})),
                "set_config" | "generate_chunks" => Ok(json!({"ok": true})),
                "get_config" => Ok(json!({
                    "human_margin": 2,
                    "build_mode": "instant",
                    "build_mode_from_game": true,
                    "free_materials": false,
                    "auto_craft": false,
                })),
                "check_placement" => {
                    let ents = args["entities"].as_array().cloned().unwrap_or_default();
                    Ok(json!({
                        "preflight": {
                            "conflict": 0, "player_block": 0, "self_block": 0,
                            "exists": ents.len(), "ok": ents.len(),
                        },
                        "conflicts": [],
                    }))
                }
                "build" => {
                    let ents = args["entities"].as_array().cloned().unwrap_or_default();
                    let reconfigured = ents.iter().filter(|e| e["rc"] == json!(true)).count() as i64;
                    let mut jobs = self.jobs.lock().unwrap();
                    let jid = (jobs.len() + 1) as u64;
                    jobs.push(json!({
                        "id": jid,
                        "state": "done",
                        "label": args["label"].as_str().unwrap_or(""),
                        "mode": args["mode"].as_str().unwrap_or("instant"),
                        "placed": 0,
                        "built": 0,
                        "failed": 0,
                        "counts": {"done": 0, "exists": ents.len()},
                        "inserters_reconfigured": reconfigured,
                    }));
                    self.built.lock().unwrap().push(ents);
                    Ok(json!({
                        "ok": true, "accepted": true, "job": jid,
                        "state": "done", "built": 0, "placed": 0,
                    }))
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
                other => Err(crate::core::Error::Command(format!(
                    "unexpected export freshness mock call: {other}"
                ))),
            }
        }
    }

    fn fixture(
        modify: impl FnOnce(&mut Vec<Entity>),
    ) -> (LogisticsContext, std::path::PathBuf, Arc<FreshnessBridge>, String) {
        let data = crate::rules::gamedata::bundled_space_age();
        let lay = build_export_depot(
            &ExportDepotSpec {
                items: vec!["agricultural-science-pack".into()],
                limits: IndexMap::from([("agricultural-science-pack".into(), 1000)]),
                ..Default::default()
            },
            &data,
        )
        .unwrap();
        let (mx, my) = (428i64, 26i64);
        let (w, h) = lay.size();
        let mut moved = lay.moved(mx, my);
        modify(&mut moved.entities);
        let module = ModuleRec {
            id: "p9:s1-export".into(),
            name: "export_depot".into(),
            kind: "export_depot".into(),
            x: mx,
            y: my,
            width: w,
            height: h,
            entities: moved.entities,
            ports: moved.ports,
            external: vec![],
            warnings: vec![],
            info: lay.info.clone(),
        };
        let did = "bus-gleba-export".to_string();
        let snap = json!({
            "schema_version": 2,
            "surface": "gleba",
            "planet": "gleba",
            "active_district": did,
            "district_data": {
                did.clone(): {"bus_state": {
                    "version": 1, "x0": 0, "B": 40, "end_x": 460,
                    "modules": [module],
                }},
            },
            "assets": {"assets": {}, "player_tiles": []},
            "plans": {},
        });
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fai-export-freshness-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(dir.join("worlds")).unwrap();
        std::fs::write(
            dir.join("worlds").join("gleba.world.json"),
            serde_json::to_string(&snap).unwrap(),
        )
        .unwrap();
        let store = WorldStore::new(&dir, "gleba");
        let bridge = Arc::new(FreshnessBridge {
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "gleba".into(),
            state_file: dir.join("base_state.json"),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone() as Arc<dyn Bridge>,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some(did.clone()),
            None,
        );
        (ctx, dir, bridge, did)
    }

    fn clear_sink_arm(ents: &mut Vec<Entity>) {
        let arm = ents
            .iter_mut()
            .find(|e| e.name == "inserter" && e.x == 429 && e.y == 31)
            .expect("formal sink arm at (429,31)");
        arm.filter = None;
        arm.filters = None;
        arm.spoil_priority = None;
    }

    #[test]
    fn missing_sink_arm_priority_reconfigures_existing_inserter_then_is_idempotent() {
        let (ctx, dir, bridge, did) = fixture(clear_sink_arm);
        let report = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(
            report["repaired"].as_array().map(Vec::len),
            Some(1),
            "expected one repaired module: {report}"
        );
        assert_eq!(report["repaired"][0]["module"], "p9:s1-export");
        assert_eq!(report["repaired"][0]["inserters"], json!([[429, 31]]));
        assert_eq!(report["repaired"][0]["inserters_reconfigured"], json!(1));
        let batches = bridge.built.lock().unwrap().clone();
        assert_eq!(batches.len(), 1, "one standalone build/reconfigure request");
        let specs = &batches[0];
        assert_eq!(specs.len(), 1, "only the defective sink arm is sent: {specs:?}");
        let spec = &specs[0];
        assert_eq!(spec["n"], json!("inserter"));
        assert_eq!(spec["rc"], json!(true));
        assert_eq!(spec["sp"], json!("spoiled-first"));
        assert_eq!(
            spec["fs"],
            json!(["agricultural-science-pack", "spoilage"])
        );
        assert_eq!(spec["x"].as_f64().unwrap().floor() as i64, 429);
        assert_eq!(spec["y"].as_f64().unwrap().floor() as i64, 31);
        let plan_id = report["repaired"][0]["plan"].as_str().unwrap().to_string();
        let store = district::store(&ctx).unwrap();
        let snap = store.snapshot(Some("gleba")).unwrap();
        assert_eq!(snap.plans.get(&plan_id).unwrap().status, "done");

        let second = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(second["repaired"], json!([]), "{second}");
        assert!(second["already_fresh"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["reason"] == "plan_done"));
        assert_eq!(bridge.built.lock().unwrap().len(), 1, "second pass builds nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spoilage_only_sink_arm_gets_item_and_spoilage_filters() {
        let (ctx, dir, bridge, did) = fixture(|ents| {
            let arm = ents
                .iter_mut()
                .find(|e| e.name == "inserter" && e.x == 429 && e.y == 31)
                .unwrap();
            arm.filter = Some("spoilage".into());
            arm.filters = None;
            arm.spoil_priority = None;
        });
        let report = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(
            report["repaired"].as_array().map(Vec::len),
            Some(1),
            "{report}"
        );
        let batches = bridge.built.lock().unwrap().clone();
        assert_eq!(batches.len(), 1);
        let specs = &batches[0];
        assert_eq!(specs.len(), 1);
        let spec = &specs[0];
        assert_eq!(spec["rc"], json!(true));
        assert_eq!(spec["sp"], json!("spoiled-first"));
        assert_eq!(
            spec["fs"],
            json!(["agricultural-science-pack", "spoilage"])
        );
        assert!(spec.get("f").is_none(), "single filter must be cleared: {spec}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compliant_export_depot_needs_no_reconfigure() {
        let (ctx, dir, bridge, did) = fixture(|_| {});
        let report = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(report["repaired"], json!([]), "{report}");
        assert!(report["already_fresh"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["reason"] == "no_changes"));
        assert_eq!(bridge.built.lock().unwrap().len(), 0);
        let store = district::store(&ctx).unwrap();
        let snap = store.snapshot(Some("gleba")).unwrap();
        assert!(snap.plans.is_empty(), "compliant depot must not create a plan");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unfiltered_provider_to_sink_drain_arm_gets_spoilage_only_filter() {
        let (ctx, dir, bridge, did) = fixture(|ents| {
            let arm = ents
                .iter_mut()
                .find(|e| e.name == "inserter" && e.x == 428 && e.y == 30)
                .expect("direct provider-to-sink drain arm at (428,30)");
            arm.filter = None;
            arm.filters = None;
            arm.spoil_priority = None;
        });
        let report = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(
            report["repaired"].as_array().map(Vec::len),
            Some(1),
            "{report}"
        );
        assert_eq!(report["repaired"][0]["inserters"], json!([[428, 30]]));
        let batches = bridge.built.lock().unwrap().clone();
        assert_eq!(batches.len(), 1);
        let specs = &batches[0];
        assert_eq!(specs.len(), 1, "only the drain arm is sent: {specs:?}");
        let spec = &specs[0];
        assert_eq!(spec["n"], json!("inserter"));
        assert_eq!(spec["rc"], json!(true));
        assert_eq!(spec["f"], json!("spoilage"));
        assert_eq!(spec["sp"], json!("spoiled-first"));
        assert!(spec.get("fs").is_none(), "drain arm must be spoilage-only: {spec}");
        assert_eq!(spec["x"].as_f64().unwrap().floor() as i64, 428);
        assert_eq!(spec["y"].as_f64().unwrap().floor() as i64, 30);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cascade_arm_with_spoilage_only_filter_is_fixed_to_accept_item() {
        let (ctx, dir, bridge, did) = fixture(|ents| {
            let arm = ents
                .iter_mut()
                .find(|e| e.name == "inserter" && e.x == 429 && e.y == 29)
                .expect("cascade arm at (429,29)");
            arm.filter = None;
            arm.filters = Some(vec!["spoilage".into()]);
            arm.spoil_priority = Some("spoiled-first".into());
        });
        let report = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(
            report["repaired"].as_array().map(Vec::len),
            Some(1),
            "{report}"
        );
        assert_eq!(report["repaired"][0]["inserters"], json!([[429, 29]]));
        let batches = bridge.built.lock().unwrap().clone();
        assert_eq!(batches.len(), 1);
        let specs = &batches[0];
        assert_eq!(specs.len(), 1, "only the cascade arm is sent: {specs:?}");
        let spec = &specs[0];
        assert_eq!(spec["rc"], json!(true));
        assert_eq!(spec["sp"], json!("spoiled-first"));
        assert_eq!(
            spec["fs"],
            json!(["agricultural-science-pack", "spoilage"])
        );
        assert!(spec.get("f").is_none(), "stale single filter must be cleared: {spec}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn overflow_sink_arm_with_wrong_filter_gets_item_spoilage_and_priority() {
        let (ctx, dir, bridge, did) = fixture(|ents| {
            let arm = ents
                .iter_mut()
                .find(|e| e.name == "inserter" && e.x == 429 && e.y == 31)
                .expect("formal sink arm at (429,31)");
            arm.filter = Some("agricultural-science-pack".into());
            arm.filters = None;
            arm.spoil_priority = None;
        });
        let report = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(
            report["repaired"].as_array().map(Vec::len),
            Some(1),
            "{report}"
        );
        let batches = bridge.built.lock().unwrap().clone();
        assert_eq!(batches.len(), 1);
        let specs = &batches[0];
        assert_eq!(specs.len(), 1);
        let spec = &specs[0];
        assert_eq!(spec["rc"], json!(true));
        assert_eq!(spec["sp"], json!("spoiled-first"));
        assert_eq!(
            spec["fs"],
            json!(["agricultural-science-pack", "spoilage"])
        );
        assert!(spec.get("f").is_none(), "single filter must be cleared: {spec}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reused_pending_plan_refreshes_step_params_and_persists_only_executed_changes() {
        let clear_two = |ents: &mut Vec<Entity>| {
            clear_sink_arm(ents);
            let arm = ents
                .iter_mut()
                .find(|e| e.name == "inserter" && e.x == 428 && e.y == 30)
                .expect("drain arm at (428,30)");
            arm.filter = None;
            arm.filters = None;
            arm.spoil_priority = None;
        };
        let (ctx, dir, bridge, did) = fixture(clear_two);
        let first = repair_district(&ctx, &did, "instant").unwrap();
        let repair_rows = first["repaired"].as_array().expect("repaired rows");
        let plan_id = repair_rows
            .iter()
            .find(|r| r["plan"].is_string())
            .and_then(|r| r["plan"].as_str())
            .expect("deterministic plan id")
            .to_string();
        let specs = bridge.built.lock().unwrap()[0].clone();
        assert_eq!(specs.len(), 2, "both arms must be sent: {specs:?}");
        let _ = std::fs::remove_dir_all(&dir);

        let (ctx, dir, bridge, did) = fixture(clear_two);
        let store = district::store(&ctx).unwrap();
        let mut stale = Plan::new(&plan_id, &format!("export-freshness:gleba"), 0.0);
        stale.district_id = did.clone();
        let mut step = PlanStep::new(
            "reconfigure_export_freshness",
            "standalone",
            "stale pending plan with only one change",
        );
        step.params.insert("entities".into(), json!([specs[0]]));
        step.params.insert("_skip_follow_up".into(), json!(true));
        stale.steps.push(step);
        store.save_plan(&stale, Some("gleba"), "pending").unwrap();

        let second = repair_district(&ctx, &did, "instant").unwrap();
        let rows = second["repaired"].as_array().expect("repaired rows");
        let row = rows
            .iter()
            .find(|r| r["plan"] == json!(plan_id))
            .expect("reused plan row");
        assert_eq!(
            row["inserters"].as_array().map(Vec::len),
            Some(2),
            "stale pending plan must be refreshed to both changes: {second}"
        );
        let built = bridge.built.lock().unwrap().clone();
        assert_eq!(built.len(), 1);
        assert_eq!(built[0].len(), 2, "both real changes must be sent: {:?}", built[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn store_first_plan_entities(
        ctx: &LogisticsContext,
        plan_id: &str,
    ) -> Vec<Json> {
        let store = district::store(ctx).unwrap();
        store
            .plans(Some("gleba"))
            .unwrap()
            .get(plan_id)
            .and_then(|r| r.plan.steps.first())
            .and_then(|s| s.params.get("entities"))
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn stale_journal_proposal_persists_only_executed_arm_and_leaves_rest_for_next_pass() {
        use crate::world::journal::{Intent, StepJournal};
        let clear_two = |ents: &mut Vec<Entity>| {
            clear_sink_arm(ents);
            let arm = ents
                .iter_mut()
                .find(|e| e.name == "inserter" && e.x == 428 && e.y == 30)
                .expect("drain arm at (428,30)");
            arm.filter = None;
            arm.filters = None;
            arm.spoil_priority = None;
        };
        let (ctx, dir, bridge, did) = fixture(clear_two);
        let first = repair_district(&ctx, &did, "instant").unwrap();
        let plan_id = first["repaired"][0]["plan"].as_str().unwrap().to_string();
        assert_eq!(bridge.built.lock().unwrap()[0].len(), 2, "both arms must be sent");
        let stored_changes = store_first_plan_entities(&ctx, &plan_id);
        assert_eq!(stored_changes.len(), 2, "{stored_changes:?}");
        let _ = std::fs::remove_dir_all(&dir);

        let (ctx, dir, bridge, did) = fixture(clear_two);
        let store = district::store(&ctx).unwrap();
        let one_arm = json!([stored_changes[0]]);
        let mut stale = Plan::new(&plan_id, "export-freshness:gleba", 0.0);
        stale.district_id = did.clone();
        let mut pending_step = PlanStep::new(
            "reconfigure_export_freshness",
            "standalone",
            "stale pending plan with only one change",
        );
        pending_step.params.insert("entities".into(), one_arm.clone());
        pending_step.params.insert("_skip_follow_up".into(), json!(true));
        stale.steps.push(pending_step.clone());
        store.save_plan(&stale, Some("gleba"), "pending").unwrap();

        pending_step.status = "submitted".into();
        pending_step.job = Some(200);
        pending_step.jobs = vec![200];
        pending_step.params.insert("entities".into(), one_arm);
        let label = format!("{plan_id}:reconfigure_export_freshness");
        let proposal = crate::execution::placement::Proposal {
            step: pending_step,
            delta: crate::world::WorldTransaction::new("stale-journal"),
            request: json!({"label": label, "mode": "instant"}),
        };
        let journal = StepJournal::new(
            &store.path_for(Some("gleba")),
            &plan_id,
            "reconfigure_export_freshness",
        );
        journal
            .begin(&Intent {
                plan: plan_id.clone(),
                step: "reconfigure_export_freshness".into(),
                surface: "gleba".into(),
                mode: "instant".into(),
                payload: Some(serde_json::to_value(&proposal).unwrap()),
            })
            .unwrap();
        bridge.jobs.lock().unwrap().push(json!({
            "id": 200,
            "state": "done",
            "label": label,
            "mode": "instant",
            "counts": {"done": 0, "exists": 1},
            "inserters_reconfigured": 1,
        }));

        let second = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(
            second["repaired"][0]["inserters"].as_array().map(Vec::len),
            Some(1),
            "only the actually resumed arm may be reported: {second}"
        );
        assert!(bridge.built.lock().unwrap().is_empty(), "stale proposal must not rebuild");

        // The other defect arm was never persisted as fixed; the next pass must repair it.
        let third = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(
            third["repaired"].as_array().map(Vec::len),
            Some(1),
            "unexecuted arm must remain defective for the next pass: {third}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn completed_plan_reconfigures_again_when_entities_regress() {
        let (ctx, dir, bridge, did) = fixture(clear_sink_arm);
        let first = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(
            first["repaired"].as_array().map(Vec::len),
            Some(1),
            "{first}"
        );
        assert_eq!(bridge.built.lock().unwrap().len(), 1);

        // Simulate a rebuild or manual edit losing the sink arm's filter and priority while
        // the deterministic plan id is already recorded done.
        let store = district::store(&ctx).unwrap();
        let mut data = store
            .with_snapshot(Some("gleba"), |s| s.district_data.get(&did).cloned())
            .unwrap()
            .expect("district data");
        let entities = data["bus_state"]["modules"][0]["entities"]
            .as_array_mut()
            .expect("module entities");
        let arm = entities
            .iter_mut()
            .find(|e| {
                e.get("name").and_then(Json::as_str) == Some("inserter")
                    && e.get("x").and_then(|v| v.as_i64()) == Some(429)
                    && e.get("y").and_then(|v| v.as_i64()) == Some(31)
            })
            .expect("stored sink arm");
        arm["filter"] = Json::Null;
        arm["filters"] = Json::Null;
        arm["spoil_priority"] = Json::Null;
        let mut tx = crate::world::WorldTransaction::new("test_regress_sink_arm");
        tx.district_data_updates.insert(did.clone(), data);
        store.commit_tx(&tx, Some("gleba")).unwrap();

        let second = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(
            second["repaired"].as_array().map(Vec::len),
            Some(1),
            "regressed arm must be repaired despite a done plan: {second}"
        );
        assert_eq!(second["repaired"][0]["inserters"], json!([[429, 31]]));
        assert_eq!(bridge.built.lock().unwrap().len(), 2, "repair must dispatch again");
        let plan_id = second["repaired"][0]["plan"].as_str().unwrap().to_string();
        let snap = store.snapshot(Some("gleba")).unwrap();
        assert_eq!(snap.plans.get(&plan_id).unwrap().status, "done");

        let third = repair_district(&ctx, &did, "instant").unwrap();
        assert_eq!(third["repaired"], json!([]), "{third}");
        assert_eq!(bridge.built.lock().unwrap().len(), 2, "third pass builds nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
