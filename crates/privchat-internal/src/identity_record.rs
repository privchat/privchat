//! Durable identity operations. Never derive Debug for credential-bearing records.
//! Logic checks these operations against locked PostgreSQL rows before projection.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::{Uuid, Variant};

/// Built-in sender of internal timeline notices, not an arbitrary system account.
pub const SYSTEM_USER_ID: u64 = 1;

/// Length of the canonical hyphenated form.
const CANONICAL_LEN: usize = 36;

/// Returns the parsed UUID when `input` is a canonical device id, `None` otherwise.
pub fn parse_canonical(input: &str) -> Option<Uuid> {
    // Cheap reject first: only the hyphenated form has exactly 36 chars, which
    // also rules out simple (32), braced (38) and urn (45) forms.
    if input.len() != CANONICAL_LEN {
        return None;
    }
    let uuid = Uuid::try_parse(input).ok()?;
    if uuid.get_version_num() != 4 || uuid.get_variant() != Variant::RFC4122 {
        return None;
    }
    // `hyphenated()` always renders lowercase; equality rejects any uppercase digit.
    let mut buf = Uuid::encode_buffer();
    if uuid.hyphenated().encode_lower(&mut buf) != input {
        return None;
    }
    Some(uuid)
}

// All accounts share one logical partition so release and reuse of a unique
// username, phone, email or QR key replay in their original order.
const FIELDS: [&str; 15] = [
    "username",
    "phone",
    "email",
    "password_hash",
    "display_name",
    "avatar_url",
    "user_type",
    "status",
    "privacy_settings",
    "created_at",
    "updated_at",
    "last_active_at",
    "sync_version",
    "business_system_id",
    "qr_key",
];
pub type Row = Map<String, Value>;

// No Debug: creates and password changes can contain a credential verifier.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub user: i64,
    pub previous: Option<i64>,
    pub fields: Row,
}

pub fn version(row: &Row) -> Result<i64> {
    row.get("sync_version")
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
        .context("invalid account version")
}
impl Account {
    pub fn validate(&self) -> Result<()> {
        let next = version(&self.fields)?;
        ensure!(
            self.user > 0 && self.fields.keys().all(|k| FIELDS.contains(&k.as_str())),
            "invalid account fields"
        );
        if let Some(old) = self.previous {
            ensure!(
                old > 0 && next > old && !self.fields.contains_key("created_at"),
                "invalid account update"
            );
        } else {
            ensure!(
                self.fields.len() == FIELDS.len(),
                "incomplete account creation"
            );
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub enum Mutation {
    Issue {
        jti: String,
        device: String,
        hash: String,
        session: i64,
        expires: i64,
    },
    Used {
        jti: String,
    },
    Revoke {
        jti: Option<String>,
        device: Option<String>,
        reason: String,
    },
}
#[derive(Serialize, Deserialize)]
pub struct Refresh {
    pub user: i64,
    pub at: i64,
    pub prior: Option<Uuid>,
    pub id: Uuid,
    pub affected: u64,
    pub change: Mutation,
}
impl Refresh {
    pub fn user(&self) -> i64 {
        self.user
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.user > 0
                && self.at > 0
                && self.affected > 0
                && self.prior != Some(self.id)
                && !self.id.is_nil(),
            "invalid refresh operation"
        );
        match &self.change {
            Mutation::Issue {
                jti,
                device,
                hash,
                session,
                expires,
            } => ensure!(
                !jti.is_empty()
                    && self.affected == 1
                    && *session > 0
                    && *expires > self.at
                    && parse_canonical(device).is_some()
                    && hash.len() == 64
                    && hash
                        .bytes()
                        .all(|x| x.is_ascii_digit() || (b'a'..=b'f').contains(&x)),
                "invalid refresh issue"
            ),
            Mutation::Used { jti } => {
                ensure!(!jti.is_empty() && self.affected == 1, "invalid refresh use")
            }
            Mutation::Revoke { jti, device, .. } => ensure!(
                jti.is_none() || (device.is_none() && self.affected == 1),
                "invalid refresh selector"
            ),
        }
        Ok(())
    }
}
