# Operating ZariBox

## Plan, status, and rebuilds

`plan` previews changes and explains why a rebuild is needed. It reports changed field names, not values, and covers manifest inputs and resolved paths such as bind sources. It does not diff the full Podman configuration or process environment flags such as `ZARIBOX_PODMAN_RELABEL`. An outdated AgentBox startup policy can require a rebuild even when the manifest is unchanged.

`status` reports the live container separately from configuration and package drift. It compares against the last applied record, not a live package inventory, and shows the desired image reference separately from the live image digest. If the container is missing or the package baseline is unknown, `status` cannot show a package delta; use `plan` to preview provisioning. If the runtime ID changed, `plan` requires a rebuild and discards the old package baseline. Older records without an ID still reconcile by name and aggregate digest, but cannot verify package or configuration sync; that digest also misses label-only changes. CLI `--json` and the MCP `zaribox_plan` and `zaribox_status` tools expose the same plan and status data.

Use `zaribox export <file>` to record packages installed manually in a DevBox. A rebuild replaces the writable layer but keeps the box home and host bind sources. If you change a mount mapping, the rebuilt box may use a different host path. See [desktop session access](manifest.md#desktop-session-access) before exporting or rebuilding an older DevBox.

Field fingerprints use HMACs bound to the runtime ID and a local project key. The key is stored separately from `state.json` in a `0600` file next to the project lock. Without it, ZariBox cannot produce a field diff. Keep the key, project state, and plan JSON private. The original unkeyed digest is retained for compatibility.

## Container ownership and locks

ZariBox takes the project lock before the Podman name lock when changing or starting a container. Projects using the same `$XDG_RUNTIME_DIR/zaribox/runtime-locks` directory share name locks, even when they have different state directories. Without `XDG_RUNTIME_DIR`, the fallback is `~/.local/state/zaribox/runtime-locks`. An interactive shell holds both locks until it exits. These locks are advisory: avoid changing the same runtime with Podman directly while ZariBox is operating.

Reconciliation and removal require both the ZariBox managed label and the matching project label. ZariBox does not adopt or replace older containers without a project label. Names that look like full Podman IDs (64 hex digits) are reserved, and ZariBox refuses to act on an ID shadowed by an exact Podman name. `ExtraFlags` cannot override `--name`, `--replace`, or `--cidfile`. If a failed create leaves no valid CID file, ZariBox does not guess which container to remove.

## Agent commands and cleanup

Agent commands run without sudo. AgentBoxes do not support `enter` or `exec --root`; package provisioning is separate. The `exec` timeout covers lock waits, Podman probes and startup, and output collection. When it expires, ZariBox stops waiting for the local Podman client. The command may still be running in the container.

For offline execution, use an image with the necessary packages already installed, omit `Runtime.Packages`, and set `Security.Network: none`. This disables container networking, not Podman image pulls. If the host is offline too, use an image already available locally.

`zaribox remove` keeps the box home. `zaribox cleanup` uses the saved expiry and container name even if the manifest has changed or is unreadable. It continues after individual removal failures, then exits nonzero if any removal failed. CLI JSON keeps `data.removed` and adds `data.errors` on failure. MCP reports the same lists in `structuredContent` and sets `isError` on failure.
