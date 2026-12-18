#!/usr/bin/env bash
# Tests rustptt-ota-receive inside a throwaway debian:trixie container (nothing on this PC
# is touched):  bash rust/rustptt-server/deploy/ota/test-receive.sh
set -euo pipefail
export MSYS_NO_PATHCONV=1
here=$(cd "$(dirname "$0")" && pwd)
winpath() { (cd "$1" && (pwd -W 2>/dev/null || pwd)); }

exec docker run --rm -v "$(winpath "$here"):/ota:ro" debian:trixie bash -c '
set -u
apt-get update -q >/dev/null && DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends jq >/dev/null
fail=0
ok()   { echo "ok   $1"; }
bad()  { echo "FAIL $1"; fail=1; }
recv=/ota/rustptt-ota-receive
base=/tmp/t; rm -rf $base; mkdir -p $base
useradd -m -s /bin/sh otauser

# mkbundle DIR [CODE]: DIR/latest.apk (random, CODE-seeded) and a matching latest.json
mkbundle() {
  local d=$1 code=${2:-100}
  rm -rf "$d"; mkdir -p "$d"
  head -c 4096 /dev/urandom >"$d/latest.apk"
  printf "{\"version_code\":%s,\"version_name\":\"1.%s\",\"sha256\":\"%s\",\"size\":%s,\"commit\":\"abc\"}\n" \
    "$code" "$code" "$(sha256sum "$d/latest.apk" | cut -d" " -f1)" "$(stat -c %s "$d/latest.apk")" >"$d/latest.json"
}
# fresh OTA dir owned by otauser holding version 1 (old mtimes)
newdir() {
  rm -rf $base/ota; mkdir $base/ota; chmod 755 $base/ota
  mkbundle $base/seed 1
  cp $base/seed/latest.apk $base/seed/latest.json $base/ota/
  touch -d "2000-01-01" $base/ota/latest.apk $base/ota/latest.json
  chown -R otauser $base/ota
  sha_old=$(sha256sum $base/ota/latest.apk | cut -d" " -f1)
}
run() { su otauser -s /bin/bash -c "$recv $base/ota" 2>$base/err; }  # stdin passes through
unchanged() { [ "$(sha256sum $base/ota/latest.apk | cut -d" " -f1)" = "$sha_old" ] && grep -q "\"version_code\":1," $base/ota/latest.json \
  && [ -z "$(ls -A $base/ota | grep -v "^latest\.")" ]; }
expect_refused() {  # NAME: previous command failed, old version intact, nothing left behind
  if [ "$rc" -ne 0 ] && unchanged; then ok "$1: $(tr "\n" " " <$base/err)"; else bad "$1 (rc=$rc: $(cat $base/err))"; fi
}

# --- ok: a good bundle replaces the old one, with fresh mtimes and 0644
newdir; mkbundle $base/b 2
(cd $base/b && tar -cf - latest.apk latest.json) | run; rc=$?
new_sha=$(sha256sum $base/b/latest.apk | cut -d" " -f1)
if [ $rc -eq 0 ] && [ "$(sha256sum $base/ota/latest.apk | cut -d" " -f1)" = "$new_sha" ] \
   && grep -q "\"version_code\":2," $base/ota/latest.json \
   && [ "$(stat -c %a $base/ota/latest.apk $base/ota/latest.json | sort -u)" = 644 ] \
   && [ "$(stat -c %U $base/ota/latest.apk)" = otauser ] \
   && [ -z "$(find $base/ota -mindepth 1 ! -name "latest.*")" ]; then ok ok; else bad "ok (rc=$rc: $(cat $base/err))"; fi
grep -q "^ok 1.2 $new_sha\$" <(su otauser -s /bin/bash -c "cd $base/b && tar -cf - latest.apk latest.json | $recv $base/ota") && ok "prints ok line" || bad "prints ok line"

# --- fresh mtime even when the tar carries an old one and the apk has the same length
newdir; mkbundle $base/b 3; touch -d "2001-01-01" $base/b/latest.apk $base/b/latest.json
(cd $base/b && tar -cf - latest.apk latest.json) | run; rc=$?
if [ $rc -eq 0 ] && [ "$(stat -c %Y $base/ota/latest.apk)" -gt "$(date -d 2020-01-01 +%s)" ] \
   && [ "$(stat -c %Y $base/ota/latest.json)" -gt "$(date -d 2020-01-01 +%s)" ]; then ok "fresh-mtime"; else bad "fresh-mtime (rc=$rc)"; fi

# --- refused-bad-sha
newdir; mkbundle $base/b 4; sed -i "s/\"sha256\":\"./\"sha256\":\"0/; s/\"sha256\":\"00/\"sha256\":\"01/" $base/b/latest.json
(cd $base/b && tar -cf - latest.apk latest.json) | run; rc=$?; expect_refused refused-bad-sha

# --- refused-bad-size
newdir; mkbundle $base/b 4; sed -i "s/\"size\":4096/\"size\":4095/" $base/b/latest.json
(cd $base/b && tar -cf - latest.apk latest.json) | run; rc=$?; expect_refused refused-bad-size

# --- refused-extra-file
newdir; mkbundle $base/b 5; echo x >$base/b/extra
(cd $base/b && tar -cf - latest.apk latest.json extra) | run; rc=$?; expect_refused refused-extra-file

# --- refused-path (member with a path, and a ../ escape)
newdir; mkbundle $base/b 5; mkdir $base/b/sub; cp $base/b/latest.* $base/b/sub/
(cd $base/b && tar -cf - sub/latest.apk sub/latest.json) | run; rc=$?; expect_refused refused-path
newdir; mkbundle $base/b 5
(cd $base/b && tar -cf - --transform "s,^latest,../latest," latest.apk latest.json) | run; rc=$?; expect_refused refused-dotdot

# --- refused-symlink
newdir; mkbundle $base/b 6; rm $base/b/latest.apk; ln -s /etc/passwd $base/b/latest.apk
(cd $base/b && tar -cf - latest.apk latest.json) | run; rc=$?; expect_refused refused-symlink

# --- refused-hardlink
newdir; mkbundle $base/b 6; rm $base/b/latest.json; ln $base/b/latest.apk $base/b/latest.json
(cd $base/b && tar -cf - latest.apk latest.json) | run; rc=$?; expect_refused refused-hardlink

# --- refused-oversize: more than 128 MiB on stdin
newdir
head -c $((128*1024*1024 + 1024)) /dev/zero | run; rc=$?; expect_refused refused-oversize

# --- refused-big-json: a well-formed latest.json over 64 KiB is refused before jq reads it
newdir; mkbundle $base/b 7; head -c 70000 /dev/zero | tr "\\0" " " >>$base/b/latest.json
(cd $base/b && tar -cf - latest.apk latest.json) | run; rc=$?
grep -q "over 64 KiB" $base/err && expect_refused refused-big-json || bad "refused-big-json (rc=$rc: $(cat $base/err))"
# --- a latest.json of exactly 64 KiB is still accepted
newdir; mkbundle $base/b 7; head -c $((65536 - $(stat -c %s $base/b/latest.json))) /dev/zero | tr "\\0" " " >>$base/b/latest.json
(cd $base/b && tar -cf - latest.apk latest.json) | run; rc=$?
if [ $rc -eq 0 ] && grep -q "\"version_code\":7," $base/ota/latest.json; then ok accepts-64KiB-json; else bad "accepts-64KiB-json (rc=$rc: $(cat $base/err))"; fi

# --- refused-not-tar
newdir; echo "hello" | run; rc=$?; expect_refused refused-not-tar

# --- refused-bad-json (several shapes)
for j in "not json" "{\"version_code\":0,\"version_name\":\"x\",\"sha256\":\"SHA\",\"size\":4096}" \
         "{\"version_code\":\"7\",\"version_name\":\"x\",\"sha256\":\"SHA\",\"size\":4096}" \
         "{\"version_code\":7,\"version_name\":\"x\",\"sha256\":\"SHAUP\",\"size\":4096}" \
         "{\"version_code\":7,\"sha256\":\"SHA\",\"size\":4096}"; do
  newdir; mkbundle $base/b 7; sha=$(sha256sum $base/b/latest.apk | cut -d" " -f1)
  printf "%s\n" "$j" | sed "s/SHAUP/${sha^^}/; s/SHA/$sha/" >$base/b/latest.json
  (cd $base/b && tar -cf - latest.apk latest.json) | run; rc=$?; expect_refused "refused-bad-json ($(echo "$j" | cut -c1-30))"
done

# --- refused-not-owned: directory belongs to someone else
newdir; chown root $base/ota; mkbundle $base/b 8
(cd $base/b && tar -cf - latest.apk latest.json) | run; rc=$?
if [ $rc -ne 0 ] && [ "$(sha256sum $base/ota/latest.apk | cut -d" " -f1)" = "$sha_old" ]; then ok refused-not-owned; else bad refused-not-owned; fi

# --- refused-missing-dir and refused-bad-args
rm -rf $base/ota; mkbundle $base/b 8
(cd $base/b && tar -cf - latest.apk latest.json) | run; [ $? -ne 0 ] && ok refused-missing-dir || bad refused-missing-dir
newdir; (cd $base/b && tar -cf - latest.apk latest.json) | su otauser -s /bin/bash -c "$recv" 2>/dev/null; [ $? -ne 0 ] && ok refused-no-argument || bad refused-no-argument

# --- SSH_ORIGINAL_COMMAND is ignored; the directory comes from the argument only
newdir; mkbundle $base/b 9
(cd $base/b && tar -cf - latest.apk latest.json) | su otauser -s /bin/bash -c "SSH_ORIGINAL_COMMAND=\"touch $base/pwned; $recv /etc\" $recv $base/ota" >/dev/null 2>&1; rc=$?
if [ $rc -eq 0 ] && [ ! -e $base/pwned ] && grep -q "\"version_code\":9," $base/ota/latest.json; then ok ignores-ssh-original-command; else bad ignores-ssh-original-command; fi

exit $fail
'
