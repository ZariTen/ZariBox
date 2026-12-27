# ZariBox

![ZariBox](zaribox.svg)

ZariBox creates and updates [Podman](https://podman.io/) containers from YAML files.

- **DevBox:** An isolated development environment for your project. Open a shell with `zaribox enter`, with optional access to your host home, graphics, or audio.
- **AgentBox:** A restricted sandbox for coding agents (`zaribox exec` or MCP). Runs without root, host home, or GUI, with CPU and memory limits.

## Install

- **Debian 13 / Fedora 45 (x86-64):** Download the `.deb` or `.rpm` from [GitHub Releases](https://github.com/ZariTen/ZariBox/releases), then run `sudo apt install ./zaribox_*.deb` or `sudo dnf install ./zaribox-*.rpm`. These packages install Podman and include `zaribox-mcp`.
- **Nix:** `nix profile install github:ZariTen/ZariBox`
- **Cargo (Rust 1.89+):** `cargo install --locked --git https://github.com/ZariTen/ZariBox.git`
- **From source:** `./install.sh install` installs `zaribox` and `zaribox-mcp` into `~/.local/bin`.

Other install methods require [Podman](https://podman.io/) on your `PATH` (rootless Podman for AgentBoxes). Run `zaribox doctor` to check your setup.

## Quick start

### DevBox

From your project folder:

```bash
zaribox init --desktop
zaribox create devbox.yaml
zaribox enter devbox.yaml
```

This creates `devbox.yaml`, mounts your project at `/workspace`, and gives the box its own home directory.

### AgentBox

From the project the agent will work in:

```bash
zaribox init --agent
zaribox create agentbox.yaml
zaribox exec coding-agent -- python --version
```

Pass `--lang python`, `--lang node`, or `--lang rust` to pick a starter template. To connect an MCP client (such as Cursor or Claude Desktop), see the [MCP setup guide](docs/mcp/).

## Managing boxes

Edit the YAML file, preview changes with `plan`, then apply them with `create`:

```bash
zaribox plan devbox.yaml
zaribox create devbox.yaml
```

| Command | Action |
| --- | --- |
| `zaribox status <box>` | Show container state and config drift |
| `zaribox list` | List managed boxes |
| `zaribox export <box>` | Save manually installed packages back to YAML |
| `zaribox remove <box>` | Remove the container (keeps its home directory) |
| `zaribox cleanup` | Remove expired AgentBoxes |

Rebuilds replace the container layer while keeping your project files and the box home directory. Destructive changes (package removal or rebuilds) require `--force`. Run `zaribox --help` for all options.

## Docs

- [Manifest reference](docs/manifest.md): YAML fields, desktop access (`HomeMount`, `Graphics`, `Audio`), and AgentBox rules.
- [MCP setup guide](docs/mcp/): Connect local stdio MCP clients (start with `zaribox-mcp --read-only` to inspect without write access).
- [Operations guide](docs/operations.md): Rebuilds, status, offline boxes, timeouts, and cleanup.
- [Examples](examples/) and [AgentBox schema](schema/agent-box-v1.schema.json).

## Development

```bash
nix develop
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
