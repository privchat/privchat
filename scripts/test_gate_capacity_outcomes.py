"""Exercise acceptance failures without starting any network services."""
import concurrent.futures
import json
import contextlib
import io
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

from gate_capacity import Capacity, order_failures, voter_events, pair_admission_error, report_line
from gate_msg_acceptance import burst_failure, report_lookup_failures, logic_failures, burst_markers, correlated_burst, Acceptance, actor_sample, report_actor, report_submit_waits, report_journal_phases, verify_append_mix


class ConnectionProbe(unittest.TestCase):
    def test_round_rejects_stale_pong_and_preserves_body(self):
        cap = object.__new__(Capacity)
        cap.frame = b"\x01\x00\x01\x02" + b"\xff" * 4 + bytes(8) + b"payload"
        old = cap.frame
        cap.advance_ping()
        self.assertEqual(cap.frame, old[:4] + bytes.fromhex("00000001") + old[8:])
        stale = Mock()
        stale.recv.return_value = old[:2] + b"\x02" + old[3:16]
        with self.assertRaises(AssertionError):
            cap.receive(stale)
        cap.advance_ping()
        self.assertEqual(cap.frame[4:8], bytes.fromhex("00000002"))


    def test_timeout_keeps_stage_and_listener_without_retry_or_payload(self):
        for stage in ("send", "pong"):
            cap = object.__new__(Capacity)
            cap.targets = [10, 11]
            cap.frame = b"private-frame"
            cap.sockets = [Mock(), Mock()]
            failure = TimeoutError("private-detail")
            cap.receive = Mock(side_effect=[True, failure])
            if stage == "send":
                cap.sockets[1].sendall.side_effect = failure
            output = io.StringIO()
            with contextlib.redirect_stdout(output), concurrent.futures.ThreadPoolExecutor(1) as pool:
                with self.assertRaises(TimeoutError):
                    cap.ping_round(pool, 1)
            self.assertIn("gate 1 socket_index 1 reused False stage " + stage, output.getvalue())
            self.assertNotIn("private", output.getvalue())
            cap.sockets[1].sendall.assert_called_once_with(cap.frame)

    def test_reused_connections_all_receive_pong(self):
        cap = object.__new__(Capacity)
        cap.targets, cap.frame = [10, 11], b"ping"
        cap.sockets = [Mock(), Mock(), Mock()]
        cap.receive = Mock(return_value=True)
        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            self.assertEqual(cap.ping_round(pool, 3), 3)
        self.assertEqual(cap.receive.call_count, 3)


class BurstAdmission(unittest.TestCase):
    def test_only_known_refusals_are_reported(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)/"burst-0"
            for reason, expected in [
                ("receipt backlog", "admission-receipt-backlog-3"),
                ("channel batch queue budget", "admission-channel-batch-queue-budget-3"),
                ("unknown private detail", "admission-3"),
            ]:
                directory.with_suffix(".log").write_text(
                    'Error: Server { code: 3, message: "proposal rejected before Raft: '
                    + reason + '" }\n')
                self.assertEqual(burst_failure(directory), expected)


class BatchProjection(unittest.TestCase):
    def setUp(self):
        self.fixture = object.__new__(Capacity)
        self.fixture.raft = True
        self.fixture.env = {}
        self.fixture.url = "fixture"
        self.rows = [(9000+i, 7000+i, 50) for i in range(100)]
        self.expected = [f"{mid}|{pts}" for mid, pts, _ in self.rows]
        self.visible = self.expected[:56]
        self.events = []
        self.proof = ({"target": [64, 7351]}, {"groups": {}})
        self.fixture.audit = self.fence

    def fence(self, sample):
        self.events.append("barrier")
        self.visible = self.expected
        return self.proof

    def read(self, cmd, **kwargs):
        self.events.append("sql")
        self.assertIn("BETWEEN 7000 AND 7099", cmd[-1])
        self.assertIn("FULL JOIN messages", cmd[-1])
        self.assertIn("JOIN privchat_message_dispatch_outbox", cmd[-1])
        return "\n".join(self.visible)

    def check(self, soak):
        with patch("gate_capacity.subprocess.check_output", side_effect=self.read):
            return self.fixture.verify_group_batch(Path("."), 42, self.rows, soak)

    def test_split_batch_requires_matching_logic_registry(self):
        self.fixture.verify_logic_registry = True
        self.visible = self.expected
        with patch("gate_capacity.subprocess.check_output", side_effect=self.read) as query:
            self.fixture.verify_group_batch(Path("."), 42, self.rows, False)
        sql = query.call_args[0][0][-1]
        self.assertIn("FROM privchat_client_msg_registry", sql)
        self.assertIn("(r.server_msg_id,r.pts,r.sender_id)=(c.server_msg_id,c.pts,c.sender_id)", sql)
        self.assertIn("WHEN r.server_msg_id IS NULL", sql)

    def test_soak_waits_for_projection_before_sql_and_reuses_evidence(self):
        self.assertIs(self.check(True), self.proof)
        self.assertEqual(self.events, ["barrier", "sql"])

    def test_short_lagging_prefix_waits_once(self):
        self.assertIs(self.check(False), self.proof)
        self.assertEqual(self.events, ["sql", "barrier", "sql"])
        self.events.clear()
        self.assertIsNone(self.check(False))
        self.assertEqual(self.events, ["sql"])

    def test_standalone_never_tolerates_a_short_batch(self):
        self.fixture.raft = False
        with self.assertRaisesRegex(AssertionError, "got=56"):
            self.check(True)
        self.assertEqual(self.events, ["sql"])

    def test_holes_duplicates_wrong_ids_and_permanent_lag_fail(self):
        for bad in (self.expected[1:], self.expected[:1] * 2 + self.expected[2:],
                    ["1|7000"] + self.expected[1:], self.expected + self.expected[:1]):
            self.visible = bad
            with self.assertRaisesRegex(AssertionError, "SQL batch mismatch"):
                self.check(False)
        self.assertNotIn("barrier", self.events)
        self.fixture.audit = Mock(return_value=self.proof)
        self.visible = self.expected[:56]
        for soak in (True, False):
            with self.assertRaisesRegex(AssertionError, "first_offset=56 fenced=True"):
                self.check(soak)
        self.assertEqual(self.fixture.audit.call_count, 2)

    def test_duplicate_ack_id_rejected_before_barrier(self):
        self.rows[1] = (9000, 7001, 50)
        with self.assertRaisesRegex(AssertionError, "duplicate acknowledged"):
            self.check(True)
        self.assertFalse(self.events)

    def test_unknown_sql_values_are_not_logged(self):
        self.visible = self.expected[:-1] + ["private|7099"]
        with self.assertRaises(AssertionError) as failure:
            self.check(False)
        self.assertIn("reason=unexpected_row", str(failure.exception))
        self.assertNotIn("private", str(failure.exception))
        self.assertEqual(self.events, ["sql"])

    def test_audit_timeout_stops_before_sql(self):
        self.fixture.audit = Mock(side_effect=TimeoutError)
        with self.assertRaises(TimeoutError):
            self.check(True)
        self.assertFalse(self.events)


class CapacityOutcomes(unittest.TestCase):
    def test_notice_failure_diagnostics_reject_untrusted_fields(self):
        from gate_msg_acceptance import notice_failure_counts
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root/"raft-1.log").write_bytes(b"system_notice_failure sender\nsystem_notice_failure other\n")
            (root/"msg.log").write_bytes(b"system_notice_failure commit private\n"
                b"system_notice_failure direct\nsystem_notice_failure commit\nsystem_notice_failure sender")
            self.assertEqual(notice_failure_counts(root), {"sender": 1, "direct": 1, "commit": 1})


    def test_failed_burst_reports_incomplete_waits_without_masking_exit(self):
        fixture = object.__new__(Acceptance)
        key = ("2", "projection_wait")
        zero = dict(completed_total=0, microseconds_total=0, slow_total=0,
                    incomplete_total=0, max_microseconds=0)
        fixture.wait_samples = Mock(return_value={
            key: dict(zero, incomplete_total=3),
            ("1", "proposal"): dict(zero, completed_total=1),
            ("0", "read_index"): {"completed_total": 1},
        })
        initial = {key: zero, ("1", "proposal"): dict(zero, completed_total=2),
                   ("0", "read_index"): {"completed_total": 0}}
        fixture.tmp = Path("unused")
        fixture.report_burst_journals = Mock(side_effect=ValueError("sensitive log"))
        out = io.StringIO()
        with patch("gate_msg_acceptance.report_submit_waits") as submit, contextlib.redirect_stdout(out):
            with self.assertRaisesRegex(RuntimeError, "original timeout"), contextlib.ExitStack() as stack:
                stack.push(fixture.burst_failure_reporter(initial, {}, {}))
                raise RuntimeError("original timeout")
            submit.assert_called_once_with(fixture.tmp)
        fixture.report_burst_journals.assert_called_once_with({}, {})
        self.assertIn("projection_wait samples 0 avg_us unavailable slow 0 incomplete 3", out.getvalue())
        self.assertIn("burst diagnostics unavailable journals", out.getvalue())
        self.assertNotIn("sensitive", out.getvalue())
        self.assertNotIn("proposal", out.getvalue())
        self.assertNotIn("read_index", out.getvalue())

    def test_burst_success_does_not_duplicate_failure_diagnostics(self):
        fixture = object.__new__(Acceptance)
        fixture.report_barriers = Mock()
        fixture.report_burst_journals = Mock()
        with contextlib.ExitStack() as stack:
            stack.push(fixture.burst_failure_reporter({}, {}, {}))
        fixture.report_barriers.assert_not_called()
        fixture.report_burst_journals.assert_not_called()

    def test_new_leader_cannot_mask_notice_worker_stack_overflow(self):
        from gate_msg_acceptance import check_notice_workers
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root/"raft-1.log").write_bytes(b"coordinator startup routes_ready")
            check_notice_workers(root)
            (root/"raft-2.log").write_bytes(b"x" * 8192 + b"secret\nfatal runtime error: stack overflow, aborting\n")
            with self.assertRaisesRegex(RuntimeError, r"^raft-2\.log: stack overflow during login notice recovery$"):
                check_notice_workers(root)

    def test_crash_diagnostics_exclude_raw_driver_and_marker_contents(self):
        from gate_msg_acceptance import crash_progress
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root/"driver.log").write_text("Error: Server { detail: private }")
            (root/"server-restarted").write_text("secret")
            (root/"unexpected").touch()
            self.assertEqual(crash_progress(root),
                             "crash progress ['server-restarted'] driver categories ['rpc', 'child']")

    def test_tail_uses_same_send_for_both_components(self):
        from gate_capacity import paired_tail
        rows = [(100, 10, 90)] * 988 + [(1_000_000, 5, 999_995),
                (1_000_010, 800_000, 200_000)] + [(2_000_000, 1_000, 1_999_000)] * 10
        self.assertEqual(paired_tail(rows[::-1]), dict(
            p99_us=1_000_010, prepare_us=800_000, submit_us=200_000, other_us=10,
            tail_samples=11, tail_prepare_us=810_000, tail_submit_us=20_190_000,
            at_least_one_second=12))


    def test_voter_events_keep_only_known_categories(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/"raft-1.log"
            self.assertIsNone(voter_events(path))
            path.write_bytes(b"Error: secret\n" + b"x"*1048576 +
                b"\nregional projection unavailable: sensitive\nretiring regional writer\n"
                b"Error: Msg ingress stopped: private\n"
                b"writer_lock_failure query_timeout\nwriter_lock_failure query_error sensitive\n"
                b"writer_lock_failure ownership_lost\nwriter_lock_failure unknown\n"
                b"cannot confirm single-instance advisory lock; terminating\nError: partial")
            self.assertEqual(voter_events(path), {
                "projection_stopped": 1, "writer_retired": 1,
                "writer_lock_query_timeout": 1, "writer_lock_ownership_lost": 1,
                "writer_lock_unconfirmed": 1, "ingress_stopped": 1})

    def test_driver_exit_reports_only_complete_allowlisted_events(self):
        from gate_capacity import driver_events
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/"driver-0.log"
            self.assertIsNone(driver_events(path))
            path.write_bytes(b"fixture renewed expired access for sensitive\n" + b"x"*1048576 +
                b"\nauto_reconnect: recoverable auth error code=10002; private\n"
                b"fixture refresh RPC failed for private\nError: SessionNotReady secret\n"
                b"fixture renewed expired access for partial")
            self.assertEqual(driver_events(path), {"expired": 1, "refresh_failed": 1, "not_ready": 1})

    def test_group_failure_diagnostics_never_export_error_content(self):
        from gate_capacity import driver_events, postgres_errors
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/"driver.log"
            path.write_bytes(b'Error: Custom { error: "group submit secret" }\n'
                             b'Error: Elapsed(())\nError: private\nError: Timeout')
            self.assertEqual(driver_events(path), {
                "submit_rejected": 1, "elapsed": 1, "unclassified_error": 1})
            path.write_bytes(b'Error: Server { code: 123, message: "private" }\n'
                             b'Error: Storage("sensitive")\nError: private Storage("x")\n'
                             b'Error: RequestUnanswered { context: "secret" }\nError: \n')
            self.assertEqual(driver_events(path), {
                "sdk_server_123": 1, "sdk_storage": 1, "sdk_unanswered": 1, "unclassified_error": 2})
            path.write_bytes(('Error: Auth("注册设备失败: deadline secret")\n'
                              'Error: Auth("other deadline")\n'
                              'Error: Auth("注册设备失败: secret")\n').encode())
            self.assertEqual(driver_events(path), {"device_registration_deadline": 1, "sdk_auth": 2})
            path.write_bytes(b'ERROR:  canceling statement due to lock timeout\n'
                             b'STATEMENT: permission denied private\n'
                             b'ERROR:  permission denied for table private\n'
                             b'ERROR:  deadlock detected')
            self.assertEqual(postgres_errors(path), {"lock_timeout": 1, "permission": 1})

    def test_order_failure_tail_excludes_payloads_and_partial_lines(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/"raft-2.log"
            self.assertIsNone(order_failures(path))
            path.write_bytes(b"regional_order_failure shared\n" + b"x"*1048576 +
                b"\nregional_order_failure claims\nregional_order_failure claims\n"
                b"regional_order_failure barrier\nregional_order_failure channel secret\n"
                b"regional_order_failure shared")
            self.assertEqual(order_failures(path), {"claims": 2, "barrier": 1})

    def test_interrupt_failure_keeps_only_bounded_diagnostics(self):
        with tempfile.TemporaryDirectory() as directory:
            fixture = Mock(tmp=Path(directory))
            (fixture.tmp/"raft-1.log").write_bytes(
                b"pool timed out" + b"x"*1048576 +
                b"\ndifference view unavailable sensitive payload database is locked\n"
                b"canceling statement due to statement timeout secret SQL text\n"
                b"raft node=1 group=0 term=2 committed=8 applied=8 persisted=6 checkpoint=4\n")
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                Acceptance.report_pending_read_failure(fixture)
            self.assertIn("database is locked", output.getvalue())
            self.assertIn("persisted=6", output.getvalue())
            self.assertIn("statement timeout", output.getvalue())
            self.assertNotIn("secret SQL", output.getvalue())
            self.assertNotIn("sensitive", output.getvalue())
            self.assertNotIn("pool timed out", output.getvalue())

    def test_burst_ready_requires_live_sdk_even_after_marker(self):
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory)
            child=Mock()
            clients=[(root,child,[])]
            child.poll.return_value=None
            self.assertFalse(burst_markers(clients,"ready"))
            (root/"ready").touch()
            self.assertTrue(burst_markers(clients,"ready"))
            for status in (0,1,-9):
                child.poll.return_value=status
                with self.assertRaisesRegex(RuntimeError, "ready, marker=True"):
                    burst_markers(clients,"ready")
            (root/"verified").touch()
            with self.assertRaisesRegex(RuntimeError,"exited -9"):
                burst_markers(clients,"verified")
            child.poll.return_value=0
            self.assertTrue(burst_markers(clients,"verified"))
            with self.assertRaisesRegex(RuntimeError,"marker=False"):
                burst_markers(clients,"acks")

    def test_logic_failure_window_rejects_partial_lines_and_unknown_fields(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/"logic.log"
            self.assertEqual(logic_failures(path), {})
            path.write_bytes(b"logic_read_failure other lookup refused\n" + b"x"*1048576 +
                b"\nlogic_read_failure snapshot admission refused\n"*2 +
                b"logic_read_failure notice grant timeout\n"
                b"logic_read_failure snapshot grant_pool timeout\n"
                b"logic_read_failure heads grant_query refused\n"
                b"logic_read_failure snapshot grant_query timeout sensitive\n"
                b"logic_read_failure snapshot lookup timeout raw\n"
                b"logic_read_failure secret lookup timeout\n"
                b"logic_read_failure delivery lookup refused")
            self.assertEqual(logic_failures(path), {"snapshot admission refused": 2, "notice grant timeout": 1,
                "snapshot grant_pool timeout": 1, "heads grant_query refused": 1})

    def test_standalone_logic_failure_counts_only_complete_probe_lines(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/"logic.log"
            before = b"logic_read_failure direct_lookup lookup refused\n"
            path.write_bytes(before + b"logic_read_failure open_direct grant_pool timeout\n"
                             b"logic_read_failure write_preference lookup refused\n"
                             b"logic_read_failure legacy_receipt grant timeout\n"
                             b"logic_read_failure submit_receipt lookup timeout private\n"
                             b"logic_read_failure receipt_session grant_query refused")
            self.assertEqual(logic_failures(path, len(before)), {
                "open_direct grant_pool timeout": 1, "write_preference lookup refused": 1,
                "legacy_receipt grant timeout": 1})
            self.assertNotIn("open_direct grant_pool timeout", logic_failures(path, len(before)+1))
            self.assertEqual(logic_failures(path, path.stat().st_size+1), {})

    def test_snapshot_failure_diagnostics_sum_voters_and_ignore_unknowns(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root/"msg.log").write_text("msg_snapshot_failure deadline\nmsg_snapshot_failure secret\n")
            (root/"raft-1.log").write_text("msg_snapshot_failure refused\nmsg_snapshot_failure token\nmsg_foreground_failure deadline\nmsg_foreground_failure secret\n")
            (root/"raft-2.log").write_text("msg_snapshot_failure refused\nmsg_snapshot_failure timeout")
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                report_lookup_failures(root)
            self.assertEqual(out.getvalue(), "burst Msg snapshot failures {'deadline': 1, 'refused': 2}\nburst Msg foreground failures {'deadline': 1}\n")

    def test_projection_waits_keep_only_known_stages_and_bounded_groups(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root/"logic.log").write_text("projection_stage 1 apply lock\n"
                "projection_stage 3 apply deadline\nprojection_stage 0 cursor missing_row\n"
                "projection_stage 0 apply cardinality\nprojection_stage 1 apply privilege secret\n"
                "projection_stage 3 apply unique secret\nprojection_stage 1 apply lock private\nprojection_stage 16 grant pending\n")
            (root/"backup.log").write_text("projection_stage 15 cursor pool\n")
            (root/"raft-1.log").write_text("projection_stage 0 journal pending\n"
                "projection_stage 0 hidden failed\nprojection_stage 0 journal pending")
            (root/"raft-2.log").write_text("projection_stage 0 journal pending\n"
                "projection_stage 1 probe_connect pending\nprojection_stage 1 probe_cursor fenced\n"
                "projection_stage 1 probe_cursor failed secret\n")
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                report_lookup_failures(root, "soak")
            self.assertEqual(out.getvalue().splitlines(), [
                "soak Logic projection stages {'1 apply lock': 1, '3 apply deadline': 1, '0 cursor missing_row': 1, '0 apply cardinality': 1}",
                "soak backup Logic projection stages {'15 cursor pool': 1}",
                "soak Msg projection stages {'0 journal pending': 2, '1 probe_connect pending': 1, '1 probe_cursor fenced': 1}",
            ])

    def test_directory_control_evidence_is_node_scoped_and_redacted(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root/"gate-0.log").write_text("directory_control discover busy\n"
                "directory_control discover recovered\ndirectory_control discover denied secret\n")
            (root/"raft-2.log").write_text("directory_control renew deadline\n")
            (root/"file-1.log").write_text("directory_control renew transport\n"
                "directory_control renew exhausted")
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                report_lookup_failures(root, "soak")
            self.assertEqual(out.getvalue().splitlines(), [
                "soak gate-0 directory control {'discover busy': 1, 'discover recovered': 1}",
                "soak raft-2 directory control {'renew deadline': 1}",
                "soak file-1 directory control {'renew transport': 1}",
            ])

    def test_soak_lookup_evidence_includes_backup_without_raw_log_fields(self):
        from gate_msg_acceptance import report_lookup_failures
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root/"logic.log").write_text("logic_read_failure heads lookup timeout\n")
            (root/"backup.log").write_text("logic_read_failure snapshot grant refused\n"
                "logic_read_failure snapshot grant timeout secret\n")
            (root/"raft-1.log").write_text("msg_snapshot_failure timeout\n"
                "msg_position_failure timeout\nmsg_position_failure refused private\nmsg_heads_failure deadline\nmsg_heads_failure timeout secret\n"
                "msg_difference_failure heads\nmsg_difference_failure head\nmsg_difference_failure secret\n"
                "msg_projection_timeout 1\nmsg_projection_timeout 16\nmsg_projection_timeout 1 secret\n"
                "msg_quorum_timeout 0\nmsg_quorum_timeout 15\nmsg_quorum_timeout 16\n"
                "msg_quorum_timeout 3 secret\nmsg_quorum_timeout 0\nmsg_quorum_timeout 1")
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                report_lookup_failures(root, "soak")
            self.assertEqual(out.getvalue().splitlines(), [
                "soak Logic failures {'heads lookup timeout': 1}",
                "soak backup Logic failures {'snapshot grant refused': 1}",
                "soak Msg snapshot failures {'timeout': 1}",
                "soak Msg heads failures {'deadline': 1}",
                "soak Msg position failures {'timeout': 1}",
                "soak Msg difference failures {'heads': 1, 'head': 1}",
                "soak Msg quorum timeout failures {'0': 2, '15': 1}",
                "soak Msg projection timeout failures {'1': 1}",
            ])

    def test_burst_worker_failure_redacts_raw_error(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            worker = root/"burst-1"
            worker.mkdir()
            (root/"burst-1.log").write_text("Error: Server { message: message order unavailable, token=private }\n")
            with self.assertRaisesRegex(RuntimeError, "cause=order-unavailable") as failure:
                burst_markers([(worker, Mock(poll=lambda: 1), [])], "acks")
            self.assertNotIn("private", str(failure.exception))
            (root/"burst-1.log").write_text('Error: Server { code: 3, message: "channel snapshot unavailable" }\n')
            with self.assertRaisesRegex(RuntimeError, "cause=channel-snapshot-3"):
                burst_markers([(worker, Mock(poll=lambda: 1), [])], "acks")

    def test_trace_requires_unique_match_and_preserves_unmeasured_time(self):
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory)
            log=root/"raft-1.log"
            tag="53f357a7ba8c7ee4c0a1e28b69742516"
            nonce="0123456789abcdef"*2
            line="regional_burst_trace "+tag+" "+" ".join(map(str,range(1,18)))+"\n"
            workers=[([(123456789,1,190)],[(10,180)])]
            log.write_text(line)
            output=io.StringIO()
            with contextlib.redirect_stdout(output):
                row,=correlated_burst(root,nonce,workers)
            self.assertEqual((row["outside"],row["proposal"],row["ingress_projection"]),(27,15,2))
            for private in (nonce,tag,"123456789"):
                self.assertNotIn(private,output.getvalue())
            for bad in ("",line+line,line.replace(" 1 2 "," 1000 2 ")):
                log.write_text(bad)
                with self.assertRaises(AssertionError):
                    correlated_burst(root,nonce,workers)

    def test_pair_mode_requires_admitted_pairs_and_preserves_per_group_counts(self):
        def sample(batches, entries):
            return dict(channel_batches_total=batches, channel_batch_entries_total=entries)
        self.assertIsNone(pair_admission_error({"0": sample(0, 0), "1": sample(3, 6)}))
        for groups in [{}, {"0": {}}, {"0": sample(0, 0)},
                       {"0": sample(1, 3), "1": sample(1, 1)}]:
            self.assertIsNotNone(pair_admission_error(groups))

    def test_exclusive_order_timings_preserve_only_source_sites(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root/"raft-1.log").write_text(
                "regional_order_us src/regional/login.rs:11 120000 25\n"
                "regional_order_us src/regional/login.rs:11 10 130000\n"
                "regional_order_us /private/client.rs:11 23 123456\n")
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                report_submit_waits(root)
            self.assertEqual(output.getvalue().splitlines(), [
                "slow order raft-1.log src/regional/login.rs:11 {'samples': 2, 'wait_us': 120010, "
                "'held_us': 130025, 'max_wait_us': 120000, 'max_held_us': 130000}"])

    def test_split_submit_locks_do_not_double_count_legacy_samples(self):
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory)
            (root/"raft-1.log").write_text(
                "regional_submit_us_v3 1 2 3 4 5 80000 90000 8 9 10 11 12 13 14\n"
                "regional_submit_us_v2 1 2 30000 70000 50000 0 0 0 0 0 0 0 4\n"
                "regional_submit_us_v2 1 2 30000 70000 50000 0 0 0 0 0 0 0\n"
                "regional_submit_us 0 0 100001 0 0 0 0 0 0 0\n")
            output=io.StringIO()
            with contextlib.redirect_stdout(output):
                report_submit_waits(root)
            self.assertIn("samples 3 max_us 170092", output.getvalue())
            for field,value in [("quorum",80000),("projection",90000),("shared_lock",30000),("channel_lock",70000),("claim_locks",50000),("locks",100001)]:
                self.assertIn(f"'{field}': {value}",output.getvalue())

    def test_proposal_waits_keep_lane_and_group(self):
        with tempfile.TemporaryDirectory() as directory:
            fixture = Mock(tmp=Path(directory))
            fixture.args.leader = 2
            root = fixture.tmp / "metrics"
            root.mkdir()
            expected = {("1", "proposal"): 200, ("1", "proposal_regular"): 100,
                        ("1", "proposal_delivery"): 100, ("0", "proposal_regular"): 79}
            (root / "privchat_raft.fixture.local.2.prom").write_text("\n".join(
                f'privchat_raft_{stage}_completed_total{{node="2",group="{group}"}} {n}'
                for (group, stage), n in expected.items()))
            self.assertEqual(Acceptance.wait_samples(fixture),
                             {k: {"completed_total": v} for k, v in expected.items()})

    def test_group_timings_keep_queue_dispatch_and_replay_separate(self):
        from gate_msg_acceptance import report_wait_deltas

        with tempfile.TemporaryDirectory() as directory:
            fixture = Mock(tmp=Path(directory), leader=2, voter_ids=[1, 2])
            root = fixture.tmp / "metrics"
            root.mkdir()
            fields = ("completed_total", "microseconds_total", "slow_total", "max_microseconds")

            def snapshot(n):
                for voter in fixture.voter_ids:
                    lines = []
                    for stage, us in (("journal_foreground_queue", 8), ("journal_foreground_dispatch", 11),
                                      ("journal_replay", 2), ("proposal_regular", 80 * voter)):
                        prefix = f'privchat_raft_{stage}_'
                        suffix = f'{{node="{voter}",group="0"}}'
                        for field, value in zip(fields, (n, n * us, 0, us)):
                            lines.append(f"{prefix}{field}{suffix} {value}")
                        if stage == "proposal_regular":
                            lines.append(f"{prefix}incomplete_total{suffix} 0")
                    (root / f"privchat_raft.fixture.local.{voter}.prom").write_text("\n".join(lines))
                return Capacity.group_timings(fixture)

            phases, waits = snapshot(13)
            latest, current = snapshot(16)
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                report_journal_phases(phases, latest)
                report_wait_deltas(waits, current)
            lines = output.getvalue().splitlines()
            self.assertEqual(len(lines), 7)
            for voter in fixture.voter_ids:
                for phase, us in (("foreground_queue", 8), ("foreground_dispatch", 11), ("replay", 2)):
                    self.assertIn(f"journal phase delta privchat_raft.fixture.local.{voter}.prom 0 "
                                  f"{phase} samples 3 avg_us {us} slow 0 process_max_us {us}", lines)
            self.assertIn("barrier delta 0 proposal_regular samples 3 avg_us 160 ", lines[-1])

    def test_journal_phases_separate_group_and_voter_and_ignore_counter_reset(self):
        with tempfile.TemporaryDirectory() as directory:
            fixture = Mock(tmp=Path(directory))
            root = fixture.tmp / "metrics"
            root.mkdir()
            before, after = {}, {}
            fields = ("completed_total", "microseconds_total", "slow_total", "max_microseconds")
            for snapshot, values in [(before, (4, 300, 1, 200)), (after, (6, 400, 1, 200))]:
                for voter in (1, 2):
                    rows = []
                    for group, phase in [(0, "full"), (1, "apply")]:
                        for field, n in zip(fields, values):
                            if voter == 2 and snapshot is after and field == "completed_total":
                                n = 1
                            rows.append(f'privchat_raft_journal_{phase}_{field}{{node="{voter}",group="{group}"}} {n}')
                    (root / f"{voter}.prom").write_text("\n".join(rows))
                Acceptance.journal_samples(fixture, snapshot)
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                report_journal_phases(before, after)
            self.assertEqual(output.getvalue().splitlines(), [
                f"journal phase delta 1.prom {key} samples 2 avg_us 50 slow 0 process_max_us 200"
                for key in ("0 full", "1 apply")])

    def test_wal_sync_counts_survive_checkpoint_and_detect_missing_flush(self):
        from gate_msg_acceptance import verify_wal_phases
        with tempfile.TemporaryDirectory() as directory:
            fixture = Mock(tmp=Path(directory))
            root = fixture.tmp / "metrics"
            root.mkdir()
            rows = []
            for phase, count in dict(wal_write=9, wal_sync=5, wal_replace=2, full=6, apply=4).items():
                for key, value in dict(completed_total=count, slow_total=0,
                                       microseconds_total=count, max_microseconds=1).items():
                    rows.append(f'privchat_raft_journal_{phase}_{key}{{group="2"}} {value}')
            (root / "node.prom").write_text("\n".join(rows))
            snapshot = {}
            Acceptance.journal_samples(fixture, snapshot)
            self.assertEqual(verify_wal_phases(snapshot), 1)
            key = ("node.prom", 2, "wal_sync")
            snapshot[key]["completed_total"] -= 1
            with self.assertRaisesRegex(AssertionError, "inconsistent WAL"):
                verify_wal_phases(snapshot)
            del snapshot[key]
            with self.assertRaisesRegex(AssertionError, "incomplete WAL"):
                verify_wal_phases(snapshot)

    def test_append_mix_reconciles_every_field_per_voter_group(self):
        with tempfile.TemporaryDirectory() as directory:
            fixture = Mock(tmp=Path(directory))
            root = fixture.tmp / "metrics"
            root.mkdir()
            rows = []
            for kind in ("full", "append_v1", "append_receipt", "append_mixed", "append_other"):
                factor = 4 if kind == "full" else 1
                for field, n in [("completed_total", factor), ("slow_total", factor),
                                 ("microseconds_total", 120000*factor), ("max_microseconds", 120000)]:
                    rows.append(f'privchat_raft_journal_{kind}_{field}{{group="2"}} {n}')
            (root / "3.prom").write_text("\n".join(rows))
            snapshot = {}
            Acceptance.journal_samples(fixture, snapshot)
            self.assertEqual(verify_append_mix(snapshot), 1)
            key = ("3.prom", 2, "append_mixed")
            for field in snapshot[key]:
                snapshot[key][field] += 1
                with self.assertRaisesRegex(AssertionError, field):
                    verify_append_mix(snapshot)
                snapshot[key][field] -= 1
            snapshot.pop(key)
            with self.assertRaisesRegex(AssertionError, "incomplete"):
                verify_append_mix(snapshot)

    def test_native_wal_checks_chain_and_ignores_unfinished_batch(self):
        import hashlib
        import struct
        from raft_wal import Journal
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "raft.wal"
            data = bytearray()
            prev = bytes(32)
            def frame(kind, body):
                nonlocal prev
                header = struct.pack(">8sBII", b"PCWAL001", kind, len(body), ~len(body)&0xffffffff)
                prev = hashlib.sha256(prev+len(data).to_bytes(8,"big")+header+body).digest()
                data.extend(header+body+prev)
            frame(2, bytes([34,0]))
            stable = len(data)
            frame(1, bytes([24,1]))
            path.write_bytes(data)
            self.assertEqual(Journal(path).stable, stable)
            frame(2, bytes([34,0,40,1,64,1]))
            path.write_bytes(data)
            self.assertEqual(list(Journal(path).applied_rows()), [(1,bytes([24,1]))])
            data[stable+18] ^= 1
            path.write_bytes(data)
            with self.assertRaisesRegex(AssertionError, "checksum"):
                Journal(path)

    def test_draining_replies_are_a_subset_of_overlapping_reads(self):
        with tempfile.TemporaryDirectory() as directory:
            fixture = Mock(tmp=Path(directory))
            root = fixture.tmp / "metrics"
            root.mkdir()
            path = root / "1.prom"
            base = ('privchat_raft_journal_flushes_total{group="0"} 3\n'
                    'privchat_raft_journal_overlapping_reads_total{group="0"} 4\n')
            for n, probes in ((0, None), (3, 1), (3, 2), (5, 0)):
                extra = "" if probes is None else f'privchat_raft_journal_draining_read_probes_total{{group="0"}} {probes}\n'
                path.write_text(base + f'privchat_raft_journal_draining_read_replies_total{{group="0"}} {n}\n' + extra)
                if n + (probes or 0) > 4:
                    with self.assertRaisesRegex(AssertionError, "read reply counts"):
                        Acceptance.journal_samples(fixture)
                else:
                    self.assertEqual(Acceptance.journal_samples(fixture)["1.prom"][4:7], (4,n,probes or 0))

    def test_receipt_batch_counters_are_summed_per_voter(self):
        with tempfile.TemporaryDirectory() as directory:
            fixture = Mock(tmp=Path(directory))
            root = fixture.tmp / "metrics"
            root.mkdir()
            for voter in (1, 2):
                (root / f"{voter}.prom").write_text(
                    f'privchat_raft_journal_flushes_total{{group="0"}} {voter}\n'
                    f'privchat_raft_journal_queued_receipt_merges_total{{group="0"}} {voter}\n'
                    f'privchat_raft_journal_reused_views_total{{group="0"}} {voter+1}\n'
                    f'privchat_raft_journal_caught_up_views_total{{group="0"}} {voter}\n'
                    f'privchat_raft_journal_paired_dispatches_total{{group="1"}} {voter+3}\n'
                    f'privchat_raft_journal_mixed_receipts_total{{group="0"}} {voter}\n'
                    'privchat_raft_journal_mixed_receipts_total{group="1"} 7\n'
                    'privchat_raft_journal_standalone_receipt_batches_total{group="1"} 3\n'
                )
            samples = Acceptance.journal_samples(fixture)
            self.assertEqual(samples["1.prom"][-6:], (1, 2, 1, 8, 3, 4))
            self.assertEqual(samples["2.prom"][-6:], (2, 3, 2, 9, 3, 5))

    def test_submit_diagnostics_ignore_other_logs_and_preserve_slowest_request(self):
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory)
            (root/"raft-1.log").write_text("regional_submit_us 1 2 3 4 5 6 7 8 9 100000\n"
                "regional_submit_us 0 0 200000 0 0 0 0 0 0 0 1234\n"
                "regional_submit_us 1 2 3 4 5 6 7 8 9 100000 extra\n")
            output=io.StringIO()
            with contextlib.redirect_stdout(output):
                report_submit_waits(root)
            self.assertIn("samples 2 max_us 201234",output.getvalue())
            self.assertIn("'locks': 200000",output.getvalue())
            self.assertIn("'locks': 200003",output.getvalue())
            self.assertIn("'queued': 1234",output.getvalue())

    def test_receipt_drain_requires_distinct_exports_and_no_interruptions(self):
        fixture = Mock()
        fixture.args.raft_groups = 1
        fixture.tmp = Path("/fixture")

        def snapshot(active=0, completed=3, failed=0):
            return {("0", "receipt_admission"): dict(active=active, completed_total=completed,
                                                       incomplete_total=failed)}

        def poll(check, seconds):
            for tick in (1, 2, 3, 3):
                stamp.return_value.st_mtime_ns = tick
                self.assertFalse(check())
            stamp.return_value.st_mtime_ns = 4
            return check()

        fixture.wait_samples.side_effect = [snapshot(1), snapshot(completed=2),
                                            snapshot(), snapshot(), snapshot()]
        with patch.object(Path, "stat") as stamp, patch("gate_msg_acceptance.until", poll), \
             contextlib.redirect_stdout(io.StringIO()) as output:
            Acceptance.verify_receipt_drain(fixture, snapshot(completed=0), 3)
            self.assertIn("receipt admission drained 3 durable 3", output.getvalue())
            fixture.wait_samples.side_effect = [snapshot(failed=1)]
            with self.assertRaisesRegex(AssertionError, "interrupted receipt"):
                Acceptance.verify_receipt_drain(fixture, snapshot(completed=0), 3)

    def test_direct_acks_require_unique_valid_peer_records(self):
        fixture = Mock()
        for summary in ("0|0|0","401|401|401","3|2|3","3|3|2"):
            fixture.sql.return_value = summary
            with self.assertRaisesRegex(AssertionError, "first peer receipt"):
                Acceptance.verify_direct_acks(fixture)
        with contextlib.redirect_stdout(io.StringIO()):
            for summary in ("1|1|1","400|400|400"):
                fixture.sql.return_value = summary
                Acceptance.verify_direct_acks(fixture)

    def test_concurrent_samples_remain_one_json_object_per_line(self):
        with tempfile.TemporaryFile(mode="w+") as log:
            with contextlib.redirect_stdout(log), concurrent.futures.ThreadPoolExecutor(4) as pool:
                list(pool.map(report_line, (json.dumps({"n": n, "data": "a"*12000}) for n in range(40))))
            log.seek(0)
            self.assertEqual(sorted(json.loads(line)["n"] for line in log), list(range(40)))

    def test_p99_failure_preserves_drain_and_prefix_checks(self):
        with patch("gate_capacity.time.sleep"), contextlib.redirect_stdout(io.StringIO()):
            for p99 in (999.9, 1000, 1013.267):
                with self.subTest(p99=p99):
                    fixture = Mock()
                    fixture.raft = False
                    fixture.targets = []
                    fixture.children = []
                    fixture.groups.return_value = (1, 2, 100, p99)
                    fixture.backend.return_value = [0, 0, 0]
                    def verify():
                        fixture.close.assert_called_once()
                        fixture.backend.assert_called()
                    audit = Mock(side_effect=verify)
                    if p99 < 1000:
                        Capacity.run(fixture, "group", 0, 1, verify=audit)
                    else:
                        with self.assertRaisesRegex(AssertionError, "group 0 P99"):
                            Capacity.run(fixture, "group", 0, 1, verify=audit)
                    audit.assert_called_once()

    def test_batch_counts_ignore_invalid_and_out_of_range_rows(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory)/"sdk.log"
            log.write_text("receipt_batch 1\nreceipt_batch 4\nreceipt_batch 17\ntimeline_batch 16\ntimeline_batch 2\ntimeline_batch 1\n"
                           "timeline_receipt_batch 1 1\ntimeline_receipt_batch 15 1\ntimeline_receipt_batch 2 15\n"
                           "timeline_receipt_batch 0 1\ntimeline_receipt_batch 2 1 extra\n"
                           "timeline_batch 17\ntimeline_batch 3 extra\n")
            samples, offset = actor_sample(log)
            self.assertEqual(samples["mixed_batches"], {"transactions":2,"messages":16,"receipts":2,"max_rows":16})
            self.assertEqual(samples["receipt_batches"], {"transactions":1,"rows":4,"max_rows":4})
            self.assertEqual(samples["timeline_batches"], {
                "transactions": 2, "rows": 18, "max_rows": 16,
            })
            with log.open("a") as stream:
                stream.write("timeline_rpc head 1 2\n")
            output=io.StringIO()
            with contextlib.redirect_stdout(output):
                report_actor("worker",actor_sample(log)[0])
            self.assertIn("burst actor worker head_actor",output.getvalue())
            self.assertIn("burst mixed batches worker",output.getvalue())
            self.assertIn("burst batches worker",output.getvalue())
            offset=log.stat().st_size
            self.assertEqual(actor_sample(log,offset)[0],{})

    def test_actor_leaf_intervals_are_distinct_and_legacy_logs_remain_readable(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory)/"sdk.log"
            log.write_text("timeline_rpc head 150000 2000\n"
                           "timeline_wait head 5000 0 0 0 0 0 0 90000 3000 2000 50000\n"
                           "timeline_wait head 100000 0 0 0 0 0 0\n"
                           "timeline_wait head 100000 0 0 0 0 0 0 5 4\n")
            stats = actor_sample(log)[0]["head_actor"]
            self.assertEqual(stats["slow_waits"], 2)
            self.assertEqual(stats["longest_wait_ms"]["rpc"], 50)
            self.assertEqual(stats["total_slow_wait_ms"]["timeline"], 90)
            self.assertEqual(sum(stats["total_slow_wait_ms"].values()), 250)

    def test_health_phases_are_exclusive_and_incomplete_rows_are_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory)/"sdk.log"
            prefix = "timeline_wait submit 0 0 1000 0 0 0 0 0 0 0 0"
            log.write_text("timeline_rpc submit 151000 2000\n" +
                           prefix + " 2000 140000 8000\n" +
                           prefix + " 2000 140000\n" +
                           prefix + " 2000 140000 8000 123\n")
            stats = actor_sample(log)[0]["submit_actor"]
            self.assertEqual(stats["slow_waits"], 1)
            times = stats["longest_wait_ms"]
            self.assertEqual([times[k] for k in ("health","cleanup","anti_entropy","outbox")],
                             [1, 2, 140, 8])
            self.assertEqual(sum(times.values()), 151)

    def test_wait_categories_are_bounded_and_separate(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory)/"sdk.log"
            log.write_text("timeline_wait head 2000 0 0 0 0 0 50\n"
                           "timeline_rpc head 2050 300\n"
                           "timeline_wait head 0 0 1000 0 0 5 1\n"
                           "timeline_rpc head 1006 400\n"
                           "timeline_wait submit 0 0 0 0 0 0 1\n"
                           "timeline_wait head 1 2 3 4 5 6 7 invalid\n")
            samples,_=actor_sample(log)
            self.assertEqual(list(samples), ["head_actor"])
            head=samples["head_actor"]
            self.assertEqual(head["slow_waits"],2)
            self.assertEqual(head["longest_wait_ms"]["health"],0)
            self.assertEqual(head["total_slow_wait_ms"]["health"],1)
            self.assertEqual(head["total_slow_wait_ms"]["other"],0.051)

    def test_actor_samples_use_matching_durations_and_skip_prior_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory)/"sdk.log"
            log.write_text("timeline_rpc head 5000 1000\n")
            first, offset = actor_sample(log)
            self.assertEqual(first["head_actor"]["count"],1)
            with log.open("a") as stream:
                stream.write("timeline_rpc submit 1000 7000\n"
                             "timeline_rpc submit 6000 1000\n"
                             "timeline_rpc head 400 200 extra\n"
                             "timeline_rpc submit " + "9"*5000 + " 42\n")
            second, _ = actor_sample(log,offset)
            self.assertEqual(list(second), ["submit_actor"])
            self.assertEqual(second["submit_actor"], {
                "count":2, "max_queue_ms":6, "max_execution_ms":7,
                "slowest_queue_ms":1, "slowest_execution_ms":7,
            })

    def test_barrier_samples_are_group_and_stage_specific(self):
        with tempfile.TemporaryDirectory() as directory:
            fixture = Mock(tmp=Path(directory), leader=2, voter_ids=range(1, 6))
            fixture.args.leader = 2
            metrics = fixture.tmp / "metrics"
            metrics.mkdir()
            self.assertEqual(Acceptance.wait_samples(fixture), {})
            (metrics / "privchat_raft.fixture.local.2.prom").write_text(
                'privchat_raft_order_wait_channel_cancelled_total{node="2"} 3\n'
                'privchat_raft_order_wait_barrier_errors_total{node="2"} 1\n'
                'privchat_raft_order_wait_claims_max_microseconds{node="2"} 42\n'
                'privchat_raft_read_index_late_confirmations_total{node="2",group="1"} 2\n'
                'privchat_raft_read_index_retries_total{node="2",group="1"} 4\n'
                'privchat_raft_proposal_regular_slow_total{node="2",group="1"} 2\n'
                'privchat_raft_receipt_admission_slow_total{node="2",group="1"} 3\n'
                'privchat_raft_proposal_delivery_slow_total{node="2",group="1"} 5\n'
                'privchat_raft_proposal_slow_total{node="2",group="1"} 7\n'
                'privchat_raft_projection_wait_incomplete_total{node="2",group="0"} 3\n'
                'privchat_raft_journal_flushes_total{node="2",group="0"} 22\n'
            )
            self.assertEqual(Acceptance.wait_samples(fixture), {
                ("1","read_index"): {"retries_total": 4, "late_confirmations_total": 2},
                ("1","proposal"): {"slow_total": 7},
                ("1","proposal_regular"): {"slow_total": 2},
                ("1","proposal_delivery"): {"slow_total": 5},
                ("1","receipt_admission"): {"slow_total": 3},
                ("0","projection_wait"): {"incomplete_total": 3},
            })
            (metrics / "privchat_raft.fixture.local.3.prom").write_text(
                'privchat_raft_journal_full_slow_total{node="3",group="0"} 9\n'
                'privchat_raft_journal_apply_max_microseconds{node="3",group="1"} 123456\n'
            )
            (metrics / "privchat_raft.fixture.local.5.prom").write_text(
                'privchat_raft_journal_full_slow_total{node="5",group="1"} 17\n'
            )
            snapshot = Capacity.raft_sample(fixture)
            self.assertEqual(snapshot["journal_voters"], {
                "5": {"1": {"full_slow_total": 17}},
                "3": {"0": {"full_slow_total": 9}, "1": {"apply_max_microseconds": 123456}}
            })
            self.assertEqual(snapshot["order_wait"], {
                "channel": {"cancelled_total": 3}, "barrier": {"errors_total": 1},
                "claims": {"max_microseconds": 42},
            })
            groups = snapshot["groups"]
            self.assertEqual(groups["1"]["read_index_retries_total"], 4)
            self.assertEqual(groups["1"]["read_index_late_confirmations_total"], 2)
            self.assertEqual(groups["1"]["proposal_slow_total"], 7)
            self.assertEqual(groups["1"]["proposal_regular_slow_total"], 2)
            self.assertEqual(groups["1"]["proposal_delivery_slow_total"], 5)
            self.assertEqual(groups["1"]["receipt_admission_slow_total"], 3)
            self.assertEqual(groups["0"]["projection_wait_incomplete_total"], 3)

    def test_native_wal_soak_requires_every_voter_and_balanced_phase_counts(self):
        from gate_soak_status import check_native_wal
        with tempfile.TemporaryDirectory() as directory:
            fixture = Mock(tmp=Path(directory), leader=2, voter_ids=range(1, 4))
            root = fixture.tmp / "metrics"
            root.mkdir()
            rows = dict(wal_index_charged_bytes=2048, wal_index_admission_bytes=8192,
                        journal_wal_file_bytes=1234, journal_full_completed_total=4,
                        journal_apply_completed_total=3, journal_wal_write_completed_total=6,
                        journal_wal_sync_completed_total=3, journal_wal_replace_completed_total=1)
            for voter in (1, 2, 3):
                (root / f"privchat_raft.fixture.local.{voter}.prom").write_text(
                    "".join(f'privchat_raft_{k}{{node="{voter}",group="0"}} {n}\n'
                            for k,n in rows.items()))
            sample = Capacity.raft_sample(fixture)
            check_native_wal(sample, 1)
            sample["journal_voters"]["3"]["0"]["wal_sync_completed_total"] -= 1
            with self.assertRaisesRegex(ValueError, "phase counts"):
                check_native_wal(sample, 1)
            del sample["journal_voters"]["3"]
            with self.assertRaisesRegex(ValueError, "missing WAL voter"):
                check_native_wal(sample, 1)

    def test_short_runs_link_after_failed_group(self):
        script = Path(__file__).with_name("gate-msg-capacity.sh")
        with tempfile.TemporaryDirectory() as directory:
            scripts = Path(directory) / "scripts"
            scripts.mkdir()
            runner = scripts / script.name
            runner.write_bytes(script.read_bytes())
            (scripts / "gate-msg-e2e.sh").write_text(
                'echo "$*"\nif [[ "$*" == *"--capacity group"* ]]; then exit 1; fi\n'
            )
            result = subprocess.run(["bash", runner, "raft-short", "4"],
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 1, result.stderr)
            prefix = "multi --raft-release --raft-groups 4 --capacity "
            self.assertEqual(result.stdout.splitlines(), [
                prefix + "connections", prefix + "group --groups 4",
                prefix + "link", "Raft capacity failures 1/3",
            ])
            (scripts / "gate-msg-e2e.sh").write_text(
                'echo "$PRIVCHAT_RAFT_CHANNEL_BATCH $*"\n'
                'if [[ "$*" == *"--lost-commit-receipt"* ]]; then exit 1; fi\n'
            )
            result = subprocess.run(["bash", runner, "raft-pairs"], capture_output=True, text=True)
            self.assertEqual(result.returncode, 1, result.stderr)
            prefix = "1 multi --raft-release --raft-groups 4 "
            self.assertEqual(result.stdout.splitlines(), [
                prefix + "--capacity group --groups 4",
                prefix + "--pg-failover --acceptance interrupt --lost-commit-receipt",
                prefix + "--acceptance crash", "Raft capacity failures 1/3",
            ])


if __name__ == "__main__":
    unittest.main()
