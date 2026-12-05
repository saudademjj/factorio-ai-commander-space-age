<div align="center">

# Factorio AI Commander

**《异星工厂 2.1》与太空时代（Space Age）里的 AI 工程师队友：自己规划工厂，自己动手建造。用 Rust 编写。**

[English](README.md) · **简体中文**

[![CI](https://img.shields.io/github/actions/workflow/status/saudademjj/factorio-ai-commander-space-age/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/saudademjj/factorio-ai-commander-space-age/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/saudademjj/factorio-ai-commander-space-age?style=flat-square&label=Release&color=0D6B4E)](https://github.com/saudademjj/factorio-ai-commander-space-age/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-1E52B8?style=flat-square)](LICENSE)
[![Factorio 2.1](https://img.shields.io/badge/Factorio-2.1%20%2B%20Space%20Age-E39827?style=flat-square)](https://factorio.com)
[![Rust](https://img.shields.io/badge/Rust-stable-B7410E?style=flat-square&logo=rust&logoColor=fff)](https://www.rust-lang.org)
[![MCP](https://img.shields.io/badge/MCP-server-6E56CF?style=flat-square)](https://modelcontextprotocol.io)
[![PRs welcome](https://img.shields.io/badge/PRs-welcome-2EA043?style=flat-square)](CONTRIBUTING.md)

</div>

---

Factorio AI Commander 让一位 AI 工程师加入你的游戏。在聊天框说出需求，比如 `@ai 造 0.5/s 绿瓶`，它会读取地图、
算好配比、选好场地、排好产线，然后操控自己的角色走过去亲手建造。全程不需要作弊，成就也不会被禁用。

项目由两部分组成，通过 RCON 通信：

- **`fai`**：Rust 原生程序（命令行、MCP 服务、游戏内 Agent 和 Windows 启动器），负责感知、规划和指挥施工。
- **`factorio_ai_bridge`**：游戏里的一个小型 Lua 模组，负责安全、确定性地执行施工。

> **状态：** 持续开发中。Rust 版正在 Windows 上用从零开始的长局太空时代游戏做验证。可能还有不完善的地方，请先备份存档。

## 亮点

- **两种下指令方式。** 在游戏聊天里用 `@ai` 跟它说话，或者从任意 MCP 客户端（Claude Desktop、Cursor、Claude Code 等）调用。
  两者用的是同一套 15 个工具。
- **像玩家一样施工。** 可以用自己的角色亲手建（`character` 模式），放虚影给机器人建（`ghost`），或者测试时直接生成（`instant`）。
  指令走模组自带的 `/fai` 通道，不会禁用成就。
- **尊重你的基地。** 只在空地上建，和玩家建筑保持可调的安全距离，绝不拆你的东西。用 `[AI_ZONE]` 地图标记划出建厂区，
  用 `[NO_AI]` 划出禁建区。
- **整厂规划。** 配比计算、主总线布局、采矿与流体送料、火车、机器人网络、供电、核电、防御、地形改造、升级与插件。
- **飞向太空。** 火箭、太空平台、星际航线，以及祝融星（Vulcanus）、雷神星（Fulgora）、格莱巴（Gleba）、
  句芒星（Aquilo）各自的规则。
- **联机安全。** 模组保持确定性，AI 施工时朋友可以随时加入或退出。
- **模型自选。** DeepSeek、OpenAI、Anthropic、Gemini、OpenRouter、OpenCode Go，或任何兼容 OpenAI 接口的服务（包括本地 Ollama）。
- **原生、开箱即用。** 单个可执行文件，不用装任何运行时。配方优化用内置的 HiGHS 求解器；装了并授权 COPT 8 时优先用 COPT。

## 工作原理

```
 异星工厂 2.1（客户端或专用服务器）
   └─ factorio_ai_bridge（Lua 模组）── 施工队列、角色控制、事件、扫描
          ▲
          │ RCON（/fai JSON-RPC）
          ▼
 fai（Rust）── 感知 → 世界账本 → 规划 → 物流 → 执行
   ├─ fai-agent  ◄── 大模型（DeepSeek / OpenAI / Anthropic / Gemini / ...）  ← 聊天里的 "@ai ..."
   ├─ fai-mcp    ◄── MCP 客户端（Claude Desktop、Cursor、Claude Code 等）
   └─ fai-launcher（Windows 图形界面）：启动本机服务器和 Agent
```

指挥程序为每个星球维护一份账本作为唯一事实来源，在固定边界的领地里规划，并通过屏障和完成钩子一步步执行计划。
模块结构见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

## 为什么用 Rust 重写

本项目最早是 Python 版：[factorio-ai-commander](https://github.com/saudademjj/factorio-ai-commander)。
Rust 版包含 Python 版全部 14 个工具，另外新增 1 个；在对比用例上算出的结果完全相同；并以单个原生程序发布。
同一台机器上的实测：

| | Python 版 | Rust 版 |
|---|---|---|
| MCP 服务从启动到工具列表就绪 | 854 毫秒 | **157 毫秒**（快约 5.4 倍） |
| 一次规划调用后的峰值内存 | 144 MB | **20 MB**（少约 86%） |
| 需要安装的东西 | Python 3.11+ 和 31 个 Python 包（219 MB） | **一个可执行文件**，Linux 上 strip 后 18 MB |

以上是两个版本各自运行 10 次全新进程、未连接游戏时的中位数。测的是指挥程序本身，不代表游戏里 AI 回复变快了多少，
后者主要取决于大模型。测量方法和复现步骤见 [docs/BENCHMARKS.md](docs/BENCHMARKS.md)。

## 快速上手

分步指南、配置参考和故障排查见 [Wiki](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki)（含[简体中文速查](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki/%E7%AE%80%E4%BD%93%E4%B8%AD%E6%96%87)）。

### Windows 启动器（最简单）

1. 从 [Releases](https://github.com/saudademjj/factorio-ai-commander-space-age/releases) 页面下载
   `factorio-ai-commander-space-age-<版本>-windows-x64.zip`，或者自己构建（见 [docs/BUILDING.md](docs/BUILDING.md)）。
2. 解压 ZIP，双击 **`fai-launcher.exe`**。
3. 选择在本机开服或连接已有服务器，填入模型 API Key，点启动。
4. 进入游戏，输入 `@ai` 加上你的需求。

详见 [docs/WINDOWS_LAUNCHER.zh-TW.md](docs/WINDOWS_LAUNCHER.zh-TW.md)（启动器界面是繁体中文）。

### 命令行（Windows 或 Linux）

```bash
# 1. 安装并启用模组，生成 RCON 和配置文件，输出 MCP 配置
fai setup
#    无交互，同时开启客户端 RCON 并写入 Claude Desktop 配置：
#    fai setup -y --enable-client-rcon --write-mcp claude-desktop

# 2. 打开游戏：多人游戏 → 主持已保存的游戏（或运行带 RCON 的专用服务器）

# 3. 自检
fai doctor

# 4. 在游戏聊天里跟它对话
fai agent
```

`fai-setup`、`fai-agent`、`fai-mcp`、`fai-rcon` 是同样功能的独立可执行文件。加 `--help` 可以看到全部选项。

### 从 MCP 客户端使用

`fai setup --write-mcp claude-desktop`（或 `cursor`）会自动写好配置。手动配置时，把 stdio MCP 服务指向 `fai-mcp`：

```json
{
  "mcpServers": {
    "factorio": {
      "command": "C:\\path\\to\\fai-mcp.exe",
      "env": { "FAI_RCON_PASSWORD_FILE": "C:\\path\\to\\server\\rcon.pw" }
    }
  }
}
```

Claude Code：`claude mcp add factorio --env FAI_RCON_PASSWORD_FILE=/path/to/server/rcon.pw -- /path/to/fai-mcp`。

## 游戏内

- 在聊天里输入 `@ai <任何需求>` 和 Agent 对话，比如 `@ai 造每分钟 30 个红瓶`、`@ai 加一片太阳能`。
- `/fai-status` 查看模组版本、AI 角色和施工进度；`/fai-help` 查看地图标记用法。
- 地图标记：`[AI_ZONE]` 指定 AI 建厂区，`[NO_AI]` 划出禁建区，`[TAP:iron-plate]` 把你的某条产线分享给 AI 复用。
- **设置 → 模组设置 → 地图** 里可以调整建造模式、与玩家建筑的安全距离（`fai-human-margin`）、自动补给、手搓、自卫和复活延迟，
  改完立即生效。
- 虚拟工程师只在玩家要求时才会添加，AI 不会自己多开。

## 配置

`fai setup` 会生成 `server/config.toml` 和 RCON 密码文件 `server/rcon.pw`。全部选项见模板
[`server/config.example.toml`](server/config.example.toml)，`FAI_*` 环境变量可以覆盖其中的值。

| 设置 | 取值 |
|---|---|
| `build_mode` | `ghost`（放虚影，由机器人或玩家建造）、`character`（AI 亲手建）、`character_free`（亲手建、免材料）、`instant`（测试用） |
| `[rcon]` | `host`、`port`、`password` 或 `password_file`、`transport`（`fai-command` 不禁成就；`silent-command` 会让该存档禁用成就） |
| `[agent]` | `provider`、`model`、`base_url`、`api_key`、`chat_only`、`allowed_players`、token 上限 |

模型供应商与对应的密钥变量：

| 供应商 | `--provider` | 密钥变量 |
|---|---|---|
| DeepSeek | `deepseek` | `DEEPSEEK_API_KEY` |
| OpenAI | `openai` | `OPENAI_API_KEY` |
| Anthropic | `anthropic` | `ANTHROPIC_API_KEY` |
| Google Gemini | `gemini` | `GEMINI_API_KEY` 或 `GOOGLE_API_KEY` |
| OpenRouter | `auto`，或 `--base-url https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` |
| OpenCode Go | `opencode-go` | `OPENCODE_API_KEY` |
| 任意兼容 OpenAI 的服务 | `openai` 加接口地址 | `FAI_LLM_API_KEY`，或 `--api-key` |

使用自定义接口时，地址和 key 要用同一种方式设置：
- 都用环境变量：`FAI_LLM_BASE_URL` 和 `FAI_LLM_API_KEY`；
- 都写在 `config.toml` 里；
- 都在命令行传：`--base-url` 和 `--api-key`。

接口地址一变，之前配置的 key 就会被丢弃，所以只设 `FAI_LLM_API_KEY`、地址却用 `--base-url` 传的话，请求里不会带 key。

`provider = "auto"` 会根据接口地址、模型名或找到的密钥自动选择。可以用 `max_session_tokens` 和 `max_daily_tokens` 控制花费。

## 工具

MCP 和游戏内 Agent 共用同一套 15 个工具：

| 工具 | 用途 |
|---|---|
| `world_observe` | 仪表盘与查询：资源、体检、补给点、科研瓶颈、星球、灾害 |
| `world_events` | 防抖合并后的游戏事件：聊天、施工进度、缺料、受袭、研究 |
| `world_context` | 切换星球或领地、创建领地、初始化主总线 |
| `calc_ratio` | 生产配比、传送带占用、插件与插件塔、耗电 |
| `plan_factory` | 规划或建造生产、科研、发电、核电、商业街、机器人单元、品质洗炼等 |
| `plan_logistics` | 领地之间的采矿、电网连接、铁路、机器人网络和补给口 |
| `plan_terrain` | 填海、地基和各星球专用地面 |
| `plan_defense` | 各星球和太空平台的防御与灾害防护 |
| `evolve_factory` | 对已建工厂做升级、插件、插件塔等改造 |
| `space_ops` | 太空平台、发射、时刻表、航线和定额 |
| `execute_plan` | 逐步执行计划；施工状态、研究、恢复任务 |
| `bootstrap_starter` | 从零建出自给自足的开局，再到各星球基地 |
| `satisfy_research_trigger` | 不作弊完成触发式科技 |
| `manage_engineers` | 玩家授权的虚拟工程师与角色控制 |
| `chat_player` | 在游戏聊天里汇报进度或询问玩家 |

参数说明：[docs/TOOLS.md](docs/TOOLS.md)。

## 从源码构建

需要 Rust 稳定版工具链、CMake 和 C++ 编译器（用于内置的 HiGHS 求解器）。

```bash
cd rust
cargo build --release --locked --bins
cargo test --locked --all-targets
```

Windows 上用 `pwsh -NoProfile -File rust/scripts/cargo.ps1 build --release --locked --bins`，它会自动选择 MSVC 或 GNU 工具链，
并静态链接 C 运行库。打包、COPT 和完整的 Windows 配置见 [docs/BUILDING.md](docs/BUILDING.md)。

## 目录结构

```
rust/      Rust 项目：库、可执行文件、测试、示例、内置游戏数据（rust/assets）
mod/       factorio_ai_bridge，在游戏里运行的 Lua 模组
native/    COPT 求解器绑定（运行时可选）
server/    运行时目录：配置模板；你的 config.toml、rcon.pw 和账本会生成在这里
scripts/   Windows 安装和专用服务器辅助脚本
docs/      用户与开发文档
```

## 参与贡献

欢迎提交问题、想法和 PR。动手前请先读 [CONTRIBUTING.md](CONTRIBUTING.md)，并遵守[行为准则](CODE_OF_CONDUCT.md)。
报告安全问题请看 [SECURITY.md](SECURITY.md)。

### 贡献者

<a href="https://github.com/saudademjj/factorio-ai-commander-space-age/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=saudademjj/factorio-ai-commander-space-age" alt="贡献者" />
</a>

Rust 版建立在 Python 版的基础之上，感谢每一位为它出过力的人：
[factorio-ai-commander 的贡献者](https://github.com/saudademjj/factorio-ai-commander/graphs/contributors)。

## 许可证

[MIT](LICENSE) © saudademjj

*Factorio*（异星工厂）是 Wube Software Ltd. 的商标。本项目与 Wube Software 没有关联，也未获其认可。
