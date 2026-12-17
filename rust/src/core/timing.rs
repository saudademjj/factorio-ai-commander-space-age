//! 分阶段计时（性能报告用）：游戏往返、地图扫描、选址、连通预检、A*、状态读写、等施工……
//!
//! 线程内累计：`let _g = timing::stage("map_scan");` 离开作用域时把耗时记到当前线程的累加表里。
//! 阶段可以嵌套（各自独立累计，外层包含内层）。一次 MCP 工具调用开始前 `reset()`，结束后 `take()` 取走。
//! 环境变量 FAI_TIMING=1 时 MCP/CLI 会把表打到 stderr 并附在工具结果的 `_timing` 字段里（默认不附，保持返回格式不变）。

use serde_json::{json, Value};
use std::cell::RefCell;
use std::time::Instant;

thread_local! {
    static ACC: RefCell<indexmap::IndexMap<&'static str, (f64, u64)>> = RefCell::new(indexmap::IndexMap::new());
    static RCON: RefCell<indexmap::IndexMap<String, BridgeTiming>> = RefCell::new(indexmap::IndexMap::new());
}

#[derive(Default)]
struct BridgeTiming {
    seconds: f64,
    calls: u64,
    scan_cells: u64,
    max_scan_cells: u64,
}

pub(super) struct BridgeGuard<'a> {
    command: &'a str,
    cells: u64,
    started: Instant,
}

impl Drop for BridgeGuard<'_> {
    fn drop(&mut self) {
        RCON.with(|entries| {
            let mut entries = entries.borrow_mut();
            let row = entries.entry(self.command.to_owned()).or_default();
            row.seconds += self.started.elapsed().as_secs_f64();
            row.calls += 1;
            row.scan_cells += self.cells;
            row.max_scan_cells = row.max_scan_cells.max(self.cells);
        });
    }
}

pub(super) fn bridge<'a>(command: &'a str, args: &Value) -> Option<BridgeGuard<'a>> {
    if !enabled() { return None; }
    let cells = if command == "scan_area" {
        let bounds = &args["area"];
        let extent = |axis| {
            let low = bounds[0][axis].as_f64().unwrap_or_default().floor();
            let high = bounds[1][axis].as_f64().unwrap_or_default().ceil();
            (high - low).max(0.0) as u64
        };
        extent(0usize).saturating_mul(extent(1usize))
    } else {
        0
    };
    Some(BridgeGuard { command, cells, started: Instant::now() })
}

pub(crate) fn take_bridge() -> Value {
    RCON.with(|entries| {
        let mut out = serde_json::Map::new();
        for (command, row) in entries.borrow_mut().drain(..) {
            out.insert(command, json!({"s":row.seconds,"n":row.calls,
                "scan_cells":row.scan_cells,"max_scan_cells":row.max_scan_cells}));
        }
        Value::Object(out)
    })
}

pub struct Guard {
    name: &'static str,
    t0: Instant,
}

impl Drop for Guard {
    fn drop(&mut self) {
        add(self.name, self.t0.elapsed().as_secs_f64());
    }
}

/// 开始计一个阶段，返回的守卫离开作用域时记账。
pub fn stage(name: &'static str) -> Guard {
    Guard { name, t0: Instant::now() }
}

/// 直接记一笔（已知耗时，比如路由器内部统计）。
pub fn add(name: &'static str, secs: f64) {
    ACC.with(|a| {
        let mut a = a.borrow_mut();
        let e = a.entry(name).or_insert((0.0, 0));
        e.0 += secs;
        e.1 += 1;
    });
}

/// 记入已知耗时和实际发生次数（次数可以为 0，同时保证阶段存在）。
pub fn add_with_count(name: &'static str, secs: f64, count: u64) {
    ACC.with(|a| {
        let mut a = a.borrow_mut();
        let e = a.entry(name).or_insert((0.0, 0));
        e.0 += secs;
        e.1 += count;
    });
}

pub fn reset() {
    ACC.with(|a| a.borrow_mut().clear());
    RCON.with(|entries| entries.borrow_mut().clear());
}

/// 取走当前线程的累计表：{stage: {"s": 秒, "n": 次数}}。
pub fn take() -> Value {
    ACC.with(|a| {
        let mut a = a.borrow_mut();
        let mut m = serde_json::Map::new();
        for (k, (s, n)) in a.drain(..) {
            m.insert(k.to_string(), json!({"s": (s * 1e6).round() / 1e6, "n": n}));
        }
        Value::Object(m)
    })
}

pub fn enabled() -> bool {
    std::env::var("FAI_TIMING").map(|v| !v.is_empty() && v != "0").unwrap_or(false)
}
