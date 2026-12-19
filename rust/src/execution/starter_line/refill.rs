//! Idle workers and construction boundaries share one clock and the same game lease.
use super::*;
use crate::core::taskctl;
use std::sync::{atomic::Ordering, Arc};
use std::time::{Duration, Instant};

const STOP: &str = "_refill_cancelled";
fn enabled(p: &PlanRecord) -> bool {
    active(p) && p.plan.steps[0].params.get(STOP) != Some(&Json::Bool(true))
}

fn current(ctx: &LogisticsContext) -> Option<Plan> {
    ctx.with_snap(|s| {
        s.plans
            .values()
            .find(|p| enabled(p))
            .map(|p| p.plan.clone())
    })
    .flatten()
}

pub(crate) fn status(ctx: &LogisticsContext) -> Json {
    let Some(plan) = current(ctx) else {
        return Json::Null;
    };
    let state = ctx.refill.lock().unwrap();
    json!({"task":format!("refill:{}",plan.id), "plan":plan.id,
        "status":if state.running.is_some() {"running"} else if state.error.is_some() {"retry"} else {"monitoring"},
        "failure":state.error, "failures":state.failures,
        "next_check_s":state.next.map(|at|at.saturating_duration_since(Instant::now()).as_secs())})
}

fn preference(record: &PlanRecord, stop: bool) -> Result<PlanRecord> {
    if !active(record) {
        return Err(Error::Command("没有这条运行中的小产线".into()));
    }
    let mut new = record.clone();
    if stop {
        new.plan.steps[0].params.insert(STOP.into(), json!(true));
    } else {
        new.plan.steps[0].params.shift_remove(STOP);
    }
    Ok(new)
}

fn set_preference(ctx: &LogisticsContext, task: &str, stop: bool) -> Result<()> {
    let id = task.strip_prefix("refill:").filter(|id| !id.is_empty())
        .ok_or_else(|| Error::Command("补料任务号无效".into()))?;
    let store = district::store(ctx)?;
    let _guard = store.lock_game_mutation(Some(&ctx.surface()))?;
    let p = super::super::plan_run::record(ctx, id)?;
    let new = preference(&p, stop)?;
    let mut tx = crate::world::WorldTransaction::new(format!("refill:{id}"));
    tx.expected_plans.insert(id.into(), Some(p));
    tx.upsert_plans.push(new);
    store.commit_tx(&tx, Some(&ctx.surface()))?;
    if !stop {
        *ctx.refill.lock().unwrap() = Default::default();
    }
    Ok(())
}

pub(crate) fn resume(ctx: &LogisticsContext, task: &str) -> Result<Json> {
    set_preference(ctx, task, false)?;
    Ok(json!({"resumed":task}))
}

pub(crate) fn cancel(ctx: &LogisticsContext, task: &str) -> Result<Json> {
    let id = task
        .strip_prefix("refill:")
        .ok_or_else(|| Error::Command("补料任务号无效".into()))?;
    {
        let clock = ctx.refill.lock().unwrap();
        if clock.id == id {
            if let Some(ctl) = &clock.running {
                ctl.cancelled.store(true, Ordering::Relaxed);
            }
        }
    }
    set_preference(ctx, task, true)?;
    Ok(json!({"cancelled":task,"next":"可用 world_events 的 resume_refill 和原任务号重新开启"}))
}

fn dispatch_allowed(plan: &Plan, jobs: &Json) -> bool {
    pending_retirement(crate::core::utils::lua_list(jobs), &format!("retire:{}", plan.id)).is_none()
}

fn early(report: &Json) -> bool {
    report["min_fuel"].as_i64().is_some_and(|n| n < 20)
        || report["copper_plates"].as_i64().is_some_and(|n| n < 225)
}
fn retry(failures: u32) -> u64 {
    5 << failures.saturating_sub(1).min(5)
}

pub(crate) fn busy(ctx: &LogisticsContext) -> bool {
    let clock = ctx.refill.lock().unwrap();
    clock.running.is_some() || clock.quiet_until.is_some_and(|t| t > Instant::now())
}

pub(crate) fn tick(ctx: &LogisticsContext, locked: bool) {
    let now = Instant::now();
    if ctx.refill.lock().unwrap().next.is_some_and(|t| t > now) {
        return;
    }
    let surf = ctx.surface();
    if crate::rules::surface_ctx::canonical_planet(&surf) != "nauvis" {
        return;
    }
    let Ok(store) = district::store(ctx) else {
        return;
    };
    if !store.path_for(Some(&surf)).is_file() || current(ctx).is_none() {
        ctx.refill.lock().unwrap().next = Some(now + Duration::from_secs(4));
        return;
    }
    let _lease = if locked {
        None
    } else {
        let Ok(Some(g)) = store.try_lock_game_mutation(Some(&surf)) else {
            return;
        };
        Some(g)
    };
    let Some(plan) = current(ctx) else { return };
    {
        let mut state = ctx.refill.lock().unwrap();
        if state.id != plan.id {
            *state = Default::default();
            state.id = plan.id.clone();
        }
        if state.next.is_some_and(|at| at > Instant::now()) {
            return;
        }
        state.next = Some(now + Duration::from_secs(3));
    }
    let result = (|| -> Result<()> {
        ctx.bridge().begin_request();
        // 调用超时后游戏端可能仍在拆除。
        if !early(&stock(ctx, &plan)?) || !dispatch_allowed(&plan, &ctx.bridge().call("job_status", json!({}))?) {
            return Ok(());
        }
        let worker = Character::new(ctx, ctx.settings().agent_id, 90.);
        let s = worker.command("status", json!({}))?;
        if s["alive"] != true || s["surface"] != surf {
            return Err(Error::Command("请复活工程师并调回母星".into()));
        }
        if s["state"] != "IDLE" || s["queue"] != 0 || !s["task"].is_null() {
            return Ok(());
        }
        let ctl = Arc::new(taskctl::Control::default());
        ctx.refill.lock().unwrap().running = Some(ctl.clone());
        let run = || supply(ctx, &plan, 90.).map(|_| ());
        if taskctl::is_managed() {
            run()
        } else {
            taskctl::run(ctl, run)
        }
    })();
    let mut state = ctx.refill.lock().unwrap();
    if state.running.take().is_some() {
        state.quiet_until = Some(Instant::now() + Duration::from_secs(1));
    }
    let delay = match result {
        Ok(()) => {
            state.error = None;
            state.failures = 0;
            3
        }
        Err(err) => {
            state.failures = state.failures.saturating_add(1);
            let delay = retry(state.failures);
            let reason = format!("{err}。请检查供电、铜矿出货、工程师及背包，恢复后自动重试");
            if state.error.as_ref() != Some(&reason) {
                eprintln!("红瓶补料 {} 暂停，{delay} 秒后重试。{reason}", plan.id);
            }
            state.error = Some(reason);
            delay
        }
    };
    state.next = Some(Instant::now() + Duration::from_secs(delay));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reserve_precedes_the_warning() {
        assert!(early(&supply_report("p1", Some(224), 45)));
        assert!(early(&supply_report("p1", None, 19)));
        assert!(!early(&supply_report("p1", Some(225), 20)));
    }
    #[test]
    fn failures_back_off_with_a_cap() {
        assert_eq!(
            [1, 2, 3, 4, 5, 6, 100].map(retry),
            [5, 10, 20, 40, 80, 160, 160]
        );
    }
    #[test]
    fn cancelled_or_abandoned_never_dispatch() {
        let mut plan = Plan::new("p1", START, 0.5);
        plan.steps
            .push(crate::world::PlanStep::new("s1", "standalone", "红瓶"));
        let mut p = PlanRecord {
            plan_id: "p1".into(),
            product: START.into(),
            status: "done".into(),
            rate: 0.5,
            plan,
            pending_hooks: vec![],
        };
        assert!(enabled(&p));
        p.status = "abandoned".into();
        assert!(!enabled(&p));
        p.status = "done".into();
        let stopped = preference(&p, true).unwrap();
        assert!(!enabled(&stopped));
        for state in ["failed", "cancelled", "running"] {
            let jobs = json!([{"label":"retire:p1","state":state,"id":5}]);
            assert_eq!(enabled(&p) && dispatch_allowed(&p.plan, &jobs), state != "running");
            assert!(!(enabled(&stopped) && dispatch_allowed(&stopped.plan, &jobs)));
        }
        assert!(enabled(&preference(&stopped, false).unwrap()));
        p.plan.steps[0].params.insert("_retired".into(), json!(true));
        assert!(preference(&p, false).is_err());
    }
}
