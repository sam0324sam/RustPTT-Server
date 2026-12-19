#!/usr/bin/env bash
# Starts IMAGE with a throwaway volume and checks it comes up: "listening" in the log,
# denoise loaded, and the legacy UDP ping answered (12 bytes in, 24 out). Then removes it.
#
#   docker-smoke-test.sh IMAGE
set -euo pipefail
image=${1:?usage: docker-smoke-test.sh IMAGE}
name=rustptt-smoke-$$
port=64758

cleanup() { docker rm -f "$name" >/dev/null 2>&1 || true; docker volume rm "$name" >/dev/null 2>&1 || true; }
trap cleanup EXIT

docker run -d --name "$name" -v "$name:/data" -p "127.0.0.1:$port:64738/tcp" -p "127.0.0.1:$port:64738/udp" "$image" >/dev/null
fail=0
for _ in $(seq 1 60); do
  docker logs "$name" 2>&1 | grep -q ' listening' && break
  sleep 0.5
done
docker logs "$name" 2>&1 | grep -q ' listening' || { echo "FAIL not listening after 30 s"; fail=1; }
docker logs "$name" 2>&1 | grep -q 'denoise: DPDFNet loaded' && echo "ok   denoise loaded" || { echo "FAIL denoise not loaded"; fail=1; }
reply=0
for _ in $(seq 1 10); do
  reply=$(bash -c 'exec 3<>/dev/udp/127.0.0.1/$0; printf "\0\0\0\0\0\0\0\0\0\0\0\1" >&3; timeout 2 head -c 24 <&3 | wc -c' "$port" || true)
  reply=${reply:-0}
  [ "$reply" -eq 24 ] && break
  sleep 0.5
done
[ "$reply" -eq 24 ] && echo "ok   UDP ping answered (24 bytes)" || { echo "FAIL UDP ping: $reply bytes"; fail=1; }
echo "--- log"
docker logs "$name" 2>&1 | tail -n 20
exit $fail
