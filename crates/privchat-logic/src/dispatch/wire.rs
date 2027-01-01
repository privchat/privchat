//! Only lease identity and outcomes cross the link. Never replay a lost reply.
use super::{Completion, Store, MAX_ATTEMPTS};
use anyhow::{ensure, Result};
use bincode::Options;
use privchat_internal::directory_link::moderation::Remote;
use uuid::Uuid;

pub(crate) async fn verify(pool: &sqlx::PgPool) -> Result<()> {
    let allowed:bool=sqlx::query_scalar("SELECT
        has_table_privilege('privchat_message_dispatch_recipient','SELECT')
        AND has_table_privilege('privchat_message_dispatch_outbox','SELECT')
        AND (SELECT bool_and(has_column_privilege('privchat_message_dispatch_recipient',col,'UPDATE'))
             FROM unnest(ARRAY['state','last_error','next_attempt_at','lease_owner','lease_until']) AS cols(col))
        AND (SELECT bool_and(has_column_privilege('privchat_message_dispatch_outbox',col,'UPDATE'))
             FROM unnest(ARRAY['status','dispatched_at']) AS cols(col))").fetch_one(pool).await?;
    ensure!(allowed, "missing dispatch completion privileges");
    Ok(())
}

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(108000)
        .reject_trailing_bytes()
}

fn decode(data: &[u8]) -> Result<Vec<Completion<'_>>> {
    ensure!(
        (63..=108000).contains(&data.len()) && data[..16] != [0; 16],
        "invalid dispatch batch"
    );
    ensure!(
        (1..=100).contains(&u64::from_be_bytes(data[16..24].try_into()?)),
        "invalid dispatch count"
    );
    let rows: Vec<Completion<'_>> = codec().deserialize(&data[16..])?;
    for row in &rows {
        ensure!(
            row.event_id > 0
                && row.user_id > 0
                && (1..=MAX_ATTEMPTS).contains(&row.attempts)
                && (0..=3).contains(&row.state)
                && (row.state != 0 || row.attempts < MAX_ATTEMPTS)
                && row.retry_at >= 0
                && row.error.is_none_or(|e| e.len() <= 1024),
            "invalid dispatch outcome"
        );
    }
    Ok(rows)
}

pub(crate) async fn serve(
    tx: &mut sqlx::PgConnection,
    regional: bool,
    data: &[u8],
) -> Result<Vec<u8>> {
    let rows = decode(data)?;
    let updated = Store::complete_in(tx, &rows).await?;
    let mut reply = vec![1, if regional { 87 } else { 86 }];
    reply.extend_from_slice(&data[..16]);
    reply.extend(updated.into_iter().map(u8::from));
    Ok(reply)
}

fn results(reply: &[u8], regional: bool, id: Uuid, count: usize) -> Result<Vec<bool>> {
    ensure!(
        reply.len() == 18 + count
            && reply[..2] == [1, if regional { 87 } else { 86 }]
            && &reply[2..18] == id.as_bytes()
            && reply[18..].iter().all(|v| *v <= 1),
        "dispatch confirmation mismatch"
    );
    Ok(reply[18..].iter().map(|v| *v == 1).collect())
}

pub async fn remote(
    link: &Remote<'_>,
    regional: bool,
    rows: &mut [Completion<'_>],
) -> Result<Vec<bool>> {
    ensure!((1..=100).contains(&rows.len()), "invalid dispatch count");
    for row in rows.iter_mut() {
        row.error = row.error.map(|e| &e[..e.floor_char_boundary(1024)]);
    }
    let id = Uuid::new_v4();
    let mut data = id.as_bytes().to_vec();
    codec().serialize_into(&mut data, rows)?;
    let reply = link.dispatch_complete(regional, &data).await?;
    results(&reply, regional, id, rows.len())
}

#[test]
fn bounded_dispatch_frames_bind_mode_batch_and_result_count() -> Result<()> {
    let id = Uuid::new_v4();
    let mut data = id.as_bytes().to_vec();
    let row = Completion {
        event_id: 1,
        user_id: 2,
        lease_token: 3,
        attempts: 1,
        state: 1,
        retry_at: 1,
        error: None,
    };
    codec().serialize_into(&mut data, &[row][..])?;
    assert_eq!(data.len(), 63);
    assert_eq!(decode(&data)?[0].lease_token, 3);
    data.push(0);
    assert!(decode(&data).is_err());
    data[16..24].fill(255);
    assert!(decode(&data).is_err());
    let mut reply = vec![1, 87];
    reply.extend_from_slice(id.as_bytes());
    reply.extend([1, 0]);
    assert_eq!(results(&reply, true, id, 2)?, [true, false]);
    assert!(results(&reply, false, id, 2).is_err());
    assert!(results(&reply, true, Uuid::new_v4(), 2).is_err());
    assert!(results(&reply, true, id, 1).is_err());
    reply[19] = 2;
    assert!(results(&reply, true, id, 2).is_err());
    Ok(())
}
