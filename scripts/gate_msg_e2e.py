"""Isolated SDK smoke. No application credentials or existing databases used."""
import sqlite3
import argparse, base64, hashlib, json, os, secrets, signal, socket, subprocess, tempfile, threading, time
from pathlib import Path
from contextlib import ExitStack

parser = argparse.ArgumentParser()
parser.add_argument("mode", choices=["monolith", "multi"])
parser.add_argument("--transport", choices=["tcp","websocket","quic"], default="tcp")
parser.add_argument("--phases", default="phase1,phase2,phase3,phase4,phase5,phase8,phase11,phase12,phase13,phase14")
parser.add_argument("--proxy",choices=["v1","v2","xff"])
parser.add_argument("--restart", action="store_true")
parser.add_argument("--db-tests",action="store_true")
parser.add_argument("--acceptance", choices=["load", "crash", "gate", "stall", "burst", "interrupt"])
parser.add_argument("--capacity", choices=["connections","link","group","soak"])
parser.add_argument("--groups", type=int, default=1, choices=range(1,9))
parser.add_argument("--seconds", type=int, default=86400)
parser.add_argument("--raft-groups",type=int,choices=[1,2,4,8,16],default=1)
parser.add_argument("--replace-leader", action="store_true")
parser.add_argument("--replace-voter", action="store_true")
parser.add_argument("--restart-all", action="store_true")
parser.add_argument("--pg-failover", action="store_true")
parser.add_argument("--quorum-loss", action="store_true")
parser.add_argument("--raft", action="store_true")
parser.add_argument("--raft-release", action="store_true", help="use dedicated target/raft/release builds")
args = parser.parse_args()
if args.replace_leader: args.replace_voter=True
if args.raft_release or args.raft_groups>1 or args.replace_voter: args.raft = True
if args.replace_voter:
    if args.acceptance or args.pg_failover or args.restart or args.quorum_loss:
        parser.error("replace-voter is an isolated recovery scenario")
    args.restart_all=True
if (args.pg_failover or args.restart_all) and (not args.raft or args.acceptance or args.restart or args.proxy or args.quorum_loss or (args.pg_failover and args.restart_all)):
    parser.error("choose one isolated Raft failover smoke test")
if args.raft and not __debug__:
    parser.error("Raft verification requires Python assertions")
if args.quorum_loss and (not args.raft or args.acceptance or args.restart):
    parser.error("--quorum-loss requires a Raft smoke test")
if args.raft and (args.mode != "multi" or args.capacity):
    parser.error("--raft requires multi without --capacity")
if args.groups > 1 and args.capacity != "group":
    parser.error("--groups requires --capacity group")
if args.capacity:
    if not __debug__ or args.acceptance or args.transport!="tcp" or args.proxy or args.restart or args.seconds < 1:
        parser.error("capacity requires direct TCP, positive duration and enabled assertions")
    if args.capacity == "link" and args.mode != "multi":
        parser.error("link requires multi")
    def stop_capacity(signum, _frame):
        raise SystemExit(128 + signum)
    signal.signal(signal.SIGTERM, stop_capacity)
    from gate_capacity import Capacity, Link
    link = None
if args.acceptance:
    if not __debug__ or args.transport != "tcp" or args.proxy or args.restart:
        parser.error("acceptance requires direct TCP and enabled assertions")
    if args.acceptance == "gate" and args.mode != "multi":
        parser.error("gate loss requires multi")
    args.phases = "phase1,phase2" if args.acceptance not in ("load", "stall") else "phase1,phase2,phase3,phase4,phase5"
proxy_env = {}
if args.proxy:
    if args.transport != ("websocket" if args.proxy=="xff" else "tcp"):
        parser.error("v1/v2 require TCP and xff requires websocket")
    proxy_env["PRIVCHAT_TRUSTED_PROXIES"]="127.0.0.1/32"
    if args.proxy=="xff":
        proxy_env["PRIVCHAT_WS_PROXY"]="x-forwarded-for"
    else:
        proxy_env["PRIVCHAT_TCP_PROXY"]="proxy_"+args.proxy
root = Path(__file__).resolve().parents[1]
profile = "raft/release" if args.raft_release else ("release" if args.capacity else "debug")
binary = root / "target" / profile
sdk = root.parent / "privchat-sdk/target" / profile / "examples/accounts"
assert args.capacity in ("connections","link") or sdk.is_file(), "build SDK accounts example first"
host = "127.0.0.1"
env = {k: os.environ[k] for k in ["PATH","HOME","TMPDIR","LANG"] if k in os.environ}
ports = set()
def port():
    while True:
        with socket.socket() as s:
            s.bind((host,0))
            p = s.getsockname()[1]
            if p not in ports:
                ports.add(p)
                return p

def copy(src,dst, hold=None):
    try:
        while True:
            data = src.recv(65536)
            if not data: break
            if hold and hold[0].is_set():
                hold[1].set()
                if not hold[2].wait(45):
                    break
            dst.sendall(data)
    except OSError:
        pass
    finally:
        try: dst.shutdown(socket.SHUT_WR)
        except OSError: pass

def balance(listener,targets,hits, hold=None):
    # Pass TLS bytes through unchanged, alternating the SDK's three users.
    while True:
        try: src,_ = listener.accept()
        except OSError: return
        target = targets[len(hits)%len(targets)]
        try:
            dst = socket.create_connection((host,target))
        except OSError:
            src.close()
            continue
        if args.proxy=="v1":
            dst.sendall(b"PROXY TCP4 203.0.113.10 127.0.0.1 12345 443\r\n")
        elif args.proxy=="v2":
            dst.sendall(bytes.fromhex("0d0a0d0a000d0a515549540a2111000ccb00710a7f000001303901bb"))
        elif args.proxy=="xff":
            first=b""
            while b"\r\n" not in first and len(first)<8192:
                chunk=src.recv(4096)
                if not chunk: break
                first+=chunk
            dst.sendall(first.replace(b"\r\n",b"\r\nX-Forwarded-For: 192.0.2.1, 203.0.113.10\r\n",1))
        hits.append(target)
        for pair in [(src,dst),(dst,src,hold if len(hits)==2 else None)]:
            threading.Thread(target=copy,args=pair,daemon=True).start()

with ExitStack() as stack:
    tmp = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="pc-gate-",dir="/tmp")))
    def start(name,cmd,extra):
        log = stack.enter_context((tmp/name).open("w"))
        # Only the restart driver spawns its own SDK processes. Reap them on
        # failure as well, before deleting their local stores.
        group = name == "driver.log"
        child = subprocess.Popen(cmd,cwd=tmp,env={**env,**extra},stdout=log,stderr=log,
                                 start_new_session=group)
        def stop():
            if group and child.poll() is None:
                try: os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError: pass
                child.wait()
            if child.poll() is None:
                child.terminate()
                try: child.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
        stack.callback(stop)
        return child

    def wait(child,name,check):
        for _ in range(200):
            if child.poll() is not None: break
            if check(): return
            time.sleep(.1)
        raise RuntimeError(name+" failed: "+(tmp/name).read_text()[-1400:])

    def up(p):
        with socket.socket() as sock:
            return sock.connect_ex((host,p))==0

    pg,redis,tcp,ws,msg,admin,http = [port() for _ in range(7)]
    db = dict(DATABASE_URL=f"postgres://fixture@{host}:{pg}/postgres",
              REDIS_URL=f"redis://{host}:{redis}",SERVICE_MASTER_KEY=secrets.token_hex(32))
    if args.acceptance or args.capacity:
        env["PRIVCHAT_DRAIN_STATS"] = "1"
        db["PRIVCHAT_MAX_CONNECTIONS"] = "12000" if args.capacity else "32"
    def run(*cmd):
        subprocess.run(cmd,cwd=tmp,env={**env,**db},check=True,stdout=subprocess.DEVNULL)
    auth = ["-A", "trust"]
    if args.capacity:
        if args.capacity == "soak":
            env["RUST_LOG"] = "error"
        password = secrets.token_hex(24)
        (tmp/"password").write_text(password+"\n")
        auth = ["-A","scram-sha-256","--pwfile=password"]
        db["DATABASE_URL"] = db["DATABASE_URL"].replace("fixture@",f"fixture:{password}@")
        env["PGPASSWORD"] = password
    run("initdb","-U","fixture","-D","pg",*auth,"--locale=C","-E","UTF8")
    postgres = start("postgres.log",["postgres","-D","pg","-k",str(tmp),"-h",host,"-p",str(pg)],{})
    wait(postgres,"postgres.log",lambda: up(pg))
    cache = start("redis.log",["redis-server","--bind",host,"--port",str(redis),"--save",""],{})
    wait(cache,"redis.log",lambda: up(redis))
    run(binary/"privchat","generate-config","config.toml")
    run(binary/"privchat","migrate")
    if args.raft:
        def sql(statement):
            return subprocess.check_output(["psql",db["DATABASE_URL"],"-XAt","-v","ON_ERROR_STOP=1","-c",statement],
                                           cwd=tmp,env=env,text=True,timeout=10).strip()
    if args.pg_failover:
        standby, pg_front = port(), port()
        run("pg_basebackup","-D","standby","-R","-X","stream","-c","fast","-U","fixture","-h",host,"-p",str(pg))
        replica=start("standby.log",["postgres","-D","standby","-k",str(tmp),"-h",host,"-p",str(standby)],{})
        wait(replica,"standby.log",lambda: up(standby))
        sql("ALTER SYSTEM SET synchronous_standby_names='*'")
        sql("SELECT pg_reload_conf()")
        wait(replica,"standby.log",lambda: sql("SELECT sync_state FROM pg_stat_replication WHERE state='streaming'")=="sync")
        endpoint = stack.enter_context(socket.socket())
        endpoint.bind((host,pg_front))
        endpoint.listen()
        writer = [pg]
        threading.Thread(target=balance,args=(endpoint,writer,[]),daemon=True).start()
        db["DATABASE_URL"]=f"postgres://fixture@{host}:{pg_front}/postgres"
    if args.db_tests:
        test_env={**env,**db,"PRIVCHAT_TEST_DATABASE_URL":db["DATABASE_URL"],"PRIVCHAT_TEST_REDIS_URL":db["REDIS_URL"]}
        for case in [["--lib","atomic_commit_freezes_group_recipients_and_outbox","--","--nocapture"],["--lib","redis_leases_fail_closed_and_discover_remote_owner","--","--ignored"],["--test","assistant_direct_test"]]:
            run_test=subprocess.run(["cargo","test","--locked","-p","privchat",*case],env=test_env,cwd=root,check=False,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True)
            assert run_test.returncode == 0, run_test.stdout[-2400:]
            assert "running 0 tests" not in run_test.stdout and "skip atomic" not in run_test.stdout
            print(run_test.stdout.split("test result:")[-1].strip())
    cfg = tmp/"config.toml"
    text = cfg.read_text().replace('0.0.0.0',host).replace('# host = "127.0.0.1"', 'host = "127.0.0.1"')
    for before,after in [(9001,tcp),(9080,ws),(9090,admin),(9083,http),(6379,redis)]:
        text = text.replace("port = "+str(before)+"\n","port = "+str(after)+"\n").replace(":"+str(before),":"+str(after))
    cfg.write_text(text)
    pub = subprocess.check_output(["openssl","x509","-in",tmp/"certs/server.crt","-pubkey","-noout"])
    der = subprocess.check_output(["openssl","pkey","-pubin","-outform","DER"],input=pub)
    pin = base64.b64encode(hashlib.sha256(der).digest()).decode()
    hits = []
    children = []
    extra_args = ["--log-level","error"] if args.capacity else []
    if args.mode=="monolith":
        def start_msg():
            return start("mono.log",[binary/"privchat","--config-file","config.toml",*extra_args],{**db,**proxy_env})
        server=start_msg()
        targets=[tcp]
        wait(server,"mono.log",lambda: up(tcp))
        children.append(server)
        if args.proxy:
            targets=[ws if args.transport=="websocket" else tcp]
            if args.transport=="websocket": ws=port()
            else: tcp=port()
    else:
        keys={f"gate-{i}":secrets.token_hex(32) for i in range(2)}
        def start_msg():
            return start("msg.log",[binary/"privchat-msg","--config-file","config.toml",*extra_args],
                         {**db,"PRIVCHAT_MSG_BIND":f"{host}:{msg}","PRIVCHAT_GATE_KEYS":json.dumps(keys)})
        seeds = [f"{host}:{msg}"]
        if args.raft:
            seeds += [f"{host}:{port()}" for _ in range(2)]
            peers = [dict(id=i+1, region="local", msg=seed, addr=f"{host}:{port()}", pin=pin)
                     for i,seed in enumerate(seeds)]
            if args.replace_voter:
                seeds.append(f"{host}:{port()}")
                peers.append(dict(id=4,region="local",msg=seeds[-1],addr=f"{host}:{port()}",pin=pin,spare=True))
            credentials = {str(p["id"]): secrets.token_hex(32) for p in peers}
            (tmp/"archive").mkdir()
            voters = {}
            def launch(i):
                path = tmp/f"raft-{i}.toml"
                initial = not path.exists()
                path.write_text(f'groups={args.raft_groups}\ncluster="fixture"\nregion="local"\nnode_id={i}\ndir="node-{i}"\n' +
                    ('archive_dir="archive"\n'+"checkpoint_entries=4\n" if args.replace_voter else "") +
                    "".join("[[peers]]\n"+"".join(f"{k}={json.dumps(v)}\n" for k,v in p.items()) for p in peers))
                voters[i] = start(f"raft-{i}.log",[binary/"privchat-msg","--config-file","config.toml",*extra_args],
                    {**db, "PRIVCHAT_MSG_BIND": seeds[i-1], "PRIVCHAT_GATE_KEYS": json.dumps(keys),
                     "PRIVCHAT_RAFT_CONFIG":str(path), "PRIVCHAT_RAFT_KEYS":json.dumps(credentials),
                     "PRIVCHAT_RAFT_BOOTSTRAP":str(int(initial))})
            def start_msg():
                if not voters:
                    for i in range(1,4): launch(i)
                dead = [i for i,v in voters.items() if v.poll() is not None]
                for _ in range(300):
                    for i,v in voters.items():
                        if v.poll() is None and up(int(seeds[i-1].split(":")[1])):
                            for old in dead: launch(old)
                            args.leader = i
                            print("Raft leader",i,flush=True)
                            return v
                    time.sleep(.1)
                raise RuntimeError("election failed "+str([(tmp/f"raft-{i}.log").read_text()[-850:] for i in voters]))
        server=start_msg()
        if not args.raft: wait(server,"msg.log",lambda: up(msg))
        children.append(server)
        targets=[]
        if args.capacity == "link":
            link = Link(stack, msg)
        for node,key in keys.items():
            t,w = port(),port()
            seed = link.port if args.capacity == "link" and not targets else msg
            config=dict(node_id=node,seeds=seeds if args.raft else [f"{host}:{seed}"],pins=[pin],tcp=f"{host}:{t}",ws=f"{host}:{w}",
                        quic=f"{host}:{t}",cert="certs/server.crt",key="certs/server.key",max_connections=12000 if args.capacity else 32 if args.acceptance else 50)
            (tmp/(node+".toml")).write_text("".join(f"{k} = {json.dumps(v)}\n" for k,v in config.items()))
            gate=start(node+".log",[binary/"privchat-gate","--config-file",node+".toml"],{**proxy_env,"PRIVCHAT_GATE_SECRET":key})
            wait(gate,node+".log",lambda: "registered at" in (tmp/(node+".log")).read_text() and up(t))
            targets.append(w if args.transport=="websocket" else t)
            children.append(gate)
        if args.restart:
            server.terminate()
            server.wait(timeout=15)
            server=start_msg()
            children[0]=server
            for i,node in enumerate(keys):
                wait(children[i+1],node+".log",lambda: (tmp/(node+".log")).read_text().count("registered at")>=2)
        if args.transport=="quic":
            tcp=targets[0]
    def journal(i, prefix=None, group=0):
        directory = tmp/f"node-{i}"
        if group: directory = directory/f"group-{group}"
        conn = sqlite3.connect(f"file:{directory}/raft.sqlite?mode=ro", uri=True)
        try:
            conn.execute("BEGIN")
            applied = conn.execute("SELECT applied FROM state").fetchone()[0]
            if prefix is None:
                return applied
            if applied < prefix:
                return None
            digest = hashlib.sha256()
            anchor = conn.execute("SELECT anchor FROM raft_meta").fetchone()[0]
            if anchor:
                # Snapshot.data is field 1, shorter than 128 bytes in this fixture.
                assert anchor[0]==10 and 32 < anchor[1] < 128
                cert=anchor[2:2+anchor[1]]
                digest.update(cert)
                archive=(tmp/"archive"/(cert[-32:].hex()+".raft")).read_bytes()
                assert hashlib.sha256(archive).digest()==cert[-32:]
                _,identity,first,last=json.loads(archive[4:4+int.from_bytes(archive[:4],"big")])
                assert identity.encode()==cert[:-32] and 0<first<=last<=prefix
            for idx, data in conn.execute("SELECT idx,data FROM log WHERE idx<=? ORDER BY idx",(prefix,)):
                digest.update(idx.to_bytes(8,"big"))
                digest.update(data)
            return digest.digest()
        finally:
            conn.close()

    def verify_voters():
        from gate_msg_acceptance import until
        def caught_up():
            assert all(v.poll() is None for v in voters.values())
            positions = list(map(int,sql("SELECT persisted FROM privchat_raft_cursor ORDER BY slot").splitlines()))
            if len(positions)!=args.raft_groups:
                return False
            for g,n in enumerate(positions):
                if not n or n != journal(args.leader,group=g):
                    return False
                digests = [journal(i,n,g) for i in voters]
                if None in digests:
                    return False
                assert len(set(digests)) == 1
            return positions
        print("identical applied prefixes across all voters through",until(caught_up,20),flush=True)

    if args.quorum_loss:
        def cursor():
            return subprocess.check_output(["psql",db["DATABASE_URL"],"-Atc",
                "SELECT term,persisted FROM privchat_raft_cursor ORDER BY slot"],cwd=tmp,env=env,text=True).strip()
        before = cursor()
        isolated = args.leader
        for i,v in voters.items():
            if i != isolated:
                v.kill()
                v.wait(timeout=5)
        endpoint = int(seeds[isolated-1].split(":")[1])
        wait(server,f"raft-{isolated}.log",lambda: not up(endpoint))
        time.sleep(2)
        assert not any(up(int(seed.split(":")[1])) for seed in seeds)
        assert cursor() == before
        for i in voters:
            if i != isolated: launch(i)
        children[0] = server = start_msg()
        assert all(int(x.split("|")[0])>int(y.split("|")[0]) for x,y in zip(cursor().splitlines(),before.splitlines()))
        for i,node in enumerate(keys):
            wait(children[i+1],node+".log",lambda: (tmp/(node+".log")).read_text().count("registered at")>=2)
        print("quorum lost, writer stopped, quorum restored",flush=True)
    if (args.mode=="multi" or args.proxy) and args.transport!="quic" and args.capacity not in ("connections", "link"):
            listener=stack.enter_context(socket.socket())
            listener.bind((host,ws if args.transport=="websocket" else tcp))
            listener.listen()
            threading.Thread(target=balance,args=(listener,targets,hits),daemon=True).start()
    sdk_env=dict(PRIVCHAT_TEST_TRANSPORT=args.transport,PRIVCHAT_TCP_PORT=str(tcp),PRIVCHAT_QUIC_PORT=str(tcp),
                 PRIVCHAT_WS_PORT=str(ws),PRIVCHAT_WS_PATH="/gate",PRIVCHAT_SPKI_PINS=pin,PRIVCHAT_PHASES=args.phases)
    if args.capacity:
        Capacity(tmp, binary, sdk, {**env, **sdk_env, "TMPDIR":str(tmp)}, children,
                 targets, link, f"postgres://fixture@{host}:{pg}/postgres").run(args.capacity, args.seconds, args.groups)
        raise SystemExit(0)
    if args.acceptance:
        from gate_msg_acceptance import Acceptance
        Acceptance(tmp, db, args, sdk, {**env, **sdk_env, "TMPDIR":str(tmp)},
                   children, targets, hits, start, start_msg, port, up, balance).run()
        if args.raft: verify_voters()
        raise SystemExit(0)
    if args.replace_voter:
        old = next(i for i in voters if i!=args.leader)
        voters[old].kill()
        voters[old].wait(timeout=10)
    result=subprocess.run([sdk],env={**env,**sdk_env},cwd=tmp,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,timeout=240)
    output=result.stdout.decode(errors="replace")
    count = len(args.phases.split(","))
    expected = {f"total phases : {count}", f"passed       : {count}", "failed       : 0"}
    if result.returncode or not expected.issubset(output.splitlines()) or any(c.poll() is not None for c in children):
        for log in tmp.glob("*.log"):
            print(log.name,log.read_text()[-700:])
        raise RuntimeError(output[-1600:])
    if args.mode=="multi" and args.transport!="quic":
        assert len(set(hits))==2, "both gates must accept clients"
    if args.proxy:
        ips=subprocess.check_output(["psql",db["DATABASE_URL"],"-Atc","select distinct ip_address from privchat_login_logs"],cwd=tmp,env=env,text=True)
        assert ips.strip()=="203.0.113.10",repr(ips)
    if args.replace_voter:
        from gate_msg_acceptance import until
        def floor(i):
            db=sqlite3.connect(f"file:{tmp}/node-{i}/raft.sqlite?mode=ro",uri=True)
            try:
                return db.execute("SELECT min(idx)-1 FROM log").fetchone()[0] or 0
            finally:
                db.close()
        until(lambda: floor(args.leader)>journal(old))
        launch(old)
        wait(voters[old],f"raft-{old}.log",lambda:"installed checkpoint" in (tmp/f"raft-{old}.log").read_text())
        verify_voters()
        print("stale follower restored through checkpoint",floor(old),flush=True)
        launch(4)
        if args.replace_leader: old=args.leader
        target=sorted({1,2,3,4}-{old})
        for i in voters:
            directory=tmp/f"node-{i}"
            directory.mkdir(exist_ok=True)
            (directory/"membership.toml").write_text(f"from=[1,2,3]\nto={target}\n")
        def changed(i):
            log=(tmp/f"raft-{i}.log").read_text()
            return all(any("membership index=" in line and f"group={group} " in line and "learners=[] outgoing=[]" in line and
                set(map(int,line.split("voters=[")[1].split("]")[0].split(", ")))==set(target)
                for line in log.splitlines()) for group in range(args.raft_groups))
        try:
            until(lambda: all(changed(i) for i in target),30)
        except TimeoutError:
            for i in voters: print(i,(tmp/f"raft-{i}.log").read_text()[-950:])
            raise
        assert "installed checkpoint" in (tmp/"raft-4.log").read_text()
        if voters[old].poll() is None:
            voters[old].kill()
            voters[old].wait(timeout=10)
        del voters[old]
        if args.replace_leader:
            server=children[0]=start_msg()
            assert args.leader in target
        print("learner caught up and joint consensus completed",target,flush=True)
    if args.pg_failover or args.restart_all:
        from gate_msg_acceptance import until
        verify_voters()
        before=sql("SELECT term,persisted FROM privchat_raft_cursor ORDER BY slot")
        rows=sql("SELECT id,channel_id,pts,server_msg_id FROM privchat_commit_log ORDER BY id")
        assert rows
        if args.restart_all:
            for child in voters.values():
                child.kill()
            for child in voters.values():
                assert child.wait(timeout=10) == -signal.SIGKILL
            # The existing configs force bootstrap=0 on every restart.
            for i in list(voters):
                launch(i)
        else:
            # Fence the old primary before redirecting a single connection.
            run("pg_ctl","-D","pg","-m","immediate","-w","stop")
            postgres.wait(timeout=10)
            run("pg_ctl","-D","standby","-w","promote")
            writer[0]=standby
            assert sql("SELECT pg_is_in_recovery()")=="f"
            until(lambda: server.poll() is not None)
        server=children[0]=start_msg()
        after=sql("SELECT term,persisted FROM privchat_raft_cursor ORDER BY slot")
        assert all(a>b for a,b in zip(map(int,after.replace("|"," ").split()),map(int,before.replace("|"," ").split())))
        assert sql("SELECT id,channel_id,pts,server_msg_id FROM privchat_commit_log ORDER BY id")==rows
        for i,node in enumerate(keys):
            wait(children[i+1],node+".log",lambda: (tmp/(node+".log")).read_text().count("registered at")>=2)
        again=subprocess.run([sdk],env={**env,**sdk_env},cwd=tmp,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,timeout=240)
        assert again.returncode==0 and expected.issubset(again.stdout.decode(errors="replace").splitlines()),again.stdout[-700:]
        assert int(sql("SELECT count(*) FROM privchat_commit_log"))>len(rows.splitlines())
        print("all voters restarted" if args.restart_all else "synchronous PostgreSQL promotion",before,"->",after,"verified original commits and new writes")
    if args.raft: verify_voters()
    if args.replace_voter:
        # In this disposable fixture only, roll one cursor behind its snapshot.
        # A leader must fail closed without fencing or replaying other groups.
        for v in voters.values():
            v.kill()
        for v in voters.values():
            v.wait(timeout=10)
        slot=1
        assert floor(args.leader)>0
        sql(f"UPDATE privchat_raft_cursor SET persisted=0 WHERE slot={slot}")
        before=sql("SELECT term,persisted FROM privchat_raft_cursor ORDER BY slot")
        for i in voters:
            launch(i)
        until(lambda: any("PostgreSQL is behind compacted prefix" in
            (tmp/f"raft-{i}.log").read_text() for i in voters),30)
        assert sql("SELECT term,persisted FROM privchat_raft_cursor ORDER BY slot")==before
        assert not any(up(int(seed.split(":")[1])) for seed in seeds)
        print("stale PG rejected without partial cursor changes")
    print(args.mode,args.transport,args.proxy,args.phases,"passed")
