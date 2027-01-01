"""Release-only local capacity fixtures. Called inside gate_msg_e2e's isolated stack."""
import concurrent.futures
import errno
import itertools
import json
import os
import re
import shutil
import socket
import ssl
import struct
import subprocess
import threading
import time

from gate_msg_acceptance import (
    actor_sample, collect_journal_phases, read_wait_samples, report_journal_phases,
    report_lookup_failures, report_submit_waits, report_wait_deltas, until,
)
from gate_soak_status import check_native_wal, check_hot_pages, check_proposal_lanes, resource_stop


# print can release the GIL between a large JSON payload and its newline.
# Serialize all workers' output, including diagnostics and completion lines.
_output_lock = threading.Lock()


def report_line(*parts, flush=True):
    with _output_lock:
        print(*parts, flush=flush)


def ordered_components(rows):
    # Match latency_us exactly. Stable ties retain the input PTS order.
    if any(len(row) != 5 or any(type(n) is not int or n < 0 for n in row[2:])
           or row[3] + row[4] > row[2] for row in rows):
        raise ValueError("invalid SDK timing components")
    return [[r[3], r[4]] for r in sorted(rows, key=lambda r: r[2])]


def paired_tail(samples):
    """Keep preparation and submit times from the same sends at the P99 boundary."""
    ordered = sorted(samples, key=lambda row: row[0])
    tail = ordered[len(ordered)*99//100-1:]
    total, prepare, submit = tail[0]
    return dict(p99_us=total, prepare_us=prepare, submit_us=submit,
                other_us=total-prepare-submit, tail_samples=len(tail),
                tail_prepare_us=sum(row[1] for row in tail),
                tail_submit_us=sum(row[2] for row in tail),
                at_least_one_second=sum(row[0] >= 1_000_000 for row in ordered))


def _tail_records(path):
    # Keep the scan bounded. Never include partial edge records.
    limit = 1024 * 1024
    with path.open("rb") as log:
        start = max(0, log.seek(0, os.SEEK_END) - limit)
        log.seek(start)
        if start:
            log.readline(limit)
        for line in log.read(limit).splitlines(keepends=True):
            if line.endswith(b"\n"):
                yield line


def driver_events(path):
    from raft_link_watch import classify
    counts = {}
    try:
        for line in _tail_records(path):
            event = classify("driver-0", line.rstrip(b"\r\n"))
            if not event and line.startswith(b"Error: "):
                # Rust main prints Debug for BoxError, possibly including a
                # payload. Export only fixed labels, never the error text.
                event = "unclassified_error"
                for marker, label in (
                    (b"group submit ", "submit_rejected"),
                    (b"duplicate message ID", "duplicate_id"),
                    (b"Elapsed(())", "elapsed"),
                    (b"Timeout", "timeout"),
                    (b"Connection refused", "connection_refused"),
                    (b"Connection reset", "connection_reset"),
                ):
                    if marker in line:
                        event = label
                        break
                if event == "unclassified_error":
                    variant = line[7:].split(b"(", 1)[0].split(None, 1)
                    event = {
                        b"Server": "sdk_server", b"Storage": "sdk_storage",
                        b"Serialization": "sdk_serialization", b"Transport": "sdk_transport",
                        b"Auth": "sdk_auth", b"AuthExpired": "sdk_auth_expired",
                        b"RequestUnanswered": "sdk_unanswered", b"ActorClosed": "sdk_actor_closed",
                        b"InvalidState": "sdk_invalid_state", b"NotConnected": "sdk_disconnected",
                    }.get(variant[0] if variant else None, event)
                    if (event == "sdk_auth" and "注册设备失败".encode() in line
                            and b"deadline" in line.lower()):
                        event = "device_registration_deadline"
                    code = re.match(rb"Error: Server \{ code: ([0-9]{1,10}),", line)
                    if code and int(code[1]) <= 0xffffffff:
                        event = f"sdk_server_{int(code[1])}"
            if event:
                counts[event] = counts.get(event, 0) + 1
    except OSError:
        return None
    return counts


def postgres_errors(path):
    # Context only. Errors from unrelated sessions may share this log.
    counts = {}
    try:
        for line in _tail_records(path):
            if b"ERROR:" not in line:
                continue
            for marker, label in (
                (b"canceling statement due to lock timeout", "lock_timeout"),
                (b"canceling statement due to statement timeout", "statement_timeout"),
                (b"deadlock detected", "deadlock"),
                (b"permission denied", "permission"),
                (b"duplicate key value", "unique_violation"),
            ):
                if marker in line:
                    counts[label] = counts.get(label, 0) + 1
                    break
    except OSError:
        return None
    return counts


def order_failures(path):
    counts = {}
    try:
        for line in _tail_records(path):
            match = re.fullmatch(rb"regional_order_failure (shared|channel|claims|barrier)\n", line)
            if match:
                stage = match[1].decode("ascii")
                counts[stage] = counts.get(stage, 0) + 1
    except OSError:
        return None
    return counts


def voter_events(path):
    # A voter may exec a fresh process after fencing. These markers are
    # evidence of events, not necessarily the reason for the final exit.
    patterns = (
        (b"cannot confirm single-instance advisory lock", "writer_lock_unconfirmed"),
        (b"unresolved shard proposal, fencing coordinator", "shard_fence"),
        (b"regional projection unavailable:", "projection_stopped"),
        (b"retiring regional writer", "writer_retired"),
        (b"cannot restart voter:", "restart_failed"),
        (b"waiting for previous PostgreSQL writer:", "writer_wait"),
        (b"Msg ingress stopped:", "ingress_stopped"),
        (b"panicked at ", "panic"),
        (b"Error: ", "process_error"),
    )
    events = {}
    try:
        for line in _tail_records(path):
            failure = re.fullmatch(
                rb"writer_lock_failure (session_timeout|session_missing|ownership_lost|connection_error|query_error|query_timeout)\n",
                line)
            if failure:
                name = "writer_lock_" + failure[1].decode("ascii")
                events[name] = events.get(name, 0) + 1
                continue
            for marker, name in patterns:
                if marker in line:
                    events[name] = events.get(name, 0) + 1
                    break
    except OSError:
        return None
    return events


def pair_admission_error(groups):
    total = 0
    for group, row in groups.items():
        batches = row.get("channel_batches_total")
        entries = row.get("channel_batch_entries_total")
        if batches is None or entries is None or entries != 2 * batches:
            return f"group {group} missing or inconsistent pair admissions"
        total += batches
    if not total:
        return "channel pairing requested but no pair admitted"
    return None


class Link:
    """A loopback TCP relay on gate-0's internal TLS path only."""
    def __init__(self, stack, target):
        self.delay = 0
        self.flow = threading.Event()
        self.flow.set()
        self.cut = False
        listener = stack.enter_context(socket.socket())
        listener.bind(("127.0.0.1", 0))
        self.port = listener.getsockname()[1]
        listener.listen()
        threading.Thread(target=self.listen, args=(listener, target), daemon=True).start()

    def listen(self, listener, target):
        while True:
            try:
                src, _ = listener.accept()
            except OSError:
                return
            try:
                dst = socket.create_connection(("127.0.0.1", target))
            except OSError:
                src.close()
                continue
            for pair in ((src, dst), (dst, src)):
                threading.Thread(target=self.copy, args=pair, daemon=True).start()

    def copy(self, src, dst):
        try:
            while True:
                data = src.recv(65536)
                if not data or not self.flow.wait(15):
                    break
                if self.cut:
                    continue
                if self.delay:
                    time.sleep(self.delay)
                dst.sendall(data)
        except OSError:
            pass
        finally:
            for sock in (src, dst):
                try:
                    sock.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                sock.close()


def gate_evidence(lines, gate, seeds):
    if len(seeds) not in (1, 2) or len(set(seeds)) != len(seeds):
        raise ValueError("expected one direct or two distinct routed endpoints")
    registered = [line.split(" registered at ")[1] for line in lines
                  if line.startswith(f"Gate gate-{gate} registered at ")]
    slots = sorted(line.split("=")[-1] for line in lines
                   if line.startswith("Gate pool first session slot="))
    terms = [line.split("=")[1] for line in lines if line.startswith("Msg topology term=")]
    if len(registered) != len(seeds) or set(registered) != set(seeds):
        raise ValueError(f"Gate {gate} did not retain original links")
    if slots != [str(i) for i in range(len(seeds))] or any(line.startswith(("Gate link ended", "Gate close unconfirmed"))
                                  for line in lines):
        raise ValueError(f"Gate {gate} lost a link or did not use every slot")
    if len(terms) != len(seeds) or len(set(terms)) != 1 or not re.fullmatch("[1-9][0-9]*", terms[0]):
        raise ValueError(f"Gate {gate} inconsistent registration terms")
    return int(terms[0])


def direct_evidence(root, seeds, leader):
    if len(seeds) != 3 or len(set(seeds)) != 3 or leader not in (1, 2, 3):
        raise ValueError("invalid direct voter endpoints")
    terms = [gate_evidence((root / f"gate-{i}.log").read_text().splitlines(),
                           i, [seeds[leader - 1]]) for i in range(2)]
    if terms[0] != terms[1]:
        raise ValueError("direct Gate terms differ")
    return dict(term=terms[0], leader=leader, slots_per_gate=[1, 1])


class Capacity:
    def __init__(self, tmp, binary, sdk, env, children, targets, link, url, voters=None, leader=None, audit=None):
        self.tmp, self.sdk, self.env, self.children = tmp, sdk, env, children
        self.targets, self.link, self.url = targets, link, url
        self.expiry_probe = None
        self.raft=bool(voters)
        self.voter_ids = sorted(voters or {})
        self.audit=audit
        self.leader=leader
        self.monitored=list(children)
        self.leader_log="mono.log" if len(targets)==1 else "msg.log"
        if voters:
            assert children[0] is voters[leader]
            self.leader_log=f"raft-{leader}.log"
            self.monitored.extend(v for i,v in sorted(voters.items()) if i!=leader)
            report_line("RSS order: coordinator, gates, other Msg nodes by ID",flush=True)
        self.ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        self.ctx.check_hostname = False
        self.ctx.load_verify_locations(str(tmp/"certs/server.crt"))
        self.ctx.verify_flags |= getattr(ssl, "VERIFY_X509_PARTIAL_CHAIN", 0)
        self.encoder = binary/"examples/capacity_ping"
        self.sockets = []
        # Keep the OS ephemeral pool free for the SDK, database and other apps.
        self.ports = itertools.cycle(range(18000, 45000))

    def group_timings(self):
        # Read only at workload boundaries. Dispatch is measured from enqueue
        # and includes queue time. The two durations must not be added.
        phases = {}
        for voter in self.voter_ids:
            path = self.tmp/"metrics"/f"privchat_raft.fixture.local.{voter}.prom"
            if path.is_file():
                collect_journal_phases(phases, path.name, path.read_text())
        return phases, read_wait_samples(self.tmp, self.leader)

    def raft_sample(self):
        # Correlate latency with each projection without reading application data.
        path=self.tmp/"metrics"/f"privchat_raft.fixture.local.{self.leader}.prom"
        if not path.exists():
            return {"sample_missing":True}
        groups={}
        sample={}
        for line in path.read_text().splitlines():
            match=re.fullmatch(r'privchat_raft_(\w+)\{([^}]+)\} (\d+)',line)
            if not match: continue
            key,labels,value=match.groups()
            if key=="sample_timestamp_seconds":
                sample["sample_age_s"]=round(time.time()-int(value),2)
            elif key.startswith("order_wait_"):
                stage = re.fullmatch(r"order_wait_(shared|channel|claims|barrier)_(active|cancelled_total|errors_total|max_microseconds)", key)
                if stage:
                    sample.setdefault("order_wait", {}).setdefault(stage[1], {})[stage[2]] = int(value)
            elif key=="transport_refusals_total":
                direction=re.search(r'direction="(send|receive)"',labels)
                group=re.search(r'group="(\d+)"',labels)
                if direction and group:
                    groups.setdefault(group[1],{})[f"transport_{direction[1]}_refusals_total"]=int(value)
            elif key=="transport_available_bytes":
                direction=re.search(r'direction="(send|receive)"',labels)
                lane=re.search(r'lane="(control|log|snapshot)"',labels)
                if direction and lane:
                    budgets=sample.setdefault("transport_available_bytes",{})
                    budgets.setdefault(direction[1],{})[lane[1]]=int(value)
            elif re.fullmatch(r"(read_index|projection_wait|receipt_admission|proposal|proposal_regular|proposal_delivery)_(active|completed_total|microseconds_total|slow_total|incomplete_total|max_microseconds|retries_total|late_confirmations_total)",key):
                group=re.search(r'group="(\d+)"',labels)
                if group: groups.setdefault(group[1],{})[key]=int(value)
            elif key in ("wal_index_charged_bytes","wal_index_admission_bytes","wal_index_warning","wal_index_throttled",
                         "journal_wal_file_bytes","journal_wal_recovered_tail_bytes","journal_wal_appended_bytes_total","journal_wal_replaced_bytes_total",
                         "channel_batches_total","channel_batch_entries_total","leader_id","term","pending_entries","pending_bytes","oldest_seconds","inflight_reads",
                         "projection_failures_total","projection_deadlines_total","projection_consecutive_failures",
                         "headroom_rejections_total","shard_refusals_total","shard_queue_refusals_total","snapshot_timeouts_total","snapshots_inflight","stall_seconds",
                         "hot_page_retained_bytes","hot_page_limit_bytes","hot_page_pinned_bypasses_total",
                         "hot_page_bytes","journal_read_slots_used","inflight_writes","throttled","projection_warning","disk_throttled","disk_warning","disk_probe_ok","committed_index","applied_index","persisted_index"):
                group=re.search(r'group="(\d+)"',labels)
                if group: groups.setdefault(group[1],{})[key]=int(value)
        sample["groups"]=groups
        # Every voter matters to majority latency. Keep the leader and peers
        # separate: a single slow follower may be outside the committing pair.
        flushes={}
        for voter in self.voter_ids:
            source=self.tmp/"metrics"/f"privchat_raft.fixture.local.{voter}.prom"
            if not source.exists(): continue
            for kind,key,group,n in re.findall(
                r'^privchat_raft_journal_(full|apply|wal_write|wal_sync|wal_replace)_(completed_total|microseconds_total|slow_total|max_microseconds)\{[^}]*group="(\d+)"\} (\d+)$',
                source.read_text(),re.MULTILINE):
                flushes.setdefault(str(voter),{}).setdefault(group,{})[kind+"_"+key]=int(n)
        if flushes: sample["journal_voters"]=flushes
        return sample

    def rss(self):
        assert all(p.poll() is None for p in self.monitored)
        return [int(subprocess.check_output(["ps","-o","rss=","-p",str(p.pid)])) for p in self.monitored]

    def stats(self, name):
        with (self.tmp/name).open("rb") as f:
            f.seek(max(0, f.seek(0, 2)-262144))
            lines = re.findall(rb"drain [^\n]+", f.read())
        return [int(x) for x in re.findall(rb"=(\d+)", lines[-1])] if lines else []

    def backend(self):
        return self.stats(self.leader_log)

    def connect(self, port):
        with socket.socket() as raw:
            raw.settimeout(8)
            raw.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            for _ in range(27000):
                try:
                    raw.bind(("127.0.0.1",next(self.ports)))
                    break
                except OSError as exc:
                    if exc.errno != errno.EADDRINUSE:
                        raise
            else:
                raise RuntimeError("local client ports exhausted")
            raw.connect(("127.0.0.1",port))
            return self.ctx.wrap_socket(raw, server_hostname="localhost")

    def receive(self, conn):
        def exact(n):
            data = bytearray()
            while len(data) < n:
                chunk = conn.recv(n-len(data))
                if not chunk:
                    raise EOFError()
                data.extend(chunk)
            return data
        h = exact(16)
        assert h[2]==2 and h[4:8]==self.frame[4:8], h.hex()
        payload = exact(int.from_bytes(h[8:10],"big")+int.from_bytes(h[10:14],"big"))
        # PongResponse is a FlatBuffers table with a single i64 timestamp.
        body = payload[int.from_bytes(h[8:10],"big"):]
        root = struct.unpack_from("<I", body)[0]
        vtable = root - struct.unpack_from("<i",body,root)[0]
        field = struct.unpack_from("<H",body,vtable+4)[0]
        stamp = struct.unpack_from("<q",body,root+field)[0]
        assert field and abs(time.time()-stamp)<30, body.hex()
        return True

    def ping(self, conn):
        conn.sendall(self.frame)
        return self.receive(conn)

    def advance_ping(self):
        # Request IDs are scoped to a connection. Advance between completed
        # rounds, before workers start, so a late pong cannot satisfy a new ping.
        current = int.from_bytes(self.frame[4:8], "big")
        self.frame = self.frame[:4] + ((current % 0xffffffff) + 1).to_bytes(4, "big") + self.frame[8:]

    def ping_round(self, pool, previous):
        # ramp() assigns sockets round-robin and pool.map preserves input order.
        # Never include a frame, exception text, address or TLS state in this log.
        def probe(index):
            conn = self.sockets[index]
            stage = "send"
            start = time.monotonic()
            try:
                conn.sendall(self.frame)
                stage = "pong"
                return self.receive(conn)
            except (OSError, EOFError) as exc:
                report_line("connection probe failure", "gate", index % len(self.targets),
                            "socket_index", index, "reused", index < previous, "stage", stage,
                            "error", type(exc).__name__,
                            "elapsed_ms", round((time.monotonic() - start) * 1000, 1))
                raise
        return sum(pool.map(probe, range(len(self.sockets))))

    def ramp(self, pool, count):
        started = time.monotonic()
        while len(self.sockets)<count:
            a = len(self.sockets)
            self.sockets.extend(pool.map(self.connect,
                [self.targets[i%len(self.targets)] for i in range(a,min(a+128,count))]))
        try:
            until(lambda: self.backend()[:1]==[count], 12)
        except TimeoutError:
            report_line("ramp timeout",count,"backend",self.backend(),
                  "gates",[self.stats(f"gate-{i}.log") for i in range(len(self.children)-1)],
                  "exit codes",[p.poll() for p in self.monitored],flush=True)
            for i in range(len(self.children)-1):
                log=(self.tmp/f"gate-{i}.log").read_text()
                report_line("gate",i,"registrations",log.count("registered at"),flush=True)
            raise
        report_line("connected", count, "ramp_s", round(time.monotonic()-started,2), "rss_KiB", self.rss(), flush=True)

    def connections(self, pool):
        for n in (1000,5000,10000):
            previous = len(self.sockets)
            self.ramp(pool,n)
            start = time.monotonic()
            self.advance_ping()
            responses = self.ping_round(pool, previous)
            assert responses == n
            report_line("responses",n,"elapsed_s",round(time.monotonic()-start,3),flush=True)
            assert self.backend()[0] == n
        time.sleep(5)
        drained = []
        for cycle in range(3):
            if cycle:
                self.ramp(pool,10000)
            self.advance_ping()
            responses = self.ping_round(pool, 0 if cycle else len(self.sockets))
            report_line("cycle", cycle+1, "responses", responses, flush=True)
            assert responses == 10000
            self.close()
            until(lambda:self.backend()==[0,0,0],60)
            for i in range(len(self.children)-1):
                until(lambda:self.stats(f"gate-{i}.log")==[0,0,0],30)
            time.sleep(3)
            drained.append(self.rss())
            report_line("cycle",cycle+1,"drained_rss_KiB",drained[-1],flush=True)
        # RSS may be retained by the allocator. A second full footprint is not expected.
        assert sum(drained[-1]) < 1.25*sum(drained[0]), drained

    def pressure(self, pool):
        for i in range(2200):
            if i%100==0:
                self.sockets.extend(pool.map(self.connect,[self.targets[0]]*100))
        until(lambda:self.backend()[:1]==[2200])
        self.link.delay = .04
        start = time.monotonic()
        assert self.ping(self.sockets[0])
        lag = time.monotonic()-start
        report_line("delayed_round_trip_ms",round(1000*lag,1),flush=True)
        assert lag>=.075
        self.link.delay = 0
        self.advance_ping()
        self.link.flow.clear()
        try:
            for conn in self.sockets:
                conn.sendall(self.frame)
            # Do not release the relay until the 152 rejected sessions have
            # left Gate as well. An in-flight peak alone can precede admission
            # of the last requests in the burst.
            until(lambda:self.stats("gate-0.log")[:2]==[2048,2048], 6)
            with self.connect(self.targets[1]) as healthy:
                assert self.ping(healthy)
        finally:
            self.link.flow.set()
        released = time.monotonic()
        def response(index):
            start = time.monotonic()
            try:
                return self.receive(self.sockets[index])
            except (EOFError, ConnectionResetError, ssl.SSLEOFError):
                return False
            except socket.timeout:
                report_line("pressure pong timeout", "socket_index", index, "reused", index == 0,
                            "queue_ms", round((start - released) * 1000, 1),
                            "read_ms", round((time.monotonic() - start) * 1000, 1))
                return None
        outcomes=list(pool.map(response, range(len(self.sockets))))
        ok, closed, expired = (outcomes.count(value) for value in (True,False,None))
        report_line("peak=2048 responses",ok,"closed",closed,"timed_out",expired,flush=True)
        assert (ok,closed,expired)==(2048,152,0)
        until(lambda:self.stats("gate-0.log")[1:]==[0,0])
        self.close()
        until(lambda:self.backend()==[0,0,0])
        def registrations():
            return [line for line in (self.tmp/"gate-0.log").read_text().splitlines()
                    if "Gate gate-0 registered at " in line]
        initial = registrations()
        assert len(initial) == 1 and initial[0].endswith(f":{self.link.port}"), initial
        self.link.cut = True
        try:
            time.sleep(35)
            # A discovered direct address must not bypass a fixed relay.
            assert registrations() == initial, registrations()
            with self.connect(self.targets[1]) as healthy:
                assert self.ping(healthy)
        finally:
            self.link.cut = False
        until(lambda:len(registrations()) >= 2,40)
        assert all(line.endswith(f":{self.link.port}") for line in registrations()), registrations()
        report_line("fixed relay retained during interruption and registration recovery", flush=True)
        with self.connect(self.targets[0]) as recovered:
            assert self.ping(recovered)
        assert (self.tmp/"gate-1.log").read_text().count("registered at")==1

    def close(self):
        for s in self.sockets:
            # Abortive close to exercise disconnect storms without consuming
            # the host's local TCP ports for the next cycle.
            s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii",1,0))
            s.close()
        self.sockets.clear()

    def run(self, kind, seconds, groups, group_rounds=10, verify=None):
        latency_errors = []
        if kind in ("connections", "link"):
            self.frame = bytes.fromhex(subprocess.check_output([self.encoder], text=True))
        if kind=="soak": report_line("soak_seconds", seconds, "raft", int(self.raft), flush=True)
        if kind=="soak" and self.raft:
            assert self.audit is not None
            report_line("raft_batch_audit v5",flush=True)
        report_line(kind, "listeners",len(self.targets),"initial_rss_KiB",self.rss(),flush=True)
        try:
            with concurrent.futures.ThreadPoolExecutor(32) as pool:
                if kind == "connections":
                    self.connections(pool)
                elif kind == "link":
                    self.pressure(pool)
                else:
                    measured = self.raft and kind == "group"
                    if measured:
                        phases, waits = self.group_timings()
                    jobs = [pool.submit(self.groups, seconds if kind=="soak" else 0, j, group_rounds)
                            for j in range(groups)]
                    concurrent.futures.wait(jobs)
                    if measured:
                        latest_phases, latest_waits = self.group_timings()
                        report_wait_deltas(waits, latest_waits)
                        report_journal_phases(phases, latest_phases)
                    failures = [(i, job.exception()) for i, job in enumerate(jobs) if job.exception()]
                    if failures:
                        for i, error in failures:
                            report_line("group failed", i, type(error).__name__, flush=True)
                        raise failures[0][1]
                    results = [job.result() for job in jobs]
                    # Preserve correctness evidence even if a completed group
                    # missed its latency objective. Never retry or drop samples.
                    latency_errors = [
                        f"group {worker} P99 {result[3]:.3f} ms exceeds limit"
                        for worker, result in enumerate(results) if result[3] >= 1000
                    ]
                    for error in latency_errors:
                        report_line("capacity failed",error,flush=True)
                    elapsed = max(x[1] for x in results) - min(x[0] for x in results)
                    if self.raft and kind=="group":
                        report_submit_waits(self.tmp)
                        sample = self.raft_sample()
                        report_line("channel batch admissions by group (batches, entries)",
                                    {group: (row.get("channel_batches_total"), row.get("channel_batch_entries_total"))
                                     for group, row in sample.get("groups", {}).items()})
                        if os.getenv("PRIVCHAT_RAFT_CHANNEL_BATCH") == "1":
                            error = pair_admission_error(sample.get("groups", {}))
                            if error:
                                report_line("capacity failed", error)
                                latency_errors.append(error)
                    report_line("groups",groups,"verified messages/s",round(sum(x[2] for x in results)/elapsed,2))
        except Exception:
            # Preserve only aggregate counters before tearing down the isolated stack.
            report_line("capacity failure",kind,"load",os.getloadavg(),"sockets",len(self.sockets),
                  "exits",[p.poll() for p in self.monitored],"backend",self.backend(),flush=True)
            for i in range(len(self.children)-1):
                name=f"gate-{i}.log"
                with (self.tmp/name).open("rb") as log:
                    registrations = failures = deadlines = 0
                    for line in log:
                        registrations += b"registered at" in line
                        failures += b"request failed:" in line
                        deadlines += b"Gate request deadline" in line
                report_line("gate",i,"registrations",registrations,"drain",self.stats(name),
                            "request_failures", failures, "deadlines", deadlines, flush=True)
            report_lookup_failures(self.tmp, kind)
            if self.raft:
                report_line("voter log events", {node: voter_events(self.tmp/f"raft-{node}.log")
                                                  for node in self.voter_ids})
                report_line("order failures in coordinator log tail", order_failures(self.tmp/self.leader_log))
                report_line("raft", self.raft_sample(), flush=True)
            raise
        finally:
            self.close()
        time.sleep(2)
        until(lambda:self.backend()==[0,0,0],60)
        for i in range(len(self.children)-1):
            until(lambda:self.stats(f"gate-{i}.log")==[0,0,0],30)
        report_line("PASS drained rss_KiB",self.rss(),flush=True)
        if verify is not None:
            verify()
        if latency_errors:
            raise AssertionError(", ".join(latency_errors))

    def verify_group_batch(self, directory, channel, rows, soak):
        """SDK reads may include the applied WAL suffix before SQL can see it."""
        first, last = rows[0][1], rows[-1][1]
        expected = [f"{mid}|{pts}" for mid, pts, *_ in rows]
        if len(set(mid for mid, *_ in rows)) != len(rows):
            raise AssertionError("duplicate acknowledged message ID in batch")
        # Both indexed ranges must agree in one snapshot. A join on message
        # ID alone can hide another row at the same PTS or borrow a message
        # from another channel. The outbox has a unique FK to the commit.
        # Group batches use wire Group=2 in the commit and DB Group=1
        # in the outbox. Event kind 1 is a new message.
        bounds = f"channel_id={int(channel)} AND pts BETWEEN {int(first)} AND {int(last)}"
        registry_join = registry_check = ""
        if getattr(self, "verify_logic_registry", False):
            # Check each acknowledged message in this snapshot. Extra registry
            # entries for one commit duplicate the row and also fail comparison.
            registry_join = f"""LEFT JOIN (
                SELECT server_msg_id,pts,sender_id FROM privchat_client_msg_registry
                WHERE {bounds} AND decision='accepted'
            ) r ON (r.server_msg_id,r.pts,r.sender_id)=(c.server_msg_id,c.pts,c.sender_id)"""
            registry_check = "WHEN r.server_msg_id IS NULL THEN 'missing_logic_registry'"
        query = f"""WITH commits AS (
                SELECT id,server_msg_id,pts,sender_id,channel_id,channel_type,server_timestamp
                FROM privchat_commit_log WHERE {bounds}
            ), messages AS (
                SELECT message_id,pts,sender_id,created_at FROM privchat_messages WHERE {bounds}
            )
            SELECT CASE
                WHEN count(*) OVER (PARTITION BY coalesce(c.pts,m.pts)) > 1 THEN 'duplicate_pts'
                WHEN c.id IS NULL THEN 'missing_commit'
                WHEN m.message_id IS NULL THEN 'missing_message'
                WHEN (m.message_id,m.sender_id,m.created_at) IS DISTINCT FROM
                     (c.server_msg_id,c.sender_id,c.server_timestamp) THEN 'message_mismatch'
                WHEN c.channel_type IS DISTINCT FROM 2 THEN 'commit_type'
                WHEN o.event_id IS NULL THEN 'missing_dispatch'
                WHEN (o.pts,o.channel_id,o.channel_type,o.sender_id,o.event_kind) IS DISTINCT FROM
                     (c.pts,c.channel_id,1,c.sender_id,1) THEN 'dispatch_mismatch'
                {registry_check}
                ELSE c.server_msg_id::text END, coalesce(c.pts,m.pts)
            FROM commits c FULL JOIN messages m ON m.pts=c.pts
            LEFT JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id
            {registry_join}
            ORDER BY coalesce(c.pts,m.pts)"""

        def read():
            return subprocess.check_output(
                ["psql", "-XAt", self.url, "-v", "ON_ERROR_STOP=1", "-c", query],
                env=self.env, cwd=directory, text=True, timeout=15).splitlines()

        # The soak already requires a bounded three-voter and SQL cursor
        # barrier per batch. Reuse that same observation before the SQL join.
        audit = self.audit(self.raft_sample) if self.raft and soak else None
        got = read()
        if self.raft and not soak and len(got) < len(expected) and got == expected[:len(got)]:
            # Keep the short capacity fast path. Only a strict prefix can be
            # explained by asynchronous projection within one ordered channel.
            audit = self.audit(self.raft_sample)
            got = read()
        if got != expected:
            mismatch = next((i for i, (a, b) in enumerate(zip(got, expected)) if a != b),
                            min(len(got), len(expected)))
            reason = "short_prefix" if mismatch == len(got) else "unexpected_row"
            if mismatch < len(got):
                tag = got[mismatch].partition("|")[0]
                if tag in {"duplicate_pts", "missing_commit", "missing_message",
                           "message_mismatch", "commit_type", "missing_dispatch", "dispatch_mismatch"}:
                    reason = tag
            raise AssertionError(f"SQL batch mismatch expected={len(expected)} got={len(got)} "
                                 f"first_offset={mismatch} fenced={audit is not None} reason={reason}")
        return audit

    def groups(self, seconds, worker, group_rounds):
        rounds = (seconds+59)//60+1 if seconds else group_rounds
        d = self.tmp/f"group-{worker}"
        d.mkdir()
        log = self.tmp/f"driver-{worker}.log"
        env = {**self.env, "PRIVCHAT_HOST":"127.0.0.1", "PRIVCHAT_PHASES":"phase1",
               "PRIVCHAT_RPC_TIMING":"1", "PRIVCHAT_GROUP_DIR":str(d), "PRIVCHAT_GROUP_ROUNDS":str(rounds)}
        if seconds:
            env["PRIVCHAT_GROUP_SOAK"] = "1"
        samples = []
        delay = []
        # Only the fixed short gate retains per-send pairs (no IDs or payloads).
        pairs = [] if not seconds and rounds == 10 else None
        last = None
        log_offset = 0
        started = time.monotonic()
        with log.open("w") as stream, subprocess.Popen([self.sdk], cwd=self.tmp,env=env,
                stdout=stream if self.expiry_probe is None else subprocess.DEVNULL,
                stderr=stream) as driver:
            try:
                for i in range(rounds):
                    marker = d/f"round-{i}"
                    def done():
                        if not marker.exists() and driver.poll() is not None:
                            raise RuntimeError(f"group {worker} driver exit {driver.returncode} before batch {i+1}")
                        return marker.exists()
                    try:
                        until(done,180)
                    except (TimeoutError, RuntimeError):
                        # Preserve only numeric progress and fixed fixture labels.
                        # The temporary driver directory is deleted during teardown.
                        with log.open("rb") as f:
                            f.seek(max(0, f.seek(0, 2)-65536))
                            progress = re.findall(
                                rb"^soak batch=%d (?:stage=submit|sender=(?:alice|bob|charlie|member3) acks=\d+|reader=\d+ stage=verify)$" % i,
                                f.read(), re.MULTILINE)
                        report_line("capacity timeout or exit", worker, i+1, "load", os.getloadavg(),
                              "exit", driver.poll(), "driver_events", driver_events(log),
                              "pg_tail", postgres_errors(self.tmp/"postgres.log"), "progress", [p.decode() for p in progress[-29:]], flush=True)
                        raise
                    channel,submit_ms,verify_ms,rows = json.loads(marker.read_text())
                    if i==0:
                        first = time.monotonic()-verify_ms/1000
                    end = time.monotonic()
                    assert len(rows)==100
                    rows.sort(key=lambda r:r[1])
                    if last is not None:
                        assert rows[0][1]==last+1, "PTS discontinuity across batches"
                    last = rows[-1][1]
                    assert last-rows[0][1]==99 and len(set(r[1] for r in rows))==100
                    audit = self.verify_group_batch(d, channel, rows, bool(seconds))
                    lat = sorted(r[2]/1000 for r in rows)
                    delay.extend(lat)
                    rss = self.rss()
                    samples.append(rss)
                    extra={"load_1m":round(os.getloadavg()[0],2)}
                    # Keep diagnostics bounded; a noisy SDK log must not inflate
                    # process memory. Missing samples are visible via count.
                    actor,log_offset=actor_sample(log,log_offset)
                    extra.update(actor)
                    if all(len(row)==5 for row in rows):
                        for field,idx in [("get_pts",3),("submit_rpc",4)]:
                            durations=sorted(row[idx]/1000 for row in rows)
                            extra[field+"_p99_ms"]=durations[98]
                            extra[field+"_max_ms"]=durations[-1]
                        if pairs is not None:
                            pairs.extend(tuple(row[2:5]) for row in rows)
                        slow=max(rows,key=lambda row:row[2])
                        extra["slowest_ms"]=[slow[idx]/1000 for idx in (2,3,4)]
                    if seconds:
                        extra["driver_rss_kib"]=int(subprocess.run(
                            ["ps","-o","rss=","-p",str(driver.pid)],capture_output=True,
                            text=True).stdout.strip() or 0)
                    if self.raft or getattr(self, "verify_logic_registry", False):
                        # Keep only sorted durations for independent per-worker
                        # quantiles in short, sustained and day-long runs.
                        extra["latency_us"] = sorted(row[2] for row in rows)
                    if self.raft:
                        if seconds:
                            extra["components_us"] = ordered_components(rows)
                            extra["sql_verified_rows"] = len(rows)
                            extra["raft_audit"],extra["projection_sample"]=audit
                            group_count = len(extra["raft_audit"]["target"])
                            check_native_wal(extra["projection_sample"], group_count)
                            check_hot_pages(extra["projection_sample"], group_count)
                            check_proposal_lanes(extra["projection_sample"], group_count)
                        else:
                            extra["projection_sample"]=self.raft_sample()
                        extra["raft_journal_bytes"]=sum(f.stat().st_size for f in self.tmp.glob("node-*/**/raft.wal") if f.is_file())
                        extra["raft_segments"]=sum(1 for _ in (self.tmp/"archive").glob("*.raft"))
                    if seconds and self.raft:
                        extra["driver_elapsed_ms"] = int((time.monotonic() - started) * 1000)
                    free = shutil.disk_usage(d).free
                    report_line(json.dumps(dict(**extra, worker=worker,round=i+1,ts=time.time(),submit_ms=submit_ms,
                        verified_ms=verify_ms,p99_ms=lat[98],rss_kib=rss,
                        disk_free_bytes=free,disk_free_gib=free>>30)),flush=True)
                    reason = resource_stop(free, rss)
                    if reason:
                        raise RuntimeError(f"local resource safety stop {reason}")
                    marker.unlink()
                    if self.expiry_probe is not None and i == 0:
                        # First batch proves all accounts authenticated. Wait beyond
                        # TTL and verifier leeway, then break only client connections.
                        time.sleep(30)
                        clients, audit_login = self.expiry_probe
                        audit_login(1)
                        assert len(clients) == 12
                        for client in clients:
                            client.shutdown(socket.SHUT_RDWR)
                        report_line("expired client connections cut", 12, flush=True)
                delay.sort()
                p50,p95,p99 = [delay[len(delay)*p//100-1] for p in (50,95,99)]
                if pairs is not None and len(pairs) == len(delay):
                    report_line("paired latency worker", worker, json.dumps(paired_tail(pairs)))
                report_line("group",len(delay),"verified receiver rows",len(delay)*8,
                      "p50/p95/p99_ms",p50,p95,p99,"worker",worker,flush=True)
                status = driver.wait(timeout=60)
                if self.expiry_probe is not None:
                    self.expiry_probe[1](2)
                    keys = ["alice", "bob", "charlie"] + [f"member{j}" for j in range(3, 12)]
                    with log.open("rb") as records:
                        renewed = [key for line in records for key in re.findall(
                            rb"fixture renewed expired access for ([a-zA-Z0-9_]+)\b", line)]
                    counts = {key: renewed.count(key.encode()) for key in keys}
                    if len(renewed) != len(keys) or any(n != 1 for n in counts.values()):
                        raise RuntimeError(f"expected one renewal per account, total={len(renewed)} counts={counts}")
                    report_line("PASS expired soak renewals", len(renewed), flush=True)
                if status:
                    report_line("group driver exit",worker,status,flush=True)
                    raise RuntimeError(f"group {worker} driver exit {status}")
            finally:
                if driver.poll() is None:
                    driver.kill()
        if seconds:
            assert time.monotonic()-started >= seconds
        if seconds>=86400:
            import statistics
            for series in zip(*samples):
                growth = statistics.median(series[-60:])-statistics.median(series[60:120])
                report_line("RSS growth after warmup KiB",growth,flush=True)
                assert growth < 256*1024
        return first, end, len(delay), p99
