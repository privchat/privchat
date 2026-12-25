"""Check the applied mute and its refusal on every voter before PG resumes."""
import json
import sys
import time
from pathlib import Path

if "Journal" not in globals():
    from raft_wal import Journal, fields


def audit(path, channel, sender, scope, attempt):
    mute = None
    refusals = []
    for index, record in Journal(path).applied_rows():
        data = fields(record).get(4, b"")
        if not data.startswith((b'{"Membership":', b'{"SendDenied":')):
            continue
        image = json.loads(data)
        member = image.get("Membership", {})
        if member.get("channel") == channel:
            change = member["change"]
            if isinstance(change, dict):
                if scope == "personal" and member["user"] == sender and "Moderate" in change:
                    assert change["Moderate"]["until"] is not None
                    mute = index, member["version"]
                if scope == "group" and change.get("Policy", {}).get("all_muted") is True:
                    mute = index, member["version"]
        refused = image.get("SendDenied", {})
        if mute and refused.get("sender") == sender and refused["channel"] == channel:
            assert refused["membership_version"] == mute[1] and index > mute[0]
            refusals.append(index)
    if mute and len(refusals) == attempt:
        return mute[0], tuple(refusals)
    return None


if __name__ == "__main__":
    group, user = map(int, sys.argv[1:3])
    scope = sys.argv[3]
    attempt = int(sys.argv[4])
    assert scope in ("personal", "group")
    deadline = time.monotonic() + 1.5
    while True:
        pairs = []
        for voter in (1, 2, 3):
            paths = [p for p in Path(f"node-{voter}").rglob("raft.wal") if p.parent.name.endswith("-1")
                     and not p.parent.name.startswith("node-")]
            assert len(paths) == 1, paths
            pairs.append(audit(paths[0], group, user, scope, attempt))
        if all(pairs) and len(set(pairs)) == 1:
            break
        assert time.monotonic() < deadline, pairs
        time.sleep(0.025)
