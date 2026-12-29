# Local capacity audit transport

The routed soak for phase3-20261228192055 stopped after 668 completed
rounds. The next batch failed while psql was opening a TCP connection
to the local fixture. The OS reported "Can't assign requested address".
All five application processes were still running at the failure sample.
This is a failed soak. The diagnostic alone cannot establish port exhaustion
or exclude additional application failures.

For local capacity runs, the driver now sends the per-batch message checks,
projection cursor checks and final voter verification through the fixture's
private PostgreSQL Unix socket. A preflight query checks the port and
requires a null inet_client_addr(). The server still uses its original
TCP database URL. No audit was removed, sampled or retried.

A short regression with the same pinned Release binaries, two Gates,
three voters and two groups ran with the following arguments.

```sh
python3 scripts/gate_msg_e2e.py multi --raft-release --raft-groups 2 \
  --capacity group --group-rounds 2 --routed-ingress
```

The driver checked 200 submitted messages, 1,600 receiver rows and equal
voter prefixes through [58, 232]. These results check the audit path only.
A new uninterrupted 24-hour run must pass separately.

## PostgreSQL startup on macOS

On a host with 32 System V shared memory identifiers, a local primary
could start while its standby failed at shmget. This happened before
the fault injection. Those runs failed and must be repeated.

The SDK fixture now checks the host limit and live segment count before
allocating ports. It waits up to 15 minutes for one free identifier, or
two for promotion and lost-commit-receipt tests. A per-user file lock
serializes startup among cooperating fixtures sharing a temporary directory.
It releases after the last PostgreSQL listener starts. The database outage
case retains the lock through teardown so another fixture cannot consume
its restart slot. Unrelated processes may still allocate segments.
A timeout, probe failure or failed PostgreSQL launch fails the run.
No database failure is retried or converted into a successful assertion.
