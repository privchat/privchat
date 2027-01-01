"""Check the single-region routed split topology against one directory snapshot."""
import argparse
import json
import subprocess
import sys
from collections import Counter
from pathlib import Path

ROLES = {"gate": 1, "msg": 2, "file": 3, "logic": 4}
CAPS = {"gate": 1, "msg": 17, "file": 6, "logic": 8}
SQL = """
SET TRANSACTION READ ONLY;
SELECT coalesce(json_agg(json_build_array(role,node,endpoint,capabilities,ready,
    CASE WHEN retired THEN 'retired' WHEN draining THEN 'draining'
         WHEN expires_at <= statement_timestamp() THEN 'expired' ELSE 'live' END)), '[]')
FROM public.privchat_service_slots WHERE cluster = :'cluster'
HAVING NOT pg_is_in_recovery();
"""


def inventory(config):
    cluster = config["cluster"]
    if not isinstance(cluster, str) or not cluster or "\0" in cluster:
        raise ValueError("invalid cluster")
    expected = {}
    for peer in config["peers"]:
        role, node = peer["role"], peer["node"]
        key = (ROLES[role], node)
        if (key in expected or not isinstance(node, str) or not node or not peer["address"]
                or peer["capabilities"] != CAPS[role]):
            raise ValueError("duplicate or invalid peer for routed split profile")
        expected[key] = peer["address"]
    counts = Counter(role for role, _ in expected)
    if counts[1] < 2 or counts[2] not in (3, 5) or counts[3] < 2 or counts[4] != 1:
        raise ValueError("expected >=2 Gates, 3 or 5 routed Msg, >=2 private Files and one issuer")
    return expected


def check(expected, rows):
    errors = []
    seen = set()
    coordinators = 0
    for role, node, endpoint, capabilities, ready, state in rows:
        key = (role, node)
        name = next(k for k, v in ROLES.items() if v == role)
        label = f"{name}/{node!r}"
        if key not in expected:
            if state == "live":
                errors.append(f"{label} unexpected live registration")
            continue
        seen.add(key)
        if state != "live":
            errors.append(f"{label} {state}")
        elif endpoint != expected[key] or capabilities != CAPS[name]:
            errors.append(f"{label} endpoint or capabilities mismatch")
        elif role == 2 and ready == 1:
            coordinators += 1
        elif ready != (16 if role == 2 else CAPS[name]):
            errors.append(f"{label} unexpected ready mask {ready}")
    for role, node in sorted(expected.keys() - seen):
        errors.append(f"role {role}/{node!r} missing")
    if coordinators != 1:
        errors.append(f"expected one ready coordinator, found {coordinators}")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("logic", type=Path, help="Logic directory JSON, use libpq PG* settings for psql")
    args = parser.parse_args()
    try:
        config = json.loads(args.logic.read_text())
        expected = inventory(config)
        result = subprocess.run(
            ["psql", "-XqAtw", "-v", "ON_ERROR_STOP=1", "-v", "cluster=" + config["cluster"],
             "--single-transaction", "-f", "-"],
            input=SQL, text=True, stdout=subprocess.PIPE, timeout=10, check=True)
        errors = check(expected, json.loads(result.stdout))
    except (OSError, subprocess.SubprocessError, ValueError, TypeError, KeyError) as exc:
        print(f"Cannot verify directory ({type(exc).__name__})", file=sys.stderr)
        return 2
    if errors:
        print(*errors, sep="\n", file=sys.stderr)
        return 1
    print(f"PASS {len(expected)} directory leases, one ready coordinator")
    return 0


if __name__ == "__main__":
    sys.exit(main())
