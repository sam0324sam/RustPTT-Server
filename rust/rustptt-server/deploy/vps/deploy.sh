#!/usr/bin/env bash
# Copies the newest VPS bundle to a Debian 13 server and runs install.sh there.
#
#   deploy.sh [--build | --bundle FILE] [--state-from-nas] [install.sh options...] root@HOST
#
#   --build           run package.sh first (otherwise the newest rust/dist x86_64 bundle is used)
#   --bundle FILE     deploy this bundle (.tar.gz) instead, e.g. an aarch64 or release bundle
#   --state-from-nas  copy the live state (certificate, SuperUser hash, channels) from the NAS
#                     container straight to the VPS; it is never written on this PC.
#                     NAS_SSH (default "nas") and NAS_CONTAINER (default "rustptt-rs") pick
#                     the source.
# --ota-key FILE    (install.sh option) FILE is a public key file on this PC; it is copied over.
# Other options go to install.sh, e.g. --server-password change-me, --no-firewall.
# SSH_OPTS adds ssh/scp options for the VPS, e.g. SSH_OPTS="-o Port=2222 -i key".
# If this session is lost during the install, install.sh still finishes on the VPS (automatic
# rollback included); its output is in /var/log/rustptt-install.log there.

set -euo pipefail

deploy_dir=$(cd "$(dirname "$0")" && pwd)
dist=$(cd "$deploy_dir/../../.." && pwd)/dist
build=0
state_from_nas=0
ota_key_local=
bundle=
args=()
while [ $# -gt 1 ]; do
  case "$1" in
    --build) build=1; shift ;;
    --bundle) bundle=${2:?}; shift 2 ;;
    --state-from-nas) state_from_nas=1; shift ;;
    --ota-key) ota_key_local=${2:?}; shift 2 ;;
    *) args+=("$1"); shift ;;
  esac
done
[ $# -eq 1 ] || { sed -n "2,16p" "$0" | sed 's/^# \{0,1\}//'; exit 2; }
host=$1
read -r -a ssh_opts <<<"${SSH_OPTS:-}"

if [ -n "$bundle" ]; then
  [ "$build" -eq 0 ] || { echo "--build and --bundle exclude each other" >&2; exit 2; }
  [ -f "$bundle" ] || { echo "no such bundle: $bundle" >&2; exit 1; }
else
  [ "$build" -eq 0 ] || "$deploy_dir/package.sh" >/dev/null
  bundle=$(ls -t "$dist"/rustptt-server-vps-x86_64-*.tar.gz 2>/dev/null | head -n1 || true)
  [ -n "$bundle" ] || { echo "no bundle in $dist; run with --build" >&2; exit 1; }
fi
name=$(basename "$bundle" .tar.gz)
echo "==> $name -> $host"

scp -q "${ssh_opts[@]+"${ssh_opts[@]}"}" "$bundle" "$host:/root/$name.tar.gz"

remote_state=/root/.rustptt-state-import.json
if [ "$state_from_nas" -eq 1 ]; then
  echo "==> streaming state from ${NAS_SSH:-nas}:${NAS_CONTAINER:-rustptt-rs}"
  ssh "${NAS_SSH:-nas}" "docker exec ${NAS_CONTAINER:-rustptt-rs} cat /data/rustptt-server.json" \
    | ssh "${ssh_opts[@]+"${ssh_opts[@]}"}" "$host" "umask 077 && cat >$remote_state && test -s $remote_state"
  args+=(--state "$remote_state")
fi

remote_key=/root/.rustptt-ota-key.pub
if [ -n "$ota_key_local" ]; then
  [ -f "$ota_key_local" ] || { echo "no such key file: $ota_key_local" >&2; exit 1; }
  scp -q "${ssh_opts[@]+"${ssh_opts[@]}"}" "$ota_key_local" "$host:$remote_key"
  args+=(--ota-key "$remote_key")
fi
quoted=""
[ ${#args[@]} -eq 0 ] || quoted=$(printf ' %q' "${args[@]}")
ssh "${ssh_opts[@]+"${ssh_opts[@]}"}" "$host" "set -e
  cd /root && rm -rf '$name' && tar -xzf '$name.tar.gz'
  cd '$name' && sha256sum -c --quiet SHA256SUMS
  ./install.sh$quoted && rc=0 || rc=\$?
  rm -f $remote_state $remote_key
  exit \$rc"
