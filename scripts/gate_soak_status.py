"""Print a snapshot of the two 24-hour capacity logs without reading user data."""
import json
import sys
import time
from pathlib import Path

def status(path):
    lines = path.read_text().splitlines()
    rows = [json.loads(line) for line in lines if line.startswith("{") and line.endswith("}")]
    if not rows:
        return "STARTING" if time.time()-path.stat().st_mtime < 180 else "NO SAMPLES", 2
    latest = rows[-1]
    summary = (f"{len(rows)}/1441 batches, {len(rows)*100} verified messages, "
               f"RSS MiB {[round(k/1024,1) for k in latest['rss_kib']]}, "
               f"last batch P99 {latest['p99_ms']:.1f} ms")
    if any(line.startswith("Traceback") for line in lines):
        return "FAILED "+summary, 1
    if lines[-1].startswith("PASS drained"):
        if [r["round"] for r in rows] != list(range(1,1442)):
            return "INCOMPLETE "+summary, 1
        return "PASSED "+summary, 0
    if time.time()-latest["ts"] > 180:
        return "STALE "+summary, 1
    return "RUNNING "+summary, 2

if __name__ == "__main__":
    directory = Path(sys.argv[1])
    codes = []
    for mode in ("monolith","multi"):
        message, code = status(directory/(mode+".log"))
        print(mode,message)
        codes.append(code)
    sys.exit(1 if 1 in codes else max(codes))
