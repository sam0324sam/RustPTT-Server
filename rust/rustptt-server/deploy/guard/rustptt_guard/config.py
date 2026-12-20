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
    provider: str = "aliyun"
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
    spot_max_price: str | None = None  # tencent only: the spot bid; unset means the type's pay-as-you-go price
    ota_source: str | None = None  # user@host of a server on the NAS's LAN whose APK this site follows


PROVIDERS = ("aliyun", "tencent")
# Tencent Cloud defaults (a value in the site config still wins). Beijing's smallest spot size is 2C2G;
# the types are tried in order, so one not sold in the zone just moves on to the next.
TENCENT_DEFAULTS = {
    # newer CPUs first (server-side denoise wants the cycles); all were on spot sale in ap-beijing-6/7 (2026-12-20)
    "spot_types": "SA5.MEDIUM2 S6.MEDIUM2 SA9.MEDIUM2 S5.MEDIUM2 SA2.MEDIUM2".split(),
    "payg_types": "SA5.MEDIUM2 S6.MEDIUM2 SA9.MEDIUM2 S5.MEDIUM2 SA2.MEDIUM2".split(),
    "image_name_pattern": "Debian 13.*",  # not Debian*13*: that also matches "Debian 9.13 64bit"
    "disk_category": "CLOUD_BSSD",
    "eip_bandwidth_mbps": 100,  # user's choice 2026-12-20: pay by traffic, so the cap only bounds a runaway bill
}


_LISTS = ("spot_types", "payg_types")
_INTS = ("system_disk_gb", "eip_bandwidth_mbps", "port")
_STRS = ("image_id", "image_name_pattern", "disk_category", "ssh_user", "arch", "spot_max_price", "ota_source")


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
    provider = sec.get("provider", "aliyun").strip()
    if provider not in PROVIDERS:
        raise ConfigError(f"{path}: provider must be one of {', '.join(PROVIDERS)}, not '{provider}'")
    kw = dict(TENCENT_DEFAULTS) if provider == "tencent" else {}
    kw.update({k: sec[k].split() for k in _LISTS if k in sec})
    try:
        kw.update({k: int(sec[k]) for k in _INTS if k in sec})
    except ValueError as e:
        raise ConfigError(f"{path}: {e}") from None
    kw.update({k: sec[k] for k in _STRS if k in sec})
    return SiteConfig(name=name, region=sec["region"], zone=sec["zone"], server_version=sec["server_version"],
                      provider=provider,
                      authorized_keys=_keys(config_dir / f"{name}.authorized_keys"),
                      ota_keys=_keys(config_dir / f"{name}.ota_keys"), **kw)


@dataclass
class Secrets:
    access_key_id: str = ""
    access_key_secret: str = ""
    server_password: str = ""
    telegram_token: str = ""
    telegram_chat_id: str = ""

    def __repr__(self):
        return "Secrets(***)"

    __str__ = __repr__


def load_secrets(env) -> Secrets:
    """Cloud keys are optional here: a NAS may run only Aliyun or only Tencent sites. Each cloud client checks its
    own keys on its first call and stops with a ConfigError if they are missing."""
    return Secrets(env.get("ALIBABA_CLOUD_ACCESS_KEY_ID", ""), env.get("ALIBABA_CLOUD_ACCESS_KEY_SECRET", ""), env.get("RUSTPTT_SERVER_PASSWORD", ""),
                   env.get("TELEGRAM_BOT_TOKEN", ""), env.get("TELEGRAM_CHAT_ID", ""))
