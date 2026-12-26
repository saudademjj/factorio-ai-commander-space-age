use super::profile::{
    game_locale_ini_value, lock_session, normalize_game_locale, session_dir, valid_mod_dir,
    valid_mod_name, versioned_mod_suffix, Mode, Preferences, MOD_VERSION, OFFICIAL_MODS,
};
use fai::core::{
    cli::{detect_factorio_paths, generate_rcon_password, read_mod_info},
    rcon::{RconConnection, MOD_NAME},
    utils::atomic_write_text,
    Error, RconSettings, Result,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    net::{Ipv4Addr, TcpListener, UdpSocket},
    os::windows::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

#[derive(Clone)]
pub(super) struct JoinGame {
    pub executable: PathBuf,
    pub data: PathBuf,
    pub mods: PathBuf,
    pub directory: PathBuf,
    pub port: u16,
    pub admin_user: Option<String>,
    pub locale: String,
}

impl JoinGame {
    pub fn open(&self) -> Result<()> {
        let client_dir = self.directory.join("client");
        let config = write_ini(&client_dir, &self.data, &self.locale)?;
        let player_data = client_dir.join("player-data.json");
        if let Some(ref name) = self.admin_user {
            if !player_data.is_file() {
                let _ = atomic_write_text(
                    &player_data,
                    &serde_json::to_string_pretty(&json!({ "service-username": name }))?,
                );
            } else if let Ok(raw) = fs::read_to_string(&player_data) {
                if let Ok(mut data) = serde_json::from_str::<serde_json::Value>(&raw) {
                    let empty_name = data
                        .get("service-username")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .is_none_or(str::is_empty);
                    if empty_name {
                        if let Some(obj) = data.as_object_mut() {
                            obj.insert("service-username".into(), json!(name));
                            let _ = atomic_write_text(
                                &player_data,
                                &serde_json::to_string_pretty(&data)?,
                            );
                        }
                    }
                }
            }
        }
        Command::new(&self.executable)
            .arg("--config")
            .arg(config)
            .arg("--mod-directory")
            .arg(&self.mods)
            .arg("--mp-connect")
            .arg(format!("127.0.0.1:{}", self.port))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Error::Io(format!("无法打开 Factorio 客户端：{e}")))?;
        Ok(())
    }
}

pub(super) struct LocalGame {
    pub process: Child,
    pub rcon: RconSettings,
    pub join: JoinGame,
    pub directory: PathBuf,
    pub _lock: File,
}

/// The files a local session needs, found and checked before it is locked.
struct SessionFiles {
    executable: PathBuf,
    data: PathBuf,
    source_save: Option<PathBuf>,
    source_mods: Option<PathBuf>,
    directory: PathBuf,
}

impl SessionFiles {
    fn find(values: &Preferences, home: &Path) -> Result<Self> {
        let executable = factorio_path(&values.factorio)?;
        let data = executable
            .ancestors()
            .skip(1)
            .map(|dir| dir.join("data"))
            .find(|dir| dir.join("base").join("info.json").is_file())
            .ok_or_else(|| Error::Value("找不到 Factorio 的游戏资源目录 data/base".into()))?;
        let base = read_mod_info(&data.join("base"))?;
        if !base["version"].as_str().is_some_and(supported_game) {
            return Err(Error::Value("请选择 Factorio 2.1 的主程序".into()));
        }
        if values.space_age && !data.join("space-age").join("info.json").is_file() {
            return Err(Error::Value(
                "此 Factorio 安装未包含 Space Age，请取消勾选或选择另一套游戏".into(),
            ));
        }
        let source_save = optional_file(&values.save, "来源存档")?;
        let source_mods = optional_file(&values.mod_list, "模组列表")?;
        let exe_id = executable.to_string_lossy().to_lowercase();
        let save_id = source_save.as_deref().map_or_else(
            || "new-world".into(),
            |path| path.to_string_lossy().to_lowercase(),
        );
        let directory = session_dir(home, Mode::Local, &[&exe_id, &save_id]);
        Ok(Self {
            executable,
            data,
            source_save,
            source_mods,
            directory,
        })
    }
}

impl LocalGame {
    pub fn start(
        values: &Preferences,
        home: &Path,
        mod_source: &Path,
        stop: &AtomicBool,
        progress: impl Fn(&str),
        save_preferences: impl FnOnce() -> Result<()>,
    ) -> Result<Self> {
        let session = SessionFiles::find(values, home);
        // Whatever fails after this, the user does not have to type everything again. Only a launch
        // refused because another window runs this session must not replace what that one saved.
        let lock = match &session {
            Ok(files) => Some(lock_session(&files.directory)?),
            Err(_) => None,
        };
        save_preferences()?;
        let SessionFiles {
            executable,
            data,
            source_save,
            source_mods,
            directory,
        } = session?;
        let lock = lock.expect("locked with its files");
        if values.game_port == 0 || values.local_rcon_port == 0 {
            return Err(Error::Value("端口必须介于 1 到 65535".into()));
        }
        UdpSocket::bind((Ipv4Addr::UNSPECIFIED, values.game_port))
            .map_err(|_| Error::Io(format!("游戏 UDP 端口 {} 已被占用或无法打开", values.game_port)))?;
        TcpListener::bind((Ipv4Addr::LOCALHOST, values.local_rcon_port)).map_err(|_| {
            Error::Io(format!(
                "RCON TCP 端口 {} 已被占用或无法打开",
                values.local_rcon_port
            ))
        })?;

        progress("正在准备 Factorio 私有数据目录和 Mod 0.2.9…");
        let mods = prepare_mods(
            &directory,
            mod_source,
            source_mods.as_deref(),
            values.space_age,
            stop,
        )?;
        let server_data = directory.join("game");
        let locale = normalize_game_locale(&values.game_locale);
        let config = write_ini(&server_data, &data, locale)?;
        let settings = directory.join("server-settings.json");
        atomic_write_text(
            &settings,
            &serde_json::to_string_pretty(&json!({
                "name": "Factorio AI Commander",
                "description": "",
                "visibility": {"public":false,"lan":true},
                "require_user_verification": false,
                "allow_commands": "admins-only",
                "auto_pause": true,
                "autosave_interval": 5
            }))?,
        )?;
        // Whoever starts the server from this Windows account becomes its admin, so
        // they can change map mod settings such as the AI build mode in game.
        let admins = local_admins_with_client(&executable, Some(&directory.join("client")));
        let adminlist = directory.join("server-adminlist.json");
        atomic_write_text(&adminlist, &serde_json::to_string(&admins)?)?;
        let saves = server_data.join("saves");
        fs::create_dir_all(&saves)?;
        let save = saves.join("world.zip");
        let log = directory.join("factorio.log");

        if !save.is_file() {
            let staged = saves.join(format!(".world-{:016x}.zip", rand::random::<u64>()));
            let preparation = (|| {
                if let Some(source) = source_save {
                    progress("正在复制来源存档…");
                    fs::copy(source, &staged)?;
                } else {
                    progress("正在创建新的 Factorio 存档…");
                    let mut create = game_command(&executable, &config, &mods, &log)?;
                    let mut job = create
                        .arg("--create")
                        .arg(&staged)
                        .spawn()
                        .map_err(|e| Error::Io(format!("无法启动 Factorio 来创建存档：{e}")))?;
                    wait_for_save(&mut job, stop, &log)?;
                }
                if !staged.is_file() {
                    return Err(Error::Io(format!("无法创建存档，请查看 {}", log.display())));
                }
                check_cancelled(stop)?;
                fs::rename(&staged, &save)?;
                Ok(())
            })();
            if preparation.is_err() {
                let _ = fs::remove_file(&staged);
            }
            preparation?;
        }
        check_cancelled(stop)?;
        progress("正在启动 Factorio 专用服务器…");
        let rcon = RconSettings {
            host: "127.0.0.1".into(),
            port: values.local_rcon_port,
            password: generate_rcon_password(32),
            ..Default::default()
        };
        let mut command = game_command(&executable, &config, &mods, &log)?;
        let process = command
            .arg("--start-server")
            .arg(&save)
            .arg("--bind")
            .arg("0.0.0.0")
            .arg("--port")
            .arg(values.game_port.to_string())
            .arg("--rcon-bind")
            .arg(format!("127.0.0.1:{}", rcon.port))
            .arg("--rcon-password")
            .arg(&rcon.password)
            .arg("--server-settings")
            .arg(settings)
            .arg("--server-adminlist")
            .arg(&adminlist)
            .spawn()
            .map_err(|e| Error::Io(format!("无法启动 Factorio 服务器：{e}")))?;
        let join = JoinGame {
            executable,
            data,
            mods,
            directory: directory.clone(),
            port: values.game_port,
            admin_user: admins.into_iter().next(),
            locale: locale.into(),
        };
        Ok(Self {
            process,
            rcon,
            join,
            directory,
            _lock: lock,
        })
    }

    pub fn stop(&mut self) -> Result<()> {
        if self.process.try_wait()?.is_none() {
            let mut console = RconConnection::new(
                &self.rcon.host,
                self.rcon.port,
                &self.rcon.password,
                2.0,
                3.0,
            );
            let sent = console.connect().and_then(|()| console.execute("/quit"));
            // The server can close its socket before it responds to /quit.
            let deadline = Instant::now() + Duration::from_secs(if sent.is_ok() { 20 } else { 8 });
            while Instant::now() < deadline {
                if self.process.try_wait()?.is_some() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(250));
            }
            return Err(Error::Command(
                "服务器未响应正常关闭指令。游戏仍在运行，可稍后再试。".into(),
            ));
        }
        Ok(())
    }

    pub fn abort_startup(&mut self) {
        // No running session has been handed to the user yet.
        if self.stop().is_err() {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }
}

pub(super) fn supported_game(version: &str) -> bool {
    let mut parts = version.split('.');
    matches!((parts.next(), parts.next()), (Some("2"), Some("1")))
}

fn insert_before_trailing_blanks(out: &mut Vec<String>, line: String) {
    let mut pos = out.len();
    while pos > 0 && out[pos - 1].trim().is_empty() {
        pos -= 1;
    }
    out.insert(pos, line);
}

pub(super) fn apply_ini_locale(content: &str, locale_value: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_general = false;
    let mut saw_general = false;
    let mut wrote_locale = false;

    for raw_line in content.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_general && !wrote_locale {
                insert_before_trailing_blanks(&mut out, format!("locale={locale_value}"));
                wrote_locale = true;
            }
            in_general = trimmed.eq_ignore_ascii_case("[general]");
            if in_general {
                saw_general = true;
            }
            out.push(line.to_string());
            continue;
        }
        if in_general && !trimmed.starts_with(';') && !trimmed.starts_with('#') {
            if let Some((key, _)) = trimmed.split_once('=') {
                if key.trim().eq_ignore_ascii_case("locale") {
                    if !wrote_locale {
                        out.push(format!("locale={locale_value}"));
                        wrote_locale = true;
                    }
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    if in_general && !wrote_locale {
        insert_before_trailing_blanks(&mut out, format!("locale={locale_value}"));
    } else if !saw_general {
        if !out.is_empty() && !out.last().is_some_and(String::is_empty) {
            out.push(String::new());
        }
        out.push("[general]".into());
        out.push(format!("locale={locale_value}"));
    }
    let mut text = out.join("\n");
    text.push('\n');
    text
}

pub(super) fn write_ini(directory: &Path, data: &Path, game_locale: &str) -> Result<PathBuf> {
    fs::create_dir_all(directory)?;
    let ini = directory.join("config.ini");
    let locale_val = game_locale_ini_value(game_locale);
    let base = match fs::read_to_string(&ini) {
        Ok(existing) => existing,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => format!(
            "[path]\nread-data={}\nwrite-data={}\n",
            ini_path(data)?,
            ini_path(directory)?
        ),
        Err(err) => return Err(err.into()),
    };
    let updated = apply_ini_locale(&base, locale_val);
    if !ini.is_file() || updated != base {
        atomic_write_text(&ini, &updated)?;
    }
    Ok(ini)
}

/// Factorio usernames signed in on this Windows account (portable install or
/// %APPDATA%\Factorio). Falls back to Windows %USERNAME% so offline/LAN hosts
/// still get server admin rights to switch build mode in game.
pub(super) fn local_admins(executable: &Path) -> Vec<String> {
    local_admins_with_client(executable, None)
}

fn local_admins_with_client(executable: &Path, client_dir: Option<&Path>) -> Vec<String> {
    let root = executable.ancestors().nth(3).map(Path::to_path_buf);
    let mut folders: Vec<PathBuf> = client_dir
        .map(Path::to_path_buf)
        .into_iter()
        .chain(detect_factorio_paths(root.as_deref(), None).data_dir)
        .chain(root)
        .collect();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        folders.push(PathBuf::from(appdata).join("Factorio"));
    }
    let mut names: Vec<String> = Vec::new();
    for folder in folders {
        let Ok(text) = fs::read_to_string(folder.join("player-data.json")) else {
            continue;
        };
        let Ok(data) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if let Some(name) = data["service-username"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if !names.iter().any(|known| known.eq_ignore_ascii_case(name)) {
                names.push(name.to_string());
            }
        }
    }
    if names.is_empty() {
        if let Ok(user) = std::env::var("USERNAME") {
            let trimmed = user.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                names.push(trimmed.to_string());
            }
        }
    }
    names
}

fn ini_path(path: &Path) -> Result<String> {
    let text = path.to_string_lossy();
    if text.contains(['\n', '\r']) {
        return Err(Error::Value("Factorio 的路径包含换行符".into()));
    }
    Ok(text.replace('\\', "/"))
}

fn factorio_path(value: &str) -> Result<PathBuf> {
    let path = PathBuf::from(value.trim().trim_matches('"'));
    let candidate = if path.is_dir() {
        path.join(r"bin\x64\factorio.exe")
    } else {
        path
    };
    if !candidate.is_file() {
        return Err(Error::Value("请选择已安装的 Factorio 主程序".into()));
    }
    absolute_existing(&candidate)
}

fn optional_file(value: &str, label: &str) -> Result<Option<PathBuf>> {
    let value = value.trim().trim_matches('"');
    if value.is_empty() {
        return Ok(None);
    }
    let path = Path::new(value);
    if !path.is_file() {
        return Err(Error::Value(format!("找不到{label} {}", path.display())));
    }
    absolute_existing(path).map(Some)
}

fn absolute_existing(path: &Path) -> Result<PathBuf> {
    let canonical = path.canonicalize()?;
    let text = canonical.to_string_lossy();
    // Factorio's config file expects ordinary Win32 or UNC paths.
    Ok(if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        canonical
    })
}

fn game_command(executable: &Path, config: &Path, mods: &Path, log: &Path) -> Result<Command> {
    let output = fs::OpenOptions::new().append(true).create(true).open(log)?;
    let mut cmd = Command::new(executable);
    cmd.arg("--config")
        .arg(config)
        .arg("--mod-directory")
        .arg(mods)
        .stdin(Stdio::null())
        .stdout(Stdio::from(output.try_clone()?))
        .stderr(Stdio::from(output))
        .creation_flags(CREATE_NO_WINDOW);
    Ok(cmd)
}

fn wait_for_save(job: &mut Child, stop: &AtomicBool, log: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(180);
    let result: Result<ExitStatus> = loop {
        if let Some(exit) = job.try_wait()? {
            break Ok(exit);
        }
        if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
            let _ = job.kill();
            let _ = job.wait();
            break Err(Error::Timeout("建图已取消或超时".into()));
        }
        thread::sleep(Duration::from_millis(250));
    };
    if result?.success() {
        Ok(())
    } else {
        Err(Error::Command(format!(
            "Factorio 无法创建存档，请查看 {}",
            log.display()
        )))
    }
}

pub(super) fn check_cancelled(stop: &AtomicBool) -> Result<()> {
    if stop.load(Ordering::Acquire) {
        Err(Error::Command("已取消启动".into()))
    } else {
        Ok(())
    }
}

fn prepare_mods(
    directory: &Path,
    bundle: &Path,
    source_list: Option<&Path>,
    space_age: bool,
    stop: &AtomicBool,
) -> Result<PathBuf> {
    let info = read_mod_info(bundle)?;
    if info["name"] != MOD_NAME || info["version"] != MOD_VERSION {
        return Err(Error::Value(format!(
            "启动器需要随附的 Factorio AI Bridge {MOD_VERSION}"
        )));
    }
    let (mut names, mut files) = (HashSet::new(), Vec::new());
    collect_files(bundle, &PathBuf::from(MOD_NAME), &mut files)?;
    let bundled_count = files.len();
    let mut configuration = json!({"mods":[]});
    if let Some(list) = source_list {
        let raw = fs::read_to_string(list)?;
        configuration = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .map_err(|e| Error::Value(format!("无法读取模组列表：{e}")))?;
        let rows = configuration["mods"]
            .as_array()
            .ok_or_else(|| Error::Value("模组列表缺少 mods 数组".into()))?;
        for row in rows {
            let name = row["name"]
                .as_str()
                .filter(|name| valid_mod_name(name))
                .ok_or_else(|| Error::Value("模组列表包含无效名称".into()))?;
            if row["enabled"] == true && name != MOD_NAME && !OFFICIAL_MODS.contains(&name) {
                names.insert(name.to_owned());
            }
        }
        let folder = list
            .parent()
            .ok_or_else(|| Error::Io("找不到其他模组的目录".into()))?;
        let mut found = HashSet::new();
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let name = entry.file_name();
            let text = name.to_string_lossy();
            let matching: Vec<_> = names
                .iter()
                .filter(|name| {
                    text == name.as_str()
                        || text == format!("{name}.zip")
                        || text
                            .strip_prefix(name.as_str())
                            .is_some_and(versioned_mod_suffix)
                })
                .collect();
            if matching.is_empty() {
                continue;
            }
            if entry.file_type()?.is_dir() {
                if !valid_mod_dir(&entry.path()) {
                    continue;
                }
                collect_files(&entry.path(), &PathBuf::from(&name), &mut files)?;
            } else if entry.file_type()?.is_file() && text.ends_with(".zip") {
                files.push((entry.path(), PathBuf::from(&name)));
            } else {
                continue;
            }
            found.extend(matching.into_iter().cloned());
        }
        if let Some(missing) = names.difference(&found).min() {
            return Err(Error::Command(format!(
                "模组列表启用了 {missing}，请确认其文件与列表位于同一目录"
            )));
        }
        let settings = folder.join("mod-settings.dat");
        if settings.is_file() {
            files.push((settings, PathBuf::from("mod-settings.dat")));
        }
    }
    let rows = configuration["mods"]
        .as_array_mut()
        .ok_or_else(|| Error::Value("模组列表无效".into()))?;
    rows.retain(|item| {
        item["name"] != MOD_NAME && item["name"] != "base" && item["name"] != "space-age"
    });
    rows.push(json!({"name":"base","enabled":true}));
    rows.push(json!({"name":MOD_NAME,"enabled":true}));
    rows.push(json!({"name":"space-age","enabled":space_age}));
    if space_age {
        for name in ["elevated-rails", "quality"] {
            rows.retain(|item| item["name"] != name);
            rows.push(json!({"name":name,"enabled":true}));
        }
    }
    let bytes = serde_json::to_string_pretty(&configuration)?;
    // Hash the bundle bytes so different releases with the same Mod version
    // still get separate copies. Third-party archives can be very large.
    let mut hash = Sha256::new();
    hash.update(bytes.as_bytes());
    files[..bundled_count].sort_by(|left, right| left.1.cmp(&right.1));
    files[bundled_count..].sort_by(|left, right| left.1.cmp(&right.1));
    for (number, (source, relative)) in files.iter().enumerate() {
        check_cancelled(stop)?;
        hash.update(relative.to_string_lossy().as_bytes());
        hash.update([0]);
        if number < bundled_count {
            hash.update(fs::read(source)?);
        } else {
            let info = fs::metadata(source)?;
            let version = info
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            hash.update(info.len().to_le_bytes());
            hash.update(version.as_nanos().to_le_bytes());
        }
    }
    let hash = format!("{:x}", hash.finalize());
    let output = directory.join(format!("mods-{}", &hash[..16]));
    if output.join("mod-list.json").is_file() && output.join(MOD_NAME).join("info.json").is_file() {
        return Ok(output);
    }
    let staged = directory.join(format!(".mods-{:016x}.tmp", rand::random::<u64>()));
    fs::create_dir(&staged)?;
    let prepared = (|| {
        for (source, relative) in files {
            check_cancelled(stop)?;
            let target = staged.join(relative);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(source, target)?;
        }
        atomic_write_text(&staged.join("mod-list.json"), &bytes)?;
        fs::rename(&staged, &output)?;
        Ok(output)
    })();
    if prepared.is_err() {
        let _ = fs::remove_dir_all(&staged);
    }
    prepared
}

fn collect_files(
    source: &Path,
    relative: &Path,
    output: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" || name == "__pycache__" || name == ".DS_Store" || name == "Thumbs.db" {
            continue;
        }
        let metadata = entry.metadata()?;
        if metadata.file_attributes() & 0x400 != 0 {
            continue;
        }
        let dst = relative.join(name);
        if metadata.is_dir() {
            collect_files(&entry.path(), &dst, output)?;
        } else if metadata.is_file() {
            output.push((entry.path(), dst));
        }
    }
    Ok(())
}
