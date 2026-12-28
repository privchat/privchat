"""Authenticated native send while the first routed migration is frozen."""
import argparse
import os
import concurrent.futures
from pathlib import Path
import re
import runpy
import subprocess
import sys

from raft_frozen_ingress import DelayedPublication, counters, fixture

Base = fixture.Acceptance


class NativePublication(DelayedPublication):
    def migrate(self):
        if not re.fullmatch(r"postgres://fixture@127\.0\.0\.1:\d+/postgres", self.db["DATABASE_URL"]):
            raise ValueError("requires an isolated fixture database")
        workers = [self.tmp / f"burst-{i}" for i in range(4)]
        fixture.until(lambda: all((d / "head-ready").exists() for d in workers), 5)
        root = self.tmp / "native"
        root.mkdir()
        probe = subprocess.Popen([self.probe, str(self.targets[0]), self.env["PRIVCHAT_SPKI_PINS"]], cwd=root)
        try:
            def ready():
                if probe.poll() is not None:
                    raise RuntimeError("native authentication failed")
                return (root / "authenticated").exists()
            fixture.until(ready, 5)
            return self.check_native(root, workers, probe)
        finally:
            if probe.poll() is None:
                probe.kill()
            probe.wait()

    def check_native(self, root, workers, probe):
        leader = self.args.leader
        path = self.tmp / "metrics" / f"privchat_raft.fixture.local.{leader}.prom"
        assert not any(counters(path, leader).values())
        # Resolve the actual partition from the uncommitted move via a sequence.
        # No SQL snapshot can see the row's new epoch until the delay ends.
        self.sql("""
            CREATE SEQUENCE fixture_native MINVALUE 1;
            CREATE FUNCTION fixture_native_delay() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                IF NEW.epoch = 1 THEN
                    PERFORM setval('fixture_native', NEW.partition_id + 1);
                    PERFORM pg_sleep(3.25);
                END IF;
                RETURN NEW;
            END $$;
            CREATE TRIGGER fixture_native_delay BEFORE UPDATE OF epoch ON privchat_raft_routes
                FOR EACH ROW EXECUTE FUNCTION fixture_native_delay()
        """)

        def inspect():
            partition = int(fixture.until(lambda: self.sql(
                "SELECT last_value - 1 FROM fixture_native WHERE is_called"), 5))
            channels = [int((d / "head-ready").read_text()) for d in workers]
            matches = [channel for channel in channels if fixture.channel_partition(channel) == partition]
            assert len(matches) == 1
            channel = matches[0]
            epoch = f"SELECT epoch FROM privchat_raft_routes WHERE partition_id={partition}"
            head = f"SELECT max(pts) FROM privchat_commit_log WHERE channel_id={channel}"
            before = int(self.sql(head))
            assert before > 0 and self.sql(epoch) == "0"
            (root / "pending").write_text(str(channel))
            (root / "pending").replace(root / "channel")
            if probe.wait(timeout=5) != 0:
                raise RuntimeError("native request or same-connection heartbeat failed")
            elapsed = int((root / "elapsed").read_text())
            assert 1900 <= elapsed < 3250 and self.sql(epoch) == "0"
            assert int(self.sql(head)) == before
            fixture.until(lambda: self.sql(epoch) == "1", 5)
            for d in workers:
                (d / "submit-now").touch()
            return channel

        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                pending = pool.submit(inspect)
                try:
                    moved = Base.migrate(self)
                except Exception:
                    if pending.done():
                        pending.result()
                    raise
                assert moved == pending.result()
        finally:
            self.sql("DROP TRIGGER fixture_native_delay ON privchat_raft_routes; "
                     "DROP FUNCTION fixture_native_delay(); DROP SEQUENCE fixture_native")
        for table in ("privchat_commit_log", "privchat_client_msg_registry"):
            assert self.sql(f"SELECT count(*) FROM {table} WHERE channel_id={moved} "
                            "AND local_message_id=77123456") == "0"
        def completed():
            sample = counters(path, leader)
            if sample["unavailable_total"] and not sample["active"]:
                return sample
        sample = fixture.until(completed, 5)
        assert sample["unavailable_total"] == 1
        assert sample["started_total"] == 1 + sample["corrected_total"]
        assert not sample["aborted_total"] and not sample["saturated_total"]
        print("native rejection without PTS, commit or registry entry", sample, flush=True)
        return moved


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("run with assertions enabled")
    parser = argparse.ArgumentParser(allow_abbrev=False)
    parser.add_argument("--raft-release", action="store_true")
    args = parser.parse_args()
    profile = "debug"
    if args.raft_release:
        build = os.getenv("PRIVCHAT_CAPACITY_BUILD") or "raft"
        if build != "raft" and not re.fullmatch(r"phase3(-[a-z0-9]+)*", build):
            parser.error("invalid phase3 build name")
        profile = build + "/release"
    NativePublication.probe = (Path(__file__).resolve().parents[1] / "target" / profile /
                               "examples/raft_native_probe").resolve(strict=True)
    fixture.Acceptance = NativePublication
    runner = Path(__file__).with_name("gate_msg_e2e.py")
    sys.argv = [str(runner), "multi", "--raft-groups", "2", "--acceptance", "migrate", "--routed-ingress"]
    if args.raft_release:
        sys.argv.append("--raft-release")
    runpy.run_path(str(runner), run_name="__main__")
