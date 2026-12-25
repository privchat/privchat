import contextlib
import io
import os
from pathlib import Path
import tempfile
import unittest
from types import SimpleNamespace

from gate_burst_io import BurstIO, journal_paths


class BurstMetadataTests(unittest.TestCase):
    def test_match_only_live_workers_and_reject_ambiguity(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            clients = [(None, SimpleNamespace(pid=23), [])]
            for pid in (23, 123):
                for role in ("alice", "bob", "charlie"):
                    folder = root/f"privchat-rust-accounts-77-{pid}"/role/"users"/"77"
                    folder.mkdir(parents=True)
                    (folder/"privchat.db").touch()
            with self.assertRaisesRegex(AssertionError, "no Raft"):
                journal_paths(root, clients)
            db = root/"node-1"/"group-1"/"raft.wal"
            db.parent.mkdir(parents=True)
            db.touch()
            paths = journal_paths(root, clients)
            self.assertEqual(len(paths),4)
            self.assertEqual(paths["node-1/group-1/raft.wal"],db)
            self.assertIn("privchat-rust-accounts-77-23",paths["sdk-0-alice"].parts)
            extra = paths["sdk-0-alice"].parents[1]/"78"/"privchat.db"
            extra.parent.mkdir()
            extra.touch()
            with self.assertRaisesRegex(AssertionError, "expected one"):
                journal_paths(root, clients)

    def test_sample_metadata_without_exposing_path_or_ids(self):
        with tempfile.TemporaryDirectory() as directory:
            db = Path(directory)/"private-name"
            db.touch()
            monitor = BurstIO({"sdk-0-bob":db})
            monitor.origin = monitor.previous = 10
            monitor.sample(10.01)
            os.utime(db, (1,1))
            Path(str(db)+"-wal").write_bytes(b"x"*42)
            monitor.sample(10.02)
            monitor.sample(10.03)
            db.unlink()
            monitor.sample(10.04)
            self.assertEqual(monitor.events["sdk-0-bob"],[(20,42)])
            self.assertEqual(monitor.errors,{"sdk-0-bob"})
            with contextlib.redirect_stdout(io.StringIO()) as text:
                monitor.report([[(9876543,1234567,1000),(1234567,9876543,3000)]])
            self.assertIn("(1, 1, 4)",text.getvalue())
            for secret in ("private-name",directory,"9876543","1234567"):
                self.assertNotIn(secret,text.getvalue())
