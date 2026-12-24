"""Isolated SDK smoke. No application credentials or existing databases used."""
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
args = parser.parse_args()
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
binary = root / "target/debug"
sdk = root.parent / "privchat-sdk/target/debug/examples/accounts"
assert sdk.is_file(), "build SDK accounts example first"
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
    if args.acceptance:
        env["PRIVCHAT_DRAIN_STATS"] = "1"
        db["PRIVCHAT_MAX_CONNECTIONS"] = "32"
    def run(*cmd):
        subprocess.run(cmd,cwd=tmp,env={**env,**db},check=True,stdout=subprocess.DEVNULL)
    run("initdb","-U","fixture","-D","pg","-A","trust","--locale=C","-E","UTF8")
    postgres = start("postgres.log",["postgres","-D","pg","-k",str(tmp),"-h",host,"-p",str(pg)],{})
    wait(postgres,"postgres.log",lambda: up(pg))
    cache = start("redis.log",["redis-server","--bind",host,"--port",str(redis),"--save",""],{})
    wait(cache,"redis.log",lambda: up(redis))
    run(binary/"privchat","generate-config","config.toml")
    run(binary/"privchat","migrate")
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
    if args.mode=="monolith":
        def start_msg():
            return start("mono.log",[binary/"privchat","--config-file","config.toml"],{**db,**proxy_env})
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
            return start("msg.log",[binary/"privchat-msg","--config-file","config.toml"],
                         {**db,"PRIVCHAT_MSG_BIND":f"{host}:{msg}","PRIVCHAT_GATE_KEYS":json.dumps(keys)})
        server=start_msg()
        wait(server,"msg.log",lambda: up(msg))
        children.append(server)
        targets=[]
        for node,key in keys.items():
            t,w = port(),port()
            config=dict(node_id=node,seeds=[f"{host}:{msg}"],pins=[pin],tcp=f"{host}:{t}",ws=f"{host}:{w}",
                        quic=f"{host}:{t}",cert="certs/server.crt",key="certs/server.key",max_connections=32 if args.acceptance else 50)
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
    if (args.mode=="multi" or args.proxy) and args.transport!="quic":
            listener=stack.enter_context(socket.socket())
            listener.bind((host,ws if args.transport=="websocket" else tcp))
            listener.listen()
            threading.Thread(target=balance,args=(listener,targets,hits),daemon=True).start()
    sdk_env=dict(PRIVCHAT_TEST_TRANSPORT=args.transport,PRIVCHAT_TCP_PORT=str(tcp),PRIVCHAT_QUIC_PORT=str(tcp),
                 PRIVCHAT_WS_PORT=str(ws),PRIVCHAT_WS_PATH="/gate",PRIVCHAT_SPKI_PINS=pin,PRIVCHAT_PHASES=args.phases)
    if args.acceptance:
        from gate_msg_acceptance import Acceptance
        Acceptance(tmp, db, args, sdk, {**env, **sdk_env, "TMPDIR":str(tmp)},
                   children, targets, hits, start, start_msg, port, up, balance).run()
        raise SystemExit(0)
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
    print(args.mode,args.transport,args.proxy,args.phases,"passed")
