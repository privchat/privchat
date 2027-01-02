"""Isolated SDK smoke. No application credentials or existing databases used."""
from raft_prefix_audit import compare as compare_prefix
import pg_fixture_slots
from raft_wal import Journal, fields as wal_fields
import argparse, base64, hashlib, json, os, re, secrets, signal, socket, subprocess, tempfile, threading, time
from pathlib import Path
from contextlib import ExitStack, closing, contextmanager

parser = argparse.ArgumentParser()
parser.add_argument("mode", choices=["monolith", "split", "regional", "multi"],
                    help="monolith, four-service non-Raft split, regional Raft handoff, or internal multi-link fixture")
parser.add_argument("--routed-ingress", action="store_true", help="terminate msgtrans on each follower and relay application requests")
parser.add_argument("--pool-cut", action="store_true", help="drop one active link per Gate before coordinator loss")
parser.add_argument("--pool", action="store_true", help="two registered links per Gate with live topology updates")
parser.add_argument("--live-topology", action="store_true", help="update the Msg address list during live SDK sessions")
parser.add_argument("--follower-ingress", action="store_true", help="cold start each Gate behind a single non-coordinator Msg")
parser.add_argument("--reconnect-gates", type=int, choices=range(2, 17), help="isolated coordinator loss with one SDK workload per Gate")
parser.add_argument("--transport", choices=["tcp","websocket","quic"], default="tcp")
parser.add_argument("--phases")
parser.add_argument("--proxy",choices=["v1","v2","xff"])
parser.add_argument("--restart", action="store_true")
parser.add_argument("--db-tests",action="store_true")
parser.add_argument("--acceptance", choices=["load", "crash", "gate", "stall", "burst", "migrate", "interrupt"])
parser.add_argument("--capacity", choices=["connections","link","group","soak"])
parser.add_argument("--groups", type=int, default=1, choices=range(1,9))
parser.add_argument("--group-rounds",type=int,help="consecutive batches of 100 messages per group (default 10)")
parser.add_argument("--native-sender",type=Path,help="loopback native_load executable for --capacity group")
parser.add_argument("--accounts-binary",type=Path,help="local SDK accounts executable for group and soak comparisons")
parser.add_argument("--seconds", type=int, default=86400)
parser.add_argument("--single-seed", action="store_true", help="bootstrap Gates only from the initial Raft coordinator")
parser.add_argument("--raft-voters", type=int, choices=(3, 5), default=3)
parser.add_argument("--fail-two", action="store_true", help="lose two of five voters during an isolated SDK test")
parser.add_argument("--raft-groups",type=int,choices=[1,2,4,8,16],default=1)
parser.add_argument("--spread-burst", action="store_true", help="require four distinct initial Raft groups for the four SDK senders")
parser.add_argument("--pg-outage",action="store_true",help="crash and restart isolated PostgreSQL after checkpoint during archive stall")
parser.add_argument("--archive-stall",action="store_true",help="make archive storage available only during a stalled projection")
parser.add_argument("--archive-restore",action="store_true")
parser.add_argument("--replacement-load",action="store_true",
                    help="exercise WAL appends on a new voter before restarting the cluster")
parser.add_argument("--replace-leader", action="store_true")
parser.add_argument("--replace-voter", action="store_true")
parser.add_argument("--rolling-journal",action="store_true")
parser.add_argument("--restart-all", action="store_true")
parser.add_argument("--membership-client",type=Path)
fault=parser.add_mutually_exclusive_group()
fault.add_argument("--projector-exit",action="store_true")
fault.add_argument("--cursor-fence",action="store_true")
parser.add_argument("--drop-first-snapshot",action="store_true")
parser.add_argument("--partition-fixture",type=Path,help="Msg test executable for group-specific partition injection")
parser.add_argument("--shard-failover", action="store_true")
parser.add_argument("--pg-failover", action="store_true")
parser.add_argument("--projection-timeout", action="store_true")
parser.add_argument("--lost-commit-receipt",action="store_true",
                    help="stop the writer during synchronous COMMIT after standby flush")
parser.add_argument("--quorum-loss", action="store_true")
parser.add_argument("--raft", action="store_true")
parser.add_argument("--raft-release", action="store_true", help="use dedicated target/raft/release builds")
parser.add_argument("--verify-gate-traces", action="store_true",
                    help="join per-request Gate and Msg IDs during a traced Raft burst or migration")
parser.add_argument("--directory", action="store_true", help="discover Msg via Logic in standalone split or direct Raft tests")
parser.add_argument("--remote-projection", action="store_true",
                    help="exercise remote Logic projection under coordinator loss")
parser.add_argument("--expire-soak", action="store_true",
                    help="expire all twelve SDK credentials and cut client TCP between two batches")
args = parser.parse_args()
if args.phases is None:
    args.phases = "phase1,phase2,phase3,phase4,phase5,phase8,phase11,phase12,phase13,phase14"
    if args.mode == "split" and not args.capacity:
        args.phases += ",phase33"
# The internal multi-Gate harness is shared by link probes and both split profiles.
if args.mode == "split":
    if args.raft or args.raft_release or args.raft_groups != 1 or args.replace_voter or args.remote_projection:
        parser.error("split requires a single non-Raft Msg")
    args.mode, args.directory = "multi", True
elif args.mode == "regional":
    if (not args.raft_release or args.raft_groups != 2 or args.acceptance != "crash"
            or not args.pg_failover or not args.pool or not args.routed_ingress):
        parser.error("regional requires the complete two-group routed Raft handoff fixture")
    args.mode, args.remote_projection = "multi", True
if args.expire_soak and (not __debug__ or args.mode != "multi" or args.capacity != "soak"
                         or args.seconds != 60 or args.groups != 1 or args.transport != "tcp"
                         or args.proxy or args.acceptance or args.reconnect_gates):
    parser.error("--expire-soak requires multi --capacity soak --seconds 60 on plain TCP ingress")
expiry_clients = []
split_soak = args.remote_projection and args.capacity == "soak" and not args.acceptance
routed_crash = (args.remote_projection and args.acceptance == "crash" and args.pg_failover
                and args.pool and args.routed_ingress and args.raft_groups == 2)
routed_split = routed_crash or (split_soak and args.pool and args.routed_ingress and args.raft_groups == 2)
if args.remote_projection:
    if (args.raft_voters != 3 or not (
            split_soak or (args.acceptance == "crash" and args.raft_groups == 2)
            or (args.acceptance == "burst" and args.raft_groups in (1, 4)))):
        parser.error("--remote-projection requires three voters and soak, crash (two groups) or burst (one or four groups)")
    args.directory = True
single_directory = args.directory and not (args.raft or args.raft_release or args.raft_groups > 1 or args.replace_voter)
if single_directory and (not __debug__ or args.mode != "multi" or args.transport != "tcp" or args.proxy or args.capacity not in (None,"group") or args.acceptance or args.restart or args.pool or args.remote_projection):
    parser.error("standalone discovery requires multi SDK smoke or group capacity without restart")
catalog_test = (single_directory or routed_crash) and os.environ.get("PRIVCHAT_TEST_GATE_CATALOG") == "1"
if args.directory and not single_directory and (not args.raft_release or (not args.remote_projection and args.acceptance != "migrate")
                       or ((args.follower_ingress or args.routed_ingress or args.pool) and not routed_split)
                       or args.single_seed or args.archive_restore):
    parser.error("--directory requires --raft-release with direct ingress or a two-group routed split soak or PG failover")
args.burst_trace_nonce = (os.urandom(16).hex() if args.acceptance in ("burst","migrate")
                          and os.getenv("PRIVCHAT_BURST_TRACE")=="1" else None)
if args.verify_gate_traces and (not args.burst_trace_nonce or not (args.raft or args.raft_release)):
    parser.error("--verify-gate-traces requires PRIVCHAT_BURST_TRACE=1 and a Raft burst or migration")
if args.projector_exit or args.cursor_fence:
    if (bool(args.partition_fixture)!=args.projector_exit or args.raft_groups!=2 or args.membership_client or args.replace_leader
            or args.replace_voter or args.restart or args.acceptance or args.pg_failover or args.capacity
            or args.restart_all or args.shard_failover or args.quorum_loss or args.drop_first_snapshot):
        parser.error("use an isolated two-group projection fault, with a fixture binary only for --projector-exit")
elif args.drop_first_snapshot:
    if not args.partition_fixture or not args.replace_leader or args.raft_groups!=2 or args.membership_client:
        parser.error("snapshot loss requires two-group leader replacement with a fixture binary")
elif args.partition_fixture and (not args.membership_client or args.raft_groups!=2):
    parser.error("partition fixture requires the two-group membership driver")
if args.archive_restore and args.acceptance!="migrate": parser.error("archive restore requires --acceptance migrate")
if args.replace_leader: args.replace_voter=True
if args.raft_release or args.raft_groups>1 or args.replace_voter: args.raft = True
if args.fail_two or args.raft_voters == 5:
    if (args.raft_voters != 5 or not args.raft_release or args.raft_groups != 2
            or args.mode != "multi" or args.transport != "tcp"
            or args.capacity != (None if args.fail_two else "group")
            or args.acceptance or args.restart or args.restart_all or args.quorum_loss or args.proxy
            or args.membership_client or args.replace_voter or args.reconnect_gates or args.pg_failover
            or args.shard_failover or args.partition_fixture or args.db_tests or args.cursor_fence
            or args.follower_ingress or args.routed_ingress or args.live_topology or args.pool
            or args.projector_exit or args.rolling_journal or args.accounts_binary):
        parser.error("five voters require isolated multi TCP --raft-release --raft-groups 2 with --fail-two or --capacity group")
    if args.fail_two:
        args.phases = "phase1,phase2,phase3"
    print("Raft initial voters", args.raft_voters, flush=True)
if args.rolling_journal and (not __debug__ or args.mode!="multi" or args.transport!="tcp"
        or not args.raft_release or args.raft_groups!=4 or args.pg_failover or args.restart or args.restart_all
        or args.quorum_loss or args.membership_client or args.capacity or args.acceptance or args.shard_failover
        or args.projector_exit or args.cursor_fence or args.db_tests or args.proxy or args.replace_voter or args.partition_fixture):
    parser.error("rolling WAL restart requires isolated multi TCP --raft-release --raft-groups 4")
if args.single_seed and (not args.raft or args.acceptance!="interrupt" or args.archive_stall or args.projection_timeout):
    parser.error("--single-seed requires Raft interrupt with coordinator replacement")
if args.pg_outage and (not args.archive_stall or args.pg_failover):
    parser.error("--pg-outage requires --archive-stall without --pg-failover")
if args.archive_stall and (not args.raft or args.raft_groups!=1 or args.acceptance!="interrupt"):
    parser.error("--archive-stall requires --raft --acceptance interrupt and a single group")
if args.replacement_load and (not __debug__ or not args.replace_voter or not args.raft_release
        or args.raft_groups!=2 or args.transport!="tcp" or args.partition_fixture or args.proxy
        ):
    parser.error("--replacement-load requires two-group TCP release voter replacement")
if args.replace_voter:
    if args.acceptance or args.pg_failover or args.restart or args.quorum_loss:
        parser.error("replace-voter is an isolated recovery scenario")
    args.restart_all=True
if args.projection_timeout and (args.acceptance!="interrupt" or not args.raft or args.raft_groups!=1
                                or args.pg_failover or args.archive_stall):
    parser.error("--projection-timeout requires single-group --raft --acceptance interrupt in isolation")
joint_promotion = args.pg_failover and args.remote_projection and args.acceptance == "crash"
pending_promotion = args.pg_failover and args.acceptance=="interrupt"
if args.lost_commit_receipt and (not (pending_promotion or args.projection_timeout) or args.archive_stall):
    parser.error("--lost-commit-receipt requires --acceptance interrupt with --pg-failover or --projection-timeout without archive stall")
if (args.pg_failover or args.restart_all) and (not args.raft or (args.acceptance and not (pending_promotion or joint_promotion)) or args.restart or args.proxy or args.quorum_loss or (args.pg_failover and args.restart_all)):
    parser.error("choose one isolated Raft failover smoke test")
if args.shard_failover and (args.raft_groups!=2 or args.acceptance or args.pg_failover or args.restart_all or args.restart or args.quorum_loss):
    parser.error("--shard-failover requires an isolated two-group smoke test")
if args.raft and not __debug__:
    parser.error("Raft verification requires Python assertions")
if args.quorum_loss and (not args.raft or args.acceptance or args.restart):
    parser.error("--quorum-loss requires a Raft smoke test")
if args.raft and args.mode!="multi":
    parser.error("--raft requires multi")
if args.raft and args.capacity and (not args.raft_release or args.replace_voter or args.restart_all or args.pg_failover or args.quorum_loss or args.shard_failover or args.membership_client):
    parser.error("Raft capacity requires an isolated --raft-release run")
if args.group_rounds is not None and (args.capacity!="group" or args.group_rounds < 1):
    parser.error("--group-rounds requires --capacity group and a positive batch count")
if args.native_sender and (args.capacity != "group" or args.accounts_binary or args.groups < 2):
    parser.error("--native-sender requires --capacity group and at least two senders")
if args.accounts_binary and args.capacity not in ("group","soak") and not (
        single_directory and not os.environ.get("PRIVCHAT_CAPACITY_BUILD")):
    parser.error("--accounts-binary requires group, soak or a local unfrozen directory run")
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
    from gate_capacity import Capacity, Link, direct_evidence
    if args.native_sender:
        from native_load import NativeCapacity as Capacity
    link = None
if args.spread_burst and (args.raft_groups != 4 or args.acceptance not in ("burst","migrate")):
    parser.error("--spread-burst requires four groups and burst or migrate")
if args.acceptance:
    if args.acceptance=="migrate" and args.raft_groups<2: parser.error("migration requires multiple groups")
    shared_quic = (args.transport == "quic" and args.mode == "multi" and args.raft
                   and args.acceptance == "interrupt" and not args.archive_stall and not args.projection_timeout)
    if not __debug__ or (args.transport != "tcp" and not shared_quic) or args.proxy or args.restart:
        parser.error("acceptance requires direct TCP or the shared-Gate QUIC Raft interrupt test and enabled assertions")
    if args.acceptance == "gate" and args.mode != "multi":
        parser.error("gate loss requires multi")
    args.phases = "phase1,phase2" if args.acceptance not in ("load", "stall") else "phase1,phase2,phase3,phase4,phase5"
if args.pool_cut:
    args.pool = True
if args.pool:
    args.live_topology = True
if args.live_topology or args.routed_ingress:
    args.follower_ingress = True
if args.pool_cut and not args.reconnect_gates:
    parser.error("--pool-cut requires --reconnect-gates")
if args.follower_ingress and not args.reconnect_gates:
    migration = (args.routed_ingress and args.acceptance=="migrate"
                 and not args.pool and not args.archive_restore)
    if not migration and not routed_crash and not (args.raft_release and args.capacity in ("group", "soak")):
        parser.error("follower ingress requires reconnect, routed migration or isolated Raft group/soak capacity")
    if args.live_topology and not args.pool:
        parser.error("capacity with dynamic topology requires --pool")
if args.reconnect_gates:
    if (not __debug__ or args.raft_groups != 2 or not args.raft or args.mode != "multi" or args.transport != "tcp"
            or args.acceptance or args.capacity or args.proxy or args.restart or args.membership_client
            or args.restart_all or args.replace_voter or args.shard_failover or args.quorum_loss
            or args.pg_failover or args.partition_fixture or args.db_tests):
        parser.error("--reconnect-gates requires isolated multi TCP --raft-groups 2")
    args.phases = "phase1,phase2"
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
# Compare monolith and two-Gate deployments with the exact same isolated
# Release binaries as Raft. The environment never implicitly enables Raft.
if (single_directory or args.capacity or args.raft_release or (args.acceptance=="burst" and not args.raft)) and os.environ.get("PRIVCHAT_CAPACITY_BUILD"):
    build=os.environ["PRIVCHAT_CAPACITY_BUILD"]
    if not re.fullmatch(r"phase3(-[a-z0-9]+)*",build):
        parser.error("invalid phase3 build name")
    profile=build+"/release"
    print("isolated",build,"release",flush=True)
binary = root / "target" / profile
sdk = root.parent / "privchat-sdk/target" / profile / "examples/accounts"
if args.native_sender:
    sdk = args.native_sender.resolve(strict=True)
if args.accounts_binary:
    sdk=args.accounts_binary.resolve(strict=True)
    print("SDK accounts SHA256",hashlib.sha256(sdk.read_bytes()).hexdigest(),flush=True)
if args.membership_client:
    if not args.raft or args.acceptance or args.restart_all or args.pg_failover or args.shard_failover or args.quorum_loss:
        parser.error("membership client requires an isolated Raft run")
    sdk=args.membership_client
assert args.capacity in ("connections","link") or sdk.is_file(), "build SDK accounts example first"
if single_directory or split_soak or (args.remote_projection and args.acceptance == "crash"):
    if not os.access(binary/"examples/file_listener_test", os.X_OK):
        parser.error("split upload verification requires the frozen Phase 3 File test harness")
host = "127.0.0.1"
env = {k: os.environ[k] for k in ["PATH","HOME","TMPDIR","LANG"] if k in os.environ}
ports = set()
def port():
    # Gate and monolith share a TCP/QUIC port. Check both before publishing
    # the number. A bind race after release must still fail the test.
    import errno
    for _ in range(256):
        with socket.socket() as tcp, socket.socket(type=socket.SOCK_DGRAM) as udp:
            tcp.bind((host, 0))
            p = tcp.getsockname()[1]
            if p in ports:
                continue
            try:
                udp.bind((host, p))
            except OSError as error:
                if error.errno != errno.EADDRINUSE:
                    raise
                continue
            ports.add(p)
            return p
    raise RuntimeError("no common TCP/UDP fixture port found after 256 attempts")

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
        if args.expire_soak and len(expiry_clients) < 12:
            expiry_clients.append(src)
        hits.append(target)
        for pair in [(src,dst),(dst,src,hold if len(hits)==2 else None)]:
            threading.Thread(target=copy,args=pair,daemon=True).start()

with ExitStack() as stack:
    uploads = None
    replace_logic = None
    tmp = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="pc-gate-",dir="/tmp")))
    def start(name,cmd,extra):
        if args.expire_soak and Path(cmd[0]).name == "privchat-msg":
            extra = dict(extra, PRIVCHAT_JWT_ACCESS_TTL_SECS="20")
        log = stack.enter_context((tmp/name).open("w"))
        # Only the restart driver spawns its own SDK processes. Reap them on
        # failure as well, before deleting their local stores.
        group = name == "driver.log"
        # Migration and burst diagnostics use stderr. Concurrent tracing on stdout can
        # otherwise split a single handoff line between formatted fields.
        output = log
        if (args.acceptance == "migrate" or args.burst_trace_nonce) and name.startswith("raft-"):
            output = stack.enter_context((tmp/(name+".stdout")).open("w"))
        child = subprocess.Popen(cmd,cwd=tmp,env={**env,**extra},stdout=output,stderr=log,
                                 start_new_session=group)
        def stop():
            if group and child.poll() is None:
                try: os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError: pass
                child.wait()
            if child.poll() is None:
                # SIGTERM waits for connected clients. A restarted fixture DB
                # is stopped before its clients by ExitStack. Ask this exact
                # postmaster for fast shutdown so it can release shared memory.
                if cmd[0] == "postgres":
                    child.send_signal(signal.SIGINT)
                else:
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

    needs_standby = args.pg_failover or args.lost_commit_receipt or split_soak
    starting = stack.enter_context(ExitStack())
    starting.enter_context(pg_fixture_slots.startup(needs_standby))
    pg,redis,tcp,ws,msg,admin,http = [port() for _ in range(7)]
    db = dict(DATABASE_URL=f"postgres://fixture@{host}:{pg}/postgres",
              REDIS_URL=f"redis://{host}:{redis}",SERVICE_MASTER_KEY=secrets.token_hex(32))
    media_restart = args.raft and args.restart_all and "phase42" in args.phases.split(",")
    if media_restart:
        db["PRIVCHAT_ATTACHMENT_KEYS"] = "1:" + secrets.token_urlsafe(32)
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
    pg_logging = []
    if args.remote_projection:
        # Same durable admission capacity on primary, restart and standby.
        pg_logging.extend(["-c", "max_prepared_transactions=512"])
    if single_directory or (args.remote_projection and args.acceptance == "crash"):
        pg_logging.extend(["-c", "log_line_prefix=%a ", "-c", "log_parameter_max_length=0",
                       "-c", "log_parameter_max_length_on_error=0", "-c", "lc_messages=C"])
    def pg_command(data_dir, listen_port):
        return ["postgres", "-D", data_dir, "-k", str(tmp), "-h", host, "-p", str(listen_port), *pg_logging]
    postgres = start("postgres.log", pg_command("pg", pg), {})

    @contextmanager
    def blackout():
        assert postgres.poll() is None
        run("pg_ctl","-D","pg","-m","immediate","-w","stop")
        postgres.wait(timeout=10)
        assert not up(pg)
        yield
        assert not up(pg)
        restarted = start("pg-restart.log", pg_command("pg", pg), {})
        wait(restarted,"pg-restart.log",lambda: up(pg) and subprocess.run(
            ["pg_isready","-h",host,"-p",str(pg),"-U","fixture","-d","postgres"],
            env=env,stdout=subprocess.DEVNULL).returncode==0)

    wait(postgres,"postgres.log",lambda: up(pg))
    # The outage case must reclaim its slot when restarting PostgreSQL.
    # Keep other local runners out of that window without delaying the restart.
    if not needs_standby and not args.pg_outage:
        starting.close()
    cache = start("redis.log",["redis-server","--bind",host,"--port",str(redis),"--save",""],{})
    wait(cache,"redis.log",lambda: up(redis))
    config_tool = binary / ("privchat" if args.mode == "monolith" else "privchat-msg")
    migration_tool = binary / ("privchat" if args.mode == "monolith" else "privchat-logic")
    run(config_tool,"generate-config","config.toml")
    run(migration_tool,"migrate")
    if args.capacity:
        # Repeated psql audits should not compete with SDK/Gate TCP traffic
        # for ephemeral ports. Keep the application's DATABASE_URL unchanged.
        from urllib.parse import urlencode
        audit_url = "postgresql:///postgres?" + urlencode(dict(host=str(tmp), port=pg, user="fixture"))
        local = subprocess.check_output(
            ["psql", audit_url, "-XAt", "-v", "ON_ERROR_STOP=1", "-c",
             "SELECT inet_client_addr() IS NULL AND current_setting('port')::int=" + str(pg)],
            cwd=tmp, env=env, text=True, timeout=10).strip()
        if local != "t":
            raise RuntimeError("capacity audit did not reach the fixture over its Unix socket")
        print("capacity PostgreSQL audit via Unix socket", flush=True)
    if args.raft or single_directory or args.expire_soak or args.mode == "monolith":
        def sql(statement, *, timeout=10):
            url=audit_url if args.capacity else db["DATABASE_URL"]
            return subprocess.check_output(["psql",url,"-XAt","-v","ON_ERROR_STOP=1","-c",statement],
                                           cwd=tmp,env=env,text=True,timeout=timeout).strip()
    def auth_call(op, payload, reject=False, *, bump=None, unavailable=False):
        # Use only this process's ephemeral loopback fixture. Never print
        # response bodies or pass any credential on a command line.
        from http.client import HTTPConnection
        conn=HTTPConnection(host,admin,timeout=12)
        try:
            endpoint="/api/service/auth/"+op if bump is None else f"/api/service/users/{bump}/sessions/bump"
            conn.request("POST",endpoint,json.dumps(payload),
                {"Content-Type":"application/json","X-Service-Key":db["SERVICE_MASTER_KEY"]})
            response=conn.getresponse()
            raw=response.read()
            if unavailable:
                assert response.status==503,("expected quorum barrier refusal",response.status)
                return
            result=json.loads(raw)
            if reject:
                assert response.status==401 and result["code"]!=0,(op,response.status,result["code"])
                return
            assert response.status==200 and result["code"]==0,(op,response.status,result["code"])
            return result["data"]
        finally:
            conn.close()

    def prepare_refresh():
        uid=int(sql("SELECT min(user_id) FROM privchat_users WHERE user_id>=100000000"))
        def issue():
            issued=auth_call("issue",dict(user_id=uid,device_info=dict(app_id="ios",
                device_name="fixture",device_model="fixture",os_version="1",app_version="1")))
            return {field:issued[field] for field in ("refresh_token","device_id")}
        active,revoked=issue(),issue()
        assert auth_call("refresh",active)["refresh_token"]==active["refresh_token"]
        for n in (1,0):
            assert auth_call("revoke",dict(refresh_token=revoked["refresh_token"]))["revoked_count"]==n
        auth_call("refresh",revoked,True)
        state=f"""SELECT md5(to_jsonb(r)::text),h.operation_id FROM privchat_refresh_tokens r
            JOIN privchat_refresh_heads h USING(user_id) WHERE user_id={uid} ORDER BY jti"""
        expected=sql(state)
        assert len(expected.splitlines())>=2
        def verify():
            assert sql(state)==expected
            auth_call("refresh",revoked,True)
            assert auth_call("refresh",active)["refresh_token"]==active["refresh_token"]
            print("verified refresh metadata, durable revocation and active renewal",flush=True)
        return verify

    if needs_standby:
        standby, pg_front = port(), port()
        run("pg_basebackup","-D","standby","-R","-X","stream","-c","fast","-U","fixture","-h",host,"-p",str(pg))
        replica=start("standby.log",pg_command("standby", standby),{})
        wait(replica,"standby.log",lambda: up(standby))
        starting.close()
        sql("ALTER SYSTEM SET synchronous_standby_names='*'")
        sql("SELECT pg_reload_conf()")
        wait(replica,"standby.log",lambda: sql("SELECT sync_state FROM pg_stat_replication WHERE state='streaming'")=="sync")
        if not split_soak:
            endpoint = stack.enter_context(socket.socket())
            endpoint.bind((host,pg_front))
            endpoint.listen()
            writer = [pg]
            threading.Thread(target=balance,args=(endpoint,writer,[]),daemon=True).start()
            db["DATABASE_URL"]=f"postgres://fixture@{host}:{pg_front}/postgres"
        def direct(statement):
            return subprocess.check_output(["psql","-XAt","-v","ON_ERROR_STOP=1",
                    "-U","fixture","-h",str(tmp) if split_soak else host,"-p",str(standby),"-d","postgres","-c",statement],
                    cwd=tmp,env=env,text=True,timeout=10).strip()
        def promote(before_route=None):
            # Fence the old primary and keep clients off the promoted DB
            # while verifying what survived physical replication alone.
            run("pg_ctl","-D","pg","-m","immediate","-w","stop")
            postgres.wait(timeout=10)
            if args.lost_commit_receipt:
                direct("SELECT pg_wal_replay_resume()")
            run("pg_ctl","-D","standby","-w","promote")
            assert direct("SELECT pg_is_in_recovery()")=="f"
            if before_route:
                before_route(direct)
            writer[0]=standby
            assert sql("SELECT pg_is_in_recovery()")=="f"

    if args.db_tests:
        test_env={**env,**db,"PRIVCHAT_TEST_DATABASE_URL":db["DATABASE_URL"],"PRIVCHAT_TEST_REDIS_URL":db["REDIS_URL"]}
        ignored = [
            "regional_proposal_rechecks_policy_in_postgres",
            "regional_series_prefix_retry_in_postgres",
            "regional_relationship_replay_in_postgres",
            "regional_create_group_replay_in_postgres",
            "regional_difference_overlap_in_postgres",
            "regional_membership_replay_in_postgres",
            "redis_leases_fail_closed_and_discover_remote_owner",
        ]
        cases = [("privchat", ["--lib", name, "--", "--ignored"]) for name in ignored]
        cases.extend([
            ("privchat", ["--lib", "atomic_commit_freezes_group_recipients_and_outbox", "--", "--nocapture"]),
            ("privchat", ["--test", "assistant_direct_test"]),
            ("privchat", ["--test", "regional_assistant", "--test", "regional_account",
                          "--test", "regional_group_profile", "--test", "regional_push",
                          "--test", "regional_device", "--test", "regional_login", "--test", "regional_refresh"]),
            ("privchat-msg", ["lost_commit_receipt_publishes_prefix_before_blocked_suffix", "--", "--ignored"]),
            ("privchat-msg", ["retired_device_sequence_fences_old_term_and_rolls_back", "--", "--ignored"]),
        ])
        for package, case in cases:
            run_test=subprocess.run(["cargo","test","--locked","-p",package,*case],env=test_env,cwd=root,check=False,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True)
            assert run_test.returncode == 0, run_test.stdout[-2400:]
            assert "running 0 tests" not in run_test.stdout and "skip atomic" not in run_test.stdout
            print(run_test.stdout.split("test result:")[-1].strip())
    cfg = tmp/"config.toml"
    text = cfg.read_text().replace('0.0.0.0',host).replace('# host = "127.0.0.1"', 'host = "127.0.0.1"')
    for before,after in [(9001,tcp),(9080,ws),(9090,admin),(9880,http),(6379,redis)]:
        text = text.replace("port = "+str(before)+"\n","port = "+str(after)+"\n").replace(":"+str(before),":"+str(after))
    if media_restart:
        import sys
        static_port = port()
        storage = tmp/"storage/files"
        storage.mkdir(parents=True, exist_ok=True)
        static = start("media-http.log", [sys.executable, "-m", "http.server",
                       str(static_port), "--bind", host, "--directory", str(storage)], {})
        wait(static, "media-http.log", lambda: up(static_port))
        text = text.replace("http://127.0.0.1:8000", f"http://{host}:{static_port}")
        # Sequence increments survive rollback, exposing speculative inserts.
        sql("""CREATE SEQUENCE media_insert_attempt;
            CREATE FUNCTION record_media_attempt() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN PERFORM nextval('media_insert_attempt'); RETURN NEW; END $$;
            CREATE TRIGGER record_media_attempt BEFORE INSERT ON privchat_message_file_refs
            FOR EACH ROW EXECUTE FUNCTION record_media_attempt()""")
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
        keys={f"gate-{i}":secrets.token_hex(32) for i in range(args.reconnect_gates or 2)}
        def start_msg():
            return start("msg.log",[binary/"privchat-msg","--config-file","config.toml",*extra_args],
                         {**db,**discovery_env.get("1", {}),"PRIVCHAT_MSG_BIND":f"{host}:{msg}","PRIVCHAT_GATE_KEYS":json.dumps(keys)})

        def reject_conflicting_sender(current):
            current.kill()
            current.wait(timeout=10)
            assert sql("UPDATE privchat_users SET user_type=0 WHERE user_id=1 RETURNING user_id").splitlines()[0] == "1"
            rejected = start_msg()
            deadline = time.monotonic() + 65
            while rejected.poll() is None and time.monotonic() < deadline:
                if up(msg):
                    raise ValueError("Msg accepted Gate ingress with conflicting system account")
                time.sleep(.02)
            if (rejected.poll() in (None, 0) or up(msg)
                    or "system user ID occupied by a non-system account" not in (tmp/"msg.log").read_text()
                    or sql("SELECT user_type FROM privchat_users WHERE user_id=1") != "0"):
                raise ValueError("Msg failed to reject conflicting system account cleanly")
            print("PASS Msg rejected conflicting system account before Gate ingress", flush=True)

        discovery_env, gate_ports = {}, {}
        seeds = [f"{host}:{msg}"]
        if args.raft:
            seeds += [f"{host}:{port()}" for _ in range(args.raft_voters - 1)]
            peers = [dict(id=i+1, region="local", msg=seed, addr=f"{host}:{port()}", pin=pin)
                     for i,seed in enumerate(seeds)]
            if args.replace_voter:
                seeds.append(f"{host}:{port()}")
                peers.append(dict(id=4,region="local",msg=seeds[-1],addr=f"{host}:{port()}",pin=pin,spare=True))
            if args.follower_ingress:
                for peer in peers:
                    peer["ingress"] = f"{host}:{port()}"
                    if args.routed_ingress:
                        peer["routed"] = True
            if args.live_topology:
                topology = tmp / "advertisement.json"
                published = {p["id"]: p["ingress"] for p in peers}
                if args.pool_cut:
                    from raft_reconnect import ObservedLink
                    relays = {}
                    for node, address in published.items():
                        relay = ObservedLink(stack, int(address.split(":")[1]))
                        published[node] = f"{host}:{relay.port}"
                        relays[published[node]] = relay
                topology.write_text(json.dumps(dict(revision=1, endpoints=list(published.values()))))
            archive_config = ""
            if args.replace_voter or args.archive_restore or args.archive_stall:
                archive_config='archive_dir="archive"\ncheckpoint_entries=4\n'
            elif args.capacity in ("group","soak"):
                archive_config='archive_dir="archive"\ncheckpoint_entries=512\n'
            credentials = {str(p["id"]): secrets.token_hex(32) for p in peers}
            if not args.archive_stall: (tmp/"archive").mkdir()
            sample_raft = args.shard_failover or args.acceptance in ("migrate", "burst") or args.archive_stall or args.projection_timeout or bool(args.capacity or args.partition_fixture)
            if sample_raft: (tmp/"metrics").mkdir()
        if args.directory:
            from directory_fixture import CALL_SWEEP_GRANTS, CHANNEL_WRITER_GRANTS, configure
            gate_ports = {node: port() for node in keys}
            file_ports = {}
            if single_directory or split_soak or (args.remote_projection and args.acceptance == "crash"):
                file_ports = {"file-1": port(), "file-2": port()}
            backup = None
            if split_soak or (args.remote_projection and args.acceptance == "crash"):
                backup = (f"{host}:{port()}", f"{host}:{port()}")
            endpoints = [p["ingress"] for p in peers] if routed_split else seeds
            discovery_env = configure(tmp, f"{host}:{port()}", endpoints,
                                  {node: f"{host}:{t}" for node,t in gate_ports.items()},
                                  projection=f"{host}:{port()}" if args.remote_projection else None,
                                  files={node: f"{host}:{port()}" for node in file_ports}, backup=backup, split_clients=split_soak,
                                  msg_issuer=single_directory or routed_crash, routed=routed_split)
            logic_env = dict(db)
            if routed_crash:
                # One SQL session shared as a budget across all three voters.
                # The role is physically replicated before the forced PG failover.
                sql("CREATE ROLE msg_guard LOGIN CONNECTION LIMIT 1")
                guard_url = db["DATABASE_URL"].replace("fixture@", "msg_guard@")
                for voter in range(1, args.raft_voters + 1):
                    discovery_env[str(voter)]["DATABASE_URL"] = (
                        f"{guard_url}?application_name=msg-voter-{voter}")
            if single_directory:
                def role_url(role):
                    if not args.capacity:
                        return db["DATABASE_URL"].replace("fixture@", role+"@")
                    # Scope the generated password to one role and keep it out of argv.
                    secret = secrets.token_hex(24)
                    subprocess.run(["psql", audit_url, "-Xq", "-v", "ON_ERROR_STOP=1"],
                                   cwd=tmp, env=env, input=f"ALTER ROLE {role} PASSWORD '{secret}';",
                                   text=True, check=True, timeout=10)
                    return db["DATABASE_URL"].replace(f"fixture:{password}@", f"{role}:{secret}@")

                # Msg may own the writer lock, but has no application table grants.
                sql("CREATE ROLE msg_guard LOGIN CONNECTION LIMIT 1")
                discovery_env["1"]["DATABASE_URL"] = role_url("msg_guard")

                # Reuse one PostgreSQL backend across transactions. An IMMUTABLE
                # wrapper around now() would freeze time at the first EXECUTE.
                ticks = subprocess.check_output(
                    ["psql", db["DATABASE_URL"], "-XqAt", "-v", "ON_ERROR_STOP=1"],
                    input="""PREPARE ticks AS SELECT now_millis(),(extract(epoch from now())*1000)::bigint;
                             EXECUTE ticks;
                             SELECT pg_sleep(0.05);
                             EXECUTE ticks;
                          """, cwd=tmp, env=env, text=True, timeout=10)
                pairs = [tuple(map(int, row.split("|"))) for row in ticks.splitlines() if row]
                assert len(pairs) == 2 and all(a == b for a, b in pairs) and pairs[0][0] < pairs[1][0]
                print("PASS prepared login clock advanced across transactions", flush=True)
                sql("""CREATE ROLE channel_writer LOGIN;
                       ALTER ROLE channel_writer SET log_statement='all';
                     """ + CHANNEL_WRITER_GRANTS + """
                       CREATE TABLE direct_changes(actor text,channel bigint,relation text,transaction_id bigint);
                       GRANT INSERT ON direct_changes TO channel_writer;
                       CREATE FUNCTION record_direct() RETURNS trigger LANGUAGE plpgsql AS $$
                       BEGIN
                           INSERT INTO direct_changes VALUES(current_user,NEW.channel_id,TG_TABLE_NAME,txid_current());
                           RETURN NEW;
                       END $$;
                       CREATE TRIGGER direct_created AFTER INSERT ON privchat_channels
                           FOR EACH ROW EXECUTE FUNCTION record_direct();
                       CREATE TRIGGER participant_created AFTER INSERT ON privchat_channel_participants
                           FOR EACH ROW EXECUTE FUNCTION record_direct();
                       CREATE TRIGGER view_created AFTER INSERT ON privchat_user_channels
                           FOR EACH ROW EXECUTE FUNCTION record_direct();
                       CREATE TABLE preference_changes(actor text,uid bigint,channel bigint,was_hidden boolean,hidden boolean,version bigint);
                       GRANT INSERT ON preference_changes TO channel_writer;
                       CREATE FUNCTION record_preference() RETURNS trigger LANGUAGE plpgsql AS $$
                       BEGIN
                           INSERT INTO preference_changes VALUES(current_user,NEW.user_id,NEW.channel_id,OLD.is_hidden,NEW.is_hidden,NEW.sync_version);
                           RETURN NEW;
                       END $$;
                       CREATE TRIGGER record_preference AFTER UPDATE OF is_muted,is_hidden,is_pinned
                       ON privchat_user_channels FOR EACH ROW EXECUTE FUNCTION record_preference()""")
                sql("CREATE ROLE call_sweeper LOGIN; ALTER ROLE call_sweeper SET log_statement='all'; "
                    + CALL_SWEEP_GRANTS)
                logic_env["PRIVCHAT_CALL_SWEEP_DATABASE_URL"] = (
                    role_url("call_sweeper") + "?application_name=logic-sweep")
                logic_env["PRIVCHAT_LOOKUP_FAILURES"] = "1"
                discovery_env["1"]["PRIVCHAT_LOOKUP_FAILURES"] = "1"
                from directory_fixture import (CALL_EFFECT_GRANTS, CALL_MUTATION_GRANTS,
                                               CALL_INVITE_GRANTS, CALL_PEER_GRANTS,
                                               RTC_WRITER_GRANTS, MESSAGE_COMMIT_GRANTS)
                sql(MESSAGE_COMMIT_GRANTS)
                if not args.capacity:
                    sql("""ALTER ROLE message_writer SET log_statement='all';
                           CREATE TRIGGER check_system_bootstrap AFTER INSERT ON privchat_users
                           FOR EACH ROW WHEN (NEW.user_id = 1)
                           EXECUTE FUNCTION require_message_writer()""")
                # The fixture audits participant and user-channel inserts for group joins too.
                sql("GRANT INSERT ON direct_changes TO message_writer")
                logic_env["PRIVCHAT_MESSAGE_COMMIT_DATABASE_URL"] = (
                    role_url("message_writer") + "?application_name=logic-messages")
                discovery_env["1"]["PRIVCHAT_REMOTE_MESSAGE_COMMIT"] = "1"
                sql("CREATE ROLE call_mutator LOGIN; CREATE ROLE call_effect_writer LOGIN; "
                    "ALTER ROLE call_effect_writer SET log_statement='all'; "
                    "CREATE ROLE call_inviter LOGIN; CREATE ROLE call_signaller LOGIN; "
                    "CREATE ROLE rtc_writer LOGIN; "
                    + CALL_MUTATION_GRANTS + CALL_EFFECT_GRANTS + CALL_INVITE_GRANTS
                    + CALL_PEER_GRANTS + RTC_WRITER_GRANTS)
                logic_env["PRIVCHAT_CALL_INVITE_DATABASE_URL"] = role_url("call_inviter")
                logic_env["PRIVCHAT_CALL_PEER_DATABASE_URL"] = role_url("call_signaller")
                logic_env["PRIVCHAT_RTC_DATABASE_URL"] = role_url("rtc_writer")
                (tmp / "rtc.json").write_text(json.dumps({"enabled": True, "peer": {"enabled": True}}))
                logic_env["PRIVCHAT_CALL_CONFIG"] = str(tmp / "rtc.json")
                logic_env["PRIVCHAT_CALL_MUTATION_DATABASE_URL"] = (
                    role_url("call_mutator") + "?application_name=logic-mutation")
                logic_env["PRIVCHAT_CALL_EFFECT_DATABASE_URL"] = (
                    role_url("call_effect_writer") + "?application_name=logic-effects")
                logic_env["PRIVCHAT_CHANNEL_DATABASE_URL"] = (
                    role_url("channel_writer") + "?application_name=logic-channels")
                discovery_env["1"]["PRIVCHAT_REMOTE_CHANNELS"] = "1"
                sql("""CREATE ROLE admin_reader LOGIN;
                       ALTER ROLE admin_reader SET log_statement='all';
                       GRANT SELECT(message_id,channel_id,sender_id,pts,local_message_id,message_type,content,metadata,
                                    reply_to_message_id,created_at,updated_at,deleted,deleted_at,revoked,revoked_at,revoked_by,
                                    read_detail_expires_at) ON public.privchat_messages TO admin_reader;
                       GRANT SELECT(channel_id,pts,server_msg_id,message_type) ON public.privchat_commit_log TO admin_reader;
                       GRANT SELECT(user_id,username,display_name,avatar_url,user_type,status)
                         ON privchat_users TO admin_reader;
                       GRANT SELECT(channel_id,channel_type,direct_user1_id,direct_user2_id,group_id,create_source,create_source_id)
                         ON privchat_channels TO admin_reader;
                       GRANT SELECT(group_id,user_id,left_at) ON privchat_group_members TO admin_reader""")
                logic_env["PRIVCHAT_ADMIN_READ_DATABASE_URL"] = (
                    role_url("admin_reader") + "?application_name=logic-planner")
                discovery_env["1"]["PRIVCHAT_REMOTE_ADMIN_READS"] = "1"
                sql("""CREATE ROLE history_reader LOGIN;
                       ALTER ROLE history_reader SET log_statement='all';
                       GRANT SELECT ON privchat_login_logs TO history_reader""")
                logic_env["PRIVCHAT_MODERATION_DATABASE_URL"] = db["DATABASE_URL"]
                logic_env["PRIVCHAT_LOGIN_HISTORY_DATABASE_URL"] = (
                    role_url("history_reader") + "?application_name=logic-planner")
                sql("""CREATE ROLE login_writer LOGIN;
                       GRANT SELECT, INSERT, UPDATE(notification_sent,notification_method,notification_sent_at)
                          ON privchat_login_logs TO login_writer;
                       GRANT USAGE ON SEQUENCE privchat_login_logs_log_id_seq TO login_writer;
                       GRANT SELECT, INSERT, UPDATE, DELETE ON privchat_login_notices TO login_writer;
                       CREATE SEQUENCE notice_attempt;
                       CREATE SEQUENCE failed_notice_log;
                       GRANT USAGE ON SEQUENCE notice_attempt TO login_writer;
                       GRANT SELECT, UPDATE ON SEQUENCE failed_notice_log TO login_writer;
                       CREATE TABLE notice_claims(log_id bigint, claimed bigint, old_due bigint, new_due bigint);
                       GRANT INSERT ON notice_claims TO login_writer;
                       CREATE FUNCTION record_notice_claim() RETURNS trigger LANGUAGE plpgsql AS $$
                       BEGIN
                           INSERT INTO notice_claims VALUES(NEW.log_id, now_millis(), OLD.due_at, NEW.due_at);
                           RETURN NEW;
                       END $$;
                       CREATE TRIGGER track_claim AFTER UPDATE OF due_at ON privchat_login_notices
                           FOR EACH ROW EXECUTE FUNCTION record_notice_claim();
                       CREATE FUNCTION lose_notice_ack() RETURNS trigger LANGUAGE plpgsql AS $$
                       BEGIN
                           IF NOT (SELECT is_called FROM failed_notice_log) THEN
                               PERFORM setval('failed_notice_log', NEW.log_id);
                           END IF;
                           IF NEW.log_id=(SELECT last_value FROM failed_notice_log) THEN
                               IF nextval('notice_attempt') <= 2 THEN
                                   RAISE EXCEPTION 'test lost notice receipt';
                               END IF;
                           END IF;
                           RETURN NEW;
                       END $$;
                       CREATE TRIGGER fail_notice BEFORE UPDATE OF notification_sent ON privchat_login_logs
                          FOR EACH ROW EXECUTE FUNCTION lose_notice_ack();
                       GRANT SELECT ON privchat_service_directory,privchat_service_slots,
                           privchat_service_registrations TO login_writer;
                       GRANT UPDATE(revision) ON privchat_service_directory TO login_writer;
                       GRANT UPDATE(ready) ON privchat_service_slots TO login_writer;
                       CREATE FUNCTION check_login_writer() RETURNS trigger LANGUAGE plpgsql AS $$
                       BEGIN
                           IF current_user <> 'login_writer' THEN
                               RAISE EXCEPTION 'login audit bypassed Logic';
                           END IF;
                           RETURN NEW;
                       END $$;
                       CREATE TRIGGER check_login_writer BEFORE INSERT ON privchat_login_logs
                          FOR EACH ROW EXECUTE FUNCTION check_login_writer()""")
                logic_env["PRIVCHAT_LOGIN_WRITE_DATABASE_URL"] = (
                    role_url("login_writer") + "?application_name=logic-login")
                discovery_env["1"]["PRIVCHAT_REMOTE_LOGIN_HISTORY"] = "1"
                discovery_env["1"]["PRIVCHAT_REMOTE_LOGIN_WRITE"] = "1"
                for mode in ({}, {**discovery_env["1"], "PRIVCHAT_RAFT_CONFIG": "raft.toml"}):
                    check = subprocess.run(
                        [binary/"privchat-msg", "--config-file", "config.toml"],
                        cwd=tmp, env={**env, **db, **mode, "PRIVCHAT_REMOTE_LOGIN_HISTORY":"0",
                                      "PRIVCHAT_REMOTE_LOGIN_WRITE":"0", "PRIVCHAT_REMOTE_ADMIN_READS":"0",
                                      "PRIVCHAT_REMOTE_CHANNELS":"1", "PRIVCHAT_MSG_BIND": f"{host}:{msg}",
                                      "PRIVCHAT_GATE_KEYS": json.dumps(keys)},
                        capture_output=True, timeout=10)
                    if check.returncode != 1 or b"standalone channels require registered single Msg" not in check.stderr:
                        raise RuntimeError("invalid standalone channel configuration was not rejected")
                for mode in ({}, {**discovery_env["1"], "PRIVCHAT_RAFT_CONFIG": "raft.toml"}):
                    check = subprocess.run(
                        [binary/"privchat-msg", "--config-file", "config.toml"],
                        cwd=tmp, env={**env, **db, **mode, "PRIVCHAT_REMOTE_LOGIN_HISTORY": "1",
                                      "PRIVCHAT_MSG_BIND": f"{host}:{msg}",
                                      "PRIVCHAT_GATE_KEYS": json.dumps(keys)},
                        capture_output=True, timeout=10)
                    if check.returncode != 1 or b"standalone login history requires registered single Msg" not in check.stderr:
                        raise RuntimeError("invalid standalone history configuration was not rejected")
            if args.remote_projection:
                if args.acceptance == "burst":
                    logic_env["PRIVCHAT_SUBMIT_TIMING"] = "1"
                if split_soak or args.acceptance == "burst":
                    logic_env["PRIVCHAT_LOOKUP_FAILURES"] = "1"
                planner = db["DATABASE_URL"] + "?application_name=logic-planner"
                projector = db["DATABASE_URL"] + "?application_name=logic-projector"
                if args.acceptance == "crash":
                    planner += "&options=-c%20log_statement%3Dall"
                    projector += "&options=-c%20log_statement%3Dall"
                if args.acceptance == "crash" or split_soak:
                    for voter in range(1, args.raft_voters + 1):
                        discovery_env[str(voter)]["PRIVCHAT_RAFT_LOGIN_NOTICES"] = "1"
                logic_env.update(PRIVCHAT_MODERATION_DATABASE_URL=db["DATABASE_URL"],
                                 PRIVCHAT_MODERATION_PLAN_DATABASE_URL=planner,
                                 PRIVCHAT_PROJECTION_DATABASE_URL=projector)
            if file_ports:
                writer_url = db["DATABASE_URL"] + "?application_name=logic-publication"
                if single_directory:
                    writer_url += "&options=-c%20log_statement%3Dall"
                logic_env.update(PRIVCHAT_PUBLICATION_DATABASE_URL=db["DATABASE_URL"],
                                 PRIVCHAT_PUBLICATION_WRITE_DATABASE_URL=writer_url)
            if split_soak:
                from directory_fixture import SoakHA
                ha = SoakHA(sql, direct)
                logic_env["DATABASE_URL"] = db["DATABASE_URL"] + "?application_name=directory-a"
            if catalog_test:
                logic_env["PRIVCHAT_LOGIC_CATALOG_RPC"] = "1"
                if single_directory:
                    logic_env["PRIVCHAT_LOGIC_CATALOG_RTC"] = "1"
                    logic_env["PRIVCHAT_LOGIC_CATALOG_PUSH"] = "1"
                    logic_env["PRIVCHAT_LOGIC_CATALOG_PUSH_WRITE"] = "1"
                    invalid = subprocess.run(
                        [binary/"privchat-logic", "--reads", "--config-file", "logic.json"],
                        cwd=tmp, env={**env, **logic_env,
                                      "PRIVCHAT_MODERATION_PLAN_DATABASE_URL": db["DATABASE_URL"]},
                        capture_output=True, timeout=10)
                    if not invalid.returncode or b"PRIVCHAT_LOGIC_CATALOG_PUSH requires" not in invalid.stderr:
                        raise AssertionError("Logic did not reject direct push reads with a planner")
                    print("PASS Logic refuses direct push reads with a regional planner", flush=True)
                    logic_env["PRIVCHAT_LOGIC_CATALOG_PUSH_STATUS"] = "1"
                    logic_env["PRIVCHAT_LOGIC_CATALOG_PUSH_UPDATE"] = "1"
                    logic_env["PRIVCHAT_LOGIC_CATALOG_CALL_UNREGISTER"] = "1"
                    invalid = subprocess.run(
                        [binary/"privchat-logic", "--reads", "--config-file", "logic.json"],
                        cwd=tmp, env={**env, **logic_env,
                                      "PRIVCHAT_MODERATION_PLAN_DATABASE_URL": db["DATABASE_URL"]},
                        capture_output=True, timeout=10)
                    if not invalid.returncode or b"PRIVCHAT_LOGIC_CATALOG_PUSH_STATUS requires" not in invalid.stderr:
                        raise AssertionError("Logic accepted direct push status with a planner")
                    print("PASS Logic refuses direct push status with a regional planner", flush=True)
                    logic_env["PRIVCHAT_LOGIC_CATALOG_CONTACT_LISTS"] = "1"
                    logic_env["PRIVCHAT_LOGIC_CATALOG_CONTACTS"] = "1"
                    logic_env["PRIVCHAT_LOGIC_CATALOG_BLOCK_WRITE"] = "1"
                    invalid = subprocess.run(
                        [binary/"privchat-logic", "--reads", "--config-file", "logic.json"],
                        cwd=tmp, env={**env, **logic_env,
                                      "PRIVCHAT_MODERATION_PLAN_DATABASE_URL": db["DATABASE_URL"]},
                        capture_output=True, timeout=10)
                    if not invalid.returncode or b"PRIVCHAT_LOGIC_CATALOG_CONTACTS requires" not in invalid.stderr:
                        raise AssertionError("Logic accepted direct contact reads with a planner")
                    print("PASS Logic refuses direct contact reads with a regional planner", flush=True)
                    logic_env["PRIVCHAT_LOGIC_CATALOG_PRIVACY"] = "1"
                    logic_env["PRIVCHAT_LOGIC_CATALOG_PRIVACY_WRITE"] = "1"
            logic = start("logic.log", [binary/"privchat-logic", "--reads" if args.remote_projection or single_directory else "--directory-only",
                                         "--config-file", "logic.json"], logic_env)
            if args.remote_projection:
                from directory_fixture import ProjectionAudit
                projection_audit = ProjectionAudit(sql, logic, args.raft_groups)
            if split_soak:
                alternate = start("backup.log", [binary/"privchat-logic", "--reads",
                    "--config-file", "backup.json"], dict(logic_env, DATABASE_URL=db["DATABASE_URL"]+"?application_name=directory-b"))
                wait(alternate, "backup.log", lambda: all(up(int(a.rsplit(":", 1)[1])) for a in backup))
            elif backup:
                def replace_logic():
                    from gate_msg_acceptance import until
                    standby = start("backup.log", [binary/"privchat-logic", "--reads",
                                    "--config-file", "backup.json"], logic_env)
                    wait(standby, "backup.log", lambda: all(up(int(a.rsplit(":", 1)[1])) for a in backup))
                    assert logic.poll() is None
                    logic.kill()
                    assert logic.wait(timeout=5) == -signal.SIGKILL
                    projection_audit.logic = standby
                    sql("""CREATE TABLE before_logic_switch AS
                           SELECT role,node,expires_at,generation,lease_id FROM privchat_service_slots
                           WHERE cluster='fixture' AND role IN (1,2,3,4)""")
                    def renewed():
                        assert standby.poll() is None
                        rows = sql("""SELECT s.role,s.node FROM privchat_service_slots s
                            JOIN before_logic_switch b USING (role,node)
                            WHERE s.cluster='fixture' AND s.expires_at>b.expires_at
                            AND s.generation=b.generation AND s.lease_id=b.lease_id
                            AND s.expires_at>clock_timestamp() AND NOT s.retired
                            AND NOT s.draining""")
                        return set(rows.splitlines()) == (
                            {f"1|{name}" for name in keys} | {"2|1", "2|2", "2|3",
                            "3|file-1", "3|file-2", "4|issuer"} | ({"4|msg-issuer"} if routed_crash else set()))
                    until(renewed, 25)
                    if routed_crash:
                        verify_msg_writer_session(sql, writer_session, voter=args.leader)
                    print("remote Logic replaced and leases renewed", flush=True)
            if file_ports:
                from phase3_upload import UploadProbe
                uploads = UploadProbe(tmp, binary, file_ports, discovery_env, start, sql, db["DATABASE_URL"], defer=split_soak or single_directory)
        if args.raft:
            voters = {}
            def launch(i):
                path = tmp/f"raft-{i}.toml"
                initial = not path.exists()
                path.write_text(f'groups={args.raft_groups}\ncluster="fixture"\nregion="local"\nnode_id={i}\ndir="node-{i}"\n' +
                    archive_config +
                    ('[pressure]\nprojection_timeout_seconds=16\n' if args.projection_timeout else '') +
                    "".join("[[peers]]\n"+"".join(f"{k}={json.dumps(v)}\n" for k,v in p.items()) for p in peers))
                node_cmd=[binary/"privchat-msg","--config-file","config.toml",*extra_args]
                if args.partition_fixture:
                    node_cmd=[args.partition_fixture.resolve(),"--ignored","--exact","partition_fixture_node","--nocapture"]
                voters[i] = start(f"raft-{i}.log",node_cmd,
                    {**db, **discovery_env.get(str(i), {}), **({"PRIVCHAT_PROJECTOR_FIXTURE":"1"} if args.projector_exit else {}),
                     **({"PRIVCHAT_SNAPSHOT_LOSS_FIXTURE":"1"} if args.drop_first_snapshot else {}),
                     **({"PRIVCHAT_PARTITION_FIXTURE":"1"} if args.partition_fixture else {}), "PRIVCHAT_MSG_BIND": seeds[i-1], "PRIVCHAT_GATE_KEYS": json.dumps(keys),
                     "PRIVCHAT_DIRECTORY_ROUTED": "1" if routed_split else "0",
                     **({"PRIVCHAT_MSG_ADVERTISE_FILE":str(topology)} if args.live_topology else {}),
                     **({"PRIVCHAT_MSG_ADVERTISE":""} if args.capacity=="link" else {}),
                     "PRIVCHAT_RAFT_CONFIG":str(path), "PRIVCHAT_RAFT_KEYS":json.dumps(credentials),
                     **({"PRIVCHAT_RAFT_CHANNEL_BATCH":"1"} if os.getenv("PRIVCHAT_RAFT_CHANNEL_BATCH")=="1" else {}),
                     **({"PRIVCHAT_BURST_TRACE_NONCE":args.burst_trace_nonce} if args.burst_trace_nonce else {}),
                     **({"PRIVCHAT_ORDER_FAILURE_TRACE":"1"} if args.capacity else {}),
                     **({"PRIVCHAT_LOOKUP_FAILURES":"1"} if split_soak or args.acceptance in ("burst", "crash") else {}),
                     **({"PRIVCHAT_SUBMIT_TIMING":"1"} if args.acceptance in ("burst","migrate") or args.capacity=="group" else {}),
                     **({"PRIVCHAT_RAFT_METRICS_DIR":str(tmp/"metrics")} if sample_raft else {}),
                     "PRIVCHAT_RAFT_BOOTSTRAP":str(int(initial))})
            def start_msg():
                if not voters:
                    for i in range(1, args.raft_voters + 1): launch(i)
                dead = [i for i,v in voters.items() if v.poll() is not None]
                for _ in range(300):
                    for i,v in voters.items():
                        if v.poll() is None and up(int(seeds[i-1].split(":")[1])):
                            for old in dead: launch(old)
                            args.leader = i
                            if args.remote_projection:
                                from gate_msg_acceptance import verify_remote_startup
                                verify_remote_startup(tmp/f"raft-{i}.log", i)
                                projection_audit.elected(i)
                            print("Raft leader",i,flush=True)
                            return v
                    time.sleep(.1)
                from gate_msg_acceptance import coordinator_progress
                raise RuntimeError(f"coordinator listener timeout {coordinator_progress(tmp, voters)}")
        server=start_msg()
        if routed_split:
            from gate_msg_acceptance import until
            def registered_routes():
                rows = sql("""SELECT node,endpoint,ready FROM privchat_service_slots
                          WHERE cluster='fixture' AND role=2 AND capabilities=17
                            AND NOT draining AND NOT retired AND expires_at>clock_timestamp()
                          ORDER BY node""")
                return rows.splitlines() == [
                    f"{i}|{endpoint}|{1 if i == args.leader else 16}"
                    for i, endpoint in enumerate(endpoints, 1)]
            until(registered_routes, 30)
        if not args.raft: wait(server,"msg.log",lambda: up(msg))
        if single_directory or routed_crash:
            from directory_fixture import verify_msg_writer_session
            writer_session = verify_msg_writer_session(sql, voter=args.leader if routed_crash else None)
        children.append(server)
        targets=[]
        if args.capacity == "link":
            link = Link(stack, int(seeds[args.leader-1].split(":")[1]) if args.raft else msg)
        if args.single_seed:
            original_seed = seeds[args.leader-1]
        for node,key in keys.items():
            t,w = gate_ports.get(node) or port(),port()
            seed = link.port if args.capacity == "link" and not targets else msg
            config=dict(node_id=node,seeds=seeds if args.raft and not (args.capacity=="link" and not targets) else [f"{host}:{seed}"],pins=[pin],tcp=f"{host}:{t}",ws=f"{host}:{w}",
                        quic=f"{host}:{t}",cert="certs/server.crt",key="certs/server.key",max_connections=12000 if args.capacity else 32 if args.acceptance else 50)
            if args.follower_ingress:
                followers = [p["ingress"] for p in peers if p["id"] != args.leader]
                if args.pool_cut:
                    followers = [address for node_id, address in published.items() if node_id != args.leader]
                config["seeds"] = [followers[len(targets) % len(followers)]]
                if args.pool:
                    config.update(pool_size=2, seeds=followers)
            if args.directory:
                config["seeds"] = []
                if routed_split:
                    config["directory_routed"] = True
            if args.single_seed:
                config["seeds"] = [original_seed]
                config["discovery_dir"] = node + "-discovery"
                (tmp/config["discovery_dir"]).mkdir(mode=0o700)
            (tmp/(node+".toml")).write_text("".join(f"{k} = {json.dumps(v)}\n" for k,v in config.items()))
            gate=start(node+".log",[binary/"privchat-gate","--config-file",node+".toml"],
                       {**proxy_env,**discovery_env.get(node, {}),"PRIVCHAT_GATE_SECRET":key,
                        **({"PRIVCHAT_GATE_CATALOG_RPC":"1"} if catalog_test else {}),
                        **({"PRIVCHAT_GATE_RPC_PROBE":"1"} if single_directory else {}),
                        **({"PRIVCHAT_GATE_TIMING":"1"} if args.verify_gate_traces else {})})
            wait(gate,node+".log",lambda: "registered at" in (tmp/(node+".log")).read_text() and up(t))
            if single_directory or routed_crash:
                assert "Gate response_trace=true" in (tmp/(node+".log")).read_text()
            if single_directory:
                wait(gate, node+".log", lambda: re.search(
                    rb"(?m)^Logic RPC probe methods=%d digest=[a-f0-9]{64}$" % (16 if catalog_test else 0), (tmp/(node+".log")).read_bytes()))
                print("PASS authenticated Logic RPC probe", node, flush=True)
                if catalog_test:
                    wait(gate,node+".log",lambda: "Gate catalog ready methods=16" in (tmp/(node+".log")).read_text())
                    probe = binary/"examples/raft_native_probe"
                    offset = (tmp/"postgres.log").stat().st_size
                    run(probe,str(t),pin,"--catalog-push")
                    with (tmp/"postgres.log").open("rb") as stream:
                        stream.seek(offset)
                        queries = stream.read()
                        owners = re.findall(rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* bound push status \*/", queries)
                        updates = re.findall(rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: INSERT INTO privchat_user_devices AS p\(user_id,device_id,platform,vendor,push_token,apns_armed", queries)
                        if updates != [b"logic-messages"] * 2:
                            raise AssertionError(f"unexpected push update writes {updates}")
                    if owners != [b"logic-channels"]:
                        raise AssertionError(f"unexpected push status queries {owners}")
                    print("PASS Gate direct push update, status, preference reads, patch merge and mismatched update denial",node,flush=True)
                    contact_offset = (tmp/"postgres.log").stat().st_size
                    run(probe,str(t),pin,"--catalog-privacy",sql("SELECT user_id FROM privchat_users WHERE user_type=0 ORDER BY user_id LIMIT 1"))
                    with (tmp/"postgres.log").open("rb") as stream:
                        stream.seek(contact_offset)
                        logs = stream.read()
                        mutations = re.findall(rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: (?:INSERT|DELETE) /\* relationship (block|unblock) \*/", logs)
                        if mutations != [(b"logic-channels", b"block")]*2 + [(b"logic-channels", b"unblock")]*2:
                            raise AssertionError(f"unexpected direct blacklist mutations {mutations}")
                        lists = re.findall(rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* bound (pending|blocks) \*/", logs)
                        if sorted(lists) != [(b"logic-channels", b"blocks"), (b"logic-channels", b"pending")]:
                            raise AssertionError(f"unexpected contact list queries {lists}")
                        reads = re.findall(
                            rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* bound contact \*/ EXISTS\(SELECT 1 FROM public\.(privchat_friendships|privchat_blacklist)",
                            logs)
                    if sorted(reads) != [(b"logic-channels", b"privchat_blacklist"), (b"logic-channels", b"privchat_friendships")]:
                        raise AssertionError(f"expected exactly one bound Logic query per contact method, got {reads}")
                    print("PASS Gate direct blacklist mutations, contact lists, checks, privacy read, concurrent update and wrong route denial",node,flush=True)
                    run(probe,str(t),pin,"--catalog-rtc")
                    assert not sql("SELECT revision FROM privchat_component_config WHERE component='rtc'")
                    try:
                        sql("""INSERT INTO privchat_component_config(component,revision,settings)
                            VALUES ('rtc','catalog-test','{"enabled":false,"livekitUrl":"","apiKeyEnv":"","apiSecretEnv":""}')""")
                        run(probe,str(t),pin,"--catalog-disabled")
                        sql("UPDATE privchat_component_config SET revision='catalog-invalid',settings='{}' WHERE component='rtc'")
                        run(probe,str(t),pin,"--catalog-invalid")
                    finally:
                        sql("DELETE FROM privchat_component_config WHERE component='rtc' AND revision IN ('catalog-test','catalog-invalid')")
                    print("PASS Gate catalog RTC public fields, reload, invalid config and mismatch",node,flush=True)
                    run(binary/"examples/raft_native_probe",str(t),pin,"--catalog-full")
                    print("PASS Gate catalog auth, list, detail, mismatch, disconnect and full offer fallback",node,flush=True)
            if args.pool:
                wait(gate, node+".log", lambda: re.search(
                    rb"(?m)^Gate pool active=2 slot=[01]\n", (tmp/(node+".log")).read_bytes()))
            targets.append(w if args.transport=="websocket" else t)
            children.append(gate)
        if (single_directory or routed_crash) and up(http):
            raise RuntimeError("Msg unexpectedly opened an embedded File HTTP listener")
        if routed_crash:
            from directory_fixture import withdraw_follower, replacement_routes
            def issuer_generation():
                return int(sql("""SELECT coalesce(max(generation),0) FROM privchat_service_slots
                    WHERE cluster='fixture' AND role=4 AND node='msg-issuer' AND ready=8
                      AND NOT draining AND NOT retired AND expires_at>statement_timestamp()"""))
            original_issuer = until(issuer_generation, 30)
            previous_term = withdraw_follower(tmp, sql, endpoints, args.leader, registered_routes)
            def routed_recovery(complete):
                return replacement_routes(tmp, endpoints, args.leader, previous_term, complete=complete)
        if args.restart:
            server.terminate()
            server.wait(timeout=15)
            server=start_msg()
            children[0]=server
            for i,node in enumerate(keys):
                wait(children[i+1],node+".log",lambda: (tmp/(node+".log")).read_text().count("registered at")>=2)
        if args.transport=="quic":
            tcp=targets[0]
    def voter_wal(i, group):
        directory = tmp/f"node-{i}"
        if group: directory = directory/f"group-{group}"
        return Journal(directory/"raft.wal")

    def journal(i, group=0):
        return voter_wal(i, group).applied

    def audit_batch(sample):
        # Freeze a finite target after SDK verification, before the final SQL join. Checkpoints
        # may advance independently while the other voters catch up.
        from gate_msg_acceptance import until
        start=time.monotonic()
        groups=range(args.raft_groups)
        target=[journal(args.leader,group=g) for g in groups]
        assert min(target)>0
        def observed():
            assert all(v.poll() is None for v in voters.values())
            metrics=sample()
            if not -1 <= metrics.get("sample_age_s",99) <= 5:
                return False
            for g,n in enumerate(target):
                row=metrics.get("groups",{}).get(str(g),{})
                if row.get("persisted_index",0)<n:
                    return False
                assert row["persisted_index"]<=row["applied_index"]<=row["committed_index"]
            persisted=list(map(int,sql("SELECT persisted FROM privchat_raft_cursor ORDER BY slot").splitlines()))
            assert len(persisted)==len(target)
            applied={str(i):[journal(i,group=g) for g in groups] for i in voters}
            if any(v[g]<target[g] for v in [persisted,*applied.values()] for g in groups):
                return False
            return dict(target=target,persisted=persisted,applied=applied,
                        elapsed_ms=round((time.monotonic()-start)*1000)),metrics
        result=until(observed,20)
        assert result[0]["elapsed_ms"]<=20000
        if args.capacity == "soak" and not args.follower_ingress:
            result[0]["direct"] = direct_evidence(tmp, seeds, args.leader)
        if split_soak:
            if routed_split and not registered_routes():
                raise RuntimeError("routed service readiness changed")
            if any(p.poll() is not None for p in (logic, alternate, replica)) or not uploads.ready():
                raise RuntimeError("Logic exited or File leases lost")
            result[0]["ha"] = ha.sample()
            result[0]["service_rss_kib"] = [int(subprocess.check_output(
                ["ps", "-o", "rss=", "-p", str(proc.pid)])) for proc in (logic, alternate, *uploads.workers)]
        return result

    def verify_media_projection(messages):
        rows = sql("""SELECT f.message_id,f.message_created_at,f.file_id,f.role,f.ordinal
            FROM privchat_message_file_refs f
            JOIN privchat_file_uploads u ON u.file_id=f.file_id AND u.business_id=f.message_id::text
            JOIN privchat_messages m ON m.message_id=f.message_id AND m.created_at=f.message_created_at
            WHERE u.business_type='message' AND u.uploader_id=m.sender_id ORDER BY 1,4""")
        projected = [tuple(map(int, row.split("|"))) for row in rows.splitlines()]
        pairs = {}
        for mid, _, fid, role, ordinal in projected:
            if ordinal != 0 or role not in (0, 1) or role in pairs.setdefault(mid, {}):
                raise RuntimeError("unexpected media role or ordinal")
            pairs[mid][role] = fid
        if len(pairs) != messages or any(set(pair) != {0, 1} for pair in pairs.values()):
            raise RuntimeError("missing original or thumbnail binding")
        for voter in voters:
            logged = []
            for group in range(args.raft_groups):
                for _, entry in voter_wal(voter, group).applied_rows():
                    raw = wal_fields(entry).get(4, b"")
                    if b'"files":[{' not in raw:
                        continue
                    event = json.loads(raw)["V1"]
                    for ref in event["files"]:
                        if (ref["message_id"] != event["message"]["message_id"]
                                or ref["message_created_at"] != event["message"]["created_at"]):
                            raise RuntimeError("WAL media reference belongs to another message")
                        logged.append(tuple(ref[k] for k in
                            ("message_id", "message_created_at", "file_id", "role", "ordinal")))
            if sorted(logged) != sorted(projected):
                raise RuntimeError(f"voter {voter} media bindings disagree with PostgreSQL")
        attempts = int(sql("SELECT last_value FROM media_insert_attempt"))
        if attempts != len(projected):
            raise RuntimeError(f"{attempts} media inserts for {len(projected)} visible references")
        print(f"verified media WAL and single projection messages={messages} refs={attempts}", flush=True)
        return set(projected)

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
                # Compaction runs independently. Compare identical entry
                # ranges, including the archived portion of each voter.
                wals = [voter_wal(i, g) for i in voters]
                if any(w.applied < n for w in wals):
                    return False
                audit = compare_prefix(wals, tmp/"archive", n)
                if len(set(audit["floors"])) > 1:
                    print("verified unequal checkpoint floors", g, audit, flush=True)
            return positions
        print("identical applied prefixes across all voters through",until(caught_up,20),flush=True)
        if args.capacity == "soak" and not args.follower_ingress:
            direct_evidence(tmp, seeds, args.leader)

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
    if single_directory and not args.capacity:
        sender_sql = b"SELECT COALESCE(user_type,0::smallint) FROM privchat_users WHERE user_id=$1"
        if not re.search(rb"(?m)^logic-planner LOG:[ \t]+execute [^:\n]+: " + re.escape(sender_sql),
                         (tmp/"postgres.log").read_bytes()):
            raise ValueError("missing Logic system sender bootstrap before SDK login")
        print("PASS Logic checked system sender before SDK login", flush=True)
    if args.raft or single_directory:
        assert sql("SELECT count(*) FROM privchat_users WHERE user_id=1 AND user_type=1")=="1"
    if args.reconnect_gates:
        from raft_reconnect import exercise
        def change_topology():
            from gate_msg_acceptance import until
            if args.routed_ingress:
                classified = [p["id"] for p in peers if p["id"] != args.leader and
                              "Msg ingress classified first channel write" in
                              (tmp / f"raft-{p['id']}.log").read_text()]
                assert classified, "no follower classified an SDK send"
                if args.pool and len(targets) == 16:
                    assert len(classified) == 2, classified
                print("routed ingress classified writes on followers", classified, flush=True)
            def publish(revision, endpoint):
                staging = topology.with_suffix(".new")
                staging.write_text(json.dumps(dict(revision=revision, endpoints=[endpoint])))
                staging.replace(topology)
            publish(3, followers[0])
            until(lambda: all("Msg topology refreshed revision=3" in (tmp/f"gate-{i}.log").read_text()
                              for i in range(len(targets))), 30)
            publish(2, followers[1])
            until(lambda: "stale or conflicting Msg topology" in (tmp/f"raft-{args.leader}.log").read_text(), 15)
            publish(3, followers[0])
            print("PASS live topology 1 -> 3, rejected 2", flush=True)
        observed = None
        if args.pool_cut:
            from raft_reconnect import Isolation
            observed = Isolation(stack, targets, relays[followers[0]], relays[followers[1]])
        exercise(tmp, sdk, {**env, **sdk_env}, observed.ports if observed else targets, start, children, sql, start_msg,
                 change_topology if args.live_topology else None, 2 if args.pool else 1, observed)
        if args.follower_ingress:
            allowed = {p["ingress"] for p in peers}
            for i in range(len(targets)):
                log = (tmp / f"gate-{i}.log").read_text().splitlines()
                addresses = [line.split("registered at ")[1] for line in log if "registered at " in line]
                if args.pool:
                    assert set(addresses[:2]) == set(followers), addresses
                    assert addresses[2:] == [followers[0]] * (3 if observed else 2), addresses
                    continue
                assert len(addresses) == 2 and addresses[0] == followers[i % len(followers)]
                assert addresses[1] in allowed, addresses
                if args.live_topology:
                    assert addresses[1] == followers[0], addresses
            print("PASS follower-only bootstrap and ingress reconnect", len(targets))
        verify_voters()
        print("PASS coordinator reconnect", len(targets), flush=True)
        raise SystemExit(0)
    if args.capacity:
        if split_soak:
            from gate_msg_acceptance import until
            until(uploads.ready, 30)
        capacity = Capacity(tmp, binary, sdk, {**env, **sdk_env, "TMPDIR":str(tmp)}, children,
                 targets, link, audit_url, voters if args.raft else None,
                 args.leader if args.raft else None,audit_batch)
        if args.expire_soak:
            from gate_msg_acceptance import until

            def audit_login(expected):
                # Verify first use on the same device, independently of SDK logs.
                query = f"""SELECT count(*)=12 AND bool_and(entries={expected} AND tokens={expected} AND devices=1)
                    FROM (SELECT user_id, count(*) entries, count(DISTINCT token_jti) tokens,
                                 count(DISTINCT device_id) devices
                          FROM privchat_login_logs WHERE user_id>=100000000 GROUP BY user_id) logins"""
                until(lambda: sql(query) == "t", 20)
                print("PASS expired soak login audit 12 accounts", 12 * expected, "tokens", flush=True)

            capacity.expiry_probe = expiry_clients, audit_login
        if single_directory:
            from gate_msg_acceptance import until

            def split_ready():
                if logic.poll() is not None or not uploads.ready():
                    return False
                rows = sql("""SELECT role,node FROM privchat_service_slots
                    WHERE cluster='fixture' AND NOT draining AND NOT retired
                      AND expires_at>statement_timestamp()
                      AND ready=CASE role WHEN 4 THEN 8 WHEN 3 THEN 6 ELSE 1 END""")
                return set(rows.splitlines()) == {
                    "1|gate-0", "1|gate-1", "2|1", "3|file-1", "3|file-2", "4|msg-issuer"}
            until(split_ready, 30)
            print("PASS split group leases before load", flush=True)
        capacity.verify_logic_registry = single_directory
        capacity.run(args.capacity, args.seconds, args.groups, args.group_rounds or 10,
                     verify=verify_voters if args.raft else None)
        if args.capacity == "group" and (single_directory or args.mode == "monolith"):
            # No pending cache worker can repair a missing committed badge.
            # Derive the expected count independently from dispatch recipients.
            checked, mismatches = map(int, sql("""
                WITH groups AS (
                    SELECT DISTINCT r.channel_id FROM privchat_client_msg_registry r
                    JOIN privchat_channels c USING(channel_id) WHERE c.channel_type=1
                ), expected AS (
                    SELECT l.channel_id, d.user_id, count(*) AS n
                    FROM groups g JOIN privchat_commit_log l USING(channel_id)
                    JOIN privchat_messages m ON (m.channel_id,m.message_id,m.pts)=
                        (l.channel_id,l.server_msg_id,l.pts)
                    JOIN privchat_message_dispatch_recipient d ON d.event_id=l.id
                    LEFT JOIN privchat_channel_read_cursor rc
                        ON (rc.channel_id,rc.user_id)=(l.channel_id,d.user_id)
                    WHERE d.user_id<>m.sender_id AND m.message_type<>5
                        AND NOT COALESCE(m.revoked,false) AND NOT COALESCE(m.deleted,false)
                        AND m.pts>COALESCE(rc.last_read_pts,0)
                    GROUP BY l.channel_id,d.user_id
                ), actual AS (
                    SELECT channel_id,user_id,unread_count FROM privchat_user_channels
                    JOIN groups USING(channel_id)
                )
                SELECT count(*), count(*) FILTER (
                    WHERE COALESCE(n,0)<>COALESCE(unread_count,0))
                FROM expected FULL JOIN actual USING(channel_id,user_id)
            """).split("|"))
            if checked < args.groups or mismatches:
                raise ValueError(f"group unread mismatch: {mismatches} of {checked} rows")
            print("PASS committed group badges", checked, flush=True)
        if single_directory:
            expected = args.groups * (args.group_rounds or 10) * 100
            actual = int(sql("SELECT count(*) FROM privchat_client_msg_registry"))
            assert actual >= expected and split_ready(), (actual, expected)
            print("PASS split group leases after load", flush=True)
            # The sender-only SELECT has a distinct first line. Count executions
            # on the Logic connection without retaining parameters or log text.
            sender_read = re.compile(
                rb"^logic-channels LOG:[ \t]+execute [^:\n]+: SELECT c\.channel_id,c\.channel_type,"
                rb"c\.direct_user1_id,c\.direct_user2_id,c\.group_id,g\.all_muted,g\.allow_member_post,")
            with (tmp/"postgres.log").open("rb") as log:
                reads = sum(bool(sender_read.match(line)) for line in log)
            if reads < expected:
                raise ValueError(f"Logic sender snapshots: {reads} for {expected} sends")
            print("PASS split group Logic sender snapshots", reads, flush=True)
            print("PASS split group Logic registry", actual, "expected at least", expected, flush=True)
        if split_soak:
            uploads.issue()
            for part in range(3):
                uploads.advance(part)
            ha.finish()
            projection_audit.verify("soak")
        if args.raft:
            print("PASS raft verified",flush=True)
        raise SystemExit(0)
    if args.acceptance:
        from gate_msg_acceptance import Acceptance
        capacity_error = Acceptance(tmp, db, args, sdk, {**env, **sdk_env, "TMPDIR":str(tmp)},
                   children, targets, hits, start, start_msg, port, up, balance,
                   promote if pending_promotion or joint_promotion else None,
                   direct if args.lost_commit_receipt else None,
                   blackout if args.pg_outage else None, uploads=uploads, replace_logic=replace_logic, admin=admin,
                   preference_probe=binary/"examples/raft_native_probe",
                   routed_recovery=routed_recovery if routed_crash else None).run()
        if routed_crash:
            until(registered_routes, 45)
            term = until(lambda: routed_recovery(True), 30)
            replacement = verify_msg_writer_session(sql, voter=args.leader)
            if replacement == writer_session:
                raise RuntimeError("writer was not replaced after coordinator and PG failover")
            writer_session = replacement
            print("PASS restricted Msg writer moved with coordinator and promoted PG", flush=True)
            print("directory replacement pools", args.leader, term, flush=True)
        if args.single_seed:
            replacement = seeds[args.leader-1]
            assert replacement != original_seed
            for node in keys:
                registrations = [line.split("registered at ")[1] for line in (tmp/(node+".log")).read_text().splitlines()
                                 if f"Gate {node} registered at " in line]
                assert registrations[0] == original_seed and registrations[-1] == replacement, registrations
            print("both Gates discovered the replacement from a single initial seed", flush=True)
            from gate_msg_acceptance import until
            for index, (node, key) in enumerate(keys.items(), 1):
                cache = tmp/(node+"-discovery")/"msg-discovery-v1.json"
                until(lambda: cache.exists() and json.loads(cache.read_text())["endpoints"][-1] == replacement)
                assert key not in cache.read_text()
                assert not up(int(original_seed.rsplit(":", 1)[1]))
                children[index].kill()
                children[index].wait(timeout=8)
                log = node+"-cold.log"
                # One refused seed and one that accepts TCP but never replies
                # to the TLS ClientHello. Both must recover from cached peers.
                with ExitStack() as cold:
                    if index == 2:
                        stalled = cold.enter_context(socket.socket())
                        stalled.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                        stalled.bind((host, int(original_seed.rsplit(":", 1)[1])))
                        stalled.listen(1)
                        stalled.settimeout(4)
                    fresh = start(log, [binary/"privchat-gate","--config-file",node+".toml"],
                                  {**proxy_env,"PRIVCHAT_GATE_SECRET":key})
                    children[index] = fresh
                    if index == 2:
                        conn = cold.enter_context(stalled.accept()[0])
                        started = time.monotonic()
                        conn.settimeout(3)
                        assert conn.recv(1) == b"\x16", "expected TLS handshake"
                    wait(fresh,log,lambda: f"Gate {node} registered at {replacement}" in (tmp/log).read_text())
                    if index == 2:
                        elapsed = time.monotonic() - started
                        assert elapsed < 3, f"blocked behind stalled seed for {elapsed:.3f}s"
                        try:
                            while conn.recv(4096):
                                pass
                        except ConnectionResetError:
                            pass
                        assert (tmp/log).read_text().count("registered at") == 1
                        print(f"stalled seed bypassed in {elapsed:.3f}s, losing socket closed",flush=True)
                assert not up(int(original_seed.rsplit(":", 1)[1]))
            print("both restarted Gates registered with the discovered coordinator while the only seed was offline", flush=True)
        if args.raft: verify_voters()
        if args.remote_projection:
            projection_audit.verify(args.acceptance)
            if args.acceptance == "crash":
                from gate_msg_acceptance import verify_admin_join, verify_message_stats
                verify_admin_join(db, admin, sql, remote_plan=True)
                verify_message_stats(db, admin, sql)
                from gate_msg_acceptance import verify_retention
                verify_retention(sql, regional=True)
                verify_voters()
        if args.acceptance=="migrate":
            from gate_msg_acceptance import until
            routes="SELECT partition_id,owner_group,epoch,previous_group,source_index FROM privchat_raft_routes WHERE epoch>0"
            if args.routed_ingress:
                evidence = [line for i in voters if i != args.leader for line in (tmp/f"raft-{i}.log").read_text().splitlines() if "Msg ingress refreshed partition=" in line]
                print(evidence, flush=True)
                assert {int(line.split("epoch=")[1]) for line in evidence} == {1, 2}
            if args.directory:
                def registrations(min_generation):
                    live = sql(f"""SELECT role,node FROM privchat_service_slots WHERE cluster='fixture'
                        AND expires_at>clock_timestamp() AND ready=1
                        AND (role=1 OR generation>={min_generation})""")
                    return set(live.splitlines()) == {f"1|{node}" for node in keys} | {f"2|{args.leader}"}
                until(lambda: registrations(1))
                offsets = {node: (tmp/(node+".log")).stat().st_size for node in keys}
            before=sql(routes)
            assert before and len(before.splitlines())==1
            def stop_all():
                for v in voters.values():
                    v.kill()
                for v in voters.values():
                    v.wait(timeout=10)
            history="""SELECT c.id,c.channel_id,c.pts,c.server_msg_id,o.event_id
                FROM privchat_commit_log c JOIN privchat_messages m ON m.message_id=c.server_msg_id AND m.pts=c.pts
                JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=c.pts
                WHERE c.content->>'content' LIKE 'gate-load-%' ORDER BY c.id"""
            heads="""SELECT c.channel_id,c.last_message_id,c.last_message_at,c.message_count,
                    c.server_latest_message_pts,c.server_latest_message_id
                FROM privchat_channels c JOIN (
                    SELECT DISTINCT ON(channel_id) channel_id,message_id,pts,created_at,
                        count(*) OVER (PARTITION BY channel_id) AS total
                    FROM privchat_messages ORDER BY channel_id,pts DESC,message_id DESC
                ) m USING(channel_id)
                WHERE (c.last_message_id,c.last_message_at,c.message_count,
                       c.server_latest_message_pts,c.server_latest_message_id)
                    =(m.message_id,m.created_at,m.total,m.pts,m.message_id)
                ORDER BY c.channel_id"""
            head_rows=sql(heads)
            assert len(head_rows.splitlines())==int(sql("SELECT count(DISTINCT channel_id) FROM privchat_messages")),head_rows
            original=sql(history)
            assert len(original.splitlines())==400
            if args.archive_restore:
                verify_refresh=prepare_refresh()
                accounts="""SELECT user_id,md5(to_jsonb(u)::text) FROM privchat_users u
                    WHERE user_id>=100000000 ORDER BY user_id"""
                push_state="""SELECT p.user_id,p.version,p.updated_at,d.id,d.push_revision,d.locale,
                        d.push_sound,d.vendor,d.apns_armed,d.created_at,d.updated_at
                    FROM privchat_user_settings p JOIN privchat_user_devices d USING(user_id)
                    WHERE p.setting_key='notifications.push' AND p.value_json @> '{"globalMute":true,"showPreview":false}'
                    AND d.locale='zh-Hans' AND NOT d.push_sound AND NOT d.apns_armed ORDER BY p.user_id"""
                devices="""SELECT user_id,md5((to_jsonb(d)-'last_ip'-'last_active_at'-'updated_at')::text)
                    FROM privchat_devices d WHERE user_id>=100000000 ORDER BY user_id,device_id"""
                audit="""SELECT log_id,md5(to_jsonb(l)::text) FROM privchat_login_logs l
                    WHERE user_id>=100000000 ORDER BY log_id"""
                audit_rows=sql(audit)
                assert len(audit_rows.splitlines())>=12
                assert sql("""SELECT count(DISTINCT user_id)=12 AND count(*)=count(DISTINCT token_jti)
                    FROM privchat_login_logs WHERE user_id>=100000000""")=="t"
                device_rows=sql(devices)
                assert len(device_rows.splitlines())>=12
                logout_count="""SELECT count(*) FROM privchat_devices WHERE user_id>=100000000
                    AND session_version>1 AND kicked_reason='user_logout'"""
                assert sql(logout_count)=="4"
                push_rows=sql(push_state)
                assert len(push_rows.splitlines())==4
                account_rows=sql(accounts)
                assert len(account_rows.splitlines())==12
                assert sql("SELECT count(*) FROM privchat_users WHERE privacy_settings->>'allow_receive_message_from_non_friend'='false' AND user_id>=100000000")=="4"
                expected={tuple(map(int,(tmp/f"burst-{i}"/"cursor").read_text().split("|"))) for i in range(4)}
                assert len(expected)==4
                ids=",".join(str(ch) for _,ch,_ in expected)
                read_state=f"""SELECT r.user_id,r.channel_id,r.last_read_pts,r.sync_version,r.updated_at,u.unread_count
                    FROM privchat_channel_read_cursor r JOIN privchat_user_channels u USING(user_id,channel_id)
                    WHERE r.channel_id IN ({ids}) ORDER BY r.channel_id,r.user_id"""
                created={int((tmp/f"burst-{i}"/"created-group").read_text()) for i in range(4)}
                assert len(created)==4
                groups=",".join(map(str,created))
                group_state=f"""SELECT g.group_id,g.name,g.owner_id,g.description,g.member_count,g.created_at,
                    g.sync_version,g.updated_at,g.settings,g.max_members,g.allow_search,
                    md5(g.qr_key),c.membership_version,m.user_id,m.role,m.sync_version,
                    p.role,p.joined_at,i.joined_pts,u.unread_count
                    FROM privchat_groups g JOIN privchat_channels c ON c.channel_id=g.group_id AND c.group_id=g.group_id
                    JOIN privchat_group_members m ON m.group_id=g.group_id
                    JOIN privchat_channel_participants p ON p.channel_id=c.channel_id AND p.user_id=m.user_id
                    JOIN privchat_user_channels u ON u.channel_id=c.channel_id AND u.user_id=m.user_id
                    JOIN privchat_channel_membership_interval i ON i.channel_id=c.channel_id AND i.user_id=m.user_id
                    WHERE g.group_id IN ({groups}) AND g.name='archive-group' AND g.member_count=2
                    AND g.settings->>'announcement'='archive announcement' AND g.max_members=37
                    AND g.description='archive description' AND NOT g.allow_search
                    AND m.role=p.role AND i.joined_pts=0 AND i.left_pts IS NULL
                    ORDER BY g.group_id,m.user_id"""
                group_rows=sql(group_state)
                assert len(group_rows.splitlines())==8
                direct_ids={int((tmp/f"burst-{i}"/"created-direct").read_text()) for i in range(4)}
                assert len(direct_ids)==4 and not created.intersection(direct_ids)
                direct_state=f"""SELECT c.channel_id,c.direct_user1_id,c.direct_user2_id,c.created_at,
                    c.sync_version,p.user_id,p.joined_at,u.sync_version FROM privchat_channels c
                    JOIN privchat_channel_participants p USING(channel_id)
                    JOIN privchat_user_channels u USING(channel_id,user_id)
                    WHERE channel_id IN ({','.join(map(str,direct_ids))}) AND c.channel_type=0
                    AND c.create_source='archive-pair' AND c.direct_user1_id<c.direct_user2_id
                    AND p.role=2 AND p.user_id IN (c.direct_user1_id,c.direct_user2_id)
                    ORDER BY c.channel_id,p.user_id"""
                pairs=[tuple(map(int,(tmp/f"burst-{i}"/"deleted-friends").read_text().split(","))) for i in range(4)]
                pair_keys=",".join(f"({a},{b}),({b},{a})" for a,b in pairs)
                friends=f"""SELECT user_id,friend_id,status,source,source_id,created_at,updated_at,sync_version,alias
                    FROM privchat_friendships WHERE (user_id,friend_id) IN ({pair_keys}) AND status=2 ORDER BY user_id,friend_id"""
                tombstones=sql(friends)
                assert len(tombstones.splitlines())==8
                direct_rows=sql(direct_state)
                assert len(direct_rows.splitlines())==8
                cursors=sql(read_state)
                assert {tuple(map(int,line.split("|")[:3])) for line in cursors.splitlines()}==expected
                assert all(line.endswith("|0") for line in cursors.splitlines())
            stop_all()
            if args.archive_restore:
                # Freeze after stopping dispatch. The paused recipient need not have
                # ACKed every message, but every observed first ACK must survive.
                delivered="""SELECT r.server_message_id,r.channel_id,r.sender_id,
                        r.recipient_user_id,r.ack_session_id,r.delivered_at,r.created_at
                    FROM privchat_message_delivery_receipts r
                    JOIN privchat_commit_log l ON l.server_msg_id=r.server_message_id
                    WHERE l.content->>'content' LIKE 'gate-load-%' AND r.receipt_type='delivered'
                    ORDER BY r.server_message_id"""
                first_acks=sql(delivered)
                assert 0<len(first_acks.splitlines())<=400
                assert len(list((tmp/"archive").glob("*.raft")))>=2
                sql("CREATE DATABASE restored TEMPLATE template0", timeout=60)
                db["DATABASE_URL"]=db["DATABASE_URL"].rsplit("/",1)[0]+"/restored"
                run("pg_restore","--exit-on-error","-d",db["DATABASE_URL"],"base.dump")
                assert not sql(delivered)
                assert not sql(history) and not sql(routes) and not sql(read_state) and not sql(group_state) and not sql(direct_state)
                assert not sql(friends) and not sql(accounts) and not sql(push_state) and not sql(devices)
                db["PRIVCHAT_RAFT_RECOVER_ARCHIVE"]="1"
                # Fail the cursor update after applying business rows, inside
                # the same transaction. A sequence records attempts even on rollback.
                assert sql("SELECT current_database()")=="restored"
                positions_query="SELECT persisted FROM privchat_raft_cursor ORDER BY slot"
                base_positions=list(map(int,sql(positions_query).splitlines()))
                sql("""CREATE SEQUENCE projection_fault_count;
                    CREATE TABLE projection_fault(hold boolean NOT NULL);
                    INSERT INTO projection_fault VALUES(true);
                    CREATE FUNCTION block_projection() RETURNS trigger LANGUAGE plpgsql AS $$
                    BEGIN
                      IF NEW.slot=2 AND NEW.persisted>OLD.persisted AND
                         (SELECT hold FROM projection_fault) THEN
                        PERFORM nextval('projection_fault_count');
                        RAISE EXCEPTION 'fixture: waiting for projection dependency';
                      END IF;
                      RETURN NEW;
                    END $$;
                    CREATE TRIGGER replay_dependency BEFORE UPDATE OF persisted ON privchat_raft_cursor
                    FOR EACH ROW EXECUTE FUNCTION block_projection()""")
            for i in voters: launch(i)
            if args.archive_restore:
                def held_projection():
                    assert all(v.poll() is None for v in voters.values())
                    assert not any(up(int(seed.rsplit(":",1)[1])) for seed in seeds)
                    state=list(map(int,sql(positions_query).splitlines()))
                    assert state[1]==base_positions[1],(state,base_positions)
                    attempts=int(sql("SELECT last_value FROM projection_fault_count"))
                    return state if attempts>=2 and state[0]>base_positions[0] else None
                held=until(held_projection,30)
                print("archive replay held group 1 while group 0 advanced",base_positions,"->",held,flush=True)
                assert sql("UPDATE projection_fault SET hold=false")=="UPDATE 1"
            children[0]=start_msg()
            if args.directory:
                until(lambda: registrations(2) and all(
                    f"registered at {seeds[args.leader-1]}".encode() in (tmp/(node+".log")).read_bytes()[offsets[node]:]
                    for node in keys), 65)
                print("directory rediscovered coordinator after voter restart", flush=True)
            if args.archive_restore:
                assert int(sql(positions_query).splitlines()[1])>held[1]
                sql("""DROP TRIGGER replay_dependency ON privchat_raft_cursor;
                       DROP FUNCTION block_projection(); DROP TABLE projection_fault;
                       DROP SEQUENCE projection_fault_count""")
            assert sql(routes)==before
            assert sql(history)==original
            assert sql(heads)==head_rows
            print("restored exact channel counts, legacy timestamps and PTS heads",flush=True)
            if args.archive_restore:
                assert sql(delivered)==first_acks
                print("recovered exact first direct delivery ACKs",len(first_acks.splitlines()),flush=True)
                assert "verified archive group=" in (tmp/f"raft-{args.leader}.log").read_text()
                assert sql("SELECT nextval('privchat_commit_log_id_seq')>max(id) FROM privchat_commit_log")=="t"
                verify_refresh()
                assert sql(group_state)==group_rows
                assert sql("SELECT nextval('privchat_group_sync_version_seq')>max(sync_version) FROM privchat_groups")=="t"
                print("recovered four group policies, announcements, member limits and exact versions",flush=True)
                assert sql(accounts)==account_rows
                assert sql(audit)==audit_rows
                assert sql("SELECT nextval('privchat_login_logs_log_id_seq')>max(log_id) FROM privchat_login_logs")=="t"
                print("recovered login audit rows with original IDs and timestamps",len(audit_rows.splitlines()),flush=True)
                assert sql(devices)==device_rows and sql(logout_count)=="4"
                print("recovered device identities, session states and versions",len(device_rows.splitlines()),flush=True)
                assert sql(push_state)==push_rows
                assert sql("SELECT nextval('privchat_user_devices_id_seq')>max(id) FROM privchat_user_devices")=="t"
                print("recovered push preferences and device settings for four accounts",flush=True)
                for seq,field in [("privchat_users_user_id_seq","user_id"),("privchat_user_entity_sync_version_seq","sync_version")]:
                    assert sql(f"SELECT nextval('{seq}')>max({field}) FROM privchat_users")=="t"
                print("recovered twelve users and privacy changes from pre-registration backup",flush=True)
                assert sql(friends)==tombstones
                assert sql("SELECT nextval('privchat_friend_sync_version_seq')>max(sync_version) FROM privchat_friendships")=="t"
                print("recovered eight friendship tombstones with original sync versions",flush=True)
                assert sql(direct_state)==direct_rows
                print("recovered four Direct channels and eight participants",flush=True)
                assert sql("SELECT nextval('privchat_channels_channel_id_seq')>max(channel_id) FROM privchat_channels")=="t"
                print("recovered four group creations and eight membership projections",flush=True)
                assert sql(read_state)==cursors
                assert sql("SELECT nextval('privchat_channel_read_cursor_sync_version_seq')>max(sync_version) FROM privchat_channel_read_cursor")=="t"
                print("restored PG backup and replayed archived messages, PTS, routes, outbox, cursor versions and unread counts",flush=True)
            verify_voters()
            stop_all()
            sql("ALTER TABLE privchat_raft_routes RENAME TO unavailable_routes")
            for i in voters: launch(i)
            until(lambda:any("partition directory lost" in (tmp/f"raft-{i}.log").read_text() for i in voters),30)
            assert not any(up(int(seed.split(":")[1])) for seed in seeds)
            print("cold restart preserved mapping, missing directory refused")
        if capacity_error:
            raise SystemExit(capacity_error)
        if routed_crash:
            from phase3_upload import sdk_upload
            until(lambda: issuer_generation() > original_issuer, 30)
            generation = uploads.interrupt("file-2")
            from phase3_upload import upload_handoff
            def switch_upload_owner():
                old = args.leader
                previous = issuer_generation()
                assert previous > original_issuer
                verify_msg_writer_session(sql, writer_session, voter=old)
                voters[old].kill()
                assert voters[old].wait(timeout=8) == -signal.SIGKILL
                def elected():
                    return next((i for i, v in voters.items() if i != old and v.poll() is None
                                 and up(int(seeds[i-1].split(":")[1]))), None)
                def handoff_step(name, predicate, budget):
                    started = time.monotonic()
                    try:
                        value = until(predicate, budget)
                    except Exception:
                        print("File handoff failed", name, flush=True)
                        raise
                    print("File handoff step", name, "ms", round((time.monotonic()-started)*1000), flush=True)
                    return value
                args.leader = handoff_step("election", elected, 30)
                launch(old)
                # A killed voter cannot release its 30 s directory lease.
                # Include registration backoff, but never reset the recovery
                # deadline for the issuer and Gate pools.
                recovery_deadline = time.monotonic() + 45
                for name, check in (
                    ("registration", registered_routes),
                    ("issuer", lambda: issuer_generation() > previous),
                    ("routes", lambda: replacement_routes(
                        tmp, endpoints, args.leader, term, complete=True)),
                ):
                    handoff_step(name, check, recovery_deadline - time.monotonic())
                verify_msg_writer_session(sql, voter=args.leader)
                print("File handoff coordinator", old, args.leader, flush=True)
            upload_handoff(file_ports["file-1"], switch_upload_owner, lambda port:
                sdk_upload(tmp, sdk.with_name("chunked"), {**env, **sdk_env},
                           {**file_ports, "file-1": port}, sql, attempt_offset=uploads.attempt_offset))
            uploads.require_survivor("file-2")
            uploads.restore("file-2", generation)
            verify_voters()
            print("PASS replacement Msg issued SDK upload with one File owner down", flush=True)
        if routed_crash and catalog_test:
            # Use fresh sessions after the projection audit so probe accounts
            # cannot affect the crash workload's exact row counts.
            for node, port_number in gate_ports.items():
                run(binary/"examples/raft_native_probe",str(port_number),pin,"--catalog")
                run(binary/"examples/raft_native_probe",str(port_number),pin,"--catalog-full")
                print("PASS recovered Gate catalog and full offer fallback", node, flush=True)
            verify_voters()
        print("PASS", flush=True)
        raise SystemExit(0)
    if args.replace_voter:
        old = next(i for i in voters if i!=args.leader)
        voters[old].kill()
        voters[old].wait(timeout=10)
    def verify_join_record():
        from gate_msg_acceptance import verify_admin_join, verify_message_stats
        join_query = verify_admin_join(db, admin, sql)
        verify_message_stats(db, admin, sql)
        verify_voters()
        for voter in voters:
            joins = [data for file in (tmp/f"node-{voter}").rglob("raft.wal")
                     for _, data in Journal(file).applied_rows()
                     if wal_fields(data).get(4,b"").startswith(b'{"GroupJoinNotice":')]
            if len(joins) != 1:
                raise ValueError("expected one combined join per voter")
        return join_query

    if args.membership_client:
        from gate_msg_acceptance import until
        def verify_snapshot_pressure():
            if not args.partition_fixture:
                return
            sampled_after=time.time()
            def saturated():
                for voter in voters:
                    path=tmp/"metrics"/f"privchat_raft.fixture.local.{voter}.prom"
                    if not path.is_file() or path.stat().st_mtime<=sampled_after:
                        return False
                    lines=path.read_text().splitlines()
                    for direction in ("send","receive"):
                        for lane in ("control","log","snapshot"):
                            label=f'direction="{direction}",lane="{lane}"'
                            values=[int(row.split()[-1]) for row in lines
                                    if row.startswith("privchat_raft_transport_available_bytes{") and label in row]
                            if len(values)!=1 or (values[0]==0)!=(lane=="snapshot"):
                                return False
                return True
            until(saturated,10)
            print("all voters: snapshot budgets exhausted, control and log budgets available",flush=True)
        verify_snapshot_pressure()
        if args.partition_fixture:
            (tmp/"drop-apply-receipt").touch()
        driver=start("membership.log",[sdk],sdk_env)
        def pending_ready():
            if driver.poll() is not None:
                raise RuntimeError((tmp/"membership.log").read_text()[-1200:])
            return (tmp/"pending-application").exists()
        until(pending_ready,100)
        verify_voters()
        verify_snapshot_pressure()
        previous=args.leader
        remote=[i for i in voters if i!=previous and
                f"shard accepted group=1 leader={i} coordinator={previous} " in (tmp/f"raft-{i}.log").read_text()]
        assert remote,"membership test requires a remote shard leader"
        pending="SELECT request_id FROM privchat_group_join_requests WHERE status=0"
        read_group,reader,partial=map(int,(tmp/"partial-read").read_text().split("|"))
        cursor_query=f"""SELECT r.last_read_pts,r.sync_version,u.unread_count FROM privchat_channel_read_cursor r
            JOIN privchat_user_channels u USING(user_id,channel_id) WHERE r.channel_id={read_group} AND r.user_id={reader}"""
        read_before=sql(cursor_query)
        saved,version,unread=map(int,read_before.split("|"))
        assert saved==partial and unread==1 and version>0,read_before
        login_state="""SELECT log_id,md5(to_jsonb(l)::text) FROM privchat_login_logs l
            WHERE user_id>=100000000 ORDER BY log_id"""
        verify_refresh=prepare_refresh()
        original_logins=sql(login_state)
        assert len(original_logins.splitlines())==3
        original=sql(pending)
        assert original and original==(tmp/"pending-application").read_text()
        if args.partition_fixture:
            # Only the remote shard leader loses its disk probe. Validate
            # the actual admin request, the authenticated negative receipt
            # and the absence of any append before killing the coordinator.
            from http.client import HTTPConnection
            rejection_marker=tmp/"fail-shard-disk-probe"
            shard_state=f"""SELECT term,persisted FROM privchat_raft_cursor ORDER BY slot;
                SELECT membership_version FROM privchat_channels WHERE channel_id={read_group}"""
            before_refusal=sql(shard_state)
            assert sql(f"SELECT count(*) FROM privchat_groups WHERE group_id={read_group}")=="1"
            rejection_marker.touch()
            conn=HTTPConnection(host,admin,timeout=10)
            try:
                conn.request("DELETE",f"/api/service/groups/{read_group}",
                             headers={"X-Service-Key":db["SERVICE_MASTER_KEY"]})
                response=conn.getresponse()
                assert response.status==503,("expected explicit shard refusal",response.status)
                response.read()
                # ReadIndex must remain available while writes are refused.
                conn.request("GET",f"/api/service/groups/{read_group}",
                             headers={"X-Service-Key":db["SERVICE_MASTER_KEY"]})
                response=conn.getresponse()
                assert response.status==200 and json.loads(response.read())["data"]["group_id"]==read_group
            finally:
                conn.close()
                rejection_marker.unlink(missing_ok=True)
            def observed_refusal():
                path=tmp/"metrics"/f"privchat_raft.fixture.local.{previous}.prom"
                if not path.is_file(): return False
                return any(line.startswith("privchat_raft_shard_refusals_total{")
                           and 'group="1"' in line and line.endswith(" 1")
                           for line in path.read_text().splitlines())
            until(observed_refusal,5)
            assert server.poll() is None and sql(shard_state)==before_refusal
            assert sql(pending)==original and sql(cursor_query)==read_before
            verify_voters()
            print("remote shard refused before Raft, coordinator retained its term and original group",flush=True)
        offsets={node:(tmp/(node+".log")).stat().st_size for node in keys}
        server.kill()
        assert server.wait(timeout=10)==-signal.SIGKILL
        server=children[0]=start_msg()
        assert args.leader!=previous and sql(pending)==original
        assert sql(cursor_query)==read_before
        verify_refresh()
        for node in keys:
            until(lambda: f"registered at {seeds[args.leader-1]}".encode() in (tmp/(node+".log")).read_bytes()[offsets[node]:])
        # Keep a consistent backup with an outstanding request. Replay must
        # cover approval and subsequent writes as well as the final deletion.
        run("pg_dump","-Fc","-f","before-approval.dump",db["DATABASE_URL"])
        (tmp/"pending-resume").touch()
        until(lambda: driver.poll() is not None or (tmp/"fence-user").exists(),100)
        assert driver.poll() is None,(tmp/"membership.log").read_text()[-1200:]
        fenced=int((tmp/"fence-user").read_text())
        version_sql=f"SELECT session_version FROM privchat_devices WHERE user_id={fenced}"
        original_version=int(sql(version_sql))
        coordinator_term=sql("SELECT term FROM privchat_raft_cursor WHERE slot=1")
        if args.partition_fixture:
            # First disconnect only the coordinator from group 1. The other
            # two replicas can still elect a leader. Then split all three.
            cut=tmp/"isolate-shard"
            def topology(mode, since):
                leaders={}
                for voter in voters:
                    path=tmp/"metrics"/f"privchat_raft.fixture.local.{voter}.prom"
                    if not path.exists() or path.stat().st_mtime <= since:
                        return False
                    gauges={int(line.split('group="')[1].split('"')[0]):int(line.split()[-1])
                            for line in path.read_text().splitlines()
                            if line.startswith("privchat_raft_leader_id{")}
                    if gauges.get(0)!=args.leader:
                        return False
                    leaders[voter]=gauges[1]
                if mode=="all":
                    return set(leaders.values())=={0}
                if mode and leaders.pop(args.leader)!=0:
                    return False
                return len(set(leaders.values()))==1 and next(iter(leaders.values())) in leaders

            for mode in (str(args.leader),"all"):
                cut.write_text(mode)
                time_cut=time.time()
                try:
                    until(lambda:any(tmp.glob(f"dropped-{mode}-*")),5)
                    until(lambda:topology(mode,time_cut),8)
                    auth_call("",{},bump=fenced,unavailable=True)
                    assert int(sql(version_sql))==original_version
                    assert server.poll() is None
                    assert sql("SELECT term FROM privchat_raft_cursor WHERE slot=1")==coordinator_term
                    print("global revocation refused with group 1 isolated",mode,flush=True)
                finally:
                    cut.unlink(missing_ok=True)
                healed=time.time()
                until(lambda:topology(None,healed),8)
                verify_voters()
        (tmp/"quorum-restored").touch()
        until(lambda: driver.poll() is not None or (tmp/"sessions-active").exists(),30)
        assert driver.poll() is None,"SDK did not regain authenticated group reads before revocation"
        assert int(sql(version_sql))==original_version
        result=auth_call("",dict(reason="regional fixture"),bump=fenced)
        assert result["devices_affected"]==1 and int(sql(version_sql))==original_version+1
        assert sql("SELECT term FROM privchat_raft_cursor WHERE slot=1")==coordinator_term
        verify_voters()
        (tmp/"fence-ready").touch()
        code=driver.wait(timeout=100)
        output=(tmp/"membership.log").read_text()
        assert code==0,output[-1500:]
        if args.partition_fixture:
            assert not (tmp/"drop-apply-receipt").exists()
            assert output.splitlines().count("confirmed dropped apply receipt on first submit") == 1
            assert sql("SELECT count(*) FROM privchat_commit_log WHERE content->>'content'='after-rejoin'")=="1"
            print("lost apply receipt recovered with the original key and one commit")
        assert sql(login_state)==original_logins
        print("three reauthenticated devices retained their original login audits")
        print("pending application retained across coordinator failover",previous,"->",args.leader)
        group,member=map(int,next(line for line in output.splitlines() if line.startswith("verified membership ")).split()[2:])
        verify_voters()
        assert sql(f"""SELECT c.message_count=(SELECT count(*) FROM privchat_messages WHERE channel_id={group})
                 AND c.last_message_id=c.server_latest_message_id AND c.last_message_at=m.created_at
                 FROM privchat_channels c JOIN privchat_messages m ON m.message_id=c.last_message_id
                 WHERE c.channel_id={group}""")=="t"
        assert sql(f"SELECT role FROM privchat_group_members WHERE group_id={group} AND user_id={member} AND left_at IS NULL")=="2"
        assert sql(f"SELECT count(*),count(left_pts) FROM privchat_channel_membership_interval WHERE channel_id={group} AND user_id={member}")=="2|1"
        assert sql(f"SELECT count(*) FROM privchat_commit_log WHERE channel_id={group} AND content->>'content' IN ('forbidden-after-departure','forbidden-during-mute','forbidden-personal-mute','forbidden-after-session-change')")=="0"
        assert sql(f"SELECT count(*) FROM privchat_commit_log WHERE channel_id={group} AND content->>'content' IN ('before-departure','after-rejoin')")=="2"
        assert sql(f"SELECT all_muted FROM privchat_groups WHERE group_id={group}")=="f"
        assert sql(f"SELECT count(*) FROM privchat_commit_log WHERE channel_id={group} AND content->>'content'='after-personal-unmute'")=="1"
        assert sql(f"SELECT count(*)=count(DISTINCT pts) AND max(pts)-min(pts)+1=count(*) FROM privchat_commit_log WHERE channel_id={group}")=="t"
        from gate_msg_acceptance import channel_partition
        expected_group=channel_partition(group)%args.raft_groups
        assert expected_group==1
        saved,advanced,unread=map(int,sql(cursor_query).split("|"))
        assert saved==int((tmp/"full-read").read_text()) and advanced>version and unread==0
        assert fenced==member and int(sql(f"SELECT current_pts FROM privchat_channel_pts WHERE channel_id={group}"))==saved
        print("stale device version refused on existing connection without allocating PTS")
        direct,left,right=map(int,(tmp/"direct-pair").read_text().split("|"))
        assert sql(f"""SELECT count(*) FROM privchat_channels c
            JOIN privchat_channel_participants p USING(channel_id)
            JOIN privchat_user_channels u USING(channel_id,user_id)
            WHERE c.channel_id={direct} AND c.channel_type=0 AND c.direct_user1_id={left}
            AND c.direct_user2_id={right} AND c.create_source='regional_pair' AND p.user_id IN ({left},{right})""")=="2"
        lo,hi=map(int,(tmp/"friend-pair").read_text().split("|"))
        assert sql(f"SELECT count(*) FROM privchat_friendships WHERE (user_id,friend_id) IN (({lo},{hi}),({hi},{lo})) AND status=2")=="2"
        pair_groups=[]
        profile_commands=0
        combined_settings=0
        direct_creates=0
        cursor_commands=[]
        creates=0
        accepted=policies=moderation=refusals=applications=approvals=rotations=0
        for file in (tmp/f"node-{args.leader}").rglob("raft.wal"):
            for _,data in Journal(file).applied_rows():
                if b'"Relationship":' in data and f'"pair":[{lo},{hi}]'.encode() in data:
                    pair_groups.append(file.parent.name)
                if b'"CreateDirect":' in data and f'"channel":{direct},'.encode() in data:
                    direct_creates+=1
                    owner=0 if file.parent.name.startswith("node-") else int(file.parent.name.split("-")[-1])
                    assert owner==channel_partition(direct)%args.raft_groups
                if f'"channel":{group},'.encode() not in data:
                    continue
                if b'"GroupProfile":' in data:
                    assert file.parent.name.endswith("-1")
                    profile_commands+=1
                if b'"CreateGroup":' in data:
                    assert file.parent.name.endswith("-1"),file
                    creates+=1
                if b'"ReadCursor":' in data and f'"reader":{reader},'.encode() in data:
                    assert file.parent.name.endswith("-1"),file
                    cursor_commands.append(data)
                if b'"SendDenied":' in data or b'"Membership":' in data:
                    owner=0 if file.parent.name.startswith("node-") else int(file.parent.name.split("-")[-1])
                    assert owner==expected_group,(owner,expected_group)
                if b'"SendDenied":' in data:
                    refusals+=1
                if b'"Membership":' in data:
                    accepted+=1
                    rotations+=int(b'"RotateQr":' in data)
                    applications+=int(b'"Application":' in data)
                    approvals+=int(b'"Approve":' in data)
                    policies+=int(b'"Policy":' in data)
                    if b'"Policy":' in data:
                        assert b'must roll back' not in data
                        if b'regional announcement' in data:
                            assert b'"max_members":37' in data and b'settings description' in data
                            assert b'"join_policy":1' in data
                            combined_settings+=1
                    moderation+=int(b'"Moderate":' in data)
        assert len(pair_groups)==3 and len(set(pair_groups))==1,pair_groups
        print("verified reciprocal friendship across election, pending rejection, recall and deletion")
        assert direct_creates==1,direct_creates
        print("verified concurrent reverse Direct creation and failover retry")
        assert creates==1,creates
        assert profile_commands==2,profile_commands
        assert sql(f"SELECT name,description,settings->>'announcement',max_members FROM privchat_groups WHERE group_id={group}")=="regional renamed|settings description|regional announcement|37"
        assert sql(f"SELECT count(*) FROM privchat_commit_log WHERE channel_id={group} AND content::text LIKE '%system.group_name_changed%'")=="1"
        print("verified one description edit and one atomic rename through failover")
        assert reader in (lo,hi)
        applicant=hi if reader==lo else lo
        assert sql(f"SELECT user_id FROM privchat_channel_membership_interval WHERE channel_id={group} AND joined_pts=0 AND left_pts IS NULL")==str(reader)
        assert sql(f"SELECT left_pts FROM privchat_channel_membership_interval WHERE channel_id={group} AND joined_pts=0 AND user_id={applicant}")==str(saved)
        assert len(cursor_commands)==2,len(cursor_commands)
        print("verified partial read, cursor version across failover, stale retry and full read")
        assert refusals>=2,refusals
        assert moderation==2,moderation
        assert policies==3 and combined_settings==1,(policies,combined_settings)
        print("verified single owner settings command and member read after failover")
        assert sql(f"SELECT count(*),count(*) FILTER(WHERE status=1),count(*) FILTER(WHERE status=2 AND reject_reason='retry') FROM privchat_group_join_requests WHERE group_id={group} AND user_id={member}")=="2|1|1"
        assert rotations==1,rotations
        assert applications==4 and approvals==1,(applications,approvals)
        assert accepted>=8,accepted
        print("verified committed membership commands",accepted,"refusals",refusals,"group",expected_group,"remote leaders",remote,"continuous PTS, departure and rejoin")
        from http.client import HTTPConnection
        outstanding=(tmp/"outstanding-application").read_text()
        assert sql(pending)==outstanding
        def group_call(target=None,expected_status=200):
            conn=HTTPConnection(host,admin,timeout=12)
            try:
                endpoint="/api/service/groups"
                headers={"X-Service-Key":db["SERVICE_MASTER_KEY"],"Content-Type":"application/json"}
                if target is None:
                    body=json.dumps(dict(owner_id=reader,name="recovery probe",member_ids=[applicant]))
                    conn.request("POST",endpoint,body,headers)
                else:
                    conn.request("DELETE",f"{endpoint}/{target}",headers=headers)
                response=conn.getresponse()
                assert response.status==expected_status,(expected_status,response.status)
                if expected_status==200:
                    result=json.loads(response.read())["data"]
                    assert result["success"]
                    return int(result["group_id"])
            finally:
                conn.close()

        def versions(channel):
            values=sql(f"""SELECT g.group_id,g.sync_version,
                (SELECT max(sync_version) FROM privchat_group_members WHERE group_id={channel}),
                greatest(c.sync_version,(SELECT max(sync_version) FROM privchat_user_channels WHERE channel_id={channel}))
                FROM privchat_groups g JOIN privchat_channels c ON g.group_id=c.channel_id
                WHERE g.group_id={channel}""")
            return list(map(int,values.split("|")))

        existing=versions(group)
        assert group_call(group)==group
        group_call(group,404)
        join_query = verify_join_record()
        # Neither the backup nor any surviving row carries this group's ID.
        # A repair based solely on max(channel_id) would reuse it.
        transient=group_call()
        retired=versions(transient)
        assert transient>group and group_call(transient)==transient
        floors=[max(a,b) for a,b in zip(existing,retired)]
        def check_retired():
            assert sql(f"SELECT count(*) FROM privchat_channels WHERE channel_id={transient}")=="0"
            high=list(map(int,sql("""SELECT max(channel_id),max(group_version),max(member_version),
                max(entity_version) FROM privchat_raft_retired""").split("|")))
            assert all(a>=b for a,b in zip(high,floors)),(high,floors)
        check_retired()
        verify_voters()
        def check_dissolved():
            assert sql(f"SELECT count(*) FROM privchat_group_join_requests WHERE group_id={group} AND status=0")=="0"
            assert sql(f"SELECT request_id FROM privchat_group_join_requests WHERE group_id={group} AND status=3 AND expires_at<=updated_at")==outstanding
            assert sql(f"SELECT count(*) FROM privchat_group_join_requests WHERE group_id={group} AND status IN (1,2)")=="2"
            for table,key in (("groups","group_id"),("group_members","group_id"),("channels","channel_id"),
                              ("channel_participants","channel_id"),("user_channels","channel_id")):
                assert sql(f"SELECT count(*) FROM privchat_{table} WHERE {key}={group}")=="0",table
            assert sql(f"SELECT count(*) FROM privchat_channel_membership_interval WHERE channel_id={group} AND left_pts IS NULL")=="0"
        check_dissolved()
        for voter in voters:
            matches=[]
            for file in (tmp/f"node-{voter}").rglob("raft.wal"):
                for _,data in Journal(file).applied_rows():
                    if b'"AdminDissolve"' in data and f'"channel":{group},'.encode() in data:
                        matches.append(file.parent.name)
            assert len(matches)==1 and matches[0].endswith("-1"),matches
        print("verified one applied group dissolution on shard 1 per voter and retry returned 404")
        def durable_state():
            queries=[
                version_sql,
                f"SELECT request_id,status,handler_id,updated_at,expires_at FROM privchat_group_join_requests WHERE group_id={group} ORDER BY request_id",
                f"SELECT user_id,joined_pts,left_pts FROM privchat_channel_membership_interval WHERE channel_id={group} ORDER BY user_id,joined_pts",
                f"SELECT pts,server_msg_id,md5(content::text) FROM privchat_commit_log WHERE channel_id={group} ORDER BY pts",
                f"SELECT current_pts FROM privchat_channel_pts WHERE channel_id={group}",
                login_state,
            ]
            return [sql(q) for q in queries]
        expected_state=durable_state()
        positions="SELECT persisted FROM privchat_raft_cursor ORDER BY slot"
        before_restart=list(map(int,sql(positions).splitlines()))
        for child in voters.values():
            child.kill()
        for child in voters.values():
            assert child.wait(timeout=10)==-signal.SIGKILL
        run("createdb","-h",host,"-p",str(pg),"-U","fixture","recovery")
        db["DATABASE_URL"]=f"postgres://fixture@{host}:{pg}/recovery"
        run("pg_restore","--exit-on-error","-d",db["DATABASE_URL"],"before-approval.dump")
        assert sql(pending)==original and int(sql(version_sql))==original_version
        assert sql(f"SELECT count(*) FROM privchat_groups WHERE group_id={group}")=="1"
        assert int(sql(positions).splitlines()[expected_group]) < before_restart[expected_group]
        for i in list(voters):
            launch(i)
        server=children[0]=start_msg()
        verify_voters()
        after_restart=list(map(int,sql(positions).splitlines()))
        assert len(after_restart)==len(before_restart)==args.raft_groups
        assert all(a>=b for a,b in zip(after_restart,before_restart))
        check_dissolved()
        if sql(join_query) != "t":
            raise ValueError("lost admin join after PostgreSQL restore")
        print("PASS three voters replayed admin membership and notice from one record", flush=True)
        recovered=durable_state()
        assert recovered==expected_state,[i for i,pair in enumerate(zip(recovered,expected_state)) if pair[0]!=pair[1]]
        check_retired()
        fresh=group_call()
        actual=versions(fresh)
        assert all(a>b for a,b in zip(actual,floors)),(actual,floors)
        assert int(sql(f"SELECT min(sync_version) FROM privchat_group_members WHERE group_id={fresh}"))>floors[2]
        assert int(sql(f"SELECT min(sync_version) FROM privchat_user_channels WHERE channel_id={fresh}"))>floors[3]
        assert int(sql(f"SELECT sync_version FROM privchat_channels WHERE channel_id={fresh}"))>floors[3]
        verify_voters()
        verify_snapshot_pressure()
        print("verified PostgreSQL restore from pending approval through revocation and dissolution")
        print("verified new channel ID and sync versions above retired rows",floors,"->",actual)
        raise SystemExit(0)
    check_history = single_directory and "phase3" in args.phases.split(",")
    selective = os.environ.get("PRIVCHAT_TEST_SELECTIVE_RPC") == "1"
    if selective:
        if not (check_history and catalog_test and "phase1" in args.phases.split(",")):
            raise ValueError("selective RPC test requires standalone catalog and SDK phases 1 and 3")
        sdk_env["PRIVCHAT_VERIFY_SELECTIVE_RPC"] = "1"
    if check_history:
        sdk_env["PRIVCHAT_VERIFY_HISTORY"] = "1"
        history_offset = (tmp/"postgres.log").stat().st_size
        logic_offset = (tmp/"logic.log").stat().st_size
    result=subprocess.run([sdk],env={**env,**sdk_env},cwd=tmp,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,timeout=240)
    output=result.stdout.decode(errors="replace")
    count = len(args.phases.split(","))
    expected = {f"total phases : {count}", f"passed       : {count}", "failed       : 0"}
    if result.returncode or not expected.issubset(output.splitlines()) or any(c.poll() is not None for c in children):
        if check_history:
            labels = ("batch PTS visibility or order mismatch", "history snapshot mismatch",
                      "history anchor mismatch", "history snippet mismatch",
                      "committed message missing from history", "missing history id",
                      "missing history PTS", "history unavailable", "history search unavailable",
                      "timed out", "PASS SDK authorized PTS and committed history window")
            summary = {label: output.count(label) for label in labels if label in output}
            with (tmp/"postgres.log").open("rb") as stream:
                stream.seek(history_offset)
                log_bytes = stream.read()
                summary["permission_denials"] = log_bytes.count(b"permission denied")
                summary["denied_objects"] = sorted(set(re.findall(
                    r"^(logic-[a-z-]+|) .*permission denied for (?:table|sequence|function) ([a-z_0-9]+)",
                    log_bytes.decode(errors="replace"), re.M)))
            from gate_msg_acceptance import logic_failures
            summary["logic_stages"] = logic_failures(tmp/"logic.log", logic_offset)
            raise RuntimeError(f"standalone SDK failed, exit={result.returncode}, diagnostics={summary}")
        for log in tmp.glob("*.log"):
            print(log.name,log.read_text()[-700:])
        raise RuntimeError(output[-1600:])
    if check_history:
        from directory_fixture import verify_sdk_history
        if selective:
            with (tmp/"postgres.log").open("rb") as stream:
                stream.seek(history_offset)
                reads = re.findall(rb"(?m)^logic-channels LOG:[ \t]+execute [^:\n]+: SELECT u.privacy_settings FROM privchat_users u JOIN privchat_devices d", stream.read())
            if len(reads) < 3:
                raise AssertionError(f"expected direct authenticated SDK privacy reads, got {len(reads)}")
            sdk_env.pop("PRIVCHAT_VERIFY_SELECTIVE_RPC")
            print("PASS selective SDK privacy reads on Logic alongside ordinary Msg RPC",flush=True)
        verify_sdk_history(tmp/"postgres.log", history_offset, output)
        print("PASS standalone SDK history and PTS via Logic", flush=True)
        if "phase33" in args.phases.split(","):
            from directory_fixture import verify_cursor_writer
            verify_cursor_writer(tmp/"postgres.log", history_offset)
            print("PASS SDK mark-read and reconnect via Logic channel writer", flush=True)
        sdk_env.pop("PRIVCHAT_VERIFY_HISTORY")
    if args.mode=="multi" and args.transport!="quic":
        assert len(set(hits))==2, "both gates must accept clients"
    if args.fail_two:
        from gate_msg_acceptance import until
        verify_voters()
        commits = "SELECT id,channel_id,pts,server_msg_id,md5(content::text) FROM privchat_commit_log ORDER BY id"
        original = sql(commits).splitlines()
        assert original and len(voters) == 5
        marks = {node: (tmp / (node + ".log")).stat().st_size for node in keys}
        old = args.leader
        lost = [old, next(i for i in voters if i != old)]
        for i in lost:
            voters[i].kill()
        for i in lost:
            assert voters[i].wait(timeout=10) == -signal.SIGKILL
        remaining = sorted(set(voters) - set(lost))
        def elected():
            assert all(voters[i].poll() is None for i in remaining)
            return next((i for i in remaining if up(int(seeds[i-1].split(":")[1]))), None)
        args.leader = until(elected, 45)
        server = children[0] = voters[args.leader]
        registered = f"registered at {seeds[args.leader-1]}".encode()
        for i, node in enumerate(keys):
            wait(children[i+1], node+".log",
                 lambda: registered in (tmp / (node+".log")).read_bytes()[marks[node]:])
        assert sql(commits).splitlines() == original
        hits.clear()
        again = subprocess.run([sdk], env={**env, **sdk_env}, cwd=tmp, stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT, timeout=240)
        assert again.returncode == 0 and expected.issubset(again.stdout.decode(errors="replace").splitlines())
        assert len(set(hits)) == 2 and all(voters[i].poll() is None for i in remaining)
        def degraded_commits():
            rows = sql(commits).splitlines()
            return rows if len(rows) > len(original) else None
        updated = until(degraded_commits, 20)
        assert set(original) <= set(updated)
        print("two voters down", lost, "coordinator", old, "->", args.leader,
              "commit counts", len(original), len(updated), flush=True)
        for i in lost:
            launch(i)
        verify_voters()
        assert updated == sql(commits).splitlines()
        print("five voters recovered with original and degraded writes", flush=True)
    if args.rolling_journal or args.replacement_load:
        from gate_msg_acceptance import until

        def history():
            return sql("SELECT id,channel_id,pts,server_msg_id,md5(content::text) FROM privchat_commit_log ORDER BY id").splitlines()

        def sequences():
            return {(i,g):journal(i,group=g) for i in voters for g in range(args.raft_groups)}

        def verify_receipts(receipts):
            durable = sql("""SELECT m.message_id,m.pts FROM privchat_messages m
                JOIN privchat_commit_log c ON c.server_msg_id=m.message_id AND c.pts=m.pts
                JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id AND o.pts=c.pts
                WHERE c.content->>'content' LIKE 'gate-load-%'""").splitlines()
            assert len(set(receipts))==len(receipts)==len(durable) and set(receipts)==set(durable)

        def concurrent_writes(stage):
            workers = []
            for j in range(4):
                folder = tmp/f"switch-{stage}-{j}"
                folder.mkdir()
                (folder/"raft").touch()
                (folder/"serialized-remaining").write_text(str(3-j))
                log = folder.name+".log"
                worker = start(log,[sdk],{**sdk_env,"PRIVCHAT_PHASES":"phase1,phase2",
                    "PRIVCHAT_HOST":"127.0.0.1","PRIVCHAT_GATE_LOAD_DIR":str(folder),"TMPDIR":str(folder)})
                workers.append((folder,worker,log))
                until(lambda: (folder/"ready").exists() or worker.poll() is not None,55)
                assert worker.poll() is None,(tmp/log).read_text()[-900:]
            for folder,_,_ in workers:
                (folder/"go").touch()
            receipts = []
            for folder,worker,log in workers:
                assert worker.wait(timeout=125)==0 and (folder/"verified").exists(),(tmp/log).read_text()[-900:]
                batch = json.loads((folder/"acks").read_text())
                assert len(batch)==100
                receipts.extend(f"{mid}|{pts}" for mid,pts,_ in batch)
            return receipts

    if args.rolling_journal:
        verify_voters()
        previous = history()
        assert previous
        # Upgrade the coordinator last. Never bring the missing voter back
        # before the SDK has actually committed through the other two.
        order = sorted(voters,key=lambda i:i==args.leader)
        for retiring in order:
            old = voters.pop(retiring)
            marks = {node:(tmp/(node+".log")).stat().st_size for node in keys}
            old.kill()
            assert old.wait(timeout=10)==-signal.SIGKILL
            if retiring==args.leader:
                server=children[0]=start_msg()
                for i,node in enumerate(keys):
                    registered=f"registered at {seeds[args.leader-1]}".encode()
                    wait(children[i+1],node+".log",lambda: registered in (tmp/(node+".log")).read_bytes()[marks[node]:])
            pair=subprocess.run([sdk],env={**env,**sdk_env},cwd=tmp,stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT,timeout=240)
            assert pair.returncode==0 and expected.issubset(pair.stdout.decode(errors="replace").splitlines()),pair.stdout[-900:]
            verify_voters()
            current = history()
            assert current[:len(previous)]==previous and len(current)>len(previous)
            print("verified majority write without voter",retiring,len(previous),"->",len(current),flush=True)
            previous = current
            launch(retiring)
            verify_voters()
            assert history()==previous
        assert len(sequences())==3*args.raft_groups
        concurrent = concurrent_writes("rolling")
        verify_voters()
        verify_receipts(concurrent)
        assert all(n>0 for n in sequences().values())
        print("verified WAL writes after rolling restart",flush=True)
        raise SystemExit(0)
    if args.proxy:
        ips=subprocess.check_output(["psql",db["DATABASE_URL"],"-Atc","select distinct ip_address from privchat_login_logs"],cwd=tmp,env=env,text=True)
        assert ips.strip()=="203.0.113.10",repr(ips)
    if args.replace_voter:
        from gate_msg_acceptance import until
        def floor(i):
            return Journal(tmp/f"node-{i}"/"raft.wal").floor
        until(lambda: floor(args.leader)>journal(old))
        launch(old)
        wait(voters[old],f"raft-{old}.log",lambda:"installed checkpoint" in (tmp/f"raft-{old}.log").read_text())
        verify_voters()
        print("stale follower restored through checkpoint",floor(old),flush=True)
        launch(4)
        if args.replace_leader:
            old=args.leader
            # Re-registration can complete while the joint configuration is applying.
            replacement_marks = {node:(tmp/(node+".log")).stat().st_size for node in keys}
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
        learner=(tmp/"raft-4.log").read_text()
        assert "installed checkpoint" in learner
        if args.drop_first_snapshot:
            for g in range(args.raft_groups):
                marker=f"fixture dropped snapshot group={g} from="
                assert learner.count(marker)==1,(g,learner[-400:])
                after=learner.split(marker)[1]
                leader=int(after.splitlines()[0])
                assert any("installed checkpoint" in line and f"group={g}" in line for line in after.splitlines())
                assert f"snapshot timeout group={g} peer=4 " in (tmp/f"raft-{leader}.log").read_text()
                print(f"snapshot loss recovered group={g} sender={leader} learner=4")
        if voters[old].poll() is None:
            voters[old].kill()
            voters[old].wait(timeout=10)
        del voters[old]
        if args.replace_leader:
            server=children[0]=start_msg()
            assert args.leader in target
            # A listening Msg socket does not imply that Gate can accept authentication.
            for i,node in enumerate(keys):
                registered=f"Gate {node} registered at {seeds[args.leader-1]}".encode()
                wait(children[i+1],node+".log",lambda: registered in (tmp/(node+".log")).read_bytes()[replacement_marks[node]:])
            print(f"replacement leader {args.leader} registered gates {len(keys)}",flush=True)
        print("learner caught up and joint consensus completed",target,flush=True)
        if args.replacement_load:
            verify_voters()
            initial_seq = sequences()
            replacement_acks = concurrent_writes("replacement")
            verify_voters()
            verify_receipts(replacement_acks)
            replacement_seq = sequences()
            for g in range(args.raft_groups):
                assert replacement_seq[4,g]>initial_seq[4,g],(initial_seq,replacement_seq)
            print("replacement WAL progress",initial_seq,"->",replacement_seq,flush=True)
    if args.shard_failover:
        from gate_msg_acceptance import until
        verify_voters()
        coordinator=args.leader
        remote=[i for i in voters if i!=coordinator and
                f"shard accepted group=1 leader={i} coordinator={coordinator} " in (tmp/f"raft-{i}.log").read_text()]
        assert len(remote)==1, "no independently serving group 1 leader"
        victim=remote[0]

        # Stop only the isolated remote shard leader. The coordinator and
        # the other voter keep ticking. Require fresh, unanimous samples on
        # both sides, including the durable term even if a leader returns.
        def stable_terms(after, excluded=None):
            states = []
            for voter in voters:
                if voter == excluded:
                    continue
                path = tmp/"metrics"/f"privchat_raft.fixture.local.{voter}.prom"
                if not path.exists() or path.stat().st_mtime <= after:
                    return None
                gauges = {}
                for line in path.read_text().splitlines():
                    for key in ("term", "leader_id"):
                        if line.startswith("privchat_raft_"+key+"{"):
                            group = int(line.split('group="')[1].split('"')[0])
                            gauges[group, key] = int(line.split()[-1])
                states.append(tuple((gauges[g, "leader_id"], gauges[g, "term"]) for g in (0, 1)))
            if len(states) != (3 if excluded is None else 2) or len(set(states)) != 1:
                return None
            return states[0] if all(leader and term for leader, term in states[0]) else None

        since = time.time()
        original = until(lambda: stable_terms(since), 15)
        assert (original[0][0], original[1][0]) == (coordinator, victim)
        target = voters[victim]
        target.send_signal(signal.SIGSTOP)
        try:
            def is_stopped():
                stopped, status = os.waitpid(target.pid, os.WUNTRACED | os.WNOHANG)
                if stopped:
                    assert stopped == target.pid and os.WIFSTOPPED(status)
                    return True
                return False
            until(is_stopped, 5)
            pause_started = time.monotonic()
            time.sleep(1.2)
        finally:
            target.send_signal(signal.SIGCONT)
        elapsed = int((time.monotonic() - pause_started)*1000)
        since = time.time() + 1
        resumed = until(lambda: stable_terms(since), 15)
        assert elapsed >= 1200 and resumed == original, (elapsed, original, resumed)
        print("shard pause verified", victim, "ms", elapsed, "stable terms",
              original[0][1], original[1][1], flush=True)
        current="SELECT persisted FROM privchat_raft_cursor WHERE slot=2"
        before=int(sql(current))
        term=sql("SELECT term FROM privchat_raft_cursor WHERE slot=1")
        rows="SELECT id,channel_id,pts,server_msg_id FROM privchat_commit_log ORDER BY id"
        old=sql(rows).splitlines()
        assert old
        crash = time.monotonic()
        voters[victim].kill()
        assert voters[victim].wait(timeout=10)==-signal.SIGKILL
        since = time.time()
        def new_shard():
            state = stable_terms(since, excluded=victim)
            if not state or state[1][0] == victim or state[1][1] <= original[1][1]:
                return None
            assert state[0] == original[0]
            return state[1] if int(sql(current)) > before else None
        successor, shard_term = until(new_shard, 20)
        recovery_ms = int((time.monotonic() - crash)*1000)
        assert recovery_ms <= 20000
        print("shard replacement verified", successor, "term", shard_term,
              "observed ms", recovery_ms, flush=True)
        elected=int(sql(current))
        assert server.poll() is None and up(int(seeds[coordinator-1].split(":")[1]))
        again=subprocess.run([sdk],env={**env,**sdk_env},cwd=tmp,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,timeout=240)
        assert again.returncode==0 and expected.issubset(again.stdout.decode(errors="replace").splitlines()),again.stdout[-700:]
        assert int(sql(current))>elected and sql("SELECT term FROM privchat_raft_cursor WHERE slot=1")==term
        assert sql(rows).splitlines()[:len(old)]==old
        assert all((tmp/(node+".log")).read_text().count("registered at")==1 for node in keys)
        launch(victim)
        print("independent shard failover",victim,"coordinator unchanged",coordinator,"no Gate reconnect",flush=True)
    if args.pg_failover or args.restart_all or args.projector_exit or args.cursor_fence:
        from gate_msg_acceptance import until
        verify_refresh=prepare_refresh()
        join_probe = None
        if args.restart_all and not args.replace_voter and args.raft_groups == 2 and not media_restart:
            join_probe = verify_join_record()
        verify_voters()
        if media_restart:
            media_before = verify_media_projection(1)
        before=sql("SELECT term,persisted FROM privchat_raft_cursor ORDER BY slot")
        rows=sql("SELECT id,channel_id,pts,server_msg_id FROM privchat_commit_log ORDER BY id")
        assert rows
        pair_state="""SELECT user_id,friend_id,status,sync_version,updated_at FROM privchat_friendships
                      ORDER BY user_id,friend_id"""
        original_pairs=sql(pair_state)
        # Leader replacement may already have caused several registrations.
        # Only accept a new handshake to the actual post-restart coordinator.
        marks={node:(tmp/(node+".log")).stat().st_size for node in keys}
        if args.projector_exit or args.cursor_fence:
            old=args.leader
            if args.cursor_fence:
                # This is the isolated fixture database only. Never advance a
                # real installation's term by hand.
                initial=before.splitlines()[1]
                fenced=sql("UPDATE privchat_raft_cursor SET term=term+1 WHERE slot=2 RETURNING term,persisted").splitlines()[0]
                t,pos=map(int,initial.split("|"))
                assert fenced==f"{t+1}|{pos}"
                before=before.splitlines()[0]+"\n"+fenced
                until(lambda:"projection fenced group=1" in (tmp/f"raft-{old}.log").read_text(),12)
                print("idle group detected replaced PostgreSQL term",flush=True)
            else:
                (tmp/f"node-{old}"/"stop-projector").touch()
            until(lambda:"projector stopped for group=1" in (tmp/f"raft-{old}.log").read_text(),10)
            until(lambda:"retiring regional writer" in (tmp/f"raft-{old}.log").read_text(),10)
            until(lambda:not up(int(seeds[old-1].split(":")[1])),10)
        elif args.restart_all:
            for child in voters.values():
                child.kill()
            for child in voters.values():
                assert child.wait(timeout=10) == -signal.SIGKILL
            journals=[path for i in voters for path in (tmp/f"node-{i}").rglob("raft.wal")]
            assert len(journals)==len(voters)*args.raft_groups
            retained={}
            for path in journals:
                wal=Journal(path)
                retained[path]=(wal.applied,wal.floor,{i:hashlib.sha256(data).digest() for i,data in wal.applied_rows()})
                # Incomplete frame after the final state must never be published.
                with path.open("r+b") as file:
                    file.truncate(wal.stable)
                    file.seek(wal.stable)
                    file.write(b"PCWAL001")
            if not args.replace_voter:
                # Reuse the actual voter disks with a newly migrated database.
                # The original baseline remains untouched for the recovery pass.
                original_url=db["DATABASE_URL"]
                sql("CREATE DATABASE wrong_empty_baseline", timeout=60)
                db["DATABASE_URL"]=f"postgres://fixture@{host}:{pg}/wrong_empty_baseline"
                run(migration_tool,"migrate")
                def empty_baseline():
                    return sql("""SELECT to_regclass('public.privchat_raft_cursor') IS NULL,
                        to_regclass('public.privchat_raft_routes') IS NULL,
                        to_regclass('public.privchat_raft_retired') IS NULL,
                        (SELECT count(*) FROM privchat_commit_log),
                        (SELECT count(*) FROM privchat_messages)""")
                assert empty_baseline()=="t|t|t|0|0"
                for i in voters:
                    launch(i)
                until(lambda:any("missing PostgreSQL baseline for existing Raft history" in
                    (tmp/f"raft-{i}.log").read_text() for i in voters),30)
                assert not any(up(int(seed.split(":")[1])) for seed in seeds)
                for child in voters.values():
                    if child.poll() is None:
                        child.kill()
                    child.wait(timeout=10)
                assert empty_baseline()=="t|t|t|0|0"
                # An orphaned metadata table must also block a mistaken
                # downgrade to standalone Msg. Only touch the disposable DB.
                for table in ("privchat_raft_retired","privchat_raft_routes","privchat_raft_projector"):
                    sql(f"CREATE TABLE {table}(slot smallint)")
                    standalone=subprocess.run([binary/"privchat-msg","--config-file","config.toml"],
                        cwd=tmp,env={**env,**db,"PRIVCHAT_MSG_BIND":seeds[0],
                        "PRIVCHAT_GATE_KEYS":json.dumps(keys)},stdout=subprocess.PIPE,
                        stderr=subprocess.STDOUT,timeout=20)
                    assert standalone.returncode!=0 and b"Raft database requires regional Msg" in standalone.stdout
                    sql(f"DROP TABLE {table}")
                print("standalone Msg rejected each orphaned Raft metadata table",flush=True)
                db["DATABASE_URL"]=original_url
                assert sql("SELECT term,persisted FROM privchat_raft_cursor ORDER BY slot")==before
                print("cold restart refused empty PostgreSQL before creating cursors or replaying messages",flush=True)
                # Keep the slot, writer generation and index intact. A
                # mismatched log term in the last slot must roll back the
                # generation change for every earlier slot.
                cursor_ids="SELECT slot,term,persisted,persisted_term FROM privchat_raft_cursor ORDER BY slot"
                valid=sql(cursor_ids)
                assert all(int(line.split("|")[-1])>0 for line in valid.splitlines())
                sql(f"UPDATE privchat_raft_cursor SET persisted_term=persisted_term+1 WHERE slot={args.raft_groups}")
                mismatch=sql(cursor_ids)
                for i in voters:
                    launch(i)
                until(lambda:any(f"PostgreSQL log term mismatch at group={args.raft_groups-1} " in
                    (tmp/f"raft-{i}.log").read_text() for i in voters),30)
                assert not any(up(int(seed.split(":")[1])) for seed in seeds)
                for child in voters.values():
                    if child.poll() is None:
                        child.kill()
                    child.wait(timeout=10)
                assert sql(cursor_ids)==mismatch
                sql(f"UPDATE privchat_raft_cursor SET persisted_term=persisted_term-1 WHERE slot={args.raft_groups}")
                assert sql(cursor_ids)==valid
                print("wrong log term rejected without partial generation changes",flush=True)
                # Also exercise migration from the pre-log-term cursor format.
                sql("ALTER TABLE privchat_raft_cursor DROP COLUMN persisted_term")
            # The existing configs force bootstrap=0 on every restart.
            for i in list(voters):
                launch(i)
        else:
            promote()
            until(lambda: server.poll() is not None)
        server=children[0]=start_msg()
        if args.restart_all:
            for path,(applied,prior_floor,records) in retained.items():
                wal=Journal(path)
                assert wal.applied>=applied and wal.floor>=prior_floor
                for i,digest in records.items():
                    if i>wal.floor:
                        assert hashlib.sha256(wal.entries[i]).digest()==digest
            print("verified recovered WAL prefixes",len(retained),flush=True)
            if join_probe and sql(join_probe) != "t":
                raise ValueError("lost admin join on cold restart")
            if not args.replace_voter:
                for line in sql(cursor_ids).splitlines():
                    slot,_,index,entry_term=map(int,line.split("|"))
                    directory=tmp/f"node-{args.leader}"
                    if slot>1:
                        directory/=f"group-{slot-1}"
                    assert wal_fields(Journal(directory/"raft.wal").entries[index])[2]==entry_term
                print("upgraded PG log IDs match retained entries",flush=True)
        after=sql("SELECT term,persisted FROM privchat_raft_cursor ORDER BY slot")
        assert all(a>b for a,b in zip(map(int,after.replace("|"," ").split()),map(int,before.replace("|"," ").split())))
        assert sql("SELECT id,channel_id,pts,server_msg_id FROM privchat_commit_log ORDER BY id")==rows
        assert sql(pair_state)==original_pairs
        verify_refresh()
        print("verified original friendship states and sync versions",len(original_pairs.splitlines()))
        for i,node in enumerate(keys):
            registered=f"registered at {seeds[args.leader-1]}".encode()
            wait(children[i+1],node+".log",lambda: registered in (tmp/(node+".log")).read_bytes()[marks[node]:])
        again=subprocess.run([sdk],env={**env,**sdk_env},cwd=tmp,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,timeout=240)
        assert again.returncode==0 and expected.issubset(again.stdout.decode(errors="replace").splitlines()),again.stdout[-700:]
        assert int(sql("SELECT count(*) FROM privchat_commit_log"))>len(rows.splitlines())
        scenario=("cursor fence" if args.cursor_fence else "projector exit" if args.projector_exit
                  else "all voters restarted" if args.restart_all else "synchronous PostgreSQL promotion")
        print(scenario,before,"->",after,"verified original commits and new writes")
    if args.raft: verify_voters()
    if media_restart and not media_before < verify_media_projection(2):
        raise RuntimeError("media references changed during cold restart")
    if args.replacement_load:
        reopened = sequences()
        assert all(reopened[k]>=n for k,n in replacement_seq.items())
        verify_receipts(replacement_acks)
        print("verified 400 durable receipts after replacement and cold restart",flush=True)
    if args.restart_all and not args.replace_voter:
        # Corrupt only this disposable fixture after the successful restart.
        # Model-level inference for reserved IDs must not hide a wrong DB type.
        for child in voters.values():
            child.kill()
        for child in voters.values():
            child.wait(timeout=10)
        assert sql("UPDATE privchat_users SET user_type=0 WHERE user_id=1 RETURNING user_id").splitlines()[0]=="1"
        for i in voters:
            launch(i)
        until(lambda: any("system user ID occupied by a non-system account" in
              (tmp/f"raft-{i}.log").read_text() for i in voters),30)
        assert not any(up(int(seed.split(":")[1])) for seed in seeds)
        assert sql("SELECT user_type FROM privchat_users WHERE user_id=1")=="0"
        print("cold restart refused conflicting system account before Gate ingress")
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
    if single_directory:
        from gate_msg_acceptance import until
        def registered():
            rows = sql("""SELECT role,node FROM privchat_service_slots WHERE cluster='fixture'
                AND NOT draining AND NOT retired AND expires_at>clock_timestamp() AND ready=CASE role WHEN 4 THEN 8 WHEN 3 THEN 6 ELSE 1 END""")
            required = {f"1|{node}" for node in keys} | {"2|1", "3|file-1", "3|file-2", "4|msg-issuer"}
            return required <= set(rows.splitlines())
        until(registered, 30)
        print("PASS standalone Msg issuer lease before test issuer startup", flush=True)
        from gate_msg_acceptance import verify_login_history
        subject = int(sql("SELECT user_id FROM privchat_login_logs ORDER BY log_id DESC LIMIT 1"))
        assert sql("SELECT count(*)=count(DISTINCT token_jti) FROM privchat_login_logs") == "t"
        print("PASS standalone Logic login writes with dedicated role", flush=True)
        try:
            until(lambda: sql("SELECT is_called FROM failed_notice_log") == "t", 12)
        except TimeoutError:
            print("notice diagnostics total/new/fresh/queued/leased/messages/attempted", sql("""
                SELECT count(*),count(*) FILTER(WHERE is_new_device),
                count(*) FILTER(WHERE created_at-token_created_at <= 120000),
                (SELECT count(*) FROM privchat_login_notices),
                (SELECT count(*) FROM privchat_login_notices WHERE due_at>now_millis()),
                (SELECT count(*) FROM privchat_message_dedup WHERE dedup_key LIKE 'service-notice:login:%'),
                (SELECT is_called FROM notice_attempt) FROM privchat_login_logs"""))
            for msg in ("login notice pending retry", "login notice queue unavailable"):
                print(msg, (tmp/"msg.log").read_text(errors="replace").count(msg))
            raise
        # The message already committed but its first acknowledgement rolled back.
        pending = sql("""SELECT n.log_id,d.message_id FROM privchat_login_notices n
                          JOIN privchat_message_dedup d ON d.dedup_key='service-notice:login:'||n.log_id
                          WHERE n.log_id=(SELECT last_value FROM failed_notice_log)""")
        failed_log, first_message = map(int, pending.split("|"))
        def writer_generation():
            return int(sql("""SELECT generation FROM privchat_service_slots
                              WHERE cluster='fixture' AND role=2 AND node='1'"""))
        from directory_fixture import HistoryHandoff
        call_history = HistoryHandoff(sql)
        until(call_history.pending, 15)
        previous = writer_generation()
        from gate_msg_acceptance import seed_retention, verify_retention
        seed_retention(sql, regional=False)
        verify_msg_writer_session(sql, writer_session)
        assert server.poll() is None and server is children[0]
        server.kill()
        assert server.wait(timeout=10) == -signal.SIGKILL
        # The old writer may already have retried during setup. Capture the
        # sequence after it stops and prove the replacement makes progress.
        attempts_before_restart = int(sql("SELECT last_value FROM notice_attempt"))
        assert attempts_before_restart in (1, 2), attempts_before_restart
        server = children[0] = start_msg()
        until(lambda: registered() and writer_generation() > previous and up(msg), 65)
        replacement_session = verify_msg_writer_session(sql)
        if replacement_session == writer_session:
            raise RuntimeError("replacement Msg reused the previous writer session")
        writer_session = replacement_session
        until(lambda: int(sql("SELECT last_value FROM notice_attempt")) > attempts_before_restart, 45)
        assert server.poll() is None
        print("PASS replacement Msg retried outstanding login notice", flush=True)
        try:
            until(lambda: sql("SELECT count(*) FROM privchat_login_notices") == "0", 45)
        except TimeoutError:
            print("remaining notices / committed / attempted", sql("""
                SELECT count(*),count(d.message_id),(SELECT last_value FROM notice_attempt)
                FROM privchat_login_notices n LEFT JOIN privchat_message_dedup d
                ON d.dedup_key='service-notice:login:'||n.log_id"""))
            errors = (tmp/"postgres.log").read_text(errors="replace")
            print("notice database errors", {k:errors.count(k) for k in (
                "permission denied","violates","test lost notice receipt","deadlock","timeout","does not exist")})
            raise
        assert sql(f"""SELECT l.notification_sent AND l.notification_method='system'
                           AND d.message_id={first_message}
                       FROM privchat_login_logs l JOIN privchat_message_dedup d
                       ON d.dedup_key='service-notice:login:'||l.log_id
                       WHERE l.log_id={failed_log}""") == "t"
        assert server.poll() is None and registered()
        assert sql("SELECT last_value FROM notice_attempt") == "3"
        claims = [tuple(map(int, row.split("|"))) for row in sql(f"""
            SELECT claimed,old_due,new_due FROM notice_claims
            WHERE log_id={failed_log} ORDER BY claimed""").splitlines()]
        assert len(claims) == 3
        assert all(now >= old and due == now + 30000 for now, old, due in claims)
        assert all(a[2] == b[1] for a, b in zip(claims, claims[1:]))
        assert sql(f"""SELECT count(*) FROM privchat_messages original
                        JOIN privchat_messages m USING(channel_id,sender_id,content)
                        WHERE original.message_id={first_message}""") == "1"
        print("login notice retry intervals ms", claims[1][0]-claims[0][0], claims[2][0]-claims[1][0], flush=True)
        print("PASS login notice retried with original message ID", flush=True)
        from gate_msg_acceptance import verify_owner_devices
        from gate_msg_acceptance import verify_logic_accounts
        verify_logic_accounts(db, admin, sql)
        verify_owner_devices(db, admin, sql, subject, tmp/"postgres.log", revoke=True)
        verify_login_history(db, admin, sql, subject, tmp/"postgres.log", revoke=True)
        print("PASS standalone Logic login history with SELECT-only role", flush=True)
        from gate_msg_acceptance import verify_direct_lookup, verify_system_senders
        verify_direct_lookup(db, admin, sql, tmp/"postgres.log", revoke=True)
        verify_system_senders(db, admin, sql, tmp/"postgres.log", stall=True, revoke=True)
        print("PASS standalone Logic admin column grants and revocation", flush=True)
        def channel_probe(denied, restore=False):
            command = [binary/"examples/raft_native_probe", str(targets[0]), pin, str(subject)]
            if denied:
                command.append("expect-restore-denied" if restore else "expect-denied")
            # These logs contain credentials and IP addresses. Emit only bounded
            # counters for this invocation, never the subprocess argv or log text.
            logs = [tmp/name for name in ("postgres.log", "msg.log", "logic.log")]
            offsets = {log: log.stat().st_size for log in logs if log.is_file()}
            try:
                out = subprocess.check_output(command, env=env, cwd=tmp, timeout=35, text=True)
            except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as exc:
                summary = {}
                for log, start in offsets.items():
                    with log.open("rb") as stream:
                        stream.seek(start)
                        chunk = stream.read(2**20).lower()
                    summary[log.name] = {term.decode(): chunk.count(term) for term in (
                        b"permission denied", b"timeout", b"deadline", b"unavailable",
                        b"device registration", b"insert into privchat_channels", b"restore")}
                from gate_msg_acceptance import logic_failures
                summary["logic_stages"] = logic_failures(tmp/"logic.log", offsets.get(tmp/"logic.log", 0))
                mode = "restore-denied" if restore else "denied" if denied else "normal"
                raise RuntimeError(f"channel probe {mode} {type(exc).__name__} {summary}") from None
            match = re.fullmatch(("denied" if denied else "preferences") + r" ([1-9][0-9]*) ([1-9][0-9]*)", out.strip())
            if not match:
                raise ValueError("missing standalone channel probe result")
            uid, channel = map(int, match.groups())
            row = sql(f"""SELECT is_pinned,is_muted,is_hidden FROM privchat_user_channels
                WHERE user_id={uid} AND channel_id={channel}""")
            assert row == ("f|f|t" if restore else "f|f|f" if denied else "t|t|t")
            assert sql(f"""SELECT count(*),count(DISTINCT transaction_id),
                count(*) FILTER (WHERE relation='privchat_channels'),
                count(*) FILTER (WHERE relation='privchat_channel_participants'),
                count(*) FILTER (WHERE relation='privchat_user_channels'),
                bool_and(actor='channel_writer') FROM direct_changes WHERE channel={channel}""") == "5|1|1|2|2|t"
            changes = sql(f"""SELECT actor,was_hidden,hidden FROM preference_changes
                WHERE uid={uid} AND channel={channel} ORDER BY version""").splitlines()
            assert changes == ([] if denied else ["channel_writer|" + flags for flags in
                ("t|f", "f|f", "f|f", "f|t", "t|f", "f|t")])
            peer = sql(f"""SELECT is_hidden FROM privchat_user_channels
                WHERE user_id={subject} AND channel_id={channel}""")
            assert peer == ("f" if denied and not restore else "t")

        # Seed persisted flags unknown to Msg, as after a cold restart.
        sql("""CREATE FUNCTION seed_hidden() RETURNS trigger LANGUAGE plpgsql AS $$
               BEGIN NEW.is_hidden := true; RETURN NEW; END $$;
               CREATE TRIGGER cold_visibility BEFORE INSERT ON privchat_user_channels
               FOR EACH ROW WHEN (current_user = 'channel_writer') EXECUTE FUNCTION seed_hidden()""")
        offset = (tmp/"postgres.log").stat().st_size
        try:
            channel_probe(False)
            sql("REVOKE UPDATE(is_hidden) ON privchat_user_channels FROM channel_writer")
            try:
                channel_probe(True, restore=True)
            finally:
                sql("GRANT UPDATE(is_hidden) ON privchat_user_channels TO channel_writer")
        finally:
            sql("DROP TRIGGER cold_visibility ON privchat_user_channels")
        with (tmp/"postgres.log").open("rb") as stream:
            stream.seek(offset)
            queries = stream.read()
            assert len(re.findall(rb"(?m)^logic-channels LOG:[ \t]+execute [^:\n]+: SELECT /\* channel entity page \*/", queries)) >= 2
            assert len(re.findall(rb"(?m)^logic-channels LOG:[ \t]+execute [^:\n]+: SELECT /\* related profile page \*/", queries)) >= 3
            assert set(re.findall(rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* friendship page \*/", queries)) == {b"logic-channels"}
            details = re.findall(rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* account detail \*/", queries)
            assert len(details) >= 2 and set(details) == {b"logic-channels"}
            searches = re.findall(rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* account search \*/", queries)
            for query, minimum in ((b"pending", 1), (b"blocks", 2)):
                pattern = rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* relationship " + query + rb" \*/"
                readers = re.findall(pattern, queries)
                if len(readers) < minimum or set(readers) != {b"logic-channels"}:
                    raise ValueError("unexpected or missing relationship list reader")
            policies = re.findall(rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* relationship policy \*/", queries)
            if len(policies) < 2 or set(policies) != {b"logic-channels"}:
                raise ValueError("unexpected relationship policy reader or missing checks")
            for operation in (rb"INSERT /\* relationship block \*/", rb"DELETE /\* relationship unblock \*/"):
                writers = re.findall(rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: " + operation, queries)
                if set(writers) != {b"logic-channels"}:
                    raise ValueError("unexpected relationship SQL writer or missing operation")
            assert len(searches) >= 2 and set(searches) == {b"logic-channels"}

        sql("REVOKE UPDATE(is_pinned) ON privchat_user_channels FROM channel_writer; "
            "REVOKE SELECT(created_at) ON privchat_blacklist FROM channel_writer; "
            "REVOKE INSERT(reason) ON privchat_blacklist FROM channel_writer; "
            "REVOKE SELECT(friend_id) ON privchat_friendships FROM channel_writer")
        try:
            channel_probe(True)
        finally:
            sql("GRANT UPDATE(is_pinned) ON privchat_user_channels TO channel_writer; "
                "GRANT SELECT(created_at) ON privchat_blacklist TO channel_writer; "
                "GRANT INSERT(reason) ON privchat_blacklist TO channel_writer; "
                "GRANT SELECT(friend_id) ON privchat_friendships TO channel_writer")
        print("PASS standalone Logic Direct atomic creation and retry", flush=True)
        print("PASS standalone Logic channel sync and fenced preference writes", flush=True)
        uploads.issue()
        uploads.advance(0)
        generation = uploads.interrupt("file-1")
        uploads.restore("file-1", generation)
        uploads.advance(1)
        uploads.advance(2)
        print("PASS File owner resumed original session after SIGKILL", flush=True)
        generation = uploads.interrupt("file-2")
        # The test issuer has exited. Only Msg can open this new session.
        from phase3_upload import sdk_upload, verify_issuer_queries
        pg_log = tmp/"postgres.log"
        offset = pg_log.stat().st_size
        sdk_upload(tmp, sdk.with_name("chunked"), {**env, **sdk_env}, file_ports, sql)
        with pg_log.open("rb") as log:
            log.seek(offset)
            verify_issuer_queries(log.read().decode(errors="replace").splitlines())
        uploads.require_survivor("file-2")
        uploads.restore("file-2", generation)
        print("PASS SDK upload excluded expired File owner and pair recovered", flush=True)
        from directory_fixture import verify_direct_policy_session
        verify_direct_policy_session(pg_log, b"logic-channels")
        from directory_fixture import verify_presence_session
        verify_presence_session(pg_log, b"logic-channels")
        from directory_fixture import verify_device_session_reader, verify_device_writer
        verify_device_session_reader(pg_log, b"logic-channels")
        verify_device_writer(pg_log, b"logic-channels")
        from directory_fixture import verify_call_sweep, verify_call_effects
        until(call_history.completed, 60)
        print("PASS call summary retained ID and PTS across Msg restart", flush=True)
        verify_call_effects(pg_log)
        assert sql("SELECT count(*)>0 FROM privchat_client_msg_registry") == "t"
        from directory_fixture import verify_submit_receipt_reader
        verify_submit_receipt_reader(pg_log)
        print("PASS standalone submit receipt lookup via Logic", flush=True)
        print("PASS independent Logic message writer enforced by PostgreSQL", flush=True)
        print("PASS standalone Logic call effect poll with dedicated role", flush=True)
        verify_call_sweep(pg_log)
        print("PASS standalone Logic call sweep with dedicated role", flush=True)
        print("PASS Logic executed four SDK upload decisions without separate ID allocation", flush=True)
        if logic.poll() is not None or not registered():
            raise RuntimeError("standalone split lost service registration")
        from gate_msg_acceptance import verify_admin_join, verify_message_stats
        verify_admin_join(db, admin, sql, remote_commit=True, pg_log=pg_log)
        verify_message_stats(db, admin, sql, revoke=True)
        verify_retention(sql, regional=False)
        # Compare both heads in one snapshot after real SDK traffic, including
        # the login retry. A duplicate callback must not inflate message_count.
        heads = sql("""WITH latest AS (
              SELECT DISTINCT ON (channel_id) channel_id,message_id,created_at,pts,
                     count(*) OVER (PARTITION BY channel_id) AS total
              FROM privchat_messages ORDER BY channel_id,pts DESC,message_id DESC
            )
            SELECT count(*), count(*) FILTER (WHERE
              (c.last_message_id,c.last_message_at,c.message_count,
               c.server_latest_message_pts,c.server_latest_message_id)
              IS DISTINCT FROM (m.message_id,m.created_at,m.total,m.pts,m.message_id))
            FROM latest m LEFT JOIN privchat_channels c USING(channel_id)""")
        checked, mismatches = map(int, heads.split("|"))
        if not checked or mismatches:
            raise RuntimeError(f"standalone channel heads checked={checked} mismatches={mismatches}")
        print("PASS standalone committed heads and message counts", checked, flush=True)
        print("PASS standalone discovery and two File publications", flush=True)
        # PostgreSQL stays available. Only the isolated writer is paused.
        from gate_msg_acceptance import admin_reader, until
        system = admin_reader(db, admin, "system/")
        system("ready", 401, False)
        system("ready")
        verify_msg_writer_session(sql, writer_session)
        logic.send_signal(signal.SIGSTOP)
        try:
            system("ready", 503)
            verify_msg_writer_session(sql, writer_session)
            system("health")
            assert sql("SELECT 1") == "1"
        finally:
            logic.send_signal(signal.SIGCONT)

        def writer_recovered():
            try:
                system("ready")
                return True
            except ValueError as error:
                if str(error) != "unexpected system/ HTTP status 503":
                    raise
                return False

        until(writer_recovered, 10)
        verify_msg_writer_session(sql, writer_session)
        print("PASS Msg retained one restricted writer session across File and Logic faults", flush=True)
        print("PASS writer outage fails readiness only and recovers", flush=True)
        reject_conflicting_sender(server)
    if args.mode == "monolith" and not args.capacity:
        from gate_msg_acceptance import verify_message_stats
        verify_message_stats(db, admin, sql)
    print(args.mode,args.transport,args.proxy,args.phases,"passed")
