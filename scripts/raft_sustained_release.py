"""Run a sustained two-Gate routed load and require independent drain observations."""
import argparse
import json
import os
from pathlib import Path
import re
import runpy
import sys
import threading
import time

import gate_capacity
from gate_capacity import Capacity
from gate_msg_acceptance import until
from raft_routed_soak import RoutedCapacity


DRAIN_FIELDS = ("leader_id", "term", "disk_probe_ok", "persisted_index", "applied_index",
                "committed_index", "pending_entries", "pending_bytes", "inflight_writes",
                "throttled", "disk_throttled", "wal_index_throttled", "projection_consecutive_failures")


def drain_metrics(metrics):
    return dict(sample_age_s=metrics["sample_age_s"],
                groups={k: {field: g[field] for field in DRAIN_FIELDS}
                        for k, g in metrics["groups"].items()})


def drained(audit, metrics, leader):
    target = audit["target"]
    if len(target) != 2 or min(target) <= 0 or set(metrics["groups"]) != {"0", "1"}:
        raise ValueError("expected two populated Raft groups")
    if type(metrics.get("sample_age_s")) not in (int, float) or not -1 <= metrics["sample_age_s"] <= 5 or set(audit["applied"]) != {"1", "2", "3"}:
        return False
    if any(row != target for row in [audit["persisted"], *audit["applied"].values()]):
        return False
    for i, n in enumerate(target):
        g = metrics["groups"][str(i)]
        if any(type(g.get(k)) is not int for k in DRAIN_FIELDS) or g["term"] <= 0:
            return False
        if g["leader_id"] not in (1, 2, 3) or (i == 0 and g["leader_id"] != leader) or g["disk_probe_ok"] != 1:
            return False
        if any(g[k] != n for k in ("persisted_index", "applied_index", "committed_index")):
            return False
        if any(g[k] for k in ("pending_entries", "pending_bytes", "inflight_writes", "throttled",
                              "disk_throttled", "wal_index_throttled", "projection_consecutive_failures")):
            return False
    return True


def backlog(samples):
    """Summarize SDK batch boundaries only. A zero peak cannot prove a drain."""
    peaks = {str(i): dict(entries=0, bytes=0) for i in range(2)}
    fresh = 0
    for sample in samples:
        age = sample.get("sample_age_s")
        if type(age) not in (int, float) or not -1 <= age <= 5:
            continue
        groups = sample.get("groups", {})
        if set(groups) != set(peaks):
            continue
        for row in groups.values():
            for field in ("pending_entries", "pending_bytes"):
                if type(row.get(field)) is not int or row[field] < 0:
                    raise ValueError("invalid projection counter " + field)
        fresh += 1
        for group, peak in peaks.items():
            row = groups[group]
            for key in peak:
                peak[key] = max(peak[key], row["pending_" + key])
    return dict(batch_samples=len(samples), fresh_samples=fresh, sampled_peaks=peaks,
                backlog_observed=any(any(peak.values()) for peak in peaks.values()))


class Sustained(RoutedCapacity):
    def groups(self, *args, **kwargs):
        self.local.in_group = True
        try:
            return super().groups(*args, **kwargs)
        finally:
            self.local.in_group = False

    def raft_sample(self):
        sample = super().raft_sample()
        if getattr(self.local, "in_group", False):
            with self.lock:
                self.samples.append(sample)
        return sample

    def run(self, kind, seconds, groups, group_rounds=10, verify=None):
        self.local = threading.local()
        self.lock = threading.Lock()
        self.samples = []

        def check():
            summary = backlog(self.samples)
            print("batch backlog", json.dumps(summary), flush=True)
            if summary["batch_samples"] != groups * group_rounds or not summary["fresh_samples"]:
                raise ValueError("missing batch projection evidence")

            path = self.tmp / "metrics" / f"privchat_raft.fixture.local.{self.leader}.prom"
            started = time.monotonic()
            previous = path.stat().st_mtime_ns
            observations = []

            def observe():
                nonlocal previous
                stamp = path.stat().st_mtime_ns
                if stamp <= previous:
                    return False
                previous = stamp
                audit, metrics = self.audit(self.raft_sample)
                if stamp != path.stat().st_mtime_ns or not drained(audit, metrics, self.leader):
                    observations.clear()
                    return False
                terms = [(g["leader_id"], g["term"]) for _, g in sorted(metrics["groups"].items())]
                if observations and (observations[-1]["target"] != audit["target"]
                                     or observations[-1]["terms"] != terms):
                    observations.clear()
                observations.append(dict(audit, sample_ns=stamp, terms=terms, metrics=drain_metrics(metrics),
                                         pending={k: [g["pending_entries"], g["pending_bytes"]]
                                                  for k, g in metrics["groups"].items()}))
                return len(observations) == 2

            until(observe, 20)
            elapsed = time.monotonic() - started
            if elapsed > 20:
                raise TimeoutError("drain exceeded 20 seconds")
            self.classified = [i for i in (1, 2, 3) if i != self.leader and
                               "Msg ingress classified first channel write" in
                               (self.tmp / f"raft-{i}.log").read_text()]
            if len(self.classified) != 2:
                raise ValueError("missing follower classification")
            print("stable drain", json.dumps(dict(samples=observations, ingress=self.evidence(),
                                                  audit_ms=round(elapsed * 1000))), flush=True)
            verify()

        Capacity.run(self, kind, seconds, groups, group_rounds, verify=check)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    parser.add_argument("--smoke", action="store_true", help="one batch per worker, diagnostic only")
    args = parser.parse_args()
    if not __debug__ or not re.fullmatch("phase3-[0-9]{14}", args.profile):
        parser.error("expected timestamped release with assertions enabled")
    rounds = 1 if args.smoke else 30
    print(f"routed drain test rounds_per_worker={rounds}", flush=True)
    os.environ["PRIVCHAT_CAPACITY_BUILD"] = args.profile
    for key in ("PRIVCHAT_RAFT_GROUP_COMMIT", "PRIVCHAT_RAFT_CHANNEL_BATCH",
                "PRIVCHAT_BURST_TRACE", "PRIVCHAT_BURST_IO"):
        os.environ.pop(key, None)
    gate_capacity.Capacity = Sustained
    runner = Path(__file__).with_name("gate_msg_e2e.py")
    sys.argv = [str(runner), "multi", "--raft-release", "--raft-groups", "2",
                "--capacity", "group", "--groups", "4", "--group-rounds", str(rounds),
                "--pool", "--routed-ingress"]
    runpy.run_path(str(runner), run_name="__main__")


if __name__ == "__main__":
    main()
