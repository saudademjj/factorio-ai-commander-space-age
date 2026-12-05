# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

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
