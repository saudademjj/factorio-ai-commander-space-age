# Building, packaging and running

## Prerequisites

To skip local toolchain setup, open the repository in **GitHub Codespaces** (uses [`.devcontainer/devcontainer.json`](../.devcontainer/devcontainer.json) with Rust, CMake, and C++ pre-installed).

For local builds:

- The stable Rust toolchain (`rustup`).
- CMake and a C++ compiler. They build the bundled HiGHS solver.
- On Windows: Visual Studio C++ Build Tools (MSVC). The CMake bundled with the Build Tools works when `CMAKE`
  points to it. If the bindings need it, install LLVM and point `LIBCLANG_PATH` at the folder with `libclang.dll`.
  Without MSVC, `rust/scripts/cargo.ps1` falls back to the GNU toolchain with MSYS2 (`C:\msys64\mingw64`).

## Build and test

Linux:

```bash
cd rust
cargo build --release --locked --bins
cargo test --locked --all-targets
```

Windows (PowerShell):

```powershell
pwsh -NoProfile -File rust/scripts/cargo.ps1 build --release --locked --bins
pwsh -NoProfile -File rust/scripts/cargo.ps1 test --release --locked --all-targets
```

`cargo.ps1` prefers MSVC and links the C runtime statically, so the executables need no VC++ redistributable.
Set `FAI_TOOLCHAIN=gnu` or `msvc` to force a toolchain.

Check the Lua mod for Factorio 2.1 API and multiplayer rules:

```bash
rust/target/release/fai check-mod
```

## Packages

| Command | Output |
|---|---|
| `fai pack-mod --out dist` | `factorio_ai_bridge_<version>.zip` in the official mod format |
| `fai pack-windows --out dist` | `factorio-ai-commander-space-age-<version>-windows-x64.zip`: the executables, the mod, the config template, setup scripts and these docs |
| `fai pack-release --out dist --windows-package <zip>` | `factorio-ai-commander-space-age-<version>-full.zip`: the full source, optionally including a Windows package |

The program packages use the version in `rust/Cargo.toml`; the mod zip uses the version in the mod's `info.json`.
After a release build, `rust/scripts/package-windows.ps1 -OutDirectory dist` runs `fai pack-windows` on the built executables.

Pushing a tag `v<version>` that matches `rust/Cargo.toml` runs the release workflow, which builds prebuilt packages for
Windows x64, Linux x64, and macOS arm64 along with the standalone mod zip, and publishes them on the
[Releases](https://github.com/saudademjj/factorio-ai-commander-space-age/releases) page.

## Recipe solver: HiGHS or COPT

Recipe planning uses an installed and licensed COPT 8 when it is available, and otherwise falls back to the
bundled HiGHS automatically. `FAI_SOLVER=copt` or `FAI_SOLVER=highs` forces one, and `fai doctor` reports which is
active.

On Windows the default COPT location is `C:\Program Files\copt80`; set `COPT_HOME` for a different location.
Install a valid COPT 8 license for the account and machine that run the solver; see the
[COPT installation guide](https://guide.coap.online/copt/en-doc/install.html#installing-license). Packages do
not include COPT or a license. Starting the CLI or listing MCP tools does not check the license, so run a small
production plan after setup to confirm it works.

## Running against a test copy

1. Start Factorio 2.1 with a copy of your save and the bundled mod. Bind RCON to localhost and protect the password.
2. Copy `server/config.example.toml` to `server/config.toml`, or point `FAI_CONFIG` at a separate config file.
   Point `FAI_STATE_FILE` at a scratch location while testing. Never share the runtime config or the password file.
3. Check the connection with `fai --help`, `fai doctor --json` and `fai-rcon ping`. Point a stdio MCP client at
   the absolute path of `fai-mcp`.
4. Watch the game's job status to confirm construction, and check input supply and production rates separately.
   The ledger records the construction mode. Instant construction keeps normal research unless you set
   `instant_research = true`.
5. To release an unfinished plan after its outstanding jobs are reconciled, call `execute_plan` with
   `options.action = "abandon_plan"` and the plan id. Built entities stay in the world.
6. Run `fai-agent --help` for the agent. Model credentials and optional usage limits are in the `[agent]` section
   of the config.

## Backups

Back up the Factorio save and the whole ledger directory together. Job ids and receipts are paired, so never mix
a newer ledger with an older save.
