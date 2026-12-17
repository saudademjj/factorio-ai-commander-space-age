//! 矿边红瓶。独立计划不向总线承诺任何余量。
pub(crate) mod refill;
use super::{
    bootstrap,
    character::{self, Character, Stock},
    district, planning, power,
};
use crate::core::{BuildMode, Error, Json, JsonExt, Result, Tile};
use crate::geometry::{
    routers::belt_router::Router,
    templates::base::{Entity, Layout, E, N, S, W},
};
use crate::logistics::{base::is_tile_in_boxes, LogisticsContext};
use crate::rules::GameData;
use crate::world::{Plan, PlanRecord};
use indexmap::IndexMap;
use serde_json::json;
use std::collections::HashSet;

pub(super) const RED: &str = "automation-science-pack";
pub(super) const START: &str = "starter:automation-science-pack";
const DRILL: &str = "electric-mining-drill";
const ASM: &str = "assembling-machine-1";
const BELT: &str = "transport-belt";
const ARM: &str = "inserter";
const FURNACE: &str = "stone-furnace";
const POLE: &str = "small-electric-pole";
const CHEST: &str = "wooden-chest";
const CU: &str = "copper-plate";

fn choose(spec: &Json, bus: bool, nauvis: bool) -> (bool, &'static str) {
    if spec["form"] == "bus" {
        return (false, "已指定总线");
    }
    if !nauvis || bus {
        return (false, "已有总线或不在母星");
    }
    if spec["rate"].as_f64().unwrap_or(1.) > 0.5 || spec["labs"].as_i64().unwrap_or(0) > 5 {
        return (false, "超过单组每分钟 30 瓶或五台实验室的容量");
    }
    if spec["mine"] == false
        || spec["district"].is_string()
        || spec["beacons"] == true
        || spec["modules"].as_str().is_some_and(|s| s != "none")
    {
        return (false, "指定的供料或设备需要总线");
    }
    (true, "母星未建总线，矿边小产线可满足目标")
}

fn smelt(data: &GameData, n: i64, copper: bool) -> Result<Layout> {
    let mut l = Layout::default();
    for i in 0..n {
        let x = 3 * i;
        l.place(data, DRILL, x, 0, S, "")?;
        l.place(
            data,
            FURNACE,
            x,
            3,
            N,
            if copper { "copper" } else { "iron" },
        )?;
        l.place(data, ARM, x + 1, 5, N, "")?;
        l.place(data, POLE, x + 2, 4, N, "")?;
        if copper {
            l.place(data, CHEST, x + 1, 6, N, "source")?;
        }
    }
    Ok(l)
}

fn line(data: &GameData, labs: i64) -> Result<Layout> {
    let mut l = smelt(data, 4, false)?;
    for x in 1..=10 {
        l.place(data, BELT, x, 6, W, "")?;
    }
    for x in [1, 2] {
        l.place(data, ARM, x, 7, N, "")?;
    }
    l.place_with(data, ASM, 0, 8, N, "", |e| {
        e.recipe = Some("iron-gear-wheel".into())
    })?;
    l.place(data, POLE, 3, 8, N, "")?;
    // Opposite drops keep gears and plates on separate lanes.
    l.place(data, ARM, 1, 11, N, "")?;
    l.place(data, CHEST, 2, 14, N, "sink")?;
    l.place(data, ARM, 2, 13, S, "")?;
    l.place(data, POLE, 3, 13, N, "")?;
    for x in 1..=17 {
        l.place(data, BELT, x, 12, E, "")?;
    }
    for i in 0..5 {
        let x = 4 + 3 * i;
        l.place(data, ARM, x + 1, 13, N, "")?;
        l.place_with(data, ASM, x, 14, N, "", |e| e.recipe = Some(RED.into()))?;
        l.place(data, ARM, x + 1, 17, N, "")?;
        for y in [13, 17] {
            l.place(data, POLE, x + 2, y, N, "")?;
        }
        if i < labs {
            if i % 2 == 0 {
                l.place(data, POLE, x + 2, 19, N, "")?;
            }
            l.place(data, ARM, x + 1, 19, N, "")?;
            l.place(data, "lab", x, 20, N, "")?;
        }
    }
    for x in 5..=18 {
        l.place(data, BELT, x, 18, E, "")?;
    }
    l.place(data, ARM, 19, 18, W, "")?;
    l.place(data, CHEST, 20, 18, N, "product")?;
    Ok(l)
}

// Compare iron production seconds with walking and loading over one chest of stock.
fn use_belt(length: i64, plates: i64) -> bool {
    let trips = (plates + 399) / 400;
    1.5 * length as f64 / 1.25 <= trips as f64 * (2.0 * length as f64 / 8.9 + 4.)
}

fn belt(ctx: &LogisticsContext, main: &mut Layout, mine: &mut Layout) -> Result<bool> {
    let data = ctx.data();
    let sink = main.entities.iter().find(|e| e.role == "sink").unwrap();
    let arm = main
        .entities
        .iter()
        .find(|e| {
            e.name == ARM && crate::geometry::templates::base::add1(e.tile(), e.d) == sink.tile()
        })
        .unwrap();
    let goal = sink.tile();
    let end = crate::geometry::templates::base::opposite(arm.d);
    let mut sources = mine.entities.iter().filter(|e| e.role == "source");
    let a = sources.next().unwrap().tile();
    let b = sources.next().unwrap().tile();
    let dir = if b.0 > a.0 {
        E
    } else if b.0 < a.0 {
        W
    } else if b.1 > a.1 {
        S
    } else {
        N
    };
    let dist = (b.0 - goal.0).abs() + (b.1 - goal.1).abs();
    if !use_belt(dist + 4, 1600) {
        return Ok(false);
    }
    let (x, y, u, v) = (
        b.0.min(goal.0) - 20,
        b.1.min(goal.1) - 20,
        b.0.max(goal.0) + 20,
        b.1.max(goal.1) + 20,
    );
    let grid = ctx.scan_grid(x, y, u + 1, v + 1)?;
    let mut blocked = grid.blocked_tiles(ctx.s_margin(), None);
    let banned = ctx.zones()?.1;
    for i in x..=u {
        for j in y..=v {
            if is_tile_in_boxes((i, j), &banned) {
                blocked.insert((i, j));
            }
        }
    }
    let mut obs: Vec<_> = main
        .entities
        .iter()
        .chain(&mine.entities)
        .filter(|e| !matches!(e.role.as_str(), "source" | "sink"))
        .cloned()
        .collect();
    for i in 0..4 {
        let t = crate::geometry::templates::base::add(a, dir, i);
        if blocked.contains(&t) || obs.iter().any(|e| e.tiles().any(|p| p == t)) {
            return Ok(false);
        }
        obs.push(Entity::new(BELT, t.0, t.1, 1, 1, dir));
    }
    let mut router = Router::new(&data, BELT, &obs, (x, y, u, v), &blocked, false)?;
    let Ok(path) = router.route(
        crate::geometry::templates::base::add1(b, dir),
        dir,
        goal,
        end,
        100000,
    ) else {
        return Ok(false);
    };
    if path.undergrounds != 0 || !use_belt(path.belts + 4, 1600) {
        return Ok(false);
    }
    obs.extend(path.entities);
    *main = Layout::with_entities(obs);
    mine.entities.clear();
    Ok(true)
}

pub(super) fn plan(
    ctx: &LogisticsContext,
    spec: &Json,
    old: &IndexMap<String, PlanRecord>,
    mode: BuildMode,
) -> Result<std::result::Result<Json, &'static str>> {
    let bus = district::store(ctx)?.with_snapshot(Some(&ctx.surface()), |s| {
        s.district_data.values().any(|d| d["bus_state"].is_object())
    })?;
    let (compact, why) = choose(
        spec,
        bus,
        crate::rules::surface_ctx::canonical_planet(&ctx.surface()) == "nauvis",
    );
    if !compact {
        if spec["form"] == "compact" {
            return Err(Error::Command(why.into()));
        }
        return Ok(Err(why));
    }
    if let Some(p) = old
        .values()
        .find(|p| matches!(p.product.as_str(), START | RED) && p.status != "abandoned")
    {
        return Err(Error::Command(format!(
            "已有红瓶计划 {}，请续跑或指定 form=bus 交接",
            p.plan_id
        )));
    }
    let data = ctx.data();
    let tech = ctx.tech();
    for name in [ASM, DRILL, ARM, RED] {
        if !tech.recipe_enabled(name) {
            return Err(Error::Command(format!("尚未解锁 {name}，先执行 bootstrap_starter(stage=red_science, options={{prepare_only:true}})")));
        }
    }
    let near = ctx.perception.agent_center(Some(&ctx.surface()), (0., 0.));
    let worker = Character::new(ctx, ctx.settings().agent_id, 60.);
    let labs = spec["labs"].as_i64().filter(|n| *n > 0).unwrap_or(4);
    let mut main = bootstrap::ore_site(&worker, "iron-ore", &line(&data, labs)?, near, mode)?;
    let site = main.entities[0].center();
    let mut mine = bootstrap::ore_site(&worker, "copper-ore", &smelt(&data, 2, true)?, site, mode)?;
    let connected = belt(ctx, &mut main, &mut mine)?;
    let mut all: HashSet<_> = main
        .entities
        .iter()
        .chain(&mine.entities)
        .flat_map(Entity::tiles)
        .collect();
    let mut ready = power::ready_poles_near(ctx, main.entities[0].tile(), 1024.)?;
    let mut p = planning::new_plan(ctx, START, spec["rate"].as_f64().unwrap(), old);
    let anchors: Vec<_> = main
        .entities
        .iter()
        .chain(&mine.entities)
        .filter(|e| e.name == POLE)
        .map(Entity::tile)
        .collect();
    for at in anchors {
        let from = ready
            .iter()
            .copied()
            .min_by_key(|t| (t.0 - at.0).pow(2) + (t.1 - at.1).pow(2))
            .ok_or_else(|| Error::Command("没有可用供电点，先完成开局电站".into()))?;
        if (from.0 - at.0).pow(2) + (from.1 - at.1).pow(2) > 56 {
            let poles = ctx.pole_line(from, at, POLE, Some(&all), 48, None)?;
            for e in poles {
                all.insert(e.tile());
                ready.push(e.tile());
                main.add(e);
            }
        }
        ready.push(at);
    }
    main.merge(&mine, 0, 0, false);
    if !main.collisions().is_empty() || !bootstrap::placeable_mode(ctx, &main, mode)? {
        return Err(Error::Command("矿边产线、供电或铜矿设施冲突".into()));
    }
    let kw = main.entities.iter().filter(|e| data.is_electric(&e.name))
        .filter_map(|e| data.machine_of(&e.name)?.power_w).sum::<f64>() / 1000.;
    planning::add_layout(ctx, &mut p, "standalone", "矿边红瓶与铜矿", main)?;
    p.power_kw = kw;
    p.steps[0].power_kw = kw;
    let step = &mut p.steps[0];
    step.params.insert("_skip_follow_up".into(), json!(true));
    p.warnings.push(format!("每分钟 30 瓶，{labs} 台实验室。后台代理或 MCP 在线时自动补料，详情见 dashboard.starter。正式总线实验室收到红瓶后可用 retire_starter=true 交接"));
    let mut out = planning::persist(ctx, p)?;
    out["form"] = json!("compact");
    out["reason"] = json!(why);
    out["copper"] = json!(if connected { "belt" } else { "character" });
    Ok(Ok(out))
}

fn live(ctx: &LogisticsContext, e: &Entity, slot: &str, item: &str) -> Result<i64> {
    let at = e.center();
    let result=ctx.bridge().call("inspect_entities",json!({"position":character::point(at),"radius":1,"names":[e.name],"surface":ctx.surface(),"ai_only":true}))?;
    let row = result
        .list_of("entities")
        .iter()
        .find(|r| character::read_point(r) == Some(at))
        .ok_or_else(|| Error::Command(format!("请检查矿边产线 {:?} 的 {}", at, e.name)))?;
    Ok(row[slot][item].as_i64().unwrap_or(0))
}

fn entities(p: &Plan) -> Result<Vec<Entity>> {
    Ok(serde_json::from_value(
        p.steps[0].params["entities"].clone(),
    )?)
}

fn stock(ctx: &LogisticsContext, p: &Plan) -> Result<Json> {
    let es = entities(p)?;
    let mut copper = None;
    let mut coal = i64::MAX;
    for e in &es {
        if e.name == FURNACE {
            coal = coal.min(live(ctx, e, "fuel", "coal")?);
        }
        if e.role == "sink" {
            let n = live(ctx, e, "chest", CU)?;
            copper = Some(n);
        }
    }
    Ok(supply_report(&p.id, copper, coal))
}

fn supply_report(id: &str, copper: Option<i64>, coal: i64) -> Json {
    let low = coal < 9 || copper.is_some_and(|n| n < 130);
    let mut report = json!({"id":id,"low":low,"min_fuel":coal,"copper_plates":copper});
    if low {
        report["next"] = json!(format!(
            "库存偏低，请立即执行 execute_plan(plan_id='{}') 补煤和铜板",
            id
        ));
    }
    report
}

pub(crate) fn dashboard(ctx: &LogisticsContext) -> Result<Option<Json>> {
    let active = ctx
        .with_snap(|s| s.plans.values().find(|p| active(p)).map(|p| p.plan.clone()))
        .flatten();
    active.map(|p| {
        let mut result = stock(ctx, &p)?;
        result["automatic"] = refill::status(ctx);
        Ok(result)
    }).transpose()
}

pub(super) fn supply(ctx: &LogisticsContext, p: &Plan, timeout: f64) -> Result<Json> {
    if p.steps[0].params.get("_retired") == Some(&Json::Bool(true)) {
        return Ok(json!({"retired":true}));
    }
    let worker = Character::new(ctx, ctx.settings().agent_id, timeout);
    let es = entities(p)?;
    let anchors: Vec<Tile> = es
        .iter()
        .filter(|e| e.name == POLE)
        .map(Entity::tile)
        .collect();
    if power::anchors_power_status(ctx, &anchors)? != power::AnchorPowerStatus::Powered {
        return Err(Error::Command("矿边产线未通电，请检查小电杆后续跑".into()));
    }
    let village = character::state(ctx)?;
    worker.idle()?;
    let mut fuel = Vec::new();
    let mut need = 0;
    for e in es.iter().filter(|e| e.name == FURNACE) {
        let n = live(ctx, e, "fuel", "coal")?;
        if n < 20 {
            fuel.push(e);
            need += 50 - n;
        }
    }
    if need > 0 {
        worker.coal(&village, need + 6)?;
        for e in fuel.into_iter().rev() {
            worker.put(
                e.center(),
                0.4,
                &[FURNACE],
                "fuel",
                &Stock::from([("coal".into(), 50)]),
                true,
            )?;
        }
    }
    if let Some(sink) = es.iter().find(|e| e.role == "sink") {
        let n = live(ctx, sink, "chest", CU)?;
        if n < 350 {
            worker.check_time()?;
            let batch = (1600 - n).min(800);
            let sources = es.iter().filter(|e| e.role == "source");
            let before = worker.inventory()?.get(CU).copied().unwrap_or_default();
            for e in sources {
                worker.collect(
                    e.center(),
                    0.4,
                    &[CHEST],
                    "chest",
                    &Stock::from([(CU.into(), before + batch)]),
                )?;
            }
            // Top up the first trip from the registered burner smelters while the new furnaces warm up.
            if n == 0 {
                if let Some(at) = character::read_point(&village["copper_center"]) {
                    worker.collect(
                        at,
                        8.,
                        &[FURNACE],
                        "output",
                        &Stock::from([(CU.into(), before + batch)]),
                    )?;
                }
            }
            let taken = worker.inventory()?.get(CU).copied().unwrap_or_default() - before;
            if taken <= 0 {
                return Err(Error::Command(
                    "铜矿出货箱暂无可取铜板，请检查供电、燃料和背包，待出货后续跑".into(),
                ));
            }
            worker.put(
                sink.center(),
                0.4,
                &[CHEST],
                "chest",
                &Stock::from([(CU.into(), taken)]),
                false,
            )?;
            let now = live(ctx, sink, "chest", CU)?;
            if now <= n {
                return Err(Error::Command("铜板未送达，请检查路径后续跑".into()));
            }
        }
    }
    stock(ctx, p)
}

fn active(p: &PlanRecord) -> bool {
    p.product == START
        && p.status == "done"
        && p.plan
            .steps
            .first()
            .is_some_and(|s| s.params.get("_retired") != Some(&Json::Bool(true)))
}

pub(super) fn research(
    ctx: &LogisticsContext,
    old: &IndexMap<String, PlanRecord>,
    packs: &[String],
    tech: &str,
    spec: &Json,
) -> Result<Option<Json>> {
    if !packs.iter().any(|item| item == RED) {
        return Ok(None);
    }
    let Some(starter) = old.values().find(|p| active(p)) else {
        return Ok(None);
    };
    if old.values().any(|p| p.product == RED && p.status == "done") {
        return Ok(None);
    }
    let labs = entities(&starter.plan)?
        .iter()
        .filter(|e| e.name == "lab")
        .count() as i64;
    if packs.len() == 1 && labs >= spec["labs"].as_i64().unwrap_or(1) {
        let mut p = planning::new_plan(ctx, tech, 1., old);
        let mut step =
            crate::world::PlanStep::new("queue-research", "research", "复用矿边红瓶实验室");
        step.params.insert("techs".into(), json!([tech]));
        p.steps.push(step);
        p.warnings.push(format!("保持代理或 MCP 在线给小产线 {} 自动补料", starter.plan_id));
        let mut out = planning::persist(ctx, p)?;
        out["starter"] = json!(starter.plan_id);
        return Ok(Some(out));
    }
    Err(Error::Command(format!("矿边红瓶 {} 只供本地实验室。请先用 form=bus、labs=4 建正式红瓶并确认新实验室收到红瓶，再对小产线执行 retire_starter=true，之后继续科研",starter.plan_id)))
}

fn pending_retirement<'a>(jobs: &'a [Json], label: &str) -> Option<&'a Json> {
    jobs.iter().rev().find(|j| j["label"] == label &&
        matches!(j["state"].as_str(), Some("running" | "queued")))
}

pub(crate) fn retire(
    ctx: &LogisticsContext,
    id: &str,
    mode: Option<BuildMode>,
    timeout: f64,
) -> Result<Json> {
    let store = district::store(ctx)?;
    let surf = ctx.surface();
    let _lock = store.lock_game_mutation(Some(&surf))?;
    let old = store.plans(Some(&surf))?;
    let cur = old
        .get(id)
        .filter(|p| p.product == START && p.status == "done")
        .ok_or_else(|| Error::Command("需要已建成的小产线计划号".into()))?;
    if !active(cur) {
        return Ok(json!({"retired":true,"id":id}));
    }
    let mode = mode.unwrap_or_else(|| ctx.perception.build_policy().0);
    if mode == BuildMode::Ghost || !old.values().any(|p| p.product == RED && p.status == "done") {
        return Err(Error::Command("请先实体建成正式红瓶总线和实验室".into()));
    }
    let mut fed = false;
    for (x, y, packs) in planning::lab_block_feeds(ctx, &surf) {
        if !packs.iter().any(|p| p == RED) {
            continue;
        }
        let check=ctx.bridge().call("inspect_entities",json!({"surface":surf,"position":{"x":x as f64+0.5,"y":y as f64+0.5},"radius":1,"ai_only":true,"names":["lab","biolab"]}))?;
        if check
            .list_of("entities")
            .iter()
            .any(|e| e["input"][RED].as_i64().unwrap_or(0) > 0)
        {
            fed = true;
            break;
        }
    }
    if !fed {
        return Err(Error::Command("总线实验室尚未实收红瓶，保留小产线".into()));
    }
    let es = entities(&cur.plan)?;
    let owner = format!("{id}:{}", cur.plan.steps[0].id);
    let tiles: Vec<_> = es.iter().flat_map(Entity::tiles).collect();
    let assets = store
        .with_snapshot(Some(&surf), |s| {
            let ids = s.asset_ledger().ai_asset_ids_at_tiles(&tiles);
            (ids.len() == es.len() && ids.iter().all(|k| s.assets.assets[k].module_id == owner))
                .then_some(ids)
        })?
        .ok_or_else(|| Error::Command("小产线资产已变化，请核对再拆".into()))?;
    let label = format!("retire:{id}");
    let jobs = ctx.bridge().call("job_status", json!({}))?;
    let cur = refill::disable_locked(ctx, cur)?;
    // The builder searches the original AI-only boxes again, skipping empty ones.
    let job = match pending_retirement(crate::core::utils::lua_list(&jobs), &label)
    {
        Some(j) => j["id"].as_i64(),
        None => {
            let diff = crate::geometry::bus_layout::Diff {
                add: vec![],
                remove: es,
            };
            let reply = ctx.bridge().call(
                "build",
                super::placement::request(ctx, &diff, &surf, &label, mode.as_str()),
            )?;
            reply["job"].as_i64().filter(|_| reply["accepted"] == true)
        }
    }
    .ok_or_else(|| Error::Command("未受理小产线拆除任务".into()))?;
    let state = ctx.wait_job(job, timeout)?;
    if state["state"] != "done" {
        return Ok(json!({"ok":false,"job":state}));
    }
    let mut tx = crate::world::WorldTransaction::new(label);
    tx.remove_assets = assets;
    let mut p = cur.plan.clone();
    p.steps[0].params.insert("_retired".into(), json!(true));
    crate::world::WorldStore::stage_plan_update(&mut tx, &cur, &p);
    store.commit_tx(&tx, Some(&surf))?;
    Ok(json!({"retired":true,"id":id,"job":job}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_only_resumes_a_live_retirement() {
        let mut jobs: Vec<_> = ["failed","cancelled","done","blocked"].map(|s| json!({"label":"retire:p1","state":s})).into();
        assert!(pending_retirement(&jobs,"retire:p1").is_none());
        jobs.push(json!({"label":"retire:p1","state":"running","id":21}));
        assert_eq!(pending_retirement(&jobs,"retire:p1").unwrap()["id"],21);
        assert!(pending_retirement(&jobs,"retire:p2").is_none());
    }
    #[test]
    fn stock_warning_has_a_replay_target() {
        assert_eq!(supply_report("p7", None, 9)["low"], false);
        assert_eq!(supply_report("p7", Some(130), 9)["low"], false);
        assert_eq!(supply_report("p7", None, 8)["low"], true);
        assert!(supply_report("p7", Some(129), 30)["next"].as_str().unwrap().contains("p7"));
    }
    #[test]
    fn retired_starter_is_not_a_research_source() {
        let mut plan = Plan::new("p1", START, 0.5);
        plan.steps.push(crate::world::PlanStep::new("s1", "standalone", "矿边红瓶"));
        let mut record = PlanRecord { plan_id:"p1".into(), product:START.into(), rate:0.5, status:"done".into(), pending_hooks:vec![], plan };
        assert!(active(&record));
        record.plan.steps[0].params.insert("_retired".into(),json!(true));
        assert!(!active(&record));
    }
    #[test]
    fn auto_is_only_for_small_standalone_red() {
        let mut spec = json!({"rate":0.5});
        assert!(choose(&spec, false, true).0);
        assert!(!choose(&spec, true, true).0);
        assert!(!choose(&spec, false, false).0);
        spec["rate"] = json!(0.51);
        assert!(!choose(&spec, false, true).0);
        spec["rate"] = json!(0.5);
        spec["form"] = json!("bus");
        assert!(!choose(&spec, false, true).0);
    }
    #[test]
    fn copper_cost_counts_round_trips() {
        assert!(use_belt(20, 1600));
        assert!(!use_belt(20, 400));
        assert!(!use_belt(250, 1600));
    }
    #[test]
    fn powered_thirty_per_minute_in_all_orientations() {
        let data = crate::rules::gamedata::bundled_space_age();
        for rot in 0..4 {
            let iron = line(&data, 4).unwrap().rotated(rot).unwrap();
            let copper = smelt(&data, 2, true).unwrap().rotated(rot).unwrap();
            assert_eq!(iron.count()[ASM], 6);
            assert_eq!(iron.count()[BELT], 41);
            assert_eq!(iron.count()[FURNACE], 4);
            assert_eq!(copper.count()[FURNACE], 2);
            for l in [iron, copper] {
                assert!(l.collisions().is_empty());
                let report = crate::geometry::templates::base::check_power(&l, &data, &[]);
                assert!(report.ok(), "{:?} {}", report.unpowered, report.components);
            }
        }
    }
}
