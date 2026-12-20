//! Reservations for the same physical field across scans and construction stages.
use crate::core::{BoxI, Json, JsonExt, Tile};
use crate::world::WorldSnapshot;
use std::collections::{BTreeMap, HashSet};

pub(crate) const HORIZON: f64 = 50. * 3600.;
pub(crate) const SOLIDS: [&str; 4] = ["coal", "iron-ore", "copper-ore", "stone"];

pub(crate) fn bounds(row: &Json) -> Option<BoxI> {
    serde_json::from_value(row.clone()).ok().or_else(|| {
        let [a, b, c, d] = serde_json::from_value::<[i64; 4]>(row.clone()).ok()?;
        Some(BoxI::new(a, b, c, d))
    })
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Source {
    pub point: Tile,
    pub patch: Option<BoxI>,
    pub rate: f64,
}

impl Source {
    pub fn matches(&self, field: BoxI, tolerance: i64, radius: f64) -> bool {
        if let Some(b) = self.patch {
            return b.expanded(6).overlaps(&field);
        }
        let (x, y) = field.center();
        field.expanded(tolerance).contains_tile(self.point)
            || (x - self.point.0 as f64).hypot(y - self.point.1 as f64) <= radius
    }
    pub fn planned(&self, field: BoxI) -> bool {
        self.matches(field, 8, 32.)
    }
    pub fn mine(m: &Json, rate: f64) -> Option<Self> {
        Some(Self {
            point: serde_json::from_value(m["at"].clone()).ok()?,
            patch: bounds(&m["cluster_box"]),
            rate,
        })
    }
}

pub(crate) fn site<'a>(s: &'a WorldSnapshot, id: &str) -> Option<&'a Json> {
    let plan = s.district_data.get(super::reserve::PLAN)?;
    plan["sites"].get(id).or_else(|| {
        if !s.spatial.districts.contains_key(id) {
            return None;
        }
        plan["history"]
            .as_array()?
            .iter()
            .rev()
            .find_map(|h| h["sites"].get(id))
    })
}

fn shifts_district_source(m: &Json) -> bool {
    if m["source_fallback"].is_null() {
        return false;
    }
    !matches!(m["fallback_kind"].as_str(), Some("space"))
}

fn member(s: &WorldSnapshot, f: &Json, sid: &str) -> bool {
    if f["members"].is_null() {
        return true;
    }
    let Some((plan, port)) = sid.split_once(':') else {
        return false;
    };
    let platform = s
        .plans
        .get(plan)
        .is_some_and(|p| p.product.starts_with("platform:"));
    f["platform"] == platform && f.list_of("members").iter().any(|m| m == port)
}

fn promised(s: &WorldSnapshot, id: &str, item: &str, f: &Json) -> Option<Source> {
    let rate = f["rate"].as_f64()?;
    // The same transaction that releases the new supply record moves the
    // district's remaining reservation. Preserve the original survey for audit.
    if let Some(rows) = s
        .district_data
        .get(&format!("_logistics_supply:{id}"))
        .and_then(Json::as_object)
    {
        for (sid, row) in rows.iter().rev() {
            if !member(s, f, sid)
                || sid.ends_with(":fuel")
                || !row["feeds"][item]["parent"].is_null()
            {
                continue;
            }
            let mines = row.list_of("mines");
            // Drills replaced on the same field do not trigger a second
            // fallback. Use the full history for the switch, the active mine
            // for the field boundary.
            if !mines
                .iter()
                .any(|m| m["item"] == item && shifts_district_source(m))
            {
                continue;
            }
            let Some(m) = current(mines, item) else {
                continue;
            };
            if let Some(b) = bounds(&m["cluster_box"]) {
                let (x, y) = b.center();
                return Some(Source {
                    point: (x.round() as i64, y.round() as i64),
                    patch: Some(b),
                    rate,
                });
            }
        }
    }
    Some(Source {
        point: serde_json::from_value(f["source"].clone()).ok()?,
        patch: bounds(&f["cluster_box"]),
        rate,
    })
}

// A replacement takes over the entire root load. Keep the old drill records
// for inspection, but do not debit them again after moving to a new field.
pub(crate) fn current<'a>(mines: &'a [Json], item: &str) -> Option<&'a Json> {
    mines
        .iter()
        .rev()
        .find(|m| m["item"] == item && m["tap"].is_null() && m["supplemental"] != true)
}

fn roots(s: &WorldSnapshot, item: &str, mut visit: impl FnMut(&str, &str, Source)) {
    for (key, rows) in &s.district_data {
        let Some(zone) = key.strip_prefix("_logistics_supply:") else {
            continue;
        };
        let Some(rows) = rows.as_object() else {
            continue;
        };
        for (sid, row) in rows {
            let feed = &row["feeds"][item];
            if !feed["parent"].is_null() {
                continue;
            }
            let Some(rate) = feed["load"].as_f64() else {
                continue;
            };
            if let Some(m) = current(row.list_of("mines"), item) {
                if let Some(src) = Source::mine(m, rate) {
                    visit(zone, sid, src);
                }
            }
        }
    }
}

// A built fuel line is already debited via its feed. A pending generator and
// the bootstrap loop can have no feed at all. Reserve their actual drill rates.
pub(crate) fn power_claims(s: &WorldSnapshot, patch: BoxI, data: &crate::rules::GameData) -> f64 {
    use crate::geometry::templates::mining::drill_rate;
    let mut known = HashSet::new();
    roots(s, "coal", |_, sid, src| {
        if src.matches(patch, 16, 64.) {
            known.insert(sid.to_string());
        }
    });
    let mut rate = 0.;
    let mut installed = BTreeMap::new();
    for e in s.assets.assets.values().filter(|e| {
        e.name.ends_with("mining-drill") && patch.expanded(2).contains_tile((e.x + 1, e.y + 1))
    }) {
        *installed.entry(e.module_id.as_str()).or_insert(0i64) += 1;
        if (e.module_id == "coal-loop" || e.module_id.ends_with(":fuel"))
            && !known.contains(&e.module_id)
        {
            rate += drill_rate("coal", &e.name, data).unwrap_or(0.5);
        }
    }
    for p in s
        .plans
        .values()
        .filter(|p| !matches!(p.status.as_str(), "abandoned" | "cancelled"))
    {
        for st in &p.plan.steps {
            if !st
                .params
                .get("_coal_site")
                .and_then(bounds)
                .is_some_and(|b| b.overlaps(&patch))
            {
                continue;
            }
            let sid = format!("{}:{}:fuel", p.plan_id, st.id);
            let promised = st
                .params
                .get("_coal_drills")
                .and_then(Json::as_i64)
                .unwrap_or(0);
            let built = installed.get(sid.as_str()).copied().unwrap_or(0);
            let drill = st
                .params
                .get("drill")
                .and_then(Json::as_str)
                .unwrap_or("electric-mining-drill");
            rate +=
                (promised - built).max(0) as f64 * drill_rate("coal", drill, data).unwrap_or(0.5);
        }
    }
    rate
}

// Debit consumption at each entrance. The root's recorded load includes
// its children, which may belong to different forecast groups.
fn remaining(s: &WorldSnapshot, id: &str, item: &str, f: &Json) -> Option<Source> {
    let mut q = promised(s, id, item, f)?;
    if let Some(rows) = s
        .district_data
        .get(&format!("_logistics_supply:{id}"))
        .and_then(Json::as_object)
    {
        for (sid, row) in rows {
            if sid.ends_with(":fuel") {
                continue;
            }
            let feed = &row["feeds"][item];
            let Some(rate) = feed["load"].as_f64() else {
                continue;
            };
            if member(s, f, sid) {
                q.rate -= rate;
            }
            if feed["parent"]
                .get(0)
                .and_then(Json::as_str)
                .is_some_and(|parent| member(s, f, parent))
            {
                q.rate += rate;
            }
        }
    }
    q.rate = q.rate.max(0.);
    Some(q)
}

fn claims<'a>(s: &'a WorldSnapshot, id: &str, item: &str) -> Vec<(&'a Json, Source)> {
    let Some(feeds) = site(s, id).and_then(|p| p["feeds"].as_object()) else {
        return vec![];
    };
    feeds
        .iter()
        .filter(|(k, _)| k.split('#').next() == Some(item))
        .filter_map(|(_, f)| Some((f, remaining(s, id, item, f)?)))
        .collect()
}

fn outstanding(s: &WorldSnapshot, item: &str, skip: &str, patch: BoxI) -> f64 {
    let mut ids = std::collections::BTreeSet::new();
    if let Some(p) = s.district_data.get(super::reserve::PLAN) {
        if let Some(sites) = p["sites"].as_object() {
            ids.extend(sites.keys());
        }
    }
    ids.extend(s.spatial.districts.keys());
    ids.into_iter()
        .filter(|id| id.as_str() != skip)
        .flat_map(|id| claims(s, id, item))
        .filter(|(_, q)| q.planned(patch))
        .map(|(_, q)| q.rate)
        .sum()
}

pub(crate) fn future_coal(s: &WorldSnapshot, patch: BoxI) -> f64 {
    outstanding(s, "coal", "", patch)
}

pub(crate) type Sources = BTreeMap<String, Source>;
#[cfg(test)]
fn planned(s: &WorldSnapshot, id: &str) -> Sources {
    planned_for(s, id, None)
}

pub(crate) fn planned_for(s: &WorldSnapshot, id: &str, sid: Option<&str>) -> Sources {
    SOLIDS
        .into_iter()
        .filter_map(|item| {
            let groups = claims(s, id, item);
            let (_, mut q) = groups
                .iter()
                .find(|(f, _)| sid.is_none_or(|k| member(s, f, k)))
                .copied()?;
            // Share spare drills only among future taps on this same physical field.
            q.rate = groups
                .iter()
                .filter(|(_, v)| q.patch.map_or(q.point == v.point, |b| v.planned(b)))
                .map(|(_, v)| v.rate)
                .sum();
            Some((item.to_string(), q))
        })
        .collect()
}

pub(crate) fn fallback_claims(s: &WorldSnapshot, id: &str, item: &str, b: BoxI) -> f64 {
    claims(s, id, item)
        .into_iter()
        .filter(|(_, v)| v.planned(b))
        .map(|(_, v)| v.rate)
        .sum()
}

pub(crate) fn booked(
    s: &WorldSnapshot,
    id: &str,
    item: &str,
    replacing: Option<&str>,
    patch: BoxI,
    data: &crate::rules::GameData,
) -> f64 {
    let mut used = outstanding(s, item, id, patch);
    roots(s, item, |zone, sid, m| {
        if zone == id && Some(sid) == replacing {
            return;
        }
        if m.matches(patch, 16, 64.) {
            used += m.rate;
        }
    });
    if item == "coal" {
        used += power_claims(s, patch, data);
    }
    used
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn drift_matches_box_first_and_preserves_legacy_fallbacks() {
        let b = BoxI::new(0, 0, 20, 20);
        let old = Source::mine(&json!({"at":[70,10]}), 1.).unwrap();
        assert!(!old.planned(b));
        assert!(old.matches(b, 16, 64.));
        let mut q = Source {
            point: (200, 50),
            patch: Some(BoxI::new(25, 10, 40, 24)),
            rate: 2.,
        };
        assert!(q.planned(b));
        q.point = (10, 10);
        q.patch = Some(BoxI::new(40, 0, 50, 10));
        assert!(!q.planned(b));
    }
}

#[cfg(test)]
mod reservation_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn repaired_root_moves_its_entire_claim_once() {
        let mut s = WorldSnapshot::default();
        let data = crate::rules::gamedata::bundled_space_age();
        let b = BoxI::new(0, 0, 32, 32);
        let dest = BoxI::new(180, 180, 212, 212);
        s.district_data.insert(
            "_logistics_supply:blue".into(),
            json!({
                "root":{"feeds":{"iron-ore":{"load":2.25}},"mines":[
                    {"item":"iron-ore","at":[8,9]},
                    {"item":"iron-ore","at":[200,200],"cluster_box":dest,"extends":true},
                    {"item":"iron-ore","at":[8,9],"extends":true,"supplemental":true}]},
                "arm":{"feeds":{"iron-ore":{"load":1.0,"parent":["root","iron-ore"]}},"mines":[
                    {"item":"iron-ore","tap":"root","at":[12,4]}]}
            }),
        );
        let claim = |patch, replacing| booked(&s, "blue", "iron-ore", replacing, patch, &data);
        assert_eq!(claim(b, None), 0.);
        assert_eq!(claim(dest, None), 2.25);
        assert_eq!(claim(dest, Some("root")), 0.);
    }
    #[test]
    fn a_fallback_moves_the_unbuilt_coal_claim_with_the_first_mine() {
        let mut s = WorldSnapshot::default();
        let a = BoxI::new(0, 0, 32, 32);
        let b = BoxI::new(200, 200, 232, 232);
        s.district_data.insert(
            super::super::reserve::PLAN.into(),
            json!({
                "sites":{"blue":{"feeds":{"coal":{"source":[16,16],"cluster_box":a,"rate":3.}}}}
            }),
        );
        assert_eq!(future_coal(&s, a), 3.);
        s.district_data.insert(
            "_logistics_supply:blue".into(),
            json!({
                "root":{"feeds":{"coal":{"load":1.25}},"mines":[{"item":"coal","at":[214,210],
                    "cluster_box":b,"source_fallback":"insufficient reserve"}]}
            }),
        );
        assert_eq!(planned(&s, "blue")["coal"].patch, Some(b));
        assert_eq!(future_coal(&s, a), 0.);
        assert_eq!(future_coal(&s, b), 1.75);
    }

    #[test]
    fn replacing_drills_on_the_fallback_field_keeps_the_remaining_reservation() {
        let mut s = WorldSnapshot::default();
        let original = BoxI::new(0, 0, 32, 32);
        let next = BoxI::new(200, 200, 232, 232);
        let shifted = BoxI::new(201, 200, 232, 231);
        s.district_data.insert(
            super::super::reserve::PLAN.into(),
            json!({"sites":{"blue":{"feeds":{
                "coal":{"source":[16,16],"cluster_box":original,"rate":3.},
                "iron-ore":{"source":[16,16],"cluster_box":original,"rate":2.}
            }}}}),
        );
        s.district_data.insert(
            "_logistics_supply:blue".into(),
            json!({"root":{
                "feeds":{"coal":{"load":1.25},"iron-ore":{"load":0.5}},
                "mines":[
                    {"item":"coal","at":[214,210],"cluster_box":next,"source_fallback":"depleted"},
                    {"item":"iron-ore","at":[10,11],"cluster_box":original},
                    {"item":"coal","at":[216,214],"cluster_box":shifted,"extends":true},
                    {"item":"coal","at":[9,11],"cluster_box":original,"extends":true,"supplemental":true}
                ]
            }}),
        );
        let targets = planned(&s, "blue");
        assert_eq!(targets["coal"].patch, Some(shifted));
        assert_eq!(targets["iron-ore"].point, (16, 16));
        assert_eq!(future_coal(&s, original), 0.);
        assert_eq!(future_coal(&s, next), 1.75);
    }

    #[test]
    fn group_reservations_follow_the_port_and_subtract_child_loads_once() {
        let mut s = WorldSnapshot::default();
        let a = BoxI::new(0, 0, 20, 20);
        let b = BoxI::new(200, 0, 220, 20);
        s.district_data.insert(super::super::reserve::PLAN.into(),json!({"sites":{"blue":{"feeds":{
            "coal#0":{"source":[10,10],"cluster_box":a,"members":["s1:in"],"platform":false,"rate":1.},
            "coal#1":{"source":[10,10],"cluster_box":a,"members":["s2:in"],"platform":false,"rate":1.},
            "coal#2":{"source":[210,10],"cluster_box":b,"members":["s3:in"],"platform":false,"rate":0.75}
        }}}}));
        s.district_data.insert(
            "_logistics_supply:blue".into(),
            json!({
                "p1:s1:in":{"feeds":{"coal":{"load":1.25}},"mines":[{"item":"coal","at":[5,8]}]},
                "p1:s2:in":{"feeds":{"coal":{"load":0.25,"parent":["p1:s1:in","coal"]}}}
            }),
        );
        let target = planned_for(&s, "blue", Some("p1:s3:in"));
        assert_eq!(target["coal"].patch, Some(b));
        assert_eq!(future_coal(&s, a), 0.75);
        assert_eq!(future_coal(&s, b), 0.75);
    }

    #[test]
    fn only_unbuilt_coal_and_uncovered_power_are_extra_claims() {
        let mut s = WorldSnapshot::default();
        let data = crate::rules::gamedata::bundled_space_age();
        let b = BoxI::new(0, 0, 32, 32);
        s.district_data.insert(
            super::super::reserve::PLAN.into(),
            json!({
                "sites":{"blue":{"feeds":{"coal":{"source":[4,5],"cluster_box":b,"rate":3.}}}}
            }),
        );
        s.district_data.insert("_logistics_supply:blue".into(),json!({
            "x":{"feeds":{"coal":{"load":1.25}},"mines":[{"item":"coal","at":[5,8]}]},
            "y":{"feeds":{"coal":{"load":0.5,"parent":["x","coal"]}},"mines":[{"item":"coal","tap":"x","at":[6,9]}]}
        }));
        assert_eq!(future_coal(&s, b), 1.75);
        assert_eq!(booked(&s, "blue", "coal", None, b, &data), 1.25);
        assert_eq!(booked(&s, "orbit", "coal", None, b, &data), 3.);
        let mut plan = crate::world::Plan::new("p4", "coal", 1.);
        let mut step = crate::world::PlanStep::new("s1", "power", "power");
        step.params.insert("_coal_site".into(), json!(b));
        step.params.insert("_coal_drills".into(), json!(3));
        plan.steps.push(step);
        s.plans.insert(
            "p4".into(),
            crate::world::PlanRecord {
                plan_id: "p4".into(),
                product: "coal".into(),
                rate: 1.,
                status: "running".into(),
                plan,
                pending_hooks: vec![],
            },
        );
        assert_eq!(power_claims(&s, b, &data), 1.5);
        for (id, x) in [("coal-loop", 5), ("p4:s1:fuel", 9)] {
            s.assets.assets.insert(
                id.into(),
                serde_json::from_value(json!({
                "asset_id":id,"module_id":id,"x":x,"y":5,"name":"electric-mining-drill"}))
                .unwrap(),
            );
        }
        assert_eq!(power_claims(&s, b, &data), 2.);
        s.plans["p4"].status = "abandoned".into();
        assert_eq!(power_claims(&s, b, &data), 1.);
    }

    #[test]
    fn space_fallback_keeps_district_target_while_reserve_and_route_shift_it() {
        let mut s = WorldSnapshot::default();
        let data = crate::rules::gamedata::bundled_space_age();
        let original = BoxI::new(0, 0, 32, 32);
        let alt = BoxI::new(200, 200, 240, 240);
        s.district_data.insert(
            super::super::reserve::PLAN.into(),
            json!({
                "sites":{"orbit":{"feeds":{"copper-ore":{"source":[16,16],"cluster_box":original,"rate":11.25}}}}
            }),
        );
        s.district_data.insert(
            "_logistics_supply:orbit".into(),
            json!({
                "p11:s4":{"feeds":{"copper-ore":{"load":9.375}},"mines":[{
                    "item":"copper-ore","at":[210,210],"cluster_box":alt,
                    "source_fallback":"cannot fit 19 drills","fallback_kind":"space"
                }]}
            }),
        );
        let kept = planned(&s, "orbit");
        assert_eq!(kept["copper-ore"].patch, Some(original));
        assert!((kept["copper-ore"].rate - 1.875).abs() < 1e-9);
        assert!((booked(&s, "other", "copper-ore", None, original, &data) - 1.875).abs() < 1e-9);
        assert!((booked(&s, "other", "copper-ore", None, alt, &data) - 9.375).abs() < 1e-9);

        for kind in ["reserve", "route"] {
            s.district_data.insert(
                "_logistics_supply:orbit".into(),
                json!({
                    "p11:s4":{"feeds":{"copper-ore":{"load":9.375}},"mines":[{
                        "item":"copper-ore","at":[210,210],"cluster_box":alt,
                        "source_fallback":"shifted","fallback_kind":kind
                    }]}
                }),
            );
            let moved = planned(&s, "orbit");
            assert_eq!(moved["copper-ore"].patch, Some(alt), "kind={kind}");
        }
    }
}
