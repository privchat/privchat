"""Compare one applied Raft group prefix across voters, independent of compaction."""
import argparse
import hashlib
import json
from pathlib import Path

from raft_wal import Journal, fields

MARKER = b"pg-checkpoint-v1"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def record(stream, digest):
    header = stream.read(4)
    size = int.from_bytes(header, "big")
    require(len(header) == 4 and 0 < size <= 2 << 20, "invalid archive size")
    data = stream.read(size)
    require(len(data) == size, "short archive record")
    digest.update(header)
    digest.update(data)
    return data


def prefix(wal, archive, end):
    require(0 < end <= wal.applied, "prefix not applied")
    # Store a digest per entry for locating the first mismatch. No business
    # data is printed. This is an offline fixture audit, not a server read.
    rows = {}

    def add(index, data):
        entry = fields(data)
        require(entry[3] == index and entry[2] > 0, "wrong entry identity")
        if index <= end:
            require(index not in rows, "duplicate entry")
            rows[index] = hashlib.sha256(data).digest()
        return entry

    term = fields(wal.anchor[2])[3] if wal.floor else 0
    current = term
    for index in range(wal.floor+1, end+1):
        entry = add(index, wal.entries[index])
        require(entry[2] >= current, "WAL term regression")
        current = entry[2]
    last = wal.floor
    if last:
        cert = wal.anchor[1]
        identity, expected = cert[:-48], cert[-32:]
    while last:
        digest = hashlib.sha256()
        with (archive / (expected.hex()+".raft")).open("rb") as stream:
            version, group, first, stop = json.loads(record(stream, digest))
            require(version == "privchat-archive-v1" and group.encode() == identity
                    and type(first) is int and 1 <= first <= last == stop, "invalid segment range")
            previous = None
            current = 0
            for index in range(first, last+1):
                entry = add(index, record(stream, digest))
                require(current <= entry[2] <= term, "archive term regression")
                current = entry[2]
                if index == first:
                    first_term = current
                ctx = entry.get(6, b"")
                if ctx.startswith(MARKER):
                    cert = ctx[len(MARKER):]
                    require(previous is None and len(cert) == 40
                            and int.from_bytes(cert[:8], "big") == first-1, "bad predecessor")
                    previous = cert[8:]
            require(not stream.read(1) and digest.digest() == expected, "archive hash mismatch")
            require(last != wal.floor or current == term, "anchor term mismatch")
            require((first == 1) == (previous is None), "broken archive chain")
            expected, last, term = previous, first-1, first_term
    require(len(rows) == end, "missing prefix entries")
    return rows


def compare(wals, archive, end):
    require(len(wals) >= 2, "need multiple voters")
    # Preserve the old certificate comparison where it is meaningful. Identical
    # entry bytes alone would hide divergent owner bindings at the same floor.
    certificates = {}
    groups = set()
    for wal in wals:
        if wal.floor:
            cert = wal.anchor[1]
            require(len(cert) > 48, "missing archive identity")
            groups.add(cert[:-48])
            require(certificates.setdefault(wal.floor, cert) == cert,
                    "different certificates at identical floor")
    require(len(groups) <= 1, "different archive groups")
    reference = prefix(wals[0], archive, end)
    for n, wal in enumerate(wals[1:], 2):
        other = prefix(wal, archive, end)
        for i in range(1, end+1):
            require(reference[i] == other[i], f"voter input {n} diverged at index {i}")
    return dict(through=end, floors=[w.floor for w in wals],
                sha256=hashlib.sha256(b"".join(reference[i] for i in range(1, end+1))).hexdigest())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("end", type=int)
    parser.add_argument("wal", nargs="+", type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("WAL reader requires assertions enabled")
    print(json.dumps(compare([Journal(p) for p in args.wal], args.archive, args.end)))
