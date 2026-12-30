//! Dedicated mTLS listener and client for the single-region projection path.
use crate::{
    batch::ProjectionStore,
    directory::{Directory, Principal},
    image::Image,
    prefix::PreparedPrefix,
};
use anyhow::{ensure, Context, Result};
use privchat_internal::{
    directory_agent::{private_key, Settings, View},
    directory_link::{
        projection::{Query, Write},
        Client,
    },
    ports::{FenceLost, ProjectionSource, ProjectionTarget},
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use uuid::Uuid;

impl ProjectionStore {
    /// Called by the local elected coordinator after all slots are fenced.
    /// Each slot term can name just one process boot, including across retries.
    pub async fn bind_projector(
        &self,
        coordinator_term: i64,
        boot: Uuid,
        cluster: &str,
        node: &str,
    ) -> Result<()> {
        let mut tx = self.0.begin().await?;
        let rows: Vec<(i16, i64)> = sqlx::query_as(
            "SELECT slot,term FROM public.privchat_raft_cursor ORDER BY slot FOR UPDATE",
        )
        .fetch_all(&mut *tx)
        .await?;
        ensure!(
            coordinator_term > 0
                && rows.first() == Some(&(1, coordinator_term))
                && rows.len().is_power_of_two()
                && rows.len() <= 16
                && !boot.is_nil()
                && !cluster.is_empty()
                && !node.is_empty(),
            FenceLost("invalid projection coordinator")
        );
        sqlx::query("CREATE TABLE IF NOT EXISTS public.privchat_raft_projector(slot smallint PRIMARY KEY REFERENCES public.privchat_raft_cursor(slot) ON DELETE CASCADE,term bigint NOT NULL, boot uuid NOT NULL, group_count smallint NOT NULL, cluster text NOT NULL, node text NOT NULL)").execute(&mut *tx).await?;
        for (i, &(slot, term)) in rows.iter().enumerate() {
            ensure!(slot as usize == i + 1, "incomplete projection slots");
            let n=sqlx::query("INSERT INTO public.privchat_raft_projector AS p VALUES ($1,$2,$3,$4,$5,$6)
                ON CONFLICT(slot) DO UPDATE SET term=excluded.term,boot=excluded.boot,group_count=excluded.group_count,cluster=excluded.cluster,node=excluded.node
                WHERE p.term<excluded.term OR (p.term=excluded.term AND p.boot=excluded.boot AND p.group_count=excluded.group_count AND p.cluster=excluded.cluster AND p.node=excluded.node)")
                .bind(slot).bind(term).bind(boot).bind(rows.len() as i16).bind(cluster).bind(node).execute(&mut *tx).await?;
            ensure!(
                n.rows_affected() == 1,
                FenceLost("projection boot already bound")
            );
        }
        tx.commit().await?;
        Ok(())
    }
}

pub struct Service(ProjectionStore);
impl Service {
    pub async fn connect(url: &str) -> Result<Self> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(17)
            .connect(url)
            .await?;
        let writable: bool = sqlx::query_scalar(
            "SELECT NOT pg_is_in_recovery() AND current_setting('transaction_read_only')='off'",
        )
        .fetch_one(&pool)
        .await?;
        ensure!(writable, "projection requires writable PostgreSQL");
        Ok(Self(pool.into()))
    }
    pub(crate) async fn apply(
        &self,
        d: &Directory,
        who: &Principal,
        data: &[u8],
    ) -> Result<(u64, i64)> {
        let (token, q) = Query::decode(data)?;
        d.require_projector(who, token).await?;
        // Binding is immutable for this slot term. apply_prefix rechecks that
        // very term and identity under the cursor lock before applying any row.
        let groups:i16=sqlx::query_scalar("SELECT group_count FROM public.privchat_raft_projector WHERE slot=$1 AND term=$2 AND boot=$3 AND cluster=$4 AND node=$5")
            .bind((q.group+1) as i16).bind(q.term).bind(token.boot).bind(d.cluster()).bind(&who.node).fetch_optional(&self.0.0).await?.ok_or(FenceLost("unbound projection boot"))?;
        let prefix = q
            .write
            .map(|w| -> Result<_> {
                let mut entries = Vec::with_capacity(w.entries.len());
                for (route, raw) in w.entries {
                    entries.push((route, serde_json::from_slice(&raw)?));
                }
                Ok(PreparedPrefix {
                    previous: w.previous,
                    last_term: w.last_term,
                    entries,
                })
            })
            .transpose()?;
        self.0
            .apply_prefix(
                q.identity,
                groups.try_into()?,
                q.group,
                q.term,
                Duration::from_secs(60),
                prefix,
            )
            .await
    }
}

struct Channel {
    cluster: String,
    node: String,
    seeds: Vec<SocketAddr>,
    name: String,
    ca: String,
    cert: String,
    key: String,
    slot: tokio::sync::Mutex<(usize, Option<Arc<Client>>)>,
}
#[derive(Clone)]
pub struct Remote {
    channel: Arc<Channel>,
    view: View,
}
impl Remote {
    pub fn new(view: View, settings: &Settings, seeds: Vec<SocketAddr>) -> Result<Self> {
        ensure!(
            !seeds.is_empty()
                && seeds
                    .iter()
                    .all(|a| a.port() != 0 && !a.ip().is_unspecified()),
            "invalid projection seeds"
        );
        Ok(Self {
            view,
            channel: Arc::new(Channel {
                cluster: settings.cluster.clone(),
                node: settings.node.clone(),
                seeds,
                name: settings.server_name.clone(),
                ca: std::fs::read_to_string(&settings.ca)?,
                cert: std::fs::read_to_string(&settings.certificate)?,
                key: private_key(&settings.key)?,
                slot: tokio::sync::Mutex::new((0, None)),
            }),
        })
    }
    pub async fn bind(&self, store: &ProjectionStore, term: i64) -> Result<()> {
        store
            .bind_projector(
                term,
                self.view.boot_id(),
                &self.channel.cluster,
                &self.channel.node,
            )
            .await
    }
    async fn request(&self, q: &Query, trace: Uuid, deadline: Duration) -> Result<(u64, i64)> {
        let c = &self.channel;
        let token = self.view.projection_grant()?;
        let client = {
            let mut slot = c.slot.lock().await;
            if slot.1.is_none() {
                let addr = c.seeds[slot.0];
                slot.0 = (slot.0 + 1) % c.seeds.len();
                slot.1 = Some(Arc::new(
                    Client::connect(addr, &c.name, &c.ca, &c.cert, &c.key).await?,
                ));
            }
            slot.1.clone().context("missing projection connection")?
        };
        let result = client.projection(q, token, trace, deadline).await;
        if result.is_err() {
            let mut slot = c.slot.lock().await;
            if slot.1.as_ref().is_some_and(|old| Arc::ptr_eq(old, &client)) {
                slot.1 = None;
            }
        }
        ensure!(
            self.view.projection_grant()? == token,
            "projection lease changed"
        );
        result
    }
}

impl ProjectionTarget<Image> for Remote {
    async fn project<S: ProjectionSource<Image = Image>>(
        &self,
        identity: String,
        group: usize,
        term: i64,
        deadline: Duration,
        source: &mut S,
    ) -> Result<u64> {
        let work = async {
            let trace = Uuid::new_v4();
            let mut query = Query {
                identity,
                group,
                term,
                write: None,
            };
            let previous = self.request(&query, trace, deadline).await?;
            let Some(batch) = source.read_prefix(previous).await? else {
                return Ok(previous.0);
            };
            let mut entries = Vec::with_capacity(batch.entries.len());
            for (ctx, image) in batch.entries {
                entries.push((source.route(&ctx, &image)?, serde_json::to_vec(&image)?));
            }
            let index = previous
                .0
                .checked_add(entries.len() as u64)
                .context("projection index overflow")?;
            let expected = (index, batch.last_term);
            query.write = Some(Write {
                previous,
                last_term: batch.last_term,
                entries,
            });
            source.attempting(expected)?;
            let receipt = self.request(&query, trace, deadline).await?;
            ensure!(receipt == expected, FenceLost("unexpected remote receipt"));
            Ok(index)
        };
        match tokio::time::timeout(deadline, work).await {
            Ok(result) => result,
            Err(_) => {
                if let Ok(mut slot) = self.channel.slot.try_lock() {
                    slot.1 = None;
                }
                anyhow::bail!("projection deadline exceeded, rechecking durable cursor")
            }
        }
    }
}
