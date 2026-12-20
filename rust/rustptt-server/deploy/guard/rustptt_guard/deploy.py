"""Fetch the release bundle and install it over ssh with strict host-key checking."""
import hashlib
import json
import logging
import os
import shlex
import socket
import subprocess
import tempfile
import time
import urllib.request
from pathlib import Path

from . import cos
from .cloud import CloudError
from .provision import wait_for

log = logging.getLogger("rustptt_guard")
REPO = "sam0324sam/RustPTT-Server"
UPLOAD = "rustptt-guard-upload"  # remote, relative to the ssh user's home
CACHE = "rustptt-guard-cache"  # remote: big files, kept between attempts so an upload resumes where it stopped
PUSH_ATTEMPT_S = 900
PUSH_ATTEMPTS = 8


class DeployError(Exception):
    pass


def http_get(url) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": "rustptt-guard"})
    with urllib.request.urlopen(req, timeout=120) as r:
        return r.read()


def release_url(version):
    return f"https://api.github.com/repos/{REPO}/releases/tags/server-v{version}"


def fetch_bundle(version, arch, cache_dir, http_get=http_get) -> Path:
    name = f"rustptt-server-{version}-linux-{arch}.tar.gz"
    assets = json.loads(http_get(release_url(version)))["assets"]
    asset = next((a for a in assets if a["name"] == name), None)
    if not asset:
        raise DeployError(f"release server-v{version} has no asset {name}")
    digest = asset.get("digest") or ""
    if not digest.startswith("sha256:"):
        raise DeployError(f"asset {name} has no sha256 digest; refusing to use it")
    path = Path(cache_dir) / name

    def ok(data):
        return hashlib.sha256(data).hexdigest() == digest[len("sha256:"):]

    if not (path.exists() and ok(path.read_bytes())):
        data = http_get(asset["browser_download_url"])
        if not ok(data):
            raise DeployError(f"{name}: sha256 does not match the release digest")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
    for old in path.parent.glob("rustptt-server-*.tar.gz"):  # only the configured version is kept
        if old != path:
            old.unlink(missing_ok=True)
    return path


def prune_cache(cache, cfg, data_dir, st=None, run=subprocess.run) -> None:
    """Keep in the cache only what the next rebuild needs: the configured server bundle and the APK the
    NAS copy holds. Never raises: a prune that fails only leaves old files for the next one. An OSS cache
    (`nas_upload` False) is listed and pruned by the server `st` points at, so without one it is left alone."""
    if not cache:
        return
    if not getattr(cache, "nas_upload", True):
        if not (st and st.eip_ip):
            return
        cache.through(run, ssh_opts(cfg, data_dir), f"{cfg.ssh_user}@{st.eip_ip}")
    from . import ota_mirror  # ota_mirror imports this module lazily too
    site = Path(data_dir) / cfg.name
    keep = []
    bundle = site / "bundles" / f"rustptt-server-{cfg.server_version}-linux-{cfg.arch}.tar.gz"
    if bundle.exists():
        keep.append(cos.object_key(hashlib.sha256(bundle.read_bytes()).hexdigest(), bundle.name))
    m = ota_mirror.copy_meta(data_dir, cfg.name)
    if m:
        keep.append(cos.object_key(m["sha256"], "latest.apk"))
    try:
        cache.prune(keep)
    except CloudError as e:
        log.warning("%s: cache not pruned: %s", cfg.name, e.code)


def ssh_opts(cfg, data_dir) -> list:
    """The guard's ssh/scp options for a site: its deploy key, and only the host key it put there."""
    site = Path(data_dir) / cfg.name
    # One shared connection per server: a fresh ssh to a mainland VPS costs ~3 s of handshakes and a deploy makes
    # about twenty. It lingers 30 s after the last use. A dead link is noticed in about a minute: the border link
    # stalls for many seconds at a time, and a shorter limit cut a slow upload every 128 KB.
    return ["-i", str(site / "deploy_ed25519_key"), "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
            "-o", "StrictHostKeyChecking=yes", "-o", f"UserKnownHostsFile={site / 'known_hosts'}",
            "-o", "ConnectTimeout=10", "-o", "ControlMaster=auto", "-o", f"ControlPath={site / 'ssh-%C'}",
            "-o", "ControlPersist=30", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=4"]


def push_resumable(run, opts, target, local, remote, *, attempt_s=PUSH_ATTEMPT_S, attempts=PUSH_ATTEMPTS,
                   cache=None, cache_name=None):
    """Copy `local` to `remote` (relative to the ssh user's home) so that a cut or timed-out transfer resumes
    where it stopped, in this call or a later one: the link from the NAS to a mainland VPS was measured at
    ~17 KB/s (2026-12-20), so a 15 MB bundle takes about 15 minutes. Done when the remote sha256 matches.

    With a `cache` (cos.Cache or oss.Cache, same region as the VPS) the server pulls the file over the
    intranet: seconds, not minutes. A COS cache is first filled from the NAS over global acceleration (unless the
    file is there already); an OSS one cannot be (`nas_upload` False). When the pull fails the file goes the slow
    way, and then the server copies it into the bucket for next time. The object is
    named by the sha256 and `cache_name` (default: the local file's name)."""
    local = Path(local)
    data = local.read_bytes()
    digest = hashlib.sha256(data).hexdigest()
    q = shlex.quote(remote)

    def ssh(cmd, **kw):
        kw.setdefault("text", True)
        return run(["ssh", *opts, target, cmd], capture_output=True, **kw)

    def there():
        return ssh(f"echo {digest}' '{q} | sha256sum -c --status", timeout=120).returncode == 0

    def curl(method, args):  # the presigned URL goes over stdin, never onto a command line or into a log
        url = cache.url(method, key)
        return ssh(f"curl -fsS --max-time 300 -K - {args}", input=f'url = "{url}"\n', timeout=330).returncode

    key = cos.object_key(digest, cache_name or local.name)
    if cache and not there():
        try:
            if getattr(cache, "nas_upload", True) and not cache.has(key):
                started = time.time()
                cache.upload(key, local)
                log.info("deploy: %s uploaded to the cache in %.0f s", local.name, time.time() - started)
        except CloudError as e:
            log.info("deploy: %s not uploaded to the cache: %s", local.name, e.code)
        rc = curl("GET", f"--create-dirs -o {q}.part && mv -f {q}.part {q} || {{ rm -f {q}.part; exit 1; }}")
        if rc == 0 and there():
            log.info("deploy: %s pulled from the cache (%d bytes)", local.name, len(data))
            return
        log.info("deploy: %s not in the cache (rc=%d), sending it the slow way", local.name, rc)
    _push(ssh, there, local, data, q, attempt_s, attempts)
    if cache:
        rc = curl("PUT", f"-T {q} -o /dev/null")
        log.info("deploy: %s %s the cache", local.name, "copied into" if rc == 0 else f"(rc={rc}) not copied into")


def _push(ssh, there, local, data, q, attempt_s, attempts):
    for attempt in range(1, attempts + 1):
        if there():
            log.info("deploy: %s is on the server (%d bytes)", local.name, len(data))
            return
        r = ssh(f"mkdir -p \"$(dirname {q})\" && stat -c %s {q} 2>/dev/null || echo 0", timeout=120)
        try:
            have = int((r.stdout or "0").split()[-1])
        except (ValueError, IndexError):
            have = 0
        if have >= len(data):  # complete but wrong (or longer): start over
            ssh(f"rm -f {q}", timeout=120)
            have = 0
        log.info("deploy: uploading %s, %d of %d bytes there, attempt %d/%d",
                 local.name, have, len(data), attempt, attempts)
        try:
            ssh(f"cat >> {q}", input=data[have:], text=False, timeout=attempt_s)
        except subprocess.TimeoutExpired:
            log.info("deploy: upload attempt %d timed out after %d s; resuming", attempt, attempt_s)
    if there():
        return
    raise DeployError(f"upload of {local.name} not finished after {attempts} attempts; the next try resumes it")


def install(cfg, st, data_dir, bundle, password, *, import_seed, run=subprocess.run, sleep=time.sleep,
            cache=None):
    site = Path(data_dir) / cfg.name
    opts = ssh_opts(cfg, data_dir)
    target = f"{cfg.ssh_user}@{st.eip_ip}"
    bundle = Path(bundle)
    name = bundle.name[:-len(".tar.gz")]
    seed = site / "state-seed.json"
    if import_seed and not seed.exists():
        raise DeployError(f"{seed} not found")

    def ssh(cmd, **kw):
        return run(["ssh", *opts, target, cmd], capture_output=True, text=True, timeout=900, **kw)

    def must(r, what):
        if r.returncode != 0:  # remote output may echo the password: scrub, then cut
            tail = ((r.stderr or "") + (r.stdout or "")).replace(password, "***")[-300:]
            raise DeployError(f"{what} failed (rc={r.returncode}): {tail}")

    try:
        wait_for(lambda: ssh("true").returncode == 0, f"ssh on {st.eip_ip}", sleep=sleep)
    except TimeoutError as e:
        raise DeployError(str(e)) from None
    log.info("deploy: ssh is up on %s", st.eip_ip)
    push_resumable(run, opts, target, bundle, f"{CACHE}/{bundle.name}", cache=cache)
    uploads = []
    ota = None
    if import_seed:
        uploads.append(seed)
    if cfg.ota_keys:
        ota = tempfile.NamedTemporaryFile("w", suffix=".ota_keys", delete=False)
        ota.write("\n".join(cfg.ota_keys) + "\n")
        ota.close()
    try:
        must(ssh(f"rm -rf {UPLOAD} && mkdir -m 700 {UPLOAD}"), "prepare upload dir")
        files = [str(p) for p in uploads] + ([ota.name] if ota else [])
        if files:  # the seed and the CI keys: a few KB
            r = run(["scp", *opts, *files, f"{target}:{UPLOAD}/"], capture_output=True, text=True, timeout=900)
            must(r, "upload")
        args = []
        if import_seed:
            args += ["--state", f"../{seed.name}"]
        if ota:
            args += ["--ota-key", f"../{Path(ota.name).name}"]
        script = (f"cd {UPLOAD} && tar xzf ../{CACHE}/{shlex.quote(bundle.name)} && cd {shlex.quote(name)} "
                  f"&& sha256sum -c SHA256SUMS >/dev/null && IFS= read -r PW "
                  f"&& ./install.sh {' '.join(shlex.quote(a) for a in args)} --server-password \"$PW\"")
        # the password goes over stdin, never into a local command line or a log
        must(ssh(script, input=password + "\n"), "install.sh")
        log.info("deploy: install.sh finished")
        ssh(f"find {CACHE} -type f ! -name {shlex.quote(bundle.name)} -delete")  # older bundles
    finally:
        if ota:
            os.unlink(ota.name)
        try:
            ssh(f"rm -rf {UPLOAD}")  # drops the seed (it holds the server's private key material)
        except Exception as e:
            log.warning("deploy: could not remove the remote upload dir: %s", type(e).__name__)


def udp_ping(host, port, timeout=2.0) -> bool:
    ident = os.urandom(8)
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.settimeout(timeout)
        try:
            s.sendto(b"\0\0\0\0" + ident, (host, port))
            data, _ = s.recvfrom(64)
        except OSError:
            return False
    return len(data) == 24 and data[4:12] == ident


def wait_ping(ping, host, port, sleep, tries=30):
    for _ in range(tries):
        if ping(host, port):
            return True
        sleep(2)
    return False
