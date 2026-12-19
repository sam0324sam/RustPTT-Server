import json
import os
import subprocess
import sys
import tempfile
import unittest

from rustptt_guard import cloud

FAKE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "fake_aliyun.py")


class FakeTest(unittest.TestCase):
    def api(self, faults=None):
        d = tempfile.mkdtemp()
        self.addCleanup(lambda: __import__("shutil").rmtree(d, ignore_errors=True))
        env = dict(os.environ, FAKE_ALIYUN_STATE=os.path.join(d, "s.json"))
        if faults:
            env["FAKE_ALIYUN_FAULTS"] = json.dumps(faults)

        def runner(argv, **kw):
            return subprocess.run([sys.executable, FAKE] + argv[1:], **kw)

        return cloud.Aliyun("cn-x", env, runner=runner)

    def test_fake_fault_injection(self):
        a = self.api({"errors": {"DescribeInstances": "Throttling.User"}, "no_stock": ["t1"]})
        with self.assertRaises(cloud.Throttled):
            a.call("ecs", "DescribeInstances")
        with self.assertRaises(cloud.NoStock):
            a.call("ecs", "CreateInstance", InstanceType="t1")
        r = a.call("ecs", "CreateInstance", InstanceType="t2", **{"Tag.1.Key": "rustptt-site", "Tag.1.Value": "s"})
        iid = r["InstanceId"]
        a.call("ecs", "StartInstance", InstanceId=iid)
        a2 = self.api()  # separate state: empty
        self.assertEqual(a2.call("ecs", "DescribeInstances")["Instances"]["Instance"], [])

    def test_fake_basic_flow(self):
        a = self.api()
        iid = a.call("ecs", "CreateInstance", InstanceType="t2", **{"Tag.1.Key": "k", "Tag.1.Value": "v"})["InstanceId"]
        a.call("ecs", "StartInstance", InstanceId=iid)
        got = a.call("ecs", "DescribeInstances", **{"Tag.1.Key": "k", "Tag.1.Value": "v"})["Instances"]["Instance"]
        self.assertEqual([(i["InstanceId"], i["Status"]) for i in got], [(iid, "Running")])
        self.assertEqual(a.call("ecs", "DescribeInstances", **{"Tag.1.Key": "k", "Tag.1.Value": "x"})["Instances"]["Instance"], [])
        did = a.call("ecs", "CreateDisk", Size=20)["DiskId"]
        a.call("ecs", "AttachDisk", DiskId=did, InstanceId=iid)
        d = a.call("ecs", "DescribeDisks", DiskIds=json.dumps([did]))["Disks"]["Disk"][0]
        self.assertEqual((d["Status"], d["InstanceId"]), ("In_use", iid))
        a.call("ecs", "DeleteInstance", InstanceId=iid)
        with self.assertRaises(cloud.NotFound):
            a.call("ecs", "StartInstance", InstanceId=iid)


if __name__ == "__main__":
    unittest.main()
