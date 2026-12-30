"""Exercise single-region quorum, WAL restart and voter replacement on a pinned release."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

from raft_fault_release import CASES as FAULTS, inputs, verify as verify_fault

def sdk_phases(case):
    return "phase1,phase2,phase3" + (",phase4,phase42" if case == "cold" else "")


TIMEOUT = (1, "--acceptance", "interrupt", "--projection-timeout")
CASES = {
    "timeout-rollback": TIMEOUT,
    "timeout-committed": (*TIMEOUT, "--lost-commit-receipt"),
    "quorum": (4, "--quorum-loss"),
    "shard": (2, "--shard-failover"),
    "rolling": (4, "--rolling-journal"),
    "cold": (4, "--restart-all"),
    "voter": (2, "--replace-voter", "--replacement-load"),
    "leader": (2, "--replace-leader", "--replacement-load"),
}
PREFIX = "identical applied prefixes across all voters through "


def require(ok, message):
    if not ok:
        raise ValueError(message)


def positions(lines, groups):
    result = []
    for line in lines:
        if not line.startswith(PREFIX):
            continue
        row = json.loads(line[len(PREFIX):])
        require(isinstance(row, list) and len(row) == groups and
                all(type(n) is int and n > 0 for n in row), "invalid group vector")
        if result:
            require(all(a <= b for a, b in zip(result[-1], row)), "applied position regressed")
        result.append(row)
    require(result, "missing voter comparison")
    return result


def verify(lines, profile, case):
    groups = CASES[case][0]
    require([s for s in lines if s.startswith("isolated ")] ==
            [f"isolated {profile} release"], "wrong or duplicate release")
    progress = positions(lines, groups)
    leaders = [int(s.split()[-1]) for s in lines if s.startswith("Raft leader ")]
    require(leaders and set(leaders) <= {1, 2, 3, 4}, "missing or invalid leader")
    if case in ("timeout-rollback", "timeout-committed"):
        committed = case == "timeout-committed"
        require(len(leaders) == 1 and leaders[0] in (1, 2, 3) and len(progress) == 1
                and lines[-1] == "PASS", "unexpected election or incomplete timeout recovery")
        require(sum(s.startswith("multi interrupt clients_per_listener=") for s in lines) == 1,
                "wrong timeout fixture")
        events = [
            "SDK received ACK before PostgreSQL COMMIT",
            "SDK verified GetDifference before PostgreSQL COMMIT",
            "verified stalled projection metrics",
            "stalled projector triggered backpressure",
        ]
        sync = "COMMIT flushed on standby, writer still waiting for SyncRep"
        require(lines.count(sync) == int(committed), "unexpected standby outcome")
        if committed:
            events.append(sync)
        outcome = "projection timed out, retired socket, recovered ACK without election, dispatch attempts "
        require([s for s in lines if s.startswith("projection timed out")] ==
                [outcome + ("1" if committed else "3")], "wrong dispatch retry count")
        events.extend([outcome + ("1" if committed else "3"),
                       "two consecutive idle samples on 3 processes"])
        require([s for s in lines if s in events] == events, "missing or reordered timeout evidence")
        return progress[-1]
    if case == "rolling":
        changes = [tuple(map(int, m.groups())) for line in lines if
                   (m := re.fullmatch(r"verified majority write without voter (\d+) (\d+) -> (\d+)", line))]
        require(len(changes) == 3 and {v for v, _, _ in changes} == {1, 2, 3} and
                changes[-1][0] == leaders[0] and len(leaders) == 2 and leaders[0] != leaders[1],
                "incomplete rolling restart")
        require(all(0 < a < b for _, a, b in changes) and
                all(a[2] == b[1] for a, b in zip(changes, changes[1:])),
                "missing majority writes")
        require(len(progress) == 8 and lines[-1] == "verified WAL writes after rolling restart",
                "missing rolling restart checks")
        return progress[-1]
    require(lines[-1] == f"multi tcp None {sdk_phases(case)} passed", "incomplete SDK run")
    require(len(progress) == {"quorum": 1, "shard": 2, "cold": 2, "voter": 5, "leader": 5}[case],
            "incomplete voter comparisons")
    if case == "quorum":
        require(len(leaders) == 2 and "quorum lost, writer stopped, quorum restored" in lines,
                "missing writer shutdown and recovery")
    elif case == "shard":
        events = [s for s in lines if s.startswith(
            (PREFIX, "shard pause ", "shard replacement ", "independent shard failover "))]
        require(len(leaders) == 1 and leaders[0] in (1, 2, 3) and progress[1][1] > progress[0][1]
                and len(events) == 5 and events[0].startswith(PREFIX) and events[-1].startswith(PREFIX),
                "missing independent shard failover")
        pause = re.fullmatch(r"shard pause verified ([123]) ms ([0-9]+) stable terms ([1-9][0-9]*) ([1-9][0-9]*)", events[1])
        change = re.fullmatch(r"shard replacement verified ([123]) term ([0-9]+) observed ms ([0-9]+)", events[2])
        require(pause and change, "missing shard pause or replacement evidence")
        victim, duration, _, term = map(int, pause.groups())
        successor, new_term, observed = map(int, change.groups())
        require(duration >= 1200 and victim != leaders[0] and successor != victim and new_term > term
                and 0 < observed <= 20000 and events[3] ==
                f"independent shard failover {victim} coordinator unchanged {leaders[0]} no Gate reconnect",
                "invalid shard pause or replacement")
    else:
        require(f"verified recovered WAL prefixes {groups*3}" in lines and
                any(s.endswith("verified original commits and new writes") for s in lines),
                "incomplete cold restart")
        if case == "cold":
            require([s for s in lines if s.startswith("verified media WAL")] == [
                "verified media WAL and single projection messages=1 refs=2",
                "verified media WAL and single projection messages=2 refs=4",
            ], "incomplete media recovery")
            for expected in (
                "standalone Msg rejected each orphaned Raft metadata table",
                "cold restart refused empty PostgreSQL before creating cursors or replaying messages",
                "wrong log term rejected without partial generation changes",
                "upgraded PG log IDs match retained entries",
                "cold restart refused conflicting system account before Gate ingress",
            ):
                require(expected in lines, "missing " + expected)
        else:
            key = "learner caught up and joint consensus completed "
            changes = [json.loads(line[len(key):]) for line in lines if line.startswith(key)]
            require(len(changes) == 1 and changes[0] in ([1, 2, 4], [1, 3, 4], [2, 3, 4])
                    and (leaders[0] in changes[0]) == (case == "voter")
                    and leaders[-1] in changes[0], "unexpected voter set")
            if case == "leader":
                require(len(leaders) == 3 and leaders[1] in changes[0], "missing interim leader")
                marker = f"replacement leader {leaders[1]} registered gates 2"
                require(lines.count(marker) == 1 and
                        lines.index(f"Raft leader {leaders[1]}") < lines.index(marker) <
                        next((i for i, s in enumerate(lines) if s.startswith("replacement WAL progress ")), -1),
                        "missing Gate registration before replacement load")
            require(any(s.startswith("stale follower restored through checkpoint ") for s in lines)
                    and any(s.startswith("replacement WAL progress ") for s in lines)
                    and "verified 400 durable receipts after replacement and cold restart" in lines
                    and "stale PG rejected without partial cursor changes" in lines,
                    "missing replacement evidence")
    return progress[-1]


def check_faults(root, pins):
    faults = root / "faults"
    require(json.loads((faults / "inputs.json").read_text()) == pins, "fault suite inputs changed")
    applied = {case: verify_fault((faults / (case + ".log")).read_text().splitlines(), root.name, case)
               for case in FAULTS}
    require(json.loads((faults / "result.json").read_text()) ==
            dict(profile=root.name, applied=applied), "inconsistent fault suite result")
    return applied


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    if not __debug__ or os.getenv("PYTHONOPTIMIZE") or not re.fullmatch(r"phase3-[0-9]{14}", args.profile):
        parser.error("requires a timestamped Release with assertions enabled")
    profile, out = args.profile, args.output
    pins = inputs(profile)
    faults = check_faults(Path(".artifacts") / profile, pins)
    runner = Path(__file__)
    verifier = hashlib.sha256(runner.read_bytes()).hexdigest()
    out.mkdir(mode=0o700)
    (out / "inputs.json").write_text(json.dumps(pins, indent=2))
    (out / "verifier.sha256").write_text(verifier + "  scripts/raft_recovery_release.py\n")
    env = dict(os.environ, PRIVCHAT_CAPACITY_BUILD=profile)
    for key in ("PRIVCHAT_RAFT_GROUP_COMMIT", "PRIVCHAT_RAFT_CHANNEL_BATCH", "PRIVCHAT_BURST_TRACE"):
        env.pop(key, None)
    result = {}
    for case, (groups, *flags) in CASES.items():
        log = out / (case + ".log")
        cmd = [sys.executable, "scripts/gate_msg_e2e.py", "multi", "--raft-release",
               "--phases", sdk_phases(case), "--raft-groups", str(groups), *flags]
        with log.open("xb") as stream:
            code = subprocess.run(cmd, env=env, stdout=stream, stderr=subprocess.STDOUT).returncode
        require(inputs(profile) == pins and hashlib.sha256(runner.read_bytes()).hexdigest() == verifier,
                "build, fixture or recovery verifier changed")
        try:
            require(code == 0, f"exit {code}")
            result[case] = verify(log.read_text().splitlines(), profile, case)
        except ValueError as error:
            print(case, "failed", error, flush=True)
        else:
            print(case, result[case], flush=True)
    require(result.keys() == CASES.keys(), "incomplete recovery suite")
    temp = out / "result.tmp"
    temp.write_text(json.dumps(dict(profile=profile, faults=faults, recovery=result), indent=2))
    temp.replace(out / "result.json")


if __name__ == "__main__":
    main()
