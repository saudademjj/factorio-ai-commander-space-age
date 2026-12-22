//! 后台低开销事件监听：每 200 ms 只问一次 events_summary，
//! 有新事件才拉正文；按 (类型, 合并键) 合并；只有 wake_types 会唤醒大模型，并受冷却与合并窗口约束。

use crate::core::config::WatchSettings;
use crate::core::rcon::Bridge;
use crate::core::utils::{as_i64, as_str_lossy, truthy, Json, JsonExt, Map};
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// threading.Event 的等价物。
#[derive(Default)]
pub struct Flag {
    m: Mutex<bool>,
    c: Condvar,
}

impl Flag {
    pub fn set(&self) {
        *self.m.lock().unwrap() = true;
        self.c.notify_all();
    }
    pub fn clear(&self) {
        *self.m.lock().unwrap() = false;
    }
    pub fn is_set(&self) -> bool {
        *self.m.lock().unwrap()
    }
    /// 等到被置位或超时；返回是否已置位。
    pub fn wait(&self, timeout_s: f64) -> bool {
        let g = self.m.lock().unwrap();
        if *g {
            return true;
        }
        let (g, _) = self.c.wait_timeout_while(g, Duration::from_secs_f64(timeout_s.max(0.0)), |v| !*v).unwrap();
        *g
    }
}

#[derive(Debug, Clone)]
pub struct MergedEvent {
    pub kind: String,
    pub key: String,
    pub count: i64,
    pub first_tick: i64,
    pub last_tick: i64,
    pub prio: i64,
    pub data: Map,
}

impl MergedEvent {
    pub fn brief(&self) -> Json {
        let mut m = Map::new();
        m.insert("type".into(), json!(self.kind));
        m.insert("tick".into(), json!(self.last_tick));
        for (k, v) in &self.data {
            m.insert(k.clone(), v.clone());
        }
        if self.count > 1 {
            m.insert("count".into(), json!(self.count));
            m.insert("since".into(), json!(self.first_tick));
        }
        Value::Object(m)
    }
}

fn floordiv(a: i64, b: i64) -> i64 {
    a.div_euclid(b)
}

/// 同一类事件里哪些可以合并。
pub fn merge_key(ev: &Json) -> String {
    let t = as_str_lossy(ev.key("type").unwrap_or(&Value::Null));
    let d = ev.key("data").filter(|v| truthy(v)).cloned().unwrap_or(json!({}));
    let surf = d.opt("surface").filter(|v| truthy(v)).map(as_str_lossy);
    let s_pre = match &surf {
        Some(s) if s != "nauvis" => format!("{}:", s),
        _ => String::new(),
    };
    let g = |k: &str| d.key(k).map(as_str_lossy).unwrap_or_else(|| "None".into());
    if t == "player_chat" {
        return format!("chat:{}", ev.key("seq").map(as_str_lossy).unwrap_or_else(|| "None".into()));
    }
    if t.starts_with("task_") {
        return format!("task:{}", g("task"));
    }
    if t.starts_with("job_") {
        return format!("job:{}", g("id"));
    }
    if t == "under_attack" || t == "entity_destroyed" {
        let pos = d.or_else("pos", d.key("position").unwrap_or(&Value::Null)).clone();
        if pos.is_object() && pos.key("x").is_some() {
            let x = pos.key("x").and_then(as_i64).unwrap_or(0);
            let y = pos.key("y").and_then(as_i64).unwrap_or(0);
            return format!("{}{}:{},{}", s_pre, t, floordiv(x, 64), floordiv(y, 64));
        }
        return format!("{}{}", s_pre, t);
    }
    if t.starts_with("agent_") {
        let a = d.or_else("agent", d.key("id").unwrap_or(&Value::Null)).clone();
        return format!("{}{}:{}", s_pre, t, as_str_lossy(&a));
    }
    if t == "research_finished" {
        return format!("research:{}", g("tech"));
    }
    const PLANET_TYPES: [&str; 11] = [
        "turret_low_ammo", "defense_damaged", "low_power", "entities_frozen", "thermal_frozen", "lightning_unprotected",
        "lightning_uncovered", "demolisher_threat", "demolisher_territory", "spore_attack", "asteroid_damage",
    ];
    if let Some(s) = &surf {
        if PLANET_TYPES.contains(&t.as_str()) {
            return format!("{}:{}", t, s);
        }
        if s != "nauvis" {
            return format!("{}:{}", t, s);
        }
    }
    t
}

struct Inner {
    events: IndexMap<String, MergedEvent>,
    order: Vec<String>,
    wake_types: BTreeSet<String>,
    wake_cd_keys: IndexMap<String, String>,
    last_wake: HashMap<String, f64>,
    first_pending: Option<f64>,
    blocked: IndexMap<i64, f64>,
}

pub struct EventWatcher {
    pub bridge: Arc<dyn Bridge>,
    pub s: WatchSettings,
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
    inner: Mutex<Inner>,
    pub wake: Flag,
    stop: AtomicBool,
    running: AtomicBool,
    pub errors: AtomicU64,
    pub last_error: Mutex<String>,
    pub polls: AtomicU64,
}

impl EventWatcher {
    pub fn new(bridge: Arc<dyn Bridge>, settings: WatchSettings) -> Self {
        Self::with_clock(bridge, settings, Box::new(crate::core::utils::mono_s))
    }

    pub fn with_clock(bridge: Arc<dyn Bridge>, settings: WatchSettings, clock: Box<dyn Fn() -> f64 + Send + Sync>) -> Self {
        EventWatcher {
            bridge,
            s: settings,
            clock,
            inner: Mutex::new(Inner {
                events: IndexMap::new(),
                order: vec![],
                wake_types: BTreeSet::new(),
                wake_cd_keys: IndexMap::new(),
                last_wake: HashMap::new(),
                first_pending: None,
                blocked: IndexMap::new(),
            }),
            wake: Flag::default(),
            stop: AtomicBool::new(false),
            running: AtomicBool::new(false),
            errors: AtomicU64::new(0),
            last_error: Mutex::new(String::new()),
            polls: AtomicU64::new(0),
        }
    }

    /// 问一次摘要，有事件就拉回来合并。返回新拉到的事件数。
    pub fn poll_once(&self) -> crate::core::Result<i64> {
        self.polls.fetch_add(1, Ordering::Relaxed);
        let summ = self.bridge.call("events_summary", json!({}))?;
        let mut n = 0;
        if summ.i64_or("pending", 0) > 0 {
            let got = self.bridge.call("poll_events", json!({"max": 64}))?;
            if let Some(Value::Array(evs)) = got.key("events") {
                for ev in evs {
                    self.ingest(ev);
                    n += 1;
                }
            }
            if got.truthy_key("dropped") {
                self.ingest(&json!({"type": "events_dropped", "tick": 0, "prio": 1, "data": {"n": got.key("dropped").cloned().unwrap_or(Value::Null)}}));
            }
        }
        self.check_blocked();
        self.decide_wake();
        Ok(n)
    }

    fn wake_channel(&self, kind: &str, data: &Map) -> Option<(String, String)> {
        let wake_kind = if kind == "job_still_blocked" {
            "job_blocked"
        } else if self.s.wake_types.iter().any(|w| w == kind)
            || kind == "player_chat"
            || kind.starts_with("task_")
        {
            kind
        } else {
            return None;
        };
        let surf = data.get("surface").filter(|v| truthy(v)).map(as_str_lossy);
        let cd_key = match surf {
            Some(s) if s != "nauvis" => format!("{wake_kind}:{s}"),
            _ => wake_kind.to_string(),
        };
        Some((wake_kind.to_string(), cd_key))
    }

    fn ingest(&self, ev: &Json) {
        let t = as_str_lossy(ev.key("type").unwrap_or(&Value::Null));
        let key = merge_key(ev);
        let tick = ev.or_else("last_tick", ev.or_else("tick", &json!(0))).clone();
        let tick = as_i64(&tick).unwrap_or(0);
        let data: Map = ev.obj("data").cloned().unwrap_or_default();
        let now = (self.clock)();
        let mut g = self.inner.lock().unwrap();
        let cnt = ev.i64_or("count", 1);
        if let Some(cur) = g.events.get_mut(&key) {
            cur.count += cnt;
            cur.last_tick = cur.last_tick.max(tick);
            for (k, v) in &data {
                cur.data.insert(k.clone(), v.clone());
            }
            cur.kind = t.clone();
        } else {
            let first = ev.opt("tick").filter(|v| truthy(v)).and_then(as_i64).unwrap_or(tick);
            g.events.insert(
                key.clone(),
                MergedEvent { kind: t.clone(), key: key.clone(), count: cnt, first_tick: first, last_tick: tick, prio: ev.i64_or("prio", 1), data: data.clone() },
            );
            g.order.push(key.clone());
        }
        if let Some((wake_kind, cd_key)) = self.wake_channel(&t, &data) {
            g.wake_types.insert(wake_kind.clone());
            g.wake_cd_keys.insert(cd_key, wake_kind);
            if g.first_pending.is_none() {
                g.first_pending = Some(now);
            }
        }
        if let Some(id) = data.get("id").filter(|v| !v.is_null()).and_then(as_i64) {
            if t == "job_blocked" {
                g.blocked.insert(id, now);
            }
            if t == "job_done" || t == "job_failed" {
                g.blocked.shift_remove(&id);
            }
        }
    }

    fn check_blocked(&self) {
        let now = (self.clock)();
        let items: Vec<(i64, f64)> = self.inner.lock().unwrap().blocked.iter().map(|(k, v)| (*k, *v)).collect();
        for (jid, since) in items {
            if now - since < self.s.missing_materials_rewake_s {
                continue;
            }
            let st = match self.bridge.call("job_status", json!({"id": jid})) {
                Ok(s) => s,
                Err(e) => {
                    crate::log_debug!("fai.watcher", "job_status {}: {}", jid, e);
                    self.inner.lock().unwrap().blocked.shift_remove(&jid);
                    continue;
                }
            };
            if st.key("state").and_then(|v| v.as_str()) != Some("blocked") {
                self.inner.lock().unwrap().blocked.shift_remove(&jid);
                continue;
            }
            self.inner.lock().unwrap().blocked.insert(jid, now);
            self.ingest(&json!({"type": "job_still_blocked", "tick": 0, "prio": 1, "data": {"id": jid, "missing": st.key("missing").cloned().unwrap_or(Value::Null)}}));
        }
    }

    fn decide_wake(&self) {
        let now = (self.clock)();
        let g = self.inner.lock().unwrap();
        if g.wake_types.is_empty() {
            return;
        }
        if g.wake_types.contains("player_chat") || g.wake_types.iter().any(|t| t.starts_with("task_")) {
            self.wake.set();
            return;
        }
        let ready = g.wake_cd_keys.iter().any(|(ck, t)| {
            now - g.last_wake.get(ck).copied().unwrap_or(-1e18) >= self.s.type_cooldown_s.get(t).copied().unwrap_or(0.0)
        });
        let waited = now - g.first_pending.unwrap_or(now);
        if ready && waited >= self.s.coalesce_window_s {
            self.wake.set();
        }
    }

    /// 上层推入本地事件：不经游戏，按聊天同等优先级立即唤醒。
    pub fn push_local(&self, ev_type: &str, data: Json, prio: i64) {
        self.ingest(&json!({"type": ev_type, "tick": 0, "prio": prio, "data": data}));
        self.decide_wake();
    }

    /// 取走合并后的事件（聊天和高优先级在前），并清掉唤醒标记；exclude_types 里的留在缓冲里。
    pub fn take(&self, max_events: usize, exclude_types: &[&str]) -> Json {
        let now = (self.clock)();
        let out = {
            let mut g = self.inner.lock().unwrap();
            let mut evs: Vec<MergedEvent> = g.order.iter().filter_map(|k| g.events.get(k).cloned()).collect();
            evs.sort_by(|a, b| b.prio.cmp(&a.prio).then(a.last_tick.cmp(&b.last_tick)));
            let kept: Vec<MergedEvent> = evs.iter().filter(|e| exclude_types.contains(&e.kind.as_str())).cloned().collect();
            let cand: Vec<MergedEvent> = evs.iter().filter(|e| !exclude_types.contains(&e.kind.as_str())).cloned().collect();
            let taken: Vec<MergedEvent> = cand.iter().take(max_events).cloned().collect();
            let rest: Vec<MergedEvent> = cand.iter().skip(max_events).cloned().chain(kept.iter().cloned()).collect();
            g.events = rest.iter().map(|e| (e.key.clone(), e.clone())).collect();
            g.order = rest.iter().map(|e| e.key.clone()).collect();

            let mut remaining_wake_types = BTreeSet::new();
            let mut remaining_cd_keys: IndexMap<String, String> = IndexMap::new();
            for e in &rest {
                if let Some((wake_kind, cd_key)) = self.wake_channel(&e.kind, &e.data) {
                    remaining_wake_types.insert(wake_kind.clone());
                    remaining_cd_keys.insert(cd_key, wake_kind);
                }
            }
            for (cd_key, _) in std::mem::take(&mut g.wake_cd_keys) {
                if !remaining_cd_keys.contains_key(&cd_key) {
                    g.last_wake.insert(cd_key, now);
                }
            }
            g.wake_cd_keys = remaining_cd_keys;
            g.wake_types = remaining_wake_types;
            self.wake.clear();
            let taken_wakeable = taken
                .iter()
                .any(|e| self.wake_channel(&e.kind, &e.data).is_some());
            if g.wake_types.is_empty() {
                g.first_pending = None;
            } else if taken_wakeable || g.first_pending.is_none() {
                g.first_pending = Some(now);
            }
            let mut out = json!({"events": taken.iter().map(|e| e.brief()).collect::<Vec<_>>(), "more": cand.len() - taken.len()});
            if !kept.is_empty() {
                out["deferred"] = json!(kept.len());
            }
            out
        };
        self.decide_wake();
        out
    }

    pub fn summary(&self) -> Json {
        let g = self.inner.lock().unwrap();
        json!({"pending": g.order.len(), "wake": g.wake_types.iter().cloned().collect::<Vec<_>>()})
    }

    pub fn start(self: &Arc<Self>) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop.store(false, Ordering::SeqCst);
        let me = self.clone();
        std::thread::Builder::new()
            .name("fai-watcher".into())
            .spawn(move || {
                let mut backoff = me.s.poll_interval_s;
                while !me.stop.load(Ordering::SeqCst) {
                    match me.poll_once() {
                        Ok(_) => backoff = me.s.poll_interval_s,
                        Err(e) => {
                            me.errors.fetch_add(1, Ordering::Relaxed);
                            *me.last_error.lock().unwrap() = e.to_string().chars().take(200).collect();
                            crate::log_warn!("fai.watcher", "事件轮询失败：{}", e);
                            backoff = 10f64.min((backoff * 2.0).max(1.0));
                        }
                    }
                    // stop 可能在等待期间被置位：分段睡眠以便及时退出
                    let mut left = backoff;
                    while left > 0.0 && !me.stop.load(Ordering::SeqCst) {
                        let step = left.min(0.1);
                        std::thread::sleep(Duration::from_secs_f64(step));
                        left -= step;
                    }
                }
                me.running.store(false, Ordering::SeqCst);
            })
            .ok();
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::rcon::BridgeStats;
    use std::collections::VecDeque;

    struct StubBridge {
        replies: Mutex<VecDeque<(String, Json)>>,
    }

    impl StubBridge {
        fn new(replies: Vec<(&str, Json)>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(
                    replies
                        .into_iter()
                        .map(|(cmd, val)| (cmd.to_string(), val))
                        .collect(),
                ),
            })
        }
    }

    impl Bridge for StubBridge {
        fn call(&self, cmd: &str, _args: Json) -> crate::core::Result<Json> {
            let mut q = self.replies.lock().unwrap();
            if let Some(pos) = q.iter().position(|(c, _)| c == cmd) {
                return Ok(q.remove(pos).unwrap().1);
            }
            if cmd == "events_summary" {
                return Ok(json!({"pending": 0}));
            }
            Ok(json!({}))
        }
        fn raw(&self, _command: &str) -> crate::core::Result<String> {
            Ok(String::new())
        }
        fn stats(&self) -> BridgeStats {
            BridgeStats::default()
        }
        fn close(&self) {}
    }

    fn make_watcher(bridge: Arc<dyn Bridge>, settings: WatchSettings) -> (EventWatcher, Arc<Mutex<f64>>) {
        let now = Arc::new(Mutex::new(100.0_f64));
        let clk = now.clone();
        let watcher = EventWatcher::with_clock(
            bridge,
            settings,
            Box::new(move || *clk.lock().unwrap()),
        );
        (watcher, now)
    }

    #[test]
    fn per_surface_cooldown_is_recorded_when_only_one_planet_is_taken() {
        let mut settings = WatchSettings::default();
        settings.coalesce_window_s = 0.0;
        let (w, now) = make_watcher(StubBridge::new(vec![]), settings);

        w.ingest(&json!({"type": "low_power", "tick": 10, "prio": 1, "data": {"surface": "nauvis"}}));
        w.ingest(&json!({"type": "low_power", "tick": 20, "prio": 1, "data": {"surface": "vulcanus"}}));
        w.decide_wake();
        assert!(w.wake.is_set());

        // Take only nauvis (earlier tick); vulcanus stays buffered.
        let batch = w.take(1, &[]);
        assert_eq!(batch["events"].as_array().unwrap().len(), 1);
        assert_eq!(batch["events"][0]["surface"], "nauvis");
        assert_eq!(batch["more"], 1);
        {
            let g = w.inner.lock().unwrap();
            assert_eq!(g.last_wake.get("low_power").copied(), Some(100.0));
            assert!(!g.last_wake.contains_key("low_power:vulcanus"));
            assert!(g.wake_cd_keys.contains_key("low_power:vulcanus"));
            assert!(!g.wake_cd_keys.contains_key("low_power"));
        }
        // Vulcanus is not on cooldown and coalesce_window_s == 0, so wake is re-evaluated as ready.
        assert!(w.wake.is_set());

        // Consume vulcanus as well; now both surfaces are on cooldown.
        let batch2 = w.take(10, &[]);
        assert_eq!(batch2["events"][0]["surface"], "vulcanus");
        assert!(!w.wake.is_set());

        // A new nauvis low_power within 60s must stay suppressed by nauvis cooldown.
        *now.lock().unwrap() = 110.0;
        w.ingest(&json!({"type": "low_power", "tick": 30, "prio": 1, "data": {"surface": "nauvis"}}));
        w.decide_wake();
        assert!(!w.wake.is_set());

        // After 60s, nauvis wakes again.
        *now.lock().unwrap() = 160.0;
        w.decide_wake();
        assert!(w.wake.is_set());
    }

    #[test]
    fn job_still_blocked_retains_wake_signal_when_deferred_or_truncated() {
        let mut settings = WatchSettings::default();
        settings.coalesce_window_s = 0.0;
        settings.missing_materials_rewake_s = 10.0;
        let bridge = StubBridge::new(vec![
            ("job_status", json!({"state": "blocked", "missing": {"iron-plate": 20}})),
        ]);
        let (w, now) = make_watcher(bridge, settings);

        // Register blocked job at t=100, take initial job_blocked.
        w.ingest(&json!({"type": "job_blocked", "tick": 1, "prio": 1, "data": {"id": 42}}));
        let _ = w.take(10, &[]);
        assert!(!w.wake.is_set());

        // Advance past missing_materials_rewake_s so check_blocked emits job_still_blocked.
        *now.lock().unwrap() = 120.0;
        w.check_blocked();
        w.decide_wake();
        assert!(w.wake.is_set());

        // Defer job_still_blocked via exclude_types; wake must remain active.
        let deferred = w.take(10, &["job_still_blocked"]);
        assert_eq!(deferred["events"].as_array().unwrap().len(), 0);
        assert_eq!(deferred["deferred"], 1);
        assert_eq!(w.summary()["wake"], json!(["job_blocked"]));
        assert!(w.wake.is_set());

        // Truncate via max_events=1 behind a higher-priority event; job_still_blocked remains buffered and wakeable.
        w.ingest(&json!({"type": "player_chat", "seq": 1, "tick": 2, "prio": 10, "data": {"text": "hi"}}));
        let truncated = w.take(1, &[]);
        assert_eq!(truncated["events"][0]["type"], "player_chat");
        assert_eq!(truncated["more"], 1);
        assert_eq!(w.summary()["wake"], json!(["job_blocked"]));
        assert!(w.wake.is_set());
    }

    #[test]
    fn truncated_backlog_respects_cooldown_and_coalesce_while_chat_and_tasks_wake_immediately() {
        let mut settings = WatchSettings::default();
        settings.coalesce_window_s = 3.0;
        let (w, now) = make_watcher(StubBridge::new(vec![]), settings);

        // Establish low_power cooldown at t=100.
        w.ingest(&json!({"type": "low_power", "tick": 1, "prio": 1, "data": {"surface": "nauvis"}}));
        *now.lock().unwrap() = 103.0;
        w.decide_wake();
        assert!(w.wake.is_set());
        let _ = w.take(10, &[]);

        // At t=110 (still inside 60s low_power cooldown), buffer low_power + player_chat.
        *now.lock().unwrap() = 110.0;
        w.ingest(&json!({"type": "low_power", "tick": 2, "prio": 1, "data": {"surface": "nauvis"}}));
        w.ingest(&json!({"type": "player_chat", "seq": 1, "tick": 3, "prio": 10, "data": {"text": "ping"}}));
        w.decide_wake();
        assert!(w.wake.is_set());

        // Taking only player_chat leaves low_power in backlog; cooldown must prevent immediate re-wake.
        let batch = w.take(1, &[]);
        assert_eq!(batch["events"][0]["type"], "player_chat");
        assert_eq!(batch["more"], 1);
        assert!(!w.wake.is_set());

        // Test coalesce window throttling for zero-cooldown events truncated by max_events.
        *now.lock().unwrap() = 200.0;
        let _ = w.take(10, &[]);
        w.ingest(&json!({"type": "research_finished", "tick": 10, "prio": 2, "data": {"tech": "steel-processing"}}));
        w.ingest(&json!({"type": "research_finished", "tick": 11, "prio": 2, "data": {"tech": "automation-2"}}));
        *now.lock().unwrap() = 203.0;
        w.decide_wake();
        assert!(w.wake.is_set());

        let first = w.take(1, &[]);
        assert_eq!(first["events"].as_array().unwrap().len(), 1);
        assert_eq!(first["more"], 1);
        // Must wait coalesce_window_s before re-waking for the remaining research_finished event.
        assert!(!w.wake.is_set());
        *now.lock().unwrap() = 206.0;
        w.decide_wake();
        assert!(w.wake.is_set());
        let _ = w.take(10, &[]);

        // A remaining task_* event after truncation still wakes immediately without waiting coalesce_window_s.
        *now.lock().unwrap() = 220.0;
        w.ingest(&json!({"type": "player_chat", "seq": 2, "tick": 20, "prio": 10, "data": {"text": "first"}}));
        w.ingest(&json!({"type": "task_done", "tick": 21, "prio": 5, "data": {"task": "t1"}}));
        let top = w.take(1, &[]);
        assert_eq!(top["events"][0]["type"], "player_chat");
        assert!(w.wake.is_set());
    }

    #[test]
    fn taking_only_non_wakeable_events_does_not_reset_first_pending() {
        let mut settings = WatchSettings::default();
        settings.coalesce_window_s = 3.0;
        let (w, now) = make_watcher(StubBridge::new(vec![]), settings);

        // Buffer a wakeable event at t=100 (coalesce expires at t=103).
        w.ingest(&json!({"type": "research_finished", "tick": 1, "prio": 1, "data": {"tech": "optics"}}));
        assert_eq!(w.inner.lock().unwrap().first_pending, Some(100.0));

        // At t=102, ingest and take only a non-wakeable event while keeping research_finished deferred.
        *now.lock().unwrap() = 102.0;
        w.ingest(&json!({"type": "events_dropped", "tick": 2, "prio": 5, "data": {"n": 1}}));
        let batch = w.take(10, &["research_finished"]);
        assert_eq!(batch["events"].as_array().unwrap().len(), 1);
        assert_eq!(batch["events"][0]["type"], "events_dropped");
        assert_eq!(w.inner.lock().unwrap().first_pending, Some(100.0));
        assert!(!w.wake.is_set());

        // At t=103 (3s after original t=100, NOT reset to t=102), research_finished wakes on schedule.
        *now.lock().unwrap() = 103.0;
        w.decide_wake();
        assert!(w.wake.is_set());
    }
}
