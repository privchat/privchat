from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from raft_frozen_ingress import counters, KEYS


class WaitEvidence(unittest.TestCase):
    def test_only_complete_node_local_counters_are_accepted(self):
        with TemporaryDirectory() as temp:
            path = Path(temp) / "metrics.prom"
            rows = [f'privchat_raft_route_wait_{k}{{cluster="fixture",region="local",node="2"}} 1'
                    for k in sorted(KEYS)]
            path.write_text("\n".join(["unrelated 3", *rows]))
            self.assertEqual(counters(path, 2), dict.fromkeys(KEYS, 1))
            with self.assertRaises(ValueError):
                counters(path, 1)
            for invalid in (rows[1:], rows + rows[:1], rows[:-1] + [rows[-1][:-1] + "-1"]):
                path.write_text("\n".join(invalid))
                with self.assertRaises(ValueError):
                    counters(path, 2)
