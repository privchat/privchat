import hashlib
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest

from raft_prefix_audit import compare


def entry(i, ctx=b""):
    return bytes([16, 1, 24, i, 50, len(ctx)]) + ctx


def archive(root, first, rows):
    header = json.dumps(["privchat-archive-v1", "g", first, first+len(rows)-1]).encode()
    data = b"".join(len(b).to_bytes(4, "big")+b for b in [header, *rows])
    digest = hashlib.sha256(data).digest()
    (root / (digest.hex()+".raft")).write_bytes(data)
    return digest


class Prefix(unittest.TestCase):
    def test_compare_different_compaction_points_and_reject_damage(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            first = archive(root, 1, [entry(1)])
            second = entry(2, b"pg-checkpoint-v1"+(1).to_bytes(8, "big")+first)
            last = archive(root, 2, [second, entry(3)])
            compact = SimpleNamespace(floor=3, applied=4, entries={4: entry(4)},
                                      anchor={1: b"g"+bytes(16)+last, 2: bytes([16, 3, 24, 1])})
            full = SimpleNamespace(floor=0, applied=4, entries={1: entry(1), 2: second,
                                                                3: entry(3), 4: entry(4)})
            self.assertEqual(compare([compact, full], root, 4)["floors"], [3, 0])
            with self.assertRaisesRegex(ValueError, "not applied"):
                compare([compact, full], root, 5)
            for group, owner, reason in [(b"g", bytes([1])*16, "different certificates"),
                                         (b"z", bytes(16), "different certificates")]:
                changed = SimpleNamespace(**vars(compact))
                changed.anchor = {**compact.anchor, 1: group+owner+last}
                with self.assertRaisesRegex(ValueError, reason):
                    compare([compact, changed], root, 4)
            full.entries[3] = entry(3, b"different")
            with self.assertRaisesRegex(ValueError, "index 3"):
                compare([compact, full], root, 4)
            with (root / (first.hex()+".raft")).open("ab") as stream:
                stream.write(b"x")
            with self.assertRaisesRegex(ValueError, "hash mismatch"):
                compare([compact, full], root, 4)
