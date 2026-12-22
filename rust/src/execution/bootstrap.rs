//! Nauvis burner start and handoff to the regular construction planner.
use super::{character::{self, point, read_point, Character, Point, Stock}, district};
use crate::core::{taskctl, BuildMode, Error, Json, JsonExt, Result, Tile};
use crate::geometry::{
    routers::belt_router::Router,
    templates::{base::{Entity, Layout, Port, E, N, S, W}, production::{self, Steam, Tiers}},
};
use crate::logistics::{base::{entlikes, is_tile_in_boxes, pump_tile_ok}, LogisticsContext};
use crate::perception::scanner::{is_free_ch, is_site_free_ch};
use crate::rules::GameData;
use crate::world::{entities_to_asset_records, WorldTransaction};
use serde_json::json;
use std::collections::HashSet;
use std::time::Duration;

const BELT: &str = "transport-belt";
const DRILL: &str = "burner-mining-drill";
const FURNACE: &str = "stone-furnace";
const ARM: &str = "burner-inserter";
const POLE: &str = "small-electric-pole";
const WORKSHOP: &[&str] = &[
    "copper-cable", "iron-gear-wheel", "electronic-circuit", "transport-belt", "inserter",
    "fast-inserter", "underground-belt", "electric-mining-drill", "small-electric-pole",
    "stone-furnace", "assembling-machine-1", "iron-gear-wheel#2", "transport-belt#2",
];

struct Starter<'a> {
    worker: Character<'a>,
    state: Json,
    mode: BuildMode,
    free: bool,
}

pub(crate) fn power(ctx: &LogisticsContext, boilers: i64) -> Result<Json> {
    ctx.perception.ensure_live()?;
    let surface = ctx.surface();
    if crate::rules::surface_ctx::canonical_planet(&surface) != "nauvis" {
        return Err(Error::Command("燃烧时代开局需要 Nauvis 的煤、铁、铜和水".into()));
    }
    let _lock = district::store(ctx)?.lock_game_mutation(Some(&surface))?;
    let mut starter = Starter::new(ctx)?;
    starter.worker.ctx.bridge().call("set_config", json!({
        "auto_craft":true,"auto_supply":true,"auto_refuel":false
    }))?;
    starter.worker.command("spawn", json!({"surface":surface,"name":"AI 开荒工程师"}))?;
    ctx.perception.refresh_game_data()?;
    starter.power(boilers)
}

pub(crate) fn seed_workshop(ctx: &LogisticsContext, spec: &Json) -> Result<Json> {
    let surface = ctx.surface();
    let _lock = district::store(ctx)?.lock_game_mutation(Some(&surface))?;
    ctx.perception.ensure_live()?;
    let (configured, free) = ctx.perception.build_policy();
    let mode = spec["build_mode"].as_str().and_then(BuildMode::parse).unwrap_or(configured);
    if mode == BuildMode::Ghost {
        return Err(Error::Command("种子作坊需要实体施工，请选择 character 或 instant".into()));
    }
    if mode == BuildMode::Instant && configured != BuildMode::Instant {
        let cfg = ctx.bridge().call("get_config", json!({}))?;
        if cfg["allow_cheats"] != true {
            return Err(Error::Command("游戏尚未打开直接建造许可".into()));
        }
    }
    let mut starter = Starter::new(ctx)?;
    if mode == BuildMode::Character {
        starter.worker.command("spawn", json!({"surface":surface,"name":"AI 开荒工程师"}))?;
    }
    let result = starter.seed(mode, free)?;
    if mode == BuildMode::Character {
        ctx.bridge().call("set_config", json!({"auto_craft":false}))?;
    }
    Ok(result)
}

pub(crate) fn red_science(ctx: &LogisticsContext, spec: &Json) -> Result<Json> {
    let phase_a = power(ctx, spec["boilers"].as_i64().unwrap())?;
    if phase_a["ok"] != true {
        return Ok(json!({"ok":false,"stage":"power","phase_a":phase_a}));
    }
    let surface = ctx.surface();
    let store = district::store(ctx)?;
    let t0 = ctx.bridge().call("ping", json!({}))?["tick"].as_i64().unwrap();
    let mut starter = Starter::new(ctx)?;
    {
        let _lock = store.lock_game_mutation(Some(&surface))?;
        starter.early_research()?;
        starter.workshop()?;
    }
    if spec["prepare_only"] == true {
        return Ok(json!({"ok":true,"stage":"workshop","phase_a":phase_a}));
    }
    const RED: &str = "automation-science-pack";
    let rate = spec["target_rate"].as_f64().unwrap();
    let labs = spec["target_labs"].as_i64().unwrap();
    let old = store.plans(Some(&surface))?;
    let plan = match old.values().find(|p| p.product == RED && p.status != "abandoned") {
        Some(p) => p.plan_id.clone(),
        None => super::planning::plan(ctx, "production", &json!({
            "product":RED,"form":"bus","rate":rate,"labs":labs,"mine":true,"reuse":false,"measure":false,"power":"steam"
        }))?["id"].as_str().unwrap().into(),
    };
    let owner = ctx.with_district(&super::plan_run::record(ctx, &plan)?.plan.district_id);
    loop {
        starter.worker.check_time()?;
        starter.refresh_mode();
        // Connect the first settled production module before dispatching more
        // work. Its powered mine and smelter must be able to replenish the
        // character while later assembly and lab jobs are still pending.
        if starter.state["completed"]["wire-bus"] != true {
            if let Some(bus) = owner.bus_state(None).filter(|bus| !bus.modules.is_empty()) {
                if let Some(pole) = bus.poles.first() {
                    let _lock = store.lock_game_mutation(Some(&surface))?;
                    starter.connect("wire-bus", pole.tile())?;
                }
            }
        }
        let options = super::plan_run::Options {
            mode: Some(starter.mode),
            max_steps: 1,
            wait: true,
            timeout: 600.0,
        };
        let run = super::plan_run::run(ctx, &plan, options)?;
        if run["left"].as_array().is_some_and(Vec::is_empty) { break; }
        if run["ok"] == false || run["results"].as_array().is_some_and(Vec::is_empty) {
            return Ok(json!({"ok":false,"stage":"red_science","phase_a":phase_a,"plan_id":plan,"construction":run}));
        }
    }
    let _lock = store.lock_game_mutation(Some(&surface))?;
    let bus = owner.bus_state(None).ok_or_else(|| Error::Command("红瓶总线尚未就绪".into()))?;
    let start = bus.poles.first().ok_or_else(|| Error::Command("红瓶总线缺少接电点".into()))?.tile();
    starter.connect("wire-bus", start)?;
    let bus_valid = crate::geometry::bus_layout::BusManager::new(bus.clone(), ctx.data()).validate(&bus).ok();
    let bridge = ctx.bridge();
    let asked = spec["verify_tech"].as_str().unwrap();
    let mut verified = asked.to_owned();
    if ctx.tech().researched(asked) {
        verified = ctx.tech().techs.values().find(|t| !t.researched && t.trigger.is_none()
            && t.ingredients.len() == 1 && t.ingredients.contains_key(RED)
            && t.prereqs.iter().all(|n| ctx.tech().researched(n)))
            .map(|t| t.name.clone()).unwrap_or(verified);
    }
    if !ctx.tech().researched(&verified) {
        bridge.call("set_research", json!({"tech":verified,"mode":"append","best_effort":true}))?;
    }
    let mut made: f64 = 0.0;
    let mut used: f64 = 0.0;
    for _ in 0..80 {
        starter.worker.check_time()?;
        let prod = bridge.call("production", json!({"items":[RED],"surface":surface,"precision":"one_minute"}))?;
        made = made.max(prod[RED]["made"].as_f64().unwrap_or_default());
        used = used.max(prod[RED]["used"].as_f64().unwrap_or_default());
        ctx.perception.refresh_game_data()?;
        if ctx.tech().researched(&verified) && made >= 5.0 && used > 0.0 { break; }
        std::thread::sleep(Duration::from_secs(3));
    }
    let tech_done = ctx.tech().researched(&verified);
    let recorded = super::plan_run::record(ctx, &plan)?;
    let total = recorded.plan.steps.len();
    Ok(json!({"ok":bus_valid && tech_done && made >= 5.0 && used > 0.0,"stage":"red_science","build_mode":starter.mode.as_str(),
        "allow_cheats":phase_a["allow_cheats"],"phase_a":phase_a,
        "phase_b":{"plan_id":plan,"steps_done":total,"steps_total":total,"bus_valid":bus_valid,"verify_tech":verified,
            "verify_tech_researched":tech_done,"automated_red_packs_per_min":made,"automated_red_used_per_min":used,
            "ticks_elapsed":bridge.call("ping",json!({}))?["tick"].as_i64().unwrap()-t0}}))
}

impl<'a> Starter<'a> {
    fn new(ctx: &'a LogisticsContext) -> Result<Self> {
        let (configured, free) = ctx.perception.build_policy();
        // A bootstrap needs physical tools even when the default for ordinary
        // plans is ghost. Select that mode for our jobs without changing the game.
        let mode = if configured == BuildMode::Ghost { BuildMode::Character } else { configured };
        Ok(Self {
            worker: Character::new(ctx, ctx.settings().agent_id, 3600.0),
            state: character::state(ctx)?,
            mode,
            free,
        })
    }

    fn checkpoint(&self, label: &str, entities: &[Entity]) -> Result<()> {
        let ctx = self.worker.ctx;
        let mut tx = WorldTransaction::new(format!("bootstrap:{label}"));
        tx.district_data_updates.insert(character::KEY.into(), self.state.clone());
        tx.upsert_assets = entities_to_asset_records(
            &entlikes(entities), "ai", &ctx.active_district_id(), label, label, false,
        );
        district::store(ctx)?.commit(&tx, Some(&ctx.surface()))?;
        Ok(())
    }

    fn refresh_mode(&mut self) {
        let (configured, free) = self.worker.ctx.perception.build_policy();
        self.mode = if configured == BuildMode::Ghost { BuildMode::Character } else { configured };
        self.free = free;
    }

    fn step(&mut self, tag: &str, layout: impl FnOnce(&Self) -> Result<Layout>) -> Result<Layout> {
        self.refresh_mode();
        self.step_with_mode(tag, self.mode, self.free, false, layout)
    }

    fn step_with_mode(
        &mut self, tag: &str, mode: BuildMode, free: bool, allow_hand: bool,
        layout: impl FnOnce(&Self) -> Result<Layout>,
    ) -> Result<Layout> {
        let ctx = self.worker.ctx;
        let old = &self.state["layouts"][tag];
        let layout: Layout = if old.is_null() {
            let layout = layout(self)?;
            self.state["layouts"][tag] = serde_json::to_value(&layout)?;
            self.checkpoint(tag, &[])?;
            layout
        } else {
            serde_json::from_value(old.clone())?
        };
        if layout.entities.is_empty() || self.state["completed"][tag] == true { return Ok(layout); }
        let label = format!("bootstrap:{tag}");
        let bridge = ctx.bridge();
        let all = bridge.call("job_status", json!({}))?;
        let job = crate::core::utils::lua_list(&all).iter().filter(|j| j["label"] == label)
            .max_by_key(|j| j["id"].as_i64()).filter(|j| {
                matches!(j["state"].as_str(), Some("done" | "running" | "queued" | "blocked"))
            }).cloned();
        let job = match job {
            Some(job) => job,
            None => {
                let mut bom = Stock::new();
                for e in &layout.entities {
                    *bom.entry(e.name.clone()).or_default() += 1;
                    if let Some((ammo, n)) = &e.ammo { *bom.entry(ammo.clone()).or_default() += n; }
                }
                if mode == BuildMode::Character && !free {
                    self.worker.acquire_with_hand(&self.state, &bom, allow_hand)?;
                }
                let reply = bridge.call("build", request(ctx, &layout, &label, mode))?;
                if reply["accepted"] != true {
                    return Err(Error::Command(format!("开荒施工 {tag} 被拒绝：{}", reply["conflicts"])));
                }
                json!({"id":reply["job"],"state":"queued"})
            }
        };
        let id = job["id"].as_i64().expect("Factorio job ID");
        taskctl::record(id);
        let mut job = ctx.wait_job(id, self.worker.remaining())?;
        if job["state"] == "blocked" && job["mode"] == "character" {
            job = character::resume(ctx, job, self.worker.remaining(), true)?;
        }
        if job["state"] != "done" {
            return Err(Error::Command(format!("开荒施工 {tag} 未完工：{job}")));
        }
        self.state["completed"][tag] = json!(true);
        self.checkpoint(tag, &layout.entities)?;
        Ok(layout)
    }

    fn site(&mut self, field: &str, tag: &str, layout: impl FnOnce(&Self) -> Result<Layout>) -> Result<()> {
        if self.state[field].is_null() {
            let layout = self.step(tag, layout)?;
            self.state[field] = json!(middle(&layout));
            self.checkpoint(tag, &[])?;
        }
        Ok(())
    }

    fn at(&self, key: &str) -> Point {
        read_point(&self.state[key]).expect("recorded bootstrap location")
    }

    fn power(&mut self, boilers: i64) -> Result<Json> {
        let ctx = self.worker.ctx;
        let bridge = ctx.bridge();
        let tick = || -> Result<i64> { Ok(bridge.call("ping", json!({}))?["tick"].as_i64().unwrap()) };
        let t0 = tick()?;
        let inventory = self.worker.inventory()?;
        let recorded_plant = self.state["power_sites"].get(0).unwrap_or(&self.state["layouts"]["steam"]);
        if self.state["power_done"] == true && recorded_plant.is_object() {
            let plant: Layout = serde_json::from_value(recorded_plant.clone())?;
            let live = power_result(ctx, &plant, boilers)?;
            if live["ok"] == true {
                let mut out = self.state["power_result"].clone();
                out["power"] = live["power"].clone();
                out["ok"] = json!(true);
                out["resumed"] = json!(true);
                return Ok(out);
            }
        }
        let data = ctx.data();
        let near = (0.0, 0.0);
        if !ctx.tech().researched("steam-power") || !ctx.tech().researched("electronics") {
            self.site("hand_furnaces_center", "hand-furnaces", |boot| {
                let ore = boot.worker.cluster("iron-ore", near)?;
                let mut layout = Layout::default();
                for x in [0, 2] { layout.place(&data, FURNACE, x, 0, N, "")?; }
                clear_site_mode(ctx, &layout, read_point(&ore["center"]).unwrap(), 24, boot.mode)
            })?;
            self.site("coal_loop_center", "coal-loop", |boot| {
                ore_site(&boot.worker, "coal", &coal_loop(&data)?, near, boot.mode)
            })?;
            let coal = self.at("coal_loop_center");
            self.worker.coal(&self.state, 30)?;
            self.worker.fuel(coal, 8.0, &[DRILL])?;
            self.site("iron_center", "iron-smelt", |boot| {
                ore_site(&boot.worker, "iron-ore", &burner_row(&data, FURNACE, 2)?, near, boot.mode)
            })?;
            self.site("stone_center", "stone-chests", |boot| {
                ore_site(&boot.worker, "stone", &burner_row(&data, "wooden-chest", 2)?, near, boot.mode)
            })?;
            let iron = self.at("iron_center");
            self.step("coal-extra", |boot| ore_site(&boot.worker, "coal", &coal_loop(&data)?, coal, boot.mode))?;
            self.worker.coal(&self.state, 50)?;
            self.worker.fuel(coal, 22.0, &[DRILL])?;
            self.site("copper_center", "copper-smelt", |boot| {
                ore_site(&boot.worker, "copper-ore", &burner_row(&data, FURNACE, 4)?, near, boot.mode)
            })?;
            self.step("iron-extra", |boot| ore_site(&boot.worker, "iron-ore", &burner_row(&data, FURNACE, 6)?, iron, boot.mode))?;
            self.worker.coal(&self.state, 80)?;
            self.worker.fuel(iron, 25.0, &[DRILL, FURNACE])?;
            self.worker.acquire(&self.state, &Stock::from([("iron-plate".into(), 50), ("copper-plate".into(), 10)]))?;
            ctx.perception.refresh_game_data()?;
            if !(ctx.tech().researched("steam-power") && ctx.tech().researched("electronics")) {
                return Err(Error::Command("蒸汽动力或电子学尚未原生解锁".into()));
            }
        }
        if self.state["power_sites"].is_null() {
            let steam = production::steam(Steam { boilers, fuel:"coal".into(), tiers: Tiers {
                belt:BELT.into(), inserter:ARM.into(), pole:POLE.into()
            } }, &data)?;
            self.state["power_sites"] = serde_json::to_value(self.power_sites(&steam)?)?;
            self.checkpoint("power-sites", &[])?;
        }
        let [plant, coal, belt]: [Layout; 3] = serde_json::from_value(self.state["power_sites"].clone())?;
        self.site("power_center", "steam", |_| Ok(plant.clone()))?;
        self.site("coal_mine_center", "burner-mine", |_| Ok(coal.clone()))?;
        self.step("coal-belt", |_| Ok(belt.clone()))?;
        self.state["power_poles"] = json!(plant.entities.iter().filter(|e| e.name == POLE).map(Entity::tile).collect::<Vec<_>>());
        self.state["power_pump"] = json!(plant.entities.iter().find(|e| e.name == "offshore-pump").unwrap().tile());
        self.state["coal_belt_len"] = json!(belt.entities.len());
        self.worker.coal(&self.state, 90)?;
        self.worker.fuel(middle(&coal), 18.0, &[DRILL, ARM])?;
        self.worker.coal(&self.state, 90)?;
        self.worker.fuel(middle(&plant), plant.size().0.max(plant.size().1) as f64, &["boiler", ARM])?;
        let mut out = power_result(ctx, &plant, boilers)?;
        out["stage"] = json!("power");
        out["build_mode"] = json!(self.mode.as_str());
        out["allow_cheats"] = bridge.call("get_config", json!({}))?["allow_cheats"].clone();
        out["start_inventory"] = json!(inventory);
        out["ticks_elapsed"] = json!(tick()? - t0);
        out["techs_unlocked"] = json!({"steam-power":true,"electronics":true});
        out["coal_belt_len"] = json!(belt.entities.len());
        self.state["power_done"] = out["ok"].clone();
        self.state["power_result"] = out.clone();
        self.checkpoint("power", &[])?;
        Ok(out)
    }

    fn connect(&mut self, tag: &str, pole: Tile) -> Result<()> {
        if self.state["completed"][tag] == true {
            return Ok(());
        }
        let ctx = self.worker.ctx;
        let source: Vec<Tile> = serde_json::from_value(self.state["power_poles"].clone())?;
        let nearest = source.iter().copied().min_by_key(|&(x,y)| (x-pole.0).pow(2)+(y-pole.1).pow(2))
            .ok_or_else(|| Error::Command("未登记开局电站电杆".into()))?;
        if super::power::anchors_power_status(ctx, &[pole])? == super::power::AnchorPowerStatus::Powered {
            self.state["completed"][tag] = json!(true);
            self.checkpoint(tag, &[])?;
            return Ok(());
        }
        let primary_err = match self.step(tag, |boot| {
            Ok(Layout::with_entities(boot.worker.ctx.pole_line(nearest, pole, POLE, None, 48, None)?))
        }) {
            Ok(_) => return Ok(()),
            Err(err) => err,
        };
        if self.mode == BuildMode::Instant {
            if let Ok(linked) = super::power::link_anchors(ctx, self.mode.as_str(), 1024.0, &[pole]) {
                if linked["ok"] == true
                    && super::power::anchors_power_status(ctx, &[pole])? == super::power::AnchorPowerStatus::Powered
                {
                    self.state["completed"][tag] = json!(true);
                    self.checkpoint(tag, &[])?;
                    return Ok(());
                }
            }
        }
        if let Ok(planned) = super::power::plan_next_anchor_link(ctx, self.mode.as_str(), 1024.0, &[pole]) {
            if !planned.entities.is_empty() {
                let relay_tag = format!("{tag}-relay");
                self.state["layouts"][&relay_tag] = Json::Null;
                self.state["completed"][&relay_tag] = Json::Null;
                self.step(&relay_tag, |_| Ok(Layout::with_entities(planned.entities)))?;
                if super::power::anchors_power_status(ctx, &[pole])? == super::power::AnchorPowerStatus::Powered {
                    self.state["completed"][tag] = json!(true);
                    self.checkpoint(tag, &[])?;
                    return Ok(());
                }
            }
        }
        Err(primary_err)
    }

    fn early_research(&mut self) -> Result<()> {
        const RED: &str = "automation-science-pack";
        let ctx = self.worker.ctx;
        let bridge = ctx.bridge();
        let data = ctx.data();
        let enemies = !ctx.perception.enemies_disabled(&ctx.surface());
        let early: &[&str] = if enemies {
            &["gun-turret","automation","logistics","electric-mining-drill"]
        } else {
            &["automation","logistics","electric-mining-drill"]
        };
        if self.mode == BuildMode::Instant
            && !ctx.tech().researched("automation-science-pack")
            && ctx.tech().techs.get("automation-science-pack")
                .is_some_and(|tech| tech.trigger.is_some())
        {
            // The craft trigger is normally satisfied when a character makes
            // the lab for construction. An instant placement skips that craft.
            let labs = self.worker.inventory()?.get("lab").copied().unwrap_or(0);
            self.worker.acquire(&self.state, &Stock::from([("lab".into(), labs + 1)]))?;
            ctx.perception.refresh_game_data()?;
        }
        if self.state["lab_center"].is_null() {
            let labs = self.step("starter-labs", |boot| {
                let mut layout = Layout::default();
                for x in [0,3] {
                    layout.place(&data, "lab", x, 0, N, "")?;
                    layout.place(&data, POLE, x+1, 3, N, "")?;
                }
                clear_site_mode(ctx, &layout, boot.at("power_center"), 32, boot.mode)
            })?;
            let pole = labs.entities.iter().find(|e| e.name == POLE).unwrap().tile();
            self.connect("wire-labs", pole)?;
            self.state["lab_center"] = json!(middle(&labs));
            self.checkpoint("labs", &[])?;
        }
        ctx.perception.refresh_game_data()?;
        for &name in early {
            if !ctx.tech().researched(name) {
                bridge.call("set_research", json!({"tech":name,"mode":"append","best_effort":true}))?;
            }
        }
        let at = self.at("lab_center");
        for _ in 0..80 {
            self.worker.check_time()?;
            ctx.perception.refresh_game_data()?;
            let tech = ctx.tech();
            if enemies && tech.researched("gun-turret") {
                self.defend()?;
            }
            if early.iter().all(|name| tech.researched(name)) { return Ok(()); }
            let lab = bridge.call("inspect_entities", json!({
                "position":point(at),"radius":8,"names":["lab"],"surface":ctx.surface(),"ai_only":true,
            }))?;
            let feed = lab.list_of("entities").iter().map(|e| e["input"][RED].as_i64().unwrap_or(0)).sum::<i64>();
            let pending = early.iter().map(|name| &tech.techs[*name]).filter(|t| !t.researched)
                .map(|t| t.count.ceil() as i64).sum::<i64>();
            let amount = (pending - feed).clamp(0,20);
            if amount > 0 {
                self.worker.acquire(&self.state, &Stock::from([(RED.into(),amount)]))?;
                self.worker.put(at, 8.0, &["lab"], "input", &Stock::from([(RED.into(),10)]), true)?;
            }
            std::thread::sleep(Duration::from_secs(3));
        }
        Err(Error::Command("开局实验室尚未完成自动化、物流和电动采矿机".into()))
    }

    fn defend(&mut self) -> Result<()> {
        let ctx = self.worker.ctx;
        let data = ctx.data();
        for field in ["power_center","coal_loop_center","iron_center","copper_center"] {
            if let Some(near) = read_point(&self.state[field]) {
                self.step(&format!("turret-{field}"), |boot| {
                    let mut layout = Layout::default();
                    layout.place_with(&data, "gun-turret", 0, 0, N, "", |e| {
                        e.ammo = Some(("firearm-magazine".into(),20));
                    })?;
                    clear_site_mode(ctx, &layout, near, 20, boot.mode)
                })?;
            }
        }
        Ok(())
    }

    fn workshop(&mut self) -> Result<()> {
        let ctx = self.worker.ctx;
        let data = ctx.data();
        let at = self.at("lab_center");
        if self.state.list_of("depot_chests").is_empty() {
            let depot = self.step("depot", |boot| {
                let mut layout = Layout::default();
                for x in [0,2] { layout.place(&data, "iron-chest", x, 0, N, "")?; }
                clear_site_mode(ctx, &layout, at, 20, boot.mode)
            })?;
            self.state["depot_chests"] = json!(depot.entities.iter().map(Entity::center).collect::<Vec<_>>());
            self.checkpoint("depot-stores", &[])?;
        }
        if self.state["mall_out_pos"].as_object().is_some_and(|mall| !mall.is_empty()) { return Ok(()); }
        let recipes = ["iron-gear-wheel","copper-cable"];
        let mall = self.step("starter-workshop", |boot| {
            let mut layout = Layout::default();
            for (i, recipe) in recipes.iter().enumerate() {
                let x = 5*i as i64;
                layout.place_with(&data, "assembling-machine-1", x, 2, N, "", |e| { e.recipe = Some((*recipe).into()); })?;
                for (name,y,role) in [("iron-chest",0,"input"),("inserter",1,""),("inserter",5,""),("iron-chest",6,"output")] {
                    layout.place(&data, name, x+1, y, N, role)?;
                }
                layout.place(&data, POLE, x+3, 4, N, "")?;
            }
            clear_site_mode(ctx, &layout, at, 26, boot.mode)
        })?;
        let pole = mall.entities.iter().find(|e| e.name == POLE).unwrap().tile();
        self.connect("wire-workshop", pole)?;
        for (role,key) in [("input","mall_in_pos"),("output","mall_out_pos")] {
            for (recipe, entity) in recipes.iter().zip(mall.entities.iter().filter(|e| e.role == role)) {
                self.state[key][*recipe] = json!(entity.center());
            }
        }
        self.checkpoint("workshop", &[])
    }

    fn seed(&mut self, mode: BuildMode, free: bool) -> Result<Json> {
        let ctx = self.worker.ctx;
        let data = ctx.data();
        let tech = ctx.tech();
        if !tech.recipe_enabled("assembling-machine-1") {
            return Err(Error::Command("请先解锁组装机 1 再建种子作坊".into()));
        }
        let near = read_point(&self.state["lab_center"]).or_else(|| read_point(&self.state["power_center"]))
            .unwrap_or_else(|| ctx.perception.agent_center(Some(&ctx.surface()), (0.0, 0.0)));
        let missing: Vec<_> = WORKSHOP.iter().copied()
            .filter(|key| tech.recipe_enabled(super::mall::recipe(key))
                && (self.state["mall_in_pos"][*key].is_null() || self.state["mall_out_pos"][*key].is_null()))
            .collect();
        let pending = self.state.get("workshop_pending").and_then(Json::as_array);
        let mut keys: Vec<String> = pending.into_iter().flatten().filter_map(Json::as_str)
            .map(str::to_owned).collect();
        let mut anchors: Vec<Tile> = self.state.get("workshop_anchors").cloned()
            .map(serde_json::from_value).transpose()?.unwrap_or_default();
        if keys.is_empty() && !missing.is_empty() {
            keys.extend(missing.into_iter().map(str::to_owned));
            self.state["workshop_pending"] = json!(keys);
        }
        if !keys.is_empty() {
            let number = self.state["workshop_batch"].as_u64().unwrap_or_default() + 1;
            let tag = format!("seed-workshop-{}-{number}", ctx.surface());
            let built = self.step_with_mode(&tag, mode, free, true, |_| {
                let mut layout = Layout::default();
                for (index, key) in keys.iter().enumerate() {
                    let (x, y) = (4 * (index as i64 % 5), 7 * (index as i64 / 5));
                    let recipe = super::mall::recipe(key);
                    layout.place_with(&data, "assembling-machine-1", x, y + 2, N, "", |e| {
                        e.recipe = Some(recipe.into());
                    })?;
                    layout.place(&data, "iron-chest", x + 1, y, N, "input")?;
                    for dy in [1, 5] {
                        layout.place(&data, "inserter", x + 1, y + dy, N, "")?;
                    }
                    layout.place_with(&data, "iron-chest", x + 1, y + 6, N, "output", |e| e.bar = Some(6))?;
                    for dy in [2, 5] {
                        layout.place(&data, POLE, x + 3, y + dy, N, "power")?;
                    }
                }
                clear_site_mode(ctx, &layout, near, 48, mode)
            })?;
            for (role, field) in [("input", "mall_in_pos"), ("output", "mall_out_pos")] {
                for (key, entity) in keys.iter().zip(built.entities.iter().filter(|e| e.role == role)) {
                    self.state[field][key] = json!(entity.center());
                }
            }
            anchors.extend(built.entities.iter().filter(|e| e.role == "power").map(Entity::tile));
            self.state["workshop_anchors"] = json!(anchors);
            self.state["workshop_batch"] = json!(number);
            self.state["workshop_pending"] = Json::Null;
        }
        self.state["workshop_auto"] = json!(true);
        self.checkpoint("seed-workshop", &[])?;
        let powered = super::power::link_anchors(ctx, mode.as_str(), 120.0, &anchors)?;
        Ok(json!({"ok":true,"built":keys,"stations":self.state["mall_out_pos"],"power_link":powered}))
    }

    fn power_sites(&self, steam: &Layout) -> Result<[Layout; 3]> {
        let ctx = self.worker.ctx;
        let data = ctx.data();
        let coal_center = read_point(&self.worker.cluster("coal", (0.0, 0.0))?["center"]).unwrap();
        let scan = ctx.bridge().call("scan_water", json!({
            "surface":ctx.surface(),"radius":256,"limit":12,"center":point(coal_center),
        }))?;
        let banned = ctx.zones()?.1;
        let base = burner_mine(&data, 4)?;
        for shore in scan.list_of("shores") {
            let (x, y) = tile(read_point(&shore["pos"]).unwrap());
            let grid = ctx.scan_grid(x - 60, y - 60, x + 61, y + 61)?;
            let mut sites = Vec::new();
            for rot in 0..4 {
                let rotated = steam.rotated(rot)?;
                let pump = rotated.entities.iter().find(|e| e.name == "offshore-pump").unwrap();
                for (dx, dy) in offsets(24) {
                    let sh = (x + dx - pump.x, y + dy - pump.y);
                    let p = (x + dx, y + dy);
                    if pump_tile_ok(&grid, p, pump.d) && rotated.entities.iter().all(|e| e.tiles().all(|(x, y)| {
                        let at = (x + sh.0, y + sh.1);
                        !is_tile_in_boxes(at, &banned) && (e.name == "offshore-pump" || is_site_free_ch(grid.at(at)))
                    })) {
                        sites.push((dx * dx + dy * dy, rotated.moved(sh.0, sh.1)));
                        break;
                    }
                }
            }
            sites.sort_by_key(|site| site.0);
            for (_, plant) in sites {
                if !placeable_mode(ctx, &plant, self.mode)? { continue; }
                let inlet = &plant.ports[0];
                let goal = inlet.outside();
                let coal = ore_site(&self.worker, "coal", &base, (goal.0 as f64, goal.1 as f64), self.mode)?;
                let outlet = &coal.ports[0];
                let start = outlet.outside();
                let (x0, y0, x1, y1) = (start.0.min(goal.0)-40, start.1.min(goal.1)-40,
                    start.0.max(goal.0)+40, start.1.max(goal.1)+40);
                let grid = ctx.scan_grid(x0, y0, x1+1, y1+1)?;
                let mut blocked = grid.blocked_tiles(ctx.s_margin(), None);
                for y in y0..=y1 { for x in x0..=x1 {
                    if is_tile_in_boxes((x,y), &banned) { blocked.insert((x,y)); }
                }}
                let obstacles: Vec<_> = plant.entities.iter().chain(&coal.entities).cloned().collect();
                let mut router = Router::new(&data, BELT, &obstacles, (x0,y0,x1,y1), &blocked, false)?;
                if let Ok(route) = router.route(start, outlet.d, goal, inlet.d, 150_000) {
                    let belt = Layout::with_entities(route.entities);
                    if placeable_mode(ctx, &belt, self.mode)? { return Ok([plant, coal, belt]); }
                }
            }
        }
        Err(Error::Command("找不到煤矿直连的开局蒸汽电站".into()))
    }
}

fn power_result(ctx: &LogisticsContext, plant: &Layout, boilers: i64) -> Result<Json> {
    let (x0, y0, x1, y1) = plant.bbox();
    let actual = ctx.bridge().call("inspect_entities", json!({
        "surface":ctx.surface(), "area":[[x0,y0],[x1,y1]],
        "names":["boiler","steam-engine"], "ai_only":true, "limit":500
    }))?;
    Ok(starter_power_result(plant, actual.list_of("entities"), boilers))
}

fn starter_power_result(plant: &Layout, actual: &[Json], required: i64) -> Json {
    let mut boilers = 0;
    let mut unfueled = 0;
    let mut engines = 0;
    for expected in plant.entities.iter().filter(|e| matches!(e.name.as_str(), "boiler" | "steam-engine")) {
        let (x, y) = expected.center();
        let Some(live) = actual.iter().find(|row| row["name"] == expected.name
            && row["x"].as_f64() == Some(x) && row["y"].as_f64() == Some(y)) else { continue };
        if expected.name == "boiler" {
            boilers += 1;
            let no_fuel = live["no_fuel"].as_bool().unwrap_or_else(|| {
                live["fuel"].as_object().is_none_or(|inv| {
                    !inv.values().any(|count| count.as_u64().is_some_and(|n| n > 0))
                })
            });
            unfueled += i64::from(no_fuel);
        } else {
            engines += 1;
        }
    }
    let capacity_mw = engines.min(2 * boilers) as f64 * 0.9;
    json!({"ok":boilers >= required && unfueled == 0 && engines >= 2 * required,
        "power":{"boilers":boilers,"boilers_no_fuel":unfueled,"steam_engines":engines,
        "capacity_mw":capacity_mw}})
}

fn district_area(ctx: &LogisticsContext) -> Option<[[i64; 2]; 2]> {
    let id = ctx.active_district_id();
    ctx.with_snap(|snap| snap.spatial.districts.get(&id).map(|lease| lease.bounds))
        .flatten()
        .map(|b| [[b.x0, b.y0], [b.x1, b.y1]])
}

/// Without an area the game looks only around the map origin and misses far districts.
fn stage_entity_query(surface: &str, name: &str, area: Option<[[i64; 2]; 2]>) -> Json {
    let mut query = json!({"surface": surface, "names": [name], "ai_only": true, "limit": 64});
    if let Some(area) = area {
        query["area"] = json!(area);
    }
    query
}

#[cfg(test)]
mod starter_power_tests {
    use super::*;

    #[test]
    fn red_science_power_check_tracks_only_the_recorded_steam_plant() {
        let plant = Layout::with_entities(vec![
            Entity::new("boiler", 1, 1, 1, 1, N),
            Entity::new("steam-engine", 2, 1, 1, 1, N),
            Entity::new("steam-engine", 3, 1, 1, 1, N),
        ]);
        let mut observed = vec![
            json!({"name":"boiler","x":1.5,"y":1.5,"fuel":{"coal":3}}),
            json!({"name":"steam-engine","x":2.5,"y":1.5}),
            json!({"name":"steam-engine","x":3.5,"y":1.5}),
            json!({"name":"boiler","x":4.5,"y":1.5,"no_fuel":true}),
        ];
        let report = starter_power_result(&plant, &observed, 1);
        assert_eq!(report["ok"], true);
        assert_eq!(report["power"]["boilers_no_fuel"], 0);
        observed[0]["no_fuel"] = json!(true);
        let report = starter_power_result(&plant, &observed, 1);
        assert_eq!(report["ok"], false);
        assert_eq!(report["power"]["boilers_no_fuel"], 1);
    }
}

fn request(ctx: &LogisticsContext, layout: &Layout, label: &str, mode: BuildMode) -> Json {
    json!({"surface":ctx.surface(),"agent":ctx.settings().agent_id,"mode":mode.as_str(),"label":label,
        "atomic":true,"entities":layout.entities.iter().map(Entity::to_spec).collect::<Vec<_>>()})
}

pub(super) fn placeable_mode(ctx: &LogisticsContext, layout: &Layout, mode: BuildMode) -> Result<bool> {
    Ok(ctx.bridge().call("check_placement", request(ctx, layout, "bootstrap:check", mode))?["preflight"]["conflict"] == 0)
}

fn tile((x, y): Point) -> Tile { (x.floor() as i64, y.floor() as i64) }

fn middle(layout: &Layout) -> Point {
    let (x0,y0,x1,y1) = layout.bbox();
    ((x0+x1) as f64 / 2.0, (y0+y1) as f64 / 2.0)
}

fn offsets(radius: i64) -> Vec<Tile> {
    let mut out: Vec<_> = (-radius..=radius).flat_map(|x| (-radius..=radius).map(move |y| (x,y))).collect();
    out.sort_unstable_by_key(|&(x,y)| (x*x+y*y,x,y));
    out
}

pub(super) fn clear_site_mode(ctx: &LogisticsContext, base: &Layout, near: Point, radius: i64, mode: BuildMode) -> Result<Layout> {
    let (x,y) = tile(near);
    let (w,h) = base.size();
    let grid = ctx.scan_grid(x-radius, y-radius, x+radius+w+1, y+radius+h+1)?;
    let banned = ctx.zones()?.1;
    for (dx,dy) in offsets(radius) {
        let (tx,ty) = (x+dx,y+dy);
        if base.entities.iter().flat_map(Entity::tiles).chain(
            base.ports.iter().filter(|p| p.external).map(|p| p.outside())
        ).all(|(x,y)| {
            let at = (x+tx,y+ty);
            is_site_free_ch(grid.at(at)) && !is_tile_in_boxes(at, &banned)
        }) {
            let moved = base.moved(tx,ty);
            if placeable_mode(ctx, &moved, mode)? { return Ok(moved); }
        }
    }
    Err(Error::Command("附近没有开荒施工空地".into()))
}

pub(super) fn ore_site(worker: &Character<'_>, ore: &str, base: &Layout, near: Point, mode: BuildMode) -> Result<Layout> {
    let ctx = worker.ctx;
    let scan = worker.cluster(ore, near)?;
    let [x0,y0,x1,y1]: [i64;4] = serde_json::from_value(scan["box"].clone())?;
    let electric = base.entities.iter().any(|e| e.name == "electric-mining-drill");
    let drill = if electric { "electric-mining-drill" } else { DRILL };
    let pad = if electric { 32 } else { 16 };
    let grid = ctx.scan_grid(x0-pad,y0-pad,x1+pad,y1+pad)?;
    let patch = ctx.bridge().call("resource_entities", json!({
        "area":[[x0-4,y0-4],[x1+4,y1+4]],"limit":2000,"surface":ctx.surface(),
    }))?;
    let (mut good, mut other) = (HashSet::new(), HashSet::new());
    for row in patch.list_of("entities") {
        let at = tile(read_point(row).unwrap());
        if row["name"] == ore { good.insert(at); } else { other.insert(at); }
    }
    let banned = ctx.zones()?.1;
    let mut candidates = Vec::new();
    for rot in 0..4 {
        let rotated = base.rotated(rot)?;
        let first = rotated.entities.iter().find(|e| e.name == drill).unwrap();
        for &(x,y) in &good {
            let (dx,dy) = (x-first.x,y-first.y);
            if rotated.entities.iter().all(|e| {
                let tiles = || e.tiles().map(|(x,y)| (x+dx,y+dy));
                tiles().all(|t| is_free_ch(grid.at(t)) && !is_tile_in_boxes(t, &banned)) &&
                    (e.name != drill || (tiles().filter(|t| good.contains(t)).count() >= 2 && !tiles().any(|t| other.contains(&t))
                        && (!electric || (-1..=3).all(|i| (-1..=3).all(|j| !other.contains(&(e.x+dx+i,e.y+dy+j)))))))
            }) {
                let score = (x as f64-near.0).powi(2) + (y as f64-near.1).powi(2);
                candidates.push((score,rot,dx,dy));
            }
        }
    }
    candidates.sort_unstable_by(|a,b| a.0.total_cmp(&b.0).then_with(|| (a.1,a.2,a.3).cmp(&(b.1,b.2,b.3))));
    for (_,rot,x,y) in candidates {
        let moved = base.rotated(rot)?.moved(x,y);
        if placeable_mode(ctx, &moved, mode)? { return Ok(moved); }
    }
    Err(Error::Command(format!("{ore} 矿区放不下开荒采矿机")))
}

fn coal_loop(data: &GameData) -> Result<Layout> {
    let mut layout = Layout::default();
    layout.place(data, DRILL, 0, 0, E, "")?;
    layout.place(data, DRILL, 2, 0, W, "")?;
    Ok(layout)
}

fn burner_row(data: &GameData, receiver: &str, count: i64) -> Result<Layout> {
    let mut layout = Layout::default();
    for i in 0..count {
        let x = 2 * i;
        layout.place(data, DRILL, x, 0, S, "")?;
        layout.place(data, receiver, x + i64::from(receiver != FURNACE), 2, N, "")?;
    }
    Ok(layout)
}

fn burner_mine(data: &GameData, count: i64) -> Result<Layout> {
    let mut layout = Layout::default();
    for i in 0..count {
        let x = 2 * i;
        layout.place(data, DRILL, x, 0, S, "")?;
        layout.place(data, ARM, x, 2, S, "")?;
        layout.place(data, BELT, x+1, 2, S, "")?;
    }
    for x in 0..2*count { layout.place(data, BELT, x, 3, W, "")?; }
    layout.ports.push(Port::new("out", "coal", vec!["coal".into()], 0, 3, W, count as f64 * 0.21));
    Ok(layout)
}

// =========================================================================
// 阶段式自给自足模块建造器
// =========================================================================

/// 所有支持的阶段式建造阶段（100% 保持 power / red_science 兼容）。
#[allow(dead_code)]
pub(crate) const SUPPORTED_STAGES: &[&str] = &[
    "power",
    "red_science",
    "green_science",
    "blue_science",
    "rocket",
    "platform",
    "vulcanus",
    "fulgora",
    "gleba",
    "aquilo",
];

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StageGoal {
    Research {
        tech: String,
        labs: i64,
        science_pack: String,
        rate: f64,
        verify_tech: String,
    },
    Production {
        product: String,
        rate: f64,
        power: String,
        verify_item: String,
        min_entities: Vec<String>,
    },
    Platform {
        layout: String,
        horizon_s: f64,
        robots: i64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StageBlueprint {
    pub(crate) stage: String,
    pub(crate) surface: String,
    pub(crate) district: String,
    pub(crate) goal: StageGoal,
    pub(crate) prereqs: Vec<String>,
    pub(crate) apply_meters: bool,
    pub(crate) reuse: bool,
    pub(crate) import: bool,
    pub(crate) mine: bool,
    pub(crate) max_steps: usize,
    pub(crate) verify: bool,
    pub(crate) dry_run: bool,
    pub(crate) origin: Option<Tile>,
}

fn positive_f64(spec: &Json, keys: &[&str], default: f64, label: &str) -> Result<f64> {
    for &key in keys {
        if let Some(val) = spec.get(key).filter(|v| !v.is_null()) {
            let Some(n) = val.as_f64().filter(|n| n.is_finite() && *n > 0.0) else {
                return Err(Error::Command(format!("{label} 必须是大于 0 的有限数值")));
            };
            return Ok(n);
        }
    }
    Ok(default)
}

fn min_i64(spec: &Json, keys: &[&str], default: i64, min: i64, label: &str) -> Result<i64> {
    for &key in keys {
        if let Some(val) = spec.get(key).filter(|v| !v.is_null()) {
            let Some(n) = val.as_i64().filter(|&n| n >= min) else {
                return Err(Error::Command(format!("{label} 必须是不小于 {min} 的整数")));
            };
            return Ok(n);
        }
    }
    Ok(default)
}

fn opt_str<'a>(spec: &'a Json, keys: &[&str], default: &'a str) -> Result<String> {
    for &key in keys {
        if let Some(val) = spec.get(key).filter(|v| !v.is_null()) {
            let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err(Error::Command(format!("{key} 必须是非空字符串")));
            };
            return Ok(s.to_owned());
        }
    }
    Ok(default.to_owned())
}

fn opt_origin(spec: &Json) -> Result<Option<Tile>> {
    let x = spec.get("origin_x").filter(|v| !v.is_null());
    let y = spec.get("origin_y").filter(|v| !v.is_null());
    match (x, y) {
        (None, None) => Ok(None),
        (Some(x), Some(y)) => {
            let (Some(x), Some(y)) = (x.as_i64(), y.as_i64()) else {
                return Err(Error::Command("origin_x、origin_y 必须是整数".into()));
            };
            Ok(Some((x, y)))
        }
        _ => Err(Error::Command("origin_x、origin_y 需要同时指定".into())),
    }
}

/// 构造并强校验阶段式自给自足模块规格：每阶段独立工业区、`import=false` 避免跨区拉长带。
#[allow(dead_code)]
pub(crate) fn stage_blueprint(stage: &str, spec: &Json) -> Result<StageBlueprint> {
    let dry_run = spec["dry_run"] == true;
    let origin = opt_origin(spec)?;
    let max_steps = min_i64(spec, &["max_steps"], 128, 1, "max_steps")? as usize;
    let custom_district = spec
        .get("district")
        .filter(|v| !v.is_null())
        .map(|v| {
            let raw = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| Error::Command("district 必须是非空字符串".into()))?;
            district::district_id(raw)
        })
        .transpose()?;

    match stage {
        "green_science" => {
            let labs = min_i64(spec, &["target_labs", "labs"], 2, 1, "labs")?;
            let rate = positive_f64(spec, &["target_rate", "rate"], 0.5, "rate")?;
            let verify_tech = opt_str(spec, &["verify_tech", "tech"], "automation-2")?;
            Ok(StageBlueprint {
                stage: stage.into(),
                surface: "nauvis".into(),
                district: custom_district.unwrap_or_else(|| "bus-nauvis-green".into()),
                goal: StageGoal::Research {
                    tech: verify_tech.clone(),
                    labs,
                    science_pack: "logistic-science-pack".into(),
                    rate,
                    verify_tech,
                },
                prereqs: vec!["logistic-science-pack".into()],
                apply_meters: spec["apply_meters"] == true,
                reuse: false,
                import: false,
                mine: true,
                max_steps,
                verify: spec["verify"].as_bool().unwrap_or(true),
                dry_run,
                origin,
            })
        }
        "blue_science" => {
            let labs = min_i64(spec, &["target_labs", "labs"], 2, 1, "labs")?;
            let rate = positive_f64(spec, &["target_rate", "rate"], 0.25, "rate")?;
            let verify_tech = opt_str(spec, &["verify_tech", "tech"], "advanced-oil-processing")?;
            Ok(StageBlueprint {
                stage: stage.into(),
                surface: "nauvis".into(),
                district: custom_district.unwrap_or_else(|| "bus-nauvis-blue".into()),
                goal: StageGoal::Research {
                    tech: verify_tech.clone(),
                    labs,
                    science_pack: "chemical-science-pack".into(),
                    rate,
                    verify_tech,
                },
                prereqs: vec![
                    "oil-processing".into(),
                    "plastics".into(),
                    "advanced-circuit".into(),
                    "sulfur-processing".into(),
                    "chemical-science-pack".into(),
                ],
                apply_meters: spec["apply_meters"].as_bool().unwrap_or(true),
                reuse: false,
                import: false,
                mine: true,
                max_steps,
                verify: spec["verify"].as_bool().unwrap_or(true),
                dry_run,
                origin,
            })
        }
        "rocket" => {
            let rate = positive_f64(spec, &["target_rate", "rate"], 0.15, "rate")?;
            let power = opt_str(spec, &["power"], "auto")?;
            Ok(StageBlueprint {
                stage: stage.into(),
                surface: "nauvis".into(),
                district: custom_district.unwrap_or_else(|| "bus-nauvis-orbit".into()),
                goal: StageGoal::Production {
                    product: "rocket-part".into(),
                    rate,
                    power,
                    verify_item: "rocket-part".into(),
                    min_entities: vec!["rocket-silo".into()],
                },
                prereqs: vec!["rocket-silo".into()],
                apply_meters: spec["apply_meters"] == true,
                reuse: false,
                import: false,
                mine: true,
                max_steps,
                verify: spec["verify"].as_bool().unwrap_or(false),
                dry_run,
                origin,
            })
        }
        "platform" => {
            let layout = opt_str(spec, &["layout"], "science")?;
            if !crate::geometry::templates::platform::LAYOUT_NAMES.contains(&layout.as_str()) {
                return Err(Error::Command(format!(
                    "未知太空平台布局 {layout}（可选：{}）",
                    crate::geometry::templates::platform::LAYOUT_NAMES.join(", ")
                )));
            }
            let horizon_s = positive_f64(spec, &["horizon_s"], 900.0, "horizon_s")?;
            let robots = min_i64(spec, &["robots"], 10, 0, "robots")?;
            Ok(StageBlueprint {
                stage: stage.into(),
                surface: "nauvis".into(),
                district: custom_district.unwrap_or_else(|| "bus-nauvis-orbit".into()),
                goal: StageGoal::Platform {
                    layout,
                    horizon_s,
                    robots,
                },
                prereqs: vec!["rocket-silo".into()],
                apply_meters: false,
                // 平台补给站建在同领地火箭发射井旁，仅复用本领地总线，严禁跨区拉带。
                reuse: true,
                import: false,
                mine: true,
                max_steps,
                verify: spec["verify"].as_bool().unwrap_or(false),
                dry_run,
                origin,
            })
        }
        "vulcanus" => {
            let rate = positive_f64(spec, &["target_rate", "rate"], 0.1, "rate")?;
            let power = opt_str(spec, &["power"], "auto")?;
            Ok(StageBlueprint {
                stage: stage.into(),
                surface: "vulcanus".into(),
                district: custom_district.unwrap_or_else(|| "bus-vulcanus-metallurgy".into()),
                goal: StageGoal::Production {
                    product: "metallurgic-science-pack".into(),
                    rate,
                    power,
                    verify_item: "metallurgic-science-pack".into(),
                    min_entities: vec!["foundry".into(), "big-mining-drill".into()],
                },
                prereqs: vec![
                    "planet-discovery-vulcanus".into(),
                    "metallurgic-science-pack".into(),
                    "big-mining-drill".into(),
                ],
                apply_meters: spec["apply_meters"] == true,
                reuse: false,
                import: false,
                mine: true,
                max_steps,
                verify: spec["verify"].as_bool().unwrap_or(false),
                dry_run,
                origin,
            })
        }
        "fulgora" => {
            let rate = positive_f64(spec, &["target_rate", "rate"], 0.05, "rate")?;
            let power = opt_str(spec, &["power"], "auto")?;
            Ok(StageBlueprint {
                stage: stage.into(),
                surface: "fulgora".into(),
                district: custom_district.unwrap_or_else(|| "bus-fulgora-electromagnetism".into()),
                goal: StageGoal::Production {
                    product: "electromagnetic-science-pack".into(),
                    rate,
                    power,
                    verify_item: "electromagnetic-science-pack".into(),
                    min_entities: vec![
                        "lightning-rod".into(),
                        "recycler".into(),
                        "electromagnetic-plant".into(),
                    ],
                },
                prereqs: vec![
                    "planet-discovery-fulgora".into(),
                    "electromagnetic-science-pack".into(),
                    "recycling".into(),
                ],
                apply_meters: spec["apply_meters"] == true,
                reuse: false,
                import: false,
                mine: true,
                max_steps,
                verify: spec["verify"].as_bool().unwrap_or(false),
                dry_run,
                origin,
            })
        }
        "gleba" => {
            let rate = positive_f64(spec, &["target_rate", "rate"], 0.08, "rate")?;
            let power = opt_str(spec, &["power"], "solar")?;
            Ok(StageBlueprint {
                stage: stage.into(),
                surface: "gleba".into(),
                district: custom_district.unwrap_or_else(|| "bus-gleba-agriculture".into()),
                goal: StageGoal::Production {
                    product: "agricultural-science-pack".into(),
                    rate,
                    power,
                    verify_item: "agricultural-science-pack".into(),
                    min_entities: vec!["agricultural-tower".into(), "biochamber".into()],
                },
                prereqs: vec![
                    "planet-discovery-gleba".into(),
                    "agricultural-science-pack".into(),
                    "agriculture".into(),
                ],
                apply_meters: spec["apply_meters"] == true,
                reuse: false,
                import: false,
                mine: true,
                max_steps,
                verify: spec["verify"].as_bool().unwrap_or(false),
                dry_run,
                origin,
            })
        }
        "aquilo" => {
            let rate = positive_f64(spec, &["target_rate", "rate"], 0.05, "rate")?;
            let power = opt_str(spec, &["power"], "heating-tower")?;
            Ok(StageBlueprint {
                stage: stage.into(),
                surface: "aquilo".into(),
                district: custom_district.unwrap_or_else(|| "bus-aquilo-cryogenics".into()),
                goal: StageGoal::Production {
                    product: "cryogenic-science-pack".into(),
                    rate,
                    power,
                    verify_item: "cryogenic-science-pack".into(),
                    min_entities: vec![
                        "heating-tower".into(),
                        "heat-pipe".into(),
                        "cryogenic-plant".into(),
                    ],
                },
                prereqs: vec![
                    "planet-discovery-aquilo".into(),
                    "cryogenic-science-pack".into(),
                    "heating-tower".into(),
                ],
                apply_meters: spec["apply_meters"] == true,
                reuse: false,
                import: false,
                mine: true,
                max_steps,
                verify: spec["verify"].as_bool().unwrap_or(false),
                dry_run,
                origin,
            })
        }
        other => Err(Error::Command(format!(
            "未知阶段 {other}（可选：{}）",
            SUPPORTED_STAGES.join(", ")
        ))),
    }
}

/// 核对阶段前置科技，区分普通科研与触发式科技，给出可执行提示。
#[allow(dead_code)]
pub(crate) fn stage_prereq_audit(bp: &StageBlueprint, tech: &crate::rules::TechState) -> Json {
    let mut missing_research = Vec::new();
    let mut missing_triggers = Vec::new();
    for name in &bp.prereqs {
        if tech.researched(name) {
            continue;
        }
        if tech.techs.get(name).is_some_and(|t| t.trigger.is_some()) {
            missing_triggers.push(name.clone());
        } else {
            missing_research.push(name.clone());
        }
    }
    let ready = missing_research.is_empty() && missing_triggers.is_empty();
    let hint = if ready {
        Json::Null
    } else if !missing_triggers.is_empty() {
        json!(format!(
            "请先用 satisfy_research_trigger 或实地建造/挖掘完成触发式前置：{}",
            missing_triggers.join("、")
        ))
    } else {
        json!(format!(
            "请先研究阶段前置科技：{}",
            missing_research.join("、")
        ))
    };
    json!({
        "ready": ready,
        "required": bp.prereqs,
        "missing_research": missing_research,
        "missing_triggers": missing_triggers,
        "hint": hint,
    })
}

/// 计算本阶段自给自足模块的内部配比摘要（从原矿到成品，不依赖跨区输入）。
#[allow(dead_code)]
pub(crate) fn stage_ratio_summary(
    bp: &StageBlueprint,
    data: &GameData,
    tech: &crate::rules::TechState,
) -> Json {
    let belt_name = tech.best("belt", data, None);
    let belt_speed = data
        .belts
        .get(&belt_name)
        .map(|b| b.items_per_s)
        .unwrap_or(15.0);
    let assembler = crate::geometry::solver::Assembler::Name(tech.best("assembler", data, None));
    let furnace = tech.best("furnace", data, None);
    let prefer_sa = bp.surface != "nauvis";
    match &bp.goal {
        StageGoal::Research {
            science_pack,
            rate,
            labs,
            ..
        } => {
            match crate::geometry::solver::calculate_production(
                science_pack,
                *rate,
                assembler,
                belt_speed,
                &[],
                &furnace,
                data,
                "none",
                &[],
                0,
                Some(&bp.surface),
                prefer_sa,
            ) {
                Ok(solved) => json!({
                    "ok": true,
                    "product": science_pack,
                    "rate": rate,
                    "labs": labs,
                    "steps": solved.steps.len(),
                    "raw_inputs": solved.raw_inputs,
                    "power_mw": crate::core::utils::py_round(solved.power_kw / 1000.0, 2),
                }),
                Err(err) => json!({"ok": false, "product": science_pack, "warning": err.to_string()}),
            }
        }
        StageGoal::Production { product, rate, .. } => {
            match crate::geometry::solver::calculate_production(
                product,
                *rate,
                assembler,
                belt_speed,
                &[],
                &furnace,
                data,
                "none",
                &[],
                0,
                Some(&bp.surface),
                prefer_sa,
            ) {
                Ok(solved) => json!({
                    "ok": true,
                    "product": product,
                    "rate": rate,
                    "steps": solved.steps.len(),
                    "raw_inputs": solved.raw_inputs,
                    "power_mw": crate::core::utils::py_round(solved.power_kw / 1000.0, 2),
                }),
                Err(err) => json!({"ok": false, "product": product, "warning": err.to_string()}),
            }
        }
        StageGoal::Platform {
            layout,
            horizon_s,
            robots,
        } => {
            match crate::geometry::templates::platform::prepare_ground_supply(
                layout,
                *horizon_s,
                *robots,
                &bp.surface,
                data,
            ) {
                Ok(supply) => json!({
                    "ok": true,
                    "layout": layout,
                    "horizon_s": horizon_s,
                    "robots": robots,
                    "rockets": supply.rockets,
                    "bill_items": supply.bill.len(),
                }),
                Err(err) => json!({"ok": false, "layout": layout, "warning": err.to_string()}),
            }
        }
    }
}

/// 生成传给 `planning::plan` 的规范化目标和参数；始终保持 `import=false` 避免跨区拉长带。
#[allow(dead_code)]
pub(crate) fn stage_plan_request(
    bp: &StageBlueprint,
    tech: &crate::rules::TechState,
) -> (&'static str, Json, String) {
    match &bp.goal {
        StageGoal::Research {
            tech: target_tech,
            labs,
            science_pack,
            rate,
            ..
        } => {
            let runnable_tech = if tech
                .techs
                .get(target_tech)
                .is_some_and(|t| !t.researched && t.seconds > 0.0 && !t.ingredients.is_empty())
            {
                Some(target_tech.clone())
            } else {
                tech.techs
                    .values()
                    .find(|t| {
                        !t.researched
                            && t.trigger.is_none()
                            && t.seconds > 0.0
                            && t.ingredients.contains_key(science_pack)
                            && t.prereqs.iter().all(|p| tech.researched(p))
                    })
                    .map(|t| t.name.clone())
            };
            if let Some(chosen) = runnable_tech {
                (
                    "research",
                    json!({
                        "tech": chosen,
                        "labs": labs,
                        "mine": bp.mine,
                        "reuse": bp.reuse,
                        "measure": false,
                        "import": bp.import,
                    }),
                    chosen,
                )
            } else {
                (
                    "production",
                    json!({
                        "product": science_pack,
                        "rate": rate,
                        "labs": labs,
                        "mine": bp.mine,
                        "reuse": bp.reuse,
                        "measure": false,
                        "import": bp.import,
                    }),
                    science_pack.clone(),
                )
            }
        }
        StageGoal::Production {
            product,
            rate,
            power,
            ..
        } => (
            "production",
            json!({
                "product": product,
                "rate": rate,
                "power": power,
                "mine": bp.mine,
                "reuse": bp.reuse,
                "measure": false,
                "import": bp.import,
            }),
            product.clone(),
        ),
        StageGoal::Platform {
            layout,
            horizon_s,
            robots,
        } => (
            "platform",
            json!({
                "layout": layout,
                "horizon_s": horizon_s,
                "robots": robots,
                "mine": bp.mine,
                "reuse": bp.reuse,
                "measure": false,
            }),
            format!("platform:{layout}"),
        ),
    }
}

/// 统一阶段入口：兼容既有 `power`/`red_science`，并扩展 `green_science`、`blue_science`、
/// `rocket`、`platform` 以及 `vulcanus`/`fulgora`/`gleba`/`aquilo` 自给自足模块。
#[allow(dead_code)]
pub(crate) fn run_stage(ctx: &LogisticsContext, stage: &str, spec: &Json) -> Result<Json> {
    if stage == "power" {
        return power(ctx, min_i64(spec, &["boilers"], 4, 1, "boilers")?);
    }
    if stage == "red_science" {
        let mut filled = spec.as_object().cloned().unwrap_or_default();
        filled.entry("boilers").or_insert_with(|| json!(4));
        filled.entry("target_rate").or_insert_with(|| json!(0.5));
        filled.entry("target_labs").or_insert_with(|| json!(4));
        filled
            .entry("verify_tech")
            .or_insert_with(|| json!("military"));
        return red_science(ctx, &Json::Object(filled));
    }
    let bp = stage_blueprint(stage, spec)?;
    if !bp.dry_run {
        ctx.perception.ensure_live()?;
        ctx.perception.refresh_game_data()?;
    } else if ctx.perception.ensure_live().is_ok() {
        let _ = ctx.perception.refresh_game_data();
    }
    let data = ctx.data();
    let tech = ctx.tech();
    let prereqs = stage_prereq_audit(&bp, &tech);
    let ratio = stage_ratio_summary(&bp, &data, &tech);
    let (plan_goal, plan_spec, expected_product) = stage_plan_request(&bp, &tech);
    if bp.dry_run {
        return Ok(json!({
            "ok": prereqs["ready"],
            "dry_run": true,
            "stage": bp.stage,
            "surface": bp.surface,
            "district": bp.district,
            "self_contained": !bp.import,
            "prereqs": prereqs,
            "ratio": ratio,
            "plan_goal": plan_goal,
            "plan_spec": plan_spec,
        }));
    }
    if prereqs["ready"] != true {
        return Ok(json!({
            "ok": false,
            "stage": bp.stage,
            "surface": bp.surface,
            "district": bp.district,
            "prereqs": prereqs,
            "ratio": ratio,
            "reason": prereqs["hint"],
        }));
    }
    let store = district::store(ctx)?;
    let target_surface = {
        let known = ctx
            .perception
            .list_raw_surfaces(&store.list_known_surfaces());
        let found = known.iter().find(|row| {
            row["name"].as_str().is_some_and(|name| {
                crate::rules::surface_ctx::canonical_planet(name) == bp.surface
            })
        });
        match found.and_then(|row| row["name"].as_str()) {
            Some(name) => name.to_owned(),
            None if bp.surface == "nauvis" => "nauvis".into(),
            None => {
                return Ok(json!({
                    "ok": false,
                    "stage": bp.stage,
                    "surface": bp.surface,
                    "district": bp.district,
                    "reason": format!("表面 {} 尚未生成，请先派太空平台抵达并创建该星球表面", bp.surface),
                }));
            }
        }
    };
    if ctx.surface() != target_surface {
        ctx.s.write().unwrap().surface = target_surface.clone();
    }
    let owner = ctx.with_district(&bp.district);
    let district_created = if owner.bus_state(None).is_none() {
        let _lock = store.lock_game_mutation(Some(&target_surface))?;
        district::init(&owner, bp.origin, &[], &indexmap::IndexMap::new(), None)?;
        let mut tx = WorldTransaction::new(format!("bootstrap-stage-switch:{}", bp.district));
        tx.set_active_district = Some(bp.district.clone());
        store.commit(&tx, Some(&target_surface))?;
        true
    } else {
        let _lock = store.lock_game_mutation(Some(&target_surface))?;
        let mut tx = WorldTransaction::new(format!("bootstrap-stage-switch:{}", bp.district));
        tx.set_active_district = Some(bp.district.clone());
        store.commit(&tx, Some(&target_surface))?;
        false
    };
    if matches!(bp.goal, StageGoal::Platform { .. }) {
        let has_silo = owner.bus_state(None).is_some_and(|bus| {
            bus.modules
                .iter()
                .any(|m| m.kind == "silo" && m.entities.iter().any(|e| e.name == "rocket-silo"))
        });
        if !has_silo {
            return Ok(json!({
                "ok": false,
                "stage": bp.stage,
                "surface": target_surface,
                "district": bp.district,
                "reason": format!(
                    "工业区 {} 尚未建成 AI 火箭发射井；请先运行 bootstrap_starter(stage='rocket')",
                    bp.district
                ),
            }));
        }
    }
    let existing = store.plans(Some(&target_surface))?;
    let plan_id = match existing.values().find(|p| {
        p.status != "abandoned"
            && p.plan.district_id == bp.district
            && (p.product == expected_product
                || (matches!(bp.goal, StageGoal::Platform { .. })
                    && p.product.starts_with(&expected_product)))
    }) {
        Some(record) => record.plan_id.clone(),
        None => super::planning::plan(&owner, plan_goal, &plan_spec)?["id"]
            .as_str()
            .ok_or_else(|| Error::Command("阶段建造计划缺少 plan_id".into()))?
            .to_owned(),
    };
    let mode = spec["build_mode"]
        .as_str()
        .and_then(BuildMode::parse)
        .unwrap_or_else(|| ctx.perception.build_policy().0);
    let options = super::plan_run::Options {
        mode: Some(mode),
        max_steps: bp.max_steps,
        wait: true,
        timeout: 600.0,
    };
    let run = super::plan_run::run(&owner, &plan_id, options)?;
    let left_empty = run["left"].as_array().is_some_and(Vec::is_empty);
    if !left_empty || run["ok"] == false {
        return Ok(json!({
            "ok": false,
            "stage": bp.stage,
            "surface": target_surface,
            "district": bp.district,
            "district_created": district_created,
            "plan_id": plan_id,
            "ratio": ratio,
            "construction": run,
        }));
    }
    let meters = if bp.apply_meters && ctx.tech().researched("circuit-network") {
        match super::evolution::run(&owner, "add_meters", &json!({"apply": true}), true) {
            Ok(res) => Some(res),
            Err(err) => Some(json!({"ok": false, "warning": err.to_string()})),
        }
    } else {
        None
    };
    let bus_valid = owner.bus_state(None).is_some_and(|bus| {
        crate::geometry::bus_layout::BusManager::new(bus.clone(), ctx.data())
            .validate(&bus)
            .ok()
    });
    let recorded = super::plan_run::record(&owner, &plan_id)?;
    let steps_total = recorded.plan.steps.len();
    let steps_done = recorded
        .plan
        .steps
        .iter()
        .filter(|s| s.status == "done")
        .count();
    let mut verification = Json::Null;
    let mut verified_ok = bus_valid;
    if bp.verify {
        let bridge = ctx.bridge();
        match &bp.goal {
            StageGoal::Research {
                science_pack,
                verify_tech,
                ..
            } => {
                if !ctx.tech().researched(verify_tech) {
                    let _ = bridge.call(
                        "set_research",
                        json!({"tech": verify_tech, "mode": "append", "best_effort": true}),
                    );
                }
                let prod = bridge.call(
                    "production",
                    json!({"items": [science_pack], "surface": target_surface, "precision": "one_minute"}),
                )?;
                let made = prod[science_pack]["made"].as_f64().unwrap_or_default();
                let used = prod[science_pack]["used"].as_f64().unwrap_or_default();
                verification = json!({
                    "item": science_pack,
                    "made_per_min": made,
                    "used_per_min": used,
                    "verify_tech": verify_tech,
                    "verify_tech_researched": ctx.tech().researched(verify_tech),
                });
            }
            StageGoal::Production {
                verify_item,
                min_entities,
                ..
            } => {
                let prod = bridge.call(
                    "production",
                    json!({"items": [verify_item], "surface": target_surface, "precision": "one_minute"}),
                )?;
                let area = district_area(&owner);
                let mut counts = serde_json::Map::new();
                for name in min_entities {
                    let found = bridge
                        .call("inspect_entities", stage_entity_query(&target_surface, name, area))
                        .map(|r| r.list_of("entities").len())
                        .unwrap_or(0);
                    verified_ok &= found >= 1;
                    counts.insert(name.clone(), json!(found));
                }
                verification = json!({
                    "item": verify_item,
                    "made_per_min": prod[verify_item]["made"].as_f64().unwrap_or_default(),
                    "entities": counts,
                });
            }
            StageGoal::Platform { layout, .. } => {
                let depots = owner
                    .bus_state(None)
                    .map(|bus| {
                        bus.modules
                            .iter()
                            .filter(|m| m.kind == "depot" && m.info.get("mall") != Some(&json!(true)))
                            .count()
                    })
                    .unwrap_or(0);
                verified_ok &= depots >= 1;
                verification = json!({"layout": layout, "depots": depots});
            }
        }
    }
    Ok(json!({
        "ok": verified_ok,
        "stage": bp.stage,
        "surface": target_surface,
        "district": bp.district,
        "district_created": district_created,
        "self_contained": !bp.import,
        "plan_id": plan_id,
        "steps_done": steps_done,
        "steps_total": steps_total,
        "bus_valid": bus_valid,
        "ratio": ratio,
        "meters": meters,
        "verification": verification,
    }))
}

#[cfg(test)]
mod stage_builder_tests {
    use super::*;
    use crate::rules::{
        gamedata::bundled_space_age,
        tech::{Tech, TechState},
    };

    #[test]
    fn all_self_contained_stages_have_valid_blueprints_and_forbid_cross_district_imports() {
        let data = bundled_space_age();
        let tech = TechState::everything();
        for &stage in &[
            "green_science",
            "blue_science",
            "rocket",
            "platform",
            "vulcanus",
            "fulgora",
            "gleba",
            "aquilo",
        ] {
            let bp = stage_blueprint(stage, &json!({})).expect(stage);
            assert_eq!(bp.stage, stage);
            assert!(!bp.import, "{stage} must stay self-contained without cross-district import");
            assert!(bp.mine, "{stage} must mine its own raw inputs");
            assert!(bp.district.starts_with("bus-"), "{stage} district={}", bp.district);
            if stage != "platform" {
                assert!(!bp.reuse, "{stage} should isolate its own bus district");
            }
            let (goal, plan_spec, product) = stage_plan_request(&bp, &tech);
            assert!(!product.is_empty());
            if goal != "platform" {
                assert_eq!(plan_spec["import"], false, "{stage} plan_spec must disable import");
                assert_eq!(plan_spec["reuse"], false, "{stage} plan_spec must disable reuse");
            }
            let ratio = stage_ratio_summary(&bp, &data, &tech);
            assert_eq!(
                ratio["ok"], true,
                "{stage} ratio solver failed on bundled Space Age data: {ratio}"
            );
        }
    }

    #[test]
    fn stage_blueprint_rejects_invalid_stages_rates_and_layouts() {
        assert!(stage_blueprint("unknown_stage", &json!({})).is_err());
        assert!(stage_blueprint("blue_science", &json!({"rate": 0.0})).is_err());
        assert!(stage_blueprint("blue_science", &json!({"labs": 0})).is_err());
        assert!(stage_blueprint("platform", &json!({"layout": "nonexistent"})).is_err());
        assert!(stage_blueprint("rocket", &json!({"origin_x": 10})).is_err());
        let custom = stage_blueprint(
            "blue_science",
            &json!({"district": "my-blue", "origin_x": 10, "origin_y": -20}),
        )
        .unwrap();
        assert_eq!(custom.district, "bus-my-blue");
        assert_eq!(custom.origin, Some((10, -20)));
        assert!(custom.apply_meters);
    }

    #[test]
    fn stage_prereq_audit_distinguishes_research_and_trigger_techs() {
        let mut locked = TechState::default();
        locked.techs.insert(
            "planet-discovery-vulcanus".into(),
            Tech {
                name: "planet-discovery-vulcanus".into(),
                researched: false,
                ..Default::default()
            },
        );
        locked.techs.insert(
            "metallurgic-science-pack".into(),
            Tech {
                name: "metallurgic-science-pack".into(),
                researched: false,
                trigger: Some("craft-item".into()),
                ..Default::default()
            },
        );
        locked.techs.insert(
            "big-mining-drill".into(),
            Tech {
                name: "big-mining-drill".into(),
                researched: false,
                trigger: Some("craft-item".into()),
                ..Default::default()
            },
        );
        let bp_vulc = stage_blueprint("vulcanus", &json!({})).unwrap();
        let audit = stage_prereq_audit(&bp_vulc, &locked);
        assert_eq!(audit["ready"], false);
        assert_eq!(audit["missing_research"], json!(["planet-discovery-vulcanus"]));
        assert_eq!(
            audit["missing_triggers"],
            json!(["metallurgic-science-pack", "big-mining-drill"])
        );
        assert!(audit["hint"].as_str().unwrap().contains("satisfy_research_trigger"));

        for tech in locked.techs.values_mut() {
            tech.researched = true;
        }
        let ready = stage_prereq_audit(&bp_vulc, &locked);
        assert_eq!(ready["ready"], true);
        assert!(ready["missing_research"].as_array().unwrap().is_empty());
        assert!(ready["missing_triggers"].as_array().unwrap().is_empty());
    }

    #[test]
    fn starter_connect_marks_completed_when_bus_already_powered() {
        use std::sync::{Arc, Mutex, RwLock};
        use crate::core::{Bridge, BuildMode, Settings};
        use crate::logistics::LogisticsContext;
        use crate::perception::PerceptionEngine;
        use crate::world::WorldStore;

        struct PoweredBridge {
            calls: Mutex<Vec<String>>,
        }
        impl Bridge for PoweredBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                self.calls.lock().unwrap().push(cmd.into());
                match cmd {
                    "pole_networks" => Ok(json!({
                        "networks": [{
                            "id": 1,
                            "poles": [[45.5, 3.5, 2], [-318.5, -113.5, 2]],
                            "gen_ready": 8,
                            "gen_total": 8,
                            "consumers": 20,
                            "starved": 0
                        }]
                    })),
                    other => Err(crate::core::Error::Command(format!("unexpected bridge call: {other}"))),
                }
            }
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-boot-connect-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bridge = Arc::new(PoweredBridge { calls: Mutex::new(Vec::new()) });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            build_mode: BuildMode::Instant,
            state_file: dir.join("world_state.json"),
            ..Default::default()
        }));
        let store = WorldStore::new(&dir, "nauvis");
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store), Some("bus-main".into()), None);
        let mut starter = super::Starter {
            worker: super::Character::new(&ctx, "main".to_string(), 60.0),
            state: json!({"power_poles": [[45, 3]], "completed": {}, "layouts": {}}),
            mode: BuildMode::Instant,
            free: false,
        };
        starter.connect("wire-bus", (-319, -114)).expect("already powered bus must succeed");
        assert_eq!(starter.state["completed"]["wire-bus"], json!(true));
        assert_eq!(*bridge.calls.lock().unwrap(), vec!["pole_networks".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_check_counts_inside_a_far_district() {
        use crate::core::{Bridge, BoxI, Settings};
        use crate::perception::PerceptionEngine;
        use crate::world::WorldStore;
        use std::sync::{Arc, RwLock};

        struct Silent;
        impl Bridge for Silent {
            fn call(&self, _: &str, _: Json) -> Result<Json> {
                Ok(json!({}))
            }
        }
        let dir = std::env::temp_dir().join(format!("fai-boot-far-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = WorldStore::new(&dir, "nauvis");
        let mut tx = crate::world::WorldTransaction::new("lease");
        tx.lease_districts.push(crate::world::DistrictLease {
            district_id: "bus-far".into(),
            kind: "bus".into(),
            bounds: BoxI::new(-922, -207, -280, -111),
            ports: vec![],
            allow_internal_traversal: false,
            metadata: Default::default(),
        });
        store.commit(&tx, None).unwrap();
        let settings = Arc::new(RwLock::new(Settings { surface: "nauvis".into(), ..Default::default() }));
        let perception = Arc::new(PerceptionEngine::new(settings.clone(), Arc::new(Silent), None, None));
        let ctx = LogisticsContext::new(settings, perception, Some(store), Some("bus-far".into()), None);
        let query = super::stage_entity_query("nauvis", "rocket-silo", super::district_area(&ctx));
        assert_eq!(query["area"], json!([[-922, -207], [-280, -111]]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
