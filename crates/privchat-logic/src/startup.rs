//! Fence all projection slots before Msg publishes any recovered progress.
//! Failure or cancellation drops the transaction, including any schema upgrade.
use anyhow::{ensure, Context, Result};
use sqlx::{PgPool, Postgres, Transaction};
use std::future::Future;

pub const HAS_RAFT_METADATA: &str =
    "SELECT to_regclass('public.privchat_raft_cursor') IS NOT NULL
        OR to_regclass('public.privchat_raft_routes') IS NOT NULL
        OR to_regclass('public.privchat_raft_retired') IS NOT NULL
        OR to_regclass('public.privchat_raft_projector') IS NOT NULL";

pub struct ProjectionStartup {
    pool: PgPool,
    pub(crate) tx: Transaction<'static, Postgres>,
    groups: usize,
    next_group: usize,
    coordinator_term: Option<i64>,
    initialized: bool,
    has_log_term: bool,
}

impl ProjectionStartup {
    pub async fn begin(
        url: &str,
        groups: usize,
        verify_empty: impl Future<Output = Result<()>>,
    ) -> Result<Self> {
        ensure!((1..=16).contains(&groups), "invalid projection group count");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(groups as u32 + 1)
            .connect(url)
            .await?;
        Self::begin_pool(pool, groups, verify_empty).await
    }

    pub(crate) async fn begin_pool(
        pool: PgPool,
        groups: usize,
        verify_empty: impl Future<Output = Result<()>>,
    ) -> Result<Self> {
        ensure!((1..=16).contains(&groups), "invalid projection group count");
        let mut tx = pool.begin().await?;
        let existing: bool =
            sqlx::query_scalar("SELECT to_regclass('public.privchat_raft_cursor') IS NOT NULL")
                .fetch_one(&mut *tx)
                .await?;
        if !existing {
            verify_empty.await?;
            let orphaned: bool = sqlx::query_scalar(
                "SELECT to_regclass('public.privchat_raft_routes') IS NOT NULL
            OR to_regclass('public.privchat_raft_retired') IS NOT NULL OR to_regclass('public.privchat_raft_projector') IS NOT NULL",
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
        let slots: Vec<i16> = sqlx::query_scalar(
            "SELECT slot FROM public.privchat_raft_cursor ORDER BY slot FOR UPDATE",
        )
        .fetch_all(&mut *tx)
        .await?;
        ensure!(
            if existing {
                slots.iter().copied().eq(1..=groups as i16)
            } else {
                slots.is_empty()
            },
            "incomplete PostgreSQL cursor set"
        );
        crate::route_projection::init(&mut tx, groups).await?;

        Ok(Self {
            pool,
            tx,
            groups,
            next_group: 0,
            coordinator_term: None,
            initialized,
            has_log_term,
        })
    }

    // Consuming self prevents callers from committing after failed WAL validation.
    pub async fn bind<T, F>(
        mut self,
        group: usize,
        identity: String,
        term: i64,
        applied: i64,
        verify: impl FnOnce(i64) -> F,
    ) -> Result<(Self, i64, T)>
    where
        F: Future<Output = Result<(i64, T)>>,
    {
        ensure!(
            group == self.next_group && group < self.groups,
            "unexpected projection group"
        );
        ensure!(term > 0 && applied >= 0, "invalid projection position");
        ensure!(
            *self.coordinator_term.get_or_insert(term) == term,
            "mixed coordinator terms"
        );
        let tx = &mut self.tx;
        // Preserve per-slot monotonic terms from pre-upgrade projectors.
        let row: Option<(i64, i64, i64)> = sqlx::query_as(
            "INSERT INTO public.privchat_raft_cursor AS c (slot,identity,term,persisted)
             VALUES($4,$1,$2,0)
             ON CONFLICT(slot) DO UPDATE SET term=GREATEST(c.term+1,excluded.term)
             WHERE c.identity=excluded.identity AND (c.slot<>1 OR c.term<excluded.term)
                   AND c.persisted<=$3 RETURNING persisted,term,persisted_term",
        )
        .bind(&identity)
        .bind(term)
        .bind(applied)
        .bind((group + 1) as i16)
        .fetch_optional(&mut **tx)
        .await
        .with_context(|| format!("binding PostgreSQL cursor at group={group}"))?;
        let Some((pos, term, saved_term)) = row else {
            // The rejected conflict row remains locked until rollback.
            let (matches, previous, persisted): (bool,i64,i64) = sqlx::query_as(
                "SELECT identity=$1, term, persisted FROM public.privchat_raft_cursor WHERE slot=$2"
            ).bind(&identity).bind((group+1) as i16).fetch_one(&mut **tx).await?;
            ensure!(
                matches,
                "PostgreSQL cursor identity mismatch at group={}",
                group
            );
            ensure!(
                group != 0 || previous < term,
                "stale PostgreSQL projector term at group=0 stored={previous} requested={term}"
            );
            ensure!(persisted <= applied,"PostgreSQL cursor ahead of local application at group={} persisted={persisted} applied={applied}", group);
            anyhow::bail!("PostgreSQL cursor conflict at group={}", group);
        };

        let (expected, verified) = verify(pos).await?;
        ensure!(
            (pos == 0 && expected == 0) || (pos > 0 && expected > 0),
            "invalid projection log ID"
        );
        if self.has_log_term {
            ensure!(
                saved_term == expected,
                "PostgreSQL log term mismatch at group={} index={pos}",
                group
            );
        } else if expected > 0 {
            sqlx::query("UPDATE public.privchat_raft_cursor SET persisted_term=$1 WHERE slot=$2")
                .bind(expected)
                .bind((group + 1) as i16)
                .execute(&mut **tx)
                .await?;
        }

        self.next_group += 1;
        Ok((self, term, verified))
    }

    pub async fn commit(self) -> Result<PgPool> {
        ensure!(
            self.next_group == self.groups,
            "incomplete projection binding"
        );
        let Self {
            mut tx,
            pool,
            initialized,
            groups,
            ..
        } = self;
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
            floors.iter().map(|(slot, _)| *slot).eq(1..=groups as i16),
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

        Ok(pool)
    }
}

impl privchat_internal::ports::ProjectionBootstrap for ProjectionStartup {
    type Source = crate::database::ProjectionSource;
    type Store = crate::batch::ProjectionStore;

    async fn open(
        source: &Self::Source,
        groups: usize,
        verify_empty: impl Future<Output = Result<()>> + Send,
    ) -> Result<Self> {
        ensure!((1..=16).contains(&groups), "invalid projection group count");
        Self::begin_pool(source.connect(groups).await?, groups, verify_empty).await
    }

    async fn fence<T: Send, F>(
        self,
        group: usize,
        identity: String,
        term: i64,
        applied: i64,
        verify: impl FnOnce(i64) -> F + Send,
    ) -> Result<(Self, i64, T)>
    where
        F: Future<Output = Result<(i64, T)>> + Send,
    {
        self.bind(group, identity, term, applied, verify).await
    }

    async fn finish(self) -> Result<Self::Store> {
        self.commit().await.map(Into::into)
    }
}

impl privchat_internal::ports::EmbeddedProjection for crate::database::ProjectionSource {
    type Image = crate::image::Image;
    type Store = crate::batch::ProjectionStore;
    type Startup = ProjectionStartup;
}
