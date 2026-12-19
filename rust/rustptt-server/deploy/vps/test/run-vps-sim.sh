#!/usr/bin/env bash
# Deploys the newest rust/dist bundle with deploy.sh into a local stand-in for the VPS:
# Debian 13 under systemd, 512 MB RAM, 1 CPU, reached over ssh like the real machine.
# Installs twice (fresh install, then upgrade) and checks the result. Then runs the data disk
# scenario: a loop device stands in for the separate location disk (formatted once, never
# again; voice keeps working without it; the server takes it over once it is mounted again).
# The first install also sets up the OTA push account (--ota-key): the scenario pushes an APK
# over ssh the way CI does and checks the server offers it.
#
#   run-vps-sim.sh [--keep] [deploy.sh options...]
#     --keep  leave the container running afterwards (RustPTT on this PC's port 64748)
# Example: run-vps-sim.sh --server-password change-me --state-from-nas
#          run-vps-sim.sh --bundle rust/dist/<bundle>.tar.gz --server-password ci-test
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
deploy="$here/../deploy.sh"
name=rustptt-vps-sim
image=rustptt-vps-sim:local
host=root@127.0.0.1
# The data disk image lives inside the container; its loop device belongs to the Docker VM
# (or the CI runner) and outlives the container unless detached.
disk_img=/root/rustptt-datadisk.img
mnt=/var/lib/rustptt-locations
keep=0
[ "${1:-}" != --keep ] || { keep=1; shift; }

key_dir=$(mktemp -d)
cleanup() {
  rm -rf "$key_dir"
  if [ "$keep" -eq 1 ]; then
    # Lazy detach: the loop device goes away by itself once the kept container is removed.
    MSYS_NO_PATHCONV=1 docker exec "$name" sh -c \
      "losetup -n -O NAME -j $disk_img | xargs -r -n1 losetup -d" >/dev/null 2>&1 || true
  else
    MSYS_NO_PATHCONV=1 docker exec "$name" sh -c "systemctl stop rustptt-server; umount $mnt;
      losetup -n -O NAME -j $disk_img | xargs -r -n1 losetup -d" >/dev/null 2>&1 || true
    docker rm -f "$name" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

docker build -q -t "$image" - <"$here/vps-sim.Dockerfile" >/dev/null
docker rm -f "$name" >/dev/null 2>&1 || true
MSYS_NO_PATHCONV=1 docker run -d --name "$name" --hostname vps-sim \
  --privileged --cgroupns=private --tmpfs /run --tmpfs /run/lock \
  --memory 512m --memory-swap 512m --cpus 1 \
  -p 127.0.0.1:2222:22 -p 64748:64738/tcp -p 64748:64738/udp \
  "$image" >/dev/null
# On a real machine systemd makes / a shared mount at boot, so a disk mounted while the server
# runs also shows up in the server's own mount namespace (ProtectSystem=). systemd skips that
# inside a container; do it here, long before the server is first started.
MSYS_NO_PATHCONV=1 docker exec "$name" mount --make-rshared /

ssh-keygen -q -t ed25519 -N '' -f "$key_dir/id"
ssh-keygen -q -t ed25519 -N '' -C ci-sim -f "$key_dir/ota"
MSYS_NO_PATHCONV=1 docker exec -i "$name" sh -c 'cat >/root/.ssh/authorized_keys && chmod 600 /root/.ssh/authorized_keys' <"$key_dir/id.pub"
export SSH_OPTS="-o Port=2222 -o IdentityFile=$key_dir/id -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
read -r -a ssh_opts <<<"$SSH_OPTS"
for _ in $(seq 1 30); do ssh "${ssh_opts[@]}" "$host" true 2>/dev/null && break; sleep 1; done
remote() { ssh "${ssh_opts[@]}" "$host" "$@"; }
# Same, through docker exec: works while the ssh rate limit is rejecting new connections.
remote_docker() { MSYS_NO_PATHCONV=1 docker exec -i "$name" sh -c "$*"; }

# Shell helpers for the check blocks run on the VPS.
lib='set -u
fail=0
check() { if eval "$2" >/dev/null 2>&1; then echo "ok   $1"; else echo "FAIL $1"; fail=1; fi; }
# log_since CURSOR PATTERN [SECONDS]: a server log line after CURSOR matches PATTERN in time.
log_since() {
  for _ in $(seq 1 "${3:-10}"); do
    journalctl -u rustptt-server -o cat --after-cursor "$1" | grep -q -- "$2" && return 0
    sleep 1
  done
  return 1
}
# Answers a UDP ping within 30 s (same probe as install.sh).
udp_ping() {
  local port ok=0
  port=$(sed -n "s/^MUMBLE_CONFIG_PORT=//p" /etc/rustptt-server/rustptt-server.env | tail -n1)
  for _ in $(seq 1 30); do
    if exec 3<>"/dev/udp/127.0.0.1/${port:-64738}"; then
      printf "\0\0\0\0\0\0\0\0\0\0\0\1" >&3
      if [ "$(timeout 1 head -c 24 <&3 | wc -c)" -eq 24 ]; then ok=1; fi
      exec 3>&- 3<&-
    fi
    [ "$ok" -eq 1 ] && return 0
    sleep 1
  done
  return 1
}
'
# Journal position of the server log, so later checks only see newer lines.
cursor() { remote "journalctl -u rustptt-server -n 1 -o cat --show-cursor | sed -n 's/^-- cursor: //p'"; }
# run_checks VAR=value...: runs the check block on stdin on the VPS with these variables.
fail=0
run_checks() {
  local vars=""
  [ $# -eq 0 ] || vars=$(printf ' %q' "$@")
  { printf '%s\n' "$lib"; cat; echo 'exit $fail'; } | ${run_via:-remote} "env$vars bash -s" || fail=1
}

echo "### fresh install"
"$deploy" "$@" --ota-key "$key_dir/ota.pub" "$host" | tee "$key_dir/install1.log"
echo "### upgrade (same bundle again)"
"$deploy" "$@" "$host"

echo "### checks"
run_checks <<'EOF'
check "service active"              "systemctl is-active --quiet rustptt-server"
check "service enabled at boot"     "systemctl is-enabled --quiet rustptt-server"
check "firewall table loaded"       "nft list table inet rustptt"
check "runs as rustptt, not root"   "[ \$(ps -o user= -C rustptt-server) = rustptt ]"
check "env file is 0600 root"       "[ \$(stat -c %a:%U /etc/rustptt-server/rustptt-server.env) = 600:root ]"
check "state file is 0600 rustptt"  "[ \$(stat -c %a:%U /var/lib/rustptt-server/rustptt-server.json) = 600:rustptt ]"
check "journald limit installed"    "test -f /etc/systemd/journald.conf.d/90-rustptt.conf"
check "denoise loaded"              "journalctl -u rustptt-server -o cat | grep -q 'denoise: DPDFNet loaded'"
check "ota account restricted"      "f=/home/rustptt-ota/.ssh/authorized_keys; [ \$(stat -c %a:%U \$f) = 600:rustptt-ota ] && [ \$(grep -c . \$f) -ge 1 ] && ! grep -v '^restrict,command=\"/usr/local/bin/rustptt-ota-receive /var/lib/rustptt-ota\" ssh-' \$f | grep -q ."
check "ota dir and env"             "[ \$(stat -c %a:%U /var/lib/rustptt-ota) = 755:rustptt-ota ] && grep -q '^RUSTPTT_OTA_DIR=/var/lib/rustptt-ota\$' /etc/rustptt-server/rustptt-server.env && [ \$(passwd -S rustptt-ota | cut -d' ' -f2) = L ]"
check "firewall allows ssh on 22"   "nft list chain inet rustptt input | grep -E 'tcp dport .*22.*accept'"
check "ssh new-connection limit"      "nft list chain inet rustptt input | grep -q 'limit rate over 10/minute burst 20 packets'"
check "RustPTT new-connection limit"  "nft list chain inet rustptt input | grep -q 'limit rate over 30/minute burst 60 packets'"
check "sshd key-only drop-in"   "test -f /etc/ssh/sshd_config.d/10-rustptt.conf && sshd -T | grep -qx 'passwordauthentication no' && sshd -T | grep -qx 'kbdinteractiveauthentication no' && sshd -T | grep -Eqx 'permitrootlogin (prohibit-password|without-password)'"
echo "info server RSS: $(ps -o rss= -C rustptt-server | awk '{printf "%.0f MiB", $1/1024}')"
echo "info memory: $(free -m | awk '/^Mem:/ {print $3 " MiB used of " $2}')"
echo "info journal: $(journalctl -u rustptt-server -o cat | grep -E 'listening' | tail -n1)"
EOF

echo "### ota: push an apk over ssh like CI"
# Same bundle shape as CI: latest.apk + latest.json in a tar on stdin.
push_apk() {  # push_apk VERSION_NAME CODE: 200 KiB of new random data every time
  local d rc=0; d=$(mktemp -d)
  head -c 204800 /dev/urandom >"$d/latest.apk"
  printf '{"version_code":%s,"version_name":"%s","sha256":"%s","size":204800,"commit":"sim"}\n' \
    "$2" "$1" "$(sha256sum "$d/latest.apk" | cut -d' ' -f1)" >"$d/latest.json"
  (cd "$d" && tar -cf - latest.apk latest.json) \
    | ssh "${ssh_opts[@]}" -i "$key_dir/ota" rustptt-ota@127.0.0.1 "this command is ignored" || rc=$?
  rm -rf "$d"
  return $rc
}
c=$(cursor)
push_apk v-aaa 4000001 || echo "info push failed"
run_checks c="$c" <<'EOF'
check "ota receive works"           "[ -f /var/lib/rustptt-ota/latest.json ] && [ \$(stat -c %a:%U /var/lib/rustptt-ota/latest.apk) = 644:rustptt-ota ]"
check "server offers the pushed apk" "log_since \"\$c\" 'ota: offering v-aaa (204800 bytes)' 45"
EOF
# Same lengths, new content: only the mtimes tell the server it changed.
c=$(cursor)
push_apk v-bbb 4000001 || echo "info push failed"
run_checks c="$c" <<'EOF'
check "same-length apk is noticed"  "log_since \"\$c\" 'ota: offering v-bbb (204800 bytes)' 45"
EOF
# The account can do nothing else: a command is ignored, no shell, old files stay.
bad_rc=0; bad_out=$(echo junk | ssh "${ssh_opts[@]}" -i "$key_dir/ota" rustptt-ota@127.0.0.1 id 2>&1) || bad_rc=$?
shell_rc=0; ssh "${ssh_opts[@]}" -i "$key_dir/ota" -tt rustptt-ota@127.0.0.1 true </dev/null >/dev/null 2>&1 || shell_rc=$?
run_checks bad_rc="$bad_rc" bad_out="$bad_out" shell_rc="$shell_rc" <<'EOF'
check "ota account runs only the receiver" "[ \$bad_rc -ne 0 ] && ! echo \"\$bad_out\" | grep -q uid= && [ \$shell_rc -ne 0 ] && grep -q '\"version_name\":\"v-bbb\"' /var/lib/rustptt-ota/latest.json"
EOF

echo "### ota: re-running install with the key adds nothing"
"$deploy" "$@" --ota-key "$key_dir/ota.pub" "$host" || echo "info deploy failed"
run_checks <<'EOF'
check "ota key not duplicated"      "[ \$(grep -c . /home/rustptt-ota/.ssh/authorized_keys) -eq 1 ] && [ -f /var/lib/rustptt-ota/latest.apk ] && systemctl is-active --quiet rustptt-server"
EOF

echo "### data disk: format a new disk"
# A loop device left behind by an aborted earlier run points at a deleted image; drop it.
remote "losetup -n -O NAME,BACK-FILE | awk '\$2 == \"$disk_img\" && /deleted/ {print \$1}' | xargs -r -n1 losetup -d" || true
loop=$(remote "rm -f $disk_img && truncate -s 64M $disk_img && losetup -f --show $disk_img")
echo "info data disk: $loop"
c=$(cursor)
# The scenario keeps going when a step fails, so every check below reports ok or FAIL.
"$deploy" "$@" --data-disk "$loop" --format-new-disk "$host" || echo "info deploy failed"
run_checks c="$c" loop="$loop" mnt="$mnt" <<'EOF'
check "data disk mounted"           "[ \"\$(findmnt -n -o SOURCE \$mnt)\" = \"\$loop\" ]"
check "location dir in disk mode"   "log_since \"\$c\" \"locations: disk mode.*\$mnt\""
EOF

echo "### data disk: reinstall, then try to format it again"
remote "echo sentinel >$mnt/sentinel" || true
uuid=$(remote "blkid -p -o value -s UUID $loop") || true
"$deploy" "$@" "$host" || echo "info deploy failed"
rc_mounted=0
"$deploy" "$@" --data-disk "$loop" --format-new-disk "$host" || rc_mounted=$?
# Same request once more with the disk unmounted, so the refusal comes from the data on it.
remote "systemctl stop rustptt-server && umount $mnt" || true
rc_unmounted=0
"$deploy" "$@" --data-disk "$loop" --format-new-disk "$host" || rc_unmounted=$?
remote "mount $mnt; systemctl start rustptt-server" || true
run_checks uuid="$uuid" loop="$loop" mnt="$mnt" rc_mounted="$rc_mounted" rc_unmounted="$rc_unmounted" <<'EOF'
check "disk never reformatted"      "[ \"\$(blkid -p -o value -s UUID \$loop)\" = \"\$uuid\" ] && [ -f \$mnt/sentinel ] && [ \$rc_mounted -ne 0 ] && [ \$rc_unmounted -ne 0 ]"
EOF

echo "### data disk: missing at start"
remote "systemctl stop rustptt-server; umount $mnt; losetup -d $loop" || true
c=$(cursor)
remote "systemctl start rustptt-server" || true
run_checks c="$c" mnt="$mnt" <<'EOF'
check "voice works without disk"    "udp_ping"
check "memory-only mode when disk missing" "log_since \"\$c\" 'locations: memory-only' && [ -z \"\$(ls -A \$mnt)\" ]"
EOF

echo "### data disk: attached while running"
remote "losetup -f --show $disk_img" || true
c=$(cursor)
remote "mount $mnt" || true
run_checks c="$c" mnt="$mnt" <<'EOF'
check "disk taken over within 35 s" "log_since \"\$c\" \"locations: disk mode.*\$mnt\" 35"
check "sentinel survived"           "[ -f \$mnt/sentinel ]"
check "ota setup kept without --ota-key" "[ \$(grep -c '^restrict,command=' /home/rustptt-ota/.ssh/authorized_keys) -eq 1 ] && grep -q '^RUSTPTT_OTA_DIR=' /etc/rustptt-server/rustptt-server.env"
EOF

echo "### ssh hardening: install output names the key, skipped without keys, opt-out removes"
fp=$(ssh-keygen -lf "$key_dir/id.pub" | awk '{print $2}')
fp_ok=0; grep -qF -- "$fp" "$key_dir/install1.log" && fp_ok=1
# An ssh session opened now must survive every install run below (sshd is reloaded, not restarted).
ssh "${ssh_opts[@]}" "$host" 'sleep 100; echo alive' >"$key_dir/alive2" 2>/dev/null &
alive2_pid=$!
sleep 2
# Runs install.sh from the newest bundle directory inside the container (docker exec, so it
# works whatever the ssh settings are) and stores the output in /tmp/ssh-install.log.
reinstall() { remote_docker "cd \$(ls -dt /root/rustptt-server-vps-*/ | head -n1) && ./install.sh $* >/tmp/ssh-install.log 2>&1"; }
# a) No usable key left while the drop-in from the earlier install is still there (not deleted
# by hand): the installer must take it out again and say so.
remote_docker "mv /root/.ssh/authorized_keys /root/authorized_keys.aside" || true
reinstall --server-password ci-test || echo "info reinstall (no keys) failed"
run_via=remote_docker run_checks <<'EOF'
check "stale drop-in removed without keys" "! test -e /etc/ssh/sshd_config.d/10-rustptt.conf && sshd -T | grep -qx 'passwordauthentication yes' && grep -q WARNING /tmp/ssh-install.log && grep -q -- --no-ssh-hardening /tmp/ssh-install.log && grep -q 'password login is ON again' /tmp/ssh-install.log"
EOF
# b) A file with only garbage lines holds no key.
remote_docker "printf 'this is not a key\nssh-ed25519 AAAAnotbase64\n' >/root/.ssh/authorized_keys"
reinstall --server-password ci-test || echo "info reinstall (garbage) failed"
run_via=remote_docker run_checks <<'EOF'
check "garbage authorized_keys: no drop-in" "! test -e /etc/ssh/sshd_config.d/10-rustptt.conf && grep -q 'not a valid ssh key' /tmp/ssh-install.log"
EOF
# c) A key that is limited to a forced command (cloud-init's "login as debian" key) cannot log in.
remote_docker "sed 's/^/command=\"echo please login as debian\",no-pty /' /root/authorized_keys.aside >/root/.ssh/authorized_keys"
reinstall --server-password ci-test || echo "info reinstall (command=) failed"
run_via=remote_docker run_checks <<'EOF'
check "command= key does not count: no drop-in" "! test -e /etc/ssh/sshd_config.d/10-rustptt.conf && grep -q 'key with options is not counted' /tmp/ssh-install.log"
EOF
# d) Leading blanks must not hide a forced command.
remote_docker "sed 's/^/   command=\"echo please login as debian\" /' /root/authorized_keys.aside >/root/.ssh/authorized_keys"
reinstall --server-password ci-test || echo "info reinstall (blank command=) failed"
run_via=remote_docker run_checks <<'EOF'
check "leading-space command= key: no drop-in" "! test -e /etc/ssh/sshd_config.d/10-rustptt.conf && grep -q 'key with options is not counted' /tmp/ssh-install.log"
EOF
# e) An option sshd rejects (typo) makes the line useless even though ssh-keygen reads the key.
remote_docker "sed 's/^/no-ptty /' /root/authorized_keys.aside >/root/.ssh/authorized_keys"
reinstall --server-password ci-test || echo "info reinstall (no-ptty) failed"
run_via=remote_docker run_checks <<'EOF'
check "no-ptty typo key: no drop-in" "! test -e /etc/ssh/sshd_config.d/10-rustptt.conf && grep -q 'key with options is not counted' /tmp/ssh-install.log"
EOF
# f) from= without quotes: sshd rejects it; never counted (nor any other options field).
remote_docker "sed 's/^/from=127.0.0.1 /' /root/authorized_keys.aside >/root/.ssh/authorized_keys"
reinstall --server-password ci-test || echo "info reinstall (from=) failed"
run_via=remote_docker run_checks <<'EOF'
check "unquoted from= key: no drop-in" "! test -e /etc/ssh/sshd_config.d/10-rustptt.conf && grep -q 'key with options is not counted' /tmp/ssh-install.log"
EOF
# g) A plain key with leading blanks is a usable key.
remote_docker "sed 's/^/  \t /' /root/authorized_keys.aside >/root/.ssh/authorized_keys"
reinstall --server-password ci-test || echo "info reinstall (indented key) failed"
run_via=remote_docker run_checks <<'EOF'
check "plain key with leading blanks: drop-in installed" "test -f /etc/ssh/sshd_config.d/10-rustptt.conf && sshd -T | grep -qx 'passwordauthentication no'"
EOF
remote_docker "mv -f /root/authorized_keys.aside /root/.ssh/authorized_keys" || true
reinstall --server-password ci-test || echo "info reinstall (keys) failed"
run_via=remote_docker run_checks <<'EOF'
check "drop-in back with keys"      "test -f /etc/ssh/sshd_config.d/10-rustptt.conf && sshd -T | grep -qx 'passwordauthentication no' && grep -q 'can still log in' /tmp/ssh-install.log"
EOF
reinstall --server-password ci-test --no-ssh-hardening || echo "info reinstall (opt-out) failed"
ssh_works=0; remote true && ssh_works=1
run_via=remote_docker run_checks fp_ok="$fp_ok" ssh_works="$ssh_works" <<'EOF'
check "opt-out removes the drop-in" "! test -e /etc/ssh/sshd_config.d/10-rustptt.conf && sshd -T | grep -qx 'passwordauthentication yes'"
check "ssh still works with key auth" "[ \$ssh_works -eq 1 ]"
check "install output lists the root key fingerprint" "[ \$fp_ok -eq 1 ]"
EOF
# Put the hardening back so the scenarios after this one run on the default configuration.
reinstall --server-password ci-test || echo "info reinstall failed"
wait "$alive2_pid" || true
alive2=$(cat "$key_dir/alive2")
run_via=remote_docker run_checks alive2="$alive2" <<'EOF'
check "established ssh survives the sshd reloads" "[ \"\$alive2\" = alive ]"
check "drop-in installed again"     "test -f /etc/ssh/sshd_config.d/10-rustptt.conf"
EOF

echo "### firewall: ssh flood"
# An ssh session opened before the flood must survive it; voice must not notice. Everything
# after the flood goes through docker exec, because new ssh connections are rate limited now.
ssh "${ssh_opts[@]}" "$host" 'sleep 25; echo alive' >"$key_dir/alive" 2>/dev/null &
alive_pid=$!
sleep 2
for _ in $(seq 1 40); do
  timeout 3 bash -c 'exec 3<>/dev/tcp/127.0.0.1/2222' >/dev/null 2>&1 &
done
wait $(jobs -p | grep -vx "$alive_pid") 2>/dev/null || true
wait "$alive_pid" || true
alive=$(cat "$key_dir/alive")
run_via=remote_docker run_checks alive="$alive" <<'EOF'
check "established ssh survives a connection flood" "[ \"\$alive\" = alive ]"
check "flood hit the ssh limit"     "nft list chain inet rustptt input | grep -E '@rl_ssh4.*counter packets [1-9]'"
check "voice unaffected by the flood" "udp_ping"
EOF

exit $fail
