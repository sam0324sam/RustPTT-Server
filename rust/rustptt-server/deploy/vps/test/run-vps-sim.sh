#!/usr/bin/env bash
# Deploys the newest rust/dist bundle with deploy.sh into a local stand-in for the VPS:
# Debian 13 under systemd, 512 MB RAM, 1 CPU, reached over ssh like the real machine.
# Installs twice (fresh install, then upgrade) and checks the result.
#
#   run-vps-sim.sh [--keep] [deploy.sh options...]
#     --keep  leave the container running afterwards (RustPTT on this PC's port 64748)
# Example: run-vps-sim.sh --server-password 5566 --state-from-nas
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
deploy="$here/../deploy.sh"
name=rustptt-vps-sim
image=rustptt-vps-sim:local
keep=0
[ "${1:-}" != --keep ] || { keep=1; shift; }

key_dir=$(mktemp -d)
cleanup() {
  rm -rf "$key_dir"
  [ "$keep" -eq 1 ] || docker rm -f "$name" >/dev/null 2>&1 || true
}
trap cleanup EXIT

docker build -q -t "$image" - <"$here/vps-sim.Dockerfile" >/dev/null
docker rm -f "$name" >/dev/null 2>&1 || true
MSYS_NO_PATHCONV=1 docker run -d --name "$name" --hostname vps-sim \
  --privileged --cgroupns=private --tmpfs /run --tmpfs /run/lock \
  --memory 512m --memory-swap 512m --cpus 1 \
  -p 127.0.0.1:2222:22 -p 64748:64738/tcp -p 64748:64738/udp \
  "$image" >/dev/null

ssh-keygen -q -t ed25519 -N '' -f "$key_dir/id"
MSYS_NO_PATHCONV=1 docker exec -i "$name" sh -c 'cat >/root/.ssh/authorized_keys && chmod 600 /root/.ssh/authorized_keys' <"$key_dir/id.pub"
export SSH_OPTS="-o Port=2222 -o IdentityFile=$key_dir/id -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
read -r -a ssh_opts <<<"$SSH_OPTS"
for _ in $(seq 1 30); do ssh "${ssh_opts[@]}" root@127.0.0.1 true 2>/dev/null && break; sleep 1; done

echo "### fresh install"
"$deploy" "$@" root@127.0.0.1
echo "### upgrade (same bundle again)"
"$deploy" "$@" root@127.0.0.1

echo "### checks"
ssh "${ssh_opts[@]}" root@127.0.0.1 'bash -s' <<'EOF'
set -u
fail=0
check() { if eval "$2" >/dev/null 2>&1; then echo "ok   $1"; else echo "FAIL $1"; fail=1; fi; }
check "service active"              "systemctl is-active --quiet rustptt-server"
check "service enabled at boot"     "systemctl is-enabled --quiet rustptt-server"
check "firewall table loaded"       "nft list table inet rustptt"
check "runs as rustptt, not root"   "[ \$(ps -o user= -C rustptt-server) = rustptt ]"
check "env file is 0600 root"       "[ \$(stat -c %a:%U /etc/rustptt-server/rustptt-server.env) = 600:root ]"
check "state file is 0600 rustptt"  "[ \$(stat -c %a:%U /var/lib/rustptt-server/rustptt-server.json) = 600:rustptt ]"
check "journald limit installed"    "test -f /etc/systemd/journald.conf.d/90-rustptt.conf"
check "denoise loaded"              "journalctl -u rustptt-server -o cat | grep -q 'denoise: DeepFilterNet3 loaded'"
echo "info server RSS: $(ps -o rss= -C rustptt-server | awk '{printf "%.0f MiB", $1/1024}')"
echo "info memory: $(free -m | awk '/^Mem:/ {print $3 " MiB used of " $2}')"
echo "info journal: $(journalctl -u rustptt-server -o cat | grep -E 'listening' | tail -n1)"
exit $fail
EOF
