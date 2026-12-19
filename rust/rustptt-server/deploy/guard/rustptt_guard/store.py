"""Per-site state (state.json) and the pause flag."""
import json
import os
from dataclasses import asdict, dataclass, fields
from pathlib import Path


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
