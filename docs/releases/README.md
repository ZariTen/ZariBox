# Publishing ZariBox

GitHub `main` is the source of truth. Codeberg publishes the same commit and tag; never create a release tag independently on Codeberg.

1. Update the version in `Cargo.toml` and `Cargo.lock`, and add `docs/releases/vX.Y.Z.md`. Put upgrade steps first. This file is used verbatim as the release notes on both hosts.
2. Push the release commit to GitHub `main` and wait for GitHub CI to pass on that exact SHA. Fast-forward Codeberg `main` to the same commit (do not force-push).
3. Create the `vX.Y.Z` tag once on the tested commit and push it to both GitHub and Codeberg. The tag workflows verify the commit, version, and release notes before publishing; pushing `main` alone does not publish.
4. Confirm both remotes resolve the tag to the same commit and display the matching release notes. If publishing fails after tagging, rerun the failed workflow instead of moving the tag. Any existing release with mismatched notes or publish state requires manual review.

GitHub Releases attaches x86-64 `.deb` (Debian 13) and `.rpm` (Fedora 45) packages plus `SHA256SUMS`. Codeberg publishes source-only releases. Users can also install any tagged release with Nix or Cargo.
