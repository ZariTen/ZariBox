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
| `HomeDir` | Box home folder (`$USER` and other variables are expanded). Defaults to `$XDG_DATA_HOME/zaribox/home/<name>` (usually `~/.local/share/zaribox/home/<name>`). Preserved across rebuilds and removal. |
| `HomeMount` | When `true`, mounts your host home read-write at the same path. Off by default; not allowed in AgentBoxes. |
| `Workspace.Mounts` | Explicit bind mounts. Relative `Source` paths resolve from the manifest directory. `Target` paths must be absolute. Mounts are read-write unless `ReadOnly: true`. |
| `Runtime.Workdir` | Default working directory inside the container (must be absolute), used by setup and `exec`. `enter` maps your current host directory through a matching bind mount when possible, otherwise uses this default. |
| `Security.Network` | Set to `private` to isolate networking from the host. Older DevBox manifests that omit this field keep `host` networking. |
| `Graphics` | When `true`, shares the local X11 and/or Wayland socket. Off by default. |
| `Audio` | When `true`, shares the local PulseAudio-compatible socket. Off by default and independent of `Graphics`. |
| `ExtraFlags` | Extra flags passed to `podman create`. |
| `Packages` | Packages installed when the box is created or synced. |
| `Run` | Shell commands run as your user after packages are installed. |

Package manager detection uses the image name (`fedora` -> `dnf`, `ubuntu` -> `apt`, `arch` -> `pacman`), or probes inside the container for other images. `zaribox export` only records explicitly installed packages, not their dependencies.

### Desktop session access

Only enable `Graphics` or `Audio` for trusted boxes. Even read-only socket binds let the container talk to the selected host services.

- **Graphics (`Graphics: true`):**
  - Uses a local Unix `DISPLAY` and/or a direct `wayland-N` socket under `$XDG_RUNTIME_DIR` (or `/run/user/<uid>` if unset). `WAYLAND_DISPLAY` can be the basename or exact absolute path. If unset, ZariBox picks a single unambiguous socket if one exists.
  - For X11, ZariBox reads `XAUTHORITY` (or `~/.Xauthority`) and mounts a private read-only snapshot containing only a matching `MIT-MAGIC-COOKIE-1` record for the exact display number (matching `XAUTHLOCALHOSTNAME`, the kernel hostname, or an exact-display wildcard). The original authority file is never mounted.
  - Remote or TCP `DISPLAY` values are not forwarded.
  - GPU devices are not exposed automatically; add them explicitly via `ExtraFlags` if needed.
- **Audio (`Audio: true`):**
  - Uses only `$XDG_RUNTIME_DIR/pulse/native` (including PipeWire's PulseAudio compatibility socket), falling back to `/run/user/<uid>` if `XDG_RUNTIME_DIR` is unset.
  - If `PULSE_SERVER` is set, it must be `unix:` followed by that exact absolute path. Other or remote servers are not forwarded.
- **Socket restrictions:**
  - Rejects symlinks, noncanonical paths, hard links, and sockets sharing an inode with the session D-Bus (`bus` or a `unix:path=` session bus).
  - Does not mount the host runtime directory, D-Bus address, or portal sockets, so desktop features that need the host session bus may not work.
  - These checks only cover automatic desktop sharing, not explicit mounts or `ExtraFlags`.
- **When to recreate:**
  - Sockets and environment variables are captured at `create` time and inherited by setup commands, `enter`, and `exec`. X11 snapshots stay in a private host runtime directory until cleaned up.
  - Run `zaribox create --recreate devbox.yaml` from the active host session after changing `Graphics`/`Audio`, restarting the desktop session, or clearing the runtime directory. A plain restart does not discover new sockets.

#### Upgrading a pre-v0.4 DevBox

1. If the old box is running, run `zaribox export devbox.yaml` to save manually installed packages. (v0.4+ will not start legacy boxes; if the box is stopped and you need its package list, run `export` with the previous release first.)
2. Update your manifest if needed: keep `HomeDir` unchanged to keep the existing box home, and remove `HomeMount: true` if the project mount is enough.
3. Run `zaribox create --recreate devbox.yaml`. This replaces the container's writable layer while keeping the box home and host bind sources.

## AgentBox

See [examples/agentbox.yaml](../examples/agentbox.yaml) for a full manifest and [schema/agent-box-v1.schema.json](../schema/agent-box-v1.schema.json) for the JSON schema.

Rules:

- No host home, no GUI, Linux capabilities dropped, and CPU/memory/PID limits enforced.
- Must be created and started by a non-root user with rootless Podman (`keep-id`). Rebuild older AgentBoxes with `zaribox create --recreate`.
- Bind mounts must stay inside the manifest's directory. Allow extra host directories with colon-separated `ZARIBOX_ALLOWED_MOUNT_ROOTS`.
- `Runtime.Packages` installs packages as root via the image's package manager. Entries are validated so they cannot pass package-manager flags.
- `Runtime.Run` and agent commands run as an unprivileged user without sudo.
- `Runtime.Env` sets default environment variables for `Runtime.Run`, CLI `exec`, and MCP `zaribox_exec` (not container startup or package installation). Per-exec values override defaults. `HOME`, `USER`, and `LOGNAME` cannot be overridden.
- Installing packages requires `Security.Network: slirp4netns`, which remains active while the box runs. For offline execution, bake packages into the image, omit `Runtime.Packages`, and set `Security.Network: none`.
- `create` refuses destructive changes (package removal or recreation) without `--force` (CLI) or `allow_destructive=true` (MCP). Pass `--recreate` to rebuild on purpose.

## MCP limits

- Manifest paths must be literal (no variable expansion or implicit `.yaml` extension) and must resolve under `ZARIBOX_MCP_ROOT`. Bare AgentBox names match project state scoped to that root.
- Combined command output is capped at 1 MiB.
- Command timeouts are capped by `ZARIBOX_MCP_MAX_TIMEOUT` (default: 900 seconds). Lock waits, Podman probes/startup, and command output share this budget. When the timeout expires, ZariBox stops waiting for Podman, though the process may still be running inside the container.
- State and runtime locks should live on local storage because a timeout cannot interrupt a stalled kernel filesystem call.
- `zaribox_remove` requires `confirm=true`.
