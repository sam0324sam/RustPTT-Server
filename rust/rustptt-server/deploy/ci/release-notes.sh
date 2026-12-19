#!/usr/bin/env bash
# Prints the GitHub release body (markdown) for RustPTT-Server VERSION: install steps per
# platform, then the server changes since the previous server-v* tag (or since the first
# server commit if there is none). Needs the full history and tags (fetch-depth: 0).
#
#   release-notes.sh VERSION [REF]     REF defaults to HEAD
set -euo pipefail

version=${1:?usage: release-notes.sh VERSION [REF]}
ref=${2:-HEAD}
image=ghcr.io/sam0324sam/rustptt-server-rs
# Paths whose changes ship in the server release.
paths=(rust/rustptt-server rust/rustptt-denoise src/Mumble.proto rust/build-env.Dockerfile rust/cargo-linux.sh)

prev=$(git describe --tags --abbrev=0 --match 'server-v*' "$ref^" 2>/dev/null || true)
if [ -n "$prev" ]; then
  range="$prev..$ref"
  since="since $prev"
else
  first=$(git log --reverse --format=%H -- rust/rustptt-server | head -n1)
  if git rev-parse -q --verify "$first^" >/dev/null; then range="$first^..$ref"; else range="$ref"; fi
  since="since the first server commit"
fi

cat <<EOF
Pure-Rust RustPTT-Server $version. Check downloads with \`sha256sum -c SHA256SUMS --ignore-missing\`.

### Linux server (systemd, no Docker)

Static binary with server-side denoise; Debian 12/13 or similar with systemd.
Pick \`linux-x86_64\` or \`linux-aarch64\` to match \`uname -m\`.

\`\`\`bash
tar -xzf rustptt-server-$version-linux-x86_64.tar.gz
cd rustptt-server-$version-linux-x86_64
sha256sum -c SHA256SUMS
sudo ./install.sh --server-password YOUR_PASSWORD
\`\`\`

Re-running \`install.sh\` from a newer bundle upgrades in place (settings and state are kept).
Settings: \`/etc/rustptt-server/rustptt-server.env\`. Open TCP and UDP 64738.

### Windows (x64)

Unzip \`rustptt-server-$version-windows-x86_64.zip\`, set the passwords in \`start.bat\`, then
double-click it. \`README-windows.txt\` covers the firewall (TCP and UDP 64738) and starting at
boot with Task Scheduler.

### Docker

\`\`\`bash
docker run -d --name rustptt-server --restart unless-stopped \\
  -p 64738:64738/tcp -p 64738:64738/udp -v rustptt-data:/data \\
  -e MUMBLE_CONFIG_SERVERPASSWORD=YOUR_PASSWORD \\
  $image:$version
\`\`\`

Images: \`$image:$version\` and \`:latest\` (amd64, arm64). Where ghcr.io cannot be reached
(mainland China), load the image from this release instead and run it the same way:

\`\`\`bash
docker load -i rustptt-server-$version-docker-amd64.tar.gz
\`\`\`

### Changes $since

EOF
git log --no-merges --format='- %s (%h)' "$range" -- "${paths[@]}"
