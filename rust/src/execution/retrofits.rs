use super::{district, placement::Proposal, plan_run, planning};
use crate::core::{BuildMode, Error, Json, JsonExt, Result};
use crate::geometry::{
    bus_layout::{BusManager, Diff},
    templates::base::{check_power, make, Entity, Layout, N},
    upgrade_math::{power_capacity_w, POWER_HEADROOM},
};
use crate::logistics::{
    base::{entlikes, is_tile_in_boxes},
    LogisticsContext,
};
use crate::world::{entities_to_asset_records, Plan, PlanStep, WorldTransaction};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};

const BEACON: &str = "beacon";
const BEACON_KW: f64 = 480.0;

pub(super) fn beacons(
    ctx: &LogisticsContext,
    spec: &Json,
    apply: bool,
    wait: bool,
) -> Result<Json> {
    let surface = ctx.surface();
    let data = ctx.data();
    let tech = ctx.tech();
    let bus = ctx
        .bus_state(None)
        .ok_or_else(|| Error::Command("请先初始化工业区总线".into()))?;
    let plans = district::store(ctx)?.plans(Some(&surface))?;
    let requested = spec.list_of("recipes");
    if apply {
        if let Some(old) = plans.values().find(|r| {
            r.product == "retrofit:beacons"
                && r.plan.district_id == ctx.active_district_id()
                && r.status != "done"
                && r.plan
                    .steps
                    .last()
                    .and_then(|s| s.params.get("_recipes"))
                    .is_some_and(|value| *value == json!(requested))
        }) {
            return apply_plan(ctx, old.plan.brief(), spec, wait);
        }
    }
    let installed: Vec<_> = data
        .modules
        .keys()
        .filter(|name| tech.recipe_enabled(name))
        .cloned()
        .collect();
    let mut modules = data.pick_beacon_modules(&installed, "speed");
    if modules.is_empty() {
        modules =
            data.pick_beacon_modules(&data.modules.keys().cloned().collect::<Vec<_>>(), "speed");
    }
    if modules.is_empty() {
        return Ok(json!({"nothing":true,"reason":"游戏原型中没有可放入插件塔的插件"}));
    }
    let full = BusManager::new(bus.clone(), data.clone()).full_layout()?;
    let mut known: HashSet<_> = full.entities.iter().flat_map(Entity::tiles).collect();
    let (_, banned) = ctx.zones()?;
    let lease = district::store(ctx)?
        .with_snapshot(Some(&surface), |world| {
            world
                .spatial
                .districts
                .get(&ctx.active_district_id())
                .map(|d| d.bounds)
        })?
        .ok_or_else(|| Error::Command("总线尚未登记领地".into()))?;
    let poles: Vec<_> = full
        .entities
        .iter()
        .filter(|entity| data.poles.contains_key(&entity.name))
        .cloned()
        .collect();
    let mut towers: Vec<_> = full
        .entities
        .iter()
        .filter(|entity| entity.name == BEACON)
        .cloned()
        .collect();
    let mut plan = planning::new_plan(ctx, "retrofit:beacons", 0.0, &plans);
    let mut used = HashSet::new();
    let mut left = spec["max_beacons"].as_u64().unwrap_or(40).min(512) as usize;
    let mut new_count = 0;
    let mut fills = Vec::new();
    for m in bus.modules.iter().chain(&bus.detached) {
        let machines: Vec<_> = m
            .entities
            .iter()
            .filter(|e| {
                data.can_beacon(&e.name)
                    && e.recipe.as_ref().or(e.smelts.as_ref()).is_some_and(|name| {
                        requested.is_empty() || requested.iter().any(|value| value == name.as_str())
                    })
            })
            .collect();
        if machines.is_empty() {
            continue;
        }
        for tower in &towers {
            if tower.role == "beacon-added"
                && !full
                    .entities
                    .iter()
                    .any(|e| e.name == BEACON && e.tile() == tower.tile())
            {
                continue;
            }
            if machines.iter().any(|machine| covers(tower, machine))
                && used.insert(tower.tile())
                && tower.modules.as_ref().is_none_or(|mods| mods != &modules)
            {
                let mut spec = tower.to_spec();
                spec["mo"] = json!(modules);
                spec["fill"] = json!(true);
                fills.push(spec);
            }
        }
        if left == 0 {
            continue;
        }
        let mut tiles = BTreeMap::new();
        for (index, maker) in machines.iter().enumerate() {
            for x in maker.x - 5..maker.x + maker.w + 3 {
                for y in maker.y - 5..maker.y + maker.h + 3 {
                    tiles.entry((x, y)).or_insert_with(Vec::new).push(index);
                }
            }
        }
        let grid = ctx.scan_grid(m.x - 7, m.y - 7, m.x + m.width + 9, m.y + m.height + 9)?;
        let blocked = grid.blocked_tiles(ctx.s_margin(), None);
        let mut candidates = Vec::new();
        for ((x, y), matches) in tiles {
            let mut beacon = make(&data, BEACON, x, y, N)?.role("beacon-added");
            if !beacon.tiles().all(|t| {
                lease.contains_tile(t)
                    && !is_tile_in_boxes(t, &banned)
                    && !known.contains(&t)
                    && !blocked.contains(&t)
                    && crate::perception::scanner::is_site_free_ch(grid.at(t))
            }) || !check_power(&Layout::with_entities(vec![beacon.clone()]), &data, &poles)
                .unpowered
                .is_empty()
            {
                continue;
            }
            let targets: Vec<_> = matches
                .into_iter()
                .filter(|&i| covers(&beacon, machines[i]))
                .collect();
            if targets.is_empty() {
                continue;
            }
            beacon.modules = Some(modules.clone());
            candidates.push((beacon, targets));
        }
        let mut coverage: Vec<_> = machines
            .iter()
            .map(|maker| towers.iter().filter(|e| covers(e, maker)).count())
            .collect();
        let mut parts = Vec::new();
        while left > 0 {
            let best = candidates
                .iter()
                .enumerate()
                .filter_map(|(idx, (tower, target))| {
                    if tower.tiles().any(|tile| known.contains(&tile)) {
                        return None;
                    }
                    let gain: f64 = target
                        .iter()
                        .map(|&i| {
                            let n = coverage[i] as f64;
                            if n >= 4.0 {
                                0.0
                            } else {
                                (n + 1.0).sqrt() - n.sqrt()
                            }
                        })
                        .sum();
                    (gain > 0.0).then_some((idx, gain))
                })
                .max_by(|a, b| a.1.total_cmp(&b.1));
            let Some((index, _)) = best else {
                break;
            };
            let (tower, affected) = candidates.swap_remove(index);
            known.extend(tower.tiles());
            for index in affected {
                coverage[index] += 1;
            }
            towers.push(tower.clone());
            parts.push(tower);
            new_count += 1;
            left -= 1;
        }
        if !parts.is_empty() {
            add(
                ctx,
                &mut plan,
                m.id.as_str(),
                "beacon",
                &format!("为 {} 补建插件塔", m.id),
                parts,
            )?;
        }
    }
    if !fills.is_empty() {
        let mut fill = PlanStep::new(
            "upgrade-beacon-modules",
            "modules",
            "补齐现有插件塔的速度插件",
        );
        fill.entities = fills.len() as i64;
        for entity in &fills {
            for module in entity.list_of("mo").iter().filter_map(Json::as_str) {
                *fill.bom.entry(module.into()).or_default() += 1;
                *plan.bom.entry(module.into()).or_default() += 1;
            }
        }
        fill.params.insert("entities".into(), json!(fills));
        fill.research = tech.path_for_recipes(&modules).techs;
        plan.steps.push(fill);
    }
    if plan.steps.is_empty() {
        return Ok(json!({"nothing":true,"reason":"没有合适的插件塔加装位置或待升级插件"}));
    }
    let power_kw = new_count as f64 * BEACON_KW;
    plan.power_kw = power_kw;
    let budget = ctx.perception.power_budget(None);
    let spare = (power_capacity_w(&budget, &data, Some(&surface)) * POWER_HEADROOM
        - budget["use_w"].as_f64().unwrap_or_default())
    .max(0.0);
    if new_count > 0 && spare + 1e-6 < power_kw * 1000.0 {
        let prev = plan.steps.len();
        planning::append_power(
            ctx,
            &mut plan,
            (power_kw - spare / 1000.0) / 1000.0,
            spec["power"].as_str().unwrap_or("steam"),
            spec["build_mode"].as_str().and_then(BuildMode::parse),
        )?;
        let added = plan.steps.len() - prev;
        plan.steps.rotate_right(added);
    }
    plan.steps
        .last_mut()
        .unwrap()
        .params
        .insert("_recipes".into(), json!(requested));
    let all_tech: Vec<_> = plan
        .steps
        .iter()
        .flat_map(|s| s.research.iter().cloned())
        .collect();
    plan.research = tech.path_for_techs(&all_tech);
    if !plan.research.techs.is_empty() {
        let mut pending = PlanStep::new("research", "research", "排队改造所需科技");
        pending
            .params
            .insert("techs".into(), json!(plan.research.techs));
        plan.steps.insert(0, pending);
    }
    let mut preview = planning::persist(ctx, plan)?;
    preview["beacons"] = json!(new_count);
    preview["delta_power_mw"] = json!(power_kw / 1000.0);
    if apply {
        apply_plan(ctx, preview, spec, wait)
    } else {
        Ok(preview)
    }
}

fn covers(beacon: &Entity, maker: &Entity) -> bool {
    beacon.x - 3 < maker.x + maker.w
        && maker.x < beacon.x + beacon.w + 3
        && beacon.y - 3 < maker.y + maker.h
        && maker.y < beacon.y + beacon.h + 3
}

fn apply_plan(ctx: &LogisticsContext, preview: Json, spec: &Json, wait: bool) -> Result<Json> {
    let id = preview["id"].as_str().expect("persisted retrofit plan");
    let run = plan_run::run_locked(
        ctx,
        plan_run::record(ctx, id)?,
        plan_run::Options {
            mode: spec["build_mode"].as_str().and_then(BuildMode::parse),
            max_steps: 20,
            wait,
            timeout: 600.0,
        },
    )?;
    let mut result = json!({"plan":preview,"run":run});
    for key in ["ok", "in_progress", "left"] {
        if let Some(value) = result["run"].get(key).cloned() {
            result[key] = value;
        }
    }
    Ok(result)
}

pub(super) fn add(
    ctx: &LogisticsContext,
    plan: &mut Plan,
    module: &str,
    kind: &str,
    title: &str,
    entities: Vec<Entity>,
) -> Result<()> {
    let layout = Layout::with_entities(entities);
    let recipes: Vec<_> = layout
        .entities
        .iter()
        .flat_map(|e| e.recipe.iter().chain(e.modules.iter().flatten()).cloned())
        .collect();
    planning::add_layout(ctx, plan, "retrofit_additive", title, layout)?;
    let step = plan.steps.last_mut().unwrap();
    step.params.insert("_retrofit".into(), json!(kind));
    step.module_id = Some(module.into());
    step.research
        .extend(ctx.tech().path_for_recipes(&recipes).techs);
    Ok(())
}

pub(super) fn placement(
    ctx: &LogisticsContext,
    step: &PlanStep,
    label: &str,
    mode: &str,
) -> Result<Proposal> {
    placement_inner(ctx, step, label, mode, false)
}

/// Validate a retrofit without changing world terrain (preview responses).
pub(super) fn placement_preview(
    ctx: &LogisticsContext,
    step: &PlanStep,
    label: &str,
    mode: &str,
) -> Result<Proposal> {
    placement_inner(ctx, step, label, mode, true)
}

fn placement_inner(
    ctx: &LogisticsContext,
    step: &PlanStep,
    label: &str,
    mode: &str,
    preview: bool,
) -> Result<Proposal> {
    let id = step
        .module_id
        .as_deref()
        .ok_or_else(|| Error::Command("改造目标产线缺失".into()))?;
    let data = ctx.data();
    let mut bus = BusManager::new(
        ctx.bus_state(None)
            .ok_or_else(|| Error::Command("总线不存在".into()))?,
        data,
    );
    let entities: Vec<Entity> = serde_json::from_value(step.params["entities"].clone())?;
    let world = bus.full_layout()?;
    let (_, banned) = ctx.zones()?;
    if entities
        .iter()
        .flat_map(Entity::tiles)
        .any(|tile| world.occupied(tile) || is_tile_in_boxes(tile, &banned))
    {
        return Err(Error::Command("加装位置已占用或进入禁建区".into()));
    }
    let retrofit_kind = step.params["_retrofit"].as_str().unwrap_or_default().to_string();
    let module = bus
        .state
        .module_mut(id)
        .ok_or_else(|| Error::Command(format!("找不到产线 {id}")))?;
    if matches!(retrofit_kind.as_str(), "gas-sink" | "gas-lane") {
        // Do not mark the terminal retrofit until connection and verified power
        // linking succeed; keep a non-terminal pending marker.
        module.info.insert(
            format!("retrofit:{retrofit_kind}:pending"),
            json!(entities.len()),
        );
        let mut x0 = i64::MAX;
        let mut y0 = i64::MAX;
        let mut x1 = i64::MIN;
        let mut y1 = i64::MIN;
        for e in &entities {
            x0 = x0.min(e.x);
            y0 = y0.min(e.y);
            x1 = x1.max(e.x + e.w);
            y1 = y1.max(e.y + e.h);
        }
        let mut info = crate::core::Map::new();
        info.insert("detached".into(), json!(true));
        info.insert("parent_module".into(), json!(id));
        info.insert(
            format!("retrofit:{retrofit_kind}:pending"),
            json!(entities.len()),
        );
        if let Some(target) = step.params.get("_gas_lane") {
            info.insert("gas_lane_target".into(), target.clone());
        }
        let detached_id = format!("{id}:{retrofit_kind}");
        bus.state.detached.retain(|m| m.id != detached_id);
        bus.state.detached.push(crate::geometry::bus_layout::ModuleRec {
            id: detached_id,
            name: format!("{retrofit_kind}:{id}"),
            kind: retrofit_kind.replace('-', "_"),
            x: x0,
            y: y0,
            width: (x1 - x0).max(1),
            height: (y1 - y0).max(1),
            entities: entities.clone(),
            ports: Vec::new(),
            external: Vec::new(),
            warnings: Vec::new(),
            info,
        });
    } else {
        module.info.insert(
            format!("retrofit:{retrofit_kind}"),
            json!(entities.len()),
        );
        module.entities.extend(entities.iter().cloned());
        for e in &entities {
            module.width = module.width.max(e.x + e.w - module.x);
            module.height = module.height.max(e.y + e.h - module.y);
        }
    }
    let proposal = Layout::with_entities(entities.clone());
    let request = json!({"surface":ctx.surface(),"mode":mode,"label":label,"atomic":true,
        "agent":ctx.settings().agent_id,"entities":ctx.to_specs(&entities)});
    let surface = ctx.surface();
    let mut pre = ctx.bridge().call("check_placement", request.clone())?;
    if pre["preflight"]["conflict"] != 0 || pre["preflight"]["exists"] != 0 {
        if !preview
            && mode == "instant"
            && pre["preflight"]["exists"] == 0
            && super::placement::can_fill_surface_water(ctx, &surface)
        {
            let mut diff = Diff { add: entities.clone(), remove: vec![] };
            if super::terrain::fill_blocking_water(ctx, label, &mut pre, &mut diff, false)? {
                pre = ctx.bridge().call("check_placement", request.clone())?;
            }
        }
        let conflicts = pre.list_of("conflicts");
        let preview_water = preview
            && pre["preflight"]["exists"] == 0
            && pre["preflight"]["self_block"] == 0
            && pre["preflight"]["player_block"] == 0
            && !conflicts.is_empty()
            && conflicts
                .iter()
                .all(|row| matches!(row["reason"].as_str(), Some("water" | "meltable")))
            && super::placement::can_fill_surface_water(ctx, &surface);
        if !preview_water && (pre["preflight"]["conflict"] != 0 || pre["preflight"]["exists"] != 0) {
            return Err(Error::Command(format!("存在施工冲突 {}", pre["conflicts"])));
        }
    }
    let mut delta = WorldTransaction::new(label);
    district::bus_delta(
        ctx,
        &bus,
        district::lease(ctx, &bus, Some(&proposal))?,
        &mut delta,
    )?;
    delta.upsert_assets = entities_to_asset_records(
        &entlikes(&entities),
        "ai",
        &ctx.active_district_id(),
        id,
        label,
        false,
    );
    Ok(Proposal {
        step: step.clone(),
        delta,
        request,
    })
}
