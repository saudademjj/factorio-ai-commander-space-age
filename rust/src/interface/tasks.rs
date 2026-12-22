use super::{registry, tools};
use crate::execution::starter_line::refill;
use crate::core::{
    taskctl::{self, Control},
    Error, Json, Result,
};
use crate::execution::Runtime;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{atomic::Ordering, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone)]
struct Task {
    id: String,
    tool: String,
    args: Json,
    started: Option<Instant>,
    waiting_since: Option<Instant>,
    wait_limit: Duration,
    // Jobs that this task started, never the predecessor's watched jobs.
    jobs: Vec<i64>,
    watched_jobs: Vec<i64>,
    production_run: bool,
    priority: bool,
    continuing: bool,
    submitted_result: Option<Json>,
}

impl Task {
    fn brief(&self, status: &str) -> Json {
        json!({"task":self.id,"tool":self.tool,"args":self.args,"status":status,
            "secs":self.started.map_or(0.0, |at| at.elapsed().as_secs_f64())})
    }
}

#[derive(Default)]
struct Queue {
    queued: VecDeque<Task>,
    waiting: Vec<Task>,
    running: Option<(Task, Arc<Control>)>,
    recent: VecDeque<Json>,
    next: u64,
    stop: bool,
}

type State = (Mutex<Queue>, Condvar);

pub(super) struct Tasks {
    state: Arc<State>,
    worker: Option<JoinHandle<()>>,
    runtime: Arc<Runtime>,
}

pub(super) fn try_call(rt: &Runtime, name: &str, args: &Json) -> Result<Json> {
    let handler =
        tools::handler(name).ok_or_else(|| Error::Command(format!("未知工具: {name}")))?;
    let args = registry::mcp_arg_model(name, args).map_err(Error::Command)?;
    let parsed = registry::parse_tool_args(name, &args).map_err(Error::Command)?;
    tools::invoke(rt, name, &args, &parsed, handler)
}

pub(super) fn call(rt: &Runtime, name: &str, args: &Json) -> Json {
    try_call(rt, name, args).unwrap_or_else(tools::error)
}

impl Tasks {
    pub fn start(runtime: Arc<Runtime>) -> Self {
        let state = Arc::<State>::default();
        let (worker_state, worker_rt) = (state.clone(), runtime.clone());
        let worker = thread::spawn(move || work(&worker_state, &worker_rt));
        Self {
            state,
            worker: Some(worker),
            runtime,
        }
    }

    pub fn dispatch(&self, name: &str, args: &Json) -> Json {
        let result = self.try_dispatch(name, args);
        result.unwrap_or_else(tools::error)
    }

    fn try_dispatch(&self, name: &str, args: &Json) -> Result<Json> {
        let handler =
            tools::handler(name).ok_or_else(|| Error::Command(format!("未知工具: {name}")))?;
        let args = registry::mcp_arg_model(name, args).map_err(Error::Command)?;
        let parsed = registry::parse_tool_args(name, &args).map_err(Error::Command)?;
        if name == "world_events" {
            let id = parsed.get("task_id").as_str().unwrap_or("");
            match parsed.get("action").as_str() {
                Some("tasks") => return Ok(self.list()),
                Some("resume_refill") => return refill::resume(&self.runtime.logistics, id),
                Some("cancel_task") if id.starts_with("refill:") => return refill::cancel(&self.runtime.logistics, id),
                Some("cancel_task") => return self.cancel(id),
                Some("prioritize_task") => return self.prioritize(id),
                _ => {}
            }
        }
        let inline = match name {
            "world_observe" | "world_events" | "calc_ratio" | "chat_player" => true,
            "plan_factory" => parsed.p("tier") != "bus_seed" && parsed.p("build") != true
                && !matches!(parsed.get("goal_type").as_str(),Some("power"|"smelting"|"module")),
            "plan_defense" => parsed.get("action") == "status",
            "execute_plan" => parsed.p("action") == "ghost_status",
            "space_ops" => matches!(parsed.get("action").as_str(),Some("status"|"quotas")),
            "manage_engineers" => match parsed.get("action").as_str() {
                Some("status") => true,
                Some("control_agent") => matches!(
                    parsed
                        .p("agent_action")
                        .as_str()
                        .or_else(|| parsed.p("action").as_str())
                        .unwrap_or("status"),
                    "status" | "inventory"
                ),
                _ => false,
            },
            "plan_logistics" => match parsed.get("kind").as_str() {
                Some("trains_status" | "rail_network_status") => true,
                Some("check_mines") => parsed.p("repair") != true,
                Some("power_link") => parsed.p("dry_run") == true,
                _ => false,
            },
            _ => false,
        };
        if inline {
            return tools::invoke(&self.runtime, name, &args, &parsed, handler);
        }
        let (mutex, changed) = &*self.state;
        let mut state = mutex.lock().unwrap();
        if let Some(task) = state
            .queued
            .iter()
            .chain(state.waiting.iter())
            .chain(state.running.as_ref().map(|(task, _)| task))
            .find(|task| task.tool == name && task.args == args)
        {
            return Ok(json!({"task":task.id,"status":"already_queued"}));
        }
        state.next += 1;
        let id = format!("t{}", state.next);
        let seconds = parsed
            .p("step_timeout_s")
            .as_f64()
            .or_else(|| parsed.p("timeout_s").as_f64())
            .unwrap_or(600.0);
        let production_run = (name == "execute_plan"
            && parsed.p("action").as_str().unwrap_or("run") == "run")
            || (name == "plan_logistics" && parsed.get("kind") == "rail_direct")
            || (name == "plan_factory" && (parsed.p("build") == true
                || matches!(parsed.get("goal_type").as_str(), Some("power" | "smelting" | "module"))))
            || (name == "evolve_factory" && match parsed.get("action").as_str() {
                Some("add_beacons" | "upgrade_factory" | "fill_modules") => true,
                Some("add_meters" | "add_gas_sink") => parsed.p("apply") == true,
                Some("electrify_smelting") => parsed.p("apply") != false && !parsed.p("module_id").is_null(),
                _ => false,
            });
        let priority = name == "plan_defense"
            && matches!(parsed.get("action").as_str(), Some("repair" | "resupply"));
        let task = Task {
            id: id.clone(),
            tool: name.into(),
            args,
            started: None,
            waiting_since: None,
            wait_limit: Duration::from_secs_f64(seconds),
            jobs: vec![],
            watched_jobs: vec![],
            production_run,
            priority,
            continuing: false,
            submitted_result: None,
        };
        if priority {
            state.queued.push_front(task);
        } else {
            state.queued.push_back(task);
        }
        let position = state.queued.len();
        changed.notify_one();
        Ok(json!({"task":id,"status":"queued","position":position}))
    }

    pub fn busy(&self) -> bool {
        let state = self.state.0.lock().unwrap();
        refill::busy(&self.runtime.logistics) || state.running.is_some() || !state.queued.is_empty() || !state.waiting.is_empty()
    }

    fn list(&self) -> Json {
        let state = self.state.0.lock().unwrap();
        json!({"refill":refill::status(&self.runtime.logistics),"running":state.running.as_ref().map(|(task, _)| task.brief("running")),
            "queued":state.queued.iter().map(|t| t.brief("queued")).collect::<Vec<_>>(),
            "waiting":state.waiting.iter().map(|t| t.brief("waiting")).collect::<Vec<_>>(),
            "recent":state.recent})
    }

    fn cancel(&self, id: &str) -> Result<Json> {
        let mut state = self.state.0.lock().unwrap();
        if let Some((task, ctl)) = &state.running {
            if task.id == id {
                ctl.cancelled.store(true, Ordering::Relaxed);
                return Ok(json!({"cancelling":id}));
            }
        }
        let task = if let Some(index) = state.queued.iter().position(|t| t.id == id) {
            state.queued.remove(index).unwrap()
        } else if let Some(index) = state.waiting.iter().position(|t| t.id == id) {
            state.waiting.remove(index)
        } else {
            return Err(Error::Command(format!("没有活动任务 {id}")));
        };
        drop(state);
        let result = cancel_jobs(&self.runtime, &task.jobs);
        finish(
            &self.state,
            &self.runtime,
            task,
            "cancelled",
            result.clone(),
        );
        Ok(json!({"cancelled":id,"jobs":result}))
    }

    fn prioritize(&self, id: &str) -> Result<Json> {
        let mut state = self.state.0.lock().unwrap();
        let Some(index) = state.queued.iter().position(|t| t.id == id) else {
            return Err(Error::Command(format!("没有排队任务 {id}")));
        };
        let mut task = state.queued.remove(index).unwrap();
        task.priority = true;
        state.queued.push_front(task);
        self.state.1.notify_one();
        Ok(json!({"prioritized":id}))
    }
}

impl Drop for Tasks {
    fn drop(&mut self) {
        let mut state = self.state.0.lock().unwrap();
        state.stop = true;
        if let Some((_, ctl)) = &state.running {
            ctl.cancelled.store(true, Ordering::Relaxed);
        }
        self.state.1.notify_one();
        drop(state);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Queue {
    fn has_focused_construction(&self) -> bool {
        self.waiting.iter().any(|t| t.production_run && !t.jobs.is_empty())
    }

    fn next_task(&mut self, spare_engineer: bool) -> Option<Task> {
        if let Some(i) = self.queued.iter().position(|t| t.priority) {
            return self.queued.remove(i);
        }
        if let Some(i) = self.queued.iter().position(|t| t.continuing) {
            return self.queued.remove(i);
        }
        if self.has_focused_construction() && !spare_engineer {
            return None;
        }
        self.queued.pop_front()
    }
}

fn spare_engineer(rt: &Runtime) -> bool {
    let surface = rt.logistics.surface();
    let Ok(view) = rt.logistics.bridge().call("agent_status", json!({"surface":surface})) else {
        return false;
    };
    let rows = if view.is_array() { &view } else { &view["agents"] };
    let agents = crate::core::utils::lua_list(rows);
    let on_surface = |e: &&Json| e["alive"] == true && e["active"] == true && e["surface"] == surface;
    let available: Vec<_> = agents.iter().filter(on_surface).collect();
    available.len() > 1 && available.iter().any(|e| e["busy"] == false)
}

fn continuation_status(task: &Task, result: &Json) -> &'static str {
    if task.production_run && result["left"].as_array().is_some_and(|items| !items.is_empty()) {
        "partial"
    } else {
        "done"
    }
}

fn work(state: &State, rt: &Runtime) {
    let (mutex, changed) = state;
    let mut last_probe = Instant::now();
    let mut parallel_probe = None::<(Instant, bool)>;
    loop {
        let mut q = mutex.lock().unwrap();
        if q.stop {
            break;
        }
        if last_probe.elapsed() >= Duration::from_secs(2) && !q.waiting.is_empty() {
            last_probe = Instant::now();
            let waiting = q.waiting.clone();
            drop(q);
            let ready: Vec<_> = waiting
                .into_iter()
                .filter_map(|task| {
                    let states: Result<Vec<_>> =
                        task.watched_jobs.iter().map(|&id| rt.logistics.job_status(id)).collect();
                    if let Ok(states) = states {
                        if states.iter().all(|job| {
                            !matches!(job["state"].as_str(), Some("running" | "queued"))
                        }) {
                            return Some((task.id, Some(states)));
                        }
                    }
                    task.waiting_since
                        .is_some_and(|at| at.elapsed() >= task.wait_limit)
                        .then_some((task.id, None))
                })
                .collect();
            q = mutex.lock().unwrap();
            let mut finished = Vec::new();
            for (id, states) in ready {
                if let Some(i) = q.waiting.iter().position(|t| t.id == id) {
                    let mut task = q.waiting.remove(i);
                    if states.is_none() || task.submitted_result.is_some() {
                        finished.push((task, states));
                    } else {
                        task.continuing = task.production_run && !task.jobs.is_empty();
                        q.queued.push_back(task);
                    }
                }
            }
            drop(q);
            for (mut task, states) in finished {
                let (status, result) = if let Some(states) = states {
                    let success = states.iter().all(|job| job["state"] == "done");
                    let mut result = task.submitted_result.take().unwrap();
                    result["ok"] = json!(success);
                    result["job_status"] = json!(states);
                    (if success { continuation_status(&task, &result) } else { "failed" }, result)
                } else {
                    let jobs = cancel_jobs(rt, &task.jobs);
                    ("failed", json!({"error":"施工等待超时","jobs":jobs}))
                };
                finish(state, rt, task, status, result);
            }
            q = mutex.lock().unwrap();
            if q.stop {
                break;
            }
        }
        let needs_parallel = q.has_focused_construction()
            && !q.queued.is_empty()
            && !q.queued.iter().any(|t| t.priority || t.continuing);
        if needs_parallel && parallel_probe.is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(2)) {
            drop(q);
            parallel_probe = Some((Instant::now(), spare_engineer(rt)));
            q = mutex.lock().unwrap();
            if q.stop {
                break;
            }
        }
        let spare = needs_parallel && parallel_probe.is_some_and(|(_, yes)| yes);
        let Some(mut task) = q.next_task(spare) else {
            let idle = !q.has_focused_construction();
            drop(changed.wait_timeout(q, Duration::from_millis(500)).unwrap());
            if idle && !mutex.lock().unwrap().stop {
                refill::tick(&rt.logistics, false);
            }
            continue;
        };
        task.started.get_or_insert_with(Instant::now);
        task.continuing = false;
        task.priority = false;
        // A previously spare worker may have just taken the selected build.
        parallel_probe = None;
        let ctl = Arc::new(Control::default());
        q.running = Some((task.clone(), ctl.clone()));
        drop(q);
        let result = taskctl::run(ctl.clone(), || call(rt, &task.tool, &task.args));
        let mut q = mutex.lock().unwrap();
        q.running = None;
        let cancelled = ctl.cancelled.load(Ordering::Relaxed);
        let failed = result.get("error").is_some() || result["ok"] == false;
        let pending = &result["in_progress"];
        if !failed && !cancelled {
            let resume = matches!(pending["state"].as_str(), Some("running" | "queued"));
            let watches_foreign = resume && pending["plan"].as_str().is_some_and(|owner| result["plan"].as_str() != Some(owner));
            task.watched_jobs = if resume {
                let mut jobs: Vec<_> = pending["jobs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Json::as_i64)
                    .collect();
                if jobs.is_empty() {
                    jobs.extend(pending["job"].as_i64());
                }
                jobs
            } else {
                ctl.jobs.lock().unwrap().iter().copied().collect()
            };
            task.jobs = if watches_foreign {
                ctl.jobs.lock().unwrap().iter().copied().collect()
            } else {
                task.watched_jobs.clone()
            };
            if !task.watched_jobs.is_empty() {
                task.submitted_result = (!resume).then_some(result);
                task.waiting_since = Some(Instant::now());
                q.waiting.push(task);
                continue;
            }
        }
        drop(q);
        if cancelled {
            let mut jobs = ctl.jobs.lock().unwrap();
            jobs.extend(task.jobs.iter().copied());
            let jobs: Vec<_> = jobs.iter().copied().collect();
            finish(state, rt, task, "cancelled", cancel_jobs(rt, &jobs));
        } else {
            let status = if failed { "failed" } else { continuation_status(&task, &result) };
            finish(state, rt, task, status, result);
        }
    }
}

fn cancel_jobs(rt: &Runtime, jobs: &[i64]) -> Json {
    json!(jobs
        .iter()
        .map(|&id| {
            let result = rt
                .logistics
                .job_status(id)
                .and_then(|job| {
                    if matches!(
                        job["state"].as_str(),
                        Some("running" | "queued" | "blocked")
                    ) {
                        rt.logistics.bridge().call("job_cancel", json!({"id":id}))
                    } else {
                        Ok(job)
                    }
                })
                .unwrap_or_else(tools::error);
            json!({"job":id,"result":result})
        })
        .collect::<Vec<_>>())
}

fn finish(state: &State, rt: &Runtime, task: Task, status: &str, result: Json) {
    let mut brief = task.brief(status);
    let text = result.to_string();
    brief["result"] = json!(text.chars().take(2400).collect::<String>());
    let mut q = state.0.lock().unwrap();
    q.recent.push_back(brief.clone());
    if q.recent.len() > 5 {
        q.recent.pop_front();
    }
    drop(q);
    rt.watcher.push_local(&format!("task_{status}"), brief, 3);
}


#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str) -> Task {
        Task {
            id:id.into(),
            tool:"execute_plan".into(),
            args:json!({}),
            started:None,
            waiting_since:None,
            wait_limit:Duration::from_secs(10),
            jobs:vec![],
            watched_jobs:vec![],
            production_run:true,
            priority:false,
            continuing:false,
            submitted_result:None,
        }
    }

    #[test]
    fn single_engineer_keeps_the_unfinished_plan_before_later_builds() {
        let mut q = Queue::default();
        let mut original = task("A");
        original.jobs.push(41);
        original.watched_jobs.push(41);
        q.waiting.push(original);
        q.queued.push_back(task("B"));
        assert!(q.next_task(false).is_none());
        let mut original = q.waiting.pop().unwrap();
        original.continuing = true;
        q.queued.push_back(original);
        assert_eq!(q.next_task(false).unwrap().id,"A");
        assert_eq!(q.next_task(false).unwrap().id,"B");
    }

    #[test]
    fn explicit_priority_spare_engineers_and_foreign_waits_still_progress() {
        let mut q = Queue::default();
        let mut original = task("A");
        original.jobs.push(41);
        original.watched_jobs.push(41);
        q.waiting.push(original);
        let mut urgent = task("urgent");
        urgent.priority = true;
        q.queued.extend([task("B"),urgent]);
        assert_eq!(q.next_task(false).unwrap().id,"urgent");
        assert_eq!(q.next_task(true).unwrap().id,"B");
        q.waiting[0].jobs.clear();
        q.queued.push_back(task("C"));
        assert_eq!(q.next_task(false).unwrap().id,"C");
    }

    #[test]
    fn a_partial_plan_is_not_announced_as_complete() {
        let task = task("A");
        assert_eq!(continuation_status(&task,&json!({"left":["second"]})),"partial");
        assert_eq!(continuation_status(&task,&json!({"left":[]})),"done");
    }
}
