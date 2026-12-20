import json
import socket
import unittest
import urllib.error

from rustptt_guard import tencent
from rustptt_guard.cloud import AuthError, CloudError, NoStock, NotFound, Throttled, Transient
from rustptt_guard.config import ConfigError

ENV = {"TENCENTCLOUD_SECRET_ID": "AKIDtestid123", "TENCENTCLOUD_SECRET_KEY": "testsecretKEY456"}


class Opener:
    """Records the request; answers with a canned (status, body) or raises."""
    def __init__(self, body=None, status=200, exc=None):
        self.body, self.status, self.exc, self.reqs = body, status, exc, []

    def __call__(self, req, timeout):
        self.reqs.append(req)
        if self.exc:
            raise self.exc
        body = self.body if isinstance(self.body, (bytes, str)) else json.dumps(self.body)
        return self.status, body.encode() if isinstance(body, str) else body


def ok(**resp):
    return {"Response": {"RequestId": "r-1", **resp}}


def err(code, msg="m"):
    return {"Response": {"RequestId": "r-1", "Error": {"Code": code, "Message": msg}}}


class SignTest(unittest.TestCase):
    def test_signature_is_stable_for_fixed_input(self):
        auth = tencent.authorization("AKIDx", "skey", "cvm", "cvm.tencentcloudapi.com", "DescribeInstances",
                                     b'{"Limit": 1}', 1700000000)
        self.assertTrue(auth.startswith("TC3-HMAC-SHA256 Credential=AKIDx/2023-11-14/cvm/tc3_request, "
                                        "SignedHeaders=content-type;host;x-tc-action, Signature="))
        sig = auth.rsplit("Signature=", 1)[1]
        self.assertRegex(sig, r"^[0-9a-f]{64}$")
        # same input, same signature; any change of key, payload or action changes it
        self.assertEqual(auth, tencent.authorization("AKIDx", "skey", "cvm", "cvm.tencentcloudapi.com",
                                                     "DescribeInstances", b'{"Limit": 1}', 1700000000))
        for other in (("AKIDx", "skey2", "DescribeInstances", b'{"Limit": 1}'),
                      ("AKIDx", "skey", "RunInstances", b'{"Limit": 1}'),
                      ("AKIDx", "skey", "DescribeInstances", b'{"Limit": 2}')):
            a = tencent.authorization(other[0], other[1], "cvm", "cvm.tencentcloudapi.com", other[2], other[3],
                                      1700000000)
            self.assertNotEqual(sig, a.rsplit("Signature=", 1)[1])

    def test_signature_matches_spec_steps(self):
        # independent re-derivation of the documented TC3 steps
        import hashlib, hmac
        payload, ts, date = b"{}", 1700000000, "2023-11-14"
        h = lambda b: hashlib.sha256(b).hexdigest()
        creq = ("POST\n/\n\ncontent-type:application/json; charset=utf-8\nhost:vpc.tencentcloudapi.com\n"
                "x-tc-action:describevpcs\n\ncontent-type;host;x-tc-action\n" + h(payload))
        sts = f"TC3-HMAC-SHA256\n{ts}\n{date}/vpc/tc3_request\n{h(creq.encode())}"
        k = hmac.new(b"TC3sk", date.encode(), hashlib.sha256).digest()
        k = hmac.new(k, b"vpc", hashlib.sha256).digest()
        k = hmac.new(k, b"tc3_request", hashlib.sha256).digest()
        want = hmac.new(k, sts.encode(), hashlib.sha256).hexdigest()
        auth = tencent.authorization("id", "sk", "vpc", "vpc.tencentcloudapi.com", "DescribeVpcs", payload, ts)
        self.assertTrue(auth.endswith("Signature=" + want))


class CallTest(unittest.TestCase):
    def api(self, opener, env=ENV):
        return tencent.Tencent("ap-beijing", env, opener=opener, clock=lambda: 1700000000)

    def test_request_shape_and_response(self):
        o = Opener(ok(TotalCount=0, InstanceSet=[]))
        r = self.api(o).call("cvm", "DescribeInstances", Limit=100, Filters=[{"Name": "tag:a", "Values": ["b"]}])
        self.assertEqual(r["InstanceSet"], [])
        req = o.reqs[0]
        self.assertEqual(req.full_url, "https://cvm.tencentcloudapi.com/")
        self.assertEqual(req.get_method(), "POST")
        h = {k.lower(): v for k, v in req.header_items()}
        self.assertEqual(h["x-tc-action"], "DescribeInstances")
        self.assertEqual(h["x-tc-version"], "2017-03-12")
        self.assertEqual(h["x-tc-region"], "ap-beijing")
        self.assertEqual(h["x-tc-timestamp"], "1700000000")
        self.assertIn("Credential=AKIDtestid123/", h["authorization"])
        self.assertNotIn("testsecretKEY456", json.dumps(h))
        self.assertEqual(json.loads(req.data), {"Limit": 100, "Filters": [{"Name": "tag:a", "Values": ["b"]}]})

    def test_missing_credentials(self):
        with self.assertRaises(ConfigError):
            self.api(Opener(ok()), env={}).call("cvm", "DescribeInstances")

    def test_error_classes(self):
        cases = {"AuthFailure.SignatureFailure": AuthError, "UnauthorizedOperation": AuthError,
                 "RequestLimitExceeded": Throttled, "InternalError": Transient,
                 "ResourceInsufficient.SpecifiedInstanceType": NoStock, "ResourcesSoldOut.EipInsufficient": NoStock,
                 "InvalidInstanceId.NotFound": NotFound, "ResourceNotFound": NotFound,
                 "InvalidParameterValue": CloudError}
        for code, cls in cases.items():
            with self.assertRaises(cls) as cm:
                self.api(Opener(err(code))).call("cvm", "X")
            self.assertIs(type(cm.exception), cls, code)
            self.assertEqual(cm.exception.code, code)

    def test_transport_failures_are_transient(self):
        for exc in (urllib.error.URLError("down"), socket.timeout("slow"), OSError("reset")):
            with self.assertRaises(Transient):
                self.api(Opener(exc=exc)).call("cvm", "X")
        with self.assertRaises(Transient):
            self.api(Opener(body=b"<html>bad gateway</html>", status=502)).call("cvm", "X")

    def test_http_error_with_json_body_is_classified(self):
        body = json.dumps(err("AuthFailure.SecretIdNotFound")).encode()
        e = urllib.error.HTTPError("https://cvm.tencentcloudapi.com/", 401, "x", {}, None)
        e.read = lambda: body
        with self.assertRaises(AuthError):
            self.api(Opener(exc=e)).call("cvm", "X")

    def test_secrets_are_scrubbed_from_errors(self):
        o = Opener(err("InvalidParameter", "bad key AKIDtestid123 / testsecretKEY456"))
        with self.assertRaises(CloudError) as cm:
            self.api(o).call("cvm", "X")
        self.assertNotIn("AKIDtestid123", str(cm.exception))
        self.assertNotIn("testsecretKEY456", str(cm.exception))


if __name__ == "__main__":
    unittest.main()
