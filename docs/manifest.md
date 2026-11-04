# Manifest reference

## DevBox

```yaml
Name: devbox                            # optional, defaults to the file name
Image: archlinux                        # required
HomeDir: /home/$USER/Documents/devbox   # optional
HomeMount: true                         # optional
ExtraFlags: --device nvidia.com/gpu=all # optional
Packages:                               # optional
  - git
Run:                                    # optional
  - echo 'exec fish' >> ~/.bashrc
```

| Field | Description |
| --- | --- |
| `Name` | Container name. Defaults to the file name without extension. |
| `Image` | Base image. Short names become `docker.io/...:latest`. |
| `HomeDir` | The box's home folder. `$USER` and other variables are expanded. Defaults to `$XDG_DATA_HOME/zaribox/home/<name>` (usually `~/.local/share/zaribox/home/<name>`). Kept across rebuilds and removal. |
| `HomeMount` | When `true`, mounts your host home read-write at the same path. Off by default, and not allowed in AgentBoxes. |
| `ExtraFlags` | Extra flags passed to `podman create`. |
| `Packages` | Packages to install when the box is created or synced. |
| `Run` | Shell commands run as your user after packages are installed. |

The package manager comes from the image name (Fedora: dnf, Ubuntu: apt, Arch: pacman). For other images, ZariBox looks for one of those three inside the container. `export` only reads packages you installed explicitly, not their dependencies.

DevBoxes get the host's X11 and Wayland sockets, so GUI apps work.

## AgentBox

See [`examples/agentbox.yaml`](../examples/agentbox.yaml) for a full file and [`schema/agent-box-v1.schema.json`](../schema/agent-box-v1.schema.json) for the schema.

Rules:

- No host home, no GUI, Linux capabilities dropped, resource limits applied.
- Mounts must be inside the manifest's folder. Allow more host folders with `ZARIBOX_ALLOWED_MOUNT_ROOTS` (colon-separated).
- `Runtime.Packages` runs as root through the image's package manager. Entries are checked so they can't pass package-manager options.
- `Runtime.Run` and agent commands run as an unprivileged user without sudo.
- Installing packages needs `Security.Network: slirp4netns`, and that network stays on while the box runs. For tighter isolation, bake packages into the image and use `Security.Network: none`.
- `create` refuses destructive changes (package removal, recreation) unless you pass `--force`, or `allow_destructive=true` over MCP. Use `--recreate` to rebuild on purpose.

## MCP limits

- Paths are limited to `ZARIBOX_MCP_ROOT`.
- Command output is capped at 1 MiB.
- Run time is capped by `ZARIBOX_MCP_MAX_TIMEOUT` (900 seconds by default).
- `zaribox_remove` needs `confirm=true`.
