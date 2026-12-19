import unittest

from rustptt_guard import notify


class NotifyTest(unittest.TestCase):
    def setUp(self):
        import tempfile
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.now = 1000.0
        self.posts = []

    def make(self, post=None):
        return notify.Notifier("TOK", "42", self.tmp.name, clock=lambda: self.now,
                               post=post or (lambda url, data: self.posts.append((url, data))))

    def test_notify_dedupes_30min(self):
        n = self.make()
        self.assertTrue(n.send("gone", "hello"))
        self.assertEqual(self.posts[0][0], "https://api.telegram.org/botTOK/sendMessage")
        self.assertEqual(self.posts[0][1], {"chat_id": "42", "text": "hello"})
        self.now += 1799
        self.assertFalse(n.send("gone", "hello"))
        self.assertTrue(self.make().send("other", "x"))  # different key
        self.now += 2  # 1801 since the first send
        self.assertTrue(self.make().send("gone", "hello"))  # new instance: persisted
        self.assertEqual(len(self.posts), 3)

    def test_notify_failure_is_quiet(self):
        def boom(url, data):
            raise OSError("net down " + url)

        n = self.make(boom)
        with self.assertLogs("rustptt_guard", "WARNING") as cm:
            self.assertFalse(n.send("k", "t"))
        self.assertNotIn("TOK", "".join(cm.output))
        # a failed send must not start the dedupe window
        self.assertTrue(self.make().send("k", "t"))

    def test_notify_state_io_never_raises(self):
        import os
        import pathlib
        n = notify.Notifier("TOK", "42", os.path.join(self.tmp.name, "missing-dir"),
                            clock=lambda: 1.0, post=lambda url, data: self.posts.append(1))
        self.assertTrue(n.send("k", "t"))  # unwritable state: still sent, no exception
        pathlib.Path(self.tmp.name, "notify.json").write_text("[1, 2]")  # valid JSON, not a dict
        self.assertTrue(self.make().send("k", "t"))


if __name__ == "__main__":
    unittest.main()
