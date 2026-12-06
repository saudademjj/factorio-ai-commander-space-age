# MCP client setup

`fai-mcp` is a stdio Model Context Protocol (MCP) server that exposes the 15 tools listed in [docs/TOOLS.md](TOOLS.md).

Before configuring a client:

1. Run `fai setup` once to install the Lua mod and generate `server/config.toml` and `server/rcon.pw`.
2. Always use the **full absolute path** to `fai-mcp.exe` (Windows) or `fai-mcp` (Linux/macOS). Most GUI clients do not inherit your shell `PATH`.
3. `fai-mcp` reads runtime settings from environment variables:
   - `FAI_RCON_PASSWORD_FILE`: absolute path to `server/rcon.pw`
   - `FAI_CONFIG`: optional absolute path to a custom `config.toml` (defaults to `<install_root>/server/config.toml`)
   - `FAI_HOME`: optional override for the install root if you move `fai-mcp` out of the unpacked folder

Note: `--config` is supported by `fai`, `fai-setup`, and `fai-agent`. For `fai-mcp`, pass `FAI_CONFIG` in the MCP server `env` block.

## Claude Desktop

Automatic setup:

```bash
fai setup --write-mcp claude-desktop
```

Manual config file locations:

- Windows: `%APPDATA%\Claude\claude_desktop_config.json`
- macOS: `~/Library/Application Support/Claude/claude_desktop_config.json`
- Linux: `~/.config/Claude/claude_desktop_config.json`

Windows example:

```json
{
  "mcpServers": {
    "factorio": {
      "command": "C:\\path\\to\\factorio-ai-commander\\fai-mcp.exe",
      "env": {
        "FAI_CONFIG": "C:\\path\\to\\factorio-ai-commander\\server\\config.toml",
        "FAI_RCON_PASSWORD_FILE": "C:\\path\\to\\factorio-ai-commander\\server\\rcon.pw"
      }
    }
  }
}
```

Linux / macOS example:

```json
{
  "mcpServers": {
    "factorio": {
      "command": "/path/to/factorio-ai-commander/fai-mcp",
      "env": {
        "FAI_CONFIG": "/path/to/factorio-ai-commander/server/config.toml",
        "FAI_RCON_PASSWORD_FILE": "/path/to/factorio-ai-commander/server/rcon.pw"
      }
    }
  }
}
```

Restart Claude Desktop after saving the file.

## Claude Code

Linux / macOS:

```bash
claude mcp add factorio \
  --env FAI_CONFIG=/path/to/factorio-ai-commander/server/config.toml \
  --env FAI_RCON_PASSWORD_FILE=/path/to/factorio-ai-commander/server/rcon.pw \
  -- /path/to/factorio-ai-commander/fai-mcp
```

Windows (PowerShell):

```powershell
claude mcp add factorio `
  --env FAI_CONFIG=C:\path\to\factorio-ai-commander\server\config.toml `
  --env FAI_RCON_PASSWORD_FILE=C:\path\to\factorio-ai-commander\server\rcon.pw `
  -- C:\path\to\factorio-ai-commander\fai-mcp.exe
```

Check registered servers with `claude mcp list`.

## Cursor

Automatic setup:

```bash
fai setup --write-mcp cursor
```

Manual config in `~/.cursor/mcp.json` (global) or `<project>/.cursor/mcp.json` (workspace):

```json
{
  "mcpServers": {
    "factorio": {
      "command": "/path/to/factorio-ai-commander/fai-mcp",
      "env": {
        "FAI_CONFIG": "/path/to/factorio-ai-commander/server/config.toml",
        "FAI_RCON_PASSWORD_FILE": "/path/to/factorio-ai-commander/server/rcon.pw"
      }
    }
  }
}
```

On Windows, replace the command and env paths with `C:\\...\\fai-mcp.exe` and `C:\\...\\server\\...`.

## VS Code (GitHub Copilot MCP)

Create or edit `.vscode/mcp.json` in your workspace (or user MCP settings):

```json
{
  "servers": {
    "factorio": {
      "type": "stdio",
      "command": "/path/to/factorio-ai-commander/fai-mcp",
      "env": {
        "FAI_CONFIG": "/path/to/factorio-ai-commander/server/config.toml",
        "FAI_RCON_PASSWORD_FILE": "/path/to/factorio-ai-commander/server/rcon.pw"
      }
    }
  }
}
```

Notice that VS Code uses `"servers"` with `"type": "stdio"`, not `"mcpServers"`.

## Windsurf

Edit `~/.codeium/windsurf/mcp_config.json`:

```json
{
  "mcpServers": {
    "factorio": {
      "command": "/path/to/factorio-ai-commander/fai-mcp",
      "env": {
        "FAI_CONFIG": "/path/to/factorio-ai-commander/server/config.toml",
        "FAI_RCON_PASSWORD_FILE": "/path/to/factorio-ai-commander/server/rcon.pw"
      }
    }
  }
}
```

Reload Windsurf MCP servers from the Cascade MCP panel after saving.

## Verify the connection

1. Confirm the local Factorio host, mod version, and RCON link first:

```bash
fai doctor --json
fai-rcon ping
```

2. In your MCP client, test two read-only tools before asking the AI to build anything:
   - Offline solver check (does not even need Factorio running): ask the client to call `calc_ratio` with `product: "automation-science-pack"` and `rate: 30`.
   - Live game check (Factorio running with RCON open): ask the client to call `world_observe` with `scope: "dashboard"`.

If the client fails to start `fai-mcp` or RCON times out, see [docs/TROUBLESHOOTING.md](TROUBLESHOOTING.md).
