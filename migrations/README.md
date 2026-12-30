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
