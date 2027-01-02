//! First direct-delivery ACK is part of the channel history. Replaying it
//! never contacts a live session or emits a second notification.
use super::*;
use crate::repository::MessageDeliveryReceiptRecord as Receipt;
use privchat_internal::timeline::DeliveryCheck;

static RECEIPTS: [Mutex<()>; 1024] = [const { Mutex::const_new(()) }; 1024];

#[cfg(test)]
use privchat_logic::proposal::plan_delivery as plan;

pub(crate) async fn record(
    repo: &PgMessageRepository,
    channel: Option<u64>,
    request: DeliveryCheck,
) -> Result<Option<Receipt>> {
    request.check()?;
    ensure!(
        request.expected.is_none(),
        "unexpected delivery confirmation"
    );
    let message = request.message as u64;
    let remote =
        repo.receipt_view().map(
            |view| privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            },
        );
    // Independent receipts may coalesce with normal proposals. Do not take
    // the channel mutex while waiting for the asynchronous projection.
    let _guards = tokio::time::timeout(std::time::Duration::from_secs(6), async {
        let shared = ORDER.read().await;
        let key = id_lock(&RECEIPTS, message).lock().await;
        (shared, key)
    })
    .await?;
    match channel {
        Some(ch) => {
            ACTIVE
                .get()
                .context("no authority")?
                .delivery_barrier(ch)
                .await?
        }
        None => barrier().await?,
    }
    // Do not let a re-registration bridge the proposal and the winner read.
    let grant = remote
        .as_ref()
        .map(|link| link.view.projection_grant())
        .transpose()?;
    let lookup = |q| {
        let link = remote.as_ref();
        async move {
            if let Some(link) = link {
                let current =
                    || link.view.locally_ready() && link.view.projection_grant().ok() == grant;
                ensure!(current(), "delivery lease expired");
                let result = privchat_logic::delivery::remote(link, q).await?;
                ensure!(current(), "delivery lease changed");
                Ok::<_, anyhow::Error>(result)
            } else {
                privchat_logic::delivery::lookup(repo.embedded_pool()?, q).await
            }
        }
    };
    let Some(r) = lookup(request).await? else {
        return Ok(None);
    };
    ensure!(
        channel.is_none_or(|ch| ch == r.channel_id),
        "dispatch channel mismatch"
    );
    ACTIVE
        .get()
        .context("no authority")?
        .replicate_timeline(ProjectedTimeline::receipt(&r)?)
        .await?;
    // A previous proposal may have completed after an ambiguous timeout.
    lookup(DeliveryCheck {
        expected: Some((r.channel_id.try_into()?, r.sender_id.try_into()?)),
        ..request
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL"]
    async fn notice_batch_is_bounded_and_fenced_by_owner() -> Result<()> {
        use privchat_logic::notices::{
            execute,
            Request::{Claim, Finish},
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?)
            .await?;
        sqlx::raw_sql(
            "CREATE TEMP TABLE privchat_message_delivery_receipts
            (LIKE public.privchat_message_delivery_receipts INCLUDING ALL);
            INSERT INTO privchat_message_delivery_receipts
            (server_message_id,receipt_type,channel_id,sender_id,recipient_user_id,
             ack_session_id,delivered_at,notify_pts,notify_due)
            SELECT n,'delivered',11,1,2,3,public.now_millis(),n,0
            FROM generate_series(1,33) n",
        )
        .execute(&pool)
        .await?;
        let owner = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        let batch = execute(&pool, owner, Claim).await?;
        assert_eq!(batch.rows.len(), 32);
        assert_eq!(execute(&pool, other, Claim).await?.rows.len(), 1);
        assert!(execute(&pool, other, Finish(batch.id, vec![1]))
            .await
            .is_err());
        assert!(execute(&pool, owner, Finish(batch.id, vec![1, 1]))
            .await
            .is_err());
        execute(&pool, owner, Finish(batch.id, vec![1, 2])).await?;
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT count(notify_sent),count(notify_batch),
             count(*) FILTER (WHERE notify_due IS NOT NULL AND notify_batch IS NULL)
             FROM privchat_message_delivery_receipts",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(counts, (2, 1, 30));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL"]
    async fn first_ack_survives_retry_and_restore_without_session() -> Result<()> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?)
            .await?;
        sqlx::raw_sql("CREATE TEMP TABLE privchat_message_delivery_receipts
             (LIKE public.privchat_message_delivery_receipts INCLUDING ALL);
             CREATE TEMP TABLE privchat_channels(channel_id bigint,channel_type integer,
                 direct_user1_id bigint,direct_user2_id bigint);
             CREATE TEMP TABLE privchat_messages(message_id bigint,channel_id bigint,sender_id bigint,pts bigint DEFAULT 1);
             INSERT INTO privchat_channels VALUES(11,0,1,2),(12,1,2,1);
             INSERT INTO privchat_messages VALUES(100,11,1),(101,11,2),(102,12,2);")
             .execute(&pool).await?;
        for (msg, peer) in [(100, 1), (100, 3), (102, 1), (103, 2)] {
            assert!(plan(&pool, msg, peer, 4, 99).await?.is_none());
        }
        assert!(plan(&pool, 101, 1, 5, 99).await?.is_some());
        let a = plan(&pool, 100, 2, u64::MAX, 1000).await?.unwrap();
        let b = plan(&pool, 100, 2, 6, 900).await?.unwrap();
        let bytes = serde_json::to_vec(&Image::Delivered(a.clone()))?;
        for _ in 0..2 {
            let mut tx = pool.begin().await?;
            let first: Image = serde_json::from_slice(&bytes)?;
            first.persist(&mut tx).await?;
            first.persist(&mut tx).await?;
            Image::Delivered(b.clone()).persist(&mut tx).await?;
            tx.commit().await?;
            assert!(plan(&pool, 100, 2, 8, 1100).await?.is_none());
            let rows:Vec<(i64,i64,i64)>=sqlx::query_as("SELECT ack_session_id,delivered_at,created_at FROM privchat_message_delivery_receipts").fetch_all(&pool).await?;
            assert_eq!(rows, vec![(-1, 1000, 1000)]);
            // Ancient receipts restored from an archive must not flood active sessions.
            use privchat_logic::notices::{execute, Request};
            let expired = execute(&pool, uuid::Uuid::nil(), Request::Claim).await?;
            assert!(expired.rows.is_empty());
            let pending: bool = sqlx::query_scalar(
                "SELECT notify_due IS NOT NULL FROM privchat_message_delivery_receipts",
            )
            .fetch_one(&pool)
            .await?;
            assert!(!pending);
            let mut tx = pool.begin().await?;
            for invalid in [
                Receipt {
                    recipient_user_id: 3,
                    ..a.clone()
                },
                Receipt {
                    server_message_id: 999,
                    ..a.clone()
                },
                Receipt {
                    sender_id: 2,
                    ..a.clone()
                },
            ] {
                assert!(Image::Delivered(invalid).persist(&mut tx).await.is_err());
            }
            tx.rollback().await?;
            sqlx::query("TRUNCATE pg_temp.privchat_message_delivery_receipts")
                .execute(&pool)
                .await?;
        }
        Ok(())
    }
}

#[test]
fn snowflake_first_messages_share_a_sequence_but_do_not_serialize_receipts() {
    // Every first message in a new millisecond has the same worker and sequence.
    let ids = (1..=512u64).map(|ms| (ms << 22) | (33 << 12));
    for table in [&RECEIPTS, &CHANNELS] {
        let locks: std::collections::HashSet<_> = ids
            .clone()
            .map(|id| std::ptr::from_ref(id_lock(table, id)))
            .collect();
        assert!(locks.len() > 300);
        let first = ids.clone().next().unwrap();
        let held = id_lock(table, first).try_lock().unwrap();
        assert!(id_lock(table, first).try_lock().is_err());
        drop(held);
        assert!(id_lock(table, first).try_lock().is_ok());
    }
}
