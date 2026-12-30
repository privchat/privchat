import json
import unittest

from raft_recovery_release import PREFIX, positions, verify


class RecoveryRelease(unittest.TestCase):
    profile = "phase3-20261225233507"
    start = ["isolated " + profile + " release", "Raft leader 1"]
    done = "multi tcp None phase1,phase2,phase3 passed"

    def test_cold_requires_both_media_checks(self):
        before = "verified media WAL and single projection messages=1 refs=2"
        after = "verified media WAL and single projection messages=2 refs=4"
        lines = self.start + [
            PREFIX + "[10, 8, 16, 6]", before,
            "standalone Msg rejected each orphaned Raft metadata table",
            "cold restart refused empty PostgreSQL before creating cursors or replaying messages",
            "wrong log term rejected without partial generation changes",
            "Raft leader 2", "verified recovered WAL prefixes 12",
            "upgraded PG log IDs match retained entries",
            "all voters restarted verified original commits and new writes",
            PREFIX + "[11, 9, 17, 7]", after,
            "cold restart refused conflicting system account before Gate ingress",
            "multi tcp None phase1,phase2,phase3,phase4,phase42 passed",
        ]
        self.assertEqual(verify(lines, self.profile, "cold"), [11, 9, 17, 7])
        for bad in ([s for s in lines if s != before], [s for s in lines if s != after],
                    lines[:-1] + [self.done], [before] + lines):
            with self.assertRaises(ValueError):
                verify(bad, self.profile, "cold")

    def test_timeout_requires_exact_outcome_without_election(self):
        common = self.start + [
            "multi interrupt clients_per_listener=32",
            "SDK received ACK before PostgreSQL COMMIT",
            "SDK verified GetDifference before PostgreSQL COMMIT",
            "verified stalled projection metrics",
            "stalled projector triggered backpressure",
        ]
        sync = "COMMIT flushed on standby, writer still waiting for SyncRep"
        outcome = "projection timed out, retired socket, recovered ACK without election, dispatch attempts "
        for case, count in [("timeout-committed", "1"), ("timeout-rollback", "3")]:
            lines = common + ([sync] if count == "1" else []) + [
                outcome + count, "two consecutive idle samples on 3 processes", PREFIX + "[38]", "PASS"]
            self.assertEqual(verify(lines, self.profile, case), [38])
            for index in range(len(lines)):
                with self.subTest(case=case, index=index), self.assertRaises(ValueError):
                    verify(lines[:index] + lines[index+1:], self.profile, case)
            for extra in ["Raft leader 2", sync, outcome + "2"]:
                with self.assertRaises(ValueError):
                    verify(lines[:-1] + [extra, "PASS"], self.profile, case)
            other = "timeout-committed" if count == "3" else "timeout-rollback"
            with self.assertRaises(ValueError):
                verify(lines, self.profile, other)

    def test_isolated_shard_and_quorum_are_distinct(self):
        lines = self.start + [PREFIX + "[2, 4]",
                              "shard pause verified 2 ms 1201 stable terms 1 2",
                              "shard replacement verified 1 term 3 observed ms 2300",
                              "independent shard failover 2 coordinator unchanged 1 no Gate reconnect",
                              PREFIX + "[3, 5]", self.done]
        self.assertEqual(verify(lines, self.profile, "shard"), [3, 5])
        for bad in [lines[:-1], lines + lines, lines[:2] + lines[3:],
                    lines[:3] + lines[4:], lines[:2] + lines[2:4][::-1] + lines[4:],
                    [s.replace("1201", "1199") for s in lines],
                    [s.replace("term 3", "term 2") for s in lines],
                    [s.replace("2300", "20001") for s in lines],
                    [s.replace("replacement verified 1", "replacement verified 2") for s in lines],
                    [s.replace("failover 2", "failover 1") for s in lines],
                    [s.replace("[3, 5]", "[3, 4]") for s in lines]]:
            with self.assertRaises(ValueError):
                verify(bad, self.profile, "shard")
        # The original leader may legitimately win a new term after quorum returns.
        lines = self.start + ["Raft leader 1", "quorum lost, writer stopped, quorum restored",
                              PREFIX + "[2, 4, 1, 6]", self.done]
        self.assertEqual(verify(lines, self.profile, "quorum"), [2, 4, 1, 6])
        with self.assertRaises(ValueError):
            verify(lines, self.profile + "0", "quorum")

    def test_all_partitions_must_advance_or_hold(self):
        for value in [[], [4], [4, True], [4, 0], [4, 2], [1, 8], [4, "6"]]:
            with self.assertRaises(ValueError):
                positions([PREFIX + "[2, 4]", PREFIX + json.dumps(value)], 2)

    def test_rolling_checks_each_pair_and_history(self):
        lines = self.start + ["Raft leader 3"] + [
            f"verified majority write without voter {voter} {i} -> {i+1}"
            for i, voter in enumerate([2, 3, 1], 1)]
        lines += [PREFIX + json.dumps([i]*4) for i in range(1, 9)]
        lines += ["verified WAL writes after rolling restart"]
        self.assertEqual(verify(lines, self.profile, "rolling"), [8]*4)
        for src, dst in [("voter 3", "voter 2"), ("1 -> 2", "1 -> 3"),
                         ("leader 3", "leader 1"), ("3 -> 4", "3 -> 3")]:
            with self.assertRaises(ValueError):
                verify([s.replace(src, dst) for s in lines], self.profile, "rolling")

    def test_replacement_matches_intended_role_and_keeps_acks(self):
        lines = self.start + [
            "stale follower restored through checkpoint 3",
            "learner caught up and joint consensus completed [1, 3, 4]",
            "replacement WAL progress 1 -> 2",
            "Raft leader 3",
            "verified recovered WAL prefixes 6",
            "verified refresh metadata, durable revocation and active renewal",
            "verified original friendship states and sync versions 30",
            "2|701 verified original commits and new writes",
            "verified 400 durable receipts after replacement and cold restart",
            "stale PG rejected without partial cursor changes",
        ] + [PREFIX + json.dumps([i, i]) for i in range(1, 6)] + [self.done]
        self.assertEqual(verify(lines, self.profile, "voter"), [5, 5])
        with self.assertRaises(ValueError):
            verify(lines, self.profile, "leader")
        marker = "replacement leader 2 registered gates 2"
        leader = lines[:3] + ["Raft leader 2", marker,
            "learner caught up and joint consensus completed [2, 3, 4]"] + lines[4:]
        self.assertEqual(verify(leader, self.profile, "leader"), [5, 5])
        for wrong in ["", marker[:-1]+"1", marker.replace("leader 2", "leader 3")]:
            with self.assertRaises(ValueError):
                verify([wrong if s == marker else s for s in leader], self.profile, "leader")
        for missing in ["verified 400", "stale PG", "replacement WAL", "verified recovered", PREFIX]:
            with self.assertRaises(ValueError):
                verify([s for s in lines if not s.startswith(missing)], self.profile, "voter")
