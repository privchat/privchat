//! Single-region directory. One transaction per change, never per message.
use anyhow::{ensure, Result};
use privchat_internal::directory::{
    Change, Endpoint, Grant, Role, Token, Update, Version, MAX_NODES, TTL_MS,
};
use sqlx::{PgPool, Postgres, Transaction};
use std::net::SocketAddr;
use uuid::Uuid;

type Tx = Transaction<'static, Postgres>;

/// Construct from the authenticated principal and operator allowlist only.
/// Neither the role nor a dial address comes from a registration payload.
#[derive(Clone)]
pub struct Principal {
    pub role: Role,
    pub node: String,
    pub address: SocketAddr,
    pub capabilities: i64,
}

#[derive(Clone)]
pub struct Directory {
    pool: PgPool,
    cluster: String,
}

#[derive(sqlx::FromRow)]
struct Slot {
    generation: i64,
    boot_id: Uuid,
    request_id: Uuid,
    lease_id: Uuid,
    endpoint: String,
    capabilities: i64,
    remaining: i32,
    seq: i64,
    ready: i64,
    draining: bool,
    retired: bool,
    revision: i64,
}

pub(crate) enum Registration {
    Live(Grant),
    ExpiredProof(Token),
}

impl Slot {
    fn live(&self) -> bool {
        !self.retired && self.remaining > 0
    }
    fn token(&self, epoch: Uuid) -> Token {
        Token {
            epoch,
            generation: self.generation,
            boot: self.boot_id,
            lease: self.lease_id,
        }
    }
    fn matches(&self, who: &Principal) -> bool {
        self.endpoint == who.address.to_string() && self.capabilities == who.capabilities
    }
    fn grant(&self, epoch: Uuid) -> Grant {
        Grant {
            token: self.token(epoch),
            revision: self.revision,
            remaining_ms: self.remaining as u32,
        }
    }
}

fn valid_name(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl Directory {
    #[cfg(feature = "directory-link")]
    pub(crate) fn database(&self) -> &PgPool {
        &self.pool
    }

    pub fn cluster(&self) -> &str {
        &self.cluster
    }

    pub async fn open(pool: PgPool, cluster: String) -> Result<Self> {
        ensure!(valid_name(&cluster), "invalid cluster");
        sqlx::query("INSERT INTO public.privchat_service_directory(cluster,epoch) VALUES($1,$2) ON CONFLICT DO NOTHING")
            .bind(&cluster).bind(Uuid::new_v4()).execute(&pool).await?;
        Ok(Self { pool, cluster })
    }

    pub async fn version(&self) -> Result<Version> {
        let (epoch, revision) = sqlx::query_as(
            "SELECT epoch,revision FROM public.privchat_service_directory WHERE cluster=$1",
        )
        .bind(&self.cluster)
        .fetch_one(&self.pool)
        .await?;
        Ok(Version { epoch, revision })
    }

    async fn lock(&self, epoch: Uuid) -> Result<(Tx, i64)> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL lock_timeout = '2s'")
            .execute(&mut *tx)
            .await?;
        let revision:i64=sqlx::query_scalar("SELECT revision FROM public.privchat_service_directory WHERE cluster=$1 AND epoch=$2 FOR UPDATE")
            .bind(&self.cluster).bind(epoch).fetch_one(&mut *tx).await?;
        Ok((
            tx,
            revision
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("revision exhausted"))?,
        ))
    }

    async fn commit(&self, mut tx: Tx, revision: i64) -> Result<()> {
        let rows=sqlx::query("UPDATE public.privchat_service_directory SET revision=$2 WHERE cluster=$1 AND revision=$2-1")
            .bind(&self.cluster).bind(revision).execute(&mut *tx).await?;
        ensure!(rows.rows_affected() == 1, "directory revision changed");
        tx.commit().await?;
        Ok(())
    }

    async fn slot(&self, tx: &mut Tx, who: &Principal) -> Result<Option<Slot>> {
        Ok(sqlx::query_as("SELECT generation,boot_id,request_id,lease_id,endpoint,capabilities,
            greatest(0,least(30000,floor(extract(epoch FROM expires_at-clock_timestamp())*1000)))::int AS remaining,
            seq,ready,draining,retired,revision
            FROM public.privchat_service_slots JOIN public.privchat_service_registrations
            USING(cluster,role,node,generation) WHERE cluster=$1 AND role=$2 AND node=$3")
            .bind(&self.cluster).bind(who.role as i16).bind(&who.node).fetch_optional(&mut **tx).await?)
    }

    pub async fn register(
        &self,
        who: &Principal,
        epoch: Uuid,
        boot: Uuid,
        request: Uuid,
        previous: Option<Token>,
    ) -> Result<Grant> {
        match self
            .register_or_prove(who, epoch, boot, request, previous)
            .await?
        {
            Registration::Live(grant) => Ok(grant),
            Registration::ExpiredProof(_) => anyhow::bail!("expired registration"),
        }
    }

    pub(crate) async fn register_or_prove(
        &self,
        who: &Principal,
        epoch: Uuid,
        boot: Uuid,
        request: Uuid,
        previous: Option<Token>,
    ) -> Result<Registration> {
        ensure!(
            valid_name(&who.node)
                && who.capabilities > 0
                && who.address.port() > 0
                && !who.address.ip().is_unspecified()
                && !who.address.ip().is_multicast()
                && !boot.is_nil()
                && !request.is_nil(),
            "invalid service registration"
        );
        let (mut tx, revision) = self.lock(epoch).await?;
        let old = self.slot(&mut tx, who).await?;
        if let Some(slot) = &old {
            if slot.live() {
                ensure!(
                    slot.boot_id == boot
                        && slot.request_id == request
                        && slot.matches(who)
                        && !slot.draining,
                    "service already registered"
                );
                let grant = slot.grant(epoch);
                tx.commit().await?;
                return Ok(Registration::Live(grant));
            }
            // A lost Register response may outlive the entire TTL. Only the
            // unrenewed current slot can return a proof, never a live grant.
            if slot.seq == 0
                && !slot.retired
                && !slot.draining
                && slot.boot_id == boot
                && slot.request_id == request
                && slot.matches(who)
            {
                let token = slot.token(epoch);
                tx.commit().await?;
                return Ok(Registration::ExpiredProof(token));
            }
        }
        // The cluster lock serializes admission at the snapshot size limit.
        if old.is_none() {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM public.privchat_service_slots WHERE cluster=$1 AND role=$2",
            )
            .bind(&self.cluster)
            .bind(who.role as i16)
            .fetch_one(&mut *tx)
            .await?;
            ensure!(count < MAX_NODES as i64, "directory role capacity exceeded");
        }
        let seen: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM public.privchat_service_registrations
            WHERE cluster=$1 AND role=$2 AND node=$3 AND boot_id=$4)",
        )
        .bind(&self.cluster)
        .bind(who.role as i16)
        .bind(&who.node)
        .bind(boot)
        .fetch_one(&mut *tx)
        .await?;
        if seen {
            ensure!(
                old.as_ref().is_some_and(|s| !s.retired
                    && !s.draining
                    && s.boot_id == boot
                    && s.matches(who)
                    && previous == Some(s.token(epoch))),
                "retired service instance"
            );
        } else {
            ensure!(previous.is_none(), "unexpected lease proof");
        }
        let generation = old
            .map_or(0, |s| s.generation)
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("generation exhausted"))?;
        sqlx::query("INSERT INTO public.privchat_service_registrations(cluster,role,node,generation,boot_id,request_id)
            VALUES($1,$2,$3,$4,$5,$6)")
            .bind(&self.cluster).bind(who.role as i16).bind(&who.node).bind(generation).bind(boot).bind(request).execute(&mut *tx).await?;
        let lease = Uuid::new_v4();
        sqlx::query("INSERT INTO public.privchat_service_slots(cluster,role,node,generation,lease_id,endpoint,capabilities,expires_at,revision)
            VALUES($1,$2,$3,$4,$5,$6,$7,clock_timestamp()+interval '30 seconds',$8)
            ON CONFLICT(cluster,role,node) DO UPDATE SET generation=excluded.generation,lease_id=excluded.lease_id,
            endpoint=excluded.endpoint,capabilities=excluded.capabilities,expires_at=excluded.expires_at,
            revision=excluded.revision,seq=0,ready=0,draining=false,retired=false")
            .bind(&self.cluster).bind(who.role as i16).bind(&who.node).bind(generation).bind(lease)
            .bind(who.address.to_string()).bind(who.capabilities).bind(revision).execute(&mut *tx).await?;
        self.commit(tx, revision).await?;
        Ok(Registration::Live(Grant {
            token: Token {
                epoch,
                generation,
                boot,
                lease,
            },
            revision,
            remaining_ms: TTL_MS,
        }))
    }

    pub async fn renew(
        &self,
        who: &Principal,
        token: Token,
        seq: i64,
        ready: i64,
    ) -> Result<Grant> {
        ensure!(
            seq > 0 && ready >= 0 && ready & !who.capabilities == 0,
            "invalid service heartbeat"
        );
        let (mut tx, revision) = self.lock(token.epoch).await?;
        let slot = self
            .slot(&mut tx, who)
            .await?
            .ok_or_else(|| anyhow::anyhow!("unknown service"))?;
        ensure!(
            slot.live()
                && !slot.draining
                && slot.matches(who)
                && slot.token(token.epoch) == token
                && seq >= slot.seq,
            "stale service heartbeat"
        );
        if seq == slot.seq {
            ensure!(ready == slot.ready, "changed heartbeat replay");
            let grant = slot.grant(token.epoch);
            tx.commit().await?;
            return Ok(grant);
        }
        let rows=sqlx::query("UPDATE public.privchat_service_slots SET seq=$4,ready=$5,revision=$6,
            expires_at=clock_timestamp()+interval '30 seconds' WHERE cluster=$1 AND role=$2 AND node=$3
            AND expires_at>clock_timestamp()")
            .bind(&self.cluster).bind(who.role as i16).bind(&who.node).bind(seq).bind(ready).bind(revision).execute(&mut *tx).await?;
        ensure!(rows.rows_affected() == 1, "expired lease");
        self.commit(tx, revision).await?;
        Ok(Grant {
            token,
            revision,
            remaining_ms: TTL_MS,
        })
    }

    /// Both transitions are idempotent for this token only. Draining cannot
    /// be undone by a delayed heartbeat and never extends the old deadline.
    pub async fn drain(&self, who: &Principal, token: Token) -> Result<i64> {
        self.withdraw(who, token, false).await
    }

    pub async fn unregister(&self, who: &Principal, token: Token) -> Result<i64> {
        self.withdraw(who, token, true).await
    }

    async fn withdraw(&self, who: &Principal, token: Token, release: bool) -> Result<i64> {
        let (mut tx, revision) = self.lock(token.epoch).await?;
        let slot = self
            .slot(&mut tx, who)
            .await?
            .ok_or_else(|| anyhow::anyhow!("unknown service"))?;
        ensure!(
            slot.matches(who) && slot.token(token.epoch) == token,
            "stale service withdrawal"
        );
        if slot.retired || (slot.draining && !release) {
            tx.commit().await?;
            return Ok(slot.revision);
        }
        ensure!(slot.live(), "expired service");
        ensure!(!release || slot.draining, "drain service first");
        sqlx::query(
            "UPDATE public.privchat_service_slots SET draining=true,retired=$4,ready=0,revision=$5
            WHERE cluster=$1 AND role=$2 AND node=$3",
        )
        .bind(&self.cluster)
        .bind(who.role as i16)
        .bind(&who.node)
        .bind(release)
        .bind(revision)
        .execute(&mut *tx)
        .await?;
        self.commit(tx, revision).await?;
        Ok(revision)
    }

    /// After external isolation of the old cluster, revoke every lease in
    /// the restored copy. Require fresh boots and an exact operator checkpoint.
    pub async fn rotate_after_restore(&self, expected: Version) -> Result<Version> {
        let (mut tx, next) = self.lock(expected.epoch).await?;
        ensure!(expected.revision == next - 1, "restore checkpoint changed");
        let epoch = Uuid::new_v4();
        sqlx::query("UPDATE public.privchat_service_slots SET draining=true,retired=true,ready=0,revision=1 WHERE cluster=$1")
            .bind(&self.cluster).execute(&mut *tx).await?;
        sqlx::query(
            "UPDATE public.privchat_service_directory SET epoch=$2,revision=1 WHERE cluster=$1",
        )
        .bind(&self.cluster)
        .bind(epoch)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Version { epoch, revision: 1 })
    }

    /// A single MVCC statement returns both watermark and rows. Consumers
    /// expire locally even without a new revision. No lease secrets leave Logic.
    pub async fn discover(
        &self,
        who: &Principal,
        token: Token,
        role: Role,
        from: Option<Version>,
    ) -> Result<Update> {
        use Role::*;
        ensure!(
            matches!(
                (who.role, role),
                (Gate, Msg | Logic) | (Msg | File, Logic) | (Logic, Msg | File | Logic)
            ),
            "unauthorized service scope"
        );
        if let Some(v) = from {
            ensure!(
                v.epoch == token.epoch && v.revision >= 0,
                "snapshot required"
            );
        }
        #[derive(sqlx::FromRow)]
        struct Row {
            revision: i64,
            node: Option<String>,
            generation: Option<i64>,
            endpoint: Option<String>,
            ready: Option<i64>,
            remaining: Option<i32>,
        }
        let rows:Vec<Row>=sqlx::query_as("SELECT d.revision,s.node,s.generation,s.endpoint,s.ready,
            greatest(0,least(30000,floor(extract(epoch FROM s.expires_at-statement_timestamp())*1000)))::int AS remaining
            FROM public.privchat_service_directory d
            JOIN public.privchat_service_slots caller ON caller.cluster=d.cluster
            JOIN public.privchat_service_registrations auth ON auth.cluster=caller.cluster AND auth.role=caller.role
                AND auth.node=caller.node AND auth.generation=caller.generation
            LEFT JOIN public.privchat_service_slots s ON s.cluster=d.cluster AND s.role=$3 AND s.revision>$4
            WHERE d.cluster=$1 AND d.epoch=$2 AND caller.role=$5 AND caller.node=$6 AND caller.generation=$7
                AND caller.lease_id=$8 AND auth.boot_id=$9 AND caller.expires_at>statement_timestamp()
                AND NOT caller.draining AND NOT caller.retired AND caller.endpoint=$10 AND caller.capabilities=$11
            ORDER BY s.node LIMIT 4097")
            .bind(&self.cluster).bind(token.epoch).bind(role as i16).bind(from.map_or(0,|v|v.revision))
            .bind(who.role as i16).bind(&who.node).bind(token.generation).bind(token.lease).bind(token.boot)
            .bind(who.address.to_string()).bind(who.capabilities).fetch_all(&self.pool).await?;
        ensure!(
            rows.len() <= MAX_NODES,
            "service directory exceeds snapshot budget"
        );
        let revision = rows
            .first()
            .ok_or_else(|| anyhow::anyhow!("discovery lease rejected"))?
            .revision;
        ensure!(
            from.is_none_or(|v| v.revision <= revision),
            "directory revision ahead"
        );
        let mut changes = Vec::new();
        for row in rows {
            let Some(node) = row.node else { continue };
            let ready = row.ready.unwrap_or(0);
            let remaining = row.remaining.unwrap_or(0);
            let endpoint = if ready > 0 && remaining > 0 {
                Some(Endpoint {
                    address: row
                        .endpoint
                        .ok_or_else(|| anyhow::anyhow!("missing endpoint"))?
                        .parse()?,
                    ready,
                    remaining_ms: remaining.try_into()?,
                })
            } else if from.is_some() {
                None
            } else {
                continue;
            };
            changes.push(Change {
                node,
                generation: row
                    .generation
                    .ok_or_else(|| anyhow::anyhow!("missing generation"))?,
                endpoint,
            });
        }
        Ok(Update {
            role,
            from,
            through: Version {
                epoch: token.epoch,
                revision,
            },
            changes,
        })
    }
}

impl Directory {
    #[cfg(feature = "directory-link")]
    pub(crate) async fn require_issuer(&self, who: &Principal, t: Token) -> Result<()> {
        use privchat_internal::directory_link::issuance::ISSUER;
        ensure!(
            who.role == Role::Logic && who.capabilities & ISSUER == ISSUER,
            "unauthorized issuer"
        );
        self.require_grant(who, t, ISSUER).await
    }
    #[cfg(feature = "directory-link")]
    pub(crate) async fn require_private_target(
        &self,
        t: Token,
        node: &str,
        generation: i64,
    ) -> Result<()> {
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS(
            SELECT 1 FROM public.privchat_service_directory d
            JOIN public.privchat_service_slots s USING(cluster)
            WHERE d.cluster=$1 AND d.epoch=$2 AND s.role=$3 AND s.node=$4 AND s.generation=$5
            AND (s.ready & $6)=$6 AND NOT s.draining AND NOT s.retired
            AND s.expires_at>statement_timestamp())",
        )
        .bind(&self.cluster)
        .bind(t.epoch)
        .bind(Role::File as i16)
        .bind(node)
        .bind(generation)
        .bind(privchat_internal::directory_agent::FILE_PRIVATE_OWNER)
        .fetch_one(&self.pool)
        .await?;
        ensure!(live, "inactive private File target");
        Ok(())
    }
    #[cfg(feature = "directory-link")]
    pub(crate) async fn require_live_owner(&self, who: &Principal, t: Token) -> Result<()> {
        ensure!(who.role == Role::File, "wrong owner role");
        self.require_grant(
            who,
            t,
            privchat_internal::directory_agent::FILE_PRIVATE_OWNER,
        )
        .await
    }
    #[cfg(feature = "directory-link")]
    pub(crate) async fn require_live_file(&self, who: &Principal, t: Token) -> Result<()> {
        self.require_live_reader(who, t, Role::File, &mut "grant").await
    }
    pub(crate) async fn require_live_reader(
        &self,
        who: &Principal,
        t: Token,
        role: Role,
        phase: &mut &'static str,
    ) -> Result<()> {
        ensure!(who.role == role, "wrong reader role");
        let mask = match role {
            Role::File => 2_i64,
            Role::Msg => 1,
            _ => anyhow::bail!("invalid reader role"),
        };
        self.check_grant(who, t, mask, phase).await
    }
    #[cfg(feature = "directory-link")]
    pub(crate) async fn require_gate(&self, who: &Principal, t: Token) -> Result<()> {
        ensure!(who.role == Role::Gate, "wrong discovery role");
        self.require_grant(who, t, 0).await
    }
    #[cfg(feature = "directory-link")]
    pub(crate) async fn require_projector(&self, who: &Principal, t: Token) -> Result<()> {
        ensure!(who.role == Role::Msg, "wrong projection role");
        // Catch-up precedes readiness. Writer ownership is checked separately.
        self.require_grant(who, t, 0).await
    }
    async fn require_grant(&self, who: &Principal, t: Token, mask: i64) -> Result<()> {
        self.check_grant(who, t, mask, &mut "grant").await
    }
    async fn check_grant(
        &self, who: &Principal, t: Token, mask: i64, phase: &mut &'static str,
    ) -> Result<()> {
        // Report time spent acquiring a connection separately from the
        // authoritative lease check. Both share the caller's deadline.
        *phase = "grant_pool";
        let mut connection = self.pool.acquire().await?;
        *phase = "grant_query";
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS(
          SELECT 1 FROM public.privchat_service_directory d
          JOIN public.privchat_service_slots s USING(cluster)
          JOIN public.privchat_service_registrations r USING(cluster,role,node,generation)
          WHERE d.cluster=$1 AND d.epoch=$2 AND s.role=$3 AND s.node=$4
            AND s.generation=$5 AND s.lease_id=$6 AND r.boot_id=$7
            AND s.endpoint=$8 AND s.capabilities=$9 AND (s.ready & $10)=$10
            AND NOT s.draining AND NOT s.retired AND s.expires_at>statement_timestamp())",
        )
        .bind(&self.cluster)
        .bind(t.epoch)
        .bind(who.role as i16)
        .bind(&who.node)
        .bind(t.generation)
        .bind(t.lease)
        .bind(t.boot)
        .bind(who.address.to_string())
        .bind(who.capabilities)
        .bind(mask)
        .fetch_one(&mut *connection)
        .await?;
        ensure!(live, "inactive reader grant");
        Ok(())
    }
}
