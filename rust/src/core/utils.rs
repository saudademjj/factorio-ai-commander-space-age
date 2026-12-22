//! L0 共享类型、错误与工具函数。
//!
//! 游戏数据与账本统一用保持插入顺序的 `serde_json::Value`
//! （`preserve_order`）承载，这里提供取值、真值与格式化辅助函数（输出格式与账本和工具回包兼容）。

use serde_json::Value;
use std::fmt;
use std::path::Path;

pub type Json = Value;
pub type Map = serde_json::Map<String, Value>;
pub type Tile = (i64, i64);

/// 统一错误类型。`kind` 是错误类名（MCP 错误回包里会带上类名）。
#[derive(Debug, Clone)]
pub enum Error {
    /// 面向调用方/Agent 的领域业务错误（CommandError，回包不带类名）
    Command(String),
    /// Mod 处理请求失败（响应 ok=false）
    Bridge { cmd: String, err: String, tick: Option<i64> },
    /// 传输层错误
    Rcon(String),
    /// 连不上 RCON，本次请求从未发出
    RconConnect(String),
    /// RCON 密码错误，本次请求从未发出
    RconAuth(String),
    Value(String),
    Key(String),
    Type(String),
    Runtime(String),
    Io(String),
    Timeout(String),
    /// 其它具名异常（RouteError、PipeRouteError…），保留原类名
    Named(String, String),
}

impl Error {
    pub fn type_name(&self) -> String {
        if let Error::Named(n, _) = self {
            return n.clone();
        }
        self.static_name().to_string()
    }
    pub fn is_named(&self, n: &str) -> bool {
        matches!(self, Error::Named(x, _) if x == n)
    }
    fn static_name(&self) -> &'static str {
        match self {
            Error::Command(_) => "CommandError",
            Error::Bridge { .. } => "BridgeError",
            Error::Rcon(_) | Error::RconConnect(_) => "RconError",
            Error::RconAuth(_) => "RconAuthError",
            Error::Value(_) => "ValueError",
            Error::Key(_) => "KeyError",
            Error::Type(_) => "TypeError",
            Error::Runtime(_) => "RuntimeError",
            Error::Io(_) => "OSError",
            Error::Timeout(_) => "TimeoutError",
            Error::Named(n, _) => {
                // 'static 生命周期：常见类名直接返回，其余统一 RuntimeError
                match n.as_str() {
                    "RouteError" => "RouteError",
                    "SelfCrossError" => "SelfCrossError",
                    "PipeRouteError" => "PipeRouteError",
                    "RailRouteError" => "RailRouteError",
                    "AssertionError" => "AssertionError",
                    "IndexError" => "IndexError",
                    "ZeroDivisionError" => "ZeroDivisionError",
                    _ => "RuntimeError",
                }
            }
        }
    }
    pub fn is_command(&self) -> bool {
        matches!(self, Error::Command(_))
    }
    pub fn is_rcon(&self) -> bool {
        matches!(self, Error::Rcon(_) | Error::RconConnect(_) | Error::RconAuth(_))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Command(s) | Error::Rcon(s) | Error::RconConnect(s) | Error::RconAuth(s) | Error::Value(s) | Error::Type(s)
            | Error::Runtime(s) | Error::Io(s) | Error::Timeout(s) | Error::Named(_, s) => f.write_str(s),
            // KeyError 的文本是带引号的键名
            Error::Key(s) => write!(f, "'{}'", s),
            Error::Bridge { cmd, err, .. } => write!(f, "{}: {}", cmd, err),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e.to_string())
    }
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Value(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[macro_export]
macro_rules! cmd_err {
    ($($t:tt)*) => { $crate::core::utils::Error::Command(format!($($t)*)) };
}
#[macro_export]
macro_rules! val_err {
    ($($t:tt)*) => { $crate::core::utils::Error::Value(format!($($t)*)) };
}
#[macro_export]
macro_rules! rt_err {
    ($($t:tt)*) => { $crate::core::utils::Error::Runtime(format!($($t)*)) };
}

/// 世界整数格半开矩形区域 [x0, x1) × [y0, y1)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct BoxI {
    pub x0: i64,
    pub y0: i64,
    pub x1: i64,
    pub y1: i64,
}

impl BoxI {
    pub fn new(x0: i64, y0: i64, x1: i64, y1: i64) -> Self {
        BoxI { x0, y0, x1, y1 }
    }
    pub fn width(&self) -> i64 {
        (self.x1 - self.x0).max(0)
    }
    pub fn height(&self) -> i64 {
        (self.y1 - self.y0).max(0)
    }
    pub fn center(&self) -> (f64, f64) {
        ((self.x0 + self.x1) as f64 / 2.0, (self.y0 + self.y1) as f64 / 2.0)
    }
    pub fn overlaps(&self, o: &BoxI) -> bool {
        self.x0 < o.x1 && o.x0 < self.x1 && self.y0 < o.y1 && o.y0 < self.y1
    }
    pub fn contains_tile(&self, t: Tile) -> bool {
        self.x0 <= t.0 && t.0 < self.x1 && self.y0 <= t.1 && t.1 < self.y1
    }
    pub fn expanded(&self, m: i64) -> BoxI {
        BoxI::new(self.x0 - m, self.y0 - m, self.x1 + m, self.y1 + m)
    }
    pub fn as_tuple(&self) -> (i64, i64, i64, i64) {
        (self.x0, self.y0, self.x1, self.y1)
    }
}

/// Lua 空表 `{}` 经 JSON 编解码后会变成对象；非空数组是 list。这里统一归一成切片。
pub fn lua_list(v: &Value) -> &[Value] {
    match v {
        Value::Array(a) => a.as_slice(),
        _ => &[],
    }
}

/// ["speed-module-2", "speed-module-2", ""] -> "2×speed-module-2"。
pub fn mods_str(mods: &[String]) -> String {
    let mut counts: indexmap::IndexMap<&str, usize> = indexmap::IndexMap::new();
    for m in mods {
        if !m.is_empty() {
            *counts.entry(m.as_str()).or_insert(0) += 1;
        }
    }
    let s: Vec<String> = counts.iter().map(|(m, n)| format!("{}×{}", n, m)).collect();
    if s.is_empty() {
        "-".to_string()
    } else {
        s.join("+")
    }
}

/// 原子落盘：写同目录临时文件（含进程与线程 ID 防并发冲突）后 rename。
pub fn atomic_write_text(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let name = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let tid = format!("{:?}", std::thread::current().id()).replace(|c: char| !c.is_ascii_alphanumeric(), "");
    let tmp = path.with_file_name(format!("{}.{}.{}.tmp", name, std::process::id(), tid));
    std::fs::write(&tmp, text.as_bytes())?;
    // Windows 上目标被别的进程短暂打开时 rename 会失败：重试几次
    let mut last = None;
    for _ in 0..20 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(last.map(Error::from).unwrap_or_else(|| Error::Io("rename failed".into())))
}

// ---------------------------------------------------------------------------
// JSON 取值辅助（宽松真值与类型转换）
// ---------------------------------------------------------------------------

/// 宽松真值：None/False/0/0.0/""/[]/{} 为假。
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// 转成浮点：数值/布尔/数字字符串，失败返回 None。
pub fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// 转成整数：浮点向零截断。
pub fn as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::Bool(b) => Some(*b as i64),
        Value::String(s) => {
            let t = s.trim();
            t.parse::<i64>().ok().or_else(|| t.parse::<f64>().ok().map(|f| f.trunc() as i64))
        }
        _ => None,
    }
}

/// 转成文本：字符串原样，其余按 repr 形式表达。
pub fn as_str_lossy(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True".into() } else { "False".into() },
        Value::Number(n) => py_num_str(n),
        other => other.to_string(),
    }
}

/// 字符串的 repr 形式：默认单引号；含单引号且不含双引号时用双引号。
pub fn py_str_repr(s: &str) -> String {
    let q = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut o = String::with_capacity(s.len() + 2);
    o.push(q);
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if c == q => {
                o.push('\\');
                o.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => o.push_str(&format!("\\x{:02x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push(q);
    o
}

/// 值的 repr 形式：dict/list/str/数字/None/bool（JSON 解出来的值）。
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True".into() } else { "False".into() },
        Value::Number(n) => py_num_str(n),
        Value::String(s) => py_str_repr(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!("{{{}}}", m.iter().map(|(k, v)| format!("{}: {}", py_str_repr(k), py_repr(v))).collect::<Vec<_>>().join(", ")),
    }
}

/// 元组的 repr 形式。
pub fn py_tuple_repr(items: &[Value]) -> String {
    if items.len() == 1 {
        return format!("({},)", py_repr(&items[0]));
    }
    format!("({})", items.iter().map(py_repr).collect::<Vec<_>>().join(", "))
}

pub fn py_num_str(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    py_float_str(n.as_f64().unwrap_or(0.0))
}

/// 浮点数的 repr 形式：整数值带 ".0"，其余最短往返表示。
pub fn py_float_str(f: f64) -> String {
    if f.is_nan() {
        return "nan".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if f == f.trunc() && f.abs() < 1e16 {
        return format!("{:.1}", f);
    }
    let s = format!("{}", f);
    // Rust 对极小/极大值不用科学计数；repr 形式在 <1e-4 或 >=1e16 用科学计数
    let a = f.abs();
    if a != 0.0 && (a < 1e-4 || a >= 1e16) {
        let e = format!("{:e}", f); // 1.5e-5
        if let Some((mant, exp)) = e.split_once('e') {
            let expn: i32 = exp.parse().unwrap_or(0);
            let sign = if expn < 0 { "-" } else { "+" };
            return format!("{}e{}{:02}", mant, sign, expn.abs());
        }
    }
    s
}

/// 按 n 位小数做银行家舍入（基于二进制精确值）后的 f64。
pub fn py_round(x: f64, ndigits: i32) -> f64 {
    if !x.is_finite() {
        return x;
    }
    if ndigits < 0 {
        let m = 10f64.powi(-ndigits);
        let y = x / m;
        let t = y.trunc();
        let r = if (y - t).abs() == 0.5 { if (t as i64) % 2 == 0 { t } else { t + y.signum() } } else { y.round() };
        return r * m;
    }
    // 按 x 的精确十进制值做“四舍六入五成双”。Rust 的 {:.N} 能给出精确十进制展开。
    let nd = ndigits as usize;
    let exact = format!("{:.*}", nd + 60, x.abs());
    let (ip, fp) = exact.split_once('.').unwrap_or((&exact, ""));
    let keep = &fp[..nd];
    let rest = &fp[nd..];
    let mut digits: Vec<u8> = format!("{}{}", ip, keep).bytes().map(|b| b - b'0').collect();
    let first = rest.as_bytes().first().map(|b| b - b'0').unwrap_or(0);
    let tail_nonzero = rest.bytes().skip(1).any(|b| b != b'0');
    let last_odd = digits.last().map(|d| d % 2 == 1).unwrap_or(false);
    let round_up = first > 5 || (first == 5 && (tail_nonzero || last_odd));
    if round_up {
        let mut i = digits.len();
        loop {
            if i == 0 {
                digits.insert(0, 1);
                break;
            }
            i -= 1;
            if digits[i] == 9 {
                digits[i] = 0;
            } else {
                digits[i] += 1;
                break;
            }
        }
    }
    let s: String = digits.iter().map(|d| (d + b'0') as char).collect();
    let (a, b) = s.split_at(s.len() - nd);
    let out: f64 = format!("{}.{}", if a.is_empty() { "0" } else { a }, if b.is_empty() { "0" } else { b }).parse().unwrap_or(x);
    let out = if x < 0.0 { -out } else { out };
    if out == 0.0 { 0.0 } else { out }
}

/// 按 ".{p}g" 格式化：p 位有效数字，指数 < -4 或 >= p 用科学计数，去掉尾随 0。
pub fn fmt_g(x: f64, p: usize) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let p = p.max(1);
    let e_str = format!("{:.*e}", p - 1, x);
    let (mant, exp) = e_str.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap_or(0);
    if exp < -4 || exp >= p as i32 {
        let mut m = mant.to_string();
        if m.contains('.') {
            m = m.trim_end_matches('0').trim_end_matches('.').to_string();
        }
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{}{:02}", m, sign, exp.abs())
    } else {
        let decimals = (p as i32 - 1 - exp).max(0) as usize;
        let mut s = format!("{:.*}", decimals, x);
        if s.contains('.') {
            s = s.trim_end_matches('0').trim_end_matches('.').to_string();
        }
        s
    }
}

/// 按 ".{p}%" 格式化为百分数。
pub fn fmt_pct(x: f64, p: usize) -> String {
    format!("{:.*}%", p, x * 100.0)
}

pub fn py_round0(x: f64) -> i64 {
    py_round(x, 0) as i64
}

/// dict 取值辅助（键不存在或不是对象时返回 None）。
pub trait JsonExt {
    fn key(&self, k: &str) -> Option<&Value>;
    /// d.get(k)：不存在或为 null 视为 None
    fn opt(&self, k: &str) -> Option<&Value> {
        match self.key(k) {
            Some(Value::Null) | None => None,
            Some(v) => Some(v),
        }
    }
    fn str_or<'a>(&'a self, k: &str, d: &'a str) -> &'a str {
        match self.key(k) {
            Some(Value::String(s)) => s.as_str(),
            _ => d,
        }
    }
    /// str(d.get(k, default))：非字符串值转字符串
    fn string_or(&self, k: &str, d: &str) -> String {
        match self.key(k) {
            Some(Value::Null) | None => d.to_string(),
            Some(v) => as_str_lossy(v),
        }
    }
    /// float(d.get(k, default))
    fn f64_or(&self, k: &str, d: f64) -> f64 {
        self.opt(k).and_then(as_f64).unwrap_or(d)
    }
    /// int(d.get(k, default))
    fn i64_or(&self, k: &str, d: i64) -> i64 {
        self.opt(k).and_then(as_i64).unwrap_or(d)
    }
    /// bool(d.get(k))
    fn truthy_key(&self, k: &str) -> bool {
        self.key(k).map(truthy).unwrap_or(false)
    }
    /// d.get(k) or default：假值时回退
    fn or_else<'a>(&'a self, k: &str, d: &'a Value) -> &'a Value {
        match self.key(k) {
            Some(v) if truthy(v) => v,
            _ => d,
        }
    }
    fn list_of(&self, k: &str) -> &[Value] {
        match self.key(k) {
            Some(v) => lua_list(v),
            None => &[],
        }
    }
    fn obj(&self, k: &str) -> Option<&Map> {
        match self.key(k) {
            Some(Value::Object(m)) => Some(m),
            _ => None,
        }
    }
}

impl JsonExt for Value {
    fn key(&self, k: &str) -> Option<&Value> {
        match self {
            Value::Object(m) => m.get(k),
            _ => None,
        }
    }
}

impl JsonExt for Map {
    fn key(&self, k: &str) -> Option<&Value> {
        self.get(k)
    }
}

impl JsonExt for Option<&Value> {
    fn key(&self, k: &str) -> Option<&Value> {
        self.and_then(|v| v.key(k))
    }
}

/// 紧凑 JSON 文本（不转义非 ASCII，分隔符不带空格）。
pub fn dumps_compact(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".into())
}

/// 缩进 JSON 文本（不转义非 ASCII；键值分隔 ": "，项分隔 ","）。
pub fn dumps_indent(v: &Value, indent: usize) -> String {
    let mut buf = Vec::new();
    let ind = vec![b' '; indent];
    let fmt = serde_json::ser::PrettyFormatter::with_indent(&ind);
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
    serde::Serialize::serialize(v, &mut ser).ok();
    String::from_utf8(buf).unwrap_or_default()
}

/// 构造 JSON 对象的便捷宏：`obj!{"a" => 1, "b" => "x"}`（保持插入顺序）。
#[macro_export]
macro_rules! obj {
    () => { serde_json::Value::Object(serde_json::Map::new()) };
    ($($k:expr => $v:expr),+ $(,)?) => {{
        let mut m = serde_json::Map::new();
        $( m.insert(($k).to_string(), serde_json::json!($v)); )+
        serde_json::Value::Object(m)
    }};
}

pub fn now_s() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 单调时钟秒数（time.monotonic / perf_counter）。
pub fn mono_s() -> f64 {
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_secs_f64()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn float_repr() {
        assert_eq!(py_float_str(15.0), "15.0");
        assert_eq!(py_float_str(0.1), "0.1");
        assert_eq!(py_float_str(1.5e-5), "1.5e-05");
        assert_eq!(py_round(2.675, 2), 2.67);
        assert_eq!(py_round(0.5, 0), 0.0);
        assert_eq!(py_round(1.5, 0), 2.0);
        assert_eq!(py_round(12.345, 1), 12.3);
        assert_eq!(py_round(2.5, 0), 2.0);
        assert_eq!(py_round(0.125, 2), 0.12);
        assert_eq!(py_round(-1.25, 1), -1.2);
        assert_eq!(py_round(9.996, 2), 10.0);
        assert_eq!(py_round(123.456, -1), 120.0);
    }
    #[test]
    fn mods() {
        let v = vec!["speed-module-2".to_string(), "speed-module-2".to_string(), String::new()];
        assert_eq!(mods_str(&v), "2×speed-module-2");
        assert_eq!(mods_str(&[]), "-");
    }
}
