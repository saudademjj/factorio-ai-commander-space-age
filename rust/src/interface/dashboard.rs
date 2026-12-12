use crate::core::utils::{py_round, py_round0, truthy};
use crate::core::{BoxI, Json, JsonExt, Map, Result};
use crate::execution::{lane_selection, Runtime};
use crate::geometry::bus_layout::BusState;
use crate::geometry::upgrade_math::{power_capacity_w, POWER_HEADROOM};
use crate::rules::gamedata::GameData;
use crate::world::{Plan, WorldSnapshot};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn short(item: &str) -> &str {
    match item {
        "iron-plate" => "fe",
        "copper-plate" => "cu",
        "steel-plate" => "steel",
        "stone-brick" => "brick",
        "iron-gear-wheel" => "gear",
        "electronic-circuit" => "gc",
        "advanced-circuit" => "rc",
        "processing-unit" => "bc",
        "copper-cable" => "cable",
        "automation-science-pack" => "red",
        "logistic-science-pack" => "green",
        "military-science-pack" => "mil",
        "chemical-science-pack" => "blue",
        "production-science-pack" => "purple",
        "utility-science-pack" => "yellow",
        "space-science-pack" => "space",
        "metallurgic-science-pack" => "meta",
        "electromagnetic-science-pack" => "em",
        "agricultural-science-pack" => "agri",
        "cryogenic-science-pack" => "cryo",
        "promethium-science-pack" => "prom",
        "tungsten-plate" => "W",
        "tungsten-carbide" => "WC",
        "holmium-plate" => "Ho",
        "tungsten-ore" => "W-ore",
        "holmium-ore" => "Ho-ore",
        "calcite" => "calc",
        "superconductor" => "sc",
        "supercapacitor" => "scap",
        "bioflux" => "bf",
        "carbon-fiber" => "cf",
        "lithium-plate" => "Li",
        "quantum-processor" => "qp",
        "spoilage" => "spoil",
        "nutrients" => "nut",
        "biter-egg" => "b-egg",
        "pentapod-egg" => "p-egg",
        "plastic-bar" => "plastic",
        "iron-ore" => "fe-ore",
        "copper-ore" => "cu-ore",
        "transport-belt" => "belt",
        "turbo-transport-belt" => "t-belt",
        "inserter" => "ins",
        "stack-inserter" => "s-ins",
        "foundry" => "fnd",
        "electromagnetic-plant" => "emp",
        "biochamber" => "bio",
        "cryogenic-plant" => "cryo-p",
        "big-mining-drill" => "bmd",
        "agricultural-tower" => "ag",
        "tesla-turret" => "tesla",
        "rocket-turret" => "rkt-t",
        "railgun-turret" => "rg-t",
        "heating-tower" => "ht",
        "fusion-reactor" => "f-rx",
        "fusion-generator" => "f-gen",
        "lightning-collector" => "l-col",
        "space-platform-foundation" => "spf",
        "ice-platform" => "ice-p",
        "foundation" => "found",
        _ => item,
    }
}
fn at(x: &Json, k: &str, f: f64) -> f64 {
    x[k].as_f64().unwrap_or(f)
}
fn tokens(x: &Json) -> usize {
    let s = x.to_string();
    let n = s.bytes().filter(u8::is_ascii).count();
    n.div_ceil(3) + (s.chars().count() - n) * 2
}
fn fit(mut o: Json, budget: usize) -> Json {
    for (k, a) in [
        ("prod", 0),
        ("ag", 1),
        ("bus", 2),
        ("jobs", 0),
        ("plans", 1),
        ("res", 3),
        ("prod", 4),
        ("bus", 5),
        ("jobs", 1),
        ("ag", 4),
        ("plans", 4),
        ("ev", 6),
        ("jobs", 4),
        ("bus", 4),
    ] {
        if tokens(&o) <= budget {
            break;
        }
        let Some(v) = o.as_object_mut().unwrap().get_mut(k) else {
            continue;
        };
        let trim = match a {
            0 | 1 => {
                if let Some(xs) = v.as_array_mut().filter(|xs| xs.len() > 1) {
                    xs.truncate(if a == 0 { xs.len() / 2 } else { 1 });
                    true
                } else if let Some(m) = v.as_object_mut().filter(|m| a == 0 && m.len() > 1) {
                    let n = m.len() / 2;
                    *m = std::mem::take(m).into_iter().take(n).collect();
                    true
                } else {
                    false
                }
            }
            2 => {
                if let Some(xs) = v["lanes"].as_array_mut().filter(|xs| xs.len() > 2) {
                    xs.truncate(xs.len() / 2);
                    true
                } else {
                    false
                }
            }
            3 => {
                if let Some(xs) = v.get_mut("q").and_then(Json::as_array_mut) {
                    xs.truncate(1);
                }
                false
            }
            4 => {
                o.as_object_mut().unwrap().shift_remove(k);
                true
            }
            5 => {
                v["lanes"] = json!(v["lanes"].as_array().map_or(0, Vec::len));
                true
            }
            6 => {
                if let Some(m) = v.as_object_mut() {
                    m.shift_remove("wake");
                }
                false
            }
            _ => unreachable!(),
        };
        if trim {
            o["trim"] = json!(1);
        }
    }
    for keys in [&["t", "surf", "res", "lab", "pwr", "ev"][..], &["t", "surf"][..]] {
        if tokens(&o) <= budget {
            break;
        }
        let mut m: Map = keys
            .iter()
            .filter_map(|&k| o.get(k).map(|v| (k.into(), v.clone())))
            .collect();
        m.insert("trim".into(), json!(1));
        o = Json::Object(m);
    }
    o
}

fn id_key(id: &str) -> (usize, String, &str) {
    let digits: String = id.chars().filter(char::is_ascii_digit).collect();
    let n = digits.trim_start_matches('0');
    (n.len(), n.to_owned(), id)
}
fn plan_rows(mut all: Vec<&Plan>) -> Vec<Json> {
    all.sort_by(|a, b| id_key(&a.id).cmp(&id_key(&b.id)));
    let mut rows: Vec<_> = all
        .iter()
        .copied()
        .rev()
        .filter(|p| {
            p.steps
                .iter()
                .any(|s| !matches!(s.status.as_str(), "done" | "submitted" | "skipped"))
        })
        .take(5)
        .collect();
    if rows.len() < 3 {
        let extra: Vec<_> = all
            .into_iter()
            .rev()
            .filter(|p| !rows.iter().any(|q| q.id == p.id))
            .take(3 - rows.len())
            .collect();
        rows.extend(extra);
    }
    rows.sort_by(|a, b| id_key(&a.id).cmp(&id_key(&b.id)));
    rows.into_iter()
        .map(|p| {
            let done = p
                .steps
                .iter()
                .filter(|s| matches!(s.status.as_str(), "done" | "submitted"))
                .count();
            let next = p
                .steps
                .iter()
                .find(|s| matches!(s.status.as_str(), "pending" | "waiting_research"))
                .map(|s| &s.id);
            json!([
                p.id,
                short(&p.product),
                format!("{done}/{}", p.steps.len()),
                next
            ])
        })
        .collect()
}

fn lab_areas(snapshot: &WorldSnapshot) -> Vec<Json> {
    let mut groups = BTreeMap::new();
    for asset in snapshot.assets.assets.values().filter(|a| {
        a.owner == "ai" && matches!(a.name.as_str(), "lab" | "biolab") && !a.module_id.is_empty()
    }) {
        let b = BoxI::new(asset.x, asset.y, asset.x + asset.w, asset.y + asset.h);
        let (bounds, count) = groups
            .entry((asset.district_id.as_str(), asset.module_id.as_str()))
            .or_insert((b, 0));
        *bounds = BoxI::new(bounds.x0.min(b.x0), bounds.y0.min(b.y0),
            bounds.x1.max(b.x1), bounds.y1.max(b.y1));
        *count += 1;
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|(_, (_, count))| std::cmp::Reverse(*count));
    groups.into_iter().take(16).map(|((district, module), (b, _))| {
        let plan = module.split_once(':').map(|(id, _)| id).filter(|id| {
            snapshot.plans.get(*id).is_some_and(|record| record.status != "abandoned")
        });
        json!({"district":district,"plan":plan,"area":[[b.x0,b.y0],[b.x1,b.y1]]})
    }).collect()
}

fn lab_summary(rows: &[Json]) -> Option<Json> {
    let ready: u64 = rows.iter().filter_map(|row| row["ready"].as_u64()).sum();
    if ready > 0 {
        return Some(json!({"labs_with_all_packs":ready}));
    }
    let mut groups: Vec<_> = rows.iter().filter_map(|row| {
        let missing = row["missing"].as_object().filter(|packs| !packs.is_empty())?;
        Some((row, missing))
    }).collect();
    groups.sort_by_key(|(row, missing)| {
        let stocked = missing.keys().map(|item| rows.iter().map(|other| {
            other["count"].as_u64().unwrap_or(0)
                .saturating_sub(other["missing"][item.as_str()].as_u64().unwrap_or(0))
        }).sum::<u64>()).min().unwrap_or(0);
        (missing.len(), row["plan"].is_null(), std::cmp::Reverse(stocked),
            std::cmp::Reverse(row["count"].as_u64().unwrap_or(0)))
    });
    let (&(best, missing), others) = groups.split_first()?;
    let group = |row: &Json, packs: &Map| {
        let packs: Map = packs.iter().map(|(name, count)| (short(name).into(), count.clone())).collect();
        json!({"district":row["district"],"count":row["count"],"missing":packs,
            "supply_ports_plan":row["plan"]})
    };
    let mut summary = group(best, missing);
    if let Some(plan) = best["plan"].as_str() {
        summary["fix"] = json!(format!("plan_logistics(kind='supply_ports', spec={{'plan_id':'{plan}'}})"));
    }
    let alternatives: Vec<_> = others.iter()
        .filter(|(row, packs)| !row["plan"].is_null() && packs.len() == missing.len()
            && packs.keys().any(|item| !missing.contains_key(item)))
        .take(2).map(|(row, packs)| group(row, packs)).collect();
    if !alternatives.is_empty() {
        summary["alternatives"] = json!(alternatives);
    }
    Some(summary)
}

fn lab_supply_gaps(st: &Json, snapshot: &WorldSnapshot) -> Vec<Json> {
    let groups = st.list_of("lab_supply");
    let Some(missing) = groups.first().and_then(|row| row["missing"].as_object()) else {
        return vec![];
    };
    missing.keys().filter(|item| {
        st["production"][item.as_str()]["made"].as_f64() == Some(0.0)
            && groups.iter().all(|row| {
                row["count"].as_u64().is_some_and(|count| count > 0
                    && row["missing"][item.as_str()].as_u64() == Some(count))
            })
    }).take(3).map(|item| {
        let sources: Vec<_> = snapshot.plans.values().filter(|record| {
            record.status != "abandoned" && record.plan.steps.iter().any(|step| {
                step.status == "done"
                    && matches!(step.kind.as_str(), "module" | "detached_factory")
                    && step.item.as_deref() == Some(item.as_str())
            })
        }).take(3).map(|record| {
            json!({"plan":record.plan_id,"district":record.plan.district_id})
        }).collect();
        json!({"pack":item,"recent_made":0,"recorded_producers":sources})
    }).collect()
}

/// Ore and coal inlets of finished plan steps that no supply route feeds and no pending
/// mining step is about to: the machines behind them stand idle until `supply_ports` runs.
/// Rows are `[plan, step, port, items]`.
fn unfed_inlets(snapshot: &WorldSnapshot, raw: &BTreeSet<String>) -> Vec<Json> {
    let mut out = Vec::new();
    for record in snapshot.plans.values().filter(|r| r.status != "abandoned") {
        let plan = &record.plan;
        let supplied: HashSet<&str> = snapshot.district_data
            .get(&format!("_logistics_supply:{}", plan.district_id))
            .and_then(Json::as_object)
            .map(|recs| recs.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let mining_status = |step_id: &str, port: &str| plan.steps.iter().find(|s| {
            s.kind == "mining"
                && s.params.get("for").and_then(Json::as_str) == Some(step_id)
                && s.params.get("ports").and_then(Json::as_array)
                    .is_some_and(|ports| ports.iter().any(|p| p.as_str() == Some(port)))
        }).map(|s| s.status.as_str());
        for step in plan.steps.iter().filter(|s| matches!(s.status.as_str(), "done" | "submitted")) {
            let Some(ports) = step.params.get("_ports").and_then(Json::as_array) else { continue };
            for entry in ports {
                let (Some(port), Some(items)) = (entry["port"].as_str(), entry["items"].as_array()) else { continue };
                let names: Vec<&str> = items.iter().filter_map(Json::as_str).collect();
                if names.is_empty() || names.len() != items.len() || !names.iter().all(|i| raw.contains(*i))
                    || entry["at"].is_null()
                {
                    continue;
                }
                let sid = format!("{}:{}:{port}", plan.id, step.id);
                let pending = mining_status(&step.id, port).is_some_and(|st| st != "failed" && st != "done");
                if supplied.contains(sid.as_str()) || pending {
                    continue;
                }
                out.push(json!([record.plan_id, step.id, port, names.join("+")]));
            }
        }
    }
    out
}

fn compress(st: Json, bus: Option<&BusState>, ev: Json, plans: Vec<Json>, budget: usize) -> Json {
    let minutes = st["tick"].as_i64().unwrap_or(0).div_euclid(3600);
    let mut o = json!({"t":format!("{}h{:02}",minutes.div_euclid(60),minutes.rem_euclid(60))});
    let surface = st["surface"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("nauvis");
    if surface != "nauvis" {
        o["surf"] = json!(surface);
    }
    if !st["players"].is_null() {
        o["pl"] = st["players"].clone();
    }
    let rs = &st["research"];
    if let Some(mut labs) = lab_summary(st.list_of("lab_supply")) {
        let gaps = st.list_of("lab_supply_gaps");
        if !gaps.is_empty() {
            labs["supply_gaps"] = json!(gaps);
            if let Some(missing) = labs["missing"].as_object() {
                if missing.keys().all(|pack| gaps.iter().any(|gap| {
                    gap["pack"].as_str().is_some_and(|item| short(item) == pack.as_str())
                })) {
                    labs.as_object_mut().unwrap().shift_remove("fix");
                }
            }
        }
        o["lab"] = labs;
    }
    let mut r = Map::new();
    if truthy(&rs["current"]) {
        r.insert("cur".into(), rs["current"].clone());
        if let Some(p) = rs["progress"].as_f64() {
            r.insert("pct".into(), json!(py_round0(p * 100.0)));
        }
    }
    let q = rs.list_of("queue");
    if !q.is_empty() {
        r.insert("q".into(), json!(&q[..q.len().min(3)]));
    }
    if !rs["researched"].is_null() {
        r.insert("n".into(), rs["researched"].clone());
    }
    o["res"] = if r.is_empty() {
        json!("idle")
    } else {
        Json::Object(r)
    };
    let pw = &st["power"];
    let nets = pw.list_of("networks");
    o["pwr"] = if nets.is_empty() {
        json!("none")
    } else {
        let mut row = json!({"sat":py_round0(at(pw,"satisfaction",1.0)*100.0),
        "nets":nets.len(),"low":nets.iter().filter(|n|at(n,"satisfaction",1.0)<0.85).count()});
        if let Some(n) = pw["boilers_no_fuel"].as_i64().filter(|n| *n > 0) {
            row["nofuel"] = json!(n);
            let at = &pw["boilers_no_fuel_at"];
            if let (Some(x), Some(y)) = (at["x"].as_f64(), at["y"].as_f64()) {
                row["nofuel_at"] = json!([x.floor() as i64, y.floor() as i64]);
            }
        }
        row
    };
    let jobs = st.list_of("jobs");
    if !jobs.is_empty() {
        o["jobs"] = json!(jobs[jobs.len().saturating_sub(6)..]
            .iter()
            .map(|j| {
                let c = &j["counts"];
                let done = c["done"].as_i64().unwrap_or(0) + c["exists"].as_i64().unwrap_or(0);
                let total = j["total"].as_i64().unwrap_or(0);
                let mut row = vec![
                    j["id"].clone(),
                    j["state"].clone(),
                    json!(format!("{done}/{total}")),
                ];
                if let Some(m) = j["missing"].as_object().filter(|m| !m.is_empty()) {
                    let mut items: Vec<_> = m.iter().collect();
                    items.sort_by_key(|(_, v)| std::cmp::Reverse(v.as_i64().unwrap_or(0)));
                    row.push(Json::Object(
                        items
                            .into_iter()
                            .take(3)
                            .map(|(k, v)| (short(k).into(), v.clone()))
                            .collect(),
                    ));
                }
                row
            })
            .collect::<Vec<_>>());
    }
    if truthy(&ev) {
        o["ev"] = json!({"n":ev["pending"].as_i64().unwrap_or(0)});
        let w = ev.list_of("wake");
        if !w.is_empty() {
            o["ev"]["wake"] = json!(&w[..w.len().min(4)]);
        }
    }
    if !plans.is_empty() {
        o["plans"] = json!(plans);
    }
    if let Some(b) = bus {
        let rows: Vec<_> = b
            .lanes
            .iter()
            .map(|l| {
                let mut row = vec![
                    json!(short(&l.item)),
                    json!(py_round(l.supply, 1)),
                    json!(py_round(l.demand, 1)),
                ];
                let id = format!("lane{}", l.index);
                if let Some(s) = st.list_of("belts").iter().rfind(|x| x["id"] == id) {
                    row.push(json!(py_round0(at(s, "saturation", 0.0) * 100.0)));
                }
                row
            })
            .collect();
        let next = b
            .modules
            .iter()
            .map(|m| m.x + m.width)
            .max()
            .unwrap_or(b.x0)
            + b.slot_gap;
        o["bus"] = json!({"o":[b.x0,b.b],"lanes":rows,"slots":b.modules.len(),"next_x":next});
    }
    if let Some(p) = st["production"].as_object().filter(|p| !p.is_empty()) {
        o["prod"] = Json::Object(
            p.iter()
                .filter(|(_, v)| v.is_object())
                .map(|(k, v)| {
                    (
                        short(k).into(),
                        json!([py_round0(at(v, "made", 0.0)), py_round0(at(v, "used", 0.0))]),
                    )
                })
                .collect(),
        );
    }
    let agents = st.list_of("agents");
    if !agents.is_empty() {
        o["ag"] = json!(agents
            .iter()
            .take(3)
            .map(|a| {
                let p = &a["pos"];
                let mut row = vec![
                    a["id"].clone(),
                    a["state"].clone(),
                    a["task"].clone(),
                    json!([py_round0(at(p, "x", 0.0)), py_round0(at(p, "y", 0.0))]),
                ];
                if let Some(h) = a["health"].as_f64().filter(|&h| h < 1.0) {
                    row.push(json!(py_round0(h * 100.0)));
                }
                if let Some(s) = a["surface"]
                    .as_str()
                    .filter(|s| !s.is_empty() && *s != surface)
                {
                    row.push(json!(s));
                }
                row
            })
            .collect::<Vec<_>>());
    }
    fit(o, budget)
}

/// Bus modules whose output lanes no module of this district takes from: no tap on the lane
/// and no keyed consumer. A plan's product lane is carried to the bus end (`to_end`) whether
/// or not anything picks it up there, so that alone does not count. Returns (id, products, box).
fn unconsumed_modules(bus: &BusState) -> Vec<(String, Vec<String>, [i64; 4])> {
    let consumed = |lane: i64| {
        bus.taps.iter().any(|t| t.lane == lane) || bus.lanes.iter().any(|l| l.index == lane && l.has_key())
    };
    let mut out = Vec::new();
    for m in &bus.modules {
        let fed: Vec<&crate::geometry::bus_layout::FeedRec> = bus.feeds.iter().filter(|f| f.module == m.id).collect();
        if fed.is_empty() || fed.iter().any(|f| consumed(f.lane)) {
            continue;
        }
        let mut items: Vec<String> = fed.iter()
            .filter_map(|f| bus.lanes.iter().find(|l| l.index == f.lane).map(|l| l.item.clone()))
            .collect();
        items.sort();
        items.dedup();
        out.push((m.id.clone(), items, [m.x, m.y, m.x + m.width, m.y + m.height]));
    }
    out
}

/// Of the unconsumed modules, the ones the game shows standing still with full outputs:
/// rows of [module, products, percent of capacity blocked].
fn blocked_modules(ctx: &crate::logistics::LogisticsContext, surface: &str, bus: &BusState) -> Vec<Json> {
    let idle = unconsumed_modules(bus);
    if idle.is_empty() {
        return vec![];
    }
    let boxes: Vec<_> = idle.iter().map(|(_, _, b)| json!(b)).collect();
    let Ok(flow) = ctx.bridge().call("machine_flow", json!({"surface": surface, "boxes": boxes})) else {
        return vec![];
    };
    blocked_rows(&idle, &flow).into_iter().take(6).collect()
}

fn blocked_rows(idle: &[(String, Vec<String>, [i64; 4])], flow: &Json) -> Vec<Json> {
    let boxes = flow.list_of("boxes");
    let mut rows = Vec::new();
    for (i, (id, items, _)) in idle.iter().enumerate() {
        let Some(per_item) = boxes.get(i).and_then(Json::as_object) else { continue };
        let (cap, blocked) = per_item.values().fold((0.0, 0.0), |(c, b), v| {
            (c + v["cap"].as_f64().unwrap_or_default(), b + v["b"].as_f64().unwrap_or_default())
        });
        if cap > 0.0 && blocked / cap >= 0.9 {
            rows.push(json!([id, items.join("+"), py_round0(blocked / cap * 100.0)]));
        }
    }
    rows
}

/// The power budget walks every consumer (about 0.4 s on a large base), so the dashboard
/// reuses one reading for a short while.
fn cached_power_budget(ctx: &crate::logistics::LogisticsContext, surface: &str) -> Json {
    static CACHE: Mutex<Option<(Instant, String, Json)>> = Mutex::new(None);
    const TTL: Duration = Duration::from_secs(30);
    let mut cache = CACHE.lock().unwrap();
    if let Some((at, surf, budget)) = cache.as_ref() {
        if surf == surface && at.elapsed() < TTL {
            return budget.clone();
        }
    }
    let budget = ctx.perception.power_budget(Some(surface));
    // A failed reading is not kept, so the next dashboard asks again.
    if budget.as_object().is_some_and(|b| !b.is_empty()) {
        *cache = Some((Instant::now(), surface.to_string(), budget.clone()));
    }
    budget
}

/// Spare power in MW (the planner's own headroom rule) and, when it is nearly gone or
/// boilers have run dry, what to do about it. None when the budget has no generators.
fn power_hint(pwr: &Json, budget: &Json, data: &GameData, surface: &str) -> Option<(f64, Option<String>)> {
    let cap = power_capacity_w(budget, data, Some(surface));
    if cap <= 0.0 {
        return None;
    }
    let spare = (cap * POWER_HEADROOM - budget["use_w"].as_f64().unwrap_or_default()) / 1e6;
    let spare = py_round(spare, 1);
    let nofuel = pwr["nofuel"].as_i64().unwrap_or(0);
    let mut parts = Vec::new();
    if nofuel > 0 {
        let at = pwr["nofuel_at"].as_array()
            .map(|p| format!("（如 ({}, {})）", p[0], p[1]))
            .unwrap_or_default();
        parts.push(format!(
            "{nofuel} 台锅炉没有燃料{at}：先 plan_logistics(kind='check_mines', spec={{'repair': true}}) 重开挖空的矿；\
             开局电站这类不在补给记录里的锅炉，用 plan_logistics(kind='mining', spec={{'items': ['coal'], 'x': 锅炉煤带起点 x, 'y': 起点 y, 'rate': 每台 0.45/s}}) 拉新煤线"
        ));
    }
    if spare < 1.0 {
        let short = if spare < 0.0 {
            format!("满载用电比发电能力多 {} MW", -spare)
        } else {
            format!("电力余量只剩 {spare} MW")
        };
        let target = (-spare + 0.2 * cap / 1e6).max(10.0).ceil();
        parts.push(format!(
            "{short}，新产线会被迫用燃料炉、机器一齐开工时会缺电：先 plan_factory(goal_type='power', spec={{'target_mw': {target}}})"
        ));
    }
    Some((spare, (!parts.is_empty()).then(|| parts.join("；"))))
}

pub(super) fn run(rt: &Runtime) -> Result<Json> {
    let ctx = &rt.logistics;
    let surface = ctx.surface();
    let (items, budget) = {
        let s = ctx.s.read().unwrap();
        (s.key_items.clone(), s.dashboard_token_budget as usize)
    };
    // Ore and coal only, the same set `supply_ports` feeds: fluid inlets have their own supply.
    let raw: BTreeSet<String> = {
        let data = ctx.data();
        data.resources.keys().filter(|item| !data.is_fluid(item)).cloned().collect()
    };
    let (bus, plans, starved, labs, unfed) =
        ctx.store
            .as_ref()
            .unwrap()
            .with_snapshot(Some(&surface), |snap| {
                let bus = snap
                    .district_data
                    .get(&snap.active_district)
                    .and_then(|x| x.get("bus_state"))
                    .and_then(|b| serde_json::from_value::<BusState>(b.clone()).ok());
                let plans = plan_rows(snap.plans.values()
                    .filter(|record| record.status != "abandoned")
                    .map(|record| &record.plan)
                    .collect());
                let starved: Vec<_> = lane_selection::starved_lanes(snap, None, None)
                    .into_iter()
                    .take(6)
                    .map(|l| json!([l.district_id, l.lane, l.item]))
                    .collect();
                let unfed: Vec<_> = unfed_inlets(snap, &raw).into_iter().take(6).collect();
                (bus, plans, starved, lab_areas(snap), unfed)
            })?;
    let mut args = json!({"surface":surface,"items":items});
    if !labs.is_empty() {
        args["lab_areas"] = json!(labs);
        let mut sample_items = items.clone();
        for item in &ctx.data().lab_inputs {
            if !sample_items.contains(item) {
                sample_items.push(item.clone());
            }
        }
        args["items"] = json!(sample_items);
    }
    if let Some(b) = bus.as_ref().filter(|b| !b.lanes.is_empty()) {
        args["lanes"] = json!(b
            .lanes
            .iter()
            .map(|l| {
                let end = if l.has_key() { b.key_end(l) } else { b.end_x };
                let y = b.geom().lane_row(l.index);
                let pos: Vec<_> = (l.fc.max(end.saturating_sub(7))..end.saturating_sub(1))
                    .map(|x| json!({"x":x as f64+0.5,"y":y as f64+0.5}))
                    .collect();
                json!({"id":format!("lane{}",l.index),"positions":pos})
            })
            .collect::<Vec<_>>());
    }
    let mut state = ctx.bridge().call("get_state", args)?;
    if !labs.is_empty() {
        let gaps = ctx.store.as_ref().unwrap().with_snapshot(Some(&surface), |snap| {
            lab_supply_gaps(&state, snap)
        })?;
        if !gaps.is_empty() {
            state["lab_supply_gaps"] = json!(gaps);
        }
        if let Some(production) = state.get_mut("production").and_then(Json::as_object_mut) {
            production.retain(|item, _| items.contains(item));
        }
    }
    let mut res = compress(
        state,
        bus.as_ref(),
        rt.watcher.summary(),
        plans,
        budget,
    );
    if !starved.is_empty() {
        res["starved"] = json!(starved);
        res["starved_fix"]=json!("这些车道西端没人送料：plan_logistics(kind='supply_ports', spec={'plan_id': 用到它的计划})");
    }
    if !unfed.is_empty() {
        res["unfed"] = json!(unfed);
        res["unfed_fix"] = json!("这些产线的外部进料口没接上矿，机器会空转：plan_logistics(kind='supply_ports', spec={'plan_id': 行首的计划})");
    }
    if let Some(b) = bus.as_ref() {
        let blocked = blocked_modules(ctx, &surface, b);
        if !blocked.is_empty() {
            res["blocked"] = json!(blocked);
            res["blocked_fix"] = json!("这些产线出口堵满停着，本工业区总线上没有产线取它的产物：总线末端也没接到别处的话，规划用到它的产线（plan_factory 带 reuse=true），或 execute_plan(action='demolish_module', module_id=行首的模块) 拆掉");
        }
    }
    if res["pwr"].is_object() {
        let budget = cached_power_budget(ctx, &surface);
        if let Some((spare, hint)) = power_hint(&res["pwr"], &budget, &ctx.data(), &surface) {
            res["pwr"]["spare_mw"] = json!(spare);
            if let Some(hint) = hint {
                res["pwr_fix"] = json!(hint);
            }
        }
    }
    let (mode, free) = ctx.perception.build_policy();
    res["build_mode"] = json!(if mode.as_str() == "character" && free {
        "character_free"
    } else {
        mode.as_str()
    });
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfed_inlets_lists_ore_inlets_no_supply_feeds_and_none_is_coming_to() {
        let mut snap = WorldSnapshot::default();
        let ports = json!([
            {"port": "in_a", "items": ["iron-ore", "coal"], "at": [10, 20]},
            {"port": "in_b", "items": ["iron-ore", "coal"], "at": [14, 20]},
            {"port": "in_c", "items": ["stone"], "at": [18, 20]},
            {"port": "acid", "items": ["sulfuric-acid"], "at": [22, 20]},
        ]);
        let record: crate::world::PlanRecord = serde_json::from_value(json!({
            "plan_id": "p4", "product": "iron-plate", "status": "done",
            "plan": {"id": "p4", "product": "iron-plate", "rate": 2.0, "district_id": "bus-main", "steps": [
                {"id": "s1", "kind": "module", "title": "smelt", "status": "done", "params": {"_ports": ports}},
                {"id": "s1-mine-b", "kind": "mining", "title": "mine", "status": "pending",
                 "params": {"for": "s1", "ports": ["in_b"]}},
                {"id": "s1-mine-c", "kind": "mining", "title": "mine", "status": "failed",
                 "params": {"for": "s1", "ports": ["in_c"]}},
            ]},
        })).unwrap();
        snap.plans.insert("p4".into(), record);
        snap.district_data.insert("_logistics_supply:bus-main".into(), json!({"p4:s1:in_a": {}}));
        let raw: BTreeSet<String> = ["iron-ore", "coal", "stone"].iter().map(|s| s.to_string()).collect();
        // in_a is fed, in_b is about to be, the acid inlet is not ore: only the failed stone inlet idles.
        assert_eq!(unfed_inlets(&snap, &raw), vec![json!(["p4", "s1", "in_c", "stone"])]);
        snap.plans.get_mut("p4").unwrap().status = "abandoned".into();
        assert!(unfed_inlets(&snap, &raw).is_empty());
    }

    #[test]
    fn dashboard_identifies_the_existing_lab_group_missing_the_fewest_packs() {
        let game = json!({"tick":42,"research":{"current":"advanced-oil-processing","progress":0},
            "lab_supply":[
                {"district":"another","plan":"p1","count":4,"ready":0,
                 "missing":{"logistic-science-pack":4,"chemical-science-pack":4}},
                {"district":"bus-sci5","plan":"p123","count":10,"ready":0,
                 "missing":{"chemical-science-pack":10}},
                {"district":"bus-research2","plan":"p71","count":8,"ready":0,
                 "missing":{"logistic-science-pack":8}}
            ]});
        let dashboard = compress(game, None, Json::Null, vec![], 500);
        assert_eq!(dashboard["lab"]["district"], "bus-research2");
        assert_eq!(dashboard["lab"]["missing"], json!({"green":8}));
        assert_eq!(dashboard["lab"]["fix"],
            "plan_logistics(kind='supply_ports', spec={'plan_id':'p71'})");
        assert_eq!(dashboard["lab"]["alternatives"][0]["supply_ports_plan"], "p123");
    }

    #[test]
    fn compress_preserves_important_signals_and_trims_in_order() {
        let st = json!({"tick":219600, "surface":"vulcanus","players":2,
            "research":{"current":"steel-processing","progress":0.42,"queue":["a","b","c","d"],"researched":7},
            "power":{"satisfaction":0.9,"networks":[{"satisfaction":1.0},{"satisfaction":0.8}]},
            "jobs":[{"id":3,"state":"done","total":6,"counts":{"done":5,"exists":1}}],
            "production":{"iron-plate":{"made":12.25,"used":0.0}}});
        let full = compress(st.clone(), None, json!({"pending":3}), vec![], 500);
        assert_eq!(full["t"], "1h01");
        assert_eq!(
            full["res"],
            json!({"cur":"steel-processing","pct":42,"q":["a","b","c"],"n":7})
        );
        assert_eq!(full["pwr"], json!({"sat":90,"nets":2,"low":1}));
        assert_eq!(full["jobs"], json!([[3, "done", "6/6"]]));
        assert_eq!(full["prod"]["fe"], json!([12, 0]));
        let compact = compress(st, None, json!({"pending":3}), vec![], 15);
        assert_eq!(compact, json!({"t":"1h01","surf":"vulcanus","trim":1}));
        assert!(tokens(&compact) <= 15);
    }

    #[test]
    fn power_row_reports_dry_boilers_and_spare_power_with_a_fix() {
        let st = json!({"tick": 60,
            "power": {"satisfaction": 1.0, "networks": [{"satisfaction": 1.0}], "boilers": 21, "boilers_no_fuel": 4}});
        let full = compress(st, None, json!({}), vec![], 10_000);
        assert_eq!(full["pwr"], json!({"sat": 100, "nets": 1, "low": 0, "nofuel": 4}));
        let dry = json!({"tick": 60, "power": {"satisfaction": 1.0, "networks": [{"satisfaction": 1.0}],
            "boilers": 21, "boilers_no_fuel": 4, "boilers_no_fuel_at": {"x": 47.5, "y": 0.5}}});
        let located = compress(dry, None, json!({}), vec![], 10_000);
        assert_eq!(located["pwr"]["nofuel_at"], json!([47, 0]));
        let data = crate::rules::gamedata::bundled_space_age();
        let budget = |use_w: f64| json!({"use_w": use_w, "boilers": 21,
            "generators": {"steam-engine": {"n": 42, "w": 37.8e6}}});
        let cap = power_capacity_w(&budget(0.0), &data, Some("nauvis"));
        let (spare, hint) = power_hint(&full["pwr"], &budget(cap * POWER_HEADROOM - 0.5e6), &data, "nauvis").unwrap();
        assert_eq!(spare, 0.5);
        let hint = hint.unwrap();
        assert!(hint.contains("4 台锅炉没有燃料") && hint.contains("check_mines") && hint.contains("goal_type='power'"), "{hint}");
        let (_, located_hint) = power_hint(&located["pwr"], &budget(0.0), &data, "nauvis").unwrap();
        assert!(located_hint.unwrap().contains("（如 (47, 0)）"));
        let roomy = json!({"sat": 100, "nets": 1, "low": 0});
        let (spare, hint) = power_hint(&roomy, &budget(cap * POWER_HEADROOM - 20e6), &data, "nauvis").unwrap();
        assert_eq!((spare, hint), (20.0, None));
        assert!(power_hint(&roomy, &json!({}), &data, "nauvis").is_none());
        let (spare, hint) = power_hint(&roomy, &budget(cap * POWER_HEADROOM + 37.3e6), &data, "nauvis").unwrap();
        assert_eq!(spare, -37.3);
        let hint = hint.unwrap();
        let want = format!("'target_mw': {}", (37.3 + 0.2 * cap / 1e6).max(10.0).ceil());
        assert!(hint.contains("满载用电比发电能力多 37.3 MW") && hint.contains(&want), "{hint}");
    }

    #[test]
    fn modules_feeding_lanes_nobody_taps_are_reported_once_the_game_shows_them_stalled() {
        use crate::geometry::bus_layout::{FeedRec, Lane, ModuleRec, TapRec};
        let mut bus = BusState::new(0, 0);
        let lane = |index: i64, item: &str| Lane { index, item: item.into(), fc: 0, from_west: false,
            supply: 1.0, demand: 0.0, key: None, to_end: false, quota: false };
        bus.lanes = vec![lane(0, "iron-plate"), lane(1, "steel-plate"), lane(2, "copper-plate")];
        bus.lanes[0].to_end = true;
        bus.lanes[1].to_end = true;
        bus.lanes[2].key = Some("silo".into());
        let module = |id: &str, x: i64| ModuleRec { id: id.into(), name: format!("smelting:{id}"), kind: "smelting".into(),
            x, y: 4, width: 11, height: 10, entities: vec![], ports: vec![], external: vec![], warnings: vec![], info: Map::new() };
        bus.modules = vec![module("fe", 0), module("steel", 12), module("cu", 24)];
        let feed = |lane: i64, module: &str| FeedRec { lane, c: 1, module: module.into(), port: "out".into(), rate: 1.0 };
        bus.feeds = vec![feed(0, "fe"), feed(1, "steel"), feed(2, "cu")];
        bus.taps = vec![TapRec { lane: 0, x: 40, module: "gears".into(), port: "in".into(), rate: 1.0, share_output: false }];
        let idle = unconsumed_modules(&bus);
        assert_eq!(idle, vec![("steel".to_string(), vec!["steel-plate".to_string()], [12, 4, 23, 14])]);
        let stalled = json!({"boxes": [{"steel-plate": {"cap": 0.4, "w": 0.0, "b": 0.4, "s": 0.0, "o": 0.0, "n": 5}}]});
        assert_eq!(blocked_rows(&idle, &stalled), vec![json!(["steel", "steel-plate", 100])]);
        let moving = json!({"boxes": [{"steel-plate": {"cap": 0.4, "w": 0.3, "b": 0.1, "s": 0.0, "o": 0.0, "n": 5}}]});
        assert!(blocked_rows(&idle, &moving).is_empty());
    }
}
