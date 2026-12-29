"""Join disposable Raft burst spans. Only numeric durations leave the fixture."""
import hashlib
import re

GATE = re.compile(rb"gate_rpc_us ([a-f0-9]{32}) ([0-9]{1,18})")
MSG = re.compile(rb"regional_hop_us ([a-f0-9]{32}) ([a-f0-9]{32}) ([0-9]{1,18})")
SDK = re.compile(rb"timeline_rpc (head|submit) ([0-9]{1,18}) ([0-9]{1,18})")


def records(paths, pattern):
    for path in paths:
        with path.open("rb") as log:
            for line in log:
                match = pattern.fullmatch(line.rstrip())
                if match:
                    yield match.groups()


def unique(paths, pattern):
    result = {}
    for key, *fields in records(paths, pattern):
        if key in result:
            raise ValueError("duplicate diagnostic span")
        result[key] = fields
    return result


def verify_request_traces(root, nonce, workers, *, require_gate=False):
    """Require one propagated PCFH trace per ACK, without Gate timing logs."""
    msg = unique(root.glob("raft-*.log"), MSG)
    gate = unique(root.glob("gate-*.log"), GATE) if require_gate else None
    seen = set()
    for acks, _ in workers:
        for mid, _, _ in acks:
            tag = hashlib.sha256(nonce.encode("ascii") + int(mid).to_bytes(8, "big")).hexdigest()[:32].encode()
            if tag not in msg:
                raise ValueError("missing propagated request trace")
            trace, _ = msg[tag]
            if trace == b"0" * 32 or trace in seen:
                raise ValueError("invalid or reused request trace")
            if gate is not None and trace not in gate:
                raise ValueError("Msg trace did not originate at Gate")
            seen.add(trace)
    if not seen:
        raise ValueError("empty request trace sample")
    return len(seen)


def join(root, nonce, workers, rows):
    # Each actor issues exactly one head followed by one submit per message.
    # Never align a partial trace by shifting the remaining calls.
    gate = unique(root.glob("gate-*.log"), GATE)
    msg = unique(root.glob("raft-*.log"), MSG)
    used = set()
    result = []
    for worker, (acks, times) in enumerate(workers):
        sdk = list(records([root / f"burst-{worker}.log"], SDK))
        if not acks or len(times) != len(acks) or len(sdk) != 2 * len(acks):
            raise ValueError("incomplete SDK spans")
        for index, ((mid, _, elapsed), (head, submit)) in enumerate(zip(acks, times)):
            tag = hashlib.sha256(nonce.encode("ascii") + int(mid).to_bytes(8, "big")).hexdigest()[:32].encode()
            if tag not in msg:
                raise ValueError("missing Msg span")
            trace, inside = msg[tag]
            if trace not in gate or trace in used:
                raise ValueError("missing or reused Gate span")
            used.add(trace)
            forwarding, processing = int(gate[trace][0]), int(inside)
            (h, hq, he), (s, sq, se) = sdk[2*index:2*index+2]
            if (h, s) != (b"head", b"submit"):
                raise ValueError("unexpected RPC order")
            row = rows[len(result)]
            if (row["worker"], row["index"], row["total"], row["submit"], row["head"]) != (
                    worker, index, elapsed, submit, head):
                raise ValueError("mismatched ACK timing")
            stages = submit - row["outside"]
            parts = dict(head_queue=int(hq), head_rpc=int(he),
                         head_other=head-int(hq)-int(he), submit_queue=int(sq),
                         submit_other=submit-int(sq)-int(se), client_gate=int(se)-forwarding,
                         gate_msg=forwarding-processing, msg_other=processing-stages,
                         msg_stages=stages, loop_other=elapsed-head-submit)
            if min(parts.values()) < 0 or sum(parts.values()) != elapsed:
                raise ValueError(f"inconsistent nested durations worker={worker} index={index}")
            result.append(parts)
    if not result or len(result) != len(rows):
        raise ValueError("incomplete ACK coverage")
    return result


# These fields partition msg_stages. Never add their standalone percentiles.
STAGES = ("ingress_quorum", "ingress_projection", "dispatch", "policy", "registry",
          "shared_lock", "channel_lock", "claim_locks", "quorum", "projection",
          "duplicate", "pool", "authorize", "prepare", "proposal", "finish", "queued")


def tail_breakdown(rows, spans, percentile):
    """Aggregate the same end-to-end tail, including ties at the nearest rank."""
    if not 1 <= percentile <= 100 or not rows or len(rows) != len(spans):
        raise ValueError("invalid tail population")
    rank = (len(rows) * percentile + 99) // 100
    cutoff = sorted(row["total"] for row in rows)[rank - 1]
    count, totals, leaders = _breakdown(rows, spans, cutoff)
    return cutoff, count, totals, leaders


def _breakdown(rows, spans, cutoff):
    totals = {}
    leaders = {}
    count = 0
    for row, span in zip(rows, spans):
        parts = dict(span)
        stages = {key: row[key] for key in STAGES}
        if parts.pop("msg_stages") != sum(stages.values()):
            raise ValueError("inconsistent Msg breakdown")
        parts.update(stages)
        if min(parts.values()) < 0 or sum(parts.values()) != row["total"]:
            raise ValueError("inconsistent end-to-end breakdown")
        if row["total"] < cutoff:
            continue
        count += 1
        for key, value in parts.items():
            totals[key] = totals.get(key, 0) + value
        peak = max(parts.values())
        largest = [key for key in parts if parts[key] == peak]
        key = largest[0] if len(largest) == 1 else "tie"
        leaders[key] = leaders.get(key, 0) + 1
    return count, totals, leaders


OVERLAP = re.compile(
    r'^privchat_raft_journal_(previous_tail_completions|overlapping_responses|overlapping_commits)'
    r'_total\{[^}]*group="(\d+)"[^}]*\} (\d+)$', re.M)


def completion_sample(directory):
    sample = {}
    for path in directory.glob("*.prom"):
        for name, group, value in OVERLAP.findall(path.read_text()):
            counts = sample.setdefault((path.name, int(group)), {})
            if name in counts:
                raise ValueError("duplicate journal completion counter")
            counts[name] = int(value)
    return sample


def completion_delta(before, after, *, group_count=4):
    # Older builds don't publish the previous-round subset. Never report
    # missing samples as zero hits or compare different voter populations.
    key = "previous_tail_completions"
    if not any(key in counts for snap in (before, after) for counts in snap.values()):
        return None
    groups = {(name, g) for name, _ in before for g in range(group_count)}
    if group_count not in (1, 4) or len(groups) != 3 * group_count or before.keys() != groups or after.keys() != groups:
        raise ValueError("incomplete voter or group samples")
    previous = overlap = 0
    for group in groups:
        a, b = before[group], after[group]
        if set(a) != {key, "overlapping_commits", "overlapping_responses"} or a.keys() != b.keys():
            raise ValueError("incomplete completion counters")
        delta = {k: b[k] - a[k] for k in a}
        for counts in (a, b, delta):
            if min(counts.values()) < 0 or counts[key] > counts["overlapping_commits"] + counts["overlapping_responses"]:
                raise ValueError("inconsistent completion counters")
        previous += delta[key]
        overlap += delta["overlapping_commits"] + delta["overlapping_responses"]
    return previous, overlap


def sender_budget(rows, spans):
    """Partition each sequential sender's 100 calls, excluding marker and startup time."""
    if len(rows) != 400 or len(spans) != 400:
        raise ValueError("incomplete four-sender burst")
    result = []
    for worker in range(4):
        start = worker * 100
        calls = rows[start:start + 100]
        if any((row["worker"], row["index"]) != (worker, i) for i, row in enumerate(calls)):
            raise ValueError("unexpected sender order")
        count, totals, _ = _breakdown(calls, spans[start:start + 100], 0)
        elapsed = sum(row["total"] for row in calls)
        parts = dict(
            sdk_queue=totals["head_queue"] + totals["submit_queue"],
            head_rpc=totals["head_rpc"],
            ingress_quorum=totals["ingress_quorum"],
            write_quorum=totals["quorum"],
            projection=totals["ingress_projection"] + totals["projection"],
            proposal=totals["proposal"],
            transport=totals["client_gate"] + totals["gate_msg"],
        )
        parts["other"] = elapsed - sum(parts.values())
        if count != 100 or min(parts.values()) < 0:
            raise ValueError("invalid sender duration")
        # A zero microsecond span is not proof of reuse. Only the journal
        # counters record actual reuse, and they have no worker identity.
        measured = sum(row["quorum"] > 0 for row in calls)
        result.append((worker, elapsed, measured, parts))
    return result
