//! First direct delivery. Regional planning and winner checks are read-only.
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use privchat_internal::timeline::{DeliveryCheck, MessageDeliveryReceiptRecord as Receipt};
use sqlx::PgPool;

/// Only standalone may insert here. Regional writes go through Image::Delivered.
pub async fn standalone(
    pool: &PgPool,
    q: DeliveryCheck,
    channel: Option<u64>,
) -> Result<Option<Receipt>> {
    insert(&mut *pool.acquire().await?, q, channel).await
}

async fn insert(
    pool: &mut sqlx::PgConnection,
    q: DeliveryCheck,
    channel: Option<u64>,
) -> Result<Option<Receipt>> {
    ensure!(channel != Some(0), "invalid channel");
    q.check()?;
    ensure!(q.expected.is_none(), "unexpected delivery confirmation");
    let inserted=sqlx::query_as::<_,(i64,i64)>(r#"
        INSERT INTO privchat_message_delivery_receipts
            (server_message_id,receipt_type,channel_id,sender_id,recipient_user_id,ack_session_id,delivered_at,notify_pts,notify_due)
        SELECT m.message_id,'delivered',m.channel_id,m.sender_id,$2,$3,$4,m.pts,(extract(epoch from statement_timestamp())*1000)::bigint
        FROM privchat_messages m JOIN privchat_channels c USING(channel_id)
        WHERE m.message_id=$1 AND c.channel_type=0 AND m.sender_id<>$2
          AND ($5::bigint IS NULL OR m.channel_id=$5)
          AND ((c.direct_user1_id=m.sender_id AND c.direct_user2_id=$2)
            OR (c.direct_user2_id=m.sender_id AND c.direct_user1_id=$2))
        ON CONFLICT (server_message_id,receipt_type) DO NOTHING
        RETURNING channel_id,sender_id
    "#).bind(q.message).bind(q.peer).bind(q.session as i64).bind(q.at)
    .bind(channel.map(i64::try_from).transpose()?).fetch_optional(pool).await?;
    inserted
        .map(|(ch, sender)| q.receipt(ch, sender))
        .transpose()
}

pub async fn lookup(pool: &PgPool, q: DeliveryCheck) -> Result<Option<Receipt>> {
    q.check()?;
    if let Some((channel, sender)) = q.expected {
        let r = q.receipt(channel, sender)?;
        Ok(crate::proposal::delivery_won(pool, &r).await?.then_some(r))
    } else {
        crate::proposal::plan_delivery(
            pool,
            q.message as u64,
            q.peer as u64,
            q.session,
            q.at as u64,
        )
        .await
    }
}

#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(96)
        .reject_trailing_bytes()
}
#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, q: DeliveryCheck) -> Result<Vec<u8>> {
    let row = lookup(pool, q)
        .await?
        .map(|r| (r.channel_id as i64, r.sender_id as i64));
    let mut data = vec![1];
    codec().serialize_into(&mut data, &(q, row))?;
    Ok(data)
}

#[cfg(feature = "directory-link")]
fn decode(data: &[u8], q: DeliveryCheck) -> Result<Option<Receipt>> {
    ensure!(
        data.first() == Some(&1) && data.len() <= 97,
        "delivery query unavailable"
    );
    let (echo, row): (DeliveryCheck, Option<(i64, i64)>) = codec().deserialize(&data[1..])?;
    ensure!(echo == q, "delivery response mismatch");
    row.map(|(channel, sender)| q.receipt(channel, sender))
        .transpose()
}

#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    q: DeliveryCheck,
) -> Result<Option<Receipt>> {
    decode(&link.delivery(q).await?, q)
}

#[cfg(all(test, feature = "directory-link"))]
#[test]
fn moderation_delivery_binds_reply_to_session_timestamp_and_participants() -> Result<()> {
    let q = DeliveryCheck {
        message: 4,
        peer: 2,
        session: u64::MAX,
        at: 88,
        expected: Some((3, 1)),
    };
    let mut data = vec![1];
    codec().serialize_into(&mut data, &(q, q.expected))?;
    assert_eq!(decode(&data, q)?, Some(q.receipt(3, 1)?));
    for wrong in [
        DeliveryCheck {
            expected: None,
            ..q
        },
        DeliveryCheck { session: 0, ..q },
        DeliveryCheck { at: 89, ..q },
    ] {
        assert!(decode(&data, wrong).is_err());
    }
    assert!(decode(&[0], q).is_err());
    data.push(0);
    assert!(decode(&data, q).is_err());
    let mut wrong = vec![1];
    codec().serialize_into(&mut wrong, &(q, Some((3_i64, 5_i64))))?;
    assert!(decode(&wrong, q).is_err());
    Ok(())
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve_standalone(
    conn: &mut sqlx::PgConnection,
    q: DeliveryCheck,
    channel: Option<u64>,
) -> Result<Vec<u8>> {
    let row = insert(conn, q, channel)
        .await?
        .map(|r| (r.channel_id as i64, r.sender_id as i64));
    let mut data = vec![1, 84];
    codec().serialize_into(&mut data, &(q, channel, row))?;
    Ok(data)
}

#[cfg(feature = "directory-link")]
pub async fn remote_standalone(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    q: DeliveryCheck,
    channel: Option<u64>,
) -> Result<Option<Receipt>> {
    let data = link.record_delivery(q, channel).await?;
    ensure!(
        data.starts_with(&[1, 84]) && data.len() <= 98,
        "delivery write unavailable"
    );
    let (echo, target, row): (DeliveryCheck, Option<u64>, Option<(i64, i64)>) =
        codec().deserialize(&data[2..])?;
    ensure!(echo == q && target == channel, "delivery write mismatch");
    row.map(|(ch, sender)| {
        ensure!(
            channel.is_none_or(|v| v == ch as u64),
            "wrong delivery channel"
        );
        q.receipt(ch, sender)
    })
    .transpose()
}
