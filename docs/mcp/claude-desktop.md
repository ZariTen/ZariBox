# Claude Desktop

Connect `zaribox-mcp` to Claude Desktop so Claude can manage AgentBoxes under one project root.

## 1. Prepare the project

```bash
cd /absolute/path/to/project
zaribox init --agent
zaribox validate agentbox.yaml
zaribox create agentbox.yaml
```

Use this directory's **absolute** path for `ZARIBOX_MCP_ROOT`.

## 2. Edit Claude's config

Config file locations:

| Platform | Path |
| --- | --- |
| Linux | `~/.config/Claude/claude_desktop_config.json` |
| macOS | `~/Library/Application Support/Claude/claude_desktop_config.json` |

Add or merge this `mcpServers` entry:

```json
{
  "mcpServers": {
    "zaribox": {
      "command": "zaribox-mcp",
      "env": {
        "ZARIBOX_MCP_ROOT": "/absolute/path/to/project"
      }
    }
  }
}
```

Make sure `zaribox-mcp` is on the `PATH` visible to Claude Desktop (for example `~/.local/bin` after `./install.sh install`), or pass its absolute path.

### Without installing (Nix)

```json
{
  "mcpServers": {
    "zaribox": {
      "command": "nix",
      "args": ["run", "github:ZariTen/ZariBox#zaribox-mcp"],
      "env": {
        "ZARIBOX_MCP_ROOT": "/absolute/path/to/project"
      }
    }
  }
}
```

Optional `env` settings:

- `"ZARIBOX_MCP_READ_ONLY": "true"` to allow only inspection tools (`validate`, `plan`, `status`, `list`).
- `"ZARIBOX_MCP_MAX_TIMEOUT": "1800"` to raise the exec timeout cap in seconds (default: `900`).

Restart Claude Desktop after saving the file.

## 3. Use it

Claude should list tools such as `zaribox_status` and `zaribox_exec` for the configured root. Follow `zaribox_validate` -> `zaribox_plan` -> `zaribox_create` before running commands. The server does not expose `enter`, DevBox manifests, or host-home mounts.
