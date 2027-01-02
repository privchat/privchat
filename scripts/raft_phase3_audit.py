"""Recheck both single-region paths against one isolated preflight and its original logs."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess

import raft_recovery_release as recovery
from raft_capacity_release import CASES as CAPACITY_CASES, burst
from raft_routed_soak import pins, route_series
from raft_soak_release import fingerprints, verify, verify_services

STAGES = "directory file download standalone frozen timeout native faults recovery archive migrate remote-projection remote-pg remote-routed remote-burst capacity pool smoke routed-smoke passed".split()


def read(path):
    return json.loads(path.read_text())


def check_direct(rows):
    first = None
    for row in rows:
        audit = row["raft_audit"]
        if "routed" in audit:
            raise ValueError("routed samples in direct run")
        links = audit.get("direct")
        coordinator = row.get("projection_sample", {}).get("groups", {}).get("0", {})
        if (not isinstance(links, dict) or type(links.get("term")) is not int or links["term"] < 1
                or type(links.get("leader")) is not int or links["leader"] not in (1, 2, 3)
                or links.get("slots_per_gate") != [1, 1]
                or any(type(n) is not int for n in links["slots_per_gate"])
                or type(coordinator.get("leader_id")) is not int or type(coordinator.get("term")) is not int
                or coordinator["leader_id"] != links["leader"] or coordinator["term"] != links["term"]
                or (first is not None and links != first)):
            raise ValueError("missing or inconsistent direct Gate evidence")
        first = links
    if first is None:
        raise ValueError("empty direct run")
    return first


def missing_summary(directory):
    """Bound memory and report only known markers, never raw SDK or server output."""
    markers = {
        b"writer_lock_unconfirmed": "writer_lock_unconfirmed",
        b"SessionNotReady": "session_not_ready",
        b"recoverable auth error code=10002": "token_expired",
        b"Traceback (most recent call last)": "traceback",
    }
    found = set()
    samples = 0
    try:
        with (directory/"raft.log").open("rb") as stream:
            while chunk := stream.readline(65536):
                if chunk.startswith(b"RuntimeError: local resource safety stop"):
                    reason = chunk.strip().partition(b"stop ")[2]
                    if reason in (b"disk", b"rss", b"disk_and_rss"):
                        found.add("resource_stop_" + reason.decode("ascii"))
                    else:
                        found.add("resource_stop")
                samples += chunk.startswith(b'{"')
                for key, label in markers.items():
                    if key in chunk:
                        found.add(label)
                for reason in re.findall(
                        rb"writer_lock_(session_timeout|session_missing|ownership_lost|connection_error|query_error|query_timeout)\b",
                        chunk):
                    found.add("writer_lock_" + reason.decode("ascii"))
    except FileNotFoundError:
        return "missing raft.log"
    return f"sample lines={samples}, markers={','.join(sorted(found)) or 'none'}"


def check_pair(root, profile, seconds):
    if seconds not in (60, 86400):
        raise ValueError("unexpected duration")
    direct = fingerprints(profile)
    routed = pins(profile)
    if any(routed.get(k) != v for k, v in direct.items()):
        raise ValueError("build changed during verification")
    result = {}
    suffix = "smoke" if seconds == 60 else "long"
    paths = {"direct": root/suffix, "routed": root/("routed-" + suffix)}
    missing = [f"{name} ({missing_summary(d)})" for name, d in paths.items()
               if not (d/"result.json").is_file()]
    if missing:
        raise ValueError(f"{suffix} missing result.json: " + "; ".join(missing))
    for name, hashes in (("direct", direct), ("routed", routed)):
        d = paths[name]
        expected = dict(profile=profile, seconds=seconds, groups=2, sha256=hashes)
        if name == "routed":
            expected["path"] = name
        if read(d/"inputs.json") != expected:
            raise ValueError(f"{name} input mismatch")
        recorded = read(d/"result.json")
        log = d/"raft.log"
        outcome = verify(log, profile, 2, seconds, recorded["elapsed_s"]).copy()
        with log.open() as stream:
            rows = (json.loads(line) for line in stream if line.startswith("{"))
            if name == "routed":
                outcome["ingress"] = route_series(rows)
            else:
                direct_links = check_direct(rows)
        outcome["service_growth_kib"] = verify_services(log, seconds)
        if recorded != {**expected, **outcome}:
            raise ValueError(f"{name} summary mismatch")
        if name == "direct":
            outcome["ingress"] = direct_links
        result[name] = outcome
    return result


def reconnect(lines):
    """Preserve the recovery slope, accounting for millisecond rounding at bucket edges."""
    result = {}
    for metric in ("registered", "authenticated", "difference", "recovered"):
        samples = [line for line in lines if line.startswith(metric+" per second ")]
        match = len(samples) == 1 and re.fullmatch(
            metric + r" per second \{(\d+: \d+(?:, \d+: \d+)*)\} last_s (\d+(?:\.\d+)?)", samples[0])
        if not match:
            raise ValueError(f"missing or malformed {metric}")
        pairs = [tuple(map(int, pair.split(": "))) for pair in match[1].split(", ")]
        buckets = dict(pairs)
        last = float(match[2])
        if (len(buckets) != len(pairs) or min(buckets.values()) < 1 or sum(buckets.values()) != 16
                or max(buckets) >= 75 or not max(buckets) <= last <= max(buckets)+1):
            raise ValueError(f"inconsistent {metric} samples")
        result[metric] = dict(per_second=buckets, last_s=last)
    for metric in ("difference", "submit"):
        values = [line for line in lines if line.startswith(metric+" samples ")]
        match = len(values) == 1 and re.fullmatch(metric + r" samples 16 p99_ms (\d+(?:\.\d+)?)", values[0])
        if not match:
            raise ValueError(f"missing {metric} latency")
        result[metric+"_p99_ms"] = float(match[1])
    return result


def verify_standalone(lines, profile):
    lease = "PASS standalone Msg issuer lease before test issuer startup"
    history = "PASS standalone Logic login history with SELECT-only role"
    notice = "PASS system notice retry preserves one committed message and rejects conflicts"
    demotion = "remote system sender demotion fenced"
    assistant = "PASS delegated assistant send uses Logic and deduplicates after recovery"
    head_prefix = "PASS standalone committed heads and message counts"
    heads = [line for line in lines if line.startswith(head_prefix)]
    if len(heads) != 1 or not re.fullmatch(head_prefix + r" [1-9][0-9]*", heads[0]):
        raise ValueError("missing or invalid standalone channel counts")
    direct = "PASS standalone Logic Direct atomic creation and retry"
    channels = "PASS standalone Logic channel sync and fenced preference writes"
    admin = "PASS standalone Logic admin column grants and revocation"
    writes = "PASS standalone Logic login writes with dedicated role"
    retry = "PASS login notice retried with original message ID"
    clock = "PASS prepared login clock advanced across transactions"
    replacement = "PASS replacement Msg retried outstanding login notice"
    prefix = "login notice retry intervals ms"
    timing = [line for line in lines if line.startswith(prefix)]
    match = re.fullmatch(prefix + r" ([0-9]+) ([0-9]+)", timing[0]) if len(timing) == 1 else None
    if not match or min(int(match[1]), int(match[2])) < 30_000:
        raise ValueError("missing or premature login notice retry")
    rollback = "PASS Logic outbox failure rolled back message and PTS"
    sdk_history = "PASS standalone SDK history and PTS via Logic"
    cursor = "PASS SDK mark-read and reconnect via Logic channel writer"
    catalog = [
        f"{check} gate-{node}"
        for node in (0, 1)
        for check in ("PASS authenticated Logic RPC probe",
                      "PASS Gate catalog RTC public fields, reload, invalid config and mismatch",
                      "PASS Gate catalog auth, list, detail, mismatch, disconnect and full offer fallback")
    ]
    if [line for line in lines if line.startswith(("PASS authenticated Logic RPC probe", "PASS Gate catalog"))] != catalog:
        raise ValueError("missing or inconsistent Gate catalog evidence")
    if not lines.index(clock) < lines.index(catalog[0]) or not lines.index(catalog[-1]) < lines.index(sdk_history):
        raise ValueError("catalog checks outside standalone startup")
    checkpoints = [clock, sdk_history, cursor, lease, writes, replacement, timing[0], retry, history, notice, demotion, rollback, assistant, admin, direct, channels] + [
        f"remote File owners 2 bytes each {size} published {count} claimed {count}"
        for size, count in [(65536, 0), (131072, 1), (196608, 3)]
    ]
    suffix = ["PASS File owner resumed original session after SIGKILL",
              "PASS whole upload preflight miss and hit",
              "PASS SDK chunked upload resume metadata and dedup through Msg",
              "PASS SDK upload excluded expired File owner and pair recovered",
              "PASS call summary retained ID and PTS across Msg restart",
              "PASS standalone submit receipt lookup via Logic",
              "PASS independent Logic message writer enforced by PostgreSQL",
              "PASS standalone Logic call effect poll with dedicated role",
              "PASS standalone Logic call sweep with dedicated role",
              "PASS Logic executed four SDK existence checks",
              "PASS Logic admin join rolled back membership and announcement on outbox failure",
              "PASS admin join committed notice, PTS and post-join recipients",
              "PASS stalled stats shed duplicate request and concurrent authorized send committed",
              "PASS message counts match PostgreSQL UTC calendar windows",
              "PASS Logic retention after writer replacement preserves live and business keys",
              heads[0],
              "PASS standalone discovery and two File publications",
              "PASS Msg retained one restricted writer session across File and Logic faults",
              "PASS writer outage fails readiness only and recovers",
              "PASS Msg rejected conflicting system account before Gate ingress",
              "multi tcp None phase1,phase2,phase3,phase4,phase5,phase8,phase11,phase12,phase13,phase14,phase33 passed"]
    if (lines[:1] != [f"isolated {profile} release"]
            or lines.count("PASS File owner resumed original session after SIGKILL") != 1
            or lines.count("PASS SDK upload excluded expired File owner and pair recovered") != 1
            or lines.count("PASS call summary retained ID and PTS across Msg restart") != 1
            or lines.count("PASS standalone Logic call effect poll with dedicated role") != 1
            or any(lines.count(marker) != 1 for marker in suffix)
            or lines.count("PASS standalone Logic call sweep with dedicated role") != 1
            or [line for line in lines if line in (clock, sdk_history, cursor, lease, writes, replacement, timing[0], retry, history, notice, demotion, rollback, assistant, admin, direct, channels) or line.startswith("remote File owners")] != checkpoints
            or lines.count("PASS signed HTTPS File downloads and byte ranges on three objects") != 1
            or lines[-len(suffix):] != suffix):
        raise ValueError("incomplete standalone discovery or publication evidence")
    return dict(gates=2, msg=1, logic=1, files=2, catalog_gates=2, catalog_rtc_gates=2, catalog_full_offer_fallback=True, remote_direct=True, remote_channels=True, remote_history=True, sdk_phases=11, sdk_uploads=1, signed_downloads=3, published=4, claimed=3,
                remote_call_sweep=True, delegated_assistant=True, checked_channels=int(heads[0].split()[-1]),
                login_retry_ms=[int(match[1]), int(match[2])])


def verify_recovered_catalog(lines):
    prefix = "PASS recovered Gate catalog"
    expected = [f"{prefix} and full offer fallback gate-{n}" for n in range(2)]
    evidence = [line for line in lines if line.startswith((prefix, "remote projection verified ", recovery.PREFIX))]
    if ([line for line in evidence if line.startswith(prefix)] != expected
            or len(evidence) < 5 or evidence[-3:-1] != expected
            or not evidence[-1].startswith(recovery.PREFIX)
            or not evidence[-4].startswith(recovery.PREFIX)
            or not any(line.startswith("remote projection verified ") for line in evidence[:-4])):
        raise ValueError("missing post-handoff catalog checks or final voter comparison")
    return dict(catalog_gates=2, catalog_full_offer_fallback=True)


def check_preflight(root):
    if (root/"acceptance.status").read_text().splitlines() != STAGES:
        raise ValueError("incomplete preflight")
    evidence = {
        "frozen": ["confirmed route wait outcomes "],
        "timeout": ["confirmed pre-dispatch refusal after ms ", "confirmed one durable retry"],
        "native": ["native refusal and same-connection pong after ", "native rejection without PTS"],
        "archive": ["restored PG backup and replayed archived messages"],
        "migrate": ["['Msg ingress refreshed partition="],
        "remote-projection": ["quorum applied, PostgreSQL projection pending",
                              "lost ACK, SIGKILL, recovered same ID, one commit, read reconciled ",
                              "remote projection verified ",
                              "PASS remote join planning rolled back before Logic projection",
                              "PASS message counts match PostgreSQL UTC calendar windows",
                              "PASS Logic retention after writer replacement preserves live and business keys"],
        "pool": ["routed ingress classified writes on followers", "pre-cut SDK differences verified before projection 16",
                 "stable read cursors, unread advanced from 0 to 2 16", "PASS follower-only bootstrap and ingress reconnect 16"],
    }
    evidence["remote-pg"] = evidence["remote-projection"]
    evidence["remote-routed"] = evidence["remote-projection"] + [
        "directory follower restored ", "directory replacement pools ",
        "PASS restricted Msg writer moved with coordinator and promoted PG"]
    from phase3_file import verify as verify_file, verify_download, verify_directory
    timings = {"file_cases": verify_file((root/"file.log").read_text().splitlines(), root.name)}
    timings["standalone"] = verify_standalone((root/"standalone.log").read_text().splitlines(), root.name)
    timings["directory_case"] = verify_directory((root/"directory.log").read_text().splitlines(), root.name)
    timings["download_cases"] = verify_download((root/"download.log").read_text().splitlines(), root.name)
    for step, markers in evidence.items():
        lines = (root/(step+".log")).read_text().splitlines()
        expected = "PASS coordinator reconnect 16" if step == "pool" else "PASS"
        if (lines[-1:] != [expected] or lines[0] != f"isolated {root.name} release"
                or not recovery.positions(lines, 2)
                or any(sum(line.startswith(m) for line in lines) != 1 for m in markers)):
            raise ValueError(f"incomplete {step}")
        if step in ("remote-projection", "remote-pg", "remote-routed"):
            from directory_fixture import verify_projection_log
            timings[step.replace("-", "_")] = verify_projection_log(
                lines, promotion=step != "remote-projection", catalog=step == "remote-routed")
            if step == "remote-routed":
                from directory_fixture import verify_routed_handoff
                routed = timings["remote_routed"]
                routed.update(verify_routed_handoff(lines, routed["owners"]))
                routed.update(verify_recovered_catalog(lines))
        if step == "pool":
            timings["reconnect"] = reconnect(lines)
        if step in ("timeout", "native"):
            line = next(s for s in lines if s.startswith(markers[0]))
            ms = int(line[len(markers[0]):].removesuffix(" ms"))
            if not 1900 <= ms < 3250:
                raise ValueError(f"unexpected {step} refusal time")
            timings[step+"_refusal_ms"] = ms
    remote_burst = burst((root/"remote-burst.log").read_text().splitlines(), root.name, remote=True)
    hashes = recovery.inputs(root.name)
    faults = recovery.check_faults(root, hashes)
    for case in ("recovery", "capacity"):
        if read(root/case/"inputs.json") != hashes:
            raise ValueError(f"{case} input mismatch")
    verifier = hashlib.sha256(Path(recovery.__file__).read_bytes()).hexdigest()
    if (root/"recovery/verifier.sha256").read_text() != verifier + "  scripts/raft_recovery_release.py\n":
        raise ValueError("recovery verifier changed")
    applied = {case: recovery.verify((root/"recovery"/(case+".log")).read_text().splitlines(),
                                     root.name, case) for case in recovery.CASES}
    if read(root/"recovery/result.json") != dict(profile=root.name, faults=faults, recovery=applied):
        raise ValueError("recovery evidence mismatch")
    capacity = {name: check((root/"capacity"/(name+".log")).read_text().splitlines(), root.name)
                for name, _, check in CAPACITY_CASES}
    if read(root/"capacity/result.json") != dict(profile=root.name, **capacity):
        raise ValueError("capacity evidence mismatch")
    return dict(faults=faults, recovery=applied, capacity=capacity, remote_burst=remote_burst, timings=timings)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    parser.add_argument("--preflight-only", action="store_true")
    args = parser.parse_args()
    if not __debug__ or os.getenv("PYTHONOPTIMIZE") or not re.fullmatch(r"phase3-[0-9]{14}", args.profile):
        parser.error("expected isolated release and enabled assertions")
    root = Path(".artifacts")/args.profile
    check = ["bash", "scripts/raft-phase3.sh", "verify-inputs", args.profile]
    subprocess.run(check, check=True)
    report = dict(profile=args.profile, preflight=check_preflight(root), smoke=check_pair(root, args.profile, 60))
    report["coverage"] = {
        "scope": "regional_raft",
        "independent_logic_business": False,
        "independent_file_transfer": False,
        "four_service_soak": False,
    }
    if not args.preflight_only:
        report["soak"] = check_pair(root, args.profile, 86400)
    report["manifests"] = {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                           for p in (root/"scripts.sha256", root/"builds.sha256", Path(__file__))}
    subprocess.run(check, check=True)
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
