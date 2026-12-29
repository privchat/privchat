"""Coordinate PostgreSQL fixture startup on macOS hosts with small SHMMNI limits."""
from contextlib import contextmanager
import fcntl
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def free_slots():
    limit = int(subprocess.check_output(["sysctl", "-n", "kern.sysv.shmmni"], timeout=5))
    table = subprocess.check_output(["ipcs", "-m"], text=True, timeout=5,
                                    env=dict(os.environ, LC_ALL="C"))
    if "Shared Memory:" not in table or limit < 1:
        raise RuntimeError("cannot determine macOS PostgreSQL shared memory capacity")
    return limit - sum(line.split()[:1] == ["m"] for line in table.splitlines())


@contextmanager
def startup(standby, timeout=900):
    """Hold the startup lock only until all postmasters have attached their segments."""
    if sys.platform != "darwin":
        yield
        return
    required = 2 if standby else 1
    deadline = time.monotonic() + timeout
    path = Path(tempfile.gettempdir()) / f"privchat-pg-start-{os.getuid()}.lock"
    fd = os.open(path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "r+b") as lock:
        waiting = False
        while True:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                reason = "another fixture is starting"
            else:
                available = free_slots()
                if available >= required:
                    break
                # A single-server test may still fit while a pair waits.
                fcntl.flock(lock, fcntl.LOCK_UN)
                reason = f"{available} shared memory slots free"
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"PostgreSQL fixture needs {required} slots, {reason}")
            if not waiting:
                print(f"waiting for {required} PostgreSQL slots, {reason}", file=sys.stderr, flush=True)
                waiting = True
            time.sleep(min(2, remaining))
        yield
