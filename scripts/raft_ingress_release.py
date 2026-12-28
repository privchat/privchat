"""Compare direct and pooled single-region Msg paths with a pinned Release."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess

from raft_recovery_release import inputs, positions, require

PATHS = {
    "direct": [],
    "transparent": ["--pool"],
    "routed": ["--pool", "--routed-ingress"],
}


def verify(lines, profile):
    require([s for s in lines if s.startswith("isolated ")] ==
            [f"isolated {profile} release"], "wrong or duplicate release")
    require(lines[-1] == "PASS raft verified" and
            sum(s.startswith("PASS drained rss_KiB ") for s in lines) == 1,
            "missing drain or verification")
    require(len(positions(lines, 2)) == 1, "unexpected voter comparison count")
    rows = [json.loads(s) for s in lines if s.startswith("{")]
    require(sorted((r["worker"], r["round"]) for r in rows) ==
            [(w, b) for w in range(4) for b in range(1, 11)], "incomplete batches")
    totals = sorted((int(s.split()[-1]), float(s.split()[-3])) for s in lines
                    if s.startswith("group 1000 verified receiver rows 8000 p50/p95/p99_ms "))
    require([w for w, _ in totals] == list(range(4)) and all(0 <= p < 1000 for _, p in totals),
            "missing worker or excessive P99")
    throughput = [float(s.split()[-1]) for s in lines if s.startswith("groups 4 verified messages/s ")]
    require(len(throughput) == 1 and math.isfinite(throughput[0]) and throughput[0] > 0,
            "missing or invalid throughput")
    fields = ("p99_ms", "submit_rpc_p99_ms", "get_pts_p99_ms")
    require(all(math.isfinite(r[k]) and r[k] >= 0 for k in fields for r in rows),
            "invalid timing")
    return dict(worker_p99_ms=[p for _, p in totals],
                worst_batch={k: max(r[k] for r in rows) for k in fields},
                verified_per_second=throughput[0])


def fingerprint(profile):
    pins = inputs(profile)
    for file in (Path(__file__), Path("scripts/raft_recovery_release.py")):
        pins[str(file)] = hashlib.sha256(file.read_bytes()).hexdigest()
    return pins


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    if not __debug__ or os.getenv("PYTHONOPTIMIZE") or not re.fullmatch(r"phase3-[0-9]{14}", args.profile):
        parser.error("requires a timestamped Release with assertions enabled")
    profile, out = args.profile, args.output
    pins = fingerprint(profile)
    out.mkdir(mode=0o700)
    (out/"inputs.json").write_text(json.dumps(pins, indent=2))
    env = dict(os.environ, PRIVCHAT_CAPACITY_BUILD=profile)
    for key in ("PRIVCHAT_RAFT_GROUP_COMMIT", "PRIVCHAT_RAFT_CHANNEL_BATCH",
                "PRIVCHAT_BURST_TRACE", "PRIVCHAT_BURST_IO"):
        env.pop(key, None)
    results = []
    names = list(PATHS)
    # Rotate the order so each path runs once in each position. Keep all samples.
    for index in range(3):
        for name in names[index:] + names[:index]:
            cmd = ["bash", "scripts/gate-msg-e2e.sh", "multi", "--raft-release",
                   "--raft-groups", "2", "--capacity", "group", "--groups", "4",
                   "--group-rounds", "10", *PATHS[name]]
            log = out / f"{index+1}-{name}.log"
            print("running", log.name, flush=True)
            with log.open("xb") as stream:
                subprocess.run(cmd, env=env, stdout=stream, stderr=subprocess.STDOUT, check=True)
            require(fingerprint(profile) == pins, "build or fixture changed")
            row = dict(path=name, round=index+1, command=cmd, **verify(log.read_text().splitlines(), profile))
            print(json.dumps(row), flush=True)
            results.append(row)
    final = out / "result.json"
    temp = final.with_suffix(".tmp")
    temp.write_text(json.dumps(dict(profile=profile, results=results), indent=2))
    temp.replace(final)


if __name__ == "__main__":
    main()
