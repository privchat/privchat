"""Run the Logic reconnect test against a disposable physical PostgreSQL pair."""
from contextlib import ExitStack
import os
from pathlib import Path
import subprocess
import tempfile

from pg_fixture_slots import startup


def main():
    root = Path(__file__).resolve().parents[1]
    test = ["cargo", "test", "--locked", "-p", "privchat-logic", "--features", "directory-link",
            "--lib", "directory_link::primary::tests::replacement_connections_reject_standby_and_recover"]
    subprocess.run([*test, "--no-run"], cwd=root, check=True)
    with tempfile.TemporaryDirectory(prefix="pc-primary-", dir="/tmp") as tmp, ExitStack() as stack:
        base = Path(tmp)
        env = dict(os.environ)
        for key in list(env):
            if key.startswith("PG"):
                del env[key]

        def run(*args):
            subprocess.run(args, cwd=tmp, env=env, check=True, timeout=90)

        def start(name):
            sock = base / name
            sock.mkdir()
            data = base / (name + "-data")
            run("pg_ctl", "-D", data, "-o", f"-h '' -k {sock} -p 5432",
                "-l", base / (name + ".log"), "-w", "start")
            stack.callback(run, "pg_ctl", "-D", data, "-m", "fast", "-w", "stop")
            return str(sock)

        with startup(True):
            run("initdb", "-D", "primary-data", "-U", "fixture", "-A", "trust", "--locale=C", "-E", "UTF8")
            primary = start("primary")
            run("createdb", "-h", primary, "-p", "5432", "-U", "fixture", "other")
            run("pg_basebackup", "-h", primary, "-p", "5432", "-U", "fixture",
                "-D", "replica-data", "-R", "-X", "stream", "-c", "fast")
            replica = start("replica")
        result = subprocess.run([*test, "--", "--exact", "--ignored"], cwd=root, check=False,
                                env=dict(env, PRIVCHAT_TEST_PRIMARY_SOCKET=primary,
                                         PRIVCHAT_TEST_REPLICA_SOCKET=replica),
                                stdout=subprocess.PIPE, text=True)
        print(result.stdout, flush=True)
        result.check_returncode()
        if "1 passed; 0 failed; 0 ignored" not in result.stdout:
            raise RuntimeError("missing primary reconnect test")


if __name__ == "__main__":
    main()
