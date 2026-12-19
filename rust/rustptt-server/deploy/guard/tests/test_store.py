import os
import stat
import tempfile
import unittest
from pathlib import Path

from rustptt_guard import store


class StoreTest(unittest.TestCase):
    def test_store_roundtrip_mode_0600(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            self.assertEqual(store.load(d, "s1"), store.SiteState())
            st = store.SiteState(vpc_id="vpc-1", instance_id="i-1", billing="spot", missing_streak=2)
            store.save(d, "s1", st)
            self.assertEqual(store.load(d, "s1"), st)
            if os.name == "posix":
                self.assertEqual(stat.S_IMODE((d / "s1" / "state.json").stat().st_mode), 0o600)
            self.assertEqual([p.name for p in (d / "s1").iterdir()], ["state.json"])

    def test_site_lock_excludes_a_second_holder(self):
        with tempfile.TemporaryDirectory() as d:
            waits = []
            with store.site_lock(d, "s1") as first:
                self.assertTrue(first)
                with store.site_lock(d, "s1", wait=5, sleep=waits.append, clock=lambda: sum(waits)) as second:
                    self.assertFalse(second)
                self.assertTrue(waits)  # it did wait, then gave up
                with store.site_lock(d, "s2") as other:
                    self.assertTrue(other)  # sites are independent
            with store.site_lock(d, "s1") as again:
                self.assertTrue(again)

    def test_pause_flag(self):
        with tempfile.TemporaryDirectory() as d:
            d = Path(d)
            self.assertFalse(store.is_paused(d, "s1"))
            store.set_paused(d, "s1", True)
            self.assertTrue(store.is_paused(d, "s1"))
            self.assertFalse(store.is_paused(d, "s2"))
            store.set_paused(d, "s1", False)
            store.set_paused(d, "s1", False)
            self.assertFalse(store.is_paused(d, "s1"))


if __name__ == "__main__":
    unittest.main()
