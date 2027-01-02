//! Group profiles and their optional rename event share one PostgreSQL transaction.
use crate::{
    identity::SYSTEM_USER_ID,
    image::{GroupProfile, Image, ProfileNotice},
    message::Message,
    message_commit::{self, AtomicMessageCommitRequest},
};
use anyhow::{ensure, Context, Result};
use bincode::Options;
use privchat_protocol::{
    rpc::group::group::{GroupProfilePatch, GroupUpdateRequest, GroupUpdateResponse},
    CanonicalTimelineEvent, ContentMessageType, MessageMetadata, MessagePayloadEnvelope,
    NewMessageEvent,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};

#[derive(Serialize, Deserialize)]
pub struct Request {
    operator: u64,
    group: u64,
    message: u64,
    name: Option<String>,
    description: Option<String>,
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Missing,
    Forbidden,
    Saved(String, Option<String>, i64, i64, bool, bool),
    Plan(Vec<u8>),
}
pub enum Outcome {
    Missing,
    Forbidden,
    Updated(GroupUpdateResponse, bool, bool, Option<Image>),
}

fn codec(limit: u64) -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(limit)
        .reject_trailing_bytes()
}

impl Request {
    pub fn new(operator: u64, request: GroupUpdateRequest, message: u64) -> Result<Self> {
        let q = Self {
            operator,
            group: request.group_id,
            message,
            name: request.profile.name,
            description: request.profile.description,
        };
        q.check()?;
        codec(16384).serialized_size(&q)?;
        Ok(q)
    }
    fn check(&self) -> Result<()> {
        ensure!(
            [self.operator, self.group, self.message]
                .iter()
                .all(|&id| id > 0 && id <= i64::MAX as u64),
            "invalid group profile identifiers"
        );
        let mut patch = GroupProfilePatch {
            name: self.name.clone(),
            description: self.description.clone(),
        };
        patch.validate().map_err(anyhow::Error::msg)?;
        ensure!(patch.name == self.name, "unnormalized group name");
        Ok(())
    }

    async fn notice(&self, tx: &mut Transaction<'_, Postgres>, name: &str) -> Result<u64> {
        let actor: String = sqlx::query_scalar(
            "SELECT COALESCE(display_name,username) FROM privchat_users WHERE user_id=$1",
        )
        .bind(self.operator as i64)
        .fetch_one(&mut **tx)
        .await?;
        let content = rename_system_payload(self.operator, &actor, name).to_string();
        let message_type = ContentMessageType::System;
        let mut message = Message::new(self.group, SYSTEM_USER_ID, content.clone(), message_type);
        message.message_id = self.message;
        message.updated_at = message.created_at;
        let event = CanonicalTimelineEvent::NewMessage(NewMessageEvent {
            message_type,
            payload: MessagePayloadEnvelope {
                content,
                metadata: MessageMetadata::from_json_value(message_type, &message.metadata),
                reply_to_message_id: None,
                mentioned_user_ids: vec![],
                message_source: None,
                links: vec![],
            },
        });
        let result = message_commit::create_message_in_transaction(
            tx,
            AtomicMessageCommitRequest {
                message,
                event,
                channel_type: 2,
                dedup_key: None,
                client_registry_claim: None,
                attachment_refs: vec![],
                sender_username: None,
            },
        )
        .await?;
        result.event_id.context("missing group event id")
    }
    async fn apply(&self, tx: &mut Transaction<'_, Postgres>, plan: bool) -> Result<Reply> {
        let Some(old): Option<(String, Option<String>, i64, i64)> = sqlx::query_as(
            "SELECT name,description,updated_at,sync_version FROM privchat_groups WHERE group_id=$1 AND status=0 FOR UPDATE")
            .bind(self.group as i64).fetch_optional(&mut **tx).await? else{return Ok(Reply::Missing)};
        let role: Option<i16> = sqlx::query_scalar(
            "SELECT role FROM privchat_group_members WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL FOR UPDATE")
            .bind(self.group as i64).bind(self.operator as i64).fetch_optional(&mut **tx).await?;
        if !matches!(role, Some(0 | 1)) {
            return Ok(Reply::Forbidden);
        }
        let name = self.name.clone().unwrap_or_else(|| old.0.clone());
        let description = self.description.clone().or_else(|| old.1.clone());
        let renamed = name != old.0;
        if !renamed && description == old.1 {
            return Ok(Reply::Saved(name, description, old.2, old.3, false, false));
        }
        if plan {
            sqlx::query("SAVEPOINT profile_write")
                .execute(&mut **tx)
                .await?;
        }
        let (updated_at, sync_version): (i64, i64) = sqlx::query_as(
            "UPDATE privchat_groups SET name=$2,description=$3,updated_at=now_millis() WHERE group_id=$1 RETURNING updated_at,sync_version")
            .bind(self.group as i64).bind(&name).bind(&description).fetch_one(&mut **tx).await?;
        let notice = if renamed {
            let id = self.notice(tx, &name).await?;
            if plan {
                let event = crate::timeline::capture(tx, id as i64, None, None).await?;
                Some(Box::new(ProfileNotice::V1(Box::new(event))))
            } else {
                None
            }
        } else {
            None
        };
        if !plan {
            return Ok(Reply::Saved(
                name,
                description,
                updated_at,
                sync_version,
                true,
                renamed,
            ));
        }
        let profile = GroupProfile {
            channel: self.group as i64,
            operator: self.operator as i64,
            previous_name: old.0,
            previous_description: old.1,
            name,
            description,
            updated_at,
            sync_version,
            notice,
        };
        profile.validate()?;
        sqlx::query("ROLLBACK TO SAVEPOINT profile_write")
            .execute(&mut **tx)
            .await?;
        let data = serde_json::to_vec(&profile)?;
        Image::GroupProfile(Box::new(profile)).persist(tx).await?;
        Ok(Reply::Plan(data))
    }

    fn outcome(&self, reply: Reply, plan: bool) -> Result<Outcome> {
        let (name, description, at, version, changed, renamed, image) = match reply {
            Reply::Missing => return Ok(Outcome::Missing),
            Reply::Forbidden => return Ok(Outcome::Forbidden),
            Reply::Saved(n, d, t, v, c, r) => {
                ensure!(
                    (!plan || !c) && (!r || c && self.name.is_some()),
                    "unexpected profile write"
                );
                (n, d, t, v, c, r, None)
            }
            Reply::Plan(data) => {
                let p: GroupProfile = serde_json::from_slice(&data)?;
                p.validate()?;
                ensure!(
                    plan && p.channel == self.group as i64
                        && p.operator == self.operator as i64
                        && p.name == self.name.as_ref().unwrap_or(&p.previous_name).as_str()
                        && p.description
                            == self
                                .description
                                .clone()
                                .or_else(|| p.previous_description.clone()),
                    "group plan mismatch"
                );
                if let Some(ProfileNotice::V1(event)) = p.notice.as_deref() {
                    let m = event.message.as_ref().context("missing notice")?;
                    ensure!(
                        m["message_id"].as_u64() == Some(self.message)
                            && m["sender_id"].as_u64() == Some(SYSTEM_USER_ID),
                        "notice mismatch"
                    );
                }
                (
                    p.name.clone(),
                    p.description.clone(),
                    p.updated_at,
                    p.sync_version,
                    true,
                    p.notice.is_some(),
                    Some(Image::GroupProfile(Box::new(p))),
                )
            }
        };
        ensure!(
            version > 0
                && at >= 0
                && self.name.as_ref().is_none_or(|n| *n == name)
                && self
                    .description
                    .as_ref()
                    .is_none_or(|d| Some(d) == description.as_ref()),
            "invalid profile result"
        );
        Ok(Outcome::Updated(
            GroupUpdateResponse {
                group_id: self.group,
                name,
                description,
                updated_at: at as u64,
                sync_version: version as u64,
            },
            changed,
            renamed,
            image,
        ))
    }
}
pub fn rename_system_payload(operator: u64, operator_name: &str, name: &str) -> Value {
    serde_json::json!({
        "message_type": "system",
        "template": "system.group_name_changed",
        "refs": [
            { "type": "user", "target_id": operator.to_string(), "text": operator_name },
            { "type": "text", "text": name },
        ],
    })
}

#[cfg(feature = "directory-link")]
async fn serve(tx: &mut Transaction<'_, Postgres>, data: &[u8], plan: bool) -> Result<Vec<u8>> {
    use sha2::{Digest, Sha256};
    let q: Request = codec(16384).deserialize(data)?;
    q.check()?;
    let reply = q.apply(tx, plan).await?;
    Ok(codec(1 << 20).serialize(&(plan, <[u8; 32]>::from(Sha256::digest(data)), reply))?)
}
#[cfg(feature = "directory-link")]
pub(crate) async fn write_reply(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
) -> Result<Vec<u8>> {
    serve(tx, data, false).await
}
#[cfg(feature = "directory-link")]
pub(crate) async fn plan_reply(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    let mut tx = pool.begin().await?;
    let reply = serve(&mut tx, data, true).await;
    tx.rollback().await?;
    reply
}
impl super::entities::Reads<'_> {
    pub async fn group_profile(&self, q: Request, plan: bool) -> Result<Outcome> {
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            use sha2::{Digest, Sha256};
            let data = codec(16384).serialize(&q)?;
            let bytes = remote.group_profile(&data, !plan).await?;
            let (mode, hash, reply): (bool, [u8; 32], Reply) =
                codec(1 << 20).deserialize(&bytes)?;
            ensure!(
                mode == plan && hash == <[u8; 32]>::from(Sha256::digest(data)),
                "group profile response mismatch"
            );
            return q.outcome(reply, plan);
        }
        let mut tx = self.pool()?.begin().await?;
        let reply = q.apply(&mut tx, plan).await?;
        let result = q.outcome(reply, plan)?;
        if plan {
            tx.rollback().await?
        } else {
            tx.commit().await?
        }
        Ok(result)
    }
    pub async fn group_profile_recipients(&self, group: u64) -> Result<Vec<u64>> {
        let id = i64::try_from(group)?;
        #[cfg(feature = "directory-link")]
        let snapshot = if let Some(remote) = self.remote() {
            super::snapshot::remote_recipients(remote, id).await?
        } else {
            super::snapshot::recipients(self.pool()?, id).await?
        };
        #[cfg(not(feature = "directory-link"))]
        let snapshot = super::snapshot::recipients(self.pool()?, id).await?;
        let Some((2, ids)) = snapshot else {
            anyhow::bail!("missing group channel")
        };
        Ok(ids)
    }
}
