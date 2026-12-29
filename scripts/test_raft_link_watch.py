from io import BytesIO
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from raft_link_watch import FILES, classify, observe, sample


class WatchTest(unittest.TestCase):
    def test_only_fixed_causes(self):
        for cause in ("owner", "gate_disconnect", "events_closed", "upstream_error",
                      "upstream_normal", "upstream_forced", "upstream_unknown", "upstream_timeout"):
            record = f"Msg ingress closed id=SessionId(4) cause={cause} private".encode()
            self.assertEqual(classify("raft-2", record), cause)
        for cause in ("upstream_disconnect", "renewal_failed", "retired"):
            record = f"Gate link ended slot=1 reason={cause}".encode()
            self.assertEqual(classify("gate-1", record), cause)
            self.assertIsNone(classify("gate-1", record + b"_unexpected"))
            self.assertIsNone(classify("driver-0", record))

    def test_unconfirmed_close_is_a_fixed_gate_event(self):
        line = b"Gate close unconfirmed slot=1"
        self.assertEqual(classify("gate-0", line), "close_unconfirmed")
        self.assertIsNone(classify("raft-1", line))
        self.assertIsNone(classify("gate-0", line + b" private"))

    def test_partial_record(self):
        stream = BytesIO(b"Gate link ended slot=0 reason=renewal_")
        self.assertEqual(sample("gate-0", stream), {})
        self.assertEqual(stream.tell(), 0)
        stream.seek(0, 2)
        stream.write(b"failed\n")
        stream.seek(0)
        self.assertEqual(sample("gate-0", stream), {"renewal_failed": 1})
        self.assertEqual(sample("gate-0", stream), {})

    def test_collect_after_unlink_without_exporting_payloads(self):
        with tempfile.TemporaryDirectory(dir="/tmp", prefix="pc-gate-") as tmp:
            root = Path(tmp).resolve()
            for key in FILES:
                (root / (key + ".log")).touch()
            (root / "gate-0.log").write_text("Gate gate-0 registered at private\n")
            with tempfile.TemporaryDirectory() as dest:
                output = Path(dest) / "events"

                def teardown(_):
                    (root / "driver-0.log").write_text(
                        "auto_reconnect: recoverable auth error code=10002; private\n"
                        "fixture renewed expired access for private\n"
                        "fixture refresh RPC failed for private\nError: SessionNotReady")
                    for path in root.iterdir():
                        path.unlink()
                    root.rmdir()

                with patch("raft_link_watch.time.sleep", side_effect=teardown):
                    observe(root, output)
                raw = output.read_text()
                self.assertNotIn("private", raw)
                first, last = map(json.loads, raw.splitlines())
                self.assertTrue(first["baseline"])
                self.assertEqual(first["events"], {"gate-0": {"registered": 1}})
                self.assertTrue(last["final"])
                self.assertEqual(last["events"]["driver-0"],
                                 dict(expired=1, renewed=1, refresh_failed=1, not_ready=1))
