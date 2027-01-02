"""Local-only acceptance scenarios, called inside gate_msg_e2e's ExitStack."""
from collections import Counter
import concurrent.futures
import hashlib
import json
import os
import re
import signal
import socket
from raft_wal import Journal, fields
import ssl
import subprocess
import time
import threading
from contextlib import ExitStack
from pathlib import Path


def actor_sample(path, offset=0):
    """Fixed labels and timing only. Limit each scan to the last MiB."""
    with path.open("rb") as f:
        f.seek(max(offset, f.seek(0, 2)-1048576))
        # Bound the decimal width too. Other log output must never be emitted.
        block=f.read()
        rpc = re.findall(rb"^timeline_rpc (head|submit) (\d{1,20}) (\d{1,20})$", block, re.MULTILINE)
        # Fixed layouts only: 7 original counters, 11 with inbound detail,
        # 14 with cleanup, anti-entropy and outbox split out of health.
        number = rb" (\d{1,20})"
        waits = re.findall(rb"^timeline_wait (head|submit)" + number*7 +
                           rb"(?:" + number*4 + rb"(?:" + number*3 + rb")?)?$",
                           block, re.MULTILINE)
        batches = [int(n) for n in re.findall(rb"^timeline_batch ([2-9]|1[0-6])$", block, re.MULTILINE)]
        receipts = [int(n) for n in re.findall(rb"^receipt_batch ([2-9]|1[0-6])$", block, re.MULTILINE)]
        mixed = [(int(a), int(b)) for a, b in re.findall(
            rb"^timeline_receipt_batch ([1-9]|1[0-5]) ([1-9]|1[0-5])$", block, re.MULTILINE)
                 if int(a) + int(b) <= 16]
        end=f.tell()
    timings={}
    if mixed:
        timings["mixed_batches"] = {"transactions":len(mixed), "messages":sum(a for a,b in mixed),
                                    "receipts":sum(b for a,b in mixed), "max_rows":max(a+b for a,b in mixed)}
    if receipts:
        timings["receipt_batches"]={"transactions":len(receipts),"rows":sum(receipts),"max_rows":max(receipts)}
    if batches:
        timings["timeline_batches"]={"transactions":len(batches),"rows":sum(batches),"max_rows":max(batches)}
    for kind in ("head", "submit"):
        calls=[(int(q),int(t)) for label,q,t in rpc if label.decode()==kind]
        if calls:
            slowest=max(calls,key=sum)
            timings[kind+"_actor"]={"count":len(calls),
                "slowest_queue_ms":slowest[0]/1000,
                "slowest_execution_ms":slowest[1]/1000,
                "max_queue_ms":max(q for q,_ in calls)/1000,
                "max_execution_ms":max(t for _,t in calls)/1000}
            work=[tuple(int(v or 0) for v in row[1:]) for row in waits if row[0].decode()==kind]
            if work:
                names=("inbound","repair","health","sync","reconnect","command","other","timeline","pending","receipt","rpc",
                       "cleanup","anti_entropy","outbox")
                stats=timings[kind+"_actor"]
                stats["slow_waits"]=len(work)
                stats["longest_wait_ms"]={k:v/1000 for k,v in zip(names,max(work,key=sum))}
                stats["total_slow_wait_ms"]={k:sum(v)/1000 for k,v in zip(names,zip(*work))}
    return timings,end


def report_actor(worker,actor):
    for label,timing in sorted(actor.items()):
        if label=="mixed_batches":
            print("burst mixed batches",worker,timing,flush=True)
            continue
        if label=="receipt_batches":
            print("burst receipt batches",worker,timing,flush=True)
            continue
        if label=="timeline_batches":
            print("burst batches",worker,timing,flush=True)
            continue
        print("burst actor",worker,label,"samples",timing["count"],
              "slowest queue/execution ms",timing["slowest_queue_ms"],
              timing["slowest_execution_ms"],flush=True)
        if "slow_waits" in timing:
            print("burst waits",worker,label,timing["slow_waits"],
                  "longest_ms",timing["longest_wait_ms"],
                  "total_ms",timing["total_slow_wait_ms"],flush=True)


def burst_failure(directory):
    # Never echo server messages, credentials, token values or worker log lines.
    log = directory.parent / (directory.name + ".log")
    try:
        with log.open("rb") as f:
            f.seek(max(0, f.seek(0, 2) - 65536))
            data = f.read().lower()
    except OSError:
        return "no-log"
    errors = re.findall(rb"(?m)^error: (.{1,2048})$", data)
    if not errors:
        return "unknown"
    error = errors[-1]
    for pattern, label in [
        (b"missing ack at ", "missing-ack"),
        (b"duplicate id or pts gap", "sequence"),
        (b"regional read barrier unavailable", "regional-barrier"),
        (b"difference view unavailable", "difference-view"),
        (b"channel snapshot unavailable", "channel-snapshot"),
        (b"proposal rejected before raft", "admission"),
        ("服务暂时不可用，请稍后重试".encode(), "policy-unavailable"),
        (b"message order unavailable", "order-unavailable"),
        (b"message outcome unknown", "ambiguous-proposal"),
        (b"channel queue unavailable", "queue-unavailable"),
        (b"device session changed", "device-changed"),
        (b"regional commit unavailable", "commit-unavailable"),
        (b"moderation unavailable", "moderation-unavailable"),
        (b"session unavailable", "session-unavailable"),
        (b"timeout", "timeout"), (b"timed out", "timeout"),
        (b"not connected", "disconnected"), (b"connection", "connection"),
        (b"server {", "server"), (b"elapsed", "deadline"),
    ]:
        if pattern in error:
            if label == "admission":
                # Only publish static AdmissionRejected reasons, never arbitrary text.
                reason = re.search(
                    rb"proposal rejected before raft: (channel batch budget|channel batch queue budget|"
                    rb"channel batch queue unavailable|entire channel batch refused|partition frozen|"
                    rb"projection budget|proposal budget|proposal queue unavailable|receipt backlog|"
                    rb"shard pressure|shard send queue|write limit)\b", error)
                if reason:
                    label += "-" + reason[1].decode("ascii").replace(" ", "-")
            code = re.search(rb"server \{ code: ([0-9]{1,10}),", error)
            return f"{label}-{int(code[1])}" if code else label
    return "other"


def failure_tail(path, offset=0):
    """Read at most the last MiB, excluding any cut line at the start."""
    try:
        with path.open("rb") as f:
            start = max(offset, f.seek(0, 2) - 1048576)
            if start:
                f.seek(start - 1)
                if f.read(1) != b"\n":
                    f.readline(1048576)
            else:
                f.seek(0)
            return f.read(1048576)
    except OSError:
        return b""


STARTUP_STAGES = ("writer_acquired", "runtime_ready", "writer_marked", "projectors_started",
                  "prefix_ready", "routes_ready")


def verify_remote_startup(path, node):
    data = failure_tail(path)
    # On re-election never borrow a successful initialization from a prior term.
    marker = f"regional leader node={node} terms=".encode()
    _, elected, current = data.rpartition(marker)
    sequence = re.findall(rb"(?m)^coordinator startup ([a-z_]+)$", current)
    if not elected or sequence != [stage.encode() for stage in STARTUP_STAGES]:
        raise ValueError("incomplete remote coordinator startup")


def coordinator_progress(directory, voters):
    """Keep voter progress and failure stages without exposing arbitrary log text."""
    result = {}
    for node, process in voters.items():
        data = failure_tail(directory/f"raft-{node}.log")
        markers = {}
        for marker, label in (
            (b"regional leader node=", "elected"),
            (b"waiting for previous PostgreSQL writer:", "writer_busy"),
            (b"waiting for durable prefix:", "prefix_wait"),
            (b"regional projection unavailable:", "projection_failed"),
            (b"cannot restart voter:", "restart_failed"),
            (b"Msg internal TLS listener ", "listener"),
            (b"panicked at ", "panic"),
        ):
            if marker in data:
                markers[label] = data.count(marker)
        for stage in STARTUP_STAGES:
            count = data.count(f"coordinator startup {stage}\n".encode())
            if count:
                markers[stage] = count
        for reason in ("held", "connect", "advisory lock", "writer drain", "database"):
            count = data.count(f"waiting for previous PostgreSQL writer: {reason}\n".encode())
            if count:
                markers["wait_" + reason.replace(" ", "_")] = count
        positions = {}
        for group, term, commit, apply, persist in re.findall(
                rb"(?m)^raft node=[0-9]+ group=([0-9]+) term=([0-9]+) committed=([0-9]+)"
                rb" applied=([0-9]+) persisted=([0-9]+) checkpoint=[0-9]+$", data):
            positions[int(group)] = tuple(map(int, (term, commit, apply, persist)))
        result[node] = dict(exit=process.poll(), stages=markers, positions=positions,
                            projection=dict(projection_stages(data)))
    return result


def sdk_recovery_spans(data):
    """Publish only a contiguous prefix of the child's fixed monotonic markers."""
    names = (b"connect", b"login", b"authenticate", b"bootstrap", b"outbox",
             b"submit", b"difference", b"head", b"history")
    previous = 0
    for expected, (name, value) in zip(names, re.findall(
            rb"^restart_sdk ([a-z]{1,12}) elapsed_us ([0-9]{1,12})$", data, re.MULTILINE)):
        elapsed = int(value)
        if name != expected or elapsed < previous:
            return
        yield name.decode("ascii"), elapsed - previous, elapsed
        previous = elapsed


def report_sdk_recovery(directory):
    for name, duration, total in sdk_recovery_spans(failure_tail(directory/"driver.log")):
        print("sdk_span", name, "duration_us", duration, "total_us", total, flush=True)


def check_notice_workers(directory):
    # An abort ends the process log. A new election must not mask this failure.
    for voter in sorted(directory.glob("raft-*.log")):
        with voter.open("rb") as log:
            log.seek(max(0, log.seek(0, 2) - 4096))
            if b"fatal runtime error: stack overflow" in log.read(4096):
                raise RuntimeError(f"{voter.name}: stack overflow during login notice recovery")


def crash_progress(directory):
    completed = [name for name in ("sender-ready", "sender-pending", "restart-server",
                 "committed-pts", "server-restarted", "verify-recovered-history", "verified-recovered-history", "cross-gate-retry", "notice-received",
                 "sender-recovered", "passed") if (directory/name).is_file()]
    data = failure_tail(directory/"driver.log")
    # The child shares stderr with its waiting parent. Only emit fixed categories.
    errors = [label for label, token in (
        ("timeout", b"deadline has elapsed"),
        ("rpc", b"Error: Server {"),
        ("difference", b"Gate 1 difference did not match"),
        ("child", b"Error: "),
    ) if token in data]
    return f"crash progress {completed} driver categories {errors}"


def logic_failures(path, offset=0):
    rows = re.findall(rb"(?m)^logic_read_failure ((?:delivery|notice|snapshot|position|receipt|wire_receipt|heads|difference|"
                      rb"submit_receipt|legacy_receipt|receipt_session|system_sender|account_detail|direct_policy|"
                      rb"direct_lookup|open_direct|write_preference|message_commit|history_page|history_search|"
                      rb"message_stats|stickers|call_peer|other) "
                      rb"(?:decode|admission|grant|grant_pool|grant_query|lookup) (?:refused|timeout))\n", failure_tail(path, offset))
    return dict(Counter(row.decode("ascii") for row in rows))


def projection_stages(data):
    rows = re.findall(
        rb"(?m)^projection_stage ((?:[0-9]|1[0-5]) "
        rb"(?:connect|probe_connect|probe_cursor|cursor_rpc|journal|write_rpc|grant|binding|cursor|apply) "
        rb"(?:pending|lock|deadlock|pool|fenced|failed|serialization|cancelled|unique|foreign_key|database|connection|missing_row|deadline|"
        rb"not_null|check_constraint|cardinality|privilege|aborted|connections|disk_full|memory|shutdown|data_exception))\n", data)
    return Counter(row.decode("ascii") for row in rows)


def report_lookup_failures(directory, scenario="burst"):
    # Count only fixed categories on complete lines. Never echo identifiers,
    # database errors, trace metadata or untrusted message contents.
    for node in ("gate-0", "gate-1", "raft-1", "raft-2", "raft-3", "file-1", "file-2"):
        events = Counter()
        for op, reason in re.findall(
                rb"(?m)^directory_control (renew|discover) (busy|exhausted|deadline|denied|transport|recovered)\n",
                failure_tail(directory/(node + ".log"))):
            events[(op + b" " + reason).decode("ascii")] += 1
        if events:
            print(scenario, node, "directory control", dict(events), flush=True)
    for name, label in (("logic.log", "Logic"), ("backup.log", "backup Logic")):
        failures = logic_failures(directory/name)
        if failures:
            print(scenario, label, "failures", failures, flush=True)
        stages = projection_stages(failure_tail(directory/name))
        if stages:
            print(scenario, label, "projection stages", dict(stages), flush=True)
    projection = Counter()
    counters = {name: Counter() for name in ("snapshot", "heads", "position", "foreground", "difference", "quorum timeout", "projection timeout")}
    for path in [directory/"msg.log", *directory.glob("raft-*.log")]:
        data = failure_tail(path)
        projection.update(projection_stages(data))
        for kind, reason in re.findall(
                rb"(?m)^msg_(snapshot|heads|position)_failure (deadline|timeout|transport|refused)\n", data):
            counters[kind.decode("ascii")][reason.decode("ascii")] += 1
        for reason in re.findall(rb"(?m)^msg_foreground_failure (deadline|refused)\n", data):
            counters["foreground"][reason.decode("ascii")] += 1
        stages = re.findall(rb"(?m)^msg_difference_failure (subject|head|heads|embedded|tail|batch|difference)\n", data)
        counters["difference"].update(stage.decode("ascii") for stage in stages)
        for kind, group in re.findall(
                rb"(?m)^msg_(quorum|projection)_timeout ([0-9]|1[0-5])\n", data):
            counters[kind.decode("ascii") + " timeout"][group.decode("ascii")] += 1
    if projection:
        print(scenario, "Msg projection stages", dict(projection), flush=True)
    for name, tags in counters.items():
        if tags:
            print(scenario, "Msg", name, "failures", dict(tags), flush=True)


# Observe the SDK's atomic marker rename independently of plan polling.
# Only count completions actually observed within the fixed window.
def observe_burst_acks(clients, start):
    observed = [None] * (len(clients) - 1)
    pending = {d/"acks": i for i, (d, _, _) in enumerate(clients[1:])}
    while True:
        ready = {path for path in pending if path.exists()}
        elapsed = time.monotonic() - start
        remaining = 12 - elapsed
        if remaining < 0:
            return observed
        for path in ready:
            observed[pending.pop(path)] = round(elapsed * 1_000_000)
        time.sleep(min(remaining, 0.005 if pending else 12))


def burst_markers(clients, name):
    """A ready marker is valid only while its SDK process is waiting for go."""
    complete = True
    for directory, child, _ in clients:
        marker = (directory / name).is_file()
        status = child.poll()
        if status is not None and (name == "ready" or status != 0 or not marker):
            report_lookup_failures(directory.parent)
            raise RuntimeError(f"{directory.name} exited {status} while waiting for {name}, marker={marker}, cause={burst_failure(directory)}")
        complete &= marker
    return complete


def until(fn, seconds=30):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = fn()
        if value:
            return value
        time.sleep(.15)
    raise TimeoutError(fn)


def channel_partition(channel):
    x=channel
    for shift,m in [(30,0xbf58476d1ce4e5b9),(27,0x94d049bb133111eb)]:
        x=((x^(x>>shift))*m)%(1<<64)
    p=(x^(x>>31))&4095
    return p


def verify_append_mix(snapshot):
    # One textfile snapshot is assembled synchronously for each voter.
    # Older builds have no append classes. Once present, require all four.
    kinds = ("append_v1", "append_receipt", "append_mixed", "append_other")
    groups = {(v, g) for v, g, kind in snapshot if kind in kinds}
    for voter, group in sorted(groups):
        rows = [snapshot.get((voter, group, k), {}) for k in ("full", *kinds)]
        for field in ("completed_total", "microseconds_total", "slow_total", "max_microseconds"):
            if any(field not in row for row in rows):
                raise AssertionError(f"incomplete append metrics {voter} group={group} {field}")
            combine = max if field == "max_microseconds" else sum
            if rows[0][field] != combine(row[field] for row in rows[1:]):
                raise AssertionError(f"inconsistent append metrics {voter} group={group} {field}")
    return len(groups)


def verify_wal_phases(snapshot):
    # Only compare one atomic voter snapshot, never deltas across restarts.
    kinds = ("wal_write", "wal_sync", "wal_replace")
    if not any(kind in kinds for _, _, kind in snapshot):
        return 0
    groups = {(v, g) for v, g, _ in snapshot}
    for voter, group in sorted(groups):
        def count(kind):
            row = snapshot.get((voter, group, kind), {})
            if not all(k in row for k in ("completed_total", "microseconds_total",
                                          "slow_total", "max_microseconds")):
                raise AssertionError(f"incomplete WAL phases {voter} group={group} {kind}")
            return row["completed_total"]
        writes, syncs, replaces = map(count, kinds)
        full, apply = count("full"), count("apply")
        # Checkpoints replace the WAL instead of appending. Incoming snapshots
        # can also replace it independently of a Ready save.
        if writes != syncs + apply or not syncs <= full <= syncs + replaces:
            raise AssertionError(f"inconsistent WAL phases {voter} group={group}")
    return len(groups)


def read_wait_samples(root, leader):
    # The coordinator owns the local client. Capture only fixed stage
    # names and group numbers, never channel or session identifiers.
    path=root/"metrics"/f"privchat_raft.fixture.local.{leader}.prom"
    if not path.is_file():
        return {}
    result={}
    for stage, key, group, value in re.findall(
            r'^privchat_raft_(read_index|projection_wait|receipt_admission|proposal|proposal_regular|proposal_delivery)_(active|completed_total|microseconds_total|slow_total|incomplete_total|max_microseconds|retries_total|late_confirmations_total)\{[^}]*group="(\d+)"\} (\d+)$',
            path.read_text(), re.M):
        result.setdefault((group,stage),{})[key]=int(value)
    return result


def report_wait_deltas(baseline, latest):
    required = {"completed_total", "microseconds_total", "slow_total",
                "incomplete_total", "max_microseconds"}
    for key, current in sorted(latest.items()):
        previous = baseline.get(key)
        if not previous or current.keys() != previous.keys() or not required <= current.keys():
            continue
        delta = {k: n - previous[k] for k, n in current.items() if k.endswith("_total")}
        if min(delta.values()) < 0 or not any(delta.values()):
            continue
        group, stage = key
        count = delta["completed_total"]
        print("barrier delta", group, stage, "samples", count,
              "avg_us", delta["microseconds_total"] // count if count else "unavailable",
              "slow", delta["slow_total"], "incomplete", delta["incomplete_total"],
              "retries", delta.get("retries_total", 0),
              "late_confirmations", delta.get("late_confirmations_total", 0),
              "process_max_us", current["max_microseconds"], flush=True)


def collect_journal_phases(phases, name, report):
    for kind, field, group, value in re.findall(
            r'^privchat_raft_journal_(foreground_queue|foreground_dispatch|replay|full|apply|wal_write|wal_sync|wal_replace|append_v1|append_receipt|append_mixed|append_other)_(completed_total|microseconds_total|slow_total|max_microseconds)'
            r'\{[^}]*group="(\d+)"[^}]*\} (\d+)$', report, re.M):
        phases.setdefault((name, int(group), kind), {})[field] = int(value)


def report_journal_phases(before, after):
    for label, snapshot in (("before", before), ("after", after)):
        native = verify_wal_phases(snapshot)
        if native:
            print("verified WAL phases", label, "voter groups", native, flush=True)
        checked = verify_append_mix(snapshot)
        if checked:
            print("verified append mix", label, "voter groups", checked, flush=True)
    fields = ("completed_total", "microseconds_total", "slow_total")
    for key in sorted(before.keys() & after.keys()):
        first, last = before[key], after[key]
        # Maxima span the process lifetime and cannot be subtracted.
        if any(f not in first or f not in last or last[f] < first[f]
               for f in (*fields, "max_microseconds")):
            continue
        count, micros, slow = (last[f] - first[f] for f in fields)
        if count and slow <= count:
            print("journal phase delta", *key, "samples", count, "avg_us", micros // count,
                  "slow", slow, "process_max_us", last["max_microseconds"], flush=True)


def correlated_burst(root, nonce, workers):
    """Match ACKs by run-specific tag without recording IDs in reports."""
    stages = ("ingress_quorum","ingress_projection","dispatch","policy","registry",
              "shared_lock","channel_lock","claim_locks","quorum","projection",
              "duplicate","pool","authorize","prepare","proposal","finish","queued")
    pattern = re.compile(rb"regional_burst_trace ([0-9a-f]{32})" + rb" (\d{1,18})"*len(stages))
    traces = {}
    malformed = 0
    for path in sorted(root.glob("raft-*.log")):
        with path.open("rb") as stream:
            for line in stream:
                match = pattern.fullmatch(line.rstrip())
                if not match and b"regional_burst_trace" in line: malformed += 1
                if match:
                    traces.setdefault(match[1], []).append(tuple(map(int,match.groups()[1:])))
    seen = set()
    rows = []
    for worker, (acks, times) in enumerate(workers):
        if not acks or len(acks)!=len(times):
            raise AssertionError("incomplete SDK RPC timing")
        for index, ((mid, _, elapsed),(head,submit)) in enumerate(zip(acks,times)):
            tag = hashlib.sha256(nonce.encode("ascii")+int(mid).to_bytes(8,"big")).hexdigest()[:32].encode()
            matches = traces.get(tag, [])
            if tag in seen or len(matches)!=1:
                raise AssertionError(f"expected one trace for worker {worker} index {index}, found {len(matches)}, tags={len(traces)}, malformed={malformed}")
            seen.add(tag)
            measured = sum(matches[0])
            if not (0 <= measured <= submit and 0 <= head <= elapsed-submit):
                raise AssertionError(f"inconsistent elapsed times for worker {worker} index {index}")
            rows.append(dict(worker=worker,index=index,total=elapsed,head=head,submit=submit,
                             outside=submit-measured,**dict(zip(stages,matches[0]))))
    for worker in range(len(workers)):
        sample=[r for r in rows if r["worker"]==worker]
        peak=max(sample,key=lambda r:r["total"])
        print("matched burst peak_us",peak,flush=True)
        print("matched burst sums_us",worker,{k:sum(r[k] for r in sample)
              for k in ("total","head","submit","outside",*stages)},flush=True)
    print("matched burst ACKs",len(rows),flush=True)
    return rows


def report_submit_waits(root):
    names = ("policy","registry","locks","barrier","duplicate","pool","authorize","prepare","proposal","finish","queued")
    pattern = re.compile(rb"regional_submit_us" + rb" (\d{1,18})"*(len(names)-1) + rb"(?: (\d{1,18}))?")
    names += ("shared_lock", "channel_lock", "claim_locks")
    order = re.compile(rb"regional_order_us (src/[a-zA-Z0-9_/]+[.]rs:[0-9]+) (\d{1,18}) (\d{1,18})")
    split = re.compile(rb"regional_submit_us_v2" + rb" (\d{1,18})" * 13)
    names += ("quorum", "projection")
    detailed = re.compile(rb"regional_submit_us_v3" + rb" (\d{1,18})" * 14)
    for path in sorted(root.glob("raft-*.log")):
        writers = {}
        count, total, peaks, longest = 0, [0]*len(names), [0]*len(names), [0]*len(names)
        with path.open("rb") as stream:
            for line in stream:
                line = line.rstrip()
                writer = order.fullmatch(line)
                if writer:
                    site, wait, held = writer.groups()
                    stats = writers.setdefault(site.decode(), [0, 0, 0, 0, 0])
                    wait, held = int(wait), int(held)
                    stats[0] += 1
                    stats[1] += wait
                    stats[2] += held
                    stats[3] = max(stats[3], wait)
                    stats[4] = max(stats[4], held)
                    continue
                detail = detailed.fullmatch(line)
                match = split.fullmatch(line)
                if detail:
                    values = list(map(int, detail.groups()))
                    row = values[:2] + [0, 0] + values[7:] + values[2:5] + values[5:7]
                elif match:
                    values = list(map(int, match.groups()))
                    # Keep the legacy aggregate separate to avoid double counting.
                    row = values[:2] + [0] + values[5:] + values[2:5] + [0, 0]
                else:
                    match = pattern.fullmatch(line)
                    if match is None:
                        continue
                    row = [int(v or 0) for v in match.groups()] + [0]*5
                count += 1
                total = [a+b for a,b in zip(total,row)]
                peaks = list(map(max,peaks,row))
                if sum(row)>sum(longest):
                    longest = row
        for site, stats in sorted(writers.items()):
            print("slow order", path.name, site, dict(zip(
                ("samples", "wait_us", "held_us", "max_wait_us", "max_held_us"), stats)), flush=True)
        if count:
            print("slow submit", path.name, "samples", count, "max_us", sum(longest),
                  "longest",dict(zip(names,longest)), "peaks",dict(zip(names,peaks)),
                  "totals",dict(zip(names,total)), flush=True)


def admin_reader(db, admin, route):
    from http.client import HTTPConnection

    def get(path, status=200, authenticated=True, *, payload=None, method=None):
        headers = {"X-Service-Key": db["SERVICE_MASTER_KEY"]} if authenticated else {}
        conn = HTTPConnection("127.0.0.1", admin, timeout=10)
        try:
            url = "/api/service/" + route + path
            if payload is None:
                conn.request(method or "GET", url, headers=headers)
            else:
                headers["Content-Type"] = "application/json"
                conn.request(method or "POST", url, json.dumps(payload), headers)
            response = conn.getresponse()
            if response.status != status:
                raise ValueError(f"unexpected {route} HTTP status {response.status}")
            result = json.loads(response.read())
            if (result["code"] == 0) != (status == 200):
                raise ValueError(f"invalid {route} envelope")
            return result.get("data")
        finally:
            conn.close()

    return get


def verify_logic_accounts(db, admin, sql):
    users = admin_reader(db, admin, "users")
    sql("""CREATE TRIGGER check_split_account AFTER INSERT OR UPDATE ON privchat_users
           FOR EACH ROW WHEN (NEW.username = 'splitprobe')
           EXECUTE FUNCTION require_message_writer()""")
    try:
        created = users("", payload={"username": "splitprobe", "display_name": "Before"})
        uid = int(created["user_id"])
        if not created["created"] or users(f"/{uid}")["display_name"] != "Before":
            raise ValueError("split account creation or lookup failed")
        users(f"/{uid}", method="PUT", payload={"display_name": "After"})
        query = "?search=splitprobe&page_size=1&status="
        page = users(query + "0")
        if (page["total"] != 1 or len(page["users"]) != 1
                or int(page["users"][0]["user_id"]) != uid
                or page["users"][0]["display_name"] != "After"
                or users(query + "0&page=2")["users"]):
            raise ValueError("split account patch or pagination failed")
        if not users(f"/{uid}", method="DELETE")["success"]:
            raise ValueError("split account disable failed")
        if (users(query + "0")["total"] or users(query + "2")["total"] != 1
                or sql(f"SELECT status FROM privchat_users WHERE user_id={uid}") != "2"):
            raise ValueError("split account status did not converge")
    finally:
        sql("DROP TRIGGER check_split_account ON privchat_users")
    print("PASS standalone Logic account lifecycle with PostgreSQL writer enforcement", flush=True)


def seed_retention(sql, *, regional):
    grant = "" if regional else "GRANT INSERT ON fixture_expired TO message_writer;"
    sql(f"""BEGIN;
        CREATE TABLE fixture_expired (actor text, app text, key text PRIMARY KEY);
        {grant}
        CREATE FUNCTION audit_retention() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            INSERT INTO fixture_expired VALUES (current_user,current_setting('application_name'),OLD.dedup_key);
            RETURN OLD;
        END $$;
        CREATE TRIGGER audit_retention AFTER DELETE ON privchat_message_dedup
            FOR EACH ROW WHEN (OLD.dedup_key LIKE '%:retention-probe')
            EXECUTE FUNCTION audit_retention();
        INSERT INTO privchat_message_dedup(dedup_key,message_id,created_at) VALUES
            ('client:old:retention-probe',-11,1),
            ('client:fresh:retention-probe',-12,now_millis()),
            ('payment:retention-probe',-13,1);
        COMMIT""")


def verify_retention(sql, *, regional):
    expected = "fixture|logic-planner" if regional else "message_writer|logic-messages"
    rows = sql("SELECT actor,app,key FROM fixture_expired")
    if rows != expected + "|client:old:retention-probe":
        stale = sql("SELECT count(*) FROM privchat_message_dedup WHERE dedup_key='client:old:retention-probe'")
        raise ValueError(f"unexpected Logic retention audit rows={len(rows.splitlines())} expired_remaining={stale}")
    if sql("""SELECT count(*) FROM privchat_message_dedup
              WHERE dedup_key IN ('client:fresh:retention-probe','payment:retention-probe')""") != "2":
        raise ValueError("retention deleted a live client key or durable business key")
    print("PASS Logic retention after writer replacement preserves live and business keys", flush=True)


def verify_stats_isolation(db, admin, sql, get):
    # Only the isolated admin_reader sees the slow policy. A table lock would
    # also block the writer and could not exercise live traffic during a scan.
    marker = "authorized-system-sender-fixture"
    bot, channel = map(int, sql(f"""SELECT sender_id,channel_id FROM privchat_messages
        WHERE content LIKE '%{marker}%' ORDER BY created_at DESC LIMIT 1""").split("|"))
    sql("""BEGIN;
        CREATE POLICY fixture_slow_stats ON privchat_messages
          USING (CASE WHEN current_user='admin_reader'
                      THEN (SELECT true FROM pg_sleep(8)) ELSE true END)
          WITH CHECK (true);
        ALTER TABLE privchat_messages ENABLE ROW LEVEL SECURITY;
        COMMIT""")
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as worker:
            slow = worker.submit(get, "", 500)
            waiting = """SELECT count(*) FROM pg_stat_activity WHERE usename='admin_reader'
                AND wait_event='PgSleep' AND query LIKE 'WITH boundary AS MATERIALIZED%'"""
            until(lambda: sql(waiting) == "1", 2)
            get("", 429)
            listing = admin_reader(db, admin, "system-messages/senders")
            assert listing("")["items"]
            send = admin_reader(db, admin, "messages/send-system")
            result = send("", payload=dict(sender_id=bot, channel_id=channel, content="during-admin-scan"))
            assert result["success"]
            message = int(result["message_id"])
            assert sql(f"SELECT count(*) FROM privchat_messages WHERE message_id={message}") == "1"
            assert sql(waiting) == "1" and not slow.done()
            slow.result(timeout=5)
            assert sql(waiting) == "0", "abandoned PostgreSQL scan still running"
    finally:
        sql("""BEGIN; ALTER TABLE privchat_messages DISABLE ROW LEVEL SECURITY;
            DROP POLICY fixture_slow_stats ON privchat_messages; COMMIT""")
    messages = admin_reader(db, admin, "messages")
    messages("", 401, False)
    assert int(messages(f"/{message}")["message_id"]) == message
    assert messages(f"?channel_id={channel}&user_id={bot}")["total"] > 0
    assert messages(f"/search?keyword=during-admin-scan&channel_id={channel}")["total"] > 0
    assert "messages" in messages(f"?channel_id={channel}&asc=true&after_message_id={message}")
    sql("REVOKE SELECT(content) ON privchat_messages FROM admin_reader")
    try:
        messages(f"/{message}", 500)
    finally:
        sql("GRANT SELECT(content) ON privchat_messages TO admin_reader")
    print("PASS stalled stats shed duplicate request and concurrent authorized send committed", flush=True)


def verify_message_stats(db, admin, sql, *, revoke=False):
    get = admin_reader(db, admin, "stats/messages")
    get("", 401, False)
    if revoke:
        verify_stats_isolation(db, admin, sql, get)
        sql("REVOKE SELECT(created_at) ON privchat_messages FROM admin_reader")
        try:
            get("", 500)
        finally:
            sql("GRANT SELECT(created_at) ON privchat_messages TO admin_reader")
    result = get("")
    expected = sql("""SELECT count(*), count(*) FILTER (WHERE day >= today),
        count(*) FILTER (WHERE day >= today - 7), count(*) FILTER (WHERE day >= today - 30)
        FROM (SELECT (to_timestamp(created_at / 1000.0) AT TIME ZONE 'UTC')::date AS day,
                     (now() AT TIME ZONE 'UTC')::date AS today FROM privchat_messages) m""")
    if result != dict(zip(("total", "today", "this_week", "this_month"), map(int, expected.split("|")))):
        raise ValueError("admin message counts diverged from committed history")
    print("PASS message counts match PostgreSQL UTC calendar windows", flush=True)


def verify_admin_join(db, admin, sql, *, remote_commit=False, remote_plan=False, pg_log=None):
    groups = admin_reader(db, admin, "groups")
    owner, peer, joined = map(int, sql("""SELECT user_id FROM privchat_users
        WHERE user_type=0 AND user_id>1 ORDER BY user_id LIMIT 3""").splitlines())
    created = groups("", payload=dict(owner_id=owner, name="join probe", member_ids=[peer]))
    channel = int(created["group_id"])
    if remote_plan or remote_commit:
        groups(f"/{channel}/members", 404, payload=dict(user_id=2**63 - 1))
        # A DB-defined system user, not a reserved built-in ID.
        system = int(sql("SELECT min(user_id) FROM privchat_users WHERE user_type=1 AND user_id>=9000000000000000000"))
        groups(f"/{channel}/members", 403, payload=dict(user_id=system))
    if remote_plan:
        sql(f"INSERT INTO fixture_join_target VALUES ({channel})")
    if remote_commit:
        # The same dedicated Logic writer must own both the join and its notice.
        sql(f"""CREATE TRIGGER require_join_writer BEFORE INSERT ON privchat_group_members
            FOR EACH ROW WHEN (NEW.group_id={channel} AND NEW.user_id={joined})
            EXECUTE FUNCTION require_message_writer();
            CREATE TRIGGER require_notice_writer BEFORE INSERT ON privchat_messages
            FOR EACH ROW WHEN (NEW.channel_id={channel}) EXECUTE FUNCTION require_message_writer()""")
        state = f"""SELECT g.member_count,c.membership_version,c.message_count,c.server_latest_message_pts,
            (SELECT current_pts FROM privchat_channel_pts WHERE channel_id=c.channel_id),
            (SELECT count(*) FROM privchat_group_members WHERE group_id=g.group_id AND user_id={joined}),
            (SELECT count(*) FROM privchat_messages WHERE channel_id=c.channel_id),
            (SELECT count(*) FROM privchat_commit_log WHERE channel_id=c.channel_id)
            FROM privchat_groups g JOIN privchat_channels c ON c.channel_id=g.group_id WHERE g.group_id={channel}"""
        before = sql(state)
        assert before and pg_log is not None
        offset = pg_log.stat().st_size
        sql("REVOKE INSERT ON privchat_message_dispatch_outbox FROM message_writer")
        try:
            groups(f"/{channel}/members", 500, payload=dict(user_id=joined))
            assert sql(state) == before
            with pg_log.open("rb") as stream:
                stream.seek(offset)
                if not any(b"logic-messages" in line and b"permission denied for table privchat_message_dispatch_outbox" in line
                           for line in stream):
                    raise ValueError("join failed without the injected Logic outbox denial")
        finally:
            sql("GRANT INSERT ON privchat_message_dispatch_outbox TO message_writer")
        print("PASS Logic admin join rolled back membership and announcement on outbox failure", flush=True)
    result = groups(f"/{channel}/members", payload=dict(user_id=joined))
    message = int(result["announcement_message_id"])
    if not result["success"] or int(result["user_id"]) != joined or message <= 0:
        raise ValueError("missing admin join confirmation")
    query = f"""SELECT count(*)=1 FROM privchat_messages m
        JOIN privchat_commit_log c ON c.channel_id=m.channel_id AND c.pts=m.pts
          AND c.server_msg_id=m.message_id
        JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=c.pts
        JOIN privchat_channels h ON h.channel_id=c.channel_id
        WHERE m.message_id={message} AND m.channel_id={channel} AND m.pts>0
          AND h.server_latest_message_pts=m.pts AND h.server_latest_message_id=m.message_id
          AND h.membership_version=o.membership_version AND m.sender_id=1
          AND m.content::jsonb->>'template'='system.member_joined'
          AND m.content::jsonb#>>'{{refs,0,target_id}}'='{joined}'
          AND ARRAY(SELECT user_id FROM privchat_message_dispatch_recipient
                    WHERE event_id=o.event_id ORDER BY user_id)
              =ARRAY(SELECT user_id FROM privchat_group_members
                     WHERE group_id={channel} AND left_at IS NULL ORDER BY user_id)
          AND EXISTS (SELECT FROM privchat_message_dispatch_recipient
                      WHERE event_id=o.event_id AND user_id={joined})"""
    if sql(query) != "t":
        raise ValueError("admin join announcement failed timeline or recipient audit")
    if remote_plan:
        evidence = sql(f"""SELECT is_called AND last_value=2 AND
            (SELECT writer FROM fixture_join_writer WHERE channel_id={channel})='logic-projector'
            FROM fixture_join_previews""")
        if evidence != "t":
            raise ValueError("expected rolled-back planner and independent projection")
        print("PASS remote join planning rolled back before Logic projection", flush=True)
    print("PASS admin join committed notice, PTS and post-join recipients", flush=True)
    return query


def notice_failure_counts(directory):
    counts = Counter()
    for name in ("msg.log", "raft-1.log", "raft-2.log", "raft-3.log"):
        stages = re.findall(rb"(?m)^system_notice_failure (sender|direct|commit)\n",
                            failure_tail(directory/name))
        counts.update(stage.decode("ascii") for stage in stages)
    return dict(counts)


def verify_notice_retry(create, sql, directory, bot, peer):
    request = dict(sender_id=bot, user_id=peer, content="sender-fixture-start",
                   dedup_key="notice-fixture", metadata={"kind": "probe"})
    try:
        create("", 400, payload=dict(request, dedup_key="bad key"))
        create("", 400, payload=dict(request, message_type="forward"))
        if sql(f"""SELECT count(*) FROM privchat_channels WHERE channel_type=0
                   AND direct_user1_id={bot} AND direct_user2_id={peer}""") != "0":
            raise ValueError("invalid notice created a Direct")
        initial = create("", payload=request)
        replay = create("", payload=request)
        if replay != initial or not initial["success"] or initial["sender_id"] != bot:
            raise ValueError("notice retry changed original receipt")
        for conflict in (dict(content="changed"), dict(metadata={}), dict(message_type="system")):
            create("", 409, payload=dict(request, **conflict))
        channel = int(initial["channel_id"])
        mid = int(initial["message_id"])
        def durable():
            return sql(f"""SELECT count(*), count(*) FILTER (WHERE m.message_id={mid}
                AND d.dedup_key='service-notice:{bot}:{peer}:notice-fixture'
                AND l.pts=m.pts AND m.content='sender-fixture-start')
                FROM privchat_messages m LEFT JOIN privchat_message_dedup d USING(message_id)
                LEFT JOIN privchat_commit_log l ON l.server_msg_id=m.message_id AND l.channel_id=m.channel_id
                WHERE m.channel_id={channel} AND m.sender_id={bot}""") == "1|1"
        until(durable)
    except Exception:
        print("system notice failure stages", notice_failure_counts(directory), flush=True)
        raise
    print("PASS system notice retry preserves one committed message and rejects conflicts", flush=True)
    return initial


def verify_system_senders(db, admin, sql, pg_log, *, stall=False, revoke=False, repair_dir=None):
    listing = admin_reader(db, admin, "system-messages/senders")
    send = admin_reader(db, admin, "messages/send-system")
    ordinary = int(sql("SELECT user_id FROM privchat_users WHERE user_type=0 AND user_id>1 ORDER BY user_id LIMIT 1"))
    channel = int(sql("SELECT min(channel_id) FROM privchat_channels WHERE channel_type=0"))
    marker = "blocked-system-sender-fixture"

    def reject(sender, status):
        send("", status, payload=dict(sender_id=sender, channel_id=channel, content=marker))

    if stall:
        # Force more than one page with mixed types and nullable profile fields.
        sql("""INSERT INTO privchat_users(user_id,username,user_type,qr_key)
               SELECT 9000000000000000000 + i,'sender_fixture_'||i,1+(i%2),'sender_'||i
               FROM generate_series(1,129) AS i""")
        sql("""INSERT INTO privchat_users(user_id,username,user_type,qr_key)
               VALUES (9000000000000000130,'sender_fixture_null',NULL,'sender_null')""")
    listing("", 401, False)
    offset = pg_log.stat().st_size
    items = listing("")["items"]
    expected = json.loads(sql("""SELECT json_agg(s ORDER BY user_type,user_id) FROM
        (SELECT user_id,username,display_name,avatar_url,user_type FROM privchat_users
         WHERE user_type IN (1,2)) s"""))
    assert items and items == expected
    reject(ordinary, 400)
    reject(2**63 - 1, 404)
    reject(2**63, 400)
    if stall:
        reject(9000000000000000130, 400)
    with pg_log.open("rb") as stream:
        stream.seek(offset)
        data = stream.read()
    prefix = rb"(?m)^logic-planner LOG:[ \t]+execute [^:\n]+: "
    if not re.search(prefix + rb"SELECT user_id,username,display_name,avatar_url,user_type FROM privchat_users", data):
        raise ValueError("missing remote sender listing")
    sender_sql = b"SELECT COALESCE(user_type,0::smallint) FROM privchat_users WHERE user_id=$1"
    if len(re.findall(prefix + re.escape(sender_sql) + rb"[ \t]*$", data)) != (3 if stall else 2):
        raise ValueError("missing remote sender checks")
    if revoke:
        missing = dict(channel_id=2**63 - 1, content=marker)
        send("", 404, payload=missing)
        sql("REVOKE SELECT(left_at) ON privchat_group_members FROM admin_reader")
        try:
            send("", 500, payload=dict(channel_id=channel, content=marker))
        finally:
            sql("GRANT SELECT(left_at) ON privchat_group_members TO admin_reader")
        send("", 404, payload=missing)
        sql("REVOKE SELECT(user_type) ON privchat_users FROM admin_reader")
        try:
            listing("", 500)
            reject(ordinary, 500)
        finally:
            sql("GRANT SELECT(user_type) ON privchat_users TO admin_reader")
        reject(ordinary, 400)
    if stall:
        # The lock is transaction-scoped and expires even if the test fails.
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as workers:
            lock = workers.submit(sql, "BEGIN; LOCK TABLE privchat_users IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep(3); ROLLBACK")
            until(lambda: sql("""SELECT EXISTS(SELECT FROM pg_locks WHERE granted AND
                relation='privchat_users'::regclass AND mode='AccessExclusiveLock')""") == "t", 2)
            attempt = workers.submit(reject, ordinary, 500)
            until(lambda: sql("""SELECT EXISTS(SELECT FROM pg_stat_activity WHERE application_name='logic-planner'
                AND wait_event_type='Lock' AND query LIKE 'SELECT COALESCE(user_type,0::smallint) FROM privchat_users%')""") == "t", 2)
            attempt.result(timeout=2)
            lock.result(timeout=5)
        reject(ordinary, 400)
        # A plain SELECT still sees the committed Bot while its demotion is
        # uncommitted. Only the admission lock can reject the concurrent send.
        bot = 9000000000000000001
        # Use a real bot-owned Direct. A channel belonging to two other
        # accounts would fail membership even without a concurrent demotion.
        peer = 9000000000000000200
        sql(f"""INSERT INTO privchat_users(user_id,username,user_type,qr_key,privacy_settings)
                VALUES({peer},'sender_test_peer',0,'sender_peer',
                       jsonb_build_object('allow_receive_message_from_non_friend',true))""")
        create = admin_reader(db, admin, "system-messages/send-to-user")
        original = verify_notice_retry(create, sql, pg_log.parent, bot, peer)
        channel = int(original["channel_id"])
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as workers:
            change = workers.submit(sql, f"""BEGIN; SET LOCAL application_name='fixture-demotion';
                UPDATE privchat_users SET user_type=0 WHERE user_id={bot};
                SELECT pg_sleep(4); ROLLBACK""")
            until(lambda: sql("""SELECT EXISTS(SELECT FROM pg_stat_activity WHERE
                application_name='fixture-demotion' AND wait_event='PgSleep')""") == "t", 2)
            reject(bot, 500)
            assert not change.done(), "admission must fail before demotion ends"
            change.result(timeout=6)
        allowed = "authorized-system-sender-fixture"
        result = send("", payload=dict(sender_id=bot, channel_id=channel, content=allowed))
        assert result["success"]
        until(lambda: sql(f"""SELECT count(*) FROM privchat_messages WHERE
            message_id={int(result['message_id'])} AND sender_id={bot} AND channel_id={channel}""") == "1")
        print("remote system sender demotion fenced", flush=True)
        if repair_dir is not None:
            # Simulate a legacy missing user row after promotion. A normal
            # send may also upsert views, so require the repair on every voter.
            removed = sql(f"""WITH removed AS (DELETE FROM privchat_user_channels
                WHERE channel_id={channel} AND user_id={peer} RETURNING sync_version)
                SELECT sync_version FROM removed""")
            assert int(removed) > 0
            reopened = create("", payload=dict(sender_id=bot, user_id=peer, content="repair-direct"))
            assert reopened["success"] and int(reopened["channel_id"]) == channel
            def verified():
                copies = []
                for voter in (1, 2, 3):
                    commands = []
                    for wal in (repair_dir/f"node-{voter}").rglob("raft.wal"):
                        for _, data in Journal(wal).applied_rows():
                            if b'"RepairDirect":' in data and f'"channel":{channel},'.encode() in data:
                                commands.append(data)
                    if len(commands) != 1:
                        return False
                    copies.append(commands[0])
                return len(set(copies)) == 1
            until(verified, 12)
            assert sql(f"""SELECT count(*) FROM privchat_user_channels WHERE channel_id={channel}
                AND user_id IN ({bot},{peer}) AND sync_version>0""") == "2"
            print("remote direct repair replicated", flush=True)
            # Reopen the repaired pair concurrently using an already committed
            # claim. A hot reopen must never invoke the sequence-allocating plan.
            retry = dict(sender_id=bot, user_id=peer, content="sender-fixture-start",
                         dedup_key="notice-fixture", metadata={"kind": "probe"})
            # ACK and the repair command on all voters do not establish
            # projection of the subsequent notice. Fence the baseline on
            # that exact message and PTS before measuring duplicate sends.
            repair_id = int(reopened["message_id"])
            projected = f"""SELECT EXISTS(SELECT FROM privchat_channels c
                JOIN privchat_messages m ON m.channel_id=c.channel_id
                    AND m.message_id=c.server_latest_message_id
                    AND m.pts=c.server_latest_message_pts
                JOIN privchat_commit_log l ON l.channel_id=c.channel_id
                    AND l.server_msg_id=m.message_id AND l.pts=m.pts
                WHERE c.channel_id={channel} AND m.message_id={repair_id}
                    AND m.sender_id={bot} AND c.message_count=3)"""
            until(lambda: sql(projected) == "t", 12)
            position = f"""SELECT message_count,server_latest_message_pts,server_latest_message_id
                FROM privchat_channels WHERE channel_id={channel}"""
            before = sql(position)
            offset = pg_log.stat().st_size
            with concurrent.futures.ThreadPoolExecutor(max_workers=4) as workers:
                receipts = list(workers.map(lambda _: create("", payload=retry), range(4)))
            for index, receipt in enumerate(receipts):
                if receipt != original:
                    raise ValueError(f"concurrent Direct reopen {index} changed original receipt")
            after = sql(position)
            if after != before:
                raise ValueError(f"concurrent Direct reopen changed count|PTS|head: {before} -> {after}")
            with pg_log.open("rb") as stream:
                stream.seek(offset)
                trace = stream.read()
            hits = re.findall(rb"(?m)^logic-planner LOG:[ \t]+execute [^:\n]+: SELECT /\* ready direct \*/", trace)
            if len(hits) != 4 or b"CASE WHEN l.user_id IS NULL THEN nextval" in trace:
                raise ValueError(f"expected four read-only Direct reopens, got {len(hits)}")
            print("PASS four concurrent Direct reopens preserved receipt and PTS", flush=True)
        if revoke:
            assistant = peer + 1
            sql(f"""INSERT INTO privchat_users(user_id,username,user_type,qr_key)
                    VALUES({assistant},'sender_assistant',3,'sender_asst_qr')""")
            ensure = admin_reader(db, admin, "direct-channels/ensure")
            direct = ensure("", payload=dict(owner_user_id=peer, assistant_uid=assistant))
            delegated = admin_reader(db, admin, "messages/send")
            payload = dict(sender_id=assistant, channel_id=int(direct["channel_id"]),
                           content="delegated-notice-fixture",
                           dedup_key=f"service-notice:1:{peer}:workspace:fixture")
            sql("REVOKE SELECT(create_source_id) ON privchat_channels FROM admin_reader")
            try:
                delegated("", 500, payload=payload)
            finally:
                sql("GRANT SELECT(create_source_id) ON privchat_channels TO admin_reader")
            count = f"SELECT count(*) FROM privchat_message_dedup WHERE dedup_key='{payload['dedup_key']}'"
            assert sql(count) == "0"
            # Fail after the PTS and message writes. A local retry by Msg
            # would succeed as fixture owner, and must fail this scenario.
            channel = int(direct["channel_id"])
            state = f"""SELECT message_count,server_latest_message_pts,
                      (SELECT current_pts FROM privchat_channel_pts WHERE channel_id={channel}),
                      (SELECT count(*) FROM privchat_messages WHERE channel_id={channel}),
                      (SELECT count(*) FROM privchat_commit_log WHERE channel_id={channel})
                      FROM privchat_channels WHERE channel_id={channel}"""
            before = sql(state)
            assert before
            sql("REVOKE INSERT ON privchat_message_dispatch_outbox FROM message_writer")
            try:
                delegated("", 500, payload=payload)
                assert sql(count) == "0" and sql(state) == before
            finally:
                sql("GRANT INSERT ON privchat_message_dispatch_outbox TO message_writer")
            print("PASS Logic outbox failure rolled back message and PTS", flush=True)
            badges = f"""SELECT COALESCE(sum(unread_count),0) FROM privchat_user_channels
                WHERE channel_id={channel} AND user_id={peer}"""
            baseline = int(sql(badges))
            sql("REVOKE UPDATE(unread_count) ON privchat_user_channels FROM message_writer")
            try:
                delegated("", 500, payload=payload)
                assert sql(count) == "0" and sql(state) == before and int(sql(badges)) == baseline
            finally:
                sql("GRANT UPDATE(unread_count) ON privchat_user_channels TO message_writer")
            print("PASS Logic badge failure rolled back message, dedup and PTS", flush=True)
            # Verify the actual remote write, including the dispatch CTE,
            # uses the message budget, not the directory fence timeout.
            sql(f"""CREATE FUNCTION verify_dispatch_budget() RETURNS trigger LANGUAGE plpgsql AS $$
                    BEGIN
                        IF current_user <> 'message_writer'
                           OR current_setting('lock_timeout')::interval <> interval '1 second' THEN
                            RAISE EXCEPTION 'wrong dispatch writer or lock budget';
                        END IF;
                        RETURN NEW;
                    END $$;
                    CREATE TRIGGER verify_dispatch_budget BEFORE INSERT ON privchat_message_dispatch_outbox
                    FOR EACH ROW WHEN (NEW.channel_id={channel}) EXECUTE FUNCTION verify_dispatch_budget()""")
            first = delegated("", payload=payload)
            retry = delegated("", payload=payload)
            assert first["message_id"] == retry["message_id"] and sql(count) == "1"
            assert int(sql(badges)) == baseline + 1
            print("PASS delegated assistant send uses Logic and deduplicates after recovery", flush=True)
    assert sql(f"SELECT count(*) FROM privchat_messages WHERE content::text LIKE '%{marker}%'") == "0"


def verify_direct_lookup(db, admin, sql, pg_log, *, revoke=False):
    get = admin_reader(db, admin, "direct-channels/lookup")
    pair = sql("""SELECT channel_id,direct_user1_id,direct_user2_id FROM privchat_channels
                  WHERE channel_type=0 AND direct_user1_id<>direct_user2_id
                  ORDER BY channel_id LIMIT 1""")
    channel, left, right = map(int, pair.split("|"))

    def lookup(a, b, status=200, auth=True):
        return get(f"?user_a={a}&user_b={b}", status, auth)

    lookup(left, right, 401, False)
    lookup(left, left, 400)
    lookup(left, 2**63, 400)
    offset = pg_log.stat().st_size
    for a, b in [(left, right), (right, left)]:
        assert lookup(a, b) == dict(channel_id=channel, user_a=a, user_b=b)
    lookup(left, 2**63 - 1, 404)
    with pg_log.open("rb") as stream:
        stream.seek(offset)
        queries = re.findall(rb"(?m)^logic-planner LOG:[ \t]+execute [^:\n]+: SELECT channel_id FROM privchat_channels WHERE channel_type=0[ \t]*$", stream.read())
    if len(queries) != 3:
        raise ValueError("expected three direct lookups on Logic planner")
    if revoke:
        sql("REVOKE SELECT(channel_id) ON privchat_channels FROM admin_reader")
        try:
            lookup(left, right, 500)
        finally:
            sql("GRANT SELECT(channel_id) ON privchat_channels TO admin_reader")
        assert lookup(left, right)["channel_id"] == channel


def verify_owner_devices(db, admin, sql, subject, pg_log, *, revoke=False):
    owner = admin_reader(db, admin, f"users/{subject}/devices")
    listing = admin_reader(db, admin, "devices")
    query = f"?user_id={subject}"
    owner("", 401, False)
    listing(query, 401, False)
    expected = sql(f"SELECT device_id FROM privchat_devices WHERE user_id={subject} ORDER BY device_id").splitlines()
    if not expected:
        raise ValueError("no devices for admin fixture")
    offset = pg_log.stat().st_size
    data = owner("")
    assert data["user_id"] == subject
    for page in (data, listing(query)):
        assert page["total"] == len(expected)
        assert sorted(row["device_id"] for row in page["devices"]) == expected
    fleet = sql("""SELECT device_id FROM privchat_devices
                   ORDER BY last_active_at DESC NULLS LAST,created_at DESC,user_id,device_id""").splitlines()
    listing("", 401, False)
    first = listing("?page=0&page_size=0")
    assert first["page"] == first["page_size"] == 1 and first["total"] == len(fleet)
    assert [row["device_id"] for row in first["devices"]] == fleet[:1]
    empty = listing("?page=4294967295&page_size=100")
    assert empty["devices"] == [] and empty["total"] == len(fleet)
    path = "/" + expected[0]
    listing(path, 401, False)
    assert listing(path)["device_id"] == expected[0]
    listing("/d5a874df-04a0-49d1-b02c-c97ea906ac19", 404)
    role = b"logic-channels" if revoke else b"logic-planner"
    with pg_log.open("rb") as log:
        log.seek(offset)
        queries = log.read()
    for tag in (b"owner device list", b"admin device page", b"admin device count", b"admin device detail"):
        pattern = rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* " + tag + rb" \*/"
        readers = re.findall(pattern, queries)
        if len(readers) < 2 or set(readers) != {role}:
            raise ValueError(f"admin device reads outside Logic or missing for {tag!r}")
    if revoke:
        sql("REVOKE SELECT(last_ip) ON privchat_devices FROM channel_writer")
        try:
            owner("", 500)
            listing(query, 500)
            listing("", 500)
            listing(path, 500)
        finally:
            sql("GRANT SELECT(last_ip) ON privchat_devices TO channel_writer")
        assert owner("")["total"] == len(expected)
        assert listing("")["total"] == len(fleet)
        assert listing(path)["device_id"] == expected[0]


def verify_login_history(db, admin, sql, subject, pg_log, *, revoke=False):
    from directory_fixture import verify_history_session

    get = admin_reader(db, admin, "login-logs")
    query = f"?user_id={subject}&page_size=1"
    get(query, 401, False)
    offset = pg_log.stat().st_size
    data = get(query)
    assert data["page"] == 1 and data["page_size"] == 1 and len(data["logs"]) == 1
    item = data["logs"][0]
    assert set(item) == {"log_id", "user_id", "device_id", "device_type", "device_name",
                         "ip_address", "status", "risk_score", "is_new_device",
                         "is_new_location", "created_at"}
    assert item["user_id"] == subject
    expected = sql(f"""SELECT count(*) OVER (),log_id FROM privchat_login_logs
                             WHERE user_id={subject} ORDER BY created_at DESC,log_id DESC LIMIT 1""")
    assert expected == f'{data["total"]}|{item["log_id"]}'
    path = "/" + str(item["log_id"])
    get(path, 401, False)
    detail = get(path)
    assert detail["token_jti"] and all(detail[k] == v for k, v in item.items())
    verify_history_session(pg_log, offset)
    if revoke:
        sql("REVOKE SELECT ON privchat_login_logs FROM history_reader")
        try:
            get(query, 500)
            get(path, 500)
        finally:
            sql("GRANT SELECT ON privchat_login_logs TO history_reader")
        assert get(query) == data
        assert get(path) == detail
    get("/-1", 404)
    get("?page=0", 400)
    get("?page=9223372036854775807&page_size=100", 400)


class Acceptance:
    def __init__(self, tmp, db, args, sdk, env, children, targets, hits,
                 start, start_msg, port, up, balance, promote=None, standby=None, blackout=None, uploads=None, replace_logic=None, admin=None, preference_probe=None, routed_recovery=None):
        self.routed_recovery = routed_recovery
        self.preference_probe = preference_probe
        self.admin = admin
        self.uploads = uploads
        self.replace_logic = replace_logic
        self.blackout = blackout
        self.standby = standby
        self.promote = promote
        self.tmp, self.db, self.args, self.sdk, self.env = tmp, db, args, sdk, env
        self.children, self.targets, self.hits = children, targets, hits
        self.start, self.start_msg, self.port, self.up, self.balance = start, start_msg, port, up, balance

    def sql(self, query):
        return subprocess.check_output(
            ["psql", "-XAt", "-v", "ON_ERROR_STOP=1", self.db["DATABASE_URL"], "-c", query],
            env=self.env, cwd=self.tmp, timeout=10, text=True).strip()

    def run(self):
        capacity_error = None
        print(self.args.mode, self.args.acceptance, "clients_per_listener=32",
              "gate_permits=2048/2048 heartbeat_s=10 lease_s=30", flush=True)
        if self.args.acceptance == "interrupt":
            try:
                self.interrupt()
            except Exception:
                if self.args.raft:
                    self.report_pending_read_failure()
                raise
        elif self.args.acceptance in ("burst","migrate"):
            try:
                capacity_error = self.burst()
            except Exception:
                if self.args.raft:
                    # Report only counters, never original records or account fields.
                    for path in sorted(self.tmp.glob("raft-*.log")):
                        log=path.read_bytes()
                        indexes=re.findall(rb"raft node=\d+ group=\d+ term=\d+ committed=\d+ applied=\d+ persisted=\d+ checkpoint=\d+",log)
                        print(path.name, "positions", [x.decode() for x in indexes[-4:]],
                              "projection failures",log.count(b"projection failed"),
                              "leadership losses",log.count(b"retiring regional writer"),flush=True)
                    try:
                        print("projection cursors",self.sql("SELECT slot,term,persisted FROM privchat_raft_cursor ORDER BY slot"),flush=True)
                    except subprocess.SubprocessError:
                        print("projection cursor read unavailable",flush=True)
                raise
        elif self.args.acceptance == "stall":
            self.saturate(stall=True)
            elapsed = self.workload(1)
            print("post-stall workload_s", elapsed)
            assert elapsed < 45
        elif self.args.acceptance == "load":
            self.load()
        else:
            self.crash()
        self.drained()
        assert all(c.poll() is None for c in self.children)
        if self.args.mode == "multi":
            if self.args.transport == "quic":
                assert self.args.raft and self.args.acceptance == "interrupt"
                assert not self.hits and int(self.env["PRIVCHAT_QUIC_PORT"]) == self.targets[0]
            else:
                assert len(set(self.hits)) == 2
        return capacity_error

    def drained(self):
        logs = [self.tmp/("mono.log" if self.args.mode == "monolith" else "msg.log")]
        if self.args.mode == "multi":
            logs += [self.tmp/"gate-1.log"]
            if self.args.acceptance != "gate":
                logs += [self.tmp/"gate-0.log"]
        if self.args.raft:
            logs[0] = self.tmp/f"raft-{self.args.leader}.log"
        offsets = {p: p.stat().st_size for p in logs}
        def idle():
            for path in logs:
                with path.open("rb") as f:
                    f.seek(offsets[path])
                    lines = re.findall(rb"drain [^\n]+", f.read())
                if len(lines) < 2 or any(re.findall(rb"=(\d+)", l) != [b"0"]*3 for l in lines[-2:]):
                    return False
            return True
        try:
            until(idle, 20)
        except TimeoutError:
            for path in logs:
                print(path.name, re.findall(rb"drain [^\n]+", path.read_bytes())[-3:])
            raise
        print("two consecutive idle samples on", len(logs), "processes", flush=True)

    def preference_snapshot(self, user, channel):
        # Only the five effective RPCs should survive. Compare the log indexes,
        # timestamps and versions as well as the flags on the promoted writer.
        def commands():
            copies = []
            for voter in (1, 2, 3):
                root = self.tmp/f"node-{voter}"
                records = []
                for path in root.rglob("raft.wal"):
                    for index, raw in Journal(path).applied_rows():
                        data = fields(raw).get(4, b"")
                        if not data.startswith(b'{"Preference":'):
                            continue
                        change = json.loads(data)["Preference"]
                        if (change["user"], change["channel"]) != (user, channel):
                            continue
                        slot = channel_partition(channel) % self.args.raft_groups
                        expected = root/f"group-{slot}" if slot else root
                        assert path.parent == expected, "preference routed to wrong group"
                        records.append((index, change["op"], change["at"], change["version"]))
                if len(records) < 5:
                    return None
                assert [row[1] for row in records] == [4, 6, 2, 1, 2], "duplicate or missing preference"
                assert all(a[0] < b[0] and 0 < a[3] < b[3] for a, b in zip(records, records[1:]))
                copies.append(records)
            assert copies[0] == copies[1] == copies[2], "preference log divergence"
            return copies[0]

        entries = until(commands, 12)
        row = self.sql(f"""SELECT is_pinned,is_muted,is_hidden,updated_at,sync_version
            FROM privchat_user_channels WHERE user_id={user} AND channel_id={channel}""")
        assert row == f"t|t|t|{entries[-1][2]}|{entries[-1][3]}", "preference projection mismatch"
        return entries

    def write_preferences(self, peer):
        from directory_fixture import verify_preference_session, verify_channel_sync_session
        log = self.tmp/"postgres.log"
        offset = log.stat().st_size
        result = subprocess.run([self.preference_probe, str(self.targets[0]),
                                 self.env["PRIVCHAT_SPKI_PINS"], str(peer)],
                                cwd=self.tmp, env=self.env, text=True, timeout=35,
                                stdout=subprocess.PIPE, check=True)
        match = re.fullmatch(r"preferences ([1-9][0-9]*) ([1-9][0-9]*)", result.stdout.strip())
        if not match:
            raise ValueError("missing preference probe result")
        verify_preference_session(log, offset)
        verify_channel_sync_session(log, offset)
        print("remote channel entity sync verified", flush=True)
        user, channel = map(int, match.groups())
        return user, channel, self.preference_snapshot(user, channel)

    def crash(self):
        d = self.tmp
        paused = self.args.raft and self.args.acceptance == "crash"
        if paused and self.args.remote_projection:
            seed_retention(self.sql, regional=True)
        if paused:
            self.sql("""CREATE SEQUENCE fault_once;
                CREATE FUNCTION pause_projection() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    IF NEW.content->>'content' LIKE 'restart-ack-%' AND nextval('fault_once')=1 THEN
                        PERFORM pg_sleep(30);
                        RAISE EXCEPTION 'discard first projection transaction';
                    END IF;
                    RETURN NEW;
                END $$;
                CREATE TRIGGER pause_projection BEFORE INSERT ON privchat_commit_log
                FOR EACH ROW EXECUTE FUNCTION pause_projection()""")
        if self.args.remote_projection:
            from directory_fixture import NoticeHandoff
            notice = NoticeHandoff(self.sql, d)
            self.sql("""CREATE FUNCTION hold_login_notice() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    IF current_setting('application_name') <> 'logic-projector' THEN
                        RAISE EXCEPTION 'login notification bypassed projection';
                    END IF;
                    IF TG_OP='DELETE' THEN RETURN OLD; END IF;
                    NEW.due_at = now_millis()+600000;
                    RETURN NEW;
                END $$;
                CREATE TRIGGER hold_login_notice BEFORE INSERT OR DELETE ON privchat_login_notices
                  FOR EACH ROW EXECUTE FUNCTION hold_login_notice();
                CREATE FUNCTION require_login_claim() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    IF NEW.due_at>now_millis() AND current_setting('application_name') <> 'logic-planner' THEN
                        RAISE EXCEPTION 'login claim bypassed Logic';
                    END IF;
                    RETURN NEW;
                END $$;
                CREATE TRIGGER require_login_claim BEFORE UPDATE ON privchat_login_notices
                  FOR EACH ROW EXECUTE FUNCTION require_login_claim()""")
            until(self.uploads.ready, 20)
            self.uploads.advance(0)
            self.replace_logic()
            privacy_offset = (d/"postgres.log").stat().st_size
            (d/"probe-privacy").touch()
        proxy = self.port()
        # The Release profile adds a directory below target. Locate the
        # fixture by repository instead of assuming a binary path depth.
        script = Path(__file__).resolve().parents[2] / "privchat-sdk/scripts/restart-fault-proxy.py"
        assert script.is_file(), script
        self.start("proxy.log", ["python3", script, d, str(proxy), str(self.targets[0])], {})
        until(lambda: (d/"proxy-ready").exists())
        driver = self.start("driver.log", [self.sdk], {
            **self.env, "PRIVCHAT_RESTART_FAULT_DIR": str(d),
            "PRIVCHAT_FAULT_PROXY_PORT": str(proxy)})
        def marker(name):
            if driver.poll() not in (0, None):
                raise RuntimeError(crash_progress(d))
            return (d/name).exists()
        def wait_recovery(name, seconds):
            try:
                until(lambda: marker(name), seconds)
            except TimeoutError as error:
                report_sdk_recovery(d)
                report_lookup_failures(d, "crash")
                raise TimeoutError(f"waiting for {name}, {crash_progress(d)}") from error
        if self.args.remote_projection:
            until(lambda: marker("notice-message"), 60)
            from directory_fixture import verify_privacy_session, verify_login_session, LOGIN_VERIFIED
            verify_privacy_session(d/"postgres.log", privacy_offset)
            subject = int((d/"privacy-applied").read_text())
            assert subject > 0
            verify_login_session(d/"postgres.log", privacy_offset)
            def login_rows():
                # New tokens may be issued on reconnect. Retain every original
                # record, excluding the three mutable notification columns.
                unique = self.sql(f"""SELECT count(*) > 0 AND count(*)=count(DISTINCT token_jti)
                                   FROM privchat_login_logs WHERE user_id={subject}""")
                if unique != "t":
                    raise ValueError("missing or duplicated login audit")
                rows = self.sql(f"""SELECT log_id,md5((to_jsonb(l)-'notification_sent'
                                    -'notification_method'-'notification_sent_at')::text)
                                    FROM privchat_login_logs l WHERE user_id={subject}""")
                if not rows:
                    raise ValueError("empty login audit")
                return set(rows.splitlines())
            initial_logins = login_rows()
            print(LOGIN_VERIFIED, flush=True)
            verify_owner_devices(self.db, self.admin, self.sql, subject, d/"postgres.log")
            verify_login_history(self.db, self.admin, self.sql, subject, d/"postgres.log")
            verify_direct_lookup(self.db, self.admin, self.sql, d/"postgres.log")
            verify_system_senders(self.db, self.admin, self.sql, d/"postgres.log", stall=False)
            print("remote system senders verified", flush=True)
            print("remote direct lookup verified", flush=True)
            print("remote login history verified", flush=True)
            pref_user, pref_channel, pref_before = self.write_preferences(subject)
            print("remote preferences replicated", flush=True)
            pending_login = int(self.sql(f"""SELECT n.log_id FROM privchat_login_notices n
                JOIN privchat_login_logs l USING(log_id) WHERE l.user_id={subject}
                AND l.is_new_device AND NOT l.notification_sent ORDER BY n.log_id LIMIT 1"""))
            print("remote login notice pending before crash", flush=True)
            privacy_sql = f"""SELECT privacy_settings->>'allow_receive_message_from_non_friend'
                              FROM privchat_users WHERE user_id={subject}"""
            assert self.sql(privacy_sql) == "false"
            def privacy_quorum():
                matches = set()
                for path in d.glob("node-*/**/raft.wal"):
                    for _, data in Journal(path).applied_rows():
                        if (b'"allow_receive_message_from_non_friend":false' in data
                                and f'"Account":{{"user":{subject},'.encode() in data):
                            matches.add(path.relative_to(d).parts[0])
                            break
                return len(matches) >= 2
            until(privacy_quorum, 10)
            print("remote privacy plan applied", flush=True)
            until(notice.held, 15)
            position_offset = (d/"postgres.log").stat().st_size
            print("remote notice held", flush=True)
            (d/"notice-held").touch()
        until(lambda: marker("local-row"), 60)
        tag = json.loads((d/"fixture").read_text())["tag"]
        assert re.fullmatch("restart-ack-[0-9]+-[0-9]+", tag)
        query = f"""SELECT c.server_msg_id,c.pts FROM privchat_commit_log c
            JOIN privchat_messages m ON m.message_id=c.server_msg_id AND m.pts=c.pts
            JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=c.pts
            WHERE c.content->>'content'='{tag}'"""
        def committed():
            row = until(lambda: self.sql(query))
            assert re.fullmatch(r"\d+\|\d+", row), row
            mid, pts = row.split("|")
            (d/"committed-pts").write_text(pts)
            return mid, row
        until(lambda: marker("dropped-downstream"))
        if paused:
            def applied():
                count = 0
                for path in d.glob("node-*/**/raft.wal"):
                    count += sum(tag.encode() in data for _,data in Journal(path).applied_rows())
                return count >= 2
            until(applied)
            until(lambda: self.sql("SELECT is_called FROM fault_once") == "t")
            assert not self.sql(query)
        else:
            mid, result = committed()
        (d/"commit-confirmed").touch()
        until(lambda: marker("restart-server"))
        # Sequential observations by the harness, including polling and SQL.
        # The SDK and server can make progress concurrently within each span.
        start = previous = time.monotonic()

        def checkpoint(stage):
            nonlocal previous
            now = time.monotonic()
            print("crash_span", stage, "duration_ms", round((now-previous)*1000, 3),
                  "total_ms", round((now-start)*1000, 3), flush=True)
            previous = now
            return now
        gate_loss = self.args.acceptance == "gate"
        victim = self.children[1 if gate_loss else 0]
        if paused:
            assert not self.sql(query)
            if self.args.remote_projection:
                from directory_fixture import verify_position_session, verify_direct_policy_session
                verify_direct_policy_session(d/"postgres.log", b"logic-planner")
                from directory_fixture import verify_presence_session
                verify_presence_session(d/"postgres.log", b"logic-planner")
                from directory_fixture import verify_device_session_reader, verify_device_writer
                verify_device_session_reader(d/"postgres.log", b"logic-planner")
                verify_device_writer(d/"postgres.log", b"logic-planner")
                verify_position_session(d/"postgres.log", position_offset)
                print("remote timeline position verified", flush=True)
            print("quorum applied, PostgreSQL projection pending",flush=True)
        if self.args.remote_projection and self.promote:
            from directory_fixture import PromotionAudit
            promotion = PromotionAudit(self.sql, notice, tag, msg_issuer=self.routed_recovery is not None)
        checkpoint("pre_kill_checks")
        victim.kill()
        assert victim.wait(timeout=8) == -signal.SIGKILL
        checkpoint("kill")
        if self.args.remote_projection and self.promote:
            self.promote(promotion.check)
            self.uploads.attempt_offset = promotion.grants - 3
            checkpoint("pg_promotion_checks")
        elif paused:
            self.sql("SELECT pg_cancel_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND wait_event='PgSleep' AND pid<>pg_backend_pid()")
        if self.args.remote_projection:
            self.uploads.advance(1)
            checkpoint("file_progress")
        if gate_loss:
            assert set(self.hits) == set(self.targets)
            self.targets.pop(0)
            self.children.remove(victim)
        else:
            self.children[0] = self.start_msg()
            checkpoint("start_msg")
            if self.routed_recovery:
                until(lambda: self.routed_recovery(False))
            elif self.args.mode == "multi":
                for i in range(2):
                    until(lambda: (d/f"gate-{i}.log").read_text().count("registered at") >= 2)
            else:
                until(lambda: self.up(self.targets[0]))
            checkpoint("ingress_ready")
        if paused:
            mid, result = committed()
            assert int(self.sql("SELECT last_value FROM fault_once")) == (promotion.faults + 1 if self.promote else 2)
            unread = self.sql(f"""SELECT u.unread_count FROM privchat_messages m
                JOIN privchat_user_channels u USING(channel_id)
                WHERE m.message_id={mid} AND u.user_id<>m.sender_id""")
            print("replayed unread", unread,flush=True)
            assert int(unread) >= 1
            checkpoint("projection_checks")
        previous_hits = len(self.hits)
        if self.args.remote_projection:
            self.uploads.advance(2)
            checkpoint("file_download_checks")
            planner_log = d/("standby.log" if self.promote else "postgres.log")
            planner_offset = planner_log.stat().st_size
            (d/"verify-recovered-history").touch()
        (d/"ready.tmp").write_text(mid)
        (d/"ready.tmp").rename(d/"server-restarted")
        checkpoint("release_sdk")
        print("ready_s", round(time.monotonic()-start, 3), flush=True)
        if self.args.remote_projection:
            wait_recovery("cross-gate-retry", 60)
            checkpoint("sdk_retry_and_history")
            from directory_fixture import CLAIM_VERIFIED, HEADS_VERIFIED, verify_claim_session, verify_heads_session
            verify_claim_session(planner_log, planner_offset)
            print(CLAIM_VERIFIED, flush=True)
            verify_heads_session(planner_log, planner_offset)
            print(HEADS_VERIFIED, flush=True)
            from directory_fixture import HISTORY_VERIFIED, verify_history_queries
            if (d/"verified-recovered-history").read_text().strip() != (d/"cross-gate-retry").read_text().strip():
                raise ValueError("recovered SDK history does not match retry")
            verify_history_queries(planner_log, planner_offset, b"logic-planner")
            print(HISTORY_VERIFIED, flush=True)
            notice.release()
            checkpoint("audit_and_release_notice")
            wait_recovery("notice-received", 20)
            checkpoint("notice_received")
            until(lambda: notice.completed(self.args.leader), 5)
            checkpoint("notice_persisted")
            print("remote notice delivered by", self.args.leader, flush=True)
        wait_recovery("sender-recovered", 80)
        checkpoint("sender_finished")
        print("sender_s", round(time.monotonic()-start, 3), flush=True)
        wait_recovery("passed", 45)
        checkpoint("read_verified")
        print("read_s", round(time.monotonic()-start, 3), flush=True)
        assert driver.wait(timeout=30) == 0
        if gate_loss:
            assert set(self.hits[previous_hits:]) == set(self.targets)
        assert (d/"passed").read_text() == mid and self.sql(query) == result
        assert self.sql(f"SELECT count(*) FROM privchat_commit_log WHERE content->>'content'='{tag}'") == "1"
        elapsed = checkpoint("final_checks")-start
        report_sdk_recovery(d)
        if paused:
            assert (d/"recovery-gate").read_text() == str(self.targets[1])
            assert (d/"cross-gate-retry").read_text().strip() == result
        if self.args.remote_projection:
            from directory_fixture import verify_receipt_session
            verify_receipt_session(planner_log, planner_offset)
            print("remote receipt session verified", flush=True)
            assert (d/"privacy-recovered").read_text() == str(subject)
            assert self.sql(privacy_sql) == "false"
            if not initial_logins <= login_rows():
                raise ValueError("login audit changed during failover")
            print("remote login audit preserved", flush=True)
            assert self.preference_snapshot(pref_user, pref_channel) == pref_before
            print("remote preferences recovered", flush=True)
            verify_owner_devices(self.db, self.admin, self.sql, subject, planner_log)
            verify_login_history(self.db, self.admin, self.sql, subject, planner_log)
            verify_direct_lookup(self.db, self.admin, self.sql, planner_log)
            verify_system_senders(self.db, self.admin, self.sql, planner_log, stall=True, repair_dir=d)
            print("remote system senders recovered", flush=True)
            print("remote direct lookup recovered", flush=True)
            print("remote login history recovered", flush=True)
            assert self.sql(f"SELECT count(*) FROM privchat_login_notices WHERE log_id={pending_login}") == "1"
            claim_offset = planner_log.stat().st_size
            self.sql("UPDATE privchat_login_notices SET due_at=now_millis()")

            def login_notices_complete():
                check_notice_workers(d)
                return self.sql(f"""SELECT count(*) FROM privchat_login_logs l
                    JOIN privchat_message_dedup d ON d.dedup_key='service-notice:login:'||l.log_id
                    JOIN privchat_messages m ON m.message_id=d.message_id
                    WHERE l.log_id={pending_login} AND l.notification_sent AND l.notification_method='system'
                    AND NOT EXISTS (SELECT 1 FROM privchat_login_notices)""") == "1"

            try:
                until(login_notices_complete, 45)
            except TimeoutError:
                # Log counts only, never device metadata or message bodies.
                state = self.sql(f"""SELECT count(*),
                    count(*) FILTER (WHERE n.due_at<=now_millis()),
                    count(*) FILTER (WHERE n.log_id={pending_login}),
                    count(d.message_id),count(m.message_id),
                    count(*) FILTER (WHERE l.notification_sent)
                    FROM privchat_login_notices n
                    JOIN privchat_login_logs l USING(log_id)
                    LEFT JOIN privchat_message_dedup d ON d.dedup_key='service-notice:login:'||l.log_id
                    LEFT JOIN privchat_messages m ON m.message_id=d.message_id""")
                print("login notice timeout pending|due|target|dedup|persisted|sent", state, flush=True)
                with planner_log.open("rb") as log:
                    log.seek(max(claim_offset, log.seek(0, 2) - 1048576))
                    trace = log.read(1048576)
                stages = {
                    "claim": b"UPDATE public.privchat_login_notices n SET due_at",
                    "create": b"INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id",
                    "read": b"SELECT channel_id,direct_user1_id,direct_user2_id,last_message_id",
                    "sender": b"SELECT COALESCE(user_type,0::smallint) FROM privchat_users WHERE user_id=$1",
                    "dedup": b"INSERT INTO privchat_message_dedup",
                }
                print("login notice SQL tail occurrences",
                      {name: trace.count(query) for name, query in stages.items()}, flush=True)
                for voter in sorted(d.glob("raft-*.log")):
                    data = failure_tail(voter)
                    print(voter.name, "notice queue unavailable", data.count(b"login notice queue unavailable"),
                          "pending retry", data.count(b"login notice pending retry"), flush=True)
                raise
            check_notice_workers(d)
            print("remote login notice committed after crash", flush=True)
            print("remote privacy recovered", flush=True)
        print("lost ACK, SIGKILL, recovered same ID, one commit, read reconciled", round(elapsed, 3))
        assert elapsed < 60

    def workload(self, n):
        start = time.monotonic()
        run = subprocess.run([self.sdk], cwd=self.tmp, env=self.env,
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                             timeout=65, text=True)
        elapsed = time.monotonic()-start
        if run.returncode or not {"total phases : 5", "passed       : 5", "failed       : 0"}.issubset(run.stdout.splitlines()):
            raise RuntimeError(f"worker {n}: {run.stdout[-800:]}")
        return round(elapsed, 3)

    def saturate(self, stall=False):
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        ctx.load_verify_locations(str(self.tmp/"certs/server.crt"))
        ctx.check_hostname = False
        ctx.verify_flags |= getattr(ssl, "VERIFY_X509_PARTIAL_CHAIN", 0)
        def connect(port):
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=3) as raw:
                    return ctx.wrap_socket(raw, server_hostname="localhost")
            except ssl.SSLCertVerificationError:
                raise
            except OSError:
                return None
        with ExitStack() as stack, concurrent.futures.ThreadPoolExecutor(16) as pool:
            for port in self.targets:
                sockets = [stack.enter_context(s) for s in pool.map(connect, [port]*64) if s]
                time.sleep(.6)
                def alive(s):
                    s.settimeout(.15)
                    try:
                        return bool(s.recv(1))
                    except socket.timeout:
                        return True
                    except OSError:
                        return False
                accepted = sum(pool.map(alive, sockets))
                print("idle TLS admitted", accepted, "of 64", flush=True)
                assert accepted == 32, accepted
            if stall:
                server = self.children[0]
                server.send_signal(signal.SIGSTOP)
                try:
                    time.sleep(35)
                finally:
                    server.send_signal(signal.SIGCONT)
                if self.args.raft:
                    old = self.args.leader
                    until(lambda: "retiring regional writer" in (self.tmp/f"raft-{old}.log").read_text())
                    self.children[0] = self.start_msg()
                    assert self.args.leader != old
                if self.args.mode == "multi":
                    for i in range(2):
                        until(lambda: (self.tmp/f"gate-{i}.log").read_text().count("registered at") >= 2)
            else:
                time.sleep(11)
        self.drained()

    def load(self):
        base = self.workload(0)
        print("baseline_s", base, flush=True)
        start = time.monotonic()
        with concurrent.futures.ThreadPoolExecutor(8) as pool:
            durations = list(pool.map(self.workload, range(24)))
        print("24 runs, 8 workers, elapsed_s", round(time.monotonic()-start, 3),
              "p50/p95/max_s", *[sorted(durations)[i] for i in (11,22,23)], flush=True)
        assert max(durations) < 45
        self.drained()
        self.saturate()
        recovered = self.workload(25)
        print("recovered_s", recovered, flush=True)
        assert recovered < max(2*base, 15)
        for i in range(len(self.children)-1):
            assert (self.tmp/f"gate-{i}.log").read_text().count("registered at") == 1
        rows = self.sql("""SELECT count(*),count(distinct m.message_id),
                    count(c.id),count(o.event_id)
                FROM privchat_messages m
                LEFT JOIN privchat_commit_log c ON c.server_msg_id=m.message_id AND c.pts=m.pts
                LEFT JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=c.pts""")
        gaps = self.sql("""SELECT count(*) FROM (
            SELECT channel_id FROM privchat_commit_log GROUP BY channel_id
            HAVING max(pts)-min(pts)+1<>count(*) OR count(distinct pts)<>count(*)) a""")
        print("messages/unique/commits/outbox", rows, "channels with gaps", gaps)
        assert int(rows.split("|")[0]) == 312 and len(set(rows.split("|"))) == 1 and gaps == "0"

    def migrate(self):
        assert self.args.raft_groups>=2
        channel=int(until(lambda:self.sql("SELECT channel_id FROM privchat_commit_log WHERE content->>'content' LIKE 'gate-load-%' LIMIT 1")))
        p=channel_partition(channel)
        original=p%self.args.raft_groups
        other=(original+1)%self.args.raft_groups
        root=self.tmp/f"node-{self.args.leader}"
        location=f"SELECT owner_group,epoch FROM privchat_raft_routes WHERE partition_id={p}"
        messages=f"SELECT count(*) FROM privchat_commit_log WHERE channel_id={channel} AND content->>'content' LIKE 'gate-load-%'"
        def move(a,b,v):
            (root/"pending").write_text(f"partition={p}\nfrom={a}\nto={b}\nepoch={v}\n")
            (root/"pending").replace(root/"partition.toml")
        counts=[int(self.sql(messages))]
        for v,(a,b) in enumerate([(original,other),(other,original)]):
            assert self.sql(location)==f"{a}|{v}"
            move(a,b,v)
            until(lambda:self.sql(location)==f"{b}|{v+1}",10)
            until(lambda:int(self.sql(messages))>counts[-1],10)
            counts.append(int(self.sql(messages)))
        move(original,other,0)
        until(lambda:"partition plan stale" in (self.tmp/f"raft-{self.args.leader}.log").read_text(),5)
        assert self.sql(location)==f"{original}|2"
        traces = [line for line in (self.tmp/f"raft-{self.args.leader}.log").read_text().splitlines()
                  if "partition migrated " in line and f"partition: {p}," in line]
        assert len(traces) == 2, traces
        for v, trace in enumerate(traces):
            a,b = (original,other) if v == 0 else (other,original)
            assert f"from: {a}, to: {b}, epoch: {v} }}" in trace
            fields = dict((k,int(n)) for k,n in re.findall(r"(\w+)=(\d+)",trace))
            assert fields["source_index"] > 0 and fields["lock_us"] >= 0
            elapsed = sum(fields[k] for k in ("drain_us","apply_us","projection_us"))
            assert 0 <= fields["frozen_us"] - elapsed <= 2
            print(trace, flush=True)
        print("live partition round trip and stale plan rejection",p,counts,flush=True)
        return channel

    def wait_samples(self):
        return read_wait_samples(self.tmp, self.args.leader)

    def journal_samples(self, phases=None):
        samples = {}
        for sample in sorted((self.tmp/"metrics").glob("*.prom")):
            report = sample.read_text()
            if phases is not None:
                collect_journal_phases(phases, sample.name, report)
            def total(key):
                return sum(map(int, re.findall(
                    r"^privchat_raft_journal_"+key+r"_total\{[^}]+\} (\d+)$", report, re.M)))
            if total("flushes"):
                if total("draining_read_replies") + total("draining_read_probes") > total("overlapping_reads"):
                    raise AssertionError(f"inconsistent read reply counts {sample.name}")
                samples[sample.name] = (total("flushes"), total("flush_microseconds"), total("parallel_rounds"), total("replayable"), total("overlapping_reads"), total("draining_read_replies"), total("draining_read_probes"), total("overlapping_responses"), total("queued_receipt_merges"), total("reused_views"), total("caught_up_views"), total("mixed_receipts"), total("standalone_receipt_batches"), total("paired_dispatches"))
        return samples

    def verify_direct_acks(self):
        # A peer may reconnect via difference without producing a live ACK.
        # Check all recorded receipts against the actual message and both
        # participants, without treating durable outbox rows as delivery.
        summary = self.sql("""SELECT count(*),count(DISTINCT r.server_message_id),
                count(*) FILTER (WHERE m.message_id IS NOT NULL AND c.channel_type=0
                    AND r.channel_id=l.channel_id AND r.sender_id=l.sender_id
                    AND r.sender_id<>r.recipient_user_id
                    AND ((c.direct_user1_id=r.sender_id AND c.direct_user2_id=r.recipient_user_id)
                      OR (c.direct_user2_id=r.sender_id AND c.direct_user1_id=r.recipient_user_id))
                    AND r.delivered_at>0 AND r.created_at=r.delivered_at)
            FROM privchat_message_delivery_receipts r
            JOIN privchat_commit_log l ON l.server_msg_id=r.server_message_id
            LEFT JOIN privchat_messages m ON m.message_id=r.server_message_id
                AND m.channel_id=r.channel_id AND m.sender_id=r.sender_id
            LEFT JOIN privchat_channels c ON c.channel_id=r.channel_id
            WHERE l.content->>'content' LIKE 'gate-load-%' AND r.receipt_type='delivered'""")
        count,unique,valid = map(int,summary.split("|"))
        if not (0<count<=400 and count==unique==valid):
            raise AssertionError(f"first peer receipt count/unique/valid {summary}")
        print("verified first direct peer receipts",count,flush=True)
        return count

    def verify_receipt_drain(self, baseline, durable):
        # Require two different coordinator exports. A stale zero or a
        # follower's idle queue is not evidence that the burst has drained.
        path = self.tmp/"metrics"/f"privchat_raft.fixture.local.{self.args.leader}.prom"
        keys = [(str(i), "receipt_admission") for i in range(self.args.raft_groups)]
        previous = None

        def drained():
            nonlocal previous
            stamp = path.stat().st_mtime_ns
            current = self.wait_samples()
            if path.stat().st_mtime_ns != stamp:
                return False
            completed = 0
            active = 0
            for key in keys:
                before, after = baseline[key], current[key]
                count = after["completed_total"] - before["completed_total"]
                if count < 0 or after["incomplete_total"] != before["incomplete_total"]:
                    raise AssertionError(f"interrupted receipt admission group {key[0]}")
                completed += count
                active += after["active"]
            if active or completed < durable:
                previous = None
                return False
            if previous is not None and stamp > previous[0] and completed == previous[1]:
                return completed
            previous = stamp, completed
            return False

        completed = until(drained, 15)
        print("receipt admission drained", completed, "durable", durable, flush=True)

    def report_barriers(self, baseline):
        report_wait_deltas(baseline, self.wait_samples())

    def report_burst_journals(self, before, phases_before):
        phases_after = {}
        journals = self.journal_samples(phases_after)
        report_journal_phases(phases_before, phases_after)
        for name, (flushes, micros, parallel, replayable, overlap, draining, probes, responses, queued_merges, reused, caught_up, mixed, standalone, paired) in journals.items():
            print("journal", name, "flushes", flushes, "avg_us", micros//flushes,
                  "parallel_group_rounds", parallel, "replayable", replayable, flush=True)
            if name in before:
                count, duration, rounds, prior, prev_overlap, prev_draining, prev_probes, prev_responses, prev_queued_merges, prev_reused, prev_caught_up, prev_mixed, prev_standalone, prev_paired = before[name]
                if flushes > count and all(current >= prior_value for current, prior_value in zip(journals[name], before[name])):
                    print("journal sample delta", name, "flushes", flushes-count, "avg_us",
                          (micros-duration)//(flushes-count),
                          "parallel_group_rounds", parallel-rounds, "replayable", replayable-prior, "overlapping_reads", overlap-prev_overlap, "draining_read_replies", draining-prev_draining, "draining_read_probes", probes-prev_probes,
                          "overlapping_responses", responses-prev_responses, "queued_receipt_merges", queued_merges-prev_queued_merges, "reused_views", reused-prev_reused, "caught_up_views", caught_up-prev_caught_up, "mixed_receipts", mixed-prev_mixed, "standalone_receipt_batches", standalone-prev_standalone, "paired_dispatches", paired-prev_paired, flush=True)

    def burst_failure_reporter(self, initial_waits, before, phases_before):
        # ExitStack runs this after resume and before SDK teardown. In particular,
        # a timeout can leave only incomplete waits with no latency denominator.
        def on_exit(exc_type, exc, traceback):
            if exc_type is None:
                return
            for label, report in (
                ("barriers", lambda: self.report_barriers(initial_waits)),
                ("submit", lambda: report_submit_waits(self.tmp)),
                ("journals", lambda: self.report_burst_journals(before, phases_before)),
            ):
                try:
                    report()
                except Exception:
                    # A torn snapshot must not replace the original failure.
                    print("burst diagnostics unavailable", label, flush=True)
        return on_exit

    def burst(self):
        # This sequence survives rollback, proving each injected failure ran.
        if self.args.raft:
            # Fail only the first application of one acknowledged command.
            # Its replay must succeed without creating a second timeline entry.
            self.sql("""CREATE SEQUENCE injected;
                CREATE FUNCTION fail_projection() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                  IF NEW.content->>'content' LIKE 'gate-load-%-50' AND nextval('injected')=1 THEN
                    RAISE EXCEPTION 'retry projection';
                  END IF;
                  RETURN NEW;
                END $$;
                CREATE TRIGGER fail_projection BEFORE INSERT ON privchat_commit_log
                FOR EACH ROW EXECUTE FUNCTION fail_projection()""")
        else:
            self.sql("""CREATE SEQUENCE injected;
            CREATE FUNCTION fail_dispatch() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
              IF EXISTS (SELECT 1 FROM privchat_commit_log WHERE id=NEW.event_id
                         AND content->>'content'='gate-rollback') THEN
                PERFORM nextval('injected');
                RAISE EXCEPTION 'acceptance: rollback before dispatch';
              END IF;
              RETURN NEW;
            END $$;
            CREATE TRIGGER fail_dispatch BEFORE INSERT ON privchat_message_dispatch_outbox
            FOR EACH ROW EXECUTE FUNCTION fail_dispatch()""")
        if self.args.spread_burst:
            # Each SDK creates three assistant and three direct channels.
            # With serialized setup the first pair gets 8, 14, 20 and 26.
            self.sql("SELECT nextval('privchat_channels_channel_id_seq') FROM generate_series(1,4)")
        if self.args.archive_restore:
            # Even user creation and phase2 friendships must come from the log.
            assert self.sql("SELECT count(*) FROM privchat_users WHERE user_id>=100000000")=="0"
            subprocess.run(["pg_dump","-Fc","-f","base.dump",self.db["DATABASE_URL"]],
                               cwd=self.tmp,env=self.env,check=True,timeout=30)
        # Each SDK instance registers Alice, Bob, Charlie in order. Delay Bob's
        # downstream on worker zero only; no TLS termination or frame mutation.
        hold, blocked, resume = threading.Event(), threading.Event(), threading.Event()
        clients = []
        def all_have(name):
            return burst_markers(clients, name)

        with ExitStack() as stack:
            for i in range(4):
                d = self.tmp/f"burst-{i}"
                d.mkdir()
                if self.args.raft: (d/"raft").touch()
                if self.args.spread_burst:
                    # Only the pre-go wait includes the remaining serialized
                    # fixture setup. The measured send deadline stays at 12 s.
                    (d/"serialized-remaining").write_text(str(3-i))
                if self.args.archive_restore: (d/"archive-cursor").touch()
                listener = stack.enter_context(socket.socket())
                listener.bind(("127.0.0.1", 0))
                listener.listen()
                path = self.targets[i%len(self.targets):] + self.targets[:i%len(self.targets)]
                hits = []
                pause = (hold, blocked, resume) if i == 0 else None
                threading.Thread(target=self.balance, args=(listener, path, hits, pause),
                                 daemon=True).start()
                child = self.start(d.name+".log", [self.sdk], {
                    **self.env, "PRIVCHAT_HOST": "127.0.0.1", "PRIVCHAT_GATE_LOAD_DIR": str(d),
                    "PRIVCHAT_RPC_TIMING": "1",
                    "PRIVCHAT_TCP_PORT": str(listener.getsockname()[1])})
                clients.append((d, child, hits))
                if self.args.spread_burst:
                    # Serialize fixture creation only. All workers still
                    # start sending concurrently under the same deadline.
                    until(lambda: all_have("ready"), 55)
            until(lambda: all_have("ready"), 55)
            if self.args.archive_restore:
                for i,(d,_,_) in enumerate(clients):
                    (d/"remote-bob").write_text((clients[(i+1)%len(clients)][0]/"local-bob").read_text())
            assert all(len(hits) == 3 for _, _, hits in clients)
            phases_before = {}
            before = self.journal_samples(phases_before) if self.args.raft else {}
            initial_waits = self.wait_samples() if self.args.raft else {}
            if not all_have("ready"):
                raise RuntimeError("burst readiness marker disappeared before go")
            sampler = None
            if self.args.raft and self.args.acceptance=="burst" and os.getenv("PRIVCHAT_BURST_IO")=="1":
                from gate_burst_io import BurstIO, journal_paths
                sampler = BurstIO(journal_paths(self.tmp, clients))
            if self.args.raft:
                stack.push(self.burst_failure_reporter(initial_waits, before, phases_before))
            hold.set()
            start = time.monotonic()
            if sampler:
                sampler.start(start)
                stack.callback(sampler.stop)
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as timer:
                window = timer.submit(observe_burst_acks, clients, start)
                try:
                    for d, _, _ in clients:
                        (d/"go").touch()
                    if not blocked.wait(10):
                        states = [(d.name, child.poll(), (d/"acks").is_file(), len(hits))
                                  for d, child, hits in clients]
                        raise AssertionError(f"receiver did not see traffic (worker, exit, ACKs, connections) {states}")
                    if self.args.acceptance=="migrate":
                        moved=self.migrate()
                    observed = window.result()
                    fast = sum(t is not None for t in observed)
                finally:
                    resume.set()
                print("burst ACK observed us workers 1-3", json.dumps(observed))
                print("unaffected senders finished within 12s", fast,
                      "actual_hold_s", round(time.monotonic()-start, 3),
                      "host_load_1m", os.getloadavg()[0], flush=True)
            until(lambda: all_have("acks"), 55)
            if sampler:
                sampler.stop()
            until(lambda: all_have("verified"), 65)
            rows = []
            worker_rows = []
            timed_workers = []
            for d, child, hits in clients:
                self.hits.extend(hits)
                assert child.wait(timeout=20) == 0
                batch = json.loads((d/"acks").read_text())
                assert len(batch)==100
                # This sidecar is emitted after the ACK marker. Keep older
                # SDK profiles usable and never include diagnostics in timing.
                if (d/"rpc-times").is_file():
                    times = json.loads((d/"rpc-times").read_text())
                    assert len(times) == len(batch)
                    timed_workers.append((batch,times))
                    assert all(0 <= read + submit <= elapsed for
                               (read, submit), (_, _, elapsed) in zip(times, batch))
                    for rpc, samples in zip(("get_channel_pts", "submit"), zip(*times)):
                        ordered = sorted(samples)
                        print("burst rpc", d.name, rpc, "sum_s", round(sum(samples)/1e6,3),
                              "p50/p99/max_ms", *[ordered[i]/1000 for i in (49,98,99)],
                              "max_index", samples.index(ordered[-1]), flush=True)
                actor,_ = actor_sample(self.tmp/(d.name+".log"))
                report_actor(d.name,actor)
                worker_rows.append(batch)
                rows.extend(batch)
            if sampler:
                sampler.report(worker_rows)
            lat = sorted(us/1000 for _, _, us in rows)
            print("400 submits incl. PTS fetch, p50/p95/p99/max ms", *[lat[i] for i in (199,379,395,399)])
            print("verified all recipients_s", round(time.monotonic()-start, 3))
            assert self.sql("SELECT count(*) FROM privchat_commit_log WHERE content->>'content' LIKE 'gate-load-%'") == "400"
            assert self.sql("SELECT last_value FROM injected") == ("5" if self.args.raft else "4")
            assert self.sql("SELECT count(*) FROM privchat_commit_log WHERE content->>'content'='gate-rollback'") == "0"
            assert self.sql("SELECT count(*) FROM privchat_messages WHERE content LIKE '%gate-rollback%'") == "0"
            persisted = self.sql("""SELECT m.message_id,m.pts FROM privchat_messages m
                JOIN privchat_commit_log c ON c.server_msg_id=m.message_id AND c.pts=m.pts
                JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=c.pts
                WHERE c.content->>'content' LIKE 'gate-load-%'""").splitlines()
            assert len(persisted) == len(set(persisted)) == 400
            assert set(persisted) == {f"{mid}|{pts}" for mid, pts, _ in rows}
            print("verified 400 durable IDs, PTS and dispatch rows",flush=True)
            if self.args.raft:
                durable = self.verify_direct_acks()
                if self.args.acceptance == "burst":
                    self.verify_receipt_drain(initial_waits, durable)
                report_submit_waits(self.tmp)
                if self.args.burst_trace_nonce:
                    if len(timed_workers)!=len(worker_rows):
                        raise AssertionError("missing SDK timing file")
                    correlated_burst(self.tmp,self.args.burst_trace_nonce,timed_workers)
                    from gate_hop_trace import verify_request_traces
                    count = verify_request_traces(self.tmp, self.args.burst_trace_nonce, timed_workers,
                                                  require_gate=self.args.verify_gate_traces)
                    if count != len(rows):
                        raise AssertionError("incomplete request trace coverage")
                    print("verified unique propagated request traces", count, "Gate matched", self.args.verify_gate_traces, flush=True)
            # Collect diagnostics only after the hold, so slow SQL or log IO
            # cannot accidentally extend the admission window for senders.
            if self.args.raft:
                self.report_barriers(initial_waits)
                self.report_burst_journals(before, phases_before)
                ids = ",".join(str(int(batch[0][0])) for batch in worker_rows)
                channels = dict(tuple(map(int, row.split("|"))) for row in self.sql(
                    f"SELECT server_msg_id,channel_id FROM privchat_commit_log WHERE server_msg_id IN ({ids})"
                ).splitlines())
                initial_groups = set()
                for i, batch in enumerate(worker_rows):
                    partition = channel_partition(channels[int(batch[0][0])])
                    initial_groups.add(partition % self.args.raft_groups)
                    timings = sorted(us for _, _, us in batch)
                    print("burst worker", i, "initial_group", partition % self.args.raft_groups,
                          "sequential_submit_s", round(sum(timings)/1e6, 3),
                          "p50/p99_ms", timings[49]/1000, timings[98]/1000, flush=True)
                if self.args.spread_burst:
                    assert initial_groups == set(range(4)), sorted(channels.values())
            capacity_error = None
            if self.args.acceptance=="migrate":
                assert self.sql(f"SELECT count(*),count(distinct pts),max(pts)-min(pts)+1 FROM privchat_commit_log WHERE channel_id={moved} AND content->>'content' LIKE 'gate-load-%'")=="100|100|100"
            elif fast != 3 or lat[395] >= 1000:
                report_lookup_failures(self.tmp)
                # Keep the original speed gate, but still verify drain and
                # every voter's applied prefix before failing the run.
                capacity_error = f"burst failed: finished within 12s {fast}/3, P99 {lat[395]} ms (required <1000)"
                print(capacity_error, flush=True)
                for i, batch in enumerate(worker_rows):
                    slow = [(j,us/1000) for j,(_,_,us) in enumerate(batch) if us >= 1000000]
                    if slow:
                        print("slow worker",i,"zero-based send index and ms",slow,flush=True)
            for i in range(len(self.children)-1):
                assert (self.tmp/f"gate-{i}.log").read_text().count("registered at") == 1
            return capacity_error

    def projection_metrics(self, throttled, deadlines=None):
        path=self.tmp/"metrics"/f"privchat_raft.fixture.local.{self.args.leader}.prom"
        if not path.is_file(): return False
        text=path.read_text()
        metrics={key:int(value) for key,value in re.findall(
            r'^privchat_raft_(\w+)\{[^}]+\} (\d+)$',text,re.MULTILINE)}
        if deadlines is not None:
            keys="throttled projection_deadlines_total projection_failures_total projection_consecutive_failures sample_timestamp_seconds projection_warning journal_read_slots_used hot_page_bytes pending_entries pending_bytes stall_seconds".split()
            sample=tuple(metrics.get(k) for k in keys)
            if sample!=getattr(self,"last_projection_sample",None):
                self.last_projection_sample=sample
                print("projection metric sample",dict(zip(keys,sample)),flush=True)
        if metrics.get("throttled")!=int(throttled): return False
        if deadlines is not None:
            if metrics.get("projection_deadlines_total")!=deadlines: return False
            if metrics.get("projection_failures_total")!=deadlines: return False
            if metrics.get("projection_consecutive_failures")!=(deadlines if throttled else 0): return False
        if time.time()-metrics["sample_timestamp_seconds"]>5: return False
        assert metrics["persisted_index"]<=metrics["applied_index"]<=metrics["committed_index"]
        assert metrics["disk_probe_ok"]==1 and metrics["disk_free_bytes"]>0
        assert metrics["disk_throttled"]==0 and metrics["disk_warning"]==0
        if metrics["projection_warning"]!=int(throttled): return False
        if metrics.get("journal_read_slots_used")!=0: return False
        if throttled and metrics.get("hot_page_bytes")!=0: return False
        if throttled:
            return metrics["pending_entries"]>0 and metrics["pending_bytes"]>0 and metrics["stall_seconds"]>=10
        return metrics["pending_entries"]==0 and metrics["oldest_seconds"]==0

    def archive_while_stalled(self):
        # One group so the setup commits guarantee a prefix to compact.
        # Keep the destination unavailable until the SQL trigger holds the
        # acknowledged suffix. No replica may delete that suffix.
        root = self.tmp
        pos = int(self.sql("SELECT persisted FROM privchat_raft_cursor WHERE slot=1"))
        assert pos >= 4, pos
        def inspect(node):
            path = root/f"node-{node}"/"raft.wal"
            wal=Journal(path)
            return wal.floor,[(idx,data) for idx,data in wal.applied_rows() if idx>pos and b"gate-interrupt" in data]
        before=until(lambda:inspect(self.args.leader)[1],5)
        assert len(before)==1 and before[0][0]>pos
        assert all(inspect(i)[0]==0 for i in (1,2,3))
        (root/"archive").mkdir()
        def compacted():
            for node in (1,2,3):
                floor,held=inspect(node)
                assert floor<=pos, "checkpoint crossed persisted position"
                if floor!=pos: return False
                assert held==before, "acknowledged suffix changed"
            return True
        until(compacted,15)
        assert list((root/"archive").glob("*.raft"))
        assert int(self.sql("SELECT persisted FROM privchat_raft_cursor WHERE slot=1"))==pos
        print("all voters compacted through",pos,"retained acknowledged index",before[0][0],flush=True)

        return compacted

    def report_pending_read_failure(self):
        # A fixture is deleted at teardown. Preserve only classified causes
        # and watermarks, never an unfiltered database error or RPC body.
        markers = (b"difference view unavailable", b"journal read waiting for projection",
                   b"journal reader unavailable", b"quorum read timed out",
                   b"deadline has elapsed", b"timeline head mismatch",
                   b"database is locked", b"pool timed out", b"raft projection failed",
                   b"projection deadline exceeded", b"canceling statement due to statement timeout",
                   b"canceling statement due to lock timeout", b"connection reset by peer")
        for path in sorted(self.tmp.glob("raft-*.log")):
            with path.open("rb") as log:
                log.seek(max(0, log.seek(0, 2)-1048576))
                block = log.read(1048576)
            positions = re.findall(rb"raft node=\d+ group=\d+ term=\d+ committed=\d+ applied=\d+ persisted=\d+ checkpoint=\d+", block)
            counts = {m.decode(): block.count(m) for m in markers if m in block}
            print(path.name, "pending read failure", counts,
                  "positions", [p.decode() for p in positions[-4:]], flush=True)

    def postgres_outage(self, client, ack, query, compacted):
        d = self.tmp
        cursor = "SELECT term,persisted FROM privchat_raft_cursor WHERE slot=1"
        term,pos = map(int,self.sql(cursor).split("|"))
        previous = self.args.leader
        until(lambda: self.projection_metrics(True),18)
        assert not self.sql(query)
        with self.blackout():
            started = time.monotonic()
            assert self.children[0].wait(timeout=12)==1
            assert "cannot confirm single-instance advisory lock" in (d/f"raft-{previous}.log").read_text()
            until(lambda: time.monotonic()-started >= 12 and any(
                "waiting for previous PostgreSQL writer" in (d/f"raft-{i}.log").read_text()
                for i in (1,2,3) if i != previous),45)
            assert compacted() and all(child.poll() is None for child in self.children[1:])
            print("PostgreSQL offline, former writer fenced, successor waiting, retained suffix on all voters",flush=True)
        self.children[0] = self.start_msg()
        assert self.args.leader != previous
        for i in range(2):
            until(lambda: (d/f"gate-{i}.log").read_text().count("registered at") >= 2)
        until(lambda: self.sql(query)==ack,25)
        until(lambda: self.projection_metrics(False),12)
        (d/"pg-restored").touch()
        assert client.wait(timeout=25)==0, (d/"interrupt.log").read_text()[-900:]
        elapsed = re.findall(r"outage sender authenticated after (\d+) ms",(d/"interrupt.log").read_text())
        assert len(elapsed)==1, "missing original SDK session confirmation"
        print("original SDK session authenticated after PG recovery, wait_ms",elapsed[0],flush=True)
        next_ack = (d/"after-outage").read_text()
        assert re.fullmatch(r"\d+\|\d+",next_ack)
        until(lambda: self.sql(query.replace("gate-interrupt","after-pg-outage"))==next_ack,12)
        until(lambda: self.projection_metrics(False),10)
        new_term,new_pos = map(int,self.sql(cursor).split("|"))
        assert term<new_term and new_pos>=pos+2 and self.sql(query)==ack
        assert all(child.poll() is None for child in self.children)
        print("new-term PG recovery, original ACK and contiguous SDK write/read verified",flush=True)

    def interrupt(self):
        d = self.tmp
        (d/"interrupt").touch()
        if self.blackout:
            (d/"check-pg-outage").touch()
        if self.args.raft:
            if self.args.raft_groups > 1:
                (d/"probe-groups").write_text(str(self.args.raft_groups))
            (d/"pending-read").touch()
            if not self.args.projection_timeout and not self.args.archive_stall:
                (d/"check-barrier").touch()
                (d/"check-pending-retry").touch()
                if self.args.raft_groups > 1:
                    (d/"check-independent-write").touch()
            if self.args.archive_stall:
                (d/"check-compaction").touch()
        if self.args.raft:
            (d/"raft").touch()
        client = self.start("interrupt.log", [self.sdk], {
            **self.env, "PRIVCHAT_HOST": "127.0.0.1", "PRIVCHAT_GATE_LOAD_DIR": str(d)})
        until(lambda: (d/"ready").exists(), 55)
        pause = """PERFORM pg_sleep(45);
                RAISE EXCEPTION 'interruption test timed out';"""
        if self.standby:
            # Only the selected projection waits for standby apply. Ordinary
            # fixture transactions still wait for synchronous flush.
            self.sql("CREATE SEQUENCE release_commit")
            pause = """FOR i IN 1..450 LOOP
                    PERFORM pg_sleep(0.1);
                    IF (SELECT is_called FROM release_commit) THEN
                        PERFORM set_config('synchronous_commit','remote_apply',true);
                        RETURN NEW;
                    END IF;
                END LOOP;
                RAISE EXCEPTION 'commit release timed out';"""
        if self.blackout:
            # Crash recovery truncates unlogged tables before accepting clients.
            self.sql("CREATE UNLOGGED TABLE outage_hold(id int); INSERT INTO outage_hold VALUES(1)")
            pause = "IF EXISTS (SELECT FROM outage_hold) THEN "+pause+" END IF;"
        if self.args.projection_timeout:
            self.sql("CREATE SEQUENCE projection_attempts")
            holds=1 if self.standby else 2
            pause = f"IF nextval('projection_attempts')<={holds} THEN "+pause+" END IF;"
        self.sql(f"""CREATE FUNCTION hold_dispatch() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
              IF EXISTS (SELECT 1 FROM privchat_commit_log WHERE id=NEW.event_id
                         AND content->>'content'='gate-interrupt') THEN
                {pause}
              END IF;
              RETURN NEW;
            END $$;
            CREATE TRIGGER hold_dispatch BEFORE INSERT ON privchat_message_dispatch_outbox
            FOR EACH ROW EXECUTE FUNCTION hold_dispatch()""")
        connections_before_stall = list(self.hits)
        if self.args.transport=="quic":
            gate_offsets=[(d/f"gate-{i}.log").stat().st_size for i in range(2)]
        (d/"go").touch()
        pid = until(lambda: self.sql("""SELECT pid FROM pg_stat_activity
            WHERE wait_event='PgSleep' AND query ILIKE '%INSERT INTO privchat_message_dispatch_outbox%'"""), 15)
        assert pid.isdigit()
        assert not (d/"no-ack").exists() and (self.args.raft or client.poll() is None)
        if self.args.raft:
            until(lambda: (d/"ack").exists(), 12)
            ack = (d/"ack").read_text()
            assert re.fullmatch(r"\d+\|\d+", ack)
            query = """SELECT c.server_msg_id,c.pts FROM privchat_commit_log c
                JOIN privchat_messages m ON m.message_id=c.server_msg_id AND m.pts=c.pts
                JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=c.pts
                WHERE c.content->>'content'='gate-interrupt'"""
            assert not self.sql(query)
            assert self.sql(f"SELECT wait_event FROM pg_stat_activity WHERE pid={pid}") == "PgSleep"
            print("SDK received ACK before PostgreSQL COMMIT",flush=True)
            until(lambda: (d/"read-ok").exists() or client.poll() is not None,12)
            assert (d/"read-ok").is_file(),(d/"interrupt.log").read_text()[-900:]
            assert (d/"read-ok").read_text()==ack and not self.sql(query)
            assert self.sql(f"SELECT wait_event FROM pg_stat_activity WHERE pid={pid}")=="PgSleep"
            if (d/"check-pending-retry").exists():
                assert (d/"pending-retry-ok").read_text()==ack
                assert not self.sql(f"SELECT pts FROM privchat_client_msg_registry WHERE server_msg_id={int(ack.split('|')[0])}")
                print("retry matched original ACK before SQL registry projection",flush=True)
            if self.args.raft_groups > 1:
                channel,other,mid,pos=map(int,(d/"probe-ok").read_text().split("|"))
                slots=[channel_partition(ch)%self.args.raft_groups for ch in (channel,other)]
                assert slots[0]!=slots[1]
                assert self.sql(f"""SELECT channel_id,pts FROM privchat_commit_log
                    WHERE server_msg_id={mid} AND content->>'content'='independent-prefix'""")==f"{other}|{pos}"
                assert self.sql("SELECT channel_id FROM privchat_commit_log WHERE content->>'content'='prior-prefix'")==str(channel)
                assert not self.sql(query)
                assert self.sql(f"SELECT wait_event FROM pg_stat_activity WHERE pid={pid}")=="PgSleep"
                assert (d/"batch-ok").read_text()==f"{channel}|{ack.split('|')[1]}|{other}|{pos}"
                if (d/"check-independent-write").exists():
                    independent = int((d/"independent-ack").read_text())
                    independent_query = f"""SELECT c.server_msg_id,c.pts FROM privchat_commit_log c
                        JOIN privchat_messages m ON m.message_id=c.server_msg_id AND m.pts=c.pts
                        JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=c.pts
                        WHERE c.channel_id={other} AND c.content->>'content'='independent-write'"""
                    until(lambda: self.sql(independent_query)==f"{independent}|{pos+1}",4)
                    assert not self.sql(query)
                    assert self.sql(f"SELECT wait_event FROM pg_stat_activity WHERE pid={pid}")=="PgSleep"
                    print("independent write acknowledged, read and projected during stalled dispatch",flush=True)
                print("mixed batch PTS verified with duplicates and non-member filtering",flush=True)
                print("independent head and difference verified, stalled and readable groups",slots,flush=True)
            print("SDK verified GetDifference before PostgreSQL COMMIT",flush=True)
            if (d/"check-barrier").exists():
                until(lambda: (d/"barrier-ok").exists() or client.poll() is not None, 14)
                if not (d/"barrier-ok").is_file():
                    for i in range(2):
                        gate=(d/f"gate-{i}.log").read_text()
                        print("barrier probe gate",i,"registrations",gate.count("registered at"),
                              "request errors",gate.count("request failed"),"timeout mentions",gate.lower().count("timeout"),flush=True)
                    print("barrier probe process exits", [c.poll() for c in self.children],
                          "projector wait",self.sql(f"SELECT wait_event FROM pg_stat_activity WHERE pid={pid}"),flush=True)
                    raise AssertionError("interrupted channel validation failed " + (d/"interrupt.log").read_text()[-800:])
                suffix = json.loads((d/"sequence-ok").read_text())
                assert len(suffix)==3 and len({m for m,_ in suffix})==3
                assert [n for _,n in suffix]==[int(ack.split("|")[1])+i for i in range(1,4)]
                sequence_query = """SELECT c.server_msg_id,c.pts FROM privchat_commit_log c
                    JOIN privchat_messages m ON m.message_id=c.server_msg_id AND m.pts=c.pts
                    JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=c.pts
                    JOIN privchat_client_msg_registry r ON r.server_msg_id=c.server_msg_id AND r.pts=c.pts
                    WHERE c.content->>'content' LIKE 'pending-sequence-%' ORDER BY c.pts"""
                assert not self.sql(sequence_query)
                assert self.sql(f"SELECT wait_event FROM pg_stat_activity WHERE pid={pid}")=="PgSleep"
                print("three further keyed ACKs and continuous peer reads while channel projection stalled",flush=True)
                assert (d/"barrier-ok").read_text() == ack and not self.sql(query)
                for i in range(2):
                    assert (d/f"gate-{i}.log").read_text().count("registered at") == 1
                if self.args.transport != "quic":
                    assert self.hits == connections_before_stall, "client reconnected during barrier refusal"
                    assert set(self.hits) == set(self.targets) and len(self.hits) >= 3
                else:
                    # No TCP load balancer in the QUIC multiplexing test.
                    def samples(i):
                        text = (d/f"gate-{i}.log").read_bytes()[gate_offsets[i]:].decode(errors="replace")
                        return [(int(n),int(r)) for n,r in re.findall(r"drain gate sessions=(\d+) requests=(\d+)",text)]
                    assert any(n >= 3 and r >= 1 for n,r in samples(0)), "missing shared Gate request"
                    assert samples(1) and all(n==0 for n,_ in samples(1)), "unexpected second Gate use"
                    print("verified concurrent QUIC sessions on one Gate",flush=True)
                print("peer reads completed during blocked submit, SDK received retryable refusal, both accounts reread ACK without Gate reregistration", flush=True)
            if self.args.archive_stall:
                compacted = self.archive_while_stalled()
                (d/"compacted").touch()
                until(lambda: (d/"compacted-read").exists() or client.poll() is not None,10)
                assert (d/"compacted-read").is_file(), (d/"interrupt.log").read_text()[-900:]
                assert (d/"compacted-read").read_text()==ack and not self.sql(query)
                print("SDK reread acknowledged suffix after checkpoint",flush=True)
                if self.blackout:
                    return self.postgres_outage(client,ack,query,compacted)
            log=d/f"raft-{self.args.leader}.log"
            until(lambda: "throttled=true" in log.read_text(),18)
            assert not self.sql(query)
            assert self.sql(f"SELECT wait_event FROM pg_stat_activity WHERE pid={pid}")=="PgSleep"
            if self.args.archive_stall or self.args.projection_timeout:
                until(lambda:self.projection_metrics(True),6)
                print("verified stalled projection metrics",flush=True)
            print("stalled projector triggered backpressure",flush=True)
        def flush_commit():
            if self.standby:
                self.standby("SELECT pg_wal_replay_pause()")
                until(lambda:self.standby("SELECT pg_get_wal_replay_pause_state()")=="paused",5)
                self.sql("SELECT nextval('release_commit')")
                waiting=f"SELECT wait_event FROM pg_stat_activity WHERE pid={pid}"
                until(lambda:self.sql(waiting)=="SyncRep",8)
                lsn=self.sql("SELECT pg_current_wal_flush_lsn()")
                assert re.fullmatch(r"[0-9A-F]+/[0-9A-F]+",lsn)
                until(lambda:self.sql(f"SELECT flush_lsn>='{lsn}' AND replay_lsn<'{lsn}' FROM pg_stat_replication WHERE sync_state='sync'")=="t",8)
                assert self.sql(waiting)=="SyncRep"
                print("COMMIT flushed on standby, writer still waiting for SyncRep",flush=True)

        if self.args.projection_timeout:
            original=self.children[0]
            before=self.sql("SELECT term,persisted FROM privchat_raft_cursor WHERE slot=1")
            flush_commit()
            until(lambda: "projection deadline exceeded" in log.read_text(),12)
            if self.standby:
                self.standby("SELECT pg_wal_replay_resume()")
                until(lambda: self.standby(query)==ack,12)
            else:
                until(lambda:self.projection_metrics(True,1),8)
                assert not self.sql(query)
                until(lambda:self.sql("SELECT last_value FROM projection_attempts")=="2",5)
                until(lambda:log.read_text().count("projection deadline exceeded")==2,20)
            until(lambda: self.sql(query)==ack,12)
            until(lambda: self.projection_metrics(False,holds),12)
            assert original.poll() is None and client.wait(timeout=20)==0
            old_term,old_pos=map(int,before.split("|"))
            term,pos=map(int,self.sql("SELECT term,persisted FROM privchat_raft_cursor WHERE slot=1").split("|"))
            assert old_term==term and pos>old_pos
            attempts=int(self.sql("SELECT last_value FROM projection_attempts"))
            assert attempts==(1 if self.standby else 3)
            assert self.sql(f"SELECT count(*) FROM pg_stat_activity WHERE pid={pid}")=="0"
            assert self.sql(query)==ack
            print("projection timed out, retired socket, recovered ACK without election, dispatch attempts",attempts,flush=True)
            return
        if self.promote:
            mid=int(ack.split("|")[0])
            counts=f"""SELECT
                (SELECT count(*) FROM privchat_messages WHERE message_id={mid}),
                (SELECT count(*) FROM privchat_commit_log WHERE server_msg_id={mid}),
                (SELECT count(*) FROM privchat_message_dispatch_outbox o
                    JOIN privchat_commit_log c ON c.id=o.event_id WHERE c.server_msg_id={mid})"""
            positions="SELECT slot,term,persisted FROM privchat_raft_cursor ORDER BY slot"
            assert self.sql("SELECT sync_state FROM pg_stat_replication WHERE state='streaming'")=="sync"
            before=self.sql(positions)
            assert before and self.sql(counts)=="0|0|0"
            assert self.sql(f"SELECT wait_event FROM pg_stat_activity WHERE pid={pid}")=="PgSleep"
            flush_commit()
            def before_route(direct):
                if self.standby:
                    assert direct(query)==ack and direct(counts)=="1|1|1"
                    original=[list(map(int,line.split("|"))) for line in before.splitlines()]
                    durable=[list(map(int,line.split("|"))) for line in direct(positions).splitlines()]
                    assert len(durable)==len(original)==self.args.raft_groups
                    assert all(i==j and t==u and n>=p for (i,t,p),(j,u,n) in zip(original,durable))
                    channel=int(direct(f"SELECT channel_id FROM privchat_commit_log WHERE server_msg_id={mid}"))
                    slot=channel_partition(channel)%self.args.raft_groups
                    assert durable[slot][2]>original[slot][2]
                    print("promoted PostgreSQL already contains ACK and advanced cursor",flush=True)
                else:
                    assert direct(positions)==before
                    assert direct(counts)=="0|0|0" and not direct(query)
                    print("promoted PostgreSQL preserved cursors without the uncommitted ACK",flush=True)
                # Sequences survive transaction rollback. A BEFORE INSERT
                # probe therefore sees even attempts hidden by ON CONFLICT.
                direct(f"""DROP TRIGGER hold_dispatch ON privchat_message_dispatch_outbox;
                    CREATE SEQUENCE recovery_attempts;
                    CREATE FUNCTION count_recovery() RETURNS trigger LANGUAGE plpgsql AS $$
                    BEGIN
                        PERFORM nextval('recovery_attempts');
                        RETURN NEW;
                    END $$;
                    CREATE TRIGGER count_recovery BEFORE INSERT ON privchat_commit_log
                    FOR EACH ROW WHEN (NEW.server_msg_id={mid}) EXECUTE FUNCTION count_recovery()""")
        self.children[0].kill()
        assert self.children[0].wait(timeout=8) == -signal.SIGKILL
        if self.promote:
            self.promote(before_route)
        else:
            # Abort this exact fixture backend while still inside the trigger.
            self.sql(f"SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE pid={pid} AND wait_event='PgSleep'")
            until(lambda: self.sql(f"SELECT count(*) FROM pg_stat_activity WHERE pid={pid}") == "0")
            if self.args.raft:
                self.sql("DROP TRIGGER hold_dispatch ON privchat_message_dispatch_outbox")
        if self.args.raft:
            previous=self.args.leader
            self.children[0] = self.start_msg()
            for i in range(2):
                until(lambda: (d/f"gate-{i}.log").read_text().count("registered at") >= 2)
            assert client.wait(timeout=40) == 0
            assert self.sql(query) == ack
            if (d/"check-pending-retry").exists():
                assert self.sql(f"SELECT server_msg_id,pts FROM privchat_client_msg_registry WHERE server_msg_id={int(ack.split('|')[0])}")==ack
            if (d/"check-independent-write").exists():
                assert self.sql(independent_query)==f"{independent}|{pos+1}"
                print("independent write survived coordinator replacement",flush=True)
            if (d/"check-barrier").exists():
                expected_suffix="\n".join(f"{m}|{n}" for m,n in suffix)
                until(lambda:self.sql(sequence_query)==expected_suffix,10)
                print("same-channel pending ACKs projected exactly once after failover",flush=True)
                assert self.sql("SELECT count(*) FROM privchat_commit_log WHERE content->>'content'='blocked-submit'") == "0"
            if self.promote:
                assert self.args.leader!=previous and self.sql(counts)=="1|1|1"
                old=[list(map(int,line.split("|"))) for line in before.splitlines()]
                new=[list(map(int,line.split("|"))) for line in self.sql(positions).splitlines()]
                assert len(old)==len(new)==self.args.raft_groups
                assert all(i==j and t2>t and p2>p for (i,t,p),(j,t2,p2) in zip(old,new))
                attempts=int(self.sql("SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM recovery_attempts"))
                assert attempts==(0 if self.standby else 1), attempts
                print("recovered one message, commit and outbox with original ACK, commit insert attempts",attempts,flush=True)
            if self.args.archive_stall:
                until(lambda:self.projection_metrics(False),10)
                print("verified drained projection metrics",flush=True)
            print("same ID and PTS after losing leader during projection",flush=True)
            return
        if client.wait(timeout=40) != 0 or not (d/"no-ack").exists():
            raise RuntimeError((d/"interrupt.log").read_text()[-700:])
        assert self.sql("SELECT count(*) FROM privchat_commit_log WHERE content->>'content'='gate-interrupt'") == "0"
        assert self.sql("SELECT count(*) FROM privchat_messages WHERE content LIKE '%gate-interrupt%'") == "0"
        self.children[0] = self.start_msg()
        if self.args.mode == "multi":
            for i in range(2):
                until(lambda: (d/f"gate-{i}.log").read_text().count("registered at") >= 2)
        else:
            until(lambda: self.up(self.targets[0]))
        print("interrupted outbox transaction, no success ACK, no persisted row")
