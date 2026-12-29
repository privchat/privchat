import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import Mock
from native_load import failure_snapshot, receipts


class NativeReceipts(unittest.TestCase):
    def test_matches_sql_column_order(self):
        self.assertEqual(receipts([[4, 12, 8], [5, 34, 2]], 2), ["12|4", "34|5"])

    def test_incomplete_gap_duplicate_and_bad_time(self):
        for second in ([], [[6, 34, 2]], [[5, 12, 2]], [[5, 34, -1]]):
            with self.assertRaises(ValueError):
                receipts([[4, 12, 8]] + second, 2)

    def test_failure_snapshot_retains_only_role_counts_and_exit_codes(self):
        with TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "gate-0.log").write_bytes(b"Gate secret registered at endpoint\nupstream_disconnect\n")
            (root / "raft-2.log").write_bytes(b"regional leader node=2\nraft projection failed: secret\n")
            (root / "raft-secret.log").write_bytes(b"panicked at secret")
            child = Mock()
            child.poll.return_value = 1
            data = failure_snapshot(root, [], [(root, child)])
            self.assertEqual(data["sender_exit"], [1])
            self.assertEqual(data["logs"]["gate-0"]["registrations"], 1)
            self.assertEqual(data["logs"]["gate-0"]["disconnects"], 1)
            self.assertEqual(data["logs"]["raft-2"]["projection_errors"], 1)
            self.assertNotIn("secret", repr(data))
