"""Run single-region recovery scenarios against one immutable Release build."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

from raft_soak_release import fingerprints

PROMOTE = ("--single-seed", "--pg-failover")
CASES = {
    "gate": (4, "gate", ()),
    "leader": (4, "crash", ()),
    "uncommitted": (4, "interrupt", PROMOTE),
    "lost-receipt": (4, "interrupt", (*PROMOTE, "--lost-commit-receipt")),
    "outage": (1, "interrupt", ("--archive-stall", "--pg-outage")),
}


def inputs(profile):
    pins = fingerprints(profile)
    for path in (Path(__file__), Path("../privchat-sdk/scripts/restart-fault-proxy.py")):
        pins[str(path)] = hashlib.sha256(path.read_bytes()).hexdigest()
    return pins


def verify(lines, profile, case):
    groups, scenario, flags = CASES[case]

    def one(prefix):
        found = [line for line in lines if line.startswith(prefix)]
        if len(found) != 1:
            raise ValueError(f"{case}: expected one {prefix}")
        return found[0]

    if one("isolated ") != f"isolated {profile} release" or lines[-1] != "PASS":
        raise ValueError("wrong build or incomplete acceptance")
    one(f"multi {scenario} clients_per_listener=")
    leaders = [int(line.split()[-1]) for line in lines if line.startswith("Raft leader ")]
    expected = 1 if case == "gate" else 2
    if len(leaders) != expected or len(set(leaders)) != expected or not set(leaders) <= {1, 2, 3}:
        raise ValueError("unexpected coordinator change")
    processes = 2 if case == "gate" else 3
    if one("two consecutive idle samples") != f"two consecutive idle samples on {processes} processes":
        raise ValueError("missing drain evidence")
    prefix = "identical applied prefixes across all voters through "
    positions = json.loads(one(prefix)[len(prefix):])
    if not isinstance(positions, list) or len(positions) != groups or any(
            type(n) is not int or n <= 0 for n in positions):
        raise ValueError("missing applied prefix")
    if scenario in ("gate", "crash"):
        one("lost ACK, SIGKILL, recovered same ID, one commit, read reconciled ")
        if scenario == "crash":
            one("quorum applied, PostgreSQL projection pending")
            one("replayed unread ")
    else:
        one("SDK received ACK before PostgreSQL COMMIT")
        one("SDK verified GetDifference before PostgreSQL COMMIT")
        if case == "outage":
            one("all voters compacted through ")
            one("SDK reread acknowledged suffix after checkpoint")
            one("PostgreSQL offline, former writer fenced, successor waiting, retained suffix on all voters")
            one("new-term PG recovery, original ACK and contiguous SDK write/read verified")
        else:
            one("retry matched original ACK before SQL registry projection")
            one("stalled projector triggered backpressure")
            one("independent write survived coordinator replacement")
            one("same-channel pending ACKs projected exactly once after failover")
            one("both restarted Gates registered with the discovered coordinator while the only seed was offline")
            one("same ID and PTS after losing leader during projection")
            lost = "--lost-commit-receipt" in flags
            if lost:
                one("COMMIT flushed on standby, writer still waiting for SyncRep")
                expected = "promoted PostgreSQL already contains ACK and advanced cursor"
            else:
                expected = "promoted PostgreSQL preserved cursors without the uncommitted ACK"
            if one("promoted PostgreSQL ") != expected:
                raise ValueError("unexpected standby state")
            attempts = "recovered one message, commit and outbox with original ACK, commit insert attempts "
            if one(attempts) != attempts + ("0" if lost else "1"):
                raise ValueError("unexpected recovery insert count")
    return positions


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    if not __debug__ or os.getenv("PYTHONOPTIMIZE") or not re.fullmatch(r"phase3-[0-9]{14}", args.profile):
        parser.error("use a timestamped Release with Python assertions enabled")
    out = args.output
    out.mkdir(mode=0o700)
    pins = inputs(args.profile)
    (out / "inputs.json").write_text(json.dumps(pins, indent=2))
    results = {}
    for case, (groups, scenario, flags) in CASES.items():
        log = out / (case + ".log")
        cmd = [sys.executable, "scripts/gate_msg_e2e.py", "multi", "--raft-release",
               "--raft-groups", str(groups), "--acceptance", scenario, *flags]
        with log.open("xb") as stream:
            code = subprocess.run(cmd, env=dict(os.environ, PRIVCHAT_CAPACITY_BUILD=args.profile),
                                  stdout=stream, stderr=subprocess.STDOUT).returncode
        if inputs(args.profile) != pins:
            raise RuntimeError("release or fixture changed during recovery suite")
        try:
            if code:
                raise ValueError(f"exit {code}")
            results[case] = verify(log.read_text().splitlines(), args.profile, case)
        except ValueError as error:
            print(case, "failed", error, flush=True)
        else:
            print(case, results[case], flush=True)
    if results.keys() != CASES.keys():
        raise SystemExit("incomplete fault suite")
    tmp = out / "result.tmp"
    tmp.write_text(json.dumps(dict(profile=args.profile, applied=results), indent=2))
    tmp.replace(out / "result.json")


if __name__ == "__main__":
    main()
