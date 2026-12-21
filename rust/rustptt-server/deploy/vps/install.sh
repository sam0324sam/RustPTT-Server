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
#   --data-disk ID_OR_DEV   keep the location history on a separate disk, mounted at
#                           /var/lib/rustptt-locations: an Alibaba Cloud disk ID (d-...) or a
#                           /dev path. A disk with a filesystem is used only if it holds the
#                           .rustptt-locations marker; nothing is changed otherwise.
#   --format-new-disk       allow formatting the --data-disk (ext4), only if it is blank: no
#                           filesystem, partition table or other signature
#   --ota-key FILE          set up APK update pushes from CI: a restricted SSH account
#                           (rustptt-ota) whose only power is to drop latest.apk/latest.json into
#                           /var/lib/rustptt-ota, which the server offers to the radios. FILE
#                           holds the CI public key(s), one per line; keys are added, never
#                           duplicated. Needs jq (installed if missing; if no package
#                           mirror is reachable the install goes on and only OTA waits).
#   --rollback              go back to the version the last upgrade replaced: swap the installed
#                           binary and unit with the kept .prev copies, restart and wait up to
#                           20 s for it (exit 1 if not ready). Must be the only option; nothing
#                           else (env file, firewall, state) is touched. Any bundle directory works.
#
# Re-running is an upgrade: the binary and unit files are replaced and the service restarted.
# The env file, state, swap, data disk and OTA setup are kept unless an option above changes them.
# When the new binary differs from the installed one, the installed binary and unit are kept as
# /usr/local/bin/rustptt-server.prev and /etc/rustptt-server/rustptt-server.service.prev; if the
# new version is not ready within 20 s, they are put back automatically and the run exits 1.
# The readiness check uses the UDP ping, so MUMBLE_CONFIG_ALLOWPING must stay on (install.sh
# refuses to run otherwise).
#
# Each run (--rollback too) is appended to /var/log/rustptt-install.log, and it goes on to the
# end, automatic rollback included, even when the ssh session that started it is lost.
set -euo pipefail

BIN_DST=/usr/local/bin/rustptt-server
ETC=/etc/rustptt-server
ENV_FILE=$ETC/rustptt-server.env
STATE_DIR=/var/lib/rustptt-server
STATE_FILE=$STATE_DIR/rustptt-server.json
UNIT_DIR=/etc/systemd/system
SVC_USER=rustptt
LOC_MNT=/var/lib/rustptt-locations
LOC_MARKER=.rustptt-locations
LOC_UUID_FILE=$ETC/datadisk.uuid
LOC_DROPIN=$UNIT_DIR/rustptt-server.service.d/datadisk.conf
OTA_USER=rustptt-ota
OTA_DIR=/var/lib/rustptt-ota
OTA_BIN=/usr/local/bin/rustptt-ota-receive
UNIT_FILE=$UNIT_DIR/rustptt-server.service
# The version an upgrade replaced. The unit goes with the binary: an older binary may not speak
# the newer unit's readiness protocol (Type=notify waits for READY=1).
BIN_PREV=$BIN_DST.prev
UNIT_PREV=$ETC/rustptt-server.service.prev
READY_WAIT=20
INSTALL_LOG=/var/log/rustptt-install.log

here=$(cd "$(dirname "$0")" && pwd)
state_src=""
server_password=""
port=64738
swap_mb=1024
firewall=1
data_disk=""
format_new_disk=0
ota_key=""

die() { echo "error: $*" >&2; exit 1; }
step() { echo "==> $*"; }
warn() { echo "warning: $*" >&2; }
# apt_install PKG...: one bounded try that returns non-zero instead of exiting. A server whose
# package mirror is unreachable still gets a working voice server; only the extras are skipped.
apt_install() {
  local o=(-o Acquire::Retries=2 -o Acquire::http::Timeout=20 -o Acquire::https::Timeout=20)
  timeout 300 apt-get "${o[@]}" update -q >/dev/null 2>&1 &&
    DEBIAN_FRONTEND=noninteractive timeout 300 apt-get "${o[@]}" install -y -q --no-install-recommends "$@" >/dev/null 2>&1
}

# --rollback is handled on its own, before anything else.
rollback=0
for arg in "$@"; do [ "$arg" != --rollback ] || rollback=1; done
[ "$rollback" -eq 0 ] || [ $# -eq 1 ] || die "--rollback must be the only option (usage: install.sh --rollback)"
[ "$rollback" -eq 0 ] || shift

while [ $# -gt 0 ]; do
  case "$1" in
    --state) state_src=${2:?}; shift 2 ;;
    --server-password) server_password=${2:?}; shift 2 ;;
    --port) port=${2:?}; shift 2 ;;
    --swap-mb) swap_mb=${2:?}; shift 2 ;;
    --no-firewall) firewall=0; shift ;;
    --data-disk) data_disk=${2:?}; shift 2 ;;
    --format-new-disk) format_new_disk=1; shift ;;
    --ota-key) ota_key=${2:?}; shift 2 ;;
    -h|--help) sed -n '2,39p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown option $1 (see --help)" ;;
  esac
done

# --- Data disk checks. They only read (the marker check mounts read-only at a temporary
# path) and all run before anything on this machine is changed.

disk_tmp_mnt=""
cleanup_disk_tmp_mnt() {
  if [ -n "$disk_tmp_mnt" ]; then
    ! mountpoint -q "$disk_tmp_mnt" || umount "$disk_tmp_mnt" || true
    rmdir "$disk_tmp_mnt" 2>/dev/null || true
    disk_tmp_mnt=""
  fi
}
# Set once this script has stopped the server: if it then fails, voice comes back up anyway
# (without the data disk, the server keeps locations in memory).
svc_stopped=0
# The tee that copies the output to the install log (set further down).
tee_pid=""
on_exit() {
  local rc=$?
  cleanup_disk_tmp_mnt
  if [ "$rc" -ne 0 ] && [ "$svc_stopped" -eq 1 ]; then
    echo "install failed; starting rustptt-server again" >&2
    systemctl start rustptt-server || true
  fi
  # Let tee write the last lines before the shell prompt (or deploy.sh) comes back.
  if [ -n "$tee_pid" ]; then
    exec >&- 2>&-
    wait "$tee_pid" 2>/dev/null || true
  fi
}
trap on_exit EXIT

# The port in the env file (64738 if there is none yet).
env_port() {
  local p=""
  [ ! -f "$ENV_FILE" ] || p=$(sed -n 's/^MUMBLE_CONFIG_PORT=//p' "$ENV_FILE" | tail -n1)
  echo "${p:-64738}"
}

# put_file MODE SRC DST: replaces DST through a temporary file next to it, so DST is never
# half written.
put_file() {
  install -m "$1" "$2" "$3.new"
  mv -f "$3.new" "$3"
}

# wait_ready SECONDS: succeeds once, within SECONDS, the service is active (Type=notify: after
# READY=1) with no start job still pending (so the answer comes from the new process) and
# answers a UDP ping on $port.
wait_ready() {
  local end=$((SECONDS + $1)) ok
  while [ "$SECONDS" -lt "$end" ]; do
    # The braces keep 2>/dev/null to the open: on a bare exec it would silence stderr for good.
    if systemctl is-active --quiet rustptt-server.service \
      && ! systemctl list-jobs --no-legend rustptt-server.service 2>/dev/null | grep -q rustptt-server \
      && { exec 3<>"/dev/udp/127.0.0.1/$port"; } 2>/dev/null; then
      ok=0
      printf '\0\0\0\0\0\0\0\0\0\0\0\1' >&3
      if [ "$(timeout 1 head -c 24 <&3 | wc -c)" -eq 24 ]; then ok=1; fi
      exec 3>&- 3<&-
      [ "$ok" -eq 0 ] || return 0
    fi
    sleep 1
  done
  return 1
}

# Restarts the server without waiting for READY=1 (TimeoutStartSec=30 would block longer than
# the readiness wait); wait_ready follows.
restart_server() {
  systemctl restart --no-block rustptt-server.service || true
}

journal_tail() {
  journalctl -u rustptt-server -n "${1:-10}" --no-pager -o cat || true
}

# Prints the block device for an Alibaba Cloud disk ID (d-...) or a /dev path.
resolve_disk() {
  local arg=$1 id p
  case "$arg" in
    d-*)
      id=${arg#d-}
      [[ "$id" =~ ^[A-Za-z0-9]+$ ]] || die "bad disk ID $arg"
      for p in "/dev/disk/by-id/virtio-$id" "/dev/disk/by-id/nvme-Alibaba_Cloud_Elastic_Block_Storage_$id"; do
        if [ -e "$p" ]; then readlink -f "$p"; return 0; fi
      done
      die "disk $arg not found (no /dev/disk/by-id/virtio-$id or .../nvme-Alibaba_Cloud_Elastic_Block_Storage_$id); is it attached to this instance? Nothing was changed."
      ;;
    /dev/*) readlink -f "$arg" ;;
    *) die "--data-disk wants an Alibaba Cloud disk ID (d-...) or a /dev path, not $arg" ;;
  esac
}

# Prints nothing when DEV is blank: no filesystem, partition table or other signature.
# Any probe error counts as "not blank".
disk_signatures() {
  local dev=$1 out rc=0
  out=$(wipefs --no-act "$dev" 2>&1) || { echo "wipefs failed: $out"; return 0; }
  [ -z "$out" ] || echo "$out"
  out=$(blkid -p -o export "$dev" 2>&1) || rc=$?
  case "$rc" in
    0) echo "$out" ;;
    2) ;;  # nothing found
    *) echo "blkid -p failed ($rc): $out" ;;
  esac
}

# Refuses (exits) unless DEV is a whole disk that nothing uses: not mounted, not swap, not
# the disk / lives on, no partitions or holders. Also refuses when $LOC_MNT is in use.
check_disk_unused() {
  local dev=$1 kname mm root_src
  [ -b "$dev" ] || die "$dev is not a block device. Nothing was changed."
  kname=$(basename "$dev")
  case "$(lsblk -dn -o TYPE "$dev")" in
    disk|loop) ;;
    *) die "$dev is a $(lsblk -dn -o TYPE "$dev"), not a whole disk. Nothing was changed." ;;
  esac
  [ "$(lsblk -dn -o RO "$dev" | tr -d ' ')" = 0 ] || die "$dev is read-only. Nothing was changed."
  mm=$(lsblk -dn -o MAJ:MIN "$dev" | tr -d ' ')
  if [ -n "$(findmnt -rn -S "$dev")" ] || findmnt -rn -o MAJ:MIN | grep -x "$mm" >/dev/null; then
    die "$dev is mounted ($(findmnt -rn -o TARGET -S "$dev" | paste -sd' ' -)). Refusing to touch a disk in use; to keep using the current data disk, run install.sh without --data-disk. Nothing was changed."
  fi
  if swapon --noheadings --show=NAME | xargs -r -n1 readlink -f | grep -x "$dev" >/dev/null; then
    die "$dev is used as swap. Nothing was changed."
  fi
  root_src=$(findmnt -n -o SOURCE /)
  root_src=${root_src%%\[*}
  if [ -b "$root_src" ] && lsblk -nrs -o KNAME "$root_src" | grep -x "$kname" >/dev/null; then
    die "$dev holds the root filesystem. Nothing was changed."
  fi
  if [ "$(lsblk -n -o NAME "$dev" | wc -l)" -gt 1 ] || [ -n "$(ls -A "/sys/class/block/$kname/holders" 2>/dev/null)" ]; then
    die "$dev has partitions or is in use by another device:
$(lsblk "$dev")
Refusing to touch it. Nothing was changed."
  fi
  if mountpoint -q "$LOC_MNT"; then
    die "something is already mounted on $LOC_MNT ($(findmnt -n -o SOURCE "$LOC_MNT")); umount it first. Nothing was changed."
  fi
}

# Refuses (exits) unless DEV holds ext4 with the marker file. Mounts it read-only (no
# journal replay) at a temporary path to look, then unmounts it.
check_disk_has_marker() {
  local dev=$1 fstype ok=0
  fstype=$(blkid -p -o value -s TYPE "$dev" 2>/dev/null || true)
  [ "$fstype" = ext4 ] || die "$dev is not blank and holds no ext4 filesystem ($(disk_signatures "$dev" | paste -sd' ' -)). Not a RustPTT location disk; nothing was changed."
  disk_tmp_mnt=$(mktemp -d /run/rustptt-disk-check.XXXXXX)
  mount -t ext4 -o ro,noload,nosuid,nodev,noexec "$dev" "$disk_tmp_mnt" \
    || die "cannot mount $dev read-only to look for the $LOC_MARKER marker. Nothing was changed."
  # A regular file, never a symlink (-f and -s follow symlinks, so -L is checked too).
  if [ -f "$disk_tmp_mnt/$LOC_MARKER" ] && [ ! -L "$disk_tmp_mnt/$LOC_MARKER" ] && [ -s "$disk_tmp_mnt/$LOC_MARKER" ]; then
    ok=1
  fi
  umount "$disk_tmp_mnt"
  cleanup_disk_tmp_mnt
  [ "$ok" -eq 1 ] || die "$dev has an ext4 filesystem without the $LOC_MARKER marker: not a RustPTT location disk (or one set up by hand). Refusing to use it. Nothing was changed."
}

[ "$(id -u)" -eq 0 ] || die "run as root"
command -v systemctl >/dev/null || die "systemd is required"

# --- From here on the run must reach its end, automatic rollback included, even when the ssh
# session that started it is lost (Ctrl+C, the PC sleeping, a dropped link). So hangups and
# interrupts are ignored, and the output goes through tee to the terminal and the install log:
# tee -p keeps writing the log after the terminal side is gone, and with SIGPIPE ignored a closed
# terminal can never kill this script (or its children) on a write. The ignored signals are
# inherited by everything started below; kill -TERM still stops a run.
trap '' HUP INT PIPE
(umask 077 && touch "$INSTALL_LOG")
mode="install or upgrade"
[ "$rollback" -eq 0 ] || mode="--rollback"
# Options are not logged: --server-password would end up in the log.
printf '\n=== %s install.sh %s from %s ===\n' "$(date '+%F %T %z')" "$mode" "$here" >>"$INSTALL_LOG"
exec > >(tee -p -a "$INSTALL_LOG") 2>&1
tee_pid=$!

# The readiness wait (and so the automatic rollback) needs the UDP ping. The env file is read the
# way the server reads it: other spellings such as MUMBLE_CONFIG_ALLOW_PING count too, the last
# one wins, and only 1, true or yes (any case) keep the ping on.
check_ping_on() {
  local line key val="" seen=0
  [ -f "$ENV_FILE" ] || return 0
  while IFS= read -r line || [ -n "$line" ]; do
    [[ "$line" =~ ^[[:space:]]*MUMBLE_CONFIG_([A-Za-z0-9_]*)[[:space:]]*=(.*)$ ]] || continue
    key=${BASH_REMATCH[1]//_/}
    [ "${key^^}" = ALLOWPING ] || continue
    val=${BASH_REMATCH[2]}
    seen=1
  done <"$ENV_FILE"
  [ "$seen" -eq 1 ] || return 0
  # systemd drops the whitespace and quotes around a value.
  val=${val#"${val%%[![:space:]]*}"}
  val=${val%"${val##*[![:space:]]}"}
  if [[ "$val" =~ ^\"(.*)\"$ ]] || [[ "$val" =~ ^\'(.*)\'$ ]]; then val=${BASH_REMATCH[1]}; fi
  case "${val,,}" in
    1|true|yes) ;;
    *) die "$ENV_FILE sets MUMBLE_CONFIG_ALLOWPING=$val, which turns the UDP ping off. install.sh checks that the server is ready, and decides whether to roll back, with that ping: remove the line (or set it to true), then run install.sh again. Nothing was changed." ;;
  esac
}
check_ping_on

# --- Manual rollback: swap the installed and the .prev binary and unit, restart, wait. Nothing
# else is touched (env file, firewall, state, data disk, OTA).
if [ "$rollback" -eq 1 ]; then
  [ -f "$BIN_PREV" ] || die "no previous version to roll back to"
  [ -f "$BIN_DST" ] || die "$BIN_DST is missing; reinstall from a bundle instead"
  [ ! -f "$UNIT_PREV" ] || [ -f "$UNIT_FILE" ] || die "$UNIT_FILE is missing; reinstall from a bundle instead"
  port=$(env_port)
  step "rolling back to the previous version"
  # Stage all four copies next to their targets first, then move them into place.
  install -m 0755 "$BIN_PREV" "$BIN_DST.new"
  install -m 0755 "$BIN_DST" "$BIN_PREV.new"
  swap_unit=0
  if [ -f "$UNIT_PREV" ]; then
    install -m 0644 "$UNIT_PREV" "$UNIT_FILE.new"
    install -m 0644 "$UNIT_FILE" "$UNIT_PREV.new"
    swap_unit=1
  fi
  mv -f "$BIN_DST.new" "$BIN_DST"
  mv -f "$BIN_PREV.new" "$BIN_PREV"
  if [ "$swap_unit" -eq 1 ]; then
    mv -f "$UNIT_FILE.new" "$UNIT_FILE"
    mv -f "$UNIT_PREV.new" "$UNIT_PREV"
  fi
  systemctl daemon-reload
  restart_server
  step "waiting up to $READY_WAIT s for the server to be ready on udp/$port"
  if wait_ready "$READY_WAIT"; then
    journal_tail 3
    echo
    echo "Rolled back. The replaced version is now $BIN_PREV; run --rollback again to return to it."
    exit 0
  fi
  journal_tail
  die "the rolled-back version is not ready after $READY_WAIT s; see: journalctl -u rustptt-server"
fi

[ -x "$here/rustptt-server" ] || die "rustptt-server binary not found next to install.sh"
# The bundle's architecture is the binary's ELF e_machine (bytes 18-19, little endian).
case "$(od -An -tx1 -j18 -N2 "$here/rustptt-server" | tr -d ' \n')" in
  3e00) bundle_arch=x86_64 ;;
  b700) bundle_arch=aarch64 ;;
  *) bundle_arch=unknown ;;
esac
[ "$(uname -m)" = "$bundle_arch" ] || die "this bundle is for $bundle_arch, machine is $(uname -m)"
[ -z "$state_src" ] || [ -f "$state_src" ] || die "state file $state_src not found"
[[ "$port" =~ ^[0-9]+$ ]] && [ "$port" -ge 1 ] && [ "$port" -le 65535 ] || die "bad --port $port"
[[ "$swap_mb" =~ ^[0-9]+$ ]] || die "bad --swap-mb $swap_mb"
[ "$format_new_disk" -eq 0 ] || [ -n "$data_disk" ] || die "--format-new-disk needs --data-disk"
if [ -n "$data_disk" ] || [ -f "$LOC_UUID_FILE" ]; then
  [ -f "$here/rustptt-server-datadisk.conf" ] || die "rustptt-server-datadisk.conf not found next to install.sh"
fi

if [ -n "$ota_key" ]; then
  [ -f "$ota_key" ] || die "OTA key file $ota_key not found"
  [ -f "$here/rustptt-ota-receive" ] || die "rustptt-ota-receive not found next to install.sh"
  ota_keys=$(grep -v -E '^[[:space:]]*(#|$)' "$ota_key" || true)
  [ -n "$ota_keys" ] || die "OTA key file $ota_key holds no public key"
  # Bare public keys only: no options in front (the forced command is added here).
  while IFS= read -r line; do
    [[ "$line" =~ ^(ssh-ed25519|ssh-rsa|ecdsa-sha2-nistp(256|384|521)|sk-ssh-ed25519@openssh\.com|sk-ecdsa-sha2-nistp256@openssh\.com)\ [A-Za-z0-9+/]+=*(\ .*)?$ ]] \
      || die "OTA key file $ota_key: not a plain public key line: ${line:0:40}"
  done <<<"$ota_keys"
fi

disk_dev=""
disk_format=0
if [ -n "$data_disk" ]; then
  disk_dev=$(resolve_disk "$data_disk")
  step "checking data disk $data_disk ($disk_dev)"
  check_disk_unused "$disk_dev"
  # mkfs.ext4, and e2fsck for the boot-time fsck; wipefs is in util-linux.
  if ! command -v mkfs.ext4 >/dev/null || ! command -v wipefs >/dev/null; then
    step "installing e2fsprogs"
    apt_install e2fsprogs util-linux || die "could not install e2fsprogs (is a package mirror reachable?)"
  fi
  sigs=$(disk_signatures "$disk_dev")
  if [ -z "$sigs" ]; then
    [ "$format_new_disk" -eq 1 ] || die "$disk_dev is blank. To format it as the location disk, add --format-new-disk. Nothing was changed."
    disk_format=1
  else
    [ "$format_new_disk" -eq 0 ] || die "--format-new-disk refused: $disk_dev is not blank:
$sigs
It is never formatted. To reuse a RustPTT location disk, drop --format-new-disk. Nothing was changed."
    check_disk_has_marker "$disk_dev"
  fi
fi
# --- End of the data disk checks.

if [ "$firewall" -eq 1 ] && ! command -v nft >/dev/null; then
  step "installing nftables"
  if ! apt_install nftables; then
    warn "could not install nftables (no package mirror reachable?); continuing without the firewall, the cloud security group still filters inbound"
    firewall=0
  fi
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
RUSTPTT_DENOISE_BITRATE=32000
# Only needed to set or reset the SuperUser password; the hash is kept in the state file.
#MUMBLE_SUPERUSER_PASSWORD=
EOF
  umask 022
fi
chown root:root "$ENV_FILE"
chmod 0600 "$ENV_FILE"

# Spot reclaim notice (src/spot.rs): on Aliyun or Tencent the server reads the instance metadata
# and drops every client shortly before a spot instance is reclaimed, so radios on a long 4G
# heartbeat start reconnecting at once. Detected on every run; elsewhere the setting is removed.
metadata_answers() { # host path: 0 if http://host/path answers 200 within 3 s
  local status
  status=$(timeout 3 bash -c 'exec 3<>"/dev/tcp/$1/80" && printf "GET %s HTTP/1.0\r\nHost: %s\r\n\r\n" "$2" "$1" >&3 &&
    head -c 12 <&3' _ "$1" "$2" 2>/dev/null) || true
  [[ $status == "HTTP/1."[01]" 200" ]]
}
spot_url=
if metadata_answers 100.100.100.200 /latest/meta-data/instance-id; then
  spot_url=http://100.100.100.200/latest/meta-data/instance/spot/termination-time
elif metadata_answers metadata.tencentyun.com /latest/meta-data/instance-id; then
  spot_url=http://metadata.tencentyun.com/latest/meta-data/spot/termination-time
fi
tmp=$(mktemp "$ETC/.env.XXXXXX")
grep -v '^RUSTPTT_SPOT_NOTICE_URL=' "$ENV_FILE" >"$tmp" || true
[ -z "$spot_url" ] || printf 'RUSTPTT_SPOT_NOTICE_URL=%s\n' "$spot_url" >>"$tmp"
chmod 0600 "$tmp"
mv "$tmp" "$ENV_FILE"
echo "spot reclaim notice: ${spot_url:-off (not on Aliyun or Tencent)}"
if [ -n "$server_password" ]; then
  step "setting the server password"
  tmp=$(mktemp "$ETC/.env.XXXXXX")
  grep -v '^MUMBLE_CONFIG_SERVERPASSWORD=' "$ENV_FILE" >"$tmp" || true
  printf 'MUMBLE_CONFIG_SERVERPASSWORD=%s\n' "$server_password" >>"$tmp"
  chmod 0600 "$tmp"
  mv "$tmp" "$ENV_FILE"
fi
port=$(env_port)

# --- OTA push account. Set up with --ota-key; a later run without it keeps what is there
# (and refreshes the receiver script).
if [ -n "$ota_key" ] || id "$OTA_USER" >/dev/null 2>&1; then
  step "OTA receiver ($OTA_USER, $OTA_DIR)"
  if ! command -v jq >/dev/null; then
    step "installing jq"
    apt_install jq || warn "could not install jq (no package mirror reachable?); APK pushes from CI are refused until jq is installed"
  fi
  if ! id "$OTA_USER" >/dev/null 2>&1; then
    useradd --system --create-home --home-dir "/home/$OTA_USER" --shell /bin/sh "$OTA_USER"
  fi
  passwd -l "$OTA_USER" >/dev/null   # no password login; keys only
  install -d -m 0755 -o "$OTA_USER" -g "$OTA_USER" "$OTA_DIR"
  if [ -f "$here/rustptt-ota-receive" ]; then
    install -m 0755 "$here/rustptt-ota-receive" "$OTA_BIN.new"
    mv -f "$OTA_BIN.new" "$OTA_BIN"
  fi
  [ -x "$OTA_BIN" ] || die "$OTA_BIN is missing; run install.sh from a bundle that has rustptt-ota-receive"
  ota_home=$(getent passwd "$OTA_USER" | cut -d: -f6)
  install -d -m 0700 -o "$OTA_USER" -g "$OTA_USER" "$ota_home/.ssh"
  ak=$ota_home/.ssh/authorized_keys
  if [ -n "$ota_key" ]; then
    tmp=$(mktemp "$ota_home/.ssh/.ak.XXXXXX")
    # Keep the lines already there that have exactly the restricted form (none other is
    # trusted), then add each new key unless its type and key data are already present.
    prefix="restrict,command=\"$OTA_BIN $OTA_DIR\" "
    if [ -f "$ak" ]; then
      while IFS= read -r line; do
        case "$line" in "$prefix"*) printf '%s\n' "$line" ;; esac
      done <"$ak" >"$tmp"
    fi
    while IFS= read -r line; do
      keydata=${line%% *}
      rest=${line#* }
      keydata="$keydata ${rest%% *}"
      grep -q -F -e " $keydata" "$tmp" 2>/dev/null || printf '%s%s\n' "$prefix" "$line" >>"$tmp"
    done <<<"$ota_keys"
    chown "$OTA_USER:$OTA_USER" "$tmp"
    chmod 0600 "$tmp"
    mv -f "$tmp" "$ak"
  fi
  [ -f "$ak" ] || echo "warning: $ak does not exist; no CI key can push updates (run install.sh with --ota-key)" >&2
  tmp=$(mktemp "$ETC/.env.XXXXXX")
  grep -v '^RUSTPTT_OTA_DIR=' "$ENV_FILE" >"$tmp" || true
  printf 'RUSTPTT_OTA_DIR=%s\n' "$OTA_DIR" >>"$tmp"
  chmod 0600 "$tmp"
  mv "$tmp" "$ENV_FILE"
fi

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
  # Per-source limits on NEW tcp connections (established sessions are accepted before them,
  # so an open ssh session is never cut). udp is not limited. Written to a .new file and
  # validated first: a kernel without dynamic sets gets the plain firewall instead.
  write_firewall() {  # write_firewall 1|0 (1 = with the rate limits)
    local sets="" ssh_rl="" ptt_rl=""
    if [ "$1" -eq 1 ]; then
      local s
      for s in rl_ssh4:ipv4_addr rl_ssh6:ipv6_addr rl_ptt4:ipv4_addr rl_ptt6:ipv6_addr; do
        sets="$sets  set ${s%%:*} {
    type ${s##*:}
    size 65535
    flags dynamic,timeout
    timeout 5m
  }
"
      done
      ssh_rl="    tcp dport { $ssh_ports } ct state new update @rl_ssh4 { ip saddr limit rate over 10/minute burst 20 packets } counter drop comment \"ssh: new connections per source\"
    tcp dport { $ssh_ports } ct state new update @rl_ssh6 { ip6 saddr limit rate over 10/minute burst 20 packets } counter drop
"
      ptt_rl="    tcp dport $port ct state new update @rl_ptt4 { ip saddr limit rate over 30/minute burst 60 packets } counter drop comment \"RustPTT: new connections per source\"
    tcp dport $port ct state new update @rl_ptt6 { ip6 saddr limit rate over 30/minute burst 60 packets } counter drop
"
    fi
    cat >"$ETC/firewall.nft.new" <<EOF
# Generated by RustPTT install.sh. Inbound filter only; outbound is untouched.
table inet rustptt
delete table inet rustptt
table inet rustptt {
${sets}  chain input {
    type filter hook input priority 0; policy drop;
    ct state established,related accept
    ct state invalid drop
    iif lo accept
    meta l4proto { 1, 58 } accept comment "icmp, icmpv6 (numbers: /etc/protocols may be missing)"
    udp dport { 68, 546 } accept comment "DHCP lease renewals"
${ssh_rl}    tcp dport { $ssh_ports } accept comment "ssh"
${ptt_rl}    tcp dport $port accept comment "RustPTT control (TLS)"
    udp dport $port accept comment "RustPTT voice and ping"
  }
}
EOF
  }
  write_firewall 1
  if ! nft -c -f "$ETC/firewall.nft.new" >/dev/null 2>&1; then
    echo "warning: nftables rate limits unsupported; installing the plain firewall" >&2
    write_firewall 0
  fi
  mv -f "$ETC/firewall.nft.new" "$ETC/firewall.nft"
  install -m 0644 "$here/rustptt-firewall.service" "$UNIT_DIR/rustptt-firewall.service"
fi

# --- ssh password login: only reported, never changed (the VPS is created with a key pair, which
# turns password login off; the admin logs in by key only).
ssh_pw=$(sshd -T 2>/dev/null | awk '$1 == "passwordauthentication" { print $2 }') || ssh_pw=""
case "$ssh_pw" in
  no) echo "ssh password login: off (ok)" ;;
  yes) echo "WARNING: ssh password login is ON: create the VPS with a key pair, or set PasswordAuthentication no yourself" >&2 ;;
  *) echo "ssh password login: unknown (sshd -T failed)" ;;
esac

# --- Data disk. Order: stop the service, format (only a disk found blank above), mount, then
# import --state below, then start.
if [ -n "$disk_dev" ]; then
  systemctl stop rustptt-server 2>/dev/null || true
  svc_stopped=1
  if [ "$disk_format" -eq 1 ]; then
    # Once more after the stop (which can take a while) and right before mkfs, in case anything
    # changed since the checks. A refusal here starts the server again (on_exit).
    check_disk_unused "$disk_dev"
    [ -z "$(disk_signatures "$disk_dev")" ] || die "$disk_dev is no longer blank; not formatting it."
    step "formatting $disk_dev (ext4, label rustptt-loc)"
    # mkfs.ext4 does not protect us: it asks before overwriting an existing filesystem only when
    # stdin and stdout are both terminals, and stdin is /dev/null here, so it would format
    # anything. The blank-disk probe just above is the guard. (No -F, and it can't be told "y".)
    mkfs.ext4 -q -L rustptt-loc "$disk_dev" </dev/null
    disk_tmp_mnt=$(mktemp -d /run/rustptt-disk-new.XXXXXX)
    mount -t ext4 "$disk_dev" "$disk_tmp_mnt"
    marker_id=$(od -An -tx1 -N16 /dev/urandom | tr -d ' \n')
    [[ "$marker_id" =~ ^[0-9a-f]{32}$ ]] || die "could not generate the marker ID"
    (umask 077 && printf '%s\n' "$marker_id" >"$disk_tmp_mnt/$LOC_MARKER")
    chown "$SVC_USER:$SVC_USER" "$disk_tmp_mnt" "$disk_tmp_mnt/$LOC_MARKER"
    chmod 0700 "$disk_tmp_mnt"
    chmod 0600 "$disk_tmp_mnt/$LOC_MARKER"
    sync
    umount "$disk_tmp_mnt"
    cleanup_disk_tmp_mnt
  fi
  disk_uuid=$(blkid -p -o value -s UUID "$disk_dev")
  [[ "$disk_uuid" =~ ^[0-9A-Fa-f-]+$ ]] || die "no filesystem UUID on $disk_dev"
  printf '%s\n' "$disk_uuid" >"$LOC_UUID_FILE"
  chmod 0644 "$LOC_UUID_FILE"
fi
# Also on every later run without --data-disk: keep the fstab line, drop-in and env setting.
if [ -f "$LOC_UUID_FILE" ]; then
  disk_uuid=$(head -n1 "$LOC_UUID_FILE")
  [[ "$disk_uuid" =~ ^[0-9A-Fa-f-]+$ ]] || die "bad UUID in $LOC_UUID_FILE"
  step "data disk UUID=$disk_uuid on $LOC_MNT"
  # The mount point on the system disk: root only, mode 0000, so nothing is ever written there
  # while the data disk is missing. Never chmod it while the data disk is mounted on it.
  if [ ! -e "$LOC_MNT" ]; then
    install -d -m 0000 -o root -g root "$LOC_MNT"
  elif ! mountpoint -q "$LOC_MNT"; then
    chown root:root "$LOC_MNT"
    chmod 0000 "$LOC_MNT"
  fi
  [ -e /etc/fstab ] || install -m 0644 /dev/null /etc/fstab
  tmp=$(mktemp /etc/.fstab.XXXXXX)
  rc=0
  grep -v -E "^[[:space:]]*[^#[:space:]]+[[:space:]]+$LOC_MNT/?[[:space:]]" /etc/fstab >"$tmp" || rc=$?
  [ "$rc" -le 1 ] || { rm -f "$tmp"; die "cannot read /etc/fstab"; }
  printf 'UUID=%s %s ext4 defaults,nofail,x-systemd.device-timeout=5s 0 2\n' "$disk_uuid" "$LOC_MNT" >>"$tmp"
  chmod 0644 "$tmp"
  mv "$tmp" /etc/fstab
  install -d -m 0755 "$(dirname "$LOC_DROPIN")"
  install -m 0644 "$here/rustptt-server-datadisk.conf" "$LOC_DROPIN"
  tmp=$(mktemp "$ETC/.env.XXXXXX")
  grep -v '^RUSTPTT_LOCATION_DIR=' "$ENV_FILE" >"$tmp" || true
  printf 'RUSTPTT_LOCATION_DIR=%s\n' "$LOC_MNT" >>"$tmp"
  chmod 0600 "$tmp"
  mv "$tmp" "$ENV_FILE"
  systemctl daemon-reload
  if [ -n "$disk_dev" ]; then
    step "mounting $disk_dev on $LOC_MNT"
    mount "$LOC_MNT"
    [ "$(findmnt -n -o SOURCE "$LOC_MNT")" = "$disk_dev" ] || { umount "$LOC_MNT"; die "$LOC_MNT is not $disk_dev after mounting"; }
    # A regular file, never a symlink: the chown/chmod below must not follow one off the disk.
    if [ ! -f "$LOC_MNT/$LOC_MARKER" ] || [ -L "$LOC_MNT/$LOC_MARKER" ] || [ ! -s "$LOC_MNT/$LOC_MARKER" ]; then
      umount "$LOC_MNT"
      die "$LOC_MARKER marker missing or not a regular file on $disk_dev"
    fi
    # The rustptt user ID can differ on a new instance; give the files to this one.
    chown "$SVC_USER:$SVC_USER" "$LOC_MNT"
    chmod 0700 "$LOC_MNT"
    find "$LOC_MNT" -xdev -mindepth 1 -maxdepth 1 ! -name lost+found -exec chown -R "$SVC_USER:$SVC_USER" {} +
    chmod 0600 "$LOC_MNT/$LOC_MARKER"
  elif ! mountpoint -q "$LOC_MNT"; then
    echo "warning: the data disk (UUID=$disk_uuid) is not mounted; locations stay in memory until it is: mount $LOC_MNT" >&2
  fi
fi

if [ -n "$state_src" ]; then
  step "importing state from $state_src"
  systemctl stop rustptt-server 2>/dev/null || true
  svc_stopped=1
  [ ! -f "$STATE_FILE" ] || cp -p "$STATE_FILE" "$STATE_FILE.bak-$(date +%Y%m%d%H%M%S)"
  install -m 0600 -o "$SVC_USER" -g "$SVC_USER" "$state_src" "$STATE_FILE"
fi

step "installing $BIN_DST"
# Keep the installed version for a rollback, but only when this bundle brings a different binary:
# re-running the same bundle must not overwrite the real previous version.
replaced=0
if [ -f "$BIN_DST" ] && ! cmp -s "$here/rustptt-server" "$BIN_DST"; then
  step "keeping the installed version as $BIN_PREV"
  put_file 0755 "$BIN_DST" "$BIN_PREV"
  if [ -f "$UNIT_FILE" ]; then
    put_file 0644 "$UNIT_FILE" "$UNIT_PREV"
  else
    rm -f "$UNIT_PREV"
  fi
  replaced=1
fi
put_file 0755 "$here/rustptt-server" "$BIN_DST"
put_file 0644 "$here/rustptt-server.service" "$UNIT_FILE"
install -m 0755 "$here/rustptt-state-backup" /usr/local/bin/rustptt-state-backup
install -m 0644 "$here/rustptt-state-backup.service" "$here/rustptt-state-backup.timer" "$UNIT_DIR/"

systemctl daemon-reload
# A backup timer that cannot start must not keep the server from being restarted.
systemctl enable -q --now rustptt-state-backup.timer \
  || echo "warning: could not enable rustptt-state-backup.timer; state backups are off" >&2
if [ "$firewall" -eq 1 ]; then
  systemctl enable -q rustptt-firewall.service
  systemctl restart rustptt-firewall.service
fi
systemctl enable -q rustptt-server.service
restart_server

step "waiting up to $READY_WAIT s for the server to be ready on udp/$port"
if ! wait_ready "$READY_WAIT"; then
  journal_tail
  [ "$replaced" -eq 1 ] || die "server did not answer; see: journalctl -u rustptt-server"
  echo "the new version is not ready; rolling back to the previous version" >&2
  put_file 0755 "$BIN_PREV" "$BIN_DST"
  [ ! -f "$UNIT_PREV" ] || put_file 0644 "$UNIT_PREV" "$UNIT_FILE"
  systemctl daemon-reload
  restart_server
  if wait_ready "$READY_WAIT"; then
    journal_tail
    die "upgrade failed; rolled back to the previous version"
  fi
  journal_tail
  die "upgrade failed, and the rolled-back previous version is not ready after $READY_WAIT s either; see: journalctl -u rustptt-server"
fi
journal_tail 3

echo
echo "RustPTT-Server is running on port $port (tcp+udp)."
grep -q '^MUMBLE_CONFIG_SERVERPASSWORD=.\+' "$ENV_FILE" \
  || echo "warning: no server password set; anyone who knows the address can join (--server-password)."
echo "Remember to open $port tcp+udp in the cloud provider's security group as well."
