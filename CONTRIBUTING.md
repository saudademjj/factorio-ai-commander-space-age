# Contributing

**English** · [简体中文](CONTRIBUTING.zh-CN.md)

Thanks for your interest in Factorio AI Commander! Bug reports, ideas, documentation fixes, and code are all welcome. Issues, discussions, and pull requests may be written in English or Chinese.

By taking part you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Ways to help

- **Ask a question or share a factory.** Use [GitHub Discussions](https://github.com/saudademjj/factorio-ai-commander-space-age/discussions) for setup help, ideas, and screenshots.
- **Report a bug.** Use the bug report form and include the game version, the mod version, the build mode and
  the logs. A save or a minimal reproduction helps a lot.
- **Suggest a feature.** Describe the situation in the game and what you expected the AI to do.
- **Improve docs, examples, or translations (no Rust needed).** Documentation guides, `@ai` prompt examples, and Lua mod locale files (`mod/factorio_ai_bridge/locale/`) do not require installing Rust, CMake, or Factorio. You can edit them directly in the GitHub web editor and open a PR; CI runs all checks automatically. Browse [`no-rust`](https://github.com/saudademjj/factorio-ai-commander-space-age/issues?q=is%3Aissue+is%3Aopen+label%3A%22no-rust%22) issues to get started.
- **Write code.** Start with a [`good first issue`](https://github.com/saudademjj/factorio-ai-commander-space-age/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22). For anything larger than a small fix, open an issue first so we can agree on the approach.

Security problems should not be reported in public issues; see [SECURITY.md](SECURITY.md).

## Development setup

Docs and locale PRs do not need a local Rust toolchain at all.

For Rust changes, Factorio 2.1 is only needed for live in-game testing. You have two options:

### Option A: GitHub Codespaces (zero local setup)

Click **Code -> Codespaces -> Create codespace on main** on GitHub. The included [`.devcontainer/devcontainer.json`](.devcontainer/devcontainer.json) automatically installs stable Rust, CMake, and a C++ compiler (needed by the bundled HiGHS solver) and fetches crate dependencies for you.

### Option B: Local build

You need the stable Rust toolchain, CMake, and a C++ compiler.

```bash
git clone https://github.com/saudademjj/factorio-ai-commander-space-age.git
cd factorio-ai-commander-space-age/rust

# Fast iteration on a single module (skips building all 6 binaries):
cargo test --locked --lib argparse

# Full check before opening a PR:
cargo build --locked --bins
cargo test --locked --all-targets
```

On Windows, use `pwsh -NoProfile -File rust/scripts/cargo.ps1 <cargo arguments>`. More details are in
[docs/BUILDING.md](docs/BUILDING.md), and the code layout is described in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Making changes

- Keep each pull request to one topic, and keep unrelated reformatting out of it.
- Follow the layering in `docs/ARCHITECTURE.md`: a module only depends on layers below it, and `geometry` stays
  free of I/O.
- Keep the safety rules: never damage or remove player builds, keep the mod deterministic for multiplayer, and do
  not add cheats to normal play paths.
- Add or update tests. Planning and layout changes should come with a unit test or an offline regression fixture
  in `rust/tests/fixtures/`.
- If you change the Lua mod, run `fai check-mod` and bump the mod version in `mod/factorio_ai_bridge/info.json`.
- If you change a tool's parameters, keep `rust/assets/mcp_tools.json`, the agent prompt and `docs/TOOLS.md` in step.
- Match the style of the surrounding code. Run `cargo fmt` on new files.

## Commits and pull requests

- Write commit messages in the imperative mood with a short first line, for example
  `Fix lane feed when the bus crosses water`.
- Fill in the pull request template: what changed, why, and how you tested it. Mention whether you tested in a
  real game, and with which build mode.
- For Rust changes, run `cargo test --locked --all-targets` (locally or in Codespaces) before asking for review. Docs and locale PRs are checked automatically by GitHub Actions.

## License

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).
