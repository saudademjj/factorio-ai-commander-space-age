<div align="center">

<img src="docs/assets/banner.svg" alt="Factorio AI Commander" width="100%" />

**用 Rust 写的《异星工厂 2.1》与《太空时代》AI 工程师队友：自己算产线、自己动手建。**

[English](README.md) · **简体中文**

[![CI](https://github.com/saudademjj/factorio-ai-commander-space-age/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/saudademjj/factorio-ai-commander-space-age/actions/workflows/ci.yml)
[![Release](https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2Fsaudademjj%2Ffactorio-ai-commander-space-age%2Fmain%2Frust%2FCargo.toml&query=%24.package.version&prefix=v&style=flat-square&label=release&color=D97706&labelColor=0F172A)](https://github.com/saudademjj/factorio-ai-commander-space-age/releases/latest)
[![Factorio 2.1 + Space Age](https://img.shields.io/badge/Factorio-2.1%20%2B%20Space%20Age-D97706?style=flat-square&labelColor=0F172A)](https://factorio.com)
[![Rust](https://img.shields.io/badge/Rust-000000?style=flat-square&logo=rust&logoColor=fff)](https://www.rust-lang.org)
[![Lua](https://img.shields.io/badge/Lua-2C2D72?style=flat-square&logo=lua&logoColor=fff)](mod/factorio_ai_bridge)
[![MCP](https://img.shields.io/badge/MCP-0F172A?style=flat-square)](https://modelcontextprotocol.io)
[![MIT](https://img.shields.io/badge/MIT-0F172A?style=flat-square)](LICENSE)
[![PRs welcome](https://img.shields.io/badge/PRs-welcome-0D6B4E?style=flat-square&labelColor=0F172A)](CONTRIBUTING.md)

**[下载](https://github.com/saudademjj/factorio-ai-commander-space-age/releases/latest)** · **[Wiki](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki)** · **[讨论区](https://github.com/saudademjj/factorio-ai-commander-space-age/discussions)** · [MCP 客户端配置](docs/MCP_CLIENTS.md) · [指令示例](docs/EXAMPLES.md) · [常见问题排查](docs/TROUBLESHOOTING.md) · [架构说明](docs/ARCHITECTURE.md) · [性能基准](docs/BENCHMARKS.md) · [工具手册](docs/TOOLS.md) · [源码构建](docs/BUILDING.md) · [参与贡献](CONTRIBUTING.zh-CN.md)

</div>

在游戏聊天里敲一句 `@ai 建一条 30/min 红瓶产线`，或者从 Claude Code、Cursor 等 MCP 客户端接进来，游戏里的工程师就会自己算配比、铺传送带，再按设定放蓝图虚影或拿背包里的材料亲手建好，不走作弊指令。项目打包成原生 Rust 程序（`fai`、`fai-mcp` 和几个配套工具），再配一个轻量的 `factorio_ai_bridge` Lua 模组，不用额外装运行环境。

<div align="center">

<img src="docs/assets/compact-red-science.webp" alt="延时画面：AI 工程师在铁矿边建起一条紧凑红瓶产线，建成后给四座实验室供红瓶" width="100%" />

<sub>v0.3.0 在空地图上的实机画面，一句聊天指令，全程由 AI 建造：前段快进约 48 分钟游戏时间，最后是正常速度。实验室的研究队列是手动排的。</sub>

</div>

## v0.3.0 更新了什么

- **厂区统一规划**：Nauvis 的蓝瓶、军事和轨道厂区会在动工前一起选址，按实际勘测的矿石、水和原油路线算成本；还没动工的厂区，开建前会再重新规划一次。
- **紧凑开局**：指令里写明要紧凑产线，比如 `@ai build a compact 30/min red science line`，AI 就会在矿边建一条小产线并持续补煤补料，等主总线供上红瓶后可以再拆掉。
- **电炉冶炼**：研究出电炉且电网带得动时，新的冶炼线默认用电炉，旧的烧煤线也能原地改造。
- **外星球修复**：可以清理科研腐烂物、排掉 Vulcanus 多余的石头、疏通 Fulgora 卡死的回收线，货船出发前也会先检查物资。

[下载 v0.3.1](https://github.com/saudademjj/factorio-ai-commander-space-age/releases/tag/v0.3.1) · [完整更新日志（英文）](CHANGELOG.md)。v0.3.1 在 v0.3.0 的基础上换掉了已停用的默认模型。从 0.2.1 升级时，程序和模组要一起换，模组现在是 0.2.8。

## 太空时代进度

**正式局已通过 16 个阶段中的 14 个。** 这局关闭了敌人，沿用前期存档，在 2026-12-17 完成 Gleba 远征并解锁了 Aquilo，期间有人手动下达货船调度和科研指令。当时用的版本还没有新的厂区规划，之后也没有用 v0.3.0 接着跑。第 15 阶段的 Aquilo 远征和第 16 阶段的太阳系边缘航行仍待验证。

<details>
<summary>后续阶段的四个实验分支</summary>

这四个分支停留在 2026-12-17，不包含在 v0.3.0 里，都没有通过完整的游戏验收。表中是各项最近一次测试的结果，之后的部分改动还没测过。

| 分支 | 测试进展与待解决的问题 |
| --- | --- |
| [`dev/aquilo-stage15`](https://github.com/saudademjj/factorio-ai-commander-space-age/tree/dev/aquilo-stage15) | Aquilo 排练完成前 18 步。第 19 步（共 62 步）完成了 116 个子任务中的 114 个，仓库传送带与悬崖冲突。 |
| [`dev/space-routes`](https://github.com/saudademjj/factorio-ai-commander-space-age/tree/dev/space-routes) | 目标是在燃料和氧化剂各达到容量的 90% 后才出发。经 Gleba 和 Fulgora 的路线各需验证 3 次往返。验证前请勿派船前往 Aquilo。 |
| [`dev/oil-supply`](https://github.com/saudademjj/factorio-ai-commander-space-age/tree/dev/oil-supply) | 2 号火箭发射井附近的新支管使管线超长，导致炼油停产。修复后需验证火箭燃料产量达到每秒 0.12 个，且塑料和轻质结构产量不下降。 |
| [`dev/fulgora-rail`](https://github.com/saudademjj/factorio-ai-commander-space-age/tree/dev/fulgora-rail) | Fulgora 两条铁路建成后，回收线在 36,000 刻内平均每秒消耗 40.4 份废料。目标为每秒 44 份，还需验证机车缺燃料和车厢混货后的自动恢复。 |

</details>

公开仓包含 Rust 程序、Lua 模组和回归测试数据。上述战役使用的存档和外部控制脚本未随源码发布。

## 为什么用 Rust 重写

这个项目是从 [Python 原版](https://github.com/saudademjj/factorio-ai-commander)重写过来的。规划要做实打实的计算：先用线性规划算配比，再用 A* 绕开已有建筑，一格一格把传送带铺出来。Rust 版用同一份游戏数据和同样的求解、寻路算法，基准测试里算出的配比和传送带路线与 Python 版完全一致，但快得多（[测试方法与完整数据](docs/BENCHMARKS.md)）：

| 同一台机器实测 | Python 原版 | Rust 新版 | 提升 |
| :--- | :--- | :--- | :--- |
| 传送带寻路：在有约 840 个障碍物的 160 × 96 区域内铺 5 条路线 | 982 ms | **34 ms** | **快 29 倍**（单条快 22 到 59 倍） |
| 配比求解：5 条生产链 | 23.9 ms | **5.2 ms** | 快 4.6 倍 |
| MCP 服务冷启动 | 854 ms | **157 ms** | 快 5.4 倍 |
| 峰值内存 | 144 MB | **20 MB** | 减少 86% |
| 安装 | Python 3.11+ 和 31 个依赖包，共 219 MB | **单个可执行文件**，Linux strip 后 18 MB | 不用装运行环境 |

两版都把线性规划交给同一个 HiGHS 求解器，所以配比求解的差距只来自外围代码；传送带寻路全都是项目自己写的代码，Rust 的优势在这里最明显。

## 能做什么

- 算好配比、电力、传送带、管道、铁路和防线后，让获得授权的工程师角色拿背包里的真实材料跑过去建，也可以只放蓝图虚影，不走作弊指令。
- 原版 2.1 和《太空时代》都能管：多星球切换、太空平台、星际航线、品质循环、填海地基，以及不同星球的灾害防护。
- 既能在游戏聊天框里直接 `@ai` 下任务，也能从 Claude Code、Cursor 等 MCP 客户端接进来操作。
- 联机不会乱动你的建筑。它认 `[AI_ZONE]`、`[NO_AI]` 和 `[TAP:item]` 这些地图标记，也能通过 `fai-human-margin` 和玩家自己搭的厂区拉开距离。
- 游戏数据已经打包在程序里，主命令是 `fai`，另外也带 `fai-launcher`、`fai-setup`、`fai-agent`、`fai-mcp`、`fai-rcon` 几个独立程序。

## 工作方式

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/architecture-zh-dark.svg" />
  <img src="docs/assets/architecture-zh-light.svg" alt="Factorio AI Commander 工作方式：游戏内 Lua 模组、RCON、Rust 核心、fai-agent、大模型与 MCP 客户端的连接关系" width="100%" />
</picture>

分层和状态同步的细节见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

## 快速上手

分步教程和配置说明在 [Wiki](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki)（含[简体中文速查](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki/%E7%AE%80%E4%BD%93%E4%B8%AD%E6%96%87)）；遇到 RCON、模组同步或启动器报错，直接看 [docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md)。

**默认安全边界**：RCON 默认仅监听 `127.0.0.1` 并生成随机密码存于 `server/rcon.pw`；开启 `build_mode = "ghost"` 时，AI 只摆蓝图虚影，不消耗背包材料、不改写存档资产。

### 方式一：Windows 图形启动器（最省事）

到 [Releases](https://github.com/saudademjj/factorio-ai-commander-space-age/releases) 下载 `factorio-ai-commander-space-age-<版本>-windows-x64.zip`（或者按 [docs/BUILDING.md](docs/BUILDING.md) 自己编），解压后双击 `fai-launcher.exe`。它可以在本机带着模组开服，也可以连上已有服务器，填上 DeepSeek API Key 就能跑。要用其他模型请看下面的命令行方式。使用说明见 [docs/WINDOWS_LAUNCHER.zh-CN.md](docs/WINDOWS_LAUNCHER.zh-CN.md)（[English](docs/WINDOWS_LAUNCHER.md) · [繁體中文](docs/WINDOWS_LAUNCHER.zh-TW.md)）。

### 方式二：命令行（Windows / Linux / macOS）

到 [Releases](https://github.com/saudademjj/factorio-ai-commander-space-age/releases) 下载对应平台的预编译包，或按 [docs/BUILDING.md](docs/BUILDING.md) 从源码编译 `fai`。

```bash
# 1. 装好并启用模组，生成 RCON 密码和配置文件，顺带打印 MCP 配置
fai setup
# 一步到位的非交互写法（同时开启客户端本地 RCON 并写入 Claude Desktop 配置）：
# fai setup -y --enable-client-rcon --write-mcp claude-desktop

# 2. 打开异星工厂：多人游戏 -> 主持已保存游戏（或者开一个带 RCON 的专用服）

# 3. 检查模组同步和 RCON 连接
fai doctor

# 4. 启动游戏内聊天 Agent
fai agent
```

### 方式三：接入 MCP 客户端

跑一句 `fai setup --write-mcp claude-desktop`（或 `cursor`）会自动写好配置；用 Claude Code 可以直接注册。Claude Desktop、Claude Code、Cursor、VS Code 和 Windsurf 的完整配置模板见 [docs/MCP_CLIENTS.md](docs/MCP_CLIENTS.md)：

```bash
claude mcp add factorio --env FAI_RCON_PASSWORD_FILE=/path/to/server/rcon.pw -- /path/to/fai-mcp
```

<details>
<summary>手动写 <code>mcpServers</code> JSON（Claude Desktop / Cursor）</summary>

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

## 游戏里的用法

从开局初期到《太空时代》各星球的完整 `@ai` 指令示例见 [docs/EXAMPLES.md](docs/EXAMPLES.md)。

| 输入 / 标记 / 设置 | 用途 |
| :--- | :--- |
| `@ai <需求>` | 在聊天框直接提需求（比如 `@ai build 30/min red science`、`@ai add solar power`） |
| `/fai-status` · `/fai-help` | 看当前施工进度、连接状态和命令帮助 |
| `[AI_ZONE]` · `[NO_AI]` | 地图标记：标出只让 AI 建的区域，或者不准 AI 碰的区域 |
| `[TAP:iron-plate]` | 地图标记：把某条传送带或箱子标成取料点，后面的产线会直接从这里接料 |
| `fai-human-margin` | 模组设置（*设置 → 模组设置 → 地图*）：设定 AI 施工时离玩家建筑至少留多远 |

## MCP 工具

`fai-mcp` 一共提供 15 个工具，分别负责看基地和算配比、规划厂区和太空平台，以及进游戏施工。完整参数见 [docs/TOOLS.md](docs/TOOLS.md)。

<details>
<summary>查看全部 15 个工具</summary>

| 分组 | 工具 | 用途 |
| :--- | :--- | :--- |
| **看基地与算配比** | `world_observe` | 看基地现状：资源、体检、取料点、瓶颈、星球和灾害 |
| | `world_events` | 收游戏里的最新动静：聊天、施工进度、缺料、遇袭、研究完成 |
| | `world_context` | 切星球或分区、划新分区、建主总线 |
| | `calc_ratio` | 算产线配比、传送带用量、插件与插件塔加成和耗电 |
| **规划与太空** | `plan_factory` | 规划或建造产线、科研、发电、核电、日用品区、机器人格和品质线 |
| | `plan_logistics` | 采矿、拉电网、修铁路、建机器人网，以及打通各分区之间的物料供应 |
| | `plan_terrain` | 填海、铺地基和各星球专用地面 |
| | `plan_defense` | 各星球基地和太空平台的防线与灾害防护 |
| | `evolve_factory` | 升级旧机器、塞插件、加插件塔，改造已有产线 |
| | `space_ops` | 太空平台、火箭发射、航线时刻表和物资配额 |
| **施工与协作** | `execute_plan` | 一步步执行方案，查进度、排科技、续跑中断的任务 |
| | `bootstrap_starter` | 从零搭出能自给自足的初期基地，再往其他星球拓荒 |
| | `satisfy_research_trigger` | 不作弊，按正常玩法把触发类科技的条件做完 |
| | `manage_engineers` | 管理获得玩家授权的虚拟工程师和角色控制 |
| | `chat_player` | 在游戏聊天里汇报进度，或者拿不准时问玩家 |

</details>

## 配置

`fai setup` 会照着 `server/config.example.toml` 生成 `server/config.toml` 和 `server/rcon.pw`，里面的每一项都可以用 `FAI_*` 环境变量覆盖：

- `build_mode`：决定怎么建，可选 `ghost`（只放蓝图虚影）、`character`（角色消耗背包材料实建）、`character_free` 或 `instant`
- `[rcon]`：RCON 连接参数，包括 `host`、`port`、`password`、`password_file` 和 `transport`（`fai-command` 或 `silent-command`）
- `[agent]`：模型和权限设置，包括 `provider`（比如 `"auto"`）、`model`、`base_url`、`api_key`、`chat_only`、`allowed_players`、`max_session_tokens`、`max_daily_tokens`

<details>
<summary>支持的 7 家大模型与 API Key 环境变量</summary>

| 供应商 | `--provider` / `provider` | 环境变量 |
| :--- | :--- | :--- |
| DeepSeek | `deepseek` | `DEEPSEEK_API_KEY` |
| OpenAI | `openai` | `OPENAI_API_KEY` |
| Anthropic | `anthropic` | `ANTHROPIC_API_KEY` |
| Google Gemini | `gemini` | `GEMINI_API_KEY` 或 `GOOGLE_API_KEY` |
| OpenRouter | `auto`（或 `--base-url https://openrouter.ai/api/v1`） | `OPENROUTER_API_KEY` |
| OpenCode Go | `opencode-go` | `OPENCODE_API_KEY` |
| 兼容 OpenAI 的接口 | `openai` 搭配接口地址 | `FAI_LLM_API_KEY`，或 `--api-key` |

各供应商的配置示例及 token 限额设置见 [LLM 供应商配置指南（英文）](docs/LLM_PROVIDERS.md)。

用自定义接口时，地址和 key 要用同一种方式填：
- 都用环境变量：`FAI_LLM_BASE_URL` 和 `FAI_LLM_API_KEY`；
- 都写在 `config.toml` 里；
- 都在命令行传：`--base-url` 和 `--api-key`。

接口地址一变，之前配置的 key 就会被丢掉，所以只设 `FAI_LLM_API_KEY`、地址却用 `--base-url` 传的话，请求里不会带 key。

</details>

<details>
<summary>从源码编译与目录结构</summary>

需要 Rust 稳定版、CMake 和 C++ 编译器（见 [docs/BUILDING.md](docs/BUILDING.md)）：

```bash
cd rust
cargo build --release --locked --bins
cargo test --locked --all-targets
```

Windows PowerShell：

```powershell
pwsh -NoProfile -File rust/scripts/cargo.ps1 build --release --locked --bins
```

| 目录 | 内容 |
| :--- | :--- |
| `rust/` | Rust 核心库、全部 CLI 程序（`fai*`）、测试、示例和打包好的游戏数据（`rust/assets`） |
| `mod/` | 装进游戏里的 `factorio_ai_bridge` Lua 模组 |
| `native/` | 可选的 COPT 求解器绑定 |
| `server/` | 运行时目录：放配置模板，运行后生成的 `config.toml`、`rcon.pw` 和世界账本也在这里 |
| `scripts/` | Windows 配置脚本和专用服启动脚本 |
| `docs/` | 架构说明、基准测试、启动器教程、构建步骤和工具参数表 |

</details>

## 参与贡献

有问题、想法或想晒工厂，欢迎发到 [讨论区](https://github.com/saudademjj/factorio-ai-commander-space-age/discussions)。不需要装 Rust 也能参与：可以先看带 [`no-rust`](https://github.com/saudademjj/factorio-ai-commander-space-age/issues?q=is%3Aissue+is%3Aopen+label%3A%22no-rust%22) 标签的文档、翻译和示例任务，或者挑一个 [`good first issue`](https://github.com/saudademjj/factorio-ai-commander-space-age/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22)（Rust 任务也支持通过 `.devcontainer/devcontainer.json` 直接在 GitHub Codespaces 里运行）。详见 [CONTRIBUTING.zh-CN.md](CONTRIBUTING.zh-CN.md)。

这个项目是从早期的 [Python 版](https://github.com/saudademjj/factorio-ai-commander)重写过来的，感谢之前为 [旧仓库出过力的所有贡献者](https://github.com/saudademjj/factorio-ai-commander/graphs/contributors)。

## 许可证

[MIT](LICENSE) © saudademjj

*Factorio*（异星工厂）是 Wube Software Ltd. 的商标。本项目与 Wube Software 没有关联，也未获其认可。
