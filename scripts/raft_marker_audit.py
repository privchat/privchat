"""Check one atomic Raft textfile sample per voter. No live connections."""
import argparse
from pathlib import Path
import re

FIELDS = {
    "flushes_total", "replayable_total", "full_completed_total",
    "replay_completed_total", "apply_completed_total", "folded_apply_total",
    "pending_apply_marker", "wal_write_completed_total",
    "wal_sync_completed_total", "wal_replace_completed_total",
}
ROW = re.compile(
    r'privchat_raft_journal_(\w+)\{cluster="([^"]+)",region="([^"]+)",'
    r'node="([0-9]+)",group="([0-9]+)"\} ([0-9]+)'
)


def audit(body, groups):
    """Return voter identity and group counters, rejecting partial samples."""
    identity = None
    rows = {}
    for line in body.splitlines():
        name = line.partition("{")[0]
        if not name.startswith("privchat_raft_journal_"):
            continue
        if name[len("privchat_raft_journal_"):] not in FIELDS:
            continue
        match = ROW.fullmatch(line)
        if not match:
            raise ValueError(f"invalid sample for {name}")
        field, cluster, region, node, group, value = match.groups()
        key = (cluster, region, int(node))
        if identity is not None and identity != key:
            raise ValueError("mixed voter samples")
        identity = key
        row = rows.setdefault(int(group), {})
        if field in row:
            raise ValueError(f"duplicate {field} group={group}")
        row[field] = int(value)
    if groups not in (1, 2, 4, 8, 16) or set(rows) != set(range(groups)):
        raise ValueError("unexpected or missing journal groups")
    for group, row in rows.items():
        missing = FIELDS.difference(row)
        if missing:
            raise ValueError(f"group={group} missing {sorted(missing)}")
        logical = row["replay_completed_total"]
        pending = row["pending_apply_marker"]
        standalone = row["apply_completed_total"]
        full = row["full_completed_total"]
        syncs = row["wal_sync_completed_total"]
        if (pending > 1 or logical != row["replayable_total"]
                or logical != row["folded_apply_total"] + standalone + pending
                or row["flushes_total"] != full + logical):
            raise ValueError(f"group={group} inconsistent application counters")
        if (row["wal_write_completed_total"] != syncs + standalone
                or not syncs <= full <= syncs + row["wal_replace_completed_total"]):
            raise ValueError(f"group={group} inconsistent WAL writes")
    return identity, rows


RUNTIME = {
    "runtime_workers", "runtime_alive_tasks", "runtime_global_queue_depth",
    "tick_lag_completed_total", "tick_lag_slow_total", "tick_lag_max_microseconds",
    "tick_lag_microseconds_total",
}
NODE_ROW = re.compile(
    r'privchat_raft_(\w+)\{cluster="([^"]+)",region="([^"]+)",node="([0-9]+)"\} ([0-9]+)'
)


def audit_runtime(body, identity):
    values = {}
    for line in body.splitlines():
        key = line.partition("{")[0].removeprefix("privchat_raft_")
        if key not in RUNTIME:
            continue
        match = NODE_ROW.fullmatch(line)
        if not match or key in values:
            raise ValueError(f"invalid or duplicate {key}")
        _, cluster, region, node, value = match.groups()
        if (cluster, region, int(node)) != identity:
            raise ValueError("runtime and WAL voter mismatch")
        values[key] = int(value)
    if RUNTIME.difference(values):
        raise ValueError(f"missing runtime fields {sorted(RUNTIME.difference(values))}")
    count = values["tick_lag_completed_total"]
    slow = values["tick_lag_slow_total"]
    peak = values["tick_lag_max_microseconds"]
    total = values["tick_lag_microseconds_total"]
    if not values["runtime_workers"] or not count or slow > count:
        raise ValueError("invalid worker or tick counts")
    if (not peak <= total <= peak * count or bool(slow) != (peak >= 100_000)
            or total < peak + max(0, slow - 1) * 100_000
            or total > slow * peak + (count - slow) * 99_999):
        raise ValueError("inconsistent tick lag counters")
    return values


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--groups", type=int, required=True)
    parser.add_argument("--runtime", action="store_true", help="also require node scheduling metrics")
    parser.add_argument("samples", nargs="+", type=Path)
    args = parser.parse_args()
    seen = set()
    for path in args.samples:
        try:
            body = path.read_text()
            identity, rows = audit(body, args.groups)
            if args.runtime:
                runtime = audit_runtime(body, identity)
        except (OSError, ValueError) as error:
            parser.error(f"{path} {error}")
        if identity in seen:
            parser.error(f"duplicate voter {identity}")
        seen.add(identity)
        if args.runtime:
            print(*identity, *(f"{k}={v}" for k, v in sorted(runtime.items())))
        for group, row in sorted(rows.items()):
            print(*identity, f"group={group}", f"replay={row['replay_completed_total']}",
                  f"folded={row['folded_apply_total']}", f"standalone={row['apply_completed_total']}",
                  f"pending={row['pending_apply_marker']}")


if __name__ == "__main__":
    main()
