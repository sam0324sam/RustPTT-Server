# Docker-free VPS deployment

For a small Debian 13 VPS (tested against 1 vCPU / 512 MB) where Docker is too heavy or
ghcr.io is unreachable, as in mainland China regions. The server runs as one static binary
under systemd.

## What gets installed

| Item | Location |
| --- | --- |
| Static musl binary, DPDFNet denoise built in, no runtime libraries | `/usr/local/bin/rustptt-server` |
| Settings: port, server password, denoise options | `/etc/rustptt-server/rustptt-server.env` (0600 root) |
| State: TLS certificate, SuperUser hash, channels | `/var/lib/rustptt-server/rustptt-server.json` (0600 rustptt) |
| Service: user `rustptt`, hardened, restarts on failure | `rustptt-server.service` |
| Firewall: own nftables table `inet rustptt`, drops inbound except ssh and the server port; outbound untouched | `rustptt-firewall.service` |
| Swap file, only if the machine has none; `vm.swappiness=10` | 1 GB by default |
| journald limit | 200 MB |
| Optional location data disk (`--data-disk`), mounted by UUID | `/var/lib/rustptt-locations` |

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

## Location data disk (optional)

On a spot instance the system disk is deleted with the instance, and a replacement instance
starts from a fresh disk. To keep the location history (today's tracks and the last known
position of everyone, including phones that went offline), put it on a separate cloud disk.
Only the location history goes there; the certificate, channels and SuperUser hash stay in
`/var/lib/rustptt-server` and come back with `--state-from-nas`.

```bash
# First time, with a new empty disk: format it (ext4, label rustptt-loc) and mount it
rust/rustptt-server/deploy/vps/deploy.sh --data-disk d-xxxx --format-new-disk root@VPS_IP

# A disk that already holds RustPTT locations (for example on a replacement instance)
rust/rustptt-server/deploy/vps/deploy.sh --state-from-nas --data-disk d-xxxx root@VPS_IP

# Later upgrades: no disk options needed, the disk setup is kept
rust/rustptt-server/deploy/vps/deploy.sh --build root@VPS_IP
```

`d-xxxx` is the Alibaba Cloud disk ID; install.sh finds it under `/dev/disk/by-id/`. The disk
is mounted on `/var/lib/rustptt-locations` by UUID (`/etc/fstab`, `nofail`, at most 5 s wait at
boot), and the server gets `RUSTPTT_LOCATION_DIR=/var/lib/rustptt-locations`.

install.sh refuses, before changing anything, when the disk is mounted, holds the root
filesystem, has partitions, or is in use; when `--format-new-disk` is given but the disk is not
blank (any filesystem, partition table or other signature); and when a disk with a filesystem
has no `.rustptt-locations` marker. It never formats a disk that holds anything.

Voice never depends on the disk. When it is missing, the server keeps locations in memory,
logs `locations: memory-only` and looks for the disk every 30 s. The mount point on the
system disk is root-only (mode 0000), so nothing is written there by mistake.

### Alibaba Cloud

- Create the disk on its own and attach it to the instance: such a disk is not released with
  the instance. If the disk was created together with the instance, turn off "Release with
  instance" for it in the console.
- Turn on an automatic snapshot policy for the disk. The data is a few MB, so it costs next to
  nothing, and a snapshot can become a new disk in another zone.
- Recovering a reclaimed instance (plan B): create the new instance (it starts stopped), then
  `AttachDisk`, then start it. The disk is then there at boot. The RAM user needs permission to
  attach this disk. The disk and instance must be in the same zone; if no instance can be
  created in that zone, create a new disk from the latest snapshot in another zone (the data
  goes back to the snapshot time), then deploy with `--data-disk` and the new disk ID.
- Before detaching the disk, stop the service and unmount it (Alibaba Cloud requires the
  unmount too), then detach it in the console:

  ```bash
  systemctl stop rustptt-server && umount /var/lib/rustptt-locations
  ```

- A disk attached while the server is running is not mounted automatically. Mount it by hand;
  the server takes it over within 30 s (`locations: disk mode` in the log). If it does not,
  restart the service:

  ```bash
  mount /var/lib/rustptt-locations
  journalctl -u rustptt-server -f | grep locations:
  systemctl restart rustptt-server               # only if it did not take over
  ```

## Test locally

`test/run-vps-sim.sh` builds a Debian 13 container with systemd and sshd, limited to
512 MB and 1 CPU, and deploys the newest bundle into it with `deploy.sh`: a fresh install,
then an upgrade. It then checks the result. It also runs the data disk steps on a loop
device: format once, never format again, voice without the disk, takeover when it is mounted
again. With `--keep` the container stays up, and clients can connect to this PC on port 64748.
