# ZariBox

![ZariBox](zaribox.svg)

ZariBox creates and updates [Podman](https://podman.io/) containers from YAML. Use a **DevBox** for your own development environment or an **AgentBox** to run agent commands without root access or your host home.

## Install

Install Podman and make sure `podman` is on your `PATH`. AgentBoxes use rootless Podman.

- Debian 13 / Fedora 45 (x86-64): download the matching package from [GitHub Releases](https://github.com/ZariTen/ZariBox/releases). Use `sudo apt install ./zaribox_*.deb` or `sudo dnf install ./zaribox-*.rpm` in the download directory. These packages install Podman as a dependency and include `zaribox-mcp`.
- Nix: `nix profile install github:ZariTen/ZariBox`
- Cargo (Rust 1.89+): `cargo install --locked --git https://github.com/ZariTen/ZariBox.git`
- From a clone: `./install.sh install` installs into `~/.local/bin`.

## DevBox quick start

From your project directory:

```bash
zaribox init --desktop
zaribox create devbox.yaml
zaribox enter devbox.yaml
```

The starter mounts your project at `/workspace` and gives the box its own home. Sharing your host home, graphics, or audio is opt-in. See [desktop access and migration](docs/manifest.md#desktop-session-access) before rebuilding an older DevBox.

## AgentBox quick start

From the project you want the agent to work in:

```bash
zaribox init --agent
zaribox plan agentbox.yaml
zaribox create agentbox.yaml
zaribox exec coding-agent -- python --version
```

The Python starter uses the network to install packages. For an offline box, use a prebuilt image and follow the [AgentBox network rules](docs/manifest.md#agentbox). The [MCP setup guide](docs/mcp/) shows how to connect any local MCP client that supports stdio to one project. Start with `zaribox-mcp --read-only` to inspect boxes without granting command execution or lifecycle changes.

## Updating a box

Edit the YAML, run `zaribox plan <file>` to preview changes, then run `zaribox create <file>` to apply them. Use `zaribox status <file>` to check the container and its last applied configuration. Package removal and rebuilds require `--force`. A rebuild replaces the container's writable layer but keeps its separate home and your bind-mounted files.

Use `zaribox --help` for the command list or `zaribox <command> --help` for options.

## Docs

- [Manifest reference](docs/manifest.md) for YAML fields, mount options, and AgentBox rules.
- [Examples](examples/) and the [AgentBox schema](schema/agent-box-v1.schema.json).
- [Operations guide](docs/operations.md) for rebuilds, status, cleanup, and command timeouts.

## Development

```bash
nix develop
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
