use super::{district, placement::Proposal, plan_run, planning};
use crate::core::{BuildMode, Error, Json, JsonExt, Result, Tile};
use crate::geometry::{
    bus_layout::{BusManager, ModuleRec},
    templates::base::{Entity, Layout},
};
use crate::logistics::{base::entlikes, LogisticsContext};
use crate::rules::GameData;
use crate::world::{
    entities_to_asset_records, AssetLedgerState, PlanRecord, PlanStep, WorldTransaction,
};
use serde_json::json;
use std::collections::HashSet;

pub(super) fn run_locked(ctx: &LogisticsContext, spec: &Json, wait: bool) -> Result<Json> {
    let surface = ctx.surface();
    let store = district::store(ctx)?;
    let mode = spec["build_mode"]
        .as_str()
        .and_then(BuildMode::parse)
        .unwrap_or_else(|| ctx.perception.build_policy().0);
    let apply = spec["apply"] == true;
    let target = spec["module_id"].as_str();
    let active = ctx.active_district_id();
    let snapshot = store.snapshot(Some(&surface))?;
    let mut rows = Vec::new();
    let mut steps = Vec::new();
    let bus = ctx
        .bus_state(None)
        .ok_or_else(|| Error::Command("请先初始化工业区总线".into()))?;
    let modules: Vec<_> = bus
        .modules
        .iter()
        .filter(|module| target.is_none_or(|id| id == module.id))
        .collect();
    if modules.is_empty() && target.is_some() {
        return Err(Error::Command(format!("没有产线 {}", target.unwrap())));
    }
    for module in modules {
        if module.info.get("meter").is_some_and(Json::is_object) {
            if target.is_some() {
                rows.push(json!({"id":module.id,"ok":true,"skipped":"已装过"}));
            }
            continue;
        }
        let ports: Vec<_> = module
            .ports
            .iter()
            .filter(|port| {
                port.kind == "out"
                    && port.items.len() == 1
                    && !port.external
                    && !module.external.contains(&port.name)
            })
            .collect();
        let [port] = ports.as_slice() else {
            if target.is_some() {
                rows.push(json!({"id":module.id,"ok":true,"skipped":"需要一个接总线的单产物出口"}));
            }
            continue;
        };
        let source = snapshot.plans.values().find_map(|record| {
            record
                .plan
                .steps
                .iter()
                .find(|step| {
                    step.module_id.as_deref() == Some(&module.id)
                        && step.status == "done"
                        && step.kind != "retrofit_meter"
                })
                .map(|step| (record, step))
        });
        let rate = meter_rate(module, source, &port.items[0], &ctx.data())?;
        let Some(rate) = rate else {
            if target.is_some() {
                rows.push(json!({"id":module.id,"ok":true,"skipped":"不需要出口限速"}));
            }
            continue;
        };
        let mut step = PlanStep::new(
            &format!("s{}-meter", steps.len() + 1),
            "retrofit_meter",
            &format!("给 {} 补装出口限速器", module.id),
        );
        step.module_id = Some(module.id.clone());
        step.params.insert("port".into(), json!(port.name));
        step.rate = rate;
        steps.push(step);
    }
    if !apply {
        for step in steps {
            let id = step.module_id.as_deref().unwrap();
            match placement(ctx, &step, "", mode.as_str()) {
                Ok(proposal) => rows.push(json!({"id":id,"ok":true,"dry":true,
                    "rate":proposal.step.rate,"entities":proposal.request["entities"]})),
                Err(error) if error.is_command() => {
                    rows.push(json!({"id":id,"ok":false,"reason":error.to_string()}));
                }
                Err(error) => return Err(error),
            }
        }
        return Ok(json!({"ok":rows.iter().all(|row| row["ok"] == true),"modules":rows}));
    }
    if mode == BuildMode::Ghost && !steps.is_empty() {
        return Err(Error::Command(
            "补装限速器需要实体施工，避免已通车的传送带被未建成的电路锁住".into(),
        ));
    }
    let pending = snapshot.plans.values().find(|record| {
        record.product == "retrofit:meters"
            && record.plan.district_id == active
            && record.status != "done"
    });
    let id = if let Some(record) = pending {
        if let Some(requested) = target {
            if !record
                .plan
                .steps
                .iter()
                .any(|step| step.module_id.as_deref() == Some(requested))
            {
                return Err(Error::Command(format!(
                    "请先完成已有的限速器改造计划 {}",
                    record.plan_id
                )));
            }
        }
        record.plan_id.clone()
    } else if steps.is_empty() {
        return Ok(json!({"ok":true,"modules":rows}));
    } else {
        // Check candidates before creating a plan. Placement is recomputed at
        // dispatch after each preceding change to the district.
        let mut ready = Vec::new();
        for step in steps {
            match placement(ctx, &step, "", mode.as_str()) {
                Ok(_) => ready.push(step),
                Err(error) if error.is_command() => rows.push(json!({
                    "id":step.module_id,"ok":false,"reason":error.to_string(),
                })),
                Err(error) => return Err(error),
            }
        }
        if ready.is_empty() {
            return Ok(json!({"ok":false,"modules":rows}));
        }
        let mut plan = planning::new_plan(ctx, "retrofit:meters", 0.0, &snapshot.plans);
        let id = plan.id.clone();
        plan.steps = ready;
        planning::persist(ctx, plan)?;
        id
    };
    let record = plan_run::record(ctx, &id)?;
    let execution = plan_run::run_locked(
        ctx,
        record,
        plan_run::Options {
            mode: Some(mode),
            max_steps: usize::MAX,
            wait,
            timeout: 600.0,
        },
    )?;
    let plan = plan_run::record(ctx, &id)?.plan;
    for step in &plan.steps {
        let status = step.status.as_str();
        rows.push(
            json!({"id":step.module_id,"ok":status != "failed","rate":step.rate,
            "state":status,"job":step.job,"reason":step.note}),
        );
    }
    let mut response = execution;
    response["ok"] = json!(response["ok"] != false && rows.iter().all(|row| row["ok"] == true));
    response["modules"] = json!(rows);
    Ok(response)
}

fn meter_rate(
    module: &ModuleRec,
    source: Option<(&PlanRecord, &PlanStep)>,
    item: &str,
    data: &GameData,
) -> Result<Option<f64>> {
    let Some((record, step)) = source else {
        return Ok(module
            .info
            .get("meter_rate")
            .and_then(Json::as_f64)
            .filter(|rate| *rate > 0.0));
    };
    if let Some(rate) = step
        .params
        .get("_meter_rate")
        .and_then(Json::as_f64)
        .filter(|rate| *rate > 0.0)
    {
        return Ok(Some(rate));
    }
    let output = |step: &PlanStep| step.outputs.get(item).copied().unwrap_or(step.rate);
    if module.info.get("to_end") == Some(&json!(true))
        || step.params.get("_to_end") == Some(&json!(true))
    {
        let total: f64 = record
            .plan
            .steps
            .iter()
            .filter(|step| {
                step.item.as_deref() == Some(item)
                    && step.params.get("_to_end") == Some(&json!(true))
            })
            .map(output)
            .sum();
        return Ok(Some(if total > 0.0 && record.product == item {
            record.rate * output(step) / total
        } else {
            output(step)
        })
        .filter(|rate| *rate > 0.0));
    }
    let booked = output(step);
    if booked <= 0.0 || step.inputs.is_empty() {
        return Ok(None);
    }
    let beacons: Vec<_> = module
        .entities
        .iter()
        .filter(|e| e.name == "beacon")
        .collect();
    let mut capacity = 0.0;
    for e in &module.entities {
        let Some(machine) = data.machine_of(&e.name) else {
            continue;
        };
        let Some(recipe) = e.recipe.as_deref().or(e.smelts.as_deref()) else {
            continue;
        };
        let Some(recipe_data) = data.recipes.get(recipe) else {
            continue;
        };
        let nearby: Vec<_> = beacons
            .iter()
            .filter(|b| {
                let (x, y) = b.center();
                (e.x as f64) < x + 4.5
                    && (e.x + e.w) as f64 > x - 4.5
                    && (e.y as f64) < y + 4.5
                    && (e.y + e.h) as f64 > y - 4.5
            })
            .map(|b| b.modules.clone().unwrap_or_default())
            .collect();
        let effect = data.effect(
            e.modules.as_deref().unwrap_or_default(),
            Some(&e.name),
            Some(recipe),
            &[],
            Some(&nearby),
            nearby.len(),
        )?;
        capacity += data
            .net_product_rate(
                recipe_data,
                item,
                effect.productivity,
                machine.speed * effect.speed_mult(),
            )
            .max(0.0);
    }
    Ok((capacity > booked * 1.25).then_some(booked * 1.1))
}

// Supply routes are not part of BusManager's module layout. An existing
// matching pole is reported as "exists" without a conflict index, so it
// cannot be discovered by retrying only the indexed preflight conflicts.
fn occupied_tiles(ledger: &AssetLedgerState) -> HashSet<Tile> {
    ledger
        .assets
        .values()
        .flat_map(|asset| asset.tiles())
        .collect()
}

fn reserve_blocked(extra: &mut HashSet<Tile>, added: &[Entity], check: &Json) -> bool {
    let before = extra.len();
    let conflicts = check.list_of("conflicts").iter().map(|v| &v["i"]);
    for index in conflicts.chain(check.list_of("exists_indices")) {
        if let Some(i) = index.as_u64().and_then(|n| n.checked_sub(1)) {
            if let Some(entity) = added.get(i as usize) {
                extra.extend(entity.tiles());
            }
        }
    }
    extra.len() > before
}

pub(super) fn placement(
    ctx: &LogisticsContext,
    step: &PlanStep,
    label: &str,
    mode: &str,
) -> Result<Proposal> {
    if mode == "ghost" && !label.is_empty() {
        return Err(Error::Command(
            "给正在运行的传送带补装限速器需要实体施工".into(),
        ));
    }
    let id = step
        .module_id
        .as_deref()
        .ok_or_else(|| Error::Command("限速计划缺少产线".into()))?;
    let surface = ctx.surface();
    let store = district::store(ctx)?;
    let data = ctx.data();
    let state = ctx
        .bus_state(None)
        .ok_or_else(|| Error::Command("请先初始化工业区总线".into()))?;
    let mut bus = BusManager::new(state, data);
    let index = bus
        .state
        .modules
        .iter()
        .position(|module| module.id == id)
        .ok_or_else(|| Error::Command(format!("没有产线 {id}")))?;
    let module = &bus.state.modules[index];
    let port = module
        .ports
        .iter()
        .find(|port| step.params["port"] == port.name)
        .ok_or_else(|| Error::Command(format!("{id} 缺少原出口")))?;
    let snapshot = store.snapshot(Some(&surface))?;
    let mut extra = occupied_tiles(&snapshot.assets);
    for _ in 0..4 {
        let mut trial = bus.state.clone();
        if let Some(warning) =
            bus.add_meter(&mut trial, index, port, Some(&extra), Some(step.rate))?
        {
            return Err(Error::Command(warning));
        }
        let target = &trial.modules[index];
        let added = &target.entities[module.entities.len()..];
        let meter = added
            .first()
            .and_then(|e| e.meter.as_ref())
            .ok_or_else(|| Error::Command(format!("{id} 没有可接入的出料传送带")))?;
        let center = meter.belt;
        let belt = ctx.bridge().call("inspect_entities", json!({
            "surface":surface,"area":[[center.0 - 0.25,center.1 - 0.25],[center.0 + 0.25,center.1 + 0.25]],
            "types":["transport-belt"],"ai_only":true,
        }))?;
        if !belt
            .list_of("entities")
            .iter()
            .any(|row| row["x"].as_f64() == Some(center.0) && row["y"].as_f64() == Some(center.1))
        {
            return Err(Error::Command(format!(
                "{id} 的出口传送带不存在或不归 AI 所有"
            )));
        }
        let rate = target.info["meter"]["rate"].as_f64().unwrap();
        let request = json!({"entities":ctx.to_specs(added),"surface":surface,
            "mode":mode,"label":label,"atomic":true});
        let mut check = request.clone();
        check["report_exists"] = json!(true);
        let preflight = ctx.bridge().call("check_placement", check)?;
        if preflight["preflight"]["conflict"] != 0 || preflight["preflight"]["exists"] != 0 {
            if !reserve_blocked(&mut extra, added, &preflight) {
                return Err(Error::Command(format!("{id} 的限速器位置已被占用")));
            }
            continue;
        }
        let entities = added.to_vec();
        if !bus.validate(&trial).ok() {
            return Err(Error::Command(format!(
                "{id} 安装限速器后的总线布局校验失败"
            )));
        }
        let mut updated = snapshot.flow.clone();
        let mut delta = WorldTransaction::new(label);
        for contract in updated.contracts.values_mut().filter(|contract| {
            contract.direction == "supply"
                && contract.producer_module == id
                && contract.district_id == ctx.active_district_id()
        }) {
            contract.contract_rate = rate.min(contract.machine_capacity);
            contract.meter_enforced = true;
            delta.upsert_contracts.push(contract.clone());
        }
        crate::world::ledgers::FlowLedger::new(&updated).assert_contracts_balanced(None, 1e-3)?;
        bus.state = trial;
        let area = Layout::with_entities(entities.clone());
        district::bus_delta(
            ctx,
            &bus,
            district::lease(ctx, &bus, Some(&area))?,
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
        let mut completed = step.clone();
        completed.rate = rate;
        completed.entities = entities.len() as i64;
        return Ok(Proposal {
            step: completed,
            delta,
            request,
        });
    }
    Err(Error::Command(format!("{id} 周围没有可施工的限速器位置")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::templates::{base::make, meter::place_meter};
    use crate::rules::gamedata::bundled_space_age;

    #[test]
    fn untracked_matching_pole_blocks_only_its_own_candidate() {
        let data = bundled_space_age();
        let added = [
            make(&data, "decider-combinator", 3, 4, 0).unwrap(),
            make(&data, "small-electric-pole", 5, 8, 0).unwrap(),
        ];
        let mut extra = HashSet::new();
        let check = json!({"preflight":{"exists":1,"conflict":0},"exists_indices":[2]});
        assert!(reserve_blocked(&mut extra, &added, &check));
        assert_eq!(extra, HashSet::from([(5, 8)]));
        assert!(!reserve_blocked(&mut extra, &added, &check));
        let both = json!({"exists_indices":[2],"conflicts":[{"i":1}]});
        assert!(reserve_blocked(&mut extra, &added, &both));
        assert_eq!(extra.len(), 3);
        assert!(added[0].tiles().all(|t| extra.contains(&t)));
    }

    #[test]
    fn retrofit_avoids_supply_pole_even_without_conflict_index() {
        let data = bundled_space_age();
        let pole = "small-electric-pole";
        let poles = [make(&data, pole, -241, 99, 0).unwrap()];
        let mut ledger = AssetLedgerState::default();
        for (x, y, name) in [
            (-245, 100, pole),
            (-245, 97, "transport-belt"),
            (-244, 97, "underground-belt"),
            (-243, 97, pole),
        ] {
            let id = format!("{x}:{y}");
            ledger.assets.insert(
                id.clone(),
                serde_json::from_value(json!({
                    "asset_id":id,"name":name,"x":x,"y":y,"module_id":"copper:in_a"
                }))
                .unwrap(),
            );
        }
        let mut occupied = occupied_tiles(&ledger);
        assert!(occupied.contains(&(-245, 100)));
        // The left side of the smelter is three tiles wide. The two
        // combinators fit below the crossing and need an extra pole.
        occupied.extend([(-244, 98), (-243, 98)]);
        let fit = |occ: &HashSet<Tile>| {
            place_meter(
                &data,
                occ,
                &poles,
                (-237, 96),
                "copper-plate",
                0.0733,
                (-245, 97, -242, 101),
                pole,
            )
            .unwrap()
            .unwrap()
        };
        let placed = fit(&occupied);
        assert!(placed
            .iter()
            .all(|e| e.tiles().all(|p| !occupied.contains(&p))));
        assert!(placed
            .iter()
            .any(|e| e.name == pole && (e.x, e.y) == (-245, 98)));
        occupied.remove(&(-245, 100));
        assert!(fit(&occupied)
            .iter()
            .any(|e| e.name == pole && (e.x, e.y) == (-245, 100)));
    }
}
