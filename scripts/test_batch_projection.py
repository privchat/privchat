"""Reproduce the capacity SQL visibility window on a private PostgreSQL socket."""
from contextlib import ExitStack
import os
from pathlib import Path
import subprocess
import tempfile

from gate_capacity import Capacity
from pg_fixture_slots import startup


def main():
    with tempfile.TemporaryDirectory(prefix="pc-batch-", dir="/tmp") as tmp, ExitStack() as stack:
        env = {key: value for key, value in os.environ.items() if not key.startswith("PG")}
        env.update(PGHOST=tmp, PGUSER="fixture", PGPORT="5432")

        def run(*cmd):
            return subprocess.run(cmd, cwd=tmp, env=env, timeout=30, check=True,
                                  stdout=subprocess.PIPE, text=True).stdout.strip()

        with startup(False):
            run("initdb", "-D", "db", "-U", "fixture", "-A", "trust", "--locale=C", "-E", "UTF8")
            run("pg_ctl", "-D", "db", "-o", f"-h '' -k {tmp} -p 5432", "-l", "pg.log", "-w", "start")
            stack.callback(run, "pg_ctl", "-D", "db", "-m", "fast", "-w", "stop")

        psql = ["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "postgres"]
        run(*psql, "-c", """
            CREATE TABLE privchat_commit_log(id bigint, channel_id bigint, server_msg_id bigint, pts bigint,
                sender_id bigint, channel_type smallint, server_timestamp bigint);
            CREATE TABLE privchat_messages(message_id bigint, pts bigint, channel_id bigint,
                sender_id bigint, created_at bigint);
            CREATE TABLE privchat_message_dispatch_outbox(event_id bigint, pts bigint,
                channel_id bigint, sender_id bigint, channel_type smallint, event_kind smallint);
            CREATE FUNCTION project(lo int, hi int) RETURNS void LANGUAGE SQL AS $$
                INSERT INTO privchat_commit_log SELECT i, 42, i+9000, i+7000, 11, 2, 123 FROM generate_series(lo,hi) i;
                INSERT INTO privchat_messages SELECT i+9000, i+7000, 42, 11, 123 FROM generate_series(lo,hi) i;
                INSERT INTO privchat_message_dispatch_outbox SELECT i, i+7000, 42, 11, 1, 1 FROM generate_series(lo,hi) i;
            $$;
            SELECT project(0,55)""")
        batch = [(9000+i, 7000+i, 0) for i in range(100)]
        fixture = object.__new__(Capacity)
        fixture.env, fixture.url, fixture.raft = env, "postgres", True
        # Hold the last 44 rows in another backend until the exact point at
        # which the real harness waits for the durable Raft cursor.
        with subprocess.Popen(psql, cwd=tmp, env=env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as writer:
            try:
                writer.stdin.write("BEGIN; SELECT project(56,99);\n")
                writer.stdin.flush()
                from gate_msg_acceptance import until
                until(lambda: run(*psql, "-c", """SELECT count(*) FROM pg_stat_activity
                    WHERE state='idle in transaction' AND query LIKE '%project(56,99)%'""") == "1", 5)
                if run(*psql, "-c", "SELECT count(*) FROM privchat_commit_log") != "56":
                    raise RuntimeError("invalid visibility fixture")

                def barrier(_):
                    writer.communicate("COMMIT;\n", timeout=5)
                    if writer.returncode != 0:
                        raise RuntimeError("projection commit failed")
                    return True

                fixture.audit = barrier
                if fixture.verify_group_batch(Path(tmp), 42, batch, True) is not True:
                    raise RuntimeError("missing projection barrier")
            finally:
                if writer.poll() is None:
                    writer.kill()
        cases = [
            ("commit_type", "UPDATE privchat_commit_log SET channel_type=1 WHERE id=56"),
            ("dispatch_mismatch", "UPDATE privchat_message_dispatch_outbox SET channel_type=2 WHERE event_id=56"),
            ("missing_dispatch", "DELETE FROM privchat_message_dispatch_outbox WHERE event_id=56"),
            ("dispatch_mismatch", "UPDATE privchat_message_dispatch_outbox SET channel_id=99 WHERE event_id=56"),
            ("dispatch_mismatch", "UPDATE privchat_message_dispatch_outbox SET sender_id=99 WHERE event_id=56"),
            ("dispatch_mismatch", "UPDATE privchat_message_dispatch_outbox SET event_kind=2 WHERE event_id=56"),
            ("missing_message", "UPDATE privchat_messages SET channel_id=99 WHERE pts=7056"),
            ("message_mismatch", "UPDATE privchat_messages SET created_at=456 WHERE pts=7056"),
            ("message_mismatch", "UPDATE privchat_messages SET sender_id=99 WHERE pts=7056"),
            ("duplicate_pts", "INSERT INTO privchat_messages VALUES (123456,7056,42,11,123)"),
            ("missing_commit", "DELETE FROM privchat_commit_log WHERE id=56"),
        ]
        fixture.audit = lambda _: True
        for reason, mutation in cases:
            run(*psql, "-c", mutation)
            for soak in (True, False):
                try:
                    fixture.verify_group_batch(Path(tmp), 42, batch, soak)
                except AssertionError as error:
                    if f"first_offset=56 fenced={soak} reason={reason}" not in str(error):
                        raise
                else:
                    raise RuntimeError(f"{reason} went undetected")
            run(*psql, "-c", """TRUNCATE privchat_commit_log, privchat_messages,
                privchat_message_dispatch_outbox; SELECT project(0,99)""")
        run(*psql, "-c", "INSERT INTO privchat_messages VALUES (9056,7056,99,11,123)")
        fixture.verify_group_batch(Path(tmp), 42, batch, True)
        print("PASS 56 visible rows before commit, 100 after commit,",
              len(cases), "corruption cases rejected in both modes, unrelated channel ignored")


if __name__ == "__main__":
    main()
