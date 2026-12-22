use super::{
    mcp,
    provider::{Provider, TRANSPORT_ERROR},
    tasks::{self, Tasks},
};
use crate::core::{
    argparse::{Args, Outcome, Parser},
    config::AgentSettings,
    load_settings, Error, Json, Result,
};
use crate::execution::Runtime;
use crate::rules::surface_ctx::state_root_from_file;
use crate::world::store::lock_file;
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PROMPT: &str = concat!(
    "根据本次提供的工具和参数枚举操作。\n",
    include_str!("../../assets/agent_prompt.txt"),
    "\n本 Rust 常驻 Agent 的施工规则优先：单工程师等待本产线实体完工时，普通新施工排队；",
    "有空闲的另一名工程师或玩家明确插队时才可并行。当前步骤完工先续原计划。",
    "execute_plan 的 left 非空、或任务状态 partial，都表示产线未完工；先核对等科研、缺料或步数限制，",
    "不要把局部完工报成整条产线完成，也不要另开同产物的计划。\n",
    "规划的 rate 是设计值。用游戏产出、消耗和研究进度验收，产线完工不表示实验室已接通。",
    "需要从多种科技包供给研究时，优先用 plan_factory 的 research 目标并实接实验室。",
    "核对计划回报的 district。明确要在某工业区新建时先切换，并设 reuse=false。\n",
    "\n【太空时代最短通关里程碑与硬规则】\n",
    "1. 最短通关里程碑（按依赖推进，不偏航、不超建；每种科技包稳定 0.5–1 瓶/秒即足够通关）：\n",
    "   红绿瓶 → 蓝瓶（炼油/塑料/硫/红板/chemical-science-pack） → 施工机器人（construction-robotics，远航平台受损自修必需） → 火箭发射井与首发太空平台（rocket-silo + space-platform） → 太空瓶（space-science-pack，小行星收集器虚影触发） → Vulcanus（冶金瓶）/ Fulgora（电磁瓶）/ Gleba（农业瓶） → Aquilo（低温瓶 + fusion-reactor + railgun） → 通关科技 stellar-discovery-solar-system-edge 并从 Aquilo 飞抵太阳系边缘（solar-system-edge）。\n",
    "2. 先查研究瓶颈、再做规划（硬规则）：\n",
    "   规划任何科技包或实验室前，必须先查看 world_observe(scope=\"dashboard\") 的 research_bottleneck 或调用 world_observe(scope=\"research_bottleneck\")，确认当前研究进度、所需科技包、实时产能/消耗、按缺料分组的空转实验室数、bottleneck_pack 与 deficit_per_s。\n",
    "   研究卡在某瓶颈科技包时，优先补齐该瓶颈科技包的产线或配送（跨区接带 / supply_ports）；严禁继续扩建已经富余的其他科技包，严禁在瓶颈未解决前盲目堆建更多空转实验室（工具护栏也会拦截，仅在确有充分理由时才显式传 spec.force=true）。\n",
    "   遇到触发式科技（is_trigger_tech=true，无需科技包）时，不要堆实验室，改用对应游戏动作或 satisfy_research_trigger 解锁。\n",
    "3. 无敌人不建防线（硬规则）：\n",
    "   在无敌人模式或和平模式（或当前表面敌方基地/单位为 0 且敌人扩张/进化关闭）的局中，严禁在 Nauvis/Gleba/Vulcanus 规划或修建陆地防线、炮塔墙或补弹任务，直接跳过防御全力推进科研与基建（Fulgora 避雷、Aquilo 保温、太空平台小行星炮塔属于环境/航线防护，照常按需规划）。\n",
);
const MAX_TOOL_RESULT_CHARS: usize = 9000;
const MAX_CHAT_REPLY_CHARS: usize = 800;
const MAX_PLAYER_GOALS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatDelivery {
    Sent,
    /// The game did not print it, so it may be sent again.
    Skipped,
    /// The command went out but no usable reply came back.
    Uncertain,
}

pub fn parser(program: &str) -> Parser {
    let mut p = Parser::new(program, "异星工厂自然语言 Agent");
    p.value("--config", "配置文件")
        .value_full(
            "--provider",
            None,
            "模型后端",
            None,
            false,
            &["auto", "deepseek", "opencode-go", "openai", "anthropic", "gemini"],
            None,
        )
        .value("--model", "模型")
        .value("--base-url", "兼容接口地址")
        .value("--api-key", "模型接口密钥")
        .value_full(
            "--max-rounds",
            None,
            "每轮最多工具调用轮次",
            None,
            true,
            &[],
            None,
        )
        .flag("--chat-only", None, "只响应玩家聊天和后台任务结果")
        .flag("--no-greeting", None, "省略上线消息")
        .flag("--verbose", Some("-v"), "输出调试日志")
        .value("--once", "执行一条终端指令")
        .flag("--repl", None, "终端对话")
        .mutex_last(2)
        .flag("--managed", None, "供启动器使用，在标准输入关闭后停止");
    p
}

pub fn main_with(argv: &[String]) -> i32 {
    match parser("fai-agent").parse(argv) {
        Outcome::Ok(args) => run(&args),
        Outcome::Exit(code) => code,
    }
}

pub fn run(args: &Args) -> i32 {
    match start(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("fai-agent: {err}");
            1
        }
    }
}

fn start(args: &Args) -> Result<()> {
    let mut settings = load_settings(args.get("config").map(Path::new), None)?;
    let cfg = &mut settings.agent;
    if args
        .get("base_url")
        .is_some_and(|url| url.trim_end_matches('/') != cfg.base_url.trim_end_matches('/'))
    {
        cfg.api_key.clear();
    }
    for (key, dest) in [
        ("provider", &mut cfg.provider),
        ("model", &mut cfg.model),
        ("base_url", &mut cfg.base_url),
        ("api_key", &mut cfg.api_key),
    ] {
        if let Some(value) = args.get(key) {
            *dest = value.into();
        }
    }
    if let Some(rounds) = args.int("max_rounds") {
        if !(1..=40).contains(&rounds) {
            return Err(Error::Value("--max-rounds 必须在 1 至 40 之间".into()));
        }
        cfg.max_tool_rounds = rounds;
    }
    cfg.chat_only |= args.flag("chat_only");
    cfg.announce_online &= !args.flag("no_greeting");
    if args.flag("verbose") {
        crate::core::logging::set_level(10);
    }
    let provider = Provider::new(cfg, |name| std::env::var(name).ok())?;
    let transcript = std::env::var_os("FAI_AGENT_TRANSCRIPT")
        .filter(|path| !path.is_empty())
        .and_then(
            |path| match OpenOptions::new().create(true).append(true).open(path) {
                Ok(file) => Some(file),
                Err(err) => {
                    eprintln!("fai-agent: 无法打开对话记录：{err}");
                    None
                }
            },
        );
    let daemon = args.get("once").is_none() && !args.flag("repl");
    if args.flag("managed") && !daemon {
        return Err(Error::Value("--managed 需要使用常驻模式".into()));
    }
    let mut session = Session {
        provider,
        cfg: cfg.clone(),
        tools: mcp::tool_catalog(),
        turns: VecDeque::new(),
        usage: 0,
        last_chat: String::new(),
        daily_file: state_root_from_file(&settings.state_file).join("agent-usage.json"),
        transcript,
        turn_number: 0,
        player_goals: VecDeque::new(),
        stop: Arc::new(AtomicBool::new(false)),
    };
    let rt = Arc::new(Runtime::create(settings, daemon));
    if let Some(prompt) = args.get("once") {
        println!("{}", session.turn(&rt, None, prompt)?);
    } else if daemon {
        let worker = Tasks::start(rt.clone());
        if args.flag("managed") {
            rt.logistics.bridge().call("ping", json!({}))?;
            let signal = session.stop.clone();
            std::thread::spawn(move || {
                let _ = io::stdin().lock().read(&mut [0u8; 1]);
                signal.store(true, Ordering::Release);
            });
            println!("FAI_AGENT_READY");
            io::stdout().flush()?;
        }
        session.daemon(&rt, &worker);
    } else {
        print!("> ");
        io::stdout().flush()?;
        for line in io::stdin().lock().lines() {
            let line = line?;
            if matches!(line.trim(), "/quit" | "exit" | "quit") {
                break;
            }
            if !line.trim().is_empty() {
                match session.turn(&rt, None, &line) {
                    Ok(text) => println!("{text}"),
                    Err(err) => eprintln!("{err}"),
                }
            }
            print!("> ");
            io::stdout().flush()?;
        }
    }
    Ok(())
}

struct Session {
    provider: Provider,
    cfg: AgentSettings,
    tools: Vec<Json>,
    turns: VecDeque<Vec<Json>>,
    usage: u64,
    daily_file: PathBuf,
    last_chat: String,
    transcript: Option<File>,
    turn_number: u64,
    player_goals: VecDeque<String>,
    stop: Arc<AtomicBool>,
}

impl Session {
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn record(&mut self, kind: &str, fields: Json) {
        let Some(file) = &mut self.transcript else {
            return;
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let mut event =
            json!({"ts_unix_ms":now.as_millis() as u64,"turn":self.turn_number,"kind":kind});
        if let Json::Object(fields) = fields {
            event.as_object_mut().unwrap().extend(fields);
        }
        let mut line = event.to_string();
        line.push('\n');
        if let Err(err) = file.write_all(line.as_bytes()) {
            eprintln!("fai-agent: 无法写入对话记录：{err}");
        }
    }

    fn turn(&mut self, rt: &Runtime, tasks: Option<&Tasks>, prompt: &str) -> Result<String> {
        self.turn_number += 1;
        let start_usage = self.usage;
        let history_len = self.turns.iter().map(Vec::len).sum::<usize>() + 1;
        self.record("prompt", json!({"text":prompt,"history_len":history_len}));
        let mut turn = vec![self.provider.user(prompt)];
        let mut answer = self.converse(rt, tasks, &mut turn);
        if self.stopping() {
            self.record("turn_ended", json!({"reason":"shutdown"}));
            return Ok(String::new());
        }
        // A failed HTTP call leaves a well-formed completed tool round in the previous turn.
        if turn.len() > 1 {
            self.turns.push_back(turn);
            while self.turns.len() > 1
                && self.turns.iter().map(Vec::len).sum::<usize>()
                    > self.cfg.max_history_messages as usize
            {
                self.turns.pop_front();
            }
        }
        if let Ok(text) = &mut answer {
            *text = text.trim().into();
            self.record(
                "reply",
                json!({"text":text,"session_tokens":self.usage,
                "usage":{"total_tokens":self.usage - start_usage}}),
            );
        }
        answer
    }

    fn converse(
        &mut self,
        rt: &Runtime,
        runner: Option<&Tasks>,
        turn: &mut Vec<Json>,
    ) -> Result<String> {
        let mut task_polls = 0;
        let mut sent_chat = false;
        let mut uncertain_chat = false;
        for round in 1..=self.cfg.max_tool_rounds {
            if self.stopping() {
                return Ok(String::new());
            }
            let day = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                / 86_400;
            let _daily_lock = (self.cfg.max_daily_tokens != 0)
                .then(|| lock_file(&self.daily_file))
                .transpose()?;
            let daily = if _daily_lock.is_some() {
                match std::fs::read(&self.daily_file) {
                    Ok(bytes) => {
                        let (saved_day, count): (u64, u64) = serde_json::from_slice(&bytes)?;
                        if saved_day == day {
                            count
                        } else {
                            0
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => 0,
                    Err(err) => return Err(err.into()),
                }
            } else {
                0
            };
            let remaining = [
                (self.cfg.max_session_tokens, self.usage),
                (self.cfg.max_daily_tokens, daily),
            ]
            .into_iter()
            .filter(|(limit, _)| *limit != 0)
            .map(|(limit, used)| limit.saturating_sub(used))
            .min()
            .unwrap_or(u64::MAX);
            if remaining == 0 {
                return Err(Error::Command("Agent 已达到配置的 token 用量上限".into()));
            }

            let started = Instant::now();
            let mut can_retry = runner.is_some();
            let reply = loop {
                if self.stopping() {
                    return Ok(String::new());
                }
                let history: Vec<_> = self.turns.iter().flatten().chain(turn.iter()).collect();
                let reply = self.provider.complete(
                    PROMPT,
                    &history,
                    &self.tools,
                    remaining.min(self.cfg.max_tokens as u64),
                );
                match reply {
                    Err(err) if can_retry && err.is_named(TRANSPORT_ERROR) && !self.stopping() => {
                        can_retry = false;
                        self.record("llm_retry", json!({"round":round,"error":err.to_string()}));
                        std::thread::sleep(Duration::from_secs(2));
                    }
                    reply => break reply,
                }
            };
            let reply = match reply {
                Ok(reply) => reply,
                Err(err) => {
                    self.record("llm_error", json!({"round":round,"secs":started.elapsed().as_secs_f64(),"error":err.to_string()}));
                    return Err(err);
                }
            };
            let calls: Vec<_> = reply
                .calls
                .iter()
                .map(|call| json!({"name":call.name,"args":call.args}))
                .collect();
            self.record(
                "llm",
                json!({"round":round,"secs":started.elapsed().as_secs_f64(),
                "text":reply.text,"usage":{"total_tokens":reply.usage},"tool_calls":calls}),
            );
            self.usage += reply.usage;
            if _daily_lock.is_some() {
                crate::core::utils::atomic_write_text(
                    &self.daily_file,
                    &json!([day, daily + reply.usage]).to_string(),
                )?;
            }
            drop(_daily_lock);
            if self.stopping() {
                return Ok(String::new());
            }
            turn.push(reply.message);
            if reply.calls.is_empty() {
                if runner.is_some() && !sent_chat && !uncertain_chat {
                    self.chat(rt, &reply.text);
                }
                return Ok(reply.text);
            }
            let mut results = Vec::with_capacity(reply.calls.len());
            for call in &reply.calls {
                if self.stopping() {
                    return Ok(String::new());
                }
                let started = Instant::now();
                let value = if call.name == "chat_player" {
                    if sent_chat {
                        json!({"sent":false,"note":"本轮已回复玩家"})
                    } else if uncertain_chat {
                        json!({"sent":false,"note":"本轮消息发送结果不确定，避免重复回复玩家"})
                    } else {
                        let (value, delivery) =
                            self.send_chat(rt, call.args["message"].as_str().unwrap_or(""));
                        match delivery {
                            ChatDelivery::Sent => {
                                sent_chat = true;
                            }
                            ChatDelivery::Skipped => {}
                            ChatDelivery::Uncertain => {
                                uncertain_chat = true;
                            }
                        }
                        value
                    }
                } else if let Some(tasks) = runner {
                    let poll = call.name == "world_events" && call.args["action"] == "tasks" && tasks.busy();
                    if poll {
                        task_polls += 1;
                    }
                    if poll && task_polls >= 2 {
                        json!({"note":"后台任务结束后会主动发送事件"})
                    } else {
                        tasks.dispatch(&call.name, &call.args)
                    }
                } else {
                    tasks::call(rt, &call.name, &call.args)
                };
                let encoded = value.to_string();
                self.record("tool", json!({"round":round,"name":call.name,"args":call.args,
                    "secs":started.elapsed().as_secs_f64(),"result":encoded}));
                results.push(if encoded.len() > MAX_TOOL_RESULT_CHARS {
                    json!({"truncated":true,"preview":encoded.chars().take(MAX_TOOL_RESULT_CHARS).collect::<String>()})
                } else { value });
            }
            turn.extend(self.provider.results(&reply.calls, results));
            if task_polls > 2 {
                self.record(
                    "turn_ended",
                    json!({"reason":"task_polling","polls":task_polls}),
                );
                return Ok("后台施工进行中，结束后继续。".into());
            }
        }
        Ok("本轮已达到工具调用上限。".into())
    }

    fn chat(&mut self, rt: &Runtime, text: &str) {
        let text = text.trim();
        if !matches!(text, "" | "无" | "无需动作" | "无需处理" | "none" | "None") {
            let _ = self.send_chat(rt, text);
        }
    }

    fn send_chat(&mut self, rt: &Runtime, text: &str) -> (Json, ChatDelivery) {
        let mut chars = text.trim().chars();
        let mut message: String = chars.by_ref().take(MAX_CHAT_REPLY_CHARS - 1).collect();
        if let Some(last) = chars.next() {
            message.push(if chars.next().is_some() { '…' } else { last });
        }
        if message.is_empty() {
            self.record("chat_skipped", json!({"reason":"empty"}));
            return (json!({"sent":false,"note":"消息为空"}), ChatDelivery::Skipped);
        }
        if similar_chat(&message, &self.last_chat) {
            self.record("chat_skipped", json!({"reason":"duplicate","text":message}));
            return (
                json!({"sent":false,"note":"上一条游戏内消息已包含相同进展"}),
                ChatDelivery::Skipped,
            );
        }
        match tasks::try_call(rt, "chat_player", &json!({"message":message})) {
            Ok(result) if result["sent"] == true => {
                self.last_chat = message;
                (result, ChatDelivery::Sent)
            }
            Ok(result) if result.get("sent") == Some(&Json::Bool(false)) => {
                (result, ChatDelivery::Skipped)
            }
            Ok(result) => {
                self.last_chat = message;
                (result, ChatDelivery::Uncertain)
            }
            Err(err) => {
                let unsent = match &err {
                    Error::Command(_) | Error::Value(_) | Error::Key(_) | Error::Type(_) => true,
                    Error::RconConnect(_) | Error::RconAuth(_) => true,
                    // The mod itself answered that the command failed.
                    Error::Bridge { cmd, .. } => cmd == "chat_reply",
                    _ => false,
                };
                let delivery = if unsent {
                    ChatDelivery::Skipped
                } else {
                    self.last_chat = message;
                    ChatDelivery::Uncertain
                };
                (super::tools::error(err), delivery)
            }
        }
    }

    fn daemon(&mut self, rt: &Runtime, tasks: &Tasks) {
        if self.cfg.announce_online {
            self.chat(rt, "自然语言 AI 队友已上线，输入 @ai <指令> 呼叫。");
        }
        let mut low_ammo = HashMap::new();
        let ammo_cooldown = rt.watcher.s.type_cooldown_s.get("turret_low_ammo").copied().unwrap_or(120.0);
        while !self.stopping() {
            if !rt.watcher.wake.wait(1.0) {
                continue;
            }
            if self.stopping() {
                break;
            }
            let batch = rt.watcher.take(30, &[]);
            let mut events = batch["events"].as_array().cloned().unwrap_or_default();
            let research = events
                .iter()
                .any(|event| event["type"] == "research_finished");
            if research {
                let ready = rt
                    .logistics
                    .with_snap(|snap| {
                        snap.plans
                            .values()
                            .filter(|p| p.status != "abandoned"
                                && p.plan.steps.iter().any(|s| s.status == "waiting_research"))
                            .map(|p| p.plan_id.clone())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                for plan in ready {
                    if self.stopping() {
                        return;
                    }
                    tasks.dispatch(
                        "execute_plan",
                        &json!({"plan_id":plan,"options":{"action":"run"}}),
                    );
                }
            }
            let busy = tasks.busy();
            events.retain(|event| {
                let kind = event["type"].as_str().unwrap_or("");
                if busy
                    && matches!(
                        kind,
                        "agent_idle"
                            | "agent_task_done"
                            | "agent_task_failed"
                            | "agent_missing"
                            | "job_done"
                            | "job_blocked"
                            | "job_still_blocked"
                            | "research_idle"
                    )
                {
                    return false;
                }
                if kind == "player_chat" {
                    self.cfg.allowed_players.is_empty()
                        || event["player"].as_str().is_some_and(|name| {
                            self.cfg.allowed_players.iter().any(|player| player == name)
                        })
                } else {
                    (!self.cfg.chat_only || kind.starts_with("task_"))
                        && forward_ammo_alert(&mut low_ammo, event, Instant::now(), ammo_cooldown)
                }
            });
            if events.is_empty() || self.stopping() {
                continue;
            }
            for event in &events {
                if event["type"] == "player_chat" {
                    if let Some(goal) = event["text"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.player_goals
                            .push_back(goal.chars().take(300).collect());
                        if self.player_goals.len() > MAX_PLAYER_GOALS {
                            self.player_goals.pop_front();
                        }
                    }
                } else if event["type"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("task_"))
                {
                    self.record("task", event.clone());
                }
            }
            let dashboard = tasks::call(rt, "world_observe", &json!({}));
            let last_goals: Vec<_> = self.player_goals.iter().collect();
            let prompt = format!(
                "游戏事件：{}\n玩家最近的指令：{}\n工厂状态：{dashboard}",
                json!(events),
                json!(last_goals)
            );
            if let Err(err) = self.turn(rt, Some(tasks), &prompt) {
                eprintln!("fai-agent: {err}");
                if events.iter().any(|event| event["type"] == "player_chat") {
                    self.chat(rt, &err.to_string());
                }
            }
        }
    }
}

fn forward_ammo_alert(
    previous: &mut HashMap<String, ((u64, u64), Instant)>,
    event: &Json,
    now: Instant,
    cooldown_s: f64,
) -> bool {
    if event["type"] != "turret_low_ammo" {
        return true;
    }
    let surface = event["surface"].as_str().unwrap_or("nauvis");
    let counts = (event["low"].as_u64().unwrap_or(0), event["empty"].as_u64().unwrap_or(0));
    if previous.get(surface).is_some_and(|(last_counts, sent)| {
        *last_counts == counts && now.saturating_duration_since(*sent).as_secs_f64() < cooldown_s
    }) {
        return false;
    }
    previous.insert(surface.to_owned(), (counts, now));
    true
}

fn similar_chat(a: &str, b: &str) -> bool {
    let a: Vec<_> = a.chars().filter(|ch| !ch.is_whitespace()).collect();
    let b: Vec<_> = b.chars().filter(|ch| !ch.is_whitespace()).collect();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let total = a.len() + b.len();
    let required = (9 * total).div_ceil(20);
    if a.len().min(b.len()) < required {
        return false;
    }
    // Match contiguous blocks in both strings.
    let mut segments = vec![(&a[..], &b[..])];
    let mut matched = 0;
    while let Some((left, right)) = segments.pop() {
        let mut row = vec![0; right.len() + 1];
        let mut best = (0, 0, 0);
        for (i, first) in left.iter().enumerate() {
            let mut diagonal = 0;
            for (j, second) in right.iter().enumerate() {
                let previous = row[j + 1];
                row[j + 1] = if first == second { diagonal + 1 } else { 0 };
                if row[j + 1] > best.2 {
                    let len = row[j + 1];
                    best = (i + 1 - len, j + 1 - len, len);
                }
                diagonal = previous;
            }
        }
        let (i, j, len) = best;
        if len == 0 {
            continue;
        }
        matched += len;
        if matched >= required {
            return true;
        }
        if i != 0 && j != 0 {
            segments.push((&left[..i], &right[..j]));
        }
        if i + len < left.len() && j + len < right.len() {
            segments.push((&left[i + len..], &right[j + len..]));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{forward_ammo_alert, similar_chat, AgentSettings, Provider, Runtime, Session, Tasks};
    use serde_json::json;
    use std::collections::{HashMap, VecDeque};
    use std::fs::OpenOptions;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    #[test]
    fn managed_completion_retries_transport_once_and_stops_before_tools() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let cfg = AgentSettings {
            provider: "openai".into(),
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            timeout_s: 5.0,
            ..AgentSettings::default()
        };
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let trace = std::env::temp_dir().join(format!("fai-agent-stop-{stamp}.jsonl"));
        let mut session = Session {
            provider: Provider::new(&cfg, |_| None).unwrap(),
            cfg,
            tools: vec![],
            turns: VecDeque::new(),
            usage: 0,
            daily_file: trace.with_extension("usage"),
            last_chat: String::new(),
            transcript: Some(
                OpenOptions::new().write(true).create_new(true).open(&trace).unwrap(),
            ),
            turn_number: 0,
            player_goals: VecDeque::new(),
            stop: Arc::new(AtomicBool::new(false)),
        };
        let stop = session.stop.clone();
        let request = |listener: &TcpListener| -> TcpStream {
            let deadline = Instant::now() + Duration::from_secs(9);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => panic!("expected model request: {err}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut stream = BufReader::new(stream);
            let mut body_len = 0;
            loop {
                let mut line = String::new();
                assert!(stream.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    body_len = n.trim().parse().unwrap();
                }
            }
            stream.read_exact(&mut vec![0; body_len]).unwrap();
            stream.into_inner()
        };
        let server = std::thread::spawn(move || {
            drop(request(&listener));
            let mut stream = request(&listener);
            stop.store(true, Ordering::Release);
            let response = json!({"choices":[{"message":{"role":"assistant","content":null,
                "tool_calls":[{"id":"after-stop","type":"function",
                    "function":{"name":"calc_ratio","arguments":"{}"}}]}}],
                "usage":{"total_tokens":7}}).to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).unwrap();
        });
        let runtime = Arc::new(Runtime::new(Default::default()));
        let tasks = Tasks::start(runtime.clone());
        let result = session.turn(&runtime, Some(&tasks), "test");
        server.join().unwrap();
        let usage = session.usage;
        drop(session);
        let log = std::fs::read_to_string(&trace).unwrap();
        std::fs::remove_file(trace).unwrap();
        let events: Vec<super::Json> = log.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(result.unwrap(), "");
        assert_eq!(usage, 7);
        assert_eq!(events.iter().map(|e| e["kind"].as_str().unwrap()).collect::<Vec<_>>(),
            ["prompt", "llm_retry", "llm", "turn_ended"]);
        assert_eq!(events.last().unwrap()["reason"], "shutdown");
    }

    #[test]
    fn repeated_game_tick_ammo_alerts_use_a_wall_clock_cooldown() {
        let mut prior = HashMap::new();
        let start = Instant::now();
        let alert = json!({"type":"turret_low_ammo","surface":"nauvis","low":0,"empty":4});
        assert!(forward_ammo_alert(&mut prior, &alert, start, 120.0));
        assert!(!forward_ammo_alert(&mut prior, &alert, start + Duration::from_secs(8), 120.0));
        let changed = json!({"type":"turret_low_ammo","surface":"nauvis","low":0,"empty":5});
        assert!(forward_ammo_alert(&mut prior, &changed, start + Duration::from_secs(9), 120.0));
        assert!(forward_ammo_alert(&mut prior, &changed, start + Duration::from_secs(129), 120.0));
        assert!(forward_ammo_alert(&mut prior, &json!({"type":"task_done"}), start, 120.0));
    }


    #[test]
    fn skips_repeated_progress_but_preserves_distinct_messages() {
        assert!(similar_chat(" 已完成 铁板产线 ", "已完成铁板产线"));
        assert!(similar_chat(
            "铁板产线完工，现在开始验收。",
            "铁板产线完工，开始验收。"
        ));
        assert!(!similar_chat("铁板产线完工。", "煤矿还缺机械臂。"));
        assert!(!similar_chat(" ", ""));
    }

    #[test]
    fn system_prompt_contains_victory_milestones_and_bottleneck_and_no_enemy_rules() {
        for needle in [
            "红绿瓶",
            "蓝瓶",
            "施工机器人",
            "火箭",
            "太空瓶",
            "Vulcanus",
            "Fulgora",
            "Gleba",
            "Aquilo",
            "太阳系边缘",
            "research_bottleneck",
            "先查研究瓶颈",
            "无敌人不建防线",
            "satisfy_research_trigger",
        ] {
            assert!(super::PROMPT.contains(needle), "PROMPT missing `{needle}`");
        }
    }

    fn read_http_request(listener: &TcpListener) -> (TcpStream, String) {
        let deadline = Instant::now() + Duration::from_secs(9);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("expected model request: {err}"),
            }
        };
        // On macOS an accepted socket is non-blocking when its listener is.
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut stream = BufReader::new(stream);
        let mut body_len = 0;
        loop {
            let mut line = String::new();
            assert!(stream.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                body_len = n.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; body_len];
        stream.read_exact(&mut body).unwrap();
        (stream.into_inner(), String::from_utf8_lossy(&body).into_owned())
    }

    fn spawn_scripted_llm(
        replies: Vec<serde_json::Value>,
    ) -> (String, std::thread::JoinHandle<Vec<serde_json::Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for reply in replies {
                let (mut stream, req_body) = read_http_request(&listener);
                seen.push(serde_json::from_str(&req_body).unwrap());
                let body = reply.to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
            seen
        });
        (base_url, handle)
    }

    fn spawn_fake_chat_rcon(
        fail_on_chat: bool,
    ) -> (
        u16,
        Arc<std::sync::Mutex<Vec<String>>>,
        Arc<AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let messages = Arc::new(std::sync::Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let recorded = messages.clone();
        let stop = done.clone();
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
                let mut sock = match listener.accept() {
                    Ok((sock, _)) => sock,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                sock.set_nonblocking(false).unwrap();
                sock.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
                while !stop.load(Ordering::Acquire) {
                    let mut hdr = [0u8; 4];
                    match sock.read_exact(&mut hdr) {
                        Ok(()) => {}
                        Err(err)
                            if err.kind() == std::io::ErrorKind::WouldBlock
                                || err.kind() == std::io::ErrorKind::TimedOut =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    }
                    let size = i32::from_le_bytes(hdr) as usize;
                    let mut data = vec![0u8; size];
                    if sock.read_exact(&mut data).is_err() {
                        break;
                    }
                    let pid = i32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                    let ptype = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                    let body_str = String::from_utf8_lossy(&data[8..data.len() - 2]).into_owned();
                    let (resp_type, reply_bytes): (i32, Vec<u8>) = if ptype == 3 {
                        (2, Vec::new())
                    } else {
                        let req_json = body_str.strip_prefix("/fai ").unwrap_or(&body_str);
                        let req: serde_json::Value =
                            serde_json::from_str(req_json).unwrap_or_else(|_| json!({}));
                        if req["cmd"] == "chat_reply" {
                            if let Some(msg) = req["args"]["message"].as_str() {
                                recorded.lock().unwrap().push(msg.to_string());
                            }
                            if fail_on_chat {
                                break;
                            }
                        }
                        let rid = req["rid"].as_str().unwrap_or("");
                        let resp = json!({"ok": true, "rid": rid, "data": {"sent": true}}).to_string();
                        (0, format!("{resp}\n").into_bytes())
                    };
                    let mut out = Vec::with_capacity(reply_bytes.len() + 14);
                    out.extend_from_slice(&((reply_bytes.len() + 10) as i32).to_le_bytes());
                    out.extend_from_slice(&pid.to_le_bytes());
                    out.extend_from_slice(&resp_type.to_le_bytes());
                    out.extend_from_slice(&reply_bytes);
                    out.extend_from_slice(&[0, 0]);
                    if sock.write_all(&out).is_err() {
                        break;
                    }
                }
            }
        });
        (port, messages, done, handle)
    }

    fn make_test_session(base_url: String, last_chat: &str) -> Session {
        let cfg = AgentSettings {
            provider: "openai".into(),
            base_url,
            timeout_s: 5.0,
            ..AgentSettings::default()
        };
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        Session {
            provider: Provider::new(&cfg, |_| None).unwrap(),
            cfg,
            tools: vec![],
            turns: VecDeque::new(),
            usage: 0,
            daily_file: std::env::temp_dir().join(format!("fai-agent-chat-{stamp}.usage")),
            last_chat: last_chat.into(),
            transcript: None,
            turn_number: 0,
            player_goals: VecDeque::new(),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    fn make_test_runtime(rcon_port: u16) -> Arc<Runtime> {
        let mut settings = crate::core::Settings::default();
        settings.rcon.host = "127.0.0.1".into();
        settings.rcon.port = rcon_port;
        settings.rcon.password = "pw".into();
        settings.rcon.empty_retries = 0;
        settings.rcon.connect_timeout_s = 1.0;
        settings.rcon.timeout_s = 1.0;
        settings.rcon.reconnect_max_backoff_s = 0.05;
        Arc::new(Runtime::new(settings))
    }

    #[test]
    fn chat_player_confirmed_send_blocks_second_chat_and_fallback() {
        let (rcon_port, sent, rcon_stop, rcon_server) = spawn_fake_chat_rcon(false);
        let (base_url, llm_server) = spawn_scripted_llm(vec![
            json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[
                {"id":"c1","type":"function","function":{"name":"chat_player","arguments":"{\"message\":\"铜板产线完工。\"}"}},
                {"id":"c2","type":"function","function":{"name":"chat_player","arguments":"{\"message\":\"本轮第二条消息。\"}"}}
            ]}}],"usage":{"total_tokens":5}}),
            json!({"choices":[{"message":{"role":"assistant","content":"最终总结。"}}],"usage":{"total_tokens":5}}),
        ]);
        let mut session = make_test_session(base_url, "");
        let rt = make_test_runtime(rcon_port);
        let tasks = Tasks::start(rt.clone());
        let reply = session.turn(&rt, Some(&tasks), "汇报进度").unwrap();
        rcon_stop.store(true, Ordering::Release);
        let llm_requests = llm_server.join().unwrap();
        rcon_server.join().unwrap();

        assert_eq!(reply, "最终总结。");
        assert_eq!(*sent.lock().unwrap(), vec!["铜板产线完工。".to_string()]);
        let second_round_msgs = llm_requests[1]["messages"].as_array().unwrap();
        let tool_results: Vec<serde_json::Value> = second_round_msgs
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| serde_json::from_str(m["content"].as_str().unwrap()).unwrap())
            .collect();
        assert_eq!(tool_results[0]["sent"], true);
        assert_eq!(tool_results[1]["sent"], false);
        assert_eq!(tool_results[1]["note"], "本轮已回复玩家");
    }

    #[test]
    fn chat_player_local_duplicate_skip_allows_distinct_final_fallback() {
        let (rcon_port, sent, rcon_stop, rcon_server) = spawn_fake_chat_rcon(false);
        let (base_url, llm_server) = spawn_scripted_llm(vec![
            json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[
                {"id":"c1","type":"function","function":{"name":"chat_player","arguments":"{\"message\":\"铁板产线完工。\"}"}},
                {"id":"c2","type":"function","function":{"name":"chat_player","arguments":"{\"message\":\"   \"}"}}
            ]}}],"usage":{"total_tokens":5}}),
            json!({"choices":[{"message":{"role":"assistant","content":"煤矿还缺机械臂。"}}],"usage":{"total_tokens":5}}),
        ]);
        let mut session = make_test_session(base_url, "铁板产线完工。");
        let rt = make_test_runtime(rcon_port);
        let tasks = Tasks::start(rt.clone());
        let reply = session.turn(&rt, Some(&tasks), "继续汇报").unwrap();
        rcon_stop.store(true, Ordering::Release);
        let llm_requests = llm_server.join().unwrap();
        rcon_server.join().unwrap();

        assert_eq!(reply, "煤矿还缺机械臂。");
        assert_eq!(*sent.lock().unwrap(), vec!["煤矿还缺机械臂。".to_string()]);
        let second_round_msgs = llm_requests[1]["messages"].as_array().unwrap();
        let tool_results: Vec<serde_json::Value> = second_round_msgs
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| serde_json::from_str(m["content"].as_str().unwrap()).unwrap())
            .collect();
        assert_eq!(tool_results[0]["sent"], false);
        assert_eq!(tool_results[1]["sent"], false);
    }

    #[test]
    fn chat_player_uncertain_bridge_failure_reports_error_and_avoids_fallback_resend() {
        let (rcon_port, sent, rcon_stop, rcon_server) = spawn_fake_chat_rcon(true);
        let (base_url, llm_server) = spawn_scripted_llm(vec![
            json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[
                {"id":"c1","type":"function","function":{"name":"chat_player","arguments":"{\"message\":\"开始建绿瓶。\"}"}},
                {"id":"c2","type":"function","function":{"name":"chat_player","arguments":"{\"message\":\"同批次重试消息。\"}"}}
            ]}}],"usage":{"total_tokens":5}}),
            json!({"choices":[{"message":{"role":"assistant","content":"备用回退回复。"}}],"usage":{"total_tokens":5}}),
        ]);
        let mut session = make_test_session(base_url, "");
        let rt = make_test_runtime(rcon_port);
        let tasks = Tasks::start(rt.clone());
        let reply = session.turn(&rt, Some(&tasks), "通知玩家").unwrap();
        // A later turn repeating the same message is deduplicated locally without touching RCON.
        let (dup_result, dup_delivery) = session.send_chat(&rt, "开始建绿瓶。");
        rcon_stop.store(true, Ordering::Release);
        let llm_requests = llm_server.join().unwrap();
        rcon_server.join().unwrap();

        assert_eq!(reply, "备用回退回复。");
        assert_eq!(dup_delivery, super::ChatDelivery::Skipped);
        assert_eq!(dup_result["sent"], false);
        assert_eq!(session.last_chat, "开始建绿瓶。");
        let recorded = sent.lock().unwrap();
        assert!(!recorded.is_empty());
        assert!(
            recorded.iter().all(|m| m == "开始建绿瓶。"),
            "same-batch retry and fallback should not send after uncertain bridge failure, got: {recorded:?}"
        );
        let second_round_msgs = llm_requests[1]["messages"].as_array().unwrap();
        let tool_results: Vec<serde_json::Value> = second_round_msgs
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| serde_json::from_str(m["content"].as_str().unwrap()).unwrap())
            .collect();
        assert!(
            tool_results[0].get("error").is_some(),
            "expected error in first tool result: {}",
            tool_results[0]
        );
        assert!(tool_results[0].get("sent").is_none());
        assert_eq!(tool_results[1]["sent"], false);
    }

    /// Sends "全新消息" to a one-connection RCON server that fails in the given way.
    /// Returns the error, the delivery, and the message kept for deduplication.
    fn failed_chat(failure: &'static str) -> (String, super::ChatDelivery, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let rt = make_test_runtime(listener.local_addr().unwrap().port());
        let server = std::thread::spawn(move || {
            if failure == "refused" {
                return;
            }
            let mut sock = listener.accept().unwrap().0;
            // Later connections are refused.
            drop(listener);
            let mut header = [0u8; 4];
            while sock.read_exact(&mut header).is_ok() {
                let mut data = vec![0u8; i32::from_le_bytes(header) as usize];
                sock.read_exact(&mut data).unwrap();
                let auth = data[4] == 3;
                if !auth && failure == "lost" {
                    return;
                }
                let id = if failure == "password" { [0xff; 4] } else { [data[0], data[1], data[2], data[3]] };
                let body: &[u8] = if auth { b"" } else { br#"{"ok":false,"err":"rejected"}"# };
                let mut out = ((body.len() + 10) as i32).to_le_bytes().to_vec();
                out.extend_from_slice(&id);
                out.extend_from_slice(&(if auth { 2i32 } else { 0 }).to_le_bytes());
                out.extend_from_slice(body);
                out.extend_from_slice(&[0, 0]);
                sock.write_all(&out).unwrap();
            }
        });
        if failure == "refused" {
            server.join().unwrap();
        }
        let (base_url, _llm) = spawn_scripted_llm(vec![]);
        let mut session = make_test_session(base_url, "上一条消息");
        let (result, delivery) = session.send_chat(&rt, "全新消息");
        (result["error"].as_str().unwrap().into(), delivery, session.last_chat)
    }

    #[test]
    fn chat_that_never_reached_the_game_can_be_sent_again() {
        for (failure, expected) in [
            ("refused", "RconError: 连不上 RCON"),
            ("password", "RconAuthError: "),
            ("rejected", "BridgeError: chat_reply: rejected"),
        ] {
            let (error, delivery, last_chat) = failed_chat(failure);
            assert!(error.starts_with(expected), "{failure}: {error}");
            assert_eq!(delivery, super::ChatDelivery::Skipped, "{failure}");
            assert_eq!(last_chat, "上一条消息", "{failure}");
        }
    }

    #[test]
    fn chat_stays_uncertain_when_reconnecting_fails_after_sending() {
        let (error, delivery, last_chat) = failed_chat("lost");
        assert!(error.starts_with("RconError: 连不上 RCON"), "{error}");
        assert_eq!(delivery, super::ChatDelivery::Uncertain);
        assert_eq!(last_chat, "全新消息");
    }

    #[test]
    fn send_chat_classifies_presend_checkpoint_error_as_skipped() {
        let (base_url, _llm) = spawn_scripted_llm(vec![]);
        let mut session = make_test_session(base_url, "上一条消息");
        let rt = make_test_runtime(1);
        let control = Arc::new(crate::core::taskctl::Control::default());
        control.cancelled.store(true, Ordering::Relaxed);
        let (result, delivery) = crate::core::taskctl::run(control, || {
            session.send_chat(&rt, "全新消息")
        });
        assert_eq!(delivery, super::ChatDelivery::Skipped);
        assert!(result.get("error").is_some(), "expected error payload: {result}");
        assert_eq!(session.last_chat, "上一条消息");
    }
}
