import json
from pathlib import Path
import tempfile
import unittest

from gate_soak_status import PROPOSAL_FIELDS, check_proposal_lanes, status
from raft_soak_release import rss_growth, verify


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "raft.log"
        counters = dict(full_completed_total=1, apply_completed_total=0,
                        wal_write_completed_total=1, wal_sync_completed_total=1,
                        wal_replace_completed_total=0)
        sample = dict(sample_age_s=0, journal_voters={v: {"0": counters} for v in "123"},
                      groups={"0": dict(wal_index_admission_bytes=10, wal_index_charged_bytes=1,
                                        hot_page_limit_bytes=16 << 20, hot_page_retained_bytes=0,
                                        hot_page_pinned_bypasses_total=0,
                                        journal_wal_file_bytes=12, committed_index=1,
                                        applied_index=1, persisted_index=1)})
        sample["groups"]["0"].update({
            prefix + field: 0 for prefix in ("proposal_", "proposal_regular_", "proposal_delivery_", "receipt_admission_")
            for field in PROPOSAL_FIELDS})
        audit = dict(target=[1], applied={v: [1] for v in "123"}, elapsed_ms=1, persisted=[1])
        self.lines = ["isolated build release", "soak_seconds 60 raft 1", "raft_batch_audit v5"]
        for i in (1, 2):
            self.lines.append(json.dumps(dict(worker=0, round=i, sql_verified_rows=100, ts=i*60, driver_elapsed_ms=(i-1)*60000+2000, rss_kib=[1],
                                              components_us=[[500, 400]]*100,
                                              latency_us=[1000]*50 + [2000]*45 + [3000]*5,
                                              p99_ms=3, raft_journal_bytes=12, raft_segments=0,
                                              projection_sample=sample, raft_audit=audit)))
        self.lines.extend(["group 200 verified receiver rows 1600 p50/p95/p99_ms 1 2 3 worker 0",
                           "PASS drained rss_KiB [1]",
                           "identical applied prefixes across all voters through [1]",
                           "PASS raft verified"])

    def run_check(self, profile="build", groups=1, seconds=60, elapsed=65):
        self.path.write_text("\n".join(self.lines))
        return verify(self.path, profile, groups, seconds, elapsed)

    def test_receipt_waiters_require_progress(self):
        for i in (3, 4):
            row = json.loads(self.lines[i])
            group = row["projection_sample"]["groups"]["0"]
            group["receipt_admission_active"] = 2
            self.lines[i] = json.dumps(row)
        with self.assertRaisesRegex(ValueError, "stalled receipt"):
            self.run_check()
        group["receipt_admission_completed_total"] = 5
        self.lines[4] = json.dumps(row)
        self.assertEqual(self.run_check()["peak_receipt_waiters_per_group"], 2)
        for failure in (1, None, False):
            group["receipt_admission_incomplete_total"] = failure
            self.lines[4] = json.dumps(row)
            with self.assertRaisesRegex(ValueError, "receipt admission"):
                self.run_check()

    def test_release_requires_exact_sql_batch_evidence(self):
        row = json.loads(self.lines[3])
        for value in (None, 99, 101, 100.0, "100"):
            row["sql_verified_rows"] = value
            self.lines[3] = json.dumps(row)
            with self.assertRaisesRegex(ValueError, "INVALID SQL evidence batch 1"):
                self.run_check()
        self.lines[2] = "raft_batch_audit v4"
        with self.assertRaisesRegex(ValueError, "unexpected raft_batch_audit"):
            self.run_check()

    def test_live_status_checks_ha_before_reporting_pass(self):
        from raft_soak_release import verify_services
        for i in (3, 4):
            row = json.loads(self.lines[i])
            row["raft_audit"].update(service_rss_kib=[10, 12, 20, 23],
                ha=dict(directory_leases=[5, 2], flush=i, replay=i))
            self.lines[i] = json.dumps(row)
        signed = "PASS signed HTTPS File downloads and byte ranges on three objects"
        final = "remote File owners 2 bytes each 196608 published 3 claimed 3"
        standby = "PASS two active Logic writers and synchronous standby with seven file rows"
        self.lines[-1:-1] = [
            "remote File owners 2 bytes each 65536 published 0 claimed 0",
            "remote File owners 2 bytes each 131072 published 1 claimed 1",
            signed, final,
            "PASS drained login notices match synchronous standby",
            standby,
            "PASS independent Logic and two File owners",
        ]
        self.run_check()
        self.assertIn("standby caught up", status(self.path)[0])
        self.assertIsNone(verify_services(self.path, 60))
        raw = self.path.read_text()
        for broken in (raw.replace('"replay": 4', '"replay": 2'),
                       raw.replace("[5, 2]", "[7, 0]"),
                       raw.replace(standby+"\n", ""),
                       raw.replace(signed+"\n", ""),
                       signed+"\n"+raw,
                       raw.replace(signed+"\n"+final, final+"\n"+signed)):
            self.path.write_text(broken)
            self.assertEqual(status(self.path)[1], 1)
            with self.assertRaises(ValueError):
                verify_services(self.path, 60)

    def test_smoke_is_never_a_day(self):
        self.assertEqual(self.run_check()["result"], "smoke-only")
        with self.assertRaises(ValueError):
            self.run_check(seconds=86400, elapsed=86500)

    def test_driver_cadence(self):
        result = self.run_check()
        self.assertEqual((result["driver_elapsed_ms"], result["max_gap_ms"]), (62000, 60000))
        row = json.loads(self.lines[4])
        for ms in (None, True, 2000, 59999, 65001, 182001):
            self.lines[4] = json.dumps(dict(row, driver_elapsed_ms=ms))
            with self.subTest(ms=ms), self.assertRaisesRegex(ValueError, "cadence at batch 2"):
                self.run_check(elapsed=200 if ms == 182001 else 65)

    def test_proposal_lane_snapshot_and_legacy_status(self):
        row = json.loads(self.lines[3])
        sample = row["projection_sample"]
        group = sample["groups"]["0"]
        group.update(proposal_regular_completed_total=4, proposal_delivery_completed_total=3,
                     proposal_completed_total=7, proposal_regular_max_microseconds=8,
                     proposal_delivery_max_microseconds=9, proposal_max_microseconds=9)
        with self.assertRaises(ValueError):
            check_proposal_lanes(sample, 1)
        sample["groups"]["1"] = dict(group)
        check_proposal_lanes(sample, 2)
        for key, value in (("proposal_max_microseconds", 17), ("proposal_completed_total", 4),
                           ("proposal_regular_active", False), ("proposal_delivery_slow_total", -1)):
            with self.subTest(key=key), self.assertRaises(ValueError):
                check_proposal_lanes(dict(groups={"0": group, "1": {**group, key: value}}), 2)
        row = json.loads(self.lines[3])
        del row["projection_sample"]["groups"]["0"]["proposal_delivery_active"]
        self.lines[3] = json.dumps(row)
        with self.assertRaisesRegex(ValueError, "audit batch 1"):
            self.run_check()
        self.lines[2] = "raft_batch_audit v3"
        with self.assertRaisesRegex(ValueError, "unexpected raft_batch_audit"):
            self.run_check()
        self.assertEqual(status(self.path)[1], 0)

    def test_verify_rejects_over_budget_retained_page(self):
        row = json.loads(self.lines[3])
        group = row["projection_sample"]["groups"]["0"]
        group.update(hot_page_bytes=0, hot_page_retained_bytes=(16 << 20) + 1)
        self.lines[3] = json.dumps(row)
        with self.assertRaisesRegex(ValueError, "hot page budget"):
            self.run_check()

    def test_reject_mismatched_run(self):
        for args in (dict(profile="other"), dict(groups=2), dict(elapsed=59)):
            with self.subTest(args=args), self.assertRaises(ValueError):
                self.run_check(**args)

    def test_reject_legacy_and_incomplete(self):
        for index, value in ((2, "raft_batch_audit v1"), (-4, ""), (-1, "stopped"),
                             (-4, self.lines[-4].replace("2 3 worker", "2 nan worker")),
                             (4, self.lines[4].replace('"ts": 120', '"ts": 60'))):
            old = self.lines[index]
            self.lines[index] = value
            with self.subTest(value=value), self.assertRaises(ValueError):
                self.run_check()
            self.lines[index] = old

    def test_paired_p99_across_batches(self):
        from gate_capacity import ordered_components
        first = json.loads(self.lines[3])
        rows = [(55, i, t, 100, 200) for i, t in enumerate(first["latency_us"])]
        rows[-2:] = [(55, 98, 3000, 2700, 230), (55, 99, 4000, 1, 3900)]
        first["latency_us"][-1] = 4000
        first["components_us"] = ordered_components(rows[-1:] + rows[:-1])
        self.lines[3] = json.dumps(first)
        second = json.loads(self.lines[4])
        second["latency_us"][-5:] = [2500]*4 + [5000]
        second["p99_ms"] = 2.5
        self.lines[4] = json.dumps(second)
        self.assertEqual(self.run_check()["paired_p99"], dict(
            batch=1, total_us=3000, prepare_us=2700, submit_us=230, other_us=70))
        with self.assertRaises(ValueError):
            ordered_components([(1, 2, 3, 2, 2)])
        for bad in (None, [], [[True, 1]], [[-1, 0]], [[1001, 0]], [[1]], ["bad"]):
            first["components_us"] = bad * 100 if bad else bad
            self.lines[3] = json.dumps(first)
            with self.assertRaisesRegex(ValueError, "timing components"):
                self.run_check()

    def test_tail_is_recomputed_across_batches(self):
        row = json.loads(self.lines[4])
        row["latency_us"][-2:] = [1_000_000, 2_000_000]
        row["p99_ms"] = 1000
        self.lines[4] = json.dumps(row)
        result = self.run_check()
        self.assertEqual(result["p99_ms"], 3)
        summary, code = status(self.path)
        self.assertEqual(code, 0)
        self.assertIn("cumulative P99 3.000 ms, messages >=1s 2", summary)
        self.assertEqual(result["tail"], dict(worst_batch=2, worst_batch_p99_ms=1000,
                                              batches_p99_ge_1s=1, messages_ge_1s=2, max_ms=2000))
        self.lines[-4] = self.lines[-4].replace("1 2 3 worker", "1 2 4 worker")
        with self.assertRaisesRegex(ValueError, "aggregate latency"):
            self.run_check()

    def test_reject_corrupt_batch_latencies(self):
        row = json.loads(self.lines[3])
        good = row["latency_us"]
        for bad in (None, good[:-1], good[::-1], [True]+good[1:], [-1]+good[1:], [2]*100):
            self.lines[3] = json.dumps(dict(row, latency_us=bad))
            with self.assertRaisesRegex(ValueError, "latency batch"):
                self.run_check()
        self.lines[2] = "raft_batch_audit v2"
        with self.assertRaisesRegex(ValueError, "raft_batch_audit"):
            self.run_check()

    def test_growth_counts_all_voters_and_gates(self):
        rows = [dict(rss_kib=[100] * 5) for _ in range(1441)]
        self.assertEqual(rss_growth(rows), [0] * 5)
        for row in rows[-60:]:
            row["rss_kib"][4] += 256 * 1024
        with self.assertRaisesRegex(ValueError, "growth"):
            rss_growth(rows)
        rows[500]["rss_kib"].pop()
        with self.assertRaisesRegex(ValueError, "incomplete"):
            rss_growth(rows)

    def test_full_day_requires_matching_reported_rss(self):
        sample = json.loads(self.lines[3])
        sample["rss_kib"] = [100] * 5
        self.lines[1] = "soak_seconds 86400 raft 1"
        self.lines[3:5] = [json.dumps(dict(sample, round=i, ts=60*i, driver_elapsed_ms=(i-1)*60000+2000))
                           for i in range(1, 1442)]
        self.lines[-4] = "group 144100 verified receiver rows 1152800 p50/p95/p99_ms 1 2 3 worker 0"
        self.lines[-3:-3] = ["RSS growth after warmup KiB 0"] * 5
        self.assertEqual(self.run_check(seconds=86400, elapsed=86500)["result"], "passed-24h")
        self.lines[-4] = "RSS growth after warmup KiB 2"
        with self.assertRaisesRegex(ValueError, "inconsistent RSS"):
            self.run_check(seconds=86400, elapsed=86500)
