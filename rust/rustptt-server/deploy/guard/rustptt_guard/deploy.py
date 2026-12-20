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

from .provision import wait_for

log = logging.getLogger("rustptt_guard")
REPO = "sam0324sam/RustPTT-Server"
UPLOAD = "rustptt-guard-upload"  # remote, relative to the ssh user's home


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

    if path.exists() and ok(path.read_bytes()):
        return path
    data = http_get(asset["browser_download_url"])
    if not ok(data):
        raise DeployError(f"{name}: sha256 does not match the release digest")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return path


def ssh_opts(cfg, data_dir) -> list:
    """The guard's ssh/scp options for a site: its deploy key, and only the host key it put there."""
    site = Path(data_dir) / cfg.name
    return ["-i", str(site / "deploy_ed25519_key"), "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
            "-o", "StrictHostKeyChecking=yes", "-o", f"UserKnownHostsFile={site / 'known_hosts'}",
            "-o", "ConnectTimeout=10"]


def install(cfg, st, data_dir, bundle, password, *, import_seed, run=subprocess.run, sleep=time.sleep):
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
    uploads = [bundle]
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
        r = run(["scp", *opts, *files, f"{target}:{UPLOAD}/"], capture_output=True, text=True, timeout=900)
        must(r, "upload")
        args = []
        if import_seed:
            args += ["--state", f"../{seed.name}"]
        if ota:
            args += ["--ota-key", f"../{Path(ota.name).name}"]
        script = (f"cd {UPLOAD} && tar xzf {shlex.quote(bundle.name)} && cd {shlex.quote(name)} "
                  f"&& sha256sum -c SHA256SUMS >/dev/null && IFS= read -r PW "
                  f"&& ./install.sh {' '.join(shlex.quote(a) for a in args)} --server-password \"$PW\"")
        # the password goes over stdin, never into a local command line or a log
        must(ssh(script, input=password + "\n"), "install.sh")
        log.info("deploy: install.sh finished")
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
