"""Only the disposable SDK upload may pass the coordinator fault boundary."""
import http.client
import unittest
from unittest.mock import patch

from phase3_upload import upload_handoff


class UploadHandoff(unittest.TestCase):
    def exercise(self, *, offset=3, token="first", finish=True, resume=True, switch=None):
        client = http.client.HTTPConnection
        events = []

        def request(port, method, action, body=b"", identity="first"):
            conn = client("127.0.0.1", port, timeout=3)
            try:
                conn.request(method, "/api/app/files/" + action, body, {"X-Upload-Token": identity})
                conn.getresponse().read()
            except http.client.RemoteDisconnected:
                return False
            finally:
                conn.close()
            return True

        def sdk(port):
            self.assertTrue(request(port, "PUT", "chunk?offset=0", b"abc"))
            self.assertTrue(request(port, "GET", "status"))
            if resume and not request(port, "PUT", f"chunk?offset={offset}", b"def", token):
                return
            if finish:
                request(port, "POST", "complete", b"{}")

        with patch("http.client.HTTPConnection") as upstream:
            connection = upstream.return_value
            connection.request.side_effect = lambda method, *args: events.append(method)
            response = connection.getresponse.return_value
            response.status = 200
            response.read.return_value = b"{}"
            upload_handoff(7777, switch or (lambda: events.append("switch")), sdk)
        self.assertEqual(events, ["PUT", "switch", "GET", "PUT", "POST"])

    def test_failed_switch_reports_only_category(self):
        def unavailable():
            raise TimeoutError("private fixture details")

        with self.assertRaisesRegex(RuntimeError, r"^coordinator handoff failed \(TimeoutError\)$"):
            self.exercise(switch=unavailable)

    def test_status_runs_on_replacement(self):
        self.exercise()

    def test_rejects_gaps_replays_reissued_tokens_and_incomplete_uploads(self):
        for args in (dict(offset=0), dict(offset=4), dict(token="second"),
                     dict(finish=False), dict(resume=False)):
            with self.subTest(args=args), self.assertRaises(RuntimeError):
                self.exercise(**args)
