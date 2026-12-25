import unittest

from raft_fault_release import verify


class FaultRelease(unittest.TestCase):
    profile = "phase3-20261225233507"
    evidence = [
        "isolated " + profile + " release",
        "Raft leader 1",
        "multi interrupt clients_per_listener=32",
        "SDK received ACK before PostgreSQL COMMIT",
        "retry matched original ACK before SQL registry projection",
        "SDK verified GetDifference before PostgreSQL COMMIT",
        "stalled projector triggered backpressure",
        "COMMIT flushed on standby, writer still waiting for SyncRep",
        "promoted PostgreSQL already contains ACK and advanced cursor",
        "Raft leader 2",
        "independent write survived coordinator replacement",
        "same-channel pending ACKs projected exactly once after failover",
        "recovered one message, commit and outbox with original ACK, commit insert attempts 0",
        "same ID and PTS after losing leader during projection",
        "two consecutive idle samples on 3 processes",
        "both restarted Gates registered with the discovered coordinator while the only seed was offline",
        "identical applied prefixes across all voters through [1, 2, 3, 4]",
        "PASS",
    ]

    def test_reject_missing_evidence(self):
        self.assertEqual(verify(self.evidence, self.profile, "lost-receipt"), [1, 2, 3, 4])
        for i in range(len(self.evidence)):
            with self.subTest(i=i), self.assertRaises(ValueError):
                verify(self.evidence[:i] + self.evidence[i+1:], self.profile, "lost-receipt")

    def test_do_not_interchange_commit_outcomes(self):
        with self.assertRaises(ValueError):
            verify(self.evidence, self.profile, "uncommitted")
        for source, changed in [("attempts 0", "attempts 1"), ("[1, 2, 3, 4]", "[1, 2, 3]"),
                                ("leader 2", "leader 1"), ("[1, 2, 3, 4]", "[1, 0, 3, 4]"),
                                (self.profile, "phase3-20261225233508")]:
            with self.subTest(source=source), self.assertRaises(ValueError):
                verify([s.replace(source, changed) for s in self.evidence], self.profile, "lost-receipt")
