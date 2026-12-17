//! Normal-planner headroom repair for a rocket silo whose live ingredient feed is short.
//!
//! The planner only sizes existing silo ingredient lanes at plan time; an old lane can sit at
//! supply == demand with zero spare while its physical feed is the launch bottleneck.  This
//! repair reads the live `platform_status` silo rows (`missing_ingredients`), plans a small
//! additional production line for the missing item through the normal production planner, and
//! then connects that line's output port to the silo input belt with a normal `belt_link` step.
//! Work is persisted per (silo, item) and advanced a few normal-builder steps per departure
//! poll so a ship is never held for a long build.

use crate::core::{BuildMode, Error, Json, JsonExt, Map, Result};
use crate::execution::{district, plan_run, planning};
use crate::geometry::bus_layout::BusState;
use crate::logistics::LogisticsContext;
use crate::world::{Plan, PlanStep, WorldSnapshot, WorldStore, WorldTransaction};
use serde_json::json;

const STATE_KEY: &str = "_silo_fuel_headroom";
const RETRY_COOLDOWN_S: u64 = 900;
const MAX_BUILD_STEPS_PER_POLL: usize = 8;
const BUILD_TIMEOUT_S: f64 = 12.0;

#[derive(Clone, Debug)]
struct SiloTarget {
    district: String,
    module_id: String,
    silo_center: (f64, f64),
    port: (i64, i64, i64),
    dest: (i64, i64, i64),
    base_rate: f64,
    belt: String,
}

#[derive(Clone, Debug)]
struct MissingInput {
    item: String,
    target: SiloTarget,
}

fn unix_now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_bus(blob: &Json) -> Option<BusState> {
    let raw = blob.get("bus_state")?;
    serde_json::from_value::<BusState>(raw.clone()).ok()
}

fn tile_occupied(snap: &WorldSnapshot, tile: (i64, i64)) -> bool {
    snap.assets.assets.values().any(|a| {
        tile.0 >= a.x && tile.0 < a.x + a.w && tile.1 >= a.y && tile.1 < a.y + a.h
    })
}

/// Pick a free tile beside the silo ingredient input belt and the direction that side-loads
/// into that belt.  Vertical belts take cargo from the east/west, horizontal belts from
/// north/south.
fn link_destination(snap: &WorldSnapshot, port: (i64, i64, i64)) -> Option<(i64, i64, i64)> {
    let (x, y, d) = port;
    let candidates: [(i64, i64, i64); 4] = match d {
        8 | 0 => [(x + 1, y, 12), (x - 1, y, 4), (x, y + 1, 0), (x, y - 1, 8)],
        4 | 12 => [(x, y - 1, 8), (x, y + 1, 0), (x + 1, y, 12), (x - 1, y, 4)],
        _ => [(x + 1, y, 12), (x - 1, y, 4), (x, y + 1, 0), (x, y - 1, 8)],
    };
    candidates
        .into_iter()
        .find(|&(cx, cy, _)| !tile_occupied(snap, (cx, cy)))
}

fn silo_target(snap: &WorldSnapshot, row: &Json, item: &str) -> Option<SiloTarget> {
    let x = row["x"].as_f64()?;
    let y = row["y"].as_f64()?;
    for (did, blob) in &snap.district_data {
        let Some(bus) = parse_bus(blob) else { continue };
        for m in bus.modules.iter().chain(bus.detached.iter()) {
            if m.kind != "silo" {
                continue;
            }
            let Some(silo) = m.entities.iter().find(|e| e.name == "rocket-silo") else {
                continue;
            };
            let (cx, cy) = silo.center();
            if (cx - x).abs() > 8.0 || (cy - y).abs() > 8.0 {
                continue;
            }
            let Some(port) = m
                .ports
                .iter()
                .find(|p| p.kind == "in" && p.items.iter().any(|it| it == item))
            else {
                continue;
            };
            let port_tile = (port.x, port.y, port.d);
            let dest = link_destination(snap, port_tile)?;
            let mut base_rate = port.rate.max(0.0);
            for rec in snap.plans.values() {
                for st in &rec.plan.steps {
                    if st.kind != "silo" {
                        continue;
                    }
                    let belongs = st.module_id.as_deref() == Some(m.id.as_str())
                        || st.id == m.id
                        || m.id.ends_with(&format!(":{}", st.id));
                    if belongs {
                        if let Some(rate) = st.inputs.get(item) {
                            base_rate = rate.max(base_rate);
                        }
                    }
                }
            }
            if base_rate <= 1e-6 {
                base_rate = 0.15;
            }
            return Some(SiloTarget {
                district: did.clone(),
                module_id: m.id.clone(),
                silo_center: (cx, cy),
                port: port_tile,
                dest,
                base_rate,
                belt: bus.belt_now(),
            });
        }
    }
    None
}

fn lane_has_spare(snap: &WorldSnapshot, district: &str, item: &str) -> bool {
    for (did, blob) in &snap.district_data {
        if did != district {
            continue;
        }
        let Some(bus) = parse_bus(blob) else { continue };
        if bus
            .lanes
            .iter()
            .any(|l| l.item == item && l.supply - l.demand > 0.01)
        {
            return true;
        }
    }
    false
}

fn silo_port_items(snap: &WorldSnapshot, module_id: &str) -> Vec<String> {
    for blob in snap.district_data.values() {
        let Some(bus) = parse_bus(blob) else { continue };
        for m in bus.modules.iter().chain(bus.detached.iter()) {
            if m.id != module_id {
                continue;
            }
            let mut out = Vec::new();
            for p in m.ports.iter().filter(|p| p.kind == "in") {
                for item in &p.items {
                    if !out.contains(item) {
                        out.push(item.clone());
                    }
                }
            }
            return out;
        }
    }
    Vec::new()
}

fn collect_missing(status: &Json, snap: &WorldSnapshot) -> Vec<MissingInput> {
    let mut out = Vec::new();
    let mut triggered: Vec<(String, (f64, f64), String)> = Vec::new();
    for row in status.list_of("silos") {
        let Some(missing) = row.get("missing_ingredients").and_then(Json::as_object) else {
            continue;
        };
        let mut items: Vec<&String> = missing
            .iter()
            .filter(|(_, v)| v.as_f64().is_some_and(|n| n > 0.0) || v.as_i64().is_some_and(|n| n > 0))
            .map(|(k, _)| k)
            .collect();
        items.sort();
        for item in items {
            if let Some(target) = silo_target(snap, row, item) {
                triggered.push((target.module_id.clone(), target.silo_center, target.district.clone()));
                if !out.iter().any(|m: &MissingInput| m.item == *item && m.target.module_id == target.module_id) {
                    out.push(MissingInput { item: item.clone(), target });
                }
            }
        }
    }
    // PU/LDS lanes in the formal orbit plan are also exactly supply == demand (zero planned
    // spare).  Once a silo is visibly starving, top up every zero-spare ingredient port of
    // that silo, not only the one that happened to be empty when sampled, so removing the
    // current stop does not simply move it to the next input.
    for (module_id, center, district) in &triggered {
        for item in silo_port_items(snap, module_id) {
            if out
                .iter()
                .any(|m| m.item == item && m.target.module_id == *module_id)
                || lane_has_spare(snap, district, &item)
            {
                continue;
            }
            let row = json!({"x": center.0, "y": center.1});
            if let Some(target) = silo_target(snap, &row, &item) {
                out.push(MissingInput { item, target });
            }
        }
    }
    out
}

fn extra_rate(base: f64) -> f64 {
    let extra = (base / 3.0).max(0.05);
    (extra * 1000.0).round() / 1000.0
}

fn state_key(target: &SiloTarget, item: &str) -> String {
    format!(
        "{:.0},{:.0}|{item}",
        target.silo_center.0, target.silo_center.1
    )
}

fn load_state(store: &WorldStore, home: &str) -> Map {
    store
        .with_snapshot(Some(home), |snap| {
            snap.district_data
                .get(STATE_KEY)
                .and_then(|v| v.get("entries"))
                .and_then(Json::as_object)
                .cloned()
        })
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn save_state(store: &WorldStore, home: &str, entries: &Map) -> Result<()> {
    let old = store.with_snapshot(Some(home), |snap| snap.district_data.get(STATE_KEY).cloned())?;
    let fresh = json!({"entries": Json::Object(entries.clone())});
    if old.as_ref() == Some(&fresh) {
        return Ok(());
    }
    let mut tx = WorldTransaction::new("silo_fuel_headroom");
    tx.expected_district_data.insert(STATE_KEY.into(), old);
    tx.district_data_updates.insert(STATE_KEY.into(), fresh);
    store.commit(&tx, Some(home))?;
    Ok(())
}

/// Find the output port of the newly built production module.  Module ids are
/// `<plan_id>:<step_id>`, and ports carry the exact placed tile and direction.
fn find_output_port(
    snap: &WorldSnapshot,
    plan_id: &str,
    item: &str,
) -> Option<(i64, i64, i64, String)> {
    for (did, blob) in &snap.district_data {
        let Some(bus) = parse_bus(blob) else { continue };
        for m in bus.modules.iter().chain(bus.detached.iter()) {
            if !m.id.starts_with(&format!("{plan_id}:")) && !m.id.contains(plan_id) {
                continue;
            }
            if let Some(p) = m
                .ports
                .iter()
                .find(|p| p.kind == "out" && p.items.iter().any(|it| it == item))
            {
                return Some((p.x, p.y, p.d, did.clone()));
            }
        }
    }
    None
}

fn build_link_plan(
    store: &WorldStore,
    home: &str,
    target: &SiloTarget,
    item: &str,
    plan_id: &str,
    from: (i64, i64, i64),
    from_district: &str,
) -> Result<String> {
    let link_id = format!(
        "silo-fuel-link-{plan_id}-{}-{}",
        target.dest.0, target.dest.1
    );
    let mut plan = Plan::new(&link_id, &format!("silo-fuel-link:{item}"), 0.0);
    plan.district_id = if from_district.is_empty() {
        target.district.clone()
    } else {
        from_district.to_string()
    };
    let mut step = PlanStep::new("link", "belt_link", &format!("接入 {item} 余量到发射井"));
    step.params = district::map(json!({
        "_from_at": [from.0, from.1],
        "_from_dir": from.2,
        "_to_at": [target.dest.0, target.dest.1],
        "_to_dir": target.dest.2,
        "belt": target.belt,
    }));
    plan.steps.push(step);
    store.save_plan(&plan, Some(home), "pending")?;
    Ok(link_id)
}

fn mark_failed(entry: &mut Map, reason: String) {
    entry.insert("status".into(), json!("failed"));
    entry.insert("reason".into(), json!(reason));
    entry.insert("updated".into(), json!(unix_now_s()));
    entry.insert("retry_after".into(), json!(unix_now_s() + RETRY_COOLDOWN_S));
}

fn advance_entry(
    ctx: &LogisticsContext,
    store: &WorldStore,
    home: &str,
    key: &str,
    target: &SiloTarget,
    item: &str,
    entry: &mut Map,
    report: &mut Json,
) -> Result<()> {
    for _phase in 0..2 {
        let status = entry.get("status").and_then(Json::as_str).unwrap_or("").to_string();
        match status.as_str() {
            "production" => {
                let plan_id = entry.get("plan").and_then(Json::as_str).unwrap_or("").to_string();
                let rec = store.with_snapshot(Some(home), |s| s.plans.get(&plan_id).cloned())?;
                let Some(rec) = rec else {
                    mark_failed(entry, "production_plan_missing".into());
                    return Ok(());
                };
                if rec.status == "done" {
                    entry.insert("status".into(), json!("need_link"));
                    entry.insert("updated".into(), json!(unix_now_s()));
                    continue;
                }
                let bus_ctx = ctx.with_surface_and_district(home, &target.district);
                let res = plan_run::run_locked(
                    &bus_ctx,
                    rec.clone(),
                    plan_run::Options {
                        mode: Some(BuildMode::Instant),
                        max_steps: MAX_BUILD_STEPS_PER_POLL,
                        wait: true,
                        timeout: BUILD_TIMEOUT_S,
                    },
                );
                match res {
                    Ok(progress) => {
                        let ok_flag = progress.get("ok") != Some(&Json::Bool(false));
                        if ok_flag && progress.list_of("left").is_empty() {
                            entry.insert("status".into(), json!("need_link"));
                            entry.insert("updated".into(), json!(unix_now_s()));
                            continue;
                        }
                        if !ok_flag {
                            let reason = progress
                                .get("in_progress")
                                .and_then(|v| v.get("reason"))
                                .and_then(Json::as_str)
                                .unwrap_or("production_build_failed");
                            if progress
                                .get("in_progress")
                                .and_then(|v| v.get("state"))
                                .and_then(Json::as_str)
                                .is_some_and(|s| matches!(s, "blocked" | "failed" | "needs_reconciliation"))
                            {
                                mark_failed(entry, reason.to_string());
                                return Ok(());
                            }
                        }
                        entry.insert("updated".into(), json!(unix_now_s()));
                        entry.insert("progress".into(), json!(progress.list_of("left").len()));
                        return Ok(());
                    }
                    Err(err) => {
                        entry.insert("updated".into(), json!(unix_now_s()));
                        entry.insert("last_error".into(), json!(err.to_string()));
                        return Ok(());
                    }
                }
            }
            "need_link" => {
                let plan_id = entry.get("plan").and_then(Json::as_str).unwrap_or("").to_string();
                let snap = store.snapshot(Some(home))?;
                let Some(from) = find_output_port(&snap, &plan_id, item) else {
                    entry.insert("updated".into(), json!(unix_now_s()));
                    entry.insert("waiting".into(), json!("output_port"));
                    return Ok(());
                };
                let outside = crate::geometry::templates::base::add1((from.0, from.1), from.2);
                let link_id = build_link_plan(
                    store, home, target, item, &plan_id,
                    (outside.0, outside.1, from.2), &from.3,
                )?;
                entry.insert("link_plan".into(), json!(link_id));
                entry.insert("from".into(), json!([outside.0, outside.1, from.2]));
                entry.insert("status".into(), json!("link"));
                entry.insert("updated".into(), json!(unix_now_s()));
                continue;
            }
            "link" => {
                let link_id = entry.get("link_plan").and_then(Json::as_str).unwrap_or("").to_string();
                let rec = store.with_snapshot(Some(home), |s| s.plans.get(&link_id).cloned())?;
                let Some(rec) = rec else {
                    mark_failed(entry, "link_plan_missing".into());
                    return Ok(());
                };
                if rec.status == "done" {
                    entry.insert("status".into(), json!("built"));
                    entry.insert("updated".into(), json!(unix_now_s()));
                    report["built"].as_array_mut().unwrap().push(json!({
                        "silo": [target.silo_center.0, target.silo_center.1],
                        "item": item,
                        "plan": entry.get("plan"),
                        "link_plan": link_id,
                    }));
                    return Ok(());
                }
                let link_ctx = ctx.with_surface_and_district(home, &rec.plan.district_id);
                let res = plan_run::run_locked(
                    &link_ctx,
                    rec,
                    plan_run::Options {
                        mode: Some(BuildMode::Instant),
                        max_steps: 1,
                        wait: true,
                        timeout: BUILD_TIMEOUT_S,
                    },
                );
                match res {
                    Ok(progress) if progress.get("ok") != Some(&Json::Bool(false)) && progress.list_of("left").is_empty() => {
                        entry.insert("status".into(), json!("built"));
                        entry.insert("updated".into(), json!(unix_now_s()));
                        report["built"].as_array_mut().unwrap().push(json!({
                            "silo": [target.silo_center.0, target.silo_center.1],
                            "item": item,
                            "plan": entry.get("plan"),
                            "link_plan": link_id,
                        }));
                        return Ok(());
                    }
                    Ok(progress) => {
                        entry.insert("updated".into(), json!(unix_now_s()));
                        if progress.get("ok") == Some(&Json::Bool(false)) {
                            let reason = progress
                                .get("in_progress")
                                .and_then(|v| v.get("reason"))
                                .and_then(Json::as_str)
                                .unwrap_or("link_build_failed");
                            mark_failed(entry, reason.to_string());
                        }
                        return Ok(());
                    }
                    Err(err) => {
                        entry.insert("updated".into(), json!(unix_now_s()));
                        entry.insert("last_error".into(), json!(err.to_string()));
                        return Ok(());
                    }
                }
            }
            _ => return Ok(()),
        }
    }
    Ok(())
}

/// Inspect live silo status and repair missing ingredient headroom.  `status` is the normal
/// `platform_status` response with a `silos` array containing live `missing_ingredients`.
pub(crate) fn repair_from_status(
    ctx: &LogisticsContext,
    home: &str,
    status: &Json,
) -> Result<Json> {
    let store = district::store(ctx)?;
    let mode = ctx.perception.build_policy().0;
    let mut report = json!({
        "ok": true,
        "surface": home,
        "checked": 0,
        "planned": [],
        "built": [],
        "pending": [],
        "skipped": [],
    });
    if mode != BuildMode::Instant {
        report["skipped"] = json!([{"reason": "mode_not_instant"}]);
        return Ok(report);
    }
    let snap = store.snapshot(Some(home))?;
    let missing = collect_missing(status, &snap);
    report["checked"] = json!(status.list_of("silos").len());
    if missing.is_empty() {
        return Ok(report);
    }
    let mut entries = load_state(store, home);
    let now = unix_now_s();
    let mut changed = false;
    for miss in &missing {
        let key = state_key(&miss.target, &miss.item);
        if let Some(entry) = entries.get(&key).and_then(Json::as_object) {
            let st = entry.get("status").and_then(Json::as_str).unwrap_or("");
            if st == "built" {
                report["pending"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"silo": [miss.target.silo_center.0, miss.target.silo_center.1],
                                 "item": miss.item, "status": "built"}));
                continue;
            }
            if st == "failed"
                && entry
                    .get("retry_after")
                    .and_then(Json::as_u64)
                    .is_some_and(|until| now < until)
            {
                report["skipped"].as_array_mut().unwrap().push(json!({
                    "silo": [miss.target.silo_center.0, miss.target.silo_center.1],
                    "item": miss.item,
                    "reason": entry.get("reason").cloned().unwrap_or(json!("failed")),
                    "cooldown": true,
                }));
                continue;
            }
        }
        let needs_plan = !entries
            .get(&key)
            .and_then(Json::as_object)
            .and_then(|e| e.get("status"))
            .and_then(Json::as_str)
            .is_some_and(|s| matches!(s, "production" | "need_link" | "link"));
        if needs_plan {
            let extra = extra_rate(miss.target.base_rate);
            let bus_ctx = ctx.with_surface_and_district(home, &miss.target.district);
            let _ = bus_ctx.perception.refresh_tech_if_stale(5.0);
            let spec = json!({
                "product": miss.item,
                "rate": extra,
                "district": miss.target.district,
                "mine": true,
                "reuse": true,
                "measure": false,
                "allow_duplicate": true,
            });
            let brief = match planning::plan_locked(&bus_ctx, "production", &spec, None) {
                Ok(b) => b,
                Err(err) => {
                    let mut e = Map::new();
                    mark_failed(&mut e, format!("production_plan_failed: {err}"));
                    entries.insert(key.clone(), Json::Object(e));
                    changed = true;
                    continue;
                }
            };
            let plan_id = brief["id"].as_str().unwrap_or("").to_string();
            if plan_id.is_empty() {
                let mut e = Map::new();
                mark_failed(&mut e, "production_plan_without_id".into());
                entries.insert(key.clone(), Json::Object(e));
                changed = true;
                continue;
            }
            let mut e = Map::new();
            e.insert("status".into(), json!("production"));
            e.insert("plan".into(), json!(plan_id));
            e.insert("item".into(), json!(miss.item));
            e.insert("silo".into(), json!([miss.target.silo_center.0, miss.target.silo_center.1]));
            e.insert("district".into(), json!(miss.target.district));
            e.insert("module".into(), json!(miss.target.module_id));
            e.insert("port".into(), json!([miss.target.port.0, miss.target.port.1, miss.target.port.2]));
            e.insert("extra".into(), json!(extra));
            e.insert("dest".into(), json!([miss.target.dest.0, miss.target.dest.1, miss.target.dest.2]));
            e.insert("created".into(), json!(now));
            e.insert("updated".into(), json!(now));
            entries.insert(key.clone(), Json::Object(e));
            changed = true;
            report["planned"].as_array_mut().unwrap().push(json!({
                "silo": [miss.target.silo_center.0, miss.target.silo_center.1],
                "item": miss.item,
                "plan": plan_id,
                "extra": extra,
            }));
        }
        if let Some(entry) = entries.get_mut(&key).and_then(Json::as_object_mut) {
            advance_entry(ctx, store, home, &key, &miss.target, &miss.item, entry, &mut report)?;
            changed = true;
            let st = entry.get("status").and_then(Json::as_str).unwrap_or("").to_string();
            if st != "built" {
                report["pending"].as_array_mut().unwrap().push(json!({
                    "silo": [miss.target.silo_center.0, miss.target.silo_center.1],
                    "item": miss.item,
                    "status": st,
                    "plan": entry.get("plan"),
                    "link_plan": entry.get("link_plan"),
                    "reason": entry.get("reason"),
                }));
            }
        }
    }
    if changed {
        save_state(store, home, &entries)?;
    }
    Ok(report)
}

/// Called from `setup_route` / `set_schedule` prepare_departure after the hub-store hook.
pub(crate) fn ensure_prepare_departure_silo_fuel(
    ctx: &LogisticsContext,
    name: &str,
    result: &mut Json,
) {
    if result.get("stage").and_then(Json::as_str) != Some("prepare_departure") {
        return;
    }
    let report = match run_prepare_departure(ctx, name) {
        Ok(report) => report,
        Err(err) => json!({"ok": false, "error": err.to_string()}),
    };
    if let Some(dep) = result.get_mut("departure").and_then(Json::as_object_mut) {
        dep.insert("silo_fuel_headroom".into(), report);
    }
}

fn run_prepare_departure(ctx: &LogisticsContext, name: &str) -> Result<Json> {
    let store = district::store(ctx)?;
    let initial_surface = ctx.surface();
    let centers: Vec<Vec<f64>> = collect_home_silo_centers(store, &initial_surface);
    let mut status = match ctx.bridge().call(
        "platform_status",
        json!({"name": name, "surface": initial_surface, "silos": centers}),
    ) {
        Ok(v) => v,
        Err(_) => return Ok(json!({"ok": true, "skipped": [{"reason": "status_unavailable"}]})),
    };
    let home = status
        .get("stores_planet")
        .and_then(Json::as_str)
        .map(|s| s.trim().to_lowercase())
        .filter(|s| matches!(s.as_str(), "nauvis" | "vulcanus" | "gleba" | "fulgora" | "aquilo"))
        .unwrap_or_else(|| initial_surface.clone());
    if home != initial_surface {
        let centers = collect_home_silo_centers(store, &home);
        if let Ok(refreshed) = ctx.bridge().call(
            "platform_status",
            json!({"name": name, "surface": home, "silos": centers}),
        ) {
            status = refreshed;
        }
    }
    repair_from_status(ctx, &home, &status)
}

fn collect_home_silo_centers(store: &WorldStore, surface: &str) -> Vec<Vec<f64>> {
    store
        .with_snapshot(Some(surface), |snap| {
            let mut out = Vec::new();
            for blob in snap.district_data.values() {
                let Some(bus) = parse_bus(blob) else { continue };
                for m in bus.modules.iter().chain(bus.detached.iter()) {
                    if m.kind == "silo" {
                        for e in &m.entities {
                            if e.name == "rocket-silo" {
                                let (x, y) = e.center();
                                out.push(vec![x, y]);
                            }
                        }
                    }
                }
            }
            out
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Bridge, Settings};
    use crate::geometry::bus_layout::ModuleRec;
    use crate::geometry::templates::base::{Entity, Port};
    use crate::perception::PerceptionEngine;
    use crate::rules::TechState;
    use std::sync::{Arc, Mutex, RwLock};

    struct MockBridge {
        calls: Mutex<Vec<String>>,
    }

    impl Bridge for MockBridge {
        fn call(&self, cmd: &str, args: Json) -> crate::core::Result<Json> {
            self.calls.lock().unwrap().push(cmd.to_string());
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 1})),
                "get_config" => Ok(json!({
                    "human_margin": 2, "build_mode": "instant",
                    "build_mode_from_game": true, "free_materials": false,
                    "auto_craft": false, "instant_research": false,
                })),
                "scan_area" => {
                    let a = args["area"].as_array().cloned().unwrap_or_default();
                    let x0 = a.first().and_then(|v| v.get(0)).and_then(Json::as_i64).unwrap_or(0);
                    let y0 = a.first().and_then(|v| v.get(1)).and_then(Json::as_i64).unwrap_or(0);
                    let x1 = a.get(1).and_then(|v| v.get(0)).and_then(Json::as_i64).unwrap_or(x0);
                    let y1 = a.get(1).and_then(|v| v.get(1)).and_then(Json::as_i64).unwrap_or(y0);
                    let w = (x1 - x0).max(0) as usize;
                    let h = (y1 - y0).max(0) as usize;
                    Ok(json!({"x0": x0, "y0": y0, "w": w, "h": h, "rows": vec![".".repeat(w); h]}))
                }
                "resource_grid" | "resource_entities" | "pole_networks" => {
                    Ok(json!({"rows": [], "entities": [], "networks": []}))
                }
                "platform_status" => Ok(json!({"stores_planet": "nauvis", "silos": []})),
                "export_prototypes" => Ok(json!({})),
                "set_config" | "generate_chunks" => Ok(json!({"ok": true})),
                other => Err(Error::Command(format!("unexpected silo fuel mock: {other}"))),
            }
        }
    }

    fn fixture() -> (LogisticsContext, std::path::PathBuf, Arc<MockBridge>) {
        let mut bus = BusState::new(0, 20);
        bus.end_x = 80;
        let silo = ModuleRec {
            id: "p1:s1-silo".into(),
            name: "rocket-silo".into(),
            kind: "silo".into(),
            x: 40, y: 0, width: 13, height: 11,
            entities: vec![Entity::new("rocket-silo", 42, 2, 9, 9, 0)],
            ports: vec![
                Port::new(
                    "in", "rocket-fuel", vec!["rocket-fuel".into()], 52, 0, 8, 0.15,
                ),
                Port::new(
                    "in", "low-density-structure", vec!["low-density-structure".into()], 52, 4, 8, 0.15,
                ),
            ],
            external: vec![], warnings: vec![], info: Map::new(),
        };
        bus.modules = vec![silo];
        let snapshot = json!({
            "schema_version": 2,
            "surface": "nauvis",
            "planet": "nauvis",
            "active_district": "bus-test",
            "district_data": {"bus-test": {"bus_state": serde_json::to_value(&bus).unwrap()}},
            "assets": {"assets": {}, "player_tiles": []},
            "plans": {},
        });
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-silo-fuel-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(dir.join("worlds")).unwrap();
        std::fs::write(dir.join("worlds/nauvis.world.json"), serde_json::to_string(&snapshot).unwrap()).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let mut plan = Plan::new("p1", "rocket-part", 0.15);
        plan.district_id = "bus-test".into();
        let mut step = PlanStep::new("s1-silo", "silo", "silo");
        step.module_id = Some("p1:s1-silo".into());
        step.inputs.insert("rocket-fuel".into(), 0.15);
        plan.steps.push(step);
        store.save_plan(&plan, Some("nauvis"), "done").unwrap();
        let bridge = Arc::new(MockBridge { calls: Mutex::new(Vec::new()) });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            state_file: dir.join("base_state.json"),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(), bridge.clone() as Arc<dyn Bridge>,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings, perception, Some(store), Some("bus-test".into()), None,
        );
        (ctx, dir, bridge)
    }

    #[test]
    fn missing_rocket_fuel_finds_silo_port_free_side_tile_and_base_rate() {
        let (ctx, dir, _) = fixture();
        let snapshot = district::store(&ctx).unwrap().snapshot(Some("nauvis")).unwrap();
        let status = json!({"silos": [
            {"x": 46.5, "y": 6.5, "missing_ingredients": {"rocket-fuel": 3}},
            {"x": 46.5, "y": 6.5, "machine_status": "working"},
            {"x": 999.0, "y": 999.0, "missing_ingredients": {"processing-unit": 1}},
        ]});
        let missing = collect_missing(&status, &snapshot);
        assert_eq!(missing.len(), 2, "{missing:?}");
        let rf = missing.iter().find(|m| m.item == "rocket-fuel").unwrap();
        assert_eq!(rf.target.module_id, "p1:s1-silo");
        assert!((rf.target.base_rate - 0.15).abs() < 1e-6);
        assert_eq!(rf.target.port, (52, 0, 8));
        assert_eq!(rf.target.dest, (53, 0, 12), "east free tile side-loads west into south belt");
        assert!((extra_rate(rf.target.base_rate) - 0.05).abs() < 1e-6);
        let lds = missing.iter().find(|m| m.item == "low-density-structure").unwrap();
        assert_eq!(lds.target.module_id, "p1:s1-silo");
        assert!((extra_rate(lds.target.base_rate) - 0.05).abs() < 1e-6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_departure_hook_reports_without_touching_other_stages() {
        let (ctx, dir, _) = fixture();
        let mut other = json!({"stage": "nothing_to_fetch", "departure": {"reason": "x"}});
        ensure_prepare_departure_silo_fuel(&ctx, "freighter", &mut other);
        assert!(other["departure"].get("silo_fuel_headroom").is_none());
        let mut result = json!({"stage": "prepare_departure", "departure": {"reason": "awaiting_hub_stores"}});
        ensure_prepare_departure_silo_fuel(&ctx, "freighter", &mut result);
        let report = &result["departure"]["silo_fuel_headroom"];
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["checked"], 0, "{report}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_with_only_non_rocket_or_zero_missing_builds_nothing() {
        let (ctx, dir, _) = fixture();
        let status = json!({"silos": [
            {"x": 46.5, "y": 6.5, "missing_ingredients": {"processing-unit": 3}},
            {"x": 46.5, "y": 6.5, "missing_ingredients": {"rocket-fuel": 0}},
        ]});
        let report = repair_from_status(&ctx, "nauvis", &status).unwrap();
        assert_eq!(report["planned"].as_array().unwrap().len(), 0);
        assert_eq!(district::store(&ctx).unwrap().snapshot(Some("nauvis")).unwrap().plans.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn formal_silo_fuel_repair_probe() {
        let dir = std::path::PathBuf::from(std::env::var("SILO_FUEL_FORMAL_DIR").expect("SILO_FUEL_FORMAL_DIR"));
        let store = WorldStore::new(&dir, "nauvis");
        let bridge = Arc::new(MockBridge { calls: Mutex::new(Vec::new()) });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            state_file: dir.join("base_state.json"),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(), bridge.clone() as Arc<dyn Bridge>,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings, perception, Some(store), Some("bus-nauvis-orbit".into()), None,
        );
        let status = json!({"silos": [
            {"x": 3246.5, "y": -231.5, "machine_status": "item_ingredient_shortage",
             "missing_ingredients": {"rocket-fuel": 3}},
        ]});
        let report = repair_from_status(&ctx, "nauvis", &status).unwrap();
        println!("SILO_FUEL_FORMAL {}", serde_json::to_string_pretty(&report).unwrap_or_default());
        let snap = district::store(&ctx).unwrap().snapshot(Some("nauvis")).unwrap();
        for (id, rec) in &snap.plans {
            if rec.product == "rocket-fuel" || rec.product.starts_with("silo-fuel-link") {
                println!("SILO_FUEL_PLAN {id} {} rate={} steps={}", rec.product, rec.rate, rec.plan.steps.len());
            }
        }
    }

    #[test]
    fn link_plan_uses_output_port_and_side_load_tile() {
        let (ctx, dir, _) = fixture();
        let store = district::store(&ctx).unwrap();
        let snap = store.snapshot(Some("nauvis")).unwrap();
        let target = silo_target(
            &snap,
            &json!({"x": 46.5, "y": 6.5}),
            "rocket-fuel",
        ).expect("silo target");
        let id = build_link_plan(
            store, "nauvis", &target, "rocket-fuel", "p21",
            (53, 0, 0), "bus-test",
        ).unwrap();
        assert_eq!(id, "silo-fuel-link-p21-53-0");
        let rec = store.snapshot(Some("nauvis")).unwrap().plans.get(&id).cloned().unwrap();
        assert_eq!(rec.product, "silo-fuel-link:rocket-fuel");
        assert_eq!(rec.plan.steps.len(), 1);
        let p = &rec.plan.steps[0].params;
        assert_eq!(p.get("_from_at"), Some(&json!([53, 0])));
        assert_eq!(p.get("_from_dir"), Some(&json!(0)));
        assert_eq!(p.get("_to_at"), Some(&json!([53, 0])));
        assert_eq!(p.get("_to_dir"), Some(&json!(12)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_rocket_fuel_plans_normal_headroom_once_and_keeps_state() {
        let (ctx, dir, _bridge) = fixture();
        let status = json!({"silos": [
            {"x": 46.5, "y": 6.5, "missing_ingredients": {"rocket-fuel": 1}},
        ]});
        let report = repair_from_status(&ctx, "nauvis", &status).unwrap();
        assert_eq!(report["ok"], true, "{report}");
        let planned = report["planned"].as_array().unwrap();
        assert_eq!(planned.len(), 2, "zero-spare LDS is topped up with RF in the same repair: {report}");
        let rf = planned.iter().find(|p| p["item"] == "rocket-fuel").unwrap();
        assert!((rf["extra"].as_f64().unwrap() - 0.05).abs() < 1e-6);
        let plan_id = rf["plan"].as_str().unwrap().to_string();
        let snap = district::store(&ctx).unwrap().snapshot(Some("nauvis")).unwrap();
        let rec = snap.plans.get(&plan_id).expect("normal production plan saved");
        assert_eq!(rec.product, "rocket-fuel");
        assert!((rec.rate - 0.05).abs() < 1e-6);
        let entries = load_state(district::store(&ctx).unwrap(), "nauvis");
        let entry = entries
            .values()
            .find(|v| v["item"] == "rocket-fuel")
            .expect("state entry");
        assert_eq!(entry["status"], "production");
        assert_eq!(entry["dest"], json!([53, 0, 12]));
        assert_eq!(entry["extra"], json!(0.05));
        // A second poll with the same state does not create another production plan.
        let before = snap.plans.len();
        let again = repair_from_status(&ctx, "nauvis", &status).unwrap();
        let snap2 = district::store(&ctx).unwrap().snapshot(Some("nauvis")).unwrap();
        assert!(snap2.plans.len() >= before, "existing plans are resumed, not duplicated");
        assert_eq!(again["planned"].as_array().unwrap().len(), 0, "{again}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
