import unittest

from raft_sustained_release import drained


class DrainTest(unittest.TestCase):
    def setUp(self):
        self.audit = dict(target=[11, 23], persisted=[11, 23],
                          applied={str(i): [11, 23] for i in range(1, 4)})
        self.sample = dict(sample_age_s=1, groups={
            str(i): dict(leader_id=i+1, disk_probe_ok=1, persisted_index=n,
                         applied_index=n, committed_index=n, pending_entries=0,
                         pending_bytes=0, inflight_writes=0, throttled=0,
                         disk_throttled=0, wal_index_throttled=0,
                         projection_consecutive_failures=0)
            for i, n in enumerate([11, 23])})

    def test_distinct_group_leaders(self):
        self.assertTrue(drained(self.audit, self.sample, 1))
        self.assertFalse(drained(self.audit, self.sample, 2))

    def test_lagging_voter(self):
        self.audit["applied"]["3"][1] -= 1
        self.assertFalse(drained(self.audit, self.sample, 1))

    def test_stale_metrics(self):
        self.sample["sample_age_s"] = 6
        self.assertFalse(drained(self.audit, self.sample, 1))

    def test_postgres_lag(self):
        self.audit["persisted"][0] -= 1
        self.assertFalse(drained(self.audit, self.sample, 1))

    def test_pending_or_throttled(self):
        for key in ("pending_bytes", "pending_entries", "throttled", "inflight_writes"):
            with self.subTest(key=key):
                self.sample["groups"]["1"][key] = 1
                self.assertFalse(drained(self.audit, self.sample, 1))
                self.sample["groups"]["1"][key] = 0
