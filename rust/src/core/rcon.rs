//! Factorio RCON 客户端与 factorio_ai_bridge 协议封装。
//!
//! - `RconConnection`：Source RCON 协议的最小实现（认证、执行命令、读一个响应包）。
//! - `FactorioBridge`：长连接 + 互斥锁 + 断线重连退避；把 {rid, cmd, args} 编成
//!   `/silent-command remote.call("factorio_ai_bridge","dispatch",[==[JSON]==])` 或 `/fai JSON`，
//!   解析 Mod 用 rcon.print(helpers.table_to_json(resp)) 返回的 JSON；空响应用同一个 rid 重发
//!   （Mod 端按 rid 幂等缓存）；大请求分片上传，大响应分片下载。

use super::config::{RconSettings, Transport};
use super::utils::{Error, Json, JsonExt, Result};
use rand::Rng;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MOD_NAME: &str = "factorio_ai_bridge";
const SERVERDATA_AUTH: i32 = 3;
const SERVERDATA_AUTH_RESPONSE: i32 = 2;
const SERVERDATA_EXECCOMMAND: i32 = 2;
const SERVERDATA_RESPONSE_VALUE: i32 = 0;
const MAX_PACKET_BYTES: i32 = 16 * 1024 * 1024;

/// Read-only bridge queries whose answers can be reused for a short while within one
/// request. Planning asks the same questions (map tags, terrain, resources, prototypes)
/// many times; each repeat costs a full game round trip.
const CACHEABLE: &[&str] = &[
    "read_map_tags", "scan_area", "scan_resources", "scan_water", "scan_fluid_shores",
    "fluid_segments", "resource_grid", "resource_entities", "enemy_bases",
    "list_surfaces", "surfaces_info", "find_supply_points", "demolisher_territories",
    "terrain_detail", "generate_chunks", "pole_networks", "power_budget", "audit_existing_factory",
];
/// Queries that neither change the world nor need to be cached. Every command outside
/// both lists (builds, deconstruction, config, job polling, agent orders...) may change
/// what the cached queries would return, so it clears the cache.
const PURE_READS: &[&str] = &[
    "ping", "get_state", "get_config", "events_summary", "peek_events", "research_status",
    "production", "machine_flow", "power_flow", "belt_saturation", "agent_status", "agent_claims",
    "check_placement", "trains_status", "rail_network_summary", "quota_status", "turret_status",
    "lightning_coverage", "thermal_status", "mine_power_status", "module_targets", "ai_sites",
    "platform_status", "platform_status_owned", "landing_pads", "inspect_entities", "ai_owned",
    "research_supply", "enemy_mode", "export_prototypes", "byproduct_scan", "spoilage_drain_probe",
];
const CACHE_TTL: Duration = Duration::from_secs(15);
const SCAN_CACHE_MAX_ENTRIES: usize = 64;
/// Reply size above which the Mod splits a response into pieces fetched one round trip
/// at a time. Well below `MAX_PACKET_BYTES`.
pub const RESPONSE_CHUNK_BYTES: i64 = 1_000_000;
const CACHE_MAX_ENTRIES: usize = 512;

#[cfg(target_os = "linux")]
fn set_tcp_quickack(sock: &TcpStream) {
    use std::os::unix::io::AsRawFd;
    const IPPROTO_TCP: i32 = 6;
    const TCP_QUICKACK: i32 = 12;
    extern "C" {
        fn setsockopt(
            socket: i32,
            level: i32,
            name: i32,
            value: *const std::ffi::c_void,
            option_len: u32,
        ) -> i32;
    }
    let one: i32 = 1;
    // SAFETY: `sock` holds an open TCP socket fd and `one` is a valid stack i32 for the duration of the syscall.
    unsafe {
        let _ = setsockopt(
            sock.as_raw_fd(),
            IPPROTO_TCP,
            TCP_QUICKACK,
            (&one as *const i32).cast::<std::ffi::c_void>(),
            std::mem::size_of::<i32>() as u32,
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn set_tcp_quickack(_sock: &TcpStream) {}

/// 单条 TCP 连接上的 Source RCON。不加锁，由调用方串行使用。
pub struct RconConnection {
    pub host: String,
    pub port: u16,
    password: String,
    pub connect_timeout_s: f64,
    pub timeout_s: f64,
    sock: Option<TcpStream>,
    next_id: i32,
}

impl RconConnection {
    pub fn new(host: &str, port: u16, password: &str, connect_timeout_s: f64, timeout_s: f64) -> Self {
        RconConnection {
            host: host.to_string(),
            port,
            password: password.to_string(),
            connect_timeout_s,
            timeout_s,
            sock: None,
            next_id: 0,
        }
    }

    pub fn connected(&self) -> bool {
        self.sock.is_some()
    }

    pub fn connect(&mut self) -> Result<()> {
        self.close();
        let addr_str = format!("{}:{}", self.host, self.port);
        let addrs: Vec<_> = addr_str
            .to_socket_addrs()
            .map_err(|e| Error::Rcon(format!("连不上 RCON {}:{}: {}", self.host, self.port, e)))?
            .collect();
        let mut last_err = None;
        let mut sock = None;
        for a in addrs {
            match TcpStream::connect_timeout(&a, Duration::from_secs_f64(self.connect_timeout_s)) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let sock = sock.ok_or_else(|| {
            Error::Rcon(format!(
                "连不上 RCON {}:{}: {}",
                self.host,
                self.port,
                last_err.map(|e| e.to_string()).unwrap_or_else(|| "无可用地址".into())
            ))
        })?;
        let _ = sock.set_nodelay(true);
        set_tcp_quickack(&sock);
        let _ = sock.set_read_timeout(Some(Duration::from_secs_f64(self.timeout_s)));
        let _ = sock.set_write_timeout(Some(Duration::from_secs_f64(self.timeout_s)));
        self.sock = Some(sock);
        if let Err(e) = self.auth() {
            self.close();
            return Err(e);
        }
        Ok(())
    }

    pub fn close(&mut self) {
        if let Some(s) = self.sock.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }

    fn new_id(&mut self) -> i32 {
        if self.next_id == i32::MAX {
            self.next_id = 1;
        } else {
            self.next_id += 1;
        }
        self.next_id
    }

    fn send(&mut self, pid: i32, ptype: i32, body: &[u8]) -> Result<()> {
        let mut payload = Vec::with_capacity(body.len() + 14);
        payload.extend_from_slice(&((body.len() + 10) as i32).to_le_bytes());
        payload.extend_from_slice(&pid.to_le_bytes());
        payload.extend_from_slice(&ptype.to_le_bytes());
        payload.extend_from_slice(body);
        payload.extend_from_slice(&[0, 0]);
        let sock = self.sock.as_mut().ok_or_else(|| Error::Rcon("尚未连接".into()))?;
        let r = sock.write_all(&payload);
        if let Err(e) = r {
            self.close();
            return Err(Error::Rcon(format!("发送失败: {}", e)));
        }
        set_tcp_quickack(sock);
        Ok(())
    }

    fn recv_exact(&mut self, n: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; n];
        let mut got = 0;
        while got < n {
            let sock = self.sock.as_mut().ok_or_else(|| Error::Rcon("尚未连接".into()))?;
            let r = sock.read(&mut buf[got..]);
            match r {
                Ok(0) => {
                    self.close();
                    return Err(Error::Rcon("服务器关闭了 RCON 连接".into()));
                }
                Ok(k) => {
                    got += k;
                    set_tcp_quickack(sock);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
                    self.close();
                    return Err(Error::Rcon(format!("等待响应超时（{}s）", super::utils::py_float_str(self.timeout_s))));
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.close();
                    return Err(Error::Rcon(format!("接收失败: {}", e)));
                }
            }
        }
        Ok(buf)
    }

    fn recv_packet(&mut self) -> Result<(i32, i32, Vec<u8>)> {
        let h = self.recv_exact(4)?;
        let size = i32::from_le_bytes([h[0], h[1], h[2], h[3]]);
        if !(10..=MAX_PACKET_BYTES).contains(&size) {
            self.close();
            return Err(Error::Rcon(format!("RCON 包长度异常: {}", size)));
        }
        let data = self.recv_exact(size as usize)?;
        let pid = i32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let ptype = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        Ok((pid, ptype, data[8..data.len() - 2].to_vec()))
    }

    fn auth(&mut self) -> Result<()> {
        let pid = self.new_id();
        let pw = self.password.clone();
        self.send(pid, SERVERDATA_AUTH, pw.as_bytes())?;
        loop {
            let (rid, rtype, _) = self.recv_packet()?;
            if rtype != SERVERDATA_AUTH_RESPONSE {
                continue;
            }
            if rid == -1 {
                return Err(Error::RconAuth("RCON 密码错误".into()));
            }
            if rid == pid {
                return Ok(());
            }
        }
    }

    /// 执行一条控制台命令，返回原始响应字节（Factorio 一条命令回一个包）。
    pub fn execute(&mut self, command: &str) -> Result<Vec<u8>> {
        if self.sock.is_none() {
            return Err(Error::Rcon("尚未连接".into()));
        }
        let pid = self.new_id();
        self.send(pid, SERVERDATA_EXECCOMMAND, command.as_bytes())?;
        loop {
            let (rid, rtype, body) = self.recv_packet()?;
            if rid == pid && rtype == SERVERDATA_RESPONSE_VALUE {
                return Ok(body);
            }
        }
    }
}

/// 用 Lua 长括号包住任意文本，等号层数取文本里没出现过的。
pub fn long_bracket(text: &str) -> String {
    let mut level = 0usize;
    loop {
        let eq = "=".repeat(level);
        if !text.contains(&format!("]{eq}]")) && !text.ends_with(&format!("]{eq}")) {
            return format!("[{eq}[{text}]{eq}]");
        }
        level += 1;
    }
}

fn json_escaped_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// 把文本切成若干片，每片作为 JSON 字符串转义后不超过 max_escaped_bytes 字节。
pub fn split_for_json(text: &str, max_escaped_bytes: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut size = 0usize;
    for (i, ch) in text.char_indices() {
        let c = json_escaped_len(ch);
        if size + c > max_escaped_bytes && i > start {
            parts.push(text[start..i].to_string());
            start = i;
            size = 0;
        }
        size += c;
    }
    parts.push(text[start..].to_string());
    parts
}

#[derive(Debug, Clone, Default)]
pub struct BridgeStats {
    pub calls: u64,
    pub empty_retries: u64,
    pub reconnects: u64,
    pub chunks_up: u64,
    pub chunks_down: u64,
    /// 游戏往返累计耗时（秒）与次数：性能分析用（整条命令里多少时间在等游戏）
    pub rtt_total_s: f64,
    pub rtt_count: u64,
}

/// 桥接响应（ok/rid/tick/data/err/chunked）。
#[derive(Debug, Clone)]
pub struct BridgeResponse {
    pub ok: bool,
    pub rid: Option<String>,
    pub tick: Option<i64>,
    pub data: Json,
    pub err: Option<String>,
    pub chunked: Option<(String, u64, u64)>,
    pub raw: Json,
}

/// 统一调用契约：真 RCON 桥与离线假桥都实现它。
pub trait Bridge: Send + Sync {
    fn call(&self, cmd: &str, args: Json) -> Result<Json>;
    fn raw(&self, _command: &str) -> Result<String> {
        Err(Error::Rcon("此桥接不支持原始控制台命令".into()))
    }
    fn stats(&self) -> BridgeStats {
        BridgeStats::default()
    }
    fn close(&self) {}
    /// Called when a new tool request starts; drops answers cached for the previous one.
    fn begin_request(&self) {}
}

struct Inner {
    conn: RconConnection,
    backoff_s: f64,
    stats: BridgeStats,
}

#[derive(Clone)]
struct CachedScan {
    at: Instant,
    surface: String,
    extended: bool,
    x0: i64,
    y0: i64,
    w: usize,
    h: usize,
    rows: Vec<String>,
    belts: Vec<Json>,
    truncated_belts: bool,
}

fn parse_scan_area_req(args: &Json) -> Option<(String, bool, i64, i64, i64, i64)> {
    if args.get("belt_items").and_then(Json::as_bool) == Some(true) {
        return None;
    }
    let bounds = args.get("area")?;
    let lt = bounds.get(0)?;
    let rb = bounds.get(1)?;
    let x0 = lt.get(0)?.as_f64()?.floor() as i64;
    let y0 = lt.get(1)?.as_f64()?.floor() as i64;
    let x1 = rb.get(0)?.as_f64()?.ceil() as i64;
    let y1 = rb.get(1)?.as_f64()?.ceil() as i64;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let surface = args.get("surface").and_then(Json::as_str).unwrap_or("").to_string();
    let extended = args.get("extended").and_then(Json::as_bool).unwrap_or(false);
    Some((surface, extended, x0, y0, x1, y1))
}

fn belt_overlaps_box(belt: &Json, x0: f64, y0: f64, x1: f64, y1: f64) -> bool {
    let (Some(bx), Some(by)) = (belt["x"].as_f64(), belt["y"].as_f64()) else {
        return false;
    };
    let is_splitter = belt["name"].as_str().is_some_and(|n| n.contains("splitter"));
    let (hw, hh) = if is_splitter {
        let dir = belt["dir"].as_i64().unwrap_or(0);
        if dir % 8 == 0 { (0.9, 0.4) } else { (0.4, 0.9) }
    } else {
        (0.4, 0.4)
    };
    bx + hw > x0 && bx - hw < x1 && by + hh > y0 && by - hh < y1
}

impl CachedScan {
    fn from_reply(surface: String, extended: bool, data: &Json) -> Option<Self> {
        let x0 = data.get("x0")?.as_i64()?;
        let y0 = data.get("y0")?.as_i64()?;
        let w = data.get("w")?.as_u64()? as usize;
        let h = data.get("h")?.as_u64()? as usize;
        let rows_raw = data.get("rows")?.as_array()?;
        if rows_raw.len() != h {
            return None;
        }
        let mut rows = Vec::with_capacity(h);
        for r in rows_raw {
            let s = r.as_str()?;
            if s.len() != w {
                return None;
            }
            rows.push(s.to_owned());
        }
        let belts = data.get("belts").and_then(Json::as_array).cloned().unwrap_or_default();
        let truncated_belts = belts.len() >= 2000;
        Some(Self { at: Instant::now(), surface, extended, x0, y0, w, h, rows, belts, truncated_belts })
    }

    fn slice(&self, rx0: i64, ry0: i64, rx1: i64, ry1: i64) -> Option<Json> {
        if self.truncated_belts {
            return None;
        }
        let cx1 = self.x0 + self.w as i64;
        let cy1 = self.y0 + self.h as i64;
        let exact = rx0 == self.x0 && ry0 == self.y0 && rx1 == cx1 && ry1 == cy1;
        let strict_inner = rx0 >= self.x0 + 1 && ry0 >= self.y0 + 1 && rx1 <= cx1 - 1 && ry1 <= cy1 - 1;
        if !exact && !strict_inner {
            return None;
        }
        let dx0 = (rx0 - self.x0) as usize;
        let dx1 = (rx1 - self.x0) as usize;
        let dy0 = (ry0 - self.y0) as usize;
        let dy1 = (ry1 - self.y0) as usize;
        let rows: Vec<Json> = self.rows[dy0..dy1]
            .iter()
            .map(|r| Json::String(r[dx0..dx1].to_owned()))
            .collect();
        let belts: Vec<Json> = if exact {
            self.belts.clone()
        } else {
            self.belts
                .iter()
                .filter(|b| belt_overlaps_box(b, rx0 as f64, ry0 as f64, rx1 as f64, ry1 as f64))
                .cloned()
                .collect()
        };
        Some(json!({
            "x0": rx0, "y0": ry0, "w": rx1 - rx0, "h": ry1 - ry0,
            "rows": rows, "belts": belts,
        }))
    }
}

/// factorio_ai_bridge 的线程安全客户端：长连接、自动重连、幂等重试、分片。
pub struct FactorioBridge {
    pub settings: RconSettings,
    inner: Mutex<Inner>,
    rid_prefix: String,
    rid_seq: AtomicU64,
    cache: Mutex<std::collections::HashMap<String, (Instant, Json)>>,
    scan_cache: Mutex<Vec<CachedScan>>,
}

impl FactorioBridge {
    pub fn new(settings: RconSettings) -> Self {
        let conn = RconConnection::new(
            &settings.host,
            settings.port,
            &settings.password,
            settings.connect_timeout_s,
            settings.timeout_s,
        );
        let mut rng = rand::thread_rng();
        let prefix: String = (0..3).map(|_| format!("{:02x}", rng.gen::<u8>())).collect();
        FactorioBridge {
            settings,
            inner: Mutex::new(Inner { conn, backoff_s: 0.0, stats: BridgeStats::default() }),
            rid_prefix: prefix,
            rid_seq: AtomicU64::new(1),
            cache: Mutex::new(std::collections::HashMap::new()),
            scan_cache: Mutex::new(Vec::new()),
        }
    }

    fn cached(&self, key: &str) -> Option<Json> {
        let mut cache = self.cache.lock().unwrap();
        match cache.get(key) {
            Some((at, value)) if at.elapsed() < CACHE_TTL => Some(value.clone()),
            Some(_) => {
                cache.remove(key);
                None
            }
            None => None,
        }
    }

    fn cached_scan(&self, surface: &str, extended: bool, rx0: i64, ry0: i64, rx1: i64, ry1: i64) -> Option<Json> {
        let mut scans = self.scan_cache.lock().unwrap();
        scans.retain(|s| s.at.elapsed() < CACHE_TTL);
        for s in scans.iter().rev() {
            if s.surface == surface && s.extended == extended {
                if let Some(sliced) = s.slice(rx0, ry0, rx1, ry1) {
                    return Some(sliced);
                }
            }
        }
        None
    }

    fn remember_scan(&self, surface: String, extended: bool, data: &Json) {
        let Some(entry) = CachedScan::from_reply(surface, extended, data) else { return };
        let mut scans = self.scan_cache.lock().unwrap();
        scans.retain(|s| s.at.elapsed() < CACHE_TTL);
        if scans.len() >= SCAN_CACHE_MAX_ENTRIES {
            scans.remove(0);
        }
        scans.push(entry);
    }

    fn remember(&self, key: String, value: &Json) {
        let mut cache = self.cache.lock().unwrap();
        if cache.len() >= CACHE_MAX_ENTRIES {
            cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
            if cache.len() >= CACHE_MAX_ENTRIES {
                cache.clear();
            }
        }
        cache.insert(key, (Instant::now(), value.clone()));
    }

    pub fn clear_cache(&self) {
        self.cache.lock().unwrap().clear();
        self.scan_cache.lock().unwrap().clear();
    }

    pub fn connect(&self) -> Result<()> {
        let mut g = self.lock();
        g.conn.connect()?;
        g.backoff_s = 0.0;
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn ensure_connected(&self, g: &mut Inner) -> Result<()> {
        if g.conn.connected() {
            return Ok(());
        }
        if g.backoff_s > 0.0 {
            std::thread::sleep(Duration::from_secs_f64(g.backoff_s));
        }
        match g.conn.connect() {
            Ok(()) => {
                g.stats.reconnects += 1;
                g.backoff_s = 0.0;
                Ok(())
            }
            Err(e @ Error::RconAuth(_)) => Err(e),
            Err(e) => {
                g.backoff_s = self.settings.reconnect_max_backoff_s.min((g.backoff_s * 2.0).max(0.5));
                Err(e)
            }
        }
    }

    pub fn new_rid(&self) -> String {
        format!("{}-{}", self.rid_prefix, self.rid_seq.fetch_add(1, Ordering::SeqCst))
    }

    pub fn encode_command(&self, request_json: &str) -> String {
        match self.settings.transport {
            Transport::FaiCommand => format!("/fai {}", request_json),
            Transport::SilentCommand => {
                format!("/silent-command remote.call(\"{}\",\"dispatch\",{})", MOD_NAME, long_bracket(request_json))
            }
        }
    }

    /// 发一条请求；空响应（游戏吞掉第一条 Lua 命令等）用同一请求重发。
    fn send_once(&self, g: &mut Inner, request_json: &str, raw_chunk: bool) -> Result<String> {
        let command = self.encode_command(request_json);
        let retries = self.settings.empty_retries;
        // 命令一旦发出过，之后重连失败也说明不了游戏没执行。
        let mut sent = false;
        for attempt in 0..=retries {
            let mut body = None;
            for conn_try in 0..2 {
                self.ensure_connected(g).map_err(|e| match e {
                    Error::Rcon(m) if !sent => Error::RconConnect(m),
                    Error::RconAuth(m) if sent => Error::Rcon(m),
                    e => e,
                })?;
                sent = true;
                let t0 = Instant::now();
                let response = g.conn.execute(&command);
                let dt = t0.elapsed().as_secs_f64();
                super::timing::add("game_rtt", dt);
                match response {
                    Ok(b) => {
                        g.stats.rtt_total_s += dt;
                        g.stats.rtt_count += 1;
                        body = Some(b);
                        break;
                    }
                    Err(e) => {
                        if conn_try == 1 {
                            return Err(e);
                        }
                    }
                }
            }
            let body = body.unwrap_or_default();
            let raw = String::from_utf8_lossy(&body);
            let text = if raw_chunk {
                raw.strip_suffix("\r\n")
                    .or_else(|| raw.strip_suffix('\n'))
                    .unwrap_or(&raw)
                    .to_string()
            } else {
                raw.trim().to_string()
            };
            if !text.is_empty() {
                return Ok(text);
            }
            if attempt < retries {
                g.stats.empty_retries += 1;
            }
        }
        Err(Error::Rcon(format!("连续 {} 次空响应：Mod 未加载，或命令被游戏吞掉", retries + 1)))
    }

    fn parse(text: &str) -> Result<BridgeResponse> {
        let start = text.find('{').ok_or_else(|| {
            Error::Rcon(format!("游戏返回的不是 JSON: {}", text.chars().take(300).collect::<String>()))
        })?;
        let v: Value = serde_json::from_str(&text[start..]).map_err(|e| {
            Error::Rcon(format!(
                "响应 JSON 无法解析: {}; 原文前 300 字: {}",
                e,
                text.chars().take(300).collect::<String>()
            ))
        })?;
        let ok = match v.key("ok") {
            Some(Value::Bool(b)) => *b,
            _ => {
                return Err(Error::Rcon(format!(
                    "响应 JSON 无法解析: 缺少 ok 字段; 原文前 300 字: {}",
                    text.chars().take(300).collect::<String>()
                )))
            }
        };
        let chunked = v.obj("chunked").map(|c| {
            (c.string_or("id", ""), c.i64_or("parts", 1).max(1) as u64, c.i64_or("bytes", 0).max(0) as u64)
        });
        Ok(BridgeResponse {
            ok,
            rid: v.key("rid").and_then(|x| x.as_str()).map(|s| s.to_string()),
            tick: v.key("tick").and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64))),
            data: v.key("data").cloned().unwrap_or(Value::Null),
            err: v.key("err").and_then(|x| x.as_str()).map(|s| s.to_string()),
            chunked,
            raw: v,
        })
    }

    fn req_json(rid: &str, cmd: &str, args: &Json) -> String {
        let args = if args.is_object() { args.clone() } else { json!({}) };
        serde_json::to_string(&json!({"rid": rid, "cmd": cmd, "args": args})).unwrap_or_default()
    }

    /// 发送一条桥接请求，返回完整响应（含 ok/err），处理上下行分片。
    pub fn request(&self, cmd: &str, args: Json) -> Result<BridgeResponse> {
        let rid = self.new_rid();
        let body = Self::req_json(&rid, cmd, &args);
        let mut g = self.lock();
        g.stats.calls += 1;
        let mut resp = if self.encode_command(&body).len() <= self.settings.max_command_bytes {
            let t = self.send_once(&mut g, &body, false)?;
            Self::parse(&t)?
        } else {
            self.upload_chunked(&mut g, &rid, &body)?
        };
        if let Some((id, parts, bytes)) = resp.chunked.clone() {
            // 游戏已经执行过请求，此后断线不能再报成“从未发出”。
            resp = self.download_chunked(&mut g, &rid, &id, parts, bytes).map_err(|e| match e {
                Error::RconConnect(m) | Error::RconAuth(m) => Error::Rcon(m),
                e => e,
            })?;
        }
        drop(g);
        if let Some(r) = &resp.rid {
            if r != &rid {
                return Err(Error::Rcon(format!("响应 rid 不匹配：期望 {}，收到 {}", rid, r)));
            }
        }
        Ok(resp)
    }

    fn upload_chunked(&self, g: &mut Inner, rid: &str, body: &str) -> Result<BridgeResponse> {
        let overhead = self.encode_command("").len() + 400;
        let piece = 256usize.max(self.settings.chunk_bytes.min(self.settings.max_command_bytes.saturating_sub(overhead)));
        let parts = split_for_json(body, piece);
        let n = parts.len();
        for (i, part) in parts.iter().enumerate() {
            let i = i + 1;
            let put = Self::req_json(
                &format!("{}.p{}", rid, i),
                "chunk_put",
                &json!({"uid": rid, "i": i, "n": n, "data": part}),
            );
            let r = Self::parse(&self.send_once(g, &put, false)?)?;
            if !r.ok {
                return Err(Error::Bridge { cmd: "chunk_put".into(), err: r.err.unwrap_or_else(|| "未知错误".into()), tick: r.tick });
            }
            g.stats.chunks_up += 1;
        }
        let commit = Self::req_json(&format!("{}.c", rid), "chunk_commit", &json!({"uid": rid}));
        Self::parse(&self.send_once(g, &commit, false)?)
    }

    fn download_chunked(&self, g: &mut Inner, rid: &str, id: &str, nparts: u64, bytes: u64) -> Result<BridgeResponse> {
        let mut full = String::new();
        for i in 1..=nparts {
            let grid = format!("{}.g{}", rid, i);
            let get = Self::req_json(&grid, "chunk_get", &json!({"id": id, "i": i}));
            let text = self.send_once(g, &get, true)?;
            if text.contains(&format!("\"rid\":\"{}\"", grid)) {
                let r = Self::parse(&text)?;
                return Err(Error::Bridge { cmd: "chunk_get".into(), err: r.err.unwrap_or_else(|| "未知错误".into()), tick: r.tick });
            }
            full.push_str(&text);
            g.stats.chunks_down += 1;
        }
        if full.len() as u64 != bytes {
            return Err(Error::Rcon(format!("分片下载长度不符：期望 {} 字节，实得 {}", bytes, full.len())));
        }
        Self::parse(&full)
    }

    pub fn ping(&self) -> Result<Json> {
        let d = self.call("ping", json!({}))?;
        Ok(if d.is_object() { d } else { json!({"data": d}) })
    }
}

impl Bridge for FactorioBridge {
    /// 发送请求并返回 data；ok=false 时返回 BridgeError。
    fn call(&self, cmd: &str, args: Json) -> Result<Json> {
        super::taskctl::checkpoint()?;
        let key = CACHEABLE.contains(&cmd).then(|| format!("{cmd}\u{1f}{args}"));
        if let Some(value) = key.as_deref().and_then(|k| self.cached(k)) {
            super::timing::add("bridge_cache_hit", 0.0);
            return Ok(value);
        }
        let scan_req = if cmd == "scan_area" { parse_scan_area_req(&args) } else { None };
        if let Some((ref surface, extended, rx0, ry0, rx1, ry1)) = scan_req {
            if let Some(value) = self.cached_scan(surface, extended, rx0, ry0, rx1, ry1) {
                super::timing::add("scan_subarea_hit", 0.0);
                return Ok(value);
            }
        }
        if key.is_none() && !PURE_READS.contains(&cmd) {
            // Clear before sending: the game may apply the change even if the reply is lost.
            self.clear_cache();
        }
        let resp = {
            let _timing = super::timing::bridge(cmd, &args);
            self.request(cmd, args)?
        };
        if !resp.ok {
            return Err(Error::Bridge { cmd: cmd.into(), err: resp.err.unwrap_or_else(|| "未知错误".into()), tick: resp.tick });
        }
        if let Some(id) = resp.data.get("job").and_then(Json::as_i64) {
            super::taskctl::record(id);
        }
        if let Some(key) = key {
            if cmd == "generate_chunks" && resp.data.i64_or("missing", 0) > 0 {
                // New terrain was generated: earlier scans of that area are out of date.
                self.clear_cache();
            } else {
                self.remember(key, &resp.data);
                if let Some((surface, extended, _, _, _, _)) = scan_req {
                    self.remember_scan(surface, extended, &resp.data);
                }
            }
        }
        Ok(resp.data)
    }

    fn begin_request(&self) {
        self.clear_cache();
    }

    /// 执行任意控制台命令（调试用）。断线时重连一次后重试。
    fn raw(&self, command: &str) -> Result<String> {
        let mut g = self.lock();
        for attempt in 0..2 {
            self.ensure_connected(&mut g)?;
            match g.conn.execute(command) {
                Ok(b) => return Ok(String::from_utf8_lossy(&b).to_string()),
                Err(e) => {
                    if attempt == 1 {
                        return Err(e);
                    }
                }
            }
        }
        Err(Error::Rcon("不可达".into()))
    }

    fn stats(&self) -> BridgeStats {
        self.lock().stats.clone()
    }

    fn close(&self) {
        self.lock().conn.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn brackets() {
        assert_eq!(long_bracket("abc"), "[[abc]]");
        assert_eq!(long_bracket("a]]b"), "[=[a]]b]=]");
        assert_eq!(long_bracket("a]]b]=]"), "[==[a]]b]=]]==]");
        assert_eq!(long_bracket("[1,2]"), "[=[[1,2]]=]");
        assert_eq!(long_bracket("a]"), "[=[a]]=]");
        assert_eq!(long_bracket("a]]"), "[=[a]]]=]");
        assert_eq!(long_bracket("a]="), "[[a]=]]");
        assert_eq!(long_bracket("a]]b]="), "[==[a]]b]=]==]");
    }

    fn start_fake_rcon(replies: Vec<Vec<u8>>) -> (u16, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reply_iter = replies.into_iter();
            loop {
                let mut hdr = [0u8; 4];
                if sock.read_exact(&mut hdr).is_err() {
                    break;
                }
                let size = i32::from_le_bytes(hdr) as usize;
                let mut data = vec![0u8; size];
                if sock.read_exact(&mut data).is_err() {
                    break;
                }
                let pid = i32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                let ptype = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                let (resp_type, body): (i32, Vec<u8>) = if ptype == SERVERDATA_AUTH {
                    (SERVERDATA_AUTH_RESPONSE, Vec::new())
                } else {
                    match reply_iter.next() {
                        Some(b) => (SERVERDATA_RESPONSE_VALUE, b),
                        None => break,
                    }
                };
                let mut out = Vec::with_capacity(body.len() + 14);
                out.extend_from_slice(&((body.len() + 10) as i32).to_le_bytes());
                out.extend_from_slice(&pid.to_le_bytes());
                out.extend_from_slice(&resp_type.to_le_bytes());
                out.extend_from_slice(&body);
                out.extend_from_slice(&[0, 0]);
                sock.write_all(&out).unwrap();
            }
        });
        (port, handle)
    }

    #[test]
    fn download_chunked_preserves_boundary_whitespace_and_tabs() {
        let payload = r#"{"ok":true,"data":{"msg":"hello   world\t!"}}"#;
        let split_at_spaces = payload.find("   ").unwrap() + 1; // ends chunk 1 with trailing spaces
        let chunk1 = format!("{}\n", &payload[..split_at_spaces + 1]);
        let chunk2 = format!("{}\r\n", &payload[split_at_spaces + 1..split_at_spaces + 2]); // single space chunk
        let tab_idx = payload.find(r#"\t"#).unwrap();
        let chunk3 = format!("{}\n", &payload[split_at_spaces + 2..tab_idx]);
        let chunk4 = format!("{}\r\n", &payload[tab_idx..]);
        let header = json!({
            "ok": true,
            "chunked": {"id": "c1", "parts": 4, "bytes": payload.len()}
        })
        .to_string();

        let (port, server) = start_fake_rcon(vec![
            format!("{header}\n").into_bytes(),
            chunk1.into_bytes(),
            chunk2.into_bytes(),
            chunk3.into_bytes(),
            chunk4.into_bytes(),
        ]);
        let bridge = FactorioBridge::new(RconSettings {
            host: "127.0.0.1".into(),
            port,
            password: "pw".into(),
            empty_retries: 2,
            ..Default::default()
        });
        let resp = bridge.request("ping", json!({})).unwrap();
        bridge.close();
        server.join().unwrap();

        assert!(resp.ok);
        assert_eq!(resp.data["msg"], "hello   world\t!");
        let stats = bridge.stats();
        assert_eq!(stats.chunks_down, 4);
        assert_eq!(stats.empty_retries, 0);
    }

    #[test]
    fn download_chunked_preserves_literal_tab_and_newline_only_chunks() {
        // First verify send_once(raw_chunk=true) returns the exact literal bytes for
        // newline-only, tab-only, and spaces-only chunks without normalizing them.
        let (port, server) = start_fake_rcon(vec![
            b"\n\n".to_vec(),
            b"\n\r\n".to_vec(),
            b"\t\r\n".to_vec(),
            b"   \n".to_vec(),
            b"  lead\n".to_vec(),
            b"trail  \r\n".to_vec(),
        ]);
        let bridge = FactorioBridge::new(RconSettings {
            host: "127.0.0.1".into(),
            port,
            password: "pw".into(),
            empty_retries: 2,
            ..Default::default()
        });
        {
            let mut g = bridge.lock();
            assert_eq!(bridge.send_once(&mut g, "{}", true).unwrap(), "\n");
            assert_eq!(bridge.send_once(&mut g, "{}", true).unwrap(), "\n");
            assert_eq!(bridge.send_once(&mut g, "{}", true).unwrap(), "\t");
            assert_eq!(bridge.send_once(&mut g, "{}", true).unwrap(), "   ");
            assert_eq!(bridge.send_once(&mut g, "{}", true).unwrap(), "  lead");
            assert_eq!(bridge.send_once(&mut g, "{}", true).unwrap(), "trail  ");
        }
        bridge.close();
        server.join().unwrap();
        assert_eq!(bridge.stats().empty_retries, 0);

        // Also verify end-to-end download_chunked succeeds across literal newline/tab/space chunks.
        let p1 = "{\"ok\":true,\"data\":{\"v\":1}";
        let p2 = "\n";
        let p3 = "\t";
        let p4 = "   ";
        let p5 = "}";
        let full_len = p1.len() + p2.len() + p3.len() + p4.len() + p5.len();
        let header = json!({
            "ok": true,
            "chunked": {"id": "c2", "parts": 5, "bytes": full_len}
        })
        .to_string();

        let (port, server) = start_fake_rcon(vec![
            format!("{header}\n").into_bytes(),
            format!("{p1}\n").into_bytes(),
            b"\n\n".to_vec(),
            b"\t\r\n".to_vec(),
            b"   \n".to_vec(),
            format!("{p5}\r\n").into_bytes(),
        ]);
        let bridge = FactorioBridge::new(RconSettings {
            host: "127.0.0.1".into(),
            port,
            password: "pw".into(),
            empty_retries: 2,
            ..Default::default()
        });
        let resp = bridge.request("ping", json!({})).unwrap();
        bridge.close();
        server.join().unwrap();

        assert!(resp.ok);
        assert_eq!(resp.data["v"], 1);
        assert_eq!(bridge.stats().empty_retries, 0);
    }

    #[test]
    fn download_chunked_retries_genuinely_empty_and_transport_eol_only_responses() {
        let payload = r#"{"ok":true,"data":{"ok":1}}"#;
        let header = json!({
            "ok": true,
            "chunked": {"id": "c3", "parts": 1, "bytes": payload.len()}
        })
        .to_string();

        let (port, server) = start_fake_rcon(vec![
            format!("{header}\n").into_bytes(),
            b"".to_vec(),
            b"\n".to_vec(),
            b"\r\n".to_vec(),
            format!("{payload}\n").into_bytes(),
        ]);
        let bridge = FactorioBridge::new(RconSettings {
            host: "127.0.0.1".into(),
            port,
            password: "pw".into(),
            empty_retries: 3,
            ..Default::default()
        });
        let resp = bridge.request("ping", json!({})).unwrap();
        bridge.close();
        server.join().unwrap();

        assert!(resp.ok);
        assert_eq!(resp.data["ok"], 1);
        assert_eq!(bridge.stats().empty_retries, 3);
    }
    #[test]
    fn split() {
        let s = "ab\"cd中文";
        let parts = split_for_json(s, 4);
        assert_eq!(parts.concat(), s);
        assert!(parts.len() > 1);
        assert_eq!(split_for_json("", 10), vec![String::new()]);
    }
    #[test]
    fn scan_subarea_slices_rows_and_filters_belts() {
        let reply = json!({
            "x0": 0, "y0": 0, "w": 6, "h": 6,
            "rows": [
                "......",
                ".AAAA.",
                ".A..A.",
                ".A..A.",
                ".AAAA.",
                "......"
            ],
            "belts": [
                {"name": "transport-belt", "x": 0.5, "y": 0.5, "dir": 4, "ai": true},
                {"name": "transport-belt", "x": 2.5, "y": 2.5, "dir": 4, "ai": true},
                {"name": "splitter", "x": 4.0, "y": 2.5, "dir": 0, "ai": true}
            ]
        });
        let cached = CachedScan::from_reply("nauvis".into(), false, &reply).unwrap();
        // Strict interior [1..5, 1..5]
        let sub = cached.slice(1, 1, 5, 5).unwrap();
        assert_eq!(sub["x0"], 1);
        assert_eq!(sub["y0"], 1);
        assert_eq!(sub["w"], 4);
        assert_eq!(sub["h"], 4);
        assert_eq!(sub["rows"], json!(["AAAA", "A..A", "A..A", "AAAA"]));
        let belts = sub["belts"].as_array().unwrap();
        assert_eq!(belts.len(), 2);
        assert_eq!(belts[0]["x"], 2.5);
        assert_eq!(belts[1]["name"], "splitter");
        // Border touch without exact match returns None for safety
        assert!(cached.slice(0, 1, 5, 5).is_none());
    }

    #[test]
    fn scan_subarea_preserves_ghost_underground_ug_and_ghost_status_clears_cache() {
        assert!(!PURE_READS.contains(&"ghost_status"));
        let reply = json!({
            "x0": 0, "y0": 0, "w": 6, "h": 6,
            "rows": ["......", ".AAAA.", ".A..A.", ".A..A.", ".AAAA.", "......"],
            "belts": [
                {"name": "underground-belt", "x": 2.5, "y": 2.5, "dir": 4, "ug": "input", "ai": true},
                {"name": "underground-belt", "x": 4.5, "y": 2.5, "dir": 4, "ug": "output", "ai": true}
            ]
        });
        let cached = CachedScan::from_reply("nauvis".into(), false, &reply).unwrap();
        let sub = cached.slice(1, 1, 5, 5).unwrap();
        let belts = sub["belts"].as_array().unwrap();
        assert_eq!(belts.len(), 2);
        assert_eq!(belts[0]["ug"], "input");
        assert_eq!(belts[1]["ug"], "output");
    }
}
