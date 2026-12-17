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

fn is_trigger_satisfied(status: &Json) -> bool {
    status["researched"] == true
        || matches!(
            status["state"].as_str(),
            Some("triggered" | "already_researched")
        )
}

fn extract_xy(pos: &Json) -> Option<(f64, f64)> {
    if let (Some(x), Some(y)) = (pos["x"].as_f64(), pos["y"].as_f64()) {
        return Some((x, y));
    }
    let arr = pos.as_array()?;
    if arr.len() >= 2 {
        return Some((arr[0].as_f64()?, arr[1].as_f64()?));
    }
    None
}

fn has_output_full(status: &Json) -> bool {
    let machines = &status["machines"];
    machines["output_full"].as_u64().unwrap_or(0) > 0
        || machines["statuses"]["output_full"].as_u64().unwrap_or(0) > 0
        || machines["statuses"]["full_output"].as_u64().unwrap_or(0) > 0
}

fn is_output_full_stall(status: &Json) -> bool {
    if !has_output_full(status) || extract_xy(&status["target"]["position"]).is_none() {
        return false;
    }
    match status["state"].as_str() {
        Some("craft_stalled") => true,
        Some("awaiting_craft") => status["machines"]["working"].as_u64().unwrap_or(0) == 0,
        _ => false,
    }
}

fn is_craft_warming_up(status: &Json) -> bool {
    if status["state"].as_str() != Some("craft_stalled") {
        return false;
    }
    let machines = &status["machines"];
    let is_aquilo = status["surface"]
        .as_str()
        .is_some_and(|s| crate::rules::surface_ctx::canonical_planet(s) == "aquilo");
    if is_aquilo
        && (machines["frozen"].as_u64().unwrap_or(0) > 0
            || machines["unpowered"].as_u64().unwrap_or(0) > 0)
    {
        // On Aquilo, freshly built `heating_tower_power` takes ~30s to warm from 15°C to 500°C
        // before 10 MW steam turbines spin up, and heated machines thaw as heat-pipes pass 30°C.
        return true;
    }
    machines["missing_ingredients"].as_u64().unwrap_or(0) > 0
        && machines["unpowered"].as_u64().unwrap_or(0) == 0
        && machines["frozen"].as_u64().unwrap_or(0) == 0
}

fn needs_vulcanus_rock_harvest_recovery(
    ctx: &crate::logistics::LogisticsContext,
    surface: &str,
    status: &Json,
) -> bool {
    if crate::rules::surface_ctx::canonical_planet(surface) != "vulcanus" {
        return false;
    }
    let item = status["item"].as_str().unwrap_or("");
    if !matches!(item, "foundry" | "tungsten-carbide") {
        return false;
    }
    let bmd_unlocked =
        status["tech"].as_str() != Some("big-mining-drill") && ctx.tech().researched("big-mining-drill");
    if bmd_unlocked || is_output_full_stall(status) {
        return false;
    }
    match status["state"].as_str() {
        Some("craft_stalled") => true,
        Some("awaiting_craft") => status["machines"]["working"].as_u64().unwrap_or(0) == 0,
        _ => false,
    }
}

fn trigger_vulcanus_rock_harvest_recovery(
    ctx: &crate::logistics::LogisticsContext,
    surface: &str,
    protected: &[crate::logistics::base::Box4],
    poll_interval: std::time::Duration,
) -> Result<Option<Json>> {
    use crate::execution::placement::{
        expand_rock_harvest_roboport, harvest_marked_count, ROCK_HARVEST_MIN_MARKED,
    };

    let mode = ctx.perception.build_policy().0;
    let store = crate::execution::district::store(ctx)?;
    let _guard = store.lock_game_mutation(Some(surface))?;
    let initial = ctx.bridge().call(
        "harvest_rocks",
        json!({
            "surface": surface,
            "item": "tungsten-ore",
            "max_rocks": 45,
            "protected": protected,
        }),
    )?;
    if initial["ok"] != true {
        return Ok(None);
    }
    let initial_marked = harvest_marked_count(&initial);
    if initial_marked >= ROCK_HARVEST_MIN_MARKED {
        return Ok(Some(json!({
            "initial_marked": initial_marked,
            "marked": initial_marked,
            "relays": [],
        })));
    }
    let settle = if poll_interval.is_zero() {
        std::time::Duration::ZERO
    } else {
        std::time::Duration::from_millis(250)
    };
    let (expanded, relays) = expand_rock_harvest_roboport(
        ctx,
        surface,
        "tungsten-ore",
        45,
        mode.as_str(),
        protected,
        &initial,
        settle,
    )?;
    let final_marked = if expanded["ok"] == true {
        harvest_marked_count(&expanded)
    } else {
        initial_marked
    };
    Ok(Some(json!({
        "initial_marked": initial_marked,
        "marked": final_marked,
        "relays": relays,
    })))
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

const MAX_TRIGGER_PREREQ_DEPTH: usize = 2;

fn select_trigger_pole(
    ctx: &crate::logistics::LogisticsContext,
    data: &crate::rules::gamedata::GameData,
) -> (String, (i64, i64)) {
    let tech = ctx.tech();
    let pole = if tech.entity_enabled("medium-electric-pole", data)
        && data.poles.contains_key("medium-electric-pole")
    {
        "medium-electric-pole".to_owned()
    } else {
        let best = tech.best("pole", data, None);
        if !best.is_empty() && data.poles.contains_key(&best) {
            best
        } else {
            "small-electric-pole".to_owned()
        }
    };
    let size = data.poles.get(&pole).map(|p| p.size).unwrap_or((1, 1));
    (pole, size)
}

fn select_trigger_chest(
    ctx: &crate::logistics::LogisticsContext,
    data: &crate::rules::gamedata::GameData,
) -> String {
    let tech = ctx.tech();
    for candidate in ["steel-chest", "iron-chest", "wooden-chest"] {
        if tech.entity_enabled(candidate, data) {
            return candidate.to_owned();
        }
    }
    "wooden-chest".to_owned()
}

fn select_trigger_drill(
    ctx: &crate::logistics::LogisticsContext,
    data: &crate::rules::gamedata::GameData,
    status: &Json,
) -> Option<(String, (i64, i64))> {
    let tech = ctx.tech();
    let compatible: Vec<&str> = status["compatible_extractors"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Json::as_str).collect())
        .unwrap_or_default();

    let pick_if_enabled = |name: &str| -> Option<String> {
        if tech.entity_enabled(name, data) {
            Some(name.to_owned())
        } else {
            None
        }
    };

    let chosen = if compatible.is_empty() {
        pick_if_enabled("electric-mining-drill")
            .or_else(|| pick_if_enabled("big-mining-drill"))
    } else {
        ["electric-mining-drill", "big-mining-drill"]
            .into_iter()
            .filter(|name| compatible.contains(name))
            .find_map(pick_if_enabled)
            .or_else(|| {
                compatible
                    .iter()
                    .copied()
                    .filter(|name| !name.contains("burner"))
                    .find_map(pick_if_enabled)
            })
    }?;
    let size = data.size_of(&chosen).unwrap_or_else(|_| {
        if chosen == "big-mining-drill" {
            (5, 5)
        } else {
            (3, 3)
        }
    });
    Some((chosen, size))
}

fn placement_is_clear(reply: &Json) -> bool {
    reply["preflight"]["conflict"].as_u64() == Some(0)
        && reply["preflight"]["player_block"].as_u64().unwrap_or(0) == 0
}

fn entities_hit_protected(
    ents: &[crate::geometry::templates::base::Entity],
    protected: &[crate::logistics::base::Box4],
) -> bool {
    ents.iter()
        .flat_map(crate::geometry::templates::base::Entity::tiles)
        .any(|t| crate::logistics::base::is_tile_in_boxes(t, protected))
}

fn build_and_commit_trigger_entities(
    ctx: &crate::logistics::LogisticsContext,
    surface: &str,
    mode: &str,
    label: &str,
    ents: &[crate::geometry::templates::base::Entity],
    link_power: bool,
) -> Result<Option<Json>> {
    use crate::world::{entities_to_asset_records, WorldTransaction};

    let specs = ctx.to_specs(ents);
    let reply = ctx.bridge().call(
        "build",
        json!({
            "entities": specs,
            "label": label,
            "mode": mode,
            "surface": surface,
            "atomic": true
        }),
    )?;
    if reply["accepted"] != true {
        return Ok(None);
    }
    let Some(job) = reply["job"].as_i64() else {
        return Ok(None);
    };
    let job_state = ctx.wait_job(job, 120.0)?;
    let built = matches!(job_state["state"].as_str(), Some("done" | "gone"));
    if built {
        let mut tx = WorldTransaction::new(label);
        tx.upsert_assets = entities_to_asset_records(
            &crate::logistics::base::entlikes(ents),
            "ai",
            &ctx.active_district_id(),
            label,
            label,
            false,
        );
        crate::execution::district::store(ctx)?.commit(&tx, Some(surface))?;
    }
    let mut out = json!({
        "label": label,
        "job": job,
        "state": job_state["state"].clone(),
        "built": built,
        "entities": ents.iter().map(|e| json!({"name": e.name, "x": e.x, "y": e.y, "d": e.d})).collect::<Vec<_>>(),
    });
    if built && link_power && surface == ctx.surface() {
        match crate::execution::power::link(ctx, mode, 512.0, false, true) {
            Ok(link_res) => {
                out["power_link_ok"] = link_res["ok"].clone();
                out["power_links"] = json!(link_res.list_of("links").len());
            }
            Err(err) => {
                out["power_link_error"] = json!(err.to_string());
            }
        }
    }
    Ok(Some(out))
}

fn deploy_trigger_miner(
    ctx: &crate::logistics::LogisticsContext,
    surface: &str,
    tech: &str,
    status: &Json,
    protected: &[crate::logistics::base::Box4],
) -> Result<Option<Json>> {
    use crate::geometry::templates::base::{Entity, E, N, S, W};

    let resource = status["resources"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(Json::as_str)
        .unwrap_or("");
    let Some((res_x, res_y)) = extract_xy(&status["target"]["position"]) else {
        return Ok(None);
    };
    if resource.is_empty() {
        return Ok(None);
    }

    let data = ctx.data();
    let Some((drill_name, (dw, dh))) = select_trigger_drill(ctx, &data, status) else {
        return Ok(None);
    };
    let chest_name = select_trigger_chest(ctx, &data);
    let (pole_name, (pw, ph)) = select_trigger_pole(ctx, &data);
    let mode = ctx.perception.build_policy().0;
    let mode_str = mode.as_str();

    let rx = res_x.floor() as i64;
    let ry = res_y.floor() as i64;
    const OFFSETS: &[(i64, i64)] = &[
        (0, 0),
        (1, 0),
        (-1, 0),
        (0, 1),
        (0, -1),
        (1, 1),
        (-1, 1),
        (1, -1),
        (-1, -1),
        (2, 0),
        (-2, 0),
        (0, 2),
        (0, -2),
    ];

    let store = crate::execution::district::store(ctx)?;
    let _guard = store.lock_game_mutation(Some(surface))?;
    let bridge = ctx.bridge();
    let mut checks = 0usize;
    let mut chosen: Option<Vec<Entity>> = None;

    'outer: for &(ox, oy) in OFFSETS {
        if checks >= 32 {
            break;
        }
        let dx = rx - dw / 2 + ox;
        let dy = ry - dh / 2 + oy;
        if rx < dx - 1 || rx > dx + dw || ry < dy - 1 || ry > dy + dh {
            continue;
        }
        let probe_drill = Entity::new(&drill_name, dx, dy, dw, dh, N);
        if entities_hit_protected(std::slice::from_ref(&probe_drill), protected) {
            continue;
        }

        let pole_spots = [
            (dx - pw, dy + dh / 2),
            (dx + dw, dy + dh / 2),
            (dx + dw / 2, dy - ph),
            (dx + dw / 2, dy + dh),
            (dx - pw, dy),
            (dx + dw, dy),
            (dx, dy - ph),
            (dx, dy + dh),
        ];

        let mut drill_verified_clear = false;
        for dir in [N, E, S, W] {
            if checks >= 32 {
                break 'outer;
            }
            let (cx, cy) = match dir {
                N => (dx + dw / 2, dy - 1),
                E => (dx + dw, dy + dh / 2),
                S => (dx + dw / 2, dy + dh),
                W => (dx - 1, dy + dh / 2),
                _ => unreachable!(),
            };
            let chest = Entity::new(&chest_name, cx, cy, 1, 1, N);
            if entities_hit_protected(std::slice::from_ref(&chest), protected) {
                continue;
            }
            let drill = Entity::new(&drill_name, dx, dy, dw, dh, dir);
            let mut tried_pole = 0usize;
            for &(px, py) in &pole_spots {
                if checks >= 32 || tried_pole >= 4 {
                    break;
                }
                let pole = Entity::new(&pole_name, px, py, pw, ph, N);
                if pole.tiles().any(|t| t == (cx, cy))
                    || entities_hit_protected(std::slice::from_ref(&pole), protected)
                {
                    continue;
                }
                tried_pole += 1;
                let candidate = vec![drill.clone(), chest.clone(), pole];
                checks += 1;
                let check = bridge.call(
                    "check_placement",
                    json!({
                        "surface": surface,
                        "mode": mode_str,
                        "entities": ctx.to_specs(&candidate),
                    }),
                )?;
                if placement_is_clear(&check) {
                    chosen = Some(candidate);
                    break 'outer;
                }
                if !drill_verified_clear && checks < 32 {
                    checks += 1;
                    let drill_only = bridge.call(
                        "check_placement",
                        json!({
                            "surface": surface,
                            "mode": mode_str,
                            "entities": ctx.to_specs(std::slice::from_ref(&drill)),
                        }),
                    )?;
                    if !placement_is_clear(&drill_only) {
                        continue 'outer;
                    }
                    drill_verified_clear = true;
                }
            }
        }
    }

    let Some(ents) = chosen else {
        return Ok(None);
    };
    let label = format!("trigger-mine:{tech}:{resource}");
    build_and_commit_trigger_entities(ctx, surface, mode_str, &label, &ents, true)
}

fn recover_unpowered_extractor(
    ctx: &crate::logistics::LogisticsContext,
    surface: &str,
    tech: &str,
    status: &Json,
    protected: &[crate::logistics::base::Box4],
) -> Result<Option<Json>> {
    use crate::geometry::templates::base::{Entity, N};

    if surface != ctx.surface() {
        return Ok(None);
    }
    let mode = ctx.perception.build_policy().0;
    let mode_str = mode.as_str();
    let store = crate::execution::district::store(ctx)?;
    let _guard = store.lock_game_mutation(Some(surface))?;

    if let Ok(link_res) = crate::execution::power::link(ctx, mode_str, 512.0, false, true) {
        let linked_any = link_res
            .list_of("links")
            .iter()
            .any(|row| row["state"] == "done" || row["accepted"] == true);
        if linked_any {
            return Ok(Some(json!({
                "mode": "power_link",
                "ok": link_res["ok"].clone(),
                "links": link_res.list_of("links").len(),
            })));
        }
    }

    let Some((tx, ty)) = extract_xy(&status["target"]["position"]) else {
        return Ok(None);
    };
    let data = ctx.data();
    let target_name = status["target"]["name"]
        .as_str()
        .unwrap_or("electric-mining-drill");
    let (mw, mh) = data
        .machine_of(target_name)
        .map(|m| m.size)
        .or_else(|| data.size_of(target_name).ok())
        .unwrap_or((3, 3));
    let mx = (tx - mw as f64 / 2.0).round() as i64;
    let my = (ty - mh as f64 / 2.0).round() as i64;
    let (pole_name, (pw, ph)) = select_trigger_pole(ctx, &data);
    let pole_spots = [
        (mx - pw, my + mh / 2),
        (mx + mw, my + mh / 2),
        (mx + mw / 2, my - ph),
        (mx + mw / 2, my + mh),
        (mx - pw, my),
        (mx + mw, my),
        (mx, my - ph),
        (mx, my + mh),
    ];
    let bridge = ctx.bridge();
    for &(px, py) in &pole_spots {
        let pole = Entity::new(&pole_name, px, py, pw, ph, N);
        if entities_hit_protected(std::slice::from_ref(&pole), protected) {
            continue;
        }
        let check = bridge.call(
            "check_placement",
            json!({
                "surface": surface,
                "mode": mode_str,
                "entities": ctx.to_specs(std::slice::from_ref(&pole)),
            }),
        )?;
        if placement_is_clear(&check) {
            let label = format!("trigger-power:{tech}");
            return build_and_commit_trigger_entities(ctx, surface, mode_str, &label, &[pole], true);
        }
    }
    Ok(None)
}

fn deploy_output_drain(
    ctx: &crate::logistics::LogisticsContext,
    surface: &str,
    tech: &str,
    status: &Json,
    protected: &[crate::logistics::base::Box4],
) -> Result<Option<Json>> {
    use crate::geometry::templates::base::{Entity, E, N, S, W};

    let Some((px, py)) = extract_xy(&status["target"]["position"]) else {
        return Ok(None);
    };
    let data = ctx.data();
    let tech_state = ctx.tech();
    let target_name = status["target"]["name"]
        .as_str()
        .unwrap_or("assembling-machine-2");
    let (mw, mh) = data
        .machine_of(target_name)
        .map(|m| m.size)
        .or_else(|| data.size_of(target_name).ok())
        .unwrap_or((3, 3));
    let mx = (px - mw as f64 / 2.0).round() as i64;
    let my = (py - mh as f64 / 2.0).round() as i64;

    let short_inserter = if tech_state.entity_enabled("fast-inserter", &data) {
        "fast-inserter"
    } else {
        "inserter"
    };
    let long_enabled = tech_state.entity_enabled("long-handed-inserter", &data);
    let chest_name = select_trigger_chest(ctx, &data);
    let (pole_name, (pw, ph)) = select_trigger_pole(ctx, &data);
    let mode = ctx.perception.build_policy().0;
    let mode_str = mode.as_str();

    // Candidate (inserter_name, ins_xy, ins_dir, chest_xy) where Factorio inserter direction points to pickup (machine) and drops opposite (chest).
    let mut candidates: Vec<(&str, (i64, i64), i64, (i64, i64))> = Vec::new();
    // Pass 1: 1-tile reach inserters around all 4 edges.
    for x in mx..(mx + mw) {
        candidates.push((short_inserter, (x, my - 1), S, (x, my - 2)));
        candidates.push((short_inserter, (x, my + mh), N, (x, my + mh + 1)));
    }
    for y in my..(my + mh) {
        candidates.push((short_inserter, (mx - 1, y), E, (mx - 2, y)));
        candidates.push((short_inserter, (mx + mw, y), W, (mx + mw + 1, y)));
    }
    // Pass 2: 2-tile reach long-handed-inserter jumping over adjacent belts/pipes.
    if long_enabled {
        for x in mx..(mx + mw) {
            candidates.push(("long-handed-inserter", (x, my - 2), S, (x, my - 4)));
            candidates.push(("long-handed-inserter", (x, my + mh + 1), N, (x, my + mh + 3)));
            if mh >= 2 {
                candidates.push(("long-handed-inserter", (x, my - 1), S, (x, my - 3)));
                candidates.push(("long-handed-inserter", (x, my + mh), N, (x, my + mh + 2)));
            }
        }
        for y in my..(my + mh) {
            candidates.push(("long-handed-inserter", (mx - 2, y), E, (mx - 4, y)));
            candidates.push(("long-handed-inserter", (mx + mw + 1, y), W, (mx + mw + 3, y)));
            if mw >= 2 {
                candidates.push(("long-handed-inserter", (mx - 1, y), E, (mx - 3, y)));
                candidates.push(("long-handed-inserter", (mx + mw, y), W, (mx + mw + 2, y)));
            }
        }
    }

    let store = crate::execution::district::store(ctx)?;
    let _guard = store.lock_game_mutation(Some(surface))?;
    let bridge = ctx.bridge();
    let mut chosen: Option<Vec<Entity>> = None;
    let mut pole_added = false;

    for (ins_name, (ix, iy), dir, (cx, cy)) in candidates {
        let ins = Entity::new(ins_name, ix, iy, 1, 1, dir);
        let chest = Entity::new(&chest_name, cx, cy, 1, 1, N);
        let pair = vec![ins.clone(), chest.clone()];
        if entities_hit_protected(&pair, protected) {
            continue;
        }
        let check = bridge.call(
            "check_placement",
            json!({
                "surface": surface,
                "mode": mode_str,
                "entities": ctx.to_specs(&pair),
            }),
        )?;
        if !placement_is_clear(&check) {
            continue;
        }
        // Best-effort adjacent pole so the drain inserter is guaranteed powered.
        let mut with_pole = None;
        for (px, py) in [(ix - pw, iy), (ix + 1, iy), (ix, iy - ph), (ix, iy + 1)] {
            let pole = Entity::new(&pole_name, px, py, pw, ph, N);
            if pole.tiles().any(|t| {
                t == (ix, iy)
                    || t == (cx, cy)
                    || (t.0 >= mx && t.0 < mx + mw && t.1 >= my && t.1 < my + mh)
            }) || entities_hit_protected(std::slice::from_ref(&pole), protected)
            {
                continue;
            }
            let triple = vec![ins.clone(), chest.clone(), pole];
            let pcheck = bridge.call(
                "check_placement",
                json!({
                    "surface": surface,
                    "mode": mode_str,
                    "entities": ctx.to_specs(&triple),
                }),
            )?;
            if placement_is_clear(&pcheck) {
                with_pole = Some(triple);
                break;
            }
        }
        if let Some(triple) = with_pole {
            pole_added = true;
            chosen = Some(triple);
        } else {
            chosen = Some(pair);
        }
        break;
    }

    let Some(ents) = chosen else {
        return Ok(None);
    };
    let label = format!("trigger-drain:{tech}");
    build_and_commit_trigger_entities(ctx, surface, mode_str, &label, &ents, pole_added)
}

/// Pure-vanilla construction-network bridge when a `mine-entity` / `build-entity`
/// research trigger target lies outside the coverage of existing AI roboports on the
/// surface (e.g. Gleba `yumako-tree`, `jellystem`, or `copper-stromatolite` in wetlands
/// >55 tiles from the starter district). Never touches targets already inside a roboport's
/// construction radius (such as Fulgora orbital pod drops waiting for robots to land) and
/// preserves a ±5 tile keepout box around the target so instant build never crushes it.
fn bridge_trigger_construction_network(
    ctx: &crate::logistics::LogisticsContext,
    surface: &str,
    tech: &str,
    status: &Json,
    protected: &[crate::logistics::base::Box4],
) -> Result<Option<Json>> {
    use crate::core::config::BuildMode;
    use crate::geometry::templates::base::Entity;

    let mode = ctx.perception.build_policy().0;
    if mode == BuildMode::Ghost {
        return Ok(None);
    }
    let Some((tx, ty)) = extract_xy(&status["target"]["position"]) else {
        return Ok(None);
    };
    let probe_target = Entity::new("roboport", tx.floor() as i64 - 2, ty.floor() as i64 - 2, 4, 4, 0);
    if entities_hit_protected(std::slice::from_ref(&probe_target), protected) {
        return Ok(None);
    }
    let store = crate::execution::district::store(ctx)?;
    let (district_id, seeds) = store.with_snapshot(Some(surface), |snap| {
        let mut pts: Vec<(f64, f64)> = Vec::new();
        for a in snap.assets.assets.values() {
            if a.owner == "ai" && a.name == "roboport" {
                let pt = (a.x as f64 + a.w as f64 / 2.0, a.y as f64 + a.h as f64 / 2.0);
                if !pts.iter().any(|&(qx, qy)| (qx - pt.0).abs() <= 0.5 && (qy - pt.1).abs() <= 0.5) {
                    pts.push(pt);
                }
            }
        }
        (snap.active_district.clone(), pts)
    })?;
    if seeds.is_empty() || roboports_cover_target(&seeds, (tx, ty), 53.0) {
        return Ok(None);
    }
    let did = if district_id.is_empty() {
        ctx.active_district_id()
    } else {
        district_id
    };
    let surface_ctx = ctx.with_surface_and_district(surface, &did);
    let _guard = store.lock_game_mutation(Some(surface))?;
    let (ok, warn) = crate::interface::space::link_roboports_to_target(
        &surface_ctx,
        &format!("trigger-{tech}"),
        &seeds,
        (tx, ty),
        5,
        mode,
        tech,
    )?;
    if !ok {
        return Ok(None);
    }
    let _ = crate::execution::power::link(&surface_ctx, mode.as_str(), 512.0, false, true);
    Ok(Some(json!({
        "bridged": true,
        "surface": surface,
        "target": [tx, ty],
        "seeds": seeds.len(),
        "warning": warn,
    })))
}

fn roboports_cover_target(seeds: &[(f64, f64)], target: (f64, f64), radius: f64) -> bool {
    seeds
        .iter()
        .any(|&(sx, sy)| (sx - target.0).abs() <= radius && (sy - target.1).abs() <= radius)
}

fn run_satisfy_research_trigger_inner(
    ctx: &crate::logistics::LogisticsContext,
    tech: &str,
    radius: &Json,
    wait_s: u64,
    preview: bool,
    poll_interval: std::time::Duration,
    depth: usize,
    visited: &std::collections::HashSet<String>,
) -> Result<Json> {
    use std::time::{Duration, Instant};

    ctx.perception.ensure_live()?;
    let surface = ctx.surface();
    let center = ctx.bus_state(None).map_or_else(
        || ctx.perception.agent_center(Some(&surface), (0.0, 0.0)),
        |bus| (bus.x0 as f64, bus.b as f64),
    );
    let bridge = ctx.bridge();
    let protected = ctx.zones()?.1;
    let make_request = || {
        json!({
            "surface": surface,
            "tech": tech,
            "center": center,
            "radius": radius,
            "dry_run": preview,
            "protected": protected
        })
    };
    if preview {
        let mut preview_status = bridge.call("satisfy_research_trigger", make_request())?;
        enrich_trigger_status(&mut preview_status);
        return Ok(preview_status);
    }

    let wait = Duration::from_secs(wait_s);
    let started = Instant::now();
    let mut active_visited = visited.clone();
    active_visited.insert(tech.to_owned());

    let mut status = {
        let store = crate::execution::district::store(ctx)?;
        let _guard = store.lock_game_mutation(Some(&surface))?;
        bridge.call("satisfy_research_trigger", make_request())?
    };

    // 1) Resolve unmet prerequisites recursively (bounded depth + cycle guard, lock released).
    let mut resolved_prereqs: Vec<String> = Vec::new();
    if status["state"].as_str() == Some("waiting_for_prerequisites")
        && depth < MAX_TRIGGER_PREREQ_DEPTH
    {
        let prereqs: Vec<String> = status["prerequisites"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Json::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if !prereqs.is_empty() && !prereqs.iter().any(|p| active_visited.contains(p)) {
            let mut prereq_results = Vec::new();
            let mut all_ok = true;
            for prereq in &prereqs {
                crate::core::taskctl::checkpoint()?;
                let rem_s = if wait_s == 0 {
                    0
                } else {
                    wait.saturating_sub(started.elapsed()).as_secs().max(1)
                };
                let res = run_satisfy_research_trigger_inner(
                    ctx,
                    prereq,
                    radius,
                    rem_s,
                    false,
                    poll_interval,
                    depth + 1,
                    &active_visited,
                )?;
                let satisfied = is_trigger_satisfied(&res);
                prereq_results.push(res);
                if satisfied {
                    resolved_prereqs.push(prereq.clone());
                } else {
                    all_ok = false;
                    break;
                }
            }
            if all_ok {
                let _ = ctx.perception.refresh_game_data();
                status = {
                    let store = crate::execution::district::store(ctx)?;
                    let _guard = store.lock_game_mutation(Some(&surface))?;
                    bridge.call("satisfy_research_trigger", make_request())?
                };
            } else {
                status["prerequisite_results"] = json!(prereq_results);
                enrich_trigger_status(&mut status);
                return Ok(status);
            }
        }
    }

    let mut poll_surface = status["surface"]
        .as_str()
        .map_or_else(|| surface.clone(), str::to_owned);

    // 1b) If the surface already has AI roboports but the trigger target sits outside
    // their construction radius (e.g. Gleba yumako-tree / jellystem / copper-stromatolite),
    // extend a powered roboport relay chain toward the target with a ±5 tile keepout.
    let mut auto_bridged: Option<Json> = None;
    if status["state"].as_str() == Some("needs_construction_network")
        && extract_xy(&status["target"]["position"]).is_some()
    {
        if let Some(bridged) =
            bridge_trigger_construction_network(ctx, &poll_surface, tech, &status, &protected)?
        {
            auto_bridged = Some(bridged);
            if !poll_interval.is_zero() {
                std::thread::sleep(poll_interval);
            }
            status = {
                let store = crate::execution::district::store(ctx)?;
                let _guard = store.lock_game_mutation(Some(&poll_surface))?;
                bridge.call("satisfy_research_trigger", make_request())?
            };
            if let Some(next_surface) = status["surface"].as_str() {
                poll_surface = next_surface.to_owned();
            }
        }
    }

    while status["state"].as_str() == Some("needs_construction_network") && started.elapsed() < wait
    {
        let has_pad = bridge
            .call("landing_pads", json!({"surface": poll_surface}))
            .ok()
            .and_then(|res| {
                res.get("pads")
                    .and_then(Json::as_array)
                    .map(|pads| pads.iter().any(|p| p["ai"] == true))
            })
            .unwrap_or(false);
        if !has_pad {
            break;
        }
        crate::core::taskctl::checkpoint()?;
        if !poll_interval.is_zero() {
            std::thread::sleep(poll_interval);
        }
        let store = crate::execution::district::store(ctx)?;
        let _guard = store.lock_game_mutation(Some(&surface))?;
        status = bridge.call("satisfy_research_trigger", make_request())?;
        if let Some(next_surface) = status["surface"].as_str() {
            poll_surface = next_surface.to_owned();
        }
    }

    // 2) Auto-deploy a solid mining drill + direct-drop chest + pole + power link when needed.
    let mut auto_mined: Option<Json> = None;
    if status["state"].as_str() == Some("mining_machine_required")
        && status["extractor_kind"].as_str() == Some("mining-drill")
        && extract_xy(&status["target"]["position"]).is_some()
    {
        if let Some(deployed) =
            deploy_trigger_miner(ctx, &poll_surface, tech, &status, &protected)?
        {
            auto_mined = Some(deployed);
            if !poll_interval.is_zero() {
                std::thread::sleep(poll_interval);
            }
            status = {
                let store = crate::execution::district::store(ctx)?;
                let _guard = store.lock_game_mutation(Some(&poll_surface))?;
                bridge.call("satisfy_research_trigger", make_request())?
            };
            if let Some(next_surface) = status["surface"].as_str() {
                poll_surface = next_surface.to_owned();
            }
        }
    }

    // 2b) One-shot power recovery if an existing extractor on the target resource is unpowered.
    let mut recovered_extractor_power = false;
    let mut auto_powered_extractor: Option<Json> = None;
    if status["state"].as_str() == Some("extractor_needs_attention")
        && status["extractors"]["unpowered"].as_u64().unwrap_or(0) > 0
    {
        recovered_extractor_power = true;
        if let Some(powered) =
            recover_unpowered_extractor(ctx, &poll_surface, tech, &status, &protected)?
        {
            auto_powered_extractor = Some(powered);
            if !poll_interval.is_zero() {
                std::thread::sleep(poll_interval);
            }
            status = {
                let store = crate::execution::district::store(ctx)?;
                let _guard = store.lock_game_mutation(Some(&poll_surface))?;
                bridge.call("satisfy_research_trigger", make_request())?
            };
            if let Some(next_surface) = status["surface"].as_str() {
                poll_surface = next_surface.to_owned();
            }
        }
    }

    // 3) One-shot output drain when a craft-item trigger stalls on an output_full machine.
    let mut drained_output = false;
    let mut drain_started: Option<Instant> = None;
    let mut drain_warmup_polls: usize = 0;
    let mut auto_drained: Option<Json> = None;
    if is_output_full_stall(&status) {
        drained_output = true;
        if let Some(deployed) =
            deploy_output_drain(ctx, &poll_surface, tech, &status, &protected)?
        {
            auto_drained = Some(deployed);
            drain_started = Some(Instant::now());
            if !poll_interval.is_zero() {
                std::thread::sleep(poll_interval);
            }
            status = {
                let store = crate::execution::district::store(ctx)?;
                let _guard = store.lock_game_mutation(Some(&poll_surface))?;
                bridge.call("satisfy_research_trigger", make_request())?
            };
            if let Some(next_surface) = status["surface"].as_str() {
                poll_surface = next_surface.to_owned();
            }
        }
    }

    // 3b) One-shot Vulcanus volcanic-rock harvest + relay roboport expansion when pre-BMD foundry/tungsten-carbide stalls.
    let mut expanded_rock_harvest = false;
    let mut rock_harvest_started: Option<Instant> = None;
    let mut rock_harvest_warmup_polls: usize = 0;
    let mut auto_rock_harvest: Option<Json> = None;
    if needs_vulcanus_rock_harvest_recovery(ctx, &poll_surface, &status) {
        expanded_rock_harvest = true;
        if let Some(harvest_res) =
            trigger_vulcanus_rock_harvest_recovery(ctx, &poll_surface, &protected, poll_interval)?
        {
            auto_rock_harvest = Some(harvest_res);
            rock_harvest_started = Some(Instant::now());
            if !poll_interval.is_zero() {
                std::thread::sleep(poll_interval);
            }
            status = {
                let store = crate::execution::district::store(ctx)?;
                let _guard = store.lock_game_mutation(Some(&poll_surface))?;
                bridge.call("satisfy_research_trigger", make_request())?
            };
            if let Some(next_surface) = status["surface"].as_str() {
                poll_surface = next_surface.to_owned();
            }
        }
    }

    // 3c) One-shot pure-vanilla Gleba bootstrap for biochamber (nutrients x 10) and bioflux (biochamber x 1).
    let mut gleba_bootstrap_started: Option<Instant> = None;
    let mut gleba_bootstrap_polls: usize = 0;
    let mut auto_gleba_bootstrap: Option<Json> = None;
    if matches!(
        status["state"].as_str(),
        Some("production_required" | "craft_stalled")
    ) && crate::rules::surface_ctx::canonical_planet(&poll_surface) == "gleba"
        && matches!(tech, "biochamber" | "bioflux")
    {
        if let Some(boot_res) = crate::execution::plan_run::gleba_bootstrap_craft_trigger(
            ctx,
            &poll_surface,
            tech,
            &protected,
        )? {
            auto_gleba_bootstrap = Some(boot_res);
            gleba_bootstrap_started = Some(Instant::now());
            if !poll_interval.is_zero() {
                std::thread::sleep(poll_interval);
            }
            status = {
                let store = crate::execution::district::store(ctx)?;
                let _guard = store.lock_game_mutation(Some(&poll_surface))?;
                bridge.call("satisfy_research_trigger", make_request())?
            };
            if let Some(next_surface) = status["surface"].as_str() {
                poll_surface = next_surface.to_owned();
            }
        }
    }

    let drain_warming_up = |st: &Json, started_at: Option<Instant>, polls: usize| -> bool {
        let Some(t0) = started_at else {
            return false;
        };
        if !is_output_full_stall(st) {
            return false;
        }
        if poll_interval.is_zero() {
            polls < 3
        } else {
            t0.elapsed() < Duration::from_secs(15)
        }
    };

    let rock_harvest_warming_up = |st: &Json, started_at: Option<Instant>, polls: usize| -> bool {
        let Some(t0) = started_at else {
            return false;
        };
        if st["state"].as_str() != Some("craft_stalled") {
            return false;
        }
        if poll_interval.is_zero() {
            polls < 3
        } else {
            t0.elapsed() < Duration::from_secs(90)
        }
    };

    let gleba_bootstrap_warming_up = |st: &Json, started_at: Option<Instant>, polls: usize| -> bool {
        let Some(t0) = started_at else {
            return false;
        };
        if !matches!(st["state"].as_str(), Some("craft_stalled" | "production_required")) {
            return false;
        }
        if poll_interval.is_zero() {
            polls < 3
        } else {
            t0.elapsed() < Duration::from_secs(60)
        }
    };

    let aquilo_has_ai_furnace = crate::rules::surface_ctx::canonical_planet(&poll_surface) == "aquilo"
        && ctx
            .with_snap(|snap| {
                snap.assets
                    .assets
                    .values()
                    .any(|a| a.owner == "ai" && a.name == "electric-furnace")
            })
            .unwrap_or(false);
    let aquilo_furnace_warming_up = |st: &Json| -> bool {
        // On Aquilo, a freshly placed frozen electric-furnace reports recipe == nil
        // (machines.total == 0 -> "production_required") until it thaws for its first tick.
        aquilo_has_ai_furnace
            && st["state"].as_str() == Some("production_required")
            && st["trigger_type"].as_str() == Some("craft-item")
            && st["item"].as_str() == Some("lithium-plate")
            && !poll_interval.is_zero()
    };

    while (is_awaiting_trigger_state(status["state"].as_str())
        || is_craft_warming_up(&status)
        || aquilo_furnace_warming_up(&status)
        || drain_warming_up(&status, drain_started, drain_warmup_polls)
        || rock_harvest_warming_up(&status, rock_harvest_started, rock_harvest_warmup_polls)
        || gleba_bootstrap_warming_up(&status, gleba_bootstrap_started, gleba_bootstrap_polls))
        && (started.elapsed() < wait
            || gleba_bootstrap_warming_up(&status, gleba_bootstrap_started, gleba_bootstrap_polls))
    {
        if drain_started.is_some() && is_output_full_stall(&status) {
            drain_warmup_polls += 1;
        }
        if rock_harvest_started.is_some() && status["state"].as_str() == Some("craft_stalled") {
            rock_harvest_warmup_polls += 1;
        }
        if gleba_bootstrap_started.is_some()
            && matches!(status["state"].as_str(), Some("craft_stalled" | "production_required"))
        {
            gleba_bootstrap_polls += 1;
        }
        crate::core::taskctl::checkpoint()?;
        if !poll_interval.is_zero() {
            std::thread::sleep(poll_interval);
        }
        status = bridge.call(
            "satisfy_research_trigger",
            json!({
                "surface": poll_surface,
                "tech": tech,
                "poll": true
            }),
        )?;
        if let Some(next_surface) = status["surface"].as_str() {
            poll_surface = next_surface.to_owned();
        }
        if !recovered_extractor_power
            && status["state"].as_str() == Some("extractor_needs_attention")
            && status["extractors"]["unpowered"].as_u64().unwrap_or(0) > 0
        {
            recovered_extractor_power = true;
            if let Some(powered) =
                recover_unpowered_extractor(ctx, &poll_surface, tech, &status, &protected)?
            {
                auto_powered_extractor = Some(powered);
                if !poll_interval.is_zero() {
                    std::thread::sleep(poll_interval);
                }
                status = {
                    let store = crate::execution::district::store(ctx)?;
                    let _guard = store.lock_game_mutation(Some(&poll_surface))?;
                    bridge.call("satisfy_research_trigger", make_request())?
                };
                if let Some(next_surface) = status["surface"].as_str() {
                    poll_surface = next_surface.to_owned();
                }
            }
        }
        if !drained_output && is_output_full_stall(&status) {
            drained_output = true;
            if let Some(deployed) =
                deploy_output_drain(ctx, &poll_surface, tech, &status, &protected)?
            {
                auto_drained = Some(deployed);
                drain_started = Some(Instant::now());
                if !poll_interval.is_zero() {
                    std::thread::sleep(poll_interval);
                }
                status = {
                    let store = crate::execution::district::store(ctx)?;
                    let _guard = store.lock_game_mutation(Some(&poll_surface))?;
                    bridge.call("satisfy_research_trigger", make_request())?
                };
                if let Some(next_surface) = status["surface"].as_str() {
                    poll_surface = next_surface.to_owned();
                }
            }
        }
        if !expanded_rock_harvest && needs_vulcanus_rock_harvest_recovery(ctx, &poll_surface, &status)
        {
            expanded_rock_harvest = true;
            if let Some(harvest_res) = trigger_vulcanus_rock_harvest_recovery(
                ctx,
                &poll_surface,
                &protected,
                poll_interval,
            )? {
                auto_rock_harvest = Some(harvest_res);
                rock_harvest_started = Some(Instant::now());
                if !poll_interval.is_zero() {
                    std::thread::sleep(poll_interval);
                }
                status = {
                    let store = crate::execution::district::store(ctx)?;
                    let _guard = store.lock_game_mutation(Some(&poll_surface))?;
                    bridge.call("satisfy_research_trigger", make_request())?
                };
                if let Some(next_surface) = status["surface"].as_str() {
                    poll_surface = next_surface.to_owned();
                }
            }
        }
    }

    if !resolved_prereqs.is_empty() {
        status["resolved_prerequisites"] = json!(resolved_prereqs);
    }
    if let Some(bridged) = auto_bridged {
        status["auto_bridged_construction_network"] = bridged;
    }
    if let Some(mined) = auto_mined {
        status["auto_mined"] = mined;
    }
    if let Some(powered) = auto_powered_extractor {
        status["auto_powered_extractor"] = powered;
    }
    if let Some(drained) = auto_drained {
        status["auto_drained"] = drained;
    }
    if let Some(rock_harvest) = auto_rock_harvest {
        status["auto_rock_harvest"] = rock_harvest;
    }
    if let Some(boot) = auto_gleba_bootstrap {
        status["auto_gleba_bootstrap"] = boot;
    }

    if is_awaiting_trigger_state(status["state"].as_str()) {
        status["ok"] = json!(false);
        status["timed_out"] = json!(true);
    } else if is_trigger_satisfied(&status) {
        let _ = ctx.perception.refresh_game_data();
    }
    enrich_trigger_status(&mut status);
    Ok(status)
}

fn run_satisfy_research_trigger(
    ctx: &crate::logistics::LogisticsContext,
    tech: &str,
    radius: &Json,
    wait_s: u64,
    preview: bool,
    poll_interval: std::time::Duration,
) -> Result<Json> {
    let visited = std::collections::HashSet::new();
    run_satisfy_research_trigger_inner(
        ctx,
        tech,
        radius,
        wait_s,
        preview,
        poll_interval,
        0,
        &visited,
    )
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

    struct TriggerBuildMockBridge {
        replies: Mutex<VecDeque<Json>>,
        calls: Mutex<Vec<(String, Json)>>,
        next_job: AtomicUsize,
        reject_placement: Box<dyn Fn(&Json) -> bool + Send + Sync>,
    }

    impl TriggerBuildMockBridge {
        fn new(
            replies: Vec<Json>,
            reject_placement: impl Fn(&Json) -> bool + Send + Sync + 'static,
        ) -> Self {
            Self {
                replies: Mutex::new(VecDeque::from(replies)),
                calls: Mutex::new(Vec::new()),
                next_job: AtomicUsize::new(100),
                reject_placement: Box::new(reject_placement),
            }
        }
    }

    impl crate::core::Bridge for TriggerBuildMockBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            self.calls.lock().unwrap().push((cmd.to_owned(), args.clone()));
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 10})),
                "set_config" => Ok(json!({})),
                "export_prototypes" => {
                    if args["kind"] == "recipes" {
                        Ok(json!({
                            "electric-mining-drill": {"e": true},
                            "steel-chest": {"e": true},
                            "iron-chest": {"e": true},
                            "wooden-chest": {"e": true},
                            "medium-electric-pole": {"e": true},
                            "small-electric-pole": {"e": true},
                            "inserter": {"e": true},
                            "fast-inserter": {"e": true},
                            "long-handed-inserter": {"e": true}
                        }))
                    } else {
                        Ok(json!({}))
                    }
                }
                "read_map_tags" => Ok(json!({"tags": []})),
                "agent_status" => Ok(json!([])),
                "check_placement" => {
                    if (self.reject_placement)(&args) {
                        Ok(json!({"preflight": {"conflict": 1, "player_block": 0}, "conflicts": [{"reason": "blocked"}]}))
                    } else {
                        Ok(json!({"preflight": {"conflict": 0, "player_block": 0}, "conflicts": []}))
                    }
                }
                "build" => {
                    let job = self.next_job.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"accepted": true, "job": job}))
                }
                "job_status" => Ok(json!({"id": args["id"], "state": "done"})),
                "pole_networks" => Ok(json!({"networks": []})),
                "satisfy_research_trigger" => self
                    .replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .ok_or_else(|| Error::Command("trigger build mock queue exhausted".into())),
                other => Err(Error::Command(format!(
                    "unexpected trigger build mock call: {other}"
                ))),
            }
        }
    }

    fn mock_ctx_dyn(
        surface: &str,
        bridge: Arc<dyn crate::core::Bridge>,
    ) -> (crate::logistics::LogisticsContext, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "fai-trigger-build-test-{}-{}",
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
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(crate::rules::TechState::everything()),
        ));
        let ctx = crate::logistics::LogisticsContext::new(settings, perception, Some(store), None, None);
        (ctx, dir)
    }

    #[test]
    fn prereq_recursion_auto_mines_calcite_and_unlocks_foundry() {
        let bridge = Arc::new(TriggerBuildMockBridge::new(
            vec![
                // Outer foundry: blocked by calcite-processing prereq.
                json!({
                    "tech": "foundry",
                    "surface": "vulcanus",
                    "researched": false,
                    "trigger_type": "craft-item",
                    "prerequisites": ["calcite-processing"],
                    "state": "waiting_for_prerequisites",
                    "ok": false
                }),
                // Recursive calcite-processing: no drill on calcite patch yet.
                json!({
                    "tech": "calcite-processing",
                    "surface": "vulcanus",
                    "researched": false,
                    "trigger_type": "mine-entity",
                    "trigger_kind": "resource",
                    "resources": ["calcite"],
                    "extractor_kind": "mining-drill",
                    "compatible_extractors": ["burner-mining-drill", "electric-mining-drill"],
                    "target": {"name": "calcite", "resource_category": "basic-solid", "position": {"x": 45.5, "y": -30.5}},
                    "state": "mining_machine_required",
                    "ok": false
                }),
                // After deploy_trigger_miner builds drill+chest+pole and links power.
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
                // Poll completes calcite-processing.
                json!({
                    "tech": "calcite-processing",
                    "surface": "vulcanus",
                    "researched": true,
                    "trigger_type": "mine-entity",
                    "state": "triggered",
                    "ok": true
                }),
                // Re-issued outer foundry now unlocked and crafting -> triggered.
                json!({
                    "tech": "foundry",
                    "surface": "vulcanus",
                    "researched": true,
                    "trigger_type": "craft-item",
                    "item": "tungsten-carbide",
                    "state": "triggered",
                    "ok": true
                }),
            ],
            |_| false,
        ));
        let (ctx, dir) = mock_ctx_dyn("vulcanus", bridge.clone());
        let res = run_satisfy_research_trigger(
            &ctx,
            "foundry",
            &json!(384),
            10,
            false,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(res["state"], json!("triggered"));
        assert_eq!(res["researched"], json!(true));
        assert_eq!(res["resolved_prerequisites"], json!(["calcite-processing"]));

        let calls = bridge.calls.lock().unwrap();
        let builds: Vec<&Json> = calls
            .iter()
            .filter(|(c, _)| c == "build")
            .map(|(_, a)| a)
            .collect();
        assert_eq!(builds.len(), 1);
        assert_eq!(builds[0]["label"], json!("trigger-mine:calcite-processing:calcite"));
        let ents = builds[0]["entities"].as_array().unwrap();
        assert_eq!(ents.len(), 3);
        assert_eq!(ents[0]["n"], json!("electric-mining-drill"));
        assert_eq!(ents[0]["x"], json!(45.5));
        assert_eq!(ents[0]["y"], json!(-30.5));
        // Facing N -> drop chest at (dx + 1, dy - 1) = (45, -33) -> center (45.5, -32.5).
        assert_eq!(ents[1]["n"], json!("steel-chest"));
        assert_eq!(ents[1]["x"], json!(45.5));
        assert_eq!(ents[1]["y"], json!(-32.5));
        assert_eq!(ents[2]["n"], json!("medium-electric-pole"));
        assert!(calls.iter().any(|(c, _)| c == "pole_networks"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn craft_stalled_output_full_deploys_single_drain_and_unlocks() {
        let bridge = Arc::new(TriggerBuildMockBridge::new(
            vec![
                // Machine at (-62.5, -24.5) is stalled with full output.
                json!({
                    "tech": "foundry",
                    "surface": "vulcanus",
                    "researched": false,
                    "trigger_type": "craft-item",
                    "item": "tungsten-carbide",
                    "required_count": 1,
                    "machines": {
                        "total": 1,
                        "working": 0,
                        "output_full": 1,
                        "missing_ingredients": 0,
                        "unpowered": 0,
                        "frozen": 0,
                        "statuses": {"output_full": 1}
                    },
                    "target": {
                        "name": "assembling-machine-2",
                        "recipe": "tungsten-carbide",
                        "position": {"x": -62.5, "y": -24.5},
                        "status": "output_full"
                    },
                    "state": "craft_stalled",
                    "ok": false
                }),
                // Right after drain build, inserter is mid-first-swing (still output_full for 1 tick).
                json!({
                    "tech": "foundry",
                    "surface": "vulcanus",
                    "researched": false,
                    "trigger_type": "craft-item",
                    "item": "tungsten-carbide",
                    "machines": {
                        "total": 1,
                        "working": 0,
                        "output_full": 1,
                        "statuses": {"output_full": 1}
                    },
                    "target": {
                        "name": "assembling-machine-2",
                        "position": {"x": -62.5, "y": -24.5},
                        "status": "output_full"
                    },
                    "state": "craft_stalled",
                    "ok": false
                }),
                // Next poll: assembler resumed and finished crafting -> triggered!
                json!({
                    "tech": "foundry",
                    "surface": "vulcanus",
                    "researched": true,
                    "trigger_type": "craft-item",
                    "item": "tungsten-carbide",
                    "state": "triggered",
                    "ok": true
                }),
            ],
            |_| false,
        ));
        let (ctx, dir) = mock_ctx_dyn("vulcanus", bridge.clone());
        let res = run_satisfy_research_trigger(
            &ctx,
            "foundry",
            &json!(384),
            10,
            false,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(res["state"], json!("triggered"));
        assert_eq!(res["auto_drained"]["built"], json!(true));

        let calls = bridge.calls.lock().unwrap();
        let builds: Vec<&Json> = calls
            .iter()
            .filter(|(c, _)| c == "build")
            .map(|(_, a)| a)
            .collect();
        // Must build drain AT MOST ONCE even though status was still output_full for 1 poll.
        assert_eq!(builds.len(), 1);
        assert_eq!(builds[0]["label"], json!("trigger-drain:foundry"));
        let ents = builds[0]["entities"].as_array().unwrap();
        assert_eq!(ents[0]["n"], json!("fast-inserter"));
        // Machine top-left (-64, -26), north edge first slot: inserter (-64, -27) facing S (8), chest (-64, -28).
        assert_eq!(ents[0]["x"], json!(-63.5));
        assert_eq!(ents[0]["y"], json!(-26.5));
        assert_eq!(ents[0]["d"], json!(8));
        assert_eq!(ents[1]["n"], json!("steel-chest"));
        assert_eq!(ents[1]["x"], json!(-63.5));
        assert_eq!(ents[1]["y"], json!(-27.5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn craft_stalled_output_full_falls_back_to_long_handed_inserter_over_belts() {
        let bridge = Arc::new(TriggerBuildMockBridge::new(
            vec![
                json!({
                    "tech": "foundry",
                    "surface": "vulcanus",
                    "researched": false,
                    "trigger_type": "craft-item",
                    "item": "tungsten-carbide",
                    "machines": {"total": 1, "working": 0, "output_full": 1, "statuses": {"output_full": 1}},
                    "target": {"name": "assembling-machine-2", "position": {"x": 1.5, "y": 1.5}, "status": "output_full"},
                    "state": "craft_stalled",
                    "ok": false
                }),
                json!({
                    "tech": "foundry",
                    "surface": "vulcanus",
                    "researched": true,
                    "state": "triggered",
                    "ok": true
                }),
            ],
            // Block all 1-tile fast-inserter placements so Pass 2 long-handed-inserter must be used.
            |req| {
                req["entities"]
                    .as_array()
                    .is_some_and(|ents| ents.iter().any(|e| e["n"] == "fast-inserter"))
            },
        ));
        let (ctx, dir) = mock_ctx_dyn("vulcanus", bridge.clone());
        let res = run_satisfy_research_trigger(
            &ctx,
            "foundry",
            &json!(384),
            10,
            false,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(res["state"], json!("triggered"));
        let calls = bridge.calls.lock().unwrap();
        let build = calls.iter().find(|(c, _)| c == "build").unwrap();
        let ents = build.1["entities"].as_array().unwrap();
        assert_eq!(ents[0]["n"], json!("long-handed-inserter"));
        // Machine at [0..3)x[0..3), first Pass-2 north slot: ins (0, -2) facing S (8), chest (0, -4).
        assert_eq!(ents[0]["x"], json!(0.5));
        assert_eq!(ents[0]["y"], json!(-1.5));
        assert_eq!(ents[0]["d"], json!(8));
        assert_eq!(ents[1]["n"], json!("steel-chest"));
        assert_eq!(ents[1]["x"], json!(0.5));
        assert_eq!(ents[1]["y"], json!(-3.5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prereq_depth_limit_and_cycle_guard_stop_safely() {
        // Cycle: tech-a -> tech-b -> tech-a must stop without infinite recursion.
        let cycle_bridge = Arc::new(TriggerMockBridge::new(vec![
            json!({
                "tech": "tech-a",
                "surface": "vulcanus",
                "researched": false,
                "prerequisites": ["tech-b"],
                "state": "waiting_for_prerequisites",
                "ok": false
            }),
            json!({
                "tech": "tech-b",
                "surface": "vulcanus",
                "researched": false,
                "prerequisites": ["tech-a"],
                "state": "waiting_for_prerequisites",
                "ok": false
            }),
        ]));
        let (ctx, dir) = mock_ctx("vulcanus", cycle_bridge.clone());
        let res = run_satisfy_research_trigger(
            &ctx,
            "tech-a",
            &json!(384),
            5,
            false,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(res["state"], json!("waiting_for_prerequisites"));
        assert_eq!(res["prerequisite_results"].as_array().unwrap().len(), 1);
        assert_eq!(
            cycle_bridge
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(c, _)| c == "satisfy_research_trigger")
                .count(),
            2
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Depth limit: depth 0 (t0) -> depth 1 (t1) -> depth 2 (t2 stops recursing on t3).
        let depth_bridge = Arc::new(TriggerMockBridge::new(vec![
            json!({"tech": "t0", "surface": "vulcanus", "researched": false, "prerequisites": ["t1"], "state": "waiting_for_prerequisites", "ok": false}),
            json!({"tech": "t1", "surface": "vulcanus", "researched": false, "prerequisites": ["t2"], "state": "waiting_for_prerequisites", "ok": false}),
            json!({"tech": "t2", "surface": "vulcanus", "researched": false, "prerequisites": ["t3"], "state": "waiting_for_prerequisites", "ok": false}),
        ]));
        let (dctx, ddir) = mock_ctx("vulcanus", depth_bridge.clone());
        let dres = run_satisfy_research_trigger(
            &dctx,
            "t0",
            &json!(384),
            5,
            false,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(dres["state"], json!("waiting_for_prerequisites"));
        assert_eq!(
            depth_bridge
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(c, _)| c == "satisfy_research_trigger")
                .count(),
            3
        );
        let _ = std::fs::remove_dir_all(&ddir);
    }

    #[test]
    fn preview_and_pumpjack_never_mutate_or_auto_deploy() {
        // Preview on waiting_for_prerequisites / mining_machine_required / craft_stalled: strict TriggerMockBridge rejects any build/check_placement/pole_networks.
        for reply in [
            json!({
                "tech": "foundry",
                "surface": "vulcanus",
                "researched": false,
                "prerequisites": ["calcite-processing"],
                "state": "waiting_for_prerequisites",
                "ok": false
            }),
            json!({
                "tech": "calcite-processing",
                "surface": "vulcanus",
                "researched": false,
                "resources": ["calcite"],
                "extractor_kind": "mining-drill",
                "target": {"name": "calcite", "position": {"x": 10.5, "y": 10.5}},
                "state": "mining_machine_required",
                "ok": false
            }),
            json!({
                "tech": "foundry",
                "surface": "vulcanus",
                "researched": false,
                "machines": {"total": 1, "working": 0, "output_full": 1, "statuses": {"output_full": 1}},
                "target": {"name": "assembling-machine-2", "position": {"x": -62.5, "y": -24.5}},
                "state": "craft_stalled",
                "ok": false
            }),
        ] {
            let expected_state = reply["state"].clone();
            let bridge = Arc::new(TriggerMockBridge::new(vec![reply]));
            let (ctx, dir) = mock_ctx("vulcanus", bridge.clone());
            let res = run_satisfy_research_trigger(
                &ctx,
                "foundry",
                &json!(384),
                5,
                true,
                Duration::ZERO,
            )
            .unwrap();
            assert_eq!(res["state"], expected_state);
            assert!(bridge
                .calls
                .lock()
                .unwrap()
                .iter()
                .all(|(c, _)| c != "build" && c != "check_placement" && c != "pole_networks"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        // Non-preview pumpjack (crude-oil) must NOT deploy a mining-drill.
        let oil_bridge = Arc::new(TriggerMockBridge::new(vec![json!({
            "tech": "oil-processing",
            "surface": "nauvis",
            "researched": false,
            "trigger_type": "mine-entity",
            "trigger_kind": "resource",
            "resources": ["crude-oil"],
            "extractor_kind": "pumpjack",
            "compatible_extractors": ["pumpjack"],
            "target": {"name": "crude-oil", "resource_category": "basic-fluid", "position": {"x": 20.5, "y": 20.5}},
            "state": "mining_machine_required",
            "ok": false
        })]));
        let (octx, odir) = mock_ctx("nauvis", oil_bridge.clone());
        let oil = run_satisfy_research_trigger(
            &octx,
            "oil-processing",
            &json!(384),
            5,
            false,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(oil["state"], json!("mining_machine_required"));
        assert!(oil["recommended_action"]
            .as_str()
            .unwrap()
            .contains("crude-oil"));
        assert!(oil_bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|(c, _)| c != "build" && c != "check_placement" && c != "pole_networks"));
        let _ = std::fs::remove_dir_all(&odir);
    }

    #[test]
    fn awaiting_craft_rate_tail_with_output_full_drains_immediately() {
        let bridge = Arc::new(TriggerBuildMockBridge::new(
            vec![
                // rate_1m > 0 causes Lua to report awaiting_craft even though working == 0 and output_full == 1.
                json!({
                    "tech": "foundry",
                    "surface": "vulcanus",
                    "researched": false,
                    "trigger_type": "craft-item",
                    "item": "tungsten-carbide",
                    "rate_per_s": 0.2,
                    "machines": {
                        "total": 1,
                        "working": 0,
                        "output_full": 1,
                        "statuses": {"output_full": 1}
                    },
                    "target": {
                        "name": "assembling-machine-2",
                        "position": {"x": -62.5, "y": -24.5},
                        "status": "output_full"
                    },
                    "state": "awaiting_craft",
                    "ok": true
                }),
                json!({
                    "tech": "foundry",
                    "surface": "vulcanus",
                    "researched": true,
                    "state": "triggered",
                    "ok": true
                }),
            ],
            |_| false,
        ));
        let (ctx, dir) = mock_ctx_dyn("vulcanus", bridge.clone());
        let res = run_satisfy_research_trigger(
            &ctx,
            "foundry",
            &json!(384),
            10,
            false,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(res["state"], json!("triggered"));
        assert_eq!(res["auto_drained"]["built"], json!(true));
        let calls = bridge.calls.lock().unwrap();
        let build = calls.iter().find(|(c, _)| c == "build").unwrap();
        assert_eq!(build.1["label"], json!("trigger-drain:foundry"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn big_mining_drill_trigger_expands_rock_relay_once_and_preview_never_mutates() {
        struct RockTriggerMockBridge {
            replies: Mutex<VecDeque<Json>>,
            harvest_calls: AtomicUsize,
            calls: Mutex<Vec<(String, Json)>>,
            next_job: AtomicUsize,
        }

        impl crate::core::Bridge for RockTriggerMockBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                self.calls.lock().unwrap().push((cmd.to_owned(), args.clone()));
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 200})),
                    "set_config" => Ok(json!({})),
                    "export_prototypes" => {
                        if args["kind"] == "recipes" {
                            Ok(json!({
                                "roboport": {"e": true},
                                "medium-electric-pole": {"e": true},
                                "small-electric-pole": {"e": true}
                            }))
                        } else if args["kind"] == "technologies" {
                            Ok(json!({
                                "big-mining-drill": {"r": false}
                            }))
                        } else {
                            Ok(json!({}))
                        }
                    }
                    "read_map_tags" => Ok(json!({"tags": []})),
                    "agent_status" => Ok(json!([])),
                    "harvest_rocks" => {
                        let n = self.harvest_calls.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            Ok(json!({
                                "ok": true,
                                "surface": "vulcanus",
                                "ordered": 2,
                                "already_ordered": 0,
                                "available_rocks": 2,
                                "chests": [{"x": -182, "y": -140, "item_count": 0}],
                                "robots": 10,
                                "roboports": [{"x": -178.0, "y": -142.0}],
                                "outside_rocks": [
                                    {"x": -100.0, "y": -142.0},
                                    {"x": -96.0, "y": -140.0},
                                    {"x": -92.0, "y": -144.0}
                                ]
                            }))
                        } else {
                            Ok(json!({
                                "ok": true,
                                "surface": "vulcanus",
                                "ordered": 45,
                                "already_ordered": 0,
                                "available_rocks": 45,
                                "chests": [{"x": -182, "y": -140, "item_count": 100}],
                                "robots": 10,
                                "roboports": [{"x": -178.0, "y": -142.0}, {"x": -132.0, "y": -142.0}],
                                "outside_rocks": []
                            }))
                        }
                    }
                    "check_placement" => {
                        Ok(json!({"preflight": {"conflict": 0, "player_block": 0}, "conflicts": []}))
                    }
                    "build" => {
                        let job = self.next_job.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"accepted": true, "job": job}))
                    }
                    "job_status" => Ok(json!({"id": args["id"], "state": "done"})),
                    "pole_networks" => Ok(json!({"networks": []})),
                    "satisfy_research_trigger" => self
                        .replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .ok_or_else(|| Error::Command("rock trigger mock exhausted".into())),
                    other => Err(Error::Command(format!("unexpected rock trigger call: {other}"))),
                }
            }
        }

        // 1) Non-preview craft_stalled on foundry expands relay roboport once, warms up, and unlocks.
        let bridge = Arc::new(RockTriggerMockBridge {
            replies: Mutex::new(VecDeque::from(vec![
                json!({
                    "tech": "big-mining-drill",
                    "surface": "vulcanus",
                    "researched": false,
                    "trigger_type": "craft-item",
                    "item": "foundry",
                    "required_count": 1,
                    "machines": {
                        "total": 1,
                        "working": 0,
                        "missing_ingredients": 1,
                        "output_full": 0,
                        "unpowered": 0,
                        "frozen": 0,
                        "statuses": {"missing_ingredients": 1}
                    },
                    "state": "craft_stalled",
                    "ok": false
                }),
                // Still stalled on re-issue while robots fly out; must NOT build a second roboport.
                json!({
                    "tech": "big-mining-drill",
                    "surface": "vulcanus",
                    "researched": false,
                    "trigger_type": "craft-item",
                    "item": "foundry",
                    "machines": {
                        "total": 1,
                        "working": 0,
                        "missing_ingredients": 1,
                        "output_full": 0,
                        "unpowered": 0,
                        "frozen": 0,
                        "statuses": {"missing_ingredients": 1}
                    },
                    "state": "craft_stalled",
                    "ok": false
                }),
                // Poll after ore arrives and foundry crafts -> triggered!
                json!({
                    "tech": "big-mining-drill",
                    "surface": "vulcanus",
                    "researched": true,
                    "trigger_type": "craft-item",
                    "item": "foundry",
                    "state": "triggered",
                    "ok": true
                }),
            ])),
            harvest_calls: AtomicUsize::new(0),
            calls: Mutex::new(Vec::new()),
            next_job: AtomicUsize::new(700),
        });
        let (ctx, dir) = mock_ctx_dyn("vulcanus", bridge.clone());
        let res = run_satisfy_research_trigger(
            &ctx,
            "big-mining-drill",
            &json!(384),
            10,
            false,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(res["state"], json!("triggered"));
        assert_eq!(res["auto_rock_harvest"]["marked"], json!(45));
        let relays = res["auto_rock_harvest"]["relays"].as_array().unwrap();
        assert_eq!(relays.len(), 1);
        let calls = bridge.calls.lock().unwrap();
        let builds: Vec<&Json> = calls
            .iter()
            .filter(|(c, _)| c == "build")
            .map(|(_, a)| a)
            .collect();
        // Single-shot guard: at most 1 relay roboport built even across repeated craft_stalled polls.
        assert_eq!(builds.len(), 1);
        assert_eq!(builds[0]["label"], json!("rock-relay:vulcanus:1"));
        assert!(calls.iter().any(|(c, _)| c == "pole_networks"));
        let _ = std::fs::remove_dir_all(&dir);

        // 2) preview=true must NEVER call harvest_rocks, build, or pole_networks.
        let preview_bridge = Arc::new(TriggerMockBridge::new(vec![json!({
            "tech": "big-mining-drill",
            "surface": "vulcanus",
            "researched": false,
            "trigger_type": "craft-item",
            "item": "foundry",
            "machines": {"total": 1, "working": 0, "missing_ingredients": 1, "output_full": 0},
            "state": "craft_stalled",
            "ok": false
        })]));
        let (pctx, pdir) = mock_ctx("vulcanus", preview_bridge.clone());
        let prev = run_satisfy_research_trigger(
            &pctx,
            "big-mining-drill",
            &json!(384),
            10,
            true,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(prev["state"], json!("craft_stalled"));
        assert!(preview_bridge
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|(c, _)| c != "harvest_rocks" && c != "build" && c != "pole_networks"));
        let _ = std::fs::remove_dir_all(&pdir);
    }

    #[test]
    fn unpowered_extractor_recovery_adds_pole_and_links_power() {
        let bridge = Arc::new(TriggerBuildMockBridge::new(
            vec![
                json!({
                    "tech": "calcite-processing",
                    "surface": "vulcanus",
                    "researched": false,
                    "trigger_type": "mine-entity",
                    "trigger_kind": "resource",
                    "resources": ["calcite"],
                    "extractor_kind": "mining-drill",
                    "extractors": {"built": 1, "working": 0, "unpowered": 1, "blocked": 0, "ghosts": 0, "statuses": {"unpowered": 1}},
                    "target": {"name": "electric-mining-drill", "position": {"x": 45.5, "y": -30.5}, "status": "unpowered"},
                    "state": "extractor_needs_attention",
                    "ok": false
                }),
                json!({
                    "tech": "calcite-processing",
                    "surface": "vulcanus",
                    "researched": true,
                    "state": "triggered",
                    "ok": true
                }),
            ],
            |_| false,
        ));
        let (ctx, dir) = mock_ctx_dyn("vulcanus", bridge.clone());
        let res = run_satisfy_research_trigger(
            &ctx,
            "calcite-processing",
            &json!(384),
            10,
            false,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(res["state"], json!("triggered"));
        assert_eq!(res["auto_powered_extractor"]["built"], json!(true));
        let calls = bridge.calls.lock().unwrap();
        let build = calls.iter().find(|(c, _)| c == "build").unwrap();
        assert_eq!(build.1["label"], json!("trigger-power:calcite-processing"));
        assert!(calls.iter().any(|(c, _)| c == "pole_networks"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roboports_cover_target_distinguishes_in_range_pod_wait_from_distant_gleba_target() {
        // Fulgora vault outpost: roboport at (331, 341), vault at (330.3, 369.1) -> covered (wait for pods).
        assert!(roboports_cover_target(&[(331.0, 341.0)], (330.3, 369.1), 53.0));
        // Gleba starter base: roboport at (-40, 23), yumako-tree at (-132, -152) -> out of range (bridge needed).
        assert!(!roboports_cover_target(&[(-40.0, 23.0)], (-132.0, -152.0), 53.0));
        // Gleba copper-stromatolite at (-110, -21) -> dx=70 > 53 -> bridge needed.
        assert!(!roboports_cover_target(&[(-40.0, 23.0)], (-110.0, -21.0), 53.0));
        assert!(!roboports_cover_target(&[], (0.0, 0.0), 53.0));
    }

    #[test]
    fn gleba_biochamber_trigger_preview_never_mutates_world() {
        let bridge = Arc::new(TriggerMockBridge::new(vec![json!({
            "tech": "biochamber",
            "surface": "gleba",
            "researched": false,
            "trigger_type": "craft-item",
            "state": "production_required",
            "ok": false
        })]));
        let (ctx, dir) = mock_ctx("gleba", bridge.clone());
        let res = run_satisfy_research_trigger(
            &ctx,
            "biochamber",
            &json!(384),
            10,
            true,
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(res["state"], json!("production_required"));
        let calls = bridge.calls.lock().unwrap();
        assert!(calls.iter().all(|(c, _)| {
            c != "build" && c != "check_placement" && c != "agent_command" && c != "pole_networks"
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aquilo_frozen_craft_stalled_warms_up_while_other_surfaces_fail_fast() {
        assert!(is_craft_warming_up(&json!({
            "state": "craft_stalled",
            "surface": "aquilo",
            "machines": {"frozen": 1, "unpowered": 0, "missing_ingredients": 0}
        })));
        assert!(is_craft_warming_up(&json!({
            "state": "craft_stalled",
            "surface": "aquilo",
            "machines": {"frozen": 0, "unpowered": 1, "missing_ingredients": 0}
        })));
        assert!(!is_craft_warming_up(&json!({
            "state": "craft_stalled",
            "surface": "nauvis",
            "machines": {"frozen": 0, "unpowered": 1, "missing_ingredients": 0}
        })));
        assert!(!is_craft_warming_up(&json!({
            "state": "craft_stalled",
            "surface": "nauvis",
            "machines": {"frozen": 1, "unpowered": 0, "missing_ingredients": 0}
        })));
    }

    #[test]
    fn nauvis_frozen_craft_stalled_with_missing_ingredients_fails_fast() {
        assert!(!is_craft_warming_up(&json!({
            "state": "craft_stalled",
            "surface": "nauvis",
            "machines": {"frozen": 1, "unpowered": 0, "missing_ingredients": 1}
        })));
    }
}
