"""Tencent COS (object storage) as a same-region cache for the big files a rebuild needs.

The link from the NAS to a mainland VPS runs at ~10-17 KB/s, but a CVM reads COS in its own region over the
intranet at ~65 MB/s, and the NAS writes to it over COS global acceleration at ~700 KB/s (all measured
2026-12-20). So a file goes NAS -> bucket once (seconds) and every deploy pulls it from the bucket. When the
accelerated upload fails, the file goes to the VPS the slow way and the VPS copies it into the bucket.

One private bucket per site. The VPS never holds a key: it gets a presigned URL for one object, valid for a
few minutes, over ssh stdin (never on a command line), and the URL never goes to a log. Objects are named by
their sha256, so a cached copy is either right or not there.
"""
import hashlib
import hmac
import logging
import re
import socket
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from xml.etree import ElementTree

from .cloud import CloudError
from .tencent import SECRET_ENV, _urlopen

log = logging.getLogger("rustptt_guard")
PREFIX = "rustptt-guard/"
URL_TTL = 900  # seconds a presigned URL stays valid: long enough for one curl, short enough to not matter
UPLOAD_S = 600  # one accelerated upload from the NAS; 15 MB took ~20 s
ACCEL = "cos.accelerate.myqcloud.com"
ACCEL_ON = b"<AccelerateConfiguration><Status>Enabled</Status><Type>COS</Type></AccelerateConfiguration>"


def _hmac_hex(key: str, msg: str) -> str:
    return hmac.new(key.encode(), msg.encode(), hashlib.sha1).hexdigest()


def sign(secret_id, secret_key, method, path, start: int, end: int) -> str:
    """COS signature v5 with no signed headers or parameters, as the q-... string (a query string, or the
    value of an Authorization header)."""
    key_time = f"{start};{end}"
    http = f"{method.lower()}\n{path}\n\n\n"
    to_sign = f"sha1\n{key_time}\n{hashlib.sha1(http.encode()).hexdigest()}\n"
    sig = _hmac_hex(_hmac_hex(secret_key, key_time), to_sign)
    return (f"q-sign-algorithm=sha1&q-ak={urllib.parse.quote(secret_id, safe='')}&q-sign-time={key_time}"
            f"&q-key-time={key_time}&q-header-list=&q-url-param-list=&q-signature={sig}")


def bucket_name(site, appid) -> str:
    """rustptt-<site>-<appid>: lower case letters, digits and '-', at most 50 characters with the appid."""
    stem = re.sub(r"[^a-z0-9-]+", "-", f"rustptt-{site}".lower()).strip("-")
    return f"{stem[:49 - len(str(appid))].rstrip('-')}-{appid}"


def object_key(digest, name) -> str:
    return f"{PREFIX}{digest}-{name}"


class Cache:
    def __init__(self, bucket, region, env, opener=_urlopen, clock=time.time):
        self.bucket, self.region, self.env, self.opener, self.clock = bucket, region, env, opener, clock
        self.host = f"{bucket}.cos.{region}.myqcloud.com"  # resolves to the intranet from a CVM in the region
        self.accel_host = f"{bucket}.{ACCEL}"  # global acceleration: how the NAS gets files in

    def _sign(self, method, path, ttl):
        now = int(self.clock())
        sid, skey = (self.env.get(k) for k in SECRET_ENV)
        return sign(sid, skey, method, path, now - 60, now + ttl)  # a minute of slack for clock skew

    def url(self, method, key, ttl=URL_TTL, host=None) -> str:
        path = "/" + key
        return f"https://{host or self.host}{urllib.parse.quote(path)}?{self._sign(method, path, ttl)}"

    def _call(self, method, path="/", query="", body=None, timeout=60, host=None):
        """(status, body) of a signed request; the query string is not part of the signature."""
        data = body if body is not None else (b"" if method == "PUT" else None)
        req = urllib.request.Request(f"https://{host or self.host}{urllib.parse.quote(path)}{query}", method=method,
                                     data=data, headers={"Authorization": self._sign(method, path, 300 + timeout)})
        try:
            return self.opener(req, timeout)
        except urllib.error.HTTPError as e:
            return e.code, b""
        except (urllib.error.URLError, socket.timeout, OSError) as e:
            raise CloudError("CosUnreachable", f"{self.bucket}: {type(e).__name__}") from None

    def _request(self, method, path="/", query="", body=None, timeout=60, host=None) -> int:
        return self._call(method, path, query, body, timeout, host)[0]

    def ensure(self) -> None:
        """The bucket exists, is ours (created private if missing) and takes accelerated uploads."""
        status = self._request("HEAD")
        if status == 404:  # also seen for a while right after the bucket was made
            status = self._request("PUT")
            if status == 200:
                log.info("cache: created bucket %s", self.bucket)
            elif status == 409:  # already there: bucket names carry our appid, so it is ours
                status = 200
        if status != 200:
            raise CloudError("CosBucket", f"{self.bucket}: HTTP {status}")
        status = self._request("PUT", query="?accelerate", body=ACCEL_ON)
        if status != 200:  # uploads from the NAS then fail over to the slow way; pulls still work
            log.warning("cache: could not turn on global acceleration for %s: HTTP %s", self.bucket, status)

    def has(self, key) -> bool:
        return self._request("HEAD", "/" + key) == 200

    def keys(self) -> list:
        """Every object under PREFIX (the cache holds a handful, far below one 1000-key page)."""
        status, body = self._call("GET", query="?" + urllib.parse.urlencode({"prefix": PREFIX, "max-keys": "1000"}))
        if status != 200:
            raise CloudError("CosList", f"{self.bucket}: HTTP {status}")
        root = ElementTree.fromstring(body)
        ns = root.tag[:root.tag.index("}") + 1] if root.tag.startswith("{") else ""
        return [k.text for k in root.iter(f"{ns}Key") if k.text and k.text.startswith(PREFIX)]

    def prune(self, keep) -> list:
        """Delete every cached object not in `keep`, so files do not pile up release after release. Returns the
        keys deleted. Nothing is deleted when `keep` is empty: that would mean the caller lost track."""
        keep = set(keep)
        if not keep:
            return []
        gone = [k for k in self.keys() if k not in keep]
        for k in gone:
            status = self._request("DELETE", "/" + k)
            if status not in (200, 204):
                raise CloudError("CosDelete", f"{k}: HTTP {status}")
        if gone:
            log.info("cache: removed %d old file(s) from %s", len(gone), self.bucket)
        return gone

    def upload(self, key, local) -> None:
        """NAS -> bucket over global acceleration (~700 KB/s against ~11 KB/s plain, 2026-12-20)."""
        data = Path(local).read_bytes()
        status = self._request("PUT", "/" + key, body=data, timeout=UPLOAD_S, host=self.accel_host)
        if status != 200:
            raise CloudError("CosUpload", f"{Path(local).name}: HTTP {status}")


def for_site(cloud, cfg, opener=_urlopen):
    """The site's cache, the bucket made if needed; None when it cannot be had: a cache failure never blocks
    a deploy, the slow path still works."""
    try:
        appid = cloud.call("cam", "GetUserAppId")["AppId"]
        cache = Cache(bucket_name(cfg.name, appid), cfg.region, cloud.env, opener=opener, clock=cloud.clock)
        cache.ensure()
        return cache
    except Exception as e:  # noqa: BLE001 -- see above
        log.warning("%s: no COS cache, files go over the slow link: %s: %s", cfg.name, type(e).__name__, e)
        return None
