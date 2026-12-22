use crate::core::{AgentSettings, Error, Json, Result};
use serde_json::json;
use std::time::Duration;
use url::Url;

pub(super) const TRANSPORT_ERROR: &str = "LlmTransportError";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Protocol {
    OpenAi,
    Anthropic,
    Gemini,
}

struct Origin {
    protocol: Protocol,
    url: &'static str,
    model: &'static str,
    keys: &'static [&'static str],
}

const OPENAI: Origin = Origin {
    protocol: Protocol::OpenAi,
    url: "https://api.openai.com/v1",
    model: "gpt-6-luna",
    keys: &["OPENAI_API_KEY"],
};
const ANTHROPIC: Origin = Origin {
    protocol: Protocol::Anthropic,
    url: "https://api.anthropic.com",
    model: "claude-sonnet-5-6",
    keys: &["ANTHROPIC_API_KEY"],
};
const GEMINI: Origin = Origin {
    protocol: Protocol::Gemini,
    url: "https://generativelanguage.googleapis.com/v1beta",
    model: "gemini-3.8-flash",
    keys: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
};
const DEEPSEEK: Origin = Origin {
    protocol: Protocol::OpenAi,
    url: crate::core::config::DEEPSEEK_API_URL,
    model: crate::core::config::DEEPSEEK_DEFAULT_MODEL,
    keys: &["DEEPSEEK_API_KEY"],
};
const OPENROUTER: Origin = Origin {
    protocol: Protocol::OpenAi,
    url: "https://openrouter.ai/api/v1",
    model: "anthropic/claude-sonnet-5.6",
    keys: &["OPENROUTER_API_KEY"],
};
const OPENCODE: Origin = Origin {
    protocol: Protocol::OpenAi,
    url: "https://opencode.ai/inference/go/openai/v1",
    model: "deepseek-v4.1-flash",
    keys: &["OPENCODE_API_KEY"],
};
const ORIGINS: &[Origin] = &[ANTHROPIC, DEEPSEEK, OPENAI, OPENROUTER, OPENCODE, GEMINI];

pub(super) struct Provider {
    protocol: Protocol,
    endpoint: Url,
    model: String,
    key: String,
    temperature: f64,
    client: ureq::Agent,
    session: String,
}

pub(super) struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Json,
}

pub(super) struct Completion {
    pub message: Json,
    pub text: String,
    pub calls: Vec<ToolCall>,
    pub usage: u64,
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => {
            host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

impl Provider {
    pub fn new(cfg: &AgentSettings, env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let env_key = |origin: &Origin| {
            origin
                .keys
                .iter()
                .filter_map(|name| env(name))
                .map(|key| key.trim().to_string())
                .find(|key| !key.is_empty())
        };
        let supplied = (!cfg.base_url.trim().is_empty())
            .then(|| Url::parse(cfg.base_url.trim()))
            .transpose()
            .map_err(|e| Error::Value(format!("agent.base_url: {e}")))?;
        let trusted = supplied.as_ref().and_then(|url| {
            ORIGINS.iter().find(|origin| {
                let known = Url::parse(origin.url).unwrap();
                url.origin() == known.origin()
                    && url.username().is_empty()
                    && url.password().is_none()
            })
        });
        let model = cfg.model.trim();
        let key = cfg.api_key.trim();
        let automatic = || {
            if let Some(origin) = trusted {
                return origin;
            }
            if supplied.is_some() {
                return &OPENAI;
            }
            if model.to_ascii_lowercase().starts_with("claude") {
                return &ANTHROPIC;
            }
            if model.to_ascii_lowercase().starts_with("gemini") {
                return &GEMINI;
            }
            if key.starts_with("oc_sk_") {
                return &OPENCODE;
            }
            if !key.is_empty() {
                return &OPENAI;
            }
            ORIGINS
                .iter()
                .find(|origin| env_key(origin).is_some())
                .unwrap_or(&OPENAI)
        };
        let provider = cfg.provider.trim().to_ascii_lowercase();
        let defaults = match provider.as_str() {
            "auto" => automatic(),
            "anthropic" => &ANTHROPIC,
            "deepseek" => &DEEPSEEK,
            "gemini" => &GEMINI,
            "opencode-go" => &OPENCODE,
            "openai" if supplied.is_none() && key.starts_with("oc_sk_") => &OPENCODE,
            "openai"
                if supplied.is_none()
                    && key.is_empty()
                    && env_key(&OPENAI).is_none()
                    && env_key(&DEEPSEEK).is_some() =>
            {
                &DEEPSEEK
            }
            "openai" => &OPENAI,
            other => return Err(Error::Value(format!("不支持的 LLM provider: {other}"))),
        };
        if matches!(provider.as_str(), "deepseek" | "opencode-go") && supplied.is_some()
            && !trusted.is_some_and(|origin| origin.url == defaults.url)
        {
            return Err(Error::Value(format!("{provider} 后端需要使用官方地址 {}", defaults.url)));
        }
        let protocol = defaults.protocol;
        let bound = if supplied.is_some() {
            trusted.filter(|origin| origin.protocol == protocol)
        } else {
            Some(defaults)
        };
        let key = if key.is_empty() {
            bound
                .map(|origin| {
                    env_key(origin).ok_or_else(|| {
                        Error::Command(format!(
                            "未配置 LLM API Key，请设置 {} 或 FAI_LLM_API_KEY",
                            origin.keys[0]
                        ))
                    })
                })
                .transpose()?
                .unwrap_or_default()
        } else {
            key.to_string()
        };

        let mut endpoint = supplied.unwrap_or_else(|| Url::parse(defaults.url).unwrap());
        if !matches!(endpoint.scheme(), "http" | "https")
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
        {
            return Err(Error::Value(
                "agent.base_url 必须是 HTTP(S) 地址，密钥请单独配置".into(),
            ));
        }
        if endpoint.scheme() == "http" && !key.is_empty() && !is_loopback_host(&endpoint) {
            return Err(Error::Value(
                "携带 API Key 的远程 agent.base_url 必须使用 https://（仅 localhost / 127.0.0.0/8 / ::1 允许 http://）"
                    .into(),
            ));
        }
        let default_model = if endpoint.port() == Some(11434) {
            "qwen2.5:14b"
        } else {
            bound.unwrap_or(defaults).model
        };
        let model = if model.is_empty() {
            default_model
        } else {
            model
        }
        .to_string();
        let path = endpoint.path().trim_end_matches('/');
        let path = match protocol {
            Protocol::OpenAi if path.ends_with("/chat/completions") => path.into(),
            Protocol::OpenAi => format!("{path}/chat/completions"),
            Protocol::Anthropic if path.ends_with("/messages") => path.into(),
            Protocol::Anthropic if path.ends_with("/v1") => format!("{path}/messages"),
            Protocol::Anthropic => format!("{path}/v1/messages"),
            Protocol::Gemini => format!("{path}/models/{model}:generateContent"),
        };
        endpoint.set_path(&path);
        if !cfg.timeout_s.is_finite() || cfg.timeout_s <= 0.0 {
            return Err(Error::Value("无效的 agent.timeout_s".into()));
        }
        let timeout = Duration::try_from_secs_f64(cfg.timeout_s)
            .ok()
            .filter(|d| !d.is_zero() && *d <= Duration::from_secs(crate::core::config::MAX_DURATION_SECS))
            .ok_or_else(|| Error::Value("无效的 agent.timeout_s".into()))?;
        Ok(Self {
            protocol,
            endpoint,
            model,
            key,
            temperature: cfg.temperature,
            client: ureq::AgentBuilder::new()
                .redirects(0)
                .timeout(timeout)
                .build(),
            session: format!("{:032x}", rand::random::<u128>()),
        })
    }

    pub fn user(&self, text: &str) -> Json {
        if self.protocol == Protocol::Gemini {
            json!({"role":"user","parts":[{"text":text}]})
        } else {
            json!({"role":"user","content":text})
        }
    }

    pub fn results(&self, calls: &[ToolCall], values: Vec<Json>) -> Vec<Json> {
        let pairs = calls.iter().zip(values);
        match self.protocol {
            Protocol::OpenAi => pairs.map(|(call, value)| json!({
                "role":"tool", "tool_call_id":call.id, "name":call.name, "content":value.to_string()
            })).collect(),
            Protocol::Anthropic => vec![json!({"role":"user", "content":pairs.map(|(call, value)| json!({
                "type":"tool_result", "tool_use_id":call.id, "content":value.to_string()
            })).collect::<Vec<_>>()})],
            Protocol::Gemini => vec![json!({"role":"user", "parts":pairs.map(|(call, value)| {
                let value = if value.is_object() { value } else { json!({"result":value}) };
                let mut result = json!({"name":call.name, "response":value});
                if !call.id.is_empty() { result["id"] = json!(call.id); }
                json!({"functionResponse":result})
            }).collect::<Vec<_>>()})],
        }
    }

    /// Every OpenAI-compatible server gets the same body, except for what `gpt-6-luna` needs.
    fn openai_body(&self, system: &str, history: &[&Json], tools: &[Json], max_tokens: u64) -> Json {
        let head = json!({"role":"system","content":system});
        let messages: Vec<_> = std::iter::once(&head)
            .chain(history.iter().copied())
            .collect();
        let mut body = json!({"model":self.model,"messages":messages,"temperature":self.temperature,
            "tools":tools.iter().map(|t| json!({"type":"function","function":{
                "name":t["name"],"description":t["description"],"parameters":t["inputSchema"]
            }})).collect::<Vec<_>>(),"tool_choice":"auto"});
        if self.model == "gpt-6-luna" {
            // Its default effort is medium, but Chat Completions only accepts tools, and a custom
            // temperature, with reasoning off. `max_tokens` is deprecated for reasoning models.
            body["reasoning_effort"] = json!("none");
            body["max_completion_tokens"] = json!(max_tokens);
        } else {
            body["max_tokens"] = json!(max_tokens);
        }
        body
    }

    pub fn complete(
        &self,
        system: &str,
        history: &[&Json],
        tools: &[Json],
        max_tokens: u64,
    ) -> Result<Completion> {
        let history = self.replay(history);
        let history: &[&Json] = &history.iter().collect::<Vec<_>>();
        let mut request = self.client.post(self.endpoint.as_str());
        let payload = match self.protocol {
            Protocol::OpenAi => {
                if !self.key.is_empty() {
                    request = request.set("Authorization", &format!("Bearer {}", self.key));
                }
                if self.endpoint.host_str() == Some("opencode.ai") {
                    request = request
                        .set("User-Agent", concat!("factorio-ai-commander/", env!("CARGO_PKG_VERSION")))
                        .set("x-opencode-session", &self.session);
                }
                self.openai_body(system, history, tools, max_tokens)
            }
            Protocol::Anthropic => {
                if !self.key.is_empty() {
                    request = request.set("x-api-key", &self.key);
                }
                request = request.set("anthropic-version", "2023-06-01");
                self.anthropic_body(system, history, tools, max_tokens)
            }
            Protocol::Gemini => {
                if !self.key.is_empty() {
                    request = request.set("x-goog-api-key", &self.key);
                }
                json!({"systemInstruction":{"parts":[{"text":system}]},"contents":history,
                    "generationConfig":{"temperature":self.temperature,"maxOutputTokens":max_tokens},
                    "tools":[{"functionDeclarations":tools.iter().map(|t| json!({
                        "name":t["name"],"description":t["description"],"parametersJsonSchema":t["inputSchema"]
                    })).collect::<Vec<_>>() }]})
            }
        };
        let estimated_usage = payload.to_string().len() as u64 + max_tokens;
        let response = request.send_json(payload).map_err(|e| match e {
            ureq::Error::Status(code, _) => Error::Command(format!("LLM HTTP {code}")),
            ureq::Error::Transport(e) => Error::Named(
                TRANSPORT_ERROR.into(),
                format!("LLM 请求失败: {}", e.kind()),
            ),
        })?;
        if !(200..300).contains(&response.status()) {
            return Err(Error::Command(format!("LLM HTTP {}", response.status())));
        }
        let data = response.into_json()?;
        self.decode(data, estimated_usage)
    }

    /// Claude's thinking is only valid after the exact messages that preceded it, and the agent drops
    /// its oldest turns. Send thinking for the current turn only, which is never trimmed.
    fn replay(&self, history: &[&Json]) -> Vec<Json> {
        let mut messages: Vec<Json> = history.iter().map(|message| (*message).clone()).collect();
        // OpenRouter serves Claude over the OpenAI protocol. Other models there keep their reasoning.
        let claude = match self.protocol {
            Protocol::Anthropic => true,
            Protocol::OpenAi => self.model.to_ascii_lowercase().contains("claude"),
            Protocol::Gemini => false,
        };
        if !claude {
            return messages;
        }
        // Tool results are either not user messages, or their content is not a plain string.
        let turn = messages
            .iter()
            .rposition(|m| m["role"] == "user" && m["content"].is_string())
            .unwrap_or(0);
        for message in messages[..turn].iter_mut().filter_map(Json::as_object_mut) {
            message.remove("reasoning");
            message.remove("reasoning_details");
            if let Some(blocks) = message.get_mut("content").and_then(Json::as_array_mut) {
                blocks.retain(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")));
            }
        }
        messages
    }

    /// Claude 4.7 and later reject sampling parameters, so `agent.temperature` is not sent.
    fn anthropic_body(&self, system: &str, history: &[&Json], tools: &[Json], max_tokens: u64) -> Json {
        json!({"model":self.model,"system":system,"messages":history,"max_tokens":max_tokens,
            "tools":tools.iter().map(|t| json!({"name":t["name"],"description":t["description"],"input_schema":t["inputSchema"]})).collect::<Vec<_>>()})
    }

    fn decode(&self, data: Json, estimate: u64) -> Result<Completion> {
        let number = |value: &Json| value.as_u64().unwrap_or(0);
        let mut calls = Vec::new();
        let mut text = Vec::new();
        let (message, usage) = match self.protocol {
            Protocol::OpenAi => {
                let message = &data["choices"][0]["message"];
                if let Some(s) = message["content"].as_str() {
                    text.push(s);
                }
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    let args = &call["function"]["arguments"];
                    let args = match args.as_str() {
                        Some(s) => serde_json::from_str(s).unwrap_or(Json::Null),
                        None => args.clone(),
                    };
                    calls.push(ToolCall {
                        id: call["id"].as_str().unwrap_or("").into(),
                        name: call["function"]["name"].as_str().unwrap_or("").into(),
                        args,
                    });
                }
                let usage = &data["usage"];
                (
                    message.clone(),
                    usage["total_tokens"].as_u64().unwrap_or_else(|| {
                        number(&usage["prompt_tokens"]) + number(&usage["completion_tokens"])
                    }),
                )
            }
            Protocol::Anthropic => {
                let blocks = &data["content"];
                if data["stop_reason"] == "refusal" {
                    let category = data["stop_details"]["category"].as_str().unwrap_or("未注明类别");
                    return Err(Error::Command(format!("模型拒绝了本次请求（{category}）")));
                }
                for block in blocks.as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => {
                            if let Some(s) = block["text"].as_str() {
                                text.push(s);
                            }
                        }
                        Some("tool_use") => calls.push(ToolCall {
                            id: block["id"].as_str().unwrap_or("").into(),
                            name: block["name"].as_str().unwrap_or("").into(),
                            args: block["input"].clone(),
                        }),
                        _ => {}
                    }
                }
                // Thinking counts toward max_tokens. A reply cut off there can hold only thinking or a
                // partial tool call: run nothing, but still return its usage for the token budgets.
                let last = blocks.as_array().and_then(|blocks| blocks.last());
                let content = if data["stop_reason"] == "max_tokens" && last.is_none_or(|b| b["type"] != "text") {
                    calls.clear();
                    text.push("模型输出达到 token 上限，本轮已中断。可调大 agent.max_tokens。");
                    json!([{"type":"text","text":text.join("\n").trim()}])
                } else {
                    blocks.clone()
                };
                let usage = &data["usage"];
                (
                    json!({"role":"assistant","content":content}),
                    [
                        "input_tokens",
                        "output_tokens",
                        "cache_read_input_tokens",
                        "cache_creation_input_tokens",
                    ]
                    .iter()
                    .map(|key| number(&usage[*key]))
                    .sum(),
                )
            }
            Protocol::Gemini => {
                let message = &data["candidates"][0]["content"];
                for part in message["parts"].as_array().into_iter().flatten() {
                    if let Some(call) = part.get("functionCall") {
                        calls.push(ToolCall {
                            id: call["id"].as_str().unwrap_or("").into(),
                            name: call["name"].as_str().unwrap_or("").into(),
                            args: call.get("args").cloned().unwrap_or_else(|| json!({})),
                        });
                    } else if part["thought"] != true {
                        if let Some(s) = part["text"].as_str() {
                            text.push(s);
                        }
                    }
                }
                (
                    message.clone(),
                    number(&data["usageMetadata"]["totalTokenCount"]),
                )
            }
        };
        if text.is_empty() && calls.is_empty() {
            return Err(Error::Command("LLM 没有返回文本或工具调用".into()));
        }
        Ok(Completion {
            message,
            text: text.join("\n").trim().into(),
            calls,
            usage: if usage == 0 { estimate } else { usage },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    fn keyed(provider: &str, base_url: &str) -> Provider {
        let settings = AgentSettings {
            provider: provider.into(),
            base_url: base_url.into(),
            api_key: "fixture".into(),
            ..Default::default()
        };
        Provider::new(&settings, |_| None).unwrap()
    }

    #[test]
    fn built_in_defaults_are_not_retired_models() {
        for (provider, base_url, model) in [
            ("anthropic", "", "claude-sonnet-5-6"),
            ("gemini", "", "gemini-3.8-flash"),
            ("auto", "https://openrouter.ai/api/v1", "anthropic/claude-sonnet-5.6"),
        ] {
            assert_eq!(keyed(provider, base_url).model, model);
        }
        assert!(keyed("gemini", "").endpoint.path().ends_with("/models/gemini-3.8-flash:generateContent"));
    }

    #[test]
    fn anthropic_body_has_only_accepted_parameters() {
        let provider = keyed("anthropic", "");
        let prompt = provider.user("hi");
        let tools = [json!({"name":"t","description":"d","inputSchema":{"type":"object"}})];
        assert_eq!(
            provider.anthropic_body("sys", &[&prompt], &tools, 512),
            json!({"model":"claude-sonnet-5-6","system":"sys","max_tokens":512,
                "messages":[{"role":"user","content":"hi"}],
                "tools":[{"name":"t","description":"d","input_schema":{"type":"object"}}]})
        );
    }

    #[test]
    fn anthropic_replays_thinking_unchanged_within_the_current_turn_only() {
        let provider = keyed("anthropic", "");
        let round = |id: &str| {
            let content = json!([
                {"type":"thinking","thinking":"","signature":format!("sig-{id}")},
                {"type":"tool_use","id":id,"name":"t","input":{}}
            ]);
            let reply = provider
                .decode(json!({"stop_reason":"tool_use","content":content,"usage":{"output_tokens":3}}), 0)
                .unwrap();
            assert_eq!(reply.message["content"], content);
            let results = provider.results(&reply.calls, vec![json!({"ok":true})]);
            [reply.message, results[0].clone()]
        };
        let (first, second) = (provider.user("first"), provider.user("second"));
        let (old, new) = (round("old"), round("new"));
        let history = [&first, &old[0], &old[1], &second, &new[0], &new[1]];
        let sent = provider.replay(&history);
        assert_eq!(sent[1]["content"], json!([{"type":"tool_use","id":"old","name":"t","input":{}}]));
        for i in [0, 2, 3, 4, 5] {
            assert_eq!(&sent[i], history[i]);
        }
    }

    /// Sends one request to a local OpenAI-compatible server and returns the messages it received.
    fn messages_sent(model: &str, history: &[&Json]) -> Vec<Json> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let settings = AgentSettings {
            provider: "openai".into(),
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            model: model.into(),
            ..Default::default()
        };
        let server = std::thread::spawn(move || {
            let mut stream = BufReader::new(listener.accept().unwrap().0);
            let mut length = 0;
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            let reply = json!({"choices":[{"message":{"role":"assistant","content":"ok"}}]}).to_string();
            write!(
                stream.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.len(),
                reply
            )
            .unwrap();
            serde_json::from_slice::<Json>(&body).unwrap()
        });
        let provider = Provider::new(&settings, |_| None).unwrap();
        assert_eq!(provider.complete("sys", history, &[], 512).unwrap().text, "ok");
        server.join().unwrap()["messages"].as_array().unwrap().clone()
    }

    #[test]
    fn claude_over_openrouter_gets_reasoning_from_the_current_turn_only() {
        let round = |id: &str| {
            let calls = json!([{"id":id,"type":"function","function":{"name":"t","arguments":"{}"}}]);
            [
                json!({"role":"assistant","content":null,"tool_calls":calls,"reasoning":"why",
                    "reasoning_details":[{"type":"reasoning.text","text":"why","signature":format!("sig-{id}")}]}),
                json!({"role":"tool","tool_call_id":id,"name":"t","content":"{}"}),
            ]
        };
        let (first, second) = (json!({"role":"user","content":"first"}), json!({"role":"user","content":"second"}));
        let (old, new) = (round("old"), round("new"));
        let history = [&first, &old[0], &old[1], &second, &new[0], &new[1]];

        // The system prompt comes first.
        let sent = messages_sent("anthropic/claude-sonnet-5.6", &history);
        assert_eq!(sent[2], json!({"role":"assistant","content":null,"tool_calls":old[0]["tool_calls"]}));
        for i in [0, 2, 3, 4, 5] {
            assert_eq!(&sent[i + 1], history[i]);
        }

        let sent = messages_sent("deepseek/deepseek-v4", &history);
        assert_eq!(sent[1..].iter().collect::<Vec<_>>(), history);
    }

    #[test]
    fn anthropic_refusal_and_cut_off_replies_run_no_tools() {
        let provider = keyed("anthropic", "");
        let call = json!({"type":"tool_use","id":"a","name":"t","input":{}});
        let refusal = json!({"stop_reason":"refusal","stop_details":{"category":"cyber"},"content":[call]});
        assert!(provider.decode(refusal, 0).err().unwrap().to_string().contains("cyber"));

        let thinking = json!({"type":"thinking","thinking":"","signature":"s"});
        for content in [json!([thinking]), json!([thinking, call])] {
            let cut = json!({"stop_reason":"max_tokens","content":content,"usage":{"output_tokens":9}});
            let reply = provider.decode(cut, 0).unwrap();
            assert!(reply.calls.is_empty());
            assert!(reply.text.contains("agent.max_tokens"));
            assert_eq!(reply.message["content"], json!([{"type":"text","text":reply.text}]));
            assert_eq!(reply.usage, 9);
        }

        let partial = json!({"stop_reason":"max_tokens","content":[{"type":"text","text":"half"}]});
        assert_eq!(provider.decode(partial, 0).unwrap().text, "half");
    }

    #[test]
    fn deepseek_selects_its_official_model_and_credential_even_with_other_keys() {
        let mut settings = AgentSettings { provider: "deepseek".into(), ..Default::default() };
        let env = |name: &str| match name {
            "DEEPSEEK_API_KEY" => Some("fixture-deepseek".into()),
            "OPENAI_API_KEY" => Some("fixture-openai".into()),
            _ => None,
        };
        let provider = Provider::new(&settings, env).unwrap();
        assert_eq!(provider.endpoint.as_str(), "https://api.deepseek.com/chat/completions");
        assert_eq!(provider.model, "deepseek-flash");
        assert_eq!(provider.key, "fixture-deepseek");

        settings.base_url = "https://api.deepseek.com/v1".into();
        let provider = Provider::new(&settings, env).unwrap();
        assert_eq!(provider.endpoint.as_str(), "https://api.deepseek.com/v1/chat/completions");

        settings.base_url = "https://api.openai.com/v1".into();
        assert!(Provider::new(&settings, env).is_err());
    }

    fn openai_body(provider: &str, base_url: &str, model: &str) -> Json {
        let settings = AgentSettings {
            provider: provider.into(),
            base_url: base_url.into(),
            model: model.into(),
            api_key: "fixture".into(),
            ..Default::default()
        };
        let provider = Provider::new(&settings, |_| None).unwrap();
        let prompt = provider.user("hi");
        let tools = [json!({"name":"t","description":"d","inputSchema":{"type":"object"}})];
        provider.openai_body("sys", &[&prompt], &tools, 512)
    }

    #[test]
    fn default_openai_model_gets_only_parameters_it_accepts_with_tools() {
        assert_eq!(
            openai_body("openai", "", ""),
            json!({"model":"gpt-6-luna","temperature":0.2,"max_completion_tokens":512,"reasoning_effort":"none",
                "messages":[{"role":"system","content":"sys"},{"role":"user","content":"hi"}],
                "tools":[{"type":"function","function":{"name":"t","description":"d","parameters":{"type":"object"}}}],
                "tool_choice":"auto"})
        );
    }

    #[test]
    fn other_openai_compatible_models_keep_the_shared_body() {
        for (provider, base_url, model) in [
            ("deepseek", "", ""),
            ("opencode-go", "", ""),
            ("auto", "https://openrouter.ai/api/v1", ""),
            ("openai", "http://localhost:11434/v1", ""),
            ("openai", "http://localhost:8000/v1", "served-model"),
            ("openai", "", "gpt-4.1"),
        ] {
            let body = openai_body(provider, base_url, model);
            assert_eq!(
                body,
                json!({"model":body["model"],"temperature":0.2,"max_tokens":512,
                    "messages":[{"role":"system","content":"sys"},{"role":"user","content":"hi"}],
                    "tools":[{"type":"function","function":{"name":"t","description":"d","parameters":{"type":"object"}}}],
                    "tool_choice":"auto"}),
                "{provider} {base_url} {model}"
            );
        }
    }

    #[test]
    fn opencode_go_uses_the_go_chat_endpoint_and_its_own_credential() {
        let settings = AgentSettings { provider: "opencode-go".into(), ..Default::default() };
        let provider = Provider::new(&settings, |name| match name {
            "OPENCODE_API_KEY" => Some("fixture-go".into()),
            "DEEPSEEK_API_KEY" => Some("fixture-deepseek".into()),
            _ => None,
        }).unwrap();
        assert_eq!(provider.endpoint.as_str(), "https://opencode.ai/inference/go/openai/v1/chat/completions");
        assert_eq!(provider.model, "deepseek-v4.1-flash");
        assert_eq!(provider.key, "fixture-go");
    }

    #[test]
    fn rejects_remote_plaintext_http_when_api_key_is_set_but_allows_loopback_and_keyless() {
        for remote in [
            "http://example.com/v1",
            "http://192.168.1.50:8000/v1",
            "http://[2001:db8::1]:8000/v1",
        ] {
            let keyed = AgentSettings {
                provider: "openai".into(),
                base_url: remote.into(),
                api_key: "secret-key".into(),
                ..Default::default()
            };
            let err = Provider::new(&keyed, |_| None).err().unwrap().to_string();
            assert!(
                err.contains("https://"),
                "expected https guidance for {remote}, got: {err}"
            );

            // Keyless remote HTTP remains allowed.
            let keyless = AgentSettings {
                provider: "openai".into(),
                base_url: remote.into(),
                api_key: String::new(),
                ..Default::default()
            };
            assert!(Provider::new(&keyless, |_| None).is_ok());
        }

        // Loopback HTTP with a key is allowed.
        for loopback in [
            "http://localhost:11434/v1",
            "http://127.0.0.1:8080/v1",
            "http://127.0.1.2:8080/v1",
            "http://[::1]:8080/v1",
        ] {
            let keyed = AgentSettings {
                provider: "openai".into(),
                base_url: loopback.into(),
                api_key: "local-token".into(),
                ..Default::default()
            };
            assert!(
                Provider::new(&keyed, |_| None).is_ok(),
                "loopback keyed http should be allowed for {loopback}"
            );
        }

        // Remote HTTPS with a key is allowed.
        let https = AgentSettings {
            provider: "openai".into(),
            base_url: "https://api.example.com/v1".into(),
            api_key: "remote-token".into(),
            ..Default::default()
        };
        assert!(Provider::new(&https, |_| None).is_ok());
    }

    #[test]
    fn rejects_non_positive_or_overflowing_agent_timeout() {
        for bad in [0.0, 1e-12, -1.0, f64::NAN, f64::INFINITY, 1e10, 1e30] {
            let settings = AgentSettings {
                provider: "openai".into(),
                base_url: "http://127.0.0.1:11434/v1".into(),
                timeout_s: bad,
                ..Default::default()
            };
            assert!(
                Provider::new(&settings, |_| None).is_err(),
                "expected timeout error for {bad}"
            );
        }
    }
}
