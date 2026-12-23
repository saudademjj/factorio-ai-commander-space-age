<div align="center">

<img src="docs/assets/banner.svg" alt="Factorio AI Commander" width="100%" />

**An AI engineer teammate for *Factorio 2.1* and *Space Age* that plans your factory and builds it by hand. Written in Rust.**

**English** · [简体中文](README.zh-CN.md)

[![CI](https://github.com/saudademjj/factorio-ai-commander-space-age/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/saudademjj/factorio-ai-commander-space-age/actions/workflows/ci.yml)
[![Release](https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2Fsaudademjj%2Ffactorio-ai-commander-space-age%2Fmain%2Frust%2FCargo.toml&query=%24.package.version&prefix=v&style=flat-square&label=release&color=D97706&labelColor=0F172A)](https://github.com/saudademjj/factorio-ai-commander-space-age/releases/latest)
[![Factorio 2.1 + Space Age](https://img.shields.io/badge/Factorio-2.1%20%2B%20Space%20Age-D97706?style=flat-square&labelColor=0F172A)](https://factorio.com)
[![Rust](https://img.shields.io/badge/Rust-000000?style=flat-square&logo=rust&logoColor=fff)](https://www.rust-lang.org)
[![Lua](https://img.shields.io/badge/Lua-2C2D72?style=flat-square&logo=lua&logoColor=fff)](mod/factorio_ai_bridge)
[![MCP](https://img.shields.io/badge/MCP-0F172A?style=flat-square)](https://modelcontextprotocol.io)
[![MIT](https://img.shields.io/badge/MIT-0F172A?style=flat-square)](LICENSE)
[![PRs welcome](https://img.shields.io/badge/PRs-welcome-0D6B4E?style=flat-square&labelColor=0F172A)](CONTRIBUTING.md)
[![M8ven Score](https://m8ven.ai/badge/mcp/saudademjj-factorio-ai-commander-space-age-w6k4x3?v=b9f7a5c5823f040d1f7cc9ecefd9b8fd)](https://m8ven.ai/mcp/saudademjj-factorio-ai-commander-space-age-w6k4x3?s=readme)

**[Download](https://github.com/saudademjj/factorio-ai-commander-space-age/releases/latest)** · **[Wiki](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki)** · **[Discussions](https://github.com/saudademjj/factorio-ai-commander-space-age/discussions)** · [MCP Clients](docs/MCP_CLIENTS.md) · [Examples](docs/EXAMPLES.md) · [Troubleshooting](docs/TROUBLESHOOTING.md) · [Architecture](docs/ARCHITECTURE.md) · [Benchmarks](docs/BENCHMARKS.md) · [Tools Reference](docs/TOOLS.md) · [Building](docs/BUILDING.md) · [Contributing](CONTRIBUTING.md)

</div>

Type `@ai build 30/min red science` in game chat, or connect from Claude Code, Cursor, or any other MCP client. An in-game engineer works out the ratios, routes the belts, and places the machines without cheats. Everything ships as native Rust binaries (`fai`, `fai-mcp`, and a few helpers) plus the `factorio_ai_bridge` Lua mod, with no runtime to install.

<div align="center">

<img src="docs/assets/compact-red-science.webp" alt="Time-lapse of the AI engineer building a compact red science line beside an iron ore field, then the finished line feeding four labs" width="100%" />

<sub>v0.3.0 on an empty map, built by the AI from one chat message: about 48 minutes of game time sped up, then the finished line at normal speed. Lab research was queued by hand.</sub>

</div>

## What's new in v0.3.0

- **Districts planned together.** Blue science, military and orbital districts on Nauvis are planned as a group before the first one is built. Sites are priced by surveyed ore, water and crude oil routes, and each pending district is planned again before construction starts.
- **A compact start.** Ask for a compact line, for example `@ai build a compact 30/min red science line`, and the AI builds a small one next to the ore, keeps it fueled, and can take it down once the main bus delivers red science.
- **Electric smelting.** New smelting lines use electric furnaces once they are researched and the grid can carry them. Existing coal lines can be rebuilt in place.
- **Repairs on other planets.** Lab spoilage, surplus stone on Vulcanus and stalled recycling loops on Fulgora can be cleared, and freighters check their supplies before departure.

[Download v0.3.1](https://github.com/saudademjj/factorio-ai-commander-space-age/releases/tag/v0.3.1) · [Full changelog](CHANGELOG.md). v0.3.1 is v0.3.0 with its retired default models replaced. Coming from 0.2.1? Update the program and the mod together: the mod is now 0.2.8.

## Space Age campaign

**14 of 16 stages cleared.** The run continued from an existing save with enemies disabled, finished the Gleba expedition and unlocked Aquilo on 2026-12-17. An operator issued freight and research orders along the way. It ran on a build from before the new district planning and has not been resumed on v0.3.0. The Aquilo expedition (stage 15) and the trip to the solar system edge (stage 16) remain unverified.

<details>
<summary>Experimental branches for the remaining stages</summary>

These four branches date from 2026-12-17 and are not part of v0.3.0. None has passed a full run in Factorio. The table reports the latest playtests; some later edits are untested.

| Branch | Playtest results and remaining checks |
| --- | --- |
| [`dev/aquilo-stage15`](https://github.com/saudademjj/factorio-ai-commander-space-age/tree/dev/aquilo-stage15) | The Aquilo rehearsal cleared the first 18 steps. Step 19 of 62 completed 114 of 116 tasks before depot belts ran into cliffs. |
| [`dev/space-routes`](https://github.com/saudademjj/factorio-ai-commander-space-age/tree/dev/space-routes) | The proposed departure rule requires both fuel and oxidizer to reach 90% capacity. Keep Aquilo ships docked until three round trips via Gleba and three via Fulgora succeed. |
| [`dev/oil-supply`](https://github.com/saudademjj/factorio-ai-commander-space-age/tree/dev/oil-supply) | A new branch pipe near the second rocket silo exceeded the pipeline length limit and stopped refining. The fix must sustain at least 0.12 rocket fuel/s without reducing plastic or low density structure output. |
| [`dev/fulgora-rail`](https://github.com/saudademjj/factorio-ai-commander-space-age/tree/dev/fulgora-rail) | With two rail lines on Fulgora, the recyclers consumed 40.4 scrap/s over 36,000 ticks. The target is 44/s, with automatic recovery from empty locomotive fuel tanks and mixed cargo. |

</details>

The repository includes the Rust programs, Lua mod and regression fixtures. The campaign saves and external controller scripts are separate.

## Why Rust

This is a rewrite of the [original Python version](https://github.com/saudademjj/factorio-ai-commander). Factory planning does real math: a linear program solves the recipe ratios, then A* routes belts tile by tile around whatever is already on the ground. The Rust rewrite uses the same solver and routing algorithms on the same game data. In the benchmark it returned identical ratios and belt routes, much faster ([method and all numbers](docs/BENCHMARKS.md)):

| Measured on the same machine | Python edition | Rust edition | Change |
| :--- | :--- | :--- | :--- |
| Belt routing: 5 routes through a 160 × 96 area with about 840 obstacles | 982 ms | **34 ms** | **29× faster** (22 to 59× per route) |
| Ratio solving: 5 production chains | 23.9 ms | **5.2 ms** | 4.6× faster |
| MCP server start until the tools are ready | 854 ms | **157 ms** | 5.4× faster |
| Peak memory | 144 MB | **20 MB** | 86% less |
| Install | Python 3.11+ and 31 packages, 219 MB | **One binary**, 18 MB stripped on Linux | No runtime to install |

Both versions hand the linear program to the same HiGHS solver, so the ratio gap comes only from the code around it. Belt routing is all project code, and that is where Rust gains the most.

## What it does

- Plans ratios, power, belts, pipes, rails, and defenses, then walks an authorized engineer character over to build with real inventory items, or places ghosts instead, without console cheats.
- Covers *Factorio 2.1* and *Space Age*: multiple planets, space platforms, orbital schedules, quality loops, landfill and foundations, and planet hazards.
- Works directly in game chat with `@ai <goal>`, or over MCP from Claude Code, Cursor, and other MCP clients.
- Plays safely in multiplayer. It respects `[AI_ZONE]`, `[NO_AI]`, and `[TAP:item]` map tags and keeps a configurable `fai-human-margin` buffer around player builds.
- Ships with the game data bundled inside: one main `fai` CLI plus standalone `fai-launcher`, `fai-setup`, `fai-agent`, `fai-mcp`, and `fai-rcon` binaries.

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/architecture-dark.svg" />
  <img src="docs/assets/architecture-light.svg" alt="How Factorio AI Commander connects Factorio, the Lua mod, the Rust core, fai-agent, LLMs, and MCP clients" width="100%" />
</picture>

The layering and state model are documented in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Quick start

Step-by-step guides and configuration details live in the [Wiki](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki). If you hit an RCON, mod sync, or launcher error, see [docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md).

**Safety by default**: RCON binds to `127.0.0.1` only with a random password in `server/rcon.pw`, and `build_mode = "ghost"` lets you preview every blueprint before anything is built.

### Option 1: Windows launcher (easiest)

Download `factorio-ai-commander-space-age-<version>-windows-x64.zip` from [Releases](https://github.com/saudademjj/factorio-ai-commander-space-age/releases) (or build from source via [docs/BUILDING.md](docs/BUILDING.md)), unzip it, and run `fai-launcher.exe`. It can host a local server with the mod or attach to an existing one, then start the agent with your DeepSeek API key. To use another provider, use the CLI below. Full walkthrough: [docs/WINDOWS_LAUNCHER.md](docs/WINDOWS_LAUNCHER.md).

### Option 2: Command line (Windows, Linux, or macOS)

Download the prebuilt package for your platform from [Releases](https://github.com/saudademjj/factorio-ai-commander-space-age/releases), or build `fai` from source ([docs/BUILDING.md](docs/BUILDING.md)).

```bash
# 1. Install and enable the mod, create RCON and config files, and print MCP config
fai setup
# Non-interactive version (also enables client RCON and writes Claude Desktop config):
# fai setup -y --enable-client-rcon --write-mcp claude-desktop

# 2. Start Factorio: Multiplayer -> Host saved game (or start a dedicated server with RCON)

# 3. Check mod sync and RCON connection
fai doctor

# 4. Start the in-game chat agent
fai agent
```

### Option 3: Connect an MCP client

Run `fai setup --write-mcp claude-desktop` (or `cursor`), or add it directly in Claude Code. For copy-paste configs covering Claude Desktop, Claude Code, Cursor, VS Code, and Windsurf, see [docs/MCP_CLIENTS.md](docs/MCP_CLIENTS.md).

```bash
claude mcp add factorio --env FAI_RCON_PASSWORD_FILE=/path/to/server/rcon.pw -- /path/to/fai-mcp
```

<details>
<summary>Manual <code>mcpServers</code> JSON config (Claude Desktop / Cursor)</summary>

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

## In the game

More prompt examples from starter base to Space Age planets live in [docs/EXAMPLES.md](docs/EXAMPLES.md).

| Input / Setting | What it does |
| :--- | :--- |
| `@ai <goal>` | Give tasks in chat (for example, `@ai build 30/min red science` or `@ai add solar power`) |
| `/fai-status` · `/fai-help` | Check active build jobs, connection status, and available commands |
| `[AI_ZONE]` · `[NO_AI]` | Map tags marking where the AI is allowed or forbidden to build |
| `[TAP:iron-plate]` | Map tag marking an existing belt or chest as a supply point for new lines |
| `fai-human-margin` | Map mod setting (*Settings → Mod settings → Map*) for how much space to leave around player builds |

## MCP tools

`fai-mcp` exposes 15 tools split across reading base state and ratios, planning factories and space platforms, and running builds in the game. Full schemas live in [docs/TOOLS.md](docs/TOOLS.md).

<details>
<summary>All 15 tools</summary>

| Group | Tool | What it does |
| :--- | :--- | :--- |
| **World & ratios** | `world_observe` | Read base state: resources, audits, supply points, bottlenecks, planets, hazards |
| | `world_events` | Read recent game events: chat, build progress, shortages, attacks, finished research |
| | `world_context` | Switch planet or district, create districts, start a main bus |
| | `calc_ratio` | Calculate recipes, belt counts, modules, beacons, and power draw |
| **Planning & space** | `plan_factory` | Plan or build production, science, power, nuclear, malls, bot cells, and quality lines |
| | `plan_logistics` | Mining, power poles, rails, robot networks, and supply links between districts |
| | `plan_terrain` | Landfill, foundations, and planet-specific flooring |
| | `plan_defense` | Turrets, walls, and hazard protection on planets and space platforms |
| | `evolve_factory` | Upgrade machines, insert modules, add beacons, and retrofit existing lines |
| | `space_ops` | Space platforms, rocket launches, schedules, routes, and item quotas |
| **Execution & co-op** | `execute_plan` | Run plans step by step, check job progress, queue research, and resume paused jobs |
| | `bootstrap_starter` | Build a starter base from scratch, then expand onto other planets |
| | `satisfy_research_trigger` | Complete trigger technologies through normal gameplay without cheats |
| | `manage_engineers` | Manage authorized virtual engineers and character control |
| | `chat_player` | Post progress updates or ask questions in game chat |

</details>

## Configuration

`fai setup` creates `server/config.toml` and `server/rcon.pw` from `server/config.example.toml`. Any setting can also be overridden with `FAI_*` environment variables:

- `build_mode`: `ghost`, `character`, `character_free`, or `instant`
- `[rcon]`: `host`, `port`, `password`, `password_file`, `transport` (`fai-command` or `silent-command`)
- `[agent]`: `provider` (for example `"auto"`), `model`, `base_url`, `api_key`, `chat_only`, `allowed_players`, `max_session_tokens`, `max_daily_tokens`

<details>
<summary>Supported LLM providers and API key variables (7 providers)</summary>

| Provider | `--provider` / `provider` | Environment variable |
| :--- | :--- | :--- |
| DeepSeek | `deepseek` | `DEEPSEEK_API_KEY` |
| OpenAI | `openai` | `OPENAI_API_KEY` |
| Anthropic | `anthropic` | `ANTHROPIC_API_KEY` |
| Google Gemini | `gemini` | `GEMINI_API_KEY` or `GOOGLE_API_KEY` |
| OpenRouter | `auto` (or `--base-url https://openrouter.ai/api/v1`) | `OPENROUTER_API_KEY` |
| OpenCode Go | `opencode-go` | `OPENCODE_API_KEY` |
| OpenAI-compatible | `openai` with a base URL | `FAI_LLM_API_KEY`, or `--api-key` |

For copyable setup examples and token guardrails, see [Configure an LLM provider](docs/LLM_PROVIDERS.md).

For a custom endpoint, set the URL and key the same way: `FAI_LLM_BASE_URL` with `FAI_LLM_API_KEY`, both in `config.toml`, or `--base-url` with `--api-key`. When the URL changes, a key from another source is dropped, so pairing `FAI_LLM_API_KEY` with `--base-url` sends no key.

</details>

<details>
<summary>Building from source and repository layout</summary>

Needs stable Rust, CMake, and a C++ compiler (see [docs/BUILDING.md](docs/BUILDING.md)):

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
| `rust/` | Core library, CLI binaries (`fai*`), tests, examples, and bundled game data (`rust/assets`) |
| `mod/` | `factorio_ai_bridge`, the Lua mod running inside Factorio |
| `native/` | Optional COPT solver bindings |
| `server/` | Runtime directory: `config.example.toml`, generated `config.toml`, `rcon.pw`, and world ledgers |
| `scripts/` | Windows setup and dedicated-server helper scripts |
| `docs/` | Architecture, benchmarks, launcher guide, build instructions, and tool schemas |

</details>

## Contributing

Questions, ideas, and factory screenshots are welcome in [Discussions](https://github.com/saudademjj/factorio-ai-commander-space-age/discussions). You do not need to install Rust to help: browse [`no-rust`](https://github.com/saudademjj/factorio-ai-commander-space-age/issues?q=is%3Aissue+is%3Aopen+label%3A%22no-rust%22) issues for docs, translations, and prompt examples, or pick any [`good first issue`](https://github.com/saudademjj/factorio-ai-commander-space-age/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22) (Rust work can run directly in GitHub Codespaces via `.devcontainer/devcontainer.json`). See [CONTRIBUTING.md](CONTRIBUTING.md) for details.

This project started as the [Python edition](https://github.com/saudademjj/factorio-ai-commander). Thanks to everyone who [contributed there](https://github.com/saudademjj/factorio-ai-commander/graphs/contributors).

## License

[MIT](LICENSE) © saudademjj

*Factorio* is a trademark of Wube Software Ltd. This project is not affiliated with or endorsed by Wube Software.
