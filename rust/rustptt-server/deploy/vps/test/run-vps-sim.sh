#!/usr/bin/env bash
# Deploys the newest rust/dist bundle with deploy.sh into a local stand-in for the VPS:
# Debian 13 under systemd, 512 MB RAM, 1 CPU, reached over ssh like the real machine.
# Installs twice (fresh install, then upgrade) and checks the result. Then runs the data disk
# scenario: a loop device stands in for the separate location disk (formatted once, never
# again; voice keeps working without it; the server takes it over once it is mounted again).
# The first install also sets up the OTA push account (--ota-key): the scenario pushes an APK
# over ssh the way CI does and checks the server offers it. The watchdog scenario leaves the
# server idle past WatchdogSec (no restart), then freezes it with SIGSTOP (restarted). The
# rollback scenario upgrades to a changed copy of the bundle and rolls it back by hand, then
# installs a copy that never becomes ready and checks install.sh rolls it back by itself, also
# when the ssh client is killed during the readiness wait. Last, install.sh must refuse to run,
# changing nothing, while the env file turns the UDP ping off (MUMBLE_CONFIG_ALLOWPING=false).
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
"$deploy" "$@" --ota-key "$key_dir/ota.pub" "$host" 2>&1 | tee "$key_dir/install1.log"
echo "### upgrade (same bundle again)"
"$deploy" "$@" "$host"
# The sim's sshd keeps Debian's default (password login on): install.sh must only warn about it.
pw_warn=0; grep -q '^WARNING: ssh password login is ON' "$key_dir/install1.log" && pw_warn=1

echo "### checks"
run_checks pw_warn="$pw_warn" <<'EOF'
check "service active"              "systemctl is-active --quiet rustptt-server"
check "service enabled at boot"     "systemctl is-enabled --quiet rustptt-server"
check "unit is Type=notify, 30 s watchdog, 20 s stop" "[ \$(systemctl show -p Type --value rustptt-server) = notify ] && [ \$(systemctl show -p WatchdogUSec --value rustptt-server) = 30s ] && [ \$(systemctl show -p TimeoutStopUSec --value rustptt-server) = 20s ]"
check "release binary aborts on panic" "journalctl -u rustptt-server -o cat | grep listening | tail -n1 | grep -q 'panic=abort'"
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
check "ssh password login only reported" "[ \$pw_warn -eq 1 ] && ! test -e /etc/ssh/sshd_config.d/10-rustptt.conf && sshd -T | grep -qx 'passwordauthentication yes'"
echo "info server RSS: $(ps -o rss= -C rustptt-server | awk '{printf "%.0f MiB", $1/1024}')"
echo "info memory: $(free -m | awk '/^Mem:/ {print $3 " MiB used of " $2}')"
echo "info journal: $(journalctl -u rustptt-server -o cat | grep -E 'listening' | tail -n1)"
EOF

echo "### state backup"
run_checks <<'EOF'
b=/var/lib/rustptt-server/backup
check "backup timer enabled"   "systemctl is-enabled --quiet rustptt-state-backup.timer && systemctl is-active --quiet rustptt-state-backup.timer"
systemctl start rustptt-state-backup.service
check "backup written 0600"    "f=$b/rustptt-server-\$(date +%Y%m%d).json; [ \$(stat -c %a:%U \$f) = 600:rustptt ] && cmp -s \$f /var/lib/rustptt-server/rustptt-server.json && [ \$(stat -c %a:%U $b) = 700:rustptt ] && ! test -e $b/.tmp"
for d in 20260101 20260102 20260103 20260104 20260105 20260106 20260107 20260108 20260109 20260110 20260111 20260112 20260113 20260114 20260115 20260116; do
  cp /var/lib/rustptt-server/rustptt-server.json $b/rustptt-server-$d.json
done
echo keep >$b/unrelated.txt
systemctl start rustptt-state-backup.service
check "keeps newest 14"        "[ \$(ls $b/rustptt-server-*.json | wc -l) -eq 14 ] && [ -f $b/rustptt-server-\$(date +%Y%m%d).json ] && [ ! -e $b/rustptt-server-20260101.json ] && [ -f $b/unrelated.txt ]"
rm -f $b/rustptt-server-2026*.json $b/unrelated.txt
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

echo "### watchdog"
# An idle server keeps feeding the watchdog: no restart across more than one WatchdogSec.
n0=$(remote "systemctl show -p NRestarts --value rustptt-server") || n0=x
pid0=$(remote "systemctl show -p MainPID --value rustptt-server") || pid0=x
sleep 40
run_checks n0="$n0" pid0="$pid0" <<'EOF'
check "no watchdog restart while idle" "systemctl is-active --quiet rustptt-server && [ \$(systemctl show -p NRestarts --value rustptt-server) = \$n0 ] && [ \$(systemctl show -p MainPID --value rustptt-server) = \$pid0 ]"
EOF
# A hung server (SIGSTOP) stops pinging: systemd must abort and restart it. The last ping was at
# most 10 s before the stop, so: <= 30 s watchdog + <= 10 s TimeoutAbortSec + 2 s RestartSec.
c=$(cursor)
remote 'kill -STOP "$(systemctl show -p MainPID --value rustptt-server)"' || true
run_checks n0="$n0" c="$c" <<'EOF'
restarted() {
  for _ in $(seq 1 60); do
    if [ "$(systemctl show -p NRestarts --value rustptt-server)" -gt "$n0" ] \
      && systemctl is-active --quiet rustptt-server; then return 0; fi
    sleep 1
  done
  return 1
}
check "hung server is restarted by the watchdog" "restarted && udp_ping"
# systemd's own line (PID 1), not the server's "systemd watchdog on" after the restart.
check "systemd logged the watchdog timeout" "journalctl -u rustptt-server -o cat --after-cursor \"\$c\" | grep -qF 'rustptt-server.service: Watchdog timeout (limit 30s)'"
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

echo "### rollback"
# B is the bundle installed above. B2 is B with one byte more in the binary (still runnable) and
# a marked unit, so it counts as another version. Bbad's "binary" is /bin/false: it never
# becomes ready, so its install must roll back to B by itself.
B=$(remote 'set -e; b=$(ls -td /root/rustptt-server-vps-*/ | head -n1); b=${b%/}
  rm -rf /root/rb-b2 /root/rb-bad
  cp -a "$b" /root/rb-b2; cp -a "$b" /root/rb-bad
  printf x >>/root/rb-b2/rustptt-server
  echo "# b2" >>/root/rb-b2/rustptt-server.service
  cp /bin/false /root/rb-bad/rustptt-server
  for d in /root/rb-b2 /root/rb-bad; do (cd "$d" && sha256sum rustptt-server rustptt-ota-receive >SHA256SUMS); done
  echo "$b"') || B=/nonexistent
echo "info rollback base bundle: $B"
remote "/root/rb-b2/install.sh --server-password ci-test </dev/null" || echo "info B2 install failed"
run_checks B="$B" <<'EOF'
check "prev kept on upgrade"        "cmp /usr/local/bin/rustptt-server.prev \$B/rustptt-server && cmp /etc/rustptt-server/rustptt-server.service.prev \$B/rustptt-server.service"
EOF
remote "/root/rb-b2/install.sh --rollback </dev/null" || echo "info manual rollback failed"
run_checks B="$B" <<'EOF'
check "manual rollback restores previous" "cmp /usr/local/bin/rustptt-server \$B/rustptt-server && cmp /usr/local/bin/rustptt-server.prev /root/rb-b2/rustptt-server && systemctl is-active --quiet rustptt-server && udp_ping"
check "rollback restores the previous unit file" "cmp /etc/systemd/system/rustptt-server.service \$B/rustptt-server.service && grep -q '# b2' /etc/rustptt-server/rustptt-server.service.prev"
EOF
rc=0
remote "/root/rb-bad/install.sh --server-password ci-test </dev/null" >"$key_dir/bad.out" 2>&1 || rc=$?
cat "$key_dir/bad.out"
live=0; grep -q 'rolled back to the previous version' "$key_dir/bad.out" && live=1
run_checks B="$B" rc="$rc" live="$live" <<'EOF'
check "failed upgrade exits non-zero and rolls back" "[ \$rc -ne 0 ] && [ \$live -eq 1 ] && cmp /usr/local/bin/rustptt-server \$B/rustptt-server && systemctl is-active --quiet rustptt-server && udp_ping"
EOF
# The same never-ready upgrade, but the operator's ssh session dies (Ctrl+C, the PC sleeping, a
# dropped link) while install.sh waits for it: the rollback must still happen, and the install
# log on the VPS must tell what happened.
ilog=/var/log/rustptt-install.log
log_off=$(remote "stat -c %s $ilog 2>/dev/null || echo 0") || log_off=0
ssh "${ssh_opts[@]}" "$host" "/root/rb-bad/install.sh --server-password ci-test </dev/null" >"$key_dir/lost.out" 2>&1 &
lost_pid=$!
for _ in $(seq 1 90); do grep -q 'waiting up to' "$key_dir/lost.out" && break; sleep 1; done
sleep 3
in_wait=0
grep -q 'waiting up to' "$key_dir/lost.out" && ! grep -q 'rolling back' "$key_dir/lost.out" && in_wait=1
kill "$lost_pid" 2>/dev/null || true
wait "$lost_pid" 2>/dev/null || true
echo "info ssh client killed during the readiness wait: $in_wait"
run_checks B="$B" in_wait="$in_wait" ilog="$ilog" log_off="$log_off" <<'EOF'
new_log() { tail -c +"$((log_off + 1))" "$ilog"; }
done_rb() {
  for _ in $(seq 1 90); do
    new_log | grep -q "rolled back" && ! pgrep -f "rb-bad/install.sh" && return 0
    sleep 1
  done
  return 1
}
check "rollback survives a lost ssh session" "[ \$in_wait -eq 1 ] && done_rb && cmp /usr/local/bin/rustptt-server \$B/rustptt-server && systemctl is-active --quiet rustptt-server && udp_ping"
check "install log: one header per run, 0600" "[ \$(new_log | grep -c '^=== .* install.sh ') -eq 1 ] && [ \$(stat -c %a:%U \$ilog) = 600:root ]"
EOF
# The same bundle twice: nothing differs, so .prev (file identity and content) stays as it is.
prev_id='stat -c %i:%Y /usr/local/bin/rustptt-server.prev && sha256sum </usr/local/bin/rustptt-server.prev'
p1=$(remote "$prev_id") || p1=missing-before
remote "$B/install.sh --server-password ci-test </dev/null && $B/install.sh --server-password ci-test </dev/null" \
  || echo "info same-bundle install failed"
p2=$(remote "$prev_id") || p2=missing-after
run_checks p1="$p1" p2="$p2" <<'EOF'
check "same bundle does not overwrite .prev" "[ \"\$p1\" = \"\$p2\" ] && systemctl is-active --quiet rustptt-server"
EOF
remote "rm -rf /root/rb-b2 /root/rb-bad" || true

echo "### ping turned off in the env file"
# The readiness wait needs the UDP ping, so install.sh must refuse before it replaces or
# restarts anything (file identities and the server process stay the same).
env_file=/etc/rustptt-server/rustptt-server.env
ids='stat -c %i /usr/local/bin/rustptt-server /etc/systemd/system/rustptt-server.service; systemctl show -p MainPID --value rustptt-server'
q1=$(remote "$ids") || q1=missing-before
remote "echo MUMBLE_CONFIG_ALLOWPING=false >>$env_file" || true
rc=0; ping_out=$(remote "$B/install.sh --server-password ci-test </dev/null" 2>&1) || rc=$?
echo "$ping_out"
q2=$(remote "$ids") || q2=missing-after
remote "sed -i '/^MUMBLE_CONFIG_ALLOWPING=/d' $env_file" || true
# Only when the refusal did not happen: the server now runs without pings; restart it.
[ "$q1" = "$q2" ] || remote "systemctl restart rustptt-server" || true
run_checks rc="$rc" ping_out="$ping_out" q1="$q1" q2="$q2" <<'EOF'
check "ALLOWPING=false refused before any change" "[ \$rc -ne 0 ] && echo \"\$ping_out\" | grep -q '^error: .*MUMBLE_CONFIG_ALLOWPING' && [ \"\$q1\" = \"\$q2\" ] && udp_ping"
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
