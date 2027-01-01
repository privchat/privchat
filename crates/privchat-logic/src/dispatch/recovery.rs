//! One-shot administrative timeline hints, scoped to the current writer.
use super::{Error, RecoveryAudit, Store};
use anyhow::{ensure, Result};
use privchat_internal::directory_link::moderation::Remote;
use uuid::Uuid;

fn validate(data: &[u8]) -> Result<(Uuid, i64, i64)> {
    ensure!(
        matches!((data.first(), data.len()), (Some(1), 56) | (Some(2), 37)),
        "invalid recovery operation"
    );
    let id = Uuid::from_slice(&data[1..17])?;
    let event = i64::from_be_bytes(data[17..25].try_into()?);
    let user = i64::from_be_bytes(data[25..33].try_into()?);
    ensure!(
        !id.is_nil() && event > 0 && user > 0,
        "invalid recovery target"
    );
    if data[0] == 1 {
        ensure!(
            data[33..].starts_with(b"sha256:")
                && data[40..]
                    .iter()
                    .all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f')),
            "invalid audit fingerprint"
        );
    } else {
        ensure!(
            i32::from_be_bytes(data[33..].try_into()?) >= 0,
            "invalid notification count"
        );
    }
    Ok((id, event, user))
}

pub(crate) async fn serve(
    conn: &mut sqlx::PgConnection,
    regional: bool,
    data: &[u8],
) -> Result<Vec<u8>> {
    let (id, event, user) = validate(data)?;
    let mut out = Vec::with_capacity(51);
    out.extend([1, 92 + regional as u8]);
    out.extend_from_slice(&data[..33]);
    let result = if data[0] == 1 {
        Store::claim_hint_in(conn, id, event, user, std::str::from_utf8(&data[33..])?)
            .await
            .map(|(row, fresh)| {
                out.extend([2, fresh as u8]);
                out.extend(row.channel_id.to_be_bytes());
                out.extend(row.wire_channel_type.to_be_bytes());
                out.extend(row.notified_sessions.unwrap_or(-1).to_be_bytes());
            })
    } else {
        Store::finish_hint_in(
            conn,
            id,
            event,
            user,
            i32::from_be_bytes(data[33..].try_into()?),
        )
        .await
        .map(|_| {
            out.push(2);
            out.extend_from_slice(&data[33..]);
        })
    };
    match result {
        Ok(()) => {}
        Err(Error::NotFound(_)) => out.push(0),
        Err(Error::Duplicate(_)) => out.push(1),
        Err(e) => return Err(e.into()),
    }
    Ok(out)
}

fn invalid() -> Error {
    Error::Database("invalid recovery exchange".into())
}
fn decode(
    regional: bool,
    data: &[u8],
    reply: &[u8],
) -> super::Result<Option<(RecoveryAudit, bool)>> {
    if reply.len() < 36 || reply[..2] != [1, 92 + regional as u8] || reply[2..35] != data[..33] {
        return Err(invalid());
    }
    match (reply[35], data[0], reply.len()) {
        (0, _, 36) => Err(Error::NotFound("recovery target unavailable".into())),
        (1, _, 36) => Err(Error::Duplicate("recovery request conflict".into())),
        (2, 2, 40) if reply[36..] == data[33..] => Ok(None),
        (2, 1, 51) => {
            let fresh = reply[36];
            let channel_id = i64::from_be_bytes(reply[37..45].try_into().unwrap());
            let wire_channel_type = i16::from_be_bytes(reply[45..47].try_into().unwrap());
            let count = i32::from_be_bytes(reply[47..].try_into().unwrap());
            if fresh > 1
                || channel_id <= 0
                || !matches!(wire_channel_type, 1 | 2)
                || count < -1
                || (fresh == 1 && count != -1)
            {
                return Err(invalid());
            }
            Ok(Some((
                RecoveryAudit {
                    event_id: i64::from_be_bytes(data[17..25].try_into().unwrap()),
                    user_id: i64::from_be_bytes(data[25..33].try_into().unwrap()),
                    channel_id,
                    wire_channel_type,
                    notified_sessions: (count >= 0).then_some(count),
                },
                fresh == 1,
            )))
        }
        _ => Err(invalid()),
    }
}

async fn exchange(
    link: &Remote<'_>,
    regional: bool,
    id: Uuid,
    event: i64,
    user: i64,
    op: u8,
    tail: &[u8],
) -> super::Result<Option<(RecoveryAudit, bool)>> {
    let mut data = Vec::with_capacity(56);
    data.push(op);
    data.extend(id.as_bytes());
    data.extend(event.to_be_bytes());
    data.extend(user.to_be_bytes());
    data.extend_from_slice(tail);
    validate(&data).map_err(|_| invalid())?;
    let reply = link
        .dispatch_recovery(regional, &data)
        .await
        .map_err(|e| Error::Database(e.to_string()))?;
    decode(regional, &data, &reply)
}

pub async fn claim(
    link: &Remote<'_>,
    regional: bool,
    id: Uuid,
    event: i64,
    user: i64,
    fp: &str,
) -> super::Result<(RecoveryAudit, bool)> {
    exchange(link, regional, id, event, user, 1, fp.as_bytes())
        .await?
        .ok_or_else(invalid)
}
pub async fn finish(
    link: &Remote<'_>,
    regional: bool,
    id: Uuid,
    event: i64,
    user: i64,
    count: i32,
) -> super::Result<()> {
    exchange(link, regional, id, event, user, 2, &count.to_be_bytes())
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_target_and_result() {
        let mut data = vec![1; 33];
        data.extend_from_slice(b"sha256:0123456789abcdef");
        assert!(validate(&data).is_ok());
        data[40] = b'A';
        assert!(validate(&data).is_err());
        data.truncate(33);
        data[0] = 2;
        data.extend(3i32.to_be_bytes());
        assert!(validate(&data).is_ok());
        let mut reply = vec![1, 93];
        reply.extend_from_slice(&data[..33]);
        reply.push(2);
        reply.extend(3i32.to_be_bytes());
        assert!(decode(true, &data, &reply).is_ok());
        for pos in [0, 1, 2, 3, 19, 27, 35, 39] {
            reply[pos] ^= 1;
            assert!(decode(true, &data, &reply).is_err());
            reply[pos] ^= 1;
        }
        reply.push(0);
        assert!(decode(true, &data, &reply).is_err());
        data[33] = 255;
        assert!(validate(&data).is_err());
    }
}
