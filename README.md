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

</div>

---

Factorio AI Commander puts an AI engineer into your game. Type what you want in chat, for example
`@ai build 0.5/s green science`, and it reads the map, works out the ratios, picks a site, lays out the
production lines and then walks over with its own character to build them. No cheats are needed, and
achievements stay enabled.

The project has two parts that talk over RCON:

- **`fai`**: native Rust programs (a CLI, an MCP server, an in-game agent and a Windows launcher) that
  perceive the world, plan, and drive construction.
- **`factorio_ai_bridge`**: a small Lua mod inside the game that executes the work safely and deterministically.

> **Status:** under active development. The Rust implementation is being validated with long from-scratch
> Space Age games on Windows. Expect rough edges, and back up your saves.

## Highlights

- **Two ways to give orders.** Talk to it in game chat with `@ai`, or drive it from any MCP client
  (Claude Desktop, Cursor, Claude Code and others). Both use the same 15 tools.
- **Builds like a player.** It can build by hand with its own character (`character` mode), place ghosts for
  robots (`ghost`), or build instantly for testing (`instant`). Commands go through the mod's `/fai` channel,
  which keeps achievements enabled.
- **Respects your base.** It builds only on empty ground, keeps a configurable margin from player buildings and
  never removes your entities. Mark build areas with `[AI_ZONE]` map tags and no-go areas with `[NO_AI]`.
- **Plans whole factories.** Ratio calculation, main-bus layout, mining and fluid supply, trains, robot
  networks, power, nuclear, defense, terrain work, upgrades and modules.
- **Goes to space.** Rockets, space platforms, interplanetary routes and planet-specific rules for Vulcanus,
  Fulgora, Gleba and Aquilo.
- **Multiplayer-safe.** The mod stays deterministic, so friends can join and leave while the AI is building.
- **Bring your own model.** DeepSeek, OpenAI, Anthropic, Gemini, OpenRouter, OpenCode Go, or any
  OpenAI-compatible endpoint (including a local Ollama).
- **Native and self-contained.** Single executables with no runtime to install. Recipe optimization uses the
  bundled HiGHS solver, or COPT 8 when it is installed and licensed.

## How it works

```
 Factorio 2.1 (game or dedicated server)
   └─ factorio_ai_bridge (Lua mod) ── build queue, character control, events, scans
          ▲
          │ RCON (/fai JSON-RPC)
          ▼
 fai (Rust) ── perception → world ledger → planning → logistics → execution
   ├─ fai-agent  ◄── LLM (DeepSeek / OpenAI / Anthropic / Gemini / ...)   ← "@ai ..." in chat
   ├─ fai-mcp    ◄── MCP clients (Claude Desktop, Cursor, Claude Code, ...)
   └─ fai-launcher (Windows GUI): starts a local server and the agent
```

The commander keeps one ledger per planet as the single source of truth, plans in fixed-boundary districts,
and executes plans step by step with barriers and completion hooks. See
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the module layout.

## Why Rust

The commander started as a Python project,
[factorio-ai-commander](https://github.com/saudademjj/factorio-ai-commander). This Rust version has all 14 of its
tools plus a new one, gives the same answers on our comparison cases, and ships as a single native executable.
Measured on the same machine:

| | Python version | Rust version |
|---|---|---|
| MCP server start until the tool list is ready | 854 ms | **157 ms** (5.4× faster) |
| Peak memory after one planning call | 144 MB | **20 MB** (86% less) |
| What you install | Python 3.11+ and 31 packages (219 MB) | **one executable**, 18 MB after `strip` on Linux |

These are medians of 10 fresh runs per version without a game connected. They measure the commander itself, not
how fast the AI answers in game, which mostly depends on the language model. Method and how to reproduce:
[docs/BENCHMARKS.md](docs/BENCHMARKS.md).

## Quick start

Step-by-step guides, the configuration reference and troubleshooting are in the
[Wiki](https://github.com/saudademjj/factorio-ai-commander-space-age/wiki).

### Windows launcher (easiest)

1. Download `factorio-ai-commander-space-age-<version>-windows-x64.zip` from the
   [Releases](https://github.com/saudademjj/factorio-ai-commander-space-age/releases) page, or build it yourself
   ([docs/BUILDING.md](docs/BUILDING.md)).
2. Extract the ZIP and double-click **`fai-launcher.exe`**.
3. Choose to host a server on this PC or attach to an existing one, enter your model API key, and press start.
4. Join the game and type `@ai` followed by what you want.

Details: [docs/WINDOWS_LAUNCHER.md](docs/WINDOWS_LAUNCHER.md).

### Command line (Windows or Linux)

```bash
# 1. Install and enable the mod, generate RCON and config files, print the MCP config
fai setup
#    non-interactive, also enables client RCON and writes the Claude Desktop config:
#    fai setup -y --enable-client-rcon --write-mcp claude-desktop

# 2. Start Factorio: Multiplayer → Host saved game (or run a dedicated server with RCON)

# 3. Check everything
fai doctor

# 4. Talk to it in game chat
fai agent
```

`fai-setup`, `fai-agent`, `fai-mcp` and `fai-rcon` are standalone executables for the same entry points.
Run any of them with `--help` for all options.

### Use it from an MCP client

`fai setup --write-mcp claude-desktop` (or `cursor`) writes the config for you. To do it by hand, point a stdio
MCP server at `fai-mcp`:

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

With Claude Code: `claude mcp add factorio --env FAI_RCON_PASSWORD_FILE=/path/to/server/rcon.pw -- /path/to/fai-mcp`.

## In the game

- `@ai <anything>` in chat talks to the agent, for example `@ai build 30/min red science` or
  `@ai add solar power`.
- `/fai-status` shows the mod version, the AI character and build progress; `/fai-help` explains the map tags.
- Map tags: `[AI_ZONE]` marks where the AI may build, `[NO_AI]` marks areas it must avoid, and
  `[TAP:iron-plate]` shares one of your production lines so the AI can reuse that item.
- **Settings → Mod settings → Map** adjusts the build mode, the safety margin from player buildings
  (`fai-human-margin`), auto-supply, hand-crafting, self-defense and the respawn delay. Changes apply immediately.
- Virtual engineers are only added when a player asks for them; the AI never spawns more on its own.

## Configuration

`fai setup` creates `server/config.toml` and an RCON password file `server/rcon.pw`. The template with every
option is [`server/config.example.toml`](server/config.example.toml); `FAI_*` environment variables override it.

| Setting | Values |
|---|---|
| `build_mode` | `ghost` (robots or players build ghosts), `character` (the AI builds by hand), `character_free` (by hand, no materials), `instant` (testing) |
| `[rcon]` | `host`, `port`, `password` or `password_file`, `transport` (`fai-command` keeps achievements; `silent-command` disables them for that save) |
| `[agent]` | `provider`, `model`, `base_url`, `api_key`, `chat_only`, `allowed_players`, token limits |

Model providers and their key variables:

| Provider | `--provider` | API key variable |
|---|---|---|
| DeepSeek | `deepseek` | `DEEPSEEK_API_KEY` |
| OpenAI | `openai` | `OPENAI_API_KEY` |
| Anthropic | `anthropic` | `ANTHROPIC_API_KEY` |
| Google Gemini | `gemini` | `GEMINI_API_KEY` or `GOOGLE_API_KEY` |
| OpenRouter | `auto`, or `--base-url https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` |
| OpenCode Go | `opencode-go` | `OPENCODE_API_KEY` |
| Any OpenAI-compatible endpoint | `openai` with a base URL | `FAI_LLM_API_KEY`, or `--api-key` |

For a custom endpoint, set the URL and the key the same way: `FAI_LLM_BASE_URL` with `FAI_LLM_API_KEY`, both in
`config.toml`, or `--base-url` with `--api-key`. When the URL changes, a key configured for the old one is dropped, so
`FAI_LLM_API_KEY` together with `--base-url` sends no key.

`provider = "auto"` picks a provider from the base URL, the model name or the keys it finds. Set `max_session_tokens` and `max_daily_tokens` to cap
spending.

## Tools

The same 15 tools are exposed over MCP and to the in-game agent:

| Tool | Purpose |
|---|---|
| `world_observe` | Dashboard and queries: resources, audit, supply points, research bottlenecks, planets, hazards |
| `world_events` | Debounced game events: chat, build progress, shortages, attacks, research |
| `world_context` | Switch surface or district, create districts, initialise a main bus |
| `calc_ratio` | Production ratios, belt usage, modules and beacons, power |
| `plan_factory` | Plan or build production, research, power, nuclear, malls, robot cells, quality and more |
| `plan_logistics` | Mining, power links, rail, robot networks and supply ports between districts |
| `plan_terrain` | Landfill, foundations and planet-specific flooring |
| `plan_defense` | Defenses and hazard protection for every planet and for platforms |
| `evolve_factory` | Upgrades, modules, beacons and other changes to existing builds |
| `space_ops` | Space platforms, launches, schedules, routes and quotas |
| `execute_plan` | Run plans step by step; job status, research, resuming jobs |
| `bootstrap_starter` | Build a self-sufficient start from nothing, then planet bases |
| `satisfy_research_trigger` | Complete trigger technologies without cheats |
| `manage_engineers` | Player-authorised virtual engineers and character control |
| `chat_player` | Report progress or ask the player in game chat |

Parameters: [docs/TOOLS.md](docs/TOOLS.md).

## Building from source

You need the stable Rust toolchain, CMake and a C++ compiler (for the bundled HiGHS solver).

```bash
cd rust
cargo build --release --locked --bins
cargo test --locked --all-targets
```

On Windows use `pwsh -NoProfile -File rust/scripts/cargo.ps1 build --release --locked --bins`, which picks the
MSVC or GNU toolchain and links the C runtime statically. Packaging, COPT and the full Windows setup are in
[docs/BUILDING.md](docs/BUILDING.md).

## Project layout

```
rust/      Rust crate: library, binaries, tests, examples, bundled game data (rust/assets)
mod/       factorio_ai_bridge, the Lua mod that runs inside Factorio
native/    COPT solver bindings (optional at runtime)
server/    runtime folder: config template; your config.toml, rcon.pw and ledgers are created here
scripts/   Windows setup and dedicated-server helpers
docs/      user and developer documentation
```

## Contributing

Bug reports, ideas and pull requests are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md) first, and
follow our [Code of Conduct](CODE_OF_CONDUCT.md). To report a security issue, see [SECURITY.md](SECURITY.md).

### Contributors

<a href="https://github.com/saudademjj/factorio-ai-commander-space-age/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=saudademjj/factorio-ai-commander-space-age" alt="Contributors" />
</a>

The Rust version builds on the Python version. Thank you to everyone who contributed there:
[contributors to factorio-ai-commander](https://github.com/saudademjj/factorio-ai-commander/graphs/contributors).

## License

[MIT](LICENSE) © saudademjj

*Factorio* is a trademark of Wube Software Ltd. This project is not affiliated with or endorsed by Wube Software.
