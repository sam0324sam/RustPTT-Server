"""Per-site state (state.json), the per-site lock and the pause flag."""
import contextlib
import fcntl
import json
import logging
import os
import time
from dataclasses import asdict, dataclass, fields
from pathlib import Path

log = logging.getLogger("rustptt_guard")


@dataclass
class SiteState:
    vpc_id: str = ""
    vswitch_id: str = ""
    sg_id: str = ""
    eip_id: str = ""
    eip_ip: str = ""
    instance_id: str = ""
    instance_type: str = ""
    billing: str = ""
    deployed_instance_id: str = ""
    missing_streak: int = 0
    create_nonce: str = ""  # identifies one rebuild attempt: the ClientToken of CreateInstance derives from it
    rebuild_started: float = 0.0  # when the guard began rebuilding a lost instance (for the elapsed time in the notice)
    image_id: str = ""  # the system image resolved once from image_name_pattern; every later create reuses it


def load(data_dir, name) -> SiteState:
    p = Path(data_dir) / name / "state.json"
    if not p.exists():
        return SiteState()
    raw = json.loads(p.read_text())
    return SiteState(**{f.name: raw[f.name] for f in fields(SiteState) if f.name in raw})


def save(data_dir, name, st: SiteState):
    d = Path(data_dir) / name
    d.mkdir(parents=True, exist_ok=True)
    tmp = d / "state.json.tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump(asdict(st), f)
    os.replace(tmp, d / "state.json")


def reload(data_dir, name, st: SiteState):
    """Bring `st` up to date with state.json in place (another command may have written it meanwhile)."""
    if (Path(data_dir) / name / "state.json").exists():
        vars(st).update(vars(load(data_dir, name)))


@contextlib.contextmanager
def site_lock(data_dir, name, wait=0, *, sleep=time.sleep, clock=time.monotonic):
    """Hold data/<site>/lock for the block, so `up`, `redeploy` and the watch never work on a site at once.
    Yields True once held, or False if another process still holds it after `wait` seconds."""
    d = Path(data_dir) / name
    d.mkdir(parents=True, exist_ok=True)
    fd = os.open(d / "lock", os.O_RDWR | os.O_CREAT, 0o600)
    try:
        deadline, held, told = clock() + wait, False, False
        while True:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                held = True
                break
            except BlockingIOError:
                if clock() >= deadline:
                    break
                if not told:
                    log.info("%s: 監控或另一個指令正在處理這個站點，等它完成…", name)
                    told = True
                sleep(2)
        yield held
    finally:
        os.close(fd)  # closing the descriptor releases the lock


def _flag(data_dir, name) -> Path:
    return Path(data_dir) / "paused" / name


def is_paused(data_dir, name) -> bool:
    return _flag(data_dir, name).exists()


def set_paused(data_dir, name, paused: bool):
    p = _flag(data_dir, name)
    if paused:
        p.parent.mkdir(parents=True, exist_ok=True)
        p.touch()
    else:
        p.unlink(missing_ok=True)
