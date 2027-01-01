# Troubleshooting

Start with two read-only diagnostic commands before changing files or opening an issue:

```bash
fai doctor --json
fai-rcon ping
```

If you are checking a modified Lua mod, also run:

```bash
fai check-mod
```

---

## RCON connection refused or timeout

- **Symptom**: `fai doctor`, `fai-rcon ping`, or `fai agent` reports connection refused, authentication failed, or timeout on port `27015`.
- **Cause**: Factorio was not started with RCON enabled, RCON is bound to a different host/port, or `server/rcon.pw` does not match the password passed to Factorio.
- **Fix**:
  1. Confirm Factorio is running a hosted multiplayer save or dedicated server with `--rcon-bind 127.0.0.1:27015` and `--rcon-password` matching `server/rcon.pw`.
  2. If using the Steam/desktop client on Windows, re-run `fai setup -y --enable-client-rcon` and restart Factorio, or use `fai-launcher.exe`.
  3. Check `[rcon]` in `server/config.toml` and any `FAI_RCON_HOST`, `FAI_RCON_PORT`, `FAI_RCON_PASSWORD`, or `FAI_RCON_PASSWORD_FILE` environment variables.
  4. Verify with `fai-rcon ping`.

## Mod missing or version mismatch

- **Symptom**: `fai doctor` reports `factorio_ai_bridge` is missing, disabled, or running a different version than `0.2.10`, or multiplayer join fails with a mod mismatch.
- **Cause**: The mod zip/folder is not installed in the active Factorio `mods` directory, not enabled in `mod-list.json`, or the client and server have different copies.
- **Fix**:
  1. Run `fai setup` (or copy `mod/factorio_ai_bridge` / `factorio_ai_bridge_0.2.10.zip` from the release package into the Factorio `mods` directory).
  2. Open Factorio -> **Mods** and ensure **Factorio AI Bridge** (`0.2.10`) is checked, then restart Factorio.
  3. For multiplayer, make sure both the host/dedicated server and every joining player have the exact same version enabled.
  4. Confirm `fai-rcon ping` returns `"mod":"0.2.10"`.

## Space Age DLC mismatch between save and launcher

- **Symptom**: The save fails to load in `fai-launcher.exe` with missing prototypes (`space-age`, `elevated-rails`, `quality`) or extra DLC warnings.
- **Cause**: The Space Age toggle in the launcher does not match whether the save was created with the Space Age expansion enabled.
- **Fix**:
  1. In `fai-launcher.exe`, toggle the Space Age checkbox to match the save file.
  2. If the save uses extra third-party mods, select the `mod-list.json` from the folder containing those mods before clicking Start.
  3. Open **Data and logs**（「資料與日誌」）and check the Factorio server log if a specific mod dependency is still missing.

## Multiplayer friends cannot join

- **Symptom**: Local **Join game** works, but friends time out when connecting to your host.
- **Cause**: Factorio's game UDP port (`34197` by default) is blocked by Windows Firewall, router NAT, or a different port was configured in the launcher.
- **Fix**:
  1. Allow incoming **UDP** traffic on port `34197` (or the custom UDP port set in `fai-launcher.exe`) in Windows Defender Firewall.
  2. Forward UDP `34197` on your router if friends connect over the public internet, or use a private mesh VPN / LAN address.
  3. Keep RCON TCP port `27015` bound to `127.0.0.1` unless you explicitly need remote agent access over a private network or SSH tunnel.

## Switched to another save and build state looks wrong

- **Symptom**: After loading a different save on the same server, the AI references old zones, jobs, or blueprints that do not exist in the current map.
- **Cause**: The commander ledger (`server/worlds/*.world.json` / `server/base_state.json`) still holds receipts and job IDs from the previous save.
- **Fix**:
  1. In `fai-launcher.exe` (connect mode), enter a new **save code**（「存檔代號」）whenever switching saves on the same host.
  2. On the CLI or MCP, point `FAI_STATE_FILE` (or a separate `FAI_CONFIG`) at a new path for each save.
  3. Always back up and restore a Factorio save together with its matching ledger directory.

## MCP client cannot launch `fai-mcp` or sees no tools

- **Symptom**: Claude Desktop, Cursor, VS Code, or Windsurf reports server startup error or disconnects immediately.
- **Cause**: Relative path used for `command`, missing executable bit on Linux/macOS, or wrong JSON root key (`servers` vs `mcpServers`).
- **Fix**:
  1. Use an absolute path to `fai-mcp` / `fai-mcp.exe` in the MCP config (see [docs/MCP_CLIENTS.md](MCP_CLIENTS.md)).
  2. On Linux/macOS, confirm `chmod +x /path/to/fai-mcp`.
  3. Test `fai-mcp` directly from a terminal: pipe an initialize request or verify `fai doctor --json` passes with the exact same `FAI_CONFIG` and `FAI_RCON_PASSWORD_FILE` values.

## Custom LLM endpoint returns 401 Unauthorized

- **Symptom**: `fai agent` sends requests to your custom `--base-url` / `FAI_LLM_BASE_URL` without an API key and fails with 401.
- **Cause**: When the endpoint URL changes, keys loaded from a different configuration source are intentionally dropped to prevent leaking keys to another host.
- **Fix**: Provide both the URL and key from the **same** source:
  - both as env vars (`FAI_LLM_BASE_URL` and `FAI_LLM_API_KEY`),
  - both in `server/config.toml` under `[agent]`, or
  - both on the command line (`--base-url` and `--api-key`).

## Before opening a bug report

Run `fai doctor --json` and `fai-rcon ping`, strip any API keys or RCON passwords from the output, and attach the result along with your Factorio version, `factorio_ai_bridge` version, and build mode (`ghost` / `character` / `character_free` / `instant`).
