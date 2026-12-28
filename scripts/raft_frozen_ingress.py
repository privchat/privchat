"""Exercise a real routed send during delayed partition publication, local fixture only."""
from pathlib import Path
import argparse
import concurrent.futures
import re
import time
import runpy
import sys

import gate_msg_acceptance as fixture

KEYS = {"active", "started_total", "corrected_total", "unavailable_total",
        "saturated_total", "aborted_total"}


def counters(path, leader):
    values = {}
    for line in path.read_text().splitlines():
        if not line.startswith("privchat_raft_route_wait_"):
            continue
        match = re.fullmatch(
            rf'privchat_raft_route_wait_(\w+)\{{cluster="fixture",region="local",node="{leader}"\}} (\d+)',
            line)
        if not match or match[1] in values:
            raise ValueError("invalid or duplicate route wait sample")
        values[match[1]] = int(match[2])
    if values.keys() != KEYS:
        raise ValueError("incomplete route wait metrics")
    return values


class DelayedPublication(fixture.Acceptance):
    expect_timeout = False

    def burst(self):
        launch = self.start

        def start(name, cmd, extra):
            if "PRIVCHAT_GATE_LOAD_DIR" in extra:
                worker = Path(extra["PRIVCHAT_GATE_LOAD_DIR"])
                (worker / "freeze-probe").touch()
                if self.expect_timeout:
                    (worker / "freeze-timeout").touch()
            return launch(name, cmd, extra)

        self.start = start
        try:
            return super().burst()
        except Exception:
            for log in self.tmp.glob("gate-*.log"):
                for line in log.read_text(errors="replace").splitlines():
                    if "registered at" in line or line.startswith(("Gate link ended", "Gate close unconfirmed", "Msg topology term=")):
                        print(log.name, line, flush=True)
            for log in self.tmp.glob("raft-*.stdout"):
                for line in log.read_text(errors="replace").splitlines():
                    if "Gate frame rejected" in line or "Gate link closed" in line:
                        print(log.name, line.split("Gate ")[-1][:160], flush=True)
            for log in self.tmp.glob("raft-*.log"):
                for line in log.read_text(errors="replace").splitlines():
                    if line.startswith("Msg ingress closed "):
                        print(log.name, line, flush=True)
                print(log.name, "ingress failures", log.read_text(errors="replace").count("Msg ingress link ended"), flush=True)
            for log in self.tmp.glob("burst-*.log"):
                for line in log.read_text(errors="replace").splitlines():
                    if line.startswith("Error:"):
                        print(log.name, line[:330], flush=True)
            raise

    def migrate(self):
        # The runner creates and owns the DB. Never accept an external DSN.
        if not re.fullmatch(r"postgres://fixture@127\.0\.0\.1:\d+/postgres", self.db["DATABASE_URL"]):
            raise ValueError("requires an isolated fixture database")
        leader = self.args.leader
        path = self.tmp / "metrics" / f"privchat_raft.fixture.local.{leader}.prom"
        fixture.until(path.exists, 5)
        initial = counters(path, leader)
        if any(initial.values()):
            raise ValueError(f"unexpected wait activity before migration {initial}")
        workers = [self.tmp / f"burst-{i}" for i in range(4)]
        fixture.until(lambda: all((d / "head-ready").exists() for d in workers), 5)
        delay = "3.25" if self.expect_timeout else "0.35"
        self.sql(f"""
            CREATE SEQUENCE fixture_freeze;
            CREATE FUNCTION fixture_pause_route() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                IF nextval('fixture_freeze') = 1 THEN PERFORM pg_sleep({delay});
                ELSE PERFORM pg_sleep(0.35); END IF;
                RETURN NEW;
            END $$;
            CREATE TRIGGER fixture_pause BEFORE UPDATE OF epoch ON privchat_raft_routes
                FOR EACH ROW EXECUTE FUNCTION fixture_pause_route()
        """)
        def release():
            # nextval is visible before the publication transaction commits.
            end = time.monotonic() + 5
            while time.monotonic() < end:
                if self.sql("SELECT is_called FROM fixture_freeze") == "t":
                    for d in workers:
                        (d / "submit-now").touch()
                    if self.expect_timeout:
                        return self.check_refusal(workers)
                    return
                time.sleep(.01)
            raise TimeoutError("publication never entered the delay")

        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                released = pool.submit(release)
                try:
                    channel = super().migrate()
                except Exception:
                    if released.done():
                        released.result()
                    raise
                retried = released.result()
                if self.expect_timeout:
                    self.verify_retry(channel, *retried)
        finally:
            self.sql("DROP TRIGGER fixture_pause ON privchat_raft_routes; DROP FUNCTION fixture_pause_route(); DROP SEQUENCE fixture_freeze")

        def complete():
            sample = counters(path, leader)
            required = "unavailable_total" if self.expect_timeout else "corrected_total"
            if sample[required] and not sample["active"]:
                return sample
            return None
        try:
            result = fixture.until(complete, 5)
        except TimeoutError as exc:
            raise AssertionError(f"no confirmed wait outcome {counters(path, leader)}") from exc
        if (result["started_total"] != result["corrected_total"] + result["unavailable_total"]
                or result["unavailable_total"] != int(self.expect_timeout)
                or result["aborted_total"] or result["saturated_total"]):
            raise AssertionError(result)
        print("confirmed route wait outcomes", result, flush=True)
        return channel

    def check_refusal(self, workers):
        files = fixture.until(lambda: [d/"refused" for d in workers if (d/"refused").exists()], 5)
        assert len(files) == 1
        worker = files[0].parent
        channel, local, head, elapsed = map(int, files[0].read_text().split("|"))
        assert channel > 0 and local > 0 and head > 0 and 1900 <= elapsed < 3250, elapsed
        partition = fixture.channel_partition(channel)
        epoch = f"SELECT epoch FROM privchat_raft_routes WHERE partition_id={partition}"
        assert self.sql(epoch) == "0", "expected refusal while frozen"
        key = f"channel_id={channel} AND local_message_id={local}"
        for table in ("privchat_commit_log", "privchat_client_msg_registry"):
            assert self.sql(f"SELECT count(*) FROM {table} WHERE {key}") == "0"
        assert int(self.sql(f"SELECT max(pts) FROM privchat_commit_log WHERE channel_id={channel}")) == head
        fixture.until(lambda: self.sql(epoch) == "1", 5)
        (worker/"retry-now").touch()
        print("confirmed pre-dispatch refusal after ms", elapsed, flush=True)
        fixture.until(lambda: (worker/"retry-acked").exists(), 5)
        times = fixture.until(lambda: self.sql(f"""
            SELECT c.server_timestamp,r.created_at FROM privchat_commit_log c
            JOIN privchat_client_msg_registry r USING(channel_id,local_message_id,server_msg_id,pts)
            WHERE {key}
        """), 5)
        canonical, registered = map(int, times.split("|"))
        print("registry minus canonical timestamp ms", registered - canonical, flush=True)
        (worker/"projected").touch()
        return worker, channel, local, head, canonical

    def verify_retry(self, moved, worker, channel, local, head, canonical):
        assert moved == channel
        receipt = fixture.until(lambda: (worker/"replayed").read_text()
                                if (worker/"replayed").exists() else None, 5)
        server_id, pts, timestamp = map(int, receipt.split("|"))
        assert timestamp == canonical
        receipt = f"{server_id}|{pts}"
        assert server_id > 0 and pts == head + 1
        for table in ("privchat_commit_log", "privchat_client_msg_registry"):
            assert self.sql(f"SELECT server_msg_id,pts FROM {table} WHERE channel_id={channel} "
                            f"AND local_message_id={local}") == receipt
        print("confirmed one durable retry and identical replay receipt", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("run with assertions enabled")
    parser = argparse.ArgumentParser(allow_abbrev=False)
    parser.add_argument("--timeout", action="store_true")
    parser.add_argument("--raft-release", action="store_true")
    args = parser.parse_args()
    DelayedPublication.expect_timeout = args.timeout
    # Scope the fixture extension to this child process. Reuse every original
    # receipt, PTS, restart, stale-plan and voter check from the normal runner.
    fixture.Acceptance = DelayedPublication
    runner = Path(__file__).with_name("gate_msg_e2e.py")
    sys.argv = [str(runner), "multi", "--raft-groups", "2", "--acceptance", "migrate", "--routed-ingress"]
    if args.raft_release:
        sys.argv.append("--raft-release")
    runpy.run_path(str(runner), run_name="__main__")
