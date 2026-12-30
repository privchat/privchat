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
