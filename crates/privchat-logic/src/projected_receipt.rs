//! A registry miss is distinct from a claim whose message is unavailable.
use anyhow::{bail, ensure, Result};
use privchat_internal::timeline::{ProjectedReceipt, ReceiptDecision};

/// Standalone ACKs survive pruning. Never use this lookup as proof of
/// a live message or as a Raft projection barrier.
pub async fn standalone(
    pool: &sqlx::PgPool,
    sender: i64,
    device: &str,
    local: u64,
) -> Result<Option<ProjectedReceipt>> {
    ensure!(sender > 0 && local != 0 && !device.is_empty(), "invalid submit key");
    #[derive(sqlx::FromRow)]
    struct RegistryRow {
        server_msg_id: i64,
        pts: i64,
        channel_id: i64,
        channel_type: i16,
        decision: String,
        receipt_timestamp: i64,
    }

    // Registry creation time controls retention. It can be later than
    // the ACK timestamp, especially after waiting for a Raft barrier.
    // Probe the timeline only on a claim hit. Older installations can
    // retain claims after pruning the commit or even the message.
    let row = sqlx::query_as::<_, RegistryRow>(
        r#"
        SELECT r.server_msg_id, r.pts, r.channel_id, r.channel_type, r.decision,
        COALESCE(
            (SELECT c.server_timestamp FROM privchat_commit_log c
             WHERE c.channel_id = r.channel_id AND c.pts = r.pts
               AND c.server_msg_id = r.server_msg_id AND c.sender_id = r.sender_id),
            (SELECT m.created_at FROM privchat_messages m
             WHERE m.message_id = r.server_msg_id AND m.channel_id = r.channel_id
               AND m.pts = r.pts AND m.sender_id = r.sender_id),
            r.created_at
        ) AS receipt_timestamp
        FROM privchat_client_msg_registry r
        WHERE r.sender_id = $1 AND r.device_id = $2 AND r.local_message_id = $3
        "#,
    )
    .bind(sender)
    .bind(device)
    .bind(local as i64)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    ensure!(row.channel_id > 0 && row.server_msg_id > 0 && row.pts > 0, "invalid submit receipt");
    Ok(Some(ProjectedReceipt {
        channel: row.channel_id,
        kind: row.channel_type.try_into()?,
        message: row.server_msg_id,
        pts: row.pts,
        timestamp: row.receipt_timestamp,
        decision: parse_decision(&row.decision)?,
        live: false,
    }))
}

fn parse_decision(decision: &str) -> Result<ReceiptDecision> {
    Ok(match decision {
        "accepted" => ReceiptDecision::Accepted,
        "transformed" => ReceiptDecision::Transformed,
        "rejected" => ReceiptDecision::Rejected,
        _ => bail!("unknown receipt decision"),
    })
}

pub async fn lookup(
    pool: &sqlx::PgPool,
    sender: i64,
    device: &str,
    local: u64,
) -> Result<Option<ProjectedReceipt>> {
    ensure!(
        sender > 0 && local != 0 && !device.is_empty(),
        "invalid receipt key"
    );
    // Keep the claim even if its timeline row is missing. Only a real
    // registry miss can authorize proceeding to a fresh proposal.
    type Row = (i64, i16, i64, i64, String, i64, Option<bool>);
    // Messages are partitioned by creation time. Detect duplicate matches
    // instead of accepting whichever partition PostgreSQL visits first.
    let mut rows = sqlx::query_as::<_, Row>(
        "SELECT r.channel_id,r.channel_type,r.server_msg_id,r.pts,r.decision,
         COALESCE((SELECT c.server_timestamp FROM privchat_commit_log c
                   WHERE c.channel_id=r.channel_id AND c.pts=r.pts
                   AND c.sender_id=r.sender_id AND c.server_msg_id=r.server_msg_id),
                  m.created_at,r.created_at),
         NOT m.deleted AND NOT m.revoked
         FROM privchat_client_msg_registry r LEFT JOIN privchat_messages m
           ON m.message_id=r.server_msg_id AND m.channel_id=r.channel_id
          AND m.sender_id=r.sender_id AND m.pts=r.pts AND m.local_message_id=r.local_message_id
         WHERE r.sender_id=$1 AND r.device_id=$2 AND r.local_message_id=$3 LIMIT 2",
    )
    .bind(sender)
    .bind(device)
    .bind(local as i64)
    .fetch_all(pool)
    .await?;
    ensure!(rows.len() <= 1, "ambiguous projected message");
    let Some((channel, kind, message, pts, decision, timestamp, live)) = rows.pop() else {
        return Ok(None);
    };
    let Some(live) = live else {
        bail!("missing projected message")
    };
    let decision = parse_decision(&decision)?;
    ensure!(
        channel > 0 && message > 0 && pts > 0,
        "invalid projected receipt"
    );
    Ok(Some(ProjectedReceipt {
        channel,
        kind: kind.try_into()?,
        message,
        pts,
        timestamp,
        decision,
        live,
    }))
}

/// Read the old wire key only. Sync and device registry claims have different semantics.
pub async fn legacy(
    pool: &sqlx::PgPool,
    sender: i64,
    device: &str,
    local: u64,
) -> Result<Option<privchat_internal::timeline::LegacyReceipt>> {
    use privchat_internal::timeline::{wire_claim_key, LegacyReceipt};
    ensure!(
        sender > 0 && local != 0 && !device.is_empty(),
        "invalid legacy key"
    );
    // Duplicate IDs across partitions and dangling keys must not authorize a second send.
    type Row = (i64, Option<i64>, Option<i64>, Option<i64>, Option<i64>);
    let mut rows = sqlx::query_as::<_, Row>(
        "SELECT d.message_id,m.channel_id,m.sender_id,m.local_message_id,m.pts
         FROM privchat_message_dedup d LEFT JOIN privchat_messages m ON m.message_id=d.message_id
         WHERE d.dedup_key=$1 LIMIT 2",
    )
    .bind(wire_claim_key(sender as u64, device, local))
    .fetch_all(pool)
    .await?;
    ensure!(rows.len() <= 1, "ambiguous legacy message");
    let Some((message, channel, owner, stored, pts)) = rows.pop() else {
        return Ok(None);
    };
    let channel = channel.unwrap_or_default();
    ensure!(
        message > 0 && channel > 0 && owner == Some(sender),
        "invalid legacy message"
    );
    ensure!(
        stored.is_none_or(|id| id as u64 == local),
        "legacy local ID mismatch"
    );
    Ok(Some(LegacyReceipt {
        channel,
        message,
        pts: pts.unwrap_or_default().max(0),
    }))
}

pub async fn wire(
    pool: &sqlx::PgPool,
    sender: i64,
    device: &str,
    local: u64,
) -> Result<Option<privchat_internal::timeline::WireReceipt>> {
    use privchat_internal::timeline::WireReceipt;
    if let Some(row) = lookup(pool, sender, device, local).await? {
        return Ok(Some(WireReceipt::Registry(row)));
    }
    Ok(legacy(pool, sender, device, local)
        .await?
        .map(WireReceipt::Legacy))
}

/// Resolve only a specific attempt, never authorize a new submission.
pub async fn confirm_send(
    pool: &sqlx::PgPool,
    proof: privchat_internal::moderation::SendProof,
) -> Result<bool> {
    proof.check()?;
    let mut tx = pool.begin().await?;
    if !crate::proposal::session_active(&mut tx, proof.sender, proof.device, proof.version).await? {
        return Ok(false);
    }
    // Keep the device fence while comparing the registry, commit and all
    // matching message partitions. A duplicate must not hide behind LIMIT 1.
    let confirmed: bool = sqlx::query_scalar(
        "SELECT count(*)=1 AND COALESCE(bool_and(
             c.id=$7 AND c.server_timestamp=$8 AND c.local_message_id=$3
             AND c.channel_type=r.channel_type AND m.created_at=$8
             AND NOT m.deleted AND NOT m.revoked),false)
         FROM privchat_client_msg_registry r
         JOIN privchat_messages m ON m.channel_id=r.channel_id AND m.pts=r.pts
           AND m.sender_id=r.sender_id AND m.local_message_id=r.local_message_id
           AND m.message_id=r.server_msg_id
         JOIN privchat_commit_log c ON c.channel_id=r.channel_id AND c.pts=r.pts
           AND c.sender_id=r.sender_id AND c.server_msg_id=r.server_msg_id
         WHERE r.sender_id=$1 AND r.device_id=$2 AND r.local_message_id=$3
           AND r.channel_id=$4 AND r.server_msg_id=$5 AND r.pts=$6 AND r.decision='accepted'",
    )
    .bind(proof.sender)
    .bind(proof.device.to_string())
    .bind(proof.local as i64)
    .bind(proof.channel)
    .bind(proof.message)
    .bind(proof.pts)
    .bind(proof.event)
    .bind(proof.timestamp)
    .fetch_one(&mut *tx)
    .await?;
    tx.rollback().await?;
    Ok(confirmed)
}
