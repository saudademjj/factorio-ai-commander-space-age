<div align="center">

<img src="docs/assets/banner.svg" alt="Factorio AI Commander" width="100%" />

**用 Rust 编写的《异星工厂 2.1》与《太空时代》AI 工程师队友：自己规划工厂、自己动手建造。**

[English](README.md) · **简体中文**

[![CI](https://img.shields.io/github/actions/workflow/status/saudademjj/factorio-ai-commander-space-age/ci.yml?branch=main&style=flat-square&label=CI&logo=githubactions&logoColor=fff&labelColor=0F172A)](https://github.com/saudademjj/factorio-ai-commander-space-age/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/saudademjj/factorio-ai-commander-space-age?style=flat-square&color=D97706&labelColor=0F172A)](https://github.com/saudademjj/factorio-ai-commander-space-age/releases/latest)
[![Factorio 2.1 + Space Age](https://img.shields.io/badge/Factorio-2.1%20%2B%20Space%20Age-D97706?style=flat-square&labelColor=0F172A)](https://factorio.com)
[![Rust](https://img.shields.io/badge/Rust-000000?style=flat-square&logo=rust&logoColor=fff)](https://www.rust-lang.org)
[![Lua](https://img.shields.io/badge/Lua-2C2D72?style=flat-square&logo=lua&logoColor=fff)](mod/factorio_ai_bridge)
[![MCP](https://img.shields.io/badge/MCP-0F172A?style=flat-square)](https://modelcontextprotocol.io)
[![MIT](https://img.shields.io/badge/MIT-0F172A?style=flat-square)](LICENSE)
[![PRs welcome](https://img.shields.io/badge/PRs-welcome-0D6B4E?style=flat-square&labelColor=0F172A)](CONTRIBUTING.md)

**[下载](https://github.com/saudademjj/factorio-ai-commander-space-age/releases/latest)** · **[Wiki](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki)** · [架构说明](docs/ARCHITECTURE.md) · [性能基准](docs/BENCHMARKS.md) · [工具手册](docs/TOOLS.md) · [源码构建](docs/BUILDING.md) · [参与贡献](CONTRIBUTING.md)

</div>

在游戏聊天框输入一句 `@ai 建一条 30/min 红瓶产线`——或从 Claude Code、Cursor 等任意 MCP 客户端接入——AI 工程师便会在不作弊的前提下自动计算配比、规划走线并操控角色亲手落地建造。项目由几个原生 Rust 可执行文件（`fai`、`fai-mcp` 等，无需安装运行环境）和轻量级 `factorio_ai_bridge` Lua 模组组成，开箱即用。

## 为什么用 Rust 重写

本项目由 [Python 原版](https://github.com/saudademjj/factorio-ai-commander) 重写而来。规划要实打实地计算：先用线性规划求出配比，再用 A* 绕开已有建筑，逐格铺设传送带。Rust 版在同一份游戏数据上运行同样的算法，结果逐格一致，速度快很多倍（[测试方法与完整数据](docs/BENCHMARKS.md)）：

| 同一台机器实测 | Python 原版 | Rust 新版 | 提升 |
| :--- | :--- | :--- | :--- |
| 传送带寻路：在有约 840 个障碍物的 160 × 96 区域内铺 5 条路线 | 982 ms | **34 ms** | **快 29 倍**（单条快 22–59 倍） |
| 配比求解：5 条生产链 | 23.9 ms | **5.2 ms** | 快 4.6 倍 |
| MCP 服务冷启动 | 854 ms | **157 ms** | 快 5.4 倍 |
| 峰值内存 | 144 MB | **20 MB** | 减少 86% |
| 安装 | Python 3.11+ 与 31 个依赖包，共 219 MB | **单个可执行文件**，Linux strip 后 18 MB | 无需安装运行环境 |

两版都把线性规划交给同一个 HiGHS 求解器，所以配比求解的差距只来自外围代码；传送带寻路全部是项目自己的代码，Rust 的优势在这里最大。

## 核心亮点

- **零作弊实体施工**：自动推演生产配比、电力、传送带、管道、铁路与防线，驱动授权工程师角色消耗真实背包物料亲手建造或铺设蓝图虚影。
- **完整覆盖 2.1 与《太空时代》**：原生支持多星球表面切换、太空平台建造、星际航线时刻表、品质洗炼、填海地基与各星球灾害防护。
- **双通道无缝操控**：既可在游戏内直接 `@ai` 聊天指挥，也可通过标准 MCP 协议由外部 AI Agent 编排全部 15 个正交原语工具。
- **联机友好与安全隔离**：严格遵循 `[AI_ZONE]`、`[NO_AI]` 与 `[TAP:item]` 地图标记，支持配置 `fai-human-margin` 自动避让人类玩家建筑。
- **单文件全家桶工具链**：内置游戏静态资产，提供统一入口 `fai`（以及独立的 `fai-launcher`、`fai-setup`、`fai-agent`、`fai-mcp`、`fai-rcon` 可执行程序）。

## 工作原理

```mermaid
flowchart LR
  player["玩家<br/>聊天输入 @ai"] --> mod["factorio_ai_bridge<br/>游戏内 Lua 模组"]
  mod <-->|RCON| core["Rust 核心<br/>15 个工具 · 规划器 · 世界账本"]
  core <--> agent["fai-agent"]
  agent <--> llm["大模型接口"]
  client["MCP 客户端<br/>Claude Code、Cursor 等"] -->|stdio| mcp["fai-mcp"] --> core
  style core fill:#E39827,stroke:#B45309,color:#0B1220
```

详细分层设计与状态同步机制请参阅 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

## 快速上手

分步指南、配置参考和故障排查见 [Wiki](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki)（含[简体中文速查](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki/%E7%AE%80%E4%BD%93%E4%B8%AD%E6%96%87)）。

### 方式一：Windows 图形启动器（最简单）

从 [Releases](https://github.com/saudademjj/factorio-ai-commander-space-age/releases) 下载 `factorio-ai-commander-space-age-<版本>-windows-x64.zip`（或按 [docs/BUILDING.md](docs/BUILDING.md) 自行编译），解压后双击 `fai-launcher.exe`。它会在本机带着模组开服，或连接已有服务器，并用你的 DeepSeek API Key 启动 Agent。要用其他模型，请走命令行。图文说明见 [docs/WINDOWS_LAUNCHER.zh-TW.md](docs/WINDOWS_LAUNCHER.zh-TW.md)（英文版见 [docs/WINDOWS_LAUNCHER.md](docs/WINDOWS_LAUNCHER.md)）。

### 方式二：命令行启动（Windows / Linux）

Windows 压缩包里已经带有 `fai.exe`；Linux 需要先从源码编译 `fai`（见 [docs/BUILDING.md](docs/BUILDING.md)）。

```bash
# 1. 安装并启用模组，生成 RCON 密码与配置文件，输出 MCP 配置
fai setup
# 全自动非交互模式（同时开启客户端本地 RCON 并写入 Claude Desktop 配置）：
# fai setup -y --enable-client-rcon --write-mcp claude-desktop

# 2. 启动异星工厂：多人游戏 -> 主持已保存游戏（或运行开启 RCON 的专用服务器）

# 3. 自检模组版本与 RCON 连通性
fai doctor

# 4. 启动游戏内聊天 Agent
fai agent
```

### 方式三：接入 MCP 客户端

可执行 `fai setup --write-mcp claude-desktop`（或 `cursor`）自动写入，或使用 Claude Code 一行注册：

```bash
claude mcp add factorio --env FAI_RCON_PASSWORD_FILE=/path/to/server/rcon.pw -- /path/to/fai-mcp
```

<details>
<summary>手动配置 <code>mcpServers</code> JSON（Claude Desktop / Cursor）</summary>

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

</details>

## 游戏内交互与标记

| 指令 / 标记 / 设置 | 作用说明 |
| :--- | :--- |
| `@ai <需求>` | 在游戏聊天框直接下达任务（如 `@ai build 30/min red science`、`@ai add solar power`） |
| `/fai-status` · `/fai-help` | 查看当前施工队列、Agent 连接状态与内置帮助 |
| `[AI_ZONE]` · `[NO_AI]` | 地图标记：划定允许 AI 施工的专属领地或禁止 AI 触碰的保护区 |
| `[TAP:iron-plate]` | 地图标记：将现有传送带或箱子声明为可供下游产线取用的命名补给点 |
| `fai-human-margin` | 地图模组设置（*设置 → 模组设置 → 地图*）：控制 AI 与玩家自建建筑保持的安全间距 |

## 工具一览

`fai-mcp` 提供 15 个正交领域工具（完整参数见 [docs/TOOLS.md](docs/TOOLS.md)）：

| 领域分组 | 工具名称 | 核心职责 |
| :--- | :--- | :--- |
| **世界感知与配比** | `world_observe` | 仪表盘与查询：资源、基地体检、补给点、科研瓶颈、星球、灾害 |
| | `world_events` | 防抖合并后的游戏事件：聊天、施工进度、缺料、受袭、研究完成 |
| | `world_context` | 切换星球表面或领地、划分新领地、初始化主总线 |
| | `calc_ratio` | 计算精确生产配比、传送带吞吐占用、插件与插件塔加成及耗电 |
| **规划建造与星际** | `plan_factory` | 规划或建造生产、科研、发电、核电、商业街、机器人单元与品质洗炼 |
| | `plan_logistics` | 领地之间的采矿、电网连接、铁路网、机器人网络与补给口 |
| | `plan_terrain` | 填海造陆、地基铺设与各星球专用地面处理 |
| | `plan_defense` | 各星球基地与太空平台的火力防线及灾害防护 |
| | `evolve_factory` | 对既有产线执行原地升级、插满插件、增设插件塔等改造 |
| | `space_ops` | 太空平台建造、火箭发射、时刻表、星际航线与物资定额 |
| **计划执行与协作** | `execute_plan` | 逐步执行工程计划；查询施工进度、推进研究与恢复中断任务 |
| | `bootstrap_starter` | 从零搓出自给自足的初始基地，并逐步开拓各外星基地 |
| | `satisfy_research_trigger` | 在不作弊前提下自动完成触发式科技条件 |
| | `manage_engineers` | 管理经玩家授权的虚拟工程师与角色行为控制 |
| | `chat_player` | 在游戏聊天频道向玩家汇报进度或确认关键决策 |

## 配置说明

`fai setup` 会基于 `server/config.example.toml` 自动生成 `server/config.toml` 与 `server/rcon.pw`（所有字段均支持用 `FAI_*` 环境变量覆盖）：

- **`build_mode`**：施工模式，支持 `ghost`（蓝图虚影）、`character`（角色消耗库存实建）、`character_free` 或 `instant`
- **`[rcon]`**：连接参数 `host`、`port`、`password`、`password_file`、`transport`（`fai-command` 或 `silent-command`）
- **`[agent]`**：模型与安全策略 `provider`（如 `"auto"`）、`model`、`base_url`、`api_key`、`chat_only`、`allowed_players`、`max_session_tokens`、`max_daily_tokens`

<details>
<summary>支持的 7 类大模型供应商与 API Key 环境变量</summary>

| 模型供应商 | `--provider` / `provider` 取值 | 环境变量名 |
| :--- | :--- | :--- |
| DeepSeek | `deepseek` | `DEEPSEEK_API_KEY` |
| OpenAI | `openai` | `OPENAI_API_KEY` |
| Anthropic | `anthropic` | `ANTHROPIC_API_KEY` |
| Google Gemini | `gemini` | `GEMINI_API_KEY` 或 `GOOGLE_API_KEY` |
| OpenRouter | `auto`（或指定 `--base-url https://openrouter.ai/api/v1`） | `OPENROUTER_API_KEY` |
| OpenCode Go | `opencode-go` | `OPENCODE_API_KEY` |
| 任意兼容 OpenAI 接口服务 | `openai` 搭配接口地址 | `FAI_LLM_API_KEY`，或 `--api-key` |

使用自定义接口时，地址和 key 要用同一种方式设置：
- 都用环境变量：`FAI_LLM_BASE_URL` 和 `FAI_LLM_API_KEY`；
- 都写在 `config.toml` 里；
- 都在命令行传：`--base-url` 和 `--api-key`。

接口地址一变，之前配置的 key 就会被丢弃，所以只设 `FAI_LLM_API_KEY`、地址却用 `--base-url` 传的话，请求里不会带 key。

</details>

<details>
<summary>从源码构建与仓库目录结构</summary>

编译需安装 Rust 稳定版工具链、CMake 与 C++ 编译器（详见 [docs/BUILDING.md](docs/BUILDING.md)）：

```bash
cd rust
cargo build --release --locked --bins
cargo test --locked --all-targets
```

Windows PowerShell 环境：

```powershell
pwsh -NoProfile -File rust/scripts/cargo.ps1 build --release --locked --bins
```

| 顶层目录 | 内容说明 |
| :--- | :--- |
| `rust/` | Rust 核心库、全部 CLI 可执行目标（`fai*`）、集成测试、示例与内置游戏数据（`rust/assets`） |
| `mod/` | 运行在《异星工厂》内部的配套 Lua 模组 `factorio_ai_bridge` |
| `native/` | COPT 求解器原生绑定（运行时可选） |
| `server/` | 运行时工作目录：存放配置模板，自动生成的 `config.toml`、`rcon.pw` 与世界账本位于此处 |
| `scripts/` | Windows 环境配置与专用服务器启动辅助脚本 |
| `docs/` | 架构设计、基准测试、启动器教程、构建指南与工具参数文档 |

</details>

## 参与贡献与致谢

欢迎提交 Issue 与 Pull Request！提交前请参阅 [`CONTRIBUTING.md`](CONTRIBUTING.md)。

<a href="https://github.com/saudademjj/factorio-ai-commander-space-age/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=saudademjj/factorio-ai-commander-space-age" alt="Contributors" />
</a>

Rust 版本脱胎于早期 Python 版本的探索与积累，衷心感谢所有曾为 [`factorio-ai-commander` 做出贡献的开发者](https://github.com/saudademjj/factorio-ai-commander/graphs/contributors)。

## 许可证

[MIT](LICENSE) © saudademjj

*Factorio*（异星工厂）是 Wube Software Ltd. 的商标。本项目与 Wube Software 没有关联，也未获其认可。
