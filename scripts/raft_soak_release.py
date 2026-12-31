"""Run a pinned native WAL soak. Short smoke runs cannot certify a release."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import statistics
import subprocess
import time

from gate_soak_status import complete_split_checkpoints, service_samples, batch_latencies, check_hot_pages, status


def fingerprints(profile):
    base = Path("target") / profile / "release"
    files = [base / name for name in ("privchat", "privchat-msg", "privchat-gate",
                                       "privchat-logic", "privchat-file", "examples/file_listener_test", "examples/capacity_ping")]
    files.append(Path("../privchat-sdk") / base / "examples/accounts")
    files.extend(Path("scripts") / name for name in (
        "raft_soak_release.py", "gate-msg-capacity.sh", "gate-msg-e2e.sh",
        "gate_msg_acceptance.py", "gate_msg_e2e.py", "pg_fixture_slots.py", "gate_capacity.py",
        "directory_fixture.py", "phase3_upload.py", "phase3_file_tls.py", "gate_soak_status.py", "raft_wal.py", "raft_prefix_audit.py", "gate_burst_io.py",
    ))
    result = {}
    for path in files:
        digest = hashlib.sha256()
        with path.open("rb") as stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(chunk)
        result[str(path)] = digest.hexdigest()
    return result


def rss_growth(rows, width=5):
    samples = [row["rss_kib"] for row in rows]
    if len(samples) != 1441 or any(
            len(row) != width or any(type(n) is not int or n <= 0 for n in row)
            for row in samples):
        raise ValueError("incomplete RSS series")
    growth = [statistics.median(values[-60:]) - statistics.median(values[60:120])
              for values in zip(*samples)]
    if max(growth) >= 256 * 1024:
        raise ValueError("RSS growth reached 256 MiB")
    return growth


def paired_quantile(rows):
    # Same ordering as the aggregate gate. Never add independent RPC percentiles.
    paired = []
    for row in rows:
        totals = batch_latencies(row)
        parts = row.get("components_us")
        if not isinstance(parts, list) or len(parts) != len(totals):
            raise ValueError("missing timing components")
        for total, pair in zip(totals, parts):
            if (not isinstance(pair, list) or len(pair) != 2
                    or any(type(n) is not int or n < 0 for n in pair)
                    or sum(pair) > total):
                raise ValueError("invalid timing components")
            paired.append((total, *pair, row["round"]))
    paired.sort(key=lambda item: item[0])
    total, prepare, submit, batch = paired[len(paired)*99//100-1]
    return dict(batch=batch, total_us=total, prepare_us=prepare,
                submit_us=submit, other_us=total-prepare-submit)


def verify(path, profile, groups, seconds, elapsed):
    if not math.isfinite(elapsed) or elapsed < seconds:
        raise ValueError("short elapsed duration")
    lines = path.read_text().splitlines()
    for prefix, expected in (("isolated ", f"isolated {profile} release"),
                             ("soak_seconds ", f"soak_seconds {seconds} raft 1"),
                             ("raft_batch_audit", "raft_batch_audit v5")):
        if [line for line in lines if line.startswith(prefix)] != [expected]:
            raise ValueError("unexpected " + prefix)
    message, code = status(path)
    if code:
        raise ValueError(message)
    rows = [json.loads(line) for line in lines if line.startswith("{")]
    previous = None
    last_ms = max_gap_ms = 0
    admissions = {}
    peak_waiters = 0
    for index, row in enumerate(rows):
        # SDK schedules round i at epoch + i minutes, after process startup.
        # Check every gap even when a stalled driver subsequently catches up.
        ms = row.get("driver_elapsed_ms")
        if (type(ms) is not int or ms < index * 60000 or ms > elapsed * 1000
                or not 0 < ms - last_ms <= 180000):
            raise ValueError(f"invalid driver cadence at batch {index + 1}")
        max_gap_ms = max(max_gap_ms, ms - last_ms)
        last_ms = ms
        if len(row["raft_audit"]["target"]) != groups:
            raise ValueError("unexpected group count")
        check_hot_pages(row["projection_sample"], groups)
        for group in range(groups):
            metrics = row["projection_sample"]["groups"][str(group)]
            active, done, failed = (metrics.get("receipt_admission_" + field)
                                    for field in ("active", "completed_total", "incomplete_total"))
            if any(type(n) is not int or not 0 <= n < 2**64 for n in (active, done, failed)):
                raise ValueError(f"invalid receipt admission metrics at batch {index+1} group {group}")
            last_active, last_done = admissions.get(group, (0, 0))
            if failed or done < last_done or (active and last_active and done == last_done):
                raise ValueError(f"interrupted or stalled receipt admission at batch {index+1} group {group}")
            peak_waiters = max(peak_waiters, active)
            admissions[group] = active, done
        stamp = row["ts"]
        if not math.isfinite(stamp) or (previous is not None and stamp <= previous):
            raise ValueError("invalid batch timestamp")
        previous = stamp
    total = len(rows) * 100
    prefix = f"group {total} verified receiver rows {total * 8} p50/p95/p99_ms "
    summaries = [line for line in lines if line.startswith(prefix)]
    if len(summaries) != 1:
        raise ValueError("missing aggregate delivery evidence")
    samples = sorted(n for row in rows for n in batch_latencies(row))
    quantiles = [samples[total * p // 100 - 1] / 1000 for p in (50, 95, 99)]
    fields = summaries[0][len(prefix):].split()
    if len(fields) != 5 or fields[3:] != ["worker", "0"] or list(map(float, fields[:3])) != quantiles:
        raise ValueError("aggregate latency evidence mismatch")
    p99 = quantiles[-1]
    if p99 >= 1000:
        raise ValueError("invalid aggregate P99")
    worst = max(rows, key=lambda row: row["p99_ms"])
    tail = dict(worst_batch=worst["round"], worst_batch_p99_ms=worst["p99_ms"],
                batches_p99_ge_1s=sum(row["p99_ms"] >= 1000 for row in rows),
                messages_ge_1s=sum(n >= 1_000_000 for n in samples),
                max_ms=samples[-1] / 1000)
    growth = rss_growth(rows) if seconds == 86400 else None
    if growth is not None:
        recorded = [float(line.split()[-1]) for line in lines
                    if line.startswith("RSS growth after warmup KiB ")]
        if growth != recorded:
            raise ValueError("inconsistent RSS growth")
    return dict(driver_elapsed_ms=last_ms, max_gap_ms=max_gap_ms,
                peak_receipt_waiters_per_group=peak_waiters,
                rss_growth_kib=growth, tail=tail, paired_p99=paired_quantile(rows), batches=len(rows), messages=total, p99_ms=p99, elapsed_s=elapsed,
                result="passed-24h" if seconds == 86400 else "smoke-only")


def verify_services(path, seconds):
    lines = path.read_text().splitlines()
    if not complete_split_checkpoints(lines):
        raise ValueError("missing Logic and File checkpoints")
    samples = service_samples(json.loads(line) for line in lines if line.startswith("{"))
    if len(samples) != seconds // 60 + 1:
        raise ValueError("missing Logic or File RSS samples")
    return rss_growth([dict(rss_kib=row) for row in samples], 4) if seconds == 86400 else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    parser.add_argument("output", type=Path)
    parser.add_argument("--groups", type=int, choices=(1, 2, 4, 8, 16), default=2)
    parser.add_argument("--smoke", action="store_true")
    args = parser.parse_args()
    if not re.fullmatch(r"phase3-[0-9]{14}", args.profile):
        parser.error("expected an isolated phase3 timestamp")
    if not __debug__ or os.getenv("PYTHONOPTIMIZE"):
        parser.error("capacity assertions must be enabled")
    seconds = 60 if args.smoke else 86400
    args.output.mkdir(mode=0o700)
    pins = fingerprints(args.profile)
    metadata = dict(profile=args.profile, groups=args.groups, seconds=seconds, sha256=pins)
    (args.output / "inputs.json").write_text(json.dumps(metadata, indent=2))
    path = args.output / "raft.log"
    env = dict(os.environ, PRIVCHAT_CAPACITY_BUILD=args.profile)
    for key in ("PRIVCHAT_RAFT_CHANNEL_BATCH", "PRIVCHAT_RAFT_GROUP_COMMIT"):
        env.pop(key, None)
    with path.open("x") as log:
        start = time.monotonic()
        subprocess.run(["bash", "scripts/gate-msg-capacity.sh", "raft-soak",
                        str(seconds), str(args.groups)], stdout=log, stderr=subprocess.STDOUT,
                       env=env, check=True)
        elapsed = time.monotonic() - start
    if pins != fingerprints(args.profile):
        raise ValueError("release changed during soak")
    outcome = verify(path, args.profile, args.groups, seconds, elapsed)
    outcome["service_growth_kib"] = verify_services(path, seconds)
    temp = args.output / "result.tmp"
    temp.write_text(json.dumps(dict(**metadata, **outcome), indent=2))
    temp.replace(args.output / "result.json")
    print(json.dumps(outcome))


if __name__ == "__main__":
    main()
