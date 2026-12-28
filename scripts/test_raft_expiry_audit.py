import unittest

from raft_expiry_audit import verify


class ExpiryEvidence(unittest.TestCase):
    def setUp(self):
        self.lines = """expiry fixture SDK sha256 abc
isolated sample release
Raft leader 2
pre-cut SDK differences verified before projection 16
Raft leader 3
all Gates observed coordinator terms {(1, 2)}
registered per second {2: 16} last_s 2.1
authenticated per second {3: 16} last_s 3.2
difference per second {3: 16} last_s 3.3
recovered per second {3: 15, 4: 1} last_s 4.0
difference samples 16 p99_ms 12
submit samples 16 p99_ms 15
stable read cursors, unread advanced from 0 to 2 16
renewed accounts 48
PASS expired access recovery 16
identical applied prefixes across all voters through [81, 23]
PASS coordinator reconnect 16""".splitlines()

    def test_distinguishes_paths(self):
        self.assertEqual(verify(self.lines, "sample", "abc", False)["accounts"], 48)
        with self.assertRaises(ValueError):
            verify(self.lines, "sample", "abc", True)
        self.lines[3:3] = ["routed ingress classified writes on followers [1, 3]",
                           "PASS live topology 1 -> 3, rejected 2"]
        self.lines.insert(-2, "PASS follower-only bootstrap and ingress reconnect 16")
        self.assertEqual(verify(self.lines, "sample", "abc", True)["applied"], [81, 23])
        with self.assertRaises(ValueError):
            verify(self.lines, "sample", "abc", False)

    def test_rejects_partial_and_mixed_results(self):
        for old, new in (("sha256 abc", "sha256 def"), ("sample release", "older release"),
                         ("renewed accounts 48", "renewed accounts 47"),
                         ("renewed accounts 48", "renewed accounts 48\nrenewed accounts 48"),
                         ("leader 3", "leader 2"), ("(1, 2)", "(2, 2)"),
                         ("last_s 3.3", "last_s 3.1"), ("[81, 23]", "[81, 0]"),
                         ("{2: 16}", "{2: 15}"), ("before projection 16", "before projection 2")):
            with self.subTest(old=old), self.assertRaises(ValueError):
                verify("\n".join(self.lines).replace(old, new).splitlines(), "sample", "abc", False)
