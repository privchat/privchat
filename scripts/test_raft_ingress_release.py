import json
import unittest

from raft_ingress_release import verify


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
