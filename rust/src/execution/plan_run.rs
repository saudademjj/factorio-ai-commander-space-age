use super::{district, lane_feed, mining_exec, placement};
use crate::core::{taskctl, BuildMode, Error, Json, JsonExt, Result};
use crate::logistics::{
    rail_direct::RailSupplier, rail_network::RailNetworkManager, LogisticsContext,
};
use crate::world::{
    journal::{Intent, StepJournal},
    Plan, PlanRecord, WorldStore, WorldTransaction,
};
use serde_json::json;
use std::collections::HashSet;

#[derive(Clone, Copy)]
pub(crate) struct Options {
    pub mode: Option<BuildMode>,
    pub max_steps: usize,
    pub wait: bool,
    pub timeout: f64,
}

pub(crate) fn run(ctx: &LogisticsContext, id: &str, options: Options) -> Result<Json> {
    let _lock = district::store(ctx)?.lock_game_mutation(Some(&ctx.surface()))?;
    let recorded = record(ctx, id)?;
    let owner = ctx.with_district(&recorded.plan.district_id);
    run_locked(&owner, recorded, options)
}

pub(crate) fn record(ctx: &LogisticsContext, id: &str) -> Result<PlanRecord> {
    district::store(ctx)?
        .with_snapshot(Some(&ctx.surface()), |snap| snap.plans.get(id).cloned())?
        .ok_or_else(|| Error::Command(format!("没有计划 {id}")))
}

pub(crate) fn abandon(ctx: &LogisticsContext, id: &str) -> Result<Json> {
    let surface = ctx.surface();
    let world = district::store(ctx)?;
    let _lock = world.lock_game_mutation(Some(&surface))?;
    let current = record(ctx, id)?;
    if current.status == "done" {
        return Err(Error::Command(format!("计划 {id} 已完工")));
    }
    if current.status != "abandoned" {
        let ledger = world.path_for(Some(&surface));
        for step in &current.plan.steps {
            if step.status == "submitted" || StepJournal::new(&ledger, id, &step.id).pending()?.is_some() {
                return Err(Error::Command(format!("计划 {id} 的 {} 尚有施工任务，请先核对任务状态", step.id)));
            }
        }
        let mut tx = WorldTransaction::new(format!("abandon_plan:{id}"));
        tx.remove_hooks.extend(current.pending_hooks.iter()
            .chain(&current.plan.pending_hooks)
            .filter(|hook| hook.status == "pending")
            .map(|hook| hook.hook_id.clone()));
        let mut abandoned = current.clone();
        abandoned.status = "abandoned".into();
        abandoned.pending_hooks.clear();
        abandoned.plan.pending_hooks.clear();
        tx.expected_plans.insert(id.into(), Some(current));
        tx.upsert_plans.push(abandoned);
        world.commit(&tx, Some(&surface))?;
    }
    Ok(json!({"plan":id,"status":"abandoned","ok":true}))
}

pub(crate) fn run_locked(
    ctx: &LogisticsContext,
    mut current: PlanRecord,
    options: Options,
) -> Result<Json> {
    if current.status == "abandoned" {
        return Err(Error::Command(format!("计划 {} 已放弃", current.plan_id)));
    }
    ctx.perception.refresh_game_data()?;
    let surf = ctx.surface();
    let store = district::store(ctx)?;
    let ledger = store.path_for(Some(&surf));
    let replay_existing = current.status == "done";
    let mut plan = current.plan.clone();
    let mode = options
        .mode
        .unwrap_or_else(|| ctx.perception.build_policy().0)
        .as_str();
    let instant_research = mode == "instant" && ctx.settings().instant_research;
    if !instant_research && !replay_existing {
        super::terrain::validate_science_terrain(ctx, &plan)?;
    }
    if plan.product.starts_with("platform:") && plan.steps.iter().any(|s| s.kind == "chemical_cell") {
        super::chemical_network::check_platform_networks(&plan, &ctx.data())?;
        if mode == "ghost" && current.status != "done" {
            return Err(Error::Command("请以角色或直接建造模式执行平台化工补给站，需要核对实体管口".into()));
        }
    }
    if mode == "character" && current.status != "done" {
        let village = super::character::state(ctx)?;
        if !super::mall::active(ctx, &village)?.is_empty() {
            let cfg = ctx.bridge().call("get_config", json!({}))?;
            if cfg["auto_craft"] != false {
                ctx.bridge().call("set_config", json!({"auto_craft":false}))?;
            }
        }
    }
    if let Some(rail) = plan.steps.iter().find(|step| step.kind == "rail_direct") {
        if rail.params["order"]["build_mode"] != mode {
            return Err(Error::Command("请用原施工模式继续这条铁路计划".into()));
        }
    }
    let mut results = Vec::new();
    if let Some((mut previous, index)) = store.with_snapshot(Some(&surf), |snap| {
        snap.plans
            .values()
            .filter(|record| {
                record.plan_id != plan.id && record.plan.district_id == plan.district_id
            })
            .find_map(|record| {
                record
                    .plan
                    .steps
                    .iter()
                    .position(|step| {
                        step.status == "submitted"
                            && step
                                .params
                                .get("_pending_layout")
                                .is_some_and(|v| *v == true)
                    })
                    .map(|index| (record.clone(), index))
            })
    })? {
        let mut other = previous.plan.clone();
        let journal = StepJournal::new(&ledger, &other.id, &other.steps[index].id);
        let mut options = options;
        options.wait = false;
        if let Some(mut barrier) = settle(
            ctx,
            store,
            &mut previous,
            &mut other,
            index,
            &journal,
            options,
            &mut Vec::new(),
        )? {
            barrier["plan"] = json!(other.id);
            if matches!(
                barrier["state"].as_str(),
                Some("queued" | "running" | "blocked" | "unknown" | "needs_reconciliation")
            ) {
                return Ok(output(&plan, results, Some(barrier)));
            }
        }
    }
    let mut dispatched = 0;
    let mut attempted_research = HashSet::new();
    for i in 0..plan.steps.len() {
        taskctl::checkpoint()?;
        let step = &plan.steps[i];
        if matches!(step.status.as_str(), "done" | "skipped") {
            continue;
        }
        let journal = StepJournal::new(&ledger, &plan.id, &step.id);
        if step.status == "submitted" {
            let progress = settle(
                ctx,
                store,
                &mut current,
                &mut plan,
                i,
                &journal,
                options,
                &mut results,
            )?;
            if let Some(in_progress) = progress {
                return Ok(output(&plan, results, Some(in_progress)));
            }
            continue;
        }
        if dispatched >= options.max_steps {
            break;
        }
        if !step.needs.iter().all(|id| {
            plan.step(id)
                .is_some_and(|prev| matches!(prev.status.as_str(), "done" | "skipped"))
        }) {
            results.push(json!({"step":step.id,"status":"waiting","needs":step.needs}));
            continue;
        }
        let need: Vec<_> = step
            .research
            .iter()
            .chain(
                step.params
                    .get("_techs")
                    .and_then(Json::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Json::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
                    .iter(),
            )
            .filter(|tech| !ctx.tech().researched(tech))
            .cloned()
            .collect();
        let waiting = if step.kind == "research" {
            let want: Vec<_> = step.params.get("techs").and_then(Json::as_array).into_iter()
                .flatten().filter_map(Json::as_str).map(str::to_owned).collect();
            attempted_research.extend(want.iter().cloned());
            let pending = research(ctx, &want, instant_research)?;
            let tech_state = ctx.tech();
            let frontier: Vec<_> = pending
                .iter()
                .filter(|t| {
                    tech_state.techs.get(*t).is_none_or(|td| {
                        td.prereqs.iter().all(|p| tech_state.researched(p))
                    })
                })
                .cloned()
                .collect();
            if frontier.is_empty() { pending } else { frontier }
        } else if instant_research {
            research(ctx, &need, true)?;
            Vec::new()
        } else {
            let untried: Vec<_> = need.iter().filter(|tech| attempted_research.insert((*tech).clone()))
                .cloned().collect();
            research(ctx, &untried, false)?;
            // Surface only frontier technologies whose prerequisites are already satisfied so
            // external waiters never stall on a child tech (e.g. `nuclear-power`) before its
            // trigger prerequisite (e.g. `uranium-processing`) has unlocked and allowed queueing.
            let tech_state = ctx.tech();
            let frontier: Vec<_> = need
                .iter()
                .filter(|t| {
                    tech_state.techs.get(*t).is_none_or(|td| {
                        td.prereqs.iter().all(|p| tech_state.researched(p))
                    })
                })
                .cloned()
                .collect();
            if frontier.is_empty() { need } else { frontier }
        };
        if !waiting.is_empty() {
            if plan.steps[i].status != "waiting_research" {
                plan.steps[i].status = "waiting_research".into();
                commit(
                    store,
                    &mut current,
                    &plan,
                    &surf,
                    WorldTransaction::new("waiting_research"),
                )?;
            }
            results.push(json!({"step":plan.steps[i].id,"status":"waiting_research","techs":waiting}));
            continue;
        }
        let step = plan.steps[i].clone();
        let label = format!("{}:{}", plan.id, step.id);
        let outstanding = journal.pending()?;
        let mut delta = WorldTransaction::new(&label);
        let reply = if let Some(intent) = outstanding {
            if let Some(proposal) = intent.payload {
                let proposal: placement::Proposal = serde_json::from_value(proposal)?;
                let job = known_job(ctx, &label)?;
                plan.steps[i] = proposal.step;
                delta = proposal.delta;
                job
            } else if step.kind == "chemical_raw" && mode == "instant"
                && intent.plan == plan.id && intent.step == step.id && intent.surface == surf && intent.mode == mode
            {
                // External raw ports commit their own supply records. Resume
                // through those records after reconciling individual jobs.
                super::fluid_step::run_external_raw(ctx, &mut plan, i, mode, true)?
            } else {
                return Ok(output(
                    &plan,
                    results,
                    Some(json!({"step":step.id,"state":"needs_reconciliation"})),
                ));
            }
        } else if step.kind == "research" {
            json!({"ok":true})
        } else if step.kind == "terrain" {
            let mut terrain = super::terrain::advance(ctx, &plan.id, &step, mode)?;
            terrain["step"] = json!(step.id);
            if terrain["state"] != "done" {
                return Ok(output(&plan, results, Some(terrain)));
            }
            terrain["ok"] = json!(true);
            terrain
        } else if step.kind == "head_feed" {
            let route = super::lane_link::head(ctx,&plan,&step,mode)?;
            if route["in_progress"].is_object() {
                return Ok(output(&plan,results,Some(route["in_progress"].clone())));
            }
            json!({"ok":route["connected"]==true,"reason":route["reason"],"head_feed":route})
        } else if matches!(step.kind.as_str(), "mining" | "fluid" | "rail_direct") {
            let intent = Intent {
                plan: plan.id.clone(),
                step: step.id.clone(),
                surface: surf.clone(),
                mode: mode.into(),
                payload: None,
            };
            journal.begin(&intent)?;
            let result = match step.kind.as_str() {
                "fluid" => super::fluid_step::run(ctx, &mut plan, i, mode),
                "rail_direct" => super::rail_supply::submit(ctx, &mut plan, i, mode),
                _ => mining_exec::execute_locked(ctx, &mut plan, &step.id, mode),
            };
            match result {
                Ok(value) => value,
                Err(err) if err.is_rcon() => return Err(err),
                Err(err) => {
                    journal.clear_after_reconciliation()?;
                    return Err(err);
                }
            }
        } else {
            let needs_bus = if super::power::is_generator_step(&step.kind) || step.kind == "steam_source" {
                super::planning::uses_factory_bus(&plan)
            } else {
                !matches!(step.kind.as_str(), "defense" | "standalone" | "detached_factory" | "upgrade" | "modules" | "robonet" | "retrofit_meter" | "steam_source")
            };
            if needs_bus && ctx.bus_state(None).is_none() {
                district::init(ctx, None, &[], &Default::default(), None)?;
            }
            if needs_bus && !super::power::is_generator_step(&step.kind) {
                super::power::shield_bus_lightning(ctx, mode)?;
            }
            match placement::propose(ctx, &plan, &step, &label, mode) {
                Ok(proposal) => {
                    journal.begin(&Intent {
                        plan: plan.id.clone(), step: step.id.clone(), surface: surf.clone(),
                        mode: mode.into(), payload: Some(serde_json::to_value(&proposal)?),
                    })?;
                    let mut answer = if proposal.request["entities"].as_array().is_some_and(Vec::is_empty)
                        && proposal.request["remove_ai"].as_array().is_some_and(Vec::is_empty)
                    {
                        json!({"accepted":true})
                    } else {
                        ctx.bridge().call("build", proposal.request)?
                    };
                    answer["ok"] = json!(answer["accepted"] == true);
                    plan.steps[i] = proposal.step;
                    delta = proposal.delta;
                    answer
                }
                Err(error) if step.kind == "chemical_raw" && crate::logistics::mining::is_supply_err(&error) => {
                    journal.begin(&Intent {
                        plan: plan.id.clone(), step: step.id.clone(), surface: surf.clone(),
                        mode: mode.into(), payload: None,
                    })?;
                    let mut result = super::fluid_step::run_external_raw(ctx, &mut plan, i, mode, false)?;
                    result["local_source"] = json!(error.to_string());
                    result
                }
                Err(Error::Named(kind, reason)) if kind == "PlacementError" => {
                    json!({"ok":false,"reason":reason})
                }
                Err(error) => return Err(error),
            }
        };
        dispatched += 1;
        let mut row = reply.clone();
        row["step"] = json!(step.id);
        results.push(row);
        if reply["ok"] != true {
            if reply["external_raw"] == true {
                return Ok(output(&plan, results, Some(json!({
                    "step":step.id,"state":"needs_reconciliation","reason":reply["reason"]
                }))));
            }
            plan.steps[i].status = "failed".into();
            plan.steps[i].note = reply["reason"]
                .as_str()
                .unwrap_or("游戏拒绝施工")
                .chars()
                .take(200)
                .collect();
            commit(
                store,
                &mut current,
                &plan,
                &surf,
                WorldTransaction::new(&label),
            )?;
            clear(&journal)?;
            return Ok(output(&plan, results, None));
        }
        let external_raw = step.kind == "chemical_raw" && plan.steps[i].params.get("_external_raw_feed") == Some(&json!(true));
        if !external_raw && !matches!(step.kind.as_str(), "mining" | "fluid" | "rail_direct") {
            plan.steps[i].jobs = reply["job"].as_i64().into_iter().collect();
            plan.steps[i].job = reply["job"].as_i64();
        }
        if plan.steps[i].job.is_none() && plan.steps[i].jobs.is_empty() {
            if external_raw || matches!(step.kind.as_str(), "chemical_cell" | "chemical_manifold" | "chemical_raw")
                || plan.steps[i].params.contains_key("_quota_updates")
            {
                return Ok(output(&plan, results, Some(json!({
                    "step":step.id,"state":"needs_reconciliation","reason":"missing_build_job"
                }))));
            }
            plan.steps[i].status = "done".into();
            plan.steps[i]
                .params
                .insert("_completion_mode".into(), json!(mode));
            commit(store, &mut current, &plan, &surf, delta)?;
            clear(&journal)?;
        } else {
            plan.steps[i].status = "submitted".into();
            if !delta.district_data_updates.is_empty() || matches!(step.kind.as_str(), "chemical_manifold" | "chemical_raw") {
                plan.steps[i]
                    .params
                    .insert("_pending_layout".into(), json!(true));
            }
            commit(
                store,
                &mut current,
                &plan,
                &surf,
                WorldTransaction::new("submitted"),
            )?;
            let progress = settle(
                ctx,
                store,
                &mut current,
                &mut plan,
                i,
                &journal,
                options,
                &mut results,
            )?;
            if let Some(pending) = progress {
                return Ok(output(&plan, results, Some(pending)));
            }
        }
        if matches!(step.kind.as_str(), "mining" | "fluid") {
            super::power::shield_fulgora_logistics(ctx, mode, true)?;
        }
    }
    let mut result = output(&plan, results, None);
    if mode != "ghost" && plan.steps.iter().any(|step| step.status == "waiting_research") {
        if plan.steps.iter().any(|step| step.status == "done" && super::power::is_generator_step(&step.kind)) {
            result["power_link"] = super::power::link(ctx, mode, 400.0, false, true)?;
            super::power::shield_fulgora_logistics(ctx, mode, true)?;
        } else {
            let mut anchors: Vec<crate::core::Tile> = Vec::new();
            for step in plan
                .steps
                .iter()
                .filter(|step| step.status == "done" && step.params.get("_power_for_research") == Some(&json!(true)))
            {
                if let Some(raw) = step.params.get("_anchors") {
                    anchors.extend(serde_json::from_value::<Vec<crate::core::Tile>>(raw.clone())?);
                }
                if let Some(parent) = step.params.get("for").and_then(Json::as_str).and_then(|id| plan.step(id)) {
                    if let Some(raw) = parent.params.get("_anchors") {
                        anchors.extend(serde_json::from_value::<Vec<crate::core::Tile>>(raw.clone())?);
                    }
                }
            }
            if plan.steps.iter().any(|step| step.status == "done" && step.module_id.is_some()) {
                anchors.extend(super::power::district_pole_anchors(ctx));
            }
            anchors.sort_unstable();
            anchors.dedup();
            if !anchors.is_empty() {
                result["power_link"] = super::power::link_anchors(ctx, mode, 400.0, &anchors)?;
            }
            super::power::shield_fulgora_logistics(ctx, mode, true)?;
        }
    }
    if result["left"].as_array().is_some_and(Vec::is_empty) {
        if let Some(site) = plan.steps.iter().find(|step| step.kind == "detached_factory") {
            if mode != "ghost" {
                let anchors = serde_json::from_value::<Vec<crate::core::Tile>>(
                    site.params.get("_anchors").cloned().unwrap_or_else(|| json!([]))
                )?;
                result["power_link"] = super::power::link_anchors(ctx, mode, 120.0, &anchors)?;
            }
            return Ok(result);
        }
        if replay_existing && mode == "instant" && plan.steps.iter().any(|step| step.module_id.is_some()) {
            if let Some(bus) = ctx.bus_state(None) {
                let mut manager = crate::geometry::bus_layout::BusManager::new(bus, ctx.data());
                let layout = manager.full_layout()?;
                let recorded = super::repair::RecordedLayout::new(ctx, mode)?;
                let crossings = recorded.restore_factory_crossings(&plan.district_id, &layout.entities, Some(&plan.id))?;
                if !crossings.is_empty() {
                    result["restored_wall_crossings"] = json!(crossings);
                }
                let producers = recorded.restore_producers(&plan.district_id, &mut manager, Some(&plan.id))?;
                if !producers.is_empty() {
                    let deferred = producers.iter().find(|row| matches!(
                        row["state"].as_str(), Some("queued" | "running" | "blocked" | "needs_reconciliation")
                    )).cloned();
                    result["restored_producers"] = json!(producers);
                    if let Some(progress) = deferred {
                        if progress["state"] == "blocked" || progress["state"] == "needs_reconciliation" {
                            result["ok"] = json!(false);
                        }
                        result["in_progress"] = progress;
                        return Ok(result);
                    }
                }
                let missing = recorded.missing_plan_machines(&manager.state, &plan)?;
                if !missing.is_empty() {
                    result["ok"] = json!(false);
                    result["district"] = json!(plan.district_id);
                    result["missing_machines"] = json!(missing);
                    result["repair_hint"] = json!("计划已施工，原产线机器缺失。检查现场冲突；原位受阻时在同一工业区为该产物规划替代模块。");
                }
            }
        }
        if mode != "ghost" {
            let is_gleba = crate::rules::surface_ctx::canonical_planet(&surf) == "gleba";
            let max_gap = if is_gleba { 512.0 } else { 400.0 };
            if plan.product == "mall:bus" {
                let anchors = ctx.bus_state(None).map(|bus| {
                    bus.poles.iter().map(crate::geometry::templates::base::Entity::tile).collect::<Vec<_>>()
                }).unwrap_or_default();
                result["power_link"] = super::power::link_anchors(ctx, mode, max_gap, &anchors)?;
            } else if plan.steps.iter().any(|step| super::power::is_generator_step(&step.kind)) {
                let first = super::power::link(ctx, mode, max_gap, false, true)?;
                if is_gleba && !first.list_of("links").is_empty() {
                    // After bus joins solar on pass 1, run pass 2 so distant field farms can link directly to the newly powered bus.
                    let second = super::power::link(ctx, mode, max_gap, false, true)?;
                    result["power_link"] = if second.list_of("links").is_empty() { first } else { second };
                } else {
                    result["power_link"] = first;
                }
                let gen_anchors: Vec<crate::core::Tile> = plan
                    .steps
                    .iter()
                    .filter(|s| super::power::is_generator_step(&s.kind) && s.status == "done")
                    .filter_map(|s| s.params.get("_anchors"))
                    .filter_map(|raw| serde_json::from_value::<Vec<crate::core::Tile>>(raw.clone()).ok())
                    .flatten()
                    .collect();
                if !gen_anchors.is_empty() {
                    match super::power::merge_generator_grids(ctx, mode, max_gap.max(512.0), &gen_anchors) {
                        Ok(merged) => {
                            if !merged.list_of("links").is_empty() || merged["ok"] == false {
                                result["power_merge"] = merged;
                            }
                        }
                        Err(err) => {
                            result["power_merge"] = json!({
                                "ok": false,
                                "error": err.to_string(),
                                "links": [],
                                "power_state": "merge_error",
                            });
                        }
                    }
                }
                super::power::shield_fulgora_logistics(ctx, mode, false)?;
                if crate::rules::surface_ctx::canonical_planet(&surf) == "aquilo" {
                    if let Some(ht) = plan.steps.iter().find(|s| s.kind == "heating_tower_power" && s.status == "done") {
                        result["aquilo_kickstart"] = super::power::kickstart(ctx, ht, mode)?;
                    }
                }
            } else {
                // A finished production plan whose poles form an island would otherwise sit
                // unpowered, and the next request tends to build a whole new power plant.
                // Run a pole line to the nearest powered network first; only networks that
                // contain an AI bus pole and have starved consumers are touched.
                let mut anchors = super::power::district_pole_anchors(ctx);
                for step in plan.steps.iter().filter(|s| s.params.get("_field_outpost") == Some(&json!(true))) {
                    if let Some(raw) = step.params.get("_anchors") {
                        if let Ok(extra) = serde_json::from_value::<Vec<crate::core::Tile>>(raw.clone()) {
                            anchors.extend(extra);
                        }
                    }
                }
                if !anchors.is_empty() {
                    let first = super::power::link_anchors(ctx, mode, max_gap, &anchors)?;
                    if is_gleba && !first.list_of("links").is_empty() {
                        let second = super::power::link_anchors(ctx, mode, max_gap, &anchors)?;
                        result["power_link"] = if second.list_of("links").is_empty() { first } else { second };
                    } else {
                        result["power_link"] = first;
                    }
                }
            }
            if crate::rules::surface_ctx::canonical_planet(&surf) == "aquilo"
                && plan.product == "cryogenic-science-pack"
            {
                result["aquilo_lithium"] = super::power::deliver_aquilo_starter_lithium(ctx, &plan)?;
            }
            if is_gleba && plan.steps.iter().any(|step| step.kind == "sa_biochamber") {
                match gleba_kickstart(ctx, &plan) {
                    Ok(info) => result["gleba_kickstart"] = info,
                    Err(err) => result["gleba_kickstart"] = json!({"ok": false, "reason": err.to_string()}),
                }
            }
        }
        if plan.steps.iter().all(|step| matches!(step.kind.as_str(), "robonet" | "retrofit_meter" | "landing_export" | "export_depot"))
            && !plan.steps.is_empty()
        {
            return Ok(result);
        }
        let links = super::repair::lane_follow_up("feed_lanes", lane_feed::feed_locked(ctx, mode, 4, None))?;
        if !links.is_empty() {
            if let Some(link) = links.iter().find(|link| link["in_progress"].is_object()) {
                result["in_progress"] = link["in_progress"].clone();
            }
            result["lane_links"] = json!(links);
        }
    }
    Ok(result)
}

fn clear(journal: &StepJournal) -> Result<()> {
    if journal.pending()?.is_some() {
        journal.clear_after_reconciliation()?;
    }
    Ok(())
}

fn known_job(ctx: &LogisticsContext, label: &str) -> Result<Json> {
    let all = ctx.bridge().call("job_status", json!({}))?;
    let matches: Vec<_> = crate::core::utils::lua_list(&all)
        .iter()
        .filter(|job| job["label"] == label)
        .collect();
    let [job] = matches.as_slice() else {
        return Err(Error::Command(format!("施工 {label} 的游戏任务尚待核对")));
    };
    Ok(json!({"ok":true,"job":job["id"]}))
}

fn settle(
    ctx: &LogisticsContext,
    store: &WorldStore,
    current: &mut PlanRecord,
    plan: &mut Plan,
    i: usize,
    journal: &StepJournal,
    options: Options,
    results: &mut Vec<Json>,
) -> Result<Option<Json>> {
    let step = &plan.steps[i];
    let jobs = if step.jobs.is_empty() {
        step.job.into_iter().collect::<Vec<_>>()
    } else {
        step.jobs.clone()
    };
    let intent = journal.pending()?;
    let proposal = intent
        .as_ref()
        .and_then(|intent| intent.payload.clone())
        .map(serde_json::from_value::<placement::Proposal>)
        .transpose()?;

    let external_raw = step.kind == "chemical_raw" && step.params.get("_external_raw_feed") == Some(&json!(true));
    if !jobs.is_empty() && !external_raw && !matches!(step.kind.as_str(), "mining" | "fluid" | "rail_direct") && proposal.is_none() {
        // A completed game job alone cannot restore the placement's bus/asset
        // transaction. Keep the submission for reconciliation, never reissue it.
        return Ok(Some(json!({
            "step":step.id,"job":step.job,"jobs":jobs,"state":"needs_reconciliation",
            "reason":"missing_placement_intent"
        })));
    }
    let mut full_fluid_verification = false;
    for &id in &jobs {
        let mut job = if options.wait {
            ctx.wait_job(id, options.timeout)?
        } else {
            ctx.job_status(id)?
        };
        let mut state = job["state"].as_str().unwrap_or("unknown");
        if let Some(proposal) = &proposal {
            if state != "gone" && job["label"] != proposal.request["label"] {
                state = "needs_reconciliation";
            }
        }
        if state == "blocked" && job["mode"] == "character" {
            job = super::character::resume(ctx, job, options.timeout, options.wait)?;
            state = job["state"].as_str().unwrap_or("unknown");
        }
        // A player can add a matching entity between preflight and construction.
        // Do not acquire its ownership through a depot link's staged bus delta.
        if state == "done" && matches!(step.kind.as_str(), "robonet" | "detached_factory" | "retrofit_additive")
            && job["counts"]["exists"].as_u64().unwrap_or(0) != 0
        {
            state = "needs_reconciliation";
        }
        if state == "done"
            && matches!(step.kind.as_str(), "retrofit_additive" | "chemical_cell")
            && !job.list_of("gate_failed").is_empty()
        {
            state = "needs_reconciliation";
        }
        if state == "done" && step.kind == "retrofit_meter"
            && (job["counts"]["exists"].as_u64().unwrap_or(0) != 0
                || job["meter_failed"].as_array().is_some_and(|failed| !failed.is_empty()))
        {
            state = "needs_reconciliation";
        }
        if state == "done" {
            continue;
        }
        if state == "gone" && !external_raw && matches!(step.kind.as_str(), "chemical_cell" | "chemical_manifold" | "chemical_raw")
            && jobs.len() == 1
            && proposal.as_ref().is_some_and(|p| p.request["mode"] == "instant"
                && p.step.id == step.id && p.request["label"] == format!("{}:{}", plan.id, step.id))
        {
            full_fluid_verification = true;
            continue;
        }
        if state == "gone" && external_raw && intent.as_ref().is_some_and(|intent| intent.mode == "instant") {
            match super::fluid_step::confirm_expired_raw_job(ctx, plan, step, id) {
                Ok(()) => continue,
                Err(error) if error.is_rcon() => return Err(error),
                Err(error) => return Ok(Some(json!({
                    "step":step.id,"job":id,"jobs":jobs,"state":"needs_reconciliation","reason":error.to_string()
                }))),
            }
        }
        let mut result = json!({"step":step.id,"job":id,"jobs":jobs,"state":state,"counts":job["counts"],"missing":job["missing"]});
        if let Some(failures) = job.get("gate_failed") {
            result["gate_failed"] = failures.clone();
        }
        if let Some(error) = job.get("replenishment_error") {
            result["replenishment_error"] = error.clone();
        }
        if matches!(
            state,
            "failed" | "cancelled" | "gone" | "done_with_conflicts" | "needs_reconciliation"
        ) {
            let step = &mut plan.steps[i];
            step.status = "failed".into();
            step.params.remove("_pending_layout");
            step.note = format!("施工任务 {id}: {state}");
            commit(
                store,
                current,
                plan,
                &ctx.surface(),
                WorldTransaction::new("construction_failed"),
            )?;
            if state != "needs_reconciliation" {
                clear(journal)?;
            }
        }
        return Ok(Some(result));
    }
    let chemical_units = if !external_raw && matches!(step.kind.as_str(), "chemical_cell" | "chemical_manifold" | "chemical_raw") {
        let verified = match (jobs.as_slice(), &proposal) {
            ([job], Some(staged)) if step.kind == "chemical_cell" =>
                super::chemical_network::confirm_stubs(ctx, staged, *job, full_fluid_verification),
            ([job], Some(staged)) => super::chemical_manifold::confirm(ctx, plan, staged, *job, full_fluid_verification),
            _ => Err(Error::Command("缺少流体口施工记录".into())),
        };
        match verified {
            Ok(units) => Some(units),
            Err(error) => {
                // Keep the pending journal and do not dispatch the layout again.
                return Ok(Some(json!({"step":step.id,"jobs":jobs,"state":"needs_reconciliation",
                                      "reason":error.to_string()})));
            }
        }
    } else {
        None
    };
    if let Some(grants) = proposal.as_ref().and_then(|stage| stage.step.params.get("_quota_updates")) {
        for grant in grants.as_array().into_iter().flatten() {
            let mut args = grant.clone();
            args["surface"] = json!(ctx.surface());
            let result = ctx.bridge().call("quota_cas", args)?;
            if result["ok"] != true || result["g"] != grant["target"] {
                return Ok(Some(json!({"step":step.id,"jobs":jobs,"state":"needs_reconciliation",
                    "reason":"补给站的旧车道定额已变动","quota":result})));
            }
        }
    }
    let mut delta =
        proposal.map_or_else(|| WorldTransaction::new("construction_done"), |p| p.delta);
    let kick = intent.as_ref().and_then(|intent| {
        if step.kind != "mining" {
            return None;
        }
        let parent = plan.step(step.params.get("for")?.as_str()?)?;
        (parent.kind == "power").then(|| super::power::kickstart(ctx, parent, &intent.mode))
    });
    let step = &mut plan.steps[i];
    step.status = "done".into();
    step.params.remove("_pending_layout");
    if let Some(units) = chemical_units {
        let key = if step.kind == "chemical_cell" { "_chemical_stub_units" } else { "_chemical_manifold_units" };
        step.params.insert(key.into(), json!(units));
    }
    if let Some(mode) = intent.as_ref().map(|intent| &intent.mode) {
        step.params.insert("_completion_mode".into(), json!(mode));
    }
    if !delta.upsert_generators_mw.is_empty() {
        delta.allow_cold_start = true;
    }
    let mut done = json!({"step":step.id,"status":"done","job":step.job,"completion_mode":step.params.get("_completion_mode")});
    if let Some(kick) = kick {
        done["kick"] = kick.unwrap_or_else(|err| json!({"ok":false,"reason":err.to_string()}));
    }
    results.push(done);
    commit(store, current, plan, &ctx.surface(), delta)?;
    clear(journal)?;
    Ok(None)
}

fn commit(
    store: &WorldStore,
    current: &mut PlanRecord,
    plan: &Plan,
    surface: &str,
    mut delta: WorldTransaction,
) -> Result<()> {
    WorldStore::stage_plan_update(&mut delta, current, plan);
    *current = store.commit(&delta, Some(surface))?.plans[&plan.id].clone();
    Ok(())
}

fn output(plan: &Plan, results: Vec<Json>, progress: Option<Json>) -> Json {
    let left: Vec<_> = plan
        .steps
        .iter()
        .filter(|step| !matches!(step.status.as_str(), "done" | "skipped"))
        .map(|s| s.id.as_str())
        .collect();
    let failed = plan.steps.iter().any(|s| s.status == "failed")
        || progress.as_ref().is_some_and(|v| {
            matches!(
                v["state"].as_str(),
                Some("blocked" | "needs_reconciliation" | "unknown")
            )
        });
    let mut response = json!({"plan":plan.id,"results":results,"left":left});
    if failed {
        response["ok"] = json!(false);
    }
    if let Some(progress) = progress {
        response["in_progress"] = progress;
    }
    response
}

pub(crate) fn research_queued(state: &Json, name: &str) -> bool {
    state["current"] == name || state.list_of("queue").iter().any(|queued| queued == name)
}

/// The bridge answers set_research on a finished tech with the current
/// research state plus `already_researched`, instead of an error.
pub(crate) fn already_researched(state: &Json, name: &str) -> bool {
    state["already_researched"] == name
}

fn research(ctx: &LogisticsContext, techs: &[String], instant: bool) -> Result<Vec<String>> {
    let tech = ctx.tech();
    let names = tech.closure(techs);
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let bridge = ctx.bridge();
    if instant {
        bridge.call("research_now", json!({"techs":names,"mode":"instant"}))?;
        ctx.perception.refresh_game_data()?;
        return Ok(Vec::new());
    }
    let mut state = bridge.call("research_status", json!({}))?;
    let mut waiting = Vec::new();
    for name in names {
        if !research_queued(&state, &name) && tech.techs[&name].trigger.is_none() {
            state = bridge.call("set_research", json!({"tech":name,"mode":"append"}))?;
        }
        if !research_queued(&state, &name) && !already_researched(&state, &name) {
            waiting.push(name);
        }
    }
    Ok(waiting)
}

pub(crate) fn activate(ctx: &LogisticsContext, mode: Option<&str>) -> Result<Json> {
    let _lock = district::store(ctx)?.lock_game_mutation(Some(&ctx.surface()))?;
    let a = RailSupplier::new(ctx.clone(), None)?.activate_pending_trains(mode)?;
    let b = RailNetworkManager::new(ctx.clone()).activate_pending_trains(mode)?;
    Ok(json!({"direct":a,"network":b}))
}

fn gleba_kickstart(ctx: &LogisticsContext, plan: &Plan) -> Result<Json> {
    use super::character::{point, Character};

    let surf = ctx.surface();
    let Some(bus) = ctx.bus_state(None) else {
        return Ok(json!({"ok": true, "skipped": "no_bus"}));
    };
    let center = ((bus.x0 + 24) as f64, (bus.b + 12) as f64);
    let agent_id = format!("{}-gleba", ctx.settings().agent_id);
    let worker = Character::new(ctx, agent_id.clone(), 420.0);
    worker.command("spawn", json!({
        "surface": surf,
        "position": point(center),
        "name": "Gleba Kickstart Engineer",
        "no_starter_kit": true,
    }))?;
    worker.idle()?;

    let needs_egg = plan.steps.iter().any(|step| {
        step.kind == "sa_biochamber" && step.params.get("recipe") == Some(&json!("pentapod-egg"))
    });
    let mut egg_seeded = false;
    let mut egg_note: Option<String> = None;

    // 1) Harvest pentapod-egg seed FIRST while powered agricultural towers already fill harvest belts.
    if needs_egg {
        ctx.ensure_chunks(bus.x0 - 448, bus.b - 448, bus.x0 + 448, bus.b + 448);
        match worker.act("harvest_egg_raft", json!({
            "position": point(center),
            "radius": 512,
            "until_count": 3,
        })) {
            Ok(()) => {}
            Err(err) => egg_note = Some(err.to_string()),
        }
    }

    // 2) Walk back near bus, mine Gleba spoilage trees, hand-craft nutrients-from-spoilage, and refuel all biochambers.
    let _ = worker.act("goto", json!({"position": point(center), "radius": 8}));
    let bio_count = bus.modules.iter()
        .flat_map(|m| m.entities.iter())
        .filter(|e| e.name == "biochamber")
        .count()
        .max(1) as i64;
    let target_nutrients = (bio_count * 8 + 6).min(56);
    let target_spoilage = target_nutrients * 10;
    let inv = worker.inventory()?;
    let have_nut = inv.get("nutrients").copied().unwrap_or_default();
    if have_nut < target_nutrients {
        let need_spoilage = ((target_nutrients - have_nut) * 10).max(60);
        let _ = worker.act("mine", json!({
            "entity_type": "tree",
            "position": point(center),
            "radius": 256,
            "until_item": "spoilage",
            "until_count": need_spoilage.min(target_spoilage),
            "count": 120,
            "exclude_areas": ctx.zones()?.1,
        }));
        let _ = worker.act("craft", json!({
            "recipe": "nutrients-from-spoilage",
            "count": target_nutrients - have_nut,
            "allow_partial": true,
        }));
    }
    let _ = worker.act("refuel", json!({
        "position": point(center),
        "radius": 160,
        "entity_names": ["biochamber"],
        "fuel": "nutrients",
        "min": 5,
        "amount": 8,
        "ai_only": true,
    }));

    // 3) Put harvested pentapod-eggs directly into the pentapod-egg biochamber input slot.
    if needs_egg {
        let inv_after = worker.inventory()?;
        let have_eggs = inv_after.get("pentapod-egg").copied().unwrap_or_default();
        if have_eggs > 0 {
            if let Some(egg_ent) = bus.modules.iter()
                .flat_map(|m| m.entities.iter())
                .find(|e| e.name == "biochamber" && e.recipe.as_deref() == Some("pentapod-egg"))
            {
                let pos = egg_ent.center();
                worker.act("put", json!({
                    "position": point(pos),
                    "entity_name": "biochamber",
                    "slot": "input",
                    "items": {"pentapod-egg": have_eggs.min(3)},
                }))?;
                egg_seeded = true;
            }
        }
    }

    Ok(json!({
        "ok": true,
        "agent": agent_id,
        "biochambers": bio_count,
        "egg_seeded": egg_seeded,
        "egg_note": egg_note,
    }))
}

pub(crate) fn resume(ctx: &LogisticsContext, max_jobs: usize, timeout: f64) -> Result<Json> {
    let _lock = district::store(ctx)?.lock_game_mutation(Some(&ctx.surface()))?;
    let jobs = ctx.bridge().call("job_status", json!({}))?;
    let mut out = Vec::new();
    for job in crate::core::utils::lua_list(&jobs)
        .iter()
        .filter(|job| job["state"] == "blocked" && job["mode"] == "character")
        .take(max_jobs)
    {
        out.push(super::character::resume(ctx, job.clone(), timeout, true)?);
    }
    let ok = out.iter().all(|job| job["state"] == "done");
    Ok(json!({"jobs":out,"ok":ok}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Bridge, Settings};
    use crate::execution::chemical_network::{stage_stubs, PlacedStub};
    use crate::geometry::templates::chemical::{
        self, ChemicalCell, FluidGate, DEFAULT_CRACK_GATE_THRESHOLD,
    };
    use crate::geometry::templates::fluids::TANK;
    use crate::perception::PerceptionEngine;
    use crate::rules::TechState;
    use crate::world::PlanStep;
    use indexmap::IndexMap;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, RwLock,
    };

    struct SettleMockBridge {
        job_reply: Json,
        fluid_reply: Json,
        preflight_exists: usize,
        build_calls: AtomicUsize,
    }

    impl Bridge for SettleMockBridge {
        fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
            match cmd {
                "job_status" => Ok(self.job_reply.clone()),
                "fluid_segments" => Ok(self.fluid_reply.clone()),
                "check_placement" => Ok(json!({"preflight": {"exists": self.preflight_exists}})),
                "build" => {
                    self.build_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"accepted": false}))
                }
                other => Err(Error::Command(format!("unexpected settle mock call: {other}"))),
            }
        }
    }

    fn test_ctx(
        bridge: Arc<SettleMockBridge>,
    ) -> (LogisticsContext, Arc<WorldStore>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "fai-plan-run-gate-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            state_file: dir.join("world_state.json"),
            ..Default::default()
        }));
        let bridge_dyn: Arc<dyn Bridge> = bridge;
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge_dyn,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store.clone()), None, None);
        (ctx, store, dir)
    }

    fn staged_chemical_fixture(
        gated: bool,
        job_id: i64,
    ) -> (Plan, placement::Proposal, Json, usize) {
        let data = crate::rules::gamedata::bundled_space_age();
        let (recipe_name, machine_name, step_id) = if gated {
            ("heavy-oil-cracking", "chemical-plant", "hcrack")
        } else {
            ("basic-oil-processing", "oil-refinery", "refinery")
        };
        let rec = &data.recipes[recipe_name];
        let spec = ChemicalCell {
            recipe: recipe_name.into(),
            machine: machine_name.into(),
            inputs: rec.ingredients.iter().map(|a| (a.name.clone(), a.amount)).collect::<IndexMap<_, _>>(),
            outputs: rec.products.iter().map(|a| (a.name.clone(), a.amount)).collect::<IndexMap<_, _>>(),
            belt: "fast-transport-belt".into(),
            inserter: "fast-inserter".into(),
            pole: "small-electric-pole".into(),
            modules: vec![],
        };
        let gate = gated.then(|| FluidGate {
            fluid: "heavy-oil".into(),
            threshold: DEFAULT_CRACK_GATE_THRESHOLD,
        });
        let layout = if let Some(g) = &gate {
            chemical::build_gated(&spec, &data, g, false).unwrap().moved(40, -12)
        } else {
            chemical::build(&spec, &data).unwrap().moved(35, -14)
        };
        let mut step = PlanStep::new(step_id, "chemical_cell", step_id);
        if let Some(g) = &gate {
            step.params.insert("fluid_gate".into(), json!(g));
        }
        stage_stubs(&mut step, &layout.ports, &layout.entities, &data).unwrap();
        let stubs: Vec<PlacedStub> = serde_json::from_value(step.params["_chemical_stubs"].clone()).unwrap();
        let entity_specs: Vec<Json> = layout.entities.iter().map(crate::geometry::templates::base::Entity::to_spec).collect();
        let n_entities = entity_specs.len();

        let rows: Vec<Json> = stubs.iter().enumerate().map(|(i, s)| {
            let mut conn = json!({
                "unit": if s.machine == TANK { 50 } else { 40 },
                "name": s.machine,
                "build_job": job_id,
                "x": s.machine_center.0,
                "y": s.machine_center.1,
            });
            if !s.recipe.is_empty() {
                conn["recipe"] = json!(s.recipe);
            }
            json!({
                "x": s.pipe.0,
                "y": s.pipe.1,
                "status": "ok",
                "name": "pipe",
                "segment": 60 + i,
                "unit": 70 + i,
                "build_job": job_id,
                "connections": [conn],
            })
        }).collect();
        let fluid_reply = json!({
            "surface": "nauvis",
            "tick": 200,
            "rows": rows,
            "owned_job_restore": true,
        });

        let mut delta = WorldTransaction::new("sentinel_chemical_commit");
        delta.upsert_generators_mw.insert("chemical-sentinel".into(), 1.0);
        let label = format!("p1:{step_id}");
        let proposal = placement::Proposal {
            step: step.clone(),
            delta,
            request: json!({
                "surface": "nauvis",
                "mode": "instant",
                "label": label,
                "entities": entity_specs,
            }),
        };

        let mut submitted = step;
        submitted.status = "submitted".into();
        submitted.job = Some(job_id);
        submitted.jobs = vec![job_id];
        let mut plan = Plan::new("p1", "light-oil", 1.0);
        plan.steps.push(submitted);
        (plan, proposal, fluid_reply, n_entities)
    }

    #[test]
    fn gated_chemical_cell_with_gate_failed_never_commits_completion() {
        let (mut plan, proposal, fluid_reply, n_entities) = staged_chemical_fixture(true, 25);
        let bridge = Arc::new(SettleMockBridge {
            job_reply: json!({
                "id": 25,
                "label": "p1:hcrack",
                "mode": "instant",
                "state": "done",
                "counts": {"done": n_entities, "exists": 0},
                "gate_failed": [{"name": "pump", "x": 49.0, "y": -7.5, "src": [51.5, -6.5]}],
            }),
            fluid_reply: fluid_reply.clone(),
            preflight_exists: n_entities,
            build_calls: AtomicUsize::new(0),
        });
        let (ctx, store, dir) = test_ctx(bridge);
        let snap = store.save_plan(&plan, Some("nauvis"), "running").unwrap();
        let mut current = snap.plans["p1"].clone();
        let journal = StepJournal::new(&store.path_for(Some("nauvis")), "p1", "hcrack");
        journal.begin(&Intent {
            plan: "p1".into(),
            step: "hcrack".into(),
            surface: "nauvis".into(),
            mode: "instant".into(),
            payload: Some(serde_json::to_value(&proposal).unwrap()),
        }).unwrap();

        let mut results = Vec::new();
        let progress = settle(
            &ctx,
            &store,
            &mut current,
            &mut plan,
            0,
            &journal,
            Options { mode: Some(BuildMode::Instant), max_steps: 1, wait: false, timeout: 10.0 },
            &mut results,
        ).unwrap();

        let pending = progress.expect("gate_failed must halt settlement for reconciliation");
        assert_eq!(pending["state"], "needs_reconciliation");
        assert_eq!(pending.list_of("gate_failed").len(), 1);
        assert!(results.is_empty(), "must never emit done result on gate_failed");
        assert_eq!(plan.steps[0].status, "failed");
        assert!(journal.pending().unwrap().is_some(), "journal must stay pending for reconciliation");
        let persisted_sentinel = store
            .with_snapshot(Some("nauvis"), |s| {
                s.power.networks.get("main").is_some_and(|n| n.generators.contains_key("chemical-sentinel"))
            })
            .unwrap();
        assert!(!persisted_sentinel, "placement delta must never commit when gate_failed is non-empty");
        let _ = std::fs::remove_dir_all(&dir);

        // Positive control: identical gated chemical_cell with clean gate wiring commits cleanly.
        let (mut ok_plan, ok_proposal, ok_fluid, ok_n) = staged_chemical_fixture(true, 25);
        let ok_bridge = Arc::new(SettleMockBridge {
            job_reply: json!({
                "id": 25,
                "label": "p1:hcrack",
                "mode": "instant",
                "state": "done",
                "counts": {"done": ok_n, "exists": 0},
            }),
            fluid_reply: ok_fluid,
            preflight_exists: ok_n,
            build_calls: AtomicUsize::new(0),
        });
        let (ok_ctx, ok_store, ok_dir) = test_ctx(ok_bridge);
        let ok_snap = ok_store.save_plan(&ok_plan, Some("nauvis"), "running").unwrap();
        let mut ok_current = ok_snap.plans["p1"].clone();
        let ok_journal = StepJournal::new(&ok_store.path_for(Some("nauvis")), "p1", "hcrack");
        ok_journal.begin(&Intent {
            plan: "p1".into(),
            step: "hcrack".into(),
            surface: "nauvis".into(),
            mode: "instant".into(),
            payload: Some(serde_json::to_value(&ok_proposal).unwrap()),
        }).unwrap();
        let mut ok_results = Vec::new();
        let ok_progress = settle(
            &ok_ctx,
            &ok_store,
            &mut ok_current,
            &mut ok_plan,
            0,
            &ok_journal,
            Options { mode: Some(BuildMode::Instant), max_steps: 1, wait: false, timeout: 10.0 },
            &mut ok_results,
        ).unwrap();
        assert!(ok_progress.is_none());
        assert_eq!(ok_plan.steps[0].status, "done");
        assert!(ok_journal.pending().unwrap().is_none());
        let committed = ok_store
            .with_snapshot(Some("nauvis"), |s| {
                s.power.networks.get("main").is_some_and(|n| n.generators.contains_key("chemical-sentinel"))
            })
            .unwrap();
        assert!(committed);
        let _ = std::fs::remove_dir_all(&ok_dir);
    }

    #[test]
    fn expired_gated_chemical_cell_enters_needs_reconciliation_instead_of_committing() {
        let (mut plan, proposal, fluid_reply, n_entities) = staged_chemical_fixture(true, 25);
        let bridge = Arc::new(SettleMockBridge {
            job_reply: json!({"id": 25, "state": "gone"}),
            fluid_reply,
            preflight_exists: n_entities,
            build_calls: AtomicUsize::new(0),
        });
        let (ctx, store, dir) = test_ctx(bridge.clone());
        let snap = store.save_plan(&plan, Some("nauvis"), "running").unwrap();
        let mut current = snap.plans["p1"].clone();
        let journal = StepJournal::new(&store.path_for(Some("nauvis")), "p1", "hcrack");
        journal.begin(&Intent {
            plan: "p1".into(),
            step: "hcrack".into(),
            surface: "nauvis".into(),
            mode: "instant".into(),
            payload: Some(serde_json::to_value(&proposal).unwrap()),
        }).unwrap();

        let mut results = Vec::new();
        let progress = settle(
            &ctx,
            &store,
            &mut current,
            &mut plan,
            0,
            &journal,
            Options { mode: Some(BuildMode::Instant), max_steps: 1, wait: false, timeout: 10.0 },
            &mut results,
        ).unwrap();

        let pending = progress.expect("expired gated chemical_cell must enter needs_reconciliation");
        assert_eq!(pending["state"], "needs_reconciliation");
        assert!(pending["reason"].as_str().unwrap_or("").contains("闸门"));
        assert!(results.is_empty());
        assert_ne!(plan.steps[0].status, "done");
        assert!(journal.pending().unwrap().is_some());
        assert_eq!(bridge.build_calls.load(Ordering::SeqCst), 0);
        let committed = store
            .with_snapshot(Some("nauvis"), |s| {
                s.power.networks.get("main").is_some_and(|n| n.generators.contains_key("chemical-sentinel"))
            })
            .unwrap();
        assert!(!committed, "expired gated cell must not commit placement delta without circuit proof");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expired_ungated_chemical_cell_still_recovers_via_stub_and_layout_check() {
        let (mut plan, proposal, fluid_reply, n_entities) = staged_chemical_fixture(false, 18);
        let bridge = Arc::new(SettleMockBridge {
            job_reply: json!({"id": 18, "state": "gone"}),
            fluid_reply,
            preflight_exists: n_entities,
            build_calls: AtomicUsize::new(0),
        });
        let (ctx, store, dir) = test_ctx(bridge);
        let snap = store.save_plan(&plan, Some("nauvis"), "running").unwrap();
        let mut current = snap.plans["p1"].clone();
        let journal = StepJournal::new(&store.path_for(Some("nauvis")), "p1", "refinery");
        journal.begin(&Intent {
            plan: "p1".into(),
            step: "refinery".into(),
            surface: "nauvis".into(),
            mode: "instant".into(),
            payload: Some(serde_json::to_value(&proposal).unwrap()),
        }).unwrap();

        let mut results = Vec::new();
        let progress = settle(
            &ctx,
            &store,
            &mut current,
            &mut plan,
            0,
            &journal,
            Options { mode: Some(BuildMode::Instant), max_steps: 1, wait: false, timeout: 10.0 },
            &mut results,
        ).unwrap();

        assert!(progress.is_none());
        assert_eq!(plan.steps[0].status, "done");
        assert!(journal.pending().unwrap().is_none());
        let committed = store
            .with_snapshot(Some("nauvis"), |s| {
                s.power.networks.get("main").is_some_and(|n| n.generators.contains_key("chemical-sentinel"))
            })
            .unwrap();
        assert!(committed);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
