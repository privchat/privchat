import hashlib
from pathlib import Path
import tempfile
import unittest

from gate_hop_trace import STAGES, join, tail_breakdown, verify_request_traces


class HopTrace(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.nonce = "a" * 32
        tag = hashlib.sha256(self.nonce.encode() + (7).to_bytes(8, "big")).hexdigest()[:32]
        trace = "b" * 32
        self.sdk = self.root / "burst-0.log"
        self.sdk.write_text("timeline_rpc head 1 2\ntimeline_rpc submit 4 20\n")
        self.gate = self.root / "gate-0.log"
        self.gate.write_text(f"gate_rpc_us {trace} 17\n")
        self.msg = self.root / "raft-1.log"
        self.msg.write_text(f"regional_hop_us {tag} {trace} 13\n")

    def spans(self):
        return join(self.root, self.nonce, [([(7, 1, 31)], [(5, 25)])],
                    [dict(worker=0, index=0, total=31, head=5, submit=25, outside=14)])

    def test_request_traces_do_not_need_gate_timing(self):
        sample = [([(7, 1, 31)], [(5, 25)])]
        self.assertEqual(verify_request_traces(self.root, self.nonce, sample, require_gate=True), 1)
        self.gate.unlink()
        with self.assertRaises(ValueError):
            verify_request_traces(self.root, self.nonce, sample, require_gate=True)
        self.assertEqual(verify_request_traces(self.root, self.nonce, sample), 1)
        original = self.msg.read_text()
        second = hashlib.sha256(self.nonce.encode() + (8).to_bytes(8, "big")).hexdigest()[:32]
        self.msg.write_text(original + f"regional_hop_us {second} {'b'*32} 14\n")
        with self.assertRaises(ValueError):
            verify_request_traces(self.root, self.nonce, sample + [([(8, 2, 31)], [(5, 25)])])
        for data in ("", original * 2, original.replace("b" * 32, "0" * 32)):
            self.msg.write_text(data)
            with self.assertRaises(ValueError):
                verify_request_traces(self.root, self.nonce, sample)

    def test_nested_durations(self):
        self.assertEqual(self.spans(), [dict(head_queue=1, head_rpc=2, head_other=2,
            submit_queue=4, submit_other=1, client_gate=3, gate_msg=4, msg_other=2,
            msg_stages=11, loop_other=1)])

    def test_no_partial_or_duplicate_matches(self):
        for path in (self.gate, self.msg, self.sdk):
            original = path.read_text()
            for invalid in ("", original * 2):
                path.write_text(invalid)
                with self.assertRaises(ValueError):
                    self.spans()
            path.write_text(original)

    def test_invalid_order_or_clock(self):
        original = self.sdk.read_text()
        for invalid in (original.replace("head", "submit"), original.replace("20", "16")):
            self.sdk.write_text(invalid)
            with self.assertRaises(ValueError):
                self.spans()

    def test_same_requests_define_the_tail_including_cutoff_ties(self):
        rows = []
        spans = []
        for head, proposal in [(1, 1)] * 97 + [(8, 2), (5, 5), (1, 12)]:
            row = dict.fromkeys(STAGES, 0)
            row.update(total=head+proposal, proposal=proposal)
            rows.append(row)
            spans.append(dict(head_rpc=head, msg_stages=proposal))
        cutoff, count, totals, leaders = tail_breakdown(rows, spans, 99)
        self.assertEqual((cutoff, count), (10, 3))
        self.assertEqual((totals["head_rpc"], totals["proposal"], sum(totals.values())), (14, 19, 33))
        self.assertEqual(leaders, {"head_rpc": 1, "proposal": 1, "tie": 1})
        # A damaged fast row must invalidate the whole report too.
        rows[0]["policy"] = 1
        with self.assertRaises(ValueError):
            tail_breakdown(rows, spans, 99)

    def test_tail_rejects_invalid_populations(self):
        for rows, spans, p in [([], [], 95), ([{}], [], 99), ([{}], [{}], 0), ([{}], [{}], 101)]:
            with self.assertRaises(ValueError):
                tail_breakdown(rows, spans, p)

    def test_previous_tail_subset_and_counter_resets(self):
        from gate_hop_trace import completion_sample, completion_delta
        self.assertIsNone(completion_delta({}, {}))
        for voter in range(3):
            (self.root / f"{voter}.prom").write_text("".join(
                f'privchat_raft_journal_{key}_total{{node="{voter}",group="{g}"}} {v}\n'
                for g in range(4) for key, v in [
                    ("previous_tail_completions", 1), ("overlapping_commits", 2),
                    ("overlapping_responses", 2)]))
        a = completion_sample(self.root)
        b = completion_sample(self.root)
        single = {key: value for key, value in a.items() if key[1] == 0}
        self.assertEqual(completion_delta(single, single, group_count=1), (0, 0))
        with self.assertRaises(ValueError):
            completion_delta(single, single, group_count=4)
        with self.assertRaises(ValueError):
            completion_delta(a, b, group_count=1)
        partial = dict(list(single.items())[:2])
        with self.assertRaises(ValueError):
            completion_delta(partial, partial, group_count=1)
        counts = b["1.prom", 3]
        counts["previous_tail_completions"] += 1
        with self.assertRaises(ValueError):
            completion_delta(a, b)
        counts["overlapping_commits"] += 2
        self.assertEqual(completion_delta(a, b), (1, 2))
        counts["overlapping_responses"] = 1
        with self.assertRaises(ValueError):
            completion_delta(a, b)
        del b["1.prom", 3]
        with self.assertRaises(ValueError):
            completion_delta(a, b)

    def test_sender_budget_excludes_other_workers_and_rejects_missing_calls(self):
        from gate_hop_trace import sender_budget
        rows, spans = [], []
        for w in range(4):
            for i in range(100):
                stage = dict.fromkeys(STAGES, 0)
                stage.update(ingress_quorum=2, quorum=int(i < w), proposal=8,
                             projection=1, ingress_projection=2, policy=3)
                span = dict(msg_stages=sum(stage.values()), head_queue=1, submit_queue=w,
                            head_rpc=6, client_gate=2, gate_msg=1, loop_other=1)
                spans.append(span)
                rows.append(dict(worker=w, index=i, total=sum(span.values()), **stage))
        for w, elapsed, measured, parts in sender_budget(rows, spans):
            self.assertEqual(measured, w)
            self.assertEqual(parts, dict(sdk_queue=100*(1+w), head_rpc=600,
                ingress_quorum=200, write_quorum=w, projection=300, proposal=800,
                transport=300, other=400))
            self.assertEqual(sum(parts.values()), elapsed)
        with self.assertRaises(ValueError):
            sender_budget(rows, spans[:-1])
        rows[200]["worker"] = 0
        with self.assertRaises(ValueError):
            sender_budget(rows, spans)
        rows[200]["worker"] = 2
        spans[200]["loop_other"] += 1
        with self.assertRaises(ValueError):
            sender_budget(rows, spans)
