# MCP client recipes

Short, copy-paste setups for connecting an MCP-capable client to `zaribox-mcp`. The server only manages **AgentBoxes** under `ZARIBOX_MCP_ROOT`; desktop boxes, interactive shells, and host-home mounts are intentionally unavailable.

| Client | Recipe |
| --- | --- |
| [Any stdio client](#any-local-mcp-client) | Generic command and environment, read-only first |
| [Cursor](cursor.md) | Project or user MCP config |
| [Claude Desktop](claude-desktop.md) | `claude_desktop_config.json` |

Install `zaribox` and `zaribox-mcp` first (see the [main README](../../README.md#install)), or run the server with Nix without installing:

```bash
ZARIBOX_MCP_ROOT="/absolute/path/to/project" nix run github:ZariTen/ZariBox#zaribox-mcp
```

## Any local MCP client

Use the client's **stdio** transport. Set the executable and environment separately; the server does not listen on a network port. Here is the common `mcpServers` configuration format. Clients with different configuration formats need the same command and environment, not a client-specific adapter.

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

Use a build that lists `--read-only` in `zaribox-mcp --help`; older builds may ignore unknown options. From a checkout, run `nix build .#zaribox` and use the absolute path to `result/bin/zaribox-mcp`. The process needs access to the Linux host with rootless Podman.

Check `tools/list` in the client: expect **four** tools in read-only mode. If you see eight, disconnect and check the executable and environment. Try asking: *Validate `agentbox.yaml`, preview the changes, and tell me whether anything would be replaced.*

## Choosing permissions

- **Inspection:** `--read-only` or `ZARIBOX_MCP_READ_ONLY=true` exposes `zaribox_validate`, `zaribox_plan`, `zaribox_status` and `zaribox_list`. The server rejects direct calls to every other tool.
- **Full access (default for compatibility):** omit the flag and environment setting to also allow `zaribox_create`, `zaribox_exec`, `zaribox_remove` and `zaribox_cleanup`. Use client-side approval for these tools. `confirm=true` and `allow_destructive=true` are arguments an agent can set, not proof of human consent.

Set `ZARIBOX_MCP_ROOT` to one trusted project, not your home. It defaults to the server's working directory. The root scopes manifest discovery, not all file access: review explicit mounts, `ZARIBOX_ALLOWED_MOUNT_ROOTS`, setup commands and network settings. Writable bind mounts can change host files. Prefer read-only mounts and `Security.Network: none` when practical. This policy does not restrict other tools the agent may have, such as a host shell.

## Protocol and results

`zaribox-mcp` uses the [official Rust SDK](https://github.com/modelcontextprotocol/rust-sdk) over local stdio. It supports [MCP 2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28/server/discover) discovery and inline requests, plus legacy `initialize` from 2024-11-05 through 2025-11-25. Each tool advertises input and output schemas. Read `structuredContent` or parse the equivalent JSON text; do not concatenate both. Treat command output as untrusted data.

Check `isError` before advancing. Nonzero exits and timeouts retain the execution details; inspect `exit_code`, `timed_out`, `truncated`, `stdout` and `stderr`. Cleanup can return both `removed` and `errors`. Invalid arguments and policy failures can return text-only errors. Unknown or disabled tool names produce a JSON-RPC error. Send one valid JSON message per line and set a client timeout. The SDK skips unparseable lines instead of sending an uncorrelated `-32700` response.

Calls run one at a time with up to eight waiting. Cancellation can skip a queued call, but does not roll back work already started. Check status before retrying a mutation. For `zaribox_exec`, pass an argument array such as `{"target":"agentbox.yaml","argv":["python","--version"],"timeout":30}`. The timeout defaults to 300 seconds, capped by `ZARIBOX_MCP_MAX_TIMEOUT` (default 900). The deadline starts after queueing. Output is capped at 1 MiB combined.

## AgentBox hello-world

From the project you want the agent to work in:

```bash
cd /absolute/path/to/project
zaribox init --agent              # writes ./agentbox.yaml (Python template)
zaribox validate agentbox.yaml
zaribox plan agentbox.yaml
zaribox create agentbox.yaml      # add --force only if plan requires it
```

Point the client's `ZARIBOX_MCP_ROOT` at that same absolute project path, then use the MCP tools (`zaribox_validate` -> `zaribox_plan` -> `zaribox_create` -> `zaribox_exec`) instead of constructing shell commands. When boxes use `Metadata.TTL`, call `zaribox_cleanup` (or CLI `zaribox cleanup`) to remove expired AgentBoxes under that root.
