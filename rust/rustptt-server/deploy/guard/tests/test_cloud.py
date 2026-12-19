import json
import subprocess
import unittest
from subprocess import CompletedProcess

from rustptt_guard import cloud

OK = json.dumps({"RequestId": "x"})


def err(code):
    return f"ERROR: SDK.ServerError\nErrorCode: {code}\nMessage: boom\n"


class CloudTest(unittest.TestCase):
    def test_classify_table(self):
        cases = [
            ("InvalidAccessKeyId.NotFound", cloud.AuthError),
            ("SignatureDoesNotMatch", cloud.AuthError),
            ("Forbidden.RAM", cloud.AuthError),
            ("NoPermission", cloud.AuthError),
            ("Throttling.User", cloud.Throttled),
            ("ServiceUnavailable", cloud.Transient),  # a 5xx: the request may have been carried out
            ("ServiceUnavailable.Maintenance", cloud.Transient),
            ("InternalError", cloud.Transient),
            ("InternalError.Dispatch", cloud.Transient),
            ("SystemBusy", cloud.Transient),
            ("UnknownError", cloud.Transient),
            ("OperationDenied.NoStock", cloud.NoStock),
            ("Zone.NotOnSale", cloud.NoStock),
            ("InvalidInstanceType.ValueNotSupported", cloud.NoStock),
            ("InvalidResourceType.NotSupported", cloud.NoStock),
            ("InvalidInstanceId.NotFound", cloud.NotFound),
        ]
        for code, cls in cases:
            e = cloud.classify(1, "", err(code))
            self.assertIs(type(e), cls, code)
            self.assertEqual(e.code, code)
        self.assertIsNone(cloud.classify(0, OK, ""))
        self.assertIsInstance(cloud.classify(1, "", "dial tcp: connection refused"), cloud.Transient)
        self.assertIsInstance(cloud.classify(1, "", "i/o timeout"), cloud.Transient)
        self.assertIsInstance(cloud.classify(0, "<html>", ""), cloud.Transient)
        # code in stdout, plain "Code:" form
        self.assertIsInstance(cloud.classify(1, "Code: Throttling", ""), cloud.Throttled)
        # unknown code: generic CloudError, not a subclass
        self.assertIs(type(cloud.classify(1, "", err("Weird.Thing"))), cloud.CloudError)

    def test_call_builds_argv_and_parses(self):
        seen = {}

        def runner(argv, **kw):
            seen["argv"], seen["kw"] = argv, kw
            return CompletedProcess(argv, 0, OK, "")

        a = cloud.Aliyun("cn-x", {"K": "V"}, runner=runner)
        self.assertEqual(a.call("ecs", "DescribeInstances", PageSize=5), {"RequestId": "x"})
        self.assertEqual(seen["argv"], ["aliyun", "ecs", "DescribeInstances", "--region", "cn-x", "--RegionId", "cn-x", "--PageSize", "5"])
        self.assertEqual(seen["kw"]["timeout"], 60)
        self.assertEqual(seen["kw"]["env"], {"K": "V"})

    def test_call_errors(self):
        def timeout(argv, **kw):
            raise subprocess.TimeoutExpired(argv, 60)

        with self.assertRaises(cloud.Transient):
            cloud.Aliyun("r", {}, runner=timeout).call("ecs", "X")

        def bad(argv, **kw):
            return CompletedProcess(argv, 1, "", err("Throttling.User"))

        with self.assertRaises(cloud.Throttled):
            cloud.Aliyun("r", {}, runner=bad).call("ecs", "X")

    def test_call_never_leaks_key(self):
        env = {"ALIBABA_CLOUD_ACCESS_KEY_ID": "AKID123", "ALIBABA_CLOUD_ACCESS_KEY_SECRET": "SEKRET456"}
        seen = {}

        def runner(argv, **kw):
            seen["argv"] = argv
            return CompletedProcess(argv, 1, "", err("Forbidden") + "key=AKID123 secret=SEKRET456")

        with self.assertRaises(cloud.AuthError) as cm:
            cloud.Aliyun("r", env, runner=runner).call("ecs", "X", Name="n")
        shown = str(cm.exception) + repr(cm.exception)
        for v in env.values():
            self.assertNotIn(v, shown)
            self.assertNotIn(v, " ".join(seen["argv"]))

    def test_secret_scrubbed_before_truncation(self):
        secret = "S3CRETKEYVALUE0123456789"
        # the secret straddles the 200-char cut: a prefix of it must not survive either
        body = secret + "y" * 190
        api = cloud.Aliyun("r", {"ALIBABA_CLOUD_ACCESS_KEY_SECRET": secret},
                           runner=lambda argv, **kw: CompletedProcess(argv, 1, "", err("Boom") + body))
        with self.assertRaises(cloud.CloudError) as cm:
            api.call("ecs", "X")
        self.assertNotIn(secret[-6:], str(cm.exception))
        self.assertNotIn(secret[-6:], cm.exception.message)

    def test_missing_binary_is_config_error(self):
        from rustptt_guard import config

        def runner(argv, **kw):
            raise FileNotFoundError(2, "no such file")
        with self.assertRaises(config.ConfigError):
            cloud.Aliyun("r", {}, runner=runner).call("ecs", "X")


if __name__ == "__main__":
    unittest.main()
