import base64
import re
import tempfile
import unittest
from pathlib import Path

from rustptt_guard import cli, cloud, notify, provision_tencent as pt, providers, store, watch
from rustptt_guard.config import ConfigError, Secrets, SiteConfig, TENCENT_DEFAULTS
from fake_tencent import FakeTencent
from test_watch import RELEASE, Runs


def noop(_):
    pass


def tcfg(**kw):
    base = dict(TENCENT_DEFAULTS, spot_types=["SA5.MEDIUM2", "S5.MEDIUM2"], payg_types=["SA5.MEDIUM2"])
    base.update(kw)
    return SiteConfig(name="bj", region="ap-beijing", zone="ap-beijing-6", server_version="1.0.0",
                      provider="tencent", authorized_keys=["ssh-ed25519 AAAAadmin admin@pc"], **base)


class ProvisionTencentTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.data = Path(self.tmp.name) / "data"
        self.cfg = tcfg()
        self.st = store.SiteState()

    def keys(self):
        return pt.ensure_keys(self.data, "bj")

    def build(self, api):
        pt.ensure_base(api, self.cfg, self.st, sleep=noop)
        pt.ensure_keypair(api, self.cfg, self.keys())
        if not pt.adopt_instance(api, self.cfg, self.st):
            pt.create_instance(api, self.cfg, self.st, self.keys())
        pt.bind_and_start(api, self.st, sleep=noop)

    def test_base_is_created_once_and_tagged(self):
        api = FakeTencent()
        pt.ensure_base(api, self.cfg, self.st, sleep=noop)
        first = (self.st.vpc_id, self.st.vswitch_id, self.st.sg_id, self.st.eip_id, self.st.eip_ip)
        pt.ensure_base(api, self.cfg, self.st, sleep=noop)
        self.assertEqual(first, (self.st.vpc_id, self.st.vswitch_id, self.st.sg_id, self.st.eip_id, self.st.eip_ip))
        self.assertEqual((len(api.vpcs), len(api.subnets), len(api.sgs), len(api.eips)), (1, 1, 1, 1))
        for res in (*api.vpcs.values(), *api.sgs.values(), *api.eips.values()):
            self.assertEqual(res["Tags"], {"rustptt-site": "bj"})
        self.assertEqual(api.subnets[self.st.vswitch_id]["Zone"], "ap-beijing-6")
        self.assertTrue(self.st.eip_ip.startswith("203.0.113."))

    def test_eip_is_pay_by_traffic_at_the_configured_bandwidth(self):
        api = FakeTencent()
        pt.ensure_base(api, self.cfg, self.st, sleep=noop)
        eip = api.eips[self.st.eip_id]
        self.assertEqual((eip["InternetChargeType"], eip["Bandwidth"]), ("TRAFFIC_POSTPAID_BY_HOUR", 100))

    def test_security_group_rules(self):
        api = FakeTencent()
        pt.ensure_base(api, self.cfg, self.st, sleep=noop)
        pol = api.sg_policies[self.st.sg_id]
        self.assertEqual({(r["Protocol"], r["Port"]) for r in pol["Ingress"]},
                         {("TCP", "64738"), ("UDP", "64738"), ("TCP", "22")})
        self.assertEqual(pol["Egress"], [{"Protocol": "ALL", "CidrBlock": "0.0.0.0/0", "Action": "ACCEPT"}])
        for rule in pol["Ingress"] + pol["Egress"]:  # the API takes Port only together with TCP or UDP
            self.assertEqual("Port" in rule, rule["Protocol"] in ("TCP", "UDP"))

    def test_moved_zone_gets_a_new_subnet_range(self):
        api = FakeTencent()
        pt.ensure_base(api, self.cfg, self.st, sleep=noop)
        self.cfg.zone = "ap-beijing-7"
        pt.ensure_base(api, self.cfg, self.st, sleep=noop)
        cidrs = sorted(s["CidrBlock"] for s in api.subnets.values())
        self.assertEqual(cidrs, ["172.16.0.0/24", "172.16.1.0/24"])
        self.assertEqual(api.subnets[self.st.vswitch_id]["Zone"], "ap-beijing-7")

    def test_keypair_name_is_valid_for_tencent(self):
        self.assertEqual(pt.keypair_name(tcfg()), "rustptt_bj")
        long = SiteConfig(name="very-long.site-name-here", region="r", zone="z", server_version="1")
        n = pt.keypair_name(long)
        self.assertRegex(n, r"^[A-Za-z0-9_]{1,25}$")
        other = SiteConfig(name="very-long.site-name-here2", region="r", zone="z", server_version="1")
        self.assertNotEqual(n, pt.keypair_name(other))

    def test_keypair_imported_once(self):
        api = FakeTencent()
        pt.ensure_keypair(api, self.cfg, self.keys())
        pt.ensure_keypair(api, self.cfg, self.keys())
        self.assertEqual(api.actions().count("ImportKeyPair"), 1)

    def test_image_is_newest_matching_debian13_for_the_arch_and_pinned(self):
        api = FakeTencent()
        self.assertEqual(pt.ensure_image(api, self.cfg, self.st), "img-deb13a")
        api.images.append({"ImageId": "img-deb13b", "ImageName": "Debian 13.3 64bit",
                           "CreatedTime": "2026-12-01T00:00:00Z", "Architecture": "x86_64", "ImageState": "NORMAL"})
        self.assertEqual(pt.ensure_image(api, self.cfg, self.st), "img-deb13a")  # pinned
        self.assertEqual(pt.ensure_image(api, self.cfg, self.st, fresh=True), "img-deb13b")

    def test_build_makes_a_spot_instance_bound_to_the_eip(self):
        api = FakeTencent()
        self.build(api)
        inst = api.instances[self.st.instance_id]
        self.assertEqual((self.st.billing, self.st.instance_type), ("spot", "SA5.MEDIUM2"))
        self.assertEqual(inst["InstanceChargeType"], "SPOTPAID")
        p = inst["Params"]
        self.assertEqual(p["InstanceMarketOptions"]["SpotOptions"], {"MaxPrice": "0.31", "SpotInstanceType": "one-time"})
        self.assertEqual(p["InternetAccessible"]["InternetMaxBandwidthOut"], 0)
        self.assertEqual(p["VirtualPrivateCloud"], {"VpcId": self.st.vpc_id, "SubnetId": self.st.vswitch_id})
        self.assertEqual(p["SystemDisk"], {"DiskType": "CLOUD_BSSD", "DiskSize": 20})
        self.assertEqual(inst["Tags"], {"rustptt-site": "bj"})
        ud = base64.b64decode(p["UserData"]).decode()
        self.assertTrue(ud.startswith("#cloud-config\n"))
        self.assertIn("ssh-ed25519 AAAAadmin admin@pc", ud)
        self.assertEqual(api.eips[self.st.eip_id]["InstanceId"], self.st.instance_id)

    def test_real_catalogue_without_created_time_picks_the_newest_debian_13(self):
        # what DescribeImages really answered on 2026-12-20: CreatedTime null everywhere, and a 9.13
        api = FakeTencent()
        api.images = [{"ImageId": f"img-{n}", "ImageName": name, "CreatedTime": None, "Architecture": a,
                       "ImageState": "NORMAL"} for n, (name, a) in enumerate([
                          ("Debian 13.10 64bit", "arm"), ("Debian 13.6 64bit", "x86_64"), ("Debian 13.7 64bit", "x86_64"),
                          ("Debian 9.13 64bit", "x86_64"), ("Debian 12.11 64bit", "x86_64"),
                          ("Debian 13.0 64bit", "x86_64")])]
        self.assertEqual(pt.find_image(api, self.cfg), "img-2")
        self.cfg.arch = "aarch64"
        self.assertEqual(pt.find_image(api, self.cfg), "img-0")

    def test_configured_spot_price_skips_the_inquiry(self):
        api = FakeTencent()
        self.cfg.spot_max_price = "0.2"
        self.build(api)
        self.assertNotIn("InquiryPriceRunInstances", api.actions())
        self.assertEqual(api.instances[self.st.instance_id]["Params"]["InstanceMarketOptions"]["SpotOptions"]["MaxPrice"],
                         "0.2")

    def test_build_twice_adopts(self):
        api = FakeTencent()
        self.build(api)
        first = self.st.instance_id
        self.build(api)
        self.assertEqual(list(api.instances), [first])

    def test_no_spot_stock_tries_next_spot_then_payg(self):
        api = FakeTencent({"spot_no_stock": ["SA5.MEDIUM2", "S5.MEDIUM2"]})
        self.build(api)
        self.assertEqual((self.st.billing, self.st.instance_type), ("payg", "SA5.MEDIUM2"))
        self.assertEqual(api.instances[self.st.instance_id]["InstanceChargeType"], "POSTPAID_BY_HOUR")
        self.assertNotIn("InstanceMarketOptions", api.instances[self.st.instance_id]["Params"])

    def test_type_not_sold_moves_on(self):
        api = FakeTencent({"type_errors": {"SA5.MEDIUM2": "InvalidParameterValue.InstanceTypeNotFound"}})
        self.build(api)
        self.assertEqual((self.st.billing, self.st.instance_type), ("spot", "S5.MEDIUM2"))

    def test_other_errors_stop_at_once(self):
        for code in ("InternalError", "AuthFailure.SignatureExpire", "FailedOperation.Unknown"):
            api = FakeTencent({"errors": {"RunInstances": code}})
            self.st = store.SiteState()
            with self.assertRaises(cloud.CloudError):
                self.build(api)
            self.assertEqual(api.actions().count("RunInstances"), 1, code)

    def test_gone_image_is_re_resolved_once(self):
        api = FakeTencent({"gone_images": ["img-deb13a"]})
        self.st.image_id = "img-deb13a"
        api.images = [i for i in api.images if i["ImageId"] != "img-deb13a"] + [
            {"ImageId": "img-deb13c", "ImageName": "Debian 13.4 64bit", "CreatedTime": "2026-12-10T00:00:00Z",
             "Architecture": "x86_64", "ImageState": "NORMAL"}]
        self.build(api)
        self.assertEqual(api.instances[self.st.instance_id]["ImageId"], "img-deb13c")
        self.assertEqual(self.st.image_id, "img-deb13c")

    def test_same_nonce_same_instance(self):
        api = FakeTencent()
        pt.ensure_base(api, self.cfg, self.st, sleep=noop)
        pt.ensure_keypair(api, self.cfg, self.keys())
        pt.create_instance(api, self.cfg, self.st, self.keys(), nonce="n1")
        first = self.st.instance_id
        pt.create_instance(api, self.cfg, self.st, self.keys(), nonce="n1")
        self.assertEqual((self.st.instance_id, len(api.instances)), (first, 1))

    def test_gone_states_count_as_missing(self):
        api = FakeTencent()
        self.build(api)
        for state in ("SHUTDOWN", "TERMINATING", "LAUNCH_FAILED"):
            api.instances[self.st.instance_id]["InstanceState"] = state
            self.assertEqual(pt.list_instances(api, self.cfg), [])
        api.instances[self.st.instance_id]["InstanceState"] = "STOPPED"
        [i] = pt.list_instances(api, self.cfg)
        self.assertEqual((i["Status"], i["SpotStrategy"]), ("Stopped", "SpotAsPriceGo"))

    def test_eip_moves_from_an_old_instance(self):
        api = FakeTencent()
        self.build(api)
        old = self.st.instance_id
        self.st.instance_id = ""
        pt.create_instance(api, self.cfg, self.st, self.keys())
        pt.bind_and_start(api, self.st, sleep=noop)
        self.assertNotEqual(self.st.instance_id, old)
        self.assertEqual(api.eips[self.st.eip_id]["InstanceId"], self.st.instance_id)
        self.assertIn("DisassociateAddress", api.actions())

    def test_stopped_instance_is_started(self):
        api = FakeTencent()
        self.build(api)
        api.instances[self.st.instance_id]["InstanceState"] = "STOPPED"
        pt.bind_and_start(api, self.st, sleep=noop)
        self.assertEqual(api.instances[self.st.instance_id]["InstanceState"], "RUNNING")


class ProvidersTest(unittest.TestCase):
    def test_dispatch(self):
        t = tcfg()
        a = SiteConfig(name="jp", region="ap-northeast-1", zone="z", server_version="1")
        self.assertIs(providers.module(t), pt)
        self.assertEqual((providers.label(t), providers.label(a)), ("騰訊雲", "阿里雲"))
        env = {"TENCENTCLOUD_SECRET_ID": "i", "TENCENTCLOUD_SECRET_KEY": "k"}
        self.assertEqual(type(providers.client(t, env)).__name__, "Tencent")
        with self.assertRaises(ConfigError) as cm:
            providers.client(a, env)  # an Aliyun site, but only Tencent keys
        self.assertIn("ALIBABA_CLOUD_ACCESS_KEY_ID", str(cm.exception))
        self.assertNotIn("k", str(cm.exception).replace("KEY", ""))


class WatchTencentTest(unittest.TestCase):
    """The watch loop, unchanged, on a Tencent site: a reclaimed spot instance is rebuilt on the same EIP."""
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.data = Path(self.tmp.name) / "data"
        (self.data / "bj").mkdir(parents=True)
        (self.data / "bj" / "state-seed.json").write_text("{}")
        self.cfg = tcfg()
        self.api = FakeTencent()
        self.st = store.SiteState()
        pt.ensure_base(self.api, self.cfg, self.st, sleep=noop)
        pt.ensure_keypair(self.api, self.cfg, pt.ensure_keys(self.data, "bj"))
        pt.create_instance(self.api, self.cfg, self.st, pt.ensure_keys(self.data, "bj"))
        pt.bind_and_start(self.api, self.st, sleep=noop)
        self.st.deployed_instance_id = self.st.instance_id  # what `up` leaves behind
        self.sent, self.now = [], 1000.0
        self.notifier = notify.Notifier("tok", "chat", self.data, clock=lambda: self.now,
                                        post=lambda url, d: self.sent.append(d["text"]))
        self.runs = Runs()

    def step(self, cl=None):
        self.now += 60
        return watch.step(cl or self.api, self.cfg, self.st, Secrets(server_password="pw"), self.notifier, self.data,
                          clock=lambda: self.now, sleep=noop, run=self.runs, http_get=RELEASE.__getitem__,
                          ping=lambda h, p: True)

    def test_running_is_ok(self):
        self.assertEqual(self.step(), "ok")

    def test_reclaimed_spot_is_rebuilt_on_the_same_ip(self):
        ip, old = self.st.eip_ip, self.st.instance_id
        self.api.reclaim(old)
        self.assertEqual(self.step(), "missing-1")
        self.assertEqual(self.step(), "created")
        self.assertEqual(self.step(), "deployed")
        self.assertNotEqual(self.st.instance_id, old)
        self.assertEqual(self.st.eip_ip, ip)
        self.assertEqual(self.api.eips[self.st.eip_id]["InstanceId"], self.st.instance_id)
        self.assertEqual(len(self.runs.installs()), 1)
        self.assertTrue(any("重建成功" in t and f"對講機連線位址：{ip}:64738" in t for t in self.sent))
        self.assertEqual([m.group(1) for t in self.sent for m in [re.search(r"重建 (\d/\d)", t)] if m],
                         ["1/3", "2/3", "3/3"])

    def test_auth_error_names_tencent(self):
        api = FakeTencent({"errors": {"DescribeInstances": "AuthFailure.SecretIdNotFound"}})
        self.assertEqual(self.step(api), "api-error")
        self.assertTrue(any("騰訊雲認證錯誤" in t for t in self.sent))

    def test_lost_state_is_found_again_by_tag(self):
        ip = self.st.eip_ip
        self.api.reclaim(self.st.instance_id)
        deployed = self.st.deployed_instance_id
        self.st = store.SiteState(deployed_instance_id=deployed)  # state file lost except the deploy marker
        self.step()
        self.step()
        self.assertEqual(self.step(), "deployed")
        self.assertEqual(self.st.eip_ip, ip)
        self.assertEqual(len(self.api.eips), 1)


class UpTencentTest(unittest.TestCase):
    """`up` on Tencent, reporting every step on Telegram; the last message is the radios' address."""
    PW = "S3cret-PW-123"

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.data = Path(self.tmp.name) / "data"
        (self.data / "bj").mkdir(parents=True)
        (self.data / "bj" / "state-seed.json").write_text("{}")
        self.sent = []
        self.notifier = notify.Notifier("tok", "chat", self.data, post=lambda url, d: self.sent.append(d["text"]))

    def up(self, api):
        cli.up(tcfg(), Secrets(server_password=self.PW), self.data, api, self.notifier, run=Runs(),
               http_get=RELEASE.__getitem__, ping=lambda h, p: True, sleep=noop)

    def test_every_step_is_reported_and_the_last_has_the_address(self):
        api = FakeTencent()
        self.up(api)
        st = store.load(self.data, "bj")
        steps = [m.group(1) for t in self.sent for m in [re.search(r"建置 (\d/\d)", t)] if m]
        self.assertEqual(steps, ["1/5", "2/5", "3/5", "4/5", "5/5"])
        self.assertIn("騰訊雲 ap-beijing / ap-beijing-6", self.sent[0])
        self.assertIn(st.eip_ip, self.sent[1])
        self.assertIn(st.instance_id, self.sent[2])
        self.assertIn(f"對講機連線位址：{st.eip_ip}:64738", self.sent[-1])
        self.assertEqual(st.deployed_instance_id, st.instance_id)
        for t in self.sent:
            self.assertNotIn(self.PW, t)

    def test_a_failure_is_reported_with_its_step(self):
        api = FakeTencent({"errors": {"RunInstances": "InternalError"}})
        with self.assertRaises(cloud.Transient):
            self.up(api)
        self.assertIn("建置失敗（第 2/5 步）", self.sent[-1])
        self.assertIn("InternalError", self.sent[-1])
        self.assertFalse(any("完成" in t for t in self.sent))


if __name__ == "__main__":
    unittest.main()
