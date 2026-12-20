"""Thin wrapper over the `aliyun` CLI. Credentials travel only in the environment."""
import json
import re
import subprocess

from .config import ConfigError


class CloudError(Exception):
    def __init__(self, code, message=""):
        super().__init__(f"{code}: {message}" if message else str(code))
        self.code = code
        self.message = message


class AuthError(CloudError): pass
class Throttled(CloudError): pass
class Transient(CloudError): pass
class NoStock(CloudError): pass
class NotFound(CloudError): pass


_CODE = re.compile(r'"?(?:ErrorCode|Code)"?\s*[:=]\s*"?([A-Za-z][\w.\-]*)')
_NOSTOCK = {"Zone.NotOnSale", "InvalidInstanceType.ValueNotSupported", "InvalidResourceType.NotSupported"}
_SECRET_ENV = ("ALIBABA_CLOUD_ACCESS_KEY_ID", "ALIBABA_CLOUD_ACCESS_KEY_SECRET")


def classify(returncode, stdout, stderr):
    """Return None for success, else the CloudError subclass instance for the failure."""
    if returncode == 0:
        try:
            json.loads(stdout)
            return None
        except ValueError:
            return Transient("NonJson", (stdout or "")[:200])
    text = f"{stdout}\n{stderr}"
    m = _CODE.search(text)
    if not m:
        return Transient("NoCode", text.strip()[-200:])
    code, msg = m.group(1), text.strip()[-200:]
    if code.startswith(("InvalidAccessKeyId", "SignatureDoesNotMatch", "Forbidden", "NoPermission")):
        return AuthError(code, msg)
    if code.startswith("Throttling"):
        return Throttled(code, msg)
    # server-side failures (5xx): the request may still have been carried out, so it proves nothing either way.
    # The CLI's error text has no HTTP status, so they are recognised by code.
    if code.startswith(("InternalError", "ServiceUnavailable")) or code in ("SystemBusy", "UnknownError"):
        return Transient(code, msg)
    if "NoStock" in code or code in _NOSTOCK:
        return NoStock(code, msg)
    if code.endswith(".NotFound"):
        return NotFound(code, msg)
    return CloudError(code, msg)


def cloud_env(environ) -> dict:
    """The aliyun CLI only needs its own credentials, not the server password or the Telegram token."""
    return {k: v for k, v in environ.items() if k != "RUSTPTT_SERVER_PASSWORD" and not k.startswith("TELEGRAM_")}


class Aliyun:
    label = "阿里雲"

    def __init__(self, region, env, runner=subprocess.run, binary="aliyun"):
        self.region, self.env, self.runner, self.binary = region, env, runner, binary

    def _scrub(self, text):
        for k in _SECRET_ENV:
            v = self.env.get(k)
            if v:
                text = text.replace(v, "***")
        return text

    # aliyun CLI 3.x refuses to run without --region ("region can't be empty") when there is no profile;
    # --RegionId is the API parameter itself. Both carry the site region.
    # files={"Param": path}: the CLI reads that parameter's value from the file (`--Param-FILE path`), which
    # keeps a secret value off the command line, where any process on the host could read it.
    def call(self, product, action, files=None, **params):
        argv = [self.binary, product, action, "--region", self.region, "--RegionId", self.region]
        for k, v in params.items():
            argv += [f"--{k}", str(v).lower() if isinstance(v, bool) else str(v)]
        for k, path in (files or {}).items():
            argv += [f"--{k}-FILE", str(path)]
        try:
            r = self.runner(argv, capture_output=True, text=True, timeout=60, env=self.env)
        except FileNotFoundError:
            raise ConfigError(f"aliyun CLI not found: {self.binary}") from None
        except (subprocess.TimeoutExpired, OSError) as e:
            raise Transient(type(e).__name__, f"{product} {action}") from None
        # scrub before classify() truncates, so a secret cut in half cannot leave a fragment
        err = classify(r.returncode, self._scrub(r.stdout or ""), self._scrub(r.stderr or ""))
        if err:
            err.message = self._scrub(err.message)
            err.args = (self._scrub(str(err)),)
            raise err
        return json.loads(r.stdout)
