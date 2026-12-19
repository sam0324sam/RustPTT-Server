#!/usr/bin/env bash
# Builds the Docker-free VPS bundle on this PC:
#   rust/dist/rustptt-server-vps-x86_64-<version>-<commit>.tar.gz
# holding a static musl rustptt-server (with denoise), install.sh, the OTA receiver and the
# systemd units.
# Mainland China VPSes can't pull from ghcr.io, so the bundle is copied over with deploy.sh.
#
#   package.sh [--arch x86_64|aarch64] [--name NAME]
#     --arch  target architecture (default x86_64). Built natively, so Docker must run on a
#             machine of that architecture (CI builds aarch64 on an arm runner).
#     --name  bundle name, also its top-level directory (default
#             rustptt-server-vps-<arch>-<version>-<commit>); used for release assets.
# Prints the path of the bundle.
set -euo pipefail
export MSYS_NO_PATHCONV=1

arch=x86_64
name=
while [ $# -gt 0 ]; do
  case "$1" in
    --arch) arch=${2:?--arch needs a value}; shift 2 ;;
    --name) name=${2:?--name needs a value}; shift 2 ;;
    *) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2 ;;
  esac
done
case "$arch" in
  x86_64|aarch64) ;;
  *) echo "unsupported --arch $arch (x86_64 or aarch64)" >&2; exit 2 ;;
esac
docker_arch=$(docker info --format '{{.Architecture}}')
[ "$docker_arch" = "$arch" ] || { echo "--arch $arch needs a Docker host of that architecture; this one is $docker_arch" >&2; exit 2; }

deploy_dir=$(cd "$(dirname "$0")" && pwd)
rust_dir=$(cd "$deploy_dir/../../.." && pwd)
repo_dir=$(cd "$rust_dir/.." && pwd)
winpath() { (cd "$1" && (pwd -W 2>/dev/null || pwd)); }

target=$arch-unknown-linux-musl
"$rust_dir/cargo-linux.sh" rustptt-server build --release --locked --features denoise --target "$target"

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$rust_dir/rustptt-server/Cargo.toml" | head -n1)
commit=$(cd "$repo_dir" && git rev-parse --short HEAD)
(cd "$repo_dir" && git diff --quiet HEAD -- rust) || commit="$commit-dirty"
version_line="rustptt-server-vps-$arch-$version-$commit"
[ -n "$name" ] || name=$version_line
mkdir -p "$rust_dir/dist"

# Assemble inside Linux so the archive carries proper Unix modes and owners.
docker run --rm \
  -v rustptt-target:/target:ro \
  -v "$(winpath "$deploy_dir"):/deploy:ro" \
  -v "$(winpath "$deploy_dir/../ota"):/ota:ro" \
  -v "$(winpath "$rust_dir/dist"):/out" \
  rustptt-build:local bash -euc "
    s=/tmp/$name; mkdir \$s
    install -m 0755 /target/$target/release/rustptt-server \$s/
    install -m 0755 /deploy/install.sh \$s/
    install -m 0755 /ota/rustptt-ota-receive \$s/
    install -m 0755 /deploy/rustptt-state-backup \$s/
    install -m 0644 /deploy/rustptt-server.service /deploy/rustptt-firewall.service /deploy/rustptt-server-datadisk.conf \$s/
    install -m 0644 /deploy/rustptt-state-backup.service /deploy/rustptt-state-backup.timer \$s/
    echo '$version_line' >\$s/VERSION
    (cd \$s && sha256sum rustptt-server rustptt-ota-receive >SHA256SUMS)
    tar -czf /out/$name.tar.gz --owner=0 --group=0 -C /tmp $name
  "
echo "$rust_dir/dist/$name.tar.gz"
