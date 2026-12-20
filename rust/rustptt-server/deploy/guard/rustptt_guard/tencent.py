"""Tencent Cloud API v3 client: TC3-HMAC-SHA256 over urllib, standard library only.

Credentials travel only in the environment (TENCENTCLOUD_SECRET_ID / TENCENTCLOUD_SECRET_KEY). The secret key is
only ever an HMAC key; the id goes in the Authorization header. Both are scrubbed from any error text.
"""
import datetime
import hashlib
import hmac
import json
import socket
import time
import urllib.error
import urllib.request

from .cloud import AuthError, CloudError, NoStock, NotFound, Throttled, Transient
from .config import ConfigError

VERSIONS = {"cvm": "2017-03-12", "vpc": "2017-03-12", "cam": "2019-01-16"}
_CT = "application/json; charset=utf-8"
_SIGNED = "content-type;host;x-tc-action"
SECRET_ENV = ("TENCENTCLOUD_SECRET_ID", "TENCENTCLOUD_SECRET_KEY")


def _h(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _mac(key: bytes, msg: str) -> bytes:
    return hmac.new(key, msg.encode(), hashlib.sha256).digest()


def authorization(secret_id, secret_key, service, host, action, payload: bytes, timestamp: int) -> str:
    date = datetime.datetime.fromtimestamp(timestamp, datetime.timezone.utc).strftime("%Y-%m-%d")
    canonical = (f"POST\n/\n\ncontent-type:{_CT}\nhost:{host}\nx-tc-action:{action.lower()}\n\n"
                 f"{_SIGNED}\n{_h(payload)}")
    scope = f"{date}/{service}/tc3_request"
    to_sign = f"TC3-HMAC-SHA256\n{timestamp}\n{scope}\n{_h(canonical.encode())}"
    key = _mac(_mac(_mac(("TC3" + secret_key).encode(), date), service), "tc3_request")
    sig = hmac.new(key, to_sign.encode(), hashlib.sha256).hexdigest()
    return f"TC3-HMAC-SHA256 Credential={secret_id}/{scope}, SignedHeaders={_SIGNED}, Signature={sig}"


def classify(code, message) -> CloudError:
    if code.startswith(("AuthFailure", "UnauthorizedOperation")):
        return AuthError(code, message)
    if code.startswith("RequestLimitExceeded"):
        return Throttled(code, message)
    if code.startswith(("InternalError", "ServiceUnavailable")):
        return Transient(code, message)
    if code.startswith(("ResourceInsufficient", "ResourcesSoldOut")):
        return NoStock(code, message)
    if code.endswith("NotFound"):
        return NotFound(code, message)
    return CloudError(code, message)


def _urlopen(req, timeout):
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return r.status, r.read()


class Tencent:
    label = "騰訊雲"

    def __init__(self, region, env, opener=_urlopen, clock=time.time):
        self.region, self.env, self.opener, self.clock = region, env, opener, clock

    def _scrub(self, text):
        for k in SECRET_ENV:
            v = self.env.get(k)
            if v:
                text = text.replace(v, "***")
        return text

    def call(self, service, action, **params) -> dict:
        sid, skey = (self.env.get(k) for k in SECRET_ENV)
        if not sid or not skey:
            raise ConfigError("TENCENTCLOUD_SECRET_ID / TENCENTCLOUD_SECRET_KEY not set")
        host = f"{service}.tencentcloudapi.com"
        payload = json.dumps(params).encode()
        ts = int(self.clock())
        req = urllib.request.Request(f"https://{host}/", data=payload, method="POST", headers={
            "Authorization": authorization(sid, skey, service, host, action, payload, ts),
            "Content-Type": _CT, "Host": host, "X-TC-Action": action, "X-TC-Timestamp": str(ts),
            "X-TC-Version": VERSIONS[service], "X-TC-Region": self.region})
        try:
            status, body = self.opener(req, 60)
        except urllib.error.HTTPError as e:  # the API answers errors with 200, but a proxy or gateway may not
            try:
                status, body = e.code, e.read() or b""
            except Exception:
                status, body = e.code, b""
        except (urllib.error.URLError, socket.timeout, OSError) as e:
            raise Transient(type(e).__name__, f"{service} {action}") from None
        try:
            resp = json.loads(body)["Response"]
        except (ValueError, KeyError, TypeError):
            raise Transient("NonJson", f"{service} {action}: HTTP {status}") from None
        e = resp.get("Error")
        if e:
            raise classify(str(e.get("Code", "Unknown")), self._scrub(str(e.get("Message", ""))[:200]))
        return resp
