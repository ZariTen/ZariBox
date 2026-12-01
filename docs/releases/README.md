# Publishing ZariBox

GitHub `main` is the source of truth. Codeberg publishes the same commit and tag; never create a release tag independently on Codeberg.

1. Update the package versions in `Cargo.toml` and `Cargo.lock`, and add `docs/releases/vX.Y.Z.md`. Put any upgrade steps first. The file is used verbatim on both hosts.
2. Push the release commit to GitHub `main`. Wait for GitHub CI to pass on that exact SHA. Fast-forward Codeberg `main` to it; do not force-push.
3. Create `vX.Y.Z` once, pointing at the tested commit. Push that same tag to GitHub and Codeberg. The tag workflows verify the commit, version and release notes before publishing; pushing `main` alone does not publish.
4. Check that both remote tags resolve to the same commit and both release pages show the tagged notes. If publishing fails after the tag is pushed, rerun the failed release job instead of moving the tag. An existing release with different notes or publish state needs manual review.

These are source releases. Install with the tagged Nix flake or Cargo if you need a local binary.
