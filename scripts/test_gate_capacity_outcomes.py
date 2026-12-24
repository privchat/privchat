"""Exercise acceptance failures without starting any network services."""
import contextlib
import io
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

from gate_capacity import Capacity
from gate_msg_acceptance import Acceptance, actor_sample


class CapacityOutcomes(unittest.TestCase):
    def test_p99_failure_preserves_drain_and_prefix_checks(self):
        with patch("gate_capacity.time.sleep"), contextlib.redirect_stdout(io.StringIO()):
            for p99 in (999.9, 1000, 1013.267):
                with self.subTest(p99=p99):
                    fixture = Mock()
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
            fixture = Mock(tmp=Path(directory), leader=2)
            fixture.args.leader = 2
            metrics = fixture.tmp / "metrics"
            metrics.mkdir()
            self.assertEqual(Acceptance.wait_samples(fixture), {})
            (metrics / "privchat_raft.fixture.local.2.prom").write_text(
                'privchat_raft_read_index_retries_total{node="2",group="1"} 4\n'
                'privchat_raft_proposal_slow_total{node="2",group="1"} 7\n'
                'privchat_raft_projection_wait_incomplete_total{node="2",group="0"} 3\n'
                'privchat_raft_journal_flushes_total{node="2",group="0"} 22\n'
            )
            self.assertEqual(Acceptance.wait_samples(fixture), {
                ("1","read_index"): {"retries_total": 4},
                ("1","proposal"): {"slow_total": 7},
                ("0","projection_wait"): {"incomplete_total": 3},
            })
            groups = Capacity.raft_sample(fixture)["groups"]
            self.assertEqual(groups["1"]["read_index_retries_total"], 4)
            self.assertEqual(groups["1"]["proposal_slow_total"], 7)
            self.assertEqual(groups["0"]["projection_wait_incomplete_total"], 3)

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


if __name__ == "__main__":
    unittest.main()
