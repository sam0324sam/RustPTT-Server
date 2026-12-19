import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from rustptt_guard import cli, store, watch
from rustptt_guard.config import SiteConfig
from fake_aliyun import make_api

CONF = "[site]\nregion = cn-x\nzone = cn-x-a\nserver_version = 1.0.0\n"
ENV = {"ALIBABA_CLOUD_ACCESS_KEY_ID": "kid", "ALIBABA_CLOUD_ACCESS_KEY_SECRET": "ksecret"}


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


if __name__ == "__main__":
    unittest.main()
