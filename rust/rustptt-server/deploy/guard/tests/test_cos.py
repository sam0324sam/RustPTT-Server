import types
import unittest
import urllib.error
import urllib.parse

from rustptt_guard import cos, providers
from rustptt_guard.cloud import CloudError

ENV = {"TENCENTCLOUD_SECRET_ID": "AKIDexample", "TENCENTCLOUD_SECRET_KEY": "very-secret-key"}


class Opener:
    """Answers COS requests with the given status per method, and records them."""
    def __init__(self, **status):
        self.status, self.seen = status, []

    def __call__(self, req, timeout):
        self.seen.append((req.get_method(), req.full_url, dict(req.header_items())))
        code = self.status.get(req.get_method(), 200)
        if code >= 400:
            raise urllib.error.HTTPError(req.full_url, code, "x", {}, None)
        return code, b""


def cache(opener):
    return cos.Cache("rustptt-beijing-1250000000", "ap-beijing", ENV, opener=opener, clock=lambda: 1_700_000_000)


class CosTest(unittest.TestCase):
    def test_bucket_name_is_valid_and_carries_the_appid(self):
        self.assertEqual(cos.bucket_name("beijing", 1250000000), "rustptt-beijing-1250000000")
        self.assertEqual(cos.bucket_name("My_Site", 1), "rustptt-my-site-1")
        long = cos.bucket_name("x" * 80, 1250000000)
        self.assertLessEqual(len(long), 50)
        self.assertTrue(long.endswith("-1250000000"))

    def test_signature_is_deterministic_and_covers_method_and_path(self):
        a = cos.sign("id", "key", "GET", "/k", 1, 2)
        self.assertEqual(a, cos.sign("id", "key", "GET", "/k", 1, 2))
        self.assertNotEqual(a, cos.sign("id", "key", "PUT", "/k", 1, 2))
        self.assertNotEqual(a, cos.sign("id", "key", "GET", "/other", 1, 2))
        self.assertNotIn("key", a.replace("q-key-time", ""))  # the secret key never goes out

    def test_presigned_url_names_the_object_and_expires(self):
        u = urllib.parse.urlparse(cache(Opener()).url("GET", "rustptt-guard/abc-b.tar.gz"))
        self.assertEqual(u.netloc, "rustptt-beijing-1250000000.cos.ap-beijing.myqcloud.com")
        self.assertEqual(u.path, "/rustptt-guard/abc-b.tar.gz")
        q = urllib.parse.parse_qs(u.query)
        start, end = map(int, q["q-sign-time"][0].split(";"))
        self.assertEqual(end - start, 60 + cos.URL_TTL)
        self.assertNotIn("very-secret-key", u.query)

    def test_existing_bucket_is_left_alone(self):
        o = Opener(HEAD=200)
        cache(o).ensure()
        self.assertEqual([m for m, _, _ in o.seen], ["HEAD", "PUT"])  # acceleration on

    def test_missing_bucket_is_created(self):
        o = Opener(HEAD=404, PUT=200)
        cache(o).ensure()
        self.assertEqual([m for m, _, _ in o.seen], ["HEAD", "PUT", "PUT"])
        self.assertTrue(o.seen[2][1].endswith("/?accelerate"))

    def test_bucket_made_a_moment_ago_counts(self):  # HEAD can say 404 for a while, then PUT says 409
        cache(Opener(HEAD=404, PUT=409)).ensure()

    def test_forbidden_bucket_is_an_error(self):
        with self.assertRaises(CloudError):
            cache(Opener(HEAD=403)).ensure()

    def test_no_cache_when_it_cannot_be_had(self):
        class Cloud:
            env, clock = ENV, staticmethod(lambda: 1.0)

            def call(self, service, action, **params):
                raise CloudError("AuthFailure", "nope")
        cfg = types.SimpleNamespace(name="beijing", region="ap-beijing", provider="tencent")
        self.assertIsNone(cos.for_site(Cloud(), cfg))

    def test_an_aliyun_site_gets_an_oss_cache_or_none(self):
        cfg = types.SimpleNamespace(name="tokyo", region="ap-northeast-1", provider="aliyun")
        self.assertIsNone(providers.cache(cfg, object()))  # its cloud cannot even be asked: no cache, no crash

    def test_for_site_makes_the_bucket(self):
        class Cloud:
            env, clock = ENV, staticmethod(lambda: 1.0)

            def call(self, service, action, **params):
                assert (service, action) == ("cam", "GetUserAppId")
                return {"AppId": 1250000000}
        o = Opener(HEAD=404, PUT=200)
        cfg = types.SimpleNamespace(name="beijing", region="ap-beijing", provider="tencent")
        c = cos.for_site(Cloud(), cfg, opener=o)
        self.assertEqual(c.bucket, "rustptt-beijing-1250000000")
        self.assertEqual([m for m, _, _ in o.seen], ["HEAD", "PUT", "PUT"])

    def test_prune_keeps_only_what_is_asked_for(self):
        listing = (b'<?xml version="1.0"?><ListBucketResult xmlns="http://www.qcloud.com/document/product/436/7751">'
                   b'<Contents><Key>rustptt-guard/aaa-rustptt-server-0.1.1-linux-x86_64.tar.gz</Key></Contents>'
                   b'<Contents><Key>rustptt-guard/bbb-rustptt-server-0.1.2-linux-x86_64.tar.gz</Key></Contents>'
                   b'<Contents><Key>rustptt-guard/ccc-latest.apk</Key></Contents>'
                   b'<Contents><Key>rustptt-guard/ddd-latest.apk</Key></Contents></ListBucketResult>')
        seen = []

        def opener(req, timeout):
            seen.append((req.get_method(), urllib.parse.urlparse(req.full_url).path))
            return (200, listing) if req.get_method() == "GET" else (204, b"")
        gone = cache(opener).prune({"rustptt-guard/bbb-rustptt-server-0.1.2-linux-x86_64.tar.gz",
                                    "rustptt-guard/ddd-latest.apk"})
        self.assertEqual(gone, ["rustptt-guard/aaa-rustptt-server-0.1.1-linux-x86_64.tar.gz",
                                "rustptt-guard/ccc-latest.apk"])
        self.assertEqual([m for m, _ in seen], ["GET", "DELETE", "DELETE"])

    def test_prune_with_nothing_to_keep_deletes_nothing(self):
        o = Opener()
        self.assertEqual(cache(o).prune(set()), [])
        self.assertEqual(o.seen, [])

    def test_upload_goes_over_acceleration_and_has_looks_at_the_object(self):
        o = Opener(HEAD=404, PUT=200)
        c = cache(o)
        self.assertFalse(c.has("rustptt-guard/abc-b"))
        import tempfile, os
        with tempfile.NamedTemporaryFile(delete=False) as f:
            f.write(b"data")
        self.addCleanup(os.unlink, f.name)
        c.upload("rustptt-guard/abc-b", f.name)
        method, url, headers = o.seen[-1]
        self.assertEqual(method, "PUT")
        self.assertTrue(url.startswith("https://rustptt-beijing-1250000000.cos.accelerate.myqcloud.com/rustptt-guard/abc-b"))
        self.assertNotIn("very-secret-key", headers["Authorization"])
        with self.assertRaises(CloudError):
            cache(Opener(PUT=403)).upload("k", f.name)


if __name__ == "__main__":
    unittest.main()
