#!/usr/bin/env bash
# Installs or upgrades RustPTT-Server on a Debian 13 VPS (systemd, no Docker).
#
# Run as root from the unpacked bundle (the directory holding the rustptt-server binary):
#   ./install.sh [options]
#
# Options:
#   --state FILE            import rustptt-server.json (certificate, SuperUser hash, channels)
#                           from another server; replaces the current state
#   --server-password PW    password clients need to join; saved in the env file
#   --port N                TCP and UDP port (default 64738; first install only)
#   --swap-mb N             swap file size when the machine has no swap (default 1024, 0 = none)
#   --no-firewall           don't install the nftables firewall
#
# Re-running is an upgrade: the binary and unit files are replaced and the service restarted.
# The env file, state and swap are kept unless an option above changes them.
set -euo pipefail

BIN_DST=/usr/local/bin/rustptt-server
ETC=/etc/rustptt-server
ENV_FILE=$ETC/rustptt-server.env
STATE_DIR=/var/lib/rustptt-server
STATE_FILE=$STATE_DIR/rustptt-server.json
UNIT_DIR=/etc/systemd/system
SVC_USER=rustptt

here=$(cd "$(dirname "$0")" && pwd)
state_src=""
server_password=""
port=64738
swap_mb=1024
firewall=1

die() { echo "error: $*" >&2; exit 1; }
step() { echo "==> $*"; }

while [ $# -gt 0 ]; do
  case "$1" in
    --state) state_src=${2:?}; shift 2 ;;
    --server-password) server_password=${2:?}; shift 2 ;;
    --port) port=${2:?}; shift 2 ;;
    --swap-mb) swap_mb=${2:?}; shift 2 ;;
    --no-firewall) firewall=0; shift ;;
    -h|--help) sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown option $1 (see --help)" ;;
  esac
done

[ "$(id -u)" -eq 0 ] || die "run as root"
command -v systemctl >/dev/null || die "systemd is required"
[ "$(uname -m)" = x86_64 ] || die "this bundle is for x86_64, machine is $(uname -m)"
[ -x "$here/rustptt-server" ] || die "rustptt-server binary not found next to install.sh"
[ -z "$state_src" ] || [ -f "$state_src" ] || die "state file $state_src not found"
[[ "$port" =~ ^[0-9]+$ ]] && [ "$port" -ge 1 ] && [ "$port" -le 65535 ] || die "bad --port $port"
[[ "$swap_mb" =~ ^[0-9]+$ ]] || die "bad --swap-mb $swap_mb"
if [ "$firewall" -eq 1 ] && ! command -v nft >/dev/null; then
  step "installing nftables"
  apt-get update -q >/dev/null
  DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends nftables >/dev/null
fi

step "service user and directories"
if ! id "$SVC_USER" >/dev/null 2>&1; then
  useradd --system --home-dir "$STATE_DIR" --no-create-home --shell /usr/sbin/nologin "$SVC_USER"
fi
install -d -m 0750 -o root -g "$SVC_USER" "$ETC"
install -d -m 0700 -o "$SVC_USER" -g "$SVC_USER" "$STATE_DIR"

if [ ! -f "$ENV_FILE" ]; then
  step "writing $ENV_FILE"
  umask 077
  cat >"$ENV_FILE" <<EOF
# RustPTT-Server settings. Edit, then: systemctl restart rustptt-server
RUSTPTT_DATA_DIR=$STATE_DIR
MUMBLE_CONFIG_PORT=$port
MUMBLE_CONFIG_TIMEOUT=600
MUMBLE_CONFIG_BANDWIDTH=72000
MUMBLE_CONFIG_SERVERPASSWORD=
RUSTPTT_DENOISE_ENABLED=true
RUSTPTT_DENOISE_ATTEN_LIMIT_DB=30
RUSTPTT_DENOISE_BITRATE=32000
RUSTPTT_DENOISE_POST_FILTER=0.0
# Only needed to set or reset the SuperUser password; the hash is kept in the state file.
#MUMBLE_SUPERUSER_PASSWORD=
EOF
  umask 022
fi
chown root:root "$ENV_FILE"
chmod 0600 "$ENV_FILE"
if [ -n "$server_password" ]; then
  step "setting the server password"
  tmp=$(mktemp "$ETC/.env.XXXXXX")
  grep -v '^MUMBLE_CONFIG_SERVERPASSWORD=' "$ENV_FILE" >"$tmp" || true
  printf 'MUMBLE_CONFIG_SERVERPASSWORD=%s\n' "$server_password" >>"$tmp"
  chmod 0600 "$tmp"
  mv "$tmp" "$ENV_FILE"
fi
port=$(sed -n 's/^MUMBLE_CONFIG_PORT=//p' "$ENV_FILE" | tail -n1)
port=${port:-64738}

if [ "$swap_mb" -gt 0 ] && [ -z "$(swapon --noheadings --show=NAME)" ]; then
  step "creating ${swap_mb} MB swap file"
  fallocate -l "${swap_mb}M" /swapfile 2>/dev/null || dd if=/dev/zero of=/swapfile bs=1M count="$swap_mb" status=none
  chmod 0600 /swapfile
  mkswap -q /swapfile
  if swapon /swapfile 2>/dev/null; then
    grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >>/etc/fstab
  else
    echo "warning: this machine does not allow swap (container?); continuing without it" >&2
    rm -f /swapfile
  fi
fi
cat >/etc/sysctl.d/90-rustptt.conf <<'EOF'
# Swap only under real memory pressure; the voice server should stay in RAM.
vm.swappiness=10
EOF
sysctl -q -p /etc/sysctl.d/90-rustptt.conf

step "limiting journald disk use"
install -d /etc/systemd/journald.conf.d
cat >/etc/systemd/journald.conf.d/90-rustptt.conf <<'EOF'
[Journal]
SystemMaxUse=200M
SystemKeepFree=1G
RuntimeMaxUse=32M
MaxRetentionSec=1month
EOF
systemctl restart systemd-journald

if [ "$firewall" -eq 1 ]; then
  ssh_ports=$( (sshd -T 2>/dev/null || true) | awk '$1 == "port" { print $2 }' | sort -un | paste -sd, -)
  ssh_ports=${ssh_ports:-22}
  step "firewall: allow ssh ($ssh_ports) and RustPTT ($port tcp+udp), drop other inbound"
  cat >"$ETC/firewall.nft" <<EOF
# Generated by RustPTT install.sh. Inbound filter only; outbound is untouched.
table inet rustptt
delete table inet rustptt
table inet rustptt {
  chain input {
    type filter hook input priority 0; policy drop;
    ct state established,related accept
    ct state invalid drop
    iif lo accept
    meta l4proto { 1, 58 } accept comment "icmp, icmpv6 (numbers: /etc/protocols may be missing)"
    udp dport { 68, 546 } accept comment "DHCP lease renewals"
    tcp dport { $ssh_ports } accept comment "ssh"
    tcp dport $port accept comment "RustPTT control (TLS)"
    udp dport $port accept comment "RustPTT voice and ping"
  }
}
EOF
  install -m 0644 "$here/rustptt-firewall.service" "$UNIT_DIR/rustptt-firewall.service"
fi

if [ -n "$state_src" ]; then
  step "importing state from $state_src"
  systemctl stop rustptt-server 2>/dev/null || true
  [ ! -f "$STATE_FILE" ] || cp -p "$STATE_FILE" "$STATE_FILE.bak-$(date +%Y%m%d%H%M%S)"
  install -m 0600 -o "$SVC_USER" -g "$SVC_USER" "$state_src" "$STATE_FILE"
fi

step "installing $BIN_DST"
install -m 0755 "$here/rustptt-server" "$BIN_DST.new"
mv -f "$BIN_DST.new" "$BIN_DST"
install -m 0644 "$here/rustptt-server.service" "$UNIT_DIR/rustptt-server.service"

systemctl daemon-reload
if [ "$firewall" -eq 1 ]; then
  systemctl enable -q rustptt-firewall.service
  systemctl restart rustptt-firewall.service
fi
systemctl enable -q rustptt-server.service
systemctl restart rustptt-server.service

step "waiting for the server to answer pings on udp/$port"
ok=0
for _ in $(seq 1 30); do
  if exec 3<>"/dev/udp/127.0.0.1/$port" 2>/dev/null; then
    printf '\0\0\0\0\0\0\0\0\0\0\0\1' >&3
    if [ "$(timeout 1 head -c 24 <&3 | wc -c)" -eq 24 ]; then ok=1; fi
    exec 3>&- 3<&-
  fi
  [ "$ok" -eq 1 ] && break
  sleep 1
done
journalctl -u rustptt-server -n 3 --no-pager -o cat || true
[ "$ok" -eq 1 ] || die "server did not answer; see: journalctl -u rustptt-server"

echo
echo "RustPTT-Server is running on port $port (tcp+udp)."
grep -q '^MUMBLE_CONFIG_SERVERPASSWORD=.\+' "$ENV_FILE" \
  || echo "warning: no server password set; anyone who knows the address can join (--server-password)."
echo "Remember to open $port tcp+udp in the cloud provider's security group as well."
