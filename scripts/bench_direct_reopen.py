"""Compare PostgreSQL statements only, using temporary tables on a local test socket.

Set PGHOST, PGUSER and PGDATABASE for a disposable PostgreSQL fixture.
Run from the repository root. No SDK, network, Raft or transaction timing.
"""
import os
from pathlib import Path
import re
import statistics
import subprocess


def statement(path, prefix):
    text = Path(path).read_text()
    if text.count('"' + prefix) != 1:
        raise ValueError(f"expected one {prefix!r} statement in {path}")
    return prefix + text.split('"' + prefix, 1)[1].split('"', 1)[0]


def commands(user):
    pair = f"{user},{user + 100000}"
    return (f"EXECUTE old_plan({pair});\nEXECUTE projected({user},{pair});\n"
            f"EXECUTE indexed_plan({pair});\nEXECUTE projected({user},{pair});\n"
            f"EXECUTE reopen({pair});\n")


def main():
    if not os.environ.get("PGHOST", "").startswith("/") or os.environ.get("PGHOSTADDR"):
        raise ValueError("use an isolated local PostgreSQL socket")
    channel = "crates/privchat-logic/src/channel.rs"
    plan = statement(channel, "SELECT c.channel_id,\n              CASE")
    predicate = " AND c.direct_user1_id IS NOT NULL AND c.direct_user2_id IS NOT NULL"
    if plan.count(predicate) != 1:
        raise ValueError("check the partial index predicate")
    old = plan.replace(predicate, "")
    projected = statement(channel, "SELECT channel_id,direct_user1_id,direct_user2_id,last_message_id")
    reopen = statement("crates/privchat-logic/src/channel/ready_direct.rs", "SELECT /* ready direct */")
    sql = f"""BEGIN;
SET LOCAL search_path TO pg_temp,pg_catalog;
CREATE TEMP SEQUENCE privchat_channel_entity_sync_version_seq;
CREATE TEMP TABLE privchat_channels(
    channel_id bigint PRIMARY KEY,channel_type smallint,direct_user1_id bigint,direct_user2_id bigint,
    last_message_id bigint,last_message_at bigint,message_count bigint,created_at bigint,
    updated_at bigint,sync_version bigint);
CREATE TEMP TABLE privchat_user_channels(channel_id bigint,user_id bigint,PRIMARY KEY(channel_id,user_id));
INSERT INTO privchat_channels SELECT i,0,i+100000,i,123,124,10,12,14,15 FROM generate_series(1,100000)i;
INSERT INTO privchat_user_channels SELECT channel_id,direct_user1_id FROM privchat_channels;
INSERT INTO privchat_user_channels SELECT channel_id,direct_user2_id FROM privchat_channels;
CREATE UNIQUE INDEX ON privchat_channels(least(direct_user1_id,direct_user2_id),greatest(direct_user1_id,direct_user2_id))
    WHERE channel_type=0 AND direct_user1_id IS NOT NULL AND direct_user2_id IS NOT NULL;
ANALYZE privchat_channels;
ANALYZE privchat_user_channels;
PREPARE old_plan(bigint,bigint) AS {old};
PREPARE indexed_plan(bigint,bigint) AS {plan};
PREPARE projected(bigint,bigint,bigint) AS {projected};
PREPARE reopen(bigint,bigint) AS {reopen};
"""
    sql += commands(72) * 6
    for name in ("old_plan", "indexed_plan", "reopen"):
        sql += f"EXPLAIN (COSTS OFF) EXECUTE {name}(72,100072);\n"
    sql += "\\timing on\n" + "".join(commands(i * 881) for i in range(1, 102))
    sql += "\\timing off\nROLLBACK;\n"
    output = subprocess.check_output(
        ["psql", "-qAtX", "-v", "ON_ERROR_STOP=1"], input=sql, text=True,
        env=dict(os.environ, LC_ALL="C"))
    for line in output.splitlines():
        if "Scan" in line and "privchat_channels" in line:
            print(line.strip())
    times = [float(n) for n in re.findall(r"Time: ([0-9.]+) ms", output)]
    rows = [line for line in output.splitlines() if "|" in line]
    if (len(times) != 505 or len(rows) != 535 or rows[0::5] != rows[2::5]
            or not rows[1::5] == rows[3::5] == rows[4::5]):
        raise ValueError("unexpected timing count or inconsistent query results")
    for index, name in [(0, "old pair"), (2, "indexed pair"), (4, "single query")]:
        samples = times[4::5] if index == 4 else [
            x + y for x, y in zip(times[index::5], times[index + 1::5])]
        print(f"{name} median of 101: {statistics.median(samples):.3f} ms")


if __name__ == "__main__":
    main()
