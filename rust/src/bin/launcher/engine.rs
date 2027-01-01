use super::{
    game::{check_cancelled, supported_game, JoinGame, LocalGame},
    profile::{
        build_mode_label, lock_session, normalize_build_mode, session_dir, split_build_mode,
        validate_api_key, ApiKeys, LlmProvider, Mode, Preferences, MOD_VERSION,
    },
};
use fai::core::{
    config::DEEPSEEK_DEFAULT_MODEL,
    utils::atomic_write_text,
    Bridge, Error, FactorioBridge, RconSettings, Result,
};
use serde_json::{json, Value};
use std::{
    fs::OpenOptions,
    io::{BufRead, BufReader, Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const AGENT_READY: &str = "FAI_AGENT_READY";

#[cfg(test)]
#[path = "smoke.rs"]
mod tests;

pub(super) struct Request {
    pub preferences: Preferences,
    pub home: PathBuf,
    pub bundle: PathBuf,
    pub keys: ApiKeys,
    pub remote_password: String,
}

pub(super) enum Event {
    Progress(String),
    Folder(PathBuf),
    Running {
        message: String,
        join: Option<JoinGame>,
    },
    ServerOnly(String),
    Finished {
        message: String,
        failed: bool,
    },
}

pub(super) struct Worker {
    pub cancel: Arc<AtomicBool>,
    pub events: Receiver<Event>,
    mode_tx: Sender<String>,
}

impl Worker {
    pub fn launch(request: Request) -> Result<Self> {
        let agent_path = std::env::current_exe()?.with_file_name("fai-agent.exe");
        let (tx, events) = mpsc::channel();
        let (mode_tx, mode_rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = cancel.clone();
        thread::Builder::new()
            .name("fai-launcher".into())
            .spawn(move || {
                let finished = match supervise_with_controls(
                    request,
                    &signal,
                    &tx,
                    &agent_path,
                    None,
                    Some(&mode_rx),
                ) {
                    Ok(()) => Event::Finished {
                        message: "已停止。".into(),
                        failed: false,
                    },
                    Err(_) if signal.load(Ordering::Acquire) => Event::Finished {
                        message: "已取消启动。".into(),
                        failed: false,
                    },
                    Err(error) => Event::Finished {
                        message: error.to_string(),
                        failed: true,
                    },
                };
                let _ = tx.send(finished);
            })?;
        Ok(Self {
            cancel,
            events,
            mode_tx,
        })
    }

    pub fn set_build_mode(&self, mode: String) {
        let _ = self.mode_tx.send(mode);
    }

    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
    }
}

fn verify_provider(provider: LlmProvider, api_base: &str, key: &str) -> Result<()> {
    validate_api_key(key, provider.key_label())?;
    let base = api_base.trim_end_matches('/');
    let model = provider.default_model();
    let client = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .redirects(0)
        .build();
    let name = provider.display_name();
    let response = match provider {
        LlmProvider::DeepSeek => client
            .get(&format!("{base}/models"))
            .set("Authorization", &format!("Bearer {key}"))
            .call(),
        LlmProvider::Gemini => client
            .get(&format!("{base}/models/{model}"))
            .set("x-goog-api-key", key)
            .call(),
        LlmProvider::Claude => client
            .get(&format!("{base}/v1/models/{model}"))
            .set("x-api-key", key)
            .set("anthropic-version", "2023-06-01")
            .call(),
    };
    match response {
        Ok(response) if response.status() == 200 => {
            let payload: Value =
                serde_json::from_reader(response.into_reader().take(2 * 1024 * 1024))
                    .map_err(|_| Error::Command(format!("{name} 返回的模型信息无法读取")))?;
            match provider {
                LlmProvider::DeepSeek => {
                    if payload["data"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|row| row["id"] == DEEPSEEK_DEFAULT_MODEL))
                    {
                        Ok(())
                    } else {
                        Err(Error::Command(format!(
                            "此 DeepSeek 账号无法使用 {DEEPSEEK_DEFAULT_MODEL}"
                        )))
                    }
                }
                LlmProvider::Gemini => {
                    let expected = format!("models/{model}");
                    if payload["name"]
                        .as_str()
                        .is_some_and(|returned| returned == expected || returned == model)
                    {
                        Ok(())
                    } else {
                        Err(Error::Command(format!("此 Gemini 账号无法使用 {model}")))
                    }
                }
                LlmProvider::Claude => {
                    let prefix = format!("{model}-");
                    if payload["id"]
                        .as_str()
                        .is_some_and(|returned| returned == model || returned.starts_with(&prefix))
                    {
                        Ok(())
                    } else {
                        Err(Error::Command(format!("此 Claude 账号无法使用 {model}")))
                    }
                }
            }
        }
        Err(ureq::Error::Status(404, _)) if provider != LlmProvider::DeepSeek => Err(
            Error::Command(format!("此 {name} 账号无法使用 {model}")),
        ),
        Err(ureq::Error::Status(400, _)) if provider == LlmProvider::Gemini => Err(
            Error::Command("Gemini 拒绝 API Key，请检查密钥或账号权限。".into()),
        ),
        Err(ureq::Error::Status(401 | 403, _)) => Err(Error::Command(format!(
            "{name} 拒绝 API Key，请检查密钥或账号权限。"
        ))),
        Err(ureq::Error::Status(code, _)) => {
            Err(Error::Command(format!("{name} 返回 HTTP {code}")))
        }
        Ok(response) => Err(Error::Command(format!(
            "{name} 返回 HTTP {}",
            response.status()
        ))),
        Err(ureq::Error::Transport(_)) => Err(Error::Command(format!(
            "无法连接到 {name}，请检查本机网络。"
        ))),
    }
}

fn notify(events: &Sender<Event>, text: &str) {
    let _ = events.send(Event::Progress(text.into()));
}

#[cfg_attr(not(test), allow(dead_code))]
fn supervise(
    request: Request,
    cancel: &AtomicBool,
    events: &Sender<Event>,
    agent_path: &Path,
    api_base: &str,
) -> Result<()> {
    supervise_with_controls(request, cancel, events, agent_path, Some(api_base), None)
}

fn write_agent_config(
    directory: &Path,
    rcon: &RconSettings,
    provider: LlmProvider,
    api_base: &str,
    build_mode: &str,
) -> Result<PathBuf> {
    let config = directory.join("agent.toml");
    let ledger = directory.join("ledger").join("base_state.json");
    let normalized = normalize_build_mode(build_mode);
    let options = toml::to_string_pretty(&json!({
        "build_mode": normalized,
        "state_file": ledger,
        "surface": "nauvis",
        "rcon": {"host": rcon.host, "port": rcon.port},
        "agent": {
            "provider": provider.agent_provider(),
            "base_url": api_base,
            "model": provider.default_model(),
            "chat_only": true
        }
    }))
    .map_err(|err| Error::Value(format!("无法生成 Agent 配置：{err}")))?;
    atomic_write_text(&config, &options)?;
    Ok(config)
}

fn sync_build_mode_to_game(
    rcon: &RconSettings,
    build_mode: &str,
    from_game: bool,
) -> Result<()> {
    let (mode, free) = split_build_mode(build_mode);
    let bridge = FactorioBridge::new(RconSettings {
        connect_timeout_s: 2.0,
        timeout_s: 4.0,
        empty_retries: 0,
        ..rcon.clone()
    });
    bridge.connect()?;
    bridge.call(
        "set_config",
        json!({
            "build_mode": mode,
            "free_materials": free,
            "build_mode_from_game": from_game
        }),
    )?;
    Ok(())
}

fn supervise_with_controls(
    mut request: Request,
    cancel: &AtomicBool,
    events: &Sender<Event>,
    agent_path: &Path,
    api_base_override: Option<&str>,
    mode_rx: Option<&Receiver<String>>,
) -> Result<()> {
    if !agent_path.is_file() {
        return Err(Error::Io(
            "找不到同目录下的 fai-agent.exe，请完整解压 ZIP".into(),
        ));
    }
    let (provider, key) = request.keys.select()?;
    let api_base = api_base_override.unwrap_or_else(|| provider.default_api_base());
    notify(events, &format!("正在验证 {} API Key…", provider.display_name()));
    verify_provider(provider, api_base, &key)?;
    check_cancelled(cancel)?;
    let saved_remote_password = request.remote_password.clone();
    let password =
        (!saved_remote_password.is_empty()).then_some(saved_remote_password.as_str());

    let mut local = if request.preferences.mode == Mode::Local {
        let values = request.preferences.clone();
        Some(LocalGame::start(
            &values,
            &request.home,
            &request.bundle,
            cancel,
            |stage| notify(events, stage),
            || request.preferences.save(&request.home, &request.keys, password),
        )?)
    } else {
        None
    };
    let (_remote_lock, directory, rcon) = if let Some(game) = &local {
        (None, game.directory.clone(), game.rcon.clone())
    } else {
        let prefs = &request.preferences;
        let directory = session_dir(
            &request.home,
            Mode::Remote,
            &[
                &prefs.remote_host,
                &prefs.remote_port.to_string(),
                &prefs.remote_save,
            ],
        );
        let lock = lock_session(&directory)?;
        request
            .preferences
            .save(&request.home, &request.keys, password)?;
        let prefs = &request.preferences;
        let rcon = RconSettings {
            host: prefs.remote_host.clone(),
            port: prefs.remote_port,
            password: request.remote_password,
            ..Default::default()
        };
        (Some(lock), directory, rcon)
    };
    let _ = events.send(Event::Folder(directory.clone()));
    let startup = (|| {
        notify(events, "正在确认 RCON 和 Factorio AI Bridge 0.2.10…");
        await_bridge(local.as_mut(), &rcon, cancel)?;
        notify(events, "正在同步建造模式到游戏…");
        sync_build_mode_to_game(&rcon, &request.preferences.build_mode, false)?;
        notify(events, &format!("正在启动 {} Agent…", provider.display_name()));
        let mut agent = Agent::spawn(
            agent_path,
            &directory,
            &request.bundle,
            &rcon,
            provider,
            &key,
            api_base,
            &request.preferences.build_mode,
        )?;
        if let Err(error) = agent.await_ready(cancel) {
            agent.stop();
            return Err(error);
        }
        Ok(agent)
    })();
    let mut agent = match startup {
        Ok(agent) => agent,
        Err(error) => {
            if let Some(game) = &mut local {
                game.abort_startup();
            }
            return Err(error);
        }
    };
    let mode_text = build_mode_label(&request.preferences.build_mode);
    let (message, join) = match &local {
        Some(game) => (
            format!(
                "已就绪（游戏端口 {}，模式：{}）。加入后聊天输入 @ai 加指令。",
                game.join.port, mode_text
            ),
            Some(game.join.clone()),
        ),
        None => (
            format!(
                "已连接 {}:{}（模式：{}）。在游戏聊天输入 @ai 加指令。",
                rcon.host, rcon.port, mode_text
            ),
            None,
        ),
    };
    let _ = events.send(Event::Running { message, join });

    let mut agent_alive = true;
    loop {
        if cancel.load(Ordering::Acquire) {
            notify(events, "正在停止 Agent，等待本机服务器保存并关闭…");
            if agent_alive {
                agent.stop();
                agent_alive = false;
            }
            if let Some(game) = &mut local {
                if let Err(error) = game.stop() {
                    cancel.store(false, Ordering::Release);
                    let _ = events.send(Event::ServerOnly(error.to_string()));
                    continue;
                }
            }
            return Ok(());
        }
        if let Some(rx) = mode_rx {
            let mut latest_mode = None;
            while let Ok(next_mode) = rx.try_recv() {
                latest_mode = Some(next_mode);
            }
            if let Some(next_mode) = latest_mode {
                let normalized = normalize_build_mode(&next_mode);
                request.preferences.build_mode = normalized.into();
                let pw =
                    (!saved_remote_password.is_empty()).then_some(saved_remote_password.as_str());
                let _ = request.preferences.save(&request.home, &request.keys, pw);
                match sync_build_mode_to_game(&rcon, normalized, true) {
                    Ok(()) => notify(
                        events,
                        &format!(
                            "建造模式已切换为：{}（新下发施工立即生效）",
                            build_mode_label(normalized)
                        ),
                    ),
                    Err(error) => notify(events, &format!("同步建造模式失败：{error}")),
                }
            }
        }
        if let Some(game) = &mut local {
            if let Some(status) = game.process.try_wait()? {
                if agent_alive {
                    agent.stop();
                }
                return Err(Error::Command(format!(
                    "Factorio 服务器已退出（{status}）。可在 {} 查看日志。",
                    game.directory.display()
                )));
            }
        }
        if agent_alive {
            if let Some(status) = agent.process.try_wait()? {
                let error = format!("Agent 已退出（{status}）。请查看 agent.log。");
                if local.is_none() {
                    return Err(Error::Command(error));
                }
                agent_alive = false;
                let _ = events.send(Event::ServerOnly(format!("{error} 本机游戏仍在运行。")));
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn await_bridge(
    mut game: Option<&mut LocalGame>,
    rcon: &RconSettings,
    stop: &AtomicBool,
) -> Result<()> {
    let local = game.is_some();
    let deadline = Instant::now() + Duration::from_secs(if local { 90 } else { 3 });
    let probe = FactorioBridge::new(RconSettings {
        connect_timeout_s: if local { 1.0 } else { 3.0 },
        timeout_s: if local { 2.0 } else { 4.0 },
        empty_retries: 0,
        ..rcon.clone()
    });
    loop {
        check_cancelled(stop)?;
        if let Some(game) = game.as_mut() {
            if let Some(status) = game.process.try_wait()? {
                return Err(Error::Command(format!(
                    "Factorio 启动后退出（{status}）。请查看 {}。",
                    game.directory.join("factorio.log").display()
                )));
            }
        }
        match probe.connect() {
            Ok(()) => {
                let result = probe.ping().map_err(|_| {
                    Error::Command(format!(
                        "RCON 已连接，但游戏内找不到 AI Bridge。请确认已启用 Mod {MOD_VERSION}。"
                    ))
                })?;
                let version = result["mod"].as_str().unwrap_or("未知");
                if version != MOD_VERSION || result["protocol"] != 1 {
                    return Err(Error::Command(format!(
                        "服务器 Mod 版本是 {version}，需要 AI Bridge {MOD_VERSION}。"
                    )));
                }
                if !result["base"].as_str().is_some_and(supported_game) {
                    return Err(Error::Command("此启动器需要 Factorio 2.1".into()));
                }
                return Ok(());
            }
            Err(Error::RconAuth(_)) => return Err(Error::Command("服务器拒绝 RCON 密码。".into())),
            Err(_) if !local || Instant::now() >= deadline => {
                return Err(Error::Timeout(format!(
                    "连不上 RCON {}:{}。请检查服务器是否启动以及端口是否正确。",
                    rcon.host, rcon.port
                )))
            }
            Err(_) => thread::sleep(Duration::from_millis(350)),
        }
    }
}

struct Agent {
    process: Child,
    ready: Receiver<()>,
}

impl Agent {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        binary: &Path,
        directory: &Path,
        bundle: &Path,
        rcon: &RconSettings,
        provider: LlmProvider,
        key: &str,
        api_base: &str,
        build_mode: &str,
    ) -> Result<Self> {
        let config = write_agent_config(directory, rcon, provider, api_base, build_mode)?;
        let log = OpenOptions::new()
            .append(true)
            .create(true)
            .open(directory.join("agent.log"))?;
        let mut command = Command::new(binary);
        for (name, _) in std::env::vars_os().filter(|(name, _)| {
            name.to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("FAI_")
        }) {
            command.env_remove(name);
        }
        let home = bundle
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| Error::Io("找不到程序目录".into()))?;
        let mut process = command
            .arg("--config")
            .arg(config)
            .arg("--managed")
            .env("FAI_HOME", home)
            .env("FAI_RCON_PASSWORD", &rcon.password)
            .env("FAI_LLM_API_KEY", key)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log.try_clone()?))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| Error::Io(format!("无法启动 Agent：{e}")))?;
        let stdout = process.stdout.take().expect("stdout configured as pipe");
        let (tx, ready) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            let mut log = log;
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let _ = log.write_all(&line);
                    }
                }
                if line
                    .strip_suffix(b"\n")
                    .and_then(|row| row.strip_suffix(b"\r").or(Some(row)))
                    == Some(AGENT_READY.as_bytes())
                {
                    let _ = tx.try_send(());
                }
            }
        });
        Ok(Self { process, ready })
    }

    fn await_ready(&mut self, stop: &AtomicBool) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            check_cancelled(stop)?;
            if let Some(status) = self.process.try_wait()? {
                return Err(Error::Command(format!(
                    "Agent 无法启动（{status}），请查看 agent.log。"
                )));
            }
            if self.ready.recv_timeout(Duration::from_millis(250)).is_ok() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::Timeout(
                    "等待 Agent 确认连接超时，请查看 agent.log。".into(),
                ));
            }
        }
    }

    fn stop(&mut self) {
        drop(self.process.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            if self.process.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(200));
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
