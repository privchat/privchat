import unittest

from directory_fixture import verify_projection_log


class ProjectionEvidence(unittest.TestCase):
    def test_requires_both_terms_and_exact_recovery(self):
        lines = [
            "Raft leader 1",
            "quorum applied, PostgreSQL projection pending",
            "Raft leader 3",
            "replayed unread 1",
            "lost ACK, SIGKILL, recovered same ID, one commit, read reconciled 4.5",
            "two consecutive idle samples on 3 processes",
            "identical applied prefixes across all voters through [7, 5]",
            "remote projection verified [[1,[2,9]],[3,[4,10]]]",
        ]
        self.assertEqual(verify_projection_log(lines)["recovery_s"], 4.5)
        for i in range(len(lines)):
            with self.assertRaises(ValueError):
                verify_projection_log(lines[:i] + lines[i+1:])
            with self.assertRaises(ValueError):
                verify_projection_log(lines + [lines[i]])
        with self.assertRaises(ValueError):
            verify_projection_log(lines[::-1])
        for old, new in [("unread 1", "unread 0"), ("4.5", "60"), ("4.5", "nan"), ("leader 3", "leader 1"),
                         ("3,[4", "2,[4"), ("4,10", "4,9"), ("4,10", "2,11"),
                         ("2,9", "true,9"), ("4,10", "11")]:
            with self.assertRaises(ValueError):
                verify_projection_log([s.replace(old, new) for s in lines])
