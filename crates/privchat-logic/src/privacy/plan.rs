//! Ordered privacy plans. Only the account projection mutates user rows.
use super::{PrivacySettingsUpdate, UserPrivacySettings};
use crate::identity::account::Account;
use anyhow::{ensure, Result};
use privchat_internal::directory_link::moderation::Remote;
use serde_json::Value;

const MAX_REPLY: usize = 64 * 1024;
const HEADER: usize = 11;

fn bits(update: &PrivacySettingsUpdate) -> (u8, u8) {
    let mut mask = 0;
    let mut values = 0;
    for (i, value) in [
        update.allow_add_by_group,
        update.allow_add_by_card,
        update.allow_search_by_phone,
        update.allow_search_by_username,
        update.allow_search_by_email,
        update.allow_search_by_qrcode,
        update.allow_view_by_non_friend,
        update.allow_receive_message_from_non_friend,
    ]
    .into_iter()
    .enumerate()
    {
        if let Some(on) = value {
            mask |= 1 << i;
            values |= u8::from(on) << i;
        }
    }
    (mask, values)
}

fn fields(mask: u8, values: u8) -> PrivacySettingsUpdate {
    let field = |bit: u8| (mask & bit != 0).then_some(values & bit != 0);
    PrivacySettingsUpdate {
        allow_add_by_group: field(1),
        allow_add_by_card: field(2),
        allow_search_by_phone: field(4),
        allow_search_by_username: field(8),
        allow_search_by_email: field(16),
        allow_search_by_qrcode: field(32),
        allow_view_by_non_friend: field(64),
        allow_receive_message_from_non_friend: field(128),
    }
}

fn patch(mask: u8, values: u8) -> Value {
    fields(mask, values).to_patch_json()
}

pub(crate) async fn commit(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: i64,
    mask: u8,
    values: u8,
) -> Result<Vec<u8>> {
    ensure!(user > 0 && values & !mask == 0, "invalid privacy command");
    let settings = super::patch(tx, user as u64, fields(mask, values)).await?;
    let mut reply = vec![if settings.is_some() { 1 } else { 2 }];
    reply.extend_from_slice(&user.to_be_bytes());
    reply.extend_from_slice(&[
        mask,
        values,
        settings.as_ref().map_or(0, UserPrivacySettings::flags),
    ]);
    Ok(reply)
}

pub async fn standalone(
    link: &Remote<'_>,
    user: u64,
    update: &PrivacySettingsUpdate,
) -> Result<Option<UserPrivacySettings>> {
    let (mask, values) = bits(update);
    Ok(link
        .privacy_write(i64::try_from(user)?, mask, values)
        .await?
        .map(|flags| UserPrivacySettings::from_flags(user, flags)))
}

type Snapshot = (i64, i64, i64, Value);

async fn snapshot(pool: &sqlx::PgPool, user: i64, mask: u8, values: u8) -> Result<Option<Snapshot>> {
    ensure!(user > 0 && values & !mask == 0, "invalid privacy plan");
    // One primary snapshot. Sequence gaps after a failed proposal are harmless.
    let row: Option<(i64, i64, i64, Value)> = sqlx::query_as(
        "SELECT sync_version, nextval('public.privchat_user_entity_sync_version_seq'),
                public.now_millis(), COALESCE(privacy_settings, '{}'::jsonb) || $2::jsonb
         FROM public.privchat_users WHERE user_id=$1",
    )
    .bind(user)
    .bind(patch(mask, values))
    .fetch_optional(pool)
    .await?;
    if let Some((previous, next, at, settings)) = &row {
        ensure!(
            *previous > 0 && next > previous && *at > 0 && settings.is_object(),
            "invalid privacy predecessor"
        );
    }
    Ok(row)
}

/// Called under the same account ordering guard as method 22.
pub async fn embedded(
    pool: &sqlx::PgPool,
    user: u64,
    update: &PrivacySettingsUpdate,
) -> Result<Option<(Account, UserPrivacySettings)>> {
    let (mask, values) = bits(update);
    let id = i64::try_from(user)?;
    let Some((previous, next, at, stored)) = snapshot(pool, id, mask, values).await? else {
        return Ok(None);
    };
    let settings = UserPrivacySettings::from_stored(user, Some(stored.clone()))?;
    let change = Account::privacy_change(id, previous, next, at, stored)?;
    Ok(Some((change, settings)))
}

/// Standalone writes commit only after validating the complete merged document.
pub async fn write(
    pool: &sqlx::PgPool,
    user: u64,
    update: PrivacySettingsUpdate,
) -> Result<Option<UserPrivacySettings>> {
    ensure!(user > 0, "invalid privacy subject");
    let mut tx = pool.begin().await?;
    let result = super::patch(&mut tx, user, update).await?;
    tx.commit().await?;
    Ok(result)
}

pub(crate) async fn prepare(
    pool: &sqlx::PgPool,
    user: i64,
    mask: u8,
    values: u8,
) -> Result<Vec<u8>> {
    let row = snapshot(pool, user, mask, values).await?;
    let mut reply = vec![if row.is_some() { 1 } else { 2 }];
    reply.extend_from_slice(&user.to_be_bytes());
    reply.extend_from_slice(&[mask, values]);
    if let Some((previous, next, at, settings)) = row {
        UserPrivacySettings::from_stored(user as u64, Some(settings.clone()))?;
        for n in [previous, next, at] {
            reply.extend_from_slice(&n.to_be_bytes());
        }
        serde_json::to_writer(&mut reply, &settings)?;
        ensure!(reply.len() <= MAX_REPLY, "oversized privacy plan");
    }
    Ok(reply)
}

fn decode(
    reply: &[u8],
    user: i64,
    mask: u8,
    values: u8,
) -> Result<Option<(Account, UserPrivacySettings)>> {
    ensure!(
        (HEADER..=MAX_REPLY).contains(&reply.len())
            && reply[1..9] == user.to_be_bytes()
            && reply[9..HEADER] == [mask, values],
        "privacy plan mismatch"
    );
    if reply[0] == 2 && reply.len() == HEADER {
        return Ok(None);
    }
    ensure!(
        reply[0] == 1 && reply.len() > HEADER + 24,
        "invalid privacy response"
    );
    let number = |offset: usize| i64::from_be_bytes(reply[offset..offset + 8].try_into().unwrap());
    let stored: Value = serde_json::from_slice(&reply[HEADER + 24..])?;
    let settings = UserPrivacySettings::from_stored(user as u64, Some(stored.clone()))?;
    let required = patch(mask, values);
    ensure!(
        required
            .as_object()
            .unwrap()
            .iter()
            .all(|(key, value)| stored.get(key) == Some(value)),
        "privacy patch mismatch"
    );
    let change = Account::privacy_change(user, number(11), number(19), number(27), stored)?;
    Ok(Some((change, settings)))
}

pub async fn remote(
    link: &Remote<'_>,
    user: u64,
    update: &PrivacySettingsUpdate,
) -> Result<Option<(Account, UserPrivacySettings)>> {
    let user = i64::try_from(user)?;
    let (mask, values) = bits(update);
    let reply = link.privacy_plan(user, mask, values).await?;
    decode(&reply, user, mask, values)
}

#[test]
fn privacy_plan_rejects_mismatched_or_unusable_deltas() -> Result<()> {
    let mut bytes = vec![1];
    bytes.extend_from_slice(&9_i64.to_be_bytes());
    bytes.extend_from_slice(&[128, 0]);
    for n in [3_i64, 4, 5] {
        bytes.extend_from_slice(&n.to_be_bytes());
    }
    bytes.extend_from_slice(br#"{"allow_receive_message_from_non_friend":false}"#);
    assert!(decode(&bytes, 9, 128, 0)?.is_some());
    for len in 0..bytes.len() {
        assert!(decode(&bytes[..len], 9, 128, 0).is_err());
    }
    assert!(decode(&bytes, 10, 128, 0).is_err());
    assert!(decode(&bytes, 9, 1, 0).is_err());
    bytes[10] = 128;
    assert!(decode(&bytes, 9, 128, 128).is_err());
    let mut omitted = bytes[..HEADER + 24].to_vec();
    omitted.extend_from_slice(b"{}");
    assert!(decode(&omitted, 9, 128, 128).is_err());
    bytes[10] = 0;
    bytes[19..27].copy_from_slice(&3_i64.to_be_bytes());
    assert!(decode(&bytes, 9, 128, 0).is_err());
    bytes[0] = 2;
    assert!(decode(&bytes, 9, 128, 0).is_err());
    assert!(decode(&bytes[..HEADER], 9, 128, 0)?.is_none());
    Ok(())
}
