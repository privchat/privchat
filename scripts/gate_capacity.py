"""Release-only local capacity fixtures. Called inside gate_msg_e2e's isolated stack."""
import concurrent.futures
import errno
import itertools
import json
import re
import shutil
import socket
import ssl
import struct
import subprocess
import threading
import time

from gate_msg_acceptance import until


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


class Capacity:
    def __init__(self, tmp, binary, sdk, env, children, targets, link, url):
        self.tmp, self.sdk, self.env, self.children = tmp, sdk, env, children
        self.targets, self.link, self.url = targets, link, url
        self.ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        self.ctx.check_hostname = False
        self.ctx.load_verify_locations(str(tmp/"certs/server.crt"))
        self.ctx.verify_flags |= getattr(ssl, "VERIFY_X509_PARTIAL_CHAIN", 0)
        self.encoder = binary/"examples/capacity_ping"
        self.sockets = []
        # Keep the OS ephemeral pool free for the SDK, database and other apps.
        self.ports = itertools.cycle(range(18000, 45000))

    def rss(self):
        assert all(p.poll() is None for p in self.children)
        return [int(subprocess.check_output(["ps","-o","rss=","-p",str(p.pid)])) for p in self.children]

    def stats(self, name):
        with (self.tmp/name).open("rb") as f:
            f.seek(max(0, f.seek(0, 2)-262144))
            lines = re.findall(rb"drain [^\n]+", f.read())
        return [int(x) for x in re.findall(rb"=(\d+)", lines[-1])] if lines else []

    def backend(self):
        return self.stats("mono.log" if len(self.targets)==1 else "msg.log")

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

    def ramp(self, pool, count):
        started = time.monotonic()
        while len(self.sockets)<count:
            a = len(self.sockets)
            self.sockets.extend(pool.map(self.connect,
                [self.targets[i%len(self.targets)] for i in range(a,min(a+128,count))]))
        until(lambda: self.backend()[:1]==[count], 12)
        print("connected", count, "ramp_s", round(time.monotonic()-started,2), "rss_KiB", self.rss(), flush=True)

    def connections(self, pool):
        for n in (1000,5000,10000):
            self.ramp(pool,n)
            start = time.monotonic()
            assert sum(pool.map(self.ping,self.sockets)) == n
            print("responses",n,"elapsed_s",round(time.monotonic()-start,3),flush=True)
            assert self.backend()[0] == n
        time.sleep(5)
        assert sum(pool.map(self.ping,self.sockets)) == 10000
        drained = []
        for cycle in range(3):
            if cycle:
                self.ramp(pool,10000)
                assert sum(pool.map(self.ping,self.sockets)) == 10000
            self.close()
            until(lambda:self.backend()==[0,0,0],60)
            for i in range(len(self.children)-1):
                until(lambda:self.stats(f"gate-{i}.log")==[0,0,0],30)
            time.sleep(3)
            drained.append(self.rss())
            print("cycle",cycle+1,"drained_rss_KiB",drained[-1],flush=True)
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
        print("delayed_round_trip_ms",round(1000*lag,1),flush=True)
        assert lag>=.075
        self.link.delay = 0
        self.link.flow.clear()
        try:
            for conn in self.sockets:
                conn.sendall(self.frame)
            until(lambda:self.stats("gate-0.log")[1:2]==[2048], 6)
            with self.connect(self.targets[1]) as healthy:
                assert self.ping(healthy)
        finally:
            self.link.flow.set()
        def response(s):
            try:
                return self.receive(s)
            except (EOFError, ConnectionResetError, ssl.SSLEOFError):
                return False
        ok = sum(pool.map(response,self.sockets))
        print("peak=2048 responses",ok,"closed",2200-ok,flush=True)
        assert ok == 2048
        until(lambda:self.stats("gate-0.log")[1:]==[0,0])
        self.close()
        until(lambda:self.backend()==[0,0,0])
        self.link.cut = True
        try:
            time.sleep(35)
            with self.connect(self.targets[1]) as healthy:
                assert self.ping(healthy)
        finally:
            self.link.cut = False
        until(lambda:(self.tmp/"gate-0.log").read_text().count("registered at")>=2,40)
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

    def run(self, kind, seconds, groups):
        if kind in ("connections", "link"):
            self.frame = bytes.fromhex(subprocess.check_output([self.encoder], text=True))
        print(kind, "listeners",len(self.targets),"initial_rss_KiB",self.rss(),flush=True)
        try:
            with concurrent.futures.ThreadPoolExecutor(32) as pool:
                if kind == "connections":
                    self.connections(pool)
                elif kind == "link":
                    self.pressure(pool)
                else:
                    jobs = [pool.submit(self.groups, seconds if kind=="soak" else 0, j)
                            for j in range(groups)]
                    results = [job.result() for job in jobs]
                    elapsed = max(x[1] for x in results) - min(x[0] for x in results)
                    print("groups",groups,"verified messages/s",round(sum(x[2] for x in results)/elapsed,2))
        finally:
            self.close()
        time.sleep(2)
        until(lambda:self.backend()==[0,0,0],60)
        for i in range(len(self.children)-1):
            until(lambda:self.stats(f"gate-{i}.log")==[0,0,0],30)
        print("PASS drained rss_KiB",self.rss(),flush=True)

    def groups(self, seconds, worker):
        rounds = (seconds+59)//60+1 if seconds else 10
        d = self.tmp/f"group-{worker}"
        d.mkdir()
        log = self.tmp/f"driver-{worker}.log"
        env = {**self.env, "PRIVCHAT_HOST":"127.0.0.1", "PRIVCHAT_PHASES":"phase1",
               "PRIVCHAT_GROUP_DIR":str(d), "PRIVCHAT_GROUP_ROUNDS":str(rounds)}
        if seconds:
            env["PRIVCHAT_GROUP_SOAK"] = "1"
        samples = []
        delay = []
        last = None
        started = time.monotonic()
        with log.open("w") as stream, subprocess.Popen([self.sdk], cwd=self.tmp,env=env,
                stdout=stream,stderr=stream) as driver:
            try:
                for i in range(rounds):
                    marker = d/f"round-{i}"
                    def done():
                        if not marker.exists() and driver.poll() is not None:
                            raise RuntimeError(log.read_text()[-900:])
                        return marker.exists()
                    until(done,180)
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
                    query = f"""SELECT c.server_msg_id,c.pts FROM privchat_commit_log c
                        JOIN privchat_messages m ON m.message_id=c.server_msg_id AND m.pts=c.pts
                        JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=c.pts
                        WHERE c.channel_id={int(channel)} AND c.pts BETWEEN {last-99} AND {last}
                        ORDER BY c.pts"""
                    got = subprocess.check_output(["psql","-XAt",self.url,"-c",query],env=self.env,
                                                  cwd=d,text=True,timeout=15).splitlines()
                    assert got == [f"{mid}|{pts}" for mid,pts,_ in rows]
                    lat = sorted(r[2]/1000 for r in rows)
                    delay.extend(lat)
                    rss = self.rss()
                    samples.append(rss)
                    print(json.dumps(dict(worker=worker,round=i+1,ts=time.time(),submit_ms=submit_ms,
                        verified_ms=verify_ms,p99_ms=lat[98],rss_kib=rss,
                        disk_free_gib=shutil.disk_usage(d).free>>30)),flush=True)
                    if shutil.disk_usage(d).free < 20<<30 or sum(rss)>8*1024*1024:
                        raise RuntimeError("local resource safety stop")
                    marker.unlink()
                assert driver.wait(timeout=60)==0
            finally:
                if driver.poll() is None:
                    driver.kill()
        if seconds:
            assert time.monotonic()-started >= seconds
        delay.sort()
        print("group",len(delay),"verified receiver rows",len(delay)*8,
              "p50/p95/p99_ms",*[delay[len(delay)*p//100-1] for p in (50,95,99)],flush=True)
        assert delay[len(delay)*99//100-1]<1000
        if seconds>=86400:
            import statistics
            for series in zip(*samples):
                growth = statistics.median(series[-60:])-statistics.median(series[60:120])
                print("RSS growth after warmup KiB",growth,flush=True)
                assert growth < 256*1024
        return first, end, len(delay)
