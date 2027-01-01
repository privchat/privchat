//! Bounded grouped delivery claims. The authenticated lease supplies ownership.
use super::{ClaimedEvent, Payload, Store, MAX_ATTEMPTS};
use anyhow::{ensure, Result};
use bincode::Options;
use privchat_internal::directory_link::moderation::{Remote, MAX_COMMIT};
use uuid::Uuid;

const MAX: usize = 3 * MAX_COMMIT;
// Header plus at most 100 (user, attempt) pairs. SQL charges all other
// fixed fields, including the two array lengths, to each distinct event.
const BUDGET: i64 = (MAX - 2048) as i64;

pub(super) mod json {
    use serde::{Deserialize, Deserializer, Serializer};
    use serde_json::Value;
    pub fn serialize<S: Serializer>(value: &Value, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&serde_json::to_vec(value).map_err(serde::ser::Error::custom)?)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Value, D::Error> {
        serde_json::from_slice(&Vec::<u8>::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(MAX as u64)
}

fn header(regional: bool, event: i64, limit: u8, id: Uuid) -> [u8; 27] {
    let mut h = [0; 27];
    h[0] = 1;
    h[1] = if regional { 91 } else { 90 };
    h[2..10].copy_from_slice(&event.to_be_bytes());
    h[10] = limit;
    h[11..].copy_from_slice(id.as_bytes());
    h
}

fn encode(h: [u8; 27], token: i64, rows: &[ClaimedEvent]) -> Result<Vec<u8>> {
    let mut data = h.to_vec();
    data.extend(token.to_be_bytes());
    data.push(u8::try_from(rows.len())?);
    for row in rows {
        codec().serialize_into(&mut data, &(&row.payload, &row.users, &row.attempts))?;
        ensure!(data.len() <= MAX, "dispatch response exceeds budget");
    }
    Ok(data)
}

fn decode(
    data: &[u8],
    regional: bool,
    event: i64,
    limit: u8,
    id: Uuid,
) -> Result<Vec<ClaimedEvent>> {
    ensure!(
        (36..=MAX).contains(&data.len()) && data[..27] == header(regional, event, limit, id),
        "dispatch claim mismatch"
    );
    let token = i64::from_be_bytes(data[27..35].try_into()?);
    let count = data[35];
    ensure!(
        token > 0 && count <= limit,
        "invalid dispatch claim count or token"
    );
    let mut rows = Vec::with_capacity(count.into());
    let mut remaining = usize::from(limit);
    let mut previous = 0;
    let mut input = &data[36..];
    for _ in 0..count {
        let (payload, users, attempts): (Payload, Vec<i64>, Vec<i32>) =
            codec().deserialize_from(&mut input)?;
        ensure!(
            payload.event_id > previous
                && (event == 0 || payload.event_id == event)
                && !users.is_empty()
                && users.len() <= remaining
                && users.len() == attempts.len()
                && users[0] > 0
                && users.windows(2).all(|p| p[0] < p[1])
                && attempts.iter().all(|n| (1..=MAX_ATTEMPTS).contains(n)),
            "invalid dispatch claim rows"
        );
        previous = payload.event_id;
        remaining -= users.len();
        rows.push(ClaimedEvent {
            payload,
            users,
            attempts,
            lease_token: token,
        });
    }
    ensure!(input.is_empty(), "trailing dispatch bytes");
    Ok(rows)
}

pub(crate) async fn serve(
    tx: &mut sqlx::PgConnection,
    owner: Uuid,
    regional: bool,
    event: i64,
    limit: u8,
    id: Uuid,
) -> Result<Vec<u8>> {
    let token = ((Uuid::new_v4().as_u128() as i64) & i64::MAX).max(1);
    let rows = Store::claim_in(
        tx,
        &owner.to_string(),
        limit.into(),
        (event != 0).then_some(event),
        token,
        Some(BUDGET),
    )
    .await?;
    encode(header(regional, event, limit, id), token, &rows)
}

pub async fn remote(
    link: &Remote<'_>,
    regional: bool,
    event: Option<i64>,
    limit: i64,
) -> Result<Vec<ClaimedEvent>> {
    ensure!(
        event.is_none_or(|v| v > 0) && (1..=100).contains(&limit),
        "invalid dispatch claim scope"
    );
    let id = Uuid::new_v4();
    let event = event.unwrap_or_default();
    let limit = limit as u8;
    let reply = link.dispatch_claim(regional, event, limit, id).await?;
    decode(&reply, regional, event, limit, id)
}

#[test]
fn grouped_claim_binds_request_and_counts_recipients() -> Result<()> {
    let id = Uuid::new_v4();
    let mut row = ClaimedEvent {
        payload: Payload {
            event_id: 42,
            pts: 3,
            server_msg_id: 10,
            local_message_id: Some(-1),
            channel_id: 4,
            channel_type: 2,
            message_type: "text".into(),
            content: serde_json::json!({"text":"测试"}),
            server_timestamp: 9,
            sender_id: 2,
            event_schema_version: Some(1),
            canonical_event: Some(vec![0, 1, 255]),
        },
        users: vec![1, 2],
        attempts: vec![2, 3],
        lease_token: 7,
    };
    let frame = |limit, row: &ClaimedEvent| {
        encode(header(true, 42, limit, id), 7, std::slice::from_ref(row))
    };
    let mut data = frame(2, &row)?;
    let decoded = decode(&data, true, 42, 2, id)?;
    assert_eq!(decoded[0].payload.content, row.payload.content);
    assert_eq!(
        decoded[0].payload.canonical_event,
        row.payload.canonical_event
    );
    assert!(decode(&data, false, 42, 2, id).is_err());
    assert!(decode(&data, true, 42, 2, Uuid::new_v4()).is_err());
    assert!(decode(&frame(1, &row)?, true, 42, 1, id).is_err());
    data.push(0);
    assert!(decode(&data, true, 42, 2, id).is_err());
    row.users[1] = 1;
    assert!(decode(&frame(2, &row)?, true, 42, 2, id).is_err());
    row.users.pop();
    assert!(decode(&frame(2, &row)?, true, 42, 2, id).is_err());
    Ok(())
}
