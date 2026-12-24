"""Local-only acceptance scenarios, called inside gate_msg_e2e's ExitStack."""
import concurrent.futures
import json
import os
import re
import signal
import socket
import sqlite3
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
        waits = re.findall(rb"^timeline_wait (head|submit)" + rb" (\d{1,20})"*7 + rb"$", block, re.MULTILINE)
        end=f.tell()
    timings={}
    for kind in ("head", "submit"):
        calls=[(int(q),int(t)) for label,q,t in rpc if label.decode()==kind]
        if calls:
            slowest=max(calls,key=sum)
            timings[kind+"_actor"]={"count":len(calls),
                "slowest_queue_ms":slowest[0]/1000,
                "slowest_execution_ms":slowest[1]/1000,
                "max_queue_ms":max(q for q,_ in calls)/1000,
                "max_execution_ms":max(t for _,t in calls)/1000}
            work=[tuple(map(int,row[1:])) for row in waits if row[0].decode()==kind]
            if work:
                names=("inbound","repair","health","sync","reconnect","command","other")
                stats=timings[kind+"_actor"]
                stats["slow_waits"]=len(work)
                stats["longest_wait_ms"]={k:v/1000 for k,v in zip(names,max(work,key=sum))}
                stats["total_slow_wait_ms"]={k:sum(v)/1000 for k,v in zip(names,zip(*work))}
    return timings,end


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


class Acceptance:
    def __init__(self, tmp, db, args, sdk, env, children, targets, hits,
                 start, start_msg, port, up, balance, promote=None, standby=None):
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
            self.interrupt()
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

    def crash(self):
        d = self.tmp
        paused = self.args.raft and self.args.acceptance == "crash"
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
                raise RuntimeError((d/"driver.log").read_text()[-800:])
            return (d/name).exists()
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
                for path in d.glob("node-*/**/raft.sqlite"):
                    with ExitStack() as stack:
                        db = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
                        stack.callback(db.close)
                        count += db.execute("SELECT count(*) FROM log,state WHERE idx<=applied AND instr(data,?)>0",
                                            (tag.encode(),)).fetchone()[0]
                return count >= 2
            until(applied)
            until(lambda: self.sql("SELECT is_called FROM fault_once") == "t")
            assert not self.sql(query)
        else:
            mid, result = committed()
        (d/"commit-confirmed").touch()
        until(lambda: marker("restart-server"))
        start = time.monotonic()
        gate_loss = self.args.acceptance == "gate"
        victim = self.children[1 if gate_loss else 0]
        if paused:
            assert not self.sql(query)
            print("quorum applied, PostgreSQL projection pending",flush=True)
        victim.kill()
        assert victim.wait(timeout=8) == -signal.SIGKILL
        if paused:
            self.sql("SELECT pg_cancel_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND wait_event='PgSleep' AND pid<>pg_backend_pid()")
        if gate_loss:
            assert set(self.hits) == set(self.targets)
            self.targets.pop(0)
            self.children.remove(victim)
        else:
            self.children[0] = self.start_msg()
            if self.args.mode == "multi":
                for i in range(2):
                    until(lambda: (d/f"gate-{i}.log").read_text().count("registered at") >= 2)
            else:
                until(lambda: self.up(self.targets[0]))
        if paused:
            mid, result = committed()
            assert self.sql("SELECT last_value FROM fault_once") == "2"
            unread = self.sql(f"""SELECT u.unread_count FROM privchat_messages m
                JOIN privchat_user_channels u USING(channel_id)
                WHERE m.message_id={mid} AND u.user_id<>m.sender_id""")
            print("replayed unread", unread,flush=True)
            assert int(unread) >= 1
        previous_hits = len(self.hits)
        (d/"ready.tmp").write_text(mid)
        (d/"ready.tmp").rename(d/"server-restarted")
        print("ready_s", round(time.monotonic()-start, 3), flush=True)
        until(lambda: marker("sender-recovered"), 80)
        print("sender_s", round(time.monotonic()-start, 3), flush=True)
        until(lambda: marker("passed"), 45)
        print("read_s", round(time.monotonic()-start, 3), flush=True)
        assert driver.wait(timeout=30) == 0
        if gate_loss:
            assert set(self.hits[previous_hits:]) == set(self.targets)
        assert (d/"passed").read_text() == mid and self.sql(query) == result
        assert self.sql(f"SELECT count(*) FROM privchat_commit_log WHERE content->>'content'='{tag}'") == "1"
        elapsed = time.monotonic()-start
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
        # The coordinator owns the local client. Capture only fixed stage
        # names and group numbers, never channel or session identifiers.
        path=self.tmp/"metrics"/f"privchat_raft.fixture.local.{self.args.leader}.prom"
        if not path.is_file():
            return {}
        result={}
        for stage, key, group, value in re.findall(
                r'^privchat_raft_(read_index|projection_wait|proposal)_(completed_total|microseconds_total|slow_total|incomplete_total|max_microseconds|retries_total)\{[^}]*group="(\d+)"\} (\d+)$',
                path.read_text(), re.M):
            result.setdefault((group,stage),{})[key]=int(value)
        return result

    def journal_samples(self):
        samples = {}
        for sample in sorted((self.tmp/"metrics").glob("*.prom")):
            report = sample.read_text()
            def total(key):
                return sum(map(int, re.findall(
                    r"^privchat_raft_journal_"+key+r"_total\{[^}]+\} (\d+)$", report, re.M)))
            if total("flushes"):
                samples[sample.name] = (total("flushes"), total("flush_microseconds"), total("parallel_rounds"), total("replayable"))
        return samples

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
            for d, child, _ in clients:
                if child.poll() is not None and not (d/name).exists():
                    raise RuntimeError((self.tmp/(d.name+".log")).read_text()[-700:])
            return all((d/name).exists() for d, _, _ in clients)

        with ExitStack() as stack:
            for i in range(4):
                d = self.tmp/f"burst-{i}"
                d.mkdir()
                if self.args.raft: (d/"raft").touch()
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
            before = self.journal_samples() if self.args.raft else {}
            initial_waits = self.wait_samples() if self.args.raft else {}
            hold.set()
            start = time.monotonic()
            # Observe the SDK's atomic marker rename independently of plan polling.
            # Only count completions actually observed within the fixed window.
            def observe():
                pending = {d/"acks" for d, _, _ in clients[1:]}
                while True:
                    ready = {path for path in pending if path.exists()}
                    remaining = start + 12 - time.monotonic()
                    if remaining < 0:
                        return len(clients) - 1 - len(pending)
                    pending -= ready
                    time.sleep(min(remaining, 0.005 if pending else 12))

            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as timer:
                window = timer.submit(observe)
                try:
                    for d, _, _ in clients:
                        (d/"go").touch()
                    assert blocked.wait(10), "receiver did not see traffic"
                    if self.args.acceptance=="migrate":
                        moved=self.migrate()
                    fast = window.result()
                finally:
                    resume.set()
                print("unaffected senders finished within 12s", fast,
                      "actual_hold_s", round(time.monotonic()-start, 3),
                      "host_load_1m", os.getloadavg()[0], flush=True)
            until(lambda: all_have("acks"), 55)
            until(lambda: all_have("verified"), 65)
            rows = []
            worker_rows = []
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
                    assert all(0 <= read + submit <= elapsed for
                               (read, submit), (_, _, elapsed) in zip(times, batch))
                    for rpc, samples in zip(("get_channel_pts", "submit"), zip(*times)):
                        ordered = sorted(samples)
                        print("burst rpc", d.name, rpc, "sum_s", round(sum(samples)/1e6,3),
                              "p50/p99/max_ms", *[ordered[i]/1000 for i in (49,98,99)],
                              "max_index", samples.index(ordered[-1]), flush=True)
                actor,_ = actor_sample(self.tmp/(d.name+".log"))
                for label,timing in sorted(actor.items()):
                    print("burst actor",d.name,label,"samples",timing["count"],
                          "slowest queue/execution ms",timing["slowest_queue_ms"],
                          timing["slowest_execution_ms"],flush=True)
                    if "slow_waits" in timing:
                        print("burst waits",d.name,label,timing["slow_waits"],
                              "longest_ms",timing["longest_wait_ms"],
                              "total_ms",timing["total_slow_wait_ms"],flush=True)
                worker_rows.append(batch)
                rows.extend(batch)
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
            # Collect diagnostics only after the hold, so slow SQL or log IO
            # cannot accidentally extend the admission window for senders.
            if self.args.raft:
                for (group,stage), current in sorted(self.wait_samples().items()):
                    previous=initial_waits.get((group,stage))
                    if not previous or current.keys()!=previous.keys():
                        continue
                    delta={key:n-previous[key] for key,n in current.items() if key.endswith("_total")}
                    if min(delta.values())<0 or not delta["completed_total"]:
                        continue
                    print("barrier delta",group,stage,"samples",delta["completed_total"],
                          "avg_us",delta["microseconds_total"]//delta["completed_total"],
                          "slow",delta["slow_total"],"incomplete",delta["incomplete_total"],
                          "retries",delta.get("retries_total",0),"process_max_us",current["max_microseconds"],flush=True)
                for name, (flushes, micros, parallel, replayable) in self.journal_samples().items():
                    print("journal", name, "flushes", flushes, "avg_us", micros//flushes,
                          "parallel_group_rounds", parallel, "replayable", replayable, flush=True)
                    if name in before:
                        count, duration, rounds, prior = before[name]
                        if flushes > count and micros >= duration and parallel >= rounds and replayable >= prior:
                            print("journal sample delta", name, "flushes", flushes-count, "avg_us",
                                  (micros-duration)//(flushes-count),
                                  "parallel_group_rounds", parallel-rounds, "replayable", replayable-prior, flush=True)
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
            path = root/f"node-{node}"/"raft.sqlite"
            with sqlite3.connect(f"file:{path}?mode=ro",uri=True) as conn:
                floor,applied = conn.execute("SELECT min(idx)-1, (SELECT applied FROM state) FROM log").fetchone()
                held = [(idx,data) for idx,data in conn.execute(
                    "SELECT idx,data FROM log WHERE idx>? AND idx<=?",(pos,applied))
                    if b"gate-interrupt" in data]
                return floor,held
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

    def interrupt(self):
        d = self.tmp
        (d/"interrupt").touch()
        if self.args.raft:
            (d/"pending-read").touch()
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
            print("SDK verified GetDifference before PostgreSQL COMMIT",flush=True)
            if self.args.archive_stall:
                self.archive_while_stalled()
                (d/"compacted").touch()
                until(lambda: (d/"compacted-read").exists() or client.poll() is not None,10)
                assert (d/"compacted-read").is_file(), (d/"interrupt.log").read_text()[-900:]
                assert (d/"compacted-read").read_text()==ack and not self.sql(query)
                print("SDK reread acknowledged suffix after checkpoint",flush=True)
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
