use super::registry::{self, Parsed};
use crate::core::{BuildMode, Error, Json, Result};
use crate::execution::{district, plan_run, planning, Runtime};
use crate::world::WorldTransaction;
use indexmap::IndexMap;
use serde_json::json;

const FACTORY: &[&str] = &["production", "research", "nuclear", "smelting", "module", "modular_plan", "power", "mall", "bot_cell",
    "quality_upcycle", "high_beacon", "molten_foundry"];
const EXECUTE: &[&str] = &[
    "run",
    "ghost_status",
    "activate_trains",
    "flush_hooks",
    "set_research",
    "resume_jobs",
    "demolish_module",
    "abandon_plan",
];

pub(super) fn restrict_schema(tool: &mut Json) {
    if tool["name"] == "plan_factory" {
        tool["inputSchema"]["properties"]["goal_type"]["enum"] = json!(FACTORY);
    } else {
        let options = &mut tool["inputSchema"]["properties"]["options"];
        if let Some(actions) = options.pointer_mut("/anyOf/0/properties/action") {
            actions["enum"] = json!(EXECUTE);
        }
    }
}

fn alias<'a>(a: &'a Json, b: &'a Json, name: &str) -> Result<Option<&'a str>> {
    let a = a.as_str();
    let b = b.as_str();
    if a.is_some() && b.is_some() && a != b {
        return Err(Error::Command(format!("不能同时使用不同的 {name}")));
    }
    Ok(a.or(b))
}

pub(super) fn factory(rt: &Runtime, args: &Parsed) -> Result<Json> {
    let goal = args.get("goal_type").as_str().unwrap();
    if !FACTORY.contains(&goal) {
        return Err(Error::Command(format!("暂不支持建厂分支 {goal}")));
    }
    let spec = Json::Object(args.payload.clone());
    if goal == "modular_plan" {
        return plan_modular(rt, &spec);
    }
    if goal == "mall" && spec["tier"] == "bus_seed" {
        return crate::execution::bootstrap::seed_workshop(&rt.logistics, &spec);
    }
    if matches!(goal, "bot_cell" | "quality_upcycle" | "high_beacon" | "molten_foundry")
        || (goal == "mall" && spec["tier"] != "bus")
    {
        return crate::execution::bots::plan(&rt.logistics, goal, &spec, !rt.agent_mode);
    }
    let mut preview = planning::plan(&rt.logistics, goal, &spec)?;
    if !matches!(goal, "power" | "smelting" | "module") { return Ok(preview); }
    let ctx = &rt.logistics;
    let id = preview["id"].as_str().expect("persisted construction plan").to_owned();
    let mode = spec["build_mode"].as_str().and_then(BuildMode::parse);
    let run = plan_run::run(ctx,&id,plan_run::Options {mode,max_steps:64,wait:!rt.agent_mode,timeout:600.0})?;
    let record = plan_run::record(ctx,&id)?;
    for step in &record.plan.steps {
        if let Some(previous) = step.params.get("_upstream_missing") {
            preview["upstream_missing"]=previous.clone();
        }
        if let Some(ports)=step.params.get("_ports").and_then(Json::as_array) {
            if let Some(fuel)=ports.iter().find(|p|p["port"]=="fuel") {
                preview["fuel_port"]=fuel.clone();
            }
        }
    }
    preview["plan"]=json!(id);
    for key in ["ok","in_progress","left","results","power_link"] {
        if let Some(value)=run.get(key) { preview[key]=value.clone(); }
    }
    preview["built"]=json!(run["left"].as_array().is_some_and(Vec::is_empty) && run["ok"] != false
        && run["in_progress"].is_null());
    Ok(preview)
}

fn plan_modular(rt: &Runtime, spec: &Json) -> Result<Json> {
    use crate::geometry::{
        modular_plan::{plan_modular_subfactory, ModularPlanRequest},
        solver::Assembler,
    };
    let ctx = &rt.logistics;
    let mut warnings = Vec::new();
    if let Err(err) = ctx.perception.refresh_tech_if_stale(5.0) {
        let reason: String = err.to_string().chars().take(60).collect();
        warnings.push(format!("游戏未连接，按内置数据离线规划（{reason}）"));
    }
    let (data, tech) = ctx.data_and_tech();
    let surface = ctx.surface();

    let mut goals: IndexMap<String, f64> = IndexMap::new();
    if let Some(obj) = spec.get("goals").and_then(Json::as_object) {
        for (item, rate) in obj {
            let val = rate
                .as_f64()
                .ok_or_else(|| Error::Command(format!("goals.{item} 必须是正数")))?;
            goals.insert(item.clone(), val);
        }
    }
    if let Some(product) = spec.get("product").and_then(Json::as_str) {
        let trimmed = product.trim();
        if !trimmed.is_empty() {
            let rate = spec.get("rate").and_then(Json::as_f64).unwrap_or(1.0);
            goals.entry(trimmed.to_owned()).or_insert(rate);
        }
    }
    if goals.is_empty() {
        return Err(Error::Command(
            "modular_plan 需要指定 product 或 goals（目标产物与产率）".into(),
        ));
    }

    let mut req = ModularPlanRequest::new(goals);
    req.solve.assembler = match spec.get("machine_tier") {
        Some(Json::String(s)) if s.trim().chars().all(|c| c.is_ascii_digit()) => {
            Assembler::Name(format!("assembling-machine-{}", s.trim()))
        }
        Some(Json::String(s)) => Assembler::Name(s.clone()),
        Some(Json::Number(n)) => Assembler::Speed(n.as_f64().unwrap()),
        _ => Assembler::Name(tech.best("assembler", &data, None)),
    };
    req.solve.furnace = tech.best("furnace", &data, None);
    req.solve.unlocked_machines = Some(
        data.machines
            .keys()
            .chain(data.sa_machines.keys())
            .filter(|machine| tech.entity_enabled(machine, &data))
            .cloned()
            .collect(),
    );
    req.solve.belt = spec
        .get("belt_tier")
        .and_then(Json::as_f64)
        .unwrap_or_else(|| data.belts[&tech.best("belt", &data, None)].items_per_s);
    req.solve.inputs = if let Some(arr) = spec.get("inputs").and_then(Json::as_array) {
        arr.iter()
            .filter_map(Json::as_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    } else if let Some(bus) = ctx.bus_state_on(&surface, None) {
        bus.lanes
            .into_iter()
            .map(|l| l.item)
            .filter(|item| !req.goals.contains_key(item))
            .collect()
    } else {
        vec![]
    };
    req.solve.modules = spec
        .get("modules")
        .and_then(Json::as_str)
        .unwrap_or("none")
        .to_owned();
    let mut available: Vec<String> = data
        .modules
        .keys()
        .filter(|name| tech.recipe_enabled(name))
        .cloned()
        .collect();
    available.sort();
    req.solve.module_items = available;
    req.solve.beacons = match spec.get("beacons") {
        Some(Json::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Json::Bool(true)) => 4,
        _ => 0,
    };
    req.solve.surface = Some(surface);
    if let Some(n) = spec.get("max_machines_per_module").and_then(Json::as_i64) {
        req.max_machines_per_module = n;
    }
    if let Some(u) = spec.get("max_belt_utilization").and_then(Json::as_f64) {
        req.max_belt_utilization = u;
    }
    if let Some(c) = spec.get("copies").and_then(Json::as_i64) {
        req.copies_override = Some(c);
    }
    if let Some(g) = spec.get("grid_unit").and_then(Json::as_i64) {
        req.grid_unit = g;
    }
    if let Some(co) = spec.get("co_locate").and_then(Json::as_bool) {
        req.co_locate_single_consumer = co;
    }

    let mut plan = plan_modular_subfactory(&req, &data)
        .map_err(|e| Error::Command(e.to_string()))?;
    warnings.extend(plan.warnings);
    plan.warnings = warnings;
    serde_json::to_value(plan).map_err(|e| Error::Command(e.to_string()))
}

pub(super) fn defense(rt: &Runtime, args: &Parsed) -> Result<Json> {
    let action = args.get("action").as_str().unwrap();
    crate::execution::defense::run(&rt.logistics, action, &Json::Object(args.payload.clone()), !rt.agent_mode)
}

pub(super) fn evolve(rt: &Runtime, args: &Parsed) -> Result<Json> {
    let action = args.get("action").as_str().unwrap();
    if !crate::execution::evolution::ACTIONS.contains(&action) {
        return Err(Error::Command(format!("暂不支持演进动作 {action}")));
    }
    crate::execution::evolution::run(&rt.logistics, action, &Json::Object(args.payload.clone()), !rt.agent_mode)
}

pub(super) fn bootstrap(rt: &Runtime, args: &Parsed) -> Result<Json> {
    let stage = args.get("stage").as_str().unwrap();
    crate::execution::bootstrap::run_stage(&rt.logistics, stage, &Json::Object(args.payload.clone()))
}

pub(super) fn execute(rt: &Runtime, args: &Parsed) -> Result<Json> {
    let ctx = &rt.logistics;
    ctx.perception.ensure_live()?;
    let action = args.p("action").as_str().unwrap_or("run");
    let id = alias(args.get("plan_id"), args.p("plan_id"), "plan_id")?;
    if id.is_some() && !matches!(action, "run" | "ghost_status" | "abandon_plan") {
        return Err(Error::Command(format!("{action} 不接受 plan_id")));
    }
    match action {
        "run" => {
            let id = id.ok_or_else(|| Error::Command("需要 plan_id".into()))?;
            if args.p("retire_starter") == true {
                return crate::execution::starter_line::retire(ctx, id,
                    args.p("build_mode").as_str().and_then(BuildMode::parse),
                    args.p("step_timeout_s").as_f64().unwrap());
            }
            plan_run::run(
                ctx,
                id,
                plan_run::Options {
                    mode: args.p("build_mode").as_str().and_then(BuildMode::parse),
                    max_steps: args.p("max_steps").as_u64().unwrap() as usize,
                    wait: args.p("wait_character") == true && !rt.agent_mode,
                    timeout: args.p("step_timeout_s").as_f64().unwrap(),
                },
            )
        }
        "abandon_plan" => {
            let id = id.ok_or_else(|| Error::Command("需要 plan_id".into()))?;
            plan_run::abandon(ctx, id)
        }
        "ghost_status" => {
            let mut data = json!({"surface":ctx.surface()});
            if let Some(id) = id {
                plan_run::record(ctx, id)?;
                data["label_prefix"] = json!(id);
            }
            ctx.bridge().call("ghost_status", data)
        }
        "demolish_module" => match args.p("module_id").as_str() {
            None => crate::execution::demolish::list(ctx, args.p("district_id").as_str()),
            Some(module) => crate::execution::demolish::module(
                ctx,
                args.p("district_id").as_str(),
                module,
                args.p("build_mode").as_str(),
                args.p("dry_run") == true,
            ),
        },
        "activate_trains" => plan_run::activate(ctx, args.p("build_mode").as_str()),
        "flush_hooks" => crate::execution::hooks::flush(ctx,args.p("on_event").as_str()),
        "set_research" => {
            let tech = alias(args.p("tech_name"), args.p("tech"), "tech_name")?
                .ok_or_else(|| Error::Command("需要 tech_name".into()))?;
            let _lease = district::store(ctx)?.lock_game_mutation(Some(&ctx.surface()))?;
            let state = ctx.bridge().call("set_research", json!({"tech":tech,"mode":args.p("mode")}))?;
            if !plan_run::research_queued(&state, tech) && !plan_run::already_researched(&state, tech) {
                return Err(Error::Command(describe_research_queue_failure(tech, &state, &ctx.tech())));
            }
            Ok(state)
        }
        "resume_jobs" => plan_run::resume(
            ctx,
            args.p("max_jobs").as_u64().unwrap() as usize,
            args.p("timeout_s").as_f64().unwrap(),
        ),
        _ => Err(Error::Command(format!("暂不支持执行分支 {action}"))),
    }
}

pub(super) fn context(rt: &Runtime, args: &Parsed) -> Result<Json> {
    let ctx = &rt.logistics;
    let store = district::store(ctx)?;
    let active = ctx.surface();
    let target = args.get("surface").as_str();
    let name = alias(args.get("district"), args.p("bus_id"), "district")?;
    let action = args.get("action").as_str().unwrap();
    if name.is_some() && !matches!(action, "create_district" | "switch_district") {
        return Err(Error::Command(format!("{action} 不接受 district")));
    }
    if target.is_some() && !matches!(action, "list_districts" | "switch_surface") {
        return Err(Error::Command(format!("{action} 不接受 surface")));
    }
    let _lock = if action == "list_districts" {
        None
    } else {
        Some(store.lock_game_mutation(Some(&active))?)
    };
    match action {
        "list_districts" => {
            let query = registry::parse_tool_args(
                "world_observe",
                &json!({"scope":"districts","params":{"surface":target}}),
            )
            .map_err(Error::Command)?;
            super::observe::run(rt, &query)
        }
        "switch_surface" => {
            let target = target.ok_or_else(|| Error::Command("需要 surface".into()))?;
            let mut valid = ctx
                .perception
                .list_raw_surfaces(&store.list_known_surfaces())
                .iter()
                .any(|row| row["name"].as_str() == Some(target));
            if !valid && matches!(target, "vulcanus" | "fulgora" | "gleba" | "aquilo") {
                ctx.bridge()
                    .call("ensure_planet_surface", json!({"planet": target}))
                    .map_err(|e| Error::Command(format!("无法切换并初始化星球表面 {target}：{e}")))?;
                valid = ctx
                    .perception
                    .list_raw_surfaces(&store.list_known_surfaces())
                    .iter()
                    .any(|row| row["name"].as_str() == Some(target));
            }
            if !valid {
                return Err(Error::Command(format!("找不到表面 {target}")));
            }
            ctx.s.write().unwrap().surface = target.into();
            let did = ctx.active_district_id();
            Ok(
                json!({"surface":target,"planet":crate::rules::surface_ctx::canonical_planet(target),
                "world_file":store.path_for(Some(target)),"district":did,"has_bus":ctx.bus_state(None).is_some()}),
            )
        }
        "switch_district" => {
            let name = name.ok_or_else(|| Error::Command("需要 district".into()))?;
            let id = district::district_id(name)?;
            if ctx.bus_state(Some(&id)).is_none() {
                return Err(Error::Command(format!("找不到工业区 {name}")));
            }
            let mut tx = WorldTransaction::new(format!("switch:{id}"));
            tx.set_active_district = Some(id.clone());
            store.commit_tx(&tx, Some(&active))?;
            Ok(json!({"surface":active,"district":id,"state_file":store.path_for(Some(&active))}))
        }
        "create_district" | "init_bus" => {
            let owner = if action == "create_district" {
                let id = district::district_id(
                    name.ok_or_else(|| Error::Command("需要 district".into()))?,
                )?;
                if ctx.bus_state(Some(&id)).is_some() {
                    return Err(Error::Command(format!("工业区 {id} 已存在")));
                }
                ctx.with_district(&id)
            } else {
                ctx.clone()
            };
            ctx.perception.ensure_live()?;
            let (x, y) = (args.p("origin_x").as_i64(), args.p("origin_y").as_i64());
            if x.is_some() != y.is_some() {
                return Err(Error::Command("origin_x、origin_y 需要同时指定".into()));
            }
            let lanes: Vec<String> = args
                .payload
                .get("initial_lanes")
                .filter(|v| !v.is_null())
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default();
            let supply: IndexMap<String, f64> = args
                .payload
                .get("supply")
                .filter(|v| !v.is_null())
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default();
            let (width, depth) = (args.p("width").as_i64(), args.p("depth").as_i64());
            if (width.is_some() || depth.is_some()) && x.is_some() {
                return Err(Error::Command("width、depth 用于自动选址，不能和 origin_x、origin_y 同时指定".into()));
            }
            let mut response = district::init_sized(
                &owner, x.zip(y), &lanes, &supply, args.p("belt").as_str(), width, depth,
            )?;
            response["district"] = json!(owner.active_district_id());
            response["state_file"] = json!(store.path_for(Some(&active)));
            Ok(response)
        }
        _ => unreachable!(),
    }
}


fn describe_research_queue_failure(
    tech_name: &str,
    state: &Json,
    tech_state: &crate::rules::TechState,
) -> String {
    const MAX_QUEUE: usize = 7;
    let queue_len = state
        .get("queue")
        .and_then(Json::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let queued: std::collections::HashSet<&str> = state
        .get("queue")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter_map(Json::as_str)
        .collect();
    if let Some(tech) = tech_state.techs.get(tech_name) {
        if let Some(trigger) = tech.trigger.as_deref() {
            return format!("科技 {tech_name} 需要游戏动作触发（{trigger}），不能直接加入研究队列");
        }
        let mut missing_triggers = Vec::new();
        let mut missing_prereqs = Vec::new();
        for prereq in &tech.prereqs {
            if tech_state.researched(prereq) || queued.contains(prereq.as_str()) {
                continue;
            }
            if let Some(pt) = tech_state.techs.get(prereq) {
                if let Some(tr) = pt.trigger.as_deref() {
                    missing_triggers.push(format!("{prereq}({tr})"));
                    continue;
                }
            }
            missing_prereqs.push(prereq.clone());
        }
        if !missing_triggers.is_empty() {
            return format!(
                "科技 {tech_name} 的前置科技需要先完成游戏动作触发：{}",
                missing_triggers.join(", ")
            );
        }
        if queue_len >= MAX_QUEUE {
            return format!(
                "研究队列已满（{queue_len}/{MAX_QUEUE}），无法加入 {tech_name}；请等待当前研究完成或使用 mode=front / mode=replace"
            );
        }
        if !missing_prereqs.is_empty() {
            return format!(
                "科技 {tech_name} 缺少未就绪前置：{}（当前队列 {queue_len}/{MAX_QUEUE}）",
                missing_prereqs.join(", ")
            );
        }
    }
    if queue_len >= MAX_QUEUE {
        return format!(
            "研究队列已满（{queue_len}/{MAX_QUEUE}），无法加入 {tech_name}；请等待当前研究完成或使用 mode=front / mode=replace"
        );
    }
    format!("游戏未将 {tech_name} 加入研究队列（当前队列 {queue_len}/{MAX_QUEUE}），请核对前置和研究触发条件")
}

#[cfg(test)]
mod bootstrap_stage_schema_tests {
    use super::{describe_research_queue_failure, registry::parse_tool_args};
    use crate::rules::tech::{Tech, TechState};
    use serde_json::json;

    #[test]
    fn set_research_failure_message_distinguishes_full_queue_and_missing_prereqs() {
        let mut ts = TechState::default();
        ts.techs.insert(
            "landfill".into(),
            Tech { name: "landfill".into(), researched: false, prereqs: vec!["logistic-science-pack".into()], ..Default::default() },
        );
        ts.techs.insert(
            "logistic-science-pack".into(),
            Tech { name: "logistic-science-pack".into(), researched: true, ..Default::default() },
        );
        ts.techs.insert(
            "plastics".into(),
            Tech { name: "plastics".into(), researched: false, ..Default::default() },
        );
        ts.techs.insert(
            "advanced-circuit".into(),
            Tech { name: "advanced-circuit".into(), researched: false, prereqs: vec!["plastics".into()], ..Default::default() },
        );
        let full_q = json!({"queue": ["t1","t2","t3","t4","t5","t6","t7"]});
        let msg_full = describe_research_queue_failure("landfill", &full_q, &ts);
        assert!(msg_full.contains("7/7") && msg_full.contains("已满"), "{msg_full}");

        let short_q = json!({"queue": ["t1","t2"]});
        let msg_prereq = describe_research_queue_failure("advanced-circuit", &short_q, &ts);
        assert!(msg_prereq.contains("plastics") && !msg_prereq.contains("已满"), "{msg_prereq}");
    }

    #[test]
    fn starter_schema_rejects_unknown_forms_and_defaults_to_auto() {
        let mut arg = json!({"goal_type":"production","spec":{"product":"automation-science-pack","rate":0.5}});
        assert_eq!(parse_tool_args("plan_factory",&arg).unwrap().p("form"), "auto");
        arg["spec"]["form"] = json!("compact");
        assert!(parse_tool_args("plan_factory",&arg).is_ok());
        arg["spec"]["form"] = json!("other");
        assert!(parse_tool_args("plan_factory",&arg).is_err());
        assert!(parse_tool_args("execute_plan",&json!({"plan_id":"p1","options":{"retire_starter":true}})).is_ok());
        assert!(parse_tool_args("bootstrap_starter",&json!({"stage":"red_science","options":{"prepare_only":true}})).is_ok());
    }

    #[test]
    fn bootstrap_starter_accepts_all_self_contained_stages_and_rejects_bad_keys() {
        assert!(parse_tool_args("bootstrap_starter", &json!({"stage": "power", "options": {"boilers": 4}})).is_ok());
        assert!(parse_tool_args("bootstrap_starter", &json!({"stage": "red_science", "options": {"target_rate": 0.5}})).is_ok());
        for stage in [
            "green_science",
            "blue_science",
            "rocket",
            "platform",
            "vulcanus",
            "fulgora",
            "gleba",
            "aquilo",
        ] {
            let parsed = parse_tool_args("bootstrap_starter", &json!({"stage": stage, "options": {"dry_run": true}}))
                .unwrap_or_else(|e| panic!("{stage}: {e}"));
            assert_eq!(parsed.get("stage"), stage);
            assert_eq!(parsed.p("dry_run"), true);
        }
        assert!(parse_tool_args("bootstrap_starter", &json!({"stage": "power", "options": {"layout": "science"}})).is_err());
        assert!(parse_tool_args("bootstrap_starter", &json!({"stage": "unknown"})).is_err());
    }
}
