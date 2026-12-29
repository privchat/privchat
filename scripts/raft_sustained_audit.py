"""Verify a completed sustained run, including observed backlog and subsequent drain."""
import argparse
import hashlib
import json
import math
from pathlib import Path
import re
import subprocess

from gate_soak_status import worker_quantiles
from raft_recovery_release import positions, require
from raft_sustained_release import backlog, drained


def verify(lines, profile):
    def one(prefix):
        matches = [s[len(prefix):] for s in lines if s.startswith(prefix)]
        require(len(matches) == 1, "missing or duplicate " + prefix)
        return matches[0]

    require(one("routed drain test rounds_per_worker=") == "30" and
            one("isolated ") == profile + " release", "wrong workload or build")
    require(lines[-1:] == ["PASS raft verified"] and lines.count("PASS raft verified") == 1
            and not any(s.startswith(("capacity fail", "group failed", "Traceback")) for s in lines),
            "failed or unfinished load")
    leader = int(one("Raft leader "))
    rows = [json.loads(s) for s in lines if s.startswith("{")]
    p99 = {}
    require(len(rows) == 120 and all(math.isfinite(r["p99_ms"]) and r["p99_ms"] >= 0 for r in rows),
            "invalid batch evidence")
    for line in lines:
        if line.startswith("group 3000 "):
            match = re.fullmatch(r"group 3000 verified receiver rows 24000 p50/p95/p99_ms (\S+) (\S+) (\S+) worker ([0-3])", line)
            require(match and match[4] not in p99, "invalid worker totals")
            low, mid, high = map(float, match.groups()[:3])
            require(0 <= low <= mid <= high < 1000, "invalid percentiles or worker P99 over limit")
            require([low, mid, high] == worker_quantiles(rows, int(match[4]), 30),
                    "sustained worker percentile mismatch")
            p99[match[4]] = high
    require(len(p99) == 4, "incomplete worker totals")
    summary = backlog([r["projection_sample"] for r in rows])
    require(summary == json.loads(one("batch backlog ")), "batch summary mismatch")
    require(summary["backlog_observed"], "no observed backlog to verify recovery")
    drain = json.loads(one("stable drain "))
    a, b = drain["samples"]
    ingress = drain["ingress"]
    require(leader in (1, 2, 3) and ingress["leader"] == leader and ingress["slots_per_gate"] == [2, 2]
            and ingress["classified"] == sorted({1, 2, 3} - {leader}), "missing routed paths")
    require(0 <= drain["audit_ms"] <= 20000 and all(type(x["sample_ns"]) is int for x in (a, b))
            and 0 < a["sample_ns"] < b["sample_ns"]
            and a["terms"] == b["terms"] and len(a["terms"]) == 2
            and all(node in (1, 2, 3) and term > 0 for node, term in a["terms"])
            and a["terms"][0] == [leader, ingress["term"]], "unstable drain or coordinator")
    target, = positions(lines, 2)
    for sample in (a, b):
        metrics = sample.get("metrics", {})
        require(set(metrics.get("groups", {})) == {"0", "1"} and drained(sample, metrics, leader),
                "missing or invalid drain metrics")
        require([[metrics["groups"][k][field] for field in ("leader_id", "term")]
                 for k in ("0", "1")] == sample["terms"], "drain term mismatch")
        require(sample["target"] == sample["persisted"] == target
                and sample["applied"] == {str(i): target for i in range(1, 4)}
                and sample["pending"] == {"0": [0, 0], "1": [0, 0]}, "inconsistent drain")
    markers = ["PASS drained rss_KiB ", "batch backlog ", "stable drain ", "identical applied prefixes "]
    offsets = [lines.index(prefix + one(prefix)) for prefix in markers]
    require(offsets == sorted(offsets) and all(i < offsets[0] for i, s in enumerate(lines)
            if s.startswith(("{", "group 3000 "))), "invalid evidence order")
    return dict(worker_p99_ms=p99, worst_batch_p99_ms=max(r["p99_ms"] for r in rows),
                messages=12000, receiver_rows=96000, backlog=summary, drain=drain)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    profile = parser.parse_args().profile
    if not re.fullmatch(r"phase3-[0-9]{14}", profile):
        parser.error("expected timestamped release")
    root = Path(".artifacts") / profile / "sustained"
    status = (root / "status").read_text().splitlines()
    require(status and re.fullmatch(r"finished .+ status 0", status[-1]), "no successful process exit")
    digest = hashlib.sha256(Path("scripts/raft_sustained_release.py").read_bytes()).hexdigest()
    require((root / "script.sha256").read_text().split() == [digest, "scripts/raft_sustained_release.py"],
            "workload script mismatch")
    subprocess.run(["bash", "scripts/raft-phase3.sh", "verify-inputs", profile],
                   stdout=subprocess.DEVNULL, check=True)
    raw = (root / "load.log").read_bytes()
    print(json.dumps(dict(profile=profile, script_sha256=digest, log_sha256=hashlib.sha256(raw).hexdigest(),
                          **verify(raw.decode().splitlines(), profile)), indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
