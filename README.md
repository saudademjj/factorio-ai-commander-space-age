<div align="center">

<img src="docs/assets/banner.svg" alt="Factorio AI Commander" width="100%" />

**An AI engineer teammate for *Factorio 2.1* and *Space Age* that plans your factory and builds it with its own hands. Written in Rust.**

**English** · [简体中文](README.zh-CN.md)

[![CI](https://img.shields.io/github/actions/workflow/status/saudademjj/factorio-ai-commander-space-age/ci.yml?branch=main&style=flat-square&label=CI&logo=githubactions&logoColor=fff&labelColor=0F172A)](https://github.com/saudademjj/factorio-ai-commander-space-age/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/saudademjj/factorio-ai-commander-space-age?style=flat-square&color=D97706&labelColor=0F172A)](https://github.com/saudademjj/factorio-ai-commander-space-age/releases/latest)
[![Factorio 2.1 + Space Age](https://img.shields.io/badge/Factorio-2.1%20%2B%20Space%20Age-D97706?style=flat-square&labelColor=0F172A)](https://factorio.com)
[![Rust](https://img.shields.io/badge/Rust-000000?style=flat-square&logo=rust&logoColor=fff)](https://www.rust-lang.org)
[![Lua](https://img.shields.io/badge/Lua-2C2D72?style=flat-square&logo=lua&logoColor=fff)](mod/factorio_ai_bridge)
[![MCP](https://img.shields.io/badge/MCP-0F172A?style=flat-square)](https://modelcontextprotocol.io)
[![MIT](https://img.shields.io/badge/MIT-0F172A?style=flat-square)](LICENSE)
[![PRs welcome](https://img.shields.io/badge/PRs-welcome-0D6B4E?style=flat-square&labelColor=0F172A)](CONTRIBUTING.md)

**[Download](https://github.com/saudademjj/factorio-ai-commander-space-age/releases/latest)** · **[Wiki](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki)** · [Architecture](docs/ARCHITECTURE.md) · [Benchmarks](docs/BENCHMARKS.md) · [Tools Reference](docs/TOOLS.md) · [Building](docs/BUILDING.md) · [Contributing](CONTRIBUTING.md)

</div>

Type `@ai build 30/min red science` in game chat—or connect from Claude Code, Cursor, or any MCP client—and watch an in-game engineer plan ratios, route belts, and place entities without cheats. It ships as native Rust executables (`fai`, `fai-mcp` and a few helpers) with no runtime to install, plus the lightweight `factorio_ai_bridge` Lua mod.

## Why Rust

Rewritten from the [original Python implementation](https://github.com/saudademjj/factorio-ai-commander). Planning is real computation: a linear program for the recipe ratios, then A* searches that lay belts tile by tile around everything already built. The Rust version runs the same algorithms on the same game data and gets identical results, tile for tile, many times faster ([method and all numbers](docs/BENCHMARKS.md)):

| Measured on the same machine | Python edition | Rust edition | Change |
| :--- | :--- | :--- | :--- |
| Belt routing: 5 routes through a 160 × 96 area with about 840 obstacles | 982 ms | **34 ms** | **29× faster** (22–59× per route) |
| Ratio solving: 5 production chains | 23.9 ms | **5.2 ms** | 4.6× faster |
| MCP server start until the tools are ready | 854 ms | **157 ms** | 5.4× faster |
| Peak memory | 144 MB | **20 MB** | 86% less |
| Install | Python 3.11+ and 31 packages, 219 MB | **One binary**, 18 MB stripped on Linux | No runtime to install |

Both editions hand the linear program to the same HiGHS solver, so the ratio gap comes only from the code around it. Belt routing is all project code, and that is where Rust gains the most.

## Highlights

- **Zero-cheat physical construction**: Plans ratios, power, belts, pipes, rails, and defenses, then walks an authorized engineer character to build or place ghosts using real inventory items.
- **Full *Factorio 2.1* & *Space Age* coverage**: Supports multi-planet surfaces, space platforms, orbital schedules, quality loops, foundations, and planet-specific hazards.
- **Dual control surfaces**: Talk directly in game chat with `@ai <goal>`, or drive all 15 domain tools from any Model Context Protocol (MCP) client.
- **Multiplayer & human-safe**: Respects `[AI_ZONE]`, `[NO_AI]`, and `[TAP:item]` map tags plus a configurable `fai-human-margin` buffer around player builds.
- **Self-contained native tooling**: Ships one `fai` CLI (plus standalone `fai-launcher`, `fai-setup`, `fai-agent`, `fai-mcp`, and `fai-rcon` binaries) with bundled game data.

## How It Works

```mermaid
flowchart LR
  player["Players<br/>@ai in game chat"] --> mod["factorio_ai_bridge<br/>Lua mod in the game"]
  mod <-->|RCON| core["Rust core<br/>15 tools · planner · world ledger"]
  core <--> agent["fai-agent"]
  agent <--> llm["LLM provider"]
  client["MCP client<br/>Claude Code, Cursor, …"] -->|stdio| mcp["fai-mcp"] --> core
  style core fill:#E39827,stroke:#B45309,color:#0B1220
```

Read the full layering and state model in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Quick Start

Step-by-step guides, the configuration reference and troubleshooting are in the
[Wiki](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki).

### Option 1: Windows Launcher (Easiest)

Download `factorio-ai-commander-space-age-<version>-windows-x64.zip` from [Releases](https://github.com/saudademjj/factorio-ai-commander-space-age/releases) (or build from source via [docs/BUILDING.md](docs/BUILDING.md)), extract it and launch `fai-launcher.exe`. It hosts a server with the mod on this PC, or connects to an existing one, and starts the agent with your DeepSeek API key. For other providers, use the command line. Full walkthrough: [docs/WINDOWS_LAUNCHER.md](docs/WINDOWS_LAUNCHER.md).

### Option 2: Command Line (Windows or Linux)

The Windows zip includes `fai.exe`. On Linux, build `fai` from source first ([docs/BUILDING.md](docs/BUILDING.md)).

```bash
# 1. Install & enable the mod, generate RCON/config files, and print MCP config
fai setup
# Non-interactive one-liner (enables client RCON + writes Claude Desktop config):
# fai setup -y --enable-client-rcon --write-mcp claude-desktop

# 2. Launch Factorio: Multiplayer -> Host saved game (or start a dedicated server with RCON)

# 3. Verify mod sync and RCON connectivity
fai doctor

# 4. Start the in-game chat agent
fai agent
```

### Option 3: Connect an MCP Client

Run `fai setup --write-mcp claude-desktop` (or `cursor`), or register directly with Claude Code:

```bash
claude mcp add factorio --env FAI_RCON_PASSWORD_FILE=/path/to/server/rcon.pw -- /path/to/fai-mcp
```

<details>
<summary>Manual <code>mcpServers</code> JSON configuration (Claude Desktop / Cursor)</summary>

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

## In the Game

| Input / Setting | Purpose |
| :--- | :--- |
| `@ai <goal>` | Give natural-language tasks in chat (e.g. `@ai build 30/min red science`, `@ai add solar power`) |
| `/fai-status` · `/fai-help` | Inspect active agent jobs, connection health, and available commands |
| `[AI_ZONE]` · `[NO_AI]` | Map tags restricting where AI engineers are allowed or forbidden to build |
| `[TAP:iron-plate]` | Map tag exposing an existing belt or chest as a named supply point |
| `fai-human-margin` | Map mod setting (*Settings → Mod settings → Map*) controlling buffer distance around player builds |

## Tools Overview

`fai-mcp` exposes 15 orthogonal domain tools (full schemas in [docs/TOOLS.md](docs/TOOLS.md)):

| Category | Tool | Responsibility |
| :--- | :--- | :--- |
| **World & Ratios** | `world_observe` | Dashboard & queries: resources, audit, supply points, bottlenecks, planets, hazards |
| | `world_events` | Debounced game events: chat, build progress, shortages, attacks, research |
| | `world_context` | Switch surface or district, create districts, initialise a main bus |
| | `calc_ratio` | Production ratios, belt usage, modules and beacons, power demand |
| **Planning & Space** | `plan_factory` | Plan or build production, research, power, nuclear, malls, robot cells, quality |
| | `plan_logistics` | Mining, power links, rail, robot networks, and supply ports between districts |
| | `plan_terrain` | Landfill, foundations, and planet-specific flooring |
| | `plan_defense` | Defenses and hazard protection for every planet and space platform |
| | `evolve_factory` | Upgrades, modules, beacons, and retrofits on existing builds |
| | `space_ops` | Space platforms, rocket launches, schedules, routes, and quotas |
| **Execution & Co-op** | `execute_plan` | Run plans step by step; inspect job status, research, and resume jobs |
| | `bootstrap_starter` | Build a self-sufficient starter base from nothing, then expand to planet bases |
| | `satisfy_research_trigger` | Complete trigger technologies legitimately without cheats |
| | `manage_engineers` | Manage player-authorised virtual engineers and character control |
| | `chat_player` | Report progress or ask clarifying questions in game chat |

## Configuration

`fai setup` generates `server/config.toml` and `server/rcon.pw` from `server/config.example.toml` (all settings can also be overridden via `FAI_*` environment variables):

- **`build_mode`**: `ghost`, `character`, `character_free`, or `instant`
- **`[rcon]`**: `host`, `port`, `password`, `password_file`, `transport` (`fai-command` or `silent-command`)
- **`[agent]`**: `provider` (e.g. `"auto"`), `model`, `base_url`, `api_key`, `chat_only`, `allowed_players`, `max_session_tokens`, `max_daily_tokens`

<details>
<summary>Supported LLM providers & API key environment variables (7 providers)</summary>

| Provider | `--provider` / `provider` | Environment Variable |
| :--- | :--- | :--- |
| DeepSeek | `deepseek` | `DEEPSEEK_API_KEY` |
| OpenAI | `openai` | `OPENAI_API_KEY` |
| Anthropic | `anthropic` | `ANTHROPIC_API_KEY` |
| Google Gemini | `gemini` | `GEMINI_API_KEY` or `GOOGLE_API_KEY` |
| OpenRouter | `auto` (or `--base-url https://openrouter.ai/api/v1`) | `OPENROUTER_API_KEY` |
| OpenCode Go | `opencode-go` | `OPENCODE_API_KEY` |
| OpenAI-compatible | `openai` with a base URL | `FAI_LLM_API_KEY`, or `--api-key` |

For a custom endpoint, set the URL and the key the same way: `FAI_LLM_BASE_URL` with `FAI_LLM_API_KEY`, both in
`config.toml`, or `--base-url` with `--api-key`. When the URL changes, a key configured for the old one is dropped, so
`FAI_LLM_API_KEY` together with `--base-url` sends no key.

</details>

<details>
<summary>Building from source & repository layout</summary>

Requires stable Rust, CMake, and a C++ compiler (see [docs/BUILDING.md](docs/BUILDING.md)):

```bash
cd rust
cargo build --release --locked --bins
cargo test --locked --all-targets
```

On Windows PowerShell:

```powershell
pwsh -NoProfile -File rust/scripts/cargo.ps1 build --release --locked --bins
```

| Directory | Contents |
| :--- | :--- |
| `rust/` | Rust crate: core library, CLI binaries (`fai*`), tests, examples, bundled game data (`rust/assets`) |
| `mod/` | `factorio_ai_bridge`, the companion Lua mod running inside Factorio |
| `native/` | Optional COPT solver bindings |
| `server/` | Runtime directory: `config.example.toml`, generated `config.toml`, `rcon.pw`, and world ledgers |
| `scripts/` | Windows setup and dedicated-server helper scripts |
| `docs/` | Architecture, benchmarks, launcher guide, build instructions, and tool schemas |

</details>

## Contributing & Contributors

Contributions are welcome—please read [`CONTRIBUTING.md`](CONTRIBUTING.md) before opening a pull request.

<a href="https://github.com/saudademjj/factorio-ai-commander-space-age/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=saudademjj/factorio-ai-commander-space-age" alt="Contributors" />
</a>

Built upon the foundation of the Python edition—thank you to all [contributors to `factorio-ai-commander`](https://github.com/saudademjj/factorio-ai-commander/graphs/contributors).

## License

[MIT](LICENSE) © saudademjj

*Factorio* is a trademark of Wube Software Ltd. This project is not affiliated with or endorsed by Wube Software.
