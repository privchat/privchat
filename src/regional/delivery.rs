//! First direct-delivery ACK is part of the channel history. Replaying it
//! never contacts a live session or emits a second notification.
use super::*;
use crate::repository::MessageDeliveryReceiptRecord as Receipt;
use sqlx::PgPool;

static RECEIPTS: [Mutex<()>; 1024] = [const { Mutex::const_new(()) }; 1024];

pub(super) fn validate(r: &Receipt) -> Result<()> {
    ensure!(
        [
            r.channel_id,
            r.server_message_id,
            r.sender_id,
            r.recipient_user_id,
            r.delivered_at
        ]
        .into_iter()
        .all(|id| (1..=i64::MAX as u64).contains(&id))
            && r.sender_id != r.recipient_user_id,
        "invalid delivery receipt"
    );
    // Session IDs are opaque u64 bit patterns, stored as signed bigint.
    Ok(())
}

use privchat_logic::proposal::plan_delivery as plan;

pub(crate) async fn record(
    pool: &PgPool,
    channel: Option<u64>,
    message: u64,
    peer: u64,
    session: u64,
    at: u64,
) -> Result<Option<Receipt>> {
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
    let Some(r) = plan(pool, message, peer, session, at).await? else {
        return Ok(None);
    };
    ensure!(
        channel.is_none_or(|ch| ch == r.channel_id),
        "dispatch channel mismatch"
    );
    Image::Delivered(r.clone()).submit_projected().await?;
    // A previous proposal may have completed after an ambiguous timeout.
    let won = proposal::delivery_won(pool, &r).await?;
    Ok(won.then_some(r))
}

#[cfg(test)]
mod tests {
    use super::*;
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
             CREATE TEMP TABLE privchat_messages(message_id bigint,channel_id bigint,sender_id bigint);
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
