#!/usr/bin/env bash
set -euo pipefail

fail() { printf '%s\n' "$*" >&2; exit 1; }

check_only=false
if [[ ${1:-} == --check ]]; then
  check_only=true
  shift
fi
[[ $# == 2 ]] || fail "Usage: bash scripts/publish-release.sh [--check] vX.Y.Z COMMIT"
tag=$1
event_sha=$2
[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "Expected a vX.Y.Z release tag: $tag"
[[ $event_sha =~ ^[0-9a-f]{40}$ ]] || fail 'Expected a full event SHA'
[[ ${GITHUB_REF:-refs/tags/$tag} == "refs/tags/$tag" ]] || fail 'Not a tag event'

commit=$(git rev-parse --verify "refs/tags/$tag^{commit}")
event_commit=$(git rev-parse --verify "$event_sha^{commit}")
[[ $commit == "$event_commit" && $commit == "$(git rev-parse HEAD)" ]] ||
  fail "Tag $tag, event SHA, and checked-out commit must agree"

version=$(awk '
  /^\[package\]$/ { in_package = 1; next }
  /^\[/ { in_package = 0 }
  in_package && /^version = "[0-9]+\.[0-9]+\.[0-9]+"$/ { split($0, fields, "\""); print fields[2] }
' Cargo.toml)
[[ v$version == "$tag" ]] || fail "Cargo.toml package version does not match $tag"
notes="docs/releases/$tag.md"
[[ -s $notes ]] || fail "Missing release notes: $notes"
# Read the notes only from the verified commit, not from an edited working tree.
git diff --quiet "$commit" -- Cargo.toml "$notes" || fail 'Release inputs differ from the tag'
git cat-file -e "$commit:$notes" || fail "Release notes are not tracked at $tag"
if $check_only; then
  printf 'Verified %s at %s (%s)\n' "$tag" "$commit" "$notes"
  exit 0
fi

: "${GITHUB_API_URL:?Missing release API URL}"
: "${GITHUB_REPOSITORY:?Missing repository name}"
: "${RELEASE_TOKEN:?Missing release token}"
releases_url="${GITHUB_API_URL%/}/repos/$GITHUB_REPOSITORY/releases"
release_url="$releases_url/tags/$tag"
response=$(mktemp)
trap 'rm -f -- "$response"' EXIT
api() {
  curl --silent --show-error --connect-timeout 10 --max-time 45 \
    --header "Authorization: token $RELEASE_TOKEN" \
    --header 'Accept: application/json' \
    --output "$response" --write-out '%{http_code}' "$@"
}
check_release() {
  jq -e --arg tag "$tag" --rawfile notes "$notes" '
    .tag_name == $tag and .draft == false and .prerelease == false and .body == $notes
  ' "$response" >/dev/null || fail "Release $tag does not match the tagged notes and publish state"
}

status=$(api "$release_url")
case $status in
  200) check_release; printf 'Release %s already matches the tag.\n' "$tag" ;;
  404)
    payload=$(jq -n --arg tag "$tag" --arg commit "$commit" --rawfile notes "$notes" '
      {tag_name: $tag, target_commitish: $commit, name: $tag, body: $notes, draft: false, prerelease: false}
    ')
    status=$(api --request POST --header 'Content-Type: application/json' \
      --data-binary "$payload" "$releases_url")
    [[ $status == 201 ]] || fail "Creating release $tag returned HTTP $status"
    status=$(api "$release_url")
    [[ $status == 200 ]] || fail "Reading back release $tag returned HTTP $status"
    check_release
    printf 'Published %s at %s.\n' "$tag" "$commit"
    ;;
  *) fail "Looking up release $tag returned HTTP $status" ;;
esac
