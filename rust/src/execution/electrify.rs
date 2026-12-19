//! Rebuild a burner smelting module as an electric one in its own bus slot.
//!
//! The electric furnaces go in one column, narrower than two columns of 2x2 burner
//! furnaces, so the module keeps its id, x, bus taps and feeds: no lane moves and no
//! other module is touched. Its mines and belts come down unless another line taps them;
//! then the line stays for that user and only the part in the new module's way goes.
//! The plan step is rewritten so supply_ports builds one ore mine for the new inlet.

use super::{district, placement, plan_run, plan_supply};
use crate::core::{BoxI, BuildMode, Error, Json, Result};
use crate::geometry::{
    bus_layout::{BusManager, Diff, ModuleRec},
    templates::{
        base::{is_belt_like, is_inserter, Entity},
        production,
    },
    upgrade_math::{power_capacity_w, POWER_HEADROOM},
};
use crate::logistics::{
    base::{build_corridor_lease, entlikes, read_store_blob},
    mining::{tapped_by, SupplyRec, Supplier},
    LogisticsContext,
};
use crate::rules::gamedata::GameData;
use crate::world::{ledgers::entities_to_asset_records, Plan, WorldStore, WorldTransaction};
use indexmap::IndexMap;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};

const ELECTRIC: &str = "electric-furnace";

type Tile = (i64, i64);

fn burners(m: &ModuleRec, data: &GameData) -> usize {
    m.entities
        .iter()
        .filter(|e| e.name.contains("furnace") && data.machine_of(&e.name).is_some_and(|k| k.energy == "burner"))
        .count()
}

fn counts(entities: &[Entity]) -> BTreeMap<&str, usize> {
    let mut out = BTreeMap::new();
    for e in entities {
        *out.entry(e.name.as_str()).or_default() += 1;
    }
    out
}

/// The new module's belts and inserters that stand exactly where the old module had them.
fn stale_feed_entities(entities: &[Entity], added: &[Entity]) -> Vec<Entity> {
    entities
        .iter()
        .filter(|e| is_belt_like(&e.name) || is_inserter(&e.name))
        .filter(|e| !added.iter().any(|a| a.name == e.name && a.x == e.x && a.y == e.y && a.d == e.d))
        .cloned()
        .collect()
}

fn tile_of(v: &Json) -> Option<Tile> {
    Some((v.get(0)?.as_i64()?, v.get(1)?.as_i64()?))
}

/// A supply record of the old module that another line taps: what stays and what goes.
struct Kept {
    sid: String,
    users: Vec<String>,
    cut: Vec<Entity>,
}

/// Split the module's supply records into ones to tear down and ones a line outside the
/// module still needs: tapped by another module, or by one of this module's records that is
/// itself kept. The kept ones lose only their entities near `clear`.
fn split_supply(recs: &IndexMap<String, SupplyRec>, prefix: &str, clear: &HashSet<Tile>) -> Result<(Vec<String>, Vec<Kept>)> {
    let near = |t: Tile| (-2..=2).any(|dx| (-2..=2).any(|dy| clear.contains(&(t.0 + dx, t.1 + dy))));
    let own: Vec<&String> = recs.keys().filter(|k| k.starts_with(prefix)).collect();
    let mut keep: HashSet<&str> = HashSet::new();
    loop {
        let before = keep.len();
        for sid in &own {
            if tapped_by(recs, sid).iter().any(|u| !u.starts_with(prefix) || keep.contains(u.as_str())) {
                keep.insert(sid.as_str());
            }
        }
        if keep.len() == before {
            break;
        }
    }
    let mut torn = Vec::new();
    let mut kept = Vec::new();
    for sid in own {
        let rec = &recs[sid];
        let users: Vec<String> = tapped_by(recs, sid).into_iter().filter(|u| !u.starts_with(prefix) || keep.contains(u.as_str())).collect();
        if !keep.contains(sid.as_str()) {
            torn.push(sid.clone());
            continue;
        }
        let cut: Vec<Entity> = rec.entities.iter().filter(|e| e.tiles().any(near)).cloned().collect();
        let cut_tiles: HashSet<Tile> = cut.iter().flat_map(Entity::tiles).collect();
        for user in &users {
            for m in recs[user].mines.iter().filter(|m| m["tap"].as_str() == Some(sid.as_str())) {
                if ["at", "gate"].iter().filter_map(|k| tile_of(&m[*k])).any(|t| cut_tiles.contains(&t)) {
                    return Err(Error::Command(format!(
                        "{user} 从 {sid} 分料的位置在新模块的范围里，原地改建会切断它；先给 {user} 换料源"
                    )));
                }
            }
        }
        kept.push(Kept { sid: sid.clone(), users, cut });
    }
    Ok((torn, kept))
}

/// Retire the mining steps that fed the old module so supply_ports drafts one for the new inlet.
fn retire_mining_steps(plan: &mut Plan, step_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    for s in plan.steps.iter_mut().filter(|s| s.kind == "mining" && s.params.get("for").and_then(Json::as_str) == Some(step_id)) {
        if let Some(ports) = s.params.insert("ports".into(), json!([])) {
            s.params.insert("_retired_ports".into(), ports);
        }
        out.push(s.id.clone());
    }
    out
}

pub(crate) fn run_locked(ctx: &LogisticsContext, spec: &Json, wait: bool) -> Result<Json> {
    let surf = ctx.surface();
    let store = district::store(ctx)?;
    let data = ctx.data();
    let tech = ctx.tech();
    let did = ctx.active_district_id();
    let state = ctx
        .bus_state(None)
        .ok_or_else(|| Error::Command(format!("工业区 {did} 没有总线产线")))?;
    if !data.machines.contains_key(ELECTRIC) || !tech.entity_enabled(ELECTRIC, &data) {
        return Err(Error::Command("还没研究电炉（advanced-material-processing-2）".into()));
    }
    let Some(mid) = spec["module_id"].as_str() else {
        let rows: Vec<Json> = state
            .modules
            .iter()
            .filter(|m| burners(m, &data) > 0)
            .map(|m| json!({"module_id": m.id, "product": m.name.strip_prefix("smelting:").unwrap_or(&m.name), "burner_furnaces": burners(m, &data)}))
            .collect();
        return Ok(json!({"district_id": did, "candidates": rows,
            "note": "传 spec.module_id 改建其中一条；apply=false 只预览"}));
    };
    let old = state
        .modules
        .iter()
        .chain(&state.detached)
        .find(|m| m.id == mid)
        .ok_or_else(|| Error::Command(format!("工业区 {did} 没有产线 {mid}")))?
        .clone();
    if burners(&old, &data) == 0 {
        return Err(Error::Command(format!("{mid} 没有燃料炉，不用改建")));
    }
    let (plan_id, step_id) = mid
        .split_once(':')
        .ok_or_else(|| Error::Command(format!("{mid} 不是计划建的产线")))?;
    let record = plan_run::record(ctx, plan_id)?;
    let step = record
        .plan
        .step(step_id)
        .filter(|s| s.kind == "smelting")
        .ok_or_else(|| Error::Command(format!("{mid} 不是冶炼计划步骤建的")))?
        .clone();
    if let Some(link) = record.plan.steps.iter().find(|s| s.kind == "belt_link" && s.params.get("to").and_then(Json::as_str) == Some(step_id)) {
        return Err(Error::Command(format!("{mid} 由传送带连接 {} 供料，暂不支持原地改建", link.id)));
    }
    let prefix = format!("{mid}:");
    let rail = read_store_blob(ctx.store.as_ref(), &surf, &format!("_logistics_rail_direct:{did}"));
    if let Some(k) = rail.keys().find(|k| k.starts_with(&prefix)) {
        return Err(Error::Command(format!("{mid} 由铁路 {k} 供料，暂不支持原地改建")));
    }

    let mut params = step.params.clone();
    params.insert("furnace".into(), json!(ELECTRIC));
    params.insert("one_side".into(), json!(true));
    // Burner furnaces take no modules and no beacon effect, so the old line had none; the new
    // one starts the same, which keeps the power check exact. fill_modules / add_beacons add them.
    params.insert("modules".into(), json!([]));
    params.insert("beacons".into(), json!(false));
    params.insert("beacon_modules".into(), json!([]));
    let mut layout = production::layout("smelting", &json!(params), &data)?;
    placement::translate_refs(&mut layout, &record.plan, &step);
    let furnaces = layout.entities.iter().filter(|e| e.name == ELECTRIC).count();
    let per_w = data.machine_of(ELECTRIC).and_then(|m| m.power_w).unwrap_or(180_000.0);
    let need_w = furnaces as f64 * per_w;
    let budget = ctx.perception.power_budget(Some(&surf));
    let capacity = if budget.is_object() { power_capacity_w(&budget, &data, Some(&surf)) } else { 0.0 };
    let spare_w = capacity * POWER_HEADROOM - budget["use_w"].as_f64().unwrap_or_default();
    let power = json!({"need_mw": (need_w / 1e4).round() / 100.0, "spare_mw": (spare_w / 1e4).round() / 100.0});
    let power_short = spare_w < need_w;

    let mut bus = BusManager::new(state, data.clone());
    let replaced = bus.replace_module(mid, &layout).map_err(|e| Error::Command(e.to_string()))?;
    let module = replaced.module.clone();
    let mut diff = Diff { add: replaced.diff.add.clone(), remove: replaced.diff.remove.clone() };

    let mut clear: HashSet<Tile> = diff.add.iter().flat_map(Entity::tiles).collect();
    for p in module.ports.iter().filter(|p| p.kind == "in" && module.external.contains(&p.name)) {
        clear.insert(p.outside());
    }
    let mut supplier = Supplier::new(ctx.clone())?;
    let (torn, kept) = split_supply(&supplier.recs, &prefix, &clear)?;

    let bottom = module.y + module.height + 2;
    let ext = (bottom > old.y + old.height + 2).then(|| BoxI::new(module.x, old.y + old.height, module.x + module.width, bottom));
    let own: Vec<String> = torn.iter().chain(kept.iter().map(|k| &k.sid)).map(|s| format!("cor:belt:{s}")).collect();
    let (bounds, blockers) = store.with_snapshot(Some(&surf), |snap| {
        let bounds = snap.spatial.districts.get(&did).map(|d| d.bounds);
        let blockers: Vec<BoxI> = ext
            .map(|e| {
                snap.spatial_registry()
                    .query_obstacles(Some(&e), std::slice::from_ref(&did), &own, false, true)
                    .into_iter()
                    .filter(|b| b.overlaps(&e))
                    .collect()
            })
            .unwrap_or_default();
        (bounds, blockers)
    })?;
    if let Some(b) = bounds.filter(|b| bottom > b.y1) {
        return Err(Error::Command(format!("电炉单列模块往南伸到 y={bottom}，超出工业区 {did} 的南边界 y={}", b.y1)));
    }
    if let Some(b) = blockers.first() {
        return Err(Error::Command(format!(
            "电炉单列模块往南伸出的部分压到已登记的设施 [{}, {}]–[{}, {}]",
            b.x0, b.y0, b.x1, b.y1
        )));
    }

    for sid in &torn {
        diff.remove.extend(supplier.recs[sid].entities.iter().cloned());
    }
    for k in &kept {
        diff.remove.extend(k.cut.iter().cloned());
    }
    let mode = spec["build_mode"]
        .as_str()
        .and_then(BuildMode::parse)
        .unwrap_or_else(|| ctx.perception.build_policy().0);
    // Belts and inserters the old module leaves where they are may still hold its fuel, which
    // an electric furnace never takes. Instant builds remove them before placing, so they are
    // rebuilt empty; other modes would keep the old entity, so they only get a warning.
    let stale = stale_feed_entities(&module.entities, &diff.add);
    let mut warnings = replaced.warnings.clone();
    if !stale.is_empty() {
        if mode == BuildMode::Instant {
            diff.remove.extend(stale.iter().cloned());
            diff.add.extend(stale);
        } else {
            let (x0, y0) = stale.iter().fold((i64::MAX, i64::MAX), |(x, y), e| (x.min(e.x), y.min(e.y)));
            let (x1, y1) = stale.iter().fold((i64::MIN, i64::MIN), |(x, y), e| (x.max(e.x), y.max(e.y)));
            warnings.push(format!(
                "旧模块的 {} 个传送带和机械臂原样保留（[{x0}, {y0}]–[{x1}, {y1}]），上面剩的燃料电炉不会取，会堵住进料：建好后把这些格上的燃料清掉",
                stale.len()
            ));
        }
    }
    let label = format!("electrify:{did}:{mid}");
    let conflicts = placement::preflight(ctx, &mut diff, &surf, &label, mode.as_str())?;
    let mut out = json!({
        "district_id": did,
        "module_id": mid,
        "product": module.name.strip_prefix("smelting:").unwrap_or(&module.name),
        "from": {"furnaces": burners(&old, &data), "x": old.x, "y": old.y, "width": old.width, "height": old.height},
        "to": {"furnaces": furnaces, "x": module.x, "y": module.y, "width": module.width, "height": module.height},
        "remove": counts(&diff.remove),
        "add": counts(&diff.add),
        "supply_removed": torn,
        "supply_kept": kept.iter().map(|k| json!({"supply": format!("{}~burner", k.sid), "tapped_by": k.users, "cut": k.cut.len()})).collect::<Vec<_>>(),
        "power": power,
        "warnings": warnings,
        "apply": spec["apply"] != false,
        "mode": mode.as_str(),
    });
    if power_short {
        out["power"]["hint"] = json!(format!(
            "电力余量不够这 {furnaces} 台电炉：先 plan_factory(goal_type='power', spec={{'target_mw': {}}})",
            ((need_w - spare_w.min(0.0)) / 1e6).ceil().max(1.0)
        ));
    }
    if let Some(c) = &conflicts {
        out["conflicts"] = c["conflicts"].clone();
    }
    if spec["apply"] == false {
        return Ok(out);
    }
    if power_short {
        return Err(Error::Command(out["power"]["hint"].as_str().unwrap_or_default().to_string()));
    }
    if conflicts.is_some() {
        return Err(Error::Command(format!("游戏预检有冲突，没有改建：{}", out["conflicts"])));
    }

    for sid in &torn {
        supplier.forget(sid);
    }
    let mut leases = Vec::new();
    for k in &kept {
        let cut: HashSet<Tile> = k.cut.iter().flat_map(Entity::tiles).collect();
        if let Some(rec) = supplier.recs.get_mut(&k.sid) {
            rec.entities.retain(|e| !e.tiles().any(|t| cut.contains(&t)));
            for f in rec.feeds.values_mut() {
                f.tiles.retain(|t| !cut.contains(t));
            }
        }
        let belts: Vec<Entity> = supplier.recs[&k.sid]
            .entities
            .iter()
            .filter(|e| data.belts.contains_key(&e.name) || e.name.contains("underground"))
            .cloned()
            .collect();
        let cid = format!("cor:belt:{}", k.sid);
        let md = crate::world::store::map_from(json!({"district_id": did, "connector_id": cid}));
        if let Some(lease) = store.with_snapshot(Some(&surf), |snap| build_corridor_lease(&cid, "belt_trunk", &belts, Some(snap), md))? {
            leases.push(lease);
        }
        supplier.rename(&k.sid, &format!("{}~burner", k.sid));
    }

    let mut delta = WorldTransaction::new(&label);
    let mut lease = district::lease_in(ctx, &did, &bus, None)?;
    let own_ports = format!("dist:{did}:{mid}:");
    for p in lease.ports.iter_mut().filter(|p| p.port_id.starts_with(&own_ports)) {
        p.connected_by = None;
    }
    district::bus_delta(ctx, &bus, lease, &mut delta)?;
    let tiles: Vec<Tile> = diff.remove.iter().flat_map(Entity::tiles).collect();
    let mut gone = store.with_snapshot(Some(&surf), |snap| snap.asset_ledger().ai_asset_ids_at_tiles(&tiles))?;
    gone.sort();
    gone.dedup();
    delta.remove_assets = gone;
    delta.upsert_assets = entities_to_asset_records(&entlikes(&diff.add), "ai", &did, mid, &label, false);
    delta.release_corridors = torn.iter().map(|s| format!("cor:belt:{s}")).collect();
    delta.lease_corridors = leases;
    supplier.stage_records(&mut delta.district_data_updates)?;

    let mut plan = record.plan.clone();
    if let Some(s) = plan.step_mut(step_id) {
        // Electric furnaces burn nothing: the fuel is no longer an input of this step.
        if let Some(fuel) = params.get("fuel").and_then(Json::as_str).filter(|f| !f.is_empty()) {
            s.inputs.shift_remove(fuel);
            s.external.retain(|e| e["item"].as_str() != Some(fuel) && e.as_str() != Some(fuel));
        }
        s.params = params;
        placement::collect_ports(s, &module.ports, &module.entities, ctx);
        s.entities = module.entities.len() as i64;
        s.power_kw += need_w / 1000.0;
        s.warnings.push(format!("已原地改建为 {furnaces} 台电炉"));
    }
    out["retired_mining_steps"] = json!(retire_mining_steps(&mut plan, step_id));
    WorldStore::stage_plan_update(&mut delta, &record, &plan);

    // The game may still refuse the build, so it goes first; the ledger, supply records and
    // plan then change in one transaction.
    let reply = ctx.bridge().call("build", placement::request(ctx, &diff, &surf, &label, mode.as_str()))?;
    if reply["accepted"] != true {
        return Err(Error::Command(format!(
            "游戏拒绝改建 {mid}：{}",
            reply.get("reason").unwrap_or(&reply["conflicts"])
        )));
    }
    out["job"] = reply["job"].clone();
    store.commit(&delta, Some(&surf)).map_err(|e| {
        Error::Command(format!("游戏已接下改建任务 {}，但记录没写进去：{e}", reply["job"]))
    })?;

    if mode != BuildMode::Instant {
        out["next"] = json!(format!(
            "拆建完成后调用 plan_logistics(kind='supply_ports', spec={{'plan_id': '{plan_id}', 'run': true}}) 给新进料口开矿"
        ));
        return Ok(out);
    }
    if let Some(job) = reply["job"].as_i64() {
        ctx.wait_job(job, 60.0)?;
    }
    let supply = plan_supply::run_locked(ctx, plan_id, Some(mode.as_str()), true, wait, 600.0)?;
    if supply["ok"] == false {
        out["ok"] = json!(false);
    }
    if !supply["in_progress"].is_null() {
        out["in_progress"] = supply["in_progress"].clone();
    }
    out["supply"] = supply;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logistics::mining::Feed;
    use crate::world::PlanStep;

    fn rec(id: &str, entities: Vec<Entity>, feeds: Vec<(&str, Feed)>, mines: Vec<Json>) -> SupplyRec {
        SupplyRec {
            id: id.into(), items: vec!["coal".into()], target: (0, 0), d: 0, entities, job: None, mines,
            feeds: feeds.into_iter().map(|(k, f)| (k.to_string(), f)).collect(), fluid: None,
        }
    }

    fn belt(x: i64, y: i64) -> Entity {
        Entity::new("transport-belt", x, y, 1, 1, 0)
    }

    #[test]
    fn belts_and_inserters_left_in_place_by_the_old_module_are_found() {
        let entities = vec![
            belt(0, 1),
            belt(0, 2),
            Entity::new("inserter", 1, 1, 1, 1, 6),
            Entity::new("electric-furnace", 2, 1, 3, 3, 0),
            Entity::new("small-electric-pole", 1, 0, 1, 1, 0),
        ];
        let added = vec![belt(0, 2), Entity::new("electric-furnace", 2, 1, 3, 3, 0)];
        let stale = stale_feed_entities(&entities, &added);
        assert_eq!(stale, vec![belt(0, 1), Entity::new("inserter", 1, 1, 1, 1, 6)]);
    }

    #[test]
    fn clipping_only_the_side_of_a_live_splitter_stops_electrification() {
        let mut recs = IndexMap::new();
        let feed = Feed {tiles:vec![],cap:2.,load:1.,parent:None,tappable:true};
        let tap = Feed {parent:Some(("a:in".into(),"coal".into())),..feed.clone()};
        recs.insert("a:in".into(),rec("a:in",vec![Entity::new("splitter",10,10,2,1,0)],vec![("coal",feed)],vec![]));
        recs.insert("b:in".into(),rec("b:in",vec![],vec![("coal",tap)],vec![json!({"tap":"a:in","at":[10,10],"gate":[11,10]})]));
        assert!(split_supply(&recs,"a:",&HashSet::from([(13,10)])).is_err());
        assert!(split_supply(&recs,"a:",&HashSet::from([(14,10)])).is_ok());
    }

    #[test]
    fn untapped_supply_comes_down_and_a_tapped_line_keeps_all_but_its_end() {
        let trunk = Feed { tiles: (0..20).map(|y| (5, y)).collect(), cap: 15.0, load: 3.0, parent: None, tappable: true };
        let tap = Feed { tiles: vec![(7, 15)], cap: 0.8, load: 0.5, parent: Some(("p1:s1:in_b".into(), "coal".into())), tappable: true };
        let mut recs: IndexMap<String, SupplyRec> = IndexMap::new();
        recs.insert("p1:s1:in_a".into(), rec("p1:s1:in_a", vec![belt(1, 9), belt(1, 10)], vec![], vec![]));
        recs.insert("p1:s1:in_b".into(), rec("p1:s1:in_b", (0..20).map(|y| belt(5, y)).collect(), vec![("coal", trunk)], vec![]));
        recs.insert("p2:s1:in".into(), rec("p2:s1:in", vec![Entity::new("inserter", 6, 15, 1, 1, 0)], vec![("coal", tap)],
            vec![json!({"item": "coal", "tap": "p1:s1:in_b", "at": [5, 15], "gate": [5, 16]})]));
        recs.insert("p10:s1:in_a".into(), rec("p10:s1:in_a", vec![belt(40, 0)], vec![], vec![]));
        // The new module covers rows 0..=6 around x=5.
        let clear: HashSet<Tile> = (0..=6).map(|y| (5, y)).collect();
        let (torn, kept) = split_supply(&recs, "p1:s1:", &clear).unwrap();
        assert_eq!(torn, vec!["p1:s1:in_a".to_string()]);
        assert_eq!(kept.len(), 1);
        assert_eq!((kept[0].sid.as_str(), kept[0].users.clone()), ("p1:s1:in_b", vec!["p2:s1:in".to_string()]));
        let mut cut: Vec<i64> = kept[0].cut.iter().map(|e| e.y).collect();
        cut.sort_unstable();
        assert_eq!(cut, (0..=8).collect::<Vec<_>>(), "rows within two tiles of the new module go");

        // The module's own records tapping each other come down together; one that a kept
        // record taps stays with it.
        let mut own_taps = recs.clone();
        let tap_a = Feed { tiles: vec![(2, 9)], cap: 0.8, load: 0.5, parent: Some(("p1:s1:in_a".into(), "coal".into())), tappable: true };
        own_taps.insert("p1:s1:in_c".into(), rec("p1:s1:in_c", vec![belt(2, 9)], vec![("coal", tap_a)], vec![]));
        let (torn, kept) = split_supply(&own_taps, "p1:s1:", &clear).unwrap();
        assert_eq!(torn, vec!["p1:s1:in_a".to_string(), "p1:s1:in_c".to_string()]);
        assert_eq!(kept.iter().map(|k| k.sid.as_str()).collect::<Vec<_>>(), vec!["p1:s1:in_b"]);
        let tap_c = Feed { tiles: vec![(30, 9)], cap: 0.8, load: 0.5, parent: Some(("p1:s1:in_c".into(), "coal".into())), tappable: true };
        own_taps.insert("p3:s1:in".into(), rec("p3:s1:in", vec![], vec![("coal", tap_c)], vec![]));
        let (torn, kept) = split_supply(&own_taps, "p1:s1:", &clear).unwrap();
        assert!(torn.is_empty(), "{torn:?}");
        let users: Vec<(&str, Vec<String>)> = kept.iter().map(|k| (k.sid.as_str(), k.users.clone())).collect();
        assert_eq!(users, vec![
            ("p1:s1:in_a", vec!["p1:s1:in_c".to_string()]),
            ("p1:s1:in_b", vec!["p2:s1:in".to_string()]),
            ("p1:s1:in_c", vec!["p3:s1:in".to_string()]),
        ]);

        // A user that picks up inside the part that goes stops the rebuild.
        let clear: HashSet<Tile> = (0..=13).map(|y| (5, y)).collect();
        let err = split_supply(&recs, "p1:s1:", &clear).err().unwrap().to_string();
        assert!(err.contains("p2:s1:in") && err.contains("p1:s1:in_b"), "{err}");
    }

    #[test]
    fn mining_steps_of_the_rebuilt_module_are_retired_and_others_kept() {
        let mut plan = Plan::new("p12", "iron-plate", 4.0);
        let mut mine = |id: &str, target: &str, ports: Json| {
            let mut s = PlanStep::new(id, "mining", "ore");
            s.status = "done".into();
            s.params.insert("for".into(), json!(target));
            s.params.insert("ports".into(), ports);
            plan.steps.push(s);
        };
        mine("s2-mine", "s1-iron-plate", json!(["in_a", "in_b"]));
        mine("s4-mine", "s3-gear", json!(["in_a"]));
        assert_eq!(retire_mining_steps(&mut plan, "s1-iron-plate"), vec!["s2-mine".to_string()]);
        assert_eq!(plan.steps[0].params["ports"], json!([]));
        assert_eq!(plan.steps[0].params["_retired_ports"], json!(["in_a", "in_b"]));
        assert_eq!(plan.steps[1].params["ports"], json!(["in_a"]));
    }
}
