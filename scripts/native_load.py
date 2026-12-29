"""Measure authenticated loopback SendMessage ACKs separately from SDK and SQL work."""
import hashlib
import json
import subprocess
import time
from contextlib import ExitStack

from gate_capacity import Capacity
from gate_msg_acceptance import until


def receipts(rows, count):
    if len(rows) != count or not rows:
        raise ValueError("incomplete native acknowledgments")
    seen = set()
    for i, (pts, mid, elapsed) in enumerate(rows):
        if (not all(type(x) is int for x in (pts, mid, elapsed)) or pts <= 0 or mid <= 0
                or elapsed < 0 or pts != rows[0][0] + i or mid in seen):
            raise ValueError("invalid native sequence, ID or latency")
        seen.add(mid)
    return [f"{mid}|{pts}" for pts, mid, _ in rows]


def failure_snapshot(root, monitored, workers):
    """Retain counters before fixture cleanup without copying credentials or payloads."""
    markers = {
        "leaders": b"regional leader node=",
        "registrations": b" registered at ",
        "disconnects": b"upstream_disconnect",
        "fences": b"fencing coordinator",
        "projection_errors": b"raft projection failed:",
        "panics": b"panicked at ",
    }
    logs = {}
    for role in ("gate", "raft"):
        for path in sorted(root.glob(role + "-*.log")):
            if not path.stem[len(role) + 1:].isdigit():
                continue
            counts = dict.fromkeys(markers, 0)
            try:
                with path.open("rb") as lines:
                    for line in lines:
                        for key, token in markers.items():
                            counts[key] += line.count(token)
            except OSError:
                counts = None
            logs[path.stem] = counts
    return dict(logs=logs, server_exit=[p.poll() for p in monitored],
                sender_exit=[p.poll() for _, p in workers])


class NativeCapacity(Capacity):
    def run(self, kind, seconds, groups, group_rounds=10, verify=None):
        count = group_rounds * 100
        if kind != "group" or not 1 <= group_rounds <= 100:
            raise ValueError("expected 1–100 rounds per sender")
        workers = []
        with ExitStack() as stack:
            def stop(child):
                if child.poll() is None:
                    child.kill()
                child.wait()

            for i in range(groups):
                path = self.tmp / f"native-{i}"
                path.mkdir()
                port = self.targets[i % len(self.targets)]
                child = subprocess.Popen([self.sdk, str(port), self.env["PRIVCHAT_SPKI_PINS"], str(count)],
                                         cwd=path, env=self.env)
                stack.callback(stop, child)
                workers.append((path, child))

            def report_failure(exc_type, exc, traceback):
                if exc_type is not None:
                    try:
                        print("native failure", json.dumps(
                            failure_snapshot(self.tmp, self.monitored, workers)), flush=True)
                    except Exception as error:
                        print("native diagnostics unavailable", type(error).__name__, flush=True)

            # Run before ExitStack stops the remaining workers.
            stack.push(report_failure)

            def ready():
                if any(child.poll() is not None for _, child in workers):
                    raise RuntimeError("native setup failed")
                return all((path / "ready").exists() for path, _ in workers)

            until(ready, 40)
            start = time.monotonic()
            (self.tmp / "go").touch()
            for _, child in workers:
                if child.wait(timeout=600):
                    raise RuntimeError("native send failed")
            duration = time.monotonic() - start
        samples = []
        channels = set()
        for path, _ in workers:
            channel = int((path / "ready").read_text())
            if channel in channels or channel <= 0:
                raise ValueError("expected distinct groups")
            channels.add(channel)
            rows = json.loads((path / "acks.json").read_text())
            expected = receipts(rows, count)
            query = f"""SELECT c.server_msg_id,c.pts FROM privchat_commit_log c
                JOIN privchat_messages m ON m.message_id=c.server_msg_id AND m.pts=c.pts
                JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=c.pts
                WHERE c.channel_id={channel} AND c.pts BETWEEN {rows[0][0]} AND {rows[-1][0]}
                ORDER BY c.pts"""

            def projected():
                return subprocess.check_output(["psql", "-XAt", self.url, "-c", query],
                                               env=self.env, text=True, timeout=10).splitlines() == expected

            until(projected, 20)
            samples.extend(row[2] for row in rows)
        if self.raft:
            verify()
        if any(p.poll() is not None for p in self.monitored):
            raise RuntimeError("server exited during measurement")
        samples.sort()
        print("native ACK", json.dumps(dict(
            sender_sha256=hashlib.sha256(self.sdk.read_bytes()).hexdigest(),
            listeners=len(self.targets), voters=len(self.voter_ids), senders=groups,
            messages=len(samples), messages_per_second=round(len(samples)/duration, 2),
            latency_ms={str(p): samples[len(samples)*p//100-1]/1000 for p in (50, 95, 99, 100)}
        )), flush=True)
