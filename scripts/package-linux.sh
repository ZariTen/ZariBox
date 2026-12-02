#!/usr/bin/env bash
set -euo pipefail
format=${1:?}
cd /src
version=$(awk -F '"' '/^version = / { print $2; exit }' Cargo.toml)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
if [[ ${GITHUB_REF_TYPE:-} == tag ]]; then
  [[ ${GITHUB_REF_NAME:-} == "v$version" ]]
fi
test "$(uname -m)" = x86_64
case $format in
  deb) ;;
  rpm) dnf -y --setopt=install_weak_deps=False install cargo gcc rpm-build ;;
  *) exit 2 ;;
esac
cargo test --release --locked --all-features
cargo build --release --locked --bins
root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
for bin in zaribox zaribox-mcp; do
  install -Dm755 "$CARGO_TARGET_DIR/release/$bin" "$root/usr/bin/$bin"
done
install -Dm644 README.md "$root/usr/share/doc/zaribox/README.md"
if [[ $format == deb ]]; then
  install -Dm644 LICENSE "$root/usr/share/doc/zaribox/copyright"
  mkdir "$root/DEBIAN"
  cat > "$root/DEBIAN/control" <<EOF
Package: zaribox
Version: $version-1
Architecture: amd64
Section: utils
Priority: optional
Maintainer: ZariTen <48529745+ZariTen@users.noreply.github.com>
Depends: libc6 (>= 2.41), libgcc-s1, podman
Homepage: https://github.com/ZariTen/ZariBox
Description: Declarative Podman container manager
 Manage DevBoxes and AgentBoxes from YAML; includes the AgentBox MCP server.
EOF
  dpkg-deb --root-owner-group --build "$root" "/dist/zaribox_${version}-1_amd64.deb"
else
  install -Dm644 LICENSE "$root/usr/share/licenses/zaribox/LICENSE"
  mkdir -p /tmp/rpmbuild/SPECS
  cat > /tmp/rpmbuild/SPECS/zaribox.spec <<'EOF'
%global debug_package %{nil}
Name: zaribox
Version: %{zaribox_version}
Release: 1%{?dist}
Summary: Declarative Podman container manager
License: GPL-3.0-only
URL: https://github.com/ZariTen/ZariBox
Requires: podman
BuildArch: x86_64

%description
Manage DevBoxes and AgentBoxes from YAML; includes the AgentBox MCP server.

%install
mkdir -p "%{buildroot}"
cp -a "%{zaribox_root}/." "%{buildroot}/"

%files
%{_bindir}/zaribox
%{_bindir}/zaribox-mcp
%doc %{_docdir}/zaribox/README.md
%license %{_licensedir}/zaribox/LICENSE
EOF
  rpmbuild -bb --define '_topdir /tmp/rpmbuild' --define "zaribox_root $root" --define "zaribox_version $version" /tmp/rpmbuild/SPECS/zaribox.spec
  install -m644 /tmp/rpmbuild/RPMS/x86_64/zaribox-*.rpm /dist/
fi
