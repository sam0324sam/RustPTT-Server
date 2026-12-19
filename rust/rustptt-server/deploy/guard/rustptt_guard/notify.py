"""Telegram notifier with per-key dedupe. Failures are logged, never raised."""
import json
import logging
import time
import urllib.parse
import urllib.request
from pathlib import Path

log = logging.getLogger("rustptt_guard")


def _post(url, data):
    body = urllib.parse.urlencode(data).encode()
    urllib.request.urlopen(urllib.request.Request(url, data=body), timeout=15).read()


class Notifier:
    def __init__(self, token, chat_id, state_dir, clock=time.time, post=_post, api_base="https://api.telegram.org"):
        self.token, self.chat_id, self.clock, self.post, self.api_base = token, chat_id, clock, post, api_base
        self.path = Path(state_dir) / "notify.json"

    def send(self, key, text, dedupe_s=1800) -> bool:
        try:
            seen = json.loads(self.path.read_text())
        except (OSError, ValueError):
            seen = {}
        if not isinstance(seen, dict):
            seen = {}
        now = self.clock()
        if now - seen.get(key, -dedupe_s - 1) < dedupe_s:
            return False
        try:
            self.post(f"{self.api_base}/bot{self.token}/sendMessage", {"chat_id": self.chat_id, "text": text})
        except Exception as e:  # never log the exception text: it may carry the token URL
            log.warning("telegram send failed (%s): %s", key, type(e).__name__)
            return False
        seen[key] = now
        try:
            self.path.write_text(json.dumps(seen))
        except OSError as e:
            log.warning("notify state not saved: %s", type(e).__name__)
        return True
