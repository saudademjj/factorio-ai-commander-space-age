# Architecture

Factorio AI Commander is a Rust program (`rust/`) that controls Factorio through a Lua mod (`mod/`) over RCON.
This page describes how the code is organised. It is meant for contributors.

## Big picture

```
 MCP client ──► fai-mcp ─┐
 "@ai ..." in chat ──► fai-agent ──► LLM provider
                         ▼
               interface::registry (15 tools, one source for MCP and agent)
                         ▼
   perception ─► world (ledgers) ─► geometry / planning ─► logistics ─► execution
                         ▲                                            │
                         └───────────── RCON (/fai JSON-RPC) ◄────────┘
                                          ▲
                              factorio_ai_bridge (Lua mod in the game)
```

## Layers

The crate follows a strict layering: a module may only depend on layers below it.

| Layer | Module | Responsibility |
|---|---|---|
| L0 | `core` | Configuration, RCON client and bridge protocol, CLI (`setup`, `doctor`, `pack-*`, `check-mod`), logging, background tasks, shared types and errors |
| L1 | `rules` | Game data (recipes, machines, logistics constants) bundled from `rust/assets`, planet profiles, technology state |
| L2 | `perception` | Map scanning, an immutable capability profile, a low-overhead event watcher, compact dashboards and lane measurements |
| L3 | `world` | `WorldStore`, the single source of truth: one ledger per surface, spatial leases for districts and corridors, flow, power and asset ledgers, plans and execution units, migration of older ledgers |
| L4 | `geometry` | Pure functions with no I/O: layout templates, belt, pipe, rail and robot-network routers, the main-bus layout, the recipe solver, terrain and upgrade maths |
| L5-L8 | `logistics`, `execution` | Mining and fluid supply, rail and robot networks, interplanetary logistics; district planning, placement, power, defense, upgrades and the execution engine with barriers and deferred hooks |
| L9 | `interface` | The tool registry, the MCP server, the in-game agent and its model providers, observation and task tools |

Binaries in `rust/src/bin/`:

| Binary | What it is |
|---|---|
| `fai` | Main CLI: `setup`, `doctor`, `agent`, `pack-mod`, `check-mod`, `pack-windows`, `pack-release` |
| `fai-setup` | Shortcut for `fai setup` (used by `scripts/setup_windows.bat`) |
| `fai-agent` | The in-game natural-language agent |
| `fai-mcp` | MCP server over stdio |
| `fai-rcon` | RCON self-test |
| `fai-launcher` | Windows GUI that starts a local server and the agent, or attaches to an existing server |

## Safety rules

These hold everywhere in the code:

1. **No damage.** Build only on empty ground or over trees and rocks, keep `human_margin` tiles from player
   buildings, respect `[NO_AI]`, and never remove or change player entities.
2. **Multiplayer determinism.** The mod only does deterministic work, so clients stay in sync.
3. **No cheats by default.** The `/fai` command channel keeps achievements enabled.
4. **Engine physics.** Respect game limits such as fluid segment length and planet rules (for example, no
   stone bricks and mandatory heating on Aquilo).
5. **Player sovereignty.** Virtual engineers are only added when a player asks.
6. **Bounded context and serial writes.** Dashboards stay small, and ledger writes go through one lock.

## Data and state

- `rust/assets/` holds data compiled into the binaries: the Factorio 2.1 prototype exports for the base game and
  Space Age, the agent prompt, and the tool catalog. `FAI_GAME_DATA` can point at a different export.
- At runtime the commander uses the `server/` folder next to the installation (or `FAI_HOME`): `config.toml`,
  `rcon.pw` and the per-save ledgers live there. Back up the ledger together with the save it belongs to.

## Tests

- Unit tests live next to the code (`#[cfg(test)]`).
- `rust/tests/` holds integration tests for the agent, the MCP server and an offline Space Age regression suite
  with recorded fixtures in `rust/tests/fixtures/`.
- `rust/examples/` contains small probes and replays that are useful when debugging.
