import unittest

from raft_marker_audit import audit


def sample(group=0, node=1, **changes):
    row = dict(
        flushes_total=20, replayable_total=11, full_completed_total=9,
        replay_completed_total=11, apply_completed_total=2, folded_apply_total=8,
        pending_apply_marker=1, wal_write_completed_total=10,
        wal_sync_completed_total=8, wal_replace_completed_total=2,
    )
    row.update(changes)
    return "".join(
        f'privchat_raft_journal_{key}{{cluster="dev",region="east",node="{node}",'
        f'group="{group}"}} {value}\n' for key, value in row.items()
    )


class MarkerAudit(unittest.TestCase):
    def test_busy_and_idle(self):
        identity, groups = audit(sample() + sample(1, pending_apply_marker=0,
                                                     folded_apply_total=9), 2)
        self.assertEqual(identity, ("dev", "east", 1))
        self.assertEqual(groups[1]["pending_apply_marker"], 0)

    def test_inconsistent_counters(self):
        for change in [
            dict(pending_apply_marker=2, folded_apply_total=7),
            dict(replay_completed_total=10), dict(folded_apply_total=7),
            dict(flushes_total=19), dict(replayable_total=10),
            dict(wal_write_completed_total=9), dict(wal_replace_completed_total=0),
            dict(wal_sync_completed_total=10, wal_write_completed_total=12),
            dict(apply_completed_total=-1),
        ]:
            with self.subTest(change=change), self.assertRaises(ValueError):
                audit(sample(**change), 1)

    def test_missing_or_mixed(self):
        for body in ["", sample(), sample() * 2, sample() + sample(1, 2),
                     sample() + sample(1).split("\n", 1)[1], sample() + sample(2)]:
            with self.assertRaises(ValueError):
                audit(body, 2)

    def test_runtime_lag_is_node_scoped(self):
        from raft_marker_audit import audit_runtime

        def runtime(**changes):
            values = dict(runtime_workers=2, runtime_alive_tasks=13,
                          runtime_global_queue_depth=0, tick_lag_completed_total=10,
                          tick_lag_slow_total=2, tick_lag_max_microseconds=150000,
                          tick_lag_microseconds_total=250000)
            values.update(changes)
            return "".join(f'privchat_raft_{k}{{cluster="dev",region="east",node="1"}} {v}\n'
                           for k, v in values.items())

        identity = ("dev", "east", 1)
        self.assertEqual(audit_runtime(sample() + runtime(), identity)["runtime_workers"], 2)
        for body in (sample(), runtime() * 2, runtime().replace('node="1"', 'node="2"'),
                     runtime().replace('node="1"', 'node="1",group="0"'),
                     runtime(runtime_workers=0), runtime(tick_lag_completed_total=0),
                     runtime(tick_lag_slow_total=0), runtime(tick_lag_microseconds_total=249999),
                     runtime(tick_lag_microseconds_total=1_100_000)):
            with self.subTest(body=body), self.assertRaises(ValueError):
                audit_runtime(body, identity)
