#!/usr/bin/env bash
set -euo pipefail
case $1 in
  deb) export DEBIAN_FRONTEND=noninteractive; apt-get -qq update; apt-get -qy install /dist/*.deb; dpkg-query -W zaribox podman ;;
  rpm) dnf -y install /dist/*.rpm; rpm -q zaribox podman ;;
  *) exit 2 ;;
esac
for bin in zaribox zaribox-mcp; do
  test -x /usr/bin/$bin
  linked=$(ldd /usr/bin/$bin)
  if grep -F 'not found' <<< "$linked"; then exit 1; fi
done
[[ $(zaribox --version) =~ ^zaribox\ [0-9]+\.[0-9]+\.[0-9]+$ ]]
zaribox-mcp --help >/dev/null
podman --version
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
export HOME="$scratch/home" XDG_RUNTIME_DIR="$scratch/run" XDG_STATE_HOME="$scratch/state" XDG_CONFIG_HOME="$scratch/config" XDG_DATA_HOME="$scratch/data" XDG_CACHE_HOME="$scratch/cache"
install -d -m700 "$HOME" "$XDG_RUNTIME_DIR" "$scratch/project"
cd "$scratch/project"
zaribox init --agent
zaribox validate agentbox.yaml
