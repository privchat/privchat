//! Delivery notification leases are transient dispatch state, never Raft inputs.
use anyhow::{ensure, Result};
use bincode::Options;
use privchat_internal::directory_link::moderation::Remote;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub struct Notice {
    pub server_message_id: i64,
    pub sender_id: i64,
    pub recipient_user_id: i64,
    pub channel_id: i64,
    pub delivered_at: i64,
    pub notify_pts: i64,
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Claim,
    Finish(Uuid, Vec<i64>),
}

#[derive(Serialize, Deserialize)]
pub struct Batch {
    pub id: Uuid,
    pub rows: Vec<Notice>,
}

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(2048)
        .reject_trailing_bytes()
}

pub async fn remote(link: &Remote<'_>, request: Request) -> Result<Batch> {
    let reply = link.notices(&codec().serialize(&request)?).await?;
    ensure!(reply.first() == Some(&1), "notification queue unavailable");
    decode_batch(&reply[1..], request)
}

pub async fn remote_standalone(link: &Remote<'_>, request: Request) -> Result<Batch> {
    let reply = link
        .standalone_notices(&codec().serialize(&request)?)
        .await?;
    ensure!(
        reply.starts_with(&[1, 85]),
        "standalone notification queue unavailable"
    );
    decode_batch(&reply[2..], request)
}

pub(crate) async fn serve_standalone(
    conn: &mut sqlx::PgConnection,
    owner: Uuid,
    data: &[u8],
) -> Result<Vec<u8>> {
    let batch = execute_in(conn, owner, codec().deserialize(data)?).await?;
    let mut reply = vec![1, 85];
    codec().serialize_into(&mut reply, &batch)?;
    Ok(reply)
}

fn decode_batch(data: &[u8], request: Request) -> Result<Batch> {
    let batch: Batch = codec().deserialize(data)?;
    ensure!(
        !batch.id.is_nil() && batch.rows.len() <= 32,
        "invalid notification batch"
    );
    if let Request::Finish(id, _) = request {
        ensure!(
            id == batch.id && batch.rows.is_empty(),
            "wrong notification confirmation"
        );
    }
    Ok(batch)
}

pub(crate) async fn serve(pool: &PgPool, owner: Uuid, data: &[u8]) -> Result<Vec<u8>> {
    let batch = execute(pool, owner, codec().deserialize(data)?).await?;
    let mut reply = vec![1];
    codec().serialize_into(&mut reply, &batch)?;
    Ok(reply)
}

pub async fn execute(pool: &PgPool, owner: Uuid, request: Request) -> Result<Batch> {
    execute_in(&mut *pool.acquire().await?, owner, request).await
}

async fn execute_in(pool: &mut sqlx::PgConnection, owner: Uuid, request: Request) -> Result<Batch> {
    match request {
        Request::Claim => {
            let id = Uuid::new_v4();
            // Expired notices consume a bounded slot for cleanup but are never routed.
            let rows=sqlx::query_as::<_,Notice>(r#"
                WITH pending AS (
                    SELECT server_message_id, delivered_at > (extract(epoch from statement_timestamp())*1000)::bigint-86400000 AS live
                    FROM privchat_message_delivery_receipts
                    WHERE receipt_type='delivered' AND notify_due <= (extract(epoch from statement_timestamp())*1000)::bigint
                    ORDER BY notify_due,server_message_id LIMIT 32 FOR UPDATE SKIP LOCKED
                ), claimed AS (
                    UPDATE privchat_message_delivery_receipts r SET
                        notify_batch=CASE WHEN p.live THEN $1::uuid END,
                        notify_owner=CASE WHEN p.live THEN $2::uuid END,
                        notify_due=CASE WHEN p.live THEN (extract(epoch from statement_timestamp())*1000)::bigint+30000 END,
                        notify_attempts=notify_attempts+1
                    FROM pending p WHERE r.server_message_id=p.server_message_id
                        AND r.receipt_type='delivered'
                    RETURNING r.*
                ) SELECT server_message_id,sender_id,recipient_user_id,channel_id,delivered_at,notify_pts
                  FROM claimed WHERE notify_batch IS NOT NULL
            "#).bind(id).bind(owner).fetch_all(pool).await?;
            Ok(Batch { id, rows })
        }
        Request::Finish(id, mut sent) => {
            ensure!(
                !id.is_nil() && sent.len() <= 32,
                "invalid notification completion"
            );
            sent.sort_unstable();
            ensure!(
                sent.iter().all(|n| *n > 0) && sent.windows(2).all(|w| w[0] != w[1]),
                "invalid notification IDs"
            );
            let done=sqlx::query(r#"
                UPDATE privchat_message_delivery_receipts SET
                    notify_batch=NULL, notify_owner=NULL,
                    notify_sent=CASE WHEN server_message_id=ANY($3) THEN (extract(epoch from statement_timestamp())*1000)::bigint END,
                    notify_due=CASE WHEN NOT (server_message_id=ANY($3))
                        THEN (extract(epoch from statement_timestamp())*1000)::bigint+(1000 << least(notify_attempts,10)) END
                WHERE receipt_type='delivered' AND notify_batch=$1 AND notify_owner=$2
                    AND notify_due>(extract(epoch from statement_timestamp())*1000)::bigint
            "#).bind(id).bind(owner).bind(sent).execute(pool).await?;
            ensure!(done.rows_affected() > 0, "expired notification lease");
            Ok(Batch { id, rows: vec![] })
        }
    }
}
