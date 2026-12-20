"""A NAS copy of the APK the server offers, put back after a rebuild.

A rebuilt server starts with an empty OTA directory, and the radios would see no update until CI
pushes again. So while the server is healthy the watch copies `latest.apk` / `latest.json` to
`<data>/<site>/ota/` (only when the sha256 changed, looked at every ten minutes), and after a
rebuild (or `up`) the copy goes back, but only onto a server that offers no APK yet.

A site with `ota_source = user@host` (a server on the NAS's LAN that CI pushes to) follows that server
instead of waiting for CI to reach it: every minute the watch looks at the source's latest.json, and a new
APK goes source -> NAS copy (LAN) -> site server (through the COS cache when the site has one). CI then
never has to cross the border to a mainland VPS.
"""
import hashlib
import json
import logging
import os
import shlex
import subprocess
import time
from pathlib import Path

log = logging.getLogger("rustptt_guard")
REMOTE_DIR = "/var/lib/rustptt-ota"  # install.sh's OTA_DIR, owned by the rustptt-ota account
UPLOAD = "rustptt-guard-ota"  # remote, relative to the ssh user's home
CHECK_EVERY = 600  # seconds between looks at the server's latest.json
FOLLOW_EVERY = 60  # seconds between looks at the ota_source's latest.json (a LAN ssh: cheap)


def local_dir(data_dir, name) -> Path:
    return Path(data_dir) / name / "ota"


def _meta(text):
    """The parts of latest.json the copy relies on, or None when it is not usable."""
    try:
        m = json.loads(text)
        sha, size = m["sha256"], m["size"]
        if not (isinstance(sha, str) and len(sha) == 64 and int(sha, 16) >= 0 and isinstance(size, int)):
            return None
        int(m["version_code"])
        return m
    except (ValueError, KeyError, TypeError):
        return None


def _matches(apk: bytes, m) -> bool:
    return len(apk) == m["size"] and hashlib.sha256(apk).hexdigest() == m["sha256"]


def copy_meta(data_dir, name):
    """latest.json of the NAS copy, or None."""
    js = local_dir(data_dir, name) / "latest.json"
    return _meta(js.read_text()) if js.exists() else None


def source_dir(data_dir, name) -> Path:
    """The ssh key and known_hosts for the site's ota_source."""
    return Path(data_dir) / name / "ota_source"


def _ssh(cfg, st, data_dir, run):
    from .deploy import ssh_opts  # deploy imports provision; keep this module importable on its own
    opts = ssh_opts(cfg, data_dir)
    target = f"{cfg.ssh_user}@{st.eip_ip}"

    def ssh(cmd):
        return run(["ssh", *opts, target, cmd], capture_output=True, text=True, timeout=120)

    def scp(*args):
        return run(["scp", *opts, *args], capture_output=True, text=True, timeout=600)
    return ssh, scp, target


def mirror(cfg, st, data_dir, *, run=subprocess.run, clock=time.time, every=CHECK_EVERY) -> str:
    """Refresh the NAS copy. Returns skip (looked recently), none (the server offers nothing usable),
    same, mismatch (the apk does not match its json, e.g. CI pushing right now: retried next round)
    or updated."""
    d = local_dir(data_dir, cfg.name)
    d.mkdir(parents=True, exist_ok=True)
    checked = d / ".checked"
    try:
        if clock() - float(checked.read_text()) < every:
            return "skip"
    except (OSError, ValueError):
        pass
    checked.write_text(str(clock()))
    ssh, scp, target = _ssh(cfg, st, data_dir, run)
    r = ssh(f"cat {REMOTE_DIR}/latest.json")
    raw = r.stdout if r.returncode == 0 else ""
    m = _meta(raw) if raw.strip() else None
    if not m:
        return "none"
    old = _meta((d / "latest.json").read_text()) if (d / "latest.json").exists() else None
    if old and old["sha256"] == m["sha256"]:
        return "same"
    part = d / "latest.apk.part"
    try:
        r = scp(f"{target}:{REMOTE_DIR}/latest.apk", str(part))
        if r.returncode != 0 or not part.exists() or not _matches(part.read_bytes(), m):
            checked.unlink(missing_ok=True)
            return "mismatch"
        os.replace(part, d / "latest.apk")
        (d / "latest.json.part").write_text(raw)  # the server's own text, byte for byte
        os.replace(d / "latest.json.part", d / "latest.json")
    finally:
        part.unlink(missing_ok=True)
    log.info("%s: OTA copy updated to %s (%s)", cfg.name, m.get("version_name", "?"), m["version_code"])
    return "updated"


def restore(cfg, st, data_dir, *, run=subprocess.run, cache=None) -> str:
    """Put the NAS copy on the server. Returns none (no intact copy), no-account (the server has no
    OTA account), present (it already offers an APK; never overwritten) or restored."""
    d = local_dir(data_dir, cfg.name)
    apk, js = d / "latest.apk", d / "latest.json"
    m = _meta(js.read_text()) if js.exists() else None
    if not (m and apk.exists() and _matches(apk.read_bytes(), m)):
        return "none"
    ssh, scp, target = _ssh(cfg, st, data_dir, run)
    r = ssh(f"id rustptt-ota >/dev/null 2>&1 && test -d {REMOTE_DIR} || exit 3; "
            f"test -s {REMOTE_DIR}/latest.json && exit 4; exit 0")
    if r.returncode == 3:
        return "no-account"
    if r.returncode == 4:
        return "present"
    if r.returncode != 0:
        raise RuntimeError(f"OTA check failed (rc={r.returncode})")
    _install(cfg, st, data_dir, run, apk, js, m, cache)
    log.info("%s: OTA copy %s (%s) restored on %s", cfg.name, m.get("version_name", "?"), m["version_code"], st.eip_ip)
    return "restored"


def _install(cfg, st, data_dir, run, apk, js, m, cache):
    """Offer `apk` + `js` (latest.json, meta `m`) on the site's server, replacing what it offers."""
    ssh, scp, target = _ssh(cfg, st, data_dir, run)
    q = shlex.quote
    # the apk (7 MB) goes up like the server bundle: from the COS cache, else resumably over the slow link
    from . import deploy
    cached = f"{deploy.CACHE}/apk-{m['sha256']}.apk"
    deploy.push_resumable(run, deploy.ssh_opts(cfg, data_dir), target, apk, cached, cache=cache,
                          cache_name="latest.apk")
    steps = [ssh(f"rm -rf {UPLOAD} && mkdir -m 700 {UPLOAD} && cp {q(cached)} {UPLOAD}/latest.apk"),
             scp(str(js), f"{target}:{UPLOAD}/latest.json")]
    # apk first, json last, each renamed into place: the server never sees a json without its apk
    put = " && ".join(f"install -o rustptt-ota -g rustptt-ota -m 0644 {UPLOAD}/{n} {q(REMOTE_DIR + '/.' + n)} "
                      f"&& mv -f {q(REMOTE_DIR + '/.' + n)} {q(REMOTE_DIR + '/' + n)}"
                      for n in ("latest.apk", "latest.json"))
    steps.append(ssh(f"{put} && rm -rf {UPLOAD} {q(cached)}"))  # nothing is left behind in the VPS cache
    for s in steps:
        if s.returncode != 0:
            raise RuntimeError(f"OTA install failed (rc={s.returncode}): {(s.stderr or '')[-200:]}")


def follow(cfg, st, data_dir, *, run=subprocess.run, clock=time.time, cache=None, every=FOLLOW_EVERY) -> str:
    """For a site with ota_source: when the source offers an APK the NAS copy does not have, copy it (LAN) and
    install it on the site's server. `cache` is a callable giving the COS cache (or None), only called when
    there is something to send. Returns skip, none, same, older, mismatch or updated; the NAS copy changes only
    after the server took the new APK, so a failed send is tried again next time."""
    d = local_dir(data_dir, cfg.name)
    d.mkdir(parents=True, exist_ok=True)
    followed = d / ".followed"
    try:
        if clock() - float(followed.read_text()) < every:
            return "skip"
    except (OSError, ValueError):
        pass
    followed.write_text(str(clock()))
    src = source_dir(data_dir, cfg.name)
    opts = ["-i", str(src / "key"), "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
            "-o", f"UserKnownHostsFile={src / 'known_hosts'}", "-o", "ConnectTimeout=10"]
    r = run(["ssh", *opts, cfg.ota_source, f"cat {REMOTE_DIR}/latest.json"], capture_output=True, text=True, timeout=60)
    raw = r.stdout if r.returncode == 0 else ""
    m = _meta(raw) if raw.strip() else None
    if not m:
        return "none"
    old = copy_meta(data_dir, cfg.name)
    if old and old["sha256"] == m["sha256"]:
        return "same"
    if old and int(m["version_code"]) < int(old["version_code"]):  # never step the radios back
        return "older"
    part, js_part = d / "follow.apk.part", d / "follow.json.part"
    try:
        r = run(["scp", *opts, f"{cfg.ota_source}:{REMOTE_DIR}/latest.apk", str(part)],
                capture_output=True, text=True, timeout=300)
        if r.returncode != 0 or not part.exists() or not _matches(part.read_bytes(), m):
            followed.unlink(missing_ok=True)
            return "mismatch"
        js_part.write_text(raw)  # the source's own text, byte for byte
        _install(cfg, st, data_dir, run, part, js_part, m, cache() if cache else None)
        os.replace(part, d / "latest.apk")
        os.replace(js_part, d / "latest.json")
    finally:
        part.unlink(missing_ok=True)
        js_part.unlink(missing_ok=True)
    log.info("%s: APK %s (%s) from %s now offered on %s", cfg.name, m.get("version_name", "?"),
             m["version_code"], cfg.ota_source, st.eip_ip)
    return "updated"


def follow_quietly(cfg, st, data_dir, *, run=subprocess.run, clock=time.time, cache=None) -> str:
    """follow() for the watch round: a failure is logged, never raised (the server is fine)."""
    try:
        return follow(cfg, st, data_dir, run=run, clock=clock, cache=cache)
    except Exception as e:
        log.warning("%s: APK not followed from %s: %s: %s", cfg.name, cfg.ota_source, type(e).__name__, e)
        return "failed"


def mirror_quietly(cfg, st, data_dir, *, run=subprocess.run, clock=time.time) -> None:
    """mirror() for the watch round: a failure is logged, never raised (the server is fine)."""
    try:
        mirror(cfg, st, data_dir, run=run, clock=clock)
    except Exception as e:
        log.warning("%s: OTA copy not refreshed: %s: %s", cfg.name, type(e).__name__, e)


def restore_quietly(cfg, st, data_dir, *, run=subprocess.run, cache=None) -> str:
    """restore() after an install: '2.2.0 (3071687)' when the APK went back, else ''. Never raises:
    the server is up either way, and the next CI push fills the directory too."""
    try:
        if restore(cfg, st, data_dir, run=run, cache=cache) == "restored":
            return describe(data_dir, cfg.name)
    except Exception as e:
        log.warning("%s: OTA copy not restored: %s: %s", cfg.name, type(e).__name__, e)
    return ""


def describe(data_dir, name) -> str:
    """'2.2.0 (3071687)' for the NAS copy, for notices."""
    js = local_dir(data_dir, name) / "latest.json"
    m = _meta(js.read_text()) if js.exists() else None
    return f"{m.get('version_name', '?')} ({m['version_code']})" if m else ""
