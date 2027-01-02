//! Durable row locks for ordered sends on the authenticated projection link.
mod payload;
mod permit;
mod registry;
mod settlement;
use super::{check_in, Decision, Send};
use crate::remote_projection::bootstrap::{check_writer, marker};
use crate::single_instance_guard::WRITER_DRAIN;
use anyhow::{ensure, Result};
pub use payload::{Binding, Payload};
use privchat_internal::admission_claim::Claim;
pub use registry::{Attempt, Pending};
use sqlx::{pool::PoolConnection, PgConnection, PgPool, Postgres};
use uuid::Uuid;
use privchat_internal::directory_link::admissions::permit::Sender;

#[derive(Debug)]
struct SenderDenied;
impl std::fmt::Display for SenderDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sender authorization changed")
    }
}
impl std::error::Error for SenderDenied {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    marker: i64,
    boot: Uuid,
    term: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    owner: Owner,
    database: i64,
    nonce: Uuid,
}

pub enum Outcome {
    Reconcile(Ticket),
    Rejected(usize, Decision),
    Prepared(Ticket, Vec<Decision>),
}

// SQLx transactions cannot be ended by PREPARE. Close any connection with
// unknown protocol state on cancellation, rather than recycling an open BEGIN.
struct Preparing(Option<PoolConnection<Postgres>>);
impl Preparing {
    // A session lock spans PREPARE without transferring to the prepared
    // transaction. On any uncertain outcome Drop retires the backend.
    async fn acquire(pool: &PgPool) -> Result<Self> {
        let mut guard = Self(Some(pool.acquire().await?));
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock_shared($1)")
            .bind(WRITER_DRAIN)
            .fetch_one(guard.connection())
            .await?;
        ensure!(acquired, "writer takeover in progress");
        Ok(guard)
    }

    fn connection(&mut self) -> &mut PgConnection {
        self.0.as_deref_mut().expect("active preparation")
    }

    async fn unlock(mut self) -> Result<()> {
        let released: bool = sqlx::query_scalar("SELECT pg_advisory_unlock_shared($1)")
            .bind(WRITER_DRAIN)
            .fetch_one(self.connection())
            .await?;
        ensure!(released, "lost preparation drain lock");
        drop(self.0.take());
        Ok(())
    }
}

impl Drop for Preparing {
    fn drop(&mut self) {
        if let Some(conn) = self.0.as_mut() {
            conn.close_on_drop();
        }
    }
}

async fn database(conn: &mut PgConnection) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT oid::bigint FROM pg_catalog.pg_database WHERE datname=current_database()",
    )
    .fetch_one(conn)
    .await?)
}

#[derive(Debug, thiserror::Error)]
#[error("PostgreSQL refused PREPARE")]
struct NotPrepared;

impl Owner {
    pub fn new(cluster: &str, node: &str, boot: Uuid, term: i64) -> Result<Self> {
        ensure!(
            !cluster.is_empty() && !node.is_empty() && !boot.is_nil() && term > 0,
            "invalid writer generation"
        );
        Ok(Self {
            marker: marker(cluster, node, boot, term),
            boot,
            term,
        })
    }
    fn prefix(self, db: i64) -> String {
        format!(
            "pcadm1:{db}:{}:{}:{}:",
            self.marker,
            self.boot.simple(),
            self.term
        )
    }
    async fn check_generation(self, conn: &mut PgConnection) -> Result<()> {
        // Do not hold projector metadata locks across PREPARE. A successor
        // needs these rows to fence the generation before recovering tickets.
        let (cluster, node): (String, String) = sqlx::query_as(
            "SELECT p.cluster,p.node FROM public.privchat_raft_projector p
             JOIN public.privchat_raft_cursor c USING(slot,term)
             WHERE p.slot=1 AND p.boot=$1 AND p.term=$2 AND p.recovered_term=p.term",
        )
        .bind(self.boot)
        .bind(self.term)
        .fetch_one(&mut *conn)
        .await?;
        ensure!(
            self.marker == marker(&cluster, &node, self.boot, self.term),
            "wrong projector"
        );
        check_writer(conn, self.marker).await
    }

    pub async fn prepare(
        self,
        pool: &PgPool,
        attempt: Attempt,
        requests: Vec<Send<'_>>,
    ) -> Result<Outcome> {
        self.prepare_with(pool, attempt, requests, std::future::ready(Ok(())))
            .await
    }

    async fn prepare_with(
        self,
        pool: &PgPool,
        attempt: Attempt,
        requests: Vec<Send<'_>>,
        before_prepare: impl std::future::Future<Output = Result<()>>,
    ) -> Result<Outcome> {
        self.prepare_sender(pool, attempt, requests, None, before_prepare).await
    }

    async fn prepare_sender(
        self,
        pool: &PgPool,
        attempt: Attempt,
        requests: Vec<Send<'_>>,
        service: Option<Sender>,
        before_prepare: impl std::future::Future<Output = Result<()>>,
    ) -> Result<Outcome> {
        ensure!((1..=2).contains(&requests.len()), "invalid admission batch");
        let channel = requests[0].channel;
        ensure!(
            channel > 0
                && requests.iter().all(|r| r.channel == channel
                    && match service {
                        None => r.device.is_some_and(|(id, v)| !id.is_nil() && v > 0),
                        Some(Sender::Device(..)) => false,
                        Some(_) => requests.len() == 1 && r.device.is_none(),
                    }
                    && (1..=i64::MAX as u64).contains(&r.sender)
                    && (1..=i64::MAX as u64).contains(&r.message)),
            "invalid sender admission"
        );
        let (ticket, inserted) = self.register(pool, attempt, &requests, service).await?;
        if !inserted {
            return Ok(Outcome::Reconcile(ticket));
        }
        let mut guard = Preparing::acquire(pool).await?;
        let conn = guard.connection();
        sqlx::query("BEGIN ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "SELECT pg_catalog.set_config('lock_timeout','500ms',true),
                    pg_catalog.set_config('synchronous_commit','on',true),
                    pg_catalog.set_config('search_path','pg_catalog,public,pg_temp',true)",
        )
        .execute(&mut *conn)
        .await?;
        self.check_generation(conn).await?;
        use crate::identity::system_sender;
        let sender = requests[0].sender;
        let allowed = match service {
            Some(Sender::System) => system_sender::lock_authorized(conn, sender).await?,
            Some(Sender::Assistant(owner)) => {
                system_sender::lock_assistant(conn, owner.try_into()?, sender, channel as u64).await?
            }
            Some(Sender::Internal) | None => true,
            Some(Sender::Device(..)) => unreachable!(),
        };
        if !allowed {
            sqlx::query("ROLLBACK").execute(&mut *conn).await?;
            guard.unlock().await?;
            return Err(SenderDenied.into());
        }
        let mut accepted = Vec::with_capacity(requests.len());
        let mut receipt_bytes = 28usize;
        for (i, request) in requests.into_iter().enumerate() {
            // Only the built-in internal sender has the standalone membership exemption.
            let decision = if matches!(service, Some(Sender::Internal)) {
                check_in(conn, request, |id| id == crate::identity::SYSTEM_USER_ID).await?
            } else {
                check_in(conn, request, |_| false).await?
            };
            if !matches!(&decision, Decision::Accepted { .. }) {
                sqlx::query("ROLLBACK").execute(&mut *conn).await?;
                guard.unlock().await?;
                return Ok(Outcome::Rejected(i, decision));
            }
            if let Decision::Accepted { recipients, .. } = &decision {
                receipt_bytes += 14 + 8 * recipients.len();
                ensure!(receipt_bytes <= 1024 * 1024, "permit receipt too large");
            }
            accepted.push(decision);
        }
        self.check_generation(conn).await?;
        before_prepare.await?;
        // Always render from typed fields. Never interpolate a catalog string.
        sqlx::query(&format!("PREPARE TRANSACTION '{}'", ticket.gid()))
            .persistent(false)
            .execute(&mut *conn)
            .await
            .map_err(|e| {
                let refused = matches!(&e, sqlx::Error::Database(db)
                    if matches!(db.code().as_deref(), Some("53200" | "55000")));
                let error = anyhow::Error::new(e);
                if refused {
                    error.context(NotPrepared)
                } else {
                    error
                }
            })?;
        self.check_generation(conn).await?;
        guard.unlock().await?;
        Ok(Outcome::Prepared(ticket, accepted))
    }

    /// Only after the caller has established the outcome or fenced the old
    /// generation. Expiry and connection loss are never release proofs.
    pub async fn release_resolved(
        self,
        pool: &PgPool,
        ticket: Ticket,
        bound: Option<&Claim>,
    ) -> Result<()> {
        ensure!(self == ticket.owner, "wrong admission generation");
        let mut conn = pool.acquire().await?;
        ticket.seal(&mut conn, bound, true).await?;
        sqlx::query(&format!("ROLLBACK PREPARED '{}'", ticket.gid()))
            .persistent(false)
            .execute(&mut *conn)
            .await?;
        Ok(())
    }
}

impl Ticket {
    pub(crate) fn writer_term(self) -> i64 {
        self.owner.term
    }

    fn gid(self) -> String {
        format!(
            "{}{}",
            self.owner.prefix(self.database),
            self.nonce.simple()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::single_instance_guard::SINGLE_INSTANCE_ADVISORY_LOCK_KEY;
    use std::process::Command;

    struct Cluster(tempfile::TempDir);
    impl Cluster {
        fn ctl(&self) -> Command {
            let mut cmd = Command::new("pg_ctl");
            cmd.arg("-D").arg(self.0.path().join("db")).arg("-w");
            cmd
        }
        fn start(&self) -> Result<()> {
            let root = self.0.path();
            ensure!(
                self.ctl()
                    .arg("-l")
                    .arg(root.join("log"))
                    .arg("-o")
                    .arg(format!(
                        "-h '' -k {} -c max_prepared_transactions=1",
                        root.display()
                    ))
                    .arg("start")
                    .status()?
                    .success(),
                "start private cluster"
            );
            Ok(())
        }
    }
    impl Drop for Cluster {
        fn drop(&mut self) {
            let _ = self.ctl().args(["-m", "fast", "stop"]).status();
        }
    }

    async fn blocked(pool: &PgPool) -> Result<bool> {
        match sqlx::query("SELECT 1 FROM privchat_channels FOR UPDATE NOWAIT")
            .fetch_one(pool)
            .await
        {
            Ok(_) => Ok(false),
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("55P03") => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    #[tokio::test]
    #[ignore = "creates an isolated PostgreSQL cluster with initdb and pg_ctl"]
    async fn durable_admission_survives_crash() -> Result<()> {
        let cluster = Cluster(
            tempfile::Builder::new()
                .prefix("pc-lock-")
                .tempdir_in("/tmp")?,
        );
        ensure!(
            Command::new("initdb")
                .args(["-A", "trust", "-U", "fixture", "-D"])
                .arg(cluster.0.path().join("db"))
                .output()?
                .status
                .success(),
            "initdb failed"
        );
        cluster.start()?;
        let options = sqlx::postgres::PgConnectOptions::new()
            .socket(cluster.0.path())
            .username("fixture")
            .database("postgres")
            .port(5432);
        let connect = || {
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(3)
                .connect_with(options.clone())
        };
        let pool = connect().await?;
        sqlx::raw_sql("CREATE TABLE privchat_channels(channel_id bigint, channel_type smallint,membership_version bigint,direct_user1_id bigint,direct_user2_id bigint);
            CREATE TABLE privchat_devices(user_id bigint,device_id uuid,session_state smallint,session_version bigint);
            CREATE TABLE privchat_channel_participants(channel_id bigint,user_id bigint,left_at bigint);
            CREATE TABLE privchat_users(user_id bigint,status int);
            INSERT INTO privchat_users VALUES(41,0);
            CREATE TABLE privchat_raft_projector(slot int,cluster text,node text,boot uuid,term bigint,recovered_term bigint);
            CREATE TABLE privchat_raft_cursor(slot int,term bigint);
            INSERT INTO privchat_raft_cursor VALUES(1,1);
            INSERT INTO privchat_channels VALUES(7,2,1,NULL,NULL),(8,2,1,NULL,NULL);
            INSERT INTO privchat_channel_participants VALUES(7,41,NULL),(8,41,NULL);").execute(&pool).await?;
        sqlx::raw_sql(include_str!(
            "../../../migrations/021_raft_admission_requests.sql"
        ))
        .execute(&pool)
        .await?;
        sqlx::raw_sql(include_str!(
            "../../../migrations/022_raft_admission_payloads.sql"
        ))
        .execute(&pool)
        .await?;
        let attempt = || Attempt {
            request_id: Uuid::new_v4(),
            content_digest: [42; 32],
        };
        let original = attempt();
        let device = Uuid::new_v4();
        sqlx::query("INSERT INTO privchat_devices VALUES(41,$1,0,2)")
            .bind(device)
            .execute(&pool)
            .await?;
        let boot = Uuid::new_v4();
        sqlx::query("INSERT INTO privchat_raft_projector VALUES(1,'test','msg',$1,1,1)")
            .bind(boot)
            .execute(&pool)
            .await?;
        let owner = Owner::new("test", "msg", boot, 1)?;
        let other = Owner::new("test", "msg", boot, 2)?;
        let send = |message, version| Send {
            channel: 7,
            sender: 41,
            message,
            expected_type: Some(2),
            pending_head: false,
            device: Some((device, version)),
            attachments: &[],
        };
        ensure!(owner
            .prepare(&pool, attempt(), vec![send(1, 2)])
            .await
            .is_err());
        let mut writer = pool.acquire().await?;
        for key in [SINGLE_INSTANCE_ADVISORY_LOCK_KEY, owner.marker] {
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(key)
                .execute(&mut *writer)
                .await?;
        }
        ensure!(matches!(
            owner
                .prepare(&pool, attempt(), vec![send(1, 2), send(2, 1)])
                .await?,
            Outcome::Rejected(1, Decision::StaleDevice)
        ));
        ensure!(!blocked(&pool).await? && owner.pending(&pool).await?.is_empty());
        let batch = || vec![send(1, 2), send(2, 2)];
        let (left, right) = tokio::join!(
            owner.prepare(&pool, original, batch()),
            owner.prepare(&pool, original, batch())
        );
        let (ticket, rows) = match (left?, right?) {
            (Outcome::Prepared(t, r), Outcome::Reconcile(again))
            | (Outcome::Reconcile(again), Outcome::Prepared(t, r))
                if t == again =>
            {
                (t, r)
            }
            _ => anyhow::bail!("expected exactly one admission"),
        };
        let claim = Claim {
            request: *original.request_id.as_bytes(),
            writer_term: 1,
            channel: 7,
            messages: vec![(1, [1; 32]), (2, [2; 32])],
        };
        ensure!(owner.pending(&pool).await?[0].payload == Payload::Unbound);
        ensure!(owner
            .release_resolved(&pool, ticket, Some(&claim))
            .await
            .is_err());
        let mut reversed = claim.clone();
        reversed.messages.reverse();
        ensure!(owner.bind_payloads(&pool, ticket, &reversed).await.is_err());
        let (a, b) = tokio::join!(
            owner.bind_payloads(&pool, ticket, &claim),
            owner.bind_payloads(&pool, ticket, &claim)
        );
        ensure!(matches!(
            (a?, b?),
            (Binding::First, Binding::Replay) | (Binding::Replay, Binding::First)
        ));
        let mut conflict = claim.clone();
        conflict.messages[1].1[0] ^= 1;
        ensure!(owner.bind_payloads(&pool, ticket, &conflict).await.is_err());
        ensure!(owner.release_resolved(&pool, ticket, None).await.is_err());
        ensure!(owner
            .release_resolved(&pool, ticket, Some(&conflict))
            .await
            .is_err());
        let expected = || {
            vec![Pending {
                ticket,
                request_id: original.request_id,
                channel: 7,
                messages: vec![1, 2],
                payload: Payload::Bound(claim.clone()),
            }]
        };
        ensure!(owner
            .prepare(&pool, original, vec![send(2, 2), send(1, 2)])
            .await
            .is_err());
        ensure!(owner
            .prepare(&pool, original, vec![send(1, 3), send(2, 2)])
            .await
            .is_err());
        ensure!(owner
            .prepare(
                &pool,
                Attempt {
                    content_digest: [43; 32],
                    ..original
                },
                batch()
            )
            .await
            .is_err());
        ensure!(rows.len() == 2 && blocked(&pool).await?);
        // One durable slot is configured. A second, non-conflicting channel
        // must fail at PREPARE and never strand its own row lock.
        let second = Send {
            channel: 8,
            ..send(3, 2)
        };
        let full = attempt();
        let Err(error) = owner.prepare(&pool, full, vec![second]).await else {
            anyhow::bail!("capacity exceeded")
        };
        ensure!(
            matches!(error.downcast_ref::<sqlx::Error>(),Some(sqlx::Error::Database(e)) if e.code().as_deref()==Some("53200"))
        );
        sqlx::query("SELECT 1 FROM privchat_channels WHERE channel_id=8 FOR UPDATE NOWAIT")
            .fetch_one(&pool)
            .await?;
        sqlx::query("SELECT 1 FROM privchat_raft_projector FOR UPDATE NOWAIT")
            .fetch_one(&pool)
            .await?;
        ensure!(owner.pending(&pool).await? == expected());
        drop(writer);
        pool.close().await;
        ensure!(cluster
            .ctl()
            .args(["-m", "immediate", "stop"])
            .status()?
            .success());
        cluster.start()?;
        let fresh = connect().await?;
        ensure!(blocked(&fresh).await?);
        ensure!(other.pending(&fresh).await?.is_empty());
        ensure!(other
            .release_resolved(&fresh, ticket, Some(&claim))
            .await
            .is_err());
        ensure!(owner.pending(&fresh).await? == expected());
        owner.release_resolved(&fresh, ticket, Some(&claim)).await?;
        ensure!(!blocked(&fresh).await? && owner.pending(&fresh).await?.is_empty());
        let mut writer = fresh.acquire().await?;
        for key in [SINGLE_INSTANCE_ADVISORY_LOCK_KEY, owner.marker] {
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(key)
                .execute(&mut *writer)
                .await?;
        }
        ensure!(
            matches!(owner.prepare(&fresh,original,batch()).await?,Outcome::Reconcile(t) if t==ticket)
        );
        ensure!(owner.pending(&fresh).await?.is_empty());
        ensure!(matches!(
            owner
                .prepare(
                    &fresh,
                    full,
                    vec![Send {
                        channel: 8,
                        ..send(3, 2)
                    }]
                )
                .await?,
            Outcome::Reconcile(_)
        ));
        ensure!(owner.pending(&fresh).await?.is_empty());
        // Inject a catalog entry without a matching registry row. Never
        // release such locks just because a generation prefix matches.
        let orphan = Ticket {
            nonce: Uuid::new_v4(),
            ..ticket
        };
        sqlx::raw_sql(&format!(
            "BEGIN; SELECT 1 FROM privchat_channels FOR UPDATE; PREPARE TRANSACTION '{}'",
            orphan.gid()
        ))
        .execute(&fresh)
        .await?;
        ensure!(owner.pending(&fresh).await.is_err());
        ensure!(owner.release_resolved(&fresh, orphan, None).await.is_err());
        ensure!(blocked(&fresh).await?);
        sqlx::raw_sql(&format!("ROLLBACK PREPARED '{}'", orphan.gid()))
            .execute(&fresh)
            .await?;
        // Lose the writer *after* validating the last row but before PREPARE.
        // Use a different PostgreSQL session for the incoming coordinator.
        let lost = attempt();
        let mut successor = fresh.acquire().await?;
        let mut raced = false;
        let result = owner
            .prepare_with(&fresh, lost, batch(), async {
                sqlx::query("SELECT pg_advisory_unlock_all()")
                    .execute(&mut *writer)
                    .await?;
                for key in [SINGLE_INSTANCE_ADVISORY_LOCK_KEY, other.marker] {
                    sqlx::query("SELECT pg_advisory_lock($1)")
                        .bind(key)
                        .execute(&mut *successor)
                        .await?;
                }
                let drained: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
                    .bind(WRITER_DRAIN)
                    .fetch_one(&mut *successor)
                    .await?;
                ensure!(!drained, "takeover missed in-flight preparation");
                raced = true;
                Ok(())
            })
            .await;
        ensure!(raced && result.is_err(), "lost writer issued a permit");
        drop(writer);
        // The failed postcheck closes the preparation backend. Its session
        // lock drains, but the prepared transaction must retain the row lock.
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(WRITER_DRAIN)
                .execute(&mut *successor),
        )
        .await??;
        ensure!(blocked(&fresh).await?);
        ensure!(owner.recovery_inventory(&fresh).await.is_err());
        let pending = other.recovery_inventory(&fresh).await?;
        ensure!(
            pending.len() == 1
                && pending[0].request_id == lost.request_id
                && pending[0].ticket.owner == owner
                && pending[0].messages == vec![1, 2]
        );
        sqlx::raw_sql(
            "UPDATE privchat_raft_projector SET term=2,recovered_term=2;
            UPDATE privchat_raft_cursor SET term=2",
        )
        .execute(&mut *successor)
        .await?;
        let next = attempt();
        let unrelated = || {
            vec![Send {
                channel: 8,
                ..send(3, 2)
            }]
        };
        let Err(err) = other.prepare(&fresh, next, unrelated()).await else {
            anyhow::bail!("ignored old ticket")
        };
        ensure!(err
            .to_string()
            .contains("unresolved earlier admission generation"));
        // A failed postcheck left a real row lock but no payload. The
        // successor must close the permit before releasing that lock.
        ensure!(other.recover_unbound(&fresh).await?.is_empty());
        ensure!(!blocked(&fresh).await?);
        ensure!(other.recover_unbound(&fresh).await?.is_empty());
        let Outcome::Prepared(new_ticket, _) = other.prepare(&fresh, next, unrelated()).await?
        else {
            anyhow::bail!("successor blocked after resolution")
        };
        let mut conn = fresh.acquire().await?;
        new_ticket.seal(&mut conn, None, true).await?;
        drop(conn);
        ensure!(other.pending(&fresh).await?[0].payload == Payload::Closed);
        let late = Claim {
            request: *next.request_id.as_bytes(),
            writer_term: 2,
            channel: 8,
            messages: vec![(3, [3; 32])],
        };
        ensure!(other
            .bind_payloads(&fresh, new_ticket, &late)
            .await
            .is_err());
        other.release_resolved(&fresh, new_ticket, None).await?;
        ensure!(other.recovery_inventory(&fresh).await?.is_empty());
        // Cancellation before PREPARE must retire the session and release
        // both the row lock and the shared drain lock, without issuing a ticket.
        let cancelled = attempt();
        let (started, ready) = tokio::sync::oneshot::channel();
        {
            let work = other.prepare_with(&fresh, cancelled, batch(), async {
                started.send(()).unwrap();
                std::future::pending().await
            });
            tokio::pin!(work);
            tokio::select! {
                result=&mut work => anyhow::bail!("unexpected completion: {:?}",result.err()),
                done=ready => done?,
            }
            let Err(e) = other.recovery_inventory(&fresh).await else {
                anyhow::bail!("partial inventory")
            };
            ensure!(e.to_string().contains("writer drain incomplete"));
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(WRITER_DRAIN)
                .execute(&mut *successor),
        )
        .await??;
        ensure!(!blocked(&fresh).await? && other.recovery_inventory(&fresh).await?.is_empty());
        ensure!(matches!(
            other.prepare(&fresh, cancelled, batch()).await?,
            Outcome::Reconcile(_)
        ));
        drop(successor);
        fresh.close().await;
        Ok(())
    }
}
