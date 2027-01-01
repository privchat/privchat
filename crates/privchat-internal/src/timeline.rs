//! Frozen timeline payloads shared by the regional log and Logic.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MessageDeliveryReceiptRecord {
    pub server_message_id: u64,
    pub channel_id: u64,
    pub sender_id: u64,
    pub recipient_user_id: u64,
    pub ack_session_id: u64,
    pub delivered_at: u64,
}

/// Before Raft the pair is resolved by Logic. After projection it must match exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryCheck {
    pub message: i64,
    pub peer: i64,
    pub session: u64,
    pub at: i64,
    pub expected: Option<(i64, i64)>,
}
impl DeliveryCheck {
    pub fn check(self) -> Result<()> {
        ensure!(
            self.message > 0
                && self.peer > 0
                && self.at > 0
                && self.expected.is_none_or(|(channel, sender)| channel > 0
                    && sender > 0
                    && sender != self.peer),
            "invalid delivery check"
        );
        Ok(())
    }

    pub fn receipt(self, channel: i64, sender: i64) -> Result<MessageDeliveryReceiptRecord> {
        self.check()?;
        ensure!(
            channel > 0
                && sender > 0
                && sender != self.peer
                && self.expected.is_none_or(|pair| pair == (channel, sender)),
            "invalid delivery participants"
        );
        Ok(MessageDeliveryReceiptRecord {
            server_message_id: self.message as u64,
            channel_id: channel as u64,
            sender_id: sender as u64,
            recipient_user_id: self.peer as u64,
            ack_session_id: self.session,
            delivered_at: self.at as u64,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct Event {
    pub commit: Value,
    pub message: Option<Value>,
    pub registry: Option<Value>,
    pub dedup: Option<Value>,
    pub outbox: Value,
    pub recipients: Vec<i64>,
    pub files: Vec<Value>,
    pub revoke: Option<(i64, i64, i64)>,
    pub rename: Option<(String, Option<String>, i64)>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ReadCursor {
    pub channel: i64,
    pub reader: i64,
    pub previous: i64,
    pub pts: i64,
    pub head: i64,
    pub unread: i32,
    pub version: i64,
    pub ts: i64,
}

/// The refusal is ordered with its channel but consumes no PTS.
pub fn validate_send_denied(channel: i64, sender: i64, membership_version: i64) -> Result<()> {
    ensure!(
        channel > 0 && sender > 0 && membership_version >= 0,
        "invalid send refusal"
    );
    Ok(())
}

impl ReadCursor {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.reader > 0
                && self.channel > 0
                && self.previous >= 0
                && self.previous < self.pts
                && self.pts <= self.head
                && self.unread >= 0
                && self.version > 0
                && self.ts > 0,
            "invalid read cursor"
        );
        Ok(())
    }
}

impl Event {
    pub fn position(&self) -> Option<(i64, i64)> {
        Some((
            self.commit["channel_id"].as_i64()?,
            self.commit["pts"].as_i64()?,
        ))
    }

    pub fn validate(&self) -> Result<()> {
        let (ch, pts) = self.position().context("missing timeline identity")?;
        ensure!(
            ch > 0
                && pts > 0
                && self.commit["id"].as_i64().is_some_and(|n| n > 0)
                && self.outbox["event_id"] == self.commit["id"]
                && self.outbox["channel_id"] == ch
                && self.outbox["pts"] == pts
                && self.commit["sender_id"].as_i64().is_some()
                && self.commit["sender_id"] == self.outbox["sender_id"]
                && self.commit["created_at"].as_i64().is_some()
                && self.commit["server_msg_id"].as_i64().is_some()
                && self.commit["canonical_event"].is_string()
                && (self.outbox["event_kind"] == 1) == self.message.is_some()
                && (self.outbox["event_kind"] == 2) == self.revoke.is_some()
                && !self.recipients.is_empty(),
            "invalid dispatch identity"
        );
        if let Some(m) = &self.message {
            ensure!(
                m["channel_id"] == ch
                    && m["sender_id"] == self.commit["sender_id"]
                    && m["pts"] == pts
                    && m["message_id"] == self.commit["server_msg_id"],
                "invalid message identity"
            );
            if !self.files.is_empty() {
                let mut roles = std::collections::HashSet::new();
                for file in &self.files {
                    let role = file["role"].as_i64().context("missing attachment role")?;
                    let ordinal = file["ordinal"].as_i64().context("missing attachment ordinal")?;
                    ensure!(
                        file["message_id"] == m["message_id"]
                            && file["message_created_at"] == m["created_at"]
                            && file["message_created_at"].is_i64()
                            && file["created_at"].is_i64()
                            && file["file_id"].as_i64().is_some_and(|id| id > 0)
                            && matches!(role, 0 | 1)
                            && (0..=i32::MAX as i64).contains(&ordinal)
                            && roles.insert((role, ordinal)),
                        "invalid attachment identity"
                    );
                }
            }
        }
        if let Some(r) = &self.registry {
            ensure!(
                r["device_id"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && s.chars().count() <= 128)
                    && r["decision"]
                        .as_str()
                        .is_some_and(|s| s.chars().count() <= 20)
                    && r["sender_id"] == self.commit["sender_id"]
                    && r["local_message_id"] == self.commit["local_message_id"]
                    && r["server_msg_id"] == self.commit["server_msg_id"]
                    && r["pts"] == pts
                    && r["channel_id"] == ch,
                "invalid client claim"
            );
        }
        Ok(())
    }
}

// Logical partition v1 is immutable across member and group count changes.
pub fn channel_partition(channel: u64) -> usize {
    let mut x = channel;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((x ^ (x >> 31)) & 4095) as usize
}

/// Regional receipt backed by both a device claim and its timeline row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectedReceipt {
    pub channel: i64,
    pub kind: u8,
    pub message: i64,
    pub pts: i64,
    pub timestamp: i64,
    pub decision: ReceiptDecision,
    pub live: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptDecision {
    Accepted,
    Transformed,
    Rejected,
}

/// Pre-registry wire sends can have no PTS. Zero preserves the original ACK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegacyReceipt {
    pub channel: i64,
    pub message: i64,
    pub pts: i64,
}

pub fn wire_claim_key(sender: u64, device: &str, local: u64) -> String {
    format!("client:{sender}:{device}:{local}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireReceipt {
    Registry(ProjectedReceipt),
    Legacy(LegacyReceipt),
}

impl MessageDeliveryReceiptRecord {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            [
                self.channel_id,
                self.server_message_id,
                self.sender_id,
                self.recipient_user_id,
                self.delivered_at
            ]
            .into_iter()
            .all(|id| (1..=i64::MAX as u64).contains(&id))
                && self.sender_id != self.recipient_user_id,
            "invalid delivery receipt"
        );
        // Session IDs are opaque u64 bit patterns, stored as signed bigint.
        Ok(())
    }
}

impl Event {
    /// Only registry-backed, ordinary messages can bypass projection lag.
    pub fn message_scope(&self) -> Option<(u64, u64)> {
        if self.message.is_none()
            || !self.files.is_empty()
            || self.revoke.is_some()
            || self.rename.is_some()
            || self.dedup.is_some()
        {
            return None;
        }
        let r = self.registry.as_ref()?;
        let channel = self.commit["channel_id"].as_u64()?;
        let sender = self.commit["sender_id"].as_u64()?;
        (channel > 0
            && sender > 0
            && r["channel_id"] == channel
            && r["sender_id"] == sender
            && r["local_message_id"].as_i64()? != 0
            && self.validate().is_ok())
        .then_some((channel, sender))
    }
}
