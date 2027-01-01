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
