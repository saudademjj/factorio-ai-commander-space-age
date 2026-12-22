//! 配置：RCON 连接、调用方式、建造模式、事件防抖阈值、状态文件位置。
//!
//! 读取顺序（后者覆盖前者）：
//! 1. 内置默认值
//! 2. TOML 配置文件：环境变量 FAI_CONFIG 指定，否则 <SERVER_DIR>/config.toml（若存在）
//! 3. 环境变量：FAI_RCON_HOST / FAI_RCON_PORT / FAI_RCON_PASSWORD / FAI_RCON_PASSWORD_FILE /
//!    FAI_TRANSPORT / FAI_BUILD_MODE / FAI_STATE_FILE / ...
//!
//! SERVER_DIR：按以下顺序确定仓库/安装根 REPO_ROOT：
//! 环境变量 FAI_HOME → 从可执行文件所在目录逐级向上找含 `mod/factorio_ai_bridge/info.json` 的目录 →
//! 可执行文件所在目录；SERVER_DIR = REPO_ROOT/server。server/config.toml、rcon.pw、
//! base_state.json 都放在这里。

use super::utils::{as_f64, as_i64, truthy, Error, Json, JsonExt, Map, Result};
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const DEEPSEEK_API_URL: &str = "https://api.deepseek.com";
pub const DEEPSEEK_DEFAULT_MODEL: &str = "deepseek-flash";
/// Upper bound in seconds that fits signed 32-bit millisecond timer / socket APIs on all platforms.
pub(crate) const MAX_DURATION_SECS: u64 = 2_147_483;

pub fn repo_root() -> PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        if let Ok(h) = std::env::var("FAI_HOME") {
            if !h.trim().is_empty() {
                return PathBuf::from(h.trim());
            }
        }
        let exe = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));
        if let Some(dir) = exe.clone() {
            let mut cur: Option<&Path> = Some(dir.as_path());
            while let Some(d) = cur {
                if d.join("mod").join("factorio_ai_bridge").join("info.json").is_file() {
                    return d.to_path_buf();
                }
                cur = d.parent();
            }
        }
        exe.unwrap_or_else(|| PathBuf::from("."))
    })
    .clone()
}

pub fn server_dir() -> PathBuf {
    repo_root().join("server")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildMode {
    Character,
    Ghost,
    Instant,
}

impl BuildMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            BuildMode::Character => "character",
            BuildMode::Ghost => "ghost",
            BuildMode::Instant => "instant",
        }
    }
    pub fn parse(s: &str) -> Option<BuildMode> {
        match s {
            "character" => Some(BuildMode::Character),
            "ghost" => Some(BuildMode::Ghost),
            "instant" => Some(BuildMode::Instant),
            _ => None,
        }
    }
    pub const ALL: [&'static str; 3] = ["character", "ghost", "instant"];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    SilentCommand,
    FaiCommand,
}

impl Transport {
    pub fn as_str(&self) -> &'static str {
        match self {
            Transport::SilentCommand => "silent-command",
            Transport::FaiCommand => "fai-command",
        }
    }
    pub fn parse(s: &str) -> Option<Transport> {
        match s {
            "silent-command" => Some(Transport::SilentCommand),
            "fai-command" => Some(Transport::FaiCommand),
            _ => None,
        }
    }
    pub const ALL: [&'static str; 2] = ["silent-command", "fai-command"];
}

#[derive(Debug, Clone)]
pub struct RconSettings {
    pub host: String,
    pub port: u16,
    pub password: String,
    pub connect_timeout_s: f64,
    pub timeout_s: f64,
    pub transport: Transport,
    pub max_command_bytes: usize,
    pub chunk_bytes: usize,
    pub reconnect_max_backoff_s: f64,
    pub empty_retries: u32,
}

impl Default for RconSettings {
    fn default() -> Self {
        RconSettings {
            host: "127.0.0.1".into(),
            port: 27015,
            password: String::new(),
            connect_timeout_s: 5.0,
            timeout_s: 10.0,
            transport: Transport::FaiCommand,
            max_command_bytes: 8000,
            chunk_bytes: 6000,
            reconnect_max_backoff_s: 10.0,
            empty_retries: 2,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WatchSettings {
    pub poll_interval_s: f64,
    pub coalesce_window_s: f64,
    pub type_cooldown_s: IndexMap<String, f64>,
    pub wake_types: Vec<String>,
    pub missing_materials_rewake_s: f64,
}

impl Default for WatchSettings {
    fn default() -> Self {
        let cd: &[(&str, f64)] = &[
            ("under_attack", 30.0),
            ("entity_destroyed", 30.0),
            ("turret_low_ammo", 120.0),
            ("defense_damaged", 120.0),
            ("low_power", 60.0),
            ("agent_threat", 30.0),
            ("research_idle", 300.0),
            ("entities_frozen", 120.0),
            ("lightning_unprotected", 120.0),
            ("demolisher_threat", 60.0),
            ("spore_attack", 60.0),
            ("asteroid_damage", 30.0),
        ];
        let wake = [
            "player_chat", "research_finished", "research_idle", "job_done", "job_blocked", "job_failed",
            "agent_idle", "agent_died", "agent_threat", "agent_task_failed", "under_attack", "entity_destroyed",
            "turret_low_ammo", "defense_damaged", "low_power", "entities_frozen", "lightning_unprotected",
            "demolisher_threat", "spore_attack", "asteroid_damage",
        ];
        WatchSettings {
            poll_interval_s: 0.2,
            coalesce_window_s: 3.0,
            type_cooldown_s: cd.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            wake_types: wake.iter().map(|s| s.to_string()).collect(),
            missing_materials_rewake_s: 120.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentSettings {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub temperature: f64,
    pub max_tokens: i64,
    pub timeout_s: f64,
    pub max_tool_rounds: i64,
    pub max_history_messages: i64,
    pub chat_only: bool,
    pub announce_online: bool,
    pub max_session_tokens: u64,
    pub max_daily_tokens: u64,
    pub allowed_players: Vec<String>,
}

impl Default for AgentSettings {
    fn default() -> Self {
        AgentSettings {
            provider: "auto".into(),
            model: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            temperature: 0.2,
            max_tokens: 8192,
            timeout_s: 90.0,
            max_tool_rounds: 12,
            max_history_messages: 40,
            chat_only: false,
            announce_online: true,
            max_session_tokens: 0,
            max_daily_tokens: 0,
            allowed_players: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub rcon: RconSettings,
    pub watch: WatchSettings,
    pub agent: AgentSettings,
    pub build_mode: BuildMode,
    pub instant_research: bool,
    pub free_materials: bool,
    pub config_path: Option<PathBuf>,
    pub build_mode_from_env: bool,
    pub agent_id: String,
    pub surface: String,
    pub state_file: PathBuf,
    pub dashboard_token_budget: i64,
    pub lane_samples: i64,
    pub lane_sample_interval_s: f64,
    pub nest_clear: i64,
    pub rail_fallback: bool,
    pub rail_escalation_dist: i64,
    pub default_logistics: String,
    pub max_engineers_per_planet: i64,
    pub key_items: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            rcon: RconSettings::default(),
            watch: WatchSettings::default(),
            agent: AgentSettings::default(),
            build_mode: BuildMode::Ghost,
            instant_research: false,
            free_materials: false,
            config_path: None,
            build_mode_from_env: false,
            agent_id: "main".into(),
            surface: "nauvis".into(),
            state_file: server_dir().join("base_state.json"),
            dashboard_token_budget: 500,
            lane_samples: 5,
            lane_sample_interval_s: 2.0,
            nest_clear: 128,
            rail_fallback: true,
            rail_escalation_dist: 500,
            default_logistics: "auto".into(),
            max_engineers_per_planet: 8,
            key_items: [
                "iron-plate",
                "copper-plate",
                "steel-plate",
                "electronic-circuit",
                "automation-science-pack",
                "logistic-science-pack",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        }
    }
}

fn deep_merge(base: &mut Map, over: &Map) {
    for (k, v) in over {
        match (base.get_mut(k), v) {
            (Some(Value::Object(b)), Value::Object(o)) => deep_merge(b, o),
            _ => {
                base.insert(k.clone(), v.clone());
            }
        }
    }
}

fn toml_to_json(t: toml::Value) -> Json {
    match t {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(i) => json!(i),
        toml::Value::Float(f) => json!(f),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Datetime(d) => Value::String(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => {
            let mut m = Map::new();
            for (k, v) in t {
                m.insert(k, toml_to_json(v));
            }
            Value::Object(m)
        }
    }
}

fn read_text_utf8_sig(p: &Path) -> std::io::Result<String> {
    let b = std::fs::read(p)?;
    let s = String::from_utf8_lossy(&b).to_string();
    Ok(s.strip_prefix('\u{feff}').map(|x| x.to_string()).unwrap_or(s))
}

fn env_truthy(s: &str) -> bool {
    matches!(s.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

/// 加载配置：默认值 < TOML 文件 < 环境变量。
pub fn load_settings(path: Option<&Path>, env: Option<&HashMap<String, String>>) -> Result<Settings> {
    let owned_env: HashMap<String, String>;
    let env = match env {
        Some(e) => e,
        None => {
            owned_env = std::env::vars().collect();
            &owned_env
        }
    };
    let get = |k: &str| env.get(k).filter(|v| !v.is_empty()).cloned();

    let cfg_path: PathBuf = match path {
        Some(p) => p.to_path_buf(),
        None => match get("FAI_CONFIG") {
            Some(c) => PathBuf::from(c),
            None => server_dir().join("config.toml"),
        },
    };
    let mut data = Map::new();
    if cfg_path.exists() {
        let text = read_text_utf8_sig(&cfg_path)?;
        let t: toml::Value = toml::from_str(&text)
            .map_err(|e| Error::Value(format!("配置文件 {} 解析失败：{}", cfg_path.display(), e)))?;
        if let Value::Object(m) = toml_to_json(t) {
            data = m;
        }
    }

    let mut rcon_env = Map::new();
    if let Some(v) = get("FAI_RCON_HOST") {
        rcon_env.insert("host".into(), json!(v));
    }
    if let Some(v) = get("FAI_RCON_PORT") {
        let p: i64 = v.trim().parse().map_err(|_| Error::Value(format!("FAI_RCON_PORT 不是整数：{}", v)))?;
        rcon_env.insert("port".into(), json!(p));
    }
    if let Some(v) = get("FAI_RCON_PASSWORD") {
        rcon_env.insert("password".into(), json!(v));
    } else if let Some(f) = get("FAI_RCON_PASSWORD_FILE") {
        let pw_f = PathBuf::from(&f);
        if !pw_f.is_file() {
            return Err(Error::Value(format!("FAI_RCON_PASSWORD_FILE 指向的密码文件不存在或不可读：{}", pw_f.display())));
        }
        let pw = read_text_utf8_sig(&pw_f)
            .map_err(|e| Error::Value(format!("无法读取 FAI_RCON_PASSWORD_FILE ({})：{}", pw_f.display(), e)))?;
        rcon_env.insert("password".into(), json!(pw.trim()));
    }
    if let Some(v) = get("FAI_TRANSPORT") {
        rcon_env.insert("transport".into(), json!(v));
    }
    let mut top_env = Map::new();
    if !rcon_env.is_empty() {
        top_env.insert("rcon".into(), Value::Object(rcon_env));
    }
    let build_mode_from_env = get("FAI_BUILD_MODE").is_some();
    if let Some(v) = get("FAI_BUILD_MODE") {
        top_env.insert("build_mode".into(), json!(v));
    }
    if let Some(v) = get("FAI_INSTANT_RESEARCH") {
        top_env.insert("instant_research".into(), json!(env_truthy(&v)));
    }
    if let Some(v) = get("FAI_STATE_FILE") {
        top_env.insert("state_file".into(), json!(v));
    }
    let parse_int = |k: &str, v: &str| -> Result<i64> {
        v.trim().parse::<i64>().map_err(|_| Error::Value(format!("{} 不是整数：{}", k, v)))
    };
    if let Some(v) = get("FAI_NEST_CLEAR") {
        top_env.insert("nest_clear".into(), json!(parse_int("FAI_NEST_CLEAR", &v)?));
    }
    if let Some(v) = get("FAI_RAIL_FALLBACK") {
        top_env.insert("rail_fallback".into(), json!(env_truthy(&v)));
    }
    if let Some(v) = get("FAI_RAIL_ESCALATION_DIST") {
        top_env.insert("rail_escalation_dist".into(), json!(parse_int("FAI_RAIL_ESCALATION_DIST", &v)?));
    }
    if let Some(v) = get("FAI_LOGISTICS") {
        top_env.insert("default_logistics".into(), json!(v.trim().to_lowercase()));
    }
    if let Some(v) = get("FAI_MAX_ENGINEERS_PER_PLANET") {
        top_env.insert("max_engineers_per_planet".into(), json!(parse_int("FAI_MAX_ENGINEERS_PER_PLANET", &v)?));
    }
    let mut agent_env = Map::new();
    if let Some(v) = get("FAI_LLM_PROVIDER") {
        agent_env.insert("provider".into(), json!(v.trim().to_lowercase()));
    }
    if let Some(v) = get("FAI_LLM_MODEL") {
        agent_env.insert("model".into(), json!(v.trim()));
    }
    if let Some(v) = get("FAI_LLM_BASE_URL") {
        let old = data.get("agent").and_then(|a| a.get("base_url")).and_then(Json::as_str).unwrap_or("");
        if v.trim().trim_end_matches('/') != old.trim_end_matches('/') {
            agent_env.insert("api_key".into(), json!(""));
        }
        agent_env.insert("base_url".into(), json!(v.trim()));
    }
    if let Some(v) = env.get("FAI_LLM_API_KEY") {
        agent_env.insert("api_key".into(), json!(v.trim()));
    }
    if let Some(v) = get("FAI_AGENT_CHAT_ONLY") {
        agent_env.insert("chat_only".into(), json!(env_truthy(&v)));
    }
    if !agent_env.is_empty() {
        top_env.insert("agent".into(), Value::Object(agent_env));
    }

    let mut merged = data;
    deep_merge(&mut merged, &top_env);
    let base_dir = if cfg_path.exists() {
        cfg_path.parent().map(|p| p.to_path_buf()).unwrap_or_else(server_dir)
    } else {
        server_dir()
    };
    // 未显式提供密码时，自动尝试读取配置同目录下的 rcon.pw（或 password_file）
    if !matches!(merged.get("rcon"), Some(Value::Object(_))) && merged.get("rcon").is_some() {
        // rcon 不是表：交给校验报错
    } else {
        let mut rcon_m = match merged.remove("rcon") {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        let pw_file = rcon_m.remove("password_file");
        if !rcon_m.get("password").map(truthy).unwrap_or(false) {
            let cand = match pw_file.as_ref().and_then(|v| v.as_str()) {
                Some(f) if !f.is_empty() => {
                    let p = PathBuf::from(f);
                    if p.is_absolute() { p } else { base_dir.join(p) }
                }
                _ => base_dir.join("rcon.pw"),
            };
            if cand.exists() {
                if let Ok(t) = read_text_utf8_sig(&cand) {
                    rcon_m.insert("password".into(), json!(t.trim()));
                }
            }
        }
        merged.insert("rcon".into(), Value::Object(rcon_m));
    }
    if let Some(Value::String(sf)) = merged.get("state_file") {
        let p = PathBuf::from(sf);
        if !p.is_absolute() {
            merged.insert("state_file".into(), json!(base_dir.join(p).to_string_lossy()));
        }
    }
    let mut settings = settings_from_json(&Value::Object(merged))?;
    settings.config_path = Some(cfg_path);
    settings.build_mode_from_env = build_mode_from_env;
    Ok(settings)
}

/// 从磁盘 TOML 读取最新的 build_mode / free_materials / instant_research，用于运行期热重载。
/// 若文件不存在、解析失败或未显式声明 build_mode，返回 None。
pub fn read_build_mode_from_toml(path: &Path) -> Option<(BuildMode, bool, Option<bool>)> {
    let text = read_text_utf8_sig(path).ok()?;
    let t: toml::Value = toml::from_str(&text).ok()?;
    let Value::Object(m) = toml_to_json(t) else { return None; };
    let raw = m.get("build_mode")?.as_str()?.trim();
    let instant_research = m.get("instant_research").and_then(Value::as_bool);
    if raw.eq_ignore_ascii_case("character_free") {
        return Some((BuildMode::Character, true, instant_research));
    }
    let mode = BuildMode::parse(raw)?;
    let free = m.get("free_materials").and_then(Value::as_bool).unwrap_or(false);
    Some((mode, free, instant_research))
}

fn verr(loc: &str, msg: impl Into<String>) -> Error {
    Error::Value(format!("1 validation error for Settings\n{}\n  {}", loc, msg.into()))
}

fn need_f64(v: &Value, loc: &str) -> Result<f64> {
    if v.is_boolean() {
        return Err(verr(loc, "Input should be a valid number"));
    }
    as_f64(v).ok_or_else(|| verr(loc, "Input should be a valid number"))
}
fn need_positive_duration_s(v: &Value, loc: &str) -> Result<f64> {
    let secs = need_f64(v, loc)?;
    if !secs.is_finite() || secs <= 0.0 {
        return Err(verr(loc, "Input should be greater than 0"));
    }
    let dur = std::time::Duration::try_from_secs_f64(secs)
        .map_err(|_| verr(loc, "Input duration is out of supported range"))?;
    if dur.is_zero() {
        return Err(verr(loc, "Input should be greater than 0"));
    }
    if dur > std::time::Duration::from_secs(MAX_DURATION_SECS) {
        return Err(verr(loc, "Input duration is out of supported range"));
    }
    Ok(secs)
}
fn need_non_negative_duration_s(v: &Value, loc: &str) -> Result<f64> {
    let secs = need_f64(v, loc)?;
    if !secs.is_finite() || secs < 0.0 {
        return Err(verr(loc, "Input should be greater than or equal to 0"));
    }
    let dur = std::time::Duration::try_from_secs_f64(secs)
        .map_err(|_| verr(loc, "Input duration is out of supported range"))?;
    if dur > std::time::Duration::from_secs(MAX_DURATION_SECS) {
        return Err(verr(loc, "Input duration is out of supported range"));
    }
    Ok(secs)
}
fn need_i64(v: &Value, loc: &str) -> Result<i64> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else {
                let f = n.as_f64().unwrap_or(f64::NAN);
                if f.fract() == 0.0 { Ok(f as i64) } else { Err(verr(loc, "Input should be a valid integer, got a number with a fractional part")) }
            }
        }
        Value::String(s) => s.trim().parse::<i64>().map_err(|_| verr(loc, "Input should be a valid integer, unable to parse string as an integer")),
        Value::Bool(b) => Ok(*b as i64),
        _ => Err(verr(loc, "Input should be a valid integer")),
    }
}
fn need_bool(v: &Value, loc: &str) -> Result<bool> {
    match v {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) if n.as_i64() == Some(0) || n.as_i64() == Some(1) => Ok(n.as_i64() == Some(1)),
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" | "y" | "t" => Ok(true),
            "0" | "false" | "no" | "off" | "n" | "f" => Ok(false),
            _ => Err(verr(loc, "Input should be a valid boolean")),
        },
        _ => Err(verr(loc, "Input should be a valid boolean")),
    }
}
fn need_str(v: &Value, loc: &str) -> Result<String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        _ => Err(verr(loc, "Input should be a valid string")),
    }
}

/// 校验各字段约束并构造。
pub fn settings_from_json(v: &Value) -> Result<Settings> {
    let mut s = Settings::default();
    let m = match v {
        Value::Object(m) => m,
        _ => return Err(verr("", "Input should be a valid dictionary")),
    };
    if let Some(r) = m.get("rcon") {
        let r = r.as_object().ok_or_else(|| verr("rcon", "Input should be a valid dictionary or instance of RconSettings"))?;
        let rc = &mut s.rcon;
        if let Some(x) = r.get("host") { rc.host = need_str(x, "rcon.host")?; }
        if let Some(x) = r.get("port") {
            let p = need_i64(x, "rcon.port")?;
            if !(1..=65535).contains(&p) { return Err(verr("rcon.port", "Input should be between 1 and 65535")); }
            rc.port = p as u16;
        }
        if let Some(x) = r.get("password") { rc.password = need_str(x, "rcon.password")?; }
        if let Some(x) = r.get("connect_timeout_s") {
            rc.connect_timeout_s = need_positive_duration_s(x, "rcon.connect_timeout_s")?;
        }
        if let Some(x) = r.get("timeout_s") {
            rc.timeout_s = need_positive_duration_s(x, "rcon.timeout_s")?;
        }
        if let Some(x) = r.get("transport") {
            let t = need_str(x, "rcon.transport")?;
            rc.transport = Transport::parse(&t).ok_or_else(|| verr("rcon.transport", "Input should be 'silent-command' or 'fai-command'"))?;
        }
        if let Some(x) = r.get("max_command_bytes") {
            let n = need_i64(x, "rcon.max_command_bytes")?;
            if n < 1024 { return Err(verr("rcon.max_command_bytes", "Input should be greater than or equal to 1024")); }
            rc.max_command_bytes = n as usize;
        }
        if let Some(x) = r.get("chunk_bytes") {
            let n = need_i64(x, "rcon.chunk_bytes")?;
            if n < 512 { return Err(verr("rcon.chunk_bytes", "Input should be greater than or equal to 512")); }
            if n > rc.max_command_bytes as i64 - 512 {
                return Err(verr("rcon.chunk_bytes", "Value error, chunk_bytes 必须比 max_command_bytes 小至少 512 字节"));
            }
            rc.chunk_bytes = n as usize;
        }
        if let Some(x) = r.get("reconnect_max_backoff_s") {
            rc.reconnect_max_backoff_s = need_positive_duration_s(x, "rcon.reconnect_max_backoff_s")?;
        }
        if let Some(x) = r.get("empty_retries") {
            let n = need_i64(x, "rcon.empty_retries")?;
            if !(0..=5).contains(&n) { return Err(verr("rcon.empty_retries", "Input should be between 0 and 5")); }
            rc.empty_retries = n as u32;
        }
    }
    if let Some(w) = m.get("watch") {
        let w = w.as_object().ok_or_else(|| verr("watch", "Input should be a valid dictionary"))?;
        let ws = &mut s.watch;
        if let Some(x) = w.get("poll_interval_s") {
            ws.poll_interval_s = need_positive_duration_s(x, "watch.poll_interval_s")?;
        }
        if let Some(x) = w.get("coalesce_window_s") {
            ws.coalesce_window_s = need_f64(x, "watch.coalesce_window_s")?;
            if ws.coalesce_window_s < 0.0 { return Err(verr("watch.coalesce_window_s", "Input should be greater than or equal to 0")); }
        }
        if let Some(x) = w.get("type_cooldown_s") {
            let o = x.as_object().ok_or_else(|| verr("watch.type_cooldown_s", "Input should be a valid dictionary"))?;
            let mut mm = IndexMap::new();
            for (k, v) in o {
                mm.insert(k.clone(), need_f64(v, &format!("watch.type_cooldown_s.{}", k))?);
            }
            ws.type_cooldown_s = mm;
        }
        if let Some(x) = w.get("wake_types") {
            let a = x.as_array().ok_or_else(|| verr("watch.wake_types", "Input should be a valid list"))?;
            ws.wake_types = a.iter().enumerate().map(|(i, v)| need_str(v, &format!("watch.wake_types.{}", i))).collect::<Result<_>>()?;
        }
        if let Some(x) = w.get("missing_materials_rewake_s") {
            ws.missing_materials_rewake_s = need_non_negative_duration_s(x, "watch.missing_materials_rewake_s")?;
        }
    }
    if let Some(a) = m.get("agent") {
        let a = a.as_object().ok_or_else(|| verr("agent", "Input should be a valid dictionary"))?;
        let ag = &mut s.agent;
        if let Some(x) = a.get("provider") { ag.provider = need_str(x, "agent.provider")?; }
        if let Some(x) = a.get("model") { ag.model = need_str(x, "agent.model")?; }
        if let Some(x) = a.get("base_url") { ag.base_url = need_str(x, "agent.base_url")?; }
        if let Some(x) = a.get("api_key") { ag.api_key = need_str(x, "agent.api_key")?; }
        if let Some(x) = a.get("temperature") {
            ag.temperature = need_f64(x, "agent.temperature")?;
            if !(0.0..=2.0).contains(&ag.temperature) { return Err(verr("agent.temperature", "Input should be between 0 and 2")); }
        }
        if let Some(x) = a.get("max_tokens") {
            ag.max_tokens = need_i64(x, "agent.max_tokens")?;
            if !(128..=32768).contains(&ag.max_tokens) { return Err(verr("agent.max_tokens", "Input should be between 128 and 32768")); }
        }
        if let Some(x) = a.get("timeout_s") {
            ag.timeout_s = need_positive_duration_s(x, "agent.timeout_s")?;
        }
        if let Some(x) = a.get("max_tool_rounds") {
            ag.max_tool_rounds = need_i64(x, "agent.max_tool_rounds")?;
            if !(1..=40).contains(&ag.max_tool_rounds) { return Err(verr("agent.max_tool_rounds", "Input should be between 1 and 40")); }
        }
        if let Some(x) = a.get("max_history_messages") {
            ag.max_history_messages = need_i64(x, "agent.max_history_messages")?;
            if !(6..=200).contains(&ag.max_history_messages) { return Err(verr("agent.max_history_messages", "Input should be between 6 and 200")); }
        }
        if let Some(x) = a.get("chat_only") { ag.chat_only = need_bool(x, "agent.chat_only")?; }
        if let Some(x) = a.get("announce_online") { ag.announce_online = need_bool(x, "agent.announce_online")?; }
        for (name, limit) in [("max_session_tokens", &mut ag.max_session_tokens), ("max_daily_tokens", &mut ag.max_daily_tokens)] {
            if let Some(value) = a.get(name) {
                *limit = need_i64(value, name)?.try_into().map_err(|_| verr(name, "Input should be non-negative"))?;
            }
        }
        if let Some(value) = a.get("allowed_players") {
            ag.allowed_players = serde_json::from_value(value.clone())?;
        }
    }
    if m.get("build_mode").and_then(Value::as_str).is_some_and(|v| v.trim().eq_ignore_ascii_case("character_free")) {
        s.build_mode = BuildMode::Character;
        s.free_materials = true;
    } else {
        if let Some(x) = m.get("free_materials") { s.free_materials = need_bool(x, "free_materials")?; }
        if let Some(x) = m.get("build_mode") {
            s.build_mode = BuildMode::parse(&need_str(x, "build_mode")?)
                .ok_or_else(|| verr("build_mode", "Input should be 'character', 'ghost' or 'instant'"))?;
        }
    }
    if let Some(x) = m.get("instant_research") {
        s.instant_research = need_bool(x, "instant_research")?;
    }
    if let Some(x) = m.get("agent_id") { s.agent_id = need_str(x, "agent_id")?; }
    if let Some(x) = m.get("surface") { s.surface = need_str(x, "surface")?; }
    if let Some(x) = m.get("state_file") { s.state_file = PathBuf::from(need_str(x, "state_file")?); }
    if let Some(x) = m.get("dashboard_token_budget") {
        s.dashboard_token_budget = need_i64(x, "dashboard_token_budget")?;
        if s.dashboard_token_budget < 100 { return Err(verr("dashboard_token_budget", "Input should be greater than or equal to 100")); }
    }
    if let Some(x) = m.get("lane_samples") {
        s.lane_samples = need_i64(x, "lane_samples")?;
        if s.lane_samples < 1 { return Err(verr("lane_samples", "Input should be greater than or equal to 1")); }
    }
    if let Some(x) = m.get("lane_sample_interval_s") {
        s.lane_sample_interval_s = need_f64(x, "lane_sample_interval_s")?;
        if s.lane_sample_interval_s < 0.0 { return Err(verr("lane_sample_interval_s", "Input should be greater than or equal to 0")); }
    }
    if let Some(x) = m.get("nest_clear") {
        s.nest_clear = need_i64(x, "nest_clear")?;
        if s.nest_clear < 0 { return Err(verr("nest_clear", "Input should be greater than or equal to 0")); }
    }
    if let Some(x) = m.get("rail_fallback") { s.rail_fallback = need_bool(x, "rail_fallback")?; }
    if let Some(x) = m.get("rail_escalation_dist") {
        s.rail_escalation_dist = need_i64(x, "rail_escalation_dist")?;
        if s.rail_escalation_dist < 50 { return Err(verr("rail_escalation_dist", "Input should be greater than or equal to 50")); }
    }
    if let Some(x) = m.get("default_logistics") {
        let t = need_str(x, "default_logistics")?;
        if !["auto", "bus", "bot"].contains(&t.as_str()) {
            return Err(verr("default_logistics", "Input should be 'auto', 'bus' or 'bot'"));
        }
        s.default_logistics = t;
    }
    if let Some(x) = m.get("max_engineers_per_planet") {
        s.max_engineers_per_planet = need_i64(x, "max_engineers_per_planet")?;
        if !(1..=32).contains(&s.max_engineers_per_planet) { return Err(verr("max_engineers_per_planet", "Input should be between 1 and 32")); }
    }
    if let Some(x) = m.get("key_items") {
        let a = x.as_array().ok_or_else(|| verr("key_items", "Input should be a valid list"))?;
        s.key_items = a.iter().enumerate().map(|(i, v)| need_str(v, &format!("key_items.{}", i))).collect::<Result<_>>()?;
    }
    let _ = as_i64; // 保留以备扩展
    Ok(s)
}

impl Settings {
    /// 给仪表盘/诊断用的只读摘要（不含密码）。
    pub fn summary(&self) -> Json {
        json!({
            "build_mode": self.build_mode.as_str(),
            "instant_research": self.instant_research,
            "agent_id": self.agent_id,
            "surface": self.surface,
            "state_file": self.state_file.to_string_lossy(),
            "rcon": {"host": self.rcon.host, "port": self.rcon.port, "transport": self.rcon.transport.as_str()},
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn env_overrides() {
        let dir = std::env::temp_dir().join(format!("fai-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, "build_mode = \"character\"\nstate_file = \"st.json\"\n[rcon]\nport = 27100\n").unwrap();
        std::fs::write(dir.join("rcon.pw"), "secretpw\n").unwrap();
        let mut env = HashMap::new();
        env.insert("FAI_RCON_HOST".to_string(), "10.0.0.2".to_string());
        let s = load_settings(Some(&cfg), Some(&env)).unwrap();
        assert_eq!(s.build_mode, BuildMode::Character);
        assert_eq!(s.rcon.port, 27100);
        assert_eq!(s.rcon.host, "10.0.0.2");
        assert_eq!(s.rcon.password, "secretpw");
        assert_eq!(s.state_file, dir.join("st.json"));
        env.insert("FAI_BUILD_MODE".to_string(), "instant".to_string());
        let s = load_settings(Some(&cfg), Some(&env)).unwrap();
        assert_eq!(s.build_mode, BuildMode::Instant);

        let relative_credential = dir.join("旧凭据.txt");
        std::fs::write(&relative_credential, "\u{feff}from-config-file\r\n").unwrap();
        std::fs::write(&cfg, "\u{feff}state_file = \"st.json\"\n[rcon]\npassword_file = \"旧凭据.txt\"\n").unwrap();
        let s = load_settings(Some(&cfg), Some(&env)).unwrap();
        assert_eq!(s.rcon.password, "from-config-file");
        assert_eq!(s.state_file, dir.join("st.json"));

        let env_credential = dir.join("env-credential.txt");
        std::fs::write(&env_credential, "\u{feff}from-env-file\r\n").unwrap();
        env.insert("FAI_RCON_PASSWORD_FILE".into(), env_credential.to_string_lossy().into_owned());
        let s = load_settings(Some(&cfg), Some(&env)).unwrap();
        assert_eq!(s.rcon.password, "from-env-file");

        // An explicit password wins even if the alternate env file is missing.
        std::fs::remove_file(env_credential).unwrap();
        env.insert("FAI_RCON_PASSWORD".into(), "explicit-env-password".into());
        let s = load_settings(Some(&cfg), Some(&env)).unwrap();
        assert_eq!(s.rcon.password, "explicit-env-password");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_fai_llm_api_key_env_clears_toml_api_key() {
        let dir = std::env::temp_dir().join(format!(
            "fai-cfg-clear-key-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        std::fs::write(
            &cfg,
            "[agent]\nprovider = \"openai\"\nbase_url = \"http://localhost:11434/v1\"\napi_key = \"stale-toml-key\"\n",
        )
        .unwrap();

        // Unset env var preserves the TOML api_key when base_url matches.
        let mut env = HashMap::new();
        env.insert("FAI_LLM_BASE_URL".into(), "http://localhost:11434/v1".into());
        let preserved = load_settings(Some(&cfg), Some(&env)).unwrap();
        assert_eq!(preserved.agent.api_key, "stale-toml-key");

        // Explicitly empty FAI_LLM_API_KEY clears the TOML api_key.
        env.insert("FAI_LLM_API_KEY".into(), String::new());
        let cleared = load_settings(Some(&cfg), Some(&env)).unwrap();
        assert_eq!(cleared.agent.api_key, "");

        // Whitespace-only FAI_LLM_API_KEY also clears the TOML api_key.
        env.insert("FAI_LLM_API_KEY".into(), "   ".into());
        let cleared_ws = load_settings(Some(&cfg), Some(&env)).unwrap();
        assert_eq!(cleared_ws.agent.api_key, "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_timeout_and_duration_bounds() {
        for bad in [
            json!({"agent": {"timeout_s": 0.0}}),
            json!({"agent": {"timeout_s": 1e-12}}),
            json!({"agent": {"timeout_s": -5.0}}),
            json!({"agent": {"timeout_s": 1e10}}),
            json!({"agent": {"timeout_s": 1e30}}),
            json!({"rcon": {"connect_timeout_s": 0.0}}),
            json!({"rcon": {"connect_timeout_s": 1e-12}}),
            json!({"rcon": {"connect_timeout_s": 1e10}}),
            json!({"rcon": {"connect_timeout_s": 1e30}}),
            json!({"rcon": {"timeout_s": -1.0}}),
            json!({"rcon": {"timeout_s": 1e-12}}),
            json!({"rcon": {"timeout_s": 1e10}}),
            json!({"rcon": {"timeout_s": 1e30}}),
            json!({"rcon": {"reconnect_max_backoff_s": 0.0}}),
            json!({"rcon": {"reconnect_max_backoff_s": 1e-12}}),
            json!({"rcon": {"reconnect_max_backoff_s": 1e30}}),
            json!({"watch": {"poll_interval_s": 0.0}}),
            json!({"watch": {"poll_interval_s": 1e-12}}),
            json!({"watch": {"poll_interval_s": 1e30}}),
            json!({"watch": {"missing_materials_rewake_s": -0.1}}),
            json!({"watch": {"missing_materials_rewake_s": 1e10}}),
            json!({"watch": {"missing_materials_rewake_s": 1e30}}),
        ] {
            assert!(
                settings_from_json(&bad).is_err(),
                "expected validation error for {bad}"
            );
        }

        let valid = settings_from_json(&json!({
            "agent": {"timeout_s": 30.0},
            "rcon": {"connect_timeout_s": 2.5, "timeout_s": 5.0, "reconnect_max_backoff_s": 15.0},
            "watch": {"poll_interval_s": 0.5, "missing_materials_rewake_s": 0.0}
        }))
        .unwrap();
        assert_eq!(valid.agent.timeout_s, 30.0);
        assert_eq!(valid.rcon.connect_timeout_s, 2.5);
        assert_eq!(valid.rcon.timeout_s, 5.0);
        assert_eq!(valid.rcon.reconnect_max_backoff_s, 15.0);
        assert_eq!(valid.watch.poll_interval_s, 0.5);
        assert_eq!(valid.watch.missing_materials_rewake_s, 0.0);
    }
}
