import unittest

from raft_routed_soak import gate_evidence, route_series


class RouteAudit(unittest.TestCase):
    seeds = ["127.0.0.1:1001", "127.0.0.1:1002"]

    def setUp(self):
        self.log = []
        for i, seed in enumerate(self.seeds):
            self.log += ["Msg topology term=7", f"Gate gate-0 registered at {seed}",
                         f"Gate pool first session slot={i}"]

    def test_direct_rejects_reconnection_and_follower_registration(self):
        direct = self.log[:3]
        self.assertEqual(gate_evidence(direct, 0, self.seeds[:1]), 7)
        for lines in (direct[:-1], direct + direct, direct + ["Gate close unconfirmed slot=0"],
                      [direct[0], self.log[4], direct[2]]):
            with self.assertRaises(ValueError):
                gate_evidence(lines, 0, self.seeds[:1])

    def test_pool_must_use_both_links_without_replacement(self):
        self.assertEqual(gate_evidence(self.log, 0, self.seeds), 7)
        for lines in (self.log[:-1], self.log + self.log[:3], self.log + ["Gate link ended slot=0"],
                      self.log + ["Gate close unconfirmed slot=1"], ["Msg topology term=8"] + self.log[1:],
                      self.log[:4] + self.log[1:2] + self.log[5:]):
            with self.subTest(lines=lines), self.assertRaises(ValueError):
                gate_evidence(lines, 0, self.seeds)

    def test_no_empty_direct_or_changed_route_series(self):
        def row(**changes):
            path = dict(term=7, leader=1, slots_per_gate=[2, 2], classified=[2, 3], directory=True)
            return {"raft_audit": {"routed": {**path, **changes}}}

        self.assertEqual(route_series([row(), row()])["term"], 7)
        for rows in ([], [{"raft_audit": {}}], [row(), row(term=8)], [row(term=False)], [row(directory=False)], [row(directory=1)],
                     [row(slots_per_gate=[2, 1])], [row(classified=[2, 2])],
                     [row(classified=[2])], [row(classified=[1, 2])], [row(leader=4)]):
            with self.subTest(rows=rows), self.assertRaises(ValueError):
                route_series(rows)
