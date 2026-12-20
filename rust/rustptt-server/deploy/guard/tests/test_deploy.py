import hashlib
import json
import socket
import subprocess
import tempfile
import threading
import types
import unittest
from pathlib import Path
from subprocess import CompletedProcess

from rustptt_guard import cli, cos, deploy, provision, store, watch
from rustptt_guard.cloud import CloudError
from rustptt_guard.config import SiteConfig, Secrets
from fake_aliyun import make_api

PW = "hunter2-PASSWORD"
NAME = "rustptt-server-1.0.0-linux-x86_64"
BUNDLE = b"not really a tarball"


def release(bundle=BUNDLE, digest=None):
    digest = digest or "sha256:" + hashlib.sha256(bundle).hexdigest()
    url = f"https://dl.example/{NAME}.tar.gz"
    meta = {"assets": [{"name": "other.zip", "digest": "sha256:00", "browser_download_url": "https://dl.example/o"},
                       {"name": NAME + ".tar.gz", "digest": digest, "browser_download_url": url}]}
    return {deploy.release_url("1.0.0"): json.dumps(meta).encode(), url: bundle}


class Runs:
    """A fake subprocess.run that records every call."""
    def __init__(self, rc=0, stderr="", only="install.sh"):
        self.calls, self.rc, self.stderr, self.only = [], rc, stderr, only

    def __call__(self, argv, **kw):
        self.calls.append((argv, kw))
        hit = self.only in " ".join(argv)
        return CompletedProcess(argv, self.rc if hit else 0, "", self.stderr if hit else "")


class DeployTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.cfg = SiteConfig(name="s1", region="cn-x", zone="cn-x-a", server_version="1.0.0",
                              spot_types=["t1"], payg_types=["t1"], ota_keys=["ssh-ed25519 AAAAci ci"])
        self.st = store.SiteState(eip_ip="203.0.113.5")
        (self.dir / "s1").mkdir()
        (self.dir / "s1" / "state-seed.json").write_text("{}")
        self.bundle = self.dir / f"{NAME}.tar.gz"
        self.bundle.write_bytes(BUNDLE)

    def install(self, run, **kw):
        kw.setdefault("import_seed", True)
        deploy.install(self.cfg, self.st, self.dir, self.bundle, PW, run=run, sleep=lambda s: None, **kw)

    def test_bundle_digest_mismatch_rejected(self):
        cache = self.dir / "cache"
        good = deploy.fetch_bundle("1.0.0", "x86_64", cache, http_get=release().__getitem__)
        self.assertEqual(good.read_bytes(), BUNDLE)
        cache2 = self.dir / "cache2"
        with self.assertRaises(deploy.DeployError):
            deploy.fetch_bundle("1.0.0", "x86_64", cache2, http_get=release(digest="sha256:" + "0" * 64).__getitem__)
        self.assertEqual(list(cache2.glob("*.tar.gz")), [])  # nothing bad is kept

    def test_only_the_configured_bundle_is_kept_on_the_nas(self):
        cache = self.dir / "cache"
        cache.mkdir()
        old = cache / "rustptt-server-0.9.0-linux-x86_64.tar.gz"
        old.write_bytes(b"old")
        deploy.fetch_bundle("1.0.0", "x86_64", cache, http_get=release().__getitem__)
        self.assertEqual([p.name for p in cache.iterdir()], [NAME + ".tar.gz"])

    def test_prune_cache_keeps_the_current_bundle_and_apk(self):
        site = self.dir / "s1"
        (site / "bundles").mkdir()
        (site / "bundles" / f"{NAME}.tar.gz").write_bytes(BUNDLE)
        (site / "ota").mkdir()
        apk = b"PK apk"
        (site / "ota" / "latest.json").write_text(json.dumps(
            {"version_code": 1, "version_name": "x", "size": len(apk), "sha256": hashlib.sha256(apk).hexdigest()}))

        class C:
            def prune(self, keep):
                self.keep = sorted(keep)
        c = C()
        deploy.prune_cache(c, self.cfg, self.dir)
        self.assertEqual(c.keep, sorted([cos.object_key(hashlib.sha256(BUNDLE).hexdigest(), f"{NAME}.tar.gz"),
                                         cos.object_key(hashlib.sha256(apk).hexdigest(), "latest.apk")]))
        deploy.prune_cache(None, self.cfg, self.dir)  # no cache: nothing to do

    def test_bundle_without_digest_rejected(self):
        with self.assertRaises(deploy.DeployError):
            deploy.fetch_bundle("1.0.0", "x86_64", self.dir / "c", http_get=release(digest="none").__getitem__)

    def test_strict_host_key_checking(self):
        run = Runs()
        self.install(run)
        self.assertGreaterEqual(len(run.calls), 4)
        known = str(self.dir / "s1" / "known_hosts")
        for argv, _ in run.calls:
            self.assertIn(argv[0], ("ssh", "scp"))
            self.assertIn("StrictHostKeyChecking=yes", argv)
            self.assertIn(f"UserKnownHostsFile={known}", argv)
            self.assertIn(str(self.dir / "s1" / "deploy_ed25519_key"), argv)

    def test_install_arguments(self):
        run = Runs()
        self.install(run)
        remote = [a for a, _ in run.calls if "install.sh" in " ".join(a)]
        self.assertEqual(len(remote), 1)
        text = " ".join(remote[0])
        self.assertNotIn("disk", text)
        self.assertNotIn("--format-new-disk", text)
        self.assertIn("sha256sum -c SHA256SUMS", text)
        self.assertIn(NAME, text)
        self.assertIn("--state", text)
        self.assertIn("--ota-key", text)
        run = Runs()
        self.install(run, import_seed=False)
        self.assertNotIn("--state", " ".join(a for c, _ in run.calls for a in c))

    def test_seed_removed_after_install(self):
        run = Runs()
        self.install(run)
        self.assertIn("rm -rf", " ".join(run.calls[-1][0]))

    def test_password_not_logged(self):
        run = Runs(rc=1, stderr=f"boom {PW} boom")
        with self.assertLogs("rustptt_guard", "DEBUG") as cm:
            with self.assertRaises(deploy.DeployError) as e:
                self.install(run)
        self.assertNotIn(PW, str(e.exception))
        self.assertNotIn(PW, "\n".join(cm.output))
        run = Runs()
        self.install(run)
        for argv, kw in run.calls:
            self.assertNotIn(PW, " ".join(argv))
        self.assertTrue(any(kw.get("input") and PW in kw["input"] for _, kw in run.calls))  # via stdin

    def test_ssh_never_ready_times_out(self):
        run = Runs(rc=255, only="true")
        with self.assertRaises(deploy.DeployError):
            self.install(run)

    def test_udp_ping(self):
        srv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        srv.bind(("127.0.0.1", 0))
        port = srv.getsockname()[1]
        mode = {"m": "ok"}

        def serve():
            while True:
                data, addr = srv.recvfrom(64)
                if data == b"stop":
                    return
                ident = data[4:12] if mode["m"] == "ok" else b"\xff" * 8
                if mode["m"] != "silent":
                    srv.sendto(data[:4] + ident + b"\0" * 12, addr)
        threading.Thread(target=serve, daemon=True).start()
        self.addCleanup(srv.close)
        self.addCleanup(lambda: socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(b"stop", ("127.0.0.1", port)))
        self.assertTrue(deploy.udp_ping("127.0.0.1", port, timeout=1))
        mode["m"] = "wrong"
        self.assertFalse(deploy.udp_ping("127.0.0.1", port, timeout=1))
        mode["m"] = "silent"
        self.assertFalse(deploy.udp_ping("127.0.0.1", port, timeout=0.3))


class SlowLink:
    """ssh to a server over a link that carries at most `per_try` bytes before the transfer is cut."""
    def __init__(self, per_try, corrupt=False):
        self.per_try, self.corrupt, self.file, self.sent = per_try, corrupt, b"", []
        self.bucket, self.curl_argv = {}, []

    def __call__(self, argv, **kw):
        import re
        import subprocess
        cmd = argv[-1]
        m = re.match(r"echo (\w+)' '", cmd)
        if m:
            return CompletedProcess(argv, 0 if hashlib.sha256(self.file).hexdigest() == m.group(1) else 1, "", "")
        if "stat -c %s" in cmd:
            return CompletedProcess(argv, 0, f"{len(self.file)}\n", "")
        if cmd.startswith("rm -f"):
            self.file = b""
            return CompletedProcess(argv, 0, "", "")
        if "curl " in cmd:  # the presigned URL arrives on stdin only
            self.curl_argv.append(argv)
            if " -T " not in cmd and "--create-dirs" not in cmd:  # a fresh server has no cache directory yet
                return CompletedProcess(argv, 23, "", "")
            m = re.search(r'url = "fake://(\w+)/(.+)"', kw["input"])
            method, key = m.group(1), m.group(2)
            if method == "GET":
                if key not in self.bucket:
                    return CompletedProcess(argv, 22, "", "")
                self.file = self.bucket[key]
            else:
                self.bucket[key] = self.file
            return CompletedProcess(argv, 0, "", "")
        if cmd.startswith("cat >> "):
            data = kw["input"]
            self.sent.append(len(data))
            got = data[:self.per_try]
            self.file += (b"X" * len(got)) if self.corrupt else got
            if len(got) < len(data):
                raise subprocess.TimeoutExpired(argv, kw.get("timeout"))
            return CompletedProcess(argv, 0, b"", b"")
        return CompletedProcess(argv, 0, "", "")


class PushResumableTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.f = Path(self.tmp.name) / "b.tar.gz"
        self.f.write_bytes(bytes(range(256)) * 40)  # 10240 bytes

    def test_a_cut_transfer_resumes_where_it_stopped(self):
        link = SlowLink(per_try=3000)
        deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz", attempts=8)
        self.assertEqual(link.file, self.f.read_bytes())
        self.assertEqual(link.sent, [10240, 7240, 4240, 1240])  # each try sends only what is missing

    def test_already_there_sends_nothing(self):
        link = SlowLink(per_try=10**6)
        link.file = self.f.read_bytes()
        deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz")
        self.assertEqual(link.sent, [])

    def test_too_slow_gives_up_but_keeps_what_arrived(self):
        link = SlowLink(per_try=1000)
        with self.assertRaises(deploy.DeployError):
            deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz", attempts=3)
        self.assertEqual(len(link.file), 3000)  # the next call starts from here
        deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz", attempts=8)
        self.assertEqual(link.file, self.f.read_bytes())

    def test_a_full_but_wrong_file_is_sent_again(self):
        link = SlowLink(per_try=10**6)
        link.file = b"Y" * 10240
        deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz")
        self.assertEqual(link.file, self.f.read_bytes())


class FakeCache:
    """The bucket lives in the SlowLink (the server reads and writes it there); the NAS side may fail."""
    def __init__(self, link, upload_fails=False):
        self.link, self.upload_fails, self.uploads = link, upload_fails, []

    def url(self, method, key):
        return f"fake://{method}/{key}"

    def has(self, key):
        return key in self.link.bucket

    def upload(self, key, local):
        if self.upload_fails:
            raise CloudError("CosUnreachable", "x")
        self.uploads.append(key)
        self.link.bucket[key] = Path(local).read_bytes()


class OssLikeCache(FakeCache):
    """A cache the NAS cannot put objects into (oss.Cache): only the server fills it."""
    nas_upload = False

    def has(self, key):
        raise AssertionError("the NAS must not look objects up")

    def upload(self, key, local):
        raise AssertionError("the NAS must not upload")


class PushThroughCacheTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.f = Path(self.tmp.name) / "b.tar.gz"
        self.f.write_bytes(bytes(range(256)) * 40)
        self.key = cos.object_key(hashlib.sha256(self.f.read_bytes()).hexdigest(), "b.tar.gz")

    def test_a_cached_file_comes_from_the_bucket_not_the_slow_link(self):
        link = SlowLink(per_try=10)
        link.bucket[self.key] = self.f.read_bytes()
        c = FakeCache(link)
        deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz", cache=c)
        self.assertEqual(link.file, self.f.read_bytes())
        self.assertEqual((link.sent, c.uploads), ([], []))

    def test_a_new_file_goes_to_the_bucket_from_the_nas_then_to_the_server(self):
        link = SlowLink(per_try=10)
        c = FakeCache(link)
        deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz", cache=c)
        self.assertEqual(link.file, self.f.read_bytes())
        self.assertEqual((link.sent, c.uploads), ([], [self.key]))

    def test_without_acceleration_it_goes_the_slow_way_then_into_the_bucket(self):
        link = SlowLink(per_try=4000)
        deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz", cache=FakeCache(link, upload_fails=True))
        self.assertEqual(link.file, self.f.read_bytes())
        self.assertEqual(link.sent, [10240, 6240, 2240])
        self.assertEqual(link.bucket[self.key], self.f.read_bytes())

    def test_already_on_the_server_still_fills_the_bucket(self):
        link = SlowLink(per_try=10)
        link.file = self.f.read_bytes()
        deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz", cache=FakeCache(link))
        self.assertEqual(link.sent, [])
        self.assertEqual(link.bucket[self.key], self.f.read_bytes())

    def test_a_wrong_cached_copy_is_not_used(self):
        link = SlowLink(per_try=10**6)
        link.bucket[self.key] = b"Z" * 10240
        deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz", cache=FakeCache(link))
        self.assertEqual(link.file, self.f.read_bytes())
        self.assertEqual(link.bucket[self.key], self.f.read_bytes())  # and the bad copy is replaced

    def test_an_oss_cache_is_filled_by_the_server_and_then_used(self):
        link = SlowLink(per_try=4000)
        deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz", cache=OssLikeCache(link))
        self.assertEqual(link.sent, [10240, 6240, 2240])  # first time: the slow way...
        self.assertEqual(link.bucket[self.key], self.f.read_bytes())  # ...and the server fills the bucket
        link.file, link.sent = b"", []
        deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz", cache=OssLikeCache(link))
        self.assertEqual((link.file, link.sent), (self.f.read_bytes(), []))  # next time: from the bucket

    def test_an_oss_cache_is_pruned_through_the_server_or_not_at_all(self):
        class C:
            nas_upload, pruned, via = False, None, None

            def through(self, run, opts, target):
                self.via = target
                return self

            def prune(self, keep):
                self.pruned = keep
        cfg = SiteConfig(name="s1", region="cn-x", zone="cn-x-a", server_version="1.0.0")
        site = Path(self.tmp.name) / "s1" / "bundles"
        site.mkdir(parents=True)
        (site / f"rustptt-server-1.0.0-linux-{cfg.arch}.tar.gz").write_bytes(b"b")
        c = C()
        deploy.prune_cache(c, cfg, self.tmp.name)  # no server to ask: left alone
        self.assertIsNone(c.pruned)
        st = types.SimpleNamespace(eip_ip="1.2.3.4")
        deploy.prune_cache(c, cfg, self.tmp.name, st, run=lambda *a, **k: None)
        self.assertEqual(c.via, f"{cfg.ssh_user}@1.2.3.4")
        self.assertEqual(len(c.pruned), 1)

    def test_the_presigned_url_never_reaches_a_command_line(self):
        link = SlowLink(per_try=10**6)
        deploy.push_resumable(link, [], "root@h", self.f, "cache/b.tar.gz", cache=FakeCache(link))
        self.assertTrue(link.curl_argv)
        self.assertFalse([a for argv in link.curl_argv for a in argv if "fake://" in a])


class UpTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.data = Path(self.tmp.name) / "data"
        self.cloud_dir = Path(self.tmp.name) / "cloud"
        self.cloud_dir.mkdir()
        self.cfg = SiteConfig(name="s1", region="cn-x", zone="cn-x-a", server_version="1.0.0",
                              spot_types=["t1"], payg_types=["t1"])
        self.secrets = Secrets("id", "secret", PW)
        self.api = make_api(str(self.cloud_dir))
        self.sent, self.runs = [], Runs()

        class N:
            def send(s, key, text, dedupe_s=1800):
                self.sent.append((key, text))
        self.notifier = N()

    def up(self, **kw):
        cli.up(self.cfg, self.secrets, self.data, self.api, self.notifier, run=self.runs,
               http_get=release().__getitem__, ping=lambda h, p: True, sleep=lambda s: None, **kw)

    def seed(self):
        (self.data / "s1").mkdir(parents=True, exist_ok=True)
        (self.data / "s1" / "state-seed.json").write_text("{}")

    def test_up_requires_seed(self):
        with self.assertRaises(SystemExit) as e:
            self.up()
        self.assertIn("state-seed.json", str(e.exception))
        self.assertEqual(self.api.state(), {})  # nothing was created
        self.assertEqual(self.runs.calls, [])

    def test_up_creates_each_resource_once(self):
        self.seed()
        self.up()
        self.up()
        s = self.api.state()
        for kind in ("vpc", "vswitch", "sg", "eip", "instance", "keypair"):
            self.assertEqual(len(s[kind]), 1, kind)
        st = store.load(self.data, "s1")
        self.assertEqual(st.deployed_instance_id, st.instance_id)
        self.assertNotEqual(st.instance_id, "")
        done = [m for m in self.sent if m[0] == "up-done"]  # one per `up`; the others are step progress
        self.assertEqual(len(done), 2)
        self.assertIn("對講機連線位址：203.0.113", done[0][1])
        self.assertEqual(self.runs.calls[0][0][0], "ssh")

    def test_up_create_carries_a_client_token(self):
        self.seed()
        self.up()
        st = store.load(self.data, "s1")
        self.assertTrue(self.api.state()["instance"][st.instance_id]["ClientToken"])
        self.assertEqual(st.create_nonce, "")  # deployed: the next rebuild gets a fresh token

    def test_up_refuses_a_paused_site(self):
        self.seed()
        store.set_paused(self.data, "s1", True)
        with self.assertRaises(SystemExit) as e:
            self.up()
        self.assertIn("resume", str(e.exception))
        self.assertEqual(self.api.state(), {})

    def test_up_gives_up_when_the_site_stays_busy(self):
        self.seed()
        with store.site_lock(self.data, "s1") as held:
            self.assertTrue(held)
            with self.assertRaises(SystemExit) as e:
                self.up(lock_wait=0)
        self.assertIn("s1", str(e.exception))
        self.assertEqual(self.api.state(), {})
        self.assertEqual(self.runs.calls, [])

    def test_rebuild_uses_the_image_pinned_by_up(self):
        self.seed()
        self.up()
        st = store.load(self.data, "s1")
        self.assertEqual(st.image_id, "deb13-new")
        self.api.call("ecs", "DeleteInstance", InstanceId=st.instance_id)  # reclaimed
        newer = {"ImageId": "deb13-newer", "ImageName": "debian_13_6_x64_20G_alibase_20260901.vhd",
                 "CreationTime": "2026-09-01T00:00Z"}
        api2 = make_api(str(self.cloud_dir), {"more_images": [newer]})
        self.assertEqual(provision.find_image(api2, self.cfg), "deb13-newer")
        seen = []
        for _ in range(3):
            seen.append(watch.step(api2, self.cfg, st, self.secrets, self.notifier, self.data, sleep=lambda s: None,
                                   run=self.runs, http_get=release().__getitem__, ping=lambda h, p: True))
        self.assertEqual(seen, ["missing-1", "created", "deployed"])
        self.assertEqual(api2.state()["instance"][st.instance_id]["ImageId"], "deb13-new")


if __name__ == "__main__":
    unittest.main()
