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
#                           duplicated. Needs jq (installed if missing).
#   --no-ssh-hardening      don't add the key-only sshd drop-in (and remove it if an earlier
#                           run installed it). Without this option, password logins over ssh
#                           are turned off, but only when root (or the sudo user) already has
#                           a key in authorized_keys.
#
# Re-running is an upgrade: the binary and unit files are replaced and the service restarted.
# The env file, state, swap, data disk and OTA setup are kept unless an option above changes them.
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

here=$(cd "$(dirname "$0")" && pwd)
state_src=""
server_password=""
port=64738
swap_mb=1024
firewall=1
data_disk=""
format_new_disk=0
ota_key=""
ssh_hardening=1

die() { echo "error: $*" >&2; exit 1; }
step() { echo "==> $*"; }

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
    --no-ssh-hardening) ssh_hardening=0; shift ;;
    -h|--help) sed -n '2,31p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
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
on_exit() {
  local rc=$?
  cleanup_disk_tmp_mnt
  if [ "$rc" -ne 0 ] && [ "$svc_stopped" -eq 1 ]; then
    echo "install failed; starting rustptt-server again" >&2
    systemctl start rustptt-server || true
  fi
}
trap on_exit EXIT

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
    apt-get update -q >/dev/null
    DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends e2fsprogs util-linux >/dev/null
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
RUSTPTT_DENOISE_BITRATE=32000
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

# --- OTA push account. Set up with --ota-key; a later run without it keeps what is there
# (and refreshes the receiver script).
if [ -n "$ota_key" ] || id "$OTA_USER" >/dev/null 2>&1; then
  step "OTA receiver ($OTA_USER, $OTA_DIR)"
  if ! command -v jq >/dev/null; then
    step "installing jq"
    apt-get update -q >/dev/null
    DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends jq >/dev/null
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

# --- Key-only sshd. Never locks the admin out: only when a key is already authorized, validated
# with sshd -t first, and applied with a reload (existing sessions are kept).
SSHD_DROPIN=/etc/ssh/sshd_config.d/10-rustptt.conf
reload_sshd() { systemctl reload ssh 2>/dev/null || systemctl reload sshd 2>/dev/null; }
# Fills usable_keys with one line per key that can really log in as the account that is running
# this install ($SUDO_USER, else root). A line counts only if ssh-keygen accepts it AND its options
# are ones sshd accepts and that do not stop a login: no forced command=, no cert-authority, no
# expiry-time, and every option name is a known OpenSSH one (sshd rejects the whole file's line
# for a typo such as no-ptty). from= keys count and are shown with their restriction. A
# rejected line is reported with the reason, never with the key material.
usable_keys=()
opt_err=""
opt_from=""
# check_options OPTS: sets opt_err (empty = fine) and opt_from. OPTS is the options field;
# quoted values may hold commas and spaces.
check_options() {
  local o=$1 n=${#1} i c tok="" inq=0 name
  opt_err=""; opt_from=""
  for ((i = 0; i <= n; i++)); do
    c=${o:i:1}
    if [ "$inq" -eq 1 ]; then
      if [ "$c" = '\' ]; then tok+="$c${o:i+1:1}"; i=$((i + 1)); continue; fi
      [ "$c" != '"' ] || inq=0
      tok+=$c; continue
    fi
    if [ "$c" = '"' ]; then inq=1; tok+=$c; continue; fi
    if [ "$c" = , ] || [ "$i" -eq "$n" ]; then
      if [ -n "$tok" ]; then
        name=${tok%%=*}; name=${name,,}
        case "$name" in
          agent-forwarding|environment|no-agent-forwarding|no-port-forwarding|no-pty|no-user-rc|no-x11-forwarding|permitlisten|permitopen|port-forwarding|pty|no-touch-required|verify-required|restrict|tunnel|user-rc|x11-forwarding) ;;
          from) opt_from=${tok#*=} ;;
          command) opt_err="forced command" ;;
          cert-authority) opt_err="certificate authority line, not a login key" ;;
          expiry-time) opt_err="has an expiry-time" ;;
          *)
            if [[ "$name" =~ ^[a-z0-9-]{1,30}$ ]]; then opt_err="unknown option '$name' (sshd would reject the line)"
            else opt_err="malformed option (sshd would reject the line)"; fi ;;
        esac
      fi
      tok=""; continue
    fi
    tok+=$c
  done
  if [ "$inq" -eq 1 ] && [ -z "$opt_err" ]; then opt_err="unterminated quote in options"; fi
  return 0
}
collect_keys() {  # collect_keys FILE
  local f=$1 line opts fp tmp n=0 i c inq
  [ -f "$f" ] || return 0
  tmp=$(mktemp)
  while IFS= read -r line || [ -n "$line" ]; do
    n=$((n + 1))
    line=${line%$'\r'}
    line=${line#"${line%%[![:space:]]*}"}
    [[ "$line" =~ ^(#|$) ]] && continue
    printf '%s\n' "$line" >"$tmp"
    if ! fp=$(ssh-keygen -lf "$tmp" 2>/dev/null); then
      echo "WARNING: not counting line $n of $f: not a valid ssh key" >&2
      continue
    fi
    opts=""
    if ! [[ "$line" =~ ^(ssh-|ecdsa-|sk-) ]]; then
      inq=0
      for ((i = 0; i < ${#line}; i++)); do
        c=${line:i:1}
        if [ "$inq" -eq 1 ] && [ "$c" = '\' ]; then i=$((i + 1)); continue; fi
        if [ "$c" = '"' ]; then inq=$((1 - inq)); continue; fi
        if [ "$inq" -eq 0 ] && [[ "$c" == [[:space:]] ]]; then break; fi
      done
      opts=${line:0:i}
    fi
    check_options "$opts"
    if [ -n "$opt_err" ]; then
      echo "WARNING: not counting line $n of $f: $opt_err" >&2
      continue
    fi
    usable_keys+=("$fp${opt_from:+  [only from: $opt_from]}")
  done <"$f"
  rm -f "$tmp"
}
if [ "$ssh_hardening" -eq 0 ]; then
  if [ -e "$SSHD_DROPIN" ]; then
    step "ssh hardening: removing $SSHD_DROPIN"
    rm -f "$SSHD_DROPIN"
    reload_sshd || echo "WARNING: could not reload sshd; the change applies at its next start." >&2
  fi
elif ! command -v sshd >/dev/null; then
  echo "WARNING: sshd not found; skipping the key-only ssh drop-in." >&2
else
  step "ssh hardening: key-only logins"
  ssh_acct=${SUDO_USER:-root}
  ssh_home=$(getent passwd "$ssh_acct" | cut -d: -f6 || true)
  ssh_ak=${ssh_home:-/root}/.ssh/authorized_keys
  collect_keys "$ssh_ak"
  if [ ${#usable_keys[@]} -eq 0 ]; then
    echo "WARNING: no usable ssh key is authorized for $ssh_acct in $ssh_ak, so password logins stay ON." >&2
    echo "WARNING: put your public key there and re-run install.sh to turn them off," >&2
    echo "WARNING: or pass --no-ssh-hardening to keep password logins on and silence this." >&2
    if [ -e "$SSHD_DROPIN" ]; then
      ssh_bak=$(mktemp); cp -p "$SSHD_DROPIN" "$ssh_bak"
      rm -f "$SSHD_DROPIN"
      if sshd -t 2>/dev/null; then
        reload_sshd || echo "WARNING: could not reload sshd; the change applies at its next start." >&2
        eff_pw=$( (sshd -T 2>/dev/null || true) | awk '$1 == "passwordauthentication" { print $2 }')
        if [ "$eff_pw" = yes ]; then
          echo "WARNING: removed $SSHD_DROPIN from an earlier run: password login is ON again, because no usable key is left for $ssh_acct." >&2
        else
          echo "WARNING: removed $SSHD_DROPIN from an earlier run (no usable key is left for $ssh_acct); sshd still reports passwordauthentication=${eff_pw:-unknown} from another setting." >&2
        fi
      else
        cp -p "$ssh_bak" "$SSHD_DROPIN"
        echo "WARNING: sshd -t failed without the drop-in; left $SSHD_DROPIN in place." >&2
      fi
      rm -f "$ssh_bak"
    fi
  elif ! grep -qE '^[[:space:]]*Include[[:space:]]+/etc/ssh/sshd_config\.d/\*\.conf' /etc/ssh/sshd_config; then
    echo "WARNING: /etc/ssh/sshd_config does not include sshd_config.d/*.conf; skipping the key-only drop-in." >&2
  else
    install -d -m 0755 /etc/ssh/sshd_config.d
    ssh_bak=""
    if [ -e "$SSHD_DROPIN" ]; then ssh_bak=$(mktemp); cp -p "$SSHD_DROPIN" "$ssh_bak"; fi
    cat >"$SSHD_DROPIN" <<'EOF'
# Installed by RustPTT install.sh (remove this file or re-run with --no-ssh-hardening to undo)
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin prohibit-password
EOF
    chmod 0644 "$SSHD_DROPIN"
    if sshd -t 2>/dev/null; then
      echo "Key-only ssh: these keys (for $ssh_acct) can still log in:"
      printf '  %s\n' "${usable_keys[@]}"
      echo "  (to keep password logins, re-run with --no-ssh-hardening)"
      reload_sshd || echo "WARNING: could not reload sshd; the change applies at its next start." >&2
      echo "sshd now reports: $( (sshd -T 2>/dev/null || true) | grep -E '^(passwordauthentication|kbdinteractiveauthentication|permitrootlogin) ' | paste -sd, - )"
      # Another file may win over ours (the first value found is used).
      eff=$(sshd -T 2>/dev/null || true)
      if ! grep -qx 'passwordauthentication no' <<<"$eff" || ! grep -qx 'kbdinteractiveauthentication no' <<<"$eff" \
         || ! grep -Eqx 'permitrootlogin (prohibit-password|without-password)' <<<"$eff"; then
        echo "WARNING: another sshd setting overrides the key-only drop-in (password login or root login):" >&2
        grep -lEi '^[[:space:]]*(PasswordAuthentication|KbdInteractiveAuthentication|PermitRootLogin)' /etc/ssh/sshd_config.d/*.conf /etc/ssh/sshd_config 2>/dev/null | grep -v "^$SSHD_DROPIN\$" | sed 's/^/WARNING:   /' >&2 || true
      fi
    else
      echo "WARNING: sshd -t rejected the key-only drop-in; keeping the old ssh configuration." >&2
      if [ -n "$ssh_bak" ]; then cp -p "$ssh_bak" "$SSHD_DROPIN"; else rm -f "$SSHD_DROPIN"; fi
    fi
    [ -z "$ssh_bak" ] || rm -f "$ssh_bak"
  fi
fi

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
