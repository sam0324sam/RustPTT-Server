import types
import unittest
import urllib.error
import urllib.parse

from rustptt_guard import oss
from rustptt_guard.cloud import CloudError

ENV = {"ALIBABA_CLOUD_ACCESS_KEY_ID": "LTAIexample", "ALIBABA_CLOUD_ACCESS_KEY_SECRET": "very-secret-key"}


class Opener:
    """Answers OSS requests with the given status per method (and a body for GET), and records them."""
    def __init__(self, body=b"", **status):
        self.status, self.body, self.seen = status, body, []

    def __call__(self, req, timeout):
        self.seen.append((req.get_method(), req.full_url, {k.lower(): v for k, v in req.header_items()}))
        code = self.status.get(req.get_method(), 200)
        if code >= 400:
            raise urllib.error.HTTPError(req.full_url, code, "x", {}, None)
        return code, self.body


def cache(opener):
    return oss.Cache("rustptt-zhangjiakou-1", "cn-zhangjiakou", ENV, opener=opener, clock=lambda: 1_700_000_000)


class OssTest(unittest.TestCase):
    def test_canonical_request_layout(self):
        creq = oss.canonical_request("PUT", "b", "rustptt-guard/a b", {"list-type": "2", "acl": ""},
                                     {"x-oss-date": "20231114T221320Z", "Content-Type": "application/octet-stream",
                                      "x-oss-content-sha256": "UNSIGNED-PAYLOAD", "Host": "ignored"})
        self.assertEqual(creq, "PUT\n/b/rustptt-guard/a%20b\nacl&list-type=2\n"
                               "content-type:application/octet-stream\nx-oss-content-sha256:UNSIGNED-PAYLOAD\n"
                               "x-oss-date:20231114T221320Z\n\n\nUNSIGNED-PAYLOAD")

    def test_signature_changes_with_method_and_key_and_hides_the_secret(self):
        o = Opener()
        c = cache(o)
        c.has("rustptt-guard/a")
        c.has("rustptt-guard/b")
        c._request("DELETE", "rustptt-guard/a")
        sigs = [h["authorization"] for _, _, h in o.seen]
        self.assertEqual(len(set(sigs)), 3)
        self.assertTrue(all(s.startswith("OSS4-HMAC-SHA256 Credential=LTAIexample/20231114/cn-zhangjiakou/oss/"
                                         "aliyun_v4_request,Signature=") for s in sigs))
        self.assertFalse(any("very-secret-key" in s for s in sigs))

    def test_a_put_signs_its_content_type(self):
        o = Opener()
        cache(o)._request("PUT", "k", body=b"x")
        self.assertEqual(o.seen[0][2]["content-type"], "application/octet-stream")

    def test_presigned_url_is_for_the_intranet_and_expires(self):
        u = urllib.parse.urlparse(cache(Opener()).url("GET", "rustptt-guard/abc-b.tar.gz"))
        self.assertEqual(u.netloc, "rustptt-zhangjiakou-1.oss-cn-zhangjiakou-internal.aliyuncs.com")
        self.assertEqual(u.path, "/rustptt-guard/abc-b.tar.gz")
        q = urllib.parse.parse_qs(u.query)
        self.assertEqual(q["x-oss-expires"], [str(oss.URL_TTL)])
        self.assertEqual(q["x-oss-signature-version"], ["OSS4-HMAC-SHA256"])
        self.assertEqual(len(q["x-oss-signature"][0]), 64)
        self.assertNotIn("very-secret-key", u.query)

    def test_missing_bucket_is_created_and_a_forbidden_one_is_an_error(self):
        o = Opener(HEAD=404, PUT=200)
        cache(o).ensure()
        self.assertEqual([m for m, _, _ in o.seen], ["HEAD", "PUT"])
        cache(Opener(HEAD=200)).ensure()
        with self.assertRaises(CloudError):
            cache(Opener(HEAD=404, PUT=403)).ensure()  # e.g. OSS not activated: UserDisable

    def test_the_nas_never_uploads_objects(self):
        self.assertFalse(oss.Cache.nas_upload)
        self.assertFalse(hasattr(oss.Cache, "upload"))

    def test_a_listing_url_signs_its_query(self):
        c = cache(Opener())
        u1 = urllib.parse.urlparse(c.url("GET", "", query={"list-type": "2", "prefix": "rustptt-guard/"}))
        u2 = urllib.parse.urlparse(c.url("GET", "", query={"list-type": "2", "prefix": "other/"}))
        self.assertEqual(u1.path, "/")
        q = urllib.parse.parse_qs(u1.query)
        self.assertEqual((q["list-type"], q["prefix"]), (["2"], ["rustptt-guard/"]))
        self.assertNotEqual(q["x-oss-signature"], urllib.parse.parse_qs(u2.query)["x-oss-signature"])

    def test_relayed_requests_run_on_the_server_and_keep_the_url_off_the_command_line(self):
        listing = ('<?xml version="1.0"?><ListBucketResult>'
                   '<Contents><Key>rustptt-guard/aaa-old.tar.gz</Key></Contents>'
                   '<Contents><Key>rustptt-guard/bbb-new.tar.gz</Key></Contents></ListBucketResult>')
        calls = []

        def run(argv, input, capture_output, text, timeout):
            calls.append((argv, input))
            cmd = argv[-1]
            if " -I " in cmd:
                out = "\n404"
            elif "-X GET" in cmd:
                out = listing + "\n200"
            else:
                out = "\n204"
            return types.SimpleNamespace(returncode=0, stdout=out, stderr="")
        o = Opener()
        c = cache(o).through(run, ["-i", "key"], "root@1.2.3.4")
        self.assertFalse(c.has("rustptt-guard/x"))
        self.assertEqual(c.prune(["rustptt-guard/bbb-new.tar.gz"]), ["rustptt-guard/aaa-old.tar.gz"])
        self.assertEqual(o.seen, [])  # nothing went over the public endpoint
        self.assertEqual([a[:4] for a, _ in calls], [["ssh", "-i", "key", "root@1.2.3.4"]] * 3)
        self.assertTrue(all("x-oss-signature" not in a[-1] and "internal.aliyuncs.com" in i for a, i in calls))
        self.assertIn("-X DELETE", calls[2][0][-1])
        self.assertIn("/rustptt-guard/aaa-old.tar.gz?", calls[2][1])

    def test_a_relay_failure_is_an_error(self):
        def run(argv, **kw):
            return types.SimpleNamespace(returncode=255, stdout="", stderr="ssh: connect")
        with self.assertRaises(CloudError):
            cache(Opener()).through(run, [], "root@h").has("k")

    def test_prune_keeps_only_what_is_asked_for(self):
        listing = (b'<?xml version="1.0"?><ListBucketResult xmlns="http://doc.oss-cn-hangzhou.aliyuncs.com">'
                   b'<Contents><Key>rustptt-guard/aaa-old.tar.gz</Key></Contents>'
                   b'<Contents><Key>rustptt-guard/bbb-new.tar.gz</Key></Contents></ListBucketResult>')
        o = Opener(body=listing, DELETE=204)
        gone = cache(o).prune(["rustptt-guard/bbb-new.tar.gz"])
        self.assertEqual(gone, ["rustptt-guard/aaa-old.tar.gz"])
        self.assertEqual([(m, urllib.parse.urlparse(u).path) for m, u, _ in o.seen if m == "DELETE"],
                         [("DELETE", "/rustptt-guard/aaa-old.tar.gz")])
        self.assertEqual(cache(Opener(body=listing)).prune([]), [])  # an empty keep list deletes nothing

    def test_for_site_names_the_bucket_by_account_and_survives_failure(self):
        class Cloud:
            env = ENV

            def __init__(self, fail=False):
                self.fail = fail

            def call(self, product, action, **params):
                if self.fail:
                    raise CloudError("InvalidAccessKeyId", "nope")
                assert (product, action) == ("sts", "GetCallerIdentity")
                return {"AccountId": "5500000000000000"}
        cfg = types.SimpleNamespace(name="zhangjiakou", region="cn-zhangjiakou", provider="aliyun")
        c = oss.for_site(Cloud(), cfg, opener=Opener(HEAD=200))
        self.assertEqual(c.bucket, "rustptt-zhangjiakou-5500000000000000")
        self.assertIsNone(oss.for_site(Cloud(fail=True), cfg))
        self.assertIsNone(oss.for_site(Cloud(), cfg, opener=Opener(HEAD=404, PUT=403)))


if __name__ == "__main__":
    unittest.main()
