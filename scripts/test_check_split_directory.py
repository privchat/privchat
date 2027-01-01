import unittest

from check_split_directory import check, inventory


def sample():
    peers, rows = [], []
    for role, name, count, mask in [(1, "gate", 2, 1), (2, "msg", 3, 17),
                                    (3, "file", 2, 6), (4, "logic", 1, 8)]:
        for i in range(count):
            address = f"127.0.0.1:{9000+len(rows)}"
            peers.append(dict(role=name, node=str(i), address=address, capabilities=mask))
            ready = (16 if i else 1) if role == 2 else mask
            rows.append([role, str(i), address, mask, ready, "live"])
    return dict(cluster="local", peers=peers), rows


class DirectoryTest(unittest.TestCase):
    def test_coordinator_moves(self):
        config, rows = sample()
        expected = inventory(config)
        self.assertEqual(check(expected, rows), [])
        rows[3][4] = 1
        self.assertIn("found 2", check(expected, rows)[0])
        rows[2][4] = 16
        self.assertEqual(check(expected, rows), [])
        rows[3][4] = 16
        self.assertIn("found 0", check(expected, rows)[0])

    def test_unavailable(self):
        config, rows = sample()
        expected = inventory(config)
        for i in range(len(rows)):
            self.assertTrue(check(expected, rows[:i] + rows[i+1:]))
            for field, value in [(2, "wrong"), (3, 0), (4, 0), (5, "expired"),
                                 (5, "draining"), (5, "retired")]:
                changed = rows[i].copy()
                changed[field] = value
                self.assertTrue(check(expected, rows[:i] + [changed] + rows[i+1:]))

    def test_stray_node(self):
        config, rows = sample()
        expected = inventory(config)
        rows.append([2, "extra", "address", 17, 16, "expired"])
        self.assertEqual(check(expected, rows), [])
        rows[-1][-1] = "live"
        self.assertTrue(check(expected, rows))

    def test_invalid_manifest(self):
        config, _ = sample()
        peers = config["peers"]
        for invalid in [peers[:-1], peers + peers[:1], peers[1:],
                        [dict(peers[0], capabilities=17)] + peers[1:]]:
            with self.assertRaises(ValueError):
                inventory(dict(config, peers=invalid))
