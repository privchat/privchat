"""Separate local failover load. Never inject faults into a standard soak."""
from collections import Counter
import math
import re
import signal
import socket
import threading
import time

from gate_msg_acceptance import until
from gate_capacity import Link


class ObservedLink(Link):
    """Track loopback TCP identities across a cut without decrypting TLS."""
    def __init__(self, stack, target):
        self.lock = threading.Lock()
        self.live = set()
        super().__init__(stack, target)

    def copy(self, src, dst):
        try:
            inbound = src.getsockname()[1] == self.port
        except OSError:
            return
        if not inbound:
            return super().copy(src, dst)
        with self.lock:
            self.live.add(src)
        try:
            super().copy(src, dst)
        finally:
            with self.lock:
                self.live.discard(src)

    def sockets(self):
        with self.lock:
            return {s for s in self.live if s.fileno() >= 0}


class Isolation:
    def __init__(self, stack, targets, healthy, victim):
        self.clients = [ObservedLink(stack, port) for port in targets]
        self.ports = [link.port for link in self.clients]
        self.healthy, self.victim = healthy, victim

    def cut(self, tmp):
        count = len(self.clients)
        self.kept = self.healthy.sockets()
        lost = self.victim.sockets()
        assert len(self.kept) == len(lost) == count
        self.before = [client.sockets() for client in self.clients]
        assert all(len(group) == 3 for group in self.before), list(map(len, self.before))
        for s in lost:
            s.shutdown(socket.SHUT_RDWR)
        until(lambda: all((tmp/f"gate-{i}.log").read_text().count("registered at") == 3
                          for i in range(count)), 15)
        until(lambda: all(len(client.sockets()) == 3 and len(client.sockets() & old) in (1, 2)
                          for client, old in zip(self.clients, self.before)), 30)
        self.survivors = [c.sockets() & old for c, old in zip(self.clients, self.before)]
        self.verify()

    def verify(self):
        assert self.kept <= self.healthy.sockets(), "healthy Msg connection replaced"
        assert len(self.healthy.sockets()) == 2 * len(self.clients)
        assert not self.victim.sockets()
        for client, old, kept in zip(self.clients, self.before, self.survivors):
            assert client.sockets() & old == kept and len(client.sockets()) == 3
        print("pool isolation: healthy links", len(self.kept), "surviving SDK sockets",
              sum(map(len, self.survivors)), "of", 3 * len(self.clients), flush=True)


def exercise(tmp, sdk, env, targets, start, children, sql, start_msg, change_topology=None, width=1, isolation=None):
    peers = []
    for i, port in enumerate(targets):
        path = tmp / f"resumption-{i}"
        path.mkdir()
        child = start(path.name + ".log", [sdk], {
            **env, "PRIVCHAT_HOST": "127.0.0.1", "PRIVCHAT_TCP_PORT": str(port),
            "PRIVCHAT_RAFT_RECONNECT_DIR": str(path), "TMPDIR": str(path)})
        peers.append((path, child))

    def reached(name):
        for path, child in peers:
            if child.poll() not in (None, 0):
                print("clients at each checkpoint", {
                    key: sum((p / key).exists() for p, _ in peers)
                    for key in ("ready","pending","authenticated","difference","recovered")
                }, flush=True)
                for log in tmp.glob("raft-*.log"):
                    data = log.read_bytes()
                    print(log.name, {key: data.count(key.encode()) for key in (
                        "submit policy barrier timed out", "journal read waiting",
                        "projection deadline", "journal reader unavailable",
                        "write suffix fallback", "write prefix changed", "no permits available",
                        "global write dependency", "write reader busy")}, flush=True)
                raise RuntimeError(f"{path.name} failed waiting for {name}: "
                                   + (tmp / (path.name + ".log")).read_text()[-500:])
        return all((path / name).is_file() for path, _ in peers)

    def signal_all(name):
        for path, _ in peers:
            (path / name).touch()

    until(lambda: reached("ready"), 75)
    if change_topology:
        change_topology()
    if isolation:
        isolation.cut(tmp)
    initial = width + int(isolation is not None)
    prefix = [tuple(map(int, (p / "ready").read_text().split("|"))) for p, _ in peers]
    channels = {channel for channel, _, _ in prefix}
    ids = ",".join(f"({channel},{bob})" for channel, bob, _ in prefix)
    counts = f"""SELECT r.channel_id,r.user_id,r.last_read_pts,u.unread_count
        FROM privchat_channel_read_cursor r JOIN privchat_user_channels u USING(channel_id,user_id)
        WHERE (r.channel_id,r.user_id) IN ({ids})"""
    previous = {channel: 0 for channel in channels}
    def check_cursors():
        rows = [tuple(map(int, row.split("|"))) for row in sql(counts).splitlines()]
        assert sorted(row[:3] for row in rows) == sorted(prefix), "read cursor changed"
        for channel, _, _, unread in rows:
            assert previous[channel] <= unread <= 2, (channel, previous[channel], unread)
            previous[channel] = unread
        return all(n == 2 for n in previous.values())

    assert len(channels) == len(peers)
    base = "FROM privchat_commit_log WHERE content->>'content'="
    until(lambda: int(sql(f"SELECT count(*) {base}'storm-prefix'")) == len(peers))
    # Freeze the first pending projection in each active group. No durable
    # trigger override on restart. Sequence increments survive rollback.
    sql("""CREATE SEQUENCE storm_hold;
        CREATE FUNCTION pause_storm() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF NEW.content->>'content'='storm-pending' AND nextval('storm_hold')<=2 THEN
                PERFORM pg_sleep(60);
                RAISE EXCEPTION 'fixture projection not released';
            END IF;
            RETURN NEW;
        END $$;
        CREATE TRIGGER pause_storm BEFORE INSERT ON privchat_commit_log
        FOR EACH ROW EXECUTE FUNCTION pause_storm()""")
    check_cursors()
    assert not any(previous.values())
    signal_all("go")
    until(lambda: reached("pending"), 20)
    assert sql("SELECT is_called FROM storm_hold") == "t"
    assert sql(f"SELECT count(*) {base}'storm-pending'") == "0"
    for i in range(len(peers)):
        log = (tmp / f"gate-{i}.log").read_text()
        assert log.count("registered at") == initial
        if width > 1:
            for slot in range(width):
                assert f"Gate pool first session slot={slot}" in log
    if isolation:
        isolation.verify()
    print("pre-cut SDK differences verified before projection", len(peers), flush=True)
    check_cursors()
    assert not any(previous.values())
    t0 = time.monotonic()
    server = children[0]
    server.kill()
    assert server.wait(timeout=5) == -signal.SIGKILL
    signal_all("cut")
    sql("SELECT setval('storm_hold', 2)")
    sql("SELECT pg_cancel_backend(pid) FROM pg_stat_activity WHERE datname=current_database() "
        "AND wait_event='PgSleep' AND pid<>pg_backend_pid()")

    # Measure events concurrently with election, including early registrations.
    samples = {key: {} for key in ("registered", "authenticated", "difference", "recovered")}
    sample_at = 0
    while not reached("recovered") or any(len(v) != len(peers) for v in samples.values()):
        now = time.monotonic() - t0
        assert now < 75, samples
        for i, (path, _) in enumerate(peers):
            registered = (tmp / f"gate-{i}.log").read_text().count("registered at")
            assert registered <= initial + width, "unexpected extra registration"
            if registered == initial + width:
                samples["registered"].setdefault(i, now)
            for name in ("authenticated", "difference", "recovered"):
                if (path / name).is_file():
                    samples[name].setdefault(i, now)
        if children[0] is server and samples["registered"]:
            children[0] = start_msg()
        if now >= sample_at:
            check_cursors()
            sample_at = now + .2
        time.sleep(.01)
    transitions = set()
    for i in range(len(peers)):
        log = (tmp / f"gate-{i}.log").read_text()
        terms = list(map(int, re.findall(r"Msg topology term=(\d+)", log)))
        before, after = terms[0], terms[-1]
        assert terms == [before] * initial + [after] * width, terms
        assert 0 < before < after, (i, before, after)
        transitions.add((before, after))
    assert len(transitions) == 1, transitions
    print("all Gates observed coordinator terms", transitions, flush=True)
    for name, times in samples.items():
        print(name, "per second", dict(sorted(Counter(map(int, times.values())).items())),
              "last_s", round(max(times.values()), 3), flush=True)

    expected = []
    diff_us, submit_us = [], []
    for p, child in peers:
        assert child.wait(timeout=20) == 0
        channel, mid, pts = map(int, (p / "pending").read_text().split("|"))
        after, next_pts, us = map(int, (p / "recovered").read_text().split("|"))
        assert next_pts == pts + 1 and mid != after
        expected.extend([(channel, mid, pts), (channel, after, next_pts)])
        diff_us.append(int((p / "difference").read_text()))
        submit_us.append(us)
    assert {r[0] for r in expected} == channels
    for label, values in (("difference", diff_us), ("submit", submit_us)):
        print(label, "samples", len(values), "p99_ms",
              sorted(values)[math.ceil(.99 * len(values)) - 1] / 1000)
    query = """SELECT c.channel_id,c.server_msg_id,c.pts FROM privchat_commit_log c
        JOIN privchat_messages m ON m.message_id=c.server_msg_id AND m.pts=c.pts
        JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=c.pts
        WHERE c.content->>'content' IN ('storm-pending','storm-after')"""
    until(lambda: sorted(tuple(map(int, row.split("|"))) for row in sql(query).splitlines())
          == sorted(expected), 20)
    until(check_cursors, 15)
    print("stable read cursors, unread advanced from 0 to 2", len(peers), flush=True)
