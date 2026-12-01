# ZariBox

![ZariBox](zaribox.svg)

ZariBox creates [Podman](https://podman.io/) containers from a YAML file and keeps them in sync with it.

You write down what a box should have (image, packages, setup commands, mounts, limits), and ZariBox builds it. Edit the file and run `create` again, and only the changes are applied.

There are two kinds of box:

- DevBox: a long-lived dev environment with its own home folder and optional graphics and audio access.
- AgentBox: a locked-down workspace for an AI agent. It has no GUI, no host home, limited mounts, resource limits and an optional expiry. Agents can drive it through the CLI or the bundled MCP server.

Removing packages or rebuilding a container needs `--force`. A box's home folder is kept when the box is removed.

## Install

You need `podman` in your `PATH`.

```bash
nix run github:ZariTen/ZariBox -- --help                 # Nix
cargo install --git https://github.com/ZariTen/ZariBox.git # cargo (Rust 1.88+)
./install.sh install                                       # from a checkout, into ~/.local/bin
```

## DevBox

```bash
cd /path/to/your/project
zaribox init --desktop       # writes ./devbox.yaml
zaribox create devbox.yaml   # builds the box
zaribox enter devbox.yaml    # opens a shell in the mounted project
```

The starter mounts the directory containing `devbox.yaml` at `/workspace`. It does not share your host home or desktop session. A minimal DevBox looks like this:

```yaml
Name: devbox
Image: archlinux
Workspace:
  Mounts:
    - Source: .
      Target: /workspace
Runtime:
  Workdir: /workspace
Security:
  Network: private
Packages: [git, neovim]
```

Opt in separately with `Graphics: true`, `Audio: true`, or `HomeMount: true`. These change the container's mounts and require a rebuild. See the [manifest reference](docs/manifest.md#desktop-session-access) for migration and session restart details.

Packages are installed with dnf, apt or pacman, depending on the image (Fedora, Ubuntu or Arch). `zaribox export devbox` adds packages you installed by hand to the file.

## AgentBox

```bash
zaribox init --agent                          # writes ./agentbox.yaml (Python; also --lang node or rust)
zaribox plan agentbox.yaml                    # preview what will happen
zaribox create agentbox.yaml
zaribox exec coding-agent -- python --version # run a command with a timeout and output cap
zaribox remove coding-agent --force
```

To have ZariBox install packages at creation, use a manifest like this:

```yaml
ApiVersion: zaribox.dev/v1
Kind: AgentBox
Metadata:
  Name: coding-agent
  TTL: 1h                 # removed by `zaribox cleanup` after this
Workspace:
  Mounts:
    - Source: .
      Target: /workspace
Runtime:
  Image: fedora:44
  Workdir: /workspace
  Packages: [git, ripgrep]
Resources:
  CPUs: 2
  Memory: 2GiB
Security:
  Profile: agent
  Network: slirp4netns
```

This network setting lets the package manager reach its repositories and stays enabled while the box runs. For offline execution, use an image with all required tools already installed, omit `Runtime.Packages`, and set `Security.Network: none`. This disables container networking, not image pulls by Podman; use an image already available locally if the host is offline too.

Agent commands run as an unprivileged user without sudo. `zaribox enter` and `exec --root` are unavailable for AgentBoxes; package reconciliation is a separate provisioning operation. Every command takes `--json` for output that scripts and agents can read.

The `exec` timeout is one budget for lock waits, Podman probes and startup, and collecting command output. When it expires, ZariBox stops waiting for the local Podman client; the command may still be running in the container. A timeout is not confirmation of engine-side cancellation.

## MCP server

`zaribox-mcp` is installed with `zaribox`. It gives an MCP-capable agent tools to validate, plan, create, exec in, check, list, remove and clean up AgentBoxes, limited to one project folder:

```json
{
  "mcpServers": {
    "zaribox": {
      "command": "zaribox-mcp",
      "env": { "ZARIBOX_MCP_ROOT": "/absolute/path/to/project" }
    }
  }
}
```

It can't access DevBoxes, open interactive shells or run agent commands as root. Setup for Cursor and Claude Desktop is in [`docs/mcp/`](docs/mcp/).

## Commands

| Command | What it does |
| --- | --- |
| `init` | Write a starter DevBox or AgentBox file. |
| `validate` | Check a file without changing anything. |
| `plan` | Preview changes, why a rebuild is needed, and whether to pass `--force`. |
| `create` | Build or update a box. |
| `status` | Report runtime state separately from configuration and package drift. |
| `enter` | Open a shell in a DevBox. |
| `exec` | Run one command in a box. |
| `export` | Add packages installed in the box to its file. |
| `list` | List boxes. |
| `remove` | Delete a box (its home folder is kept). |
| `cleanup` | Delete expired AgentBoxes. |
| `doctor` | Check that Podman and ZariBox are set up. |

Run `zaribox COMMAND --help` for details.

Rebuilding replaces the container's writable layer, not its host-backed home
or bind mount sources. Changed mount mappings may point the new box at different
host paths. `plan` reports changed field names without printing their values. The
field diff covers manifest inputs and resolved paths (such as bind sources), not
the full Podman configuration or process environment flags such as
`ZARIBOX_PODMAN_RELABEL`. An older AgentBox startup policy is a separate rebuild
reason even when the manifest hasn't changed.

`status` compares against ZariBox's last applied record, not a live inventory of
installed packages. It shows the desired image reference separately from the
live container's image digest. A missing runtime or an unknown package baseline
has no install/remove delta; use `plan` to preview provisioning. If the live
container has replaced the recorded runtime ID, `plan` requires a rebuild and
does not reuse the old package baseline. Older records without a runtime ID
still reconcile by name and aggregate digest, but `status` cannot verify their
package baseline or report their configuration as fully in sync. The aggregate
digest cannot detect label-only changes in those records. CLI `--json` and MCP
`zaribox_plan` / `zaribox_status` expose the same plan and status data.

Field fingerprints are HMACs bound to the runtime ID with a random local project
key. The key lives outside `state.json` in a separate `0600` file next to the
project lock; don't share that file or copy the whole state tree when sharing a
record. Without the key, a record cannot provide a field diff. The original
unkeyed aggregate digest is retained for compatibility with older ZariBox
versions; project state and plan JSON should still be treated as private.

ZariBox takes the project lock first and then the Podman runtime-name lock for
operations that change or start containers. The name lock is shared by projects
using the same `$XDG_RUNTIME_DIR/zaribox/runtime-locks` directory (or
`~/.local/state/zaribox/runtime-locks` without `XDG_RUNTIME_DIR`), even if their
state directories differ. An interactive shell holds both locks until it exits.
These are advisory locks. Do not mutate the same Podman runtime directly while
ZariBox is operating: its locks cannot stop external creates, renames, or
removals between a reference check and a Podman command.

Reconciliation and removal require both the ZariBox managed label and a matching
project label. Older containers without a project label are not adopted or
replaced automatically. Names that look like full Podman IDs (64 hex digits)
are reserved. ZariBox refuses to act on an ID shadowed by an exact Podman name.
`ExtraFlags` cannot override `--name`, `--replace`, or `--cidfile`. If a failed
create leaves no valid Podman CID file, ZariBox cannot safely remove a possible
leftover; it will not guess from command output or the requested name.

`cleanup` uses the saved expiration and container name, even if the manifest
has changed or is no longer readable. It continues after individual failures,
then exits nonzero if any pending removal failed. JSON keeps `data.removed` and
adds `data.errors` on failure; MCP reports the same lists in `structuredContent`
and sets `isError` on failure.

## More

- [Manifest reference](docs/manifest.md): every field and the AgentBox safety rules.
- [`examples/`](examples/) and the [AgentBox schema](schema/agent-box-v1.schema.json).

## Development

```bash
nix develop
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```
