use super::{district, lane_feed, mining_exec, placement};
use crate::core::{taskctl, BuildMode, Error, Json, JsonExt, Result};
use crate::geometry::bus_layout::BusState;
use crate::logistics::{
    rail_direct::RailSupplier, rail_network::RailNetworkManager, LogisticsContext,
};
use crate::world::{
    journal::{Intent, StepJournal},
    Plan, PlanRecord, WorldStore, WorldTransaction,
};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};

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
        world.commit_tx(&tx, Some(&surface))?;
    }
    Ok(json!({"plan":id,"status":"abandoned","ok":true}))
}

fn maybe_vulcanus_stone_lava_sink(
    ctx: &LogisticsContext,
    plan: &Plan,
    step_index: usize,
    surf: &str,
    mode: &str,
    stone_overflows: &mut Vec<Json>,
) {
    let step = &plan.steps[step_index];
    if step.kind != "byproduct_buffer"
        || step.status != "done"
        || step.params.get("_overflow_lava") != Some(&json!(true))
        || mode == "ghost"
        || crate::rules::surface_ctx::canonical_planet(surf) != "vulcanus"
    {
        return;
    }
    let pctx = ctx.with_district(&plan.district_id);
    if let Some(bus) = pctx.bus_state(None) {
        match super::byproduct_sink::ensure_vulcanus_stone_lava_sink(
            &pctx,
            surf,
            &plan.district_id,
            &bus,
            BuildMode::parse(mode).unwrap_or(BuildMode::Instant),
        ) {
            Ok((added, warns)) => {
                if added > 0 || !warns.is_empty() {
                    stone_overflows.push(json!({
                        "district": plan.district_id,
                        "module": step.module_id,
                        "added": added,
                        "warnings": warns,
                    }));
                }
            }
            Err(err) => stone_overflows.push(json!({
                "district": plan.district_id,
                "module": step.module_id,
                "error": err.to_string(),
            })),
        }
    }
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
    let mut stone_overflows: Vec<Json> = Vec::new();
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
            maybe_vulcanus_stone_lava_sink(ctx, &plan, i, &surf, mode, &mut stone_overflows);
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
            let pending = if step.id == "queue-research" {
                research_at_front(ctx, &want, instant_research)?
            } else {
                research(ctx, &want, instant_research)?
            };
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
        let mut outstanding = journal.pending()?;
        if outstanding.as_ref().is_some_and(|intent| {
            intent.payload.is_none()
                && intent.plan == plan.id
                && intent.step == step.id
                && intent.surface == surf
                && intent.mode == mode
        }) && step.kind == "rail_direct"
        {
            // Rail direct is resumable: its own journal and persisted RailLineRec
            // reconcile partial game jobs; a pending step intent with no payload
            // must not block the same plan forever after a controller restart.
            journal.clear_after_reconciliation()?;
            outstanding = None;
        }
        let mut delta = WorldTransaction::new(&label);
        let mut pending_proposal_job: Option<Json> = None;
        if outstanding.as_ref().is_some_and(|intent| intent.payload.is_some()) {
            match known_job_opt(ctx, &label)? {
                Some(job) => pending_proposal_job = Some(job),
                None => {
                    // The journal has a pending proposal but no game job exists (crash
                    // or RCON failure before build was accepted, or job GC). Clear the
                    // stale intent so the current plan step can propose/rebuild.
                    journal.clear_after_reconciliation()?;
                    outstanding = None;
                }
            }
        }
        let reply = if let Some(intent) = outstanding {
            if let Some(proposal) = intent.payload {
                let proposal: placement::Proposal = serde_json::from_value(proposal)?;
                let job = pending_proposal_job.unwrap_or(known_job(ctx, &label)?);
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
        maybe_vulcanus_stone_lava_sink(ctx, &plan, i, &surf, mode, &mut stone_overflows);
        if matches!(step.kind.as_str(), "mining" | "fluid") {
            super::power::shield_fulgora_logistics(ctx, mode, true)?;
        }
    }
    let mut result = output(&plan, results, None);
    if !stone_overflows.is_empty() {
        result["stone_lava_sinks"] = json!(stone_overflows);
    }
    let is_gleba = crate::rules::surface_ctx::canonical_planet(&surf) == "gleba";
    if mode != "ghost" && plan.steps.iter().any(|step| step.status == "waiting_research") {
        let max_gap = if is_gleba { 512.0 } else { 400.0 };
        if plan.steps.iter().any(|step| step.status == "done" && super::power::is_generator_step(&step.kind)) {
            let first = super::power::link(ctx, mode, max_gap, false, true)?;
            if is_gleba && !first.list_of("links").is_empty() {
                let second = super::power::link(ctx, mode, max_gap, false, true)?;
                result["power_link"] = if second.list_of("links").is_empty() { first } else { second };
            } else {
                result["power_link"] = first;
            }
            super::power::shield_fulgora_logistics(ctx, mode, true)?;
        } else {
            let mut anchors: Vec<crate::core::Tile> = Vec::new();
            for step in plan
                .steps
                .iter()
                .filter(|step| {
                    step.status == "done"
                        && (step.params.get("_power_for_research") == Some(&json!(true))
                            || step.params.get("_field_outpost") == Some(&json!(true)))
                })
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
                let first = super::power::link_anchors(ctx, mode, max_gap, &anchors)?;
                if is_gleba && !first.list_of("links").is_empty() {
                    let second = super::power::link_anchors(ctx, mode, max_gap, &anchors)?;
                    result["power_link"] = if second.list_of("links").is_empty() { first } else { second };
                } else {
                    result["power_link"] = first;
                }
            }
            super::power::shield_fulgora_logistics(ctx, mode, true)?;
        }
        // Gleba trigger techs (artificial-soil, bioflux-processing, bacteria-cultivation,
        // agricultural-science-pack) require built biochambers to run during waiting_research.
        if is_gleba
            && plan.steps.iter().any(|step| {
                step.status == "done"
                    && matches!(step.kind.as_str(), "sa_biochamber" | "sa_bacteria_ore")
            })
        {
            match gleba_kickstart(ctx, &plan) {
                Ok(info) => result["gleba_kickstart"] = info,
                Err(err) => result["gleba_kickstart"] = json!({"ok": false, "reason": err.to_string()}),
            }
        }
        if crate::rules::surface_ctx::canonical_planet(&surf) == "aquilo"
            && plan.steps.iter().any(|step| step.status == "done")
        {
            result["aquilo_boosters"] = super::power::fuel_aquilo_boosters(ctx, &plan.district_id)?;
            if plan.product == "cryogenic-science-pack" {
                result["aquilo_lithium"] = super::power::deliver_aquilo_starter_lithium(ctx, &plan)?;
                let links = super::repair::lane_follow_up("feed_lanes", lane_feed::feed_locked(ctx, mode, 4, None))?;
                if !links.is_empty() {
                    result["lane_links"] = json!(links);
                }
            }
        }
    }
    if result["left"].as_array().is_some_and(Vec::is_empty) {
        if !plan.steps.is_empty()
            && plan.steps.iter().all(|step| {
                step.kind == "standalone" && step.params.get("_skip_follow_up") == Some(&json!(true))
            })
        {
            return Ok(result);
        }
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
            if crate::rules::surface_ctx::canonical_planet(&surf) == "aquilo" {
                if !plan.steps.iter().any(|s| s.kind == "heating_tower_power" && s.status == "done") {
                    result["aquilo_boosters"] = super::power::fuel_aquilo_boosters(ctx, &plan.district_id)?;
                }
                if plan.product == "cryogenic-science-pack" {
                    result["aquilo_lithium"] = super::power::deliver_aquilo_starter_lithium(ctx, &plan)?;
                }
            }
            if is_gleba
                && plan.steps.iter().any(|step| {
                    matches!(step.kind.as_str(), "sa_biochamber" | "sa_bacteria_ore")
                })
            {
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

fn known_job_opt(ctx: &LogisticsContext, label: &str) -> Result<Option<Json>> {
    let all = ctx.bridge().call("job_status", json!({}))?;
    let matches: Vec<_> = crate::core::utils::lua_list(&all)
        .iter()
        .filter(|job| job["label"] == label)
        .collect();
    match matches.as_slice() {
        [] => Ok(None),
        [job] => Ok(Some(json!({"ok":true,"job":job["id"]}))),
        _ => Err(Error::Command(format!("施工 {label} 的游戏任务尚待核对"))),
    }
}

fn known_job(ctx: &LogisticsContext, label: &str) -> Result<Json> {
    known_job_opt(ctx, label)?
        .ok_or_else(|| Error::Command(format!("施工 {label} 的游戏任务尚待核对")))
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
    *current = store.commit_plan(&delta, &plan.id, Some(surface))?;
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

/// Queued now, or kept as a research goal the Mod queues as soon as the 7-slot queue has room.
pub(crate) fn research_queued(state: &Json, name: &str) -> bool {
    state["current"] == name
        || state.list_of("queue").iter().any(|queued| queued == name)
        || state.list_of("goals").iter().any(|goal| goal == name)
}

/// The bridge answers set_research on a finished tech with the current
/// research state plus `already_researched`, instead of an error.
pub(crate) fn already_researched(state: &Json, name: &str) -> bool {
    state["already_researched"] == name
}

fn research(ctx: &LogisticsContext, techs: &[String], instant: bool) -> Result<Vec<String>> {
    research_with_mode(ctx, techs, instant, "append")
}

fn research_at_front(ctx: &LogisticsContext, techs: &[String], instant: bool) -> Result<Vec<String>> {
    research_with_mode(ctx, techs, instant, "front")
}

fn research_target_ahead(state: &Json, names: &[String], techs: &[String]) -> bool {
    let targets: HashSet<&str> = techs.iter().map(String::as_str).collect();
    let closure: HashSet<&str> = names.iter().map(String::as_str).collect();
    let current = state["current"].as_str();
    if let Some(cur) = current {
        if targets.contains(cur) {
            return true;
        }
    }
    let target_in_goals = techs
        .iter()
        .any(|tech| state.list_of("goals").iter().any(|goal| goal.as_str() == Some(tech.as_str())));
    if target_in_goals {
        let current_in_closure = current.is_some_and(|cur| closure.contains(cur));
        let queue_front = state
            .list_of("queue")
            .iter()
            .filter_map(Json::as_str)
            .next();
        let front_in_closure = queue_front.map_or(current_in_closure, |name| closure.contains(name));
        if current_in_closure && front_in_closure {
            return true;
        }
    }
    if let Some(cur) = current {
        if !closure.contains(cur) {
            return false;
        }
    }
    let mut seen_targets: HashSet<&str> = HashSet::new();
    let mut saw_non_closure = false;
    for name in state.list_of("queue").iter().filter_map(Json::as_str) {
        if closure.contains(name) {
            if saw_non_closure {
                return false;
            }
            if targets.contains(name) {
                seen_targets.insert(name);
            }
        } else {
            saw_non_closure = true;
        }
    }
    targets.iter().all(|target| seen_targets.contains(target))
}

fn research_with_mode(ctx: &LogisticsContext, techs: &[String], instant: bool, mode: &str) -> Result<Vec<String>> {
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
    let force_front = mode == "front";
    let mut waiting = Vec::new();
    if force_front && research_target_ahead(&state, &names, techs) {
        for name in names {
            if !research_queued(&state, &name) && !already_researched(&state, &name) {
                waiting.push(name);
            }
        }
        return Ok(waiting);
    }
    for name in names {
        if tech.techs[&name].trigger.is_none() && (force_front || !research_queued(&state, &name)) {
            state = bridge.call("set_research", json!({"tech":name,"mode":mode,"best_effort":true}))?;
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
    let needs_egg = plan.steps.iter().any(|step| {
        step.status == "done"
            && step.kind == "sa_biochamber"
            && step.params.get("recipe") == Some(&json!("pentapod-egg"))
    });
    gleba_kickstart_bus(ctx, needs_egg)
}

const GLEBA_KEEP_ITEMS: &[&str] = &[
    "spoilage",
    "nutrients",
    "pentapod-egg",
    "bioflux",
    "yumako",
    "jellynut",
    "yumako-seed",
    "jellynut-seed",
];

fn gleba_clutter(inv: &BTreeMap<String, i64>) -> BTreeMap<String, i64> {
    inv.iter()
        .filter(|(k, &v)| v > 0 && !GLEBA_KEEP_ITEMS.contains(&k.as_str()))
        .map(|(k, &v)| (k.clone(), v))
        .collect()
}

fn needs_gleba_clutter_dump(clutter: &BTreeMap<String, i64>) -> bool {
    clutter.values().any(|&n| n >= 50) || clutter.values().sum::<i64>() >= 200
}

fn dump_gleba_clutter(
    ctx: &LogisticsContext,
    surf: &str,
    bus: &BusState,
    center: (f64, f64),
    worker: &super::character::Character<'_>,
) -> Result<()> {
    use super::character::point;

    let mut clutter = gleba_clutter(&worker.inventory()?);
    if !needs_gleba_clutter_dump(&clutter) {
        return Ok(());
    }

    let dist2 = |p: (f64, f64)| -> f64 {
        let dx = p.0 - center.0;
        let dy = p.1 - center.1;
        dx * dx + dy * dy
    };
    let mut chests: Vec<(bool, f64, (f64, f64))> = Vec::new();
    let mut towers: Vec<(f64, (f64, f64))> = Vec::new();
    let mut push_chest = |p: (f64, f64), nearly_full: bool| {
        if !chests.iter().any(|(_, _, q)| (q.0 - p.0).abs() < 0.5 && (q.1 - p.1).abs() < 0.5) {
            chests.push((nearly_full, dist2(p), p));
        }
    };
    let mut push_tower = |p: (f64, f64)| {
        if !towers.iter().any(|(_, q)| (q.0 - p.0).abs() < 0.5 && (q.1 - p.1).abs() < 0.5) {
            towers.push((dist2(p), p));
        }
    };

    let max_x = bus.end_x.max(bus.x0 + 256) + 128;
    if let Ok(resp) = ctx.bridge().call(
        "inspect_entities",
        json!({
            "surface": surf,
            "area": [[bus.x0 - 128, bus.b - 128], [max_x, bus.b + 128]],
            "names": ["storage-chest", "heating-tower"],
            "limit": 64,
        }),
    ) {
        for ent in resp.list_of("entities") {
            let Some((x, y)) = ent["x"].as_f64().zip(ent["y"].as_f64()) else {
                continue;
            };
            match ent["name"].as_str() {
                Some("storage-chest") => {
                    let used: i64 = ent["chest"]
                        .as_object()
                        .map(|m| m.values().filter_map(Json::as_i64).sum())
                        .unwrap_or(0);
                    push_chest((x, y), used >= 2000);
                }
                Some("heating-tower") => push_tower((x, y)),
                _ => {}
            }
        }
    }
    for e in bus.modules.iter().flat_map(|m| m.entities.iter()) {
        if e.name == "storage-chest" {
            push_chest(e.center(), false);
        } else if e.name == "heating-tower" {
            push_tower(e.center());
        }
    }

    chests.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    for (_, _, pos) in chests.into_iter().take(16) {
        if clutter.is_empty() {
            break;
        }
        let _ = worker.act(
            "put",
            json!({
                "position": point(pos),
                "entity_name": "storage-chest",
                "slot": "chest",
                "items": clutter,
            }),
        );
        clutter = gleba_clutter(&worker.inventory()?);
    }

    if clutter.get("wood").copied().unwrap_or_default() > 0 {
        towers.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (_, pos) in towers.into_iter().take(8) {
            let wood = clutter.get("wood").copied().unwrap_or_default();
            if wood <= 0 {
                break;
            }
            let _ = worker.act(
                "put",
                json!({
                    "position": point(pos),
                    "entity_name": "heating-tower",
                    "slot": "fuel",
                    "items": {"wood": wood},
                }),
            );
            clutter = gleba_clutter(&worker.inventory()?);
        }
    }
    Ok(())
}

pub(crate) fn gleba_kickstart_bus(ctx: &LogisticsContext, needs_egg: bool) -> Result<Json> {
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

    // Clear accumulated wood/stone/ore clutter from prior restarts into storage chests
    // (and heating towers for remaining wood) so mine(spoilage) never stalls on a full bag.
    let _ = dump_gleba_clutter(ctx, &surf, &bus, center, &worker);

    // 1) Mine non-perishable Gleba spoilage trees FIRST (256 -> 512 -> 1024; spoilage never
    // spoils). Then harvest fresh pentapod-eggs (if needed) BEFORE priming AM2 igniters or
    // crafting/refueling 5-minute nutrients, so a long r=1024 egg walk never burns out the bus
    // before eggs arrive.
    const CORE_GLEBA_RECIPES: &[&str] = &[
        "yumako-processing",
        "jellynut-processing",
        "bioflux",
        "nutrients-from-bioflux",
        "nutrients-from-yumako-mash",
        "pentapod-egg",
        "agricultural-science-pack",
    ];
    let core_rank = |recipe: Option<&str>| -> u8 {
        match recipe {
            Some("jellynut-processing") => 0,
            Some("yumako-processing") => 1,
            Some("bioflux") => 2,
            Some("nutrients-from-bioflux" | "nutrients-from-yumako-mash") => 3,
            Some("pentapod-egg") => 4,
            Some("agricultural-science-pack") => 5,
            _ => 6,
        }
    };
    let _ = worker.act("goto", json!({"position": point(center), "radius": 8}));
    let bio_count = bus.modules.iter()
        .flat_map(|m| m.entities.iter())
        .filter(|e| e.name == "biochamber")
        .count()
        .max(1) as i64;
    let core_x_limit = bus.x0 + 160;
    let mut core_bios: Vec<_> = bus.modules.iter()
        .flat_map(|m| m.entities.iter())
        .filter(|e| {
            e.name == "biochamber"
                && e.x <= core_x_limit
                && e.recipe.as_deref().is_some_and(|r| CORE_GLEBA_RECIPES.contains(&r))
        })
        .collect();
    if core_bios.is_empty() {
        core_bios = bus.modules.iter()
            .flat_map(|m| m.entities.iter())
            .filter(|e| e.name == "biochamber" && e.x <= core_x_limit)
            .collect();
    }
    core_bios.sort_by_key(|e| (core_rank(e.recipe.as_deref()), e.x, e.y));
    let core_bio_count = if core_bios.is_empty() {
        bio_count
    } else {
        core_bios.len() as i64
    };
    let mut igniters: Vec<_> = bus.modules.iter()
        .flat_map(|m| m.entities.iter())
        .filter(|e| {
            e.name == "assembling-machine-2"
                && e.recipe.as_deref() == Some("nutrients-from-spoilage")
        })
        .collect();
    igniters.sort_by_key(|e| e.x);
    igniters.truncate(4);
    let igniter_spoilage = (igniters.len() as i64) * 100;
    let target_nutrients = (core_bio_count * 12).clamp(24, 160);
    let inv = worker.inventory()?;
    let have_nut = inv.get("nutrients").copied().unwrap_or_default();
    let need_nut_spoilage = ((target_nutrients - have_nut).max(0) * 10).max(60);
    let total_spoilage = igniter_spoilage + need_nut_spoilage;
    let mut have_spoilage = inv.get("spoilage").copied().unwrap_or_default();
    if have_spoilage < total_spoilage {
        let exclude = ctx.zones()?.1;
        for &radius in &[256i64, 512, 1024] {
            if have_spoilage >= total_spoilage {
                break;
            }
            if radius > 256 {
                ctx.ensure_chunks(bus.x0 - radius, bus.b - radius, bus.x0 + radius, bus.b + radius);
            }
            let _ = worker.act("mine", json!({
                "entity_type": "tree",
                "position": point(center),
                "radius": radius,
                "until_item": "spoilage",
                "until_count": total_spoilage,
                "count": 480,
                "exclude_areas": &exclude,
            }));
            have_spoilage = worker
                .inventory()?
                .get("spoilage")
                .copied()
                .unwrap_or_default();
            if have_spoilage < total_spoilage {
                let _ = dump_gleba_clutter(ctx, &surf, &bus, center, &worker);
            }
        }
    }

    // 2) Harvest fresh pentapod-eggs BEFORE igniting the bus (spoilage in bag is non-perishable;
    // eggs have a 15-min shelf life and return to bus in <4 game-min with >70% freshness).
    let mut egg_seeded = false;
    let mut egg_note: Option<String> = None;
    if needs_egg {
        let _ = dump_gleba_clutter(ctx, &surf, &bus, center, &worker);
        ctx.ensure_chunks(bus.x0 - 448, bus.b - 448, bus.x0 + 448, bus.b + 448);
        let r512 = worker.act("harvest_egg_raft", json!({
            "position": point(center),
            "radius": 512,
            "until_count": 3,
        }));
        let have_eggs_512 = worker
            .inventory()?
            .get("pentapod-egg")
            .copied()
            .unwrap_or_default();
        if have_eggs_512 == 0 {
            ctx.ensure_chunks(bus.x0 - 1024, bus.b - 1024, bus.x0 + 1024, bus.b + 1024);
            if let Err(err) = worker.act("harvest_egg_raft", json!({
                "position": point(center),
                "radius": 1024,
                "until_count": 3,
            })) {
                egg_note = Some(err.to_string());
            }
        } else if let Err(err) = r512 {
            egg_note = Some(err.to_string());
        }
        let _ = worker.act("goto", json!({"position": point(center), "radius": 8}));
    }

    // 3) Tight back-at-bus ignition burst (<10s real time, zero round-trip gap):
    //    prime 4 core AM2 igniters -> hand-craft fresh nutrients -> refuel core biochambers
    //    -> immediately drop fresh pentapod-eggs into fueled, bioflux-fed egg biochambers.
    if !igniters.is_empty() {
        let mut avail_sp = worker.inventory()?.get("spoilage").copied().unwrap_or_default();
        for ig in igniters {
            let share = avail_sp.min(100);
            if share < 10 {
                break;
            }
            if worker.act("put", json!({
                "position": point(ig.center()),
                "entity_name": "assembling-machine-2",
                "slot": "input",
                "items": {"spoilage": share},
            })).is_ok() {
                avail_sp -= share;
            }
        }
    }
    let have_nut = worker.inventory()?.get("nutrients").copied().unwrap_or_default();
    if have_nut < target_nutrients {
        let _ = worker.act("craft", json!({
            "recipe": "nutrients-from-spoilage",
            "count": target_nutrients - have_nut,
            "allow_partial": true,
        }));
    }
    if !core_bios.is_empty() {
        for bio in &core_bios {
            if worker.inventory()?.get("nutrients").copied().unwrap_or_default() == 0 {
                break;
            }
            let _ = worker.act("put", json!({
                "position": point(bio.center()),
                "entity_name": "biochamber",
                "slot": "fuel",
                "fill_to": true,
                "items": {"nutrients": 12},
            }));
        }
    } else {
        let refuel_center = ((bus.x0 + 55) as f64, (bus.b + 12) as f64);
        let refuel_radius = 100;
        let _ = worker.act("refuel", json!({
            "position": point(refuel_center),
            "radius": refuel_radius,
            "entity_names": ["biochamber"],
            "fuel": "nutrients",
            "min": 3,
            "amount": 12,
            "ai_only": true,
        }));
    }

    if needs_egg {
        let mut have_eggs = worker
            .inventory()?
            .get("pentapod-egg")
            .copied()
            .unwrap_or_default();
        if have_eggs > 0 {
            let mut egg_ents: Vec<_> = bus.modules.iter()
                .flat_map(|m| m.entities.iter())
                .filter(|e| e.name == "biochamber" && e.recipe.as_deref() == Some("pentapod-egg"))
                .collect();
            egg_ents.sort_by_key(|e| std::cmp::Reverse(e.x));
            let n_egg = egg_ents.len() as i64;
            for (idx, egg_ent) in egg_ents.into_iter().enumerate() {
                if have_eggs <= 0 {
                    break;
                }
                let share = if idx + 1 == n_egg as usize {
                    have_eggs.min(3)
                } else {
                    (have_eggs - (n_egg - 1 - idx as i64)).clamp(1, 2)
                };
                let pos = egg_ent.center();
                worker.act("put", json!({
                    "position": point(pos),
                    "entity_name": "biochamber",
                    "slot": "input",
                    "items": {"pentapod-egg": share},
                }))?;
                have_eggs -= share;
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

fn place_gleba_bootstrap_station(
    ctx: &LogisticsContext,
    surface: &str,
    mode: &str,
    protected: &[crate::logistics::base::Box4],
    label: &str,
    machine_name: &str,
    recipe: Option<&str>,
    anchor: (i64, i64),
) -> Result<((f64, f64), (f64, f64))> {
    use crate::geometry::templates::base::{Entity, N, W};
    use crate::world::entities_to_asset_records;

    let data = ctx.data();
    let tech = ctx.tech();
    let pole_name = ["medium-electric-pole", "small-electric-pole", "big-electric-pole"]
        .into_iter()
        .find(|p| data.poles.contains_key(*p) && tech.entity_enabled(p, &data))
        .unwrap_or("small-electric-pole");
    let (pw, ph) = data.size_of(pole_name).unwrap_or((1, 1));
    let inserter_name = if tech.entity_enabled("fast-inserter", &data) {
        "fast-inserter"
    } else {
        "inserter"
    };
    let chest_name = if tech.entity_enabled("steel-chest", &data) {
        "steel-chest"
    } else {
        "iron-chest"
    };
    let hits_protected = |ents: &[Entity]| -> bool {
        ents.iter().any(|e| {
            let x1 = e.x as f64;
            let y1 = e.y as f64;
            let x2 = (e.x + e.w) as f64;
            let y2 = (e.y + e.h) as f64;
            protected.iter().any(|b| x1 < b.2 && x2 > b.0 && y1 < b.3 && y2 > b.1)
        })
    };

    let bus_avoid = ctx
        .bus_state(None)
        .map(|bus| (bus.x0 - 4, bus.b - 22, bus.x0 + 256, bus.b + 48));
    let hits_bus_avoid = |ents: &[Entity]| -> bool {
        let Some((bx0, by0, bx1, by1)) = bus_avoid else {
            return false;
        };
        ents.iter()
            .any(|e| e.x < bx1 && e.x + e.w > bx0 && e.y < by1 && e.y + e.h > by0)
    };
    let wire_cap = data
        .poles
        .get(pole_name)
        .map_or(7.5, |p| p.wire_distance)
        .min(7.5)
        - 1.0;

    let mut ready_poles = super::power::ready_poles_near(ctx, anchor, 256.0).unwrap_or_default();
    ready_poles.sort_by_key(|&(px, py)| {
        let dx = px - anchor.0;
        let dy = py - anchor.1;
        dx * dx + dy * dy
    });
    ready_poles.truncate(24);

    let mut seen_pos: std::collections::HashSet<(i64, i64)> = std::collections::HashSet::new();
    let mut ordered_spots: Vec<(i64, i64, bool)> = Vec::new();
    // Phase 1: Directly within copper-wire reach of a live powered pole, outside future bus lanes.
    let mut near_ready: Vec<(i64, i64)> = Vec::new();
    for &(px, py) in &ready_poles {
        let p_cx = px as f64 + 0.5;
        let p_cy = py as f64 + 0.5;
        for dy in (-6..=6).step_by(2) {
            for dx in (-9..=4).step_by(2) {
                let mx = px + dx;
                let my = py + dy;
                let pole_cx = (mx + 3) as f64 + pw as f64 / 2.0;
                let pole_cy = (my - (ph - 1)) as f64 + ph as f64 / 2.0;
                let d2 = (pole_cx - p_cx).powi(2) + (pole_cy - p_cy).powi(2);
                if d2 <= wire_cap * wire_cap {
                    near_ready.push((mx, my));
                }
            }
        }
    }
    near_ready.sort_by_key(|&(mx, my)| {
        let dx = mx - anchor.0;
        let dy = my - anchor.1;
        dx * dx + dy * dy
    });
    for (mx, my) in near_ready.iter().copied() {
        if seen_pos.insert((mx, my)) {
            ordered_spots.push((mx, my, true));
        }
    }
    // Phase 2: Directly within copper-wire reach of a live powered pole (even inside bus corridor).
    for (mx, my) in near_ready {
        ordered_spots.push((mx, my, false));
    }
    // Phase 3: Fallback grid around anchor when no live powered poles are reported yet.
    let mut offsets: Vec<(i64, i64)> = Vec::new();
    for dy in (-60..=60).step_by(6) {
        for dx in (-60..=60).step_by(6) {
            offsets.push((dx, dy));
        }
    }
    offsets.sort_by_key(|&(dx, dy)| dx * dx + dy * dy);
    for (dx, dy) in offsets {
        let spot = (anchor.0 + dx, anchor.1 + dy);
        if seen_pos.insert(spot) {
            ordered_spots.push((spot.0, spot.1, false));
        }
    }

    let store = district::store(ctx)?;
    let _guard = store.lock_game_mutation(Some(surface))?;
    let bridge = ctx.bridge();
    let mut chosen: Option<(Vec<Entity>, (f64, f64), (f64, f64))> = None;
    let mut checks = 0usize;
    for (mx, my, avoid_bus) in ordered_spots {
        if checks >= 120 {
            break;
        }
        let mut mach = Entity::new(machine_name, mx, my, 3, 3, N);
        if let Some(rec) = recipe {
            mach.recipe = Some(rec.to_owned());
        }
        let ins = Entity::new(inserter_name, mx + 3, my + 1, 1, 1, W);
        let chest = Entity::new(chest_name, mx + 4, my + 1, 1, 1, N);
        let pole = Entity::new(pole_name, mx + 3, my - (ph - 1), pw, ph, N);
        let cand = vec![mach, ins, chest, pole];
        if hits_protected(&cand) || (avoid_bus && hits_bus_avoid(&cand)) {
            continue;
        }
        checks += 1;
        let check = bridge.call(
            "check_placement",
            json!({
                "surface": surface,
                "mode": mode,
                "entities": ctx.to_specs(&cand),
            }),
        )?;
        let conflict = check["preflight"]["conflict"].as_u64().unwrap_or(1);
        let pblock = check["preflight"]["player_block"].as_u64().unwrap_or(0);
        if conflict == 0 && pblock == 0 {
            chosen = Some((
                cand,
                (mx as f64 + 1.5, my as f64 + 1.5),
                (mx as f64 + 4.5, my as f64 + 1.5),
            ));
            break;
        }
    }
    let Some((ents, mach_center, chest_center)) = chosen else {
        return Err(Error::Command(format!(
            "格莱巴引导站 {label} 附近找不到空地部署 {machine_name}"
        )));
    };
    let build = bridge.call(
        "build",
        json!({
            "surface": surface,
            "mode": mode,
            "label": label,
            "atomic": true,
            "entities": ctx.to_specs(&ents),
        }),
    )?;
    if build["accepted"] != true {
        return Err(Error::Command(format!(
            "格莱巴引导站 {label} 部署被拒: {build}"
        )));
    }
    if let Some(job) = build["job"].as_i64() {
        let status = ctx.wait_job(job, 60.0)?;
        if !matches!(status["state"].as_str(), Some("done" | "gone")) {
            return Err(Error::Command(format!(
                "格莱巴引导站 {label} 未完工: {status}"
            )));
        }
    }
    let mut tx = WorldTransaction::new(label);
    tx.upsert_assets = entities_to_asset_records(
        &crate::logistics::base::entlikes(&ents),
        "ai",
        &ctx.active_district_id(),
        label,
        label,
        false,
    );
    let _ = store.commit(&tx, Some(surface));
    let _ = super::power::link(ctx, mode, 512.0, false, true);
    Ok((mach_center, chest_center))
}

/// Pure-vanilla Gleba bootstrap for `biochamber` (`craft-item: nutrients x 10`) and
/// `bioflux` (`craft-item: biochamber x 1`) triggers. Mines real Gleba spoilage trees,
/// stromatolites, and pentapod egg rafts with an unarmed starter-free character, smelts
/// real iron/copper plates in powered electric furnaces, and loads real assembling machines
/// so Factorio's native engine trigger fires with zero cheats or free materials.
pub(crate) fn gleba_bootstrap_craft_trigger(
    ctx: &LogisticsContext,
    surface: &str,
    tech: &str,
    protected: &[crate::logistics::base::Box4],
) -> Result<Option<Json>> {
    use super::character::{point, Character};
    use std::time::{Duration, Instant};

    if crate::rules::surface_ctx::canonical_planet(surface) != "gleba"
        || !matches!(tech, "biochamber" | "bioflux")
    {
        return Ok(None);
    }
    let mode = ctx.perception.build_policy().0;
    if mode == BuildMode::Ghost {
        return Ok(None);
    }
    let mode_str = mode.as_str();
    let did = ctx.active_district_id();
    let surface_ctx = ctx.with_surface_and_district(surface, &did);
    let anchor = surface_ctx
        .bus_state(None)
        .map_or((0, -24), |bus| (bus.x0, bus.b - 24));
    let center = (anchor.0 as f64, anchor.1 as f64);
    let (_, banned) = surface_ctx.zones()?;
    let agent_id = format!("{}-gleba", surface_ctx.settings().agent_id);
    let worker = Character::new(&surface_ctx, agent_id.clone(), 420.0);
    worker.command(
        "spawn",
        json!({
            "surface": surface,
            "position": point(center),
            "name": "Gleba Kickstart Engineer",
            "no_starter_kit": true,
        }),
    )?;
    worker.idle()?;

    if tech == "biochamber" {
        let (asm_pos, _) = place_gleba_bootstrap_station(
            &surface_ctx,
            surface,
            mode_str,
            protected,
            "trigger-gleba:biochamber:nutrients",
            "assembling-machine-2",
            Some("nutrients-from-spoilage"),
            anchor,
        )?;
        let inv = worker.inventory()?;
        if inv.get("spoilage").copied().unwrap_or_default() < 120 {
            worker.act(
                "mine",
                json!({
                    "entity_type": "tree",
                    "position": point(center),
                    "radius": 256,
                    "until_item": "spoilage",
                    "until_count": 130,
                    "count": 120,
                    "exclude_areas": banned,
                }),
            )?;
        }
        worker.act(
            "put",
            json!({
                "position": point(asm_pos),
                "entity_name": "assembling-machine-2",
                "slot": "input",
                "items": {"spoilage": 120},
            }),
        )?;
        return Ok(Some(json!({
            "mode": "gleba_nutrients_bootstrap",
            "agent": agent_id,
            "assembler": [asm_pos.0, asm_pos.1],
        })));
    }

    // tech == "bioflux" -> craft 1 real biochamber in a powered assembling-machine-2
    // (also smelting enough native iron/copper plates to craft 1 real submachine-gun +
    // 16 firearm-magazines so the unarmed character can legitimately crack a Gleba egg raft).
    let (iron_f1, iron_c1) = place_gleba_bootstrap_station(
        &surface_ctx,
        surface,
        mode_str,
        protected,
        "trigger-gleba:bioflux:iron-smelt-1",
        "electric-furnace",
        None,
        anchor,
    )?;
    let (iron_f2, iron_c2) = place_gleba_bootstrap_station(
        &surface_ctx,
        surface,
        mode_str,
        protected,
        "trigger-gleba:bioflux:iron-smelt-2",
        "electric-furnace",
        None,
        (anchor.0 + 6, anchor.1),
    )?;
    let (iron_f3, iron_c3) = place_gleba_bootstrap_station(
        &surface_ctx,
        surface,
        mode_str,
        protected,
        "trigger-gleba:bioflux:iron-smelt-3",
        "electric-furnace",
        None,
        (anchor.0 + 12, anchor.1),
    )?;
    let (copper_furnace, copper_chest) = place_gleba_bootstrap_station(
        &surface_ctx,
        surface,
        mode_str,
        protected,
        "trigger-gleba:bioflux:copper-smelt",
        "electric-furnace",
        None,
        (anchor.0 + 18, anchor.1),
    )?;
    let (bio_asm, _) = place_gleba_bootstrap_station(
        &surface_ctx,
        surface,
        mode_str,
        protected,
        "trigger-gleba:bioflux:biochamber",
        "assembling-machine-2",
        Some("biochamber"),
        (anchor.0 + 24, anchor.1),
    )?;

    // 1) Mine native Gleba stromatolites for stone (50+ for landfill -> also yields 400+ iron),
    // iron-bacteria/ore (135+), and copper-bacteria/ore (16+).
    let inv = worker.inventory()?;
    if inv.get("landfill").copied().unwrap_or_default() < 1
        && inv.get("stone").copied().unwrap_or_default() < 50
    {
        worker.act(
            "mine",
            json!({
                "resource": "iron-stromatolite",
                "position": point(center),
                "radius": 384,
                "until_item": "stone",
                "until_count": 55,
                "count": 24,
                "exclude_areas": banned,
            }),
        )?;
    }
    let inv = worker.inventory()?;
    let iron_total = inv.get("iron-ore").copied().unwrap_or_default()
        + inv.get("iron-bacteria").copied().unwrap_or_default();
    if iron_total < 135 {
        worker.act(
            "mine",
            json!({
                "resource": "iron-stromatolite",
                "position": point(center),
                "radius": 384,
                "until_item": "iron-bacteria",
                "until_count": 140,
                "count": 12,
                "exclude_areas": banned,
            }),
        )?;
    }
    let inv = worker.inventory()?;
    let copper_total = inv.get("copper-ore").copied().unwrap_or_default()
        + inv.get("copper-bacteria").copied().unwrap_or_default();
    if copper_total < 16 {
        worker.act(
            "mine",
            json!({
                "resource": "copper-stromatolite",
                "position": point(center),
                "radius": 384,
                "until_item": "copper-bacteria",
                "until_count": 20,
                "count": 6,
                "exclude_areas": banned,
            }),
        )?;
    }

    // 1b) Craft landfill and gather spoilage while freshly mined bacteria naturally spoil into ore (60 game-seconds).
    let inv = worker.inventory()?;
    if inv.get("landfill").copied().unwrap_or_default() < 1
        && inv.get("stone").copied().unwrap_or_default() >= 50
    {
        worker.act("craft", json!({"recipe": "landfill", "count": 1}))?;
    }
    let inv = worker.inventory()?;
    if inv.get("spoilage").copied().unwrap_or_default() < 70 {
        worker.act(
            "mine",
            json!({
                "entity_type": "tree",
                "position": point(center),
                "radius": 256,
                "until_item": "spoilage",
                "until_count": 80,
                "count": 100,
                "exclude_areas": banned,
            }),
        )?;
    }
    let _ = worker.act("goto", json!({"position": point(iron_f1), "radius": 6}));
    let spoil_deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let cur = worker.inventory()?;
        let fe_ore = cur.get("iron-ore").copied().unwrap_or_default();
        let cu_ore = cur.get("copper-ore").copied().unwrap_or_default();
        let fe_bac = cur.get("iron-bacteria").copied().unwrap_or_default();
        let cu_bac = cur.get("copper-bacteria").copied().unwrap_or_default();
        if (fe_ore >= 135 || fe_bac == 0) && (cu_ore >= 16 || cu_bac == 0) {
            break;
        }
        if Instant::now() >= spoil_deadline {
            break;
        }
        taskctl::checkpoint()?;
        std::thread::sleep(Duration::from_secs(2));
    }

    // 2) Load raw ore into powered electric furnaces (<=50 stack limit per furnace).
    for iron_f in [iron_f1, iron_f2, iron_f3] {
        worker.act(
            "put",
            json!({
                "position": point(iron_f),
                "entity_name": "electric-furnace",
                "slot": "input",
                "items": {"iron-ore": 45},
            }),
        )?;
    }
    worker.act(
        "put",
        json!({
            "position": point(copper_furnace),
            "entity_name": "electric-furnace",
            "slot": "input",
            "items": {"copper-ore": 16},
        }),
    )?;

    // 3) Collect smelted iron-plate (122+) and copper-plate (15+) from furnace output chests.
    let _ = worker.act("goto", json!({"position": point(iron_c1), "radius": 6}));
    let smelt_deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let cur = worker.inventory()?;
        let need_fe = 122 - cur.get("iron-plate").copied().unwrap_or_default();
        let need_cu = 15 - cur.get("copper-plate").copied().unwrap_or_default();
        if need_fe <= 0 && need_cu <= 0 {
            break;
        }
        if need_fe > 0 {
            for chest in [iron_c1, iron_c2, iron_c3] {
                let _ = worker.act(
                    "take",
                    json!({
                        "position": point(chest),
                        "radius": 4,
                        "items": {"iron-plate": 122},
                    }),
                );
            }
        }
        if need_cu > 0 {
            let _ = worker.act(
                "take",
                json!({
                    "position": point(copper_chest),
                    "radius": 4,
                    "items": {"copper-plate": 15},
                }),
            );
        }
        let cur2 = worker.inventory()?;
        if cur2.get("iron-plate").copied().unwrap_or_default() >= 122
            && cur2.get("copper-plate").copied().unwrap_or_default() >= 15
        {
            break;
        }
        if Instant::now() >= smelt_deadline {
            break;
        }
        taskctl::checkpoint()?;
        std::thread::sleep(Duration::from_secs(2));
    }

    // 4) Craft 1 real submachine-gun + 16 firearm-magazines + 5 electronic-circuit from native Gleba plates,
    // then harvest a fresh pentapod-egg from a Gleba egg raft using the crafted weapon.
    let cur = worker.inventory()?;
    let have_gears = cur.get("iron-gear-wheel").copied().unwrap_or_default();
    if have_gears < 10 {
        let _ = worker.act("craft", json!({"recipe": "iron-gear-wheel", "count": 10 - have_gears, "allow_partial": true}));
    }
    let _ = worker.act("craft", json!({"recipe": "submachine-gun", "count": 1, "allow_partial": true}));
    let _ = worker.act("craft", json!({"recipe": "firearm-magazine", "count": 16, "allow_partial": true}));
    let cur = worker.inventory()?;
    let have_ec = cur.get("electronic-circuit").copied().unwrap_or_default();
    if have_ec < 5 {
        let miss = 5 - have_ec;
        let have_cable = cur.get("copper-cable").copied().unwrap_or_default();
        if have_cable < miss * 3 {
            let crafts = ((miss * 3 - have_cable) + 1) / 2;
            let _ = worker.act("craft", json!({"recipe": "copper-cable", "count": crafts, "allow_partial": true}));
        }
        let _ = worker.act("craft", json!({"recipe": "electronic-circuit", "count": miss, "allow_partial": true}));
    }
    let inv = worker.inventory()?;
    if inv.get("pentapod-egg").copied().unwrap_or_default() < 1 {
        surface_ctx.ensure_chunks(
            anchor.0 - 448,
            anchor.1 - 448,
            anchor.0 + 448,
            anchor.1 + 448,
        );
        worker.act(
            "harvest_egg_raft",
            json!({
                "position": point(center),
                "radius": 512,
                "until_count": 2,
            }),
        )?;
    }

    // 5) Walk right next to bio_asm, craft fresh nutrients (6), and immediately load all 5 ingredients.
    let _ = worker.act("goto", json!({"position": point(bio_asm), "radius": 4}));
    let cur = worker.inventory()?;
    let have_nut = cur.get("nutrients").copied().unwrap_or_default();
    if have_nut < 6 {
        let _ = worker.act(
            "craft",
            json!({"recipe": "nutrients-from-spoilage", "count": 6 - have_nut, "allow_partial": true}),
        );
    }

    // 6) Load all 5 ingredients into the powered biochamber assembling-machine-2.
    worker.act(
        "put",
        json!({
            "position": point(bio_asm),
            "entity_name": "assembling-machine-2",
            "slot": "input",
            "items": {
                "iron-plate": 20,
                "electronic-circuit": 5,
                "landfill": 1,
                "nutrients": 6,
                "pentapod-egg": 1,
            },
        }),
    )?;

    Ok(Some(json!({
        "mode": "gleba_biochamber_bootstrap",
        "agent": agent_id,
        "assembler": [bio_asm.0, bio_asm.1],
    })))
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
        Arc, Mutex, RwLock,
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
        bridge: Arc<dyn Bridge>,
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

    #[test]
    fn submitted_byproduct_buffer_finishing_later_runs_vulcanus_lava_sink_hook() {
        struct HookBridge;
        impl Bridge for HookBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 1})),
                    "set_config" => Ok(json!({"ok": true})),
                    "get_config" => Ok(json!({
                        "human_margin": 2,
                        "build_mode": "instant",
                        "build_mode_from_game": true,
                        "free_materials": false,
                        "auto_craft": false,
                    })),
                    "export_prototypes" => Ok(json!({})),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "generate_chunks" => Ok(json!({"ok": true, "requested": 0})),
                    "pole_networks" => Ok(json!({"networks": []})),
                    "resource_grid" => Ok(json!({"rows": []})),
                    "resource_entities" => Ok(json!({"entities": []})),
                    "job_status" => {
                        let id = args["id"].as_i64().unwrap_or(25);
                        Ok(json!({
                            "id": id,
                            "label": "p1:buf",
                            "mode": "instant",
                            "state": "done",
                            "counts": {"ok": 0},
                        }))
                    }
                    "scan_area" => {
                        let a = args["area"].as_array().unwrap();
                        let x0 = a[0][0].as_i64().unwrap();
                        let y0 = a[0][1].as_i64().unwrap();
                        let x1 = a[1][0].as_i64().unwrap();
                        let y1 = a[1][1].as_i64().unwrap();
                        let mut rows = Vec::with_capacity((y1 - y0).max(1) as usize);
                        for _ in y0..y1 {
                            rows.push(".".repeat((x1 - x0).max(0) as usize));
                        }
                        Ok(json!({"x0": x0, "y0": y0, "rows": rows}))
                    }
                    other => Err(Error::Command(format!("unexpected hook mock call: {other}"))),
                }
            }
        }

        use crate::core::Settings;
        use crate::world::{journal::{Intent, StepJournal}, Plan, WorldStore, WorldTransaction};
        use std::sync::{Arc, RwLock};

        let raw: Json = serde_json::from_str(include_str!("../../tests/fixtures/vulcanus-stone-locked.json")).unwrap();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fai-plan-run-lava-hook-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "vulcanus");
        let mut seed = WorldTransaction::new("seed-vulcanus-hook");
        seed.district_data_updates.insert(
            "bus-vulcanus-launch".into(),
            raw["district_data"]["bus-vulcanus-launch"].clone(),
        );
        store.commit(&seed, Some("vulcanus")).unwrap();
        let settings = Arc::new(RwLock::new(Settings {
            surface: "vulcanus".into(),
            state_file: dir.join("world_state.json"),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            Arc::new(HookBridge),
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store.clone()),
            Some("bus-vulcanus-launch".into()),
            None,
        );
        let mut plan = Plan::new("p1", "stone", 1.0);
        plan.district_id = "bus-vulcanus-launch".into();
        let mut step = PlanStep::new("buf", "byproduct_buffer", "stone buffer");
        step.status = "submitted".into();
        step.job = Some(25);
        step.jobs = vec![25];
        step.module_id = Some("p8:s33-stone-buffer".into());
        step.params.insert("_overflow_lava".into(), json!(true));
        plan.steps.push(step.clone());
        store.save_plan(&plan, Some("vulcanus"), "running").unwrap();
        let rec = store.plans(Some("vulcanus")).unwrap()["p1"].clone();
        let journal = StepJournal::new(&store.path_for(Some("vulcanus")), "p1", "buf");
        let proposal = placement::Proposal {
            step,
            delta: WorldTransaction::new("p1:buf"),
            request: json!({
                "surface": "vulcanus",
                "mode": "instant",
                "label": "p1:buf",
                "entities": [],
                "remove_ai": [],
            }),
        };
        journal
            .begin(&Intent {
                plan: "p1".into(),
                step: "buf".into(),
                surface: "vulcanus".into(),
                mode: "instant".into(),
                payload: Some(serde_json::to_value(&proposal).unwrap()),
            })
            .unwrap();
        let out = run_locked(
            &ctx,
            rec,
            Options {
                mode: Some(BuildMode::Instant),
                max_steps: 1,
                wait: false,
                timeout: 10.0,
            },
        )
        .unwrap();
        assert_eq!(out["left"], json!([]), "{out}");
        let sinks = out["stone_lava_sinks"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            !sinks.is_empty(),
            "a submitted byproduct_buffer finishing in a later call must still run the lava sink hook: {out}"
        );
        assert_eq!(sinks[0]["module"], "p8:s33-stone-buffer", "{out}");
        let _ = std::fs::remove_dir_all(&dir);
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

    #[test]
    fn place_gleba_bootstrap_station_uses_preflight_and_accepts_gone_job() {
        struct BootstrapBridge {
            builds: AtomicUsize,
        }
        impl Bridge for BootstrapBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                match cmd {
                    "check_placement" => Ok(json!({
                        "preflight": {"conflict": 0, "player_block": 0, "exists": 0},
                        "conflicts": []
                    })),
                    "build" => {
                        self.builds.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"accepted": true, "job": 77}))
                    }
                    "job_status" => Ok(json!({"id": 77, "state": "gone"})),
                    "pole_networks" => Ok(json!({"networks": []})),
                    "zones" => Ok(json!({"protected": [], "banned": []})),
                    other => panic!("unexpected bridge call: {other}"),
                }
            }
        }

        let bridge = Arc::new(BootstrapBridge { builds: AtomicUsize::new(0) });
        let (ctx, _store, dir) = test_ctx(bridge.clone());
        let gleba_ctx = ctx.with_surface_and_district("gleba", "bus-gleba-agriculture");
        let (mach, chest) = place_gleba_bootstrap_station(
            &gleba_ctx,
            "gleba",
            "instant",
            &[],
            "trigger-gleba:biochamber:nutrients",
            "assembling-machine-2",
            Some("nutrients-from-spoilage"),
            (0, -24),
        )
        .unwrap();
        assert_eq!(bridge.builds.load(Ordering::SeqCst), 1);
        assert_eq!(mach, (1.5, -22.5));
        assert_eq!(chest, (4.5, -22.5));
        // Non-Gleba or non-bootstrap tech must return Ok(None) without calling bridge.
        assert!(gleba_bootstrap_craft_trigger(&gleba_ctx, "nauvis", "biochamber", &[])
            .unwrap()
            .is_none());
        assert!(gleba_bootstrap_craft_trigger(&gleba_ctx, "gleba", "agriculture", &[])
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn place_gleba_bootstrap_station_snaps_within_wire_reach_of_ready_pole() {
        struct PoweredPoleBridge;
        impl Bridge for PoweredPoleBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                match cmd {
                    "pole_networks" => Ok(json!({
                        "networks": [{"id": 1, "gen_ready": 8, "poles": [[-52.5, -5.5]]}]
                    })),
                    "check_placement" => Ok(json!({
                        "preflight": {"conflict": 0, "player_block": 0, "exists": 0},
                        "conflicts": []
                    })),
                    "build" => Ok(json!({"accepted": true, "job": 88})),
                    "job_status" => Ok(json!({"id": 88, "state": "done"})),
                    "zones" => Ok(json!({"protected": [], "banned": []})),
                    other => panic!("unexpected bridge call: {other}"),
                }
            }
        }

        let (ctx, _store, dir) = test_ctx(Arc::new(PoweredPoleBridge));
        let gleba_ctx = ctx.with_surface_and_district("gleba", "bus-gleba-agriculture");
        let (mach, _chest) = place_gleba_bootstrap_station(
            &gleba_ctx,
            "gleba",
            "instant",
            &[],
            "trigger-gleba:biochamber:nutrients",
            "assembling-machine-2",
            Some("nutrients-from-spoilage"),
            (-40, -4),
        )
        .unwrap();
        // Pole is at (mx + 3 + 0.5, my + 0.5) = (mach.0 + 2.0, mach.1 - 1.0); must sit within 6.5 tiles of (-52.5, -5.5).
        let pole_cx = mach.0 + 2.0;
        let pole_cy = mach.1 - 1.0;
        let dist = ((pole_cx + 52.5).powi(2) + (pole_cy + 5.5).powi(2)).sqrt();
        assert!(dist <= 6.51, "bootstrap pole must wire directly to live ready pole, got dist={dist}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gleba_kickstart_bus_dumps_full_bag_clutter_and_expands_egg_raft_radius() {
        use crate::geometry::bus_layout::ModuleRec;
        use crate::geometry::templates::base::{Entity, N};
        use std::sync::Mutex;

        struct FullBagKickstartBridge {
            actions: Mutex<Vec<(String, Json)>>,
            inventory: Mutex<BTreeMap<String, i64>>,
            chest1_free: Mutex<i64>,
        }
        impl Bridge for FullBagKickstartBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "generate_chunks" => Ok(json!({"ok": true, "requested": 0})),
                    "inspect_entities" => Ok(json!({
                        "entities": [
                            {"name": "storage-chest", "type": "logistic-container", "x": -43.0, "y": 26.0, "chest": {}},
                            {"name": "storage-chest", "type": "logistic-container", "x": -44.0, "y": 26.0, "chest": {"wood": 4800}},
                        ],
                        "total": 2,
                    })),
                    "control_agent" => {
                        let action = args["action"].as_str().unwrap_or("").to_string();
                        if action == "status" {
                            return Ok(json!({
                                "ok": true,
                                "alive": true,
                                "surface": "gleba",
                                "state": "IDLE",
                                "queue": 0,
                                "task": null,
                            }));
                        }
                        if action == "inventory" {
                            let inv = self.inventory.lock().unwrap().clone();
                            return Ok(json!({"ok": true, "items": inv}));
                        }
                        self.actions
                            .lock()
                            .unwrap()
                            .push((action.clone(), args["params"].clone()));
                        let mut inv = self.inventory.lock().unwrap();
                        let clutter_total: i64 = inv
                            .iter()
                            .filter(|(k, _)| !GLEBA_KEEP_ITEMS.contains(&k.as_str()))
                            .map(|(_, &v)| v)
                            .sum();
                        match action.as_str() {
                            "put" => {
                                let ent_name = args["params"]["entity_name"].as_str().unwrap_or("");
                                let pos_x = args["params"]["position"]["x"].as_f64().unwrap_or(0.0);
                                if let Some(obj) = args["params"]["items"].as_object() {
                                    for (k, v) in obj {
                                        let want = v.as_i64().unwrap_or(0);
                                        let moved = if ent_name == "storage-chest" {
                                            if (pos_x + 44.0).abs() < 0.5 {
                                                // Second storage chest is already full.
                                                0
                                            } else {
                                                // First storage chest holds 5,600 items (leaves 500 wood for heating-tower).
                                                let mut cap = self.chest1_free.lock().unwrap();
                                                let m = want.min(*cap);
                                                *cap -= m;
                                                m
                                            }
                                        } else {
                                            want
                                        };
                                        if moved > 0 {
                                            let e = inv.entry(k.clone()).or_insert(0);
                                            *e = (*e - moved).max(0);
                                        }
                                    }
                                }
                            }
                            "mine" => {
                                // Simulate a full 80/80 bag refusing spoilage until clutter is dumped.
                                if clutter_total < 200 {
                                    let want = args["params"]["until_count"].as_i64().unwrap_or(300);
                                    *inv.entry("spoilage".into()).or_insert(0) += want;
                                    // Mining trees also picks up new wood clutter.
                                    *inv.entry("wood".into()).or_insert(0) += 250;
                                }
                            }
                            "craft" => {
                                let cnt = args["params"]["count"].as_i64().unwrap_or(20);
                                *inv.entry("nutrients".into()).or_insert(0) += cnt;
                            }
                            "harvest_egg_raft" => {
                                let radius = args["params"]["radius"].as_i64().unwrap_or(512);
                                // Simulate depleted r=512 rafts and full-bag refusal; only r>=1024 with cleared bag succeeds.
                                if radius >= 1024 && clutter_total < 200 {
                                    *inv.entry("pentapod-egg".into()).or_insert(0) += 3;
                                }
                            }
                            _ => {}
                        }
                        Ok(json!({"ok": true}))
                    }
                    other => panic!("unexpected full-bag kickstart call: {other}"),
                }
            }
        }

        let bridge = Arc::new(FullBagKickstartBridge {
            actions: Mutex::new(Vec::new()),
            inventory: Mutex::new(BTreeMap::from([
                ("wood".into(), 4900),
                ("stone".into(), 759),
                ("iron-ore".into(), 428),
                ("copper-ore".into(), 28),
                ("iron-plate".into(), 3),
            ])),
            chest1_free: Mutex::new(5618),
        });
        let (ctx, store, dir) = test_ctx(bridge.clone());
        let gleba_ctx = ctx.with_surface_and_district("gleba", "bus-gleba-agriculture");

        let mut ig = Entity::new("assembling-machine-2", 16, 26, 3, 3, N);
        ig.recipe = Some("nutrients-from-spoilage".into());
        let mut bio_y = Entity::new("biochamber", 24, 26, 3, 3, N);
        bio_y.recipe = Some("yumako-processing".into());
        let mut bio_egg = Entity::new("biochamber", 60, 26, 3, 3, N);
        bio_egg.recipe = Some("pentapod-egg".into());
        let mut bio_ag = Entity::new("biochamber", 90, 26, 3, 3, N);
        bio_ag.recipe = Some("agricultural-science-pack".into());
        let ht = Entity::new("heating-tower", 12, 18, 3, 3, N);

        let mut bus = BusState::new(0, 0);
        bus.end_x = 120;
        bus.modules.push(ModuleRec {
            id: "p3:s1-bio".into(),
            name: "sa_biochamber".into(),
            kind: "sa_biochamber".into(),
            x: 12,
            y: 18,
            width: 85,
            height: 12,
            entities: vec![ht, ig, bio_y, bio_egg, bio_ag],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });
        let mut tx = WorldTransaction::new("seed-gleba-full-bag");
        tx.district_data_updates.insert(
            "bus-gleba-agriculture".into(),
            json!({"bus_state": serde_json::to_value(&bus).unwrap()}),
        );
        store.commit(&tx, Some("gleba")).unwrap();

        let res = gleba_kickstart_bus(&gleba_ctx, true).unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["egg_seeded"], true);

        let acts = bridge.actions.lock().unwrap().clone();
        let chest_dump_pos = acts
            .iter()
            .position(|(a, p)| a == "put" && p["entity_name"] == "storage-chest" && p["slot"] == "chest")
            .expect("must dump clutter into storage-chest");
        let tower_dump_pos = acts
            .iter()
            .position(|(a, p)| a == "put" && p["entity_name"] == "heating-tower" && p["slot"] == "fuel")
            .expect("must burn leftover wood in heating-tower");
        let mine_pos = acts.iter().position(|(a, _)| a == "mine").expect("must mine spoilage");
        let egg_512_pos = acts
            .iter()
            .position(|(a, p)| a == "harvest_egg_raft" && p["radius"] == 512)
            .expect("must try radius 512 egg raft first");
        let egg_1024_pos = acts
            .iter()
            .position(|(a, p)| a == "harvest_egg_raft" && p["radius"] == 1024)
            .expect("must expand to radius 1024 when r=512 yields 0 eggs");
        let am2_put_pos = acts
            .iter()
            .position(|(a, p)| a == "put" && p["entity_name"] == "assembling-machine-2")
            .expect("must prime AM2 igniter after egg walk");
        let craft_pos = acts.iter().position(|(a, _)| a == "craft").expect("must craft nutrients");
        let fuel_put_first = acts
            .iter()
            .position(|(a, p)| {
                a == "put"
                    && p["entity_name"] == "biochamber"
                    && p["slot"] == "fuel"
                    && p["fill_to"] == true
                    && p["items"]["nutrients"] == 12
            })
            .expect("must directly fuel core biochambers with 12 nutrients");
        let fuel_put_last = acts
            .iter()
            .rposition(|(a, p)| {
                a == "put" && p["entity_name"] == "biochamber" && p["slot"] == "fuel"
            })
            .unwrap();
        let egg_put_pos = acts
            .iter()
            .position(|(a, p)| a == "put" && p["entity_name"] == "biochamber" && p["slot"] == "input")
            .expect("must insert pentapod-egg right after fueling core biochambers");
        assert!(chest_dump_pos < tower_dump_pos && tower_dump_pos < mine_pos);
        assert!(
            mine_pos < egg_512_pos
                && egg_512_pos < egg_1024_pos
                && egg_1024_pos < am2_put_pos
                && am2_put_pos < craft_pos
                && craft_pos < fuel_put_first
                && fuel_put_last < egg_put_pos,
            "tight ignition order violated: {acts:?}"
        );

        // Pre-egg clutter dump must also have cleared the 250 wood acquired during mine().
        assert!(
            acts[mine_pos..egg_512_pos]
                .iter()
                .any(|(a, p)| a == "put" && p["entity_name"] == "heating-tower" && p["slot"] == "fuel"),
            "must clear newly mined wood clutter before harvest_egg_raft"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gleba_kickstart_bus_expands_spoilage_tree_mine_radius_when_near_depleted() {
        use crate::geometry::bus_layout::ModuleRec;
        use crate::geometry::templates::base::{Entity, N};
        use std::sync::Mutex;

        struct FarSpoilageBridge {
            actions: Mutex<Vec<(String, Json)>>,
            inventory: Mutex<BTreeMap<String, i64>>,
            chunk_calls: AtomicUsize,
        }
        impl Bridge for FarSpoilageBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "generate_chunks" => {
                        self.chunk_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"ok": true, "requested": 0}))
                    }
                    "inspect_entities" => Ok(json!({"entities": [], "total": 0})),
                    "control_agent" => {
                        let action = args["action"].as_str().unwrap_or("").to_string();
                        if action == "status" {
                            return Ok(json!({
                                "ok": true,
                                "alive": true,
                                "surface": "gleba",
                                "state": "IDLE",
                                "queue": 0,
                                "task": null,
                            }));
                        }
                        if action == "inventory" {
                            let inv = self.inventory.lock().unwrap().clone();
                            return Ok(json!({"ok": true, "items": inv}));
                        }
                        self.actions
                            .lock()
                            .unwrap()
                            .push((action.clone(), args["params"].clone()));
                        let mut inv = self.inventory.lock().unwrap();
                        let clutter_total: i64 = inv
                            .iter()
                            .filter(|(k, _)| !GLEBA_KEEP_ITEMS.contains(&k.as_str()))
                            .map(|(_, &v)| v)
                            .sum();
                        match action.as_str() {
                            "mine" => {
                                let radius = args["params"]["radius"].as_i64().unwrap_or(256);
                                if radius <= 256 {
                                    // Near r=256 spoilage trees are depleted; worker only picks up wood clutter.
                                    *inv.entry("wood".into()).or_insert(0) += 250;
                                } else if clutter_total < 200 {
                                    let want = args["params"]["until_count"].as_i64().unwrap_or(600);
                                    *inv.entry("spoilage".into()).or_insert(0) += want;
                                }
                            }
                            "craft" => {
                                let cnt = args["params"]["count"].as_i64().unwrap_or(20);
                                *inv.entry("nutrients".into()).or_insert(0) += cnt;
                            }
                            "harvest_egg_raft" => {
                                *inv.entry("pentapod-egg".into()).or_insert(0) += 3;
                            }
                            "put" => {
                                if let Some(obj) = args["params"]["items"].as_object() {
                                    for (k, v) in obj {
                                        let want = v.as_i64().unwrap_or(0);
                                        let e = inv.entry(k.clone()).or_insert(0);
                                        *e = (*e - want).max(0);
                                    }
                                }
                            }
                            _ => {}
                        }
                        Ok(json!({"ok": true}))
                    }
                    other => panic!("unexpected far-spoilage kickstart call: {other}"),
                }
            }
        }

        let bridge = Arc::new(FarSpoilageBridge {
            actions: Mutex::new(Vec::new()),
            inventory: Mutex::new(BTreeMap::new()),
            chunk_calls: AtomicUsize::new(0),
        });
        let (ctx, store, dir) = test_ctx(bridge.clone());
        let gleba_ctx = ctx.with_surface_and_district("gleba", "bus-gleba-agriculture");

        let mut entities = vec![Entity::new("heating-tower", 12, 18, 3, 3, N)];
        for x in [16, 32, 48, 64] {
            let mut ig = Entity::new("assembling-machine-2", x, 26, 3, 3, N);
            ig.recipe = Some("nutrients-from-spoilage".into());
            entities.push(ig);
        }
        for (x, rec) in [
            (20, "yumako-processing"),
            (10, "jellynut-processing"),
            (40, "bioflux"),
            (50, "nutrients-from-bioflux"),
            (60, "pentapod-egg"),
            (90, "agricultural-science-pack"),
            (145, "copper-bacteria-cultivation"),
            (260, "iron-bacteria-cultivation"),
        ] {
            let mut b = Entity::new("biochamber", x, 26, 3, 3, N);
            b.recipe = Some(rec.into());
            entities.push(b);
        }

        let mut bus = BusState::new(0, 0);
        bus.end_x = 280;
        bus.modules.push(ModuleRec {
            id: "p3:s1-bio".into(),
            name: "sa_biochamber".into(),
            kind: "sa_biochamber".into(),
            x: 10,
            y: 18,
            width: 260,
            height: 12,
            entities,
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });
        let mut tx = WorldTransaction::new("seed-gleba-far-spoilage");
        tx.district_data_updates.insert(
            "bus-gleba-agriculture".into(),
            json!({"bus_state": serde_json::to_value(&bus).unwrap()}),
        );
        store.commit(&tx, Some("gleba")).unwrap();

        let res = gleba_kickstart_bus(&gleba_ctx, true).unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["egg_seeded"], true);
        assert!(bridge.chunk_calls.load(Ordering::SeqCst) > 0);

        let acts = bridge.actions.lock().unwrap().clone();
        let mine_256 = acts
            .iter()
            .position(|(a, p)| a == "mine" && p["radius"] == 256)
            .expect("must try r=256 spoilage mine first");
        let dump_between = acts
            .iter()
            .position(|(a, p)| a == "put" && p["entity_name"] == "heating-tower" && p["slot"] == "fuel")
            .expect("must dump wood clutter before expanding spoilage mine radius");
        let mine_512 = acts
            .iter()
            .position(|(a, p)| a == "mine" && p["radius"] == 512)
            .expect("must expand spoilage mine to r=512 when r=256 is depleted");
        let igniter_puts = acts
            .iter()
            .filter(|(a, p)| a == "put" && p["entity_name"] == "assembling-machine-2")
            .count();
        let am2_first = acts
            .iter()
            .position(|(a, p)| a == "put" && p["entity_name"] == "assembling-machine-2")
            .expect("must prime AM2 igniter");
        let craft_pos = acts.iter().position(|(a, _)| a == "craft").expect("must craft nutrients");
        let fuel_puts: Vec<(usize, f64)> = acts
            .iter()
            .enumerate()
            .filter(|(_, (a, p))| {
                a == "put" && p["entity_name"] == "biochamber" && p["slot"] == "fuel"
            })
            .map(|(i, (_, p))| {
                assert_eq!(p["fill_to"], true);
                assert_eq!(p["items"]["nutrients"], 12);
                (i, p["position"]["x"].as_f64().unwrap())
            })
            .collect();
        let fuel_xs: Vec<f64> = fuel_puts.iter().map(|(_, x)| *x).collect();
        assert_eq!(
            fuel_xs,
            vec![11.5, 21.5, 41.5, 51.5, 61.5, 91.5],
            "must fuel core biochambers in strict jellynut -> yumako -> bioflux -> nutrients -> egg -> ag-sci order without leaking to bacteria"
        );
        let fuel_first = fuel_puts.first().unwrap().0;
        let fuel_last = fuel_puts.last().unwrap().0;
        let egg_pos = acts.iter().position(|(a, _)| a == "harvest_egg_raft").expect("must harvest fresh eggs");
        let egg_put_pos = acts
            .iter()
            .position(|(a, p)| a == "put" && p["entity_name"] == "biochamber" && p["slot"] == "input")
            .expect("must put pentapod-egg into biochamber");
        assert!(mine_256 < dump_between && dump_between < mine_512);
        assert_eq!(igniter_puts, 4, "must prime all 4 core AM2 igniters after r=512 spoilage harvest");
        assert!(
            mine_512 < egg_pos
                && egg_pos < am2_first
                && am2_first < craft_pos
                && craft_pos < fuel_first
                && fuel_last < egg_put_pos,
            "15x tight order violated: {acts:?}"
        );
        assert!(
            !acts.iter().any(|(a, p)| a == "mine" && p["radius"] == 1024),
            "must stop expanding once r=512 satisfies total_spoilage"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn research_closure_uses_best_effort_for_triggers_and_queue_cap() {
        use std::sync::{Arc, Mutex, RwLock};
        use crate::core::{Bridge, Settings};
        use crate::logistics::LogisticsContext;
        use crate::perception::PerceptionEngine;
        use crate::rules::tech::{Tech, TechState};

        struct ResearchMockBridge {
            queue: Mutex<Vec<String>>,
            seen_best_effort: Mutex<Vec<(String, bool)>>,
        }
        impl Bridge for ResearchMockBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "research_status" => {
                        let q = self.queue.lock().unwrap().clone();
                        Ok(json!({"queue": q, "current": q.first().cloned()}))
                    }
                    "set_research" => {
                        let tech = args["tech"].as_str().unwrap().to_string();
                        let best_effort = args["best_effort"] == true;
                        self.seen_best_effort.lock().unwrap().push((tech.clone(), best_effort));
                        let mut q = self.queue.lock().unwrap();
                        if tech != "plastics" && q.len() < 7 && !q.contains(&tech) {
                            q.push(tech);
                        }
                        Ok(json!({"queue": q.clone(), "current": q.first().cloned()}))
                    }
                    other => Err(crate::core::Error::Command(format!("unexpected cmd {other}"))),
                }
            }
        }

        let mut ts = TechState::default();
        ts.techs.insert(
            "oil-processing".into(),
            Tech { name: "oil-processing".into(), researched: false, trigger: Some("mine-entity".into()), ..Default::default() },
        );
        ts.techs.insert(
            "plastics".into(),
            Tech { name: "plastics".into(), researched: false, prereqs: vec!["oil-processing".into()], ..Default::default() },
        );
        for i in 1..=8 {
            ts.techs.insert(
                format!("t{i}"),
                Tech {
                    name: format!("t{i}"),
                    researched: false,
                    prereqs: if i == 1 { vec![] } else { vec![format!("t{}", i - 1)] },
                    ..Default::default()
                },
            );
        }
        let bridge = Arc::new(ResearchMockBridge {
            queue: Mutex::new(Vec::new()),
            seen_best_effort: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings::default()));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(ts),
        ));
        let ctx = LogisticsContext::new(settings, perception, None, None, None);
        let waiting = super::research(&ctx, &["plastics".into(), "t8".into()], false).unwrap();
        assert!(waiting.contains(&"oil-processing".to_string()));
        assert!(waiting.contains(&"plastics".to_string()));
        assert!(waiting.contains(&"t8".to_string()), "8th tech exceeds 7-slot cap and must wait: {waiting:?}");
        let calls = bridge.seen_best_effort.lock().unwrap();
        assert!(!calls.is_empty());
        assert!(calls.iter().all(|(_, be)| *be), "all batch set_research calls must set best_effort=true: {calls:?}");
    }

    struct ResearchQueueMockBridge {
        current: Mutex<Option<String>>,
        queue: Mutex<Vec<String>>,
        goals: Mutex<Vec<String>>,
        calls: Mutex<Vec<(String, String)>>,
    }
    impl ResearchQueueMockBridge {
        fn new(current: Option<&str>, queue: &[&str]) -> Self {
            Self {
                current: Mutex::new(current.map(str::to_owned)),
                queue: Mutex::new(queue.iter().map(|s| s.to_string()).collect()),
                goals: Mutex::new(Vec::new()),
                calls: Mutex::new(Vec::new()),
            }
        }
        fn with_goals(self, goals: &[&str]) -> Self {
            *self.goals.lock().unwrap() = goals.iter().map(|s| s.to_string()).collect();
            self
        }
        fn state(&self) -> Json {
            json!({
                "current": *self.current.lock().unwrap(),
                "queue": self.queue.lock().unwrap().clone(),
                "goals": self.goals.lock().unwrap().clone(),
            })
        }
    }
    impl Bridge for ResearchQueueMockBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "set_config" => Ok(json!({})),
                "export_prototypes" => match args["kind"].as_str() {
                    Some("technologies") => Ok(json!({
                        "automation": {"i": [["automation-science-pack", 1]], "n": 10, "s": 5.0, "u": []},
                        "steel-processing": {
                            "i": [["automation-science-pack", 1]],
                            "n": 50, "s": 15.0, "p": ["automation"], "u": []
                        }
                    })),
                    _ => Ok(json!({})),
                },
                "research_status" => Ok(self.state()),
                "set_research" => {
                    let tech = args["tech"].as_str().unwrap().to_string();
                    let mode = args["mode"].as_str().unwrap_or("").to_string();
                    self.calls.lock().unwrap().push((tech.clone(), mode.clone()));
                    let mut queue = self.queue.lock().unwrap();
                    let mut current = self.current.lock().unwrap();
                    let mut goals = self.goals.lock().unwrap();
                    if mode == "front" {
                        let chain: Vec<String> = if tech == "steel-processing" {
                            vec!["automation".to_string(), tech.clone()]
                        } else {
                            vec![tech.clone()]
                        };
                        let mut next = chain.clone();
                        for name in queue.iter() {
                            if !chain.contains(name) {
                                next.push(name.clone());
                            }
                        }
                        *queue = next;
                        *current = chain.first().cloned();
                        goals.retain(|goal| !chain.contains(goal));
                    } else if !queue.contains(&tech) && queue.len() < 7 {
                        queue.push(tech);
                        if current.is_none() {
                            *current = queue.first().cloned();
                        }
                    } else if queue.len() >= 7 && !goals.contains(&tech) {
                        goals.push(tech);
                    }
                    Ok(json!({
                        "current": *current,
                        "queue": queue.clone(),
                        "goals": goals.clone(),
                    }))
                }
                other => Err(Error::Command(format!("unexpected cmd {other}"))),
            }
        }
    }

    fn run_research_plan_step(
        bridge: Arc<ResearchQueueMockBridge>,
        plan_id: &str,
        step_id: &str,
        tech: &str,
    ) -> Result<Json> {
        use crate::core::Settings;
        use crate::logistics::LogisticsContext;
        use crate::perception::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{Plan, PlanRecord, WorldStore};
        use std::sync::{Arc, RwLock};

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fai-plan-research-step-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            state_file: dir.join("world_state.json"),
            ..Settings::default()
        }));
        let bridge_dyn: Arc<dyn Bridge> = bridge;
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge_dyn,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::default()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store.clone()),
            Some("bus-main".into()),
            None,
        );
        let mut plan = Plan::new(plan_id, "steel-processing", 1.0);
        let mut step = PlanStep::new(step_id, "research", "research");
        step.params.insert("techs".into(), json!([tech]));
        plan.steps.push(step);
        store.save_plan(&plan, Some("nauvis"), "pending").unwrap();
        let rec: PlanRecord = store
            .plans(Some("nauvis"))
            .unwrap()
            .get(plan_id)
            .cloned()
            .unwrap();
        let out = super::run_locked(
            &ctx,
            rec,
            Options {
                mode: Some(BuildMode::Ghost),
                max_steps: 10,
                wait: false,
                timeout: 0.0,
            },
        );
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    #[test]
    fn production_research_prerequisite_step_still_appends() {
        let bridge = Arc::new(ResearchQueueMockBridge::new(
            Some("electric-engine"),
            &["electric-engine"],
        ));
        let out = run_research_plan_step(bridge.clone(), "p1", "research", "steel-processing").unwrap();
        assert_eq!(out["left"], json!([]), "{out}");
        let calls = bridge.calls.lock().unwrap().clone();
        assert!(!calls.is_empty(), "research step must call set_research");
        assert!(
            calls.iter().all(|(_, mode)| mode == "append"),
            "non-queue-research step must append as before: {calls:?}"
        );
        assert_eq!(*bridge.current.lock().unwrap(), Some("electric-engine".into()));
    }

    #[test]
    fn queue_research_step_fronts_once_and_rerun_leaves_queue_alone() {
        let bridge = Arc::new(ResearchQueueMockBridge::new(
            Some("electric-engine"),
            &["electric-engine"],
        ));
        let out = run_research_plan_step(bridge.clone(), "p1", "queue-research", "steel-processing")
            .unwrap();
        assert_eq!(out["left"], json!([]), "{out}");
        let first_calls = bridge.calls.lock().unwrap().clone();
        assert!(
            first_calls.iter().any(|(_, mode)| mode == "front"),
            "queue-research step must front the target: {first_calls:?}"
        );
        assert_eq!(*bridge.current.lock().unwrap(), Some("automation".into()));

        let out = run_research_plan_step(bridge.clone(), "p1", "queue-research", "steel-processing")
            .unwrap();
        assert_eq!(out["left"], json!([]), "{out}");
        assert_eq!(
            bridge.calls.lock().unwrap().len(),
            first_calls.len(),
            "re-running with the target already current must leave research alone"
        );

        let ahead = Arc::new(ResearchQueueMockBridge::new(
            Some("automation"),
            &["automation", "steel-processing", "electric-engine"],
        ));
        let out = run_research_plan_step(ahead.clone(), "p2", "queue-research", "steel-processing")
            .unwrap();
        assert_eq!(out["left"], json!([]), "{out}");
        assert!(
            ahead.calls.lock().unwrap().is_empty(),
            "target already ahead in the queue must leave research alone: {:?}",
            *ahead.calls.lock().unwrap()
        );
    }

    #[test]
    fn queue_research_step_fronts_a_goal_behind_unrelated_research() {
        let full = [
            "electric-engine",
            "advanced-oil-processing",
            "plastics",
            "sulfur-processing",
            "battery",
            "construction-robotics",
            "logistic-robotics",
        ];
        let bridge = Arc::new(
            ResearchQueueMockBridge::new(Some("electric-engine"), &full)
                .with_goals(&["steel-processing"]),
        );
        let out = run_research_plan_step(bridge.clone(), "p3", "queue-research", "steel-processing")
            .unwrap();
        assert_eq!(out["left"], json!([]), "{out}");
        let calls = bridge.calls.lock().unwrap().clone();
        assert!(
            calls.iter().any(|(tech, mode)| tech == "steel-processing" && mode == "front"),
            "goal behind unrelated queue must still be fronted: {calls:?}"
        );
        assert_eq!(*bridge.current.lock().unwrap(), Some("automation".into()));
        assert_eq!(
            &bridge.queue.lock().unwrap()[..2],
            &["automation".to_string(), "steel-processing".to_string()]
        );
    }

    #[test]
    fn queue_research_step_leaves_goal_alone_when_own_chain_is_at_front() {
        let bridge = Arc::new(
            ResearchQueueMockBridge::new(Some("automation"), &["automation"])
                .with_goals(&["steel-processing"]),
        );
        let out = run_research_plan_step(bridge.clone(), "p4", "queue-research", "steel-processing")
            .unwrap();
        assert_eq!(out["left"], json!([]), "{out}");
        assert!(
            bridge.calls.lock().unwrap().is_empty(),
            "goal with its prerequisite chain already at front must leave queue alone: {:?}",
            *bridge.calls.lock().unwrap()
        );
    }

    #[test]
    fn pending_proposal_without_game_job_clears_journal_and_completes_step() {
        use crate::core::Settings;
        use crate::logistics::LogisticsContext;
        use crate::perception::PerceptionEngine;
        use crate::rules::TechState;
        use crate::world::{Plan, PlanRecord, WorldStore};
        use std::sync::{Arc, RwLock};

        struct NoJobBridge {
            job_status_calls: AtomicUsize,
        }
        impl Bridge for NoJobBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "set_config" => Ok(json!({"ok": true})),
                    "export_prototypes" => Ok(json!({})),
                    "job_status" => {
                        assert!(args.get("id").is_none(), "expected list query, got {args}");
                        self.job_status_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(json!([]))
                    }
                    other => Err(Error::Command(format!("unexpected no-job mock call: {other}"))),
                }
            }
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fai-plan-no-job-journal-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            state_file: dir.join("world_state.json"),
            ..Settings::default()
        }));
        let bridge = Arc::new(NoJobBridge { job_status_calls: AtomicUsize::new(0) });
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::default()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store.clone()),
            Some("bus-main".into()),
            None,
        );
        let mut plan = Plan::new("p-stale", "test", 1.0);
        let mut step = PlanStep::new("research", "research", "research");
        step.params.insert("techs".into(), json!([]));
        plan.steps.push(step);
        store.save_plan(&plan, Some("nauvis"), "running").unwrap();
        let rec: PlanRecord = store
            .plans(Some("nauvis"))
            .unwrap()
            .get("p-stale")
            .cloned()
            .unwrap();
        let journal = StepJournal::new(&store.path_for(Some("nauvis")), "p-stale", "research");
        journal
            .begin(&Intent {
                plan: "p-stale".into(),
                step: "research".into(),
                surface: "nauvis".into(),
                mode: "ghost".into(),
                payload: Some(json!({"stale": true})),
            })
            .unwrap();

        let out = run_locked(
            &ctx,
            rec,
            Options {
                mode: Some(BuildMode::Ghost),
                max_steps: 10,
                wait: false,
                timeout: 0.0,
            },
        )
        .unwrap();
        assert_eq!(out["left"], json!([]), "{out}");
        assert!(bridge.job_status_calls.load(Ordering::SeqCst) >= 1);
        assert!(
            journal.pending().unwrap().is_none(),
            "stale pending proposal without game job must be cleared"
        );
        let saved = store.plans(Some("nauvis")).unwrap();
        assert_eq!(saved["p-stale"].plan.steps[0].status, "done");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod research_goal_tests {
    use super::*;

    #[test]
    fn a_research_goal_counts_as_queued_until_the_mod_tops_the_queue_up() {
        let state = json!({"current": "automation", "queue": ["automation", "logistics"], "goals": ["electronics"]});
        assert!(research_queued(&state, "automation"));
        assert!(research_queued(&state, "logistics"));
        assert!(research_queued(&state, "electronics"));
        assert!(!research_queued(&state, "steel-processing"));
        assert!(!research_queued(&json!({"queue": []}), "electronics"));
    }
}
