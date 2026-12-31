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
pub struct ProjectionStore(pub(crate) PgPool);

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
        let mut conn = self.0.acquire().await?;
        read_directory(&mut conn).await
    }
}

pub(crate) async fn read_directory(conn: &mut sqlx::PgConnection) -> Result<Vec<PartitionRoute>> {
    // One extra row distinguishes a malformed oversized directory from a full one.
    let rows: Vec<(i32,i32,i64)> = sqlx::query_as(
            "SELECT partition_id,owner_group,epoch FROM public.privchat_raft_routes ORDER BY partition_id LIMIT 4097")
            .fetch_all(conn).await?;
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
        let mut connection =
            before_deadline(expires, self.0.acquire())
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
            // No check can span a handoff. Keep those batches and the
            // single-entry fast path on the original ordered lock protocol.
            let mut checks = Vec::new();
            let mut stationary = batch.entries.len() > 1;
            if stationary {
                for (ctx, image) in &batch.entries {
                    match source.route(ctx, image)? {
                        RouteWrite::Check { partition, epoch } => {
                            ensure!(partition < 4096 && epoch >= 0, "invalid projection route");
                            checks.push((partition as i32, epoch));
                        }
                        RouteWrite::Move { .. } => {
                            stationary = false;
                            break;
                        }
                        RouteWrite::None => (),
                    }
                }
                if stationary {
                    route_projection::check_batch(&mut tx, group, checks).await?;
                }
            }
            let mut next = durable.0;
            for (ctx, image) in batch.entries {
                next = next
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("projection index overflow"))?;
                if stationary {
                    image.persist_image(&mut tx, slot).await?;
                    continue;
                }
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
        match before_deadline(expires, apply).await {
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

// timeout_at normally polls the operation first. After a scheduler stall
// both the DB reply and timer can be ready. Do not consume a late receipt
// or resume a transaction once the projection budget has expired.
async fn before_deadline<F: std::future::Future>(
    expires: tokio::time::Instant,
    operation: F,
) -> std::result::Result<F::Output, tokio::time::error::Elapsed> {
    tokio::pin!(operation);
    tokio::time::timeout_at(
        expires,
        std::future::poll_fn(|cx| {
            if tokio::time::Instant::now() >= expires {
                // The enclosing timeout owns the wakeup and returns Elapsed.
                std::task::Poll::Pending
            } else {
                operation.as_mut().poll(cx)
            }
        }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    #[tokio::test]
    async fn deadline_wins_when_both_receipt_and_timer_are_ready() {
        let late = before_deadline(Instant::now(), async {
            panic!("expired DB work was polled")
        })
        .await;
        assert!(late.is_err());
        let ready = before_deadline(Instant::now() + Duration::from_secs(5), async { 42 }).await;
        assert_eq!(ready.unwrap(), 42);
    }

    #[tokio::test]
    async fn stalled_worker_cannot_publish_a_late_receipt() {
        let mut polls = 0;
        let expires = Instant::now() + Duration::from_millis(10);
        let operation = std::future::poll_fn(|cx| {
            polls += 1;
            if polls == 1 {
                std::thread::sleep(Duration::from_millis(20));
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(42)
            }
        });
        assert!(before_deadline(expires, operation).await.is_err());
        assert_eq!(polls, 1);
    }
}
