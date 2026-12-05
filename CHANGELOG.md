# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

- `docs/BENCHMARKS.md` and `bench/mcp-bench.sh`: startup time, memory and install size compared with the
  Python version, with steps to reproduce.

## [0.2.0] - 2026-12-05

First public version of the Rust implementation.

- Native `fai` CLI, MCP server (`fai-mcp`), in-game agent (`fai-agent`), RCON self-test (`fai-rcon`) and Windows
  launcher (`fai-launcher`).
- `factorio_ai_bridge` mod 0.2.7 for Factorio 2.1 and Space Age.
- 15 tools shared by MCP and the agent, covering observation, planning, logistics, terrain, defense, upgrades,
  space platforms and execution.
