//! Embedded projection transaction and its bounded failure path.
use crate::{projection::ProjectionCursor, route_projection};
use anyhow::{ensure, Result};
use privchat_internal::ports::{
    PartitionRoute, ProjectionSource, ProjectionTarget, RouteDirectory, RouteWrite, SequenceRepair,
};
use sqlx::{Connection, PgPool, Postgres, Transaction};
use std::time::Duration;

pub trait PersistImage: Send {
    fn persist_image(
        self,
        tx: &mut Transaction<'_, Postgres>,
        slot: i16,
    ) -> impl std::future::Future<Output = Result<()>> + Send;
}

#[derive(Clone)]
pub struct ProjectionStore(PgPool);

impl From<PgPool> for ProjectionStore {
    fn from(pool: PgPool) -> Self {
        Self(pool)
    }
}

impl From<ProjectionStore> for PgPool {
    fn from(store: ProjectionStore) -> Self {
        store.0
    }
}

#[async_trait::async_trait]
impl SequenceRepair for ProjectionStore {
    async fn repair_sequences(&self, term: u64) -> Result<()> {
        crate::projection::PostgresRepair(self.0.clone())
            .repair_sequences(term)
            .await
    }
}

impl RouteDirectory for ProjectionStore {
    async fn directory(&self) -> Result<Vec<PartitionRoute>> {
        // One extra row distinguishes a malformed oversized directory from a full one.
        let rows: Vec<(i32,i32,i64)> = sqlx::query_as(
            "SELECT partition_id,owner_group,epoch FROM public.privchat_raft_routes ORDER BY partition_id LIMIT 4097")
            .fetch_all(&self.0).await?;
        rows.into_iter()
            .map(|(partition, owner, epoch)| {
                Ok(PartitionRoute {
                    partition: partition.try_into()?,
                    owner: owner.try_into()?,
                    epoch,
                })
            })
            .collect()
    }
}

impl<I: PersistImage> ProjectionTarget<I> for ProjectionStore {
    async fn project<S: ProjectionSource<Image = I>>(
        &self,
        identity: String,
        group: usize,
        term: i64,
        deadline: Duration,
        source: &mut S,
    ) -> Result<u64> {
        ensure!(group < 16, "invalid projection group");
        let slot = (group + 1) as i16;
        let expires = tokio::time::Instant::now() + deadline;
        let mut connection = tokio::time::timeout_at(expires, self.0.acquire())
            .await
            .map_err(|elapsed| {
                anyhow::Error::new(elapsed)
                    .context("projection deadline exceeded acquiring PostgreSQL connection")
            })??;
        // A canceled COMMIT has an unknown outcome. Never return this socket
        // to the pool or publish 'next' until a new transaction checks the cursor.
        let apply = async {
            let mut tx = connection.begin().await?;

            let cursor = ProjectionCursor::lock(&mut tx, identity, slot, term, deadline).await?;
            let durable = cursor.position();
            let Some(batch) = source.read_prefix(durable).await? else {
                tx.rollback().await?;
                return Ok(durable.0);
            };
            ensure!(
                !batch.entries.is_empty() && batch.last_term > 0,
                "invalid projection batch"
            );
            let mut next = durable.0;
            for (ctx, image) in batch.entries {
                next = next
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("projection index overflow"))?;
                match source.route(&ctx, &image)? {
                    RouteWrite::None => {}
                    RouteWrite::Check { partition, epoch } => {
                        route_projection::check_owner(&mut tx, partition, group, epoch).await?
                    }
                    RouteWrite::Move {
                        partition,
                        epoch,
                        to,
                    } => {
                        route_projection::handoff(&mut tx, partition, group, to, epoch, next)
                            .await?
                    }
                }
                image.persist_image(&mut tx, slot).await?;
            }
            cursor.advance(&mut tx, next, batch.last_term).await?;
            source.attempting((next, batch.last_term))?;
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
}
