use super::{registry, tools};
use crate::core::{load_settings, Error, Json};
use crate::execution::Runtime;
use serde::Deserialize;
use std::sync::Arc;
use super::tasks::Tasks;

struct Session {
    runtime: Arc<Runtime>,
    _worker: Tasks,
}
impl Session {
    fn new() -> crate::core::Result<Self> {
        let runtime = Arc::new(Runtime::new(load_settings(None,None)?));
        Ok(Self { _worker: Tasks::start(runtime.clone()), runtime })
    }
}
use serde_json::json;
use std::io::{self, BufRead, Write};

#[derive(Deserialize)]
struct Catalog {
    server_name: String,
    tools: Vec<Json>,
}

fn catalog() -> Catalog {
    let mut catalog: Catalog = serde_json::from_str(include_str!("../../assets/mcp_tools.json"))
        .expect("bundled tool schemas");
    catalog.tools.retain_mut(|tool| {
        match tool["name"].as_str() {
            Some("plan_logistics") => super::logistics::restrict_schema(tool),
            Some("plan_factory" | "execute_plan") => super::plans::restrict_schema(tool),
            Some("space_ops") => tool["inputSchema"]["properties"]["action"]["enum"] = json!(super::space::ACTIONS),
            Some("evolve_factory") => tool["inputSchema"]["properties"]["action"]["enum"] = json!(crate::execution::evolution::ACTIONS),
            _ => {}
        }
        tool["name"].as_str().and_then(tools::handler).is_some()
    });
    catalog
}

pub(super) fn tool_catalog() -> Vec<Json> {
    catalog().tools
}

pub fn serve(input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let catalog = catalog();
    let mut runtime = None;
    for line in input.lines() {
        let line = line?;
        let response = match serde_json::from_str::<Json>(&line) {
            Ok(request) => {
                let method = request["method"].as_str();
                if request["jsonrpc"] != "2.0" || method.is_none() {
                    rpc_error(&request["id"], -32600, "Invalid Request")
                } else if let Some(id) = request.get("id") {
                    let params = &request["params"];
                    if method == Some("initialize") && runtime.is_none() {
                        runtime = Session::new().ok();
                    }
                    let result = match method.unwrap() {
                        "initialize" => Ok(json!({
                            "protocolVersion":"2025-06-18", "capabilities":{"tools":{"listChanged":false}},
                            "serverInfo":{"name":catalog.server_name,"version":env!("CARGO_PKG_VERSION")},
                            "instructions":"可用工具及其参数以 tools/list 为准。"
                        })),
                        "ping" => Ok(json!({})),
                        "tools/list" => Ok(json!({"tools":catalog.tools})),
                        "tools/call" => call(&mut runtime, params),
                        _ => Err((-32601, "Method not found")),
                    };
                    match result {
                        Ok(data) => json!({"jsonrpc":"2.0","id":id,"result":data}),
                        Err((code, message)) => rpc_error(id, code, message),
                    }
                } else {
                    continue;
                }
            }
            Err(_) => rpc_error(&Json::Null, -32700, "Parse error"),
        };
        serde_json::to_writer(&mut output, &response)?;
        writeln!(output)?;
        output.flush()?;
    }
    Ok(())
}

fn rpc_error(id: &Json, code: i32, message: &str) -> Json {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn call(rt: &mut Option<Session>, params: &Json) -> Result<Json, (i32, &'static str)> {
    let name = params["name"].as_str().ok_or((-32602, "Missing tool name"))?;
    let empty = json!({});
    let args = params.get("arguments").unwrap_or(&empty);
    if !args.is_object() {
        return Err((-32602, "arguments must be an object"));
    }
    let failed = |text: String| json!({"content":[{"type":"text","text":text}],"isError":true});
    let Some(handler) = tools::handler(name) else {
        return Ok(failed(format!("Unknown tool: {name}")));
    };
    let args = match registry::mcp_arg_model(name, args) {
        Ok(args) => args,
        Err(e) => return Ok(failed(e)),
    };
    let result = (|| {
        use crate::core::timing;
        let measure = timing::enabled();
        if measure {
            timing::reset();
        }
        let started = std::time::Instant::now();
        let response = (|| {
            let parsed = registry::parse_tool_args(name, &args).map_err(Error::Command)?;
            let runtime = match rt {
                Some(rt) => rt,
                None => rt.insert(Session::new()?),
            };
            super::tools::invoke(&runtime.runtime, name, &args, &parsed, handler)
        })();
        if measure {
            let total = started.elapsed().as_secs_f64();
            let stages = timing::take();
            let sample = json!({"tool":name,"total_s":total,"stages":stages,"rcon":timing::take_bridge()});
            eprintln!("FAI_TIMING {sample}");
            match response {
                Ok(Json::Object(mut result)) => {
                    result.insert("_timing".into(), sample);
                    Ok(Json::Object(result))
                }
                other => other,
            }
        } else {
            response
        }
    })()
    .unwrap_or_else(tools::error);
    let text = result.to_string();
    Ok(json!({"content":[{"type":"text","text":text}],"structuredContent":{"result":text},"isError":false}))
}
