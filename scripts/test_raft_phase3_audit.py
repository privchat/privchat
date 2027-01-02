"""Faults in the combined report must not promote a single run to dual coverage."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import raft_phase3_audit as audit


class CatalogRecovery(unittest.TestCase):
    def test_requires_distinct_gates_between_voter_comparisons_after_projection(self):
        projection = "remote projection verified [[1, [1, 1]], [2, [2, 2]]]"
        voters = "identical applied prefixes across all voters through [54, 17]"
        a, b = [f"PASS recovered Gate catalog and full offer fallback gate-{n}" for n in range(2)]
        lines = [projection, voters, a, b, voters]
        self.assertEqual(audit.verify_recovered_catalog(lines)["catalog_gates"], 2)
        for bad in ([projection, voters, a, a, voters], [a] + lines, lines[:-1],
                    [voters, a, b, projection, voters], [projection, a, b, voters],
                    [projection, voters, a, b + " stale", voters]):
            with self.assertRaises(ValueError):
                audit.verify_recovered_catalog(bad)


class FileEvidence(unittest.TestCase):
    def test_resource_stop_summary_never_echoes_unrecognized_reasons(self):
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "raft.log"
            for reason in ("disk", "rss", "disk_and_rss", "secret", ""):
                path.write_text("RuntimeError: local resource safety stop " + reason + "\n")
                suffix = "_" + reason if reason in ("disk", "rss", "disk_and_rss") else ""
                self.assertEqual(audit.missing_summary(path.parent), "sample lines=0, markers=resource_stop" + suffix)


    def test_directory_requires_exact_frozen_case_and_success(self):
        from phase3_file import DIRECTORY_CASE, DIRECTORY_CASES, verify_directory
        profile = "phase3-20261230123456"
        header = f"isolated {profile} Directory release"
        case = f"test {DIRECTORY_CASE} ... ok"
        standalone = f"test {DIRECTORY_CASES[1]} ... ok"
        renewal = f"test {DIRECTORY_CASES[2]} ... ok"
        summary = "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 7.82s"
        valid = [header, case, standalone, renewal, summary]
        self.assertEqual(verify_directory(valid, profile), DIRECTORY_CASE)
        for index in range(len(valid)):
            with self.assertRaises(ValueError):
                verify_directory(valid[:index] + valid[index+1:], profile)
        for rows in ([header, case, case, renewal, summary],
                     [header, case, standalone.replace("ok", "ignored"), renewal, summary],
                     [header, case, standalone, renewal.replace("ok", "ignored"), summary],
                     [header, "test unrelated ... ok", standalone, renewal, summary],
                     [header, case, standalone, renewal, summary.replace("3 passed", "2 passed")],
                     [header + " stale", case, standalone, renewal, summary]):
            with self.assertRaises(ValueError):
                verify_directory(rows, profile)


    def test_standalone_requires_discovery_all_checkpoints_and_sdk(self):
        rows = [
            "isolated phase3-123 release",
            "PASS prepared login clock advanced across transactions",
            "PASS authenticated Logic RPC probe gate-0",
            "PASS Gate catalog RTC public fields, reload, invalid config and mismatch gate-0",
            "PASS Gate catalog auth, list, detail, mismatch, disconnect and full offer fallback gate-0",
            "PASS authenticated Logic RPC probe gate-1",
            "PASS Gate catalog RTC public fields, reload, invalid config and mismatch gate-1",
            "PASS Gate catalog auth, list, detail, mismatch, disconnect and full offer fallback gate-1",
            "PASS standalone SDK history and PTS via Logic",
            "PASS SDK mark-read and reconnect via Logic channel writer",
            "PASS standalone Msg issuer lease before test issuer startup",
            "PASS standalone Logic login writes with dedicated role",
            "PASS replacement Msg retried outstanding login notice",
            "login notice retry intervals ms 30000 30751",
            "PASS login notice retried with original message ID",
            "PASS standalone Logic login history with SELECT-only role",
            "PASS system notice retry preserves one committed message and rejects conflicts",
            "remote system sender demotion fenced",
            "PASS Logic outbox failure rolled back message and PTS",
            "PASS delegated assistant send uses Logic and deduplicates after recovery",
            "PASS standalone Logic admin column grants and revocation",
            "PASS standalone Logic Direct atomic creation and retry",
            "PASS standalone Logic channel sync and fenced preference writes",
            "remote File owners 2 bytes each 65536 published 0 claimed 0",
            "remote File owners 2 bytes each 131072 published 1 claimed 1",
            "remote File owners 2 bytes each 196608 published 3 claimed 3",
            "PASS signed HTTPS File downloads and byte ranges on three objects",
            "PASS File owner resumed original session after SIGKILL",
            "PASS whole upload preflight miss and hit",
            "PASS SDK chunked upload resume metadata and dedup through Msg",
            "PASS SDK upload excluded expired File owner and pair recovered",
            "PASS call summary retained ID and PTS across Msg restart",
            "PASS standalone submit receipt lookup via Logic",
            "PASS independent Logic message writer enforced by PostgreSQL",
            "PASS standalone Logic call effect poll with dedicated role",
            "PASS standalone Logic call sweep with dedicated role",
            "PASS Logic executed four SDK existence checks",
            "PASS Logic admin join rolled back membership and announcement on outbox failure",
            "PASS admin join committed notice, PTS and post-join recipients",
            "PASS stalled stats shed duplicate request and concurrent authorized send committed",
            "PASS message counts match PostgreSQL UTC calendar windows",
            "PASS Logic retention after writer replacement preserves live and business keys",
            "PASS standalone committed heads and message counts 12",
            "PASS standalone discovery and two File publications",
            "PASS Msg retained one restricted writer session across File and Logic faults",
            "PASS writer outage fails readiness only and recovers",
            "PASS Msg rejected conflicting system account before Gate ingress",
            "multi tcp None phase1,phase2,phase3,phase4,phase5,phase8,phase11,phase12,phase13,phase14,phase33 passed",
        ]
        with self.assertRaises(ValueError):
            audit.verify_standalone(rows[:1] + ["PASS standalone Logic call effect poll with dedicated role"] + rows[1:], "phase3-123")
        for marker in ("PASS admin join committed notice, PTS and post-join recipients",
                       "PASS system notice retry preserves one committed message and rejects conflicts",
                       "PASS call summary retained ID and PTS across Msg restart",
                       "PASS File owner resumed original session after SIGKILL",
                       "PASS SDK upload excluded expired File owner and pair recovered"):
            for invalid in (rows[:1] + [marker] + rows[1:], [row for row in rows if row != marker]):
                with self.assertRaises(ValueError):
                    audit.verify_standalone(invalid, "phase3-123")
        checked = audit.verify_standalone(rows, "phase3-123")
        self.assertEqual(checked["claimed"], 3)
        self.assertEqual(checked["catalog_gates"], 2)
        self.assertEqual(checked["catalog_rtc_gates"], 2)
        self.assertTrue(checked["catalog_full_offer_fallback"])
        first = [s for s in rows if s.endswith(" gate-0")]
        second = [s for s in rows if s.endswith(" gate-1")]
        prefix = rows[:rows.index(first[0])]
        suffix = rows[rows.index(second[-1])+1:]
        for invalid in (prefix + first + first + suffix,
                        prefix + second + first + suffix,
                        prefix + suffix[:1] + first + second + suffix[1:],
                        [s.replace("full offer fallback", "partial offer") for s in rows],
                        [s.replace("invalid config", "unchecked config") for s in rows],
                        rows + [second[-1].replace("gate-1", "gate-2")]):
            self.assertNotEqual(invalid, rows)
            with self.assertRaises(ValueError):
                audit.verify_standalone(invalid, "phase3-123")
        self.assertEqual(checked["checked_channels"], 12)
        self.assertTrue(checked["delegated_assistant"])
        for count in ("0", "-2", "01", "12.0", "12 extra", ""):
            with self.subTest(count=count), self.assertRaises(ValueError):
                audit.verify_standalone([r.replace("counts 12", "counts "+count) for r in rows], "phase3-123")
        self.assertTrue(checked["remote_call_sweep"])
        for index in (2, 11, *range(-17, 0)):
            with self.assertRaises(ValueError):
                audit.verify_standalone(rows[:1]+[rows[index]]+rows[1:], "phase3-123")
        self.assertEqual(checked["login_retry_ms"], [30000, 30751])
        for bad in ("29999 31000", "31000 29999", "31000", "30000 nan"):
            with self.subTest(timing=bad), self.assertRaises(ValueError):
                audit.verify_standalone([r.replace("30000 30751", bad) for r in rows], "phase3-123")
        with self.assertRaises(ValueError):
            audit.verify_standalone(rows[:1] + ["login notice retry intervals ms 30000 30751"] + rows[1:], "phase3-123")
        for i in range(len(rows)):
            with self.assertRaises(ValueError):
                audit.verify_standalone(rows[:i] + rows[i+1:], "phase3-123")
        with self.assertRaises(ValueError):
            audit.verify_standalone(rows, "phase3-456")

    def test_requires_all_five_distinct_cases_for_the_exact_release(self):
        from phase3_file import CASES, verify
        profile = "phase3-20261228172052"
        header = f"isolated {profile} File release"
        rows = [f"test file_listener::{name} ... ok" for name in sorted(CASES)]
        summary = "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 11 filtered out; finished in 5.38s"
        self.assertEqual(len(verify([header, *rows, summary], profile)), 5)
        for lines in ([header, *rows[1:], summary], [header, *rows[1:], rows[1], summary],
                      [header, *rows, summary, summary], [header, summary.replace("5 passed", "0 passed")],
                      [header, *rows, summary.replace("0 ignored", "1 ignored")],
                      [header + "2", *rows, summary], [header, *rows]):
            with self.assertRaises(ValueError):
                verify(lines, profile)


class Download(unittest.TestCase):
    def test_requires_all_real_database_cases(self):
        from phase3_file import DOWNLOAD_CASES, verify_download
        profile = "phase3-20261228172052"
        header = f"isolated {profile} Download release"
        rows = [f"test {name} ... ok" for name in sorted(DOWNLOAD_CASES)]
        summary = "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s"
        self.assertEqual(verify_download([header, *rows, summary], profile), sorted(DOWNLOAD_CASES))
        for lines in ([header, *rows[1:], summary], [header, *rows[1:], rows[1], summary],
                      [header, *rows, summary.replace("0 ignored", "1 ignored")],
                      [header + "2", *rows, summary], [header, *rows, summary, summary]):
            with self.assertRaises(ValueError):
                verify_download(lines, profile)


class Pair(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.profile = "phase3-20261228172052"
        ingress = dict(term=1, leader=1, slots_per_gate=[2, 2], classified=[2, 3], directory=True)
        direct = dict(build="a")
        routed = dict(build="a", runner="b")
        outcome = dict(elapsed_s=75, result="smoke-only")
        for name, value in (("pins", routed), ("fingerprints", direct), ("verify", outcome)):
            mock = patch.object(audit, name, return_value=value.copy())
            mock.start()
            self.addCleanup(mock.stop)
        for name, hashes in (("smoke", direct), ("routed-smoke", routed)):
            path = self.root/name
            path.mkdir()
            meta = dict(profile=self.profile, groups=2, seconds=60, sha256=hashes)
            result = outcome.copy()
            row = {}
            if name == "routed-smoke":
                meta["path"] = "routed"
                result["ingress"] = row["routed"] = ingress
            else:
                row["direct"] = dict(term=1, leader=1, slots_per_gate=[1, 1])
            row["service_rss_kib"] = [10, 20, 30, 40]
            row["ha"] = dict(directory_leases=[5, 2], flush=100, replay=101)
            result["service_growth_kib"] = None
            (path/"inputs.json").write_text(json.dumps(meta))
            (path/"result.json").write_text(json.dumps({**meta, **result}))
            (path/"raft.log").write_text(json.dumps(dict(raft_audit=row, projection_sample={"groups": {"0": {"term": 1, "leader_id": 1}}})))
            from gate_soak_status import SPLIT_CHECKPOINTS
            log = path/"raft.log"
            next_row = json.loads(log.read_text())
            next_row["raft_audit"]["ha"].update(flush=200, replay=201)
            log.write_text("\n".join([log.read_text(), json.dumps(next_row), *SPLIT_CHECKPOINTS, "PASS raft verified"]))

    def test_routed_requires_service_and_standby_evidence(self):
        path = self.root/"routed-smoke/raft.log"
        raw = path.read_text()
        for invalid in (raw.replace("claimed 3", "claimed 1"),
                        raw.replace('"replay": 101', '"replay": 99'),
                        raw.replace('"service_rss_kib"', '"old_rss"')):
            path.write_text(invalid)
            with self.assertRaises(ValueError):
                audit.check_pair(self.root, self.profile, 60)

    def test_missing_file_or_service_sample(self):
        path = self.root/"smoke/raft.log"
        raw = path.read_text()
        for broken in (raw.replace("claimed 3", "claimed 2"),
                       raw.replace("[10, 20, 30, 40]", "[10, 20, 30]", 1),
                       raw.replace("[5, 2]", "[7, 0]", 1)):
            path.write_text(broken)
            with self.assertRaisesRegex(ValueError, "Logic"):
                audit.check_pair(self.root, self.profile, 60)

    def test_reject_stale_or_missing_standby(self):
        path = self.root/"smoke/raft.log"
        raw = path.read_text()
        for broken in (raw.replace('"replay": 101', '"replay": 99'),
                       raw.replace('"flush": 200', '"flush": 100'),
                       raw.replace('"replay": 201', '"replay": true'),
                       raw.replace('"replay": 101', '"missing": 101')):
            path.write_text(broken)
            with self.assertRaisesRegex(ValueError, "standby"):
                audit.check_pair(self.root, self.profile, 60)

    def test_missing_summaries_report_both_paths_without_raw_logs(self):
        for folder in ("smoke", "routed-smoke"):
            (self.root/folder/"result.json").unlink()
        (self.root/"smoke/raft.log").write_bytes(
            b'{"round":1}\nsecret SessionNotReady\xff\nrecoverable auth error code=10002')
        (self.root/"routed-smoke/raft.log").write_bytes(
            b"voter log events {1: {'writer_lock_query_timeout': 1}}")
        with self.assertRaises(ValueError) as exc:
            audit.check_pair(self.root, self.profile, 60)
        self.assertEqual(str(exc.exception),
                         "smoke missing result.json: direct (sample lines=1, markers=session_not_ready,token_expired); "
                         "routed (sample lines=0, markers=writer_lock_query_timeout)")

    def test_smoke_cannot_pass_long(self):
        self.assertEqual(set(audit.check_pair(self.root, self.profile, 60)), {"direct", "routed"})
        for folder in ("smoke", "routed-smoke"):
            (self.root/folder).rename(self.root/folder.replace("smoke", "long"))
        with self.assertRaisesRegex(ValueError, "input mismatch"):
            audit.check_pair(self.root, self.profile, 86400)

    def test_different_build(self):
        audit.pins.return_value["build"] = "c"
        with self.assertRaisesRegex(ValueError, "build changed"):
            audit.check_pair(self.root, self.profile, 60)

    def test_duplicate_routed_log(self):
        (self.root/"smoke/raft.log").write_bytes((self.root/"routed-smoke/raft.log").read_bytes())
        with self.assertRaisesRegex(ValueError, "routed samples"):
            audit.check_pair(self.root, self.profile, 60)

    def test_direct_requires_stable_confirmed_coordinator(self):
        path = self.root/"smoke/raft.log"
        row = json.loads(path.read_text().splitlines()[0])
        self.assertEqual(audit.check_direct([row, row])["slots_per_gate"], [1, 1])
        for field, value in (("term", 2), ("leader", 3), ("slots_per_gate", [1, 2]),
                             ("slots_per_gate", [True, True])):
            changed = json.loads(path.read_text().splitlines()[0])
            changed["raft_audit"]["direct"][field] = value
            with self.assertRaises(ValueError):
                audit.check_direct([row, changed])
        with self.assertRaises(ValueError):
            audit.check_direct([{"raft_audit": {}}])

    def test_wrong_result(self):
        p = self.root/"routed-smoke/result.json"
        p.write_text(p.read_text().replace("smoke-only", "passed-24h"))
        with self.assertRaisesRegex(ValueError, "summary mismatch"):
            audit.check_pair(self.root, self.profile, 60)

    def test_no_preflight(self):
        (self.root/"acceptance.status").write_text("passed")
        with self.assertRaisesRegex(ValueError, "incomplete preflight"):
            audit.check_preflight(self.root)


class Reconnect(unittest.TestCase):
    def setUp(self):
        self.lines = [name+" per second {2: 5, 3: 11} last_s 4.0"
                      for name in ("registered", "authenticated", "difference", "recovered")]
        self.lines += ["difference samples 16 p99_ms 11.2", "submit samples 16 p99_ms 27.5"]

    def test_rounding_to_next_second(self):
        self.assertEqual(audit.reconnect(self.lines)["recovered"]["per_second"], {2: 5, 3: 11})

    def test_incomplete_recovery(self):
        for change in ("{2: 5, 3: 10} last_s 4.0", "{3: 1, 3: 16} last_s 4.0", "{3: 16} last_s 4.1"):
            with self.assertRaises(ValueError):
                audit.reconnect(["registered per second " + change] + self.lines[1:])
        with self.assertRaises(ValueError):
            audit.reconnect(self.lines[:-1])
