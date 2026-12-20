import hashlib
import json
import re
import shlex
import tempfile
import unittest
from pathlib import Path
from subprocess import CompletedProcess

from rustptt_guard import ota_mirror, store, watch, notify
from rustptt_guard.config import SiteConfig, Secrets
from fake_aliyun import make_api
from test_watch import RELEASE

DIR = ota_mirror.REMOTE_DIR
UP = ota_mirror.UPLOAD
APK = b"PK\x03\x04 pretend apk"


def meta(apk=APK, version=3071687):
    return json.dumps({"version_code": version, "version_name": "2.2.0", "size": len(apk),
                       "sha256": hashlib.sha256(apk).hexdigest(), "commit": "abc1234"}) + "\n"


class Remote:
    """A fake ssh/scp to one server: a dict of remote files, and the rustptt-ota account or not."""
    def __init__(self, files=None, account=True):
        self.files = dict(files or {})
        self.account = account
        self.calls = []

    def __call__(self, argv, **kw):
        self.calls.append(argv)
        ok = lambda out="": CompletedProcess(argv, 0, out, "")
        if argv[0] == "scp":
            src, dst = argv[-2], argv[-1]
            if ":" in dst and not dst.endswith("/"):  # upload of one file to a full remote path
                self.files[dst.split(":", 1)[1]] = Path(src).read_bytes()
                return ok()
            if ":" in dst:  # upload: every local file before the target goes into the remote dir
                rdir = dst.split(":", 1)[1].rstrip("/")
                for f in argv[1:-1]:
                    if Path(f).name.startswith("latest."):
                        self.files[f"{rdir}/{Path(f).name}"] = Path(f).read_bytes()
                return ok()
            path = src.split(":", 1)[1]
            if path not in self.files:
                return CompletedProcess(argv, 1, "", "no such file")
            Path(dst).write_bytes(self.files[path])
            return ok()
        cmd = argv[-1]
        # deploy.push_resumable: hash check, size, append from stdin; restore copies the cached apk
        m = re.match(r"echo (\w+)' '(\S+) \| sha256sum -c", cmd)
        if m:
            path = shlex.split(m.group(2))[0]
            good = path in self.files and hashlib.sha256(self.files[path]).hexdigest() == m.group(1)
            return CompletedProcess(argv, 0 if good else 1, "", "")
        if "stat -c %s " in cmd:
            path = shlex.split(cmd.split("stat -c %s ", 1)[1])[0]
            return ok(str(len(self.files.get(path, b""))))
        if cmd.startswith("cat >> "):
            path = shlex.split(cmd[len("cat >> "):])[0]
            self.files[path] = self.files.get(path, b"") + kw["input"]
            return ok()
        m = re.search(r"&& cp (\S+) (\S+)$", cmd)
        if m:
            self.files[m.group(2)] = self.files[m.group(1)]
            return ok()
        if cmd.startswith("cat "):
            path = cmd.split()[1]
            return ok(self.files[path].decode()) if path in self.files else CompletedProcess(argv, 1, "", "")
        if "id rustptt-ota" in cmd:
            if not self.account:
                return CompletedProcess(argv, 3, "", "")
            return CompletedProcess(argv, 4 if f"{DIR}/latest.json" in self.files else 0, "", "")
        if "install -o rustptt-ota" in cmd:
            if not self.account:
                return CompletedProcess(argv, 1, "", "invalid user")
            for n in ("latest.apk", "latest.json"):
                if f"{UP}/{n}" in self.files:
                    self.files[f"{DIR}/{n}"] = self.files[f"{UP}/{n}"]
            return ok()
        return ok()

    def scps(self):
        return [c for c in self.calls if c[0] == "scp"]


class MirrorTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.data = Path(self.tmp.name)
        (self.data / "s1").mkdir()
        self.cfg = SiteConfig(name="s1", region="cn-x", zone="cn-x-a", server_version="1.0.0",
                              spot_types=["t1"], payg_types=["t1"])
        self.st = store.SiteState(eip_ip="203.0.113.5")
        self.now = 10_000.0
        self.local = self.data / "s1" / "ota"

    def mirror(self, remote):
        return ota_mirror.mirror(self.cfg, self.st, self.data, run=remote, clock=lambda: self.now)

    def restore(self, remote):
        return ota_mirror.restore(self.cfg, self.st, self.data, run=remote)

    def keep_copy(self, apk=APK):
        self.local.mkdir(parents=True, exist_ok=True)
        (self.local / "latest.apk").write_bytes(apk)
        (self.local / "latest.json").write_text(meta(apk))

    def test_mirror_copies_a_new_apk_and_checks_it(self):
        remote = Remote({f"{DIR}/latest.json": meta().encode(), f"{DIR}/latest.apk": APK})
        self.assertEqual(self.mirror(remote), "updated")
        self.assertEqual((self.local / "latest.apk").read_bytes(), APK)
        self.assertEqual(json.loads((self.local / "latest.json").read_text())["version_code"], 3071687)
        for argv in remote.calls:  # the same strict ssh as the deploy
            self.assertIn("StrictHostKeyChecking=yes", argv)

    def test_mirror_downloads_nothing_when_the_apk_is_unchanged(self):
        self.keep_copy()
        remote = Remote({f"{DIR}/latest.json": meta().encode(), f"{DIR}/latest.apk": APK})
        self.assertEqual(self.mirror(remote), "same")
        self.assertEqual(remote.scps(), [])

    def test_mirror_looks_at_most_every_ten_minutes(self):
        remote = Remote({f"{DIR}/latest.json": meta().encode(), f"{DIR}/latest.apk": APK})
        self.assertEqual(self.mirror(remote), "updated")
        n = len(remote.calls)
        self.now += 599
        self.assertEqual(self.mirror(remote), "skip")
        self.assertEqual(len(remote.calls), n)
        self.now += 2
        self.assertEqual(self.mirror(remote), "same")

    def test_mirror_keeps_the_old_copy_when_the_download_does_not_match(self):
        self.keep_copy(b"old apk")
        remote = Remote({f"{DIR}/latest.json": meta().encode(), f"{DIR}/latest.apk": b"half written"})
        self.assertEqual(self.mirror(remote), "mismatch")
        self.assertEqual((self.local / "latest.apk").read_bytes(), b"old apk")
        self.assertEqual(sorted(p.name for p in self.local.iterdir() if not p.name.startswith(".")),
                         ["latest.apk", "latest.json"])
        self.now += 60  # a mismatch (CI pushing right now) is retried next round, not in ten minutes
        remote.files[f"{DIR}/latest.apk"] = APK
        self.assertEqual(self.mirror(remote), "updated")

    def test_mirror_when_the_server_offers_nothing(self):
        self.assertEqual(self.mirror(Remote()), "none")
        self.assertFalse((self.local / "latest.apk").exists())

    def test_restore_puts_the_copy_on_a_fresh_server(self):
        self.keep_copy()
        remote = Remote()
        self.assertEqual(self.restore(remote), "restored")
        self.assertEqual(remote.files[f"{DIR}/latest.apk"], APK)
        self.assertEqual(remote.files[f"{DIR}/latest.json"].decode(), meta())

    def test_restore_leaves_a_server_that_already_offers_an_apk(self):
        self.keep_copy()
        newer = meta(b"newer", 3071690).encode()
        remote = Remote({f"{DIR}/latest.json": newer, f"{DIR}/latest.apk": b"newer"})
        self.assertEqual(self.restore(remote), "present")
        self.assertEqual(remote.files[f"{DIR}/latest.json"], newer)
        self.assertEqual(remote.scps(), [])

    def test_restore_needs_the_ota_account(self):
        self.keep_copy()
        remote = Remote(account=False)
        self.assertEqual(self.restore(remote), "no-account")
        self.assertEqual(remote.scps(), [])

    def test_restore_without_a_copy_does_nothing(self):
        remote = Remote()
        self.assertEqual(self.restore(remote), "none")
        self.assertEqual(remote.calls, [])

    def test_restore_refuses_a_damaged_copy(self):
        self.keep_copy()
        (self.local / "latest.apk").write_bytes(b"bit rot")
        remote = Remote()
        self.assertEqual(self.restore(remote), "none")
        self.assertEqual(remote.calls, [])


class Router:
    """ssh/scp to the ota_source goes to `source`, everything else to `site`."""
    def __init__(self, source, site):
        self.source, self.site = source, site

    def __call__(self, argv, **kw):
        to_source = any(a == SRC or a.startswith(SRC + ":") for a in argv)
        return (self.source if to_source else self.site)(argv, **kw)


SRC = "root@192.0.2.7"
APK2 = b"PK\x03\x04 a newer apk"


class FollowTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.data = Path(self.tmp.name)
        self.cfg = SiteConfig(name="s1", region="cn-x", zone="cn-x-a", server_version="1.0.0",
                              spot_types=["t1"], payg_types=["t1"], ota_source=SRC)
        self.st = store.SiteState(eip_ip="203.0.113.5")
        self.now = 10_000.0
        self.local = self.data / "s1" / "ota"
        self.local.mkdir(parents=True)
        (self.local / "latest.apk").write_bytes(APK)
        (self.local / "latest.json").write_text(meta(APK))
        self.site = Remote({f"{DIR}/latest.json": meta(APK).encode(), f"{DIR}/latest.apk": APK})

    def follow(self, source, cache=None):
        return ota_mirror.follow(self.cfg, self.st, self.data, run=Router(source, self.site),
                                 clock=lambda: self.now, cache=cache)

    def newer(self, apk=APK2, version=3071690):
        return Remote({f"{DIR}/latest.json": meta(apk, version).encode(), f"{DIR}/latest.apk": APK2})

    def test_a_new_apk_on_the_source_is_offered_by_the_site(self):
        self.assertEqual(self.follow(self.newer()), "updated")
        self.assertEqual(self.site.files[f"{DIR}/latest.apk"], APK2)
        self.assertEqual(json.loads(self.site.files[f"{DIR}/latest.json"])["version_code"], 3071690)
        self.assertEqual((self.local / "latest.apk").read_bytes(), APK2)
        self.assertEqual(sorted(p.name for p in self.local.iterdir()), [".followed", "latest.apk", "latest.json"])
        cached = [k for k in self.site.files if k.startswith("rustptt-guard-cache/")]
        self.assertIn(f"rm -rf {UP} {cached[0]}", self.site.calls[-1][-1])  # the VPS cache is emptied again

    def test_nothing_moves_when_the_source_offers_the_same_apk(self):
        same = Remote({f"{DIR}/latest.json": meta(APK).encode(), f"{DIR}/latest.apk": APK})
        self.assertEqual(self.follow(same), "same")
        self.assertEqual(self.site.calls, [])

    def test_an_older_apk_on_the_source_is_ignored(self):
        self.assertEqual(self.follow(self.newer(version=3071600)), "older")
        self.assertEqual(self.site.files[f"{DIR}/latest.apk"], APK)

    def test_looks_at_most_once_a_minute(self):
        self.assertEqual(self.follow(self.newer()), "updated")
        self.assertEqual(self.follow(self.newer()), "skip")

    def test_a_damaged_download_is_not_sent(self):
        bad = Remote({f"{DIR}/latest.json": meta(APK2, 3071690).encode(), f"{DIR}/latest.apk": b"garbage"})
        self.assertEqual(self.follow(bad), "mismatch")
        self.assertEqual(self.site.files[f"{DIR}/latest.apk"], APK)

    def test_a_failed_install_keeps_the_old_copy_for_another_try(self):
        self.site.account = False
        with self.assertRaises(RuntimeError):
            self.follow(self.newer())
        self.assertEqual((self.local / "latest.apk").read_bytes(), APK)
        self.assertEqual(sorted(p.name for p in self.local.iterdir()), [".followed", "latest.apk", "latest.json"])

    def test_the_cache_is_made_only_when_there_is_something_to_send(self):
        made = []
        same = Remote({f"{DIR}/latest.json": meta(APK).encode(), f"{DIR}/latest.apk": APK})
        self.follow(same, cache=lambda: made.append(1))
        self.assertEqual(made, [])
        self.now += 120
        self.follow(self.newer(), cache=lambda: made.append(1))
        self.assertEqual(made, [1])


class WatchRestoresTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.data = self.dir / "data"
        (self.data / "s1").mkdir(parents=True)
        (self.data / "s1" / "state-seed.json").write_text("{}")
        self.cfg = SiteConfig(name="s1", region="cn-x", zone="cn-x-a", server_version="1.0.0",
                              spot_types=["t1"], payg_types=["p1"])
        self.st = store.SiteState(deployed_instance_id="i-old")
        self.sent = []
        self.now = 1000.0
        self.notifier = notify.Notifier("tok", "chat", self.data, clock=lambda: self.now,
                                        post=lambda url, d: self.sent.append(d["text"]))
        self.api = make_api(self.dir)
        local = self.data / "s1" / "ota"
        local.mkdir()
        (local / "latest.apk").write_bytes(APK)
        (local / "latest.json").write_text(meta())
        self.remote = Remote()

    def step(self):
        self.now += 60
        return watch.step(self.api, self.cfg, self.st, Secrets("kid", "ksecret", "pw"), self.notifier, self.data,
                          clock=lambda: self.now, sleep=lambda s: None, run=self.remote,
                          http_get=RELEASE.__getitem__, ping=lambda h, p: True)

    def test_a_rebuilt_server_gets_the_apk_back(self):
        self.step()
        self.assertEqual(self.step(), "created")
        self.assertEqual(self.step(), "deployed")
        self.assertEqual(self.remote.files[f"{DIR}/latest.apk"], APK)
        ok = [t for t in self.sent if "重建成功" in t]
        self.assertEqual(len(ok), 1)
        self.assertIn("APK 已補回 2.2.0 (3071687)", ok[0])
        self.assertEqual(self.step(), "ok")  # and the next rounds mirror it: unchanged, nothing downloaded
        self.assertFalse(any(c[0] == "scp" and ":" in c[-2] for c in self.remote.calls))


if __name__ == "__main__":
    unittest.main()
