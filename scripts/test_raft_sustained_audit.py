import json
import unittest

from raft_sustained_audit import verify
from raft_sustained_release import backlog


class SustainedAuditTest(unittest.TestCase):
    def setUp(self):
        self.sample = dict(sample_age_s=1, groups={
            "0": dict(pending_entries=1, pending_bytes=15),
            "1": dict(pending_entries=0, pending_bytes=0)})
        self.target = [180, 12001]
        self.drain = dict(audit_ms=1800,
                          ingress=dict(leader=1, term=2, slots_per_gate=[2, 2], classified=[2, 3]),
                          samples=[dict(sample_ns=i, terms=[[1, 2], [3, 4]], target=self.target,
                                        applied={str(j): self.target for j in (1, 2, 3)},
                                        persisted=self.target, pending={"0": [0, 0], "1": [0, 0]})
                                   for i in (10, 20)])

        for sample in self.drain["samples"]:
            sample["metrics"] = dict(sample_age_s=1, groups={
                str(i): dict(leader_id=node, term=term, disk_probe_ok=1,
                             persisted_index=n, applied_index=n, committed_index=n,
                             pending_entries=0, pending_bytes=0, inflight_writes=0,
                             throttled=0, disk_throttled=0, wal_index_throttled=0,
                             projection_consecutive_failures=0)
                for i, ((node, term), n) in enumerate(zip(sample["terms"], self.target))})

    def test_replay_drain_metrics(self):
        metrics = self.drain["samples"][1]["metrics"]
        for field, bad in (("disk_probe_ok", 0), ("pending_bytes", False), ("term", 5),
                           ("inflight_writes", 1), ("persisted_index", 12000)):
            group = metrics["groups"]["1"]
            old, group[field] = group[field], bad
            with self.subTest(field=field), self.assertRaises(ValueError):
                verify(self.log(), "test")
            group[field] = old
        metrics["sample_age_s"] = 6
        with self.assertRaises(ValueError):
            verify(self.log(), "test")

    def test_invalid_backlog(self):
        for bad in (-1, True, float("nan")):
            self.sample["groups"]["0"]["pending_entries"] = bad
            with self.assertRaises(ValueError):
                backlog([self.sample])

    def log(self):
        rows = [json.dumps(dict(worker=w, round=r, p99_ms=1100 if r == 1 else 900,
                                latency_us=[10000]*50 + [20000]*45 + [900000]*3
                                + [1100000 if r == 1 else 900000]*2, projection_sample=self.sample))
                for r in range(1, 31) for w in range(4)]
        totals = [f"group 3000 verified receiver rows 24000 p50/p95/p99_ms 10 20 900 worker {w}"
                  for w in range(4)]
        return ["routed drain test rounds_per_worker=30", "isolated test release", "Raft leader 1",
                *rows, *totals, "PASS drained rss_KiB [1,2,3,4,5]",
                "batch backlog " + json.dumps(backlog([self.sample] * 120)),
                "stable drain " + json.dumps(self.drain),
                "identical applied prefixes across all voters through " + json.dumps(self.target),
                "PASS raft verified"]

    def test_worker_budget_distinct_from_batch(self):
        self.assertEqual(verify(self.log(), "test")["worst_batch_p99_ms"], 1100)

    def test_missing_or_invalid_evidence(self):
        lines = self.log()
        for bad in (lines[:-1], lines[:3] + lines[4:], lines[:3] + [lines[7]] + lines[4:],
                    [s.replace("900 worker", "899 worker") for s in lines],
                    [s.replace("latency_us", "missing") for s in lines],
                    [s.replace("900 worker", "1000 worker") for s in lines],
                    [s.replace("rounds_per_worker=30", "rounds_per_worker=1") for s in lines],
                    [s.replace("stable drain", "missing") for s in lines]):
            with self.assertRaises(ValueError):
                verify(bad, "test")

    def test_idle_or_stale_is_not_drain_evidence(self):
        self.sample["sample_age_s"] = 6
        with self.assertRaisesRegex(ValueError, "no observed backlog"):
            verify(self.log(), "test")
        self.sample["sample_age_s"] = 0
        self.sample["groups"]["0"] = self.sample["groups"]["1"]
        with self.assertRaisesRegex(ValueError, "no observed backlog"):
            verify(self.log(), "test")

    def test_unstable_or_incomplete_drain(self):
        for change in (dict(sample_ns=10), dict(terms=[[1, 2], [3, 5]]), dict(applied={}),
                       dict(persisted=[180, 12000]), dict(pending={"0": [0, 1], "1": [0, 0]})):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.drain["samples"][1] = dict(self.drain["samples"][0], sample_ns=20) | change
                verify(self.log(), "test")
