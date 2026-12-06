use super::registry::Parsed;
use crate::core::utils::{py_round, py_round0, Error, Json, JsonExt, Map, Result};
use crate::execution::Runtime;
use crate::geometry::{
    solver::{calculate_production, Assembler},
    upgrade_math::upgrade_hint_entities,
};
use serde_json::json;

pub(super) type Handler = fn(&Runtime, &Parsed) -> Result<Json>;

pub(super) fn handler(name: &str) -> Option<Handler> {
    Some(match name {
        "world_observe" => super::observe::run,
        "calc_ratio" => calc_ratio,
        "plan_logistics" => super::logistics::run,
        "plan_factory" => super::plans::factory,
        "bootstrap_starter" => super::plans::bootstrap,
        "evolve_factory" => super::plans::evolve,
        "plan_defense" => super::plans::defense,
        "execute_plan" => super::plans::execute,
        "satisfy_research_trigger" => satisfy_research_trigger,
        "world_context" => super::plans::context,
        "plan_terrain" => super::terrain::run,
        "manage_engineers" => super::engineers::run,
        "space_ops" => super::space::run,
        "chat_player" => chat_player,
        "world_events" => world_events,
        _ => return None,
    })
}

pub(super) fn invoke(rt: &Runtime, name: &str, args: &Json, parsed: &Parsed, handler: Handler) -> Result<Json> {
    crate::core::taskctl::checkpoint()?;
    rt.logistics.bridge().begin_request();
    super::registry::guard_instant_override(&rt.logistics.perception, name, args)
        .map_err(Error::Command)?;
    handler(rt, parsed)
}

pub(super) fn error(err: Error) -> Json {
    let message = if err.is_command() { err.to_string() } else { format!("{}: {}", err.type_name(), err) };
    json!({"error":message})
}

fn chat_player(rt: &Runtime, a: &Parsed) -> Result<Json> {
    rt.logistics
        .bridge()
        .call("chat_reply", json!({"message": a.get("message")}))
}

fn is_awaiting_trigger_state(state: Option<&str>) -> bool {
    matches!(
        state,
        Some(
            "awaiting_robot"
                | "awaiting_mining"
                | "awaiting_extractor_build"
                | "awaiting_build"
                | "awaiting_craft"
                | "awaiting_producer_build"
        )
    )
}

fn is_craft_warming_up(status: &Json) -> bool {
    if status["state"].as_str() != Some("craft_stalled") {
        return false;
    }
    let machines = &status["machines"];
    machines["missing_ingredients"].as_u64().unwrap_or(0) > 0
        && machines["unpowered"].as_u64().unwrap_or(0) == 0
        && machines["frozen"].as_u64().unwrap_or(0) == 0
}

fn enrich_trigger_status(status: &mut Json) {
    let Some(obj) = status.as_object_mut() else {
        return;
    };
    if obj.contains_key("recommended_action") {
        return;
    }
    let (action, hint): (Option<String>, Option<String>) = {
        let state = obj.get("state").and_then(Json::as_str).unwrap_or("");
        let tech = obj.get("tech").and_then(Json::as_str).unwrap_or("");
        match state {
            "mining_machine_required" => {
                let res = obj
                    .get("resources")
                    .and_then(Json::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Json::as_str)
                    .unwrap_or("resource");
                let kind = obj
                    .get("extractor_kind")
                    .and_then(Json::as_str)
                    .unwrap_or("mining-drill");
                let tool = if kind == "pumpjack" {
                    format!(
                        "plan_factory(goal_type=\"production\", spec={{\"product\": \"{res}\", \"mine\": true}})"
                    )
                } else {
                    format!("plan_logistics(kind=\"mining\", spec={{\"item\": \"{res}\"}})")
                };
                (
                    Some(tool),
                    Some(format!(
                        "触发科技 {tech} 需要通过 {kind} 开采资源 {res}（可规划采矿/抽油产线或在有机器人的施工网中备齐 {kind} 后重试）"
                    )),
                )
            }
            "extractor_needs_attention" => {
                let kind = obj
                    .get("extractor_kind")
                    .and_then(Json::as_str)
                    .unwrap_or("mining-drill");
                let statuses = obj
                    .get("extractors")
                    .and_then(|v| v.get("statuses"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                (
                    Some("plan_logistics(kind=\"power_link\", spec={})".into()),
                    Some(format!(
                        "目标资源上已有 {kind} 但未正常运行（statuses={statuses}），请先接通供电/燃料或疏通输出后再核对"
                    )),
                )
            }
            "missing_build_item" => {
                let item = obj.get("item").and_then(Json::as_str).unwrap_or("entity");
                let needed = obj.get("needed_items").and_then(Json::as_u64).unwrap_or(1);
                let avail = obj.get("available_items").and_then(Json::as_u64).unwrap_or(0);
                let builder = obj
                    .get("builder")
                    .and_then(Json::as_str)
                    .unwrap_or("construction_robot");
                let act = if builder == "platform_hub" {
                    format!(
                        "向轨道平台枢纽运送 {item}×{needed}（已放虚影，由平台枢纽自动建造，严禁 create_entity 直建）"
                    )
                } else {
                    format!("向施工机器人网络补充 {item}×{needed}（已放虚影，由建筑机器人自动建造）")
                };
                (
                    Some(act),
                    Some(format!(
                        "触发科技 {tech} 的虚影已就绪，但真实库存不足（{item}: {avail}/{needed}）"
                    )),
                )
            }
            "needs_space_platform" => (
                Some("space_ops(action=\"launch_platform\", spec={})".into()),
                Some(format!(
                    "触发科技 {tech} 需要在太空平台上放置虚影并由平台枢纽建造，请先发射太空平台"
                )),
            ),
            "production_required" => {
                if let Some(item) = obj.get("item").and_then(Json::as_str) {
                    let req = obj.get("required_count").and_then(Json::as_u64).unwrap_or(1);
                    let rem = obj.get("remaining_count").and_then(Json::as_u64).unwrap_or(req);
                    (
                        Some(format!(
                            "plan_factory(goal_type=\"production\", spec={{\"product\": \"{item}\", \"rate\": 0.5}})"
                        )),
                        Some(format!(
                            "触发科技 {tech} 需要机器生产 {item} 达 {req} 件（当前还差 {rem} 件），未检测到正在生产该物品的机器"
                        )),
                    )
                } else if let Some(fluid) = obj.get("fluid").and_then(Json::as_str) {
                    let req = obj.get("required_amount").and_then(Json::as_u64).unwrap_or(1);
                    (
                        Some(format!(
                            "plan_factory(goal_type=\"production\", spec={{\"product\": \"{fluid}\", \"rate\": 1.0}})"
                        )),
                        Some(format!(
                            "触发科技 {tech} 需要机器生产流体 {fluid} 达 {req} 单位，未检测到运行中的产线"
                        )),
                    )
                } else {
                    (None, None)
                }
            }
            "craft_stalled" => {
                let item = obj
                    .get("item")
                    .or_else(|| obj.get("fluid"))
                    .and_then(Json::as_str)
                    .unwrap_or("target");
                let req = obj.get("required_count").and_then(Json::as_u64).unwrap_or(1);
                let prog = obj.get("progress_count").and_then(Json::as_u64).unwrap_or(0);
                let statuses = obj
                    .get("machines")
                    .and_then(|v| v.get("statuses"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                (
                    Some("world_observe(scope=\"audit\")".into()),
                    Some(format!(
                        "产线已部署但 {item} 生产停滞（触发进度 {prog}/{req}，machines.statuses={statuses}），请检查缺料/满仓/断电/结冻"
                    )),
                )
            }
            "platform_launch_required" => (
                Some("space_ops(action=\"launch_platform\", spec={})".into()),
                Some(format!("触发科技 {tech} 需要通过火箭发射井创建太空平台")),
            ),
            "waiting_for_prerequisites" => {
                let prereqs: Vec<&str> = obj
                    .get("prerequisites")
                    .and_then(Json::as_array)
                    .map(|arr| arr.iter().filter_map(Json::as_str).collect())
                    .unwrap_or_default();
                (
                    None,
                    Some(format!("科技 {tech} 尚有未完成前置：{}", prereqs.join(", "))),
                )
            }
            "needs_construction_network" => (
                Some("plan_logistics(kind=\"robonet\", spec={})".into()),
                Some(format!(
                    "触发科技 {tech} 的目标位置未覆盖含建筑机器人的施工网络，请先部署机器人港与建筑机器人"
                )),
            ),
            _ => (None, None),
        }
    };
    if let Some(act) = action {
        obj.insert("recommended_action".into(), json!(act));
    }
    if let Some(h) = hint {
        obj.insert("hint".into(), json!(h));
    }
}

fn run_satisfy_research_trigger(
    ctx: &crate::logistics::LogisticsContext,
    tech: &str,
    radius: &Json,
    wait_s: u64,
    preview: bool,
    poll_interval: std::time::Duration,
) -> Result<Json> {
    use std::time::{Duration, Instant};

    ctx.perception.ensure_live()?;
    let surface = ctx.surface();
    let center = ctx.bus_state(None).map_or_else(
        || ctx.perception.agent_center(Some(&surface), (0.0, 0.0)),
        |bus| (bus.x0 as f64, bus.b as f64),
    );
    let bridge = ctx.bridge();
    let request = json!({
        "surface":surface,"tech":tech,"center":center,"radius":radius,
        "dry_run":preview,"protected":ctx.zones()?.1
    });
    let mut status = if preview {
        let mut preview_status = bridge.call("satisfy_research_trigger", request)?;
        enrich_trigger_status(&mut preview_status);
        return Ok(preview_status);
    } else {
        let store = crate::execution::district::store(ctx)?;
        let _guard = store.lock_game_mutation(Some(&surface))?;
        bridge.call("satisfy_research_trigger", request)?
    };
    let wait = Duration::from_secs(wait_s);
    let started = Instant::now();
    let mut poll_surface = status["surface"]
        .as_str()
        .map_or_else(|| surface.clone(), str::to_owned);
    while (is_awaiting_trigger_state(status["state"].as_str()) || is_craft_warming_up(&status))
        && started.elapsed() < wait
    {
        crate::core::taskctl::checkpoint()?;
        if !poll_interval.is_zero() {
            std::thread::sleep(poll_interval);
        }
        status = bridge.call(
            "satisfy_research_trigger",
            json!({
                "surface":poll_surface,"tech":tech,"poll":true
            }),
        )?;
        if let Some(next_surface) = status["surface"].as_str() {
            poll_surface = next_surface.to_owned();
        }
    }
    if is_awaiting_trigger_state(status["state"].as_str()) {
        status["ok"] = json!(false);
        status["timed_out"] = json!(true);
    } else if status["state"] == "triggered" || status["researched"] == true {
        let _ = ctx.perception.refresh_game_data();
    }
    enrich_trigger_status(&mut status);
    Ok(status)
}

fn satisfy_research_trigger(rt: &Runtime, args: &Parsed) -> Result<Json> {
    let tech = args.get("tech").as_str().unwrap();
    let wait_s = args.get("wait_s").as_u64().unwrap();
    let preview = args.get("dry_run") == true;
    run_satisfy_research_trigger(
        &rt.logistics,
        tech,
        args.get("radius"),
        wait_s,
        preview,
        std::time::Duration::from_millis(700),
    )
}

fn world_events(rt: &Runtime, a: &Parsed) -> Result<Json> {
    match a.get("action").as_str().unwrap() {
        "summary" => return Ok(rt.watcher.summary()),
        "tasks" | "cancel_task" | "prioritize_task" => {
            return Ok(json!({"running": null, "queued": [], "recent": [],
            "note": "当前不是常驻 agent 模式，工具调用都是同步执行，没有后台任务"}))
        }
        _ => {}
    }
    rt.watcher.poll_once()?;
    let reserved: &[&str] = if rt.agent_mode {
        &["player_chat", "task_done", "task_failed", "task_cancelled", "task_partial"]
    } else {
        &[]
    };
    let mut result = rt.watcher.take(a.get("max_events").as_u64().unwrap() as usize, reserved);
    if rt.logistics.bus_state(None).is_some() {
        let upgrades = upgrade_hint_entities();
        for event in result["events"].as_array_mut().unwrap() {
            if event["type"] == "research_finished" {
                let names: Vec<_> = event
                    .list_of("unlocks")
                    .iter()
                    .filter_map(Json::as_str)
                    .filter(|name| upgrades.contains(*name))
                    .collect();
                if !names.is_empty() {
                    event["hint"] = json!(format!(
                        "解锁新设备 {}",
                        names.join("、")
                    ));
                }
            }
        }
    }
    Ok(result)
}

fn calc_ratio(rt: &Runtime, a: &Parsed) -> Result<Json> {
    let ctx = &rt.logistics;
    let mut warnings = Vec::new();
    if let Err(err) = ctx.perception.ensure_live() {
        let reason: String = err.to_string().chars().take(60).collect();
        warnings.push(format!("游戏未连接，按内置原版数据计算（{reason}）"));
    }
    let data = ctx.data();
    let tech = ctx.tech();
    let product = a.get("product").as_str().unwrap();
    let assembler = match a.get("machine_tier") {
        Json::String(s) if s.trim().chars().all(|c| c.is_ascii_digit()) => {
            Assembler::Name(format!("assembling-machine-{}", s.trim()))
        }
        Json::String(s) => Assembler::Name(s.clone()),
        Json::Number(n) => Assembler::Speed(n.as_f64().unwrap()),
        _ => Assembler::Name(tech.best("assembler", &data, None)),
    };
    let belt = a
        .get("belt_tier")
        .as_f64()
        .unwrap_or_else(|| data.belts[&tech.best("belt", &data, None)].items_per_s);
    let inputs = match ctx.bus_state(None) {
        Some(bus) => bus
            .lanes
            .into_iter()
            .map(|l| l.item)
            .filter(|item| item != product)
            .collect(),
        None => vec!["iron-plate".into(), "copper-plate".into()],
    };
    let mut available: Vec<_> = data
        .modules
        .keys()
        .filter(|name| tech.recipe_enabled(name))
        .cloned()
        .collect();
    available.sort();
    let result = calculate_production(
        product,
        a.get("rate").as_f64().unwrap(),
        assembler,
        belt,
        &inputs,
        &tech.best("furnace", &data, None),
        &data,
        a.get("modules").as_str().unwrap(),
        &available,
        a.get("beacons").as_i64().unwrap(),
        Some(&ctx.surface()),
        false,
    )
    .map_err(|e| Error::Command(e.to_string()))?;
    let steps: Vec<_> = result
        .steps
        .iter()
        .map(|s| {
            let mut row = vec![
                json!(s.recipe),
                json!(s.machine),
                json!(py_round(s.machines_exact, 2)),
                json!(s.machines),
            ];
            if let Some(first) = s.modules.first() {
                row.push(json!(if s.modules.iter().all(|m| m == first) {
                    format!("{}×{first}", s.modules.len())
                } else {
                    s.modules.join("+")
                }));
            }
            if let Some(first) = s.beacon_modules.first().filter(|_| s.beacons > 0) {
                row.push(json!(format!(
                    "{}×beacon({}×{first})",
                    s.beacons,
                    s.beacon_modules.len()
                )));
            }
            row
        })
        .collect();
    let belts: Vec<_> = result
        .belts
        .iter()
        .filter(|b| b.utilization > 0.01)
        .map(|b| json!([b.item, py_round0(b.utilization * 100.0), b.belts_needed]))
        .collect();
    let rounded = |m: &indexmap::IndexMap<String, f64>| -> Map {
        m.iter()
            .map(|(k, v)| (k.clone(), json!(py_round(*v, 3))))
            .collect()
    };
    warnings.extend(result.warnings.into_iter().take(5));
    Ok(
        json!({"steps":steps, "inputs":rounded(&result.raw_inputs), "belts":belts,
        "byproducts":rounded(&result.byproducts), "beacons":result.total_machines.get("beacon").filter(|n| **n != 0),
        "power_mw":py_round(result.power_kw / 1000.0, 2), "warn":warnings}),
    )
}

#[cfg(test)]
mod tool_schema_tests {
    use super::*;

    #[test]
    fn research_trigger_tool_is_registered_and_has_bounded_arguments() {
        let name = "satisfy_research_trigger";
        let tool = super::super::mcp::tool_catalog()
            .into_iter()
            .find(|tool| tool["name"] == name)
            .unwrap();
        let desc = tool["description"].as_str().unwrap();
        for token in ["mine-entity", "build-entity", "craft-item", "holmium-plate"] {
            assert!(desc.contains(token), "description missing {token}: {desc}");
        }
        let parsed = super::super::registry::parse_tool_args(name, &json!({"tech":"recycling"})).unwrap();
        assert_eq!(parsed.get("wait_s"), &json!(45));
        assert!(super::super::registry::parse_tool_args(name, &json!({"tech":"recycling","radius":769})).is_err());
    }

    #[test]
    fn factory_district_is_an_optional_production_and_research_spec() {
        use super::super::registry::parse_tool_args;
        for (goal, mut spec) in [
            ("production", json!({"product": "utility-science-pack"})),
            ("research", json!({"tech": "space-platform-thruster"})),
        ] {
            let default = parse_tool_args("plan_factory", &json!({"goal_type": goal, "spec": spec})).unwrap();
            assert_eq!(default.p("district"), &Json::Null);
            spec["district"] = json!("bus-nauvis-orbit");
            let targeted = parse_tool_args("plan_factory", &json!({"goal_type": goal, "spec": spec})).unwrap();
            assert_eq!(targeted.p("district"), &json!("bus-nauvis-orbit"));
            spec["district"] = json!(" ");
            assert!(parse_tool_args("plan_factory", &json!({"goal_type": goal, "spec": spec})).is_err());
        }
    }

    #[test]
    fn world_observe_research_bottleneck_and_guardrail_force_schemas_validate() {
        let catalog = super::super::mcp::tool_catalog();
        let observe = catalog.iter().find(|t| t["name"] == "world_observe").unwrap();
        assert!(observe["description"].as_str().unwrap().contains("research_bottleneck"));
        let scopes = observe["inputSchema"]["properties"]["scope"]["enum"].as_array().unwrap();
        assert!(scopes.contains(&json!("research_bottleneck")));

        let rb_default = super::super::registry::parse_tool_args(
            "world_observe",
            &json!({"scope": "research_bottleneck"}),
        )
        .unwrap();
        assert_eq!(rb_default.get("scope"), &json!("research_bottleneck"));
        assert_eq!(rb_default.p("surface"), &Json::Null);

        let rb_surface = super::super::registry::parse_tool_args(
            "world_observe",
            &json!({"scope": "research_bottleneck", "params": {"surface": "nauvis"}}),
        )
        .unwrap();
        assert_eq!(rb_surface.p("surface"), &json!("nauvis"));
        assert!(super::super::registry::parse_tool_args(
            "world_observe",
            &json!({"scope": "research_bottleneck", "params": {"bogus": 1}}),
        )
        .is_err());

        // plan_factory force flag defaults to false and accepts explicit true.
        for (goal, spec_default, spec_force) in [
            (
                "production",
                json!({"product": "automation-science-pack", "rate": 1.0}),
                json!({"product": "automation-science-pack", "rate": 1.0, "force": true}),
            ),
            (
                "research",
                json!({"tech": "electric-engine", "labs": 4}),
                json!({"tech": "electric-engine", "labs": 4, "force": true}),
            ),
            (
                "module",
                json!({"product": "automation-science-pack"}),
                json!({"product": "automation-science-pack", "force": true}),
            ),
        ] {
            let p0 = super::super::registry::parse_tool_args(
                "plan_factory",
                &json!({"goal_type": goal, "spec": spec_default}),
            )
            .unwrap();
            assert_eq!(p0.p("force"), &json!(false), "goal={goal}");
            let p1 = super::super::registry::parse_tool_args(
                "plan_factory",
                &json!({"goal_type": goal, "spec": spec_force}),
            )
            .unwrap();
            assert_eq!(p1.p("force"), &json!(true), "goal={goal}");
        }

        // plan_defense force flag defaults to false and accepts explicit true.
        let d0 = super::super::registry::parse_tool_args(
            "plan_defense",
            &json!({"action": "plan", "spec": {}}),
        )
        .unwrap();
        assert_eq!(d0.p("force"), &json!(false));
        let d1 = super::super::registry::parse_tool_args(
            "plan_defense",
            &json!({"action": "plan", "spec": {"force": true}}),
        )
        .unwrap();
        assert_eq!(d1.p("force"), &json!(true));
        let k1 = super::super::registry::parse_tool_args(
            "plan_defense",
            &json!({"action": "demolisher_killbox", "spec": {"target_x": 100.0, "target_y": 200.0, "force": true}}),
        )
        .unwrap();
        assert_eq!(k1.p("force"), &json!(true));
    }
}

#[cfg(test)]
mod research_trigger_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, RwLock,
    };
    use std::time::Duration;

    struct TriggerMockBridge {
        replies: Mutex<VecDeque<Json>>,
        calls: Mutex<Vec<(String, Json)>>,
        proto_refreshes: AtomicUsize,
    }

    impl TriggerMockBridge {
        fn new(replies: Vec<Json>) -> Self {
            Self {
                replies: Mutex::new(VecDeque::from(replies)),
                calls: Mutex::new(Vec::new()),
                proto_refreshes: AtomicUsize::new(0),
            }
        }
    }

    impl crate::core::Bridge for TriggerMockBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            self.calls.lock().unwrap().push((cmd.to_owned(), args));
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 10})),
                "set_config" => Ok(json!({})),
                "export_prototypes" => {
                    self.proto_refreshes.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({}))
                }
                "read_map_tags" => Ok(json!({"tags": []})),
                "agent_status" => Ok(json!([])),
                "satisfy_research_trigger" => self
                    .replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .ok_or_else(|| Error::Command("trigger mock queue exhausted".into())),
                other => Err(Error::Command(format!("unexpected trigger mock call: {other}"))),
            }
        }
    }

    fn mock_ctx(surface: &str, bridge: Arc<TriggerMockBridge>) -> (crate::logistics::LogisticsContext, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "fai-trigger-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::world::WorldStore::new(&dir, surface);
        let settings = Arc::new(RwLock::new(crate::core::Settings {
            surface: surface.into(),
            ..Default::default()
        }));
        let bridge_dyn: Arc<dyn crate::core::Bridge> = bridge;
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            bridge_dyn,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(crate::rules::TechState::everything()),
        ));
        let ctx = crate::logistics::LogisticsContext::new(settings, perception, Some(store), None, None);
        (ctx, dir)
    }

    #[test]
    fn resource_mine_trigger_polls_mining_and_recommends_extractor_when_missing() {
        let bridge = Arc::new(TriggerMockBridge::new(vec![
            json!({
                "tech": "calcite-processing",
                "surface": "vulcanus",
                "researched": false,
                "trigger_type": "mine-entity",
                "trigger_kind": "resource",
                "resources": ["calcite"],
                "extractor_kind": "mining-drill",
                "state": "awaiting_mining",
                "ok": true
            }),
            json!({
                "tech": "calcite-processing",
                "surface": "vulcanus",
                "researched": true,
                "trigger_type": "mine-entity",
                "state": "triggered",
                "ok": true
            }),
        ]));
        let (ctx, dir) = mock_ctx("vulcanus", bridge.clone());
        let res = run_satisfy_research_trigger(
            &ctx,
            "calcite-processing",
            &json!(384),
            5,
            false,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(res["state"], json!("triggered"));
        assert_eq!(res["ok"], json!(true));
        assert!(bridge.proto_refreshes.load(Ordering::SeqCst) >= 1);
        let _ = std::fs::remove_dir_all(&dir);

        // Missing pumpjack on crude-oil -> actionable recommendation, no mutation required on dry_run.
        let oil_bridge = Arc::new(TriggerMockBridge::new(vec![json!({
            "tech": "oil-processing",
            "surface": "nauvis",
            "researched": false,
            "trigger_type": "mine-entity",
            "trigger_kind": "resource",
            "resources": ["crude-oil"],
            "extractor_kind": "pumpjack",
            "state": "mining_machine_required",
            "ok": false
        })]));
        let (oil_ctx, oil_dir) = mock_ctx("nauvis", oil_bridge);
        let oil = run_satisfy_research_trigger(
            &oil_ctx,
            "oil-processing",
            &json!(384),
            5,
            true,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(oil["state"], json!("mining_machine_required"));
        assert!(oil["recommended_action"]
            .as_str()
            .unwrap()
            .contains("crude-oil"));
        assert!(oil["hint"].as_str().unwrap().contains("pumpjack"));
        let _ = std::fs::remove_dir_all(&oil_dir);
    }

    #[test]
    fn build_entity_trigger_redirects_poll_to_platform_surface_and_flags_missing_items() {
        let bridge = Arc::new(TriggerMockBridge::new(vec![
            json!({
                "tech": "space-science-pack",
                "surface": "platform-1",
                "platform": "Nauvis orbital lab",
                "researched": false,
                "trigger_type": "build-entity",
                "entity": "asteroid-collector",
                "builder": "platform_hub",
                "placed_ghost": true,
                "state": "awaiting_build",
                "ok": true
            }),
            json!({
                "tech": "space-science-pack",
                "surface": "platform-1",
                "researched": true,
                "trigger_type": "build-entity",
                "built_by_ghost": true,
                "state": "triggered",
                "ok": true
            }),
        ]));
        let (ctx, dir) = mock_ctx("nauvis", bridge.clone());
        let res = run_satisfy_research_trigger(
            &ctx,
            "space-science-pack",
            &json!(384),
            5,
            false,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(res["state"], json!("triggered"));
        assert_eq!(res["built_by_ghost"], json!(true));
        let trigger_calls: Vec<Json> = bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(c, _)| c == "satisfy_research_trigger")
            .map(|(_, a)| a.clone())
            .collect();
        assert_eq!(trigger_calls.len(), 2);
        assert_eq!(trigger_calls[0]["surface"], json!("nauvis"));
        assert_eq!(trigger_calls[1]["surface"], json!("platform-1"));
        assert_eq!(trigger_calls[1]["poll"], json!(true));
        let _ = std::fs::remove_dir_all(&dir);

        // Missing item on platform hub must never cheat and returns ghost-only delivery hint.
        let mut missing = json!({
            "tech": "space-science-pack",
            "surface": "platform-1",
            "researched": false,
            "trigger_type": "build-entity",
            "entity": "asteroid-collector",
            "item": "asteroid-collector",
            "needed_items": 1,
            "available_items": 0,
            "builder": "platform_hub",
            "placed_ghost": true,
            "state": "missing_build_item",
            "ok": false
        });
        enrich_trigger_status(&mut missing);
        assert!(missing["recommended_action"]
            .as_str()
            .unwrap()
            .contains("asteroid-collector"));
        assert!(missing["hint"].as_str().unwrap().contains("0/1"));
    }

    #[test]
    fn craft_item_trigger_polls_thresholds_and_diagnoses_stalled_or_missing_production() {
        for (tech, item, count) in [
            ("biochamber", "nutrients", 10u64),
            ("artificial-soil", "nutrients", 500),
            ("bacteria-cultivation", "bioflux", 1),
            ("bioflux-processing", "bioflux", 25),
            ("agricultural-science-pack", "bioflux", 100),
            ("electromagnetic-plant", "holmium-plate", 50),
        ] {
            let bridge = Arc::new(TriggerMockBridge::new(vec![
                json!({
                    "tech": tech,
                    "surface": "gleba",
                    "researched": false,
                    "trigger_type": "craft-item",
                    "item": item,
                    "required_count": count,
                    "progress_count": count / 2,
                    "remaining_count": count - count / 2,
                    "state": "awaiting_craft",
                    "ok": true
                }),
                json!({
                    "tech": tech,
                    "surface": "gleba",
                    "researched": true,
                    "trigger_type": "craft-item",
                    "item": item,
                    "required_count": count,
                    "produced_total": count,
                    "state": "triggered",
                    "ok": true
                }),
            ]));
            let (ctx, dir) = mock_ctx("gleba", bridge);
            let res = run_satisfy_research_trigger(
                &ctx,
                tech,
                &json!(384),
                5,
                false,
                Duration::ZERO,
            )
            .unwrap();
            assert_eq!(res["state"], json!("triggered"), "{tech}");
            assert_eq!(res["required_count"], json!(count), "{tech}");
            let _ = std::fs::remove_dir_all(&dir);
        }

        // No machine producing holmium-plate (50) -> production_required with plan_factory hint.
        let mut need_prod = json!({
            "tech": "electromagnetic-plant",
            "surface": "fulgora",
            "researched": false,
            "trigger_type": "craft-item",
            "item": "holmium-plate",
            "required_count": 50,
            "remaining_count": 50,
            "state": "production_required",
            "ok": false
        });
        enrich_trigger_status(&mut need_prod);
        assert!(need_prod["recommended_action"]
            .as_str()
            .unwrap()
            .contains("holmium-plate"));
        assert!(need_prod["hint"].as_str().unwrap().contains("50"));

        // Timeout when wait_s == 0 on awaiting_craft flips ok=false and timed_out=true.
        let timeout_bridge = Arc::new(TriggerMockBridge::new(vec![json!({
            "tech": "artificial-soil",
            "surface": "gleba",
            "researched": false,
            "trigger_type": "craft-item",
            "item": "nutrients",
            "required_count": 500,
            "state": "awaiting_craft",
            "ok": true
        })]));
        let (tctx, tdir) = mock_ctx("gleba", timeout_bridge);
        let timed = run_satisfy_research_trigger(
            &tctx,
            "artificial-soil",
            &json!(384),
            0,
            false,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(timed["ok"], json!(false));
        assert_eq!(timed["timed_out"], json!(true));
        let _ = std::fs::remove_dir_all(&tdir);
    }

    #[test]
    fn victory_path_trigger_techs_are_100_percent_covered_by_four_trigger_handlers() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/victory-path.json"
        );
        let raw = std::fs::read_to_string(path).unwrap();
        let vp: Json = serde_json::from_str(&raw).unwrap();
        let mut counts = std::collections::BTreeMap::<String, usize>::new();
        let mut craft_thresholds = std::collections::BTreeMap::<String, (String, u64)>::new();
        for entry in vp["remaining_in_order"].as_array().unwrap() {
            let Some(trig) = entry["trigger"].as_object() else { continue };
            let ttype = trig["type"].as_str().unwrap();
            assert!(
                matches!(
                    ttype,
                    "mine-entity" | "build-entity" | "craft-item" | "create-space-platform"
                ),
                "unsupported trigger type in victory-path.json: {} ({ttype})",
                entry["tech"]
            );
            *counts.entry(ttype.to_owned()).or_default() += 1;
            if ttype == "craft-item" {
                craft_thresholds.insert(
                    entry["tech"].as_str().unwrap().to_owned(),
                    (
                        trig["item"].as_str().unwrap().to_owned(),
                        trig.get("count").and_then(Json::as_u64).unwrap_or(1),
                    ),
                );
            }
        }
        assert_eq!(counts.get("mine-entity"), Some(&9));
        assert_eq!(counts.get("build-entity"), Some(&1));
        assert_eq!(counts.get("craft-item"), Some(&15));
        assert_eq!(counts.get("create-space-platform"), Some(&1));
        assert_eq!(craft_thresholds["biochamber"], ("nutrients".into(), 10));
        assert_eq!(craft_thresholds["artificial-soil"], ("nutrients".into(), 500));
        assert_eq!(craft_thresholds["bacteria-cultivation"], ("bioflux".into(), 1));
        assert_eq!(craft_thresholds["bioflux-processing"], ("bioflux".into(), 25));
        assert_eq!(craft_thresholds["agricultural-science-pack"], ("bioflux".into(), 100));
        assert_eq!(craft_thresholds["electromagnetic-plant"], ("holmium-plate".into(), 50));
    }
}
