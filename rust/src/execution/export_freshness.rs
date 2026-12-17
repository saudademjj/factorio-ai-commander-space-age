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

fn has_any_filter(e: &Entity) -> bool {
    e.filter.as_ref().is_some_and(|f| !f.is_empty())
        || e.filters.as_ref().is_some_and(|fs| !fs.is_empty())
}

fn accepts_both(e: &Entity, item: &str) -> bool {
    if let Some(fs) = e.filters.as_ref().filter(|fs| !fs.is_empty()) {
        return fs.iter().any(|f| f == item) && fs.iter().any(|f| f == SPOILAGE);
    }
    false
}

fn spoilage_only(e: &Entity) -> bool {
    if let Some(fs) = e.filters.as_ref().filter(|fs| !fs.is_empty()) {
        return fs.iter().all(|f| f == SPOILAGE);
    }
    e.filter.as_deref() == Some(SPOILAGE)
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
        // Cascade / refresh / drain arms picking from a provider chest keep their existing
        // filter(s) and always prefer spoiled packs first.
        if out.spoil_priority.as_deref() != Some("spoiled-first") {
            out.spoil_priority = Some("spoiled-first".into());
            changed = true;
        }
        if !has_any_filter(&out) && !drop_sink {
            out.filter = Some(item.to_string());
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
                continue;
            }

            let changes: Vec<Entity> = m
                .entities
                .iter()
                .filter_map(|e| desired_reconfigure(e, &item, &provider_set, sink, &data))
                .collect();
            modules.push(json!({
                "module": m.id, "item": item, "origin": [ox, oy],
                "providers": providers.len(),
                "sink": sink.map(|(x, y)| json!([x, y])),
                "plan": plan_id,
                "needs_reconfigure": changes.iter().map(|e| json!([e.x, e.y])).collect::<Vec<_>>(),
            }));
            if changes.is_empty() {
                already_fresh.push(json!({
                    "module": m.id, "item": item, "plan": plan_id, "reason": "no_changes",
                }));
                continue;
            }

            if recorded.as_ref().is_none_or(|r| r.status == "abandoned") {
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
            let Some(rec) = recorded else {
                continue;
            };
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
                    let mut row = json!({
                        "module": m.id,
                        "item": item,
                        "plan": plan_id,
                        "inserters": changes.iter().map(|e| json!([e.x, e.y])).collect::<Vec<_>>(),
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
        let _ = std::fs::remove_dir_all(&dir);
    }
}
