"""Local-only acceptance scenarios, called inside gate_msg_e2e's ExitStack."""
import concurrent.futures
import json
import re
import signal
import socket
import sqlite3
import ssl
import subprocess
import time
import threading
from contextlib import ExitStack


def until(fn, seconds=30):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = fn()
        if value:
            return value
        time.sleep(.15)
    raise TimeoutError(fn)


class Acceptance:
    def __init__(self, tmp, db, args, sdk, env, children, targets, hits,
                 start, start_msg, port, up, balance):
        self.tmp, self.db, self.args, self.sdk, self.env = tmp, db, args, sdk, env
        self.children, self.targets, self.hits = children, targets, hits
        self.start, self.start_msg, self.port, self.up, self.balance = start, start_msg, port, up, balance

    def sql(self, query):
        return subprocess.check_output(
            ["psql", "-XAt", "-v", "ON_ERROR_STOP=1", self.db["DATABASE_URL"], "-c", query],
            env=self.env, cwd=self.tmp, timeout=10, text=True).strip()

    def run(self):
        print(self.args.mode, self.args.acceptance, "clients_per_listener=32",
              "gate_permits=2048/2048 heartbeat_s=10 lease_s=30", flush=True)
        if self.args.acceptance == "interrupt":
            self.interrupt()
        elif self.args.acceptance == "burst":
            self.burst()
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
        print("PASS", flush=True)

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
        script = self.sdk.parents[3] / "scripts/restart-fault-proxy.py"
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
                    "PRIVCHAT_TCP_PORT": str(listener.getsockname()[1])})
                clients.append((d, child, hits))
            until(lambda: all_have("ready"), 55)
            assert all(len(hits) == 3 for _, _, hits in clients)
            hold.set()
            start = time.monotonic()
            try:
                for d, _, _ in clients:
                    (d/"go").touch()
                assert blocked.wait(10), "receiver did not see traffic"
                time.sleep(12)
                fast = sum((d/"acks").exists() for d, _, _ in clients[1:])
                print("unaffected senders finished during hold", fast, flush=True)
            finally:
                resume.set()
            until(lambda: all_have("acks"), 55)
            until(lambda: all_have("verified"), 65)
            rows = []
            for d, child, hits in clients:
                self.hits.extend(hits)
                assert child.wait(timeout=20) == 0
                rows.extend(json.loads((d/"acks").read_text()))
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
            assert fast == 3 and len(rows) == 400 and lat[395] < 1000
            for i in range(len(self.children)-1):
                assert (self.tmp/f"gate-{i}.log").read_text().count("registered at") == 1

    def interrupt(self):
        d = self.tmp
        (d/"interrupt").touch()
        if self.args.raft:
            (d/"raft").touch()
        client = self.start("interrupt.log", [self.sdk], {
            **self.env, "PRIVCHAT_HOST": "127.0.0.1", "PRIVCHAT_GATE_LOAD_DIR": str(d)})
        until(lambda: (d/"ready").exists(), 55)
        self.sql("""CREATE FUNCTION hold_dispatch() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
              IF EXISTS (SELECT 1 FROM privchat_commit_log WHERE id=NEW.event_id
                         AND content->>'content'='gate-interrupt') THEN
                PERFORM pg_sleep(45);
                RAISE EXCEPTION 'interruption test timed out';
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
            log=d/f"raft-{self.args.leader}.log"
            until(lambda: "throttled=true" in log.read_text(),18)
            assert not self.sql(query)
            assert self.sql(f"SELECT wait_event FROM pg_stat_activity WHERE pid={pid}")=="PgSleep"
            print("stalled projector triggered backpressure before failover",flush=True)
        self.children[0].kill()
        assert self.children[0].wait(timeout=8) == -signal.SIGKILL
        # A sleeping SQL statement can outlive its client. Abort this exact
        # fixture backend while still inside the trigger, before any COMMIT.
        self.sql(f"SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE pid={pid} AND wait_event='PgSleep'")
        until(lambda: self.sql(f"SELECT count(*) FROM pg_stat_activity WHERE pid={pid}") == "0")
        if self.args.raft:
            self.sql("DROP TRIGGER hold_dispatch ON privchat_message_dispatch_outbox")
            self.children[0] = self.start_msg()
            for i in range(2):
                until(lambda: (d/f"gate-{i}.log").read_text().count("registered at") >= 2)
            assert client.wait(timeout=40) == 0
            assert self.sql(query) == ack
            print("same ID and PTS after losing leader and uncommitted projection",flush=True)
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
