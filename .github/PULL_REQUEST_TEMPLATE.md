<!-- English or Chinese is fine. Please read CONTRIBUTING.md before opening a PR. -->

## What changed

<!-- One or two sentences describing what this PR does. -->

## Why

<!-- Link the issue if there is one, for example: Closes #12 -->

## How it was tested

- [ ] `cargo test --locked --all-targets` passes (Windows: `pwsh -NoProfile -File rust/scripts/cargo.ps1 test --locked --all-targets`)
- [ ] Added or updated tests covering this change
- [ ] `fai check-mod` passes (if files under `mod/` changed)
- [ ] Tested in Factorio (if in-game behavior changed; note Factorio version, base game or Space Age, and build mode below)

<!-- Summarize what you ran and what you observed, or note "offline tests only". -->

## Checklist

- [ ] Focused on one topic, with no unrelated reformatting
- [ ] Follows the layer rules in `docs/ARCHITECTURE.md` (lower layers only, no I/O in `geometry`)
- [ ] Keeps safety rules intact: never modifies or damages player builds, keeps the Lua mod deterministic, and adds no cheats to normal play
- [ ] Updated `rust/assets/mcp_tools.json`, agent prompt, and `docs/TOOLS.md` (if tool parameters changed)
- [ ] Bumped the version in `mod/factorio_ai_bridge/info.json` (if files under `mod/` changed)
- [ ] Contains no API keys, RCON passwords, local paths, or private server addresses
