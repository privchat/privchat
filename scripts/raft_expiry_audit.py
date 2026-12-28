"""Recheck 16-Gate token expiry faults against the matching SDK and server preflight."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys

from raft_phase3_audit import reconnect
from raft_recovery_release import positions, require


def verify(lines, profile, sdk_hash, routed):
    require(lines[:2] == [f"expiry fixture SDK sha256 {sdk_hash}", f"isolated {profile} release"],
            "wrong SDK or server build")
    require(lines[-1:] == ["PASS coordinator reconnect 16"], "incomplete coordinator recovery")
    for prefix in ("isolated ", "expiry fixture SDK sha256 ", "renewed accounts ",
                   "PASS expired access recovery ", "PASS coordinator reconnect "):
        require(sum(s.startswith(prefix) for s in lines) == 1, "duplicate or absent " + prefix)
    markers = ["pre-cut SDK differences verified before projection 16",
               "stable read cursors, unread advanced from 0 to 2 16",
               "renewed accounts 48", "PASS expired access recovery 16"]
    require(all(lines.count(m) == 1 for m in markers), "incomplete expiry evidence")
    leaders = [s.removeprefix("Raft leader ") for s in lines if s.startswith("Raft leader ")]
    require(len(leaders) == 2 and len(set(leaders)) == 2 and set(leaders) <= {"1", "2", "3"},
            "coordinator did not change")
    terms = [s for s in lines if s.startswith("all Gates observed")]
    match = len(terms) == 1 and re.fullmatch(r"all Gates observed coordinator terms \{\((\d+), (\d+)\)\}", terms[0])
    require(match and 0 < int(match[1]) < int(match[2]), "invalid term transition")
    peers = sorted({1, 2, 3} - {int(leaders[0])})
    route = [s for s in lines if s.startswith(("routed ingress", "PASS live topology", "PASS follower-only"))]
    expected = [f"routed ingress classified writes on followers {peers}",
                "PASS live topology 1 -> 3, rejected 2", "PASS follower-only bootstrap and ingress reconnect 16"]
    require(route == (expected if routed else []), "wrong ingress evidence")
    indexes = positions(lines, 2)
    require(len(indexes) == 1, "duplicate voter comparison")
    timing = reconnect(lines)
    end = [timing[k]["last_s"] for k in ("authenticated", "difference", "recovered")]
    require(end == sorted(end) and all(math.isfinite(timing[k + "_p99_ms"]) for k in ("difference", "submit")),
            "invalid recovery timing")
    return dict(accounts=48, leaders=list(map(int, leaders)), terms=list(map(int, match.groups())),
                applied=indexes[0], timing=timing)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    args = parser.parse_args()
    if not __debug__ or os.getenv("PYTHONOPTIMIZE") or not re.fullmatch(r"phase3-\d{14}", args.profile):
        parser.error("requires timestamped release and assertions")
    profile = args.profile
    root = Path(".artifacts") / profile
    check = ["bash", "scripts/raft-phase3.sh", "verify-inputs", profile]
    preflight = subprocess.check_output([sys.executable, "scripts/raft_phase3_audit.py", profile, "--preflight-only"])
    require(preflight == (root/"verified-preflight.json").read_bytes(), "preflight mismatch")
    sdk = Path("../privchat-sdk/target") / profile / "release/examples/accounts"
    digest = hashlib.sha256(sdk.read_bytes()).hexdigest()
    result = dict(profile=profile, sdk_sha256=digest, preflight_sha256=hashlib.sha256(preflight).hexdigest())
    for mode in ("direct", "routed"):
        raw = (root/f"expired-{mode}.log").read_bytes()
        result[mode] = dict(log_sha256=hashlib.sha256(raw).hexdigest(),
                            **verify(raw.decode().splitlines(), profile, digest, mode == "routed"))
    subprocess.run(check, check=True)
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
