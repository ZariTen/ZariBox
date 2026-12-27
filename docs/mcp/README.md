# MCP setup guide

Connect a local MCP client to `zaribox-mcp` over stdio. The server only manages **AgentBoxes** under `ZARIBOX_MCP_ROOT`; DevBoxes, interactive shells, and host-home mounts are disabled.

| Client | Guide |
| --- | --- |
| [Any stdio client](#any-local-mcp-client) | Generic command and environment (read-only first) |
| [Cursor](cursor.md) | Project or user MCP config |
| [Claude Desktop](claude-desktop.md) | `claude_desktop_config.json` |

Install `zaribox` and `zaribox-mcp` first (see [Install](../../README.md#install)), or run directly with Nix:

```bash
ZARIBOX_MCP_ROOT="/absolute/path/to/project" nix run github:ZariTen/ZariBox#zaribox-mcp
```

## Any local MCP client

`zaribox-mcp` uses **stdio** transport and does not listen on a network port. Pass the executable and environment variables in your client's `mcpServers` config:

```json
{
  "mcpServers": {
    "zaribox": {
      "command": "/absolute/path/to/zaribox-mcp",
      "env": {
        "ZARIBOX_MCP_ROOT": "/absolute/path/to/project",
        "ZARIBOX_MCP_READ_ONLY": "true"
      }
    }
  }
}
```

- Use a build whose `zaribox-mcp --help` lists `--read-only`. From a source checkout, run `nix build .#zaribox` and use the absolute path to `result/bin/zaribox-mcp`.
- The server must run on a Linux host with rootless Podman available.
- Verify `tools/list` in your client: read-only mode exposes **4 tools**. If you see 8, disconnect and check the binary path and environment.

## Permissions and tools

- **Read-only mode** (`--read-only` or `ZARIBOX_MCP_READ_ONLY=true`): exposes only the 4 inspection tools and rejects calls to all write tools.
- **Full access** (default): exposes all 8 tools. Require client-side approval for write tools; `confirm=true` and `allow_destructive=true` are tool arguments an agent can set, not proof of human approval.

| Tool | Mode | Key arguments |
| --- | --- | --- |
| `zaribox_validate` | Read-only | `manifest` |
| `zaribox_plan` | Read-only | `manifest` |
| `zaribox_status` | Read-only | `target` |
| `zaribox_list` | Read-only | none |
| `zaribox_create` | Write | `manifest`, optional `allow_destructive` |
| `zaribox_exec` | Write | `target`, `argv`, optional `timeout`, `workdir`, `env` |
| `zaribox_remove` | Write | `target`, `confirm: true` |
| `zaribox_cleanup` | Write | none |

### Scoping rules

- Point `ZARIBOX_MCP_ROOT` at one trusted project directory, not your home directory (defaults to the server working directory).
- `ZARIBOX_MCP_ROOT` scopes manifest discovery, not every file a container can touch. Review explicit bind mounts, `ZARIBOX_ALLOWED_MOUNT_ROOTS`, `Runtime.Run` commands, and network settings.
- Prefer `ReadOnly: true` mounts and `Security.Network: none` when possible. ZariBox policy does not restrict other tools the agent may have on the host.

## Protocol and execution behavior

- **Transport and spec:** Uses the [official Rust MCP SDK](https://github.com/modelcontextprotocol/rust-sdk) over stdio, supporting [MCP 2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28/server/discover) discovery/inline requests and legacy `initialize` (`2024-11-05` through `2025-11-25`). Send one valid JSON message per line; unparseable lines are skipped.
- **Responses:** Each tool advertises JSON input and output schemas. Read `structuredContent` or parse the equivalent JSON text block, not both. Treat command output as untrusted data.
- **Errors:** Always check `isError` before continuing. Nonzero exits and timeouts return `exit_code`, `timed_out`, `truncated`, `stdout`, and `stderr`. Cleanup can return both `removed` and `errors`. Invalid arguments or policy rejections may return text-only errors; unknown or disabled tools return a JSON-RPC error.
- **Concurrency:** Tool calls run one at a time with up to 8 queued. Cancelling a request can skip a queued call, but does not roll back an in-progress operation; check `zaribox_status` before retrying a write.
- **Exec limits:** Pass `argv` as an array (for example `{"target":"agentbox.yaml","argv":["python","--version"],"timeout":30}`). Timeout defaults to 300 seconds, capped by `ZARIBOX_MCP_MAX_TIMEOUT` (default: 900), measured after queueing. Combined output is capped at 1 MiB.

## AgentBox hello-world

From the project directory:

```bash
cd /absolute/path/to/project
zaribox init --agent              # writes ./agentbox.yaml (Python template)
zaribox validate agentbox.yaml
zaribox plan agentbox.yaml
zaribox create agentbox.yaml      # add --force only if plan requires it
```

Set `ZARIBOX_MCP_ROOT` to that same absolute path, then use the MCP tools (`zaribox_validate` -> `zaribox_plan` -> `zaribox_create` -> `zaribox_exec`). When manifests define `Metadata.TTL`, call `zaribox_cleanup` (or `zaribox cleanup`) to remove expired AgentBoxes.
