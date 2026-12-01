# Manifest reference

## DevBox

```yaml
Name: devbox
Image: archlinux
Workspace:
  Mounts:
    - Source: .
      Target: /workspace
      Options: [nodev, nosuid]
Runtime:
  Workdir: /workspace
Security:
  Network: private
Packages: [git]
# HomeMount: true
# Graphics: true
# Audio: true
```

| Field | Description |
| --- | --- |
| `Name` | Container name. Defaults to the file name without extension. |
| `Image` | Base image. Short names become `docker.io/...:latest`. |
| `HomeDir` | The box's home folder. `$USER` and other variables are expanded. Defaults to `$XDG_DATA_HOME/zaribox/home/<name>` (usually `~/.local/share/zaribox/home/<name>`). Kept across rebuilds and removal. |
| `HomeMount` | When `true`, mounts your host home read-write at the same path. Off by default, and not allowed in AgentBoxes. |
| `Workspace.Mounts` | Explicit bind mounts. Relative sources are resolved from the manifest's directory. Targets are absolute container paths. Mounts are read-write unless `ReadOnly: true`. |
| `Runtime.Workdir` | Absolute default working directory for the container, including setup and `exec`. `enter` maps your current directory through an existing bind mount when possible, otherwise it uses this default. |
| `Security.Network` | Use `private` to avoid sharing the host network namespace. Older DevBox manifests that omit this field keep `host` networking. |
| `Graphics` | When `true`, shares the selected local X11 and/or Wayland socket. Off by default. |
| `Audio` | When `true`, shares one local PulseAudio-compatible socket. Off by default and independent of `Graphics`. |
| `ExtraFlags` | Extra flags passed to `podman create`. |
| `Packages` | Packages to install when the box is created or synced. |
| `Run` | Shell commands run as your user after packages are installed. |

The package manager comes from the image name (Fedora: dnf, Ubuntu: apt, Arch: pacman). For other images, ZariBox looks for one of those three inside the container. `export` only reads packages you installed explicitly, not their dependencies.

### Desktop session access

- `Graphics: true` uses a local Unix `DISPLAY` and a direct `wayland-N` socket under `$XDG_RUNTIME_DIR`, where `N` is a number. `WAYLAND_DISPLAY` may be that basename or its exact absolute path. If either variable is unset, ZariBox can use a single unambiguous socket of that type. For X11, it reads `XAUTHORITY` (or `~/.Xauthority`), and mounts only a private, read-only snapshot of a matching `MIT-MAGIC-COOKIE-1` record for the exact display number. It selects a local record using `XAUTHLOCALHOSTNAME` or the kernel hostname, or an exact-display wildcard record. The snapshot works across the host/container hostname difference; ZariBox never mounts the original authority file as part of graphics integration. Remote or TCP `DISPLAY` values are not forwarded.
- `Audio: true` uses only `$XDG_RUNTIME_DIR/pulse/native` (including PipeWire's PulseAudio compatibility service). An explicit `PULSE_SERVER` must be `unix:` followed by that exact absolute path. Other or remote servers are not forwarded. If `XDG_RUNTIME_DIR` is unset, ZariBox uses `/run/user/<uid>` for session discovery.
- Automatic desktop sharing rejects socket symlinks, noncanonical paths and hard links; it also excludes sockets with the same inode as the conventional runtime `bus` or a known `unix:path=` session bus. It does not mount the host runtime directory, forward the host D-Bus address, or select portal sockets. These checks constrain which host paths are shared, not which protocol a server implements; they assume the host session and its endpoints are trusted. Explicit host mounts and `ExtraFlags` are not covered. Desktop features that require the host session bus may not work. Graphics does not automatically expose GPU devices; use trusted `ExtraFlags` to add only the devices you need.
- Socket mounts and their environment are selected at **create** time. They are inherited by setup commands, `enter`, and `exec`. X11 snapshots require a private host runtime directory and are retained there until the runtime directory is cleaned up, even when their box is removed. If an endpoint was missing when built, the host runtime directory is cleared, the desktop session restarts or replaces a socket or X11 auth file, or you change either opt-in, run `zaribox create --recreate devbox.yaml` from the desired host session. A running box can retain stale file mounts, and an ordinary restart does not discover new endpoints. Read-only binds still allow the box to talk to the selected host services; only opt in for boxes you trust.

Before recreating a DevBox that used implicit desktop sharing, run `zaribox export devbox.yaml` to keep packages you installed manually. This release can read that package list only while the old box is already running; it will not start the box. If the box is stopped and you need the package list, use the previous release's `export` in a trusted session before recreating: that release can start the box with its old, broader mounts.

Then rebuild with `zaribox create --recreate devbox.yaml`. This release will not start or open interactive shells in those old containers, including when attempting to restart one after a failed rebuild. Containers that were already running are not stopped automatically by updating ZariBox. Existing manifests keep explicit `HomeDir`, `HomeMount`, and `ExtraFlags` settings; remove `HomeMount: true` if the project mount is enough. To keep the existing box home, leave `HomeDir` unchanged. Recreating replaces the writable container layer but retains the box home and host bind sources.

## AgentBox

See [`examples/agentbox.yaml`](../examples/agentbox.yaml) for a full file and [`schema/agent-box-v1.schema.json`](../schema/agent-box-v1.schema.json) for the schema.

Rules:

- No host home, no GUI, Linux capabilities dropped, resource limits applied.
- Create and start AgentBoxes with a non-root host user and group. Rootless Podman uses `keep-id` and runs the startup process as that user. Rebuild older AgentBoxes with `zaribox create --recreate` before starting them with this policy.
- Mounts must be inside the manifest's folder. Allow more host folders with `ZARIBOX_ALLOWED_MOUNT_ROOTS` (colon-separated).
- `Runtime.Packages` runs as root through the image's package manager. Entries are checked so they can't pass package-manager options.
- `Runtime.Run` and agent commands run as an unprivileged user without sudo.
- `Runtime.Env` supplies defaults for `Runtime.Run` and unprivileged CLI and MCP commands, not startup or root provisioning. Per-exec environment values override those defaults. The manifest does not override the mirrored `HOME`, `USER`, or `LOGNAME`.
- Installing packages needs `Security.Network: slirp4netns`, and that network stays on while the box runs. For tighter isolation, bake packages into the image and use `Security.Network: none`.
- `create` refuses destructive changes (package removal, recreation) unless you pass `--force`, or `allow_destructive=true` over MCP. Use `--recreate` to rebuild on purpose.

## MCP limits

- Manifest paths are literal (no expansion or implicit extension) and must resolve under `ZARIBOX_MCP_ROOT`. Bare AgentBox names use project state scoped to that root.
- Command output is capped at 1 MiB.
- The exec time budget is capped by `ZARIBOX_MCP_MAX_TIMEOUT` (900 seconds by default). Lock waits, Podman probes and startup, and command output share that budget. Expiry bounds ZariBox’s wait for the local Podman client; it does not guarantee that the command has stopped in the container.
- Lock acquisition uses nonblocking opens and checks the budget during setup. Use local storage for state and runtime locks: the deadline cannot interrupt a stalled kernel filesystem operation.
- `zaribox_remove` needs `confirm=true`.
