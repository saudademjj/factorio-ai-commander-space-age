# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Space Age campaign build `fixed-v113` (2026-12-17)

- Freighters check supplies before departure and can borrow stock reserved for other ships parked at the same home planet.
- `plan_logistics` with `kind="check_mines"` checks the current district in detail and reports depleted or underperforming mines elsewhere. Set `spec.all=true` for a full check across districts. With `repair=true`, this also expands the repair scope.
- Repairs clear lab spoilage, drain surplus stone into lava on Vulcanus and unblock scrap recycling loops on Fulgora.
- The campaign reached the end of stage 14 on this source snapshot. See the [campaign notes](README.md) for the four experimental branches and their playtest limits.

### Added

- `evolve_factory(action='electrify_smelting')` rebuilds a burner smelting line as a one-column electric line in its own bus slot. The module keeps its id, x, bus taps and feeds, so no lane or other module moves. The line's own mines and belts come down unless another line still taps them; in that case only the part in the new module's way is removed. A new ore mine is then built for the new inlet: right away in instant mode, otherwise the reply names the follow-up call. Belts and inserters that stay where the old module had them are rebuilt empty in instant mode, so leftover coal cannot block the ore. Call it without `module_id` to list candidates; pass `apply=false` to preview. The new line starts without modules or beacons, as the burner line had. It checks power headroom, district bounds and registered corridors first.
- The `plan_upgrade` / `upgrade_factory` report lists smelting lines that still burn coal once electric furnaces are researched (`electrify`).
- Dashboard: `unfed` lists built lines whose ore or coal inlets have no supply; `blocked` lists lines whose output nobody takes. `pwr` reports `spare_mw` at full load, dry boilers (`nofuel`, `nofuel_at`), and a `pwr_fix` hint naming the tool calls that fix them.
- `set_research` no longer fails when a prerequisite chain does not fit the queue. It queues what fits, keeps the target as a research goal, and tops up the queue as research finishes. Techs that a `front` request pushes out of the queue become goals too. `research_status` reports `goals`.

### Changed

- Smelting plans use electric furnaces by default once they are researched and the grid has headroom for them, counting requested modules and beacons. The plan warns when its electric furnaces need more power than is spare. The tech state is refreshed before planning.
- Both furnace columns of a smelting module can take ore and coal from one external inlet through a splitter, so one mine serves the module. Modules with beacons, heated rows, bus inputs, one column, or more input than one belt carries keep two inlets.
- Mining supply keeps a pocket in front of every unfed external inlet, so poles, belts and drills no longer block the inlets of neighbouring lines.
- While cliff explosives are locked, columns with cliffs count as taken when checking bus room.
- The research lab guard lets a plan through, with a warning, when an untapped science-pack lane already has enough spare for the new labs.

### Fixed

- Planning room checks no longer treat a pipeline that the program laid for another district as a wall: bus lanes jump it and modules go around it.
- `space_ops` `plan_platform` stops before building anything when the silo's district cannot grow far enough for the supply lines, and names the next step.
- Silo logistic coverage goes by the silo's center, as the game does. A finished depot link that stops short of the silo is now continued instead of being reported as done.
- Demolishing a chemical cell also clears the manifold pipes that led only to it. A fluid port is no longer placed against a pipe that already stands there.
- `evolve_factory` belt upgrades include belts that only the ledger records, such as the coal feeds of power stations. Repair accepts the upgraded tier.

## [0.2.1] - 2026-12-06

- Add Linux x64 (`linux-x64.tar.gz`) and macOS arm64 (`macos-arm64.tar.gz`) prebuilt CLI and MCP packages to GitHub Releases alongside Windows x64 and the standalone mod zip.
- Strip release symbols (`strip = "symbols"`) and fill out `rust/Cargo.toml` package metadata.
- Reject explicit `--flag=value` syntax on boolean CLI flags in `core::argparse` instead of silently ignoring the value, with unit tests.
- Update `mod/factorio_ai_bridge/info.json` with an English description and `homepage` link for Factorio Mod Portal readiness.
- Add `docs/WINDOWS_LAUNCHER.zh-CN.md` (with all 24 UI labels verified against `window.rs`, contributed in #17) and align the English and Traditional Chinese launcher guides to the same exact labels.
- Add `docs/MCP_CLIENTS.md`, `docs/EXAMPLES.md`, `docs/TROUBLESHOOTING.md`, `CONTRIBUTING.zh-CN.md`, and `.devcontainer/devcontainer.json` for one-click GitHub Codespaces setup.
- Expand CI with macOS verification, Clippy checks, faster Windows dev builds (`lld-link`), and docs-only fast paths.

## [0.2.0] - 2026-12-05

First public version of the Rust implementation.

- Native `fai` CLI, MCP server (`fai-mcp`), in-game agent (`fai-agent`), RCON self-test (`fai-rcon`) and Windows
  launcher (`fai-launcher`).
- `factorio_ai_bridge` mod 0.2.7 for Factorio 2.1 and Space Age.
- 15 tools shared by MCP and the agent, covering observation, planning, logistics, terrain, defense, upgrades,
  space platforms and execution.
- Windows x64 package `factorio-ai-commander-space-age-<version>-windows-x64.zip`, built and published by the
  release workflow when a version tag is pushed.
- `docs/BENCHMARKS.md` and `bench/mcp-bench.sh`: startup time, memory and install size compared with the
  Python version, with steps to reproduce.

[Unreleased]: https://github.com/saudademjj/factorio-ai-commander-space-age/compare/v0.2.1...HEAD
[0.2.1]: https://github.com/saudademjj/factorio-ai-commander-space-age/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/saudademjj/factorio-ai-commander-space-age/releases/tag/v0.2.0
