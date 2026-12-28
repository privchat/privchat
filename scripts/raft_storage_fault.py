"""Offline majority-WAL damage drill inside the isolated four-group cold restart fixture."""
import argparse
from contextlib import ExitStack
import hashlib
import os
from pathlib import Path
import re
import runpy
import shutil
import socket
import subprocess
import sys
import time
from unittest.mock import patch

from raft_wal import Journal
from raft_recovery_release import inputs, require


def damage(path):
    """Keep the exact stopped file. Flip one byte in a complete frame on a separate inode."""
    require(path.is_file() and not path.is_symlink() and path.stat().st_nlink == 1, "unexpected WAL file")
    wal = Journal(path)
    require(wal.applied > 0 and wal.stable >= 49, "missing applied history")
    original = path.with_name("offline-original.wal")
    require(not original.exists(), "backup collision")
    digest = hashlib.sha256(path.read_bytes()).digest()
    path.rename(original)
    shutil.copyfile(original, path)
    path.chmod(0o600)
    with path.open("r+b") as stream:
        stream.seek(wal.stable - 1)
        byte = stream.read(1)
        stream.seek(-1, os.SEEK_CUR)
        stream.write(bytes([byte[0] ^ 1]))
        stream.flush()
        os.fsync(stream.fileno())
    return original, digest


def check_offline(root, specs, launch):
    # Only the child fixture's temporary node directories and loopback DB are admissible.
    require(root.parent == Path("/tmp").resolve() and root.name.startswith("pc-gate-"), "foreign fixture")
    require(set(specs) == {1, 2, 3}, "missing initial voters")
    db = specs[1][1]["DATABASE_URL"]
    require(re.fullmatch(r"postgres://fixture@127\.0\.0\.1:\d+/postgres", db), "unexpected database")
    ports = []
    for node, (cmd, env, proc) in specs.items():
        require(proc.poll() is not None and proc.returncode != 0, "voter still running")
        require(env["DATABASE_URL"] == db and Path(env["PRIVCHAT_RAFT_CONFIG"]).resolve()
                == root/f"raft-{node}.toml", "mixed fixture")
        address, port = env["PRIVCHAT_MSG_BIND"].split(":")
        require(address == "127.0.0.1", "non-loopback listener")
        ports.append(int(port))

    def state():
        return subprocess.check_output(["psql", "-XAt", "-v", "ON_ERROR_STOP=1", db, "-c",
            "SELECT slot,term,persisted FROM privchat_raft_cursor ORDER BY slot;"
            "SELECT id,channel_id,pts,server_msg_id FROM privchat_commit_log ORDER BY id"],
            cwd=root, env={"PATH": os.environ["PATH"]}, timeout=10)

    before = state()
    require(len(before.splitlines()) > 4, "empty application history")
    backups = {}
    for node in (1, 2):
        directory = root/f"node-{node}"
        require(directory.resolve() == directory, "unexpected node directory")
        path = directory/"raft.wal"
        backups[path] = damage(path)

    metrics = root/"damage-metrics"
    metrics.mkdir()
    with ExitStack() as stack:
        def spawn(node):
            cmd, env, _ = specs[node]
            log = stack.enter_context((root/f"damage-{node}.log").open("xb"))
            settings = dict(env, PRIVCHAT_RAFT_BOOTSTRAP="0", PRIVCHAT_RAFT_METRICS_DIR=str(metrics))
            process = launch(cmd, cwd=root, env=settings,
                             stdout=log, stderr=subprocess.STDOUT)
            def stop():
                if process.poll() is None:
                    process.kill()
                process.wait(timeout=10)
            stack.callback(stop)
            return process

        # No failed voter may join the election or repair a complete invalid frame as a torn tail.
        for node in (1, 2):
            rejected = spawn(node)
            code = rejected.wait(timeout=15)
            require(code > 0 and b"WAL checksum mismatch" in (root/f"damage-{node}.log").read_bytes(),
                    f"voter {node} did not reject corrupt WAL")
        healthy = spawn(3)
        deadline = time.monotonic()+6
        while time.monotonic() < deadline:
            require(healthy.poll() is None, "remaining voter crashed")
            for port in ports:
                with socket.socket() as client:
                    client.settimeout(.25)
                    require(client.connect_ex(("127.0.0.1", port)) != 0, "minority exposed Msg")
            time.sleep(.05)
        sample = (metrics/"privchat_raft.fixture.local.3.prom").read_text()
        leaders = re.findall(r'^privchat_raft_leader_id\{.*group="(\d+)"\} (\d+)$', sample, re.M)
        require(sorted(leaders) == [(str(i), "0") for i in range(4)], "minority reported a leader")
        require(state() == before, "minority changed PostgreSQL state")
    for path, (original, digest) in backups.items():
        require(hashlib.sha256(original.read_bytes()).digest() == digest, "offline original changed")
        original.replace(path)
        require(Journal(path).applied > 0, "restored WAL invalid")
    print("two complete corrupt WALs rejected, minority fenced, stopped originals restored", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile")
    args = parser.parse_args()
    if not __debug__ or os.getenv("PYTHONOPTIMIZE") or not re.fullmatch(r"phase3-[0-9]{14}", args.profile):
        parser.error("expected a timestamped release with assertions enabled")
    pins = inputs(args.profile)
    os.environ["PRIVCHAT_CAPACITY_BUILD"] = args.profile
    original = subprocess.Popen
    specs = {}
    checked = False

    def observe(cmd, *positional, **kw):
        nonlocal checked
        env = kw.get("env") or {}
        bootstrap = env.get("PRIVCHAT_RAFT_BOOTSTRAP")
        if bootstrap is None:
            return original(cmd, *positional, **kw)
        root = Path(kw["cwd"]).resolve()
        require(Path(cmd[0]).resolve() == Path("target", args.profile, "release/privchat-msg").resolve(),
                "wrong Msg executable")
        node = int(Path(env["PRIVCHAT_RAFT_CONFIG"]).stem.split("-")[1])
        if bootstrap == "0" and not checked:
            check_offline(root, specs, original)
            checked = True
        child = original(cmd, *positional, **kw)
        if bootstrap == "1":
            require(not checked and node not in specs, "unexpected bootstrap")
            specs[node] = (cmd, dict(env), child)
        return child

    # Keep all pre-existing cold restart assertions and the pinned harness intact.
    runner = Path(__file__).with_name("gate_msg_e2e.py")
    sys.argv = [str(runner), "multi", "--raft-release", "--raft-groups", "4", "--restart-all",
                "--phases", "phase1,phase2,phase3"]
    with patch.object(subprocess, "Popen", observe):
        runpy.run_path(str(runner), run_name="__main__")
    require(checked and inputs(args.profile) == pins, "missing drill or changed inputs")
    print("PASS offline majority WAL recovery", flush=True)


if __name__ == "__main__":
    main()
