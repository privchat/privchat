//! A registry miss is distinct from a claim whose message is unavailable.
use anyhow::{bail, ensure, Result};
use privchat_internal::timeline::{ProjectedReceipt, ReceiptDecision};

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
    let decision = match decision.as_str() {
        "accepted" => ReceiptDecision::Accepted,
        "transformed" => ReceiptDecision::Transformed,
        "rejected" => ReceiptDecision::Rejected,
        _ => bail!("unknown receipt decision"),
    };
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
