//! 一键安装、自检诊断与 Mod 打包 CLI（`fai setup` / `fai doctor` / `fai pack-mod`）。

use super::argparse::{Args, Outcome, Parser};
use super::config::{load_settings, repo_root, server_dir, BuildMode, Settings, Transport};
use super::rcon::{Bridge, FactorioBridge, MOD_NAME};
use super::utils::{atomic_write_text, dumps_indent, lua_list, Error, Json, JsonExt, Map, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

pub fn mod_src() -> PathBuf {
    repo_root().join("mod").join(MOD_NAME)
}

pub fn system_name() -> &'static str {
    if cfg!(windows) {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "Darwin"
    } else {
        "Linux"
    }
}

#[derive(Debug, Clone, Default)]
pub struct DetectedPaths {
    pub system: String,
    pub factorio_dir: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub mods_dir: Option<PathBuf>,
    pub config_ini: Option<PathBuf>,
    pub portable: bool,
    pub notes: Vec<String>,
}

pub fn read_mod_info(src: &Path) -> Result<Json> {
    let p = src.join("info.json");
    if !p.exists() {
        return Err(Error::Io(format!("找不到 Mod 描述文件：{}", p.display())));
    }
    Ok(serde_json::from_str(&std::fs::read_to_string(&p)?)?)
}

fn read_utf8_sig(p: &Path) -> std::io::Result<String> {
    let b = std::fs::read(p)?;
    let s = String::from_utf8_lossy(&b).to_string();
    Ok(s.strip_prefix('\u{feff}').map(|x| x.to_string()).unwrap_or(s))
}

fn read_config_path_cfg(factorio_dir: &Path) -> Option<bool> {
    let cfg = factorio_dir.join("config-path.cfg");
    let text = std::fs::read(&cfg).ok()?;
    for raw in String::from_utf8_lossy(&text).lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with("use-system-read-write-data-directories") {
            let val = line.split_once('=').map(|x| x.1).unwrap_or("");
            return Some(val.trim().eq_ignore_ascii_case("true"));
        }
    }
    None
}

fn home_dir() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 跨平台自动发现 Factorio 安装目录、读写数据目录、mods 目录和 config.ini。
pub fn detect_factorio_paths(factorio_dir: Option<&Path>, mods_dir: Option<&Path>) -> DetectedPaths {
    let sys_name = system_name();
    let home = home_dir();
    let env = |k: &str| std::env::var(k).ok().filter(|s| !s.is_empty());
    let mut res = DetectedPaths { system: sys_name.into(), ..Default::default() };
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(f) = factorio_dir {
        cands.push(f.to_path_buf());
    } else if let Some(f) = env("FACTORIO_DIR") {
        cands.push(PathBuf::from(f));
    }
    match sys_name {
        "Windows" => {
            let pf86 = PathBuf::from(env("PROGRAMFILES(X86)").unwrap_or_else(|| r"C:\Program Files (x86)".into()));
            let pf64 = PathBuf::from(env("PROGRAMFILES").unwrap_or_else(|| r"C:\Program Files".into()));
            cands.push(pf86.join("Steam").join("steamapps").join("common").join("Factorio"));
            cands.push(pf64.join("Factorio"));
            cands.push(PathBuf::from(r"D:\SteamLibrary\steamapps\common\Factorio"));
            cands.push(PathBuf::from(r"E:\SteamLibrary\steamapps\common\Factorio"));
            cands.push(PathBuf::from(r"D:\game\factorio"));
        }
        "Darwin" => {
            cands.push(home.join("Library/Application Support/Steam/steamapps/common/Factorio/factorio.app/Contents"));
            cands.push(PathBuf::from("/Applications/factorio.app/Contents"));
        }
        _ => {
            cands.push(home.join(".local/share/Steam/steamapps/common/Factorio"));
            cands.push(home.join(".steam/steam/steamapps/common/Factorio"));
            cands.push(PathBuf::from("/opt/factorio"));
        }
    }
    res.factorio_dir = cands.into_iter().find(|c| c.exists());
    let sys_data = match sys_name {
        "Windows" => PathBuf::from(env("APPDATA").unwrap_or_else(|| home.join("AppData").join("Roaming").to_string_lossy().to_string()))
            .join("Factorio"),
        "Darwin" => home.join("Library/Application Support/factorio"),
        _ => home.join(".factorio"),
    };
    if let Some(m) = mods_dir {
        res.mods_dir = Some(m.to_path_buf());
        res.data_dir = m.parent().map(|p| p.to_path_buf());
    } else {
        let use_sys = res.factorio_dir.as_ref().and_then(|d| read_config_path_cfg(d));
        if use_sys == Some(false) && res.factorio_dir.is_some() {
            let fd = res.factorio_dir.clone().unwrap();
            res.portable = true;
            res.mods_dir = Some(fd.join("mods"));
            res.data_dir = Some(fd);
            res.notes.push("检测到便携版 Factorio（config-path.cfg: use-system-read-write-data-directories=false）".into());
        } else if sys_data.exists() || use_sys == Some(true) {
            res.mods_dir = Some(sys_data.join("mods"));
            res.data_dir = Some(sys_data);
        } else if res.factorio_dir.as_ref().map(|d| d.join("mods").exists()).unwrap_or(false) {
            let fd = res.factorio_dir.clone().unwrap();
            res.portable = true;
            res.mods_dir = Some(fd.join("mods"));
            res.data_dir = Some(fd);
        } else {
            res.mods_dir = Some(sys_data.join("mods"));
            res.data_dir = Some(sys_data);
            res.notes.push("未找到既有 mods 目录，将使用系统默认位置（也可以通过 --mods-dir 手动指定）".into());
        }
    }
    if let Some(dd) = &res.data_dir {
        for ini in [dd.join("config").join("config.ini"), dd.join("config.ini")] {
            if ini.exists() {
                res.config_ini = Some(ini);
                break;
            }
        }
        if res.config_ini.is_none() {
            res.config_ini = Some(dd.join("config").join("config.ini"));
        }
    }
    res
}

fn json_config(path: &Path) -> Result<Map> {
    match read_utf8_sig(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| Error::Value(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(e.into()),
    }
}

/// 在 mods/mod-list.json 中启用指定 Mod，完整保留用户其他已装 Mod。
pub fn enable_mod_in_list(mods_dir: &Path, mod_name: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(mods_dir)?;
    let ml_path = mods_dir.join("mod-list.json");
    let mut doc = json_config(&ml_path)?;
    let mods = doc.entry("mods").or_insert_with(|| json!([])).as_array_mut()
        .filter(|mods| mods.iter().all(Json::is_object))
        .ok_or_else(|| Error::Value(format!("{}: mods 必须是对象列表", ml_path.display())))?;
    if !mods.iter().any(|m| m.key("name").and_then(|v| v.as_str()) == Some("base")) {
        mods.insert(0, json!({"name": "base", "enabled": true}));
    }
    let mut found = false;
    for m in mods.iter_mut() {
        if m.key("name").and_then(|v| v.as_str()) == Some(mod_name) {
            m.as_object_mut().unwrap().insert("enabled".into(), json!(true));
            found = true;
            break;
        }
    }
    if !found {
        mods.push(json!({"name": mod_name, "enabled": true}));
    }
    atomic_write_text(&ml_path, &(dumps_indent(&Value::Object(doc), 2) + "\n"))?;
    Ok(ml_path)
}

fn is_link_or_junction(p: &Path) -> bool {
    match std::fs::symlink_metadata(p) {
        Ok(md) => {
            if md.file_type().is_symlink() {
                return true;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
                return md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
            }
            #[allow(unreachable_code)]
            false
        }
        Err(_) => false,
    }
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().to_string();
        if name == ".DS_Store" || name == "__pycache__" || name.ends_with(".pyc") {
            continue;
        }
        let p = e.path();
        if p.is_dir() {
            copy_tree(&p, &dst.join(&name))?;
        } else {
            std::fs::copy(&p, dst.join(&name))?;
        }
    }
    Ok(())
}

/// 为 `factorio_ai_bridge_<version>.zip` 生成按数字版本号递增的排序键；
/// 仅接受标准三段纯十进制数字版本（`major.minor.patch`），其余非标准后缀排在前面并按文件名稳定排序。
fn mod_zip_version_key(name: &str) -> (Option<[u64; 3]>, &str) {
    let prefix = format!("{MOD_NAME}_");
    let parsed = name
        .strip_prefix(&prefix)
        .and_then(|rest| rest.strip_suffix(".zip"))
        .and_then(|ver| {
            let mut parts = ver.split('.');
            let parse_part = |part: &str| {
                (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| part.parse::<u64>().ok())
                    .flatten()
            };
            let major = parse_part(parts.next()?)?;
            let minor = parse_part(parts.next()?)?;
            let patch = parse_part(parts.next()?)?;
            if parts.next().is_some() {
                return None;
            }
            Some([major, minor, patch])
        });
    (parsed, name)
}

/// 将 factorio_ai_bridge 安装到 mods_dir（默认软链/目录联接，失败自动回退复制）并启用。
pub fn install_mod(mods_dir: &Path, src: &Path, copy: bool, enable: bool) -> Result<Json> {
    if !src.exists() {
        return Err(Error::Io(format!("找不到 Mod 源码目录：{}", src.display())));
    }
    std::fs::create_dir_all(mods_dir)?;
    let target = mods_dir.join(MOD_NAME);
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if target.exists() && !is_link_or_junction(&target) && canon(&target) == canon(src) {
        return Err(Error::Value(format!("目标路径不能与 Mod 源码目录相同：{}", target.display())));
    }
    let mut old_zips: Vec<String> = std::fs::read_dir(mods_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with(&format!("{}_", MOD_NAME)) && n.ends_with(".zip"))
        .collect();
    old_zips.sort_by(|a, b| mod_zip_version_key(a).cmp(&mod_zip_version_key(b)));
    if target.exists() || is_link_or_junction(&target) {
        if is_link_or_junction(&target) {
            if std::fs::remove_dir(&target).is_err() {
                std::fs::remove_file(&target)?;
            }
        } else if target.is_dir() {
            std::fs::remove_dir_all(&target)?;
        } else {
            std::fs::remove_file(&target)?;
        }
    }
    let src_abs = canon(src);
    let method;
    if !copy {
        if cfg!(windows) {
            let src_str = src_abs.to_string_lossy().trim_start_matches(r"\\?\").to_string();
            let r = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J", &target.to_string_lossy(), &src_str])
                .output();
            if matches!(&r, Ok(o) if o.status.success()) {
                method = "junction";
            } else {
                copy_tree(src, &target)?;
                method = "copy-fallback";
            }
        } else {
            #[cfg(unix)]
            {
                if std::os::unix::fs::symlink(&src_abs, &target).is_ok() {
                    method = "symlink";
                } else {
                    copy_tree(src, &target)?;
                    method = "copy-fallback";
                }
            }
            #[cfg(not(unix))]
            {
                copy_tree(src, &target)?;
                method = "copy-fallback";
            }
        }
    } else {
        copy_tree(src, &target)?;
        method = "copy";
    }
    let ml = if enable { Some(enable_mod_in_list(mods_dir, MOD_NAME)?) } else { None };
    let info = read_mod_info(src)?;
    Ok(json!({
        "target": target.to_string_lossy(),
        "method": method,
        "version": info.string_or("version", "?"),
        "mod_list": ml.map(|p| p.to_string_lossy().to_string()),
        "conflicting_zips": old_zips,
    }))
}

pub fn generate_rcon_password(length: usize) -> String {
    use rand::Rng;
    const ALPHA: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rngs::OsRng;
    (0..length).map(|_| ALPHA[rng.gen_range(0..ALPHA.len())] as char).collect()
}

/// 确保 rcon.pw 与 config.toml 就绪；已存在的密码文件直接复用。
pub fn ensure_rcon_and_config(
    config_path: &Path,
    pw_path: Option<&Path>,
    host: &str,
    port: u16,
    build_mode: &str,
    transport: &str,
    overwrite_config: bool,
) -> Result<Json> {
    if let Some(p) = config_path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let pw_file = pw_path.map(|p| p.to_path_buf()).unwrap_or_else(|| config_path.with_file_name("rcon.pw"));
    let mut pw_created = false;
    let existing_pw = if pw_file.exists() { read_utf8_sig(&pw_file).ok().map(|s| s.trim().to_string()) } else { None };
    let password = match existing_pw.filter(|s| !s.is_empty()) {
        Some(p) => p,
        None => {
            let p = generate_rcon_password(24);
            std::fs::write(&pw_file, format!("{}\n", p))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&pw_file, std::fs::Permissions::from_mode(0o600));
            }
            pw_created = true;
            p
        }
    };
    if build_mode != "character_free" && BuildMode::parse(build_mode).is_none() {
        return Err(Error::Value(format!("'{build_mode}' is not a valid BuildMode")));
    }
    let tr = Transport::parse(transport).ok_or_else(|| Error::Value(format!("'{}' is not a valid Transport", transport)))?;
    let mut cfg_written = false;
    if overwrite_config || !config_path.exists() {
        let body = format!(
            "# 由 `fai setup` 自动生成，可按需修改；环境变量 FAI_* 优先级更高。\n\n\
             build_mode = \"{}\"\nagent_id = \"main\"\nsurface = \"nauvis\"\nstate_file = \"base_state.json\"\n\n\
             [rcon]\nhost = \"{}\"\nport = {}\n# password 留空时自动读取同目录 rcon.pw\npassword = \"\"\n\
             transport = \"{}\"\ntimeout_s = 10.0\nmax_command_bytes = 8000\nchunk_bytes = 6000\n\n\
             [watch]\npoll_interval_s = 0.2\ncoalesce_window_s = 3.0\n",
            build_mode,
            host,
            port,
            tr.as_str()
        );
        std::fs::write(config_path, body)?;
        cfg_written = true;
    }
    let (mut eh, mut ep, mut epw) = (host.to_string(), port, password.clone());
    if !cfg_written && config_path.exists() {
        let empty = std::collections::HashMap::new();
        if let Ok(ex) = load_settings(Some(config_path), Some(&empty)) {
            eh = ex.rcon.host.clone();
            ep = ex.rcon.port;
            if !ex.rcon.password.is_empty() {
                epw = ex.rcon.password.clone();
            }
        }
    }
    Ok(json!({
        "config_path": config_path.to_string_lossy(),
        "config_written": cfg_written,
        "pw_path": pw_file.to_string_lossy(),
        "pw_created": pw_created,
        "password": epw,
        "host": eh,
        "port": ep,
    }))
}

/// 安全修改 Factorio 客户端 config.ini 的 [other] 段以启用本地 RCON（自动留 .fai.bak 备份）。
pub fn enable_client_rcon_in_ini(config_ini: &Path, host: &str, port: u16, password: &str) -> Result<Json> {
    if let Some(p) = config_ini.parent() {
        std::fs::create_dir_all(p)?;
    }
    let mut backup: Option<PathBuf> = None;
    let mut lines: Vec<String> = Vec::new();
    let mut newline = if cfg!(windows) { "\r\n" } else { "\n" };
    let suffix = config_ini.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    if config_ini.exists() {
        let b = config_ini.with_file_name(format!(
            "{}{}.fai.bak",
            config_ini.file_stem().unwrap_or_default().to_string_lossy(),
            suffix
        ));
        if !b.exists() {
            std::fs::copy(config_ini, &b)?;
        }
        backup = Some(b);
        let raw = std::fs::read(config_ini)?;
        if raw.windows(2).any(|w| w == b"\r\n") {
            newline = "\r\n";
        } else if raw.contains(&b'\n') {
            newline = "\n";
        }
        let text = String::from_utf8_lossy(&raw).to_string();
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_string();
        lines = text.lines().map(|s| s.to_string()).collect();
    }
    let sock_line = format!("local-rcon-socket={}:{}", host, port);
    let pw_line = format!("local-rcon-password={}", password);
    let mut out: Vec<String> = Vec::new();
    let (mut in_other, mut found_other, mut set_sock, mut set_pw) = (false, false, false, false);
    for line in &lines {
        let st = line.trim();
        if st.starts_with('[') && st.ends_with(']') {
            if in_other {
                if !set_sock {
                    out.push(sock_line.clone());
                    set_sock = true;
                }
                if !set_pw {
                    out.push(pw_line.clone());
                    set_pw = true;
                }
            }
            in_other = st.eq_ignore_ascii_case("[other]");
            if in_other {
                found_other = true;
            }
            out.push(line.clone());
            continue;
        }
        if in_other {
            let key = st.trim_start_matches([';', '#']).trim().split('=').next().unwrap_or("").trim().to_lowercase();
            if key == "local-rcon-socket" {
                if !set_sock {
                    out.push(sock_line.clone());
                    set_sock = true;
                }
                continue;
            }
            if key == "local-rcon-password" {
                if !set_pw {
                    out.push(pw_line.clone());
                    set_pw = true;
                }
                continue;
            }
        }
        out.push(line.clone());
    }
    if in_other {
        if !set_sock {
            out.push(sock_line.clone());
        }
        if !set_pw {
            out.push(pw_line.clone());
        }
    } else if !found_other {
        if out.last().map(|l| !l.trim().is_empty()).unwrap_or(false) {
            out.push(String::new());
        }
        out.extend([String::from("[other]"), sock_line, pw_line]);
    }
    let tmp = config_ini.with_file_name(format!(
        "{}{}.fai.tmp",
        config_ini.file_stem().unwrap_or_default().to_string_lossy(),
        suffix
    ));
    std::fs::write(&tmp, out.join(newline) + newline)?;
    std::fs::rename(&tmp, config_ini)?;
    Ok(json!({"config_ini": config_ini.to_string_lossy(), "backup": backup.map(|b| b.to_string_lossy().to_string())}))
}

fn quote_cli_arg(v: &str) -> String {
    if cfg!(windows) {
        format!("\"{}\"", v.replace('"', "\\\""))
    } else if v.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) && !v.is_empty() {
        v.to_string()
    } else {
        format!("'{}'", v.replace('\'', "'\"'\"'"))
    }
}

fn abspath(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().map(|c| c.join(p)).unwrap_or_else(|_| p.to_path_buf())
    }
}

/// 生成即贴即用的 MCP 客户端配置与 Claude Code 一行命令（Rust 版直接指向 fai-mcp 可执行文件）。
pub fn build_mcp_snippet(config_path: &Path) -> Json {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_default();
    let fai_mcp = exe_dir.join(if cfg!(windows) { "fai-mcp.exe" } else { "fai-mcp" });
    let cfg = abspath(config_path);
    let entry = json!({
        "command": fai_mcp.to_string_lossy(),
        "args": [],
        "env": {"FAI_CONFIG": cfg.to_string_lossy()},
    });
    let env_arg = quote_cli_arg(&format!("FAI_CONFIG={}", cfg.display()));
    let claude_cmd = format!("claude mcp add factorio --env {} -- {}", env_arg, quote_cli_arg(&fai_mcp.to_string_lossy()));
    json!({
        "mcp_json": {"mcpServers": {"factorio": entry.clone()}},
        "server_entry": entry,
        "claude_code_cmd": claude_cmd,
    })
}

/// 合并写入 Claude Desktop / Cursor 等 JSON MCP 配置文件（不覆盖其他已有 MCP 服务）。
pub fn write_mcp_config(target: &Path, server_entry: &Json, server_name: &str) -> Result<PathBuf> {
    let mut doc = json_config(target)?;
    let servers = doc.entry("mcpServers").or_insert_with(|| json!({})).as_object_mut()
        .ok_or_else(|| Error::Value(format!("{}: mcpServers 必须是对象", target.display())))?;
    servers.insert(server_name.into(), server_entry.clone());
    atomic_write_text(target, &(dumps_indent(&Value::Object(doc), 2) + "\n"))?;
    Ok(target.to_path_buf())
}

pub fn default_mcp_config_path(client: &str) -> Result<PathBuf> {
    let h = home_dir();
    match client {
        "cursor" => Ok(h.join(".cursor").join("mcp.json")),
        "claude-desktop" => Ok(match system_name() {
            "Windows" => PathBuf::from(std::env::var("APPDATA").unwrap_or_else(|_| h.join("AppData").join("Roaming").to_string_lossy().to_string()))
                .join("Claude")
                .join("claude_desktop_config.json"),
            "Darwin" => h.join("Library/Application Support/Claude/claude_desktop_config.json"),
            _ => h.join(".config/Claude/claude_desktop_config.json"),
        }),
        _ => Err(Error::Value(format!("不支持自动写入的客户端：{}（支持 claude-desktop / cursor）", client))),
    }
}

pub(super) fn walk_files(root: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk_files(&p, out);
            } else if p.is_file() {
                out.push(p);
            }
        }
    }
}

/// 按 Factorio 官方 Mod 规范打包 `factorio_ai_bridge_<version>.zip`。
pub fn pack_mod_zip(out_dir: &Path, src: &Path) -> Result<Json> {
    let info = read_mod_info(src)?;
    let name = info.string_or("name", MOD_NAME);
    let version = info.string_or("version", "?");
    let root_folder = format!("{}_{}", name, version);
    std::fs::create_dir_all(out_dir)?;
    let zip_path = out_dir.join(format!("{}.zip", root_folder));
    let mut files = Vec::new();
    walk_files(src, &mut files);
    // 按相对路径的分段序列排序（逐段比较）
    let rel_parts = |p: &Path| -> Vec<String> {
        p.strip_prefix(src).unwrap_or(p).components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect()
    };
    files.sort_by_key(|p| rel_parts(p));
    let f = std::fs::File::create(&zip_path)?;
    let mut zw = zip::ZipWriter::new(f);
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut added = Vec::new();
    for p in files {
        let parts = rel_parts(&p);
        if parts.iter().any(|x| x == "__pycache__" || x == ".git") {
            continue;
        }
        let fname = p.file_name().unwrap_or_default().to_string_lossy().to_string();
        let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        if fname == ".DS_Store" || fname == "Thumbs.db" || [".pyc", ".tmp", ".bak"].contains(&ext.as_str()) {
            continue;
        }
        let arc = format!("{}/{}", root_folder, parts.join("/"));
        zw.start_file(arc.clone(), opts).map_err(|e| Error::Io(e.to_string()))?;
        zw.write_all(&std::fs::read(&p)?)?;
        added.push(arc);
    }
    zw.finish().map_err(|e| Error::Io(e.to_string()))?;
    let bytes = std::fs::read(&zip_path)?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    Ok(json!({
        "zip_path": zip_path.to_string_lossy(),
        "version": version,
        "files": added.len(),
        "entries": added,
        "bytes": bytes.len(),
        "sha256": digest,
    }))
}

/// 一键诊断：运行时 / Mod 源码与安装状态 / 配置文件与密码 / 实机 RCON 连通性与 Mod 版本。
pub fn run_doctor(config_path: Option<&Path>, mods_dir: Option<&Path>, host_override: Option<&str>, port_override: Option<u16>) -> Result<Json> {
    let mut checks: Vec<Json> = Vec::new();
    let mut add = |name: &str, status: &str, detail: String, fix: &str| {
        let mut m = serde_json::Map::new();
        m.insert("name".into(), json!(name));
        m.insert("status".into(), json!(status));
        m.insert("detail".into(), json!(detail));
        if !fix.is_empty() {
            m.insert("fix".into(), json!(fix));
        }
        checks.push(Value::Object(m));
    };
    add(
        "runtime",
        "OK",
        format!("fai {} 原生可执行文件（Rust，配方求解优先 COPT 8，不可用时用内置 HiGHS）", env!("CARGO_PKG_VERSION")),
        "",
    );
    // 用 1×1 等式 LP 同时检验 COPT SDK 与授权；不可用时规划会自动改用内置 HiGHS。
    let forced = std::env::var("FAI_SOLVER").unwrap_or_default().trim().to_ascii_lowercase();
    let probe = if forced == "highs" {
        Err("FAI_SOLVER=highs".to_string())
    } else {
        copt::Solver::installed().and_then(|s| s.solve_eq(&[1.0], &[vec![(0, 1.0)]], &[1.0]))
    };
    match probe {
        Ok(_) => add("solver", "OK", "配方求解器：COPT 8（已检测到 SDK 与可用授权）".into(), ""),
        Err(err) if forced == "copt" => add(
            "solver",
            "FAIL",
            format!("配方求解器：FAI_SOLVER=copt，但 COPT 不可用（{err}）"),
            "安装 COPT 8 并配置授权，或删除 FAI_SOLVER 以使用内置 HiGHS",
        ),
        Err(err) => add(
            "solver",
            "OK",
            format!("配方求解器：内置 HiGHS（未使用 COPT：{}）", err.chars().take(120).collect::<String>()),
            "",
        ),
    }
    let src = mod_src();
    let src_info = read_mod_info(&src)?;
    let src_ver = src_info.string_or("version", "?");
    add("mod_source", "OK", format!("{} v{} (Factorio {})", MOD_NAME, src_ver, src_info.string_or("factorio_version", "?")), "");

    let det = detect_factorio_paths(None, mods_dir);
    match &det.mods_dir {
        Some(md) if md.exists() => {
            let installed = md.join(MOD_NAME);
            let mut zips: Vec<PathBuf> = std::fs::read_dir(md)
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            let n = p.file_name().unwrap_or_default().to_string_lossy().to_string();
                            n.starts_with(&format!("{}_", MOD_NAME)) && n.ends_with(".zip")
                        })
                        .collect()
                })
                .unwrap_or_default();
            zips.sort_by(|a, b| {
                let an = a.file_name().unwrap_or_default().to_string_lossy();
                let bn = b.file_name().unwrap_or_default().to_string_lossy();
                mod_zip_version_key(&an).cmp(&mod_zip_version_key(&bn))
            });
            if installed.join("info.json").exists() {
                let iv = std::fs::read_to_string(installed.join("info.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Json>(&t).ok())
                    .map(|j| j.string_or("version", "?"))
                    .unwrap_or_else(|| "?".into());
                if iv == src_ver {
                    add("mod_installed", "OK", format!("已安装 v{} → {}", iv, installed.display()), "");
                } else {
                    add("mod_installed", "WARN", format!("已安装版本 v{} != 源码 v{}", iv, src_ver), "fai setup");
                }
                if !zips.is_empty() {
                    let names: Vec<String> = zips.iter().map(|z| z.file_name().unwrap_or_default().to_string_lossy().to_string()).collect();
                    add(
                        "mod_conflict",
                        "WARN",
                        format!("mods 目录同时存在解压目录与压缩包（{}），Factorio 可能加载旧版", names.join(", ")),
                        &format!("删除 {} 中的旧 {}_*.zip 压缩包", md.display(), MOD_NAME),
                    );
                }
            } else if let Some(zp) = zips.last() {
                let stem = zp.file_stem().unwrap_or_default().to_string_lossy().to_string();
                let mut zv = stem.strip_prefix(&format!("{}_", MOD_NAME)).unwrap_or("?").to_string();
                if let Ok(f) = std::fs::File::open(zp) {
                    if let Ok(mut za) = zip::ZipArchive::new(f) {
                        let names: Vec<String> = za.file_names().map(|s| s.to_string()).collect();
                        if let Some(m) = names.iter().find(|n| n.ends_with("/info.json") || n.as_str() == "info.json") {
                            if let Ok(mut ent) = za.by_name(m) {
                                let mut s = String::new();
                                if std::io::Read::read_to_string(&mut ent, &mut s).is_ok() {
                                    if let Ok(j) = serde_json::from_str::<Json>(&s) {
                                        zv = j.string_or("version", &zv);
                                    }
                                }
                            }
                        }
                    }
                }
                let zn = zp.file_name().unwrap_or_default().to_string_lossy().to_string();
                if zv == src_ver {
                    add("mod_installed", "OK", format!("已安装压缩包 v{}：{}", zv, zn), "");
                } else {
                    add("mod_installed", "WARN", format!("已安装压缩包版本 v{} != 源码 v{}（{}）", zv, src_ver, zn), "fai setup");
                }
            } else {
                add("mod_installed", "FAIL", format!("{} 中未找到 {}", md.display(), MOD_NAME), "fai setup");
            }
            let ml = md.join("mod-list.json");
            if ml.exists() {
                match read_utf8_sig(&ml).ok().and_then(|t| serde_json::from_str::<Json>(&t).ok()) {
                    Some(j) => {
                        let ent = j.list_of("mods").iter().find(|m| m.key("name").and_then(|v| v.as_str()) == Some(MOD_NAME));
                        if ent.map(|e| e.truthy_key("enabled")).unwrap_or(false) {
                            add("mod_enabled", "OK", format!("mod-list.json 已启用 {}", MOD_NAME), "");
                        } else {
                            add("mod_enabled", "FAIL", format!("mod-list.json 中未启用 {}", MOD_NAME), "fai setup");
                        }
                    }
                    None => add("mod_enabled", "WARN", "mod-list.json 解析失败".into(), "fai setup"),
                }
            } else {
                add("mod_enabled", "WARN", "尚无 mod-list.json（首次运行游戏或 fai setup 会创建）".into(), "fai setup");
            }
        }
        other => {
            add(
                "mod_installed",
                "WARN",
                format!("未检测到已存在的 mods 目录（推测：{}）", other.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "None".into())),
                "fai setup --mods-dir <你的Factorio mods目录>",
            );
        }
    }

    let env_cfg = std::env::var("FAI_CONFIG").ok().filter(|s| !s.is_empty());
    let explicit = config_path.is_some() || env_cfg.is_some();
    let cfg_path = config_path.map(|p| p.to_path_buf()).or_else(|| env_cfg.map(PathBuf::from)).unwrap_or_else(|| server_dir().join("config.toml"));
    let mut settings: Settings;
    if explicit && !cfg_path.exists() {
        settings = Settings::default();
        add("config_toml", "FAIL", format!("指定的配置文件不存在：{}", cfg_path.display()), &format!("fai setup --config {}", cfg_path.display()));
    } else {
        settings = load_settings(Some(&cfg_path), None)?;
        if cfg_path.exists() {
            add(
                "config_toml",
                "OK",
                format!("{} (mode={}, transport={})", cfg_path.display(), settings.build_mode.as_str(), settings.rcon.transport.as_str()),
                "",
            );
        } else {
            add("config_toml", "WARN", format!("未找到 {}（当前走默认配置）", cfg_path.display()), "fai setup");
        }
    }
    if let Some(h) = host_override {
        settings.rcon.host = h.to_string();
    }
    if let Some(p) = port_override {
        settings.rcon.port = p;
    }
    let pw = settings.rcon.password.clone();
    if !pw.is_empty() {
        add("rcon_password", "OK", format!("已加载 RCON 密码（长度 {}）", pw.chars().count()), "");
    } else {
        add("rcon_password", "FAIL", "RCON 密码为空".into(), "fai setup");
    }
    let (host, port) = (settings.rcon.host.clone(), settings.rcon.port);
    let mut tcp_ok = false;
    {
        use std::net::ToSocketAddrs;
        let addr = format!("{}:{}", host, port).to_socket_addrs().ok().and_then(|mut a| a.next());
        match addr.map(|a| std::net::TcpStream::connect_timeout(&a, std::time::Duration::from_millis(1500))) {
            Some(Ok(_)) => tcp_ok = true,
            other => {
                let kind = match other {
                    Some(Err(e)) => match e.kind() {
                        std::io::ErrorKind::ConnectionRefused => "ConnectionRefusedError".to_string(),
                        std::io::ErrorKind::TimedOut => "TimeoutError".to_string(),
                        _ => "OSError".to_string(),
                    },
                    _ => "gaierror".to_string(),
                };
                add(
                    "rcon_tcp",
                    "FAIL",
                    format!("无法连接 {}:{}（{}）：游戏未开启 RCON 或未主持存档", host, port, kind),
                    "在游戏里打开“多人游戏 → 主持已保存的游戏”（或运行 scripts/start_factorio_rcon），若尚未配置客户端 RCON 请跑 fai setup --enable-client-rcon",
                );
            }
        }
    }
    if tcp_ok && !pw.is_empty() {
        let bridge = FactorioBridge::new(settings.rcon.clone());
        match bridge.call("ping", json!({})) {
            Ok(ping) => {
                let sa = if ping.truthy_key("space_age") { "Space Age" } else { "Vanilla" };
                let live = ping.opt("mod").map(super::utils::as_str_lossy).filter(|s| !s.is_empty()).unwrap_or_else(|| "?".into());
                add(
                    "rcon_ping",
                    "OK",
                    format!(
                        "已连上 Factorio {} ({}) | Mod v{} | tick={} | 在线玩家={}",
                        ping.string_or("base", "?"),
                        sa,
                        live,
                        ping.key("tick").map(super::utils::as_str_lossy).unwrap_or_else(|| "None".into()),
                        ping.key("players").map(super::utils::as_str_lossy).unwrap_or_else(|| "None".into())
                    ),
                    "",
                );
                if live != "?" && live != src_ver {
                    add("mod_runtime_version", "WARN", format!("游戏运行中的 Mod v{} != 源码 v{}", live, src_ver), "运行 fai setup 并重启游戏使新版 Mod 生效");
                }
                if let Ok(surfs) = bridge.call("list_surfaces", json!({})) {
                    let names: Vec<String> = lua_list(surfs.key("surfaces").unwrap_or(&Value::Null))
                        .iter()
                        .filter_map(|s| s.key("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
                        .collect();
                    if !names.is_empty() {
                        add("surfaces", "OK", format!("可用表面：{}", names.join(", ")), "");
                    }
                }
            }
            Err(e) => add("rcon_ping", "FAIL", format!("RCON 已连通但调用 ping 失败：{}", e), "确认游戏中已启用 factorio_ai_bridge 且密码一致"),
        }
        bridge.close();
    }
    let ok = checks.iter().all(|c| c.key("status").and_then(|v| v.as_str()) != Some("FAIL"));
    Ok(json!({"ok": ok, "checks": checks, "mods_dir": det.mods_dir.map(|p| p.to_string_lossy().to_string())}))
}

fn stdin_is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
}

fn prompt(msg: &str) -> String {
    print!("{}", msg);
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
    s.trim().to_string()
}

fn cmd_setup(a: &Args) -> Result<i32> {
    let fd = a.get("factorio_dir").map(PathBuf::from);
    let md = a.get("mods_dir").map(PathBuf::from);
    let mut det = detect_factorio_paths(fd.as_deref(), md.as_deref());
    println!("=== Factorio AI Commander 一键配置（{}）===", det.system);
    println!("检测到 mods 目录：{}", det.mods_dir.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "None".into()));
    for n in &det.notes {
        println!("  提示：{}", n);
    }
    let mut mods_dir = det.mods_dir.clone().unwrap_or_default();
    if !a.flag("yes") && stdin_is_tty() {
        let entered = prompt(&format!("确认安装 Mod 到此目录？回车接受 [{}]，或输入新路径: ", mods_dir.display()));
        let entered = entered.trim_matches(|c| c == '"' || c == '\'').to_string();
        if !entered.is_empty() {
            mods_dir = PathBuf::from(entered);
            det = detect_factorio_paths(fd.as_deref(), Some(&mods_dir));
        }
    }
    let inst = install_mod(&mods_dir, &mod_src(), a.flag("copy"), true)?;
    println!("[OK] Mod v{} 已安装（{}）→ {}", inst.string_or("version", "?"), inst.string_or("method", ""), inst.string_or("target", ""));
    println!("[OK] 已自动在 {} 启用 {}", inst.string_or("mod_list", ""), MOD_NAME);
    if !inst.list_of("conflicting_zips").is_empty() {
        let z: Vec<String> = inst.list_of("conflicting_zips").iter().map(|v| format!("'{}'", v.as_str().unwrap_or(""))).collect();
        println!("[WARN] mods 目录里还有旧压缩包 [{}]，建议删除以免冲突", z.join(", "));
    }
    let cfg_path = a.get("config").map(PathBuf::from).unwrap_or_else(|| server_dir().join("config.toml"));
    let port: u16 = a.int("port").unwrap_or(27015).clamp(1, 65535) as u16;
    let cfg = ensure_rcon_and_config(
        &cfg_path,
        None,
        a.get("host").unwrap_or("127.0.0.1"),
        port,
        a.get("mode").unwrap_or("ghost"),
        a.get("transport").unwrap_or("fai-command"),
        a.flag("force_config"),
    )?;
    println!("[OK] RCON 密码：{} → {}", if cfg.truthy_key("pw_created") { "新生成" } else { "复用已有" }, cfg.string_or("pw_path", ""));
    println!("[OK] 指挥官配置：{} → {}", if cfg.truthy_key("config_written") { "已写入" } else { "保留已有" }, cfg.string_or("config_path", ""));
    let mut do_ini = a.flag("enable_client_rcon");
    if !do_ini && !a.flag("yes") && stdin_is_tty() {
        if let Some(ini) = &det.config_ini {
            let ans = prompt(&format!("是否同时在客户端 {} 开启本地 RCON（开启后游戏内直接“主持存档”即可联机）？[Y/n]: ", ini.display())).to_lowercase();
            do_ini = ans.is_empty() || ans == "y" || ans == "yes";
        }
    }
    if do_ini {
        if let Some(ini) = &det.config_ini {
            let r = enable_client_rcon_in_ini(ini, &cfg.string_or("host", "127.0.0.1"), cfg.i64_or("port", 27015) as u16, &cfg.string_or("password", ""))?;
            let bk = r.opt("backup").map(|b| format!("（备份：{}）", b.as_str().unwrap_or(""))).unwrap_or_default();
            println!("[OK] 已写入客户端 RCON：{}{}", r.string_or("config_ini", ""), bk);
        }
    }
    let mcp = build_mcp_snippet(Path::new(&cfg.string_or("config_path", "")));
    if let Some(client) = a.get("write_mcp") {
        let target = default_mcp_config_path(client)?;
        write_mcp_config(&target, mcp.key("server_entry").unwrap(), "factorio")?;
        println!("[OK] 已将 MCP 服务 `factorio` 写入 {}", target.display());
    }
    println!("\n--- MCP 接入（直接复制即可，密码已自动从 rcon.pw 读取）---");
    println!("Claude Code 一行接入：");
    println!("  {}", mcp.string_or("claude_code_cmd", ""));
    println!("Claude Desktop / Cursor JSON 配置：");
    println!("{}", dumps_indent(mcp.key("mcp_json").unwrap(), 2));
    println!("\n下一步：打开 Factorio → 多人游戏 → 主持已保存的游戏（或运行 scripts/start_factorio_rcon），然后跑 `fai doctor` 确认全绿！");
    Ok(0)
}

fn cmd_doctor(a: &Args) -> Result<i32> {
    let rep = run_doctor(
        a.get("config").map(Path::new),
        a.get("mods_dir").map(Path::new),
        a.get("host"),
        a.int("port").map(|p| p as u16),
    )?;
    if a.flag("json") {
        println!("{}", dumps_indent(&rep, 2));
    } else {
        println!("=== Factorio AI Commander 自检诊断 ===");
        for c in rep.list_of("checks") {
            println!("[{:<4}] {}: {}", c.string_or("status", ""), c.string_or("name", ""), c.string_or("detail", ""));
            if let Some(f) = c.opt("fix") {
                println!("       修复建议：{}", f.as_str().unwrap_or(""));
            }
        }
        println!("\n总结：{}", if rep.truthy_key("ok") { "全部就绪，可以开始指挥！" } else { "存在未就绪项，请按上面的修复建议处理。" });
    }
    Ok(if rep.truthy_key("ok") { 0 } else { 1 })
}

fn cmd_pack_mod(a: &Args) -> Result<i32> {
    let out = a.get("out").map(PathBuf::from).unwrap_or_else(|| repo_root().join("dist"));
    let res = pack_mod_zip(&out, &mod_src())?;
    let sha = res.string_or("sha256", "");
    println!("[OK] 已打包官方格式 Mod：{}", res.string_or("zip_path", ""));
    println!(
        "     版本={} | 文件数={} | 大小={} B | SHA-256={}…",
        res.string_or("version", ""),
        res.i64_or("files", 0),
        res.i64_or("bytes", 0),
        &sha[..16.min(sha.len())]
    );
    println!("     用法：直接拖入 Factorio 的 mods 目录，或发给联机好友，或上传至 mods.factorio.com。");
    Ok(0)
}

pub fn build_core_parser() -> Parser {
    let mut ap = Parser::new("fai", "Factorio AI Commander 一键安装、自检、Mod 打包与常驻自然语言 Agent");
    let mut sp = Parser::new("fai setup", "");
    sp.flag("--yes", Some("-y"), "非交互模式，全部使用检测默认值")
        .flag("--no-pause", None, "Windows 启动脚本执行完毕后直接退出")
        .value("--factorio-dir", "手动指定 Factorio 游戏安装目录")
        .value("--mods-dir", "手动指定 Factorio mods 目录")
        .flag("--copy", None, "复制 Mod 文件而非软链/目录联接")
        .value("--config", "配置文件输出路径（默认 server/config.toml）")
        .flag("--force-config", None, "覆盖已有的 server/config.toml")
        .value_full("--host", None, "RCON 主机（默认 127.0.0.1）", Some("127.0.0.1"), false, &[], None)
        .value_full("--port", None, "RCON 端口（默认 27015）", Some("27015"), true, &[], None)
        .value_full("--mode", None, "默认建造模式", Some("ghost"), false, &["ghost", "character", "character_free", "instant"], None)
        .value_full("--transport", None, "默认 RCON 通道（默认 fai-command 不禁用成就）", Some("fai-command"), false, &Transport::ALL, None)
        .flag("--enable-client-rcon", None, "自动在客户端 config.ini 开启本地 RCON（自动备份）")
        .value_full("--write-mcp", None, "自动合并写入指定 MCP 客户端配置文件", None, false, &["claude-desktop", "cursor"], None);
    ap.sub("setup", "一键安装并启用 Mod、生成 RCON 与配置文件、输出/写入 MCP 配置", sp);
    let mut dp = Parser::new("fai doctor", "");
    dp.value("--config", "指定 config.toml 路径")
        .value("--mods-dir", "手动指定 mods 目录")
        .value("--host", "覆盖 RCON 主机")
        .value_full("--port", None, "覆盖 RCON 端口", None, true, &[], None)
        .flag("--json", None, "以 JSON 格式输出诊断结果");
    ap.sub("doctor", "一键自检 Mod 安装、配置、密码与实机 RCON 连通性", dp);
    let mut pp = Parser::new("fai pack-mod", "");
    let dist = repo_root().join("dist").to_string_lossy().to_string();
    pp.value_full("--out", None, "输出目录（默认 dist/）", Some(&dist), false, &[], None);
    ap.sub("pack-mod", "打包符合官方 Mod 门户规范的 factorio_ai_bridge_<version>.zip", pp);
    let mut wp = Parser::new("fai pack-windows", "");
    wp.value("--out", "归档目录（默认 dist/）")
        .value("--bin-dir", "Windows x64 可执行文件目录（默认与 fai 同目录）");
    ap.sub("pack-windows", "打包原生 Windows x64 运行环境", wp);
    let mut rp = Parser::new("fai pack-release", "");
    rp.value("--out", "源码归档目录（默认 dist/）")
        .value("--verify", "核对指定归档的文件与当前 Git 工作区")
        .value("--windows-package", "包含指定的 Windows 运行包");
    ap.sub("pack-release", "打包或核对完整源码归档", rp);
    ap.sub("check-mod", "静态检查 Lua Mod 的 Factorio 2.1 接口与联机约束", Parser::new("fai check-mod", ""));
    ap.sub("agent", "在游戏中运行自然语言 Agent", crate::interface::agent::parser("fai agent"));
    ap
}

/// 执行 L0 子命令（setup/doctor/pack-mod）；其余子命令由上层处理。
pub fn run_core_command(a: &Args) -> Option<i32> {
    let r = match a.cmd.as_deref() {
        Some("setup") => cmd_setup(a),
        Some("doctor") => cmd_doctor(a),
        Some("pack-mod") => cmd_pack_mod(a),
        Some("pack-windows") => super::release::windows(a),
        Some("pack-release") => super::release::source(a),
        Some("check-mod") => super::lua_guard::check(),
        _ => return None,
    };
    Some(match r {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: {}", e.type_name(), e);
            1
        }
    })
}

pub fn main_with(argv: &[String]) -> i32 {
    let ap = build_core_parser();
    match ap.parse(argv) {
        Outcome::Exit(c) => c,
        Outcome::Ok(a) if a.cmd.as_deref() == Some("agent") => crate::interface::agent::run(&a),
        Outcome::Ok(a) => run_core_command(&a).unwrap_or(2),
    }
}

/// `fai-setup` 快捷入口：等价于 `fai setup ...`。
pub fn setup_main(argv: &[String]) -> i32 {
    let mut v = vec!["setup".to_string()];
    v.extend(argv.iter().cloned());
    main_with(&v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn mod_zip_version_sorting_handles_multidigit_and_nonstandard_suffixes() {
        let mut names = vec![
            format!("{MOD_NAME}_0.2.10.zip"),
            format!("{MOD_NAME}_0.2.9.zip"),
            format!("{MOD_NAME}_0.10.0.zip"),
            format!("{MOD_NAME}_0.9.0.zip"),
            format!("{MOD_NAME}_1.0.0.zip"),
            format!("{MOD_NAME}_0.99.0.zip"),
            format!("{MOD_NAME}_0.2.09.zip"),
            format!("{MOD_NAME}_dev.zip"),
            format!("{MOD_NAME}_0.2.10-rc1.zip"),
            format!("{MOD_NAME}_+9.0.0.zip"),
            format!("{MOD_NAME}_99.zip"),
            format!("{MOD_NAME}_1.2.zip"),
            format!("{MOD_NAME}_1.2.3.4.zip"),
        ];
        names.sort_by(|a, b| mod_zip_version_key(a).cmp(&mod_zip_version_key(b)));
        assert_eq!(
            names,
            vec![
                format!("{MOD_NAME}_+9.0.0.zip"),
                format!("{MOD_NAME}_0.2.10-rc1.zip"),
                format!("{MOD_NAME}_1.2.3.4.zip"),
                format!("{MOD_NAME}_1.2.zip"),
                format!("{MOD_NAME}_99.zip"),
                format!("{MOD_NAME}_dev.zip"),
                format!("{MOD_NAME}_0.2.09.zip"),
                format!("{MOD_NAME}_0.2.9.zip"),
                format!("{MOD_NAME}_0.2.10.zip"),
                format!("{MOD_NAME}_0.9.0.zip"),
                format!("{MOD_NAME}_0.10.0.zip"),
                format!("{MOD_NAME}_0.99.0.zip"),
                format!("{MOD_NAME}_1.0.0.zip"),
            ]
        );
    }

    fn write_mod_zip(path: &Path, version: &str) {
        let file = std::fs::File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        zw.start_file(format!("{MOD_NAME}_{version}/info.json"), opts)
            .unwrap();
        let info = json!({"name": MOD_NAME, "version": version}).to_string();
        zw.write_all(info.as_bytes()).unwrap();
        zw.finish().unwrap();
    }

    #[test]
    fn run_doctor_selects_numerically_newest_mod_zip() {
        let dir = std::env::temp_dir().join(format!(
            "fai-doctor-zips-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let mods = dir.join("mods");
        std::fs::create_dir_all(&mods).unwrap();

        write_mod_zip(&mods.join(format!("{MOD_NAME}_0.2.9.zip")), "0.2.9");
        write_mod_zip(&mods.join(format!("{MOD_NAME}_0.2.10.zip")), "0.2.10");
        write_mod_zip(&mods.join(format!("{MOD_NAME}_dev.zip")), "0.2.1");
        write_mod_zip(&mods.join(format!("{MOD_NAME}_+9.0.0.zip")), "+9.0.0");
        write_mod_zip(&mods.join(format!("{MOD_NAME}_99.zip")), "99");
        write_mod_zip(&mods.join(format!("{MOD_NAME}_1.2.3.4.zip")), "1.2.3.4");

        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, "build_mode = \"ghost\"\n").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let unused_port = listener.local_addr().unwrap().port();
        drop(listener);

        let report = run_doctor(Some(&cfg), Some(&mods), Some("127.0.0.1"), Some(unused_port)).unwrap();
        let checks = report["checks"].as_array().unwrap();
        let installed = checks
            .iter()
            .find(|c| c["name"] == "mod_installed")
            .expect("mod_installed check present");
        let detail = installed["detail"].as_str().unwrap();
        assert!(
            detail.contains(&format!("{MOD_NAME}_0.2.10.zip")) && detail.contains("v0.2.10"),
            "expected doctor to select 0.2.10 zip, got: {detail}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
