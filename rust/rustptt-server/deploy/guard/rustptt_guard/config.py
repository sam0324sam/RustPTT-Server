"""Site config (INI) and secrets (environment)."""
import configparser
from dataclasses import dataclass, field
from pathlib import Path


class ConfigError(Exception):
    pass


@dataclass
class SiteConfig:
    name: str
    region: str
    zone: str
    server_version: str
    spot_types: list = field(default_factory=lambda: "ecs.t5-lc2m1.nano ecs.t6-c4m1.large ecs.t5-lc1m1.small".split())
    payg_types: list = field(default_factory=lambda: "ecs.t5-lc2m1.nano ecs.t5-lc1m1.small".split())
    image_id: str | None = None
    image_name_pattern: str = "debian_13_*x64*"
    system_disk_gb: int = 20
    disk_category: str = "cloud_efficiency"
    eip_bandwidth_mbps: int = 5
    port: int = 64738
    ssh_user: str = "root"
    arch: str = "x86_64"
    authorized_keys: list = field(default_factory=list)
    ota_keys: list = field(default_factory=list)


_LISTS = ("spot_types", "payg_types")
_INTS = ("system_disk_gb", "eip_bandwidth_mbps", "port")
_STRS = ("image_id", "image_name_pattern", "disk_category", "ssh_user", "arch")


def _keys(path: Path) -> list:
    if not path.exists():
        return []
    return [ln.strip() for ln in path.read_text().splitlines() if ln.strip() and not ln.startswith("#")]


def load_site(config_dir: Path, name: str) -> SiteConfig:
    config_dir = Path(config_dir)
    path = config_dir / f"{name}.conf"
    cp = configparser.ConfigParser()
    if not cp.read(path) or not cp.has_section("site"):
        raise ConfigError(f"missing or invalid site config: {path}")
    sec = cp["site"]
    for req in ("region", "zone", "server_version"):
        if not sec.get(req):
            raise ConfigError(f"{path}: missing '{req}'")
    kw = {k: sec[k].split() for k in _LISTS if k in sec}
    try:
        kw.update({k: int(sec[k]) for k in _INTS if k in sec})
    except ValueError as e:
        raise ConfigError(f"{path}: {e}") from None
    kw.update({k: sec[k] for k in _STRS if k in sec})
    return SiteConfig(name=name, region=sec["region"], zone=sec["zone"], server_version=sec["server_version"],
                      authorized_keys=_keys(config_dir / f"{name}.authorized_keys"),
                      ota_keys=_keys(config_dir / f"{name}.ota_keys"), **kw)


@dataclass
class Secrets:
    access_key_id: str
    access_key_secret: str
    server_password: str = ""
    telegram_token: str = ""
    telegram_chat_id: str = ""

    def __repr__(self):
        return "Secrets(***)"

    __str__ = __repr__


def load_secrets(env) -> Secrets:
    kid = env.get("ALIBABA_CLOUD_ACCESS_KEY_ID")
    sec = env.get("ALIBABA_CLOUD_ACCESS_KEY_SECRET")
    if not kid or not sec:
        raise ConfigError("ALIBABA_CLOUD_ACCESS_KEY_ID / ALIBABA_CLOUD_ACCESS_KEY_SECRET not set")
    return Secrets(kid, sec, env.get("RUSTPTT_SERVER_PASSWORD", ""),
                   env.get("TELEGRAM_BOT_TOKEN", ""), env.get("TELEGRAM_CHAT_ID", ""))
