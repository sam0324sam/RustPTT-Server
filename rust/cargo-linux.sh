#!/usr/bin/env bash
# Runs cargo for the crates next to this script inside a Linux container (Docker Desktop).
#
# All build output lives in three fixed Docker volumes, so it stays in one place and is easy to
# measure and clean. Nothing is written to target/ folders in the working tree.
#   rustptt-cargo-registry  downloaded crates
#   rustptt-cargo-git       git dependencies (DeepFilterNet)
#   rustptt-target          build output of every crate (shared CARGO_TARGET_DIR)
# Incremental caches are off and debug builds keep only line tables (enough for backtraces); the
# two together keep debug output to a fraction of cargo's default size.
#
# Usage:
#   rust/cargo-linux.sh <crate> <cargo args...>
#       rust/cargo-linux.sh rustptt-server test --locked --features denoise
#       rust/cargo-linux.sh rustptt-denoise run --release --example dpdfnet_bench -- 1000
#   rust/cargo-linux.sh --size    show how much disk the build volumes use
#   rust/cargo-linux.sh --clean   delete build output (keeps downloaded crates)
#
# Extra `docker run` arguments, such as a read-only data mount, go in EXTRA_DOCKER_ARGS:
#   EXTRA_DOCKER_ARGS="-v C:/models:/models:ro" rust/cargo-linux.sh rustptt-denoise run ...
set -euo pipefail
export MSYS_NO_PATHCONV=1

IMAGE=rustptt-build:local
VOLUMES=(rustptt-cargo-registry rustptt-cargo-git rustptt-target)
repo_dir=$(cd "$(dirname "$0")/.." && (pwd -W 2>/dev/null || pwd))

case "${1:-}" in
  --size)
    docker system df -v | awk -v v="${VOLUMES[*]}" \
      'BEGIN { n = split(v, a, " "); for (i = 1; i <= n; i++) want[a[i]] = 1 } want[$1] { print $1, $NF }'
    docker image inspect "$IMAGE" --format "$IMAGE {{.Size}} bytes" 2>/dev/null || true
    exit 0 ;;
  --clean)
    docker volume rm rustptt-target >/dev/null 2>&1 && echo "removed rustptt-target" || echo "rustptt-target not present"
    exit 0 ;;
  ""|-h|--help)
    sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'
    exit 0 ;;
esac

crate=$1; shift
[ -f "$(dirname "$0")/$crate/Cargo.toml" ] || { echo "no crate rust/$crate" >&2; exit 2; }

# Cached after the first build; rebuilds only when build-env.Dockerfile changes.
docker build -q -t "$IMAGE" - <"$(dirname "$0")/build-env.Dockerfile" >/dev/null

tty=()
[ -t 1 ] && tty=(-t)
# shellcheck disable=SC2086 # EXTRA_DOCKER_ARGS is intentionally word-split
exec docker run --rm "${tty[@]}" \
  -v "$repo_dir:/repo" \
  -v rustptt-cargo-registry:/usr/local/cargo/registry \
  -v rustptt-cargo-git:/usr/local/cargo/git \
  -v rustptt-target:/target \
  -e CARGO_TARGET_DIR=/target \
  -e CARGO_INCREMENTAL=0 \
  -e CARGO_PROFILE_DEV_DEBUG=line-tables-only \
  ${EXTRA_DOCKER_ARGS:-} \
  -w "/repo/rust/$crate" \
  "$IMAGE" cargo "$@"
