# Docker-free VPS deployment

For a small Debian 13 VPS (tested against 1 vCPU / 512 MB) where Docker is too heavy or
ghcr.io is unreachable, as in mainland China regions. The server runs as one static binary
under systemd.

## What gets installed

| Item | Location |
| --- | --- |
| Static musl binary, DeepFilterNet3 denoise built in, no runtime libraries | `/usr/local/bin/rustptt-server` |
| Settings: port, server password, denoise options | `/etc/rustptt-server/rustptt-server.env` (0600 root) |
| State: TLS certificate, SuperUser hash, channels | `/var/lib/rustptt-server/rustptt-server.json` (0600 rustptt) |
| Service: user `rustptt`, hardened, restarts on failure | `rustptt-server.service` |
| Firewall: own nftables table `inet rustptt`, drops inbound except ssh and the server port; outbound untouched | `rustptt-firewall.service` |
| Swap file, only if the machine has none; `vm.swappiness=10` | 1 GB by default |
| journald limit | 200 MB |

## Deploy from this PC

```bash
# 1. Build the bundle into rust/dist/ (static binary + scripts)
rust/rustptt-server/deploy/vps/package.sh

# 2. First install. --state-from-nas copies the live certificate, SuperUser hash and
#    channels from the NAS container straight to the VPS, so clients keep the same server
#    identity and admin password. The state is never written on this PC.
rust/rustptt-server/deploy/vps/deploy.sh --state-from-nas --server-password 5566 root@VPS_IP

# 3. Later upgrades: rebuild, then deploy without options (settings and state are kept)
rust/rustptt-server/deploy/vps/deploy.sh --build root@VPS_IP
```

Also open **64738 TCP and UDP** in the cloud provider's security group. The VPS firewall
only filters what reaches the machine.

CI builds the same bundle on every push to master. Download it with:

```bash
gh run download -n rustptt-server-vps-x86_64
```

## On the VPS

```bash
systemctl status rustptt-server
journalctl -u rustptt-server -f                  # live log, including denoise stats
nano /etc/rustptt-server/rustptt-server.env && systemctl restart rustptt-server
```

`install.sh --help` lists the install options. Running it again is an upgrade.

## Test locally

`test/run-vps-sim.sh` builds a Debian 13 container with systemd and sshd, limited to
512 MB and 1 CPU, and deploys the newest bundle into it with `deploy.sh`: a fresh install,
then an upgrade. It then checks the result. With `--keep` the container stays up, and
clients can connect to this PC on port 64748.
