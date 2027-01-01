"""Print a snapshot of local capacity logs without reading user data."""
import json
import sys
import time
from pathlib import Path


MIN_FREE_BYTES = 20 << 30
MAX_RSS_KIB = 8 << 20


def resource_stop(free_bytes, rss_kib):
    disk = free_bytes < MIN_FREE_BYTES
    memory = sum(rss_kib) > MAX_RSS_KIB
    if disk and memory:
        return "disk_and_rss"
    return "disk" if disk else "rss" if memory else None


def check_hot_pages(sample, count):
    groups = sample["groups"]
    if count not in (1, 2, 4, 8, 16) or set(groups) != {str(g) for g in range(count)}:
        raise ValueError("missing hot page group")
    for row in groups.values():
        limit = row.get("hot_page_limit_bytes")
        retained = row.get("hot_page_retained_bytes")
        bypasses = row.get("hot_page_pinned_bypasses_total")
        # The index lock may be busy. Resident and retained bytes are
        # independently sampled, so compare each only with the hard limit.
        resident = row.get("hot_page_bytes", 0)
        if (any(type(n) is not int or n < 0 for n in (limit, retained, bypasses, resident))
                or limit != (16 << 20) // count or max(resident, retained) > limit):
            raise ValueError("invalid hot page budget")


def check_native_wal(sample, count):
    """Each voter publishes its group counters in a single atomic file."""
    voters = sample["journal_voters"]
    groups = {str(g) for g in range(count)}
    if set(voters) != {"1","2","3"} or set(sample["groups"]) != groups:
        raise ValueError("missing WAL voter or group")
    for row in sample["groups"].values():
        if (row["wal_index_admission_bytes"] <= 0 or row["wal_index_charged_bytes"] < 0
                or row["journal_wal_file_bytes"] <= 0):
            raise ValueError("invalid WAL index or length")
    for voter in voters.values():
        if set(voter) != groups:
            raise ValueError("missing per-voter WAL group")
        for row in voter.values():
            full, apply, writes, syncs, replaces = (
                row[k+"_completed_total"] for k in ("full","apply","wal_write","wal_sync","wal_replace")
            )
            if (any(type(n) is not int or n < 0 for n in (full,apply,writes,syncs,replaces))
                    or writes != syncs+apply or not syncs <= full <= syncs+replaces):
                raise ValueError("invalid WAL phase counts")


PROPOSAL_FIELDS = ("active", "completed_total", "microseconds_total", "slow_total",
                   "incomplete_total", "max_microseconds")


def check_proposal_lanes(sample, count):
    groups = sample["groups"]
    if set(groups) != {str(g) for g in range(count)}:
        raise ValueError("missing proposal group")
    for group, row in groups.items():
        for field in PROPOSAL_FIELDS:
            values = [row.get(prefix + field) for prefix in
                      ("proposal_", "proposal_regular_", "proposal_delivery_")]
            if any(type(n) is not int or not 0 <= n < 2**64 for n in values):
                raise ValueError(f"invalid proposal field {field} group {group}")
            total, regular, delivery = values
            # The exporter derives all three from the same pair of loads.
            # Do not compare different fields sampled during concurrent updates.
            expected = (max(regular, delivery) if field == "max_microseconds"
                        else min(regular + delivery, 2**64 - 1))
            if total != expected or (count == 1 and delivery):
                raise ValueError(f"inconsistent proposal field {field} group {group}")


def batch_evidence(rows, native=False, lanes=False):
    """Check direct PG and voter reads against each fixed post-batch target."""
    previous = {}
    maximum = 0
    for batch, row in enumerate(rows, 1):
        try:
            audit = row["raft_audit"]
            sample = row["projection_sample"]
            target = audit["target"]
            count = len(target)
            if count not in (1, 2, 4, 8, 16) or set(audit["applied"]) != {"1", "2", "3"}:
                raise ValueError
            if not -1 <= sample["sample_age_s"] <= 5 or not 0 <= audit["elapsed_ms"] <= 20000:
                raise ValueError
            if set(sample["groups"]) != {str(g) for g in range(count)}:
                raise ValueError
            if lanes:
                check_proposal_lanes(sample, count)
            if native:
                check_native_wal(sample, count)
            for g, value in enumerate(target):
                metrics = sample["groups"][str(g)]
                if not value <= metrics["persisted_index"] <= metrics["applied_index"] <= metrics["committed_index"]:
                    raise ValueError
            positions = dict(audit["applied"], pg=audit["persisted"], target=target)
            for name, vector in positions.items():
                prior = previous.get(name, [0]*count)
                if (not isinstance(vector,list) or len(vector)!=count or len(prior)!=count
                        or any(type(n) is not int or n<=0 or n<target[g] or n<prior[g]
                               for g,n in enumerate(vector))):
                    raise ValueError
            previous = positions
            maximum = max(maximum, audit["elapsed_ms"])
        except (KeyError, TypeError, ValueError, IndexError):
            return f"INVALID Raft audit batch {batch}", 1
    return f"max batch audit {maximum} ms", 0


def batch_latencies(row):
    samples = row.get("latency_us")
    if (not isinstance(samples, list) or len(samples) != 100
            or any(type(n) is not int or not 0 <= n < 2**64 for n in samples)
            or samples != sorted(samples)
            or type(row.get("p99_ms")) not in (int, float)
            or row["p99_ms"] != samples[98] / 1000):
        raise ValueError("invalid batch latency evidence")
    return samples


def worker_quantiles(rows, worker, rounds):
    selected = [row for row in rows if row["worker"] == worker]
    if [row["round"] for row in selected] != list(range(1, rounds + 1)):
        raise ValueError("missing or reordered worker batches")
    samples = sorted(n for row in selected for n in batch_latencies(row))
    return [samples[len(samples) * p // 100 - 1] / 1000 for p in (50, 95, 99)]


# The issuer verifies all three signed downloads just before reporting
# the final publication count. Keep this order identical to Upload.advance.
SIGNED_DOWNLOADS = "PASS signed HTTPS File downloads and byte ranges on three objects"
SINGLE_LOGIC_CHECKPOINTS = [
    "remote File owners 2 bytes each 65536 published 0 claimed 0",
    "remote File owners 2 bytes each 131072 published 1 claimed 1",
    SIGNED_DOWNLOADS,
    "remote File owners 2 bytes each 196608 published 3 claimed 3",
    "PASS independent Logic and two File owners",
]

SPLIT_CHECKPOINTS = SINGLE_LOGIC_CHECKPOINTS[:-1] + [
    "PASS drained login notices match synchronous standby",
    "PASS two active Logic writers and synchronous standby with seven file rows",
    SINGLE_LOGIC_CHECKPOINTS[-1],
]


def complete_split_checkpoints(lines):
    return (lines[-len(SPLIT_CHECKPOINTS)-1:] == SPLIT_CHECKPOINTS + ["PASS raft verified"]
            and all(lines.count(marker) == 1 for marker in SPLIT_CHECKPOINTS))


def service_samples(rows):
    samples = []
    last_flush = last_replay = 0
    for row in rows:
        audit = row.get("raft_audit", {})
        ha = audit.get("ha")
        leases = ha.get("directory_leases") if isinstance(ha, dict) else None
        if leases != [5, 2] or not all(type(n) is int for n in leases):
            raise ValueError("missing dual Logic evidence")
        flush, replay = ha.get("flush"), ha.get("replay")
        if (type(flush) is not int or type(replay) is not int or
                not last_flush < flush <= replay or replay < last_replay):
            raise ValueError("invalid PostgreSQL standby replay evidence")
        last_flush, last_replay = flush, replay
        samples.append(audit.get("service_rss_kib"))
    if not samples or any(
            not isinstance(row, list) or len(row) != 4 or any(type(n) is not int or n <= 0 for n in row)
            for row in samples):
        raise ValueError("missing Logic or File RSS samples")
    return samples


def status(path):
    if not path.is_file():
        return "MISSING", 1
    lines = path.read_text().splitlines()
    is_raft = path.name == "raft.log"
    seconds, raft = 86400, False
    declared = False
    for line in lines:
        if line.startswith("soak_seconds "):
            fields = line.split()
            if (declared or len(fields) != 4 or fields[2] != "raft"
                    or fields[3] != str(int(is_raft)) or not fields[1].isdecimal()
                    or int(fields[1]) < 1):
                return "INVALID soak configuration", 1
            declared = True
            _, value, _, mode = fields
            seconds, raft = int(value), bool(int(mode))
    expected = (seconds + 59) // 60 + 1
    rows = [json.loads(line) for line in lines if line.startswith("{") and line.endswith("}")]
    if not rows and any(line.startswith("Traceback") for line in lines):
        return "FAILED before first sample", 1
    if not rows:
        if time.time()-path.stat().st_mtime >= 180:
            return "NO SAMPLES", 1
        return "STARTING", 2
    if is_raft and not declared:
        return "MISSING Raft configuration", 1
    if len(rows) > expected or any(row.get("worker") != 0 or row.get("round") != i
                                   for i, row in enumerate(rows, 1)):
        return "INVALID batch sequence", 1
    timings = []
    if raft and "raft_batch_audit v5" in lines:
        for i, row in enumerate(rows, 1):
            checked = row.get("sql_verified_rows")
            if type(checked) is not int or checked != 100:
                return f"INVALID SQL evidence batch {i}", 1
    if raft and any(f"raft_batch_audit v{version}" in lines for version in (3, 4, 5)):
        for i, row in enumerate(rows, 1):
            try:
                timings.extend(batch_latencies(row))
            except ValueError:
                return f"INVALID latency batch {i}", 1
    latest = rows[-1]
    summary = (f"{len(rows)}/{expected} batches, {len(rows)*100} verified messages, "
               f"RSS MiB {[round(k/1024,1) for k in latest['rss_kib']]}, "
               f"last batch P99 {latest['p99_ms']:.1f} ms")
    if "disk_free_bytes" in latest:
        free = latest["disk_free_bytes"]
        if type(free) is not int or free < 0 or free >> 30 != latest.get("disk_free_gib"):
            return "INVALID disk sample", 1
        summary += (f", free {free / (1 << 30):.2f} GiB, "
                    f"disk headroom {(free - MIN_FREE_BYTES) / (1 << 20):+.1f} MiB")
    elif type(latest.get("disk_free_gib")) is int:
        summary += f", free {latest['disk_free_gib']} GiB (rounded down)"
    for line in lines:
        if line.startswith("RuntimeError: local resource safety stop"):
            reason = line.partition("stop ")[2]
            if reason not in ("disk", "rss", "disk_and_rss"):
                reason = "unspecified"
            return f"FAILED local resource safety stop ({reason}) "+summary, 1
    ha_run = raft and (SPLIT_CHECKPOINTS[-2] in lines or any(
        isinstance(row.get("raft_audit"), dict) and "ha" in row["raft_audit"] for row in rows))
    if ha_run:
        try:
            rss = service_samples(rows)[-1]
        except (AttributeError, ValueError) as exc:
            return f"INVALID HA samples ({exc})", 1
        summary += f", Logic and File RSS MiB {[round(k/1024,1) for k in rss]}, standby caught up"
    if timings:
        timings.sort()
        p99 = timings[len(timings) * 99 // 100 - 1] / 1000
        summary += (f", cumulative P99 {p99:.3f} ms, "
                    f"messages >=1s {sum(n >= 1_000_000 for n in timings)}")
    if "load_1m" in latest and "driver_rss_kib" in latest:
        summary += (f", host load {latest['load_1m']:.2f}, "
                    f"SDK RSS MiB {latest['driver_rss_kib']/1024:.1f}")
    if any(line.startswith("Traceback") for line in lines):
        return "FAILED "+summary, 1
    if raft:
        summary += (f", journal MiB {latest['raft_journal_bytes']/1048576:.1f}, "
                    f"segments {latest['raft_segments']}")
        headers = [line for line in lines if line.startswith("raft_batch_audit")]
        if headers or any("raft_audit" in row for row in rows):
            if headers not in (["raft_batch_audit v1"], ["raft_batch_audit v2"], ["raft_batch_audit v3"], ["raft_batch_audit v4"], ["raft_batch_audit v5"]):
                return "INVALID Raft audit header", 1
            audit, code = batch_evidence(rows, native=headers != ["raft_batch_audit v1"],
                                         lanes=headers in (["raft_batch_audit v4"], ["raft_batch_audit v5"]))
            if code:
                return audit, code
            summary += ", "+audit
        else:
            summary += ", legacy final-only verification"
    done = lines[-1] == "PASS raft verified" if raft else lines[-1].startswith("PASS drained")
    if done:
        if raft:
            if ha_run and not complete_split_checkpoints(lines):
                return "MISSING standby reconciliation "+summary, 1
            for checkpoints in (SPLIT_CHECKPOINTS, SINGLE_LOGIC_CHECKPOINTS):
                start = -len(checkpoints) - 1
                if lines[start:-1] == checkpoints:
                    lines = lines[:start] + lines[-1:]
                    break
        if raft and not (lines[-3].startswith("PASS drained rss_KiB ")
                         and lines[-2].startswith("identical applied prefixes across all voters through [")):
            return "MISSING drain or quorum verification "+summary, 1
        if raft and headers:
            try:
                final = json.loads(lines[-2].split(" through ", 1)[1])
                persisted = latest["raft_audit"]["persisted"]
                if (not isinstance(final, list) or len(final)!=len(persisted)
                        or any(type(n) is not int or n<p for n,p in zip(final,persisted))):
                    raise ValueError
            except (IndexError, ValueError):
                return "INVALID final Raft prefix "+summary, 1
        if len(rows) != expected:
            return "INCOMPLETE "+summary, 1
        return "PASSED "+summary, 0
    if time.time()-latest["ts"] > 180:
        return "STALE "+summary, 1
    return "RUNNING "+summary, 2

if __name__ == "__main__":
    directory = Path(sys.argv[1])
    codes = []
    modes = ("raft",) if (directory/"raft.log").exists() and not (directory/"monolith.log").exists() else ("monolith","multi")
    if modes != ("raft",) and (directory/"raft.log").exists():
        modes += ("raft",)
    for mode in modes:
        message, code = status(directory/(mode+".log"))
        print(mode,message)
        codes.append(code)
    sys.exit(1 if 1 in codes else max(codes))
