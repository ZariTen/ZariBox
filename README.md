# ZariBox

![ZariBox](zaribox.svg)

ZariBox creates [Podman](https://podman.io/) containers from a YAML file and keeps them in sync with it.

You write down what a box should have (image, packages, setup commands, mounts, limits), and ZariBox builds it. Edit the file and run `create` again, and only the changes are applied.

There are two kinds of box:

- DevBox: a long-lived dev environment for you. It has a shell, GUI apps and its own home folder.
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
zaribox init --desktop       # writes ./devbox.yaml
zaribox create devbox.yaml   # builds the box
zaribox enter devbox         # opens a shell in it
```

A DevBox file looks like this:

```yaml
Name: devbox
Image: archlinux
Packages:
  - git
  - neovim
  - fish
Run:
  - echo 'exec fish' >> ~/.bashrc
```

Packages are installed with dnf, apt or pacman, depending on the image (Fedora, Ubuntu or Arch). `zaribox export devbox` adds packages you installed by hand to the file.

## AgentBox

```bash
zaribox init --agent                          # writes ./agentbox.yaml (Python; also --lang node or rust)
zaribox plan agentbox.yaml                    # preview what will happen
zaribox create agentbox.yaml
zaribox exec coding-agent -- pytest -q        # run a command, with a timeout and an output cap
zaribox remove coding-agent --force
```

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
  Image: python:3.12
  Workdir: /workspace
  Packages: [git, ripgrep]
Resources:
  CPUs: 2
  Memory: 2GiB
Security:
  Profile: agent
  Network: none
```

Agent commands run as an unprivileged user without sudo, and there is no interactive shell. Every command takes `--json` for output that scripts and agents can read.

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

It can't touch DevBoxes, open shells or run anything as root. Setup for Cursor and Claude Desktop is in [`docs/mcp/`](docs/mcp/).

## Commands

| Command | What it does |
| --- | --- |
| `init` | Write a starter DevBox or AgentBox file. |
| `validate` | Check a file without changing anything. |
| `plan` | Show what `create` would do. |
| `create` | Build or update a box. |
| `status` | Show a box's config, packages and state. |
| `enter` | Open a shell in a DevBox. |
| `exec` | Run one command in a box. |
| `export` | Add packages installed in the box to its file. |
| `list` | List boxes. |
| `remove` | Delete a box (its home folder is kept). |
| `cleanup` | Delete expired AgentBoxes. |
| `doctor` | Check that Podman and ZariBox are set up. |

Run `zaribox COMMAND --help` for details.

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
