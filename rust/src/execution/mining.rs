use crate::core::{Error, Json, Result, Tile};
use crate::geometry::{bus_layout::BusManager, templates::base::add1};
use crate::logistics::{
    base::dist_i,
    mining::{is_supply_err, Supplier, SupplyOpts, SupplyRec},
    LogisticsContext,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};

fn belt_and_anchors(ctx: &LogisticsContext) -> Result<(String, Vec<Tile>)> {
    let data = ctx.data();
    let Some(bus) = ctx.bus_state(None) else {
        return Ok((ctx.tech().best("belt", &data, None), Vec::new()));
    };
    let belt = bus.belt_now();
    let layout = BusManager::new(bus, data.clone()).full_layout()?;
    Ok((
        belt,
        layout
            .entities
            .iter()
            .filter(|e| data.poles.contains_key(&e.name))
            .map(|e| e.tile())
            .collect(),
    ))
}

fn append_notes(result: &mut Json, supplier: &mut Supplier) {
    for note in supplier.pop_notes() {
        result
            .as_object_mut()
            .unwrap()
            .entry("warnings")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .unwrap()
            .push(json!(note));
    }
}

fn describe_recorded_supply(id: &str, job: Option<i64>, reply: &Json) -> Json {
    let matches_job = job.is_some_and(|job| {
        reply["id"].as_i64() == Some(job) && reply["label"] == format!("supply:{id}")
    });
    let state = if matches_job {
        reply["state"].as_str().unwrap_or("unknown")
    } else {
        "needs_reconciliation"
    };
    if state == "done" {
        if reply["mode"] == "ghost" {
            return json!({"ok":true,"id":id,"job":job,"construction_state":"ghosts_placed","skipped":"已放置虚影"});
        }
        return json!({"ok":true,"id":id,"job":job,"construction_state":"done","skipped":"已建过"});
    }
    json!({"ok":false,"id":id,"job":job,"construction_state":state,
        "missing":reply["missing"],"reason":"已有送料记录，尚未核实完工；未重复下发施工"})
}

const SUPPLY_PREFIX: &str = "_logistics_supply:";

fn existing_at(
    districts: &indexmap::IndexMap<String, Json>, target: Tile,
) -> Result<Option<(String, SupplyRec)>> {
    let mut found = None;
    for (key, blob) in districts {
        let Some(district) = key.strip_prefix(SUPPLY_PREFIX) else { continue };
        for (id, record) in blob.as_object().into_iter().flatten() {
            if record["target"][0].as_i64() != Some(target.0)
                || record["target"][1].as_i64() != Some(target.1) || !record["fluid"].is_null()
            {
                continue;
            }
            let supply: SupplyRec = serde_json::from_value(record.clone()).map_err(|_| {
                Error::Command(format!("目标已有日志 {id}，无法核对；没有另建矿场"))
            })?;
            if supply.id != *id || found.is_some() {
                return Err(Error::Command("目标有冲突的送料记录，未另建矿场".into()));
            }
            found = Some((district.to_owned(), supply));
        }
    }
    Ok(found)
}

fn drill_readings(ctx: &LogisticsContext, rec: &SupplyRec) -> Result<Vec<Json>> {
    let data = ctx.data();
    let wanted: Vec<_> = rec.entities.iter().filter(|e| e.role == "drill" || data.machine_of(&e.name).is_some_and(|m| m.kind == "mining-drill"))
        .map(|e| {
            let (x,y) = e.center();
            json!({"name":e.name,"x":x,"y":y})
        }).collect();
    let surface = ctx.surface();
    let mut readings = vec![];
    for chunk in wanted.chunks(128) {
        let reply = ctx.bridge().call("mine_power_status", json!({"surface":surface,"drills":chunk}))?;
        let rows = reply["rows"].as_array().filter(|r| r.len() == chunk.len())
            .ok_or_else(|| Error::Command("原矿场现场读数不完整，未另建矿场".into()))?;
        if reply["surface"] != surface {
            return Err(Error::Command("原矿场现场地表不匹配，未另建矿场".into()));
        }
        readings.extend(rows.iter().cloned());
    }
    Ok(readings)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OreCheck {
    HasOre,
    NoVerifiedOre,
    SkipDepleted,
}

/// 区分“钻机丢失且无矿（应明确报 no_verified_ore）”与“钻机齐全但旧矿已挖空（跳过原位修带，避免拖垮整个 supply_ports）”。
fn classify_restore_ore(missing_drills: usize, resource_tiles: &BTreeMap<String, i64>) -> OreCheck {
    if missing_drills > 0 {
        if resource_tiles.is_empty() || resource_tiles.values().any(|&remaining| remaining == 0) {
            OreCheck::NoVerifiedOre
        } else {
            OreCheck::HasOre
        }
    } else if resource_tiles.is_empty() || resource_tiles.values().all(|&remaining| remaining == 0) {
        OreCheck::SkipDepleted
    } else {
        OreCheck::HasOre
    }
}

fn recorded_pole_tiles(record: &SupplyRec, data: &crate::rules::gamedata::GameData) -> Vec<Tile> {
    let mut tiles: Vec<Tile> = record
        .entities
        .iter()
        .filter(|e| data.poles.contains_key(&e.name))
        .flat_map(|e| e.tiles())
        .collect();
    tiles.sort_unstable();
    tiles.dedup();
    tiles
}

/// Repair an established instant-build route whose drill, belt or pole is
/// missing. Confirm the resource and ownership before submitting work.
pub(super) fn restore_recorded_supply(
    ctx: &LogisticsContext,
    supplier: &Supplier,
    record: &SupplyRec,
    require_existing: bool,
) -> Result<Option<Json>> {
    use super::repair::{owned_layout_presence, OwnedLayout};
    if record.fluid.is_some() {
        return Ok(None);
    }
    let rows = drill_readings(ctx, record)?;
    if rows.is_empty() {
        return Ok(None);
    }
    let missing = rows.iter().filter(|row| row["status"] == "missing").count();
    let foreign = rows.iter().any(|row| row["status"] == "foreign");
    let note = |state: &str| json!({"id":record.id,"state":state,"missing_drills":missing});
    if foreign {
        return Ok(Some(note("foreign_drill")));
    }
    match owned_layout_presence(ctx, &ctx.to_specs(&record.entities))? {
        OwnedLayout::Complete if missing == 0 => {
            if power_state(&rows) != "needs_power" {
                return Ok(None);
            }
            let mut resource_tiles = BTreeMap::<String, i64>::new();
            for (item, drills) in Supplier::legs(record) {
                let count = supplier.ore_left(&drills, &item)?;
                *resource_tiles.entry(item).or_default() += count;
            }
            if matches!(classify_restore_ore(0, &resource_tiles), OreCheck::SkipDepleted) {
                return Ok(None);
            }
            let data = ctx.data();
            let pole_tiles = recorded_pole_tiles(record, &data);
            if pole_tiles.is_empty() {
                return Ok(None);
            }
            let linked = super::power::link_anchors(ctx, "instant", 256.0, &pole_tiles)?;
            let after = drill_readings(ctx, record)?;
            let power = power_state(&after);
            let mut result = note(if power == "ready" { "repaired" } else { "needs_power" });
            result["power_state"] = json!(power);
            result["power_link"] = linked;
            return Ok(Some(result));
        }
        OwnedLayout::Unowned => return Ok(Some(note("ownership_unverified"))),
        _ => {}
    }
    let mut resource_tiles = BTreeMap::<String, i64>::new();
    for (item, drills) in Supplier::legs(record) {
        let count = supplier.ore_left(&drills, &item)?;
        *resource_tiles.entry(item).or_default() += count;
    }
    match classify_restore_ore(missing, &resource_tiles) {
        OreCheck::NoVerifiedOre => return Ok(Some(note("no_verified_ore"))),
        OreCheck::SkipDepleted => return Ok(None),
        OreCheck::HasOre => {}
    }
    let district = ctx.active_district_id();
    let known = super::district::store(ctx)?.with_snapshot(Some(&ctx.surface()), |world| {
        let owned: HashSet<_> = world.assets.assets.values().filter(|asset| {
            asset.owner == "ai" && asset.district_id == district && asset.module_id == record.id
        }).map(|asset| (asset.name.as_str(), asset.x, asset.y, asset.w, asset.h)).collect();
        record.entities.iter().all(|e| owned.contains(&(e.name.as_str(), e.x, e.y, e.w, e.h)))
    })?;
    let mut crossing = None;
    let repaired_record;
    let record = if known {
        record
    } else {
        let Some(mut result) = super::mining_crossing::restore(ctx, record)? else {
            return Ok(Some(note("ownership_unverified")));
        };
        if result["state"] != "crossing_repaired" {
            result["id"] = json!(record.id);
            result["missing_drills"] = json!(missing);
            return Ok(Some(result));
        }
        crossing = Some(result);
        let latest = Supplier::new(ctx.clone())?;
        repaired_record = latest.recs.get(&record.id).cloned()
            .ok_or_else(|| Error::Command("交叉修复后找不到原送料记录".into()))?;
        &repaired_record
    };
    let inspection = super::repair::RecordedLayout::new(ctx, "instant")?;
    if !record.entities.iter().all(|entity| inspection.allows(entity)) {
        return Ok(Some(note("protected_tiles")));
    }
    let label = format!("rebuild-supply:{}", record.id);
    let mut entities = record.entities.clone();
    entities.sort_by_key(|e| (e.role == "drill", e.meter.is_some() || e.quota.is_some() || e.circuit.is_some()));
    let before = inspection.inspect(&label, &entities, false)?;
    if let Some(active) = before.iter().find(|row| row["job"].is_number()) {
        let mut result = note("in_progress");
        result["in_progress"] = active.clone();
        return Ok(Some(result));
    }
    if before.iter().any(|row| ["conflict", "self_block", "player_block"]
        .iter().any(|key| row["preflight"][*key] != 0))
    {
        let mut result = note("placement_blocked");
        result["batches"] = json!(before);
        return Ok(Some(result));
    }
    if require_existing && before.len() == entities.chunks(256).len()
        && !before.iter().any(|row| row["preflight"]["exists"].as_u64().unwrap_or(0) > 0)
    {
        return Ok(Some(note("unverified_history")));
    }
    let batches = inspection.inspect(&label, &entities, true)?;
    let active = batches.iter().find(|row| matches!(row["state"].as_str(), Some("queued" | "running" | "blocked")));
    let mut result = if active.is_some() {
        note("in_progress")
    } else {
        let readings = drill_readings(ctx, record)?;
        let power = power_state(&readings);
        let confirmed = matches!(owned_layout_presence(ctx, &ctx.to_specs(&entities))?, OwnedLayout::Complete)
            && matches!(power, "ready" | "needs_power" | "needs_fuel");
        let mut result = note(if confirmed { "repaired" } else { "needs_reconciliation" });
        result["power_state"] = json!(power);
        result
    };
    if let Some(active) = active { result["in_progress"] = active.clone(); }
    if let Some(crossing) = crossing { result["crossing"] = crossing; }
    result["batches"] = json!(batches);
    Ok(Some(result))
}

fn power_state(rows: &[Json]) -> &'static str {
    if rows.is_empty() {
        "not_applicable"
    } else if rows.iter().any(|r| matches!(r["status"].as_str(), Some("missing" | "foreign"))) {
        "needs_reconciliation"
    } else if rows.iter().any(|r| r["status"] == "needs_power") {
        "needs_power"
    } else if rows.iter().any(|r| r["status"] == "needs_fuel") {
        "needs_fuel"
    } else if rows.iter().all(|r| matches!(r["status"].as_str(), Some("powered" | "burner"))) {
        "ready"
    } else {
        "unknown"
    }
}

fn report_existing(ctx: &LogisticsContext, rec: &SupplyRec, district: &str) -> Result<Json> {
    let job = match rec.job {
        Some(id) => ctx.job_status(id)?,
        None => Json::Null,
    };
    let mut result = describe_recorded_supply(&rec.id, rec.job, &job);
    let readings = drill_readings(ctx, rec)?;
    result["district"] = json!(district);
    result["target"] = json!(rec.target);
    result["drills"] = json!(readings);
    result["power_state"] = json!(power_state(&readings));
    if result["power_state"] == "needs_reconciliation" && result["construction_state"] == "done" {
        result["ok"] = json!(false);
        result["construction_state"] = json!("needs_reconciliation");
        result.as_object_mut().unwrap().remove("skipped");
    }
    if result["power_state"] == "needs_power" {
        result["next"] = json!("继续接通原矿场的电网，不要重新选址。");
    }
    Ok(result)
}

pub(crate) fn build(
    ctx: &LogisticsContext,
    items: &[String],
    target: Tile,
    direction: i64,
    rate: f64,
    mode: &str,
) -> Result<Json> {
    let (existing, nearest) = ctx
        .store
        .as_ref()
        .unwrap()
        .with_snapshot(Some(&ctx.surface()), |snapshot| -> Result<_> {
            let ex = existing_at(&snapshot.district_data, target)?;
            let near = snapshot
                .spatial
                .districts
                .iter()
                .filter(|(id, _)| {
                    snapshot
                        .district_data
                        .get(*id)
                        .is_some_and(|blob| blob["bus_state"].is_object())
                })
                .min_by_key(|(_, district)| {
                    let b = &district.bounds;
                    let dx = (b.x0 - target.0).max(0).max(target.0 - (b.x1 - 1)) as i128;
                    let dy = (b.y0 - target.1).max(0).max(target.1 - (b.y1 - 1)) as i128;
                    dx * dx + dy * dy
                })
                .map(|(id, _)| id.clone());
            Ok((ex, near))
        })??;
    if let Some((district, rec)) = existing {
        let goods = |values: &[String]| values.iter().cloned().collect::<BTreeSet<_>>();
        if goods(items) != goods(&rec.items) || rec.d != direction {
            return Err(Error::Command(format!("目标已有送料 {}，方向或物品不一致；未另建矿场", rec.id)));
        }
        return report_existing(ctx, &rec, &district);
    }
    let active = ctx.active_district_id();
    let owner = ctx.with_district(nearest.as_deref().unwrap_or(&active));
    let (belt, mut anchors) = belt_and_anchors(&owner)?;
    let live = super::power::ready_poles_near(&owner, target, 96.0)?;
    if !live.is_empty() {
        // New mining after a power job should use real nearby energized poles,
        // even when those poles were not part of a bus module's layout.
        anchors = live;
    }
    let mut supplier = Supplier::new(owner.clone())?;
    let fed: HashSet<_> = supplier.recs.values().map(|r| r.target).collect();
    let mut keep_free = HashSet::new();
    if let Some(bus) = owner.bus_state(None) {
        for module in bus.modules.iter().chain(&bus.detached) {
            for port in &module.ports {
                let pos = port.outside();
                if port.kind == "in"
                    && (port.external || module.external.contains(&port.name))
                    && pos != target
                    && !fed.contains(&pos)
                    && dist_i(pos, target) <= 40.0
                {
                    keep_free.extend([
                        pos,
                        add1(pos, (port.d + 4) % 16),
                        add1(pos, (port.d + 12) % 16),
                    ]);
                }
            }
        }
    }
    let data = owner.data();
    let tech = owner.tech();
    let options = SupplyOpts {
        inserter: tech.best("inserter", &data, None),
        keep_free,
        ..Default::default()
    };
    let id = format!("manual:{},{}:{}", target.0, target.1, items.join("+"));
    if let Some(recorded) = supplier.recs.get(&id) {
        let job = if let Some(job) = recorded.job {
            owner.job_status(job)?
        } else {
            Json::Null
        };
        return Ok(describe_recorded_supply(&id, recorded.job, &job));
    }
    let mut result = supplier
        .supply(
            &id,
            items,
            target,
            direction,
            rate,
            None,
            &anchors,
            mode,
            &belt,
            &tech.best("pole", &data, None),
            options,
        )
        .map_err(|e| {
            if is_supply_err(&e) {
                Error::Command(e.to_string())
            } else {
                e
            }
        })?;
    // An accepted character-mode build can still be blocked on inventory.
    // Preserve the legacy acceptance result while making its phase explicit.
    if result["ok"] == true {
        let state = if result["job"].as_i64().is_none() {
            result["ok"] = json!(false);
            "needs_reconciliation"
        } else if result["missing"]
            .as_object()
            .is_some_and(|items| !items.is_empty())
        {
            "blocked"
        } else {
            "submitted"
        };
        result["construction_state"] = json!(state);
    }
    append_notes(&mut result, &mut supplier);
    if let Some(id) = nearest.filter(|id| *id != active) {
        result["district"] = json!(id);
    }
    Ok(result)
}

fn mine_inventory(ctx: &LogisticsContext) -> Result<Vec<Json>> {
    ctx.store
        .as_ref()
        .ok_or_else(|| Error::Command("需要世界账本".into()))?
        .with_snapshot(Some(&ctx.surface()), |snapshot| {
            let mut sites = vec![];
            for (key, blob) in &snapshot.district_data {
                let Some(district) = key.strip_prefix(SUPPLY_PREFIX) else { continue };
                for (id, v) in blob.as_object().into_iter().flatten() {
                    let Ok(record) = serde_json::from_value::<SupplyRec>(v.clone()) else { continue };
                    if record.fluid.is_some() || record.mines.is_empty() {
                        continue;
                    }
                    let drill_targets: Vec<_> = record.entities.iter().filter(|e| e.role == "drill").collect();
                    sites.push(json!({"id":id,"district":district,"target":record.target,"items":record.items,
                                      "job":record.job,"first_drill":drill_targets.first().map(|e| e.center())}));
                }
            }
            sites
        })
}

fn inspect_supply_lines(
    ctx: &LogisticsContext,
    supplier: &Supplier,
    repair: bool,
    mode: &str,
) -> Result<Vec<Json>> {
    let inspection = super::repair::RecordedLayout::new(ctx, mode)?;
    let mut reports = Vec::new();
    for rec in supplier.recs.values().filter(|r| r.fluid.is_none()) {
        if rec.job.is_some_and(|id| inspection.active(id)) {
            continue;
        }
        let mut drills = drill_readings(ctx, rec)?;
        let label = format!("rebuild-supply:{}", rec.id);
        let batches = inspection.inspect(&label, &rec.entities, repair)?;
        if repair && mode != "ghost" && batches.iter().any(|batch| {
            matches!(batch["state"].as_str(), Some("done" | "done_with_conflicts"))
        }) {
            drills = drill_readings(ctx, rec)?;
        }
        let power = power_state(&drills);
        if !batches.is_empty() || !matches!(power, "ready" | "not_applicable") {
            reports.push(json!({"id":rec.id,"power_state":power,"drills":drills,"batches":batches}));
        }
    }
    Ok(reports)
}

pub(crate) fn check(ctx: &LogisticsContext, repair: bool, mode: Option<&str>) -> Result<Json> {
    let mut supplier = Supplier::new(ctx.clone())?;
    let depleted = supplier.depleted()?;
    let low = supplier.running_low()?;
    let mode = mode.unwrap_or_else(|| ctx.perception.build_policy().0.as_str());
    let mut damage = inspect_supply_lines(ctx, &supplier, repair, mode)?;
    let mut result = json!({"depleted":depleted, "low":low, "sites":mine_inventory(ctx)?, "damage":damage});
    if repair && mode != "ghost" {
        let data = ctx.data();
        let mut unpowered_poles: Vec<Tile> = Vec::new();
        for row in &damage {
            if row["power_state"] == "needs_power" {
                if let Some(rec) = row["id"].as_str().and_then(|id| supplier.recs.get(id)) {
                    unpowered_poles.extend(recorded_pole_tiles(rec, &data));
                }
            }
        }
        unpowered_poles.sort_unstable();
        unpowered_poles.dedup();
        if !unpowered_poles.is_empty() {
            let linked = super::power::link_anchors(ctx, mode, 256.0, &unpowered_poles)?;
            result["power_repair"] = linked;
            if result["power_repair"]["ok"] == true {
                damage = inspect_supply_lines(ctx, &supplier, false, mode)?;
                result["damage"] = json!(damage);
            }
        }
    }
    if repair && !(depleted.is_empty() && low.is_empty()) {
        let (belt, base_anchors) = belt_and_anchors(ctx)?;
        let pole = ctx.tech().best("pole", &ctx.data(), None);
        let mut repaired = Vec::new();
        let mut seen = HashSet::<(String, String)>::new();
        for row in depleted.iter().chain(&low) {
            let id = row["id"].as_str().unwrap();
            let item = row["item"].as_str().unwrap();
            if !seen.insert((id.to_owned(), item.to_owned())) {
                continue;
            }
            let mut anchors = base_anchors.clone();
            if let Some(target) = supplier.recs.get(id).map(|rec| rec.target) {
                if let Ok(live) = super::power::ready_poles_near(ctx, target, 96.0) {
                    anchors.extend(live);
                }
            }
            let mut supply = match supplier.extend(
                id,
                item,
                &anchors,
                mode,
                &belt,
                &pole,
                "electric-mining-drill",
                None,
                3,
                6,
                false,
            ) {
                Ok(result) => result,
                Err(e) if is_supply_err(&e) => {
                    json!({"ok":false,"id":id,"item":item,"reason":e.to_string()})
                }
                Err(e) => return Err(e),
            };
            append_notes(&mut supply, &mut supplier);
            repaired.push(supply);
        }
        result["repaired"] = json!(repaired);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::{classify_restore_ore, describe_recorded_supply, existing_at, power_state, OreCheck};
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn restore_ore_classification_preserves_missing_drill_safety_and_skips_exhausted_intact_mines() {
        let empty = BTreeMap::new();
        assert_eq!(classify_restore_ore(2, &empty), OreCheck::NoVerifiedOre);
        assert_eq!(classify_restore_ore(0, &empty), OreCheck::SkipDepleted);

        let all_depleted = BTreeMap::from([("copper-ore".into(), 0)]);
        assert_eq!(classify_restore_ore(1, &all_depleted), OreCheck::NoVerifiedOre);
        assert_eq!(classify_restore_ore(0, &all_depleted), OreCheck::SkipDepleted);

        // 混料线：钻机齐全、仅煤矿耗尽但铁矿仍有储量 → 仍允许修复缺失的铁矿送料带
        let partial = BTreeMap::from([("iron-ore".into(), 500), ("coal".into(), 0)]);
        assert_eq!(classify_restore_ore(0, &partial), OreCheck::HasOre);
        assert_eq!(classify_restore_ore(1, &partial), OreCheck::NoVerifiedOre);

        let full = BTreeMap::from([("iron-ore".into(), 500), ("coal".into(), 200)]);
        assert_eq!(classify_restore_ore(3, &full), OreCheck::HasOre);
    }

    #[test]
    fn site_lookup_does_not_depend_on_the_current_district() {
        let rec = json!({"id":"original", "items":["iron-ore"],"target":[3,45],"d":4,
                         "job":41,"mines":[]});
        let mut from = indexmap::IndexMap::from([
            ("_logistics_supply:other".into(), json!({"original":rec})),
            ("bus-main".into(),json!({"bus_state":{"x0":0}})),
        ]);
        let (owner, site) = existing_at(&from, (3,45)).unwrap().unwrap();
        assert_eq!(owner, "other");
        assert_eq!(site.job, Some(41));
        assert!(existing_at(&from,(4,45)).unwrap().is_none());
        from.insert("_logistics_supply:second".into(), json!({"original":rec}));
        assert!(existing_at(&from,(3,45)).is_err());
    }

    #[test]
    fn construction_and_live_electrical_state_are_distinct() {
        assert_eq!(power_state(&[json!({"status":"needs_power"})]), "needs_power");
        assert_eq!(power_state(&[json!({"status":"powered"}),json!({"status":"missing"})]),
                   "needs_reconciliation");
        assert_eq!(power_state(&[json!({"status":"powered"})]), "ready");
    }

    #[test]
    fn manual_retry_reports_game_truth_without_reissuing_construction() {
        let id = "manual:3,45:iron-ore";
        let mut reply = json!({"id":41,"label":format!("supply:{id}"),"mode":"character",
            "state":"blocked","missing":{"transport-belt":29}});
        let blocked = describe_recorded_supply(id, Some(41), &reply);
        assert_eq!(blocked["ok"], false);
        assert_eq!(blocked["construction_state"], "blocked");
        assert_eq!(blocked["missing"]["transport-belt"], 29);
        assert!(blocked["skipped"].is_null());

        reply["state"] = json!("done");
        assert_eq!(
            describe_recorded_supply(id, Some(41), &reply)["skipped"],
            "已建过"
        );
        assert_eq!(
            describe_recorded_supply(id, Some(42), &reply)["construction_state"],
            "needs_reconciliation"
        );
        reply["mode"] = json!("ghost");
        assert_eq!(
            describe_recorded_supply(id, Some(41), &reply)["construction_state"],
            "ghosts_placed"
        );
    }

    #[test]
    fn recorded_pole_tiles_extracts_unique_pole_footprints() {
        use crate::geometry::templates::base::Entity;
        let data = crate::rules::gamedata::bundled_space_age();
        let rec: super::SupplyRec = serde_json::from_value(json!({
            "id": "p14:s30-stone-brick:in_a",
            "items": ["stone"],
            "target": [-340, -60],
            "d": 0,
            "mines": [],
            "entities": [
                Entity::new("electric-mining-drill", -341, -43, 3, 3, 0),
                Entity::new("small-electric-pole", -341, -18, 1, 1, 0),
                Entity::new("small-electric-pole", -341, -18, 1, 1, 0),
                Entity::new("big-electric-pole", -344, -22, 2, 2, 0),
            ]
        }))
        .unwrap();
        let tiles = super::recorded_pole_tiles(&rec, &data);
        assert_eq!(tiles, vec![(-344, -22), (-344, -21), (-343, -22), (-343, -21), (-341, -18)]);
    }
}
