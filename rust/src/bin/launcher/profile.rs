use fai::core::{
    cli::detect_factorio_paths, config::read_build_mode_from_toml, rcon::MOD_NAME,
    utils::atomic_write_text, BuildMode, Error, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io,
    net::{Ipv4Addr, Ipv6Addr},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    },
};

pub(super) const MOD_VERSION: &str = "0.2.9";
pub(super) const DEFAULT_GAME_PORT: u16 = 34197;
pub(super) const DEFAULT_RCON_PORT: u16 = 27015;
pub(super) const GEMINI_API_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub(super) const GEMINI_DEFAULT_MODEL: &str = "gemini-3.8-flash";
pub(super) const ANTHROPIC_API_URL: &str = "https://api.anthropic.com";
pub(super) const ANTHROPIC_DEFAULT_MODEL: &str = "claude-sonnet-5-6";
pub(super) const BUILD_MODES: [(&str, &str); 4] = [
    ("ghost", "虚影（AI 画蓝图，你或建设机器人来建）"),
    ("character", "角色亲手建（AI 角色采矿、搓建材、走过去建，零作弊）"),
    ("character_free", "角色亲手建・免材料（AI 角色走过去建，不攒材料）"),
    ("instant", "直接建造（建筑瞬间生成，不消耗材料）"),
];
pub(super) const OFFICIAL_MODS: &[&str] = &["base", "space-age", "quality", "elevated-rails"];
pub(super) const GAME_LOCALES: [(&str, &str); 10] = [
    ("auto", "跟随系统（自动）"),
    ("zh-CN", "简体中文（zh-CN）"),
    ("zh-TW", "繁體中文（zh-TW）"),
    ("en", "English（en）"),
    ("ja", "日本語（ja）"),
    ("ko", "한국어（ko）"),
    ("de", "Deutsch（de）"),
    ("fr", "Français（fr）"),
    ("ru", "Русский（ru）"),
    ("es-ES", "Español（es-ES）"),
];

pub(super) fn default_build_mode() -> String {
    "ghost".into()
}

pub(super) fn default_game_locale() -> String {
    "auto".into()
}

pub(super) fn normalize_game_locale(value: &str) -> &'static str {
    let trimmed = value.trim();
    GAME_LOCALES
        .iter()
        .find(|(code, _)| code.eq_ignore_ascii_case(trimmed))
        .map_or("auto", |(code, _)| *code)
}

pub(super) fn game_locale_index(value: &str) -> usize {
    let key = normalize_game_locale(value);
    GAME_LOCALES
        .iter()
        .position(|(code, _)| *code == key)
        .unwrap_or(0)
}

pub(super) fn game_locale_label(value: &str) -> &'static str {
    GAME_LOCALES[game_locale_index(value)].1
}

pub(super) fn game_locale_ini_value(value: &str) -> &'static str {
    match normalize_game_locale(value) {
        "auto" => "",
        other => other,
    }
}

pub(super) fn valid_mod_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

pub(super) fn versioned_mod_suffix(suffix: &str) -> bool {
    let version = suffix.strip_prefix('_').unwrap_or("");
    let version = version.strip_suffix(".zip").unwrap_or(version);
    let parts: Vec<_> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

pub(super) fn valid_mod_dir(dir: &Path) -> bool {
    let info = dir.join("info.json");
    let Ok(raw) = fs::read_to_string(&info) else {
        return false;
    };
    serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
        .is_ok_and(|value| value.is_object())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DetectedModList {
    pub path: PathBuf,
    pub enabled_mods: Vec<String>,
    pub missing_mods: Vec<String>,
    pub space_age_enabled: Option<bool>,
}

pub(super) fn factorio_root_from_input(input: &str) -> Option<PathBuf> {
    let trimmed = input.trim().trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    if path.is_dir() && path.join("data").join("base").join("info.json").is_file() {
        return Some(path);
    }
    path.ancestors()
        .skip(1)
        .find(|dir| dir.join("data").join("base").join("info.json").is_file())
        .map(Path::to_path_buf)
        .or_else(|| path.is_dir().then_some(path))
}

pub(super) fn detect_game_mod_list_in(mods_dir: &Path) -> Result<DetectedModList> {
    let list_path = mods_dir.join("mod-list.json");
    if !list_path.is_file() {
        return Err(Error::Value(format!(
            "未在 {} 找到 mod-list.json，请先启动一次游戏或手动点“浏览…”选择",
            mods_dir.display()
        )));
    }
    let raw = fs::read_to_string(&list_path)?;
    let parsed: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|e| Error::Value(format!("无法读取游戏模组列表 {}：{e}", list_path.display())))?;
    let rows = parsed["mods"]
        .as_array()
        .ok_or_else(|| Error::Value(format!("模组列表 {} 缺少 mods 数组", list_path.display())))?;
    let mut enabled_set = HashSet::new();
    let mut space_age_enabled = None;
    for row in rows {
        let name = row["name"]
            .as_str()
            .filter(|name| valid_mod_name(name))
            .ok_or_else(|| {
                Error::Value(format!("模组列表 {} 包含无效名称", list_path.display()))
            })?;
        let enabled = row["enabled"] == true;
        if name == "space-age" {
            space_age_enabled = Some(enabled);
        }
        if enabled && name != MOD_NAME && !OFFICIAL_MODS.contains(&name) {
            enabled_set.insert(name.to_owned());
        }
    }
    let mut found = HashSet::new();
    for entry in fs::read_dir(mods_dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let name = entry.file_name();
        let text = name.to_string_lossy();
        let is_valid = if ft.is_dir() {
            valid_mod_dir(&entry.path())
        } else {
            ft.is_file() && text.ends_with(".zip")
        };
        if !is_valid {
            continue;
        }
        for wanted in &enabled_set {
            if text == wanted.as_str()
                || text == format!("{wanted}.zip")
                || text
                    .strip_prefix(wanted.as_str())
                    .is_some_and(versioned_mod_suffix)
            {
                found.insert(wanted.clone());
            }
        }
    }
    let mut enabled_mods: Vec<String> = enabled_set.iter().cloned().collect();
    enabled_mods.sort();
    let mut missing_mods: Vec<String> = enabled_set.difference(&found).cloned().collect();
    missing_mods.sort();
    Ok(DetectedModList {
        path: list_path,
        enabled_mods,
        missing_mods,
        space_age_enabled,
    })
}

pub(super) fn detect_game_mod_list(factorio: &str) -> Result<DetectedModList> {
    let root = factorio_root_from_input(factorio);
    let detected = detect_factorio_paths(root.as_deref(), None);
    if detected.portable {
        if let Some(dir) = detected.mods_dir {
            return detect_game_mod_list_in(&dir);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = detected.mods_dir {
        candidates.push(dir);
    }
    if let Some(root_dir) = root {
        let portable = root_dir.join("mods");
        if !candidates.contains(&portable) {
            candidates.push(portable);
        }
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let roaming = PathBuf::from(appdata).join("Factorio").join("mods");
        if !candidates.contains(&roaming) {
            candidates.push(roaming);
        }
    }
    if let Some(existing) = candidates
        .iter()
        .find(|dir| dir.join("mod-list.json").is_file())
    {
        return detect_game_mod_list_in(existing);
    }
    if let Some(first) = candidates.first() {
        return detect_game_mod_list_in(first);
    }
    Err(Error::Value(
        "无法定位 Factorio 的 mods 目录，请先选择 Factorio 主程序或手动浏览 mod-list.json".into(),
    ))
}

pub(super) fn normalize_build_mode(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "character" => "character",
        "character_free" => "character_free",
        "instant" => "instant",
        _ => "ghost",
    }
}

pub(super) fn build_mode_index(value: &str) -> usize {
    let key = normalize_build_mode(value);
    BUILD_MODES
        .iter()
        .position(|(id, _)| *id == key)
        .unwrap_or(0)
}

pub(super) fn build_mode_label(value: &str) -> &'static str {
    BUILD_MODES[build_mode_index(value)].1
}

pub(super) fn split_build_mode(value: &str) -> (&'static str, bool) {
    match normalize_build_mode(value) {
        "character_free" => ("character", true),
        other => (other, false),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LlmProvider {
    DeepSeek,
    Gemini,
    Claude,
}

impl LlmProvider {
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::DeepSeek => "DeepSeek",
            Self::Gemini => "Gemini",
            Self::Claude => "Claude",
        }
    }

    pub const fn key_label(self) -> &'static str {
        match self {
            Self::DeepSeek => "DeepSeek API Key",
            Self::Gemini => "Gemini API Key",
            Self::Claude => "Claude API Key",
        }
    }

    pub const fn agent_provider(self) -> &'static str {
        match self {
            Self::DeepSeek => "openai",
            Self::Gemini => "gemini",
            Self::Claude => "anthropic",
        }
    }

    pub const fn default_api_base(self) -> &'static str {
        match self {
            Self::DeepSeek => fai::core::config::DEEPSEEK_API_URL,
            Self::Gemini => GEMINI_API_URL,
            Self::Claude => ANTHROPIC_API_URL,
        }
    }

    pub const fn default_model(self) -> &'static str {
        match self {
            Self::DeepSeek => fai::core::config::DEEPSEEK_DEFAULT_MODEL,
            Self::Gemini => GEMINI_DEFAULT_MODEL,
            Self::Claude => ANTHROPIC_DEFAULT_MODEL,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ApiKeys {
    pub deepseek: String,
    pub gemini: String,
    pub claude: String,
}

impl ApiKeys {
    pub fn any_non_empty(&self) -> bool {
        !self.deepseek.trim().is_empty()
            || !self.gemini.trim().is_empty()
            || !self.claude.trim().is_empty()
    }

    pub fn select(&self) -> Result<(LlmProvider, String)> {
        let filled: Vec<(LlmProvider, &str)> = [
            (LlmProvider::DeepSeek, self.deepseek.trim()),
            (LlmProvider::Gemini, self.gemini.trim()),
            (LlmProvider::Claude, self.claude.trim()),
        ]
        .into_iter()
        .filter(|(_, key)| !key.is_empty())
        .collect();
        match filled.as_slice() {
            [] => Err(Error::Value(
                "请填写任意一个 API Key（DeepSeek、Gemini 或 Claude），填哪一个就使用哪一个。"
                    .into(),
            )),
            [(provider, key)] => {
                validate_api_key(key, provider.key_label())?;
                Ok((*provider, (*key).to_owned()))
            }
            multiple => {
                let names: Vec<&str> = multiple
                    .iter()
                    .map(|(provider, _)| provider.display_name())
                    .collect();
                Err(Error::Value(format!(
                    "同时填写了多个 API Key（{}），请只保留要使用的一个，清空其余输入框。",
                    names.join("、")
                )))
            }
        }
    }
}

pub(super) fn validate_api_key(value: &str, label: &str) -> Result<()> {
    if value.is_empty() || value.len() > 512 || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(Error::Value(format!("请填写有效的 {label}")));
    }
    Ok(())
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    #[default]
    Local,
    Remote,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Preferences {
    pub mode: Mode,
    #[serde(default = "default_build_mode")]
    pub build_mode: String,
    pub factorio: String,
    pub save: String,
    pub mod_list: String,
    pub space_age: bool,
    #[serde(default = "default_game_locale")]
    pub game_locale: String,
    pub game_port: u16,
    pub local_rcon_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
    pub remote_save: String,
    pub remember: bool,
    key: Option<Vec<u8>>,
    gemini_key: Option<Vec<u8>>,
    claude_key: Option<Vec<u8>>,
    remote_password: Option<Vec<u8>>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            mode: Mode::Local,
            build_mode: default_build_mode(),
            factorio: String::new(),
            save: String::new(),
            mod_list: String::new(),
            space_age: false,
            game_locale: default_game_locale(),
            game_port: DEFAULT_GAME_PORT,
            local_rcon_port: DEFAULT_RCON_PORT,
            remote_host: "127.0.0.1".into(),
            remote_port: DEFAULT_RCON_PORT,
            remote_save: "default".into(),
            remember: false,
            key: None,
            gemini_key: None,
            claude_key: None,
            remote_password: None,
            extra: serde_json::Map::new(),
        }
    }
}

fn default_mode_from_package_config() -> Option<String> {
    let bundle = bundled_mod().ok()?;
    let root = bundle.parent()?.parent()?;
    for candidate in [root.join("server").join("config.toml"), root.join("config.toml")] {
        if let Some((mode, free, _)) = read_build_mode_from_toml(&candidate) {
            return Some(match (mode, free) {
                (BuildMode::Character, true) => "character_free".into(),
                _ => mode.as_str().into(),
            });
        }
    }
    None
}

impl Preferences {
    pub fn load(home: &Path) -> Result<Self> {
        let path = home.join("launcher.json");
        let (mut values, fresh) = match fs::read_to_string(&path) {
            Ok(text) => (
                serde_json::from_str(&text)
                    .map_err(|_| Error::Value(format!("无法读取配置文件 {}", path.display())))?,
                false,
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (Self::default(), true),
            Err(error) => return Err(error.into()),
        };
        if fresh {
            if let Some(mode) = default_mode_from_package_config() {
                values.build_mode = mode;
            }
        }
        values.build_mode = normalize_build_mode(&values.build_mode).into();
        values.game_locale = normalize_game_locale(&values.game_locale).into();
        if values.factorio.is_empty() {
            let detected = detect_factorio_paths(None, None);
            if let Some(root) = detected.factorio_dir {
                let executable = root.join(r"bin\x64\factorio.exe");
                if executable.is_file() {
                    values.factorio = executable.to_string_lossy().into_owned();
                    values.space_age = root.join("data").join("space-age").is_dir();
                }
            }
        }
        if fresh && values.mod_list.is_empty() {
            if let Ok(found) = detect_game_mod_list(&values.factorio) {
                if !found.enabled_mods.is_empty() && found.missing_mods.is_empty() {
                    values.mod_list = found.path.to_string_lossy().into_owned();
                    if let Some(enabled) = found.space_age_enabled {
                        let has_space_age = factorio_root_from_input(&values.factorio)
                            .is_some_and(|root| root.join("data").join("space-age").is_dir());
                        values.space_age = enabled && has_space_age;
                    }
                }
            }
        }
        Ok(values)
    }

    pub fn credentials(&self) -> Result<(ApiKeys, String)> {
        if !self.remember {
            return Ok((ApiKeys::default(), String::new()));
        }
        let decode = |value: &Option<Vec<u8>>| -> Result<String> {
            let Some(bytes) = value else {
                return Ok(String::new());
            };
            String::from_utf8(protect(bytes, false)?)
                .map_err(|_| Error::Value("无法读取此账号保存的密钥".into()))
        };
        Ok((
            ApiKeys {
                deepseek: decode(&self.key)?,
                gemini: decode(&self.gemini_key)?,
                claude: decode(&self.claude_key)?,
            },
            decode(&self.remote_password)?,
        ))
    }

    pub fn save(&mut self, home: &Path, keys: &ApiKeys, password: Option<&str>) -> Result<()> {
        self.build_mode = normalize_build_mode(&self.build_mode).into();
        self.game_locale = normalize_game_locale(&self.game_locale).into();
        if self.remember {
            let encode = |value: &str| -> Result<Option<Vec<u8>>> {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(protect(trimmed.as_bytes(), true)?))
                }
            };
            self.key = encode(&keys.deepseek)?;
            self.gemini_key = encode(&keys.gemini)?;
            self.claude_key = encode(&keys.claude)?;
            if let Some(password) = password {
                self.remote_password = Some(protect(password.as_bytes(), true)?);
            }
        } else {
            self.key = None;
            self.gemini_key = None;
            self.claude_key = None;
            self.remote_password = None;
        }
        atomic_write_text(
            &home.join("launcher.json"),
            &serde_json::to_string_pretty(self)?,
        )
    }

    pub fn save_game_locale(&mut self, home: &Path, locale: &str) -> Result<()> {
        let normalized = normalize_game_locale(locale);
        self.game_locale = normalized.into();
        let path = home.join("launcher.json");
        let mut stored = match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<Self>(&text)
                .map_err(|_| Error::Value(format!("无法读取配置文件 {}", path.display())))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.clone(),
            Err(error) => return Err(error.into()),
        };
        stored.build_mode = normalize_build_mode(&stored.build_mode).into();
        stored.game_locale = normalized.into();
        fs::create_dir_all(home)?;
        atomic_write_text(&path, &serde_json::to_string_pretty(&stored)?)
    }
}

fn protect(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    let size = u32::try_from(bytes.len()).map_err(|_| Error::Value("密钥太长".into()))?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: size,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    // The input slice remains valid for the call. DPAPI owns the output until LocalFree.
    let ok = unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if ok == 0 || output.pbData.is_null() {
        let detail = io::Error::last_os_error();
        return Err(Error::Io(format!("Windows 无法访问此账号的密钥：{detail}")));
    }
    let bytes = unsafe {
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        result
    };
    Ok(bytes)
}

pub(super) fn app_home() -> Result<PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| Error::Io("找不到 Windows 的 Local AppData".into()))?;
    Ok(root.join("FactorioAICommander"))
}

pub(super) fn bundled_mod() -> Result<PathBuf> {
    let executable = std::env::current_exe()?;
    let directory = executable
        .parent()
        .ok_or_else(|| Error::Io("找不到启动器目录".into()))?;
    directory
        .ancestors()
        .map(|path| path.join("mod").join("factorio_ai_bridge"))
        .find(|path| path.join("info.json").is_file())
        .ok_or_else(|| Error::Io("找不到附带的 Mod，请先完整解压 Windows ZIP".into()))
}

pub(super) fn session_dir(home: &Path, mode: Mode, parts: &[&str]) -> PathBuf {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    let key = format!("{:x}", hash.finalize());
    home.join(if mode == Mode::Local {
        "servers"
    } else {
        "connections"
    })
    .join(&key[..24])
}

pub(super) fn lock_session(directory: &Path) -> Result<File> {
    fs::create_dir_all(directory)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(directory.join("launcher.lock"))
        .map_err(|e| Error::Io(format!("无法打开这个服务器的数据目录：{e}")))
}

pub(super) fn password(value: &str, label: &str) -> Result<()> {
    if value.is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
        return Err(Error::Value(format!("请填写有效的 {label}")));
    }
    Ok(())
}

pub(super) fn remote_host(input: &str) -> Result<String> {
    let input = input.trim();
    let ip = input
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(input);
    if let Ok(addr) = ip.parse::<Ipv6Addr>() {
        return Ok(format!("[{addr}]"));
    }
    if let Ok(addr) = input.parse::<Ipv4Addr>() {
        return Ok(addr.to_string());
    }
    let domain = input.strip_suffix('.').unwrap_or(input);
    if domain.len() <= 253
        && domain.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
    {
        return Ok(input.to_ascii_lowercase());
    }
    Err(Error::Value(
        "主机请填 IP 或主机名，RCON 端口请另外填写".into(),
    ))
}

pub(super) fn port(input: &str, label: &str) -> Result<u16> {
    input
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|&value| value > 0)
        .ok_or_else(|| Error::Value(format!("{label} 请填 1 到 65535")))
}
