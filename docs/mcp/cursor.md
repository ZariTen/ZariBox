# Cursor

Connect `zaribox-mcp` to Cursor so agents can manage AgentBoxes under one project root.

## 1. Prepare the project

```bash
cd /absolute/path/to/project
zaribox init --agent
zaribox validate agentbox.yaml
zaribox create agentbox.yaml
```

Use this directory's **absolute** path for `ZARIBOX_MCP_ROOT`. Relative paths can resolve against the wrong working directory when Cursor starts the server.

## 2. Configure Cursor

Add a server entry to `.cursor/mcp.json` (project-scoped) or your user MCP settings:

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

Make sure `zaribox-mcp` is on the `PATH` Cursor inherits (for example `~/.local/bin` after `./install.sh install`), or pass its absolute path.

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

## 3. Use it

Reload MCP servers in Cursor. The agent should see tools such as `zaribox_plan`, `zaribox_create`, and `zaribox_exec`. Follow `zaribox_validate` -> `zaribox_plan` -> `zaribox_create` before `zaribox_exec`. Destructive updates require `allow_destructive=true`; removal requires `confirm=true`.
