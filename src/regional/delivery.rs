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

async fn plan(
    pool: &PgPool,
    message: u64,
    peer: u64,
    session: u64,
    at: u64,
) -> Result<Option<Receipt>> {
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT m.channel_id,m.sender_id FROM privchat_messages m
         JOIN privchat_channels c ON c.channel_id=m.channel_id
         WHERE m.message_id=$1 AND c.channel_type=0
         AND ((c.direct_user1_id=m.sender_id AND c.direct_user2_id=$2)
           OR (c.direct_user2_id=m.sender_id AND c.direct_user1_id=$2))
         AND m.sender_id<>$2 AND NOT EXISTS (
            SELECT 1 FROM privchat_message_delivery_receipts
            WHERE server_message_id=$1 AND receipt_type='delivered')",
    )
    .bind(i64::try_from(message)?)
    .bind(i64::try_from(peer)?)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(channel, sender)| Receipt {
        channel_id: channel as u64,
        sender_id: sender as u64,
        server_message_id: message,
        recipient_user_id: peer,
        ack_session_id: session,
        delivered_at: at,
    }))
}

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
    let won: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM privchat_message_delivery_receipts
         WHERE server_message_id=$1 AND receipt_type='delivered' AND ack_session_id=$2
         AND delivered_at=$3 AND recipient_user_id=$4 AND sender_id=$5 AND channel_id=$6)",
    )
    .bind(message as i64)
    .bind(session as i64)
    .bind(at as i64)
    .bind(peer as i64)
    .bind(r.sender_id as i64)
    .bind(r.channel_id as i64)
    .fetch_one(pool)
    .await?;
    Ok(won.then_some(r))
}

pub(super) async fn persist(tx: &mut Transaction<'_, Postgres>, r: &Receipt) -> Result<()> {
    // The source message must already be present in this partition's prefix.
    // Do not silently advance the projection on a missing or conflicting row.
    let inserted = sqlx::query(
        "INSERT INTO privchat_message_delivery_receipts
          (server_message_id,receipt_type,channel_id,sender_id,recipient_user_id,ack_session_id,delivered_at,created_at)
         SELECT m.message_id,'delivered',m.channel_id,m.sender_id,$4,$5,$6,$6
         FROM privchat_messages m JOIN privchat_channels c ON m.channel_id=c.channel_id
         WHERE m.message_id=$1 AND m.channel_id=$2 AND m.sender_id=$3 AND c.channel_type=0
         AND ((c.direct_user1_id=$3 AND c.direct_user2_id=$4)
           OR (c.direct_user2_id=$3 AND c.direct_user1_id=$4))
         ON CONFLICT (server_message_id,receipt_type) DO NOTHING")
        .bind(r.server_message_id as i64).bind(r.channel_id as i64).bind(r.sender_id as i64)
        .bind(r.recipient_user_id as i64).bind(r.ack_session_id as i64).bind(r.delivered_at as i64)
        .execute(&mut **tx).await?.rows_affected();
    if inserted == 0 {
        let same: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM privchat_message_delivery_receipts
             WHERE server_message_id=$1 AND receipt_type='delivered'
             AND channel_id=$2 AND sender_id=$3 AND recipient_user_id=$4)",
        )
        .bind(r.server_message_id as i64)
        .bind(r.channel_id as i64)
        .bind(r.sender_id as i64)
        .bind(r.recipient_user_id as i64)
        .fetch_one(&mut **tx)
        .await?;
        ensure!(
            same,
            "delivery receipt missing source or conflicting participants"
        );
    }
    Ok(())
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
