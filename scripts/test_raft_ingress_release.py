import json
import unittest

from raft_ingress_release import verify
from raft_voter_comparison import measurement, summary


class IngressReport(unittest.TestCase):
    def setUp(self):
        self.lines = ["isolated sample release"]
        for w in range(4):
            self.lines.extend(json.dumps(dict(worker=w, round=r, p99_ms=51,
                                               submit_rpc_p99_ms=42, get_pts_p99_ms=6))
                              for r in range(1, 11))
            self.lines.append(f"group 1000 verified receiver rows 8000 p50/p95/p99_ms 20 40 48 worker {w}")
        self.lines.extend(["groups 4 verified messages/s 120", "PASS drained rss_KiB [1,2,3,4,5]",
                           "identical applied prefixes across all voters through [20,32]",
                           "PASS raft verified"])

    def test_worker_and_batch_statistics_are_separate(self):
        result = verify(self.lines, "sample")
        self.assertEqual(result["worker_p99_ms"], [48]*4)
        self.assertEqual(result["worst_batch"]["p99_ms"], 51)

    def test_incomplete_duplicate_or_invalid_measurements_fail(self):
        for i, value in ((0, "isolated another release"), (1, self.lines[2]),
                         (11, self.lines[22]), (-4, "groups 4 verified messages/s nan"),
                         (-3, ""), (-2, ""), (-1, "")):
            with self.subTest(index=i), self.assertRaises(ValueError):
                lines = self.lines.copy()
                lines[i] = value
                verify(lines, "sample")

    def test_voter_count_and_balanced_order(self):
        def sample(n):
            lines = ["group listeners 2 initial_rss_KiB []"]
            if n == 5:
                lines.append("Raft initial voters 5")
            for line in self.lines:
                if line.startswith("{"):
                    logs = {str(i): {"0": {}, "1": {}} for i in range(1, n + 1)}
                    line = json.dumps(dict(json.loads(line), rss_kib=[1]*(n+2), load_1m=3,
                                           projection_sample=dict(journal_voters=logs)))
                lines.append(line)
            return lines

        a = measurement(sample(3), "sample", 3)
        b = measurement(sample(5), "sample", 5)
        self.assertEqual(summary([a, b, b, a])["5"]["median_worker_p99_ms"], 48)
        self.assertEqual(b["peak_rss_kib"], 7)
        for rows in ([a,b], [a,b,a,b]):
            with self.assertRaises(ValueError):
                summary(rows)
        with self.assertRaises(ValueError):
            measurement(sample(3), "sample", 5)
        lines = sample(5)
        row = json.loads(lines[3])
        del row["projection_sample"]["journal_voters"]["5"]["1"]
        lines[3] = json.dumps(row)
        with self.assertRaisesRegex(ValueError, "missing WAL group"):
            measurement(lines, "sample", 5)
        del row["projection_sample"]["journal_voters"]["5"]
        lines[3] = json.dumps(row)
        with self.assertRaisesRegex(ValueError, "incomplete voter"):
            measurement(lines, "sample", 5)
