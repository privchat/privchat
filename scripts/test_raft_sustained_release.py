import unittest

from raft_sustained_release import drained


class DrainTest(unittest.TestCase):
    def setUp(self):
        self.audit = dict(target=[11, 23], persisted=[11, 23],
                          applied={str(i): [11, 23] for i in range(1, 4)})
        self.sample = dict(sample_age_s=1, groups={
            str(i): dict(term=1, leader_id=i+1, disk_probe_ok=1, persisted_index=n,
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

    def test_batch_peaks_exclude_stale_samples(self):
        from copy import deepcopy
        from raft_sustained_release import backlog

        stale = deepcopy(self.sample)
        stale["sample_age_s"] = 6
        stale["groups"]["1"]["pending_entries"] = 999
        self.assertFalse(backlog([stale, self.sample])["backlog_observed"])
        self.sample["groups"]["0"].update(pending_entries=8, pending_bytes=350)
        newer = deepcopy(self.sample)
        newer["groups"]["0"].update(pending_entries=3, pending_bytes=600)
        result = backlog([{}, stale, self.sample, newer])
        self.assertEqual((result["batch_samples"], result["fresh_samples"]), (4, 2))
        self.assertTrue(result["backlog_observed"])
        self.assertEqual(result["sampled_peaks"], {
            "0": {"entries": 8, "bytes": 600}, "1": {"entries": 0, "bytes": 0}})
