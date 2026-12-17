//! Demolish one production module so its bus slot can be rebuilt.
//!
//! The module comes off the district's bus state (record, taps, feeds, routes), and the
//! entity difference between the old and new bus layout is sent to the game as one build
//! job: `remove_ai` boxes for what goes away (the Mod only ever removes AI-built entities)
//! plus any bus belts that a removed tap or feed had replaced, and the manifold pipes that
//! led only to the module. The ledger is updated once the game accepts the job.

use super::{chemical_manifold, district, placement};
use crate::core::{Error, Json, Result};
use crate::geometry::{
    bus_layout::{BusManager, Diff},
    templates::base::Entity,
};
use crate::logistics::{base::entlikes, LogisticsContext};
use crate::world::{ledgers::entities_to_asset_records, PlanStep, WorldTransaction};
use serde_json::json;
use std::collections::BTreeMap;

fn counts(entities: &[Entity]) -> BTreeMap<&str, usize> {
    let mut out = BTreeMap::new();
    for e in entities {
        *out.entry(e.name.as_str()).or_default() += 1;
    }
    out
}

/// The modules on a district's bus, for picking one to demolish.
pub(crate) fn list(ctx: &LogisticsContext, district_id: Option<&str>) -> Result<Json> {
    let did = district_id.map(str::to_string).unwrap_or_else(|| ctx.active_district_id());
    let state = ctx
        .bus_state(Some(did.as_str()))
        .ok_or_else(|| Error::Command(format!("工业区 {did} 没有总线产线")))?;
    let modules: Vec<Json> = state
        .modules
        .iter()
        .map(|m| {
            let outputs: Vec<&str> = m.ports.iter().filter(|p| p.kind == "out").flat_map(|p| p.items.iter().map(String::as_str)).collect();
            json!({"module_id":m.id,"name":m.name,"kind":m.kind,"x":m.x,"y":m.y,"width":m.width,"height":m.height,"outputs":outputs})
        })
        .collect();
    Ok(json!({"district_id":did,"modules":modules}))
}

/// Stage a `demolish_module` plan step as a standard placement proposal so plan
/// execution journals, submits, and settles the build/removal job before committing
/// the updated bus state.
pub(crate) fn placement(
    ctx: &LogisticsContext,
    step: &PlanStep,
    label: &str,
    mode: &str,
) -> Result<placement::Proposal> {
    let store = district::store(ctx)?;
    let surface = ctx.surface();
    let did = step
        .params
        .get("district_id")
        .and_then(Json::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| ctx.active_district_id());
    let mid = step
        .params
        .get("module_id")
        .and_then(Json::as_str)
        .ok_or_else(|| Error::Command(format!("步骤 {} 缺少 module_id", step.id)))?;
    let state = ctx
        .bus_state(Some(did.as_str()))
        .ok_or_else(|| Error::Command(format!("工业区 {did} 没有总线产线")))?;
    if !state.modules.iter().any(|m| m.id == mid) {
        let empty = Diff::default();
        return Ok(placement::Proposal {
            step: step.clone(),
            delta: WorldTransaction::new(label),
            request: placement::request(ctx, &empty, &surface, label, mode),
        });
    }
    let mut bus = BusManager::new(state, ctx.data());
    let mut diff = bus
        .remove_module(mid)
        .map_err(|e| Error::Command(e.to_string()))?
        .diff;
    diff.remove.extend(store.with_snapshot(Some(&surface), |snap| chemical_manifold::dead_ends(snap, &ctx.data(), mid))?);
    let mut delta = WorldTransaction::new(label);
    district::bus_delta(ctx, &bus, district::lease_in(ctx, &did, &bus, None)?, &mut delta)?;
    let tiles: Vec<_> = diff.remove.iter().flat_map(Entity::tiles).collect();
    let mut gone =
        store.with_snapshot(Some(&surface), |snap| snap.asset_ledger().ai_asset_ids_at_tiles(&tiles))?;
    gone.sort();
    gone.dedup();
    delta.remove_assets = gone;
    delta.upsert_assets =
        entities_to_asset_records(&entlikes(&diff.add), "ai", &did, label, label, false);
    let request = placement::request(ctx, &diff, &surface, label, mode);
    Ok(placement::Proposal {
        step: step.clone(),
        delta,
        request,
    })
}

pub(crate) fn module(
    ctx: &LogisticsContext,
    district_id: Option<&str>,
    module_id: &str,
    mode: Option<&str>,
    dry_run: bool,
) -> Result<Json> {
    let store = district::store(ctx)?;
    let surface = ctx.surface();
    let _lock = store.lock_game_mutation(Some(&surface))?;
    let did = district_id.map(str::to_string).unwrap_or_else(|| ctx.active_district_id());
    let state = ctx
        .bus_state(Some(did.as_str()))
        .ok_or_else(|| Error::Command(format!("工业区 {did} 没有总线产线")))?;
    let mut bus = BusManager::new(state, ctx.data());
    let removed = bus.remove_module(module_id).map_err(|e| Error::Command(e.to_string()))?;
    let mut diff = removed.diff;
    diff.remove.extend(store.with_snapshot(Some(&surface), |snap| chemical_manifold::dead_ends(snap, &ctx.data(), module_id))?);
    let lanes = |lanes: &[crate::geometry::bus_layout::Lane]| -> Vec<Json> {
        lanes.iter().map(|l| json!({"lane":l.index,"item":l.item})).collect()
    };
    let mut out = json!({
        "district_id": did,
        "module_id": module_id,
        "module": removed.module.name,
        "slot": {"x": removed.module.x, "y": removed.module.y,
                 "width": removed.module.width, "height": removed.module.height},
        "remove": counts(&diff.remove),
        "add": counts(&diff.add),
        "dropped_lanes": lanes(&removed.dropped_lanes),
        "dry_run": dry_run,
    });
    if dry_run {
        return Ok(out);
    }
    let mode = mode.map(str::to_string).unwrap_or_else(|| ctx.perception.build_policy().0.as_str().to_string());
    let label = format!("demolish:{did}:{module_id}");
    let mut delta = WorldTransaction::new(&label);
    district::bus_delta(ctx, &bus, district::lease_in(ctx, &did, &bus, None)?, &mut delta)?;
    let tiles: Vec<_> = diff.remove.iter().flat_map(Entity::tiles).collect();
    let mut gone = store.with_snapshot(Some(&surface), |snap| snap.asset_ledger().ai_asset_ids_at_tiles(&tiles))?;
    gone.sort();
    gone.dedup();
    delta.remove_assets = gone;
    delta.upsert_assets = entities_to_asset_records(&entlikes(&diff.add), "ai", &did, &label, &label, false);
    if !diff.remove.is_empty() || !diff.add.is_empty() {
        let request = placement::request(ctx, &diff, &surface, &label, &mode);
        let reply = ctx.bridge().call("build", request)?;
        if reply["accepted"] != true {
            return Err(Error::Command(format!(
                "游戏拒绝拆除 {module_id}：{}",
                reply.get("reason").unwrap_or(&reply["conflicts"])
            )));
        }
        out["job"] = reply["job"].clone();
    }
    store.commit(&delta, Some(&surface))?;
    out["mode"] = json!(mode);
    out["note"] = json!(match mode.as_str() {
        "instant" => "已拆除，空位可直接重建",
        "ghost" => "已标记拆除，等机器人拆完再在原位重建",
        _ => "已派角色拆除，job 完成后再在原位重建",
    });
    Ok(out)
}
