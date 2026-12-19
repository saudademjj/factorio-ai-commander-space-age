//! Recorded-plan mining input and route policy. No RPCs or ledger writes.
use crate::core::{Error, Json, JsonExt, Result, Tile};
use crate::geometry::templates::base::{E, N, S, W};
use crate::logistics::mining::FUEL_ITEMS;
use crate::world::{Plan, PlanStep};
use indexmap::IndexMap;
use serde::Serialize;
use std::collections::HashSet;

#[derive(Debug, PartialEq, Serialize)]
pub struct MiningPort {
    pub name: String,
    pub supply_id: String,
    pub at: Tile,
    pub direction: i64,
    pub items: Vec<String>,
    pub rate: f64,
    pub split: IndexMap<String, f64>,
    pub reserve: IndexMap<String, f64>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct MiningStep {
    pub target_id: String,
    pub power: bool,
    pub belt: String,
    pub pole: String,
    pub drill: String,
    pub anchors: Vec<Tile>,
    pub ports: Vec<MiningPort>,
}

fn invalid(step: &PlanStep, key: &str) -> Error {
    Error::Command(format!("计划步骤 {} 的 {key} 无效", step.id))
}

fn parent<'a>(plan: &'a Plan, step: &PlanStep) -> Result<&'a PlanStep> {
    step.params
        .get("for")
        .and_then(Json::as_str)
        .and_then(|id| plan.step(id))
        .ok_or_else(|| invalid(step, "for"))
}

fn pair(value: &Json) -> Option<Tile> {
    let parts = value.as_array()?;
    if parts.len() != 2 {
        return None;
    }
    Some((parts[0].as_i64()?, parts[1].as_i64()?))
}

fn words(value: &Json) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|word| word.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
        .collect()
}

fn number(value: &Json) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite() && *n >= 0.0)
}

fn split(value: &Json, step: &PlanStep) -> Result<IndexMap<String, f64>> {
    if value.is_null() {
        return Ok(IndexMap::new());
    }
    let obj = value.as_object().ok_or_else(|| invalid(step, "split"))?;
    obj.iter()
        .map(|(k, v)| {
            number(v)
                .map(|n| (k.clone(), n))
                .ok_or_else(|| invalid(step, "split rate"))
        })
        .collect()
}

/// Decode the actual destinations, in placement order (not requested order).
/// Invalid recorded input aborts before construction rather than feeding a guessed tile.
pub fn prepare(
    plan: &Plan,
    step: &PlanStep,
    existing_supply: &HashSet<String>,
    default_belt: &str,
    default_pole: &str,
) -> Result<MiningStep> {
    if step.kind != "mining" {
        return Err(invalid(step, "kind"));
    }
    let target = parent(plan, step)?;
    let settings = |k: &str, fallback: &str| {
        step.params
            .get(k)
            .and_then(Json::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback)
            .to_owned()
    };
    let anchors = target
        .params
        .get("_anchors")
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_array()
                .and_then(|a| a.iter().map(pair).collect::<Option<Vec<_>>>())
                .ok_or_else(|| invalid(target, "_anchors"))
        })
        .transpose()?
        .unwrap_or_default();
    let selected = step
        .params
        .get("ports")
        .and_then(words)
        .ok_or_else(|| invalid(step, "ports"))?;
    let mut prepared = MiningStep {
        target_id: target.id.clone(),
        power: target.kind == "power",
        belt: settings("belt", default_belt),
        pole: settings("pole", default_pole),
        drill: settings("drill", "electric-mining-drill"),
        anchors,
        ports: vec![],
    };
    if let Some(value) = target.params.get("_ports").filter(|v| !v.is_null()) {
        let ports = value.as_array().ok_or_else(|| invalid(target, "_ports"))?;
        for e in ports {
            let Some(name) = e["port"]
                .as_str()
                .filter(|name| selected.iter().any(|s| s == name))
            else {
                continue;
            };
            let sid = format!("{}:{}:{name}", plan.id, target.id);
            let direction = match e.get("d") {
                None => N,
                Some(v) => v
                    .as_i64()
                    .filter(|d| [N, E, S, W].contains(d))
                    .ok_or_else(|| invalid(target, "d"))?,
            };
            let at = pair(&e["at"]).ok_or_else(|| invalid(target, "at"))?;
            let rate = e
                .get("rate")
                .map(number)
                .unwrap_or(Some(0.0))
                .ok_or_else(|| invalid(target, "rate"))?;
            let items = words(&e["items"])
                .filter(|a| (1..=2).contains(&a.len()) && (a.len() == 1 || a[0] != a[1]))
                .ok_or_else(|| invalid(target, "items"))?;
            let reserve = if prepared.power {
                IndexMap::new()
            } else {
                ore_reserve(plan, &sid, existing_supply)?
            };
            prepared.ports.push(MiningPort {
                name: name.into(),
                supply_id: sid,
                at,
                direction,
                items,
                rate,
                split: split(&e["split"], target)?,
                reserve,
            });
        }
    }
    Ok(prepared)
}

fn ore_reserve(
    plan: &Plan,
    exclude: &str,
    existing: &HashSet<String>,
) -> Result<IndexMap<String, f64>> {
    let mut result = IndexMap::new();
    for step in plan.steps.iter().filter(|s| s.kind == "mining") {
        let target = parent(plan, step)?;
        if target.kind == "power" {
            continue;
        }
        let wanted = step.params.get("ports").and_then(words).unwrap_or_default();
        for e in &target.external {
            let Some(name) = e["port"]
                .as_str()
                .filter(|name| wanted.iter().any(|s| s == name))
            else {
                continue;
            };
            let sid = format!("{}:{}:{name}", plan.id, target.id);
            if sid == exclude || existing.contains(&sid) {
                continue;
            }
            // Plans saved before per-item forecasts can have the exact split
            // only on the constructed port.
            let actual = target.params.get("_ports").and_then(Json::as_array)
                .and_then(|ports| ports.iter().find(|p|p["port"]==name))
                .and_then(|p|p.get("split")).filter(|m|m.as_object().is_some_and(|m|!m.is_empty()));
            let split = split(actual.unwrap_or(&e["split"]), target)?;
            let rate = e.get("rate").and_then(number).unwrap_or_default();
            let items = e.list_of("items");
            for item in items.iter().filter_map(Json::as_str) {
                let default = if items.len() == 2 && FUEL_ITEMS.contains(&item) {
                    rate * 0.1
                } else {
                    rate
                };
                *result.entry(item.into()).or_default() +=
                    split.get(item).copied().unwrap_or(default);
            }
        }
    }
    Ok(result)
}

#[derive(Debug, Eq, PartialEq)]
pub enum RouteOrder {
    BeltOnly,
    BeltThenRail,
    RailThenBelt,
}

/// Availability is gated by settings and both research technologies at the caller.
pub fn route_order(rail_available: bool, nearest: Option<f64>, escalation: i64) -> RouteOrder {
    if !rail_available {
        return RouteOrder::BeltOnly;
    }
    let limit = if escalation == 0 { 500 } else { escalation };
    match nearest.filter(|d| *d > limit as f64) {
        Some(_) => RouteOrder::RailThenBelt,
        None => RouteOrder::BeltThenRail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reserve_includes_single_material_raw_lanes_but_excludes_power() {
        let mut plan = Plan::new("p1", "coal", 1.);
        for (id, kind) in [("a", "raw_lane"), ("b", "power")] {
            let mut target = PlanStep::new(id, kind, "coal");
            target.external.push(json!({"port":"in","items":["coal"],"rate":2.5}));
            plan.steps.push(target);
            let mut step = PlanStep::new(&format!("mine-{id}"), "mining", "mining");
            step.params.insert("for".into(), json!(id));
            step.params.insert("ports".into(), json!(["in"]));
            plan.steps.push(step);
        }
        assert_eq!(ore_reserve(&plan, "", &HashSet::new()).unwrap()["coal"], 2.5);
    }

    #[test]
    fn uses_the_real_target_port_and_reserves_other_fuel() {
        let mut plan = Plan::new("p9", "iron-plate", 1.0);
        let mut target = PlanStep::new("s1", "smelt", "smelt");
        target.params.insert("_ports".into(), json!([
            {"port":"in_a","at":[287,-153],"items":["iron-ore","coal"],"rate":16,"split":{"coal":2.0}},
            {"port":"in_b","at":[288,-153],"d":E,"items":["iron-ore","coal"],"rate":10}
        ]));
        target
            .params
            .insert("_anchors".into(), json!([[289, -154]]));
        target.external = vec![
            json!({"port":"in_a","items":["iron-ore","coal"],"rate":16}),
            json!({"port":"in_b","items":["iron-ore","coal"],"rate":10,"split":{"coal":1.25}}),
        ];
        plan.steps.push(target);
        let mut step = PlanStep::new("s2", "mining", "mining");
        step.params.insert("for".into(), json!("s1"));
        step.params.insert("ports".into(), json!(["in_b", "in_a"]));
        plan.steps.push(step);
        let p = |existing: &HashSet<String>| {
            prepare(&plan, &plan.steps[1], existing, "transport-belt", "pole").unwrap()
        };
        let both = p(&HashSet::new());
        assert_eq!(both.ports[0].at, (287, -153));
        assert_eq!(both.ports[0].supply_id, "p9:s1:in_a");
        assert_eq!(both.ports[0].direction, N);
        assert_eq!(both.ports[0].split["coal"], 2.0);
        assert_eq!(both.ports[0].reserve["coal"], 1.25);
        assert_eq!(both.ports[0].reserve["iron-ore"], 10.);
        assert_eq!(both.anchors, [(289, -154)]);
        let supplied = p(&HashSet::from(["p9:s1:in_b".into()]));
        assert!(supplied.ports[0].reserve.is_empty());
    }

    #[test]
    fn fallback_threshold_boundaries() {
        assert_eq!(route_order(false, Some(900.0), 500), RouteOrder::BeltOnly);
        assert_eq!(route_order(true, None, 500), RouteOrder::BeltThenRail);
        assert_eq!(route_order(true, Some(500.0), 0), RouteOrder::BeltThenRail);
        assert_eq!(
            route_order(true, Some(512.0), 500),
            RouteOrder::RailThenBelt
        );
        assert_eq!(route_order(true, Some(513.0), 500), RouteOrder::RailThenBelt);
        assert_eq!(
            route_order(true, Some(513.0), 600),
            RouteOrder::BeltThenRail
        );
    }
}
