"""Single-region soak through two Gate pools and both routed follower endpoints."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys
import time

import gate_capacity
from raft_soak_release import fingerprints, verify


def gate_evidence(lines, gate, seeds):
    registered = [line.split(" registered at ")[1] for line in lines
                  if line.startswith(f"Gate gate-{gate} registered at ")]
    slots = sorted(line.split("=")[-1] for line in lines
                   if line.startswith("Gate pool first session slot="))
    terms = [line.split("=")[1] for line in lines if line.startswith("Msg topology term=")]
    if len(registered) != 2 or set(registered) != set(seeds) or len(set(seeds)) != 2:
        raise ValueError(f"Gate {gate} did not retain both original follower links")
    if slots != ["0", "1"] or any(line.startswith(("Gate link ended", "Gate close unconfirmed"))
                                  for line in lines):
        raise ValueError(f"Gate {gate} lost a link or did not use both slots")
    if len(terms) != 2 or len(set(terms)) != 1 or not re.fullmatch("[1-9][0-9]*", terms[0]):
        raise ValueError(f"Gate {gate} inconsistent registration terms")
    return int(terms[0])


class RoutedCapacity(gate_capacity.Capacity):
    def evidence(self):
        advertised = json.loads((self.tmp / "advertisement.json").read_text())["endpoints"]
        if len(set(advertised)) != 3 or len(advertised) != 3:
            raise ValueError("expected three distinct Msg endpoints")
        followers = [address for node, address in enumerate(advertised, 1) if node != self.leader]
        terms = []
        for gate in range(2):
            config = (self.tmp / f"gate-{gate}.toml").read_text().splitlines()
            seeds, = [json.loads(line[8:]) for line in config if line.startswith("seeds = ")]
            if seeds != followers:
                raise ValueError("Gate seeds do not match the two follower endpoints")
            log = (self.tmp / f"gate-{gate}.log").read_text().splitlines()
            terms.append(gate_evidence(log, gate, seeds))
        if terms[0] != terms[1] or any(p.poll() is not None for p in self.monitored):
            raise ValueError("inconsistent Gate terms or process exit")
        return dict(term=terms[0], leader=self.leader, slots_per_gate=[2, 2], classified=self.classified)

    def run(self, kind, seconds, groups, group_rounds=10, verify=None):
        if kind != "soak" or not self.raft or len(self.targets) != 2 or verify is None:
            raise ValueError("expected two-Gate Raft soak")
        self.classified = []
        audit = self.audit

        def checked(sample):
            result, projection = audit(sample)
            if not self.classified:
                for node in (1, 2, 3):
                    if node != self.leader and "Msg ingress classified first channel write" in (
                            self.tmp / f"raft-{node}.log").read_text():
                        self.classified.append(node)
                if len(self.classified) != 2:
                    raise ValueError("both followers must classify channel writes")
            result["routed"] = self.evidence()
            return result, projection

        self.audit = checked
        super().run(kind, seconds, groups, group_rounds, verify)
        self.evidence()


def route_series(rows):
    first = None
    for row in rows:
        path = row["raft_audit"].get("routed", {})
        term, nodes, leader = path.get("term"), path.get("classified"), path.get("leader")
        if (type(term) is not int or term < 1 or path.get("slots_per_gate") != [2, 2]
                or type(leader) is not int or leader not in (1, 2, 3)
                or not isinstance(nodes, list) or len(nodes) != 2
                or any(type(n) is not int or n not in (1, 2, 3) for n in nodes)
                or nodes != sorted({1, 2, 3} - {leader})):
            raise ValueError("missing or invalid routed pool evidence")
        if first is None:
            first = path
        if path != first:
            raise ValueError("routed path changed during soak")
    if not first:
        raise ValueError("empty routed soak")
    return first


def pins(profile):
    values = fingerprints(profile)
    values[Path(__file__).name] = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
    return values


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    parser.add_argument("output", type=Path)
    parser.add_argument("--smoke", action="store_true")
    parser.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not __debug__ or os.getenv("PYTHONOPTIMIZE") or not re.fullmatch(r"phase3-[0-9]{14}", args.profile):
        parser.error("requires timestamped Release and enabled assertions")
    seconds = 60 if args.smoke else 86400
    if args.worker:
        os.environ["PRIVCHAT_CAPACITY_BUILD"] = args.profile
        for key in ("PRIVCHAT_RAFT_GROUP_COMMIT", "PRIVCHAT_RAFT_CHANNEL_BATCH",
                    "PRIVCHAT_BURST_TRACE", "PRIVCHAT_BURST_IO"):
            os.environ.pop(key, None)
        gate_capacity.Capacity = RoutedCapacity
        runner = Path(__file__).with_name("gate_msg_e2e.py")
        sys.argv = [str(runner), "multi", "--raft-release", "--raft-groups", "2",
                    "--capacity", "soak", "--seconds", str(seconds), "--pool", "--routed-ingress"]
        runpy.run_path(str(runner), run_name="__main__")
        return
    out = args.output
    out.mkdir(mode=0o700)
    meta = dict(profile=args.profile, path="routed", seconds=seconds, groups=2, sha256=pins(args.profile))
    (out / "inputs.json").write_text(json.dumps(meta, indent=2))
    log = out / "raft.log"
    with log.open("x") as stream:
        start = time.monotonic()
        subprocess.run([sys.executable, __file__, *sys.argv[1:], "--worker"],
                       stdout=stream, stderr=subprocess.STDOUT, check=True)
        elapsed = time.monotonic() - start
    if pins(args.profile) != meta["sha256"]:
        raise ValueError("build or fixture changed during routed soak")
    result = verify(log, args.profile, 2, seconds, elapsed)
    with log.open() as stream:
        result["ingress"] = route_series(json.loads(line) for line in stream if line.startswith("{"))
    temp = out / "result.tmp"
    temp.write_text(json.dumps(dict(**meta, **result), indent=2))
    temp.replace(out / "result.json")
    print(json.dumps(result))


if __name__ == "__main__":
    main()
