"""Run standard burst and short capacity gates against a fault-tested Raft Release."""
import argparse
import json
import math
import os
from pathlib import Path
import re
import subprocess

from gate_soak_status import worker_quantiles
from raft_recovery_release import check_faults, inputs, positions, require


def split(lines, prefix, headers, footer):
    starts = [i for i, line in enumerate(lines) if line.startswith(prefix)]
    require(lines and lines[-1] == footer and starts and starts[0] == 0
            and [lines[i] for i in starts] == headers, "wrong build, scenario sequence or footer")
    return [lines[i:j] for i, j in zip(starts, starts[1:] + [len(lines)-1])]


def burst(lines, profile, *, remote=False):
    cases = [(r, g) for r in range(1, 4) for g in (1, 4)]
    headers = [f"Raft burst round {r}/3 groups={g}" for r, g in cases]
    runs = split(lines, "Raft burst round ", headers, "Raft burst failures 0/6")
    result = []
    for (r, groups), run in zip(cases, runs):
        prefix = "burst ACK observed us workers 1-3 "
        markers = [json.loads(s[len(prefix):]) for s in run if s.startswith(prefix)]
        require(len(markers) == 1 and isinstance(markers[0], list) and len(markers[0]) == 3
                and all(type(t) is int and 0 <= t <= 12_000_000 for t in markers[0]),
                f"missing or late ACK markers in burst round {r}, groups={groups}")
        windows = [s for s in run if s.startswith("unaffected senders finished ")]
        require(run[-1] == "PASS" and len(positions(run, groups)) == 1
                and [s for s in run if s.startswith("isolated ")] == [f"isolated {profile} release"]
                and "verified 400 durable IDs, PTS and dispatch rows" in run
                and "two consecutive idle samples on 3 processes" in run
                and len(windows) == 1 and windows[0].startswith("unaffected senders finished within 12s 3 "),
                f"incomplete burst round {r}, groups={groups}")
        drains = [s for s in run if s.startswith("receipt admission drained")]
        peers = [s for s in run if s.startswith("verified first direct peer receipts")]
        match = len(drains) == 1 and re.fullmatch(
            r"receipt admission drained ([1-9][0-9]*) durable ([1-9][0-9]*)", drains[0])
        require(match and int(match[2]) <= min(400, int(match[1]))
                and peers == [f"verified first direct peer receipts {match[2]}"]
                and run.index(peers[0]) < run.index(drains[0]),
                f"missing or inconsistent receipt drain round {r}, groups={groups}")
        proof = [s for s in run if s.startswith("remote projection verified")]
        require(proof == (["remote projection verified durable burst 400"] if remote else []),
                f"wrong projection path in burst round {r}, groups={groups}")
        receipts = [s for s in run if s.startswith("remote first delivery receipts")]
        notices = [s for s in run if s.startswith("remote notice handoffs")]
        if remote:
            require(len(receipts) == 1 and re.fullmatch(r"remote first delivery receipts [1-9][0-9]{0,2}", receipts[0])
                    and int(receipts[0].split()[-1]) <= 400,
                    f"invalid first delivery evidence in burst round {r}, groups={groups}")
            require(len(notices) == 1 and re.fullmatch(r"remote notice handoffs [1-9][0-9]{0,2}", notices[0])
                    and int(notices[0].split()[-1]) <= int(receipts[0].split()[-1])
                    and run.index(receipts[0]) < run.index(notices[0]) < run.index(proof[0]),
                    f"invalid notification evidence in burst round {r}, groups={groups}")
        else:
            require(not receipts and not notices, "remote delivery evidence in embedded burst")
        for stage in ("before", "after"):
            require(f"verified WAL phases {stage} voter groups {3*groups}" in run, "missing WAL phases")
        samples = [float(s.split()[-2]) for s in run if s.startswith("400 submits incl. PTS fetch, p50/p95/p99/max ms ")]
        require(len(samples) == 1 and 0 <= samples[0] < 1000, "burst P99 missing or over budget")
        result.append(dict(round=r, groups=groups, p99_ms=samples[0], ack_observed_us=markers[0],
                           receipt_admissions=int(match[1]), durable_receipts=int(match[2])))
        if remote:
            result[-1]["notice_handoffs"] = int(notices[0].split()[-1])
            result[-1]["first_delivery_receipts"] = int(receipts[0].split()[-1])
    return result


def short(lines, profile):
    connections, group, link = split(lines, "isolated ", [f"isolated {profile} release"]*3,
                                     "Raft capacity failures 0/3")
    for run in (connections, group, link):
        require(run[-1] == "PASS raft verified" and len(positions(run, 2)) == 1
                and any(s.startswith("PASS drained rss_KiB ") for s in run), "incomplete capacity run")
    expected = []
    for n in (1000, 5000, 10000):
        expected.extend([f"connected {n}", f"responses {n}"])
    for cycle in range(1, 4):
        if cycle > 1:
            expected.append("connected 10000")
        expected.extend([f"cycle {cycle} responses 10000", f"cycle {cycle} drained_rss_KiB"])
    events = []
    for line in connections:
        if line.startswith(("connected ", "responses ")):
            events.append(" ".join(line.split()[:2]))
        elif line.startswith("cycle "):
            events.append(line.split(" [", 1)[0])
    require(events == expected, "missing or out-of-order connection, response or drain evidence")
    require("peak=2048 responses 2048 closed 152 timed_out 0" in link
            and "fixed relay retained during interruption and registration recovery" in link,
            "missing relay recovery")
    return group_summary(group)


def group_summary(group):
    rows = [json.loads(s) for s in group if s.startswith("{")]
    require(sorted((row["worker"], row["round"]) for row in rows)
            == [(w, r) for w in range(4) for r in range(1, 11)], "missing or duplicate batches")
    require(all(math.isfinite(row["p99_ms"]) and row["p99_ms"] >= 0 for row in rows), "invalid batch P99")
    totals = []
    for line in group:
        if not line.startswith("group 1000 "):
            continue
        match = re.fullmatch(r"group 1000 verified receiver rows 8000 p50/p95/p99_ms (\S+) (\S+) (\S+) worker ([0-3])", line)
        require(match, "invalid group summary")
        worker = int(match[4])
        expected = worker_quantiles(rows, worker, 10)
        require(list(map(float, match.groups()[:3])) == expected, "worker percentile mismatch")
        totals.append((worker, expected[2]))
    totals.sort()
    require([w for w, _ in totals] == list(range(4)) and all(p < 1000 for _, p in totals),
            "missing worker or aggregate P99 over budget")
    return dict(worker_p99_ms=[p for _, p in totals], worst_batch_p99_ms=max(row["p99_ms"] for row in rows))


def split_group(lines, profile):
    header = f"isolated {profile} release"
    markers = [header, "PASS authenticated Logic RPC probe gate-0",
               "PASS authenticated Logic RPC probe gate-1", "PASS split group leases before load",
               "group listeners 2 initial_rss_KiB ", "groups 4 verified messages/s ",
               "PASS drained rss_KiB ", "PASS committed group badges ",
               "PASS split group leases after load", "PASS split group Logic sender snapshots ",
               "PASS split group Logic registry "]
    events = [line for line in lines if line.startswith(("isolated ", "PASS authenticated Logic",
              "PASS split group", "group listeners", "groups ", "PASS drained", "PASS committed group"))]
    require(len(events) == len(markers) and lines[0] == header and lines[-1] == events[-1]
            and all(line.startswith(m) if m.endswith(" ") else line == m
                    for line, m in zip(events, markers)), "incomplete split group evidence")
    first, last = lines.index(events[4]), lines.index(events[5])
    samples = [i for i, line in enumerate(lines) if line.startswith(("{", "group 1000 "))]
    require(all(first < i < last for i in samples), "split samples outside load")
    rate = float(events[5].split()[-1])
    snapshots = int(events[9].split()[-1])
    registry = re.fullmatch(r"PASS split group Logic registry (\d+) expected at least 4000", events[10])
    require(math.isfinite(rate) and rate > 0 and events[7] == "PASS committed group badges 48"
            and snapshots >= 4000 and registry and int(registry[1]) >= 4000,
            "incomplete split Logic accounting")
    return dict(group_summary(lines), messages_per_second=rate, sender_snapshots=snapshots,
                registry_rows=int(registry[1]))


CASES = (("raft-burst", "3", burst), ("raft-short", "2", short), ("split-group", None, split_group))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    if not __debug__ or os.getenv("PYTHONOPTIMIZE") or not re.fullmatch(r"phase3-[0-9]{14}", args.profile):
        parser.error("requires a timestamped Release with assertions enabled")
    profile, out = args.profile, args.output
    pins = inputs(profile)
    check_faults(Path(".artifacts") / profile, pins)
    out.mkdir(mode=0o700)
    (out / "inputs.json").write_text(json.dumps(pins, indent=2))
    env = dict(os.environ, PRIVCHAT_CAPACITY_BUILD=profile)
    for key in ("PRIVCHAT_TEST_GATE_CATALOG", "PRIVCHAT_RAFT_GROUP_COMMIT", "PRIVCHAT_RAFT_CHANNEL_BATCH", "PRIVCHAT_BURST_TRACE", "PRIVCHAT_BURST_IO"):
        env.pop(key, None)
    result = dict(profile=profile)
    for mode, count, verify in CASES:
        log = out / (mode + ".log")
        with log.open("xb") as stream:
            cmd = ["bash", "scripts/gate-msg-capacity.sh", mode] + ([count] if count else [])
            subprocess.run(cmd, env=env, stdout=stream, stderr=subprocess.STDOUT, check=True)
        require(inputs(profile) == pins, "build or fixture changed")
        result[mode] = verify(log.read_text().splitlines(), profile)
        print(mode, result[mode], flush=True)
    temp = out / "result.tmp"
    temp.write_text(json.dumps(result, indent=2))
    temp.replace(out / "result.json")


if __name__ == "__main__":
    main()
