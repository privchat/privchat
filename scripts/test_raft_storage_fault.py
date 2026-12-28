"""The corruption drill may only touch a private copy of a stopped WAL."""
import hashlib
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from raft_storage_fault import check_offline, damage


class OfflineDrill(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name)/"raft.wal"
        self.content = bytes(range(96)) + b"PCWAL001"
        self.path.write_bytes(self.content)

    def test_only_last_complete_tag_byte_changes(self):
        with patch("raft_storage_fault.Journal") as journal:
            journal.return_value.applied = 1
            journal.return_value.stable = 96
            original, digest = damage(self.path)
        self.assertEqual(original.read_bytes(), self.content)
        self.assertEqual(hashlib.sha256(self.content).digest(), digest)
        self.assertFalse(original.samefile(self.path))
        self.assertEqual(self.path.read_bytes(), self.content[:95] + bytes([95 ^ 1]) + b"PCWAL001")

    def test_refuse_foreign_directory(self):
        with self.assertRaisesRegex(ValueError, "foreign fixture"):
            check_offline(self.path.parent, {}, None)

    def test_refuse_alias_and_previous_backup(self):
        link = self.path.with_name("other")
        link.symlink_to(self.path)
        with self.assertRaisesRegex(ValueError, "unexpected WAL"):
            damage(link)
        link.unlink()
        os.link(self.path, link)
        with self.assertRaisesRegex(ValueError, "unexpected WAL"):
            damage(self.path)
        link.unlink()
        self.path.with_name("offline-original.wal").write_bytes(b"old")
        with patch("raft_storage_fault.Journal") as journal:
            journal.return_value.applied = 1
            journal.return_value.stable = 96
            with self.assertRaisesRegex(ValueError, "backup collision"):
                damage(self.path)
        self.assertEqual(self.path.read_bytes(), self.content)
