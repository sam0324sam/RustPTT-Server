import tempfile
import unittest
from pathlib import Path

from rustptt_guard import config

MIN = "[site]\nregion = cn-zhangjiakou\nzone = cn-zhangjiakou-a\nserver_version = 1.2.3\n"


class ConfigTest(unittest.TestCase):
    def test_load_site_defaults(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "s1.conf").write_text(MIN)
            (d / "s1.authorized_keys").write_text("ssh-ed25519 AAA a\nssh-ed25519 BBB b\n")
            c = config.load_site(d, "s1")
        self.assertEqual(c.name, "s1")
        self.assertEqual(c.spot_types, ["ecs.t5-lc2m1.nano", "ecs.t6-c4m1.large", "ecs.t5-lc1m1.small"])
        self.assertEqual(c.payg_types, ["ecs.t5-lc2m1.nano", "ecs.t5-lc1m1.small"])
        self.assertIsNone(c.image_id)
        self.assertEqual(c.image_name_pattern, "debian_13_*x64*")
        self.assertEqual((c.system_disk_gb, c.disk_category, c.eip_bandwidth_mbps), (20, "cloud_efficiency", 5))
        self.assertEqual((c.port, c.ssh_user, c.arch), (64738, "root", "x86_64"))
        self.assertEqual(len(c.authorized_keys), 2)
        self.assertEqual(c.ota_keys, [])

    def test_overrides(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "s1.conf").write_text(MIN + "spot_types = a b\nport = 1000\nimage_id = img-1\n")
            c = config.load_site(d, "s1")
        self.assertEqual((c.spot_types, c.port, c.image_id), (["a", "b"], 1000, "img-1"))

    def test_missing_field_raises(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "s1.conf").write_text("[site]\nregion = x\nzone = y\n")
            with self.assertRaises(config.ConfigError):
                config.load_site(d, "s1")
            with self.assertRaises(config.ConfigError):
                config.load_site(d, "nope")

    def test_secrets_repr_redacts(self):
        env = {"ALIBABA_CLOUD_ACCESS_KEY_ID": "AKID123", "ALIBABA_CLOUD_ACCESS_KEY_SECRET": "SEKRET456",
               "RUSTPTT_SERVER_PASSWORD": "PW789", "TELEGRAM_BOT_TOKEN": "TOK000", "TELEGRAM_CHAT_ID": "42"}
        s = config.load_secrets(env)
        text = repr(s) + str(s)
        for v in env.values():
            self.assertNotIn(v, text)
        self.assertEqual(s.access_key_secret, "SEKRET456")

    def test_cloud_keys_are_optional(self):
        # a NAS may run only Tencent sites (or only Aliyun ones): each client checks its own keys
        s = config.load_secrets({"RUSTPTT_SERVER_PASSWORD": "pw"})
        self.assertEqual((s.access_key_id, s.access_key_secret, s.server_password), ("", "", "pw"))

    def test_provider_defaults_to_aliyun(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "s1.conf").write_text(MIN)
            self.assertEqual(config.load_site(d, "s1").provider, "aliyun")

    def test_tencent_defaults(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "bj.conf").write_text("[site]\nprovider = tencent\nregion = ap-beijing\nzone = ap-beijing-6\n"
                                       "server_version = 0.1.2\n")
            c = config.load_site(d, "bj")
        self.assertEqual(c.provider, "tencent")
        self.assertEqual(c.eip_bandwidth_mbps, 100)
        self.assertEqual(c.disk_category, "CLOUD_BSSD")
        self.assertEqual(c.image_name_pattern, "Debian 13.*")
        self.assertIn("SA5.MEDIUM2", c.spot_types)
        self.assertIsNone(c.spot_max_price)

    def test_tencent_site_values_win_over_defaults(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "bj.conf").write_text("[site]\nprovider = tencent\nregion = ap-beijing\nzone = ap-beijing-6\n"
                                       "server_version = 0.1.2\neip_bandwidth_mbps = 50\nspot_types = X.SMALL\n"
                                       "spot_max_price = 0.5\n")
            c = config.load_site(d, "bj")
        self.assertEqual((c.eip_bandwidth_mbps, c.spot_types, c.spot_max_price), (50, ["X.SMALL"], "0.5"))

    def test_unknown_provider_raises(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            (d / "s1.conf").write_text(MIN + "provider = aws\n")
            with self.assertRaises(config.ConfigError):
                config.load_site(d, "s1")


if __name__ == "__main__":
    unittest.main()
