"""Trace the standard four-group burst without changing its workload or thresholds."""
import os
from pathlib import Path
import runpy
import subprocess
import sys
from unittest.mock import patch

import gate_msg_acceptance as acceptance
from gate_hop_trace import join, tail_breakdown, sender_budget, completion_sample, completion_delta


def main():
    if not __debug__ or len(sys.argv) != 1:
        raise SystemExit("usage: python3 scripts/raft_hop_burst.py")
    # The ordinary fixture deliberately passes a minimal environment. Add
    # timing only to Gate children of this one isolated diagnostic run.
    class TimedChild(subprocess.Popen):
        def __init__(self, args, *a, **kw):
            if isinstance(args, (list, tuple)) and Path(args[0]).name == "privchat-gate":
                kw["env"] = {**kw["env"], "PRIVCHAT_GATE_TIMING": "1"}
            super().__init__(args, *a, **kw)

    snapshots = []
    journal_samples = acceptance.Acceptance.journal_samples

    def sample(fixture, phases=None):
        result = journal_samples(fixture, phases)
        snapshots.append(completion_sample(fixture.tmp / "metrics"))
        # Keep the observation even if the unchanged capacity gate later fails.
        if len(snapshots) == 2:
            counts = completion_delta(*snapshots)
            if counts is not None:
                print("journal previous_tail_frames", counts[0], "all_overlapping_completions", counts[1])
        return result

    correlate = acceptance.correlated_burst
    completed = False

    def report(root, nonce, workers):
        nonlocal completed
        rows = correlate(root, nonce, workers)
        spans = join(root, nonce, workers, rows)
        if len(spans) != 400:
            raise ValueError("expected 400 timed ACKs")
        print("nested ACKs", len(spans), flush=True)
        for key in spans[0]:
            values = sorted(span[key] for span in spans)
            print("hop_us", key, "mean", sum(values) // len(values),
                  "p99", values[395], "max", values[-1], flush=True)
        for worker, elapsed, measured, parts in sender_budget(rows, spans):
            print("sender_us", worker, "calls", elapsed, "positive_write_quorum_samples",
                  measured, *(f"{k}={v}" for k, v in parts.items()), flush=True)
        for percentile in (95, 99):
            cutoff, count, totals, leaders = tail_breakdown(rows, spans, percentile)
            print("tail_us", percentile, "cutoff", cutoff, "count", count,
                  "sum", sum(totals.values()), "largest_stage_counts", leaders, flush=True)
            for name, value in sorted(totals.items(), key=lambda pair: -pair[1]):
                print("tail_stage_us", percentile, name, value, flush=True)
        completed = True
        return rows

    script = Path(__file__).resolve().with_name("gate_msg_e2e.py")
    argv = [str(script), "multi", "--raft-release", "--raft-groups", "4",
            "--spread-burst", "--acceptance", "burst"]
    with patch.object(sys, "argv", argv), patch.dict(os.environ, PRIVCHAT_BURST_TRACE="1"), \
            patch.object(subprocess, "Popen", TimedChild), \
            patch.object(acceptance.Acceptance, "journal_samples", sample), \
            patch.object(acceptance, "correlated_burst", report):
        try:
            runpy.run_path(str(script), run_name="__main__")
        except SystemExit as error:
            if error.code not in (0, None):
                raise
        if len(snapshots) != 2:
            raise RuntimeError("missing journal boundaries")
        if not completed:
            raise RuntimeError("no correlated burst observed")


if __name__ == "__main__":
    main()
