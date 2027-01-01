"""Checks for partial and mixed Raft soak logs."""
import json
import tempfile
import time
import unittest
from pathlib import Path

from gate_soak_status import status
from gate_capacity import Capacity
from types import SimpleNamespace


class SoakStatus(unittest.TestCase):
    def test_resource_thresholds_and_reporting(self):
        from gate_soak_status import resource_stop
        disk = 20 << 30
        rss = 8 << 20
        self.assertIsNone(resource_stop(disk, [rss - 1, 1]))
        self.assertEqual(resource_stop(disk - 1, [rss]), "disk")
        self.assertEqual(resource_stop(disk, [rss, 1]), "rss")
        self.assertEqual(resource_stop(disk - 1, [rss, 1]), "disk_and_rss")
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "multi.log"
            row = dict(worker=0, round=1, rss_kib=[123], p99_ms=1, ts=time.time(),
                       disk_free_gib=21, disk_free_bytes=disk + (1536 << 20))
            path.write_text(json.dumps(row) + "\n")
            message, code = status(path)
            self.assertEqual(code, 2)
            self.assertIn("disk headroom +1536.0 MiB", message)
            row.update(disk_free_bytes=disk - 1, disk_free_gib=19)
            path.write_text(json.dumps(row) + "\nRuntimeError: local resource safety stop disk\n")
            message, code = status(path)
            self.assertEqual(code, 1)
            self.assertIn("stop (disk)", message)
            del row["disk_free_bytes"]
            path.write_text(json.dumps(row) + "\nRuntimeError: local resource safety stop\n")
            self.assertIn("free 19 GiB (rounded down)", status(path)[0])
            self.assertEqual(status(path)[1], 1)


    def test_retained_bytes_include_evicted_pages_and_respect_each_group_limit(self):
        from gate_soak_status import check_hot_pages
        limit = 8 << 20
        row = dict(hot_page_retained_bytes=limit, hot_page_limit_bytes=limit,
                   hot_page_pinned_bypasses_total=2)
        sample = dict(groups={"0": row, "1": dict(row, hot_page_bytes=0)})
        check_hot_pages(sample, 2)
        for field, bad in (("hot_page_retained_bytes", limit + 1), ("hot_page_limit_bytes", limit * 2),
                           ("hot_page_bytes", limit + 1), ("hot_page_pinned_bypasses_total", -1),
                           ("hot_page_retained_bytes", True)):
            sample["groups"]["1"] = dict(row, **{field: bad})
            with self.assertRaises(ValueError):
                check_hot_pages(sample, 2)
        sample["groups"]["1"] = {}
        with self.assertRaises(ValueError):
            check_hot_pages(sample, 2)

    def test_transport_pressure_is_separate_from_projection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root/"metrics").mkdir()
            path = root/"metrics"/"privchat_raft.fixture.local.1.prom"
            path.write_text(
                'privchat_raft_transport_available_bytes{node="1",direction="send",lane="snapshot"} 0\n'
                'privchat_raft_transport_available_bytes{node="1",direction="receive",lane="log"} 4200\n'
                'privchat_raft_transport_available_bytes{node="1",direction="send",lane="control"} 8100\n'
                'privchat_raft_transport_refusals_total{node="1",group="1",direction="send"} 12\n'
                'privchat_raft_transport_refusals_total{node="1",group="1",direction="receive"} 9\n'
                'privchat_raft_transport_refusals_total{node="1",group="0",direction="send"} 2\n'
                'privchat_raft_projection_failures_total{node="1",group="0"} 3\n'
                'privchat_raft_projection_deadlines_total{node="1",group="0"} 2\n'
                'privchat_raft_projection_consecutive_failures{node="1",group="0"} 0\n'
                'privchat_raft_snapshot_timeouts_total{node="1",group="0"} 4\n'
                'privchat_raft_shard_queue_refusals_total{node="1",group="1"} 7\n'
            )
            sample = Capacity.raft_sample(SimpleNamespace(tmp=root, leader=1, voter_ids=range(1, 4)))
            self.assertEqual(sample["transport_available_bytes"], {
                "send": {"snapshot": 0, "control": 8100}, "receive": {"log": 4200}})
            self.assertEqual(sample["groups"]["1"]["shard_queue_refusals_total"], 7)

            self.assertEqual(sample["groups"]["1"]["transport_send_refusals_total"], 12)
            self.assertEqual(sample["groups"]["1"]["transport_receive_refusals_total"], 9)
            self.assertEqual(sample["groups"]["0"]["transport_send_refusals_total"], 2)
            self.assertEqual(sample["groups"]["0"]["snapshot_timeouts_total"], 4)
            self.assertEqual(sample["groups"]["0"]["projection_failures_total"], 3)
            self.assertEqual(sample["groups"]["0"]["projection_deadlines_total"], 2)
            self.assertEqual(sample["groups"]["0"]["projection_consecutive_failures"], 0)

    def test_batch_audit(self):
        from gate_soak_status import batch_evidence
        import copy
        sample = dict(sample_age_s=1.25, groups={"0":dict(
            committed_index=110, applied_index=106, persisted_index=105)})
        audit = dict(target=[100], persisted=[104], elapsed_ms=340,
                     applied={"1":[106], "2":[102], "3":[101]})
        row = dict(projection_sample=sample, raft_audit=audit)
        self.assertEqual(batch_evidence([row,row])[1], 0)
        for key,value in [("elapsed_ms",20001),("persisted",[99]),("target",[99]),
                          ("applied",{"1":[106],"2":[102]}),
                          ("applied",{"1":[106],"2":[102],"3":[100]})]:
            changed = copy.deepcopy(row)
            changed["raft_audit"][key] = value
            self.assertEqual(batch_evidence([row,changed])[1], 1, key)
        for key,value in [("sample_age_s",6),("groups",{}),
                          ("groups",{"0":dict(committed_index=105,applied_index=106,persisted_index=103)})]:
            changed = copy.deepcopy(row)
            changed["projection_sample"][key] = value
            self.assertEqual(batch_evidence([changed])[1], 1, key)
        self.assertEqual(batch_evidence([{}])[1], 1)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)/"raft.log"
            for prefix,expected in [("[104]",0),("[103]",1),("[]",1),("[104",1)]:
                path.write_text("\n".join([
                    "soak_seconds 60 raft 1","raft_batch_audit v1",
                    *[json.dumps(dict(row,worker=0,round=i,ts=time.time(),rss_kib=[100],
                                      p99_ms=2,raft_journal_bytes=100,raft_segments=0)) for i in (1,2)],
                    "PASS drained rss_KiB [100]",
                    "identical applied prefixes across all voters through "+prefix,
                    "PASS raft verified"]))
                self.assertEqual(status(path)[1], expected, prefix)

    def test_evidence(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "raft.log"
            def check(lines, expected):
                path.write_text("\n".join(lines))
                message, code = status(path)
                self.assertEqual(expected, code, message)

            def sample(i):
                return json.dumps(dict(worker=0, round=i, ts=time.time(),
                                       rss_kib=[1024], p99_ms=7,
                                       raft_journal_bytes=1024, raft_segments=0))

            header = ["soak_seconds 60 raft 1"]
            end = ["PASS drained rss_KiB [1024]",
                   "identical applied prefixes across all voters through [200, 301]",
                   "PASS raft verified"]
            rows = [sample(1), sample(2)]
            check(header + rows, 2)
            check(header + rows + end, 0)
            check(header + ["raft_batch_audit v1"] + rows + end, 1)
            check(header + rows[:1] + end, 1)
            check(header + rows + end[1:], 1)
            check(header + rows + end[::2], 1)
            check(header + rows[::-1], 1)
            check(header + rows + rows, 1)
            check(["soak_seconds 60 raft 0"] + rows + end[:1], 1)
            check(rows + end, 1)
            check(header + rows + ["Traceback"] + end, 1)


if __name__ == "__main__":
    unittest.main()
