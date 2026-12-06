# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

- Reject explicit `--flag=value` syntax on boolean CLI flags in `core::argparse` instead of silently ignoring the value, and add unit tests for `argparse`.
- Update `mod/factorio_ai_bridge/info.json` with an English description and `homepage` link for Factorio Mod Portal readiness.
- Strip symbols in Rust release builds (`strip = "symbols"`), fill out `rust/Cargo.toml` package metadata, and add Linux x64 and macOS arm64 prebuilt packages to the release workflow.
- Add macOS verification and Clippy checks to CI.
- Add `docs/MCP_CLIENTS.md`, `docs/EXAMPLES.md`, `docs/TROUBLESHOOTING.md`, and `docs/WINDOWS_LAUNCHER.zh-CN.md`.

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

[Unreleased]: https://github.com/saudademjj/factorio-ai-commander-space-age/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/saudademjj/factorio-ai-commander-space-age/releases/tag/v0.2.0
