use super::{district, placement::Proposal, plan_run, planning};
use crate::core::{taskctl, BuildMode, Error, Json, JsonExt, Result, Tile};
use crate::geometry::{
    bus_layout::{BusManager, ModuleRec},
    module_fit,
    templates::base::Entity,
    upgrade_math::{self, UPGRADE_KINDS},
};
use crate::logistics::{mining::Supplier, LogisticsContext};
use crate::rules::{gamedata::GameData, tech::TechState};
use crate::world::{ledgers::json_entities_to_asset_records, AssetRecord, Plan, PlanStep, WorldTransaction};
use indexmap::IndexMap;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::{Duration, Instant};

pub(crate) const ACTIONS: &[&str] = &[
    "upgrade_research", "plan_upgrade", "upgrade_factory", "plan_modules", "fill_modules",
    "plan_beacons", "add_beacons", "add_gas_sink", "add_meters", "electrify_smelting",
];

pub(crate) fn run(ctx: &LogisticsContext, action: &str, spec: &Json, wait: bool) -> Result<Json> {
    ctx.perception.ensure_live()?;
    ctx.perception.refresh_game_data()?;
    let surface = ctx.surface();
    let store = district::store(ctx)?;
    let _lock = store.lock_game_mutation(Some(&surface))?;
    if action == "add_meters" {
        return super::meters::run_locked(ctx, spec, wait);
    }
    if matches!(action,"plan_beacons"|"add_beacons") {
        return super::retrofits::beacons(ctx,spec,action == "add_beacons",wait);
    }
    if action == "add_gas_sink" {
        return super::gas_sink::run_locked(ctx,spec,wait);
    }
    if action == "electrify_smelting" {
        return super::electrify::run_locked(ctx, spec, wait);
    }
    if action == "upgrade_research" {
        return research(ctx, spec["apply"] == true);
    }
    let existing = store.plans(Some(&surface))?;
    let apply = matches!(action,"upgrade_factory"|"fill_modules");
    if apply {
        if let Some(pending) = existing.values().find(|record| {
            record.product == action && record.plan.district_id == ctx.active_district_id()
                && record.status != "done" && record.plan.steps.first()
                    .and_then(|step| step.params.get("_evolution_request")) == Some(spec)
        }) {
            return run_evolution(ctx, pending.plan.brief(), spec, wait);
        }
    }
    let mut plan = planning::new_plan(ctx, action, 0.0, &existing);
    let mut report = if matches!(action,"plan_upgrade"|"upgrade_factory") {
        upgrade(ctx, spec, &mut plan)?
    } else {
        modules(ctx, spec, &mut plan)?
    };
    if plan.steps.is_empty() {
        report["nothing"] = json!(true);
        return Ok(report);
    }
    if apply {
        plan.steps[0].params.insert("_evolution_request".into(), spec.clone());
    }
    let mut brief = planning::persist(ctx, plan)?;
    brief.as_object_mut().unwrap().extend(report.as_object_mut().unwrap().clone());
    if apply { run_evolution(ctx, brief, spec, wait) } else { Ok(brief) }
}

fn run_evolution(ctx: &LogisticsContext, brief: Json, spec: &Json, wait: bool) -> Result<Json> {
    let id = brief["id"].as_str().expect("persisted evolution plan");
    let run = plan_run::run_locked(ctx, plan_run::record(ctx, id)?, plan_run::Options {
        mode: spec["build_mode"].as_str().and_then(BuildMode::parse), max_steps: 20, wait, timeout: 600.0,
    })?;
    let mut result = json!({"plan":brief,"run":run});
    for key in ["ok","in_progress","left"] {
        if let Some(value) = run.get(key) { result[key] = value.clone(); }
    }
    Ok(result)
}

fn research(ctx: &LogisticsContext, apply: bool) -> Result<Json> {
    let suggestions = ctx.tech().upgrade_suggestions(&ctx.data());
    let mut queued = Vec::new();
    if apply {
        let bridge = ctx.bridge();
        let research = bridge.call("research_status", json!({}))?;
        let mut known: BTreeSet<_> = research.list_of("queue").iter().filter_map(Json::as_str).collect();
        let tech = ctx.tech();
        for suggestion in &suggestions {
            for name in suggestion.list_of("path").iter().filter_map(Json::as_str) {
                if tech.techs.get(name).is_some_and(|t| !t.researched && t.trigger.is_none()) && known.insert(name) {
                    bridge.call("set_research", json!({"tech":name,"mode":"append","best_effort":true}))?;
                    queued.push(name);
                }
            }
        }
    }
    Ok(json!({"suggest":suggestions,"queued":queued}))
}

fn current(ctx: &LogisticsContext) -> Result<Vec<Entity>> {
    let bus = ctx.bus_state(None).ok_or_else(|| Error::Command("请先初始化工业区总线".into()))?;
    let map = bus.tier_map.clone();
    let mut entities = BusManager::new(bus, ctx.data()).full_layout()?.entities;
    entities.extend(upgrade_math::retier(&Supplier::new(ctx.clone())?.built_entities(), &map));
    let known: HashSet<_> = entities.iter().map(Entity::tile).collect();
    let data = ctx.data();
    let district = ctx.active_district_id();
    entities.extend(district::store(ctx)?.with_snapshot(Some(&ctx.surface()), |snap| {
        snap.assets.assets.values().filter(|a| a.district_id == district)
            .filter_map(|asset| ledger_belt(asset, &known, &data)).collect::<Vec<_>>()
    })?);
    Ok(entities)
}

/// A belt that only the ledger knows: the coal feeds of power stations and of the first
/// base belong to neither the bus nor a mine. The game keeps the heading of what it
/// replaces, so the tile and the name are enough to upgrade one.
fn ledger_belt(asset: &AssetRecord, known: &HashSet<Tile>, data: &GameData) -> Option<Entity> {
    (asset.owner == "ai" && upgrade_math::kind_of(&asset.name, data) == "belt" && !known.contains(&(asset.x, asset.y)))
        .then(|| Entity::new(&asset.name, asset.x, asset.y, asset.w, asset.h, 0))
}

fn upgrade(ctx: &LogisticsContext, spec: &Json, plan: &mut Plan) -> Result<Json> {
    let data = ctx.data();
    let requested: Vec<_> = spec.list_of("kinds").iter().filter_map(Json::as_str).collect();
    let kinds = if requested.is_empty() { &UPGRADE_KINDS[..] } else { &requested };
    let map = upgrade_math::tier_map(&ctx.tech(), &data, kinds);
    let pairs = upgrade_math::upgrade_items(&current(ctx)?, &map);
    let best: BTreeMap<_,_> = kinds.iter().map(|k| (*k,upgrade_math::best_upgrade_tier(k,&ctx.tech(),&data))).collect();
    let electrify = ctx.bus_state(None).and_then(|bus| burner_smelting(&bus.modules, &ctx.tech(), &data));
    if pairs.is_empty() {
        let suggestions = ctx.tech().upgrade_suggestions(&data);
        let mut out = json!({"best":best,"suggest":suggestions,"reason":"没有可升档的 AI 建筑"});
        if let Some(e) = electrify { out["electrify"] = e; }
        return Ok(out);
    }
    let summary = upgrade_math::summarize(&pairs,&data);
    let specs: Vec<_> = pairs.iter().map(|(old,new)| {
        let mut value = new.to_spec();
        value["up"] = json!(old.name);
        value
    }).collect();
    plan.tiers = serde_json::from_value(json!(best))?;
    let mut owners=std::collections::HashMap::new();
    let supplier=Supplier::new(ctx.clone())?;
    for (i,r) in supplier.recs.values().enumerate() {
        if r.entities.iter().any(|e|e.role=="trunk-splitter") {
            for e in r.entities.iter().filter(|e|upgrade_math::kind_of(&e.name,&data)=="belt") {
                owners.insert(e.tile(), i);
            }
        }
    }
    let groups=upgrade_math::upgrade_batches(&pairs,&owners,4000);
    if groups.iter().any(|g|g.len()>4000) {
        return Err(Error::Command("共用矿线超过单批 4000 个升级实体，无法保证整段同步升级".into()));
    }
    let batches=groups.iter().map(|g|g.iter().map(|&i|specs[i].clone()).collect()).collect();
    add_steps(plan,"upgrade",batches,summary["delta_kw"].as_f64().unwrap_or_default(),Some(&map))?;
    let mut out = json!({"upgrade":summary["groups"],"delta_mw":plan.power_kw / 1000.0});
    if let Some(e) = electrify { out["electrify"] = e; }
    Ok(out)
}

/// Burner smelting lines that could run on electric furnaces once those are researched.
/// An electric furnace is 3x3 where stone and steel furnaces are 2x2, so the tier swap above
/// cannot change them in place; this tells the agent which lines still burn coal and what
/// power the electric equivalent would need.
fn burner_smelting(modules: &[ModuleRec], tech: &TechState, data: &GameData) -> Option<Json> {
    const ELECTRIC: &str = "electric-furnace";
    let electric = data.machine_of(ELECTRIC)?;
    if !tech.entity_enabled(ELECTRIC, data) {
        return None;
    }
    let per_w = electric.power_w.unwrap_or_default();
    let mut rows = Vec::new();
    let mut furnaces_total = 0i64;
    for rec in modules {
        let burners = rec.entities.iter()
            .filter(|e| data.machine_of(&e.name).is_some_and(|m| m.energy == "burner" && e.name.contains("furnace")))
            .count() as i64;
        if burners == 0 {
            continue;
        }
        let product = rec.name.strip_prefix("smelting:").unwrap_or(&rec.name);
        let coal = rec.info.get("fuel_per_s").and_then(Json::as_f64).unwrap_or_default();
        rows.push(json!([rec.id, product, burners, (coal * 100.0).round() / 100.0]));
        furnaces_total += burners;
    }
    if rows.is_empty() {
        return None;
    }
    Some(json!({
        "lines": rows,
        "columns": ["module", "product", "burner_furnaces", "coal_per_s"],
        "electric_mw": (furnaces_total as f64 * per_w / 1e6 * 100.0).round() / 100.0,
        "note": "这些冶炼线还在烧煤。用 evolve_factory(action='electrify_smelting', spec={'module_id': ...}) 原地改建成单列电炉（apply=false 先预览）：车道和其他产线不动，没人分料的旧矿和煤带一起拆掉，再给新进料口建矿；电力余量要够这批电炉",
    }))
}

fn modules(ctx: &LogisticsContext, spec: &Json, plan: &mut Plan) -> Result<Json> {
    let data = ctx.data();
    let tech = ctx.tech();
    let mut available: Vec<_> = data.modules.keys().filter(|m| tech.recipe_enabled(m)).cloned().collect();
    available.sort();
    if available.is_empty() { return Ok(json!({"reason":"尚未解锁插件配方"})); }
    let bridge = ctx.bridge();
    let mut samples = Vec::new();
    for i in 0..spec["samples"].as_u64().unwrap() {
        if i != 0 {
            let stop = Instant::now() + Duration::from_secs_f64(spec["interval_s"].as_f64().unwrap());
            while Instant::now() < stop {
                taskctl::checkpoint()?;
                std::thread::sleep(stop.saturating_duration_since(Instant::now()).min(Duration::from_millis(200)));
            }
        }
        samples.push(bridge.call("module_targets",json!({"surface":ctx.surface()}))?.list_of("targets").to_vec());
    }
    let mut groups = module_fit::group_targets(&samples);
    let items: BTreeSet<_> = groups.values().filter_map(|g| data.recipes.get(g.get("recipe")?.as_str()?))
        .flat_map(|r| r.ingredients.iter().chain(&r.products).map(|i| i.name.as_str())).collect();
    if !items.is_empty() {
        let flow = bridge.call("production",json!({"surface":ctx.surface(),"items":items,"precision":"ten_minutes"}))?;
        let stat = |stat: &str| -> IndexMap<String,f64> {
            items.iter().map(|&item| (item.into(),flow[item][stat].as_f64().unwrap_or_default())).collect()
        };
        module_fit::flow_limits(&mut groups, &data, &stat("made"), &stat("used"));
    }
    let mut report = BTreeMap::new();
    let mut specs = Vec::new();
    let mut kw = 0.0;
    for (key,g) in groups {
        let group = Json::Object(g);
        let recipes = spec.list_of("recipes");
        if !recipes.is_empty() && !recipes.iter().any(|r| r == &group["key"] || r == &group["recipe"]) { continue; }
        let row = module_fit::decide(group.as_object().unwrap(), &data, spec["policy"].as_str().unwrap(), &available)?;
        kw += row["delta_w"].as_f64().unwrap_or_default() / 1000.0;
        if !row.list_of("want").is_empty() {
            specs.extend(group.list_of("ents").iter().map(|e| json!({"n":e["n"],"x":e["x"],"y":e["y"],"mo":row["want"],"fill":true})));
        }
        report.insert(key,row);
    }
    add_steps(plan,"modules",specs.chunks(4000).map(|s|s.to_vec()).collect(),kw,None)?;
    Ok(json!({"groups":report,"available":available,"delta_mw":kw / 1000.0}))
}

fn add_steps(plan: &mut Plan, kind: &str, batches: Vec<Vec<Json>>, kw: f64, map: Option<&IndexMap<String,String>>) -> Result<()> {
    let total = batches.iter().map(Vec::len).sum::<usize>();
    for (i,batch) in batches.iter().enumerate() {
        let mut step = PlanStep::new(&format!("s{}-{kind}",i+1),kind,
            &format!("{} {} 个实体",if kind == "upgrade" { "升级" } else { "补装插件" },batch.len()));
        for entity in batch {
            if entity["fill"] != true {
                *step.bom.entry(entity["n"].as_str().unwrap().into()).or_default() += 1;
            }
            for m in entity.list_of("mo").iter().filter_map(Json::as_str) {
                *step.bom.entry(m.into()).or_default() += 1;
            }
        }
        for (name,n) in &step.bom { *plan.bom.entry(name.clone()).or_default() += n; }
        step.entities = batch.len() as i64;
        step.power_kw = kw * batch.len() as f64 / total as f64;
        step.params.insert("entities".into(), json!(batch));
        if i+1 == batches.len() {
            if let Some(map) = map { step.params.insert("map".into(),serde_json::to_value(map)?); }
        }
        if let Some(prev) = plan.steps.last() { step.needs.push(prev.id.clone()); }
        plan.steps.push(step);
    }
    plan.power_kw = kw;
    Ok(())
}

pub(super) fn placement(ctx: &LogisticsContext, step: &PlanStep, label: &str, mode: &str) -> Result<Proposal> {
    let params = json!(step.params);
    let map: IndexMap<String,String> = if params["map"].is_null() { IndexMap::new() } else { serde_json::from_value(params["map"].clone())? };
    let entities = if params["entities"].is_null() && step.kind == "upgrade" {
        upgrade_math::upgrade_items(&current(ctx)?, &map).into_iter().map(|(old,new)| {
            let mut value = new.to_spec();
            value["up"] = json!(old.name);
            value
        }).collect()
    } else { params.list_of("entities").to_vec() };
    let mut delta = WorldTransaction::new(label);
    let district = ctx.active_district_id();
    let surface = ctx.surface();
    let store = district::store(ctx)?;
    let budget = ctx.perception.power_budget(None);
    if step.power_kw > 0.0 && mode != "ghost" {
        let cap = upgrade_math::power_capacity_w(&budget,&ctx.data(),Some(&surface));
        let use_w = budget["use_w"].as_f64().unwrap_or_default();
        if (cap * upgrade_math::POWER_HEADROOM - use_w) < 1000.0 * step.power_kw {
            return Err(Error::Command(format!("演进需要额外 {:.1} kW 电力，请先补足电网容量",step.power_kw)));
        }
    }
    ctx.zones()?;
    let new_assets = json_entities_to_asset_records(&entities,"ai",&district,label);
    store.with_snapshot(Some(&surface), |snap| -> Result<()> {
        let current = &snap.assets.assets;
        let ledger = snap.asset_ledger();
        for mut asset in new_assets {
            let tiles = asset.tiles();
            let overlaps = ledger.ai_asset_ids_at_tiles(&tiles);
            let old = overlaps.iter().filter_map(|id| current.get(id)).find(|e|
                e.x == asset.x && e.y == asset.y && e.w == asset.w && e.h == asset.h && e.district_id == district);
            if let Some(old) = old {
                if mode != "ghost" {
                    asset.district_id = old.district_id.clone();
                    asset.module_id = old.module_id.clone();
                    if step.kind == "modules" {
                        asset.asset_id = old.asset_id.clone();
                        asset.meter_config = old.meter_config.clone();
                    } else {
                        asset.modules = old.modules.clone();
                        asset.meter_config = old.meter_config.clone();
                        delta.remove_assets.push(old.asset_id.clone());
                    }
                    delta.upsert_assets.push(asset);
                }
            }
            delta.mutate_tiles.extend(tiles);
        }
        ledger.assert_ai_ownership_only(&delta.remove_assets,&delta.mutate_tiles,
            &snap.spatial.human_tiles,&snap.spatial.no_ai_boxes,snap.spatial.human_margin,&Default::default())
    })??;
    if !map.is_empty() && mode != "ghost" {
        let mut bus = BusManager::new(ctx.bus_state(None).ok_or_else(|| Error::Command("请先初始化工业区总线".into()))?,ctx.data());
        bus.state.tier_map = upgrade_math::compose(&bus.state.tier_map,&map);
        district::bus_delta(ctx,&bus,district::lease(ctx,&bus,None)?,&mut delta)?;
    }
    let request = json!({"entities":entities,"remove_ai":[],"mode":mode,"surface":surface,"label":label,"atomic":true});
    Ok(Proposal { step:step.clone(),delta,request })
}

#[cfg(test)]
mod burner_smelting_tests {
    use super::*;

    fn module(id: &str, name: &str, furnace: &str, n: i64, fuel: f64) -> ModuleRec {
        let entities = (0..n).map(|i| Entity::new(furnace, 0, 2 * i, 2, 2, 0)).collect();
        ModuleRec {
            id: id.into(), name: name.into(), kind: "smelting".into(), x: 0, y: 0, width: 11, height: 2 * n,
            entities, ports: vec![], external: vec![], warnings: vec![],
            info: json!({"kind": "smelting", "fuel_per_s": fuel}).as_object().unwrap().clone(),
        }
    }

    #[test]
    fn upgrade_covers_the_entire_trunk_including_its_splits_and_tunnels() {
        let data = crate::rules::gamedata::bundled_space_age();
        let map = upgrade_math::tier_map(&TechState::everything(), &data, &["belt"]);
        let mut trunk: Vec<_> = (0..14).map(|x| Entity::new("transport-belt",x,5,1,1,4)).collect();
        for x in [3,11] {
            trunk[x]=Entity::new("splitter", x as i64,5,1,2,4).role("trunk-splitter");
        }
        for (x,ug) in [(6,"input"),(7,"output")] {
            trunk[x].name="underground-belt".into();
            trunk[x].ug=Some(ug.into());
        }
        let pairs = upgrade_math::upgrade_items(&trunk,&map);
        assert_eq!(pairs.len(),trunk.len());
        let owners=trunk.iter().map(|e|(e.tile(),7)).collect();
        let mut all=pairs.clone();
        all.insert(0,(Entity::new("transport-belt",-1,5,1,1,4),pairs[0].1.clone()));
        let batches=upgrade_math::upgrade_batches(&all,&owners,trunk.len());
        assert_eq!(batches[0],(1..=trunk.len()).collect::<Vec<_>>());
        assert_eq!(batches[1],[0]);
        let best=&map["transport-belt"];
        let names=[best.clone(),data.underground_for(best).unwrap(),data.splitter_for(best).unwrap()];
        assert!(pairs.iter().all(|(a,b)| a.tile()==b.tile() && names.contains(&b.name)));
        assert_eq!(pairs.iter().filter(|(_,b)| b.name==names[2]).count(),2);
    }

    #[test]
    fn belts_only_the_ledger_knows_are_upgraded_with_the_rest() {
        let data = crate::rules::gamedata::bundled_space_age();
        let row = |name: &str, x: i64, owner: &str| -> AssetRecord {
            serde_json::from_value(json!({"asset_id":format!("{name}:{x}"),"name":name,"x":x,"y":287,"owner":owner,"module_id":"p9:s1-power"})).unwrap()
        };
        let known = HashSet::from([(-323, 287)]);
        let rows = [row("transport-belt", -324, "ai"), row("transport-belt", -323, "ai"), row("underground-belt", -322, "ai"),
            row("transport-belt", -321, "player"), row("boiler", -320, "ai"), row("inserter", -319, "ai")];
        let found: Vec<_> = rows.iter().filter_map(|a| ledger_belt(a, &known, &data)).collect();
        assert_eq!(found.iter().map(Entity::tile).collect::<Vec<_>>(), [(-324, 287), (-322, 287)]);
        let map = upgrade_math::tier_map(&TechState::everything(), &data, &["belt"]);
        assert_eq!(upgrade_math::upgrade_items(&found, &map).len(), 2);
    }

    #[test]
    fn burner_lines_are_listed_once_electric_furnaces_are_researched() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mods = vec![
            module("m1", "smelting:iron-plate", "stone-furnace", 6, 0.54),
            module("m2", "smelting:copper-plate", "electric-furnace", 4, 0.0),
            module("m3", "smelting:steel-plate", "steel-furnace", 2, 0.18),
        ];
        let report = burner_smelting(&mods, &TechState::everything(), &data).expect("burner lines");
        let lines = report["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], json!(["m1", "iron-plate", 6, 0.54]));
        assert_eq!(lines[1], json!(["m3", "steel-plate", 2, 0.18]));
        let per_w = data.machine_of("electric-furnace").unwrap().power_w.unwrap();
        assert!((report["electric_mw"].as_f64().unwrap() - 8.0 * per_w / 1e6).abs() < 0.01);
        assert!(burner_smelting(&mods, &TechState::default(), &data).is_none());
        assert!(burner_smelting(&mods[1..2], &TechState::everything(), &data).is_none());
    }
}
