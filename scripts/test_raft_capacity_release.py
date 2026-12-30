import json
import unittest

from raft_capacity_release import burst, short
from raft_recovery_release import PREFIX


def scenario(groups, *lines):
    return ["isolated test release", *lines, "PASS drained rss_KiB [1]",
            PREFIX + json.dumps([1] * groups), "PASS raft verified"]


def capacity():
    return (scenario(2, "connected 1000 ramp_s 1", "responses 1000 elapsed_s 1",
                     "connected 5000 ramp_s 1", "responses 5000 elapsed_s 1",
                     "connected 10000 ramp_s 1", "responses 10000 elapsed_s 1",
                     "cycle 1 responses 10000", "cycle 1 drained_rss_KiB [1]",
                     "connected 10000 ramp_s 1", "cycle 2 responses 10000", "cycle 2 drained_rss_KiB [1]",
                     "connected 10000 ramp_s 1", "cycle 3 responses 10000", "cycle 3 drained_rss_KiB [1]")
            + scenario(2, *(json.dumps(dict(worker=w, round=r, p99_ms=1200 if r == 1 else 99,
                                      latency_us=[20000]*50 + [30000]*45 + [99000]*3
                                      + [1200000 if r == 1 else 99000]*2))
                            for w in range(4) for r in range(1, 11)),
                       *(f"group 1000 verified receiver rows 8000 p50/p95/p99_ms 20 30 99 worker {w}"
                         for w in range(4)))
            + scenario(2, "peak=2048 responses 2048 closed 152 timed_out 0",
                       "fixed relay retained during interruption and registration recovery")
            + ["Raft capacity failures 0/3"])


class Capacity(unittest.TestCase):
    def test_worker_and_batch_are_distinct(self):
        self.assertEqual(short(capacity(), "test"),
                         dict(worker_p99_ms=[99]*4, worst_batch_p99_ms=1200))
        for prefix in ("cycle 3 ", "group 1000 ", "fixed relay", PREFIX, "PASS raft"):
            with self.subTest(prefix=prefix), self.assertRaises(ValueError):
                short([s for s in capacity() if not s.startswith(prefix)], "test")

    def test_each_cycle_requires_responses_before_drain(self):
        for n in range(1, 4):
            lines = capacity()
            i = lines.index(f"cycle {n} responses 10000")
            for replacement in ([], [f"cycle {n} responses 9999"], [lines[i]] * 2):
                with self.subTest(n=n, replacement=replacement), self.assertRaises(ValueError):
                    short(lines[:i] + replacement + lines[i+1:], "test")
            lines[i], lines[i+1] = lines[i+1], lines[i]
            with self.assertRaises(ValueError):
                short(lines, "test")

    def test_repeated_and_slow(self):
        lines = capacity()
        i = next(i for i, s in enumerate(lines) if s.startswith("{"))
        lines[i] = lines[i+1]
        with self.assertRaises(ValueError):
            short(lines, "test")
        with self.assertRaises(ValueError):
            short([s.replace("99 worker 2", "1000 worker 2") for s in capacity()], "test")

    def test_short_rejects_forged_percentiles_within_budget(self):
        for old, new in (("99 worker 1", "90 worker 1"), ("20 30 99", "19 30 99"),
                         ("latency_us", "missing")):
            with self.assertRaises(ValueError):
                short([s.replace(old, new) for s in capacity()], "test")

    def test_burst_checks_every_run(self):
        lines = []
        for r in range(1, 4):
            for g in (1, 4):
                lines.extend([f"Raft burst round {r}/3 groups={g}", "isolated test release",
                              "unaffected senders finished within 12s 3 actual_hold_s 12",
                              "400 submits incl. PTS fetch, p50/p95/p99/max ms 1 2 3 4",
                              "verified 400 durable IDs, PTS and dispatch rows",
                              f"verified WAL phases before voter groups {3*g}",
                              f"verified WAL phases after voter groups {3*g}",
                              "two consecutive idle samples on 3 processes",
                              PREFIX + json.dumps([2]*g), "PASS"])
        lines.append("Raft burst failures 0/6")
        self.assertEqual(len(burst(lines, "test")), 6)
        remote = []
        proof = "remote projection verified durable burst 400"
        for line in lines:
            if line == "PASS":
                remote.append("remote first delivery receipts 351")
                remote.append("remote notice handoffs 330")
                remote.append(proof)
            remote.append(line)
        self.assertEqual(len(burst(remote, "test", remote=True)), 6)
        with self.assertRaises(ValueError):
            burst(remote, "test")
        self.assertEqual(burst(remote, "test", remote=True)[0]["first_delivery_receipts"], 351)
        i = remote.index("remote first delivery receipts 351")
        for bad in [[], ["remote first delivery receipts 0"], ["remote first delivery receipts 401"],
                    [remote[i], remote[i]]]:
            with self.assertRaises(ValueError):
                burst(remote[:i] + bad + remote[i+1:], "test", remote=True)
        j = remote.index("remote notice handoffs 330")
        for bad in [[], ["remote notice handoffs 0"], ["remote notice handoffs 352"], [remote[j]]*2]:
            with self.assertRaises(ValueError):
                burst(remote[:j] + bad + remote[j+1:], "test", remote=True)
        remote.remove(proof)
        with self.assertRaises(ValueError):
            burst(remote, "test", remote=True)
        for index in (1, 2, 3, 4, 5, 6, 7, 8, 9):
            with self.subTest(index=index), self.assertRaises(ValueError):
                burst(lines[:index] + lines[index+1:], "test")
