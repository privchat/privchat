"""Compare three and five voters on one release using two direct Gates."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import statistics
import subprocess

from raft_ingress_release import fingerprint, positions, require, verify

ORDER = (3, 5, 5, 3)


def measurement(lines, profile, voters):
    result = verify(lines, profile)
    rows = [json.loads(s) for s in lines if s.startswith("{")]
    require([s for s in lines if s.startswith("Raft initial voters ")] ==
            (["Raft initial voters 5"] if voters == 5 else []), "wrong voter flag")
    require(sum(s.startswith("group listeners 2 ") for s in lines) == 1, "expected two Gates")
    expected = {str(i) for i in range(1, voters + 1)}
    for row in rows:
        sample = row["projection_sample"]
        require(len(row["rss_kib"]) == voters + 2 and set(sample["journal_voters"]) == expected,
                "incomplete voter or process samples")
        require(all(set(groups) == {"0", "1"} for groups in sample["journal_voters"].values()),
                "missing WAL group")
        require(math.isfinite(row["load_1m"]) and row["load_1m"] >= 0, "invalid host load")
    return dict(result, voters=voters, applied=positions(lines, 2)[0],
                peak_rss_kib=max(sum(row["rss_kib"]) for row in rows),
                peak_load=max(row["load_1m"] for row in rows))


def summary(results):
    require(tuple(row["voters"] for row in results) == ORDER, "incomplete or reordered comparison")
    output = {}
    for voters in (3, 5):
        runs = [row for row in results if row["voters"] == voters]
        output[str(voters)] = dict(
            median_worker_p99_ms=statistics.median(p for row in runs for p in row["worker_p99_ms"]),
            median_verified_per_second=statistics.median(row["verified_per_second"] for row in runs))
    return output


def pins(profile):
    result = fingerprint(profile)
    result["scripts/raft_voter_comparison.py"] = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    if not __debug__ or os.getenv("PYTHONOPTIMIZE") or not re.fullmatch(r"phase3-[0-9]{14}", args.profile):
        parser.error("expected timestamped release with assertions")
    profile, out = args.profile, args.output
    initial = pins(profile)
    out.mkdir(mode=0o700)
    (out / "inputs.json").write_text(json.dumps(initial, indent=2))
    env = dict(os.environ, PRIVCHAT_CAPACITY_BUILD=profile)
    for key in ("PRIVCHAT_RAFT_GROUP_COMMIT", "PRIVCHAT_RAFT_CHANNEL_BATCH",
                "PRIVCHAT_BURST_TRACE", "PRIVCHAT_BURST_IO"):
        env.pop(key, None)
    results = []
    for index, count in enumerate(ORDER, 1):
        command = ["bash", "scripts/gate-msg-e2e.sh", "multi", "--raft-release", "--raft-groups", "2",
                   "--raft-voters", str(count), "--capacity", "group", "--groups", "4", "--group-rounds", "10"]
        log = out / f"{index}-{count}.log"
        print("running", log.name, flush=True)
        with log.open("xb") as stream:
            subprocess.run(command, env=env, stdout=stream, stderr=subprocess.STDOUT, check=True)
        require(pins(profile) == initial, "inputs changed during comparison")
        data = log.read_bytes()
        row = measurement(data.decode().splitlines(), profile, count)
        results.append(dict(row, command=command, log_sha256=hashlib.sha256(data).hexdigest()))
        print(json.dumps(row), flush=True)
    report = dict(profile=profile, inputs=initial, results=results, summary=summary(results))
    pending = out / "result.tmp"
    pending.write_text(json.dumps(report, indent=2) + "\n")
    pending.replace(out / "result.json")


if __name__ == "__main__":
    main()
