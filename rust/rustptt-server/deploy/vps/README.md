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
| Service: user `rustptt`, hardened, restarts on failure (`Restart=always`, `RestartSec=2`) | `rustptt-server.service` |
| Crash and hang recovery: `Type=notify`, `NotifyAccess=main`, `WatchdogSec=30`, `TimeoutStartSec=30`, `TimeoutAbortSec=10`, `TimeoutStopSec=20`; the binary aborts on panic (`panic=abort` in the `listening` line) | `rustptt-server.service` |
| Daily state backup: copies the state file to `backup/rustptt-server-YYYYMMDD.json` (0600), keeps the newest 14 | `rustptt-state-backup.timer`, `/usr/local/bin/rustptt-state-backup`, `/var/lib/rustptt-server/backup/` |
| Firewall: own nftables table `inet rustptt`, drops inbound except ssh and the server port; outbound untouched | `rustptt-firewall.service` |
| Swap file, only if the machine has none; `vm.swappiness=10` | 1 GB by default |
| journald limit | 200 MB |
| Optional location data disk (`--data-disk`), mounted by UUID | `/var/lib/rustptt-locations` |
| Optional APK push (`--ota-key`): account `rustptt-ota`, restricted SSH, `rustptt-ota-receive` | `/var/lib/rustptt-ota`, `/usr/local/bin/rustptt-ota-receive` |

## Deploy from this PC

```bash
# 1. Build the bundle into rust/dist/ (static binary + scripts)
rust/rustptt-server/deploy/vps/package.sh

# 2. First install. --state-from-nas copies the live certificate, SuperUser hash and
#    channels from the NAS container straight to the VPS, so clients keep the same server
#    identity and admin password. The state is never written on this PC.
rust/rustptt-server/deploy/vps/deploy.sh --state-from-nas --server-password change-me root@VPS_IP

# 3. Later upgrades: rebuild, then deploy without options (settings and state are kept)
rust/rustptt-server/deploy/vps/deploy.sh --build root@VPS_IP
```

Also open **64738 TCP and UDP** in the cloud provider's security group. The VPS firewall
only filters what reaches the machine.

The firewall also limits NEW TCP connections per source address: RustPTT 30/minute (burst 60),
ssh 10/minute (burst 20). Established connections and UDP are never limited. If you get locked
out of ssh by too many quick connections, wait 1-2 minutes and try again (or use the provider's
console); reuse one session instead of opening many.

CI builds the same bundle on every push to master. Download it with:

```bash
gh run download -n rustptt-server-vps-x86_64
```

Tagged releases (`server-v*`, built by `.github/workflows/rs-server-release.yml`) attach the
same bundle for x86_64 and aarch64 (`rustptt-server-<version>-linux-<arch>.tar.gz`), built
with `package.sh --arch <arch> --name ...`. Deploy one with
`deploy.sh --bundle rustptt-server-<version>-linux-aarch64.tar.gz [options] root@VPS_IP`;
install.sh refuses a bundle whose architecture does not match the machine.

## On the VPS

```bash
systemctl status rustptt-server
journalctl -u rustptt-server -f                  # live log, including denoise stats
nano /etc/rustptt-server/rustptt-server.env && systemctl restart rustptt-server
/root/<bundle>/install.sh --rollback             # back to the version the last upgrade replaced
less /var/log/rustptt-install.log                # output of every install.sh run, newest last
```

Keep `MUMBLE_CONFIG_ALLOWPING` on (unset, or `true`) in the env file: install.sh checks that the server is ready with the UDP ping, and refuses to run while the env file turns it off.

### Rollback

An upgrade whose binary differs from the installed one first keeps the installed binary and unit as `/usr/local/bin/rustptt-server.prev` and `/etc/rustptt-server/rustptt-server.service.prev`. Re-running the same bundle leaves them alone, so they always hold the real previous version. If the new version is not active and answering a UDP ping within 20 s, install.sh puts the previous binary and unit back, restarts, prints the log tail and `error: upgrade failed; rolled back to the previous version`, and exits 1.

The run does not depend on the ssh session that started it: if `deploy.sh` is interrupted (Ctrl+C, the PC going to sleep, a dropped connection), install.sh still finishes on the VPS, automatic rollback included. Every run, by `deploy.sh` or by hand, is appended to `/var/log/rustptt-install.log` with a timestamped header; after a lost session, look there for the result.

To roll back by hand (for example from a phone ssh app), run `install.sh --rollback` from any bundle directory on the VPS; the script only swaps files, so the bundle's own binary is not used. It swaps the installed and `.prev` binary and unit, restarts and waits up to 20 s (exit 0 when ready, 1 when not). Running it again swaps back. It touches nothing else: the env file, firewall, state, data disk and OTA setup stay as they are.

An older binary can read state written by a newer one, because `State` does not use `deny_unknown_fields`: fields it does not know are ignored (and dropped the next time it saves the state).

### State backups

A systemd timer copies the state file once a day (plus up to 30 minutes of random delay; a missed run happens at the next boot) to `/var/lib/rustptt-server/backup/rustptt-server-YYYYMMDD.json` and keeps the newest 14. Check with `systemctl list-timers rustptt-state-backup.timer`; run one now with `systemctl start rustptt-state-backup.service`.

Restore one:

```bash
systemctl stop rustptt-server
install -m 0600 -o rustptt -g rustptt /var/lib/rustptt-server/backup/rustptt-server-YYYYMMDD.json /var/lib/rustptt-server/rustptt-server.json
systemctl start rustptt-server
```

These backups are on the same system disk, so they protect against a damaged or deleted state file but not against losing the instance. Offsite copies are a separate step.

`install.sh --help` lists the install options. Running it again is an upgrade.

## Push APK updates (OTA)

The server offers the newest APK to the radios over their Mumble connection. CI hands the APK
to the server with an SSH login that can do nothing else.

```bash
# Create a key pair once; the private half goes into the CI secret OTA_SSH_KEY
ssh-keygen -t ed25519 -N '' -C ci-ota -f ota_key

# Install (or re-run the install) with the public half. --ota-key may be given again later to
# add another key; keys are never duplicated, and a run without --ota-key keeps the setup.
rust/rustptt-server/deploy/vps/deploy.sh --ota-key ota_key.pub root@VPS_IP
```

`--ota-key` creates the system account `rustptt-ota` (password locked, shell `/bin/sh`), the
directory `/var/lib/rustptt-ota` (0755, owned by `rustptt-ota`) and
`/home/rustptt-ota/.ssh/authorized_keys` (0600). Every line there is

```
restrict,command="/usr/local/bin/rustptt-ota-receive /var/lib/rustptt-ota" ssh-ed25519 AAAA... ci-ota
```

so the key cannot get a shell, a TTY or port forwarding, and whatever command the client asks
for is ignored. It also installs `jq` (if missing), puts `RUSTPTT_OTA_DIR=/var/lib/rustptt-ota`
in the env file, and the server reads that directory (read-only). The firewall already
allows ssh on port 22 (the ports `sshd` listens on).

On Aliyun and Tencent, install.sh also finds the instance metadata service and sets
`RUSTPTT_SPOT_NOTICE_URL` (every run; elsewhere the line is removed). The server reads the spot
reclaim notice every 5 s, keeps serving through it, and about 15 s before the reclaim closes every
connection and stops listening, so radios on a long 4G heartbeat start reconnecting at once instead
of finding the rebuilt server at their next heartbeat. If the machine is still there 3 minutes past
the reclaim time, the server exits and systemd starts it again.

`rustptt-ota-receive` reads a tar archive from stdin (at most 128 MiB) holding exactly
`latest.apk` and `latest.json` as plain files (`version_code`, `version_name`, `sha256`,
`size`, `commit`). It checks them in a scratch directory (size and sha256 must match the APK),
and only then renames `latest.apk` and then `latest.json` into place with fresh timestamps. Any
problem leaves the old files untouched and exits non-zero. Push by hand:

```bash
tar -cf - latest.apk latest.json | ssh -i ota_key -p 22 rustptt-ota@VPS_IP update
# prints: ok <version_name> <sha256>
```

The server notices a new APK within 30 s and logs `ota: offering <version_name> (<size> bytes)`.

A VPS already has ssh open to the internet: create the Aliyun ECS with a key pair, which keeps
ssh password login off. `install.sh` never changes the sshd configuration; it only prints a
`WARNING` when `sshd -T` reports `passwordauthentication yes`.

CI secrets: `OTA_SSH_KEY` (the private key), `OTA_TARGETS` (one `host:port` per line) and
`OTA_KNOWN_HOSTS` (the server's host key, from `ssh-keyscan -p PORT -t ed25519 HOST`; for a
port other than 22 each line reads `[HOST]:PORT ssh-ed25519 AAAA...`). With a secret missing,
CI skips the push.

## Collect logs from a radio

A radio uploads its log when asked. On the VPS, as root (logs are 0600 owned by `rustptt`, so
reading them needs `sudo` too):

```bash
sudo sh -c 'set -a; . /etc/rustptt-server/rustptt-server.env; exec /usr/local/bin/rustptt-server request-log NAME'
# logs arrive under <data_dir>/logs/<name>/<date>/<HHMMSS>-<reason>.log.gz
sudo ls -lR /var/lib/rustptt-server/logs/NAME
sudo zcat /var/lib/rustptt-server/logs/NAME/2026-12-18/*.log.gz | less
```

The request is kept until the radio is online (24 h at most). Logs are kept 14 days, 500 MB in
total. On the NAS container the same command is
`docker exec rustptt-rs rustptt-server request-log NAME`.

## NAS staging VM

Before a change goes to the VPS it is tried on a Debian 13 VM on the NAS that matches the VPS
(1 vCPU, 512 MB), installed with the same `install.sh`:

> **Do not add any router forward until steps 1 to 3 are done and verified.** The VM's sshd
> must be key-only first, because a forwarded port 47022 is reachable from the whole internet.

1. Create the VM (Debian 13, 1 vCPU, 512 MB). Network: bridged to the LAN with a fixed IP. CPU
   mode `host-passthrough` (the denoise code needs the host's instruction set; the default
   emulated CPU is too slow). Add a second virtual disk for `--data-disk` (a `/dev/vdb` path;
   add `--format-new-disk` the first time).
2. Deploy over the LAN like on a VPS, with the OTA key:

   ```bash
   rust/rustptt-server/deploy/vps/deploy.sh --ota-key ota_key.pub --data-disk /dev/vdb --format-new-disk root@VM_IP
   ```

3. Make sshd key-only, and check it before going on. Put your own key in `root`'s
   `authorized_keys` first, and keep one session open while you test from a second one:

   ```bash
   echo 'PasswordAuthentication no' > /etc/ssh/sshd_config.d/10-keyonly.conf
   sshd -T | grep -E '^(passwordauthentication|permitrootlogin|kbdinteractiveauthentication)'
   systemctl reload ssh
   # from the PC: key login must work, password login must be refused
   ssh -i ota_key rustptt-ota@VM_IP update </dev/null     # refused bundle is fine: the login works
   ssh -o PubkeyAuthentication=no root@VM_IP true         # must fail: Permission denied
   ```

   (If your Debian image sets `PermitRootLogin yes` or `KbdInteractiveAuthentication yes`,
   switch them to `prohibit-password` / `no` too.)
4. Only now, on the router, forward external TCP **47022** to VM port **22** (ssh for the OTA
   push) and **64738 TCP and UDP** to the VM.
5. Add the VM's host key to the CI secret `OTA_KNOWN_HOSTS` as `[PUBLIC_HOST]:47022 ssh-ed25519 AAAA...`
   (take the key from `ssh-keyscan -p 22 -t ed25519 VM_IP` on the LAN, and replace the host part)
   and add `PUBLIC_HOST:47022` to `OTA_TARGETS`.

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
again. The first install uses `--ota-key`, and the OTA part pushes an APK over ssh as CI does,
checks that the server offers it (also when the new APK has the same length), and that the account
can run nothing else. The watchdog part leaves the server idle for 40 s (it must not be
restarted), then freezes it with SIGSTOP (systemd must restart it within 60 s). The rollback
part upgrades to a changed copy of the bundle, rolls back with `--rollback`, then installs a copy
whose binary never starts and checks that install.sh rolls it back by itself, also when the ssh
client is killed during the readiness wait. Last, it checks that install.sh refuses to run, changing
nothing, while the env file sets `MUMBLE_CONFIG_ALLOWPING=false`. With `--keep` the container stays up, and clients can connect to this PC on port 64748.
