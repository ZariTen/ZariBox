# Operating ZariBox

## Plan and status

- **`plan`** previews changes and explains why a rebuild is needed. It reports changed field names (not values) for manifest inputs and resolved bind paths. It does not diff the full Podman config or process env flags like `ZARIBOX_PODMAN_RELABEL`. An outdated AgentBox startup policy can trigger a rebuild even when the manifest did not change.
- **`status`** separates live container state from configuration and package drift. It compares against the last applied state record (not a live package inventory) and shows the desired image reference separately from the live image digest. If the container is missing or has no package baseline, use `plan` to preview provisioning.
- **Fingerprints and privacy:** Field diffs use HMACs bound to the runtime ID and a local `0600` key file next to the project lock. Keep the key, `state.json`, and plan JSON private. Without the key (or for legacy records without a runtime ID), ZariBox falls back to an aggregate digest and cannot report field-level diffs or label-only changes.
- **Machine-readable output:** CLI `--json` and the MCP `zaribox_plan` / `zaribox_status` tools expose the same data structures.

## Rebuilds and package export

- Run `zaribox export <file>` to record manually installed DevBox packages in the manifest.
- A rebuild replaces the container's writable layer while keeping the box home and host bind sources. Changing a mount mapping can point the rebuilt container at a different host path.
- If the runtime ID changed, `plan` requires a rebuild and discards the old package baseline.
- See [Desktop session access](manifest.md#desktop-session-access) before exporting or rebuilding a pre-v0.4 DevBox.

## Locks and container ownership

- **Locks:** ZariBox takes the project lock before the Podman name lock (`$XDG_RUNTIME_DIR/zaribox/runtime-locks`, or `~/.local/state/zaribox/runtime-locks` when unset). Projects sharing that lock directory coordinate on container names even with separate state directories. Interactive shells hold both locks until exit. Locks are advisory; avoid modifying managed containers directly with `podman` while ZariBox is running.
- **Ownership:** Reconciliation and removal require both the ZariBox managed label and matching project label. Older containers without a project label are not adopted or replaced.
- **Name and flag safety:**
  - 64-character hex names (full Podman IDs) are reserved. ZariBox refuses to act when an exact container name shadows an ID.
  - `ExtraFlags` cannot override `--name`, `--replace`, or `--cidfile`.
  - If a failed `create` leaves no valid CID file, ZariBox does not guess which container to remove.

## Agent commands, offline mode, and cleanup

- **AgentBox execution:** Commands run without sudo. `enter` and `exec --root` are disabled; package installation happens separately during provisioning.
- **Timeouts:** The `exec` timeout covers lock waits, Podman probes/startup, and output collection. On expiry, ZariBox stops waiting for the local Podman client, though the command may still be running inside the container.
- **Offline execution:** Use an image with all required packages preinstalled, omit `Runtime.Packages`, and set `Security.Network: none`. This disables container networking, not Podman image pulls; if the host is offline too, use an image already present locally.
- **Removal and cleanup:**
  - `zaribox remove` deletes the container and keeps its home directory.
  - `zaribox cleanup` removes expired AgentBoxes using their saved expiry time and container name, even if the manifest changed or is unreadable. It continues after individual failures and exits nonzero if any removal failed, reporting both `removed` and `errors` in CLI JSON (`data`) and MCP (`structuredContent`, with `isError`).
