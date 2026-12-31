# 1.0.0-beta Database Baseline

- `001_baseline.sql`: final schema, constraints, indexes, partitions and triggers.
- `002_data.sql`: initial sequence state; no sample users or runtime configuration secrets.
- `baseline.json`: baseline checksums and superseded pre-beta migration provenance.
- `000_drop_all_tables.sql`: manual development reset only; excluded from embedded migrations.

Rebuild the binary and execute `privchat migrate` against a **fresh database**.
The production runner owns locking, transactions, checksums and the migration
ledger. The shell helpers delegate to that runner. Do not apply these files
manually to an existing installation, erase only the ledger or bypass checksum
errors. Resetting a disposable test database is an explicit operator action,
not part of normal startup or this source change.

The previous pre-beta history has been intentionally rebased once. After beta
publication these two files are immutable; new changes start at `003`.
Application modules have their own schema/data pair and module migration ledger;
do not mix their SQL into this server's database migrations.

## Login reminder upgrade rehearsal

Migration 017 changes the volatility of `public.now_millis()` to STABLE
and adds the pending reminder queue. The migration role needs ownership
of the function. Existing login audits must not trigger new reminders.
Run the following against a fresh disposable PostgreSQL database with
`PRIVCHAT_TEST_UPGRADE_URL` set to its connection URL.

```sh
cargo test -p privchat-logic --test login_upgrade -- --ignored
```

The test interrupts 017 after SQL execution and before ledger insertion.
It reconnects, verifies that the schema and ledger both remained at 016,
inserts a legacy login, retries pending migrations and checks a second run
applies nothing. It leaves the fixture in that database. Use a new database
for each rehearsal.

For a split deployment, run the **new** `privchat-logic migrate` with
`DATABASE_URL` set to the deployment database before starting new writers.
The migration count printed by an older build bootstrap binary only describes
its own embedded SQL. Confirm the deployment ledger includes
`017_login_notice` before enabling queued reminders.

## Database identity for Logic pools

Apply migration 018 with the new binary before upgrading the monolith, Msg or Logic. Migrate the
application database and any separate directory database. For physical
replicas, apply it on the primary and wait for replay before promotion.
A fresh database receives one random UUID. Preserve that row in backups
and restores. Never change it to force a connection to pass validation.

Migration 018 grants PUBLIC column-level SELECT on the non-secret
`public.privchat_database_identity.database_id` field. It grants no write
privileges. If your deployment revokes PUBLIC access, explicitly grant this
column to all application, projection and Logic database roles. Keep the migration role separate from
runtime roles and exclude this table from broad application write grants.

Check the identity on each endpoint with
`SELECT database_id FROM public.privchat_database_identity`. Missing
migration, an empty table, missing column access, or an unexpected identity
prevents a new application or Logic connection. Correct the endpoint or permissions and
retry. No schema rollback is needed to run a previous binary.

The application pool and embedded Raft projection pool check the writable
primary and pin the same identity on every physical connection, including
when statement timeouts are disabled. In single-writer mode the lock session
also holds a random advisory lock. Both locks must be visible on the same
backend in the current database. This rejects an independently writable
clone even if its identity was copied. Use direct PostgreSQL connections or
session pooling. A transaction pool cannot preserve session advisory locks.

These checks run when a physical connection opens. Existing connections
still depend on the writer monitor and transaction fences. After failover
restart the writer to acquire a new session. An old pool cannot reconnect
using a successor's lock. Redis multi mode has no single-writer witness.

## Call effect leases

Migration 019 adds two nullable UUID columns to `privchat_call_effects`.
Existing pending rows need no backfill. Run the standard migrator before
enabling remote effects. The Logic worker role needs the permissions in
`CALL_EFFECT_GRANTS` in `scripts/directory_fixture.py`. Stop new claims and
wait for in-flight work to finish or leases to expire before reverting to
embedded dispatch. Retain the columns on rollback. Do not clear deadlines
to accelerate recovery.
