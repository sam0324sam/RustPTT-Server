import base64
import json
import os
import tempfile
import unittest
from pathlib import Path

from rustptt_guard import cloud, provision, store
from rustptt_guard.config import SiteConfig
from fake_aliyun import make_api


def noop_sleep(_):
    pass


class ProvisionTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = self.tmp.name
        self.cfg = SiteConfig(name="s1", region="cn-x", zone="cn-x-a", server_version="1.0.0",
                              spot_types=["t1", "t2"], payg_types=["t1", "p1"],
                              authorized_keys=["ssh-ed25519 AAAAadmin admin@pc"])
        self.st = store.SiteState()

    def api(self, faults=None):
        return make_api(self.dir, faults)

    def keys(self):
        return provision.ensure_keys(Path(self.dir) / "data", "s1")

    def build(self, api, faults=None):
        """Everything `up` does in the cloud, once."""
        provision.ensure_base(api, self.cfg, self.st)
        if not provision.adopt_instance(api, self.cfg, self.st):
            provision.create_instance(api, self.cfg, self.st, provision.user_data(self.keys(), self.cfg))
        provision.attach_and_start(api, self.st, sleep=noop_sleep)

    def test_ensure_base_creates_each_resource_once(self):
        api = self.api()
        self.assertTrue(provision.ensure_base(api, self.cfg, self.st))
        self.assertFalse(provision.ensure_base(api, self.cfg, self.st))
        s = api.state()
        for kind in ("vpc", "vswitch", "sg", "disk", "eip"):
            self.assertEqual(len(s[kind]), 1, kind)
            self.assertEqual(list(s[kind].values())[0]["Tags"], {"rustptt-site": "s1"}, kind)
        rules = list(s["sg"].values())[0]["Rules"]
        self.assertEqual(sorted((r["IpProtocol"], r["PortRange"]) for r in rules),
                         [("tcp", "22/22"), ("tcp", "64738/64738"), ("udp", "64738/64738")])
        self.assertTrue(all(r["SourceCidrIp"] == "0.0.0.0/0" for r in rules))
        self.assertEqual(list(s["disk"].values())[0]["Size"], "20")
        self.assertEqual((self.st.vpc_id, self.st.disk_id, self.st.eip_id),
                         (list(s["vpc"])[0], list(s["disk"])[0], list(s["eip"])[0]))
        self.assertEqual(self.st.eip_ip, list(s["eip"].values())[0]["IpAddress"])

    def test_build_twice_creates_one_of_everything(self):
        api = self.api()
        self.build(api)
        iid = self.st.instance_id
        self.st = store.SiteState()  # state.json lost: tags alone must find everything again
        self.build(api)
        s = api.state()
        for kind in ("vpc", "vswitch", "sg", "disk", "eip", "instance", "keypair"):
            self.assertEqual(len(s[kind]), 1, kind)
        self.assertEqual(self.st.instance_id, iid)
        self.assertEqual(s["instance"][iid]["Status"], "Running")
        self.assertEqual(s["instance"][iid]["KeyPairName"], "rustptt-guard-s1")

    def test_spot_fallback_then_payg(self):
        api = self.api({"no_stock": ["t1"]})
        self.build(api)  # t1 has no stock anywhere: spot t2 wins
        inst = api.state()["instance"][self.st.instance_id]
        self.assertEqual((inst["InstanceType"], inst["SpotStrategy"], inst["SpotInterruptionBehavior"]),
                         ("t2", "SpotAsPriceGo", "Terminate"))
        self.assertEqual((self.st.instance_type, self.st.billing), ("t2", "spot"))
        self.assertEqual(inst["Tags"], {"rustptt-site": "s1"})

        d2 = tempfile.mkdtemp()
        self.addCleanup(__import__("shutil").rmtree, d2, True)
        api2 = make_api(d2, {"no_stock": ["t1", "t2"]})
        st2 = store.SiteState()
        provision.ensure_base(api2, self.cfg, st2)
        provision.create_instance(api2, self.cfg, st2, provision.user_data(self.keys(), self.cfg))
        inst = api2.state()["instance"][st2.instance_id]
        self.assertEqual((inst["InstanceType"], inst["SpotStrategy"]), ("p1", "NoSpot"))
        self.assertEqual((st2.instance_type, st2.billing), ("p1", "payg"))

    def test_nothing_in_stock_raises(self):
        api = self.api({"no_stock": ["t1", "t2", "p1"]})
        provision.ensure_base(api, self.cfg, self.st)
        with self.assertRaises(cloud.NoStock):
            provision.create_instance(api, self.cfg, self.st, provision.user_data(self.keys(), self.cfg))
        self.assertEqual(self.st.instance_id, "")

    def test_disk_not_deleted_with_instance(self):
        api = self.api()
        self.build(api)
        d = api.state()["disk"][self.st.disk_id]
        self.assertEqual((d["InstanceId"], d["DeleteWithInstance"]), (self.st.instance_id, False))
        api.call("ecs", "DeleteInstance", InstanceId=self.st.instance_id)
        self.assertIn(self.st.disk_id, api.state()["disk"])

    def test_stale_bindings_released(self):
        api = self.api()
        self.build(api)
        old = self.st.instance_id
        # a second instance appears while the old one (spot reclaim in flight) still holds disk and EIP
        self.st.instance_id = ""
        provision.create_instance(api, self.cfg, self.st, provision.user_data(self.keys(), self.cfg))
        new = self.st.instance_id
        self.assertNotEqual(old, new)
        provision.attach_and_start(api, self.st, sleep=noop_sleep)
        s = api.state()
        self.assertEqual(s["disk"][self.st.disk_id]["InstanceId"], new)
        self.assertEqual(s["eip"][self.st.eip_id]["InstanceId"], new)
        self.assertEqual(s["instance"][new]["Status"], "Running")

    def test_keys_stable_and_private(self):
        k1 = self.keys()
        k2 = self.keys()
        self.assertEqual((k1.host_pub, k1.deploy_pub), (k2.host_pub, k2.deploy_pub))
        self.assertNotEqual(k1.host_pub, k1.deploy_pub)
        self.assertTrue(k1.host_pub.startswith("ssh-ed25519 ") and " " not in k1.host_pub.split(" ", 1)[1])
        if os.name == "posix":
            self.assertEqual(os.stat(k1.host_key).st_mode & 0o777, 0o600)
            self.assertEqual(os.stat(k1.deploy_key).st_mode & 0o777, 0o600)
        provision.write_known_hosts(k1, "203.0.113.9")
        self.assertEqual(Path(k1.known_hosts).read_text().strip(), f"203.0.113.9 {k1.host_pub}")

    def test_user_data_has_fixed_host_key(self):
        k = self.keys()
        ud = provision.user_data(k, self.cfg)
        self.assertTrue(ud.startswith("#cloud-config\n"))
        self.assertIn("ssh_deletekeys: true", ud)
        self.assertIn("ssh_genkeytypes: []", ud)
        self.assertIn(k.host_pub, ud)
        self.assertIn(k.deploy_pub, ud)
        self.assertIn("ssh-ed25519 AAAAadmin admin@pc", ud)
        for line in Path(k.host_key).read_text().strip().splitlines():
            self.assertIn("    " + line, ud)  # private host key, indented under ed25519_private: |
        self.assertNotIn(Path(k.deploy_key).read_text().strip().splitlines()[2], ud)
        # and it is what CreateInstance receives, base64-encoded
        api = self.api()
        provision.ensure_base(api, self.cfg, self.st)
        provision.create_instance(api, self.cfg, self.st, ud)
        sent = api.state()["instance"][self.st.instance_id]["UserData"]
        self.assertEqual(base64.b64decode(sent).decode(), ud)


if __name__ == "__main__":
    unittest.main()
