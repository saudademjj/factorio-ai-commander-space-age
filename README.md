<div align="center">

# Factorio AI Commander

**An AI engineer teammate for *Factorio 2.1* and *Space Age* that plans your factory and builds it with its own hands. Written in Rust.**

**English** · [简体中文](README.zh-CN.md)

[![CI](https://img.shields.io/github/actions/workflow/status/saudademjj/factorio-ai-commander-space-age/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/saudademjj/factorio-ai-commander-space-age/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/saudademjj/factorio-ai-commander-space-age?style=flat-square&label=Release&color=0D6B4E)](https://github.com/saudademjj/factorio-ai-commander-space-age/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-1E52B8?style=flat-square)](LICENSE)
[![Factorio 2.1](https://img.shields.io/badge/Factorio-2.1%20%2B%20Space%20Age-E39827?style=flat-square)](https://factorio.com)
[![Rust](https://img.shields.io/badge/Rust-stable-B7410E?style=flat-square&logo=rust&logoColor=fff)](https://www.rust-lang.org)
[![MCP](https://img.shields.io/badge/MCP-server-6E56CF?style=flat-square)](https://modelcontextprotocol.io)
[![PRs welcome](https://img.shields.io/badge/PRs-welcome-2EA043?style=flat-square)](CONTRIBUTING.md)

[Architecture](docs/ARCHITECTURE.md) · [Benchmarks](docs/BENCHMARKS.md) · [Tools Reference](docs/TOOLS.md) · [Building](docs/BUILDING.md) · [Contributing](CONTRIBUTING.md)

</div>

Type `@ai build 30/min red science` in game chat—or connect from Claude Code, Cursor, or any MCP client—and watch an in-game engineer plan ratios, route belts, and place entities without cheats. Shipped as a single native Rust binary (`fai`) paired with the lightweight `factorio_ai_bridge` Lua mod.

## Why Rust

Rewritten from the [original Python implementation](https://github.com/saudademjj/factorio-ai-commander) with full feature parity and zero runtime dependencies ([methodology & full numbers](docs/BENCHMARKS.md)):

| Metric | Python Edition | Rust Edition (`space-age`) | Improvement |
| :--- | :--- | :--- | :--- |
| **MCP server cold start** | `854 ms` | **`157 ms`** | **5.4× faster** |
| **Peak memory footprint** | `144 MB` | **`20 MB`** | **86% less RAM** |
| **Install footprint** | Python 3.11+ & 31 packages (`219 MB`) | **Single binary** (`18 MB` stripped on Linux) | **Zero runtime setup** |

## Highlights

- **Zero-cheat physical construction**: Plans ratios, power, belts, pipes, rails, and defenses, then walks an authorized engineer character to build or place ghosts using real inventory items.
- **Full *Factorio 2.1* & *Space Age* coverage**: Supports multi-planet surfaces, space platforms, orbital schedules, quality loops, foundations, and planet-specific hazards.
- **Dual control surfaces**: Talk directly in game chat with `@ai <goal>`, or drive all 15 domain tools from any Model Context Protocol (MCP) client.
- **Multiplayer & human-safe**: Respects `[AI_ZONE]`, `[NO_AI]`, and `[TAP:item]` map tags plus a configurable `fai-human-margin` buffer around player builds.
- **Self-contained native tooling**: Ships one `fai` CLI (plus standalone `fai-launcher`, `fai-setup`, `fai-agent`, `fai-mcp`, and `fai-rcon` binaries) with bundled game data.

## How It Works

```mermaid
flowchart LR
  Player["In-game Chat (@ai) /fai-status"] --> LuaMod["factorio_ai_bridge (Lua Mod)"]
  MCP["MCP Client (Claude / Cursor)"] -->|"stdio"| Core["fai (Rust Planner, World Ledger & Agent)"]
  Launcher["fai-launcher / fai agent"] --> Core
  Core <-->|"RCON"| LuaMod
```

Read the full layering and state model in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Quick Start

Step-by-step guides, the configuration reference and troubleshooting are in the
[Wiki](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki).

### Option 1: Windows Launcher (Easiest)

Download `factorio-ai-commander-space-age-<version>-windows-x64.zip` from [Releases](https://github.com/saudademjj/factorio-ai-commander-space-age/releases) (or build from source via [docs/BUILDING.md](docs/BUILDING.md)), extract it and launch `fai-launcher.exe`. It hosts a server with the mod on this PC, or connects to an existing one, and starts the agent with your DeepSeek API key. For other providers, use the command line. Full walkthrough: [docs/WINDOWS_LAUNCHER.md](docs/WINDOWS_LAUNCHER.md).

### Option 2: Command Line (Windows or Linux)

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
| **World & Ratios** | `world_events` | Debounced game events: chat, build progress, shortages, attacks, research |
| **World & Ratios** | `world_context` | Switch surface or district, create districts, initialise a main bus |
| **World & Ratios** | `calc_ratio` | Production ratios, belt usage, modules and beacons, power demand |
| **Planning & Space** | `plan_factory` | Plan or build production, research, power, nuclear, malls, robot cells, quality |
| **Planning & Space** | `plan_logistics` | Mining, power links, rail, robot networks, and supply ports between districts |
| **Planning & Space** | `plan_terrain` | Landfill, foundations, and planet-specific flooring |
| **Planning & Space** | `plan_defense` | Defenses and hazard protection for every planet and space platform |
| **Planning & Space** | `evolve_factory` | Upgrades, modules, beacons, and retrofits on existing builds |
| **Planning & Space** | `space_ops` | Space platforms, rocket launches, schedules, routes, and quotas |
| **Execution & Co-op** | `execute_plan` | Run plans step by step; inspect job status, research, and resume jobs |
| **Execution & Co-op** | `bootstrap_starter` | Build a self-sufficient starter base from nothing, then expand to planet bases |
| **Execution & Co-op** | `satisfy_research_trigger` | Complete trigger technologies legitimately without cheats |
| **Execution & Co-op** | `manage_engineers` | Manage player-authorised virtual engineers and character control |
| **Execution & Co-op** | `chat_player` | Report progress or ask clarifying questions in game chat |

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
| OpenAI-compatible | `openai` with a base URL | `FAI_LLM_API_KEY` |

For a custom endpoint, set the URL with `base_url` in `config.toml` or `FAI_LLM_BASE_URL`, and the key with
`FAI_LLM_API_KEY` or `api_key`. A URL that overrides a different configured one drops the keys set before it:

- `FAI_LLM_BASE_URL` drops the `api_key` from `config.toml`; `FAI_LLM_API_KEY` still applies.
- `--base-url` drops every configured key, including `FAI_LLM_API_KEY`. Pass `--api-key` with it, keeping in mind
  that command-line arguments are visible to other processes on the machine.
- Changing `base_url` in `config.toml` keeps the `api_key` next to it, so change both together.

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
