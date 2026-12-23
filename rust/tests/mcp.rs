use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn stdio_discovery_and_offline_dispatch() {
    let dir = std::env::temp_dir().join(format!("fai-mcp-test-{}", std::process::id()));
    let mut child = Command::new(env!("CARGO_BIN_EXE_fai-mcp"))
        .env("FAI_CONFIG", dir.join("config.toml"))
        .env("FAI_STATE_FILE", dir.join("state.json"))
        .env("FAI_RCON_HOST", "127.0.0.1")
        .env("FAI_TIMING", "1")
        .env("FAI_RCON_PORT", "1")
        .env("FAI_RCON_PASSWORD", "fixture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let calls = [
        (
            "initialize",
            json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}),
        ),
        ("tools/list", json!({})),
        (
            "tools/call",
            json!({"name":"calc_ratio","arguments":{"product":"electronic-circuit","rate":1.5,"machine_tier":"assembling-machine-2"}}),
        ),
        (
            "tools/call",
            json!({"name":"world_events","arguments":{"action":"prioritize_task","task_id":"t2"}}),
        ),
        (
            "tools/call",
            json!({"name":"calc_ratio","arguments":{"bogus":1}}),
        ),
        (
            "tools/call",
            json!({"name":"plan_logistics","arguments":{"kind":"mining","spec":{"bogus":1}}}),
        ),
        (
            "tools/call",
            json!({"name":"plan_factory","arguments":{"goal_type":"modular_plan","spec":{
                "goals":{"automation-science-pack":1.0,"logistic-science-pack":1.0},
                "inputs":["iron-plate","copper-plate"],
                "machine_tier":"assembling-machine-2",
                "max_machines_per_module":8
            }}}),
        ),
    ];
    for (id, (method, params)) in calls.into_iter().enumerate() {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        if id == 0 {
            writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0","method":"notifications/initialized"})
            )
            .unwrap();
        }
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let replies: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies.len(), 7);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let logistics = tools
        .iter()
        .find(|t| t["name"] == "plan_logistics")
        .unwrap();
    assert!(logistics["inputSchema"]["properties"]["kind"]["enum"]
        .as_array()
        .unwrap()
        .contains(&json!("mining")));
    assert!(logistics["inputSchema"]["properties"]["kind"]["enum"]
        .as_array()
        .unwrap()
        .contains(&json!("supply_ports")));
    for tool in ["plan_factory", "execute_plan", "world_context"] {
        assert!(tools.iter().any(|entry| entry["name"] == tool));
    }
    let text = |i: usize| replies[i]["result"]["content"][0]["text"].as_str().unwrap();
    let ratio: Value = serde_json::from_str(text(2)).unwrap();
    assert_eq!(
        ratio["steps"],
        json!([
            ["copper-cable", "assembling-machine-2", 1.5, 2],
            ["electronic-circuit", "assembling-machine-2", 1.0, 1]
        ])
    );
    assert_eq!(ratio["_timing"]["tool"], "calc_ratio");
    assert!(ratio["_timing"]["total_s"].as_f64().unwrap() >= 0.0);
    assert_eq!(
        ratio["inputs"],
        json!({"copper-plate":2.25,"iron-plate":1.5})
    );
    assert_eq!(replies[2]["result"]["structuredContent"]["result"], text(2));
    assert!(text(3).contains("没有后台任务"));
    assert_eq!(replies[4]["result"]["isError"], true);
    assert!(text(5).contains("未知键"));
    let modular: Value = serde_json::from_str(text(6)).unwrap();
    let mods = modular["modules"].as_array().unwrap();
    assert!(mods.len() >= 3);
    assert!(mods.iter().any(|m| m["primary_output"] == "iron-gear-wheel"));
    assert!(mods.iter().any(|m| m["primary_output"] == "automation-science-pack"));
    assert!(mods.iter().any(|m| m["primary_output"] == "logistic-science-pack"));
    assert!(!modular["links"].as_array().unwrap().is_empty());
    assert!(modular["summary"]["total_instances"].as_i64().unwrap() >= mods.len() as i64);
}
