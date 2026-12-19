import hashlib
import json
import socket
import subprocess
import tempfile
import threading
import unittest
from pathlib import Path
from subprocess import CompletedProcess

from rustptt_guard import cli, deploy, provision, store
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
        self.st = store.SiteState(disk_id="d-7", eip_ip="203.0.113.5")
        (self.dir / "s1").mkdir()
        (self.dir / "s1" / "state-seed.json").write_text("{}")
        self.bundle = self.dir / f"{NAME}.tar.gz"
        self.bundle.write_bytes(BUNDLE)

    def install(self, run, **kw):
        kw.setdefault("format_new_disk", False)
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

    def test_format_only_new_disk(self):
        for fmt in (True, False):
            run = Runs()
            self.install(run, format_new_disk=fmt)
            remote = [a for a, _ in run.calls if "install.sh" in " ".join(a)]
            self.assertEqual(len(remote), 1)
            text = " ".join(remote[0])
            self.assertEqual("--format-new-disk" in text, fmt)
            self.assertIn("--data-disk d-7", text)
            self.assertIn("sha256sum -c SHA256SUMS", text)
            self.assertIn(NAME, text)
            self.assertIn("--state", text)
            self.assertIn("--ota-key", text)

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

    def up(self):
        cli.up(self.cfg, self.secrets, self.data, self.api, self.notifier, run=self.runs,
               http_get=release().__getitem__, ping=lambda h, p: True, sleep=lambda s: None)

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
        self.assertEqual(len([d for d in s["disk"].values() if d["Type"] == "data"]), 1)
        st = store.load(self.data, "s1")
        self.assertEqual(st.deployed_instance_id, st.instance_id)
        self.assertNotEqual(st.instance_id, "")
        self.assertEqual(len(self.sent), 2)
        self.assertIn("203.0.113", self.sent[0][1])
        # only the first run formats the disk it just created
        installs = [" ".join(a) for a, _ in self.runs.calls if "install.sh" in " ".join(a)]
        self.assertEqual(["--format-new-disk" in i for i in installs], [True, False])
        self.assertEqual(self.runs.calls[0][0][0], "ssh")
        self.assertFalse(store.load(self.data, "s1").disk_needs_format)

    def test_format_flag_survives_a_failed_install(self):
        self.seed()
        self.runs = Runs(rc=1, stderr="boom")
        with self.assertRaises(deploy.DeployError):
            self.up()
        self.assertTrue(store.load(self.data, "s1").disk_needs_format)
        self.runs = Runs()
        self.up()  # the disk is no longer "new", but it was never formatted: the rerun must still ask for it
        install = [" ".join(a) for a, _ in self.runs.calls if "install.sh" in " ".join(a)][0]
        self.assertIn("--format-new-disk", install)
        self.assertFalse(store.load(self.data, "s1").disk_needs_format)


if __name__ == "__main__":
    unittest.main()
