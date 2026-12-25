"""Opt-in metadata sampling for the disposable local Raft burst only."""
from pathlib import Path
import threading
import time


def journal_paths(root, clients):
    paths = {}
    for i, (_, child, _) in enumerate(clients):
        for role in ("alice", "bob", "charlie"):
            pattern = f"privchat-rust-accounts-*-{child.pid}/{role}/**/privchat.db"
            files = list(root.glob(pattern))
            if len(files) != 1:
                raise AssertionError(f"worker {i} {role} expected one SQLite database, got {len(files)}")
            paths[f"sdk-{i}-{role}"] = files[0]
    for voter in sorted(root.glob("node-*")):
        for db in sorted(voter.rglob("raft.wal")):
            paths[str(db.relative_to(root))] = db
    if not any(name.endswith("/raft.wal") for name in paths):
        raise AssertionError("no Raft journals found")
    return paths


class BurstIO:
    """Observe main-file changes. Neither open SQLite nor read database bytes."""
    def __init__(self, paths):
        self.paths = paths
        self.stamps = {key: path.stat().st_mtime_ns for key, path in paths.items()}
        self.events = {key: [] for key in paths}
        self.errors = set()
        self.done = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.steps = 0
        self.gap = 0

    def start(self, origin):
        self.origin = self.previous = origin
        self.thread.start()

    def stop(self):
        self.done.set()
        self.thread.join()

    def run(self):
        while not self.done.wait(.02):
            self.sample(time.monotonic())

    def sample(self, now):
        self.steps += 1
        self.gap = max(self.gap, now-self.previous)
        self.previous = now
        for name, path in self.paths.items():
            try:
                stamp = path.stat().st_mtime_ns
                if stamp == self.stamps[name]:
                    continue
                self.stamps[name] = stamp
                try:
                    size = (path if path.name == "raft.wal" else Path(str(path)+"-wal")).stat().st_size
                except FileNotFoundError:
                    size = None
                self.events[name].append((round(1000*(now-self.origin)), size))
            except OSError:
                self.errors.add(name)

    def report(self, batches):
        print("burst metadata samples", self.steps, "max_gap_ms", round(self.gap*1000),
              "unavailable", sorted(self.errors), flush=True)
        for name, changes in self.events.items():
            print("burst main file mtime changes ms/WAL bytes", name, len(changes), changes[:32], flush=True)
        for worker, rows in enumerate(batches):
            elapsed = 0
            windows = []
            for index, (_, _, micros) in enumerate(rows):
                windows.append((micros, index, elapsed, elapsed+micros))
                elapsed += micros
            print("burst cumulative slow intervals worker", worker, "index/start_ms/end_ms",
                  [(i, round(a/1000), round(b/1000)) for _, i, a, b in sorted(windows, reverse=True)[:5]],
                  flush=True)
