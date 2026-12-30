//! One field per record. Odd opcodes clear and even opcodes set the field.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};

#[derive(Serialize, Deserialize)]
pub struct Change {
    pub channel: i64,
    user: i64,
    op: u8,
    at: i64,
    version: i64,
}

impl Change {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.channel > 0
                && self.user > 0
                && (1..=6).contains(&self.op)
                && self.at > 0
                && self.version > 0,
            "invalid channel preference"
        );
        Ok(())
    }

    pub async fn preview(pool: &PgPool, channel: i64, user: i64, op: u8) -> Result<Option<Self>> {
        ensure!(
            channel > 0 && user > 0 && (1..=6).contains(&op),
            "invalid preference request"
        );
        let version:i64=sqlx::query_scalar("SELECT CASE WHEN COALESCE(CASE
 WHEN $3 <= 2 THEN u.is_hidden WHEN $3 <= 4 THEN u.is_pinned ELSE u.is_muted END,false) = $4
 THEN 0 ELSE nextval('privchat_channel_entity_sync_version_seq') END
 FROM privchat_channel_participants p JOIN privchat_channels c ON c.channel_id=p.channel_id
 LEFT JOIN privchat_user_channels u ON u.user_id=p.user_id AND u.channel_id=p.channel_id
 WHERE p.channel_id=$1 AND p.user_id=$2 AND p.left_at IS NULL AND (
 (c.channel_type=0 AND $2 IN (c.direct_user1_id,c.direct_user2_id)) OR
 (c.channel_type=1 AND EXISTS(SELECT 1 FROM privchat_group_members m WHERE m.group_id=c.group_id AND m.user_id=$2 AND m.left_at IS NULL)))")
 .bind(channel).bind(user).bind(i32::from(op)).bind(op%2==0).fetch_one(pool).await?;
        Ok((version != 0).then(|| Self {
            channel,
            user,
            op,
            at: chrono::Utc::now().timestamp_millis(),
            version,
        }))
    }

    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        self.validate()?;
        write(
            tx,
            self.channel,
            self.user,
            self.op,
            self.at,
            Some(self.version),
        )
        .await
    }
}

async fn write(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
    user: i64,
    op: u8,
    at: i64,
    version: Option<i64>,
) -> Result<()> {
    ensure!(
        channel > 0 && user > 0 && (1..=6).contains(&op),
        "invalid preference"
    );
    let result = sqlx::query(
        "INSERT INTO privchat_user_channels AS u
 (channel_id,user_id,is_hidden,is_pinned,is_muted,updated_at,sync_version)
 VALUES($1,$2,$3=2,$3=4,$3=6,$4,COALESCE($5,nextval('privchat_channel_entity_sync_version_seq')))
 ON CONFLICT(user_id,channel_id) DO UPDATE SET
 is_hidden=CASE WHEN $3<=2 THEN excluded.is_hidden ELSE u.is_hidden END,
 is_pinned=CASE WHEN $3 BETWEEN 3 AND 4 THEN excluded.is_pinned ELSE u.is_pinned END,
 is_muted=CASE WHEN $3>=5 THEN excluded.is_muted ELSE u.is_muted END,
 updated_at=excluded.updated_at,sync_version=excluded.sync_version
 WHERE ($5 IS NOT NULL AND u.sync_version < excluded.sync_version)
    OR ($5 IS NULL AND COALESCE(CASE WHEN $3<=2 THEN u.is_hidden
        WHEN $3<=4 THEN u.is_pinned ELSE u.is_muted END,false) <> ($3 IN (2,4,6)))",
    )
    .bind(channel)
    .bind(user)
    .bind(i32::from(op))
    .bind(at)
    .bind(version)
    .execute(&mut **tx)
    .await?;
    if version.is_some() && result.rows_affected() == 0 {
        // ON CONFLICT holds the row lock until the projection transaction ends.
        let same: bool = sqlx::query_scalar(
            "SELECT sync_version=$3 AND updated_at=$4 AND COALESCE(CASE
             WHEN $5<=2 THEN is_hidden WHEN $5<=4 THEN is_pinned ELSE is_muted END,false)=$6
             FROM privchat_user_channels WHERE channel_id=$1 AND user_id=$2",
        )
        .bind(channel)
        .bind(user)
        .bind(version)
        .bind(at)
        .bind(i32::from(op))
        .bind(op % 2 == 0)
        .fetch_one(&mut **tx)
        .await?;
        ensure!(same, "conflicting channel preference projection");
    }
    Ok(())
}

pub async fn standalone(pool: &PgPool, channel: i64, user: i64, op: u8) -> Result<()> {
    let mut tx = pool.begin().await?;
    write_standalone(&mut tx, channel, user, op).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn write_standalone(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
    user: i64,
    op: u8,
) -> Result<()> {
    ensure!(
        channel > 0 && user > 0 && (1..=6).contains(&op),
        "invalid preference"
    );
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS (
        SELECT 1 FROM privchat_channel_participants p
        JOIN privchat_channels c ON c.channel_id=p.channel_id
        WHERE p.channel_id=$1 AND p.user_id=$2 AND p.left_at IS NULL AND (
        (c.channel_type=0 AND $2 IN (c.direct_user1_id,c.direct_user2_id)) OR
        (c.channel_type=1 AND EXISTS(SELECT 1 FROM privchat_group_members m
            WHERE m.group_id=c.group_id AND m.user_id=$2 AND m.left_at IS NULL))))",
    )
    .bind(channel)
    .bind(user)
    .fetch_one(&mut **tx)
    .await?;
    ensure!(active, "inactive channel participant");
    if op == 1 {
        // Missing preferences are visible by default. An ordinary reopen
        // must not allocate a version or require pin and mute privileges.
        sqlx::query(
            "UPDATE privchat_user_channels SET is_hidden=false,updated_at=$3,
             sync_version=nextval('privchat_channel_entity_sync_version_seq')
             WHERE channel_id=$1 AND user_id=$2 AND is_hidden",
        )
        .bind(channel)
        .bind(user)
        .bind(chrono::Utc::now().timestamp_millis())
        .execute(&mut **tx)
        .await?;
        return Ok(());
    }
    write(
        tx,
        channel,
        user,
        op,
        chrono::Utc::now().timestamp_millis(),
        None,
    )
    .await
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, channel: i64, user: i64, op: u8) -> Result<Vec<u8>> {
    let plan = Change::preview(pool, channel, user, op).await?;
    let mut out = Vec::with_capacity(33);
    out.extend(channel.to_be_bytes());
    out.extend(user.to_be_bytes());
    out.push(op);
    if let Some(c) = plan {
        c.validate()?;
        out.extend(c.at.to_be_bytes());
        out.extend(c.version.to_be_bytes());
    }
    Ok(out)
}

#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    channel: i64,
    user: i64,
    op: u8,
) -> Result<Option<Change>> {
    let b = link.preference(channel, user, op).await?;
    decode(&b, channel, user, op)
}

#[cfg(feature = "directory-link")]
fn decode(b: &[u8], channel: i64, user: i64, op: u8) -> Result<Option<Change>> {
    ensure!(
        matches!(b.len(), 17 | 33)
            && b[..8] == channel.to_be_bytes()
            && b[8..16] == user.to_be_bytes()
            && b[16] == op,
        "invalid preference reply"
    );
    if b.len() == 17 {
        return Ok(None);
    }
    let c = Change {
        channel,
        user,
        op,
        at: i64::from_be_bytes(b[17..25].try_into()?),
        version: i64::from_be_bytes(b[25..].try_into()?),
    };
    c.validate()?;
    Ok(Some(c))
}

#[cfg(all(test, feature = "directory-link"))]
#[test]
fn preference_response_binds_request_and_version() -> Result<()> {
    let mut b = Vec::new();
    b.extend(7i64.to_be_bytes());
    b.extend(8i64.to_be_bytes());
    b.push(4);
    assert!(decode(&b, 7, 8, 4)?.is_none());
    assert!(decode(&b, 8, 7, 4).is_err());
    assert!(decode(&b, 7, 8, 3).is_err());
    b.extend(123i64.to_be_bytes());
    assert!(decode(&b, 7, 8, 4).is_err());
    b.extend(0i64.to_be_bytes());
    assert!(decode(&b, 7, 8, 4).is_err());
    b[32] = 42;
    assert_eq!(decode(&b, 7, 8, 4)?.unwrap().version, 42);
    b.push(0);
    assert!(decode(&b, 7, 8, 4).is_err());
    Ok(())
}
