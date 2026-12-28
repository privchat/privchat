"""Expire real loopback credentials before killing the coordinator with PG paused."""
import argparse
import hashlib
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys
import time
from unittest.mock import patch

import raft_reconnect

TTL = 15


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    parser.add_argument("--gates", type=int, default=2, choices=(2, 16))
    parser.add_argument("--routed", action="store_true")
    parser.add_argument("--sdk", type=Path, help="override matching Release SDK only for diagnostics")
    args = parser.parse_args()
    if not __debug__ or not re.fullmatch(r"phase3-[0-9]{14}", args.profile):
        parser.error("requires timestamped release with assertions")
    sdk = (args.sdk or Path("../privchat-sdk/target") / args.profile / "release/examples/accounts").resolve(strict=True)
    verify = ["bash", "scripts/raft-phase3.sh", "verify-inputs", args.profile]
    subprocess.run(verify, check=True)
    print("expiry fixture SDK sha256", hashlib.sha256(sdk.read_bytes()).hexdigest(), flush=True)
    original = raft_reconnect.exercise
    launch = subprocess.Popen

    def popen(cmd, *pos, **kwargs):
        env = kwargs.get("env", {})
        if "PRIVCHAT_RAFT_CONFIG" in env:
            kwargs["env"] = dict(env, PRIVCHAT_JWT_ACCESS_TTL_SECS=str(TTL))
        return launch(cmd, *pos, **kwargs)

    def exercise(tmp, _sdk, env, targets, start, children, sql, *rest):
        waited = False

        def expire(statement):
            nonlocal waited
            if statement.startswith("CREATE SEQUENCE storm_hold"):
                assert not waited
                # All three accounts on each Gate have authenticated. Wait out
                # the 5 s verifier leeway before installing the projection hold.
                time.sleep(TTL + 7)
                waited = True
            return sql(statement)

        original(tmp, sdk, dict(env, PRIVCHAT_TEST_EXPIRED_RECONNECT="1"),
                 targets, start, children, expire, *rest)
        assert waited and len(targets) == args.gates
        for i in range(len(targets)):
            lines = (tmp / f"resumption-{i}.log").read_text().splitlines()
            for key in ("alice", "bob", "charlie"):
                assert lines.count(f"fixture renewed expired access for {key}") == 1, (i, key)
                assert (tmp / f"resumption-{i}" / f"renewed-{key}").is_file()
            assert not any("fixture refresh" in line and "failed" in line for line in lines)
        print("renewed accounts", 3 * len(targets), flush=True)
        print("PASS expired access recovery", len(targets), flush=True)

    runner = Path(__file__).with_name("gate_msg_e2e.py")
    sys.argv = [str(runner), "multi", "--raft-release", "--raft-groups", "2", "--reconnect-gates", str(args.gates)]
    if args.routed:
        sys.argv.extend(["--pool", "--routed-ingress"])
    with patch.dict(os.environ, PRIVCHAT_CAPACITY_BUILD=args.profile), \
            patch.object(subprocess, "Popen", popen), patch.object(raft_reconnect, "exercise", exercise):
        try:
            runpy.run_path(str(runner), run_name="__main__")
        except SystemExit as end:
            if end.code != 0:
                raise
    subprocess.run(verify, check=True)


if __name__ == "__main__":
    main()
