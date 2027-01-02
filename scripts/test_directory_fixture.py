import tempfile
from pathlib import Path
import unittest

from directory_fixture import NoticeHandoff, ProjectionAudit, verify_projection_log, verify_receipt_session
from unittest.mock import Mock, patch


class LoginEvidence(unittest.TestCase):
    def test_submit_receipt_requires_single_statement_and_logic_writer(self):
        from directory_fixture import verify_submit_receipt_reader
        log = Mock()
        query = (b"logic-messages LOG: execute s1: SELECT r.server_msg_id, r.pts, r.channel_id, r.channel_type, r.decision,\n"
                 b"    r.created_at AS receipt_timestamp\n    FROM privchat_client_msg_registry r\n"
                 b"    WHERE r.sender_id = $1 AND r.device_id = $2 AND r.local_message_id = $3\n")
        log.read_bytes.return_value = query + query.replace(b": SELECT", b": \n\t    SELECT")
        verify_submit_receipt_reader(log)
        for invalid in [b"", query.replace(b"$3", b"$1"), query + query.replace(b"logic-messages", b"msg"),
                        query.replace(b"    FROM", b"msg LOG: execute s2: SELECT 1\n    FROM")]:
            log.read_bytes.return_value = invalid
            with self.assertRaises(ValueError):
                verify_submit_receipt_reader(log)

    def test_effect_poll_requires_dedicated_role_and_complete_lock_query(self):
        from directory_fixture import verify_call_effects
        line = (b"logic-effects LOG: execute sqlx_s_2: SELECT id,call_id,kind,payload FROM privchat_call_effects\n"
                b"         WHERE NOT completed AND next_attempt_at <= (extract(epoch from statement_timestamp())*1000)::bigint ORDER BY id FOR UPDATE SKIP LOCKED LIMIT 1\n")
        log = Mock()
        log.read_bytes.return_value = line * 2
        verify_call_effects(log)
        for data in (b"", line[:-5], line + line.replace(b"logic-effects", b"msg")):
            log.read_bytes.return_value = data
            with self.assertRaises(ValueError):
                verify_call_effects(log)

    def test_call_sweep_requires_only_dedicated_logic_connection(self):
        from directory_fixture import verify_call_sweep
        line = (b"logic-sweep LOG: execute sqlx_s_1: SELECT call_id FROM privchat_calls "
                b"WHERE state <> 'ended' ORDER BY updated_at,call_id LIMIT 100\n")
        log = Mock()
        log.read_bytes.return_value = line * 2
        verify_call_sweep(log)
        for data in (b"", line[:-3], line + line.replace(b"logic-sweep", b"msg")):
            log.read_bytes.return_value = data
            with self.assertRaises(ValueError):
                verify_call_sweep(log)


    def test_history_requires_remote_count_page_and_detail_after_offset(self):
        from directory_fixture import verify_history_session
        prefix = b"logic-planner LOG: execute sqlx_s_1: "
        rows = [prefix + text + b"\n" for text in (
            b"SELECT count(*) FROM privchat_login_logs WHERE TRUE AND user_id=$1",
            b"SELECT log_id,user_id,device_id,device_type,device_name,ip_address,status,risk_score,"
            b"is_new_device,is_new_location,created_at FROM privchat_login_logs WHERE TRUE AND user_id=$1"
            b" ORDER BY created_at DESC, log_id DESC LIMIT $2 OFFSET $3",
            b"SELECT * FROM privchat_login_logs WHERE log_id=$1",
        )]
        good = b"".join(rows)
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp)/"pg.log"
            log.write_bytes(good)
            verify_history_session(log, 0)
            for bad in (good.replace(b"logic-planner", b"msg"), b"".join(reversed(rows)),
                        good.replace(b"created_at DESC, log_id DESC", b"created_at DESC"),
                        good.replace(b"log_id,user_id", b"log_id,token_jti,user_id"),
                        *[good.replace(row, b"") for row in rows]):
                log.write_bytes(good + bad)
                with self.assertRaises(ValueError):
                    verify_history_session(log, len(good))

    def test_only_post_handoff_planner_statements_in_order(self):
        from directory_fixture import verify_login_session
        prefix = b"logic-planner LOG: execute sqlx_s_1: "
        rows = [prefix + text + b"\n" for text in (
            b"SELECT * FROM privchat_login_logs WHERE token_jti=$1 ORDER BY log_id LIMIT 1",
            b"SELECT nextval('privchat_login_logs_log_id_seq'),now_millis(),",
            b"INSERT INTO privchat_login_logs\n    (log_id,user_id,device_id,token_jti,token_created_at)",
        )]
        good = b"".join(rows)
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp)/"pg.log"
            log.write_bytes(good)
            verify_login_session(log, 0)
            for bad in (good.replace(b"logic-planner", b"msg"), b"".join(reversed(rows)),
                        *[good.replace(row, b"") for row in rows]):
                log.write_bytes(good + bad)
                with self.assertRaises(ValueError):
                    verify_login_session(log, len(good))


class SDKUploadEvidence(unittest.TestCase):
    def test_requires_four_independent_logic_queries(self):
        from phase3_upload import verify_issuer_queries
        prefix = "logic-publication LOG: execute sqlx_s_2: "
        lookup = "EXISTS(SELECT 1 FROM public.privchat_attachment_objects WHERE plaintext_sha256=$1)"
        allocate = "nextval('public.privchat_file_uploads_id_seq')"
        line = prefix + f"SELECT CASE WHEN NOT $2 AND {lookup} THEN 0::bigint ELSE {allocate} END"
        verify_issuer_queries([line] * 4)
        for lines in ([line] * 2, [line] * 5, [line] * 3 + [line.replace("logic-publication", "msg")],
                      [line] * 4 + [prefix + "SELECT " + lookup],
                      [line] * 4 + [prefix + "SELECT " + allocate]):
            with self.assertRaises(RuntimeError):
                verify_issuer_queries(lines)

    @patch("phase3_upload.subprocess.run")
    def test_requires_fresh_sealed_grant_matching_sdk_and_redacts_output(self, run):
        from phase3_upload import sdk_upload
        ports = {"file-2": 4202, "file-1": 4201}
        chunked = "PASS chunked upload resume metadata and dedup file_id=123"
        marker = "PASS whole upload preflight miss and hit\n" + chunked
        for output, rows in [(chunked, "6|1|1"), (marker, "6|0|1"), (marker, "6|1|0"), (marker, "5|1|1"), (marker+"x", "6|1|1"),
                             (marker+"\n"+marker, "6|1|1"), ("", "6|1|1")]:
            run.return_value = Mock(returncode=0, stdout="secret\n"+output)
            with self.assertRaises(RuntimeError) as error:
                sdk_upload(".", "chunked", {}, ports, Mock(side_effect=[rows, "7"]))
            self.assertNotIn("secret", str(error.exception))
        run.return_value = Mock(returncode=0, stdout=marker)
        sql = Mock(side_effect=["6|1|1", "7"])
        sdk_upload(".", "chunked", {}, ports, sql)
        sdk_upload(".", "chunked", {}, ports, Mock(side_effect=["6|1|1", "37"]), attempt_offset=30)
        with self.assertRaises(RuntimeError):
            sdk_upload(".", "chunked", {}, ports, Mock(side_effect=["6|1|1", "38"]), attempt_offset=30)
        self.assertIn("g.file_id=123", sql.call_args_list[0].args[0])
        self.assertIn("g.node='file-1'", sql.call_args_list[0].args[0])
        self.assertEqual(run.call_args.kwargs["env"]["PRIVCHAT_TEST_FILE_PORTS"], "[4201, 4202]")


class ProjectionEvidence(unittest.TestCase):
    def test_soak_rejects_single_writer_async_standby_or_missing_file(self):
        from directory_fixture import SoakHA
        writers = "\n".join(["directory-a|1|gate-0", "directory-a|2|1", "directory-a|2|2",
                             "directory-a|2|3", "directory-a|3|file-1", "directory-b|1|gate-1",
                             "directory-b|3|file-2"])
        for replacement, reason in [
                ("!expired|3|file-2", "live=6/7.*inactive=.*!expired"),
                ("directory-a|3|file-2", "live=7/7.*unexpected=.*directory-a"),
                ("!stale-writer|3|file-2", "live=6/7.*!stale-writer"),
                ("", "live=6/7.*missing=.*file-2"),
                ("directory-b|3|file-2\ndirectory-b|3|file-2", "live=8/7.*unexpected=.*file-2")]:
            primary = Mock(side_effect=["", writers.replace("directory-b|3|file-2", replacement)])
            with self.assertRaisesRegex(ValueError, reason):
                SoakHA(primary, Mock()).sample()
            self.assertEqual(primary.call_count, 2)
        rows = "\n".join(map(str, range(7)))
        for owners, mode, replay, copy in [
                (writers.replace("directory-b", "directory-a"), "sync", "12", rows),
                (writers, "async", "12", rows), (writers, "sync", "", rows),
                (writers, "sync", "12", rows[:-1])]:
            primary = Mock(side_effect=["", owners, mode, "12", rows])
            secondary = Mock(side_effect=[replay, copy])
            with self.assertRaises(ValueError):
                SoakHA(primary, secondary).finish()
        primary = Mock(side_effect=["", writers, "sync", "12"])
        secondary = Mock(side_effect=["10", "13"])
        self.assertEqual(SoakHA(primary, secondary).sample()["replay"], 13)
        for notices, replica in [("", ""), ("11|22|33|44|55", "11|22|33|44|56")]:
            primary = Mock(side_effect=["", writers, "sync", "12", rows, notices])
            secondary = Mock(side_effect=["13", rows, replica])
            with self.assertRaisesRegex(ValueError, "login notices"):
                SoakHA(primary, secondary).finish()

    def test_promoted_state_must_precede_wal_replay(self):
        from directory_fixture import PromotionAudit
        state = ["\n".join(str(i) for i in range(8)), "first\nsecond", "12|8|99"]
        before = Mock(side_effect=[*state, "sync", "0"])
        audit = PromotionAudit(before, Mock(mid="11", at="12"), "restart-ack-1-1")
        for index in range(4):
            rows = [*state, "0", "33", "33"]
            rows[index] = "1"
            with self.assertRaises((ValueError, AssertionError)):
                audit.check(Mock(side_effect=rows))
        with patch("builtins.print"):
            audit.check(Mock(side_effect=[*state, "0", "35", "33"]))
        self.assertEqual((audit.grants, audit.faults), (35, 33))

    def test_routed_snapshot_requires_exact_msg_issuer(self):
        from directory_fixture import PromotionAudit
        rows = [str(i) for i in range(8)]
        def snapshot(extra):
            return PromotionAudit(Mock(side_effect=["\n".join(rows + extra), "first\nsecond",
                                                    "12|8|99", "sync", "0"]),
                                  Mock(mid="11", at="12"), "restart-ack-1-1", msg_issuer=True)
        snapshot(["4|msg-issuer|2|lease"])
        for invalid in ([], ["4|issuer|1|lease"], ["4|msg-issuer-extra|2|lease"]):
            with self.assertRaises(AssertionError):
                snapshot(invalid)

    def test_rejects_unpublished_or_duplicate_file_grants(self):
        from phase3_upload import UploadProbe
        with tempfile.TemporaryDirectory() as tmp:
            probe = UploadProbe.__new__(UploadProbe)
            probe.tmp = Path(tmp)
            probe.ready = Mock(return_value=True)
            probe.issuer = Mock()
            probe.issuer.wait.return_value = 0
            for stage, counts, attempts in [(0,"2|2|0|0","3"), (1,"3|2|1|1","4"), (2,"4|2|4|4","5")]:
                (probe.tmp/f"upload-done-{stage}").touch()
                for rows, tries in [(counts,"2"), ("3|1|3|3",attempts), ("3|2|1|0",attempts)]:
                    probe.sql = Mock(side_effect=[rows, tries])
                    with self.assertRaises(RuntimeError):
                        probe.advance(stage)

    def test_rejects_missing_or_wrong_owner_claims(self):
        from phase3_upload import UploadProbe
        with tempfile.TemporaryDirectory() as tmp:
            probe = UploadProbe.__new__(UploadProbe)
            probe.tmp = Path(tmp)
            probe.ready = Mock(return_value=True)
            probe.issuer = Mock()
            probe.issuer.wait.return_value = 0
            (probe.tmp/"upload-done-2").touch()
            for claims in ["2|2|2|2","3|2|3|3","3|3|2|3","3|3|3|2","4|3|3|3"]:
                probe.sql = Mock(side_effect=["4|2|4|4", "5", claims])
                with self.assertRaisesRegex(RuntimeError, "claim count"):
                    probe.advance(2)

    def test_requires_three_signed_downloads(self):
        from phase3_upload import UploadProbe
        with tempfile.TemporaryDirectory() as tmp:
            probe = UploadProbe.__new__(UploadProbe)
            probe.tmp = Path(tmp)
            probe.ready = Mock(return_value=True)
            probe.issuer = Mock()
            probe.issuer.wait.return_value = 0
            (probe.tmp/"upload-done-2").touch()
            for count in (None, "2", "4"):
                if count is not None:
                    (probe.tmp/"signed-downloads").write_text(count)
                probe.sql = Mock(side_effect=["4|2|4|4", "5", "3|3|3|3"])
                with self.assertRaisesRegex(RuntimeError, "signed File downloads"):
                    probe.advance(2)

    def test_burst_requires_distinct_valid_first_receipts(self):
        for rows in ("0|0|0|0", "2|1|2|1", "2|2|1|1", "401|401|401|1", "2|2|2|0", "2|2|2|3"):
            with self.subTest(rows=rows):
                audit = ProjectionAudit(Mock(side_effect=["400", rows]), Mock(poll=lambda: None), 1)
                audit.owners.append((1, [1], "boot"))
                with self.assertRaises(AssertionError):
                    audit.verify("burst")

    def test_notice_binds_local_message_server_message_time_and_leader(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            sql = Mock(return_value="123")
            notice = NoticeHandoff(sql, d)
            for invalid in ["", "1|0", "-1|42", "1|42; SELECT 1", "1|42|123"]:
                (d/"notice-message").write_text(invalid)
                with self.assertRaises(ValueError):
                    notice.held()
            (d/"notice-message").write_text("12|42")
            self.assertTrue(notice.held())
            for count in ["0", "2"]:
                sql.return_value = count
                with self.assertRaises(ValueError):
                    notice.release()
            sql.return_value = "1"
            notice.release()
            for wrong in ("13|42|123", "12|41|123", "12|42|122"):
                (d/"notice-received").write_text(wrong)
                with self.assertRaises(ValueError):
                    notice.completed(3)
            (d/"notice-received").write_text("12|42|123")
            self.assertFalse(notice.completed(3))
            sql.return_value = "3"
            self.assertTrue(notice.completed(3))

    def test_channel_entity_sync_requires_full_and_incremental_planner_reads(self):
        from directory_fixture import verify_channel_sync_session
        read = b"logic-planner LOG:  execute s1: SELECT /* channel entity page */\n"
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp)/"pg.log"
            profile = read.replace(b"channel entity", b"related profile")
            friend = read.replace(b"channel entity", b"friendship")
            detail = read.replace(b"channel entity page", b"account detail")
            search = read.replace(b"channel entity page", b"account search")
            pending = read.replace(b"channel entity page", b"relationship pending")
            blocks = read.replace(b"channel entity page", b"relationship blocks")
            policy = read.replace(b"channel entity page", b"relationship policy")
            block = read.replace(b"SELECT /* channel entity page", b"INSERT /* relationship block")
            unblock = read.replace(b"SELECT /* channel entity page", b"DELETE /* relationship unblock")
            valid = read * 2 + profile * 3 + friend + detail * 2 + search * 2 + block + unblock + policy * 2 + pending + blocks * 2
            log.write_bytes(read + valid)
            verify_channel_sync_session(log, len(read))
            for record in (read, profile, friend, detail, search, block, unblock, policy, pending, blocks):
                for bad in (valid.replace(record, b"", 1),
                            valid + record.replace(b"logic-planner", b"msg")):
                    log.write_bytes(bad)
                    with self.assertRaises(ValueError):
                        verify_channel_sync_session(log, 0)

    def test_preference_roles_and_idempotent_retries(self):
        from directory_fixture import verify_preference_session
        read = b"logic-planner LOG:  execute s1: SELECT CASE WHEN COALESCE(CASE\n"
        write = b"logic-projector LOG:  execute s2: INSERT INTO privchat_user_channels AS u\n"
        good = read + (read + write + read) * 4 + read + write
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp)/"pg.log"
            log.write_bytes(write + good)
            verify_preference_session(log, len(write))
            for bad in (good.replace(b"logic-planner", b"msg", 1),
                        good.replace(b"logic-projector", b"msg", 1),
                        good + write, good[len(read):], (read + read + write) * 3):
                log.write_bytes(bad)
                with self.assertRaises(ValueError):
                    verify_preference_session(log, 0)

    def test_privacy_update_requires_logic_plan_after_handoff(self):
        from directory_fixture import verify_privacy_session
        entry = (b"logic-planner LOG:  execute sqlx_s_8: SELECT sync_version, "
                 b"nextval('public.privchat_user_entity_sync_version_seq'),\n "
                 b"public.now_millis(), COALESCE(privacy_settings, '{}'::jsonb) || $2::jsonb\n "
                 b"FROM public.privchat_users WHERE user_id=$1\n")
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp)/"pg"
            for row in (b"", entry.replace(b"logic-planner", b"msg"),
                        entry.replace(b"privacy_settings", b"other")):
                log.write_bytes(entry + row)
                with self.assertRaises(ValueError):
                    verify_privacy_session(log, len(entry))
            log.write_bytes(entry + entry)
            verify_privacy_session(log, len(entry))

    def test_sdk_history_requires_fresh_authorized_reads_and_one_sdk_result(self):
        from directory_fixture import verify_sdk_history
        marker = "PASS SDK authorized PTS and committed history window\n"
        prefix = b"logic-channels LOG:  execute sqlx_s_3: "
        head = prefix + b"SELECT c.channel_id, COALESCE(p.current_pts, 0)\n FROM privchat_channels c LEFT JOIN privchat_channel_pts p\n"
        page = prefix + b"\n\tWITH pivot AS MATERIALIZED (\n SELECT c.server_latest_message_pts,c.server_latest_message_id,\n"
        search = prefix + b"SELECT message_id, channel_id, sender_id, message_type, content, created_at\n FROM privchat_messages m\n WHERE privchat_search_tokens(m.content)\n"
        difference = prefix + b"WITH visible_difference AS MATERIALIZED (\n SELECT COALESCE($4::bigint,p.current_pts,0) AS head,\n"
        good = head + page + page + search + difference
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "postgres.log"
            for invalid in (b"", head + page + search + difference, page + page + search + difference,
                            head + page + page + search, head + page + page + difference, good + search.replace(b"logic-channels", b"msg")):
                log.write_bytes(good + invalid)
                with self.assertRaises(ValueError):
                    verify_sdk_history(log, len(good), marker)
            log.write_bytes(good)
            verify_sdk_history(log, 0, marker)
            from directory_fixture import verify_history_queries
            with self.assertRaises(ValueError):
                verify_history_queries(log, 0, b"logic-planner")
            log.write_bytes(good.replace(b"logic-channels", b"logic-planner"))
            verify_history_queries(log, 0, b"logic-planner")
            log.write_bytes(good)
            for output in ("", marker * 2):
                with self.assertRaises(ValueError):
                    verify_sdk_history(log, 0, output)

    def test_heads_require_fresh_authorized_logic_query(self):
        from directory_fixture import verify_heads_session
        entry = (b"logic-planner LOG:  execute sqlx_s_9: SELECT c.channel_id, COALESCE(p.current_pts, 0)\n"
                 b" FROM privchat_channels c LEFT JOIN privchat_channel_pts p USING(channel_id)\n"
                 b" WHERE c.channel_id=ANY($1) AND\n"
                 b" ((c.channel_type=0 AND $2 IN (c.direct_user1_id,c.direct_user2_id)) OR\n"
                 b" (c.channel_type=1 AND EXISTS(SELECT 1 FROM privchat_group_members m\n"
                 b" WHERE m.group_id=c.group_id AND m.user_id=$2 AND m.left_at IS NULL)))\n")
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "postgres.log"
            for bad in (b"", entry.replace(b"logic-planner", b"msg"),
                        entry.replace(b"m.left_at IS NULL", b"true"),
                        entry.replace(b"$2 IN", b"$1 IN"), entry[:-5]):
                log.write_bytes(entry + bad)
                with self.assertRaises(ValueError):
                    verify_heads_session(log, len(entry))
            log.write_bytes(entry + entry)
            verify_heads_session(log, len(entry))

    def test_position_requires_fresh_versioned_planner_query(self):
        from directory_fixture import verify_position_session
        entry = (b"logic-planner LOG:  execute sqlx_s_3: SELECT COALESCE(p.current_pts,0)+1,"
                 b"nextval('public.privchat_commit_log_id_seq')\n FROM public.privchat_channels c "
                 b"LEFT JOIN public.privchat_channel_pts p USING(channel_id)\n "
                 b"WHERE c.channel_id=$1 AND c.membership_version=$2\n")
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp)/"pg"
            for row in (b"", entry.replace(b"logic-planner", b"msg"),
                        entry.replace(b"membership_version", b"other")):
                log.write_bytes(entry + row)
                with self.assertRaises(ValueError):
                    verify_position_session(log, len(entry))
            log.write_bytes(entry + entry)
            verify_position_session(log, len(entry))

    def test_claim_recheck_must_surround_fresh_device_fence(self):
        from directory_fixture import verify_claim_session
        claim = (b"logic-planner LOG:  execute sqlx_s_1: SELECT r.channel_id,r.channel_type,r.server_msg_id,r.pts,r.decision,\n"
                 b" r.created_at, NOT m.revoked\n"
                 b" FROM privchat_client_msg_registry r LEFT JOIN privchat_messages m\n"
                 b" ON m.message_id=r.server_msg_id AND m.channel_id=r.channel_id\n"
                 b" AND m.sender_id=r.sender_id AND m.pts=r.pts AND m.local_message_id=r.local_message_id\n"
                 b" WHERE r.sender_id=$1 AND r.device_id=$2 AND r.local_message_id=$3 LIMIT 2\n")
        fence = (b"logic-planner LOG:  execute sqlx_s_2: SELECT session_state=0 AND session_version=$3\n"
                 b" FROM privchat_devices WHERE user_id=$1 AND device_id=$2 FOR SHARE\n")
        valid = claim + fence + claim
        with tempfile.TemporaryDirectory() as root:
            log = Path(root)/"postgres.log"
            for invalid in (claim + fence, fence + claim*2, claim*2 + fence,
                            valid.replace(b"logic-planner", b"msg", 1),
                            valid.replace(b"r.device_id=$2", b"true"),
                            valid.replace(b"FOR SHARE", b"")):
                log.write_bytes(valid + invalid)
                with self.assertRaises(ValueError):
                    verify_claim_session(log, len(valid))
            log.write_bytes(valid + valid)
            verify_claim_session(log, len(valid))

    def test_receipt_requires_new_planner_lock(self):
        with tempfile.TemporaryDirectory() as root:
            log = Path(root)/"postgres.log"
            entry = (b"logic-planner LOG:  execute sqlx_s_2: SELECT session_state=0 AND session_version=$3\n"
                     b"\t   FROM privchat_devices WHERE user_id=$1 AND device_id=$2 FOR SHARE\n")
            for invalid in (b"", entry.replace(b"logic-planner", b"logic-projector"),
                            entry.replace(b" FOR SHARE", b""), entry.replace(b"$3", b"1")):
                log.write_bytes(entry + invalid)
                with self.assertRaises(ValueError):
                    verify_receipt_session(log, len(entry))
            log.write_bytes(entry + entry)
            verify_receipt_session(log, len(entry))

    def test_requires_both_terms_and_exact_recovery(self):
        lines = [
            "Raft leader 1",
            "remote File owners 2 bytes each 65536 published 0 claimed 0",
            "remote Logic replaced and leases renewed",
            "remote login audit planned and projected",
            "remote system senders verified", "remote direct lookup verified", "remote login history verified", "remote channel entity sync verified", "remote preferences replicated", "remote login notice pending before crash",
            "remote privacy plan applied",
            "remote notice held",
            "remote timeline position verified",
            "quorum applied, PostgreSQL projection pending",
            "remote File owners 2 bytes each 131072 published 1 claimed 1",
            "Raft leader 3",
            "replayed unread 1",
            "remote File owners 2 bytes each 196608 published 3 claimed 3",
            "remote claim rechecked across device fence",
            "remote channel heads verified",
            "remote SDK history recovered via Logic",
            "remote notice delivered by 3",
            "remote receipt session verified",
            "remote login audit preserved", "remote preferences recovered",
            "PASS system notice retry preserves one committed message and rejects conflicts", "remote system sender demotion fenced", "remote direct repair replicated", "remote system senders recovered", "remote direct lookup recovered", "remote login history recovered", "remote login notice committed after crash",
            "remote privacy recovered",
            "lost ACK, SIGKILL, recovered same ID, one commit, read reconciled 4.5",
            "two consecutive idle samples on 3 processes",
            "identical applied prefixes across all voters through [7, 5]",
            "remote projection verified [[1,[2,9]],[3,[4,10]]]",
            "PASS remote join planning rolled back before Logic projection",
            "PASS admin join committed notice, PTS and post-join recipients",
            "PASS message counts match PostgreSQL UTC calendar windows",
            "PASS Logic retention after writer replacement preserves live and business keys",
            "identical applied prefixes across all voters through [9, 5]",
        ]
        for invalid in ("[7, 5]", "[10, 4]", "[0, 6]", "[9, true]"):
            with self.assertRaises(ValueError):
                verify_projection_log(lines[:-1]+[lines[-1].replace("[9, 5]", invalid)])
        self.assertTrue(verify_projection_log(lines)["remote_preferences"])
        with self.assertRaises(ValueError):
            verify_projection_log([line.replace("preferences recovered", "preferences recovered partially")
                                   for line in lines])
        self.assertTrue(verify_projection_log(lines)["remote_login_notice"])
        self.assertEqual(verify_projection_log(lines)["recovery_s"], 4.5)
        from directory_fixture import PG_PROMOTED
        idx = lines.index("quorum applied, PostgreSQL projection pending") + 1
        promoted = lines[:idx] + [PG_PROMOTED] + lines[idx:]
        self.assertTrue(verify_projection_log(promoted, promotion=True)["pg_failover"])
        advanced = promoted + [
            "File handoff coordinator 3 1",
            "PASS whole upload preflight miss and hit",
            "PASS SDK chunked upload resume metadata and dedup through Msg",
            "PASS SDK upload token and offset survived coordinator change",
            lines[-1].replace("[9, 5]", "[10, 6]"),
            "PASS replacement Msg issued SDK upload with one File owner down",
            lines[-1].replace("[9, 5]", "[11, 6]")]
        for wrong in ("3 3", "1 3", "3 0", "3 4"):
            with self.assertRaises(ValueError):
                verify_projection_log(promoted + ["File handoff coordinator " + wrong]
                                      + advanced[len(promoted)+1:], promotion=True, catalog=True)
        for index in range(len(promoted), len(advanced)):
            with self.assertRaises(ValueError):
                verify_projection_log(advanced[:index] + advanced[index+1:], promotion=True, catalog=True)
        self.assertTrue(verify_projection_log(advanced, promotion=True, catalog=True)["pg_failover"])
        for bad in [promoted, promoted + [lines[-1]], advanced + [advanced[-1]]]:
            with self.assertRaises(ValueError):
                verify_projection_log(bad, promotion=True, catalog=True)
        with self.assertRaises(ValueError):
            verify_projection_log(promoted)
        for invalid in (lines, promoted + [PG_PROMOTED], [PG_PROMOTED] + lines):
            with self.assertRaises(ValueError):
                verify_projection_log(invalid, promotion=True)
        for i in range(len(lines)):
            with self.assertRaises(ValueError):
                verify_projection_log(lines[:i] + lines[i+1:])
            with self.assertRaises(ValueError):
                verify_projection_log(lines + [lines[i]])
        with self.assertRaises(ValueError):
            verify_projection_log(lines[::-1])
        for old, new in [("claimed 3", "claimed 2"), ("published 1", "published 0"), ("published 3", "published 2"), ("65536","655360"), ("131072","65536"), ("delivered by 3", "delivered by 1"), ("unread 1", "unread 0"), ("4.5", "60"), ("4.5", "nan"), ("leader 3", "leader 1"),
                         ("3,[4", "2,[4"), ("4,10", "4,9"), ("4,10", "2,11"),
                         ("2,9", "true,9"), ("4,10", "11")]:
            with self.assertRaises(ValueError):
                verify_projection_log([s.replace(old, new) for s in lines])


class DeviceSessionReader(unittest.TestCase):
    def test_device_mutation_attribution(self):
        from directory_fixture import verify_device_writer
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp)/"postgres.log"
            insert = b"logic-planner LOG: execute s1: INSERT /* device registration */ INTO privchat_devices (\n"
            update = b"logic-planner LOG: execute s2: UPDATE /* device activity */ privchat_devices SET last_active_at=$1\n"
            log.write_bytes(insert + update)
            verify_device_writer(log, b"logic-planner")
            for invalid in [insert, update, insert + update + insert.replace(b"logic-planner", b"msg")]:
                log.write_bytes(invalid)
                with self.assertRaises(ValueError):
                    verify_device_writer(log, b"logic-planner")
            log.write_bytes(insert.replace(b"logic-planner", b"logic-channels"))
            verify_device_writer(log, b"logic-channels")

    def test_device_read_attribution(self):
        from directory_fixture import verify_device_session_reader
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp)/"postgres.log"
            row = (b"logic-channels LOG: execute s1: SELECT /* device session fence */ session_version,session_state\n"
                   b"  FROM privchat_devices WHERE user_id=$1 AND device_id=$2\n")
            log.write_bytes(row)
            verify_device_session_reader(log, b"logic-channels")
            for invalid in [b"", row.replace(b"=$2", b"=$1"), row + row.replace(b"logic-channels", b"msg")]:
                log.write_bytes(invalid)
                with self.assertRaises(ValueError):
                    verify_device_session_reader(log, b"logic-channels")


class PresenceSession(unittest.TestCase):
    def test_requires_logic_and_rejects_mixed_writers(self):
        from directory_fixture import verify_presence_session
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp)/"postgres.log"
            for role in (b"logic-channels", b"logic-planner"):
                row = role + b" LOG: execute s2: INSERT INTO privchat_user_last_seen AS p\n"
                log.write_bytes(row)
                verify_presence_session(log, role)
                for data in (b"", row.replace(role, b"msg"),
                             row + b"msg LOG: statement: INSERT INTO public.privchat_user_last_seen(user_id)"):
                    log.write_bytes(data)
                    with self.assertRaises(ValueError):
                        verify_presence_session(log, role)


class DirectSendPolicy(unittest.TestCase):
    def test_logic_only(self):
        from directory_fixture import verify_direct_policy_session
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp)/"postgres.log"
            role = b"logic-planner"
            old = role + b" LOG: execute s1: SELECT /* relationship direct policy */"
            row = (old + b" p.*,\n  CASE WHEN NOT (p.assistant OR p.incoming OR p.outgoing OR p.friends OR p.removed)"
                   b"\n  THEN (SELECT privacy_settings FROM privchat_users WHERE user_id=$2)\n")
            log.write_bytes(row)
            verify_direct_policy_session(log, role)
            for data in (b"", old, row + old, row.replace(b"$2", b"$1"), row + row.replace(role, b"msg"),
                         row + b"SELECT user_type FROM privchat_users WHERE user_id IN ($1,$2)"):
                log.write_bytes(data)
                with self.assertRaises(ValueError):
                    verify_direct_policy_session(log, role)


class RoutedHandoff(unittest.TestCase):
    def test_withdrawal_uses_recorded_slot_and_complete_lines(self):
        from directory_fixture import withdraw_follower, gate_routes
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def register(gate, addr, count, slot):
                with (root/f"gate-{gate}.log").open("a") as f:
                    print(f"Msg topology term=1\nGate gate-{gate} registered at {addr}\n"
                          f"Gate pool active={count} slot={slot}", file=f)
            for gate in range(2):
                register(gate, "b", 1, 1-gate)
                register(gate, "c", 2, gate)
            def sql(statement):
                if "SELECT count" in statement:
                    for gate in range(2):
                        with (root/f"gate-{gate}.log").open("a") as f:
                            f.write(f"Gate link ended slot={1-gate} reason=directory_with")
                            f.flush()
                            self.assertEqual(gate_routes(root, gate)[1], [])
                            f.write("drawal\n")
                    return "1"
                if statement.startswith("DROP TRIGGER"):
                    for gate in range(2):
                        register(gate, "b", 2, 1-gate)
            self.assertEqual(withdraw_follower(root, sql, ["a","b","c"], 1, lambda: True), 1)

    def test_remote_startup_requires_one_complete_current_term(self):
        from gate_msg_acceptance import verify_remote_startup
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)/"raft-2.log"
            leader = "regional leader node=2 terms=[3, 3]\n"
            rows = [f"coordinator startup {stage}\n" for stage in
                    ("writer_acquired", "runtime_ready", "writer_marked", "projectors_started",
                     "prefix_ready", "routes_ready")]
            good = leader + "".join(rows)
            path.write_text(good)
            verify_remote_startup(path, 2)
            for bad in (good + leader, good + rows[-1], leader + "".join(reversed(rows)),
                        good.replace(rows[2], ""), good.replace("node=2", "node=1")):
                path.write_text(bad)
                with self.assertRaises(ValueError):
                    verify_remote_startup(path, 2)

    def test_timeout_reports_positions_without_raw_logs(self):
        from gate_msg_acceptance import coordinator_progress
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root/"raft-2.log").write_bytes(
                b"regional leader node=2 terms=[3]\nwaiting for durable prefix: private data\n"
                b"raft node=2 group=0 term=3 committed=18 applied=17 persisted=16 checkpoint=5\n")
            proc = Mock()
            proc.poll.return_value = None
            self.assertEqual(coordinator_progress(root, {2: proc}), {
                2: dict(exit=None, stages=dict(elected=1, prefix_wait=1),
                        positions={0: (3, 18, 17, 16)}, projection={})})

    def test_sequence(self):
        from directory_fixture import verify_routed_handoff
        lines = ["Raft leader 1", "directory follower restored 1 2 5", "Raft leader 3",
                 "directory replacement pools 3 6", "remote projection verified ..."]
        owners = [[1, [5, 9]], [3, [6, 11]]]
        for wrong in ([[1, [4, 9]], [3, [6, 11]]], [[1, [5, 9]], [3, [7, 11]]],
                      [[1, [5, 9]], [2, [6, 11]]]):
            with self.assertRaisesRegex(ValueError, "primary projection writer"):
                verify_routed_handoff(lines, wrong)
        self.assertEqual(verify_routed_handoff(lines, owners), dict(withdrawn=2, terms=[5, 6]))
        for bad in (lines[::-1], lines + lines[-1:], lines[1:],
                    lines[:3] + ["directory replacement pools 3 5", lines[-1]],
                    [lines[0], "directory follower restored 1 1 5", *lines[2:]]):
            with self.assertRaises(ValueError):
                verify_routed_handoff(bad, owners)

    def test_live_follower_slots(self):
        from directory_fixture import replacement_routes
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def check(complete=True):
                return replacement_routes(root, ["a", "b", "c"], 3, 5, complete=complete)
            def register(gate, term, addr, slot):
                with (root/f"gate-{gate}.log").open("a") as f:
                    print(f"Msg topology term={term}\nGate gate-{gate} registered at {addr}\n"
                          f"Gate pool active={slot+1} slot={slot}", file=f)
            for gate in range(2):
                register(gate, 5, "b", 0)
            self.assertFalse(check(False))
            for gate in range(2):
                register(gate, 6, "a", 0)
                register(gate, 6, "a", 1)
            self.assertEqual(check(False), 6)
            self.assertFalse(check())
            for gate in range(2):
                register(gate, 6, "b", 1)
            self.assertEqual(check(), 6)
            with (root/"gate-1.log").open("a") as f:
                print("Gate link ended slot=0 reason=eof", file=f)
            self.assertFalse(check())
            register(1, 6, "c", 0)
            with self.assertRaises(ValueError):
                check()


class HistoryEvidence(unittest.TestCase):
    def test_summary_must_survive_with_exact_identity_and_new_boot(self):
        from directory_fixture import HistoryHandoff
        for message, evidence in [("101|9", "t"), ("102|9", "t"), ("101|10", "t"),
                                  ("", "t"), ("101|9", "f")]:
            sql = Mock(side_effect=["77|1|2", "", "f", "t", "101|9", "f", "t", message, evidence])
            history = HistoryHandoff(sql)
            self.assertFalse(history.pending())
            self.assertTrue(history.pending())
            self.assertFalse(history.completed())
            if (message, evidence) == ("101|9", "t"):
                self.assertTrue(history.completed())
            else:
                with self.assertRaises(ValueError):
                    history.completed()

    def test_first_attempt_requires_one_committed_message(self):
        from directory_fixture import HistoryHandoff
        for message in ("", "0|9", "101|0", "101|9\n102|10"):
            history = HistoryHandoff(Mock(side_effect=["77|1|2", "", "t", message]))
            with self.assertRaises(ValueError):
                history.pending()

class FileRecovery(unittest.TestCase):
    def test_issuer_failure_never_returns_raw_urls_or_panic_text(self):
        from phase3_upload import issuer_failure
        with tempfile.TemporaryDirectory() as root:
            path = Path(root)/"issuer.log"
            self.assertEqual(issuer_failure(path), "missing_log")
            for text, expected in [
                ("owner download failed", "owner_download"),
                ("owner download failed stage=authorization", "owner_download_authorization"),
                ("claimant download failed stage=key", "claim_download_key"),
                ("shared download failed stage=signing", "shared_download_signing"),
                ("owner download failed stage=key-secret", "owner_download"),
                ("HTTP status server error (503 Service Unavailable)", "http_503"),
                ("panic at coordinator.rs:312:8", "coordinator_line_312"),
                ("unknown failure", "unknown"),
            ]:
                path.write_text(text + " https://one.invalid/?secret=private")
                self.assertEqual(issuer_failure(path), expected)


    def setUp(self):
        from phase3_upload import UploadProbe
        self.probe = UploadProbe.__new__(UploadProbe)
        self.probe.workers = [Mock(), Mock()]
        self.probe.workers[1].poll.return_value = None
        self.probe.ready = Mock(return_value=True)
        self.probe.generation = Mock()
        self.new = Mock()
        self.new.poll.return_value = None
        self.probe.launchers = {"file-1": Mock(return_value=self.new)}

    def test_wait_for_expiry_and_fresh_ready_generation(self):
        import signal
        old, survivor = self.probe.workers
        old.wait.return_value = -signal.SIGKILL
        self.probe.generation.side_effect = [8, 8, 0, 0, 4, 0, 4, 8, 9]
        with patch("gate_msg_acceptance.time.sleep") as sleep:
            generation = self.probe.interrupt("file-1")
            self.probe.restore("file-1", generation)
        self.assertEqual(sleep.call_count, 2)
        self.assertEqual(generation, 8)
        old.kill.assert_called_once()
        survivor.kill.assert_not_called()
        self.assertEqual(self.probe.workers, [self.new, survivor])

    def test_require_exactly_one_survivor_and_reject_dead_replacement(self):
        for generations in ([1], [0, 0]):
            self.probe.generation.side_effect = generations
            with self.assertRaisesRegex(RuntimeError, "single surviving"):
                self.probe.require_survivor("file-1")
        self.probe.generation.side_effect = [0, 4]
        self.new.poll.return_value = 1
        with self.assertRaisesRegex(RuntimeError, "replacement File exited"):
            self.probe.restore("file-1", 8)


class MsgWriterSession(unittest.TestCase):
    def test_only_elected_voter_may_own_the_session(self):
        from directory_fixture import verify_msg_writer_session
        sql = Mock(return_value="msg-voter-2|11|start|t")
        original = verify_msg_writer_session(sql, voter=2)
        with self.assertRaises(RuntimeError):
            verify_msg_writer_session(sql, voter=1)
        sql.return_value = "msg-voter-1|12|later|t"
        with self.assertRaises(RuntimeError):
            verify_msg_writer_session(sql, original, voter=1)
        self.assertNotEqual(verify_msg_writer_session(sql, voter=1), original)

    def test_requires_one_owner_and_no_reconnect(self):
        from directory_fixture import verify_msg_writer_session
        sql = Mock(return_value="11|start|t")
        original = verify_msg_writer_session(sql)
        self.assertEqual(verify_msg_writer_session(sql, original), original)
        for rows in ("", "11|start|f", "11|start|t\n12|later|f",
                     "12|start|t", "11|later|t"):
            with self.subTest(rows=rows), self.assertRaises(RuntimeError):
                verify_msg_writer_session(Mock(return_value=rows), original)


class CursorWriter(unittest.TestCase):
    def test_only_logic_writes_cursors_after_offset(self):
        from directory_fixture import verify_cursor_writer
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp)/"postgres.log"
            row = b"logic-channels LOG: execute s1: INSERT INTO privchat_channel_read_cursor\n"
            wrong = row.replace(b"logic-channels", b"other")
            log.write_bytes(wrong + row)
            verify_cursor_writer(log, len(wrong))
            for offset in (0, len(wrong + row)):
                with self.assertRaises(ValueError):
                    verify_cursor_writer(log, offset)
