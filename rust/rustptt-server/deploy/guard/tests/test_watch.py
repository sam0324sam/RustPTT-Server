import hashlib
import json
import tempfile
import unittest
from pathlib import Path
from subprocess import CompletedProcess

from rustptt_guard import cloud, deploy, notify, provision, store, watch
from rustptt_guard.config import SiteConfig, Secrets
from fake_aliyun import make_api

NAME = "rustptt-server-1.0.0-linux-x86_64"
BUNDLE = b"bundle"
URL = f"https://dl.example/{NAME}.tar.gz"
RELEASE = {deploy.release_url("1.0.0"): json.dumps({"assets": [
    {"name": NAME + ".tar.gz", "digest": "sha256:" + hashlib.sha256(BUNDLE).hexdigest(), "browser_download_url": URL}]}).encode(),
    URL: BUNDLE}


class Runs:
    def __init__(self):
        self.calls = []

    def __call__(self, argv, **kw):
        self.calls.append(" ".join(argv))
        return CompletedProcess(argv, 0, "", "")

    def installs(self):
        return [c for c in self.calls if "install.sh" in c]


class Raising:
    """A cloud whose every call fails with `exc`; remembers what was asked."""
    def __init__(self, exc):
        self.exc, self.calls = exc, []

    def call(self, product, action, **params):
        self.calls.append(action)
        raise self.exc


class Hooked:
    """Wraps a cloud and runs `hook()` after the named action (to flip the pause flag mid-step)."""
    def __init__(self, inner, action, hook):
        self.inner, self.action, self.hook = inner, action, hook

    def call(self, product, action, **params):
        r = self.inner.call(product, action, **params)
        if action == self.action:
            self.hook()
        return r


def noop(_):
    pass


class WatchTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.data = self.dir / "data"
        (self.data / "s1").mkdir(parents=True)
        (self.data / "s1" / "state-seed.json").write_text("{}")
        self.cfg = SiteConfig(name="s1", region="cn-x", zone="cn-x-a", server_version="1.0.0",
                              spot_types=["t1"], payg_types=["p1"])
        self.st = store.SiteState(deployed_instance_id="i-old")  # `up` has run once; the watch owns rebuilds
        self.secrets = Secrets("kid", "ksecret", "pw")
        self.sent = []
        self.now = 1000.0
        self.notifier = notify.Notifier("tok", "chat", self.data, clock=lambda: self.now,
                                        post=lambda url, d: self.sent.append(d["text"]))
        self.runs = Runs()
        self.api = make_api(self.dir)

    def step(self, cl=None):
        self.now += 60
        return watch.step(cl or self.api, self.cfg, self.st, self.secrets, self.notifier, self.data,
                          clock=lambda: self.now, sleep=noop, run=self.runs, http_get=RELEASE.__getitem__,
                          ping=lambda h, p: True)

    def instances(self):
        return self.api.state().get("instance", {})

    def set_status(self, status):
        path = self.dir / "s.json"
        s = json.loads(path.read_text())
        for i in s["instance"].values():
            i["Status"] = status
        path.write_text(json.dumps(s))

    def steps_until(self, want, limit=6):
        seen = []
        for _ in range(limit):
            seen.append(self.step())
            if seen[-1] == want:
                return seen
        self.fail(f"never reached {want}: {seen}")

    def test_missing_twice_creates(self):
        self.assertEqual(self.step(), "missing-1")
        self.assertEqual(len(self.instances()), 0)
        self.assertEqual(len(self.sent), 1)
        self.assertEqual(self.step(), "created")
        self.assertEqual(len(self.instances()), 1)
        self.assertEqual(self.st.instance_id, list(self.instances())[0])

    def test_api_errors_never_create(self):
        for exc in (cloud.AuthError("InvalidAccessKeyId", "x"), cloud.Throttled("Throttling", "x"),
                    cloud.Transient("NoCode", "x")):
            cl = Raising(exc)
            for _ in range(10):
                self.assertEqual(self.step(cl), "api-error")
            self.assertEqual(set(cl.calls), {"DescribeInstances"})
        self.assertEqual(self.st.missing_streak, 0)
        self.assertEqual(len(self.instances()), 0)
        self.assertEqual(len(self.sent), 1)  # only the auth error, deduped

    def test_transitional_states_wait(self):
        self.step(); self.step()
        for status in ("Pending", "Starting", "Stopping"):
            self.set_status(status)
            self.assertEqual(self.step(), "wait")
        self.assertEqual(self.runs.installs(), [])
        self.assertEqual(len(self.instances()), 1)

    def test_stopped_is_started(self):
        self.step(); self.step(); self.steps_until("deployed")
        self.set_status("Stopped")
        self.assertEqual(self.step(), "started")
        self.assertEqual(list(self.instances().values())[0]["Status"], "Running")
        self.assertEqual(len(self.runs.installs()), 1)  # same instance, already deployed: no reinstall

    def test_new_instance_is_deployed_once(self):
        self.step()
        self.assertEqual(self.step(), "created")
        self.assertEqual(self.step(), "deployed")
        self.assertEqual(self.step(), "ok")
        self.assertEqual(self.step(), "ok")
        self.assertEqual(len(self.runs.installs()), 1)
        self.assertNotIn("disk", self.runs.installs()[0])
        self.assertIn("--state", self.runs.installs()[0])
        self.assertEqual(self.st.deployed_instance_id, self.st.instance_id)
        ok = [t for t in self.sent if "重建成功" in t]
        self.assertEqual(len(ok), 1)
        self.assertIn(self.st.eip_ip, ok[0])
        self.assertIn("spot", ok[0])
        self.assertIn("耗時", ok[0])
        self.assertEqual(store.load(self.data, "s1"), self.st)

    def test_resume_after_restart(self):
        keys = provision.ensure_keys(self.data, "s1")
        base = store.SiteState()
        provision.ensure_base(self.api, self.cfg, base, sleep=noop)
        provision.ensure_keypair(self.api, self.cfg, keys)
        provision.create_instance(self.api, self.cfg, base, keys)
        self.assertEqual(len(self.instances()), 1)  # Stopped, EIP not bound; the guard's state is empty
        self.st = store.SiteState(deployed_instance_id="i-old")  # a rebuild in progress: a stale id
        self.steps_until("deployed")
        s = self.api.state()
        iid = list(s["instance"])[0]
        self.assertEqual(len(s["instance"]), 1)
        self.assertEqual(s["instance"][iid]["Status"], "Running")
        self.assertEqual([e["InstanceId"] for e in s["eip"].values()], [iid])
        self.assertEqual(len(self.runs.installs()), 1)

    def test_pause_between_steps(self):
        self.assertEqual(self.step(), "missing-1")
        flag = lambda: store.set_paused(self.data, "s1", True)
        # paused right after the base resources exist: the instance is not created
        self.assertEqual(self.step(Hooked(self.api, "AllocateEipAddress", flag)), "skip-paused")
        self.assertEqual(len(self.instances()), 0)
        store.set_paused(self.data, "s1", False)
        self.assertEqual(self.step(), "created")
        # paused right after the instance was started: no deploy
        self.assertEqual(self.step(Hooked(self.api, "StartInstance", flag)), "skip-paused")
        self.assertEqual(self.runs.installs(), [])
        self.assertEqual(self.step(), "skip-paused")
        store.set_paused(self.data, "s1", False)
        self.assertEqual(self.step(), "deployed")

    def test_deploy_failure_is_reported_and_retried(self):
        self.step(); self.step()
        self.runs = type("Bad", (Runs,), {"__call__": lambda s, argv, **kw: CompletedProcess(argv, 1, "", "boom")})()
        self.assertEqual(self.step(), "failed")
        self.assertNotEqual(self.st.deployed_instance_id, self.st.instance_id)
        self.assertTrue(any("重建失敗" in t for t in self.sent))
        self.runs = Runs()
        self.assertEqual(self.step(), "deployed")

    def test_payg_fallback_notifies(self):
        self.api = make_api(self.dir, {"no_stock": ["t1"]})
        self.step(); self.step()
        self.assertEqual(self.st.billing, "payg")
        self.assertEqual(len([t for t in self.sent if "按量" in t]), 1)

    def test_create_that_times_out_is_not_repeated(self):
        class CreatesThenTimesOut(Hooked):
            def call(s, product, action, **params):
                r = s.inner.call(product, action, **params)
                if action == "CreateInstance":
                    raise cloud.Transient("TimeoutExpired", "the CLI gave up, the service did not")
                return r

        class BlindOnce:  # DescribeInstances answers "none" once, as if the new instance were not visible yet
            def __init__(s, inner):
                s.inner, s.blind = inner, 1

            def call(s, product, action, **params):
                if action == "DescribeInstances" and s.blind:
                    s.blind -= 1
                    return {"Instances": {"Instance": []}}
                return s.inner.call(product, action, **params)

        self.step(); self.assertEqual(self.step(CreatesThenTimesOut(self.api, "x", None)), "api-error")
        self.assertEqual(len(self.instances()), 1)
        self.assertEqual(self.st.missing_streak, 0)  # reset BEFORE the call
        self.assertEqual(self.step(BlindOnce(self.api)), "missing-1")  # one empty answer is not enough
        self.assertEqual(len(self.instances()), 1)
        self.assertEqual(self.step(), "deployed")
        self.assertEqual(len(self.instances()), 1)

    def test_server_error_after_create_never_makes_a_second_instance(self):
        class Blind:
            def __init__(s, inner):
                s.inner = inner

            def call(s, product, action, **params):
                if action == "DescribeInstances":
                    return {"Instances": {"Instance": []}}
                return s.inner.call(product, action, **params)

        for blind in (False, True):
            self.setUp()
            self.st = store.SiteState(deployed_instance_id="i-old")
            failing = make_api(self.dir, {"fail_after_create": {"t1": "InternalError"}})
            self.step(failing)
            self.assertEqual(self.step(failing), "api-error")  # the service made it, then answered 5xx
            self.assertEqual([a[2] for a in failing.argvs].count("CreateInstance"), 1)  # no payg p1 attempt
            self.assertEqual(len(self.instances()), 1)
            if blind:  # the listing does not show it yet: two empty answers, then the same ClientToken again
                self.step(Blind(self.api)); self.step(Blind(self.api))
            self.steps_until("deployed")
            self.assertEqual(len(self.instances()), 1)
            self.assertEqual(self.st.instance_type, "t1")

    def test_repeated_create_returns_the_same_instance(self):
        class CreatesThenTimesOut(Hooked):
            def call(s, product, action, **params):
                r = s.inner.call(product, action, **params)
                if action == "CreateInstance":
                    raise cloud.Transient("TimeoutExpired", "x")
                return r

        class Blind:
            def __init__(s, inner):
                s.inner = inner

            def call(s, product, action, **params):
                if action == "DescribeInstances":
                    return {"Instances": {"Instance": []}}
                return s.inner.call(product, action, **params)

        self.step(); self.step(CreatesThenTimesOut(self.api, "x", None))
        self.step(Blind(self.api))
        self.step(Blind(self.api))  # two empty answers: it does try again, with the same ClientToken
        self.assertEqual(len(self.instances()), 1)

    def test_busy_site_is_left_alone(self):
        cl = Raising(AssertionError("no cloud call while another command holds the site"))
        with store.site_lock(self.data, "s1") as held:
            self.assertTrue(held)
            for _ in range(3):
                self.assertEqual(self.step(cl), "busy")
        self.assertEqual(cl.calls, [])
        self.assertEqual(self.step(), "missing-1")  # released: back to work

    def test_state_written_while_waiting_is_used(self):
        self.st = store.SiteState(deployed_instance_id="i-old")
        store.save(self.data, "s1", store.SiteState(deployed_instance_id="i-old", missing_streak=1))
        self.assertEqual(self.step(), "created")  # the saved streak of 1 counts, not the stale in-memory 0

    def test_never_set_up_site_is_left_alone(self):
        self.st = store.SiteState()
        for _ in range(3):
            self.assertEqual(self.step(), "not-set-up")
        self.assertEqual(self.api.state().get("instance", {}), {})
        self.assertEqual(self.api.state().get("vpc", {}), {})

    def test_instance_made_by_up_is_not_touched(self):
        self.st = store.SiteState()
        tag = {"Tag.1.Key": "rustptt-site", "Tag.1.Value": "s1"}
        self.api.call("ecs", "CreateInstance", InstanceType="t1", **tag)  # up created it, has not deployed yet
        self.set_status("Running")
        seen = []

        class Rec:
            def __init__(s, inner):
                s.inner = inner

            def call(s, product, action, **params):
                seen.append(action)
                return s.inner.call(product, action, **params)
        for _ in range(3):
            self.assertEqual(self.step(Rec(self.api)), "not-set-up")
        self.assertEqual(seen, [])
        self.assertEqual(self.runs.installs(), [])
        self.assertEqual(len(self.instances()), 1)

    def test_two_tagged_instances_pick_one_and_keep_it(self):
        tag = {"Tag.1.Key": "rustptt-site", "Tag.1.Value": "s1"}
        for reverse in (False, True):
            self.setUp()
            a = self.api.call("ecs", "CreateInstance", InstanceType="t1", **tag)["InstanceId"]
            b = self.api.call("ecs", "CreateInstance", InstanceType="t1", **tag)["InstanceId"]
            self.step_start = self.set_status("Running")
            self.st.instance_id = self.st.deployed_instance_id = a  # a is ours, b is the newer stray
            seen = []

            class Order:
                def __init__(s, inner):
                    s.inner = inner

                def call(s, product, action, **params):
                    seen.append(action)
                    r = s.inner.call(product, action, **params)
                    if action == "DescribeInstances" and reverse:
                        r["Instances"]["Instance"].reverse()
                    return r
            for _ in range(3):
                self.assertEqual(self.step(Order(self.api)), "ok")
                self.assertEqual(self.st.instance_id, a)
            self.assertNotIn("AssociateEipAddress", seen)
            self.assertEqual(set(seen), {"DescribeInstances"})
            self.assertEqual(len([t for t in self.sent if b in t]), 1)  # one notice, naming the extra
            self.assertEqual(len(self.instances()), 2)  # nothing deleted
            self.st.instance_id = ""  # unknown: the newest wins, in either order
            store.save(self.data, "s1", self.st)  # the watch reads the state from disk once it holds the lock
            self.step(Order(self.api))
            self.assertEqual(self.st.instance_id, b)


if __name__ == "__main__":
    unittest.main()
