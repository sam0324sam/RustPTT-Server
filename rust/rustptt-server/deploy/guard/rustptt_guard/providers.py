"""Which cloud a site runs on (`provider` in its config): the provision module, the API client, the name to show."""
from . import cos, oss, provision, provision_tencent
from .cloud import Aliyun
from .config import ConfigError
from .tencent import Tencent

_KEYS = {"aliyun": ("ALIBABA_CLOUD_ACCESS_KEY_ID", "ALIBABA_CLOUD_ACCESS_KEY_SECRET"),
         "tencent": ("TENCENTCLOUD_SECRET_ID", "TENCENTCLOUD_SECRET_KEY")}


def module(cfg):
    return provision_tencent if cfg.provider == "tencent" else provision


def label(cfg) -> str:
    return "騰訊雲" if cfg.provider == "tencent" else "阿里雲"


def client(cfg, env):
    """The API client for the site's cloud. Its keys must be in the environment: a site on a cloud without keys
    stops here, with a message that names them, instead of failing on every call."""
    missing = [k for k in _KEYS[cfg.provider] if not env.get(k)]
    if missing:
        raise ConfigError(f"{cfg.name} ({label(cfg)}): {' / '.join(missing)} not set")
    return (Tencent if cfg.provider == "tencent" else Aliyun)(cfg.region, env)


def cache(cfg, cloud):
    """The same-region file cache for deploys (cos.Cache on Tencent, oss.Cache on Aliyun), or None: a cache
    that cannot be had only means the slow path."""
    return (cos if cfg.provider == "tencent" else oss).for_site(cloud, cfg)
