import dataclasses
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
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        provision.ensure_keypair(api, self.cfg, self.keys())
        if not provision.adopt_instance(api, self.cfg, self.st):
            provision.create_instance(api, self.cfg, self.st, self.keys())
        provision.bind_and_start(api, self.st, sleep=noop_sleep)

    def test_ensure_base_creates_each_resource_once(self):
        api = self.api()
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        s = api.state()
        for kind in ("vpc", "vswitch", "sg", "eip"):
            self.assertEqual(len(s[kind]), 1, kind)
            self.assertEqual(list(s[kind].values())[0]["Tags"], {"rustptt-site": "s1"}, kind)
        rules = list(s["sg"].values())[0]["Rules"]
        self.assertEqual(sorted((r["IpProtocol"], r["PortRange"]) for r in rules),
                         [("tcp", "22/22"), ("tcp", "64738/64738"), ("udp", "64738/64738")])
        self.assertTrue(all(r["SourceCidrIp"] == "0.0.0.0/0" for r in rules))
        self.assertEqual((self.st.vpc_id, self.st.eip_id), (list(s["vpc"])[0], list(s["eip"])[0]))
        self.assertEqual(self.st.eip_ip, list(s["eip"].values())[0]["IpAddress"])

    def test_zone_change_gets_its_own_vswitch_range(self):
        api = self.api()
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        first = self.st.vswitch_id
        self.cfg = dataclasses.replace(self.cfg, zone="cn-x-c")  # the old zone sells nothing: the user moves the site
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        vs = api.state()["vswitch"]
        self.assertEqual(len(vs), 2)
        self.assertNotEqual(self.st.vswitch_id, first)
        self.assertEqual(vs[self.st.vswitch_id]["ZoneId"], "cn-x-c")
        self.assertEqual(len({v["CidrBlock"] for v in vs.values()}), 2)

    def test_build_twice_creates_one_of_everything(self):
        api = self.api()
        self.build(api)
        iid = self.st.instance_id
        self.st = store.SiteState()  # state.json lost: tags alone must find everything again
        self.build(api)
        s = api.state()
        for kind in ("vpc", "vswitch", "sg", "eip", "instance", "keypair"):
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
        provision.ensure_base(api2, self.cfg, st2, sleep=noop_sleep)
        provision.create_instance(api2, self.cfg, st2, self.keys())
        inst = api2.state()["instance"][st2.instance_id]
        self.assertEqual((inst["InstanceType"], inst["SpotStrategy"]), ("p1", "NoSpot"))
        self.assertEqual((st2.instance_type, st2.billing), ("p1", "payg"))

    def test_nothing_in_stock_raises(self):
        api = self.api({"no_stock": ["t1", "t2", "p1"]})
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        with self.assertRaises(cloud.NoStock):
            provision.create_instance(api, self.cfg, self.st, self.keys())
        self.assertEqual(self.st.instance_id, "")

    def test_stale_bindings_released(self):
        api = self.api()
        self.build(api)
        old = self.st.instance_id
        # a second instance appears while the old one (spot reclaim in flight) still holds the EIP
        self.st.instance_id = ""
        provision.create_instance(api, self.cfg, self.st, self.keys())
        new = self.st.instance_id
        self.assertNotEqual(old, new)
        provision.bind_and_start(api, self.st, sleep=noop_sleep)
        s = api.state()
        self.assertEqual(s["eip"][self.st.eip_id]["InstanceId"], new)
        self.assertEqual(s["instance"][new]["Status"], "Running")

    def test_deploy_key_is_rsa_and_imported(self):
        k = self.keys()
        self.assertTrue(k.deploy_pub.startswith("ssh-rsa "))
        self.assertTrue(k.host_pub.startswith("ssh-ed25519 "))
        api = self.api()
        provision.ensure_keypair(api, self.cfg, k)
        provision.ensure_keypair(api, self.cfg, k)
        self.assertEqual(list(api.state()["keypair"]), ["rustptt-guard-s1"])
        with self.assertRaises(cloud.CloudError):  # the fake (like the service) refuses ed25519
            api.call("ecs", "ImportKeyPair", KeyPairName="x", PublicKeyBody=k.host_pub)

    def test_system_disk_category_and_size(self):
        self.assertEqual(SiteConfig("a", "r", "z", "1").disk_category, "cloud_efficiency")
        api = self.api()
        self.build(api)
        s = api.state()
        self.assertEqual(s["instance"][self.st.instance_id]["SystemDisk.Size"], "20")
        self.assertNotIn("disk", s)
        self.assertEqual(s["instance"][self.st.instance_id]["SystemDisk.Category"], "cloud_efficiency")

    def test_waits_for_vpc_and_vswitch(self):
        api = self.api()
        sleeps = []
        provision.ensure_base(api, self.cfg, self.st, sleep=sleeps.append)  # fake refuses dependents while Pending
        self.assertGreaterEqual(len(sleeps), 2)

    def test_image_lookup_pages_and_matches_in_code(self):
        self.assertEqual(provision.find_image(self.api(), self.cfg), "deb13-new")  # page 2, not debian_12, newest
        self.cfg.image_name_pattern = "nomatch_*"
        with self.assertRaises(cloud.CloudError):
            provision.find_image(self.api(), self.cfg)

    def test_authorized_keys_with_options_are_quoted(self):
        self.cfg.authorized_keys = ['from="10.0.0.1" ssh-ed25519 AAAAx note: with colon']
        ud = provision.user_data(self.keys(), self.cfg)
        self.assertIn('  - "from=\\"10.0.0.1\\" ssh-ed25519 AAAAx note: with colon"\n', ud)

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
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        provision.create_instance(api, self.cfg, self.st, k)
        sent = api.state()["instance"][self.st.instance_id]["UserData"]
        self.assertEqual(base64.b64decode(sent).decode(), ud)

    def test_create_sends_the_zone(self):
        api = self.api()
        self.build(api)  # the fake, like the service, refuses a spot instance without ZoneId
        self.assertEqual(api.state()["instance"][self.st.instance_id]["ZoneId"], "cn-x-a")

    def creates(self, api):
        return [a for a in api.argvs if a[2] == "CreateInstance"]

    def test_type_error_tries_the_next_type(self):
        api = self.api({"type_errors": {"t1": "InvalidInstanceType.ZoneNotSupported"}})
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        provision.create_instance(api, self.cfg, self.st, self.keys())
        self.assertEqual((self.st.instance_type, self.st.billing), ("t2", "spot"))
        self.assertEqual(len(self.creates(api)), 2)

    def test_each_type_tries_the_listed_disk_categories_in_order(self):
        self.cfg.disk_category = "cloud_essd_entry cloud_efficiency"
        api = self.api({"disks": {"t1": ["cloud_efficiency"]}})
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        provision.create_instance(api, self.cfg, self.st, self.keys())
        self.assertEqual((self.st.instance_type, self.st.billing), ("t1", "spot"))
        self.assertEqual([a[a.index("--SystemDisk.Category") + 1] for a in self.creates(api)],
                         ["cloud_essd_entry", "cloud_efficiency"])
        self.assertEqual(api.state()["instance"][self.st.instance_id]["SystemDisk.Category"], "cloud_efficiency")

    def test_a_type_out_for_another_reason_skips_its_other_disks(self):
        self.cfg.disk_category = "cloud_essd_entry cloud_efficiency"
        api = self.api({"no_stock": ["t1"]})
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        provision.create_instance(api, self.cfg, self.st, self.keys())
        self.assertEqual([(a[a.index("--InstanceType") + 1], a[a.index("--SystemDisk.Category") + 1])
                          for a in self.creates(api)], [("t1", "cloud_essd_entry"), ("t2", "cloud_essd_entry")])

    def test_auth_error_stops_the_type_loop(self):
        api = self.api({"type_errors": {"t1": "InvalidAccessKeyId.NotFound"}})
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        with self.assertRaises(cloud.AuthError):
            provision.create_instance(api, self.cfg, self.st, self.keys())
        self.assertEqual(len(self.creates(api)), 1)
        self.assertEqual(self.st.instance_id, "")

    def test_every_type_failing_raises_the_last_error(self):
        api = self.api({"type_errors": {"t1": "InvalidInstanceType.ZoneNotSupported", "t2": "CategoryNotSupported",
                                        "p1": "InvalidSystemDiskCategory.ValueNotSupported"}})
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        with self.assertRaises(cloud.CloudError) as e:
            provision.create_instance(api, self.cfg, self.st, self.keys())
        self.assertEqual(e.exception.code, "InvalidSystemDiskCategory.ValueNotSupported")  # payg p1, the last plan
        self.assertEqual(len(self.creates(api)), 4)

    def test_other_type_errors_try_the_next_type(self):
        for code in ("InvalidInstanceType.NotSupported", "InvalidSpotParam.Foo", "CategoryNotSupported"):
            self.setUp()
            api = self.api({"type_errors": {"t1": code}})
            provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
            provision.create_instance(api, self.cfg, self.st, self.keys())
            self.assertEqual((self.st.instance_type, self.st.billing), ("t2", "spot"), code)

    def test_unknown_error_stops_the_type_loop(self):
        api = self.api({"type_errors": {"t1": "Foo.Bar"}})
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        with self.assertRaises(cloud.CloudError) as e:
            provision.create_instance(api, self.cfg, self.st, self.keys())
        self.assertEqual(e.exception.code, "Foo.Bar")
        self.assertEqual(len(self.creates(api)), 1)

    def test_server_error_after_create_stops_the_type_loop(self):
        api = self.api({"fail_after_create": {"t1": "InternalError"}})
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        with self.assertRaises(cloud.Transient):
            provision.create_instance(api, self.cfg, self.st, self.keys(), nonce="n1")
        self.assertEqual(len(self.creates(api)), 1)
        self.assertEqual(len(api.state()["instance"]), 1)

    def test_user_data_is_passed_by_file_not_argv(self):
        k = self.keys()
        api = self.api()
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        provision.create_instance(api, self.cfg, self.st, k)
        ud = base64.b64encode(provision.user_data(k, self.cfg).encode()).decode()
        argv = " ".join(self.creates(api)[0])
        self.assertNotIn(ud, argv)
        self.assertNotIn("--UserData ", argv)
        self.assertIn("--UserData-FILE ", argv)
        self.assertEqual(api.state()["instance"][self.st.instance_id]["UserData"], ud)
        self.assertEqual(sorted(p.name for p in k.host_key.parent.iterdir() if "user-data" in p.name), [])  # removed

    def test_image_is_pinned_in_the_state(self):
        newer = {"ImageId": "deb13-newer", "ImageName": "debian_13_6_x64_20G_alibase_20260901.vhd",
                 "CreationTime": "2026-09-01T00:00Z"}
        api = self.api()
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        provision.create_instance(api, self.cfg, self.st, self.keys())
        self.assertEqual(self.st.image_id, "deb13-new")
        api2 = self.api({"more_images": [newer]})
        self.st.instance_id = ""
        provision.create_instance(api2, self.cfg, self.st, self.keys())
        self.assertEqual(api2.state()["instance"][self.st.instance_id]["ImageId"], "deb13-new")
        self.assertNotIn("DescribeImages", [a[2] for a in api2.argvs])

    def test_gone_pinned_image_is_resolved_again_once(self):
        api = self.api({"gone_images": ["deb13-old"]})
        provision.ensure_base(api, self.cfg, self.st, sleep=noop_sleep)
        self.st.image_id = "deb13-old"
        provision.create_instance(api, self.cfg, self.st, self.keys())
        self.assertEqual(self.st.image_id, "deb13-new")
        self.assertEqual(api.state()["instance"][self.st.instance_id]["ImageId"], "deb13-new")
        self.assertEqual((self.st.instance_type, self.st.billing), ("t1", "spot"))

    def test_adopt_prefers_the_known_instance(self):
        api = self.api()
        t = provision.tag(self.cfg)
        a = api.call("ecs", "CreateInstance", InstanceType="t1", **t)["InstanceId"]
        b = api.call("ecs", "CreateInstance", InstanceType="t1", **t)["InstanceId"]
        self.st.instance_id = a
        self.assertTrue(provision.adopt_instance(api, self.cfg, self.st))
        self.assertEqual(self.st.instance_id, a)
        self.st.instance_id = ""  # unknown: the newest, as the watch picks it
        self.assertTrue(provision.adopt_instance(api, self.cfg, self.st))
        self.assertEqual(self.st.instance_id, b)


if __name__ == "__main__":
    unittest.main()
