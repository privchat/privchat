"""Observe one local two-Gate soak without modifying its pinned fixtures.

Open descriptors survive fixture cleanup. Only emit fixed event names and
aggregate counts, never forward untrusted log fields. Times are observation
times; events from separate files in the same poll are not causally ordered.
"""
import argparse
from collections import Counter
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import stat
import time

FILES = ("gate-0", "gate-1", "raft-1", "raft-2", "raft-3", "driver-0")
GATE = re.compile(rb"Gate link ended slot=[0-9]+ reason=(upstream_disconnect|renewal_failed|retired)$")
INGRESS = re.compile(rb"Msg ingress closed id=.+? cause=(owner|gate_disconnect|events_closed|upstream_(?:timeout|error|normal|forced|unknown))(?: |$)")


def classify(source, line):
    if source.startswith("gate-"):
        if line.startswith(b"Gate " + source.encode() + b" registered at "):
            return "registered"
        if re.fullmatch(rb"Gate close unconfirmed slot=[0-9]+", line):
            return "close_unconfirmed"
        match = GATE.fullmatch(line)
        if match:
            return match[1].decode("ascii")
    elif source.startswith("raft-"):
        if line == b"Msg ingress link ended before clean shutdown":
            return "ingress_error"
        match = INGRESS.match(line)
        if match:
            return match[1].decode("ascii")
    elif source == "driver-0":
        for marker, name in (
            (b"auto_reconnect: recoverable auth error code=10002;", "expired"),
            (b"fixture renewed expired access for ", "renewed"),
            (b"fixture refresh RPC failed", "refresh_failed"),
            (b"fixture refresh authentication failed", "auth_failed"),
            (b"Error: SessionNotReady", "not_ready"),
            (b"auto_reconnect_result fail", "reconnect_failed"),
        ):
            if marker in line:
                return name
    return None


def sample(source, stream, final=False):
    counts = Counter()
    while True:
        start = stream.tell()
        line = stream.readline(65536)
        if not line:
            break
        if not line.endswith(b"\n") and not final and len(line) < 65536:
            stream.seek(start)
            break
        event = classify(source, line.rstrip(b"\r\n"))
        if event:
            counts[event] += 1
    return dict(counts)


def observe(root, output):
    if not root.name.startswith("pc-gate-") or root.parent != Path("/tmp").resolve():
        raise ValueError("expected local gate fixture")
    with ExitStack() as stack:
        def opened(path):
            return stack.enter_context(
                open(path, "rb", opener=lambda p, flags: os.open(p, flags | os.O_NOFOLLOW | os.O_NONBLOCK)))
        streams = {name: opened(root / (name + ".log")) for name in FILES}
        for stream in streams.values():
            info = os.fstat(stream.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid():
                raise ValueError("invalid fixture log")
        out = stack.enter_context(output.open("x"))
        initial = True
        last = time.monotonic()
        while True:
            final = not root.exists()
            events = {name: values for name, stream in streams.items()
                      if (values := sample(name, stream, final))}
            if initial or events or final or time.monotonic() - last >= 60:
                last = time.monotonic()
                print(json.dumps(dict(observed_at=time.time(), baseline=initial,
                                      final=final, events=events)), file=out, flush=True)
            if final:
                return
            initial = False
            time.sleep(1)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    observe(args.fixture.resolve(strict=True), args.output)
