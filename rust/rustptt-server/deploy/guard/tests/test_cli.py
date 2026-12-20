import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from rustptt_guard import cli, config, store, watch
from rustptt_guard.config import Secrets, SiteConfig
from fake_aliyun import make_api

CONF = "[site]\nregion = cn-x\nzone = cn-x-a\nserver_version = 1.0.0\n"
ENV = {"ALIBABA_CLOUD_ACCESS_KEY_ID": "kid", "ALIBABA_CLOUD_ACCESS_KEY_SECRET": "ksecret",
       "RUSTPTT_SERVER_PASSWORD": "pw"}


class CliTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.conf, self.data = self.dir / "conf", self.dir / "data"
        self.conf.mkdir()
        self.data.mkdir()
        for n in ("s1", "s2"):
            (self.conf / f"{n}.conf").write_text(CONF)

    def test_status_line(self):
        api = make_api(str(self.dir))
        cfg = SiteConfig(name="s1", region="cn-x", zone="cn-x-a", server_version="1.0.0")
        st = store.SiteState(eip_ip="203.0.113.5", instance_type="t1", billing="spot")
        line = cli.status_line(api, cfg, st, self.data)
        for part in ("s1", "active", "instance=none", "203.0.113.5", "t1", "spot", "1.0.0"):
            self.assertIn(part, line)
        store.set_paused(self.data, "s1", True)
        self.assertIn("paused", cli.status_line(api, cfg, st, self.data))
        self.assertEqual(len(line.splitlines()), 1)

    def test_pause_and_resume_commands(self):
        env = {"GUARD_CONFIG_DIR": str(self.conf), "GUARD_DATA_DIR": str(self.data)}
        with mock.patch.dict(os.environ, env):
            cli.main(["pause", "s1"])
            self.assertTrue(store.is_paused(self.data, "s1"))
            self.assertFalse(store.is_paused(self.data, "s2"))
            cli.main(["resume", "s1"])
            self.assertFalse(store.is_paused(self.data, "s1"))
            with self.assertRaises(SystemExit):
                cli.main(["pause", "typo"])

    def test_watch_needs_the_server_password(self):
        with self.assertRaises(config.ConfigError):
            watch.run(self.conf, self.data, env={k: v for k, v in ENV.items() if "PASSWORD" not in k})

    def test_redeploy_does_not_import_the_seed(self):
        import hashlib, json
        from subprocess import CompletedProcess
        from rustptt_guard import deploy, provision
        name = "rustptt-server-1.0.0-linux-x86_64"
        url = f"https://dl.example/{name}.tar.gz"
        rel = {deploy.release_url("1.0.0"): json.dumps({"assets": [{"name": name + ".tar.gz",
               "digest": "sha256:" + hashlib.sha256(b"b").hexdigest(), "browser_download_url": url}]}).encode(), url: b"b"}
        calls = []

        def run(argv, **kw):
            calls.append(" ".join(argv))
            return CompletedProcess(argv, 0, "", "")
        (self.data / "s1").mkdir()
        (self.data / "s1" / "state-seed.json").write_text("{}")
        store.save(self.data, "s1", store.SiteState(eip_ip="203.0.113.7"))
        cfg = SiteConfig(name="s1", region="cn-x", zone="cn-x-a", server_version="1.0.0")
        cli.redeploy(cfg, Secrets("k", "s", "pw"), self.data, run=run, http_get=rel.__getitem__,
                     ping=lambda h, p: True, sleep=lambda s: None)
        installs = [c for c in calls if "install.sh" in c]
        self.assertEqual(len(installs), 1)
        self.assertNotIn("--state", installs[0])
        self.assertFalse(any("state-seed.json" in c and c.startswith("scp") for c in calls))

    def test_redeploy_refuses_while_a_rebuild_is_unfinished(self):
        calls = []
        (self.data / "s1").mkdir()
        store.save(self.data, "s1", store.SiteState(eip_ip="203.0.113.7", instance_id="i-new",
                                                    deployed_instance_id="i-old"))
        cfg = SiteConfig(name="s1", region="cn-x", zone="cn-x-a", server_version="1.0.0")
        with self.assertRaises(SystemExit) as e:
            cli.redeploy(cfg, Secrets("k", "s", "pw"), self.data, run=lambda argv, **kw: calls.append(argv),
                         http_get=lambda url: self.fail("no download"), ping=lambda h, p: True, sleep=lambda s: None)
        self.assertIn("watch", str(e.exception))
        self.assertEqual(calls, [])

    def test_one_site_failing_does_not_stop_the_others(self):
        seen, sent = [], []

        class Stop(Exception):
            pass

        def step_fn(cloud, cfg, st, secrets, notifier, data_dir, *, clock):
            seen.append(cfg.name)
            if cfg.name == "s1":
                raise RuntimeError("boom")
            return "ok"

        rounds = []

        def sleep(_):
            rounds.append(1)
            if len(rounds) == 2:
                raise Stop

        class N:
            def send(s, key, text, dedupe_s=1800):
                sent.append(key)

        with self.assertRaises(Stop):
            watch.run(self.conf, self.data, clock=lambda: 1234.0, sleep=sleep, env=ENV, notifier=N(),
                      cloud_factory=lambda region, env: None, step_fn=step_fn)
        self.assertEqual(seen, ["s1", "s2", "s1", "s2"])
        self.assertEqual(sent, ["error-s1", "error-s1"])
        self.assertEqual((self.data / "heartbeat").read_text(), "1234")


    def test_a_rebuild_under_way_comes_back_sooner(self):
        results = iter(["ok", "missing-1", "created", "wait", "deployed"])
        slept = []

        class Stop(Exception):
            pass

        def sleep(s):
            slept.append(s)
            if len(slept) == 5:
                raise Stop

        class N:
            def send(s, key, text, dedupe_s=1800):
                pass

        for conf in list(self.conf.glob("*.conf"))[1:]:  # one site, so each round is one step
            conf.unlink()
        with self.assertRaises(Stop):
            watch.run(self.conf, self.data, clock=lambda: 1.0, sleep=sleep, env=ENV, notifier=N(),
                      cloud_factory=lambda region, env: None, step_fn=lambda *a, **k: next(results))
        self.assertEqual(slept, [30, 10, 10, 10, 30])


if __name__ == "__main__":
    unittest.main()
