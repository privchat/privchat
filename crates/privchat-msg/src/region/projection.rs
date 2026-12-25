use super::*;
use privchat::regional::Image;
use sqlx::PgPool;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::task::JoinSet;

#[derive(Debug)]
struct FenceLost(&'static str);
impl std::fmt::Display for FenceLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for FenceLost {}

#[derive(Default)]
pub(super) struct Stats {
    failures: AtomicU64,
    deadlines: AtomicU64,
    consecutive: AtomicU64,
}

impl Stats {
    pub(super) fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.failures.load(Ordering::Relaxed),
            self.deadlines.load(Ordering::Relaxed),
            self.consecutive.load(Ordering::Relaxed),
        )
    }
}

pub(super) struct Workers(JoinSet<usize>);

impl Workers {
    // The Raft loop keeps every applied-index sender alive for the
    // coordinator's lifetime. Even a clean worker return is unexpected.
    pub(super) async fn stopped(&mut self) -> anyhow::Error {
        match self.0.join_next().await {
            Some(Ok(group)) => anyhow::anyhow!("projector stopped for group={group}"),
            Some(Err(error)) => anyhow::anyhow!("projector task failed: {error}"),
            None => anyhow::anyhow!("no projection workers"),
        }
    }
}

struct Batch {
    entries: Vec<(Vec<u8>, Image)>,
    last_term: i64,
}

// A worker owns exactly one PostgreSQL slot and serializes its transactions.
// Keep both possible outcomes of the last COMMIT until the durable row is
// observed again. Neither a later batch nor a partial prefix is a receipt.
#[derive(Default)]
struct CommitProof {
    confirmed: (u64, i64),
    attempted: Option<(u64, i64)>,
}

impl CommitProof {
    fn check(&mut self, published: u64, durable: (u64, i64)) -> Result<()> {
        if published != self.confirmed.0 {
            let next = self
                .attempted
                .filter(|id| id.0 == published)
                .ok_or(FenceLost("unrecognized published cursor"))?;
            self.confirmed = next;
            self.attempted = None;
        }
        if durable.0 == published {
            ensure!(
                durable == self.confirmed,
                FenceLost("published log term changed")
            );
            // The previous COMMIT either succeeded and was already published,
            // or rolled back. No unacknowledged advance remains.
            self.attempted = None;
        } else {
            ensure!(
                self.attempted == Some(durable),
                FenceLost("unexpected durable log ID")
            );
        }
        Ok(())
    }
}

struct Reader {
    proof: CommitProof,
    path: PathBuf,
    slot: Arc<tokio::sync::Semaphore>,
}
impl Reader {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            slot: Arc::new(tokio::sync::Semaphore::new(1)),
            proof: CommitProof::default(),
        }
    }
    async fn read(&self, archive: Option<archive::Recovery>, from: u64, end: u64) -> Result<Batch> {
        self.run(move |path| batch(path, archive, from, end)).await
    }

    async fn run(
        &self,
        read: impl FnOnce(PathBuf) -> Result<Batch> + Send + 'static,
    ) -> Result<Batch> {
        // Cancelling the projection future cannot interrupt a blocking disk read.
        // Keep the permit in the job itself, including time queued in Tokio.
        // Do not wait for an earlier job while holding the PG cursor row lock.
        let permit = self
            .slot
            .clone()
            .try_acquire_owned()
            .context("previous projection read still running")?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            read(path)
        })
        .await?
    }
}
fn batch(path: PathBuf, archive: Option<archive::Recovery>, from: u64, end: u64) -> Result<Batch> {
    let live = if archive.is_none() {
        Some(disk::view(&path)?)
    } else {
        None
    };
    let mut result = vec![];
    let mut last_term = 0;
    let mut bytes = 0;
    for i in from + 1..=end.min(from.saturating_add(32)) {
        let data = match &archive {
            Some(stage) => stage.raw(i)?,
            None => {
                let pinned = live.as_ref().unwrap().read().unwrap().log.pin(i)?;
                pinned.read()?
            }
        };
        let e = Entry::decode(data.as_slice())?;
        ensure!(e.index == from + result.len() as u64 + 1, "projection gap");
        ensure!(e.term > 0, "missing log term");
        last_term = i64::try_from(e.term)?;
        let (_, ctx) = shard::Ticket::unpack(&e.context)?;
        result.push((
            ctx.to_vec(),
            if e.data.is_empty() || e.get_entry_type() == EntryType::EntryConfChangeV2 {
                Image::Rejected
            } else {
                serde_json::from_slice(&e.data)?
            },
        ));
        bytes += data.len();
        // The destination can depend on this transition and a later entry
        // here can depend on a move back. Never batch across that boundary.
        // A different group may need this account before applying a dependent
        // friendship or channel. Publish the prerequisite before later entries.
        if ctx.starts_with(routes::MOVE)
            || bytes >= FRAME_LIMIT
            || matches!(result.last(), Some((_, Image::Account(_))))
        {
            break;
        }
    }
    ensure!(!result.is_empty(), "missing committed suffix");
    Ok(Batch {
        entries: result,
        last_term,
    })
}

async fn project(
    reader: &mut Reader,
    pool: &PgPool,
    c: &Config,
    term: i64,
    published: u64,
    end: u64,
    recovery: Option<&archive::Recovery>,
    single: bool,
) -> Result<u64> {
    use sqlx::Connection;
    let deadline = Duration::from_secs(c.pressure.projection_timeout_seconds);
    let expires = tokio::time::Instant::now() + deadline;
    let mut connection = tokio::time::timeout_at(expires, pool.acquire())
        .await
        .map_err(|elapsed| {
            anyhow::Error::new(elapsed)
                .context("projection deadline exceeded acquiring PostgreSQL connection")
        })??;
    // A canceled COMMIT has an unknown outcome. Never return this socket
    // to the pool or publish 'next' until a new transaction checks the cursor.
    let apply = async {
        let mut tx = connection.begin().await?;
        // Bound backend lock and statement waits too, even if the client
        // disappears. Preserve any tighter timeout configured by the DBA.
        sqlx::query("SELECT set_config('statement_timeout',
            LEAST(NULLIF((EXTRACT(EPOCH FROM current_setting('statement_timeout')::interval)*1000)::int,0), $1)::text, true)")
            .bind(deadline.as_millis() as i32).execute(&mut *tx).await?;
        let (from, log_term): (i64, i64) = sqlx::query_as(
            "SELECT persisted, persisted_term FROM privchat_raft_cursor
            WHERE slot=$3 AND identity=$1 AND term=$2 FOR UPDATE",
        )
        .bind(c.identity())
        .bind(term)
        .bind((c.group + 1) as i16)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(FenceLost(
            "projection identity or term no longer owns cursor",
        ))?;
        let from = u64::try_from(from).map_err(|_| FenceLost("invalid projection cursor"))?;
        ensure!(from <= end, FenceLost("cursor ahead of local application"));
        ensure!(from >= published, FenceLost("projection cursor regressed"));
        reader.proof.check(published, (from, log_term))?;
        // COMMIT may have reached PostgreSQL even if its response never reached us.
        // Publish that durable prefix independently of the next batch: its first
        // dependency may itself be waiting for this group's published progress.
        if from > published || from == end {
            tx.rollback().await?;
            return Ok(from);
        }
        let end = if single { from + 1 } else { end };
        let (archive, end) = match recovery {
            Some(stage) if from < stage.floor => (Some(stage.clone()), end.min(stage.floor)),
            _ => (None, end),
        };
        let Batch { entries, last_term } = reader.read(archive, from, end).await?;
        let next = from + entries.len() as u64;
        for (offset, (ctx, e)) in entries.into_iter().enumerate() {
            routes::apply(&mut tx, c, from + offset as u64 + 1, &ctx, &e).await?;
            e.record_retired_ids(&mut tx, (c.group + 1) as i16).await?;
            e.persist(&mut tx).await?;
        }
        let n = sqlx::query(
            "UPDATE privchat_raft_cursor SET persisted=$1,persisted_term=$5
             WHERE slot=$4 AND term=$2 AND persisted=$3",
        )
        .bind(next as i64)
        .bind(term)
        .bind(from as i64)
        .bind((c.group + 1) as i16)
        .bind(last_term)
        .execute(&mut *tx)
        .await?;
        ensure!(n.rows_affected() == 1, FenceLost("stale PG writer"));
        // Set before the first poll of COMMIT, including the timeout path.
        reader.proof.attempted = Some((next, last_term));
        tx.commit().await?;
        Ok(next)
    };
    match tokio::time::timeout_at(expires, apply).await {
        Ok(value) => value,
        Err(elapsed) => {
            drop(connection.detach());
            Err(anyhow::Error::new(elapsed).context(format!(
                "projection deadline exceeded after {}s, rechecking durable cursor",
                deadline.as_secs()
            )))
        }
    }
}

/// Reconcile live and deleted IDs after the quorum prefix is durable.
pub(super) async fn repair_sequences(pool: &PgPool, term: u64) -> Result<()> {
    let mut tx = pool.begin().await?;
    // Serialize repairs with coordinator handoff. A stale repair must
    // never reset a sequence after the next coordinator admits requests.
    sqlx::query("SELECT slot FROM public.privchat_raft_cursor WHERE slot=1 AND term=$1 FOR UPDATE")
        .bind(i64::try_from(term)?)
        .fetch_one(&mut *tx)
        .await?;
    // SQL identifiers come exclusively from this static list. Never use
    // names from a journal entry or a peer.
    for (sequence, live, retired) in [
        (
            "privchat_commit_log_id_seq",
            "SELECT max(id) FROM privchat_commit_log",
            None,
        ),
        (
            "privchat_channel_read_cursor_sync_version_seq",
            "SELECT max(sync_version) FROM privchat_channel_read_cursor",
            None,
        ),
        (
            "privchat_channels_channel_id_seq",
            "SELECT max(channel_id) FROM privchat_channels",
            Some("channel_id"),
        ),
        (
            "privchat_login_logs_log_id_seq",
            "SELECT max(log_id) FROM privchat_login_logs",
            None,
        ),
        (
            "privchat_user_devices_id_seq",
            "SELECT max(id) FROM privchat_user_devices",
            Some("device_id"),
        ),
        (
            "privchat_users_user_id_seq",
            "SELECT max(user_id) FROM privchat_users",
            None,
        ),
        (
            "privchat_user_entity_sync_version_seq",
            "SELECT max(sync_version) FROM privchat_users",
            None,
        ),
        (
            "privchat_friend_sync_version_seq",
            "SELECT max(sync_version) FROM privchat_friendships",
            None,
        ),
        (
            "privchat_group_sync_version_seq",
            "SELECT max(sync_version) FROM privchat_groups",
            Some("group_version"),
        ),
        (
            "privchat_group_member_sync_version_seq",
            "SELECT max(sync_version) FROM privchat_group_members",
            Some("member_version"),
        ),
        (
            "privchat_channel_entity_sync_version_seq",
            "SELECT greatest((SELECT max(sync_version) FROM privchat_channels),
                          (SELECT max(sync_version) FROM privchat_user_channels))",
            Some("entity_version"),
        ),
    ] {
        let floor = match retired {
            Some(column) => format!("SELECT max({column}) FROM public.privchat_raft_retired"),
            None => "NULL::bigint".to_owned(),
        };
        let statement = format!(
            "SELECT setval('{sequence}',high,true)
             FROM (SELECT greatest(({live}),({floor})) AS high) AS limits, {sequence}
             WHERE high >= last_value"
        );
        sqlx::query(&statement).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

type Projector = (
    Config,
    u64,
    watch::Receiver<u64>,
    watch::Sender<u64>,
    u64,
    Arc<Stats>,
);

// The first leader has already applied election no-ops and group bindings.
// Any other applied entry requires the original PostgreSQL baseline. The
// journal alone cannot reconstruct business rows outside the Raft image.
fn verify_initial_prefix(path: PathBuf, group: usize, end: u64) -> Result<()> {
    let view = disk::view(&path)?;
    let mut seen = 0;
    for idx in 1..=end {
        let entry = view.read().unwrap().log.entry(idx)?;
        ensure!(
            idx == seen + 1 && entry.index == idx,
            "incomplete bootstrap prefix"
        );
        let binding = group != 0
            && entry
                .context
                .strip_prefix(shard::BIND)
                .and_then(|bytes| shard::decode(bytes).ok())
                .is_some_and(|(term, id)| term > 0 && id > 0);
        ensure!(
            entry.entry_type == EntryType::EntryNormal as i32
                && entry.data.is_empty()
                && (entry.context.is_empty() || binding),
            "missing PostgreSQL baseline for existing Raft history in group {group}"
        );
        seen = idx;
    }
    ensure!(seen == end, "incomplete bootstrap prefix");
    Ok(())
}

// The cursor term fences a PG writer, not a Raft entry. Validate the
// log ID separately before accepting an existing database prefix.
fn log_term(path: PathBuf, index: u64, floor: u64) -> Result<i64> {
    let handle = disk::view(&path)?;
    let view = handle.read().unwrap();
    ensure!(view.log.floor() == floor, "checkpoint position changed");
    let term = view.log.term(index)?;
    ensure!(term > 0, "missing log term at persisted index");
    Ok(i64::try_from(term)?)
}

// Fence every group in one transaction before allowing any replay.
pub(super) async fn start(projects: Vec<Projector>, url: &str) -> Result<(PgPool, Workers)> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(projects.len() as u32 + 1)
        .connect(url)
        .await?;
    let mut tx = pool.begin().await?;
    let existing: bool =
        sqlx::query_scalar("SELECT to_regclass('public.privchat_raft_cursor') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?;
    if !existing {
        for (config, _, applied, _, floor, _) in &projects {
            ensure!(
                *floor == 0,
                "missing PostgreSQL baseline for compacted Raft history"
            );
            let end = *applied.borrow();
            if end > 0 {
                let path = config.path();
                let group = config.group;
                tokio::task::spawn_blocking(move || verify_initial_prefix(path, group, end))
                    .await??;
            }
        }
        let orphaned: bool = sqlx::query_scalar(
            "SELECT to_regclass('public.privchat_raft_routes') IS NOT NULL
            OR to_regclass('public.privchat_raft_retired') IS NOT NULL",
        )
        .fetch_one(&mut *tx)
        .await?;
        ensure!(
            !orphaned,
            "missing PostgreSQL cursor table with existing Raft metadata"
        );
    }
    sqlx::query("CREATE TABLE IF NOT EXISTS public.privchat_raft_cursor(slot smallint PRIMARY KEY CHECK(slot BETWEEN 1 AND 16),identity text NOT NULL,term bigint NOT NULL,persisted bigint NOT NULL CHECK(persisted>=0))").execute(&mut *tx).await?;
    let initialized: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_attribute
         WHERE attrelid='public.privchat_raft_cursor'::regclass
         AND attname='retired_format' AND NOT attisdropped)",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !initialized {
        sqlx::query(
            "ALTER TABLE public.privchat_raft_cursor ADD COLUMN retired_format
                 smallint NOT NULL DEFAULT 1 CHECK(retired_format=1)",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE TABLE public.privchat_raft_retired(
                 slot smallint PRIMARY KEY REFERENCES public.privchat_raft_cursor(slot),
                 channel_id bigint NOT NULL, group_version bigint NOT NULL,
                 member_version bigint NOT NULL, entity_version bigint NOT NULL,
                 device_id bigint NOT NULL)",
        )
        .execute(&mut *tx)
        .await?;
    }
    let has_log_term:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_attribute
        WHERE attrelid='public.privchat_raft_cursor'::regclass AND attname='persisted_term' AND NOT attisdropped)")
        .fetch_one(&mut *tx).await?;
    if !has_log_term {
        sqlx::query("ALTER TABLE public.privchat_raft_cursor ADD COLUMN persisted_term bigint NOT NULL DEFAULT 0 CHECK(persisted_term>=0)")
            .execute(&mut *tx).await?;
    }
    let slots: Vec<i16> =
        sqlx::query_scalar("SELECT slot FROM public.privchat_raft_cursor ORDER BY slot FOR UPDATE")
            .fetch_all(&mut *tx)
            .await?;
    ensure!(
        if existing {
            slots.iter().copied().eq(1..=projects.len() as i16)
        } else {
            slots.is_empty()
        },
        "incomplete PostgreSQL cursor set"
    );
    routes::init(&mut tx, projects.len()).await?;
    // Pre-upgrade slots used each group's term. Keep that column monotonic
    // and fence all projectors against the group-zero term in slot 1.
    let mut ready = Vec::new();
    for (c, term, rx, persisted, floor, stats) in projects {
        let term = i64::try_from(term)?;
        let applied = i64::try_from(*rx.borrow())?;
        let row:Option<(i64,i64,i64)>=sqlx::query_as("INSERT INTO privchat_raft_cursor AS c (slot,identity,term,persisted) VALUES($4,$1,$2,0)
    ON CONFLICT(slot) DO UPDATE SET term=GREATEST(c.term+1,excluded.term) WHERE c.identity=excluded.identity AND (c.slot<>1 OR c.term<excluded.term) AND c.persisted<=$3 RETURNING persisted,term,persisted_term")
        .bind(c.identity()).bind(term).bind(applied).bind((c.group+1) as i16).fetch_optional(&mut *tx).await.with_context(||format!("binding PostgreSQL cursor at group={}",c.group))?;
        let Some((pos, term, saved_term)) = row else {
            // The rejected conflict row remains locked until rollback.
            let (matches, previous, persisted): (bool,i64,i64) = sqlx::query_as(
                "SELECT identity=$1, term, persisted FROM public.privchat_raft_cursor WHERE slot=$2"
            ).bind(c.identity()).bind((c.group+1) as i16).fetch_one(&mut *tx).await?;
            ensure!(
                matches,
                "PostgreSQL cursor identity mismatch at group={}",
                c.group
            );
            ensure!(
                c.group != 0 || previous < term,
                "stale PostgreSQL projector term at group=0 stored={previous} requested={term}"
            );
            ensure!(persisted <= applied,"PostgreSQL cursor ahead of local application at group={} persisted={persisted} applied={applied}", c.group);
            anyhow::bail!("PostgreSQL cursor conflict at group={}", c.group);
        };
        let recovery = if (pos as u64) < floor {
            ensure!(
                pos > 0 && std::env::var("PRIVCHAT_RAFT_RECOVER_ARCHIVE").as_deref() == Ok("1"),
                "PostgreSQL is behind compacted prefix"
            );
            let cfg = c.clone();
            Some(
                tokio::task::spawn_blocking(move || archive::recover(cfg, pos as u64 - 1, floor))
                    .await??,
            )
        } else {
            None
        };
        let expected = if pos == 0 {
            0
        } else {
            let stage = recovery.clone();
            let path = c.path();
            tokio::task::spawn_blocking(move || match stage {
                None => log_term(path, pos as u64, floor),
                Some(stage) => {
                    let entry = Entry::decode(stage.raw(pos as u64)?.as_slice())?;
                    ensure!(
                        entry.index == pos as u64 && entry.term > 0,
                        "invalid archived log ID"
                    );
                    Ok(i64::try_from(entry.term)?)
                }
            })
            .await??
        };
        if has_log_term {
            ensure!(
                saved_term == expected,
                "PostgreSQL log term mismatch at group={} index={pos}",
                c.group
            );
        } else if expected > 0 {
            sqlx::query("UPDATE public.privchat_raft_cursor SET persisted_term=$1 WHERE slot=$2")
                .bind(expected)
                .bind((c.group + 1) as i16)
                .execute(&mut *tx)
                .await?;
        }
        ready.push((c, term, rx, persisted, pos, expected, recovery, stats));
    }
    if !initialized {
        sqlx::query(
            "INSERT INTO public.privchat_raft_retired
             SELECT slot,0,0,0,0,0 FROM public.privchat_raft_cursor",
        )
        .execute(&mut *tx)
        .await?;
    }
    // Backups may predate range constraints or be missing the original FK.
    // A count alone cannot establish that every group has its own valid row.
    let floors: Vec<(i16, bool)> = sqlx::query_as(
        "SELECT slot, channel_id >= 0 AND group_version >= 0 AND member_version >= 0
                      AND entity_version >= 0 AND device_id >= 0
         FROM public.privchat_raft_retired ORDER BY slot FOR UPDATE",
    )
    .fetch_all(&mut *tx)
    .await?;
    ensure!(
        floors
            .iter()
            .map(|(slot, _)| *slot)
            .eq(1..=ready.len() as i16),
        "missing retired sequence floors"
    );
    ensure!(
        floors.iter().all(|(_, valid)| *valid),
        "invalid retired sequence floors"
    );
    // Install on both new and pre-upgrade tables. The cursor locks above
    // serialize competing coordinators. Avoid DDL on ordinary handoff.
    let guarded: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_constraint
            WHERE conrelid='public.privchat_raft_retired'::regclass
              AND conname='privchat_raft_retired_nonnegative'
              AND contype='c' AND convalidated)",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !guarded {
        sqlx::query(
            "ALTER TABLE public.privchat_raft_retired
                ADD CONSTRAINT privchat_raft_retired_nonnegative
                CHECK (channel_id >= 0 AND group_version >= 0 AND member_version >= 0
                       AND entity_version >= 0 AND device_id >= 0)",
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    let mut workers = JoinSet::new();
    for (c, term, rx, persisted, pos, expected, recovery, stats) in ready {
        persisted.send_replace(pos as u64);
        let db = pool.clone();
        workers.spawn(async move {
            let group = c.group;
            #[cfg(test)]
            if group == 1 && std::env::var("PRIVCHAT_PROJECTOR_FIXTURE").as_deref() == Ok("1") {
                let marker = c.dir.join("stop-projector");
                tokio::select! {
                    _=run_projector(db,c,term,rx,persisted,expected,recovery,stats)=>{},
                    _=async {
                        while std::fs::remove_file(&marker).is_err() {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }=>{},
                }
                return group;
            }
            run_projector(db, c, term, rx, persisted, expected, recovery, stats).await;
            group
        });
    }
    Ok((pool, Workers(workers)))
}

// Dephase groups after a shared outage. The first failure may be a
// transient cross-group dependency, so do not charge the full outage delay.
fn retry_delay(group: usize, prior_failures: u64) -> Duration {
    let skew = (group % 16) as u64;
    let ms = (25 + skew) << prior_failures.min(5);
    Duration::from_millis(ms.min(500 + skew))
}

async fn run_projector(
    pool: PgPool,
    c: Config,
    term: i64,
    mut rx: watch::Receiver<u64>,
    persisted: watch::Sender<u64>,
    initial_log_term: i64,
    mut recovery: Option<archive::Recovery>,
    stats: Arc<Stats>,
) {
    let mut reader = Reader::new(c.path());
    reader.proof.confirmed = (*persisted.borrow(), initial_log_term);
    let mut single = false;
    loop {
        let end = *rx.borrow_and_update();
        let published = *persisted.borrow();
        if end <= published {
            // Recheck even an idle shard. Use the normal fenced transaction:
            // when caught up it only reads the cursor and rolls back.
            match timeout(Duration::from_secs(5), rx.changed()).await {
                Ok(Err(_)) => break,
                Ok(Ok(())) => continue,
                Err(_) => {}
            }
        }
        match project(
            &mut reader,
            &pool,
            &c,
            term,
            published,
            end,
            recovery.as_ref(),
            single,
        )
        .await
        {
            Ok(next) => {
                if recovery.as_ref().is_some_and(|r| next >= r.floor) {
                    recovery = None;
                }
                if single {
                    stats.consecutive.store(0, Ordering::Relaxed);
                }
                persisted.send_replace(next);
                single = false;
            }
            Err(e) => {
                if rx.has_changed().is_err() {
                    break;
                }
                stats.failures.fetch_add(1, Ordering::Relaxed);
                let prior = stats.consecutive.fetch_add(1, Ordering::Relaxed);
                if e.is::<FenceLost>() {
                    eprintln!("projection fenced group={} term={term}: {e}", c.group);
                    return;
                }
                if e.is::<tokio::time::error::Elapsed>() {
                    stats.deadlines.fetch_add(1, Ordering::Relaxed);
                }
                // A later entry may depend on another group which needs the
                // beginning of this batch. Retry just the head, never skip it.
                eprintln!("raft projection failed: group={} published={published} end={end} single={single}: {e:#}",c.group);
                single = true;
                tokio::time::sleep(retry_delay(c.group, prior)).await;
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/common/mod.rs"]
mod scratch;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_projection_cannot_queue_more_blocking_reads() -> Result<()> {
        let reader = Arc::new(Reader::new(PathBuf::new()));
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, stalled) = std::sync::mpsc::channel();
        let worker = reader.clone();
        let task = tokio::spawn(async move {
            worker
                .run(move |_| {
                    entered.send(()).unwrap();
                    stalled.recv_timeout(Duration::from_secs(5))?;
                    anyhow::bail!("old result must be discarded")
                })
                .await
        });
        timeout(Duration::from_secs(2), started).await??;
        task.abort();
        assert!(matches!(task.await, Err(e) if e.is_cancelled()));
        for _ in 0..32 {
            let result = reader.run(|_| panic!("overlapping disk read")).await;
            assert!(matches!(result, Err(e) if e.to_string().contains("still running")));
        }
        let empty = |_| {
            Ok(Batch {
                entries: vec![],
                last_term: 42,
            })
        };
        let independent = Reader::new(PathBuf::new());
        assert_eq!(independent.run(empty).await?.last_term, 42);
        release.send(())?;
        drop(timeout(Duration::from_secs(2), reader.slot.acquire()).await??);
        assert_eq!(reader.run(empty).await?.last_term, 42);
        Ok(())
    }

    #[tokio::test]
    async fn reader_requires_contiguous_applied_prefix() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("raft.wal");
        let mut d = Disk::open(&path, "g/1", vec![1, 2, 3])?;
        let reader = Reader::new(path.clone());
        let entries: Vec<_> = (1..=3)
            .map(|index| Entry {
                term: index,
                index,
                ..Default::default()
            })
            .collect();
        d.save(
            &entries,
            Some(HardState {
                term: 3,
                vote: 1,
                commit: 3,
            }),
            &entries[..2],
            &BTreeMap::new(),
        )?;
        assert_eq!(reader.read(None, 0, 2).await?.last_term, 2);
        assert!(reader.read(None, 1, 3).await.is_err());
        d.save(&[], None, &entries[2..], &BTreeMap::new())?;
        assert_eq!(reader.read(None, 2, 3).await?.last_term, 3);
        drop(d);
        assert!(reader.read(None, 2, 3).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn projection_budget_includes_connection_startup() -> Result<()> {
        use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let opts = PgConnectOptions::new()
            .host("127.0.0.1")
            .port(listener.local_addr()?.port())
            .ssl_mode(PgSslMode::Disable)
            .username("fixture")
            .database("fixture");
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(30))
            .connect_lazy_with(opts);
        let mut c = super::super::tests::fixture();
        c.pressure.projection_timeout_seconds = 1;
        let mut reader = Reader::new(c.path());
        let stalled = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.read_u8().await.unwrap();
            socket
        };
        let (err, mut socket) = timeout(Duration::from_secs(4), async {
            tokio::join!(
                project(&mut reader, &pool, &c, 1, 0, 1, None, false),
                stalled
            )
        })
        .await?;
        let err = err.unwrap_err();
        assert!(err.is::<tokio::time::error::Elapsed>());
        assert!(err.to_string().contains("acquiring PostgreSQL"));
        let mut buf = [0; 1024];
        timeout(Duration::from_secs(1), async {
            while socket.read(&mut buf).await? != 0 {}
            std::io::Result::Ok(())
        })
        .await??;
        Ok(())
    }

    #[test]
    fn uncertain_commit_only_accepts_the_confirmed_or_attempted_log_id() -> Result<()> {
        let mut proof = CommitProof {
            confirmed: (9, 3),
            attempted: Some((14, 5)),
        };
        for wrong in [(9, 4), (11, 5), (14, 6), (15, 5)] {
            assert!(proof.check(9, wrong).unwrap_err().is::<FenceLost>());
        }
        proof.check(9, (9, 3))?;
        assert!(proof.check(9, (14, 5)).unwrap_err().is::<FenceLost>());
        proof.attempted = Some((10, 4));
        proof.check(9, (10, 4))?;
        proof.check(10, (10, 4))?;
        assert!(proof.check(10, (10, 3)).unwrap_err().is::<FenceLost>());
        assert!(proof.check(11, (11, 4)).unwrap_err().is::<FenceLost>());
        Ok(())
    }

    #[test]
    fn projector_backoff_is_bounded_and_staggered() {
        for group in 0..16 {
            let delays = [0, 1, 2, 3, 4, 5, 6, u64::MAX].map(|n| retry_delay(group, n).as_millis());
            assert!(delays.windows(2).all(|pair| pair[0] <= pair[1]));
            assert_eq!(delays[0], 25 + group as u128);
            assert_eq!(delays[5], 500 + group as u128);
            assert_eq!(delays[7], delays[5]);
        }
    }

    #[test]
    fn log_term_at_checkpoint_uses_snapshot_metadata() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("raft.wal");
        let mut disk = Disk::open(&path, "g/1", vec![1, 2, 3])?;
        let mut snapshot = Snapshot::default();
        snapshot.data = [b"g".as_slice(), &[0; 32]].concat();
        snapshot.mut_metadata().index = 88;
        snapshot.mut_metadata().term = 7;
        snapshot
            .mut_metadata()
            .mut_conf_state()
            .set_voters(vec![1, 2, 3]);
        disk.install(
            snapshot,
            HardState {
                term: 7,
                vote: 1,
                commit: 88,
            },
        )?;
        assert_eq!(log_term(path.clone(), 88, 88)?, 7);
        assert!(log_term(path, 89, 89).is_err());
        Ok(())
    }

    #[test]
    fn only_election_and_binding_entries_can_initialize_postgres() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("raft.wal");
        let mut disk = Disk::open(&path, "g/1", vec![1, 2, 3])?;
        let mut entry = Entry {
            index: 1,
            term: 1,
            ..Default::default()
        };
        let mut store = |entry: &Entry| {
            disk.save(
                std::slice::from_ref(entry),
                Some(HardState {
                    term: 1,
                    vote: 1,
                    commit: 0,
                }),
                &[],
                &BTreeMap::new(),
            )
        };
        store(&entry)?;
        verify_initial_prefix(path.clone(), 0, 1)?;
        assert!(verify_initial_prefix(path.clone(), 0, 2).is_err());
        entry.index = 2;
        entry.context = [shard::BIND, &shard::encode((1, 2))].concat();
        store(&entry)?;
        verify_initial_prefix(path.clone(), 1, 2)?;
        assert!(verify_initial_prefix(path.clone(), 0, 2).is_err());
        entry.context = Vec::new();
        entry.data = b"prior business command".to_vec();
        store(&entry)?;
        assert!(verify_initial_prefix(path.clone(), 1, 2).is_err());
        entry.data.clear();
        entry.set_entry_type(EntryType::EntryConfChangeV2);
        store(&entry)?;
        assert!(verify_initial_prefix(path, 1, 2).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn worker_failure_interrupts_supervision_while_other_groups_are_active() {
        let mut workers = Workers(JoinSet::new());
        workers.0.spawn(std::future::pending::<usize>());
        workers.0.spawn(async { panic!("test worker failure") });
        let err = timeout(Duration::from_secs(2), workers.stopped())
            .await
            .unwrap();
        assert!(err.to_string().contains("projector task failed"));
        assert_eq!(workers.0.len(), 1);
    }

    #[tokio::test]
    #[ignore = "requires a PostgreSQL fixture with createdb"]
    async fn retired_device_sequence_fences_old_term_and_rolls_back() -> Result<()> {
        let db = scratch::ScratchDatabase::create("retired").await.unwrap();
        privchat::migrate::apply_pending(&mut db.connect().await, |_| {}).await?;
        let projects = |term| {
            vec![(
                super::super::tests::fixture(),
                term,
                watch::channel(0).1,
                watch::channel(0).0,
                0,
                Default::default(),
            )]
        };
        let mut compacted = projects(7);
        compacted[0].4 = 1;
        assert!(
            matches!(start(compacted,&db.url()).await,Err(e) if e.to_string().contains("compacted Raft history"))
        );
        let (pool, mut workers) = start(projects(7), &db.url()).await?;
        // projects() deliberately dropped the applied-index sender.
        let stopped = timeout(Duration::from_secs(2), workers.stopped()).await?;
        assert!(stopped.to_string().contains("group=0"));
        let image = |id: i64| -> Result<Image> {
            Ok(serde_json::from_value(
                serde_json::json!({"Push":{"Device":{
                    "user":7,"key":"phone","previous":[id,1],"next":null
                }}}),
            )?)
        };
        let mut tx = pool.begin().await?;
        image(999)?.record_retired_ids(&mut tx, 1).await?;
        tx.rollback().await?;
        let mut tx = pool.begin().await?;
        for id in [300, 100] {
            image(id)?.record_retired_ids(&mut tx, 1).await?;
        }
        tx.commit().await?;
        assert!(repair_sequences(&pool, 6).await.is_err());
        let next = "SELECT nextval('privchat_user_devices_id_seq')";
        assert!(sqlx::query_scalar::<_, i64>(next).fetch_one(&pool).await? < 300);
        repair_sequences(&pool, 7).await?;
        assert_eq!(
            sqlx::query_scalar::<_, i64>(next).fetch_one(&pool).await?,
            301
        );
        repair_sequences(&pool, 7).await?;
        assert_eq!(
            sqlx::query_scalar::<_, i64>(next).fetch_one(&pool).await?,
            302
        );
        let invalid = sqlx::query("UPDATE public.privchat_raft_retired SET device_id=-1")
            .execute(&pool)
            .await
            .unwrap_err();
        assert_eq!(
            invalid.as_database_error().and_then(|e| e.constraint()),
            Some("privchat_raft_retired_nonnegative")
        );
        sqlx::query(
            "ALTER TABLE public.privchat_raft_retired DROP CONSTRAINT privchat_raft_retired_nonnegative",
        )
        .execute(&pool)
        .await?;
        // An older table may have no range constraints. An invalid floor must
        // not look like an empty slot and silently allow reuse after recovery.
        sqlx::query("UPDATE public.privchat_raft_retired SET device_id=-1")
            .execute(&pool)
            .await?;
        assert!(
            matches!(start(projects(8), &db.url()).await, Err(e) if e.to_string().contains("invalid retired sequence floors"))
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT term FROM public.privchat_raft_cursor WHERE slot=1"
            )
            .fetch_one(&pool)
            .await?,
            7
        );
        // Restore a valid number of rows with an orphan slot, as can happen
        // during a partial restore before FK constraints are reinstated.
        sqlx::raw_sql(
            "ALTER TABLE public.privchat_raft_retired DROP CONSTRAINT privchat_raft_retired_slot_fkey;
             UPDATE public.privchat_raft_retired SET slot=2, device_id=300",
        )
        .execute(&pool)
        .await?;
        assert!(
            matches!(start(projects(8), &db.url()).await, Err(e) if e.to_string().contains("missing retired sequence floors"))
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT term FROM public.privchat_raft_cursor WHERE slot=1"
            )
            .fetch_one(&pool)
            .await?,
            7
        );
        sqlx::query("DELETE FROM public.privchat_raft_retired")
            .execute(&pool)
            .await?;
        assert!(start(projects(8), &db.url()).await.is_err());
        // A table with no slots, or the right count but the wrong slot ID,
        // must not be repaired as a fresh cluster.
        for update in [
            "UPDATE privchat_raft_cursor SET slot=2",
            "DELETE FROM privchat_raft_cursor",
        ] {
            sqlx::query(update).execute(&pool).await?;
            assert!(
                matches!(start(projects(8),&db.url()).await,Err(e) if e.to_string().contains("incomplete PostgreSQL cursor set"))
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM privchat_raft_cursor WHERE slot=1"
                )
                .fetch_one(&pool)
                .await?,
                0
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires migrated isolated PostgreSQL"]
    async fn lost_commit_receipt_publishes_prefix_before_blocked_suffix() -> Result<()> {
        let url = std::env::var("PRIVCHAT_TEST_DATABASE_URL")?;
        // All state is connection-local. Only the table definition is shared.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        sqlx::raw_sql(
            "CREATE TEMP TABLE privchat_raft_cursor(slot smallint PRIMARY KEY,
             identity text NOT NULL, term bigint NOT NULL, persisted bigint NOT NULL, persisted_term bigint NOT NULL DEFAULT 0);
             CREATE TEMP TABLE privchat_devices
             (LIKE public.privchat_devices INCLUDING DEFAULTS INCLUDING INDEXES);
             SET statement_timeout='5s';
             CREATE TEMP TABLE writes(version bigint);
             CREATE FUNCTION pg_temp.observe_write() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                IF current_setting('statement_timeout')::interval <> interval '5 seconds' THEN
                    RAISE EXCEPTION 'lost tighter session timeout';
                END IF;
                INSERT INTO writes VALUES (NEW.session_version);
                RETURN NEW;
             END $$;
             CREATE TRIGGER observe AFTER INSERT OR UPDATE ON privchat_devices
             FOR EACH ROW EXECUTE FUNCTION pg_temp.observe_write();",
        )
        .execute(&pool)
        .await?;
        let directory = tempfile::tempdir()?;
        let mut c = super::super::tests::fixture();
        c.dir = directory.path().into();
        sqlx::query("INSERT INTO privchat_raft_cursor VALUES(1,$1,7,0)")
            .bind(c.identity())
            .execute(&pool)
            .await?;
        let mut disk = Disk::open(&c.path(), "g/1", vec![1, 2, 3])?;
        {
            for (index, version) in [(1_u64, 1_i64), (2, 0), (3, 3), (4, 4), (5, 6)] {
                let mut entry = Entry {
                    index,
                    term: 7,
                    ..Default::default()
                };
                if version != 0 {
                    let prior = (version > 1).then_some((version - 1, 0));
                    entry.data = serde_json::to_vec(&serde_json::json!({
                        "Device":{"user":77,"changes":[[prior,{
                            "device_id":"ee49a187-ae90-4b01-99b1-7b5c5a145db9",
                            "device_type":"linux","created_at":1,
                            "session_version":version,"session_state":0
                        }]]}
                    }))?
                    .into();
                }
                disk.save(
                    std::slice::from_ref(&entry),
                    Some(HardState {
                        term: 7,
                        vote: 1,
                        commit: index,
                    }),
                    std::slice::from_ref(&entry),
                    &BTreeMap::new(),
                )?;
            }
        }
        let mut reader = Reader::new(c.path());
        // Discard the successful transaction result, just as on lost delivery.
        let _ = project(&mut reader, &pool, &c, 7, 0, 2, None, false).await?;
        // A valid writer epoch alone cannot authenticate a receipt. Neither
        // a different log term nor an interior index is the COMMIT we sent.
        for (index, log_term) in [(2_i64, 8_i64), (1, 7), (3, 7)] {
            sqlx::query("UPDATE privchat_raft_cursor SET persisted=$1, persisted_term=$2")
                .bind(index)
                .bind(log_term)
                .execute(&pool)
                .await?;
            assert!(project(&mut reader, &pool, &c, 7, 0, 3, None, false)
                .await
                .unwrap_err()
                .is::<FenceLost>());
        }
        sqlx::query("UPDATE privchat_raft_cursor SET persisted=2, persisted_term=7")
            .execute(&pool)
            .await?;
        let recovered = project(&mut reader, &pool, &c, 7, 0, 3, None, false).await?;
        assert_eq!(recovered, 2);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT persisted_term FROM privchat_raft_cursor")
                .fetch_one(&pool)
                .await?,
            7
        );
        let blocked = project(&mut reader, &pool, &c, 7, recovered, 3, None, false)
            .await
            .unwrap_err();
        assert!(blocked
            .to_string()
            .contains("device session dependency mismatch"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT persisted FROM privchat_raft_cursor")
                .fetch_one(&pool)
                .await?,
            2
        );
        sqlx::query("UPDATE privchat_devices SET session_version=2")
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE privchat_raft_cursor SET term=8")
            .execute(&pool)
            .await?;
        assert!(project(&mut reader, &pool, &c, 7, 2, 3, None, false)
            .await
            .unwrap_err()
            .is::<FenceLost>());
        for end in [2, 3] {
            let (_applied, rx) = watch::channel(end);
            let (published, cursor) = watch::channel(2);
            let stats = Arc::new(Stats::default());
            timeout(
                Duration::from_secs(9),
                run_projector(
                    pool.clone(),
                    c.clone(),
                    7,
                    rx,
                    published,
                    7,
                    None,
                    stats.clone(),
                ),
            )
            .await?;
            assert_eq!(*cursor.borrow(), 2);
            assert_eq!(stats.snapshot(), (1, 0, 1));
        }
        assert!(project(&mut reader, &pool, &c, 8, 3, 3, None, false)
            .await
            .unwrap_err()
            .to_string()
            .contains("regressed"));
        assert_eq!(
            project(&mut reader, &pool, &c, 8, 2, 3, None, false).await?,
            3
        );
        assert_eq!(
            project(&mut reader, &pool, &c, 8, 2, 3, None, false).await?,
            3
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM writes ORDER BY version")
                .fetch_all(&pool)
                .await?,
            [1, 2, 3]
        );
        // The fifth entry lacks its prerequisite. The live worker should
        // commit index 4 alone, then resume batching when the dependency arrives.
        let (applied, rx) = watch::channel(5);
        let (published, mut cursor) = watch::channel(3);
        let stats = Arc::new(Stats::default());
        let worker = tokio::spawn(run_projector(
            pool.clone(),
            c,
            8,
            rx,
            published,
            7,
            None,
            stats.clone(),
        ));
        timeout(Duration::from_secs(10), cursor.wait_for(|n| *n == 4)).await??;
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT session_version FROM privchat_devices")
                .fetch_one(&pool)
                .await?,
            4
        );
        sqlx::query("UPDATE privchat_devices SET session_version=5")
            .execute(&pool)
            .await?;
        timeout(Duration::from_secs(10), cursor.wait_for(|n| *n == 5)).await??;
        let (failures, deadlines, streak) = stats.snapshot();
        assert!(failures >= 1);
        assert_eq!((deadlines, streak), (0, 0));
        drop(applied);
        timeout(Duration::from_secs(5), worker).await??;
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM writes ORDER BY version")
                .fetch_all(&pool)
                .await?,
            [1, 2, 3, 4, 5, 6]
        );
        Ok(())
    }
}
