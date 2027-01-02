//! Provisioning is a single pair command, including a legacy Direct upgrade.
//! Existing per-user rows (especially hidden state) must never be overwritten.
use super::*;

use privchat_internal::relationship_record::Binding;
fn direct_row(row: sqlx::postgres::PgRow) -> sqlx::Result<Direct> {
    use sqlx::Row as _;
    Ok(Direct {
        channel_id: row.try_get("channel_id")?,
        created_at: row.try_get("created_at")?,
        create_source: row.try_get("create_source")?,
        create_source_id: row.try_get("create_source_id")?,
        sync_version: row.try_get("sync_version")?,
    })
}

/// Rebuild missing membership mirrors only from a trusted binding. Never
/// reopen a participant marked as having left or rewrite user preferences.
pub async fn ensure_assistant_participants(
    tx: &mut Transaction<'_, Postgres>,
    channel: i64,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO privchat_channel_participants(channel_id,user_id,role,joined_at)
         SELECT c.channel_id,p.uid,2,c.created_at FROM privchat_channels c
         CROSS JOIN LATERAL (VALUES (c.direct_user1_id),(c.direct_user2_id)) p(uid)
         WHERE c.channel_id=$1 AND c.channel_type=0 AND c.create_source=$2
         ON CONFLICT(channel_id,user_id) DO NOTHING",
    )
    .bind(channel)
    .bind(SOURCE)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub(super) async fn load_direct(
    tx: &mut Transaction<'_, Postgres>,
    [a, b]: [i64; 2],
) -> Result<Option<Direct>> {
    Ok(sqlx::query("SELECT channel_id,created_at,create_source,create_source_id,sync_version FROM privchat_channels
 WHERE channel_type=0 AND (direct_user1_id,direct_user2_id) IN (($1,$2),($2,$1)) FOR UPDATE")
 .bind(a).bind(b).try_map(direct_row).fetch_optional(&mut **tx).await?)
}

pub(super) async fn persist(
    binding: &Binding,
    tx: &mut Transaction<'_, Postgres>,
    pair: [i64; 2],
) -> Result<()> {
    let [a, b] = pair;
    let assistant = if binding.owner == a { b } else { a };
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(assistant)
        .execute(&mut **tx)
        .await?;
    let current = load_direct(tx, pair).await?;
    let d = &binding.direct;
    if current.as_ref() != Some(d) {
        ensure!(
            current == binding.previous,
            "assistant Direct precondition failed"
        );
        if current.is_some() {
            sqlx::query("UPDATE privchat_channels SET create_source=$2,create_source_id=$3,sync_version=$4 WHERE channel_id=$1")
 .bind(d.channel_id).bind(&d.create_source).bind(&d.create_source_id).bind(d.sync_version).execute(&mut **tx).await?;
        } else {
            sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id,create_source,create_source_id,created_at,updated_at,sync_version)
 VALUES($1,0,$2,$3,$4,$5,$6,$6,$7)").bind(d.channel_id).bind(a).bind(b).bind(&d.create_source).bind(&d.create_source_id).bind(d.created_at).bind(d.sync_version).execute(&mut **tx).await?;
        }
        ensure!(
            load_direct(tx, pair).await?.as_ref() == Some(d),
            "assistant Direct projection mismatch"
        );
    }
    ensure_assistant_participants(tx, d.channel_id).await?;
    for (user, version) in pair.into_iter().zip(binding.inserted) {
        if let Some(version) = version {
            sqlx::query(
                "INSERT INTO privchat_user_channels(user_id,channel_id,updated_at,sync_version)
 VALUES($1,$2,$3,$4) ON CONFLICT(user_id,channel_id) DO NOTHING",
            )
            .bind(user)
            .bind(d.channel_id)
            .bind(binding.timestamp)
            .bind(version)
            .execute(&mut **tx)
            .await?;
            let saved:(i64,i64)=sqlx::query_as("SELECT sync_version,updated_at FROM privchat_user_channels WHERE user_id=$1 AND channel_id=$2").bind(user).bind(d.channel_id).fetch_one(&mut **tx).await?;
            ensure!(
                saved == (version, binding.timestamp),
                "assistant user channel conflict"
            );
        }
    }
    Ok(())
}

impl Pending {
    pub(super) async fn binding(
        &mut self,
        tx: &mut Transaction<'_, Postgres>,
        owner: i64,
        channel: i64,
    ) -> Result<Option<Binding>> {
        let direct = load_direct(tx, self.pair)
            .await?
            .context("missing assistant channel")?;
        ensure!(direct.channel_id == channel, "wrong assistant channel");
        let timestamp = chrono::Utc::now().timestamp_millis();
        let mut inserted = [None; 2];
        for (i, user) in self.pair.into_iter().enumerate() {
            inserted[i] = sqlx::query_scalar(
                "INSERT INTO privchat_user_channels(user_id,channel_id,updated_at)
 VALUES($1,$2,$3) ON CONFLICT(user_id,channel_id) DO NOTHING RETURNING sync_version",
            )
            .bind(user)
            .bind(channel)
            .bind(timestamp)
            .fetch_optional(&mut **tx)
            .await?;
        }
        let repaired = ensure_assistant_participants(tx, channel).await?;
        if !repaired && self.previous.as_ref() == Some(&direct) && inserted == [None; 2] {
            return Ok(None);
        }
        Ok(Some(Binding {
            owner,
            previous: self.previous.take(),
            direct,
            inserted,
            timestamp,
        }))
    }
}

use super::command::Outcome;
use crate::identity::system_sender::owner_channel;
use sqlx::PgPool;

pub async fn owner_can_read_detail(
    pool: &PgPool,
    owner: u64,
    assistant: u64,
    source: &str,
    source_id: &str,
) -> Result<bool, sqlx::Error> {
    let Some(channel) = owner_channel(pool, owner, assistant).await? else {
        return Ok(false);
    };
    if source == "conversation" {
        return Ok(source_id.parse::<u64>().ok() == Some(channel));
    }
    if source != "friend" || source_id.parse::<u64>().ok() != Some(assistant) {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM privchat_friendships
        WHERE user_id=$1 AND friend_id=$2 AND status=1)",
    )
    .bind(owner as i64)
    .bind(assistant as i64)
    .fetch_one(pool)
    .await
}

pub(super) async fn provision(
    tx: &mut Transaction<'_, Postgres>,
    owner: i64,
    assistant: i64,
) -> Result<Outcome> {
    // Serialize all provisions of this assistant, not just the requested pair.
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(assistant)
        .execute(&mut **tx)
        .await?;
    let users: Vec<(i64, i16, i16)> = sqlx::query_as(
        "SELECT user_id,user_type,status FROM privchat_users WHERE user_id IN ($1,$2) ORDER BY user_id FOR UPDATE")
        .bind(owner).bind(assistant).fetch_all(&mut **tx).await?;
    if !users.contains(&(owner, 0, 0)) || !users.contains(&(assistant, 3, 0)) {
        return Ok(Outcome::AssistantDenied);
    }
    let existing: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT c.channel_id,c.direct_user1_id,c.direct_user2_id FROM privchat_channels c
         WHERE c.channel_type=0 AND (c.direct_user1_id=$1 OR c.direct_user2_id=$1)
         AND NOT EXISTS (
             SELECT 1 FROM privchat_users system_peer
             WHERE system_peer.user_type=1 AND c.create_source='system_login_notice'
             AND system_peer.user_id=CASE WHEN c.direct_user1_id=$1
                 THEN c.direct_user2_id ELSE c.direct_user1_id END
         ) FOR UPDATE OF c",
    )
    .bind(assistant)
    .fetch_all(&mut **tx)
    .await?;
    if existing.iter().any(|r| r.1 != owner && r.2 != owner) {
        return Ok(Outcome::AssistantDenied);
    }
    let created = existing.is_empty();
    let id = if let Some(row) = existing.first() {
        sqlx::query(
            "UPDATE privchat_channels SET create_source=$2,create_source_id=$3 WHERE channel_id=$1
             AND (create_source IS DISTINCT FROM $2 OR create_source_id IS DISTINCT FROM $3)",
        )
        .bind(row.0)
        .bind(SOURCE)
        .bind(owner.to_string())
        .execute(&mut **tx)
        .await?;
        row.0
    } else {
        sqlx::query_scalar::<_,i64>("INSERT INTO privchat_channels
            (channel_type,direct_user1_id,direct_user2_id,create_source,create_source_id,created_at,updated_at)
            VALUES (0,$1,$2,$3,$4,$5,$5) RETURNING channel_id")
            .bind(owner.min(assistant)).bind(owner.max(assistant))
            .bind(SOURCE).bind(owner.to_string()).bind(chrono::Utc::now().timestamp_millis())
            .fetch_one(&mut **tx).await?
    };
    for (user, friend) in [(owner, assistant), (assistant, owner)] {
        sqlx::query("INSERT INTO privchat_friendships
            (user_id,friend_id,status,source,source_id,created_at,updated_at)
            VALUES ($1,$2,1,$3,$4,$5,$5)
            ON CONFLICT (user_id,friend_id) DO UPDATE SET
                status=1,source=EXCLUDED.source,source_id=EXCLUDED.source_id,updated_at=EXCLUDED.updated_at
            WHERE privchat_friendships.status<>1 OR privchat_friendships.source IS DISTINCT FROM EXCLUDED.source
                OR privchat_friendships.source_id IS DISTINCT FROM EXCLUDED.source_id")
            .bind(user).bind(friend).bind(SOURCE).bind(owner.to_string())
            .bind(chrono::Utc::now().timestamp_millis()).execute(&mut **tx).await?;
    }
    // Legacy blocks cannot be reintroduced through the public service. Repair only this verified pair.
    sqlx::query(
        "DELETE FROM privchat_blacklist WHERE (user_id=$1 AND blocked_user_id=$2)
        OR (user_id=$2 AND blocked_user_id=$1)",
    )
    .bind(owner)
    .bind(assistant)
    .execute(&mut **tx)
    .await?;

    Ok(Outcome::Provisioned(id, created))
}

pub(super) async fn participants(
    tx: &mut Transaction<'_, Postgres>,
    owner: i64,
    assistant: i64,
    id: i64,
) -> Result<()> {
    ensure_assistant_participants(tx, id).await?;
    sqlx::query(
        "INSERT INTO privchat_user_channels(user_id,channel_id,updated_at)
       VALUES ($1,$3,$4),($2,$3,$4) ON CONFLICT(user_id,channel_id) DO NOTHING",
    )
    .bind(owner.min(assistant))
    .bind(owner.max(assistant))
    .bind(id)
    .bind(chrono::Utc::now().timestamp_millis())
    .execute(&mut **tx)
    .await?;
    Ok(())
}
