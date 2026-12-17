//! Inspect a recorded layout and restore its missing entities in place.
use crate::core::{Error, Json, JsonExt, Result, Tile};
use crate::geometry::{
    bus_layout::{BusManager, BusState, Diff},
    templates::base::{add1, is_belt, is_splitter, is_ug, opposite, Entity, Layout, E, N, W},
};
use crate::geometry::templates::fluids::{PIPE, PTG, PTG_REACH};
use crate::logistics::{base::{entlikes, is_tile_in_boxes, Box4}, LogisticsContext};
use crate::logistics::mining::SupplyRec;
use crate::world::{ledgers::entities_to_asset_records, Plan, WorldSnapshot, WorldTransaction};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub(super) fn lane_follow_up(action: &str, rows: Result<Vec<Json>>) -> Result<Vec<Json>> {
    match rows {
        Ok(rows) => Ok(rows),
        Err(error) => {
            crate::core::taskctl::checkpoint()?;
            Ok(vec![json!({"action":action,"connected":false,"reason":error.to_string()})])
        }
    }
}

/// A receipt may have expired, so confirm the recorded layout against owned,
/// physical entities. An incomplete response must leave the journal in place.
pub(super) fn owned_layout_exists(ctx: &LogisticsContext, specs: &[Json]) -> Result<bool> {
    Ok(matches!(owned_layout_presence(ctx, specs)?, OwnedLayout::Complete))
}

pub(super) enum OwnedLayout {
    Complete,
    Incomplete,
    Unowned,
}

pub(super) fn owned_layout_presence(ctx: &LogisticsContext, specs: &[Json]) -> Result<OwnedLayout> {
    if specs.is_empty() {
        return Err(Error::Value("待核对的施工记录缺少实体".into()));
    }
    let bridge = ctx.bridge();
    let surface = ctx.surface();
    let mut complete = true;
    for batch in specs.chunks(192) {
        crate::core::taskctl::checkpoint()?;
        let checked = bridge.call("check_placement", json!({
            "surface":surface,"mode":"instant","verify_owned":true,"entities":batch
        }))?;
        let exists = checked["preflight"]["exists"].as_u64()
            .filter(|&count| count <= batch.len() as u64)
            .ok_or_else(|| Error::Command("游戏未返回待核对实体的数量".into()))?;
        let owned = checked["preflight"]["owned_exists"].as_u64()
            .filter(|&count| count <= exists)
            .ok_or_else(|| Error::Command("游戏未确认待核对实体的所有权".into()))?;
        if owned != exists {
            return Ok(OwnedLayout::Unowned);
        }
        complete &= owned == batch.len() as u64;
    }
    Ok(if complete { OwnedLayout::Complete } else { OwnedLayout::Incomplete })
}

fn recorded_lane_links(snapshot: &WorldSnapshot, district: Option<&str>) -> Vec<SupplyRec> {
    super::lane_selection::connected_lanes(snapshot, district).into_iter().filter_map(|(lane, connector)| {
        let id = connector.strip_prefix("cor:belt:").filter(|id| id.starts_with("xlane:"))?;
        let lease = snapshot.spatial.corridors.get(&connector)?;
        if lease.kind != "belt_trunk" || lease.metadata.get("district_id").and_then(Json::as_str) != Some(lane.district_id.as_str()) {
            return None;
        }
        let key = format!("_logistics_supply:{}", lane.district_id);
        let raw = snapshot.district_data.get(&key)?.get(id)?;
        let supply: SupplyRec = serde_json::from_value(raw.clone()).ok()?;
        if supply.id != id || !supply.job.is_some_and(|job| job > 0) || supply.target != lane.goal
            || supply.items.as_slice() != [lane.item] || supply.d != E || supply.fluid.is_some()
            || !supply.mines.is_empty() || supply.entities.last()?.tile() != add1(lane.goal, E)
        {
            return None;
        }
        let owned = supply.entities.iter().all(|e| {
            e.w == 1 && e.h == 1 && (is_belt(&e.name) || is_ug(&e.name))
                && snapshot.assets.assets.get(&format!("ai:{}:{}:{}", e.name, e.x, e.y)).is_some_and(|asset| {
                    asset.owner == "ai" && asset.district_id == lane.district_id && asset.module_id == id
                        && asset.name == e.name && (asset.x, asset.y, asset.w, asset.h) == (e.x, e.y, e.w, e.h)
                })
        });
        owned.then_some(supply)
    }).collect()
}

/// Restore a connected import from the exact saved route, even after its
/// original game job has aged out. The existing port and asset records stay bound.
pub(super) fn restore_lane_links(ctx: &LogisticsContext, mode: &str, district: Option<&str>) -> Result<Vec<Json>> {
    if mode != "instant" { return Ok(vec![]); }
    let surface = ctx.surface();
    let routes = super::district::store(ctx)?.with_snapshot(Some(&surface), |snapshot| recorded_lane_links(snapshot, district))?;
    if routes.is_empty() { return Ok(vec![]); }
    let inspection = RecordedLayout::new(ctx, mode)?;
    let bridge = ctx.bridge();
    let mut results = Vec::new();
    for route in routes {
        crate::core::taskctl::checkpoint()?;
        let label = format!("rebuild-cross-lane:{}", route.id);
        let mut row = json!({"id":route.id,"item":route.items[0],"west_port":route.target,"connected":false});
        if let Some((job, state)) = inspection.running.get(&label) {
            row["in_progress"] = json!({"job":job,"state":state});
            results.push(row);
            break;
        }
        if !route.entities.iter().all(|entity| inspection.allows(entity)) {
            row["state"] = json!("protected_tiles");
            results.push(row);
            continue;
        }
        let count = route.entities.len() as u64;
        let entities: Vec<_> = route.entities.iter().map(|e| {
            let (x, y) = e.center();
            let mut spec = json!({"n":e.name,"x":x,"y":y,"d":e.d});
            if let Some(end) = &e.ug { spec["u"] = json!(end); }
            spec
        }).collect();
        let request = json!({"surface":surface,"mode":mode,"label":label,"atomic":true,"entities":entities});
        let pre = bridge.call("check_placement", request.clone())?;
        let p = &pre["preflight"];
        if p["exists"].as_u64() == Some(count) { continue; }
        let exists = p["exists"].as_u64().unwrap_or(0);
        let buildable = p["ok"].as_u64().unwrap_or(0) + p["clearable"].as_u64().unwrap_or(0);
        if exists == 0 || exists + buildable != count
            || ["conflict", "self_block", "player_block"].iter().any(|key| p[*key] != 0)
        {
            row["state"] = json!(if exists == 0 { "unverified_history" } else { "placement_blocked" });
            row["preflight"] = p.clone();
            results.push(row);
            continue;
        }
        let sub = bridge.call("build", request.clone())?;
        let Some(job) = sub["job"].as_i64().filter(|_| sub["accepted"] == true) else {
            row["state"] = json!("rejected");
            row["reason"] = sub["reason"].clone();
            results.push(row);
            continue;
        };
        crate::core::taskctl::record(job);
        let status = ctx.wait_job(job, 30.0)?;
        row["job"] = json!(job);
        let state = status["state"].as_str();
        let matching = status["label"] == label && status["total"].as_u64() == Some(count);
        if matching && matches!(state, Some("queued" | "running" | "blocked")) {
            row["in_progress"] = json!({"job":job,"state":state});
            results.push(row);
            break;
        }
        let expired = state == Some("gone");
        let restored = if expired {
            owned_layout_exists(ctx, &entities)?
        } else {
            matching
                && state == Some("done")
                && bridge.call("check_placement", request)?["preflight"]["exists"].as_u64()
                    == Some(count)
        };
        row["connected"] = json!(restored);
        row["state"] = json!(if restored { "repaired" } else { "needs_reconciliation" });
        row["missing_before"] = json!(count - exists);
        results.push(row);
    }
    Ok(results)
}

pub(super) struct RecordedLayout<'a> {
    ctx: &'a LogisticsContext,
    mode: &'a str,
    protected: Vec<Box4>,
    human: HashSet<Tile>,
    running: HashMap<String, (i64, String)>,
    active: HashSet<i64>,
}

impl<'a> RecordedLayout<'a> {
    pub(super) fn new(ctx: &'a LogisticsContext, mode: &'a str) -> Result<Self> {
        let protected = ctx.zones()?.1;
        let human = ctx.with_snap(|s| s.asset_ledger().player_tile_set()).unwrap_or_default();
        let jobs = ctx.bridge().call("job_status", json!({}))?;
        let mut running = HashMap::new();
        let mut active = HashSet::new();
        for job in crate::core::utils::lua_list(&jobs) {
            let (Some(id), Some(label), Some(state)) =
                (job["id"].as_i64(), job["label"].as_str(), job["state"].as_str()) else { continue };
            if matches!(state, "running" | "queued" | "blocked") {
                active.insert(id);
                running.insert(label.to_owned(), (id, state.to_owned()));
            }
        }
        Ok(Self { ctx, mode, protected, human, running, active })
    }

    pub(super) fn active(&self, id: i64) -> bool {
        self.active.contains(&id)
    }

    pub(super) fn restore_producers(&self, district: &str, bus: &mut BusManager, plan: Option<&str>) -> Result<Vec<Json>> {
        if self.mode != "instant" { return Ok(vec![]); }
        super::producer_repair::run(
            &self.ctx.with_district(district), bus, plan, &self.protected, &self.human,
        )
    }

    /// Restore conveyors recorded for this plan, including destroyed belts
    /// which the game now shows as ghosts. The current bus decides the layout.
    pub(super) fn restore_plan_belts(&self, plan: &Plan, layout: &Layout) -> Result<Vec<Json>> {
        if self.mode != "instant" {
            return Ok(vec![]);
        }
        let surface = self.ctx.surface();
        let prefix = format!("{}:", plan.id);
        let store = super::district::store(self.ctx)?;
        let belts = store.with_snapshot(Some(&surface), |world| {
            let owned: HashSet<_> = world.assets.assets.values().filter(|asset| {
                asset.owner == "ai" && asset.district_id == plan.district_id
                    && asset.module_id.starts_with(&prefix)
                    && crate::geometry::templates::base::is_belt_like(&asset.name)
            }).map(|asset| (asset.name.as_str(), asset.x, asset.y, asset.w, asset.h)).collect();
            layout.entities.iter().filter(|e| owned.contains(&(e.name.as_str(), e.x, e.y, e.w, e.h)))
                .cloned().collect::<Vec<_>>()
        })?;
        self.inspect(&format!("rebuild-plan-belts:{}", plan.id), &belts, true)
    }

    pub(super) fn missing_plan_machines(&self, bus: &BusState, plan: &Plan) -> Result<Vec<Json>> {
        let surface = self.ctx.surface();
        let data = self.ctx.data();
        let bridge = self.ctx.bridge();
        let mut missing = Vec::new();
        for step in plan.steps.iter().filter(|step| step.status == "done") {
            let Some(id) = step.module_id.as_deref() else { continue };
            let Some(module) = bus.modules.iter().chain(&bus.detached).find(|m| m.id == id) else {
                continue;
            };
            let machines: Vec<_> = module.entities.iter().filter(|e| {
                e.recipe.is_some() || data.machines.contains_key(&e.name)
                    || data.sa_machines.contains_key(&e.name)
            }).collect();
            let mut present = 0;
            let mut conflicts = Vec::new();
            for batch in machines.chunks(96) {
                crate::core::taskctl::checkpoint()?;
                let specs: Vec<_> = batch.iter().map(|e| e.to_spec()).collect();
                let reply = bridge.call("check_placement", json!({
                    "surface":surface,"mode":self.mode,"entities":specs
                }))?;
                let count = reply["preflight"]["exists"].as_u64()
                    .filter(|&n| n <= batch.len() as u64)
                    .ok_or_else(|| Error::Command("原产线机器的现场核对结果不完整".into()))?;
                present += count as usize;
                conflicts.extend(
                    reply
                        .list_of("conflicts")
                        .iter()
                        .take(3usize.saturating_sub(conflicts.len()))
                        .cloned(),
                );
            }
            if present < machines.len() {
                missing.push(json!({"step":step.id,"module":id,"product":step.item,
                    "design_rate":step.rate,"expected":machines.len(),"present":present,
                    "conflicts":conflicts}));
            }
        }
        Ok(missing)
    }

    /// Recover an original factory belt where a later AI wall took its tile.
    /// A retry can reconcile the wall record from the finished physical belt.
    pub(super) fn restore_factory_crossings(
        &self, district: &str, entities: &[Entity], plan_id: Option<&str>,
    ) -> Result<Vec<Json>> {
        if self.mode != "instant" { return Ok(vec![]); }
        let label = format!("rebuild-factory-crossing:{district}");
        if let Some((job, state)) = self.running.get(&label) {
            return Ok(vec![json!({"job":job,"state":state})]);
        }
        let surface = self.ctx.surface();
        let bridge = self.ctx.bridge();
        let store = super::district::store(self.ctx)?;
        let margin = self.ctx.s_margin();
        let module_prefix = plan_id.map(|id| format!("{id}:"));
        let conveyors: HashMap<_, _> = entities.iter()
            .filter(|e| is_belt(&e.name) || is_ug(&e.name) || is_splitter(&e.name))
            .flat_map(|e| e.tiles().map(move |tile| (tile, e)))
            .collect();
        let belts: HashMap<_, _> = conveyors.values().copied().filter(|e| {
            is_belt(&e.name) && e.w == 1 && e.h == 1
                && !is_tile_in_boxes(e.tile(), &self.protected)
                && !super::lane_link::near_human(e.tile(), &self.human, margin)
        }).map(|e| (e.tile(), e)).collect();
        let overlaps = store.with_snapshot(Some(&surface), |snap| {
            let assets = &snap.assets.assets;
            let registered: HashSet<_> = assets.values().filter_map(|asset| {
                let tile = (asset.x, asset.y);
                let expected = belts.get(&tile)?;
                (asset.owner == "ai" && asset.district_id == district && asset.name == expected.name
                    && asset.w == 1 && asset.h == 1
                    && module_prefix.as_ref().is_none_or(|prefix| asset.module_id.starts_with(prefix.as_str())))
                    .then_some(tile)
            }).collect();
            let mut overlaps = BTreeMap::<Tile, Vec<_>>::new();
            for asset in assets.values().filter(|a| a.owner == "ai" && a.w == 1 && a.h == 1
                && matches!(a.name.as_str(), "stone-wall" | "gate") && registered.contains(&(a.x,a.y)))
            {
                overlaps.entry((asset.x, asset.y)).or_default().push((asset.asset_id.clone(), asset.name.clone()));
            }
            overlaps
        })?;
        let verify = |entities: &[Entity]| bridge.call("check_placement", json!({
            "surface":surface,"mode":self.mode,"entities":self.ctx.to_specs(entities)
        }));
        let mut confirmed = WorldTransaction::new(&label);
        let mut change = Diff { add: vec![], remove: vec![] };
        let mut conflicts = Vec::new();
        let mut replaced = Vec::new();
        for (tile, walls) in overlaps {
            crate::core::taskctl::checkpoint()?;
            let belt = belts[&tile];
            let preflight = verify(std::slice::from_ref(belt))?;
            if preflight["preflight"]["exists"] == 1 {
                confirmed.remove_assets.extend(walls.into_iter().map(|(id, _)| id));
                continue;
            }
            let [conflict] = preflight.list_of("conflicts") else { continue; };
            let (x,y) = belt.center();
            if preflight["preflight"]["conflict"] != 1 || conflict["reason"] != "ai_entity"
                || conflict["at"]["x"].as_f64() != Some(x) || conflict["at"]["y"].as_f64() != Some(y)
                || !walls.iter().any(|(_, name)| conflict["what"] == name.as_str())
            {
                continue;
            }
            // Only reopen a crossing between physically intact sections of the
            // original belt. A wall running along a belt row can span many tiles.
            let upstream = conveyors.get(&add1(tile, opposite(belt.d)));
            let downstream = conveyors.get(&add1(tile, belt.d));
            let Some((&upstream, &downstream)) = upstream.zip(downstream) else { continue; };
            if upstream.d != belt.d || downstream.d != belt.d
                || verify(&[upstream.clone(), downstream.clone()])?["preflight"]["exists"] != 2
            {
                continue;
            }
            let occupants = bridge.call("inspect_entities", json!({
                "surface":surface,"area":[[x-0.4,y-0.4],[x+0.4,y+0.4]],"limit":2
            }))?;
            let [wall] = occupants.list_of("entities") else { continue; };
            if wall["name"] != conflict["what"] || wall["x"].as_f64() != Some(x) || wall["y"].as_f64() != Some(y) {
                continue;
            }
            change.add.push(belt.clone());
            conflicts.push(conflict.clone());
            replaced.extend(walls.into_iter().map(|(id, _)| id));
        }
        if !confirmed.remove_assets.is_empty() {
            store.commit(&confirmed, Some(&surface))?;
        }
        if change.add.is_empty() {
            return Ok(vec![]);
        }
        if !super::placement::open_blocking_walls(&mut change, &conflicts) {
            return Ok(vec![json!({"state":"blocked","reason":"原带线与防御墙重叠范围过大","tiles":conflicts.len()})]);
        }
        let request = super::placement::request(self.ctx, &change, &surface, &label, self.mode);
        let preflight = bridge.call("check_placement", request.clone())?;
        let counts = &preflight["preflight"];
        if counts["ok"].as_u64().unwrap_or(0) + counts["clearable"].as_u64().unwrap_or(0) != change.add.len() as u64 {
            return Ok(vec![json!({"state":"blocked","preflight":counts,"conflicts":preflight.list_of("conflicts")})]);
        }
        let reply = bridge.call("build", request)?;
        let Some(job) = reply["job"].as_i64().filter(|_| reply["accepted"] == true) else {
            return Ok(vec![json!({"state":"rejected","reason":reply["reason"]})]);
        };
        crate::core::taskctl::record(job);
        let status = self.ctx.wait_job(job, 90.0)?;
        let done = status["state"] == "done" && status["label"] == label
            && status["total"] == json!(change.add.len())
            && verify(&change.add)?["preflight"]["exists"] == json!(change.add.len());
        if done {
            let mut delta = WorldTransaction::new(&label);
            delta.remove_assets = replaced;
            store.commit(&delta, Some(&surface))?;
        }
        Ok(vec![json!({"job":job,"state":if done {"done"} else {"needs_reconciliation"},
            "tiles":change.add.iter().map(Entity::tile).collect::<Vec<_>>()})])
    }

    /// Early crossing retries could save a new bus gap after comparing two
    /// already-gapped layouts. Recover whole, authoritatively owned rows.
    pub(super) fn reconcile_bus_gaps(&self, district: &str, bus: &BusManager, layout: &Layout) -> Result<Vec<Json>> {
        let has_lane_gaps = bus.state.lane_gaps.values().any(|gaps| !gaps.is_empty());
        if self.mode != "instant" || (bus.state.gaps.is_empty() && !has_lane_gaps) {
            return Ok(vec![]);
        }
        let mut previous = bus.state.clone();
        previous.gaps.clear();
        previous.lane_gaps.clear();
        let old = bus.bus_entities(&previous, true)?;
        let old_tiles: HashMap<_, _> = old.iter().filter(|e| e.w == 1 && e.h == 1).map(|e| (e.tile(), e)).collect();
        let new_tiles: HashMap<_, _> = layout.entities.iter().filter(|e| e.w == 1 && e.h == 1).map(|e| (e.tile(), e)).collect();
        let data = self.ctx.data();
        let surface = self.ctx.surface();
        let bridge = self.ctx.bridge();
        let store = super::district::store(self.ctx)?;
        let mut lane_gap_targets: Vec<(i64, i64, i64)> = Vec::new();
        for lane in &bus.state.lanes {
            let mut windows: Vec<(i64, i64)> = bus
                .state
                .gaps
                .iter()
                .chain(bus.state.lane_gaps.get(&lane.index).into_iter().flatten())
                .copied()
                .filter(|&(a, _)| lane.fc < a - 1)
                .collect();
            windows.sort();
            let mut merged: Vec<(i64, i64)> = Vec::new();
            for (a, b) in windows {
                if let Some(last) = merged.last_mut() {
                    if a < last.1 + 3 {
                        last.1 = last.1.max(b);
                        continue;
                    }
                }
                merged.push((a, b));
            }
            for (left, right) in merged {
                lane_gap_targets.push((lane.index, left, right));
            }
        }
        if lane_gap_targets.is_empty() {
            return Ok(vec![]);
        }
        let assets = store.with_snapshot(Some(&surface), |snap| {
            let mut tiles = HashMap::<Tile, Vec<_>>::new();
            for asset in snap.assets.assets.values().filter(|a| {
                lane_gap_targets
                    .iter()
                    .any(|&(_, a0, a1)| a.x <= a1 + 1 && a.x + a.w > a0 - 1)
            }) {
                for tile in asset.tiles() {
                    tiles.entry(tile).or_default().push(asset.clone());
                }
            }
            tiles
        })?;

        let mut restored = Vec::new();
        for (lane_index, left, right) in lane_gap_targets {
            let y = bus.state.geom().lane_row(lane_index);
            let Some((start, end)) = new_tiles.get(&(left - 1, y)).zip(new_tiles.get(&(right + 1, y))) else { continue };
            let sides = if start.d == E { [Some("input"), Some("output")] } else { [Some("output"), Some("input")] };
            if start.name != end.name || start.d != end.d || !matches!(start.d, E | W)
                || [start.ug.as_deref(), end.ug.as_deref()] != sides
            {
                continue;
            }
            let span: Vec<_> = (left - 1..=right + 1).map(|x| (x, y)).collect();
            let Some(old_row) = span.iter().map(|t| old_tiles.get(t).copied()).collect::<Option<Vec<_>>>() else { continue };
            let flat = &old_row[0].name;
            if data.underground_for(flat).ok().as_deref() != Some(start.name.as_str())
                || old_row.iter().any(|e| &e.name != flat || e.d != start.d || e.meter.is_some()
                    || e.quota.is_some() || e.gate.is_some() || e.circuit.is_some() || e.circuit_limit.is_some())
                || span.iter().any(|&t| self.human.contains(&t) || is_tile_in_boxes(t, &self.protected))
            {
                continue;
            }
            let Some(ids) = span.iter().map(|&tile| {
                let [owner] = assets.get(&tile)?.as_slice() else { return None };
                (owner.owner == "ai" && owner.district_id == district && &owner.name == flat
                    && owner.w == 1 && owner.h == 1 && owner.meter_config.is_none()).then(|| owner.asset_id.clone())
            }).collect::<Option<Vec<_>>>() else { continue };
            let label = format!("reconcile-bus-gap:{district}:{left}:{y}");
            if self.running.contains_key(&label) {
                continue;
            }
            let sample = || bridge.call("scan_area", json!({"surface":surface,"area":[[left-1,y],[right+2,y+1]]}));
            let owned = |physical: &Json, e: &Entity| {
                let (x,y) = e.center();
                physical.list_of("belts").iter().any(|r| r["name"] == e.name && r["ai"] == true
                    && r["x"].as_f64() == Some(x) && r["y"].as_f64() == Some(y)
                    && r["dir"] == e.d && r["ug"].as_str() == e.ug.as_deref())
            };
            let verified = |placement: &Diff, count| -> Result<bool> {
                let sample = bridge.call("check_placement", super::placement::request(self.ctx, placement, &surface, &label, self.mode))?;
                Ok(sample["preflight"]["exists"].as_u64() == Some(count))
            };
            let endpoints = Diff { add: vec![(**start).clone(), (**end).clone()], remove: vec![] };
            let correct_endpoints = |physical: &Json| {
                owned(physical, start) && owned(physical, end)
                    && !old_row.iter().any(|e| owned(physical, e))
            };
            let physical = sample()?;
            let already_replaced = correct_endpoints(&physical) && verified(&endpoints, 2)?;
            let mut job = None;
            if !already_replaced {
                let before = Diff { add: old_row.iter().map(|e| (**e).clone()).collect(), remove: vec![] };
                if !old_row.iter().all(|e| owned(&physical, e)) || !verified(&before, span.len() as u64)? {
                    continue;
                }
                let change = Diff { add: endpoints.add.clone(), remove: before.add };
                let verdict = bridge.call("build", super::placement::request(self.ctx, &change, &surface, &label, self.mode))?;
                let Some(id) = verdict["job"].as_i64().filter(|_| verdict["accepted"] == true) else { continue };
                let status = self.ctx.wait_job(id, 90.0)?;
                if status["state"] != "done" || !correct_endpoints(&sample()?) || !verified(&endpoints, 2)? {
                    restored.push(json!({"job":id,"row":y,"state":"needs_reconciliation"}));
                    continue;
                }
                job = Some(id);
            }
            let mut delta = WorldTransaction::new(&label);
            delta.remove_assets = ids;
            delta.upsert_assets = entities_to_asset_records(&entlikes(&endpoints.add), "ai", district, &label, &label, false);
            store.commit(&delta, Some(&surface))?;
            restored.push(json!({"job":job,"row":y,"gap":[left,right],"state":"done"}));
        }
        Ok(restored)
    }

    pub(super) fn allows(&self, entity: &Entity) -> bool {
        !entity.tiles().any(|tile| self.human.contains(&tile) || is_tile_in_boxes(tile, &self.protected))
    }

    pub(super) fn inspect(&self, label: &str, entities: &[Entity], repair: bool) -> Result<Vec<Json>> {
        let surface = self.ctx.surface();
        let bridge = self.ctx.bridge();
        let mut batches = Vec::new();
        for (index, chunk) in entities.chunks(256).enumerate() {
            crate::core::taskctl::checkpoint()?;
            let label = format!("{label}:{index}");
            if let Some((job, state)) = self.running.get(&label) {
                batches.push(json!({"batch":index,"job":job,"state":state}));
                continue;
            }
            let allowed: Vec<_> = chunk.iter().filter(|entity| self.allows(entity)).cloned().collect();
            if allowed.is_empty() {
                continue;
            }
            let repair_meters = repair && allowed.iter().any(|entity| entity.meter.is_some());
            let req = json!({"surface":surface,"mode":self.mode,"entities":self.ctx.to_specs(&allowed),
                "label":label,"atomic":false,"reconfigure_existing_meters":repair_meters});
            let pre = bridge.call("check_placement", req.clone())?;
            let counts = &pre["preflight"];
            let exists = counts["exists"].as_u64()
                .ok_or_else(|| Error::Command("原布局的現場核對結果不完整".into()))?;
            if exists as usize == allowed.len() && !repair_meters {
                continue;
            }
            let mut row = json!({"batch":index,"preflight":counts,"conflicts":pre.list_of("conflicts")});
            let can_rebuild: u64 = ["ok", "clearable"].iter()
                .filter_map(|key| counts[*key].as_u64()).sum();
            if repair && (can_rebuild > 0 || repair_meters && exists > 0) {
                let verdict = bridge.call("build", req)?;
                if verdict["accepted"] == true {
                    let id = verdict["job"].as_i64()
                        .ok_or_else(|| Error::Command("遊戲接受修復，但未返回任務編號".into()))?;
                    crate::core::taskctl::record(id);
                    let status = if self.mode == "character" { self.ctx.job_status(id)? }
                        else { self.ctx.wait_job(id, 90.0)? };
                    row["job"] = json!(id);
                    row["state"] = status["state"].clone();
                    row["construction"] = status["counts"].clone();
                    if repair_meters && self.mode != "character" && status.get("meters_reconfigured").is_none() {
                        row["meter_repair_supported"] = json!(false);
                    }
                    for name in ["circuit_failed", "meter_failed", "meters_reconfigured", "quota_failed", "gate_failed"] {
                        if let Some(failure) = status.get(name) {
                            row[name] = failure.clone();
                        }
                    }
                } else {
                    row["state"] = json!("rejected");
                    row["reason"] = verdict["reason"].clone();
                }
            }
            batches.push(row);
        }
        Ok(batches)
    }

    pub(super) fn inspect_fluid(&self, label: &str, entities: &[Entity]) -> Result<Vec<Json>> {
        let missing = self.inspect(label, entities, false)?;
        if missing.iter().all(|row| row["job"].is_number()) {
            return Ok(missing);
        }
        let known = self.ctx.with_snap(|snap| {
            snap.assets.assets.values()
                .filter(|asset| asset.owner == "ai" && matches!(asset.name.as_str(), PIPE | PTG))
                .map(|asset| ((asset.x, asset.y), asset.name.clone()))
                .collect::<HashMap<_, _>>()
        }).unwrap_or_default();
        let cells: BTreeSet<_> = entities.iter().filter(|e| matches!(e.name.as_str(), PIPE | PTG))
            .map(|e| (e.x.div_euclid(32) * 32, e.y.div_euclid(32) * 32)).collect();
        let surface = self.ctx.surface();
        let halo = PTG_REACH + 1;
        for (x, y) in cells {
            let bounds = [x - halo, y - halo, x + 31 + halo, y + 31 + halo];
            let observed = self.ctx.bridge().call("fluid_route_occupancy", json!({"surface":surface,"bounds":bounds}))?;
            if observed["surface"] != surface || observed["bounds"] != json!(bounds) {
                return Err(Error::Command("修复前无法核对实际管线占用".into()));
            }
            for row in observed.list_of("rows") {
                let tile = row["x"].as_i64().zip(row["y"].as_i64());
                if tile.and_then(|t| known.get(&t)).map(String::as_str) != row["name"].as_str()
                    || tile.is_none() || row["name"].is_null()
                {
                    return Ok(vec![json!({"state":"needs_reconciliation","obstruction":row,
                        "reason":"原管线附近出现账本外的管道，需先核对是否连接同种流体"})]);
                }
            }
        }
        self.inspect(label, entities, true)
    }
}

pub(super) fn power_layouts(ctx: &LogisticsContext) -> Result<Vec<(String, Layout)>> {
    let snapshot = ctx.snapshot().ok_or_else(|| Error::Command("需要世界账本".into()))?;
    let data = ctx.data();
    let mut layouts: Vec<(String, Layout)> = Vec::new();
    if let Some(bootstrap) = snapshot.district_data.get("bootstrap") {
        for name in ["steam", "coal-belt", "wire-bus"] {
            if let Some(raw) = bootstrap["layouts"].get(name) {
                layouts.push((format!("bootstrap:{name}"), serde_json::from_value(raw.clone())?));
            }
        }
    }
    for record in snapshot.plans.values() {
        for step in record.plan.steps.iter().filter(|s| s.status == "done"
            && super::power::is_generator_step(&s.kind))
        {
            if !step.params.contains_key("_at") { continue; }
            let layout = super::power::installed_layout(&step.kind, &json!(step.params), &data)?;
            layouts.push((format!("{}:{}", record.plan_id, step.id), layout));
        }
    }
    follow_ledger_belts(&mut layouts, &snapshot);
    Ok(layouts)
}

/// A plan keeps the belts it was built with; the ledger has the ones upgraded since.
fn follow_ledger_belts(layouts: &mut [(String, Layout)], snapshot: &WorldSnapshot) {
    let part = |name: &str| [is_belt(name), is_ug(name), is_splitter(name)].iter().position(|&kind| kind);
    let belts: HashMap<_, _> = snapshot.assets.assets.values()
        .filter(|a| a.owner == "ai" && part(&a.name).is_some())
        .map(|a| ((a.x, a.y), a.name.as_str())).collect();
    for entity in layouts.iter_mut().flat_map(|(_, layout)| &mut layout.entities) {
        let Some(kind) = part(&entity.name) else { continue };
        if let Some(name) = belts.get(&entity.tile()).filter(|name| part(name) == Some(kind)) {
            entity.name = name.to_string();
        }
    }
}

pub(super) fn fluid_layouts(ctx: &LogisticsContext, district: &str) -> Result<Vec<(String, Vec<Entity>)>> {
    let supply = crate::logistics::mining::Supplier::new(ctx.with_district(district))?;
    let mut out: Vec<_> = supply.recs.values().filter(|record| record.fluid.is_some())
        .map(|record| (record.id.clone(), record.entities.clone())).collect();
    let (stages, owned_poles, standing) = ctx.with_snap(|snap| {
        let standing: HashSet<_> = snap.asset_ledger().standing_pipes().into_iter()
            .map(|(tile, module)| (tile, module.to_string())).collect();
        let owned_poles = snap.assets.assets.values().filter(|asset| {
            asset.owner == "ai" && asset.district_id == district && asset.name == "small-electric-pole"
        }).fold(HashMap::<String, Vec<Entity>>::new(), |mut groups, asset| {
            groups.entry(asset.module_id.clone()).or_default().push(
                Entity::new(&asset.name, asset.x, asset.y, asset.w, asset.h, N).role("power")
            );
            groups
        });
        let stages = snap.plans.values().filter(|record| record.plan.district_id == district)
            .flat_map(|record| record.plan.steps.iter().filter(|step| step.status == "done")
                .filter_map(move |step| Some((format!("{}:{}", record.plan_id, step.id),
                    step.params.get("_chemical_topology")?.clone()))))
            .collect::<Vec<_>>();
        (stages, owned_poles, standing)
    }).unwrap_or_default();
    for (label, stage) in stages {
        let mut entities: Vec<Entity> = serde_json::from_value(stage["added"].clone())?;
        entities.retain(|pipe| standing.contains(&(pipe.tile(), label.clone())));
        if let Some(power) = stage.get("power_extension") {
            entities.extend(serde_json::from_value::<Vec<Entity>>(power.clone())?);
        }
        for source in stage.list_of("supplied") {
            entities.push(serde_json::from_value(source["machine"].clone())?);
            if source["pole"].is_object() {
                entities.push(serde_json::from_value(source["pole"].clone())?);
            }
        }
        if !stage["power_extension"].is_array() {
            let occupied: HashSet<_> = entities.iter().map(Entity::tile).collect();
            entities.extend(owned_poles.get(&label).into_iter().flatten().filter(|e| !occupied.contains(&e.tile())).cloned());
        }
        out.push((label, entities));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::bus_layout::{Lane, TapRec};
    use crate::world::{AssetRecord, CorridorLease, DistrictLease, ExternalPort};
    use indexmap::IndexMap;

    #[test]
    fn power_station_layouts_follow_belts_upgraded_since_they_were_planned() {
        let mut snap = WorldSnapshot::default();
        for (name, x, owner) in [("fast-transport-belt", 0, "ai"), ("fast-underground-belt", 1, "ai"), ("fast-transport-belt", 2, "player")] {
            let row: AssetRecord = serde_json::from_value(json!({"asset_id":format!("b{x}"),"name":name,"x":x,"y":287,"owner":owner})).unwrap();
            snap.assets.assets.insert(row.asset_id.clone(), row);
        }
        let entities = ["transport-belt", "transport-belt", "transport-belt", "transport-belt"].iter().enumerate()
            .map(|(x, name)| Entity::new(name, x as i64, 287, 1, 1, E)).collect();
        let mut layouts = vec![("p9:s1-power".to_string(), Layout { entities, ..Default::default() })];
        follow_ledger_belts(&mut layouts, &snap);
        let names: Vec<_> = layouts[0].1.entities.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["fast-transport-belt", "transport-belt", "transport-belt", "transport-belt"]);
    }

    #[test]
    fn lane_follow_up_converts_errors_into_structured_rows() {
        let ok_rows = lane_follow_up("feed_lanes", Ok(vec![json!({"connected": true})])).unwrap();
        assert_eq!(ok_rows, vec![json!({"connected": true})]);

        let err_rows = lane_follow_up("restore_lane_links", Err(Error::Command("路线受阻".into()))).unwrap();
        assert_eq!(err_rows.len(), 1);
        assert_eq!(err_rows[0]["action"], "restore_lane_links");
        assert_eq!(err_rows[0]["connected"], false);
        assert_eq!(err_rows[0]["reason"], "路线受阻");
    }

    #[test]
    fn recorded_lane_links_requires_owned_cross_district_belt_assets() {
        let mut snap = WorldSnapshot::default();
        let mut bus = BusState::new(10, 40);
        bus.lanes.push(Lane {
            item: "chemical-science-pack".into(),
            index: 0,
            supply: 0.0,
            demand: 1.0,
            from_west: true,
            fc: 10,
            key: None,
            to_end: false,
            quota: false,
        });
        bus.taps.push(TapRec {
            lane: 0,
            x: 15,
            module: "m1".into(),
            port: "in".into(),
            rate: 1.0,
            share_output: false,
        });
        let row = bus.geom().lane_row(0);
        let goal = (9, row);
        let connector = "cor:belt:xlane:bus-a:0>bus-b:0".to_string();
        snap.district_data
            .insert("bus-b".into(), json!({"bus_state": bus}));
        snap.spatial.districts.insert(
            "bus-b".into(),
            DistrictLease {
                district_id: "bus-b".into(),
                kind: "bus".into(),
                bounds: crate::core::BoxI::new(0, row - 10, 60, row + 20),
                ports: vec![ExternalPort {
                    port_id: "dist:bus-b:in:0".into(),
                    district_id: "bus-b".into(),
                    kind: "belt".into(),
                    direction: "E".into(),
                    flow: "in".into(),
                    resource: "chemical-science-pack".into(),
                    tile: goal,
                    edge: "west".into(),
                    rate: 1.0,
                    connected_by: Some(connector.clone()),
                    metadata: json!({"from_west": true, "lane_index": 0})
                        .as_object()
                        .unwrap()
                        .clone(),
                }],
                allow_internal_traversal: true,
                metadata: serde_json::Map::new(),
            },
        );
        snap.spatial.corridors.insert(
            connector.clone(),
            CorridorLease {
                corridor_id: connector.clone(),
                kind: "belt_trunk".into(),
                boxes: vec![crate::core::BoxI::new(goal.0, row, 11, row + 1)],
                metadata: json!({"district_id": "bus-b"})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        );
        let e0 = Entity::new("fast-transport-belt", goal.0, row, 1, 1, E);
        let e1 = Entity::new("fast-transport-belt", 10, row, 1, 1, E);
        let rec = SupplyRec {
            id: "xlane:bus-a:0>bus-b:0".into(),
            items: vec!["chemical-science-pack".into()],
            target: goal,
            d: E,
            entities: vec![e0.clone(), e1.clone()],
            job: Some(688),
            mines: vec![],
            feeds: IndexMap::new(),
            fluid: None,
        };
        snap.district_data.insert(
            "_logistics_supply:bus-b".into(),
            json!({"xlane:bus-a:0>bus-b:0": rec}),
        );
        // 缺少资产产权记录时不予重建
        assert!(recorded_lane_links(&snap, Some("bus-b")).is_empty());

        for e in [&e0, &e1] {
            let id = format!("ai:{}:{}:{}", e.name, e.x, e.y);
            snap.assets.assets.insert(
                id.clone(),
                AssetRecord {
                    asset_id: id,
                    owner: "ai".into(),
                    district_id: "bus-b".into(),
                    module_id: "xlane:bus-a:0>bus-b:0".into(),
                    name: e.name.clone(),
                    x: e.x,
                    y: e.y,
                    w: e.w,
                    h: e.h,
                    tier: String::new(),
                    modules: vec![],
                    meter_config: None,
                    tap_authorized: false,
                },
            );
        }
        let found = recorded_lane_links(&snap, Some("bus-b"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "xlane:bus-a:0>bus-b:0");
        assert!(recorded_lane_links(&snap, Some("bus-other")).is_empty());
    }

    #[test]
    fn reconcile_bus_gaps_recovers_single_lane_gaps_when_trunk_gaps_empty() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc, RwLock,
        };

        struct LaneGapMockBridge {
            y1: i64,
            replaced: AtomicBool,
        }

        impl crate::core::Bridge for LaneGapMockBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 1})),
                    "set_config" | "export_prototypes" => Ok(json!({})),
                    "read_map_tags" => Ok(json!({"tags": []})),
                    "job_status" => {
                        if args.get("id").is_some() {
                            Ok(json!({"id": 42, "state": "done"}))
                        } else {
                            Ok(json!([]))
                        }
                    }
                    "scan_area" => {
                        let y = self.y1 as f64 + 0.5;
                        let belts = if self.replaced.load(Ordering::SeqCst) {
                            json!([
                                {"name": "underground-belt", "ai": true, "x": 13.5, "y": y, "dir": E, "ug": "input"},
                                {"name": "underground-belt", "ai": true, "x": 16.5, "y": y, "dir": E, "ug": "output"}
                            ])
                        } else {
                            json!([
                                {"name": "transport-belt", "ai": true, "x": 13.5, "y": y, "dir": E},
                                {"name": "transport-belt", "ai": true, "x": 14.5, "y": y, "dir": E},
                                {"name": "transport-belt", "ai": true, "x": 15.5, "y": y, "dir": E},
                                {"name": "transport-belt", "ai": true, "x": 16.5, "y": y, "dir": E}
                            ])
                        };
                        Ok(json!({"belts": belts}))
                    }
                    "check_placement" => {
                        let ents = args["entities"].as_array().map_or(0, Vec::len);
                        let replaced = self.replaced.load(Ordering::SeqCst);
                        let wants_ug = args["entities"]
                            .as_array()
                            .is_some_and(|arr| arr.iter().all(|e| e["n"] == "underground-belt"));
                        let exists = if (replaced && wants_ug) || (!replaced && !wants_ug) {
                            ents
                        } else {
                            0
                        };
                        Ok(json!({"preflight": {"exists": exists}}))
                    }
                    "build" => {
                        self.replaced.store(true, Ordering::SeqCst);
                        Ok(json!({"accepted": true, "job": 42}))
                    }
                    other => Err(Error::Command(format!("unexpected repair mock call: {other}"))),
                }
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "fai-repair-lane-gap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let data = crate::rules::gamedata::bundled_space_age();
        let mut bus = BusManager::create(
            10,
            40,
            &["iron-plate".into(), "copper-plate".into()],
            "transport-belt",
            4,
            4,
            "small-electric-pole",
            &IndexMap::new(),
            data.clone(),
            false,
        )
        .unwrap();
        bus.state.end_x = 24;
        bus.state.lane_gaps.insert(1, vec![(14, 15)]);
        assert!(bus.state.gaps.is_empty());

        let y1 = bus.state.geom().lane_row(1);
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let flat_assets: Vec<Entity> = (13..=16)
            .map(|x| Entity::new("transport-belt", x, y1, 1, 1, E))
            .collect();
        let mut init_tx = WorldTransaction::new("seed-lane-gap-flat-belts");
        init_tx.upsert_assets =
            entities_to_asset_records(&entlikes(&flat_assets), "ai", "main", "bus", "bus", false);
        store.commit(&init_tx, Some("nauvis")).unwrap();

        let settings = Arc::new(RwLock::new(crate::core::Settings {
            surface: "nauvis".into(),
            ..Default::default()
        }));
        let bridge: Arc<dyn crate::core::Bridge> = Arc::new(LaneGapMockBridge {
            y1,
            replaced: AtomicBool::new(false),
        });
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(data),
            Some(crate::rules::TechState::default()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store.clone()), None, None);
        let layout = bus.full_layout().unwrap();
        let recorded = RecordedLayout::new(&ctx, "instant").unwrap();
        let restored = recorded.reconcile_bus_gaps("main", &bus, &layout).unwrap();

        assert_eq!(restored.len(), 1, "{restored:?}");
        assert_eq!(restored[0]["row"], json!(y1));
        assert_eq!(restored[0]["gap"], json!([14, 15]));
        assert_eq!(restored[0]["state"], json!("done"));
        let snap = store.snapshot(Some("nauvis")).unwrap();
        let remaining_ug: Vec<_> = snap
            .assets
            .assets
            .values()
            .filter(|a| a.y == y1 && a.name == "underground-belt")
            .map(|a| a.x)
            .collect();
        assert_eq!(remaining_ug.len(), 2);
        assert!(remaining_ug.contains(&13) && remaining_ug.contains(&16));
        assert!(!snap
            .assets
            .assets
            .values()
            .any(|a| a.y == y1 && a.name == "transport-belt"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
