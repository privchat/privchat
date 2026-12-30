"""Run with PRIVCHAT_TEST_NOTICE_DB pointing at an isolated PostgreSQL database."""
import os
import subprocess
import unittest

from directory_fixture import LOGIN_NOTICE_AUDIT


@unittest.skipUnless(os.getenv("PRIVCHAT_TEST_NOTICE_DB"), "requires PRIVCHAT_TEST_NOTICE_DB")
class NoticeAudit(unittest.TestCase):
    def test_corrupt_pair_cannot_hide_behind_good_pair(self):
        setup = """
            BEGIN;
            CREATE TEMP TABLE privchat_login_logs(log_id bigint,user_id bigint,is_new_device boolean,
                notification_sent boolean,notification_sent_at bigint,notification_method text);
            CREATE TEMP TABLE privchat_message_dedup(dedup_key text,message_id bigint);
            CREATE TEMP TABLE privchat_messages(message_id bigint,pts bigint,created_at bigint);
            CREATE TEMP TABLE privchat_login_notices(log_id bigint);
            INSERT INTO privchat_login_logs VALUES (1,2,true,true,5,'system'),(6,7,true,true,5,'system');
            INSERT INTO privchat_message_dedup VALUES ('service-notice:login:1',3),
                ('service-notice:login:6',8),('other',99);
            INSERT INTO privchat_messages VALUES (3,4,5),(8,9,5);
        """
        for fault in (
            "",
            "DELETE FROM privchat_messages WHERE message_id=8",
            "DELETE FROM privchat_message_dedup WHERE message_id=8",
            "DELETE FROM privchat_login_logs WHERE log_id=6",
            "UPDATE privchat_login_logs SET notification_sent_at=NULL WHERE log_id=6",
            "UPDATE privchat_message_dedup SET message_id=3 WHERE message_id=8",
            "INSERT INTO privchat_login_notices VALUES (6)",
        ):
            with self.subTest(fault=fault):
                result = subprocess.check_output(
                    ["psql", "-XqAt", "-v", "ON_ERROR_STOP=1", os.environ["PRIVCHAT_TEST_NOTICE_DB"]],
                    input=setup + fault + ";\n" + LOGIN_NOTICE_AUDIT + "; ROLLBACK;", text=True)
                self.assertEqual(result.splitlines(), [] if fault else ["1|2|3|4|5", "6|7|8|9|5"])
