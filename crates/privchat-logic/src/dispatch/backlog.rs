//! Bounded event counts. A saturated sample is a lower bound, never a full scan.
use anyhow::Result;

pub async fn sample(pool: &sqlx::PgPool) -> Result<(u16, u64)> {
    let (count, age): (i64, i64) = sqlx::query_as(
        "SELECT count(*), GREATEST(0::bigint,
            floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint - min(created_at))
         FROM (
             SELECT created_at FROM privchat_message_dispatch_outbox
             WHERE status = 0 ORDER BY created_at LIMIT 1000
         ) AS pending",
    )
    .fetch_one(pool)
    .await?;
    Ok((count.try_into()?, age.try_into()?))
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &sqlx::PgPool, regional: bool) -> Result<Vec<u8>> {
    let (count, age) = sample(pool).await?;
    let mut reply = Vec::with_capacity(12);
    reply.extend([1, if regional { 97 } else { 96 }]);
    reply.extend(count.to_be_bytes());
    reply.extend(age.to_be_bytes());
    Ok(reply)
}

#[cfg(any(feature = "directory-link", test))]
fn decode(reply: &[u8], regional: bool) -> Result<(u16, u64)> {
    anyhow::ensure!(
        reply.len() == 12 && reply[..2] == [1, if regional { 97 } else { 96 }],
        "invalid backlog reply"
    );
    let count = u16::from_be_bytes(reply[2..4].try_into()?);
    let age = u64::from_be_bytes(reply[4..].try_into()?);
    anyhow::ensure!(
        count <= 1000 && age <= i64::MAX as u64 && (count > 0 || age == 0),
        "invalid backlog sample"
    );
    Ok((count, age))
}

#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    regional: bool,
) -> Result<(u16, u64)> {
    decode(&link.dispatch_backlog(regional).await?, regional)
}

#[test]
fn sample_checks_shape_mode_and_bounds() {
    for regional in [false, true] {
        for (count, age, valid) in [
            (0u16, 0u64, true),
            (0, 1, false),
            (1, 0, true),
            (1000, i64::MAX as u64, true),
            (1001, 0, false),
            (1, u64::MAX, false),
        ] {
            let mut reply = vec![1, if regional { 97 } else { 96 }];
            reply.extend(count.to_be_bytes());
            reply.extend(age.to_be_bytes());
            assert_eq!(decode(&reply, regional).is_ok(), valid);
            assert!(decode(&reply, !regional).is_err());
            assert!(decode(&reply[..11], regional).is_err());
            reply.push(0);
            assert!(decode(&reply, regional).is_err());
        }
    }
}
