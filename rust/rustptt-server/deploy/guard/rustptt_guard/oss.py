"""Aliyun OSS as a same-region cache for the big files a rebuild needs (the Aliyun twin of cos.py).

The link from the NAS to a Zhangjiakou VPS ran at ~110-235 KB/s (2026-12-20), so the 14.6 MB server bundle
alone took 62-131 s of a rebuild. An ECS reads OSS in its own region over the intranet endpoint for free and
fast, so the NAS puts each file into the bucket once, ahead of time, and every rebuild pulls it from there.

One private bucket per site. The VPS never holds a key: it gets a presigned URL for one object, valid for a
few minutes, over ssh stdin (never on a command line), and the URL never goes to a log. Objects are named by
their sha256, so a cached copy is either right or not there. Requests are signed with OSS signature V4
(OSS4-HMAC-SHA256); new accounts cannot use V1.
"""
import datetime
import hashlib
import hmac
import logging
import socket
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from xml.etree import ElementTree

from .cloud import CloudError
from .cos import PREFIX, URL_TTL, bucket_name, object_key  # noqa: F401 -- same naming as the COS cache

log = logging.getLogger("rustptt_guard")
UPLOAD_S = 900  # one upload from the NAS over the border link; 15 MB took 62-131 s over ssh
SECRET_ENV = ("ALIBABA_CLOUD_ACCESS_KEY_ID", "ALIBABA_CLOUD_ACCESS_KEY_SECRET")
ALGO = "OSS4-HMAC-SHA256"
UNSIGNED = "UNSIGNED-PAYLOAD"


def _urlopen(req, timeout):
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return r.status, r.read()


def _q(s: str, safe="-_.~") -> str:
    return urllib.parse.quote(s, safe=safe)


def _hmac(key: bytes, msg: str) -> bytes:
    return hmac.new(key, msg.encode(), hashlib.sha256).digest()


def signing_key(secret: str, day: str, region: str) -> bytes:
    k = _hmac(("aliyun_v4" + secret).encode(), day)
    k = _hmac(k, region)
    k = _hmac(k, "oss")
    return _hmac(k, "aliyun_v4_request")


def canonical_request(method, bucket, key, query: dict, headers: dict) -> str:
    """VERB, URI (/bucket/key), sorted encoded query, signed headers (x-oss-*, content-type, content-md5),
    no additional headers, payload hash."""
    uri = "/" + (f"{bucket}/" if bucket else "") + _q(key, safe="-_.~/")
    cq = "&".join(f"{_q(k)}={_q(v)}" if v != "" else _q(k) for k, v in sorted(query.items()))
    signed = {k.lower(): str(v).strip() for k, v in headers.items()
              if k.lower().startswith("x-oss-") or k.lower() in ("content-type", "content-md5")}
    ch = "".join(f"{k}:{signed[k]}\n" for k in sorted(signed))
    return f"{method}\n{uri}\n{cq}\n{ch}\n\n{UNSIGNED}"


def string_to_sign(stamp, scope, creq) -> str:
    return f"{ALGO}\n{stamp}\n{scope}\n{hashlib.sha256(creq.encode()).hexdigest()}"


class Cache:
    def __init__(self, bucket, region, env, opener=_urlopen, clock=time.time):
        self.bucket, self.region, self.env, self.opener, self.clock = bucket, region, env, opener, clock
        self.host = f"{bucket}.oss-{region}.aliyuncs.com"  # how the NAS reaches it
        self.internal_host = f"{bucket}.oss-{region}-internal.aliyuncs.com"  # how the VPS pulls, free of charge

    def _creds(self):
        return tuple(self.env.get(k) for k in SECRET_ENV)

    def _stamp(self):
        t = datetime.datetime.fromtimestamp(int(self.clock()), datetime.timezone.utc)
        return t.strftime("%Y%m%dT%H%M%SZ"), t.strftime("%Y%m%d")

    def url(self, method, key, ttl=URL_TTL, host=None) -> str:
        """A presigned URL for one object; by default on the intranet endpoint, for the VPS."""
        ak, sk = self._creds()
        stamp, day = self._stamp()
        scope = f"{day}/{self.region}/oss/aliyun_v4_request"
        query = {"x-oss-credential": f"{ak}/{scope}", "x-oss-date": stamp, "x-oss-expires": str(ttl),
                 "x-oss-signature-version": ALGO}
        creq = canonical_request(method, self.bucket, key, query, {})
        sig = hmac.new(signing_key(sk, day, self.region), string_to_sign(stamp, scope, creq).encode(),
                       hashlib.sha256).hexdigest()
        query["x-oss-signature"] = sig
        qs = "&".join(f"{_q(k)}={_q(v)}" for k, v in query.items())
        return f"https://{host or self.internal_host}/{_q(key, safe='-_.~/')}?{qs}"

    def _call(self, method, key="", query=None, body=None, timeout=60, headers=None):
        """(status, body) of a request signed in the Authorization header, on the public endpoint."""
        ak, sk = self._creds()
        stamp, day = self._stamp()
        scope = f"{day}/{self.region}/oss/aliyun_v4_request"
        query = query or {}
        data = body if body is not None else (b"" if method == "PUT" else None)
        hdrs = {"x-oss-content-sha256": UNSIGNED, "x-oss-date": stamp, **(headers or {})}
        if data is not None and not any(k.lower() == "content-type" for k in hdrs):
            hdrs["Content-Type"] = "application/octet-stream"  # else urllib adds an unsigned form type
        creq = canonical_request(method, self.bucket, key, query, hdrs)
        sig = hmac.new(signing_key(sk, day, self.region), string_to_sign(stamp, scope, creq).encode(),
                       hashlib.sha256).hexdigest()
        hdrs["Authorization"] = f"{ALGO} Credential={ak}/{scope},Signature={sig}"
        qs = "&".join(f"{_q(k)}={_q(v)}" if v != "" else _q(k) for k, v in sorted(query.items()))
        req = urllib.request.Request(f"https://{self.host}/{_q(key, safe='-_.~/')}" + (f"?{qs}" if qs else ""),
                                     method=method, data=data, headers=hdrs)
        try:
            return self.opener(req, timeout)
        except urllib.error.HTTPError as e:
            try:
                return e.code, e.read() or b""
            except Exception:  # noqa: BLE001
                return e.code, b""
        except (urllib.error.URLError, socket.timeout, OSError) as e:
            raise CloudError("OssUnreachable", f"{self.bucket}: {type(e).__name__}") from None

    def _request(self, method, key="", query=None, body=None, timeout=60) -> int:
        return self._call(method, key, query, body, timeout)[0]

    def ensure(self) -> None:
        """The bucket exists and is ours (created private if missing)."""
        status = self._request("HEAD")
        if status == 404:
            status = self._request("PUT")
            if status == 200:
                log.info("cache: created bucket %s", self.bucket)
            elif status == 409:  # already there: the name carries our account id, so it is ours
                status = 200
        if status != 200:
            raise CloudError("OssBucket", f"{self.bucket}: HTTP {status}")

    def has(self, key) -> bool:
        return self._request("HEAD", key) == 200

    def keys(self) -> list:
        """Every object under PREFIX (the cache holds a handful, far below one 1000-key page)."""
        status, body = self._call("GET", query={"list-type": "2", "prefix": PREFIX, "max-keys": "1000"})
        if status != 200:
            raise CloudError("OssList", f"{self.bucket}: HTTP {status}")
        root = ElementTree.fromstring(body)
        ns = root.tag[:root.tag.index("}") + 1] if root.tag.startswith("{") else ""
        return [k.text for k in root.iter(f"{ns}Key") if k.text and k.text.startswith(PREFIX)]

    def prune(self, keep) -> list:
        """Delete every cached object not in `keep`. Nothing is deleted when `keep` is empty: that would mean
        the caller lost track."""
        keep = set(keep)
        if not keep:
            return []
        gone = [k for k in self.keys() if k not in keep]
        for k in gone:
            status = self._request("DELETE", k)
            if status not in (200, 204):
                raise CloudError("OssDelete", f"{k}: HTTP {status}")
        if gone:
            log.info("cache: removed %d old file(s) from %s", len(gone), self.bucket)
        return gone

    def upload(self, key, local) -> None:
        """NAS -> bucket over the public endpoint; done ahead of a rebuild, so its speed does not count."""
        data = Path(local).read_bytes()
        status = self._request("PUT", key, body=data, timeout=UPLOAD_S)
        if status != 200:
            raise CloudError("OssUpload", f"{Path(local).name}: HTTP {status}")


def account_id(cloud) -> str:
    return str(cloud.call("sts", "GetCallerIdentity")["AccountId"])


def for_site(cloud, cfg, opener=_urlopen):
    """The site's cache, the bucket made if needed; None when it cannot be had (OSS not activated, no
    permission...): a cache failure never blocks a deploy, the slow path still works."""
    try:
        cache = Cache(bucket_name(cfg.name, account_id(cloud)), cfg.region, cloud.env, opener=opener)
        cache.ensure()
        return cache
    except Exception as e:  # noqa: BLE001 -- see above
        log.warning("%s: no OSS cache, files go over the slow link: %s: %s", cfg.name, type(e).__name__, e)
        return None
