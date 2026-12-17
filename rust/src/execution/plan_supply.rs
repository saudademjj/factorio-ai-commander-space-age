//! Draft or execute the external supply steps for a recorded plan.
use crate::core::{Error, Json, Result};
use crate::world::plans::{Plan, PlanStep};
use serde::Serialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Draft {
    pub added: Vec<String>,
    pub retried: Vec<String>,
    pub pending: Vec<String>,
    pub already_supplied: Vec<String>,
}

pub(crate) fn run(
    ctx: &crate::logistics::LogisticsContext,
    id: &str,
    mode: Option<&str>,
    run: bool,
    wait: bool,
    timeout: f64,
) -> Result<Json> {
    let store = super::district::store(ctx)?;
    let _lock = store.lock_game_mutation(Some(&ctx.surface()))?;
    run_locked(ctx, id, mode, run, wait, timeout)
}

/// `run` for a caller that already holds the game mutation lock.
pub(crate) fn run_locked(
    ctx: &crate::logistics::LogisticsContext,
    id: &str,
    mode: Option<&str>,
    run: bool,
    wait: bool,
    timeout: f64,
) -> Result<Json> {
    use crate::{core::BuildMode, logistics::mining::Supplier};
    let surf = ctx.surface();
    let store = super::district::store(ctx)?;
    let mut original = super::plan_run::record(ctx, id)?;
    if original.status == "abandoned" {
        return Err(crate::core::Error::Command(format!("计划 {id} 已放弃")));
    }
    let owner = ctx.with_district(&original.plan.district_id);
    let data = owner.data();
    let mode = mode
        .and_then(BuildMode::parse)
        .unwrap_or_else(|| owner.perception.build_policy().0);
    let supplier = Supplier::new(owner.clone())?;
    let prefix = format!("{id}:");
    let mut recorded = HashSet::new();
    let mut repairs = Vec::new();
    let mut repair_pending = false;
    for (sid, supply) in &supplier.recs {
        if sid.starts_with(&prefix) {
            if let Some(job) = supply.job {
                let status = owner.job_status(job)?;
                let completed = status["state"] == "done" && status["label"] == format!("supply:{sid}");
                let expired = status["state"] == "gone"
                    && completed_mining_port(&original.plan, sid, job);
                if completed || expired {
                    recorded.insert(sid.clone());
                    if run && mode == BuildMode::Instant && (status["mode"] == "instant" || expired)
                        && !repair_pending
                    {
                        if let Some(repair) = super::mining::restore_recorded_supply(&owner, &supplier, supply, expired)? {
                            repair_pending = repair["in_progress"].is_object();
                            repairs.push(repair);
                        }
                    }
                }
            }
        }
    }
    let belt = owner
        .bus_state(None)
        .map(|b| b.belt_now())
        .unwrap_or_else(|| owner.tech().best("belt", &data, None));
    let underground = data.underground_for(&belt)?;
    let raw = data.resources.keys().filter(|item| !data.is_fluid(item)).cloned().collect();
    let (plan, mut draft) = draft_ports(
        &original.plan,
        &raw,
        &recorded,
        &belt,
        &underground,
        &owner.tech().best("pole", &data, None),
    )?;
    if plan != original.plan {
        original = store.replace_plan(&original, &plan, Some(&surf))?.plans[id].clone();
    }
    draft.already_supplied.retain(|id| !repairs.iter().any(|row| row["id"] == id.as_str()));
    let mut out = serde_json::json!({"plan":id,"added":draft.added,"retried":draft.retried,"pending":draft.pending,"already_supplied":draft.already_supplied});
    if run && mode != BuildMode::Ghost {
        let report = match super::lab_spoilage_sink::repair_spoilage_drains(&owner, mode.as_str()) {
            Ok(report) => report,
            Err(err) => serde_json::json!({"ok":false,"surface":surf,"district":original.plan.district_id,"error":err.to_string()}),
        };
        let interesting = report["ok"] == serde_json::json!(false)
            || report["drains"].as_array().is_some_and(|rows| !rows.is_empty())
            || report["repaired"].as_array().is_some_and(|rows| !rows.is_empty())
            || report["blocked"].as_array().is_some_and(|rows| !rows.is_empty())
            || report["warnings"].as_array().is_some_and(|rows| !rows.is_empty());
        if interesting {
            out["lab_spoilage_repairs"] = report;
        }
    }
    if !repairs.is_empty() {
        let active = repairs.iter().find(|row| row["in_progress"].is_object())
            .map(|row| row["in_progress"].clone());
        if repairs.iter().any(|row| !matches!(row["state"].as_str(), Some("repaired" | "in_progress"))) {
            out["ok"] = json!(false);
        }
        out["supply_repairs"] = json!(repairs);
        if let Some(active) = active {
            out["in_progress"] = active;
            return Ok(out);
        }
    }
    if run && mode == BuildMode::Instant {
        if let Some(bus) = owner.bus_state(None) {
            let layout = crate::geometry::bus_layout::BusManager::new(bus, data.clone()).full_layout()?;
            let recorded = super::repair::RecordedLayout::new(&owner, mode.as_str())?;
            let batches = super::repair::lane_follow_up(
                "restore_plan_belts",
                recorded.restore_plan_belts(&original.plan, &layout),
            )?;
            if !batches.is_empty() {
                if batches.iter().any(|row| row["preflight"]["conflict"].as_u64().is_some_and(|n| n > 0)
                    || matches!(row["state"].as_str(), Some("blocked" | "failed" | "rejected" | "cancelled" | "done_with_conflicts")))
                {
                    out["ok"] = json!(false);
                }
                let pending = batches.iter().find(|row| {
                    matches!(row["state"].as_str(), Some("queued" | "running" | "blocked"))
                }).cloned();
                out["restored_plan_belts"] = json!(batches);
                if let Some(pending) = pending {
                    out["in_progress"] = pending;
                    return Ok(out);
                }
            }
        }
    }
    let district = Some(original.plan.district_id.as_str());
    let mut links = if run {
        super::repair::lane_follow_up(
            "feed_lanes",
            super::lane_feed::feed_locked(&owner, mode.as_str(), 4, district),
        )?
    } else {
        Vec::new()
    };
    if run && links.iter().all(|link| link["in_progress"].is_null()) {
        links.extend(super::repair::lane_follow_up(
            "restore_lane_links",
            super::repair::restore_lane_links(&owner, mode.as_str(), district),
        )?);
    }
    let count = draft.added.len() + draft.retried.len() + draft.pending.len();
    if !links.is_empty() {
        let working = links.iter().find(|link| link["in_progress"].is_object())
            .map(|link| link["in_progress"].clone());
        out["lane_links"] = serde_json::json!(links);
        if let Some(progress) = working {
            if progress["state"] == "blocked" { out["ok"] = serde_json::json!(false); }
            out["in_progress"] = progress;
            return Ok(out);
        }
    }
    let waiting = original
        .plan
        .steps
        .iter()
        .any(|step| step.kind == "mining" && step.status == "submitted");
    if run && (count > 0 || waiting) {
        let res = super::plan_run::run_locked(
            &owner,
            original,
            super::plan_run::Options {
                mode: Some(mode),
                max_steps: count + 2,
                wait,
                timeout,
            },
        )?;
        if res["ok"] == false {
            out["ok"] = serde_json::json!(false);
        }
        if !res["in_progress"].is_null() {
            out["in_progress"] = res["in_progress"].clone();
        }
        out["run"] = res;
    }
    Ok(out)
}

fn completed_mining_port(plan: &Plan, supply: &str, job: i64) -> bool {
    let Some((parent, port)) = supply.strip_prefix(&format!("{}:", plan.id))
        .and_then(|id| id.split_once(':'))
    else { return false };
    plan.steps.iter().any(|step| {
        step.kind == "mining" && step.status == "done"
            && (step.job == Some(job) || step.jobs.contains(&job)
                || step.params.get("_verified_supply_jobs")
                    .and_then(|jobs| jobs.get(port))
                    .and_then(Json::as_i64) == Some(job))
            && step.params.get("for").and_then(Json::as_str) == Some(parent)
            && step.params.get("ports").and_then(Json::as_array)
                .is_some_and(|ports| ports.iter().any(|p| p == port))
    })
}

/// Prepare the same follow-up mining steps as the supply_ports path.
/// Only the returned plan is changed; validation failures leave the source intact.
pub fn draft_ports(
    source: &Plan,
    raw_resources: &HashSet<String>,
    recorded_supply: &HashSet<String>,
    belt: &str,
    underground: &str,
    pole: &str,
) -> Result<(Plan, Draft)> {
    let mut plan = source.clone();
    let mut result = Draft {
        added: vec![],
        retried: vec![],
        pending: vec![],
        already_supplied: vec![],
    };
    let mut covered = HashMap::new();
    for step in &source.steps {
        if step.kind != "mining" {
            continue;
        }
        if let (Some(parent), Some(ports)) = (
            step.params.get("for").and_then(Json::as_str),
            step.params.get("ports").and_then(Json::as_array),
        ) {
            for port in ports.iter().filter_map(Json::as_str) {
                covered.insert((parent, port), step.id.as_str());
            }
        }
    }
    for target in &source.steps {
        if !matches!(target.status.as_str(), "done" | "submitted") {
            continue;
        }
        let ports = match target.params.get("_ports") {
            None | Some(Json::Null) => continue,
            Some(ports) => ports.as_array().ok_or_else(|| invalid(target, "_ports"))?,
        };
        let mut needed = vec![];
        let mut what = vec![];
        for entry in ports {
            let Some(items) = entry["items"].as_array().filter(|i| !i.is_empty()) else {
                continue;
            };
            if !items
                .iter()
                .all(|i| i.as_str().is_some_and(|s| raw_resources.contains(s)))
                || entry["at"].is_null()
            {
                continue;
            }
            let port = entry["port"]
                .as_str()
                .ok_or_else(|| invalid(target, "port"))?;
            let sid = format!("{}:{}:{port}", plan.id, target.id);
            if recorded_supply.contains(&sid)
                && !covered
                    .get(&(target.id.as_str(), port))
                    .and_then(|step| source.step(step))
                    .is_some_and(|step| step.status == "failed")
            {
                result.already_supplied.push(sid);
                continue;
            }
            if let Some(step_id) = covered.get(&(target.id.as_str(), port)) {
                let step = plan
                    .step_mut(step_id)
                    .ok_or_else(|| invalid(target, "step.id"))?;
                match step.status.as_str() {
                    "done" => result.already_supplied.push(sid),
                    "failed" => {
                        step.status = "pending".into();
                        push_unique(&mut result.retried, &step.id);
                    }
                    _ => push_unique(&mut result.pending, &step.id),
                }
            } else {
                needed.push(port);
                what.push(
                    items
                        .iter()
                        .filter_map(Json::as_str)
                        .collect::<Vec<_>>()
                        .join("+"),
                );
            }
        }
        if needed.is_empty() {
            continue;
        }
        let name = target
            .item
            .as_deref()
            .filter(|item| !item.is_empty())
            .unwrap_or(&target.kind);
        let mut n = plan.steps.len() + 1;
        let new_id = loop {
            let candidate = format!("s{n}-mine-{name}");
            if plan.step(&candidate).is_none() {
                break candidate;
            }
            n += 1;
        };
        let what = what.join("、");
        let mut next = PlanStep::new(
            &new_id,
            "mining",
            &format!("采矿送料 → {}（{what}，补接）", target.id),
        );
        next.params = json!({"for":target.id,"ports":needed,"drill":"electric-mining-drill",
            "belt":belt,"pole":pole,"what":what,"fuel":{},"_bus":[belt,underground]})
        .as_object()
        .unwrap()
        .clone();
        next.needs.push(target.id.clone());
        let index = plan
            .steps
            .iter()
            .position(|s| s.id == target.id)
            .ok_or_else(|| invalid(target, "step.id"))?;
        plan.steps.insert(index + 1, next);
        result.added.push(new_id);
    }
    Ok((plan, result))
}

fn push_unique(dst: &mut Vec<String>, id: &str) {
    if !dst.iter().any(|x| x == id) {
        dst.push(id.to_owned());
    }
}

fn invalid(step: &PlanStep, field: &str) -> Error {
    Error::Value(format!("计划步骤 {} 的 {} 格式无效", step.id, field))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_job_can_still_identify_a_chemical_mining_port() {
        let mut plan = Plan::new("p7", "plastic-bar", 1.0);
        let mut step = PlanStep::new("s4", "mining", "coal");
        step.status = "done".into();
        step.jobs.push(42);
        step.params.insert("for".into(), json!("s3"));
        step.params.insert("ports".into(), json!(["in:coal"]));
        plan.steps.push(step);

        assert!(completed_mining_port(&plan, "p7:s3:in:coal", 42));
        assert!(!completed_mining_port(&plan, "p7:s3:coal", 42));
        assert!(!completed_mining_port(&plan, "p7:s3:in:coal", 43));
    }

    #[test]
    fn draft_existing_completed_retried_and_new_ports_without_rebuilding() {
        let mut plan = Plan::new("p9", "iron-plate", 1.0);
        let mut receiver = PlanStep::new("s1", "smelt", "smelt");
        receiver.status = "submitted".into();
        receiver.item = Some("iron-plate".into());
        receiver.params.insert(
            "_ports".into(),
            json!([
                {"port":"recorded", "items":["iron-ore"], "at":[10,2]},
                {"port":"done", "items":["iron-ore"], "at":[10,3]},
                {"port":"failed", "items":["coal"], "at":[10,4]},
                {"port":"new", "items":["iron-ore","coal"], "at":[10,5]},
                {"port":"nonraw", "items":["iron-plate"], "at":[10,6]},
                {"port":"unplaced", "items":["coal"], "at":null}
            ]),
        );
        plan.steps.push(receiver);
        for (id, port, status) in [("s2", "done", "done"), ("s3", "failed", "failed")] {
            let mut step = PlanStep::new(id, "mining", id);
            step.params = json!({"for":"s1","ports":[port]})
                .as_object()
                .unwrap()
                .clone();
            step.status = status.into();
            plan.steps.push(step);
        }
        let raw = HashSet::from(["iron-ore".into(), "coal".into()]);
        let supplied = HashSet::from(["p9:s1:recorded".into()]);
        let prepare = |plan| {
            draft_ports(
                plan,
                &raw,
                &supplied,
                "transport-belt",
                "underground-belt",
                "small-electric-pole",
            )
            .unwrap()
        };

        let (mut prepared, first) = prepare(&plan);
        assert_eq!(plan.step("s3").unwrap().status, "failed");
        assert_eq!(prepared.steps[1].id, "s4-mine-iron-plate");
        assert_eq!(prepared.steps[1].params["ports"], json!(["new"]));
        assert_eq!(prepared.steps[1].needs, ["s1"]);
        assert_eq!(prepared.step("s3").unwrap().status, "pending");
        assert_eq!(first.added, ["s4-mine-iron-plate"]);
        assert_eq!(first.retried, ["s3"]);
        assert_eq!(first.already_supplied, ["p9:s1:recorded", "p9:s1:done"]);
        prepared.step_mut("s3").unwrap().status = "submitted".into();
        let (_, second) = prepare(&prepared);
        assert!(second.added.is_empty());
        assert_eq!(second.already_supplied, ["p9:s1:recorded", "p9:s1:done"]);
        assert!(second.retried.is_empty());
        assert_eq!(second.pending, ["s3", "s4-mine-iron-plate"]);
    }
}
