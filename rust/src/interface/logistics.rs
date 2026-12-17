use super::{pyval::catalog, registry::Parsed};
use crate::core::{Error, Json, JsonExt, Result};
use crate::execution::{mining, Runtime};
use crate::geometry::templates::base::{E, N, S, W};
use crate::logistics::{
    rail_direct::RailSupplier,
    rail_network::{DispatchOpts, RailNetworkManager, StationOpts},
    LogisticsContext,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Mining,
    CheckMines,
    PowerLink,
    SupplyPorts,
    RailDirect,
    RailStation,
    RailSegment,
    RailDispatch,
    Robonet,
    TrainsStatus,
    RailNetworkStatus,
}

pub(super) fn restrict_schema(tool: &mut Json) {
    let properties = &mut tool["inputSchema"]["properties"];
    let kinds = properties["kind"]["enum"].as_array_mut().unwrap();
    kinds.retain(|kind| Kind::deserialize(kind).is_ok());
    let models = &catalog().models;
    let branches = &models["PlanLogisticsArgs"]
        .variant
        .as_ref()
        .unwrap()
        .variants;
    let fields: HashSet<_> = kinds
        .iter()
        .flat_map(|k| &models[&branches[k.as_str().unwrap()]].fields)
        .map(|f| f.name.as_str())
        .collect();
    properties["spec"]["anyOf"][0]["properties"]
        .as_object_mut()
        .unwrap()
        .retain(|key, _| fields.contains(key.as_str()));
    properties["spec"]["description"] = json!("按 kind 填写对应分支的业务参数。");
    tool["description"] = json!("采矿、计划自动供料、矿场检查、直达铁路及共享铁路网络。");
}


fn robonet(rt:&Runtime,args:&Parsed)->Result<Json> {
    use crate::logistics::robonet::{GridOpts,RoboLogistics};
    use crate::world::{entities_to_asset_records,WorldTransaction};
    let ctx=&rt.logistics;
    let p=|key|args.p(key).as_i64();
    let [x0,y0,x1,y1]:[i64;4]=if args.p("area").is_null() {
        [p("x0"),p("y0"),p("x1"),p("y1")].into_iter().collect::<Option<Vec<_>>>()
            .and_then(|items|items.try_into().ok()).ok_or_else(||Error::Command("需要 area 或四个边界坐标".into()))?
    } else {serde_json::from_value(args.p("area").clone())?};
    let plan=RoboLogistics::new(ctx.clone()).plan_robonet_grid(x0,y0,x1,y1,&GridOpts {
        spacing:p("spacing").unwrap(),charging_cluster:p("charging_cluster").unwrap(),storage_chests:p("storage_chests").unwrap(),
        include_feeder:args.p("include_feeder")==true,logistic_target:p("logistic_target").unwrap(),
        construction_target:p("construction_target").unwrap(),exclude_districts:vec![ctx.active_district_id()],
    })?;
    let mut out=plan.summary;
    out["built"]=json!(false);
    if out["ok"]!=true {return Ok(out);}
    let mode=args.p("build_mode").as_str().unwrap_or_else(||ctx.perception.build_policy().0.as_str());
    let mut entities=plan.layout.entities;
    if let Some(feeder)=plan.feeder_layout { entities.extend(feeder.entities); }
    let label=format!("robonet:{x0}:{y0}:{x1}:{y1}");
    if mode == "instant" && crate::rules::surface_ctx::canonical_planet(&ctx.surface()) == "aquilo" {
        let mut check = ctx.bridge().call("check_placement", json!({
            "surface": ctx.surface(), "mode": mode, "entities": ctx.to_specs(&entities),
        }))?;
        if check["preflight"]["conflict"] != 0
            && check["preflight"]["self_block"] == 0
            && check["preflight"]["player_block"] == 0
            && !check.list_of("conflicts").is_empty()
            && check.list_of("conflicts").iter().all(|row| matches!(row["reason"].as_str(), Some("meltable" | "water")))
        {
            let mut diff = crate::geometry::bus_layout::Diff { add: entities.clone(), remove: vec![] };
            let _ = crate::execution::terrain::fill_blocking_water(ctx, &label, &mut check, &mut diff, false)?;
        }
    }
    let reply=ctx.bridge().call("build",json!({"entities":ctx.to_specs(&entities),"label":label,"mode":mode,
        "surface":ctx.surface(),"atomic":true}))?;
    out["job"]=reply["job"].clone();
    if reply["accepted"]!=true {
        out["ok"]=json!(false);
        out["reason"]=reply["reason"].clone();
        return Ok(out);
    }
    let job=reply["job"].as_i64().expect("Factorio job ID");
    let state=ctx.wait_job(job,300.0)?;
    out["state"]=state["state"].clone();
    if state["state"]=="done" {
        out["built"]=json!(true);
        let mut tx=WorldTransaction::new(&label);
        tx.upsert_assets=entities_to_asset_records(&crate::logistics::base::entlikes(&entities),"ai",
            &ctx.active_district_id(),&label,&label,false);
        crate::execution::district::store(ctx)?.commit(&tx,Some(&ctx.surface()))?;
        if out.get("feeder_kind").and_then(Json::as_str) == Some("landing_pad") {
            if let Some(items) = args.p("unload_items").as_object().filter(|m| !m.is_empty()) {
                let raw = out.get("landing_pad").and_then(Json::as_array);
                let (rx, ry) = raw
                    .and_then(|a| Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)))
                    .unwrap_or((0.0, 0.0));
                let pads_raw = ctx.bridge().call("landing_pads", json!({"surface": ctx.surface()}))?;
                let mut coords: Vec<Vec<f64>> = pads_raw
                    .list_of("pads")
                    .iter()
                    .filter_map(|p| {
                        let px = p["x"].as_f64()?;
                        let py = p["y"].as_f64()?;
                        if raw.is_some() && (px - rx).abs().max((py - ry).abs()) > 24.0 {
                            return None;
                        }
                        Some(vec![px, py])
                    })
                    .collect();
                if coords.is_empty() {
                    return Err(Error::Command("着陆台已建但找不到可下达卸货请求的实体坐标".into()));
                }
                coords.sort_by(|a, b| (a[0] - rx).abs().max((a[1] - ry).abs()).partial_cmp(&(b[0] - rx).abs().max((b[1] - ry).abs())).unwrap_or(std::cmp::Ordering::Equal));
                coords.truncate(1);
                let planet = crate::rules::surface_ctx::canonical_planet(&ctx.surface());
                let reply = ctx.bridge().call("landing_request", json!({
                    "surface": ctx.surface(),
                    "pads": coords,
                    "planet": planet,
                    "items": items,
                }))?;
                let missing = reply.list_of("pads").iter().any(|p| p["missing"] == true);
                if missing || reply.list_of("pads").is_empty() {
                    return Err(Error::Command("着陆台卸货请求未找到目标着陆台".into()));
                }
                out["landing_request"] = reply;
            }
        }
        if out["relocated_landing_pad"] == true {
            let mut req_items = serde_json::Map::new();
            let ct = p("construction_target").unwrap_or(0);
            let lt = p("logistic_target").unwrap_or(0);
            if ct > 0 { req_items.insert("construction-robot".into(), json!(ct)); }
            if lt > 0 { req_items.insert("logistic-robot".into(), json!(lt)); }
            if !req_items.is_empty() {
                if let Ok(pads_raw) = ctx.bridge().call("landing_pads", json!({"surface": ctx.surface()})) {
                    let coords: Vec<Vec<f64>> = pads_raw
                        .list_of("pads")
                        .iter()
                        .filter(|p| p["ai"] == true)
                        .filter_map(|p| Some(vec![p["x"].as_f64()?, p["y"].as_f64()?]))
                        .collect();
                    if !coords.is_empty() {
                        let planet = crate::rules::surface_ctx::canonical_planet(&ctx.surface());
                        out["landing_request"] = ctx.bridge().call("landing_request", json!({
                            "surface": ctx.surface(),
                            "pads": coords,
                            "planet": planet,
                            "items": req_items,
                        }))?;
                    }
                }
            }
        }
    } else {out["ok"]=json!(false);}
    Ok(out)
}

fn direction(name: &str) -> i64 {
    match name {
        "N" => N,
        "E" => E,
        "S" => S,
        "W" => W,
        _ => unreachable!(),
    }
}

pub(super) fn run(rt: &Runtime, args: &Parsed) -> Result<Json> {
    let kind = Kind::deserialize(args.get("kind")).map_err(|_| {
        Error::Command(format!(
            "Rust 暂未提供 plan_logistics(kind={})",
            args.get("kind")
        ))
    })?;
    let ctx = &rt.logistics;
    ctx.perception.ensure_live()?;
    let p = &args.payload;
    let mutation = matches!(
        kind,
        Kind::Mining | Kind::RailDirect | Kind::RailStation | Kind::RailSegment | Kind::RailDispatch | Kind::Robonet
    ) || (matches!(kind, Kind::CheckMines) && p["repair"] == true)
        || (matches!(kind, Kind::PowerLink) && p["dry_run"] != true);
    let _mutation_lock = if mutation {
        let store = ctx
            .store
            .as_ref()
            .ok_or_else(|| Error::Command("施工需要世界账本".into()))?;
        Some(store.lock_game_mutation(Some(&ctx.surface()))?)
    } else {
        None
    };
    let string = |key: &str| p[key].as_str().unwrap();
    let int = |key: &str| p[key].as_i64().unwrap();
    let mode = args.p("build_mode").as_str();
    let network = || RailNetworkManager::new(ctx.clone());
    let result = match kind {
        Kind::Mining => {
            let items: Vec<String> = serde_json::from_value(p["items"].clone())?;
            mining::build(
                ctx,
                &items,
                (int("x"), int("y")),
                direction(string("direction")),
                p["rate"].as_f64().unwrap(),
                mode.unwrap_or_else(|| ctx.perception.build_policy().0.as_str()),
            )
        }
        Kind::CheckMines => mining::check(ctx, p["repair"] == true, mode),
        Kind::PowerLink => crate::execution::power::link(ctx,
            mode.unwrap_or_else(|| ctx.perception.build_policy().0.as_str()),
            p["max_gap"].as_f64().unwrap(), p["dry_run"] == true, true),
        Kind::SupplyPorts => crate::execution::plan_supply::run(
            ctx,
            string("plan_id"),
            mode,
            p["run"] == true,
            !rt.agent_mode,
            600.0,
        ),
        Kind::RailDirect => crate::execution::rail_supply::run_locked(
            ctx,
            &Json::Object(p.clone()),
            mode.unwrap_or_else(|| ctx.perception.build_policy().0.as_str()),
            !rt.agent_mode,
        ),
        Kind::Robonet => robonet(rt, args),
        Kind::RailNetworkStatus => network().status(int("low_fuel_threshold")),
        Kind::RailStation => network().build_station(
            string("kind"),
            p["item"].as_str(),
            &StationOpts {
                at: p["x"].as_i64().zip(p["y"].as_i64()),
                wagons: int("wagons"),
                max_trains: int("max_trains"),
                fuel_item: string("fuel_item").into(),
                station_name: p["station_name"].as_str().map(String::from),
                build_mode: mode.map(String::from),
                ..Default::default()
            },
        ),
        Kind::RailSegment => network().build_track_block(
            string("kind"),
            (int("x"), int("y")),
            int("length"),
            direction(string("direction")),
            32,
            "big-electric-pole",
            mode,
        ),
        Kind::RailDispatch => network().dispatch_train(
            string("item"),
            &DispatchOpts {
                count: int("count"),
                wagons: p["wagons"].as_i64(),
                fuel_item: string("fuel_item").into(),
                fuel_threshold: p["fuel_threshold"].as_i64(),
                enable_refuel_interrupt: p["enable_refuel_interrupt"] == true,
                build_mode: mode.map(String::from),
                ..Default::default()
            },
        ),
        Kind::TrainsStatus => trains_status(ctx),
    };
    result.map_err(|e| {
        if e.is_named("RailNetworkError") || matches!(e, Error::Value(_)) {
            Error::Command(e.to_string())
        } else {
            e
        }
    })
}

fn trains_status(ctx: &LogisticsContext) -> Result<Json> {
    let live = ctx
        .bridge()
        .call("trains_status", json!({"surface":ctx.surface()}))?;
    let rail = RailSupplier::new(ctx.clone(), None)?;
    let mut lines = Vec::new();
    let mut pending = Vec::new();
    for r in rail.recs.values() {
        lines.push(json!({"id":r.id,"item":r.item,"is_fluid":r.is_fluid,"load":r.load_station,"unload":r.unload_station,
            "wagons":r.wagons,"length":r.length_tiles,"turns":r.turns,"signals":r.signals,"train_activated":r.train_activated}));
        if !r.train_activated {
            pending.push(
                json!({"id":r.id,"item":r.item,"is_fluid":r.is_fluid,"mode":r.pending_mode,
                                "load":r.load_station,"unload":r.unload_station,"pos":r.train_pos}),
            );
        }
    }
    Ok(
        json!({"trains":live.list_of("trains"),"stops":live.list_of("stops"),"ai_lines":lines,"pending_activation":pending}),
    )
}
