use crate::core::{Error, Json, Result, Tile};
use crate::geometry::{bus_layout::BusManager, templates::base::add1};
use crate::logistics::{
    base::dist_i,
    mining::{is_supply_err, Supplier, SupplyOpts, SupplyRec},
    rail_direct::RailSupplier,
    LogisticsContext,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::{Duration, Instant};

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
    if !supplier.recs.values().any(|r| r.fluid.is_none()) {
        return Ok(Vec::new());
    }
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

fn supply_districts(ctx: &LogisticsContext) -> Result<Vec<String>> {
    let mut districts: Vec<String> = ctx
        .store
        .as_ref()
        .ok_or_else(|| Error::Command("需要世界账本".into()))?
        .with_snapshot(Some(&ctx.surface()), |snapshot| {
            snapshot
                .district_data
                .keys()
                .filter_map(|key| key.strip_prefix(SUPPLY_PREFIX).map(str::to_owned))
                .collect()
        })?;
    let active = ctx.active_district_id();
    if !districts.contains(&active) {
        districts.push(active);
    }
    districts.sort();
    Ok(districts)
}

fn tag_district(rows: Vec<Json>, district: &str) -> Vec<Json> {
    rows.into_iter()
        .map(|mut row| {
            if let Some(obj) = row.as_object_mut() {
                obj.insert("district".into(), json!(district));
            }
            row
        })
        .collect()
}

fn extend_line_row(
    supplier: &mut Supplier,
    row: &Json,
    active: &str,
    mode: &str,
    dry_run: bool,
) -> Result<Json> {
    let id = row["id"].as_str().unwrap().to_owned();
    let item = row["item"].as_str().unwrap().to_owned();
    let did = row["district"].as_str().unwrap_or(active).to_owned();
    supplier.use_district_sources(Some(&id));
    let scoped = supplier.c.clone();
    let (belt, mut anchors) = belt_and_anchors(&scoped)?;
    let pole = scoped.tech().best("pole", &scoped.data(), None);
    if let Some(target) = supplier.recs.get(&id).map(|rec| rec.target) {
        if let Ok(live) = super::power::ready_poles_near(&scoped, target, 96.0) {
            anchors.extend(live);
        }
    }
    // Drills run dry one by one: add what is missing and keep the ones still working.
    let top_up = row["top_up_rate"].as_f64();
    let add = top_up.is_some();
    let old_cap = row["live_rate"].as_f64().filter(|_| add).and_then(|live| {
        supplier.set_feed_cap(&id, &item, live)
    });
    let res = if dry_run {
        supplier.probe_extend(
            &id, &item, &anchors, mode, &belt, &pole, "electric-mining-drill", top_up, 3, 6, add,
        )
    } else {
        // Probe first so a failed/exhausted search is memoized for this field/need and
        // reused by later checks, and so a successful plan is replayed by the real build.
        let probe = supplier.probe_extend(
            &id, &item, &anchors, mode, &belt, &pole, "electric-mining-drill", top_up, 3, 6, add,
        );
        match probe {
            Ok(probe) if probe["ok"] == true => supplier.extend(
                &id, &item, &anchors, mode, &belt, &pole, "electric-mining-drill", top_up, 3, 6, add,
            ),
            other => other,
        }
    };
    if let Some(cap) = old_cap {
        if dry_run || !res.as_ref().is_ok_and(|r| r["ok"] == true) {
            supplier.set_feed_cap(&id, &item, cap);
        }
    }
    let mut supply = match res {
        Ok(result) => result,
        Err(e) if is_supply_err(&e) => {
            json!({"ok":false,"id":id,"item":item,"reason":e.to_string()})
        }
        Err(e) => return Err(e),
    };
    if !dry_run {
        append_notes(&mut supply, supplier);
    }
    if let Some(obj) = supply.as_object_mut() {
        obj.insert("district".into(), json!(did));
    }
    Ok(supply)
}

/// Railway for a line that ran dry while belts reach no field that lasts. None when the line
/// should be extended as usual.
fn railway_instead(ctx: &LogisticsContext, supplier: &mut Supplier, row: &Json, active: &str, mode: &str) -> Result<Option<Json>> {
    let id = row["id"].as_str().unwrap_or_default();
    let item = row["item"].as_str().unwrap_or_default();
    let did = row["district"].as_str().unwrap_or(active);
    let scoped = ctx.with_district(did);
    let mut rail = RailSupplier::new(scoped.clone(), None)?;
    if let Some(mut out) = rail.resume_replacement(id, item, mode)? {
        *supplier = Supplier::new(scoped)?;
        out["district"] = json!(did);
        return Ok(Some(out));
    }
    let probe = extend_line_row(supplier, row, active, mode, true)?;
    if probe["ok"] == true && probe["short_lived"] != true {
        return Ok(None);
    }
    let (belt, mut anchors) = belt_and_anchors(&scoped)?;
    if let Some(rec) = rail.sup.recs.get(id) {
        if let Ok(live) = super::power::ready_poles_near(&scoped, rec.target, 96.0) {
            anchors.extend(live);
        }
    }
    let drill = if scoped.tech().entity_enabled("big-mining-drill", &scoped.data()) { "big-mining-drill" } else { "electric-mining-drill" };
    let mut out = rail.replace_exhausted(id, item, &anchors, mode, &belt, drill)?;
    if out["untouched"] == true {
        return Ok(Some(out));
    }
    // The railway wrote the ledger through its own supplier.
    *supplier = Supplier::new(scoped)?;
    out["district"] = json!(did);
    Ok(Some(out))
}

fn mark_short_skipped(result: &mut Json, id: &str, item: &str, did: &str, reason: &str, probe: Option<&Json>) {
    for key in ["short_lived", "low"] {
        if let Some(rows) = result.get_mut(key).and_then(Json::as_array_mut) {
            for row in rows.iter_mut() {
                if row["id"] == id && row["item"] == item && row["district"] == did {
                    if let Some(obj) = row.as_object_mut() {
                        obj.insert("repair_skipped_reason".into(), json!(reason));
                        obj.insert("probe_result".into(), probe.cloned().unwrap_or_else(|| json!(null)));
                    }
                }
            }
        }
    }
}

fn row_power_skip_reason(row: &Json, did: &str, failed: &HashSet<String>) -> Option<&'static str> {
    if row["isolated_drills"].as_i64().unwrap_or(0) > 0 && failed.contains(did) {
        Some("network_isolated_repair_failed")
    } else {
        None
    }
}

fn clear_supplier_caches(suppliers: &[(String, Supplier)]) {
    for (_, supplier) in suppliers {
        supplier.clear_caches();
    }
}

fn elapsed_ms(start: Instant) -> f64 {
    (start.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0
}

pub(crate) fn check(ctx: &LogisticsContext, repair: bool, mode: Option<&str>) -> Result<Json> {
    check_scoped(ctx, repair, mode, false)
}

/// One call starts no further mine extension after this long. An old factory can have dozens of
/// fading mines at about 40 s each, and callers give up on a call after 15 minutes. The rest is
/// listed in `repair_deferred` and left to the next call.
const REPAIR_BUDGET: Duration = Duration::from_secs(300);

pub(crate) fn check_scoped(ctx: &LogisticsContext, repair: bool, mode: Option<&str>, all: bool) -> Result<Json> {
    check_within(ctx, repair, mode, all, REPAIR_BUDGET)
}

fn check_within(ctx: &LogisticsContext, repair: bool, mode: Option<&str>, all: bool, budget: Duration) -> Result<Json> {
    let t_check = Instant::now();
    let mode = mode.unwrap_or_else(|| ctx.perception.build_policy().0.as_str());
    let active = ctx.active_district_id();
    let districts = supply_districts(ctx)?;
    let mut suppliers: Vec<(String, Supplier)> = Vec::new();
    for did in &districts {
        suppliers.push((did.clone(), Supplier::new(ctx.with_district(did))?));
    }
    let mut depleted = Vec::new();
    let mut low = Vec::new();
    let mut short_lived = Vec::new();
    let mut damage = Vec::new();
    let mut inspected_districts = Vec::new();
    let mut uninspected_districts = Vec::new();
    let mut lightning_shields: Vec<Json> = Vec::new();
    let mut power_repairs: Vec<Json> = Vec::new();
    let mut byproduct_repairs: Vec<Json> = Vec::new();
    let mut power_link_failed: HashSet<String> = HashSet::new();
    let mut inspect_ms = 0.0f64;
    let mut shield_existing_ms = 0.0f64;
    let mut power_repair_ms = 0.0f64;
    let mut life_reports_ms = 0.0f64;
    let mut repair_ms = 0.0f64;
    for (did, supplier) in &suppliers {
        let scoped = ctx.with_district(did);
        let inspect = all || *did == active;
        if inspect {
            let t = Instant::now();
            let mut district_damage = inspect_supply_lines(&scoped, supplier, repair, mode)?;
            inspect_ms += elapsed_ms(t);
            let built_entities = repair
                && district_damage.iter().any(|row| {
                    row["batches"].as_array().is_some_and(|batches| {
                        batches.iter().any(|batch| batch["job"].is_number())
                    })
                });
            if built_entities {
                clear_supplier_caches(&suppliers);
            }
            if repair && mode != "ghost"
                && crate::rules::surface_ctx::canonical_planet(&scoped.surface()) == "fulgora"
            {
                let t = Instant::now();
                let report = match super::power::shield_fulgora_logistics(&scoped, mode, true) {
                    Ok(report) => report,
                    Err(ex) => json!({
                        "ok": false,
                        "uncovered_count": 1,
                        "uncovered_tiles": [],
                        "error": ex.to_string(),
                    }),
                };
                shield_existing_ms += elapsed_ms(t);
                if report["rods_built"].as_i64().unwrap_or(0) > 0 {
                    clear_supplier_caches(&suppliers);
                }
                lightning_shields.push(json!({"district": did, "phase": "repair_existing", "report": report}));
            }
            if repair && mode != "ghost" {
                let t = Instant::now();
                let data = ctx.data();
                let mut unpowered_poles: Vec<Tile> = Vec::new();
                for row in &district_damage {
                    if row["power_state"] == "needs_power" {
                        if let Some(rec) = row["id"].as_str().and_then(|id| supplier.recs.get(id)) {
                            unpowered_poles.extend(recorded_pole_tiles(rec, &data));
                        }
                    }
                }
                unpowered_poles.sort_unstable();
                unpowered_poles.dedup();
                if !unpowered_poles.is_empty() {
                    let linked = super::power::link_anchors(&scoped, mode, 256.0, &unpowered_poles)?;
                    let ok = linked["ok"] == true;
                    if !ok || linked["power_state"] == "separate_grids" {
                        power_link_failed.insert(did.clone());
                    }
                    if ok {
                        district_damage = inspect_supply_lines(&scoped, supplier, false, mode)?;
                    }
                    power_repairs.push(json!({"district": did, "result": linked}));
                    clear_supplier_caches(&suppliers);
                }
                power_repair_ms += elapsed_ms(t);
            }
            if repair
                && mode != "ghost"
                && crate::rules::surface_ctx::canonical_planet(&scoped.surface()) == "vulcanus"
            {
                let report = match super::byproduct_sink::repair_locked_byproducts(&scoped, did, mode) {
                    Ok(report) => report,
                    Err(ex) => json!({
                        "ok": false,
                        "surface": scoped.surface(),
                        "district": did,
                        "error": ex.to_string(),
                    }),
                };
                if report["repaired"].as_array().is_some_and(|rows| !rows.is_empty()) {
                    clear_supplier_caches(&suppliers);
                }
                byproduct_repairs.push(report);
            }
            damage.extend(tag_district(district_damage, did));
            inspected_districts.push(did.clone());
        } else {
            uninspected_districts.push(did.clone());
        }
        let t = Instant::now();
        depleted.extend(tag_district(supplier.depleted()?, did));
        let (lows, shorts) = supplier.running_life_reports()?;
        life_reports_ms += elapsed_ms(t);
        low.extend(tag_district(lows, did));
        short_lived.extend(tag_district(shorts, did));
    }
    let sites = mine_inventory(ctx)?;
    let mut result = json!({
        "depleted": depleted,
        "low": low,
        "short_lived": short_lived,
        "sites": sites,
        "damage": damage,
        "checked_districts": districts,
        "inspected_districts": inspected_districts,
        "uninspected_districts": uninspected_districts,
    });
    if !power_repairs.is_empty() {
        result["power_repair"] = power_repairs.last().unwrap()["result"].clone();
        result["power_repairs"] = json!(power_repairs);
    }
    if !byproduct_repairs.is_empty() {
        result["byproduct_repairs"] = json!(byproduct_repairs);
    }
    if !repair {
        if let Some(rows) = result["short_lived"].as_array_mut() {
            for row in rows.iter_mut() {
                if let Some(obj) = row.as_object_mut() {
                    obj.insert("repair_skipped_reason".into(), json!("repair_not_requested"));
                    obj.insert("probe_result".into(), json!(null));
                }
            }
        }
    }
    // Before the mines: their repairs may use up the time, and they need the power.
    let t_storage = Instant::now();
    let mut storage = Vec::new();
    for did in &inspected_districts {
        match super::lightning_storage::check(&ctx.with_district(did), repair, mode) {
            Ok(row) => storage.extend(row),
            Err(ex) => storage.push(json!({"ok": false, "district": did, "error": ex.to_string()})),
        }
    }
    if !storage.is_empty() {
        clear_supplier_caches(&suppliers);
        result["lightning_storage"] = json!(storage);
    }
    let storage_ms = elapsed_ms(t_storage);
    let needs_repair = !depleted.is_empty() || !low.is_empty() || !short_lived.is_empty();
    if repair && needs_repair {
        let t_repair = Instant::now();
        let mut repaired = Vec::new();
        let mut repair_skipped_districts: Vec<String> = Vec::new();
        let mut seen = HashSet::<(String, String, String)>::new();
        let mut low_keys = HashSet::<(String, String, String)>::new();
        for row in &low {
            let id = row["id"].as_str().unwrap_or_default().to_owned();
            let item = row["item"].as_str().unwrap_or_default().to_owned();
            let did = row["district"].as_str().unwrap_or(&active).to_owned();
            low_keys.insert((did, id, item));
        }
        let mut deferred = Vec::new();
        // The mines that run dry first come first.
        let mut waiting: Vec<&Json> = low.iter().collect();
        waiting.sort_by(|a, b| {
            let hours = |r: &Json| r["hours"].as_f64().unwrap_or(0.0);
            hours(a).total_cmp(&hours(b))
        });
        for (row, exhausted) in depleted.iter().map(|r| (r, true)).chain(waiting.into_iter().map(|r| (r, false))) {
            let id = row["id"].as_str().unwrap().to_owned();
            let item = row["item"].as_str().unwrap().to_owned();
            let did = row["district"].as_str().unwrap_or(&active).to_owned();
            if !seen.insert((did.clone(), id.clone(), item.clone())) {
                continue;
            }
            if !all && did != active {
                if !repair_skipped_districts.contains(&did) {
                    repair_skipped_districts.push(did.clone());
                }
                mark_short_skipped(&mut result, &id, &item, &did, "district_not_inspected", None);
                continue;
            }
            if let Some(reason) = row_power_skip_reason(row, &did, &power_link_failed) {
                mark_short_skipped(&mut result, &id, &item, &did, reason, None);
                continue;
            }
            if !repaired.is_empty() && t_check.elapsed() >= budget {
                mark_short_skipped(&mut result, &id, &item, &did, "deferred_to_next_check", None);
                deferred.push(json!({"id": id, "item": item, "district": did}));
                continue;
            }
            let Some((_, supplier)) = suppliers.iter_mut().find(|(d, _)| *d == did) else {
                continue;
            };
            // A row of `low` still has working drills; only a line without ore gives way to a railway.
            let railway = if exhausted && mode == "instant" { railway_instead(ctx, supplier, row, &active, mode)? } else { None };
            let settled = railway.as_ref().is_some_and(|r| r["ok"] == true || !r["state"].is_null());
            let supply = match railway {
                Some(built) if settled => built,
                other => {
                    let mut supply = extend_line_row(supplier, row, &active, mode, false)?;
                    if let Some(failed) = other {
                        supply["rail_error"] = failed["reason"].clone();
                    }
                    supply
                }
            };
            if supply["ok"] == true {
                clear_supplier_caches(&suppliers);
            }
            if let Some(report) = supply.get("lightning_shield").cloned() {
                lightning_shields.push(json!({"district": did, "phase": "mine_extend", "id": id, "report": report}));
            }
            if supply["short_lived"] == true {
                if let Some(arr) = result["short_lived"].as_array_mut() {
                    arr.retain(|row| {
                        !(row["id"] == supply["id"] && row["item"] == supply["item"] && row["district"] == supply["district"])
                    });
                    arr.push(supply.clone());
                }
            }
            repaired.push(supply);
        }
        // Short-lived rows that are not in the legacy `low` list are only repaired when
        // this is a scrap line under active electromagnetic research and a concrete site
        // can be routed now and materially improves coverage.
        for row in &short_lived {
            let id = row["id"].as_str().unwrap_or_default().to_owned();
            let item = row["item"].as_str().unwrap_or_default().to_owned();
            let did = row["district"].as_str().unwrap_or(&active).to_owned();
            let key = (did.clone(), id.clone(), item.clone());
            if low_keys.contains(&key) || seen.contains(&key) {
                continue;
            }
            if let Some(reason) = row_power_skip_reason(row, &did, &power_link_failed) {
                mark_short_skipped(&mut result, &id, &item, &did, reason, None);
                continue;
            }
            if item != "scrap" {
                mark_short_skipped(&mut result, &id, &item, &did, "not_scrap", None);
                continue;
            }
            if !all && did != active {
                if !repair_skipped_districts.contains(&did) {
                    repair_skipped_districts.push(did.clone());
                }
                mark_short_skipped(&mut result, &id, &item, &did, "district_not_inspected", None);
                continue;
            }
            let Some((_, supplier)) = suppliers.iter_mut().find(|(d, _)| *d == did) else {
                mark_short_skipped(&mut result, &id, &item, &did, "supplier_not_found", None);
                continue;
            };
            let Some(need) = supplier.research_scrap_need() else {
                mark_short_skipped(&mut result, &id, &item, &did, "no_active_electromagnetic_research", None);
                continue;
            };
            if need <= 0.0 {
                mark_short_skipped(&mut result, &id, &item, &did, "no_active_electromagnetic_research", None);
                continue;
            }
            let left = row["reserve"].as_f64().or_else(|| row["left"].as_f64()).unwrap_or(0.0);
            if left + 1e-6 >= need {
                // Existing drills already cover the remaining research scrap need; do not
                // keep extending a rate-short line (extend makes cap the newest mine's rate).
                mark_short_skipped(&mut result, &id, &item, &did, "existing_reserve_covers_need", None);
                continue;
            }
            let probe = extend_line_row(supplier, row, &active, mode, true)?;
            if probe["ok"] != true {
                mark_short_skipped(&mut result, &id, &item, &did, "probe_failed", Some(&probe));
                continue;
            }
            let added = probe["reserve"].as_f64().or_else(|| probe["left"].as_f64()).unwrap_or(0.0);
            if !(added + left + 1e-6 >= need || added + 1e-6 >= left) {
                mark_short_skipped(&mut result, &id, &item, &did, "probe_insufficient_gain", Some(&probe));
                continue;
            }
            seen.insert(key);
            if !repaired.is_empty() && t_check.elapsed() >= budget {
                mark_short_skipped(&mut result, &id, &item, &did, "deferred_to_next_check", None);
                deferred.push(json!({"id": id, "item": item, "district": did}));
                continue;
            }
            let supply = extend_line_row(supplier, row, &active, mode, false)?;
            if supply["ok"] == true {
                clear_supplier_caches(&suppliers);
            }
            if let Some(report) = supply.get("lightning_shield").cloned() {
                lightning_shields.push(json!({"district": did, "phase": "mine_extend", "id": id, "report": report}));
            }
            if supply["short_lived"] == true {
                if let Some(arr) = result["short_lived"].as_array_mut() {
                    arr.retain(|row| {
                        !(row["id"] == supply["id"] && row["item"] == supply["item"] && row["district"] == supply["district"])
                    });
                    arr.push(supply.clone());
                }
            }
            repaired.push(supply);
        }
        repair_ms += elapsed_ms(t_repair);
        result["repaired"] = json!(repaired);
        if !deferred.is_empty() {
            result["repair_deferred"] = json!(deferred);
        }
        if !repair_skipped_districts.is_empty() {
            result["repair_skipped_districts"] = json!(repair_skipped_districts);
        }
    }
    if !lightning_shields.is_empty() {
        result["lightning_shield"] = json!(lightning_shields);
    }
    let mut recycler_repairs: Vec<Json> = Vec::new();
    let mut recycler_repair_ms = 0.0f64;
    if repair && mode != "ghost"
        && crate::rules::surface_ctx::canonical_planet(&ctx.surface()) == "fulgora"
    {
        let t = Instant::now();
        for did in inspected_districts.clone() {
            let scoped = ctx.with_district(&did);
            match super::recycler_repair::repair_district(&scoped, mode) {
                Ok(rows) => recycler_repairs.extend(rows),
                Err(ex) => recycler_repairs.push(json!({
                    "ok": false, "district": did, "error": ex.to_string()
                })),
            }
        }
        recycler_repair_ms = elapsed_ms(t);
    }
    if !recycler_repairs.is_empty() {
        result["recycler_repairs"] = json!(recycler_repairs);
    }
    let total_ms = elapsed_ms(t_check);
    result["timing"] = json!({
        "check_ms": total_ms,
        "inspect_ms": inspect_ms,
        "shield_existing_ms": shield_existing_ms,
        "power_repair_ms": power_repair_ms,
        "life_reports_ms": life_reports_ms,
        "repair_ms": repair_ms,
        "recycler_repair_ms": recycler_repair_ms,
        "lightning_storage_ms": storage_ms,
    });
    crate::log_info!(
        "fai.mining",
        "check_mines timing ms: total={:.1} inspect={:.1} shield_existing={:.1} power_repair={:.1} life_reports={:.1} repair={:.1} recycler_repair={:.1} lightning_storage={:.1}",
        total_ms, inspect_ms, shield_existing_ms, power_repair_ms, life_reports_ms, repair_ms, recycler_repair_ms, storage_ms
    );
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

    #[test]
    fn check_reports_depleted_mines_from_non_active_districts() {
        use crate::core::{Bridge, Error, Json, Result, Settings};
        use crate::geometry::templates::base::Entity;
        use crate::logistics::base::LogisticsContext;
        use crate::logistics::mining::{Feed, SupplyRec};
        use crate::world::{WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use std::sync::{Arc, RwLock};

        struct CheckMinesBridge;
        impl Bridge for CheckMinesBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 1})),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "job_status" => Ok(json!([{"id": 42, "label": "active", "state": "running"}])),
                    "resource_grid" => Ok(json!({"rows": []})),
                    "resource_entities" => Ok(json!({"entities": []})),
                    other => Err(Error::Command(format!("unexpected check_mines mock call: {other}"))),
                }
            }
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-check-mines-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let mut drill = Entity::new("electric-mining-drill", 10, 10, 3, 3, 0);
        drill.role = "drill".into();
        let rec = SupplyRec {
            id: "other-iron".into(),
            items: vec!["iron-ore".into()],
            target: (0, 0),
            d: 0,
            entities: vec![drill],
            job: Some(42),
            mines: vec![json!({"item": "iron-ore", "drills": 1})],
            feeds: IndexMap::from([("iron-ore".into(), Feed { tiles: vec![(20, 0)], cap: 1.0, load: 0.5, parent: None, tappable: true })]),
            fluid: None,
        };
        let mut tx = WorldTransaction::new("seed-supplies");
        tx.district_data_updates.insert(
            "_logistics_supply:bus-other".into(),
            json!({"other-iron": serde_json::to_value(&rec).unwrap()}),
        );
        store.commit(&tx, Some("nauvis")).unwrap();

        let data = crate::rules::gamedata::bundled_space_age();
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            ..Settings::default()
        }));
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            Arc::new(CheckMinesBridge),
            Some(data),
            Some(crate::rules::TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-active".into()),
            None,
        );
        let result = super::check(&ctx, false, Some("instant")).unwrap();
        let depleted = result["depleted"].as_array().unwrap();
        assert!(
            depleted.iter().any(|row| row["id"] == "other-iron" && row["item"] == "iron-ore"),
            "non-active district's exhausted mine must be reported: {result}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn check_scopes_damage_inspection_and_repair_to_active_district_by_default() {
        use crate::core::{Bridge, Error, Json, Result, Settings};
        use crate::geometry::templates::base::Entity;
        use crate::logistics::base::LogisticsContext;
        use crate::logistics::mining::{Feed, SupplyRec};
        use crate::world::{WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use std::sync::{Arc, Mutex, RwLock};

        struct CountingCheckMinesBridge {
            calls: Mutex<Vec<String>>,
        }
        impl Bridge for CountingCheckMinesBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                self.calls.lock().unwrap().push(cmd.to_owned());
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 1})),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "job_status" => Ok(json!([{"id": 42, "label": "active", "state": "running"}])),
                    "resource_grid" => Ok(json!({"rows": []})),
                    "resource_entities" => Ok(json!({"entities": []})),
                    "scan_resources" => Ok(json!({"clusters": [], "total_clusters": 0})),
                    other => Err(Error::Command(format!("unexpected check_mines mock call: {other}"))),
                }
            }
        }

        let run_within = |district_count: usize, all: bool, repair: bool, budget: std::time::Duration| -> (Json, Vec<String>) {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "fai-check-mines-scope-{}-{stamp}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let store = WorldStore::new(&dir, "nauvis");
            let mut tx = WorldTransaction::new("seed-supplies");
            for i in 0..district_count {
                let did = if i == 0 { "bus-active".to_string() } else { format!("bus-other-{i}") };
                let build_depleted = i == 0 && !repair;
                let rec = SupplyRec {
                    id: format!("mine-{i}"),
                    items: vec!["iron-ore".into()],
                    target: (i as i64 * 10, 0),
                    d: 0,
                    entities: vec![{
                        let mut drill = Entity::new("electric-mining-drill", 10 + i as i64 * 10, 10, 3, 3, 0);
                        drill.role = "drill".into();
                        drill
                    }],
                    job: Some(42),
                    mines: if build_depleted || i > 0 {
                        vec![json!({"item": "iron-ore", "drills": 1})]
                    } else {
                        vec![]
                    },
                    feeds: if build_depleted || i > 0 {
                        IndexMap::from([(
                            "iron-ore".into(),
                            Feed {
                                tiles: vec![(20 + i as i64 * 10, 0)],
                                cap: 1.0,
                                load: 0.5,
                                parent: None,
                                tappable: true,
                            },
                        )])
                    } else {
                        IndexMap::new()
                    },
                    fluid: None,
                };
                tx.district_data_updates.insert(
                    format!("_logistics_supply:{did}"),
                    json!({format!("mine-{i}"): serde_json::to_value(&rec).unwrap()}),
                );
            }
            store.commit(&tx, Some("nauvis")).unwrap();

            let bridge = Arc::new(CountingCheckMinesBridge {
                calls: Mutex::new(Vec::new()),
            });
            let settings = Arc::new(RwLock::new(Settings {
                surface: "nauvis".into(),
                ..Settings::default()
            }));
            let perception = Arc::new(crate::perception::PerceptionEngine::new(
                settings.clone(),
                bridge.clone(),
                Some(crate::rules::gamedata::bundled_space_age()),
                Some(crate::rules::TechState::everything()),
            ));
            let ctx = LogisticsContext::new(
                settings,
                perception,
                Some(store),
                Some("bus-active".into()),
                None,
            );
            let result = super::check_within(&ctx, repair, Some("instant"), all, budget).unwrap();
            let calls = bridge.calls.lock().unwrap().clone();
            let _ = std::fs::remove_dir_all(&dir);
            (result, calls)
        };

        let run_check = |districts, all, repair| run_within(districts, all, repair, super::REPAIR_BUDGET);

        let (one, one_calls) = run_check(1, false, false);
        assert_eq!(one_calls.len(), 5, "1 district default calls: {one_calls:?}");
        let (six, six_calls) = run_check(6, false, false);
        assert_eq!(six_calls.len(), 20, "6 districts default calls: {six_calls:?}");
        assert_eq!(six["inspected_districts"], json!(["bus-active"]));
        assert_eq!(six["uninspected_districts"].as_array().unwrap().len(), 5);
        assert_eq!(
            six_calls.iter().filter(|c| c.as_str() == "job_status").count(),
            1,
            "only the active district gets full damage inspection: {six_calls:?}"
        );
        let (_six_all, six_all_calls) = run_check(6, true, false);
        assert_eq!(six_all_calls.len(), 30, "6 districts all=true calls: {six_all_calls:?}");
        assert_eq!(
            six_all_calls.iter().filter(|c| c.as_str() == "job_status").count(),
            6
        );

        let (repaired, repair_calls) = run_check(2, false, true);
        assert_eq!(repaired["repaired"], json!([]), "{repaired}");
        assert_eq!(repaired["repair_skipped_districts"], json!(["bus-other-1"]));
        assert_eq!(
            repair_calls.iter().filter(|c| c.as_str() == "resource_grid").count(),
            1,
            "repair=true default must not start repairs outside the active district: {repair_calls:?}"
        );
        assert_eq!(one["checked_districts"], json!(["bus-active"]));

        // Three mines outside the active district ran out. Every call works on at least one.
        let (full, _) = run_check(4, true, true);
        assert_eq!(full["repaired"].as_array().unwrap().len(), 3, "{full}");
        assert!(full.get("repair_deferred").is_none(), "{full}");
        let (short, _) = run_within(4, true, true, std::time::Duration::ZERO);
        assert_eq!(short["repaired"].as_array().unwrap().len(), 1, "{short}");
        assert_eq!(short["repair_deferred"].as_array().unwrap().len(), 2, "{short}");
    }

    #[test]
    fn check_mines_reports_short_lived_scrap_leftover_before_it_runs_out() {
        use crate::core::{Bridge, Error, Json, Result, Settings};
        use crate::geometry::templates::base::Entity;
        use crate::logistics::base::LogisticsContext;
        use crate::logistics::mining::{Feed, SupplyRec};
        use crate::world::{WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use std::sync::{Arc, RwLock};

        struct ShortScrapBridge;
        impl Bridge for ShortScrapBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 1})),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "job_status" => Ok(json!([{"id": 42, "label": "active", "state": "running"}])),
                    "mine_power_status" => {
                        let n = args["drills"].as_array().map_or(0, |a| a.len());
                        Ok(json!({
                            "surface": "fulgora",
                            "rows": (0..n).map(|_| json!({"status": "powered"})).collect::<Vec<_>>(),
                        }))
                    }
                    "resource_grid" => {
                        let area = args["area"].as_array().unwrap();
                        let x0 = area[0][0].as_i64().unwrap();
                        let y0 = area[0][1].as_i64().unwrap();
                        let x1 = area[1][0].as_i64().unwrap();
                        let y1 = area[1][1].as_i64().unwrap();
                        let rows: Vec<Json> = (y0..y1)
                            .map(|_| json!("O".repeat((x1 - x0) as usize)))
                            .collect();
                        Ok(json!({"x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows}))
                    }
                    "resource_entities" => Ok(json!({
                        "entities": [{
                            "name": "scrap",
                            "x": 11.5,
                            "y": 11.5,
                            "amount": 68_203,
                        }]
                    })),
                    "research_supply" => Ok(json!({
                        "research": "electromagnetics",
                        "progress": 0.0,
                        "unit_count": 790,
                        "packs": {
                            "electromagnetic-science-pack": {"amount": 1}
                        },
                        "production": {
                            "scrap": {"used": 29739.0},
                            "electromagnetic-science-pack": {"made": 170.6}
                        }
                    })),
                    other => Err(Error::Command(format!("unexpected short-scrap mock call: {other}"))),
                }
            }
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-check-scrap-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "fulgora");
        let mut drill = Entity::new("electric-mining-drill", 10, 10, 3, 3, 0);
        drill.role = "drill".into();
        let rec = SupplyRec {
            id: "scrap-short".into(),
            items: vec!["scrap".into()],
            target: (0, 0),
            d: 0,
            entities: vec![drill],
            job: Some(42),
            mines: vec![json!({"item": "scrap", "drills": 1})],
            feeds: IndexMap::from([("scrap".into(), Feed {
                tiles: vec![(20, 0)],
                cap: 5.0,
                load: 5.0,
                parent: None,
                tappable: true,
            })]),
            fluid: None,
        };
        let mut tx = WorldTransaction::new("seed-short-scrap");
        tx.district_data_updates.insert(
            "_logistics_supply:bus-fulgora".into(),
            json!({"scrap-short": serde_json::to_value(&rec).unwrap()}),
        );
        store.commit(&tx, Some("fulgora")).unwrap();

        let settings = Arc::new(RwLock::new(Settings {
            surface: "fulgora".into(),
            ..Settings::default()
        }));
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            Arc::new(ShortScrapBridge),
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(crate::rules::TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store), Some("bus-fulgora".into()), None);
        let result = super::check(&ctx, false, Some("instant")).unwrap();
        let short = result["short_lived"].as_array().unwrap();
        let row = short
            .iter()
            .find(|r| r["id"] == "scrap-short")
            .unwrap_or_else(|| panic!("short-lived scrap line missing: {result}"));
        assert_eq!(row["short_lived"], true);
        assert_eq!(row["reserve"], 68_203);
        assert!(row["required_reserve"].as_f64().unwrap() > 130_000.0);
        assert_eq!(row["lifetime_ticks"], 818_436);
        assert!(
            !result["low"].as_array().unwrap().iter().any(|r| r["id"] == "scrap-short"),
            "low keeps the legacy <2h rule; 3.79h short-lived scrap belongs only in short_lived: {result}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
