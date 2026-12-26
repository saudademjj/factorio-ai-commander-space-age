use super::*;
use std::{
    fs,
    net::{TcpListener, TcpStream, UdpSocket},
};

const TEST_KEY: &str = "launcher-test-token";

#[test]
#[ignore = "requires an installed Windows Factorio 2.1 and a compiled fai-agent.exe"]
fn windows_launcher_starts_and_attaches_without_paid_api() {
    let exe = PathBuf::from(std::env::var_os("FAI_LAUNCHER_SMOKE_AGENT").unwrap());
    let mut prefs = Preferences::default();
    prefs.factorio = std::env::var("FAI_LAUNCHER_SMOKE_FACTORIO").unwrap();
    prefs.remember = true;
    prefs.game_port = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    prefs.local_rcon_port = listener.local_addr().unwrap().port();
    drop(listener);
    let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../mod/factorio_ai_bridge");
    let home =
        std::env::temp_dir().join(format!("fai-launcher-smoke-{:016x}", rand::random::<u64>()));
    eprintln!("Windows test data: {}", home.display());

    let mock = TcpListener::bind("127.0.0.1:0").unwrap();
    let api_base = format!("http://{}", mock.local_addr().unwrap());
    let fake_api = thread::spawn(move || {
        for _ in 0..2 {
            mock_models(mock.accept().unwrap().0);
        }
    });
    let request = |preferences, remote_password: String| Request {
        preferences,
        home: home.clone(),
        bundle: bundle.clone(),
        keys: ApiKeys {
            deepseek: TEST_KEY.into(),
            ..ApiKeys::default()
        },
        remote_password,
    };
    let (local, directory, join) = launch(request(prefs.clone(), String::new()), &exe, &api_base);
    local.stop();
    let join = join.expect("opening a local game should be available");
    let mod_info =
        fs::read_to_string(join.mods.join(fai::core::rcon::MOD_NAME).join("info.json")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&mod_info).unwrap()["version"],
        MOD_VERSION
    );
    assert!(TcpStream::connect(("127.0.0.1", prefs.local_rcon_port)).is_err());
    let original = directory.join("game/saves/world.zip");
    let snapshot = fs::read(&original).expect("local server saved its new world");
    assert!(snapshot.starts_with(b"PK"));
    assert!(fs::read_to_string(directory.join("agent.log"))
        .unwrap()
        .contains(AGENT_READY));

    prefs.save = original.to_string_lossy().into_owned();
    let mut game =
        LocalGame::start(&prefs, &home, &bundle, &AtomicBool::new(false), |_| {}, || Ok(()))
            .unwrap();
    let rcon = game.rcon.clone();
    let admins = super::super::game::local_admins(Path::new(&prefs.factorio));
    let outcome = || {
        await_bridge(Some(&mut game), &rcon, &AtomicBool::new(false)).unwrap();
        let mut console =
            fai::core::rcon::RconConnection::new(&rcon.host, rcon.port, &rcon.password, 2.0, 3.0);
        console.connect().unwrap();
        // `/admins` only lists players already in the save, so ask the server
        // whether each local account is on the admin list it was started with.
        for name in &admins {
            let reply = console.execute(&format!("/promote {name}")).unwrap();
            let reply = String::from_utf8_lossy(&reply);
            eprintln!("admin check {name}: {}", reply.trim());
            assert!(reply.contains("already in the admin list"), "{name} is not a server admin");
        }
        prefs.mode = Mode::Remote;
        prefs.remote_host = rcon.host.clone();
        prefs.remote_port = rcon.port;
        let (remote, folder, join) = launch(request(prefs, rcon.password.clone()), &exe, &api_base);
        remote.stop();
        assert!(join.is_none());
        assert!(fs::read_to_string(folder.join("agent.log"))
            .unwrap()
            .contains(AGENT_READY));
        assert!(FactorioBridge::new(rcon.clone()).ping().is_ok());
        assert!(game.process.try_wait().unwrap().is_none());
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(outcome));
    let world = game.directory.join("game/saves/world.zip");
    let before = fs::metadata(&world).unwrap().modified().unwrap();
    game.abort_startup();
    drop(game);
    let after = fs::metadata(&world).unwrap().modified().unwrap();
    eprintln!("world.zip rewritten on stop: {}", after > before);
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
    assert!(
        fs::read(original).unwrap() == snapshot,
        "source save changed"
    );
    let stored = Preferences::load(&home).unwrap().credentials().unwrap();
    assert!(stored.0.deepseek == TEST_KEY && stored.1 == rcon.password);
    for config in [home.join("launcher.json"), directory.join("agent.toml")] {
        let text = fs::read_to_string(config).unwrap();
        assert!(!text.contains(TEST_KEY) && !text.contains(&rcon.password));
    }
    fake_api.join().unwrap();
    fs::remove_dir_all(home).unwrap();
}

fn mock_models(mut stream: TcpStream) {
    stream
        .set_read_timeout(Some(Duration::from_secs(6)))
        .unwrap();
    let mut request = BufReader::new(&mut stream);
    let mut line = String::new();
    request.read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), "GET /models HTTP/1.1");
    let mut authorized = false;
    loop {
        line.clear();
        request.read_line(&mut line).unwrap();
        if line.trim_end().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("authorization") {
                authorized = value.trim() == format!("Bearer {TEST_KEY}");
            }
        }
    }
    assert!(authorized, "API key was not sent to the local mock");
    let body = json!({"data":[{"id":DEEPSEEK_DEFAULT_MODEL}]}).to_string();
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
}

struct RunningTest {
    cancel: Arc<AtomicBool>,
    worker: thread::JoinHandle<Result<()>>,
}

impl RunningTest {
    fn stop(self) {
        self.cancel.store(true, Ordering::Release);
        self.worker.join().unwrap().unwrap();
    }
}

fn launch(
    request: Request,
    exe: &Path,
    api_base: &str,
) -> (RunningTest, PathBuf, Option<JoinGame>) {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = {
        let stop = cancel.clone();
        let exe = exe.to_owned();
        let api_base = api_base.to_owned();
        thread::spawn(move || supervise(request, &stop, &tx, &exe, &api_base))
    };
    let mut directory = None;
    loop {
        match rx.recv_timeout(Duration::from_secs(190)) {
            Ok(Event::Folder(path)) => directory = Some(path),
            Ok(Event::Progress(stage)) => eprintln!("{stage}"),
            Ok(Event::Running { join, .. }) => {
                return (RunningTest { cancel, worker }, directory.unwrap(), join);
            }
            Ok(_) => continue,
            Err(error) => {
                cancel.store(true, Ordering::Release);
                panic!(
                    "launcher never became ready: {error}, {:?}",
                    worker.join().unwrap()
                );
            }
        }
    }
}

#[test]
fn api_keys_select_picks_the_single_filled_provider_and_rejects_empty_or_multiple() {
    assert!(ApiKeys::default().select().is_err());

    let deepseek = ApiKeys {
        deepseek: "  ds-key-123  ".into(),
        ..ApiKeys::default()
    };
    assert_eq!(
        deepseek.select().unwrap(),
        (LlmProvider::DeepSeek, "ds-key-123".into())
    );

    let gemini = ApiKeys {
        gemini: "gm-key-456".into(),
        ..ApiKeys::default()
    };
    assert_eq!(
        gemini.select().unwrap(),
        (LlmProvider::Gemini, "gm-key-456".into())
    );

    let claude = ApiKeys {
        claude: "sk-ant-789".into(),
        ..ApiKeys::default()
    };
    assert_eq!(
        claude.select().unwrap(),
        (LlmProvider::Claude, "sk-ant-789".into())
    );

    let multiple = ApiKeys {
        deepseek: "ds-key".into(),
        gemini: "gm-key".into(),
        claude: String::new(),
    };
    let err = multiple.select().unwrap_err().to_string();
    assert!(err.contains("DeepSeek") && err.contains("Gemini"));

    let invalid = ApiKeys {
        claude: "bad key with spaces".into(),
        ..ApiKeys::default()
    };
    assert!(invalid.select().is_err());
}

fn serve_once(
    expected_path: &'static str,
    expected_headers: &'static [(&'static str, &'static str)],
    status: &'static str,
    body: String,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        assert_eq!(first.trim_end(), format!("GET {expected_path} HTTP/1.1"));
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line.trim_end().is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
            }
        }
        for (name, value) in expected_headers {
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == &name.to_ascii_lowercase() && v == value),
                "missing expected header {name}: {value} in {headers:?}"
            );
        }
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    (base, handle)
}

#[test]
fn verify_provider_checks_deepseek_gemini_and_claude_headers() {
    let (base, server) = serve_once(
        "/models",
        &[("authorization", "Bearer ds-secret")],
        "200 OK",
        json!({"data": [{"id": DEEPSEEK_DEFAULT_MODEL}]}).to_string(),
    );
    verify_provider(LlmProvider::DeepSeek, &base, "ds-secret").unwrap();
    server.join().unwrap();

    // Valid DeepSeek key, but default model unavailable.
    let (base, server) = serve_once(
        "/models",
        &[("authorization", "Bearer ds-secret")],
        "200 OK",
        json!({"data": [{"id": "other-model"}]}).to_string(),
    );
    let err = verify_provider(LlmProvider::DeepSeek, &base, "ds-secret")
        .unwrap_err()
        .to_string();
    assert!(err.contains(DEEPSEEK_DEFAULT_MODEL), "unexpected error: {err}");
    server.join().unwrap();

    let (base, server) = serve_once(
        "/models/gemini-3.8-flash",
        &[("x-goog-api-key", "gm-secret")],
        "200 OK",
        json!({"name": "models/gemini-3.8-flash"}).to_string(),
    );
    verify_provider(LlmProvider::Gemini, &base, "gm-secret").unwrap();
    server.join().unwrap();

    let (base, server) = serve_once(
        "/models/gemini-3.8-flash",
        &[("x-goog-api-key", "gm-bad")],
        "400 Bad Request",
        json!({"error": {"status": "INVALID_ARGUMENT"}}).to_string(),
    );
    let err = verify_provider(LlmProvider::Gemini, &base, "gm-bad")
        .unwrap_err()
        .to_string();
    assert!(err.contains("Gemini 拒绝 API Key"));
    server.join().unwrap();

    // Valid Gemini key, but default model unavailable (404).
    let (base, server) = serve_once(
        "/models/gemini-3.8-flash",
        &[("x-goog-api-key", "gm-valid-no-model")],
        "404 Not Found",
        json!({"error": {"code": 404, "status": "NOT_FOUND"}}).to_string(),
    );
    let err = verify_provider(LlmProvider::Gemini, &base, "gm-valid-no-model")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("此 Gemini 账号无法使用 gemini-3.8-flash"),
        "unexpected error: {err}"
    );
    server.join().unwrap();

    let (base, server) = serve_once(
        "/v1/models/claude-sonnet-5-6",
        &[
            ("x-api-key", "sk-ant-secret"),
            ("anthropic-version", "2023-06-01"),
        ],
        "200 OK",
        json!({"id": "claude-sonnet-5-6-20261201", "type": "model"}).to_string(),
    );
    verify_provider(LlmProvider::Claude, &base, "sk-ant-secret").unwrap();
    server.join().unwrap();

    let (base, server) = serve_once(
        "/v1/models/claude-sonnet-5-6",
        &[
            ("x-api-key", "sk-ant-bad"),
            ("anthropic-version", "2023-06-01"),
        ],
        "401 Unauthorized",
        json!({"error": {"type": "authentication_error"}}).to_string(),
    );
    let err = verify_provider(LlmProvider::Claude, &base, "sk-ant-bad")
        .unwrap_err()
        .to_string();
    assert!(err.contains("Claude 拒绝 API Key"));
    server.join().unwrap();

    // Valid Claude key, but default model unavailable (404).
    let (base, server) = serve_once(
        "/v1/models/claude-sonnet-5-6",
        &[
            ("x-api-key", "sk-ant-valid-no-model"),
            ("anthropic-version", "2023-06-01"),
        ],
        "404 Not Found",
        json!({"error": {"type": "not_found_error"}}).to_string(),
    );
    let err = verify_provider(LlmProvider::Claude, &base, "sk-ant-valid-no-model")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("此 Claude 账号无法使用 claude-sonnet-5-6"),
        "unexpected error: {err}"
    );
    server.join().unwrap();
}

#[test]
fn write_agent_config_emits_selected_provider_and_default_model() {
    let dir = std::env::temp_dir().join(format!(
        "fai-launcher-cfg-{:016x}",
        rand::random::<u64>()
    ));
    fs::create_dir_all(&dir).unwrap();
    let rcon = RconSettings::default();

    for (provider, expected_provider, expected_model) in [
        (LlmProvider::DeepSeek, "openai", DEEPSEEK_DEFAULT_MODEL),
        (LlmProvider::Gemini, "gemini", "gemini-3.8-flash"),
        (LlmProvider::Claude, "anthropic", "claude-sonnet-5-6"),
    ] {
        let path = write_agent_config(
            &dir,
            &rcon,
            provider,
            provider.default_api_base(),
            "ghost",
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        let agent = parsed["agent"].as_table().unwrap();
        assert_eq!(agent["provider"].as_str(), Some(expected_provider));
        assert_eq!(agent["base_url"].as_str(), Some(provider.default_api_base()));
        assert_eq!(agent["model"].as_str(), Some(expected_model));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn preferences_remember_round_trips_multi_provider_keys() {
    let home = std::env::temp_dir().join(format!(
        "fai-launcher-prefs-{:016x}",
        rand::random::<u64>()
    ));
    fs::create_dir_all(&home).unwrap();

    let mut prefs = Preferences::default();
    prefs.remember = true;
    let keys = ApiKeys {
        deepseek: String::new(),
        gemini: "gm-saved-key".into(),
        claude: String::new(),
    };
    prefs.save(&home, &keys, Some("rcon-pw")).unwrap();
    let raw = fs::read_to_string(home.join("launcher.json")).unwrap();
    assert!(!raw.contains("gm-saved-key") && !raw.contains("rcon-pw"));

    let loaded = Preferences::load(&home).unwrap();
    let (restored_keys, restored_pw) = loaded.credentials().unwrap();
    assert_eq!(restored_keys, keys);
    assert_eq!(restored_pw, "rcon-pw");

    let mut switched = loaded;
    let claude_keys = ApiKeys {
        deepseek: String::new(),
        gemini: String::new(),
        claude: "sk-ant-saved".into(),
    };
    switched.save(&home, &claude_keys, None).unwrap();
    let (restored_keys, restored_pw) = Preferences::load(&home)
        .unwrap()
        .credentials()
        .unwrap();
    assert_eq!(restored_keys, claude_keys);
    assert_eq!(restored_pw, "rcon-pw");

    // Unknown fields in launcher.json are preserved across load and save.
    let mut raw_json: Value =
        serde_json::from_str(&fs::read_to_string(home.join("launcher.json")).unwrap()).unwrap();
    raw_json["future_provider_key"] = json!([1, 2, 3]);
    fs::write(
        home.join("launcher.json"),
        serde_json::to_string_pretty(&raw_json).unwrap(),
    )
    .unwrap();
    let mut reloaded = Preferences::load(&home).unwrap();
    reloaded.save(&home, &claude_keys, None).unwrap();
    let after: Value =
        serde_json::from_str(&fs::read_to_string(home.join("launcher.json")).unwrap()).unwrap();
    assert_eq!(after["future_provider_key"], json!([1, 2, 3]));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_failed_start_keeps_the_settings_and_a_refused_one_does_not_touch_them() {
    let root = std::env::temp_dir().join(format!(
        "fai-launcher-start-{:016x}",
        rand::random::<u64>()
    ));
    let game = root.join("game");
    fs::create_dir_all(game.join("bin/x64")).unwrap();
    fs::create_dir_all(game.join("data/base")).unwrap();
    fs::write(game.join("bin/x64/factorio.exe"), "").unwrap();
    fs::write(
        game.join("data/base/info.json"),
        r#"{"name":"base","version":"2.1.0"}"#,
    )
    .unwrap();
    // Starts with the given key and returns the error and the key saved afterwards.
    let start = |home: &Path, key: &str, change: &dyn Fn(&mut Preferences)| {
        let (api_base, server) = serve_once(
            "/models",
            &[],
            "200 OK",
            json!({"data": [{"id": DEEPSEEK_DEFAULT_MODEL}]}).to_string(),
        );
        let mut preferences = Preferences::default();
        preferences.remember = true;
        preferences.factorio = game.to_string_lossy().into_owned();
        change(&mut preferences);
        let request = Request {
            preferences,
            home: home.to_owned(),
            bundle: root.join("no-mod"),
            keys: ApiKeys {
                deepseek: key.into(),
                ..ApiKeys::default()
            },
            remote_password: "rcon-pw".into(),
        };
        let (tx, _rx) = mpsc::channel();
        let agent = game.join("bin/x64/factorio.exe");
        let error = supervise(request, &AtomicBool::new(false), &tx, &agent, &api_base)
            .unwrap_err()
            .to_string();
        server.join().unwrap();
        let saved = Preferences::load(home).unwrap().credentials().unwrap().0;
        (error, saved.deepseek)
    };

    let wrong_path = |prefs: &mut Preferences| prefs.factorio = r"C:\no\factorio.exe".into();
    let (error, saved) = start(&root.join("wrong-path"), "key-1", &wrong_path);
    assert!(error.contains("主程序"), "{error}");
    assert_eq!(saved, "key-1");

    let busy = UdpSocket::bind("0.0.0.0:0").unwrap();
    let busy_port = busy.local_addr().unwrap().port();
    let home = root.join("busy-port");
    let (error, saved) = start(&home, "key-1", &|prefs| prefs.game_port = busy_port);
    assert!(error.contains(&busy_port.to_string()), "{error}");
    assert_eq!(saved, "key-1");

    // The same session is now open in another launcher window.
    let folder = fs::read_dir(home.join("servers")).unwrap().next().unwrap();
    let local_lock = lock_session(&folder.unwrap().path()).unwrap();
    let (error, saved) = start(&home, "key-2", &|prefs| prefs.game_port = busy_port);
    assert!(error.contains("数据目录"), "{error}");
    assert_eq!(saved, "key-1");

    let remote = |prefs: &mut Preferences| {
        prefs.mode = Mode::Remote;
        prefs.remote_save = "busy".into();
    };
    let directory = session_dir(
        &home,
        Mode::Remote,
        &["127.0.0.1", &Preferences::default().remote_port.to_string(), "busy"],
    );
    let remote_lock = lock_session(&directory).unwrap();
    let (error, saved) = start(&home, "key-3", &remote);
    assert!(error.contains("数据目录"), "{error}");
    assert_eq!(saved, "key-1");

    // Windows does not delete a folder while its lock file is open.
    drop((local_lock, remote_lock));
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn detect_game_mod_list_reads_enabled_and_missing_mods_and_portable_install() {
    use super::super::profile::{detect_game_mod_list, detect_game_mod_list_in};

    let root = std::env::temp_dir().join(format!(
        "fai-launcher-mods-{:016x}",
        rand::random::<u64>()
    ));
    let game = root.join("factorio");
    let mods = game.join("mods");
    fs::create_dir_all(game.join("bin/x64")).unwrap();
    fs::create_dir_all(game.join("data/base")).unwrap();
    fs::create_dir_all(mods.join("my-helper")).unwrap();
    fs::write(
        mods.join("my-helper/info.json"),
        r#"{"name":"my-helper","version":"1.0.0"}"#,
    )
    .unwrap();
    // An empty mod folder without info.json must be treated as missing.
    fs::create_dir_all(mods.join("empty-mod")).unwrap();
    fs::write(game.join("bin/x64/factorio.exe"), "").unwrap();
    fs::write(
        game.join("data/base/info.json"),
        r#"{"name":"base","version":"2.1.0"}"#,
    )
    .unwrap();
    fs::write(
        game.join("config-path.cfg"),
        "use-system-read-write-data-directories=false\n",
    )
    .unwrap();
    fs::write(mods.join("rate-calculator_3.3.1.zip"), b"PK").unwrap();
    // Write UTF-8 BOM mod-list.json with official, bridge, disabled, present, empty, and missing mods.
    let mod_list = format!(
        "\u{feff}{}",
        json!({
            "mods": [
                {"name": "base", "enabled": true},
                {"name": "space-age", "enabled": true},
                {"name": "quality", "enabled": true},
                {"name": "elevated-rails", "enabled": true},
                {"name": "factorio_ai_bridge", "enabled": true},
                {"name": "disabled-mod", "enabled": false},
                {"name": "rate-calculator", "enabled": true},
                {"name": "my-helper", "enabled": true},
                {"name": "empty-mod", "enabled": true},
                {"name": "missing-mod", "enabled": true}
            ]
        })
    );
    fs::write(mods.join("mod-list.json"), mod_list).unwrap();

    let found = detect_game_mod_list_in(&mods).unwrap();
    assert_eq!(found.path, mods.join("mod-list.json"));
    assert_eq!(found.space_age_enabled, Some(true));
    assert_eq!(
        found.enabled_mods,
        vec![
            "empty-mod".to_string(),
            "missing-mod".to_string(),
            "my-helper".to_string(),
            "rate-calculator".to_string()
        ]
    );
    assert_eq!(
        found.missing_mods,
        vec!["empty-mod".to_string(), "missing-mod".to_string()]
    );

    // Portable detection through factorio.exe finds the same mod-list.json.
    let via_exe = detect_game_mod_list(&game.join("bin/x64/factorio.exe").to_string_lossy())
        .unwrap();
    assert_eq!(via_exe, found);

    // Malformed mod names in mod-list.json must return a validation error.
    let bad_mods = root.join("bad-mods");
    fs::create_dir_all(&bad_mods).unwrap();
    fs::write(
        bad_mods.join("mod-list.json"),
        json!({"mods": [{"name": "../escape", "enabled": true}]}).to_string(),
    )
    .unwrap();
    assert!(detect_game_mod_list_in(&bad_mods).is_err());

    // Portable install without its own mod-list.json must not fall back to roaming mods.
    let portable_no_list = root.join("portable-empty");
    fs::create_dir_all(portable_no_list.join("bin/x64")).unwrap();
    fs::create_dir_all(portable_no_list.join("data/base")).unwrap();
    fs::write(portable_no_list.join("bin/x64/factorio.exe"), "").unwrap();
    fs::write(
        portable_no_list.join("data/base/info.json"),
        r#"{"name":"base","version":"2.1.0"}"#,
    )
    .unwrap();
    fs::write(
        portable_no_list.join("config-path.cfg"),
        "use-system-read-write-data-directories=false\n",
    )
    .unwrap();
    assert!(
        detect_game_mod_list(&portable_no_list.join("bin/x64/factorio.exe").to_string_lossy())
            .is_err()
    );

    // Missing mod-list.json reports a clear error.
    let empty_mods = root.join("empty-mods");
    fs::create_dir_all(&empty_mods).unwrap();
    assert!(detect_game_mod_list_in(&empty_mods).is_err());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn apply_ini_locale_and_write_ini_update_locale_while_preserving_other_settings() {
    use super::super::game::{apply_ini_locale, write_ini};
    use super::super::profile::{game_locale_ini_value, normalize_game_locale};

    assert_eq!(normalize_game_locale("zh-cn"), "zh-CN");
    assert_eq!(normalize_game_locale("EN"), "en");
    assert_eq!(normalize_game_locale("unsupported"), "auto");
    assert_eq!(game_locale_ini_value("auto"), "");
    assert_eq!(game_locale_ini_value("zh-TW"), "zh-TW");

    // Appends [general] when absent.
    let created = apply_ini_locale("[path]\nread-data=a\nwrite-data=b\n", "zh-CN");
    assert_eq!(
        created,
        "[path]\nread-data=a\nwrite-data=b\n\n[general]\nlocale=zh-CN\n"
    );
    assert_eq!(apply_ini_locale(&created, "zh-CN"), created);

    // Updates existing [general] with commented default and preserves other sections.
    let existing = "[path]\nread-data=a\n\n[general]\n; locale=\nautosave-interval=5\n\n[graphics]\nfullscreen=true\n";
    let with_ja = apply_ini_locale(existing, "ja");
    assert!(with_ja.contains("[general]\n; locale=\nautosave-interval=5\nlocale=ja\n"));
    assert!(with_ja.contains("[graphics]\nfullscreen=true\n"));

    // Replaces existing locale and collapses duplicate locale lines, then clears back to auto.
    let dup = "[general]\nlocale=en\nlocale=fr\nother=1\n";
    let zh = apply_ini_locale(dup, "zh-CN");
    assert_eq!(zh, "[general]\nlocale=zh-CN\nother=1\n");
    let auto = apply_ini_locale(&zh, "");
    assert_eq!(auto, "[general]\nlocale=\nother=1\n");

    // End-to-end write_ini creates config.ini and updates it on language switch.
    let root = std::env::temp_dir().join(format!(
        "fai-launcher-ini-{:016x}",
        rand::random::<u64>()
    ));
    let client = root.join("client");
    let data = root.join("data");
    let ini_path = write_ini(&client, &data, "zh-CN").unwrap();
    let text1 = fs::read_to_string(&ini_path).unwrap();
    assert!(text1.contains("[path]\nread-data="));
    assert!(text1.contains("[general]\nlocale=zh-CN\n"));

    // Simulate Factorio writing extra settings into config.ini, then switching to English.
    fs::write(&ini_path, format!("{text1}\n[sound]\nmaster-volume=0.8\n")).unwrap();
    write_ini(&client, &data, "en").unwrap();
    let text2 = fs::read_to_string(&ini_path).unwrap();
    assert!(text2.contains("[general]\nlocale=en\n"));
    assert!(text2.contains("[sound]\nmaster-volume=0.8\n"));

    // Preferences round-trip persists game_locale, save_game_locale preserves keys, and legacy defaults to auto.
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let mut prefs = Preferences::default();
    prefs.remember = true;
    prefs.game_locale = "ja".into();
    let keys = ApiKeys {
        deepseek: "ds-preserve-me".into(),
        ..ApiKeys::default()
    };
    prefs.save(&home, &keys, None).unwrap();
    let mut loaded = Preferences::load(&home).unwrap();
    assert_eq!(loaded.game_locale, "ja");
    loaded.save_game_locale(&home, "zh-TW").unwrap();
    let reloaded = Preferences::load(&home).unwrap();
    assert_eq!(reloaded.game_locale, "zh-TW");
    assert_eq!(reloaded.credentials().unwrap().0.deepseek, "ds-preserve-me");

    fs::write(home.join("launcher.json"), r#"{"mode":"local"}"#).unwrap();
    let legacy = Preferences::load(&home).unwrap();
    assert_eq!(legacy.game_locale, "auto");

    let _ = fs::remove_dir_all(&root);
}
