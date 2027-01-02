//! One pair transaction. Regional plans always roll back before returning the
//! immutable transition. Only the standalone writer may commit a direct write.
use super::{blocked, friends, lock_pair, Pending, Relationship, SOURCE};
use anyhow::{ensure, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};

pub async fn permanent(tx: &mut Transaction<'_, Postgres>, a: i64, b: i64) -> Result<bool> {
    let assistants: Vec<i64> = sqlx::query_scalar(
        "SELECT user_id FROM privchat_users WHERE user_id IN ($1,$2) AND user_type=3 ORDER BY user_id")
        .bind(a).bind(b).fetch_all(&mut **tx).await?;
    for assistant in assistants {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(assistant)
            .execute(&mut **tx)
            .await?;
    }
    // Ownership survives account disablement; do not use the active-only owner_channel lookup.
    let permanent: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM privchat_channels WHERE channel_type=0 AND create_source=$3
         AND ((direct_user1_id=$1 AND direct_user2_id=$2) OR (direct_user1_id=$2 AND direct_user2_id=$1)))")
        .bind(a).bind(b).bind(SOURCE).fetch_one(&mut **tx).await?;
    Ok(permanent)
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub enum Action {
    Apply {
        message: Option<String>,
        source: Option<String>,
        source_id: Option<String>,
    },
    Accept,
    Reject,
    Recall,
    Remove,
    Alias(Option<String>),
    Block(Option<String>),
    Unblock,
    ProvisionAssistant,
    AdminBefriend,
}

#[derive(PartialEq, Serialize, Deserialize)]
pub enum Outcome {
    Applied(i64),
    Accepted(Option<String>, Option<String>),
    Changed(bool),
    AlreadyFriends,
    Expired,
    NotFriends,
    Blocked,
    Permanent,
    Provisioned(i64, bool),
    AssistantDenied,
}

#[derive(PartialEq, Serialize, Deserialize)]
pub struct Command {
    actor: i64,
    peer: i64,
    action: Action,
}
impl Command {
    pub fn new(actor: u64, peer: u64, action: Action) -> Result<Self> {
        let request = Self {
            actor: actor.try_into()?,
            peer: peer.try_into()?,
            action,
        };
        request.check()?;
        Ok(request)
    }
    fn check(&self) -> Result<()> {
        ensure!(
            self.actor > 0 && self.peer > 0 && self.actor != self.peer,
            "invalid relationship pair"
        );
        ensure!(
            codec().serialized_size(self)? <= 65536,
            "relationship command too large"
        );
        Ok(())
    }
    async fn commit_local(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Outcome> {
        let outcome = self.apply(tx).await?;
        if let Outcome::Provisioned(id, _) = outcome {
            super::assistant::participants(tx, self.actor, self.peer, id).await?;
        }
        Ok(outcome)
    }
    fn pair(&self) -> [i64; 2] {
        [self.actor.min(self.peer), self.actor.max(self.peer)]
    }
    async fn apply(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Outcome> {
        use Action::*;
        let (a, b) = (self.actor, self.peer);
        let pair = self.pair();
        if matches!(self.action, Remove | Block(_)) && permanent(tx, a, b).await? {
            return Ok(Outcome::Permanent);
        }
        let now = chrono::Utc::now().timestamp_millis();
        let changed = match &self.action {
            AdminBefriend => {
                sqlx::query("INSERT INTO privchat_friendships
                    (user_id,friend_id,status,created_at,updated_at)
                    VALUES ($1,$2,1,$3,$3), ($2,$1,1,$3,$3)
                    ON CONFLICT (user_id,friend_id) DO UPDATE SET status=1,updated_at=EXCLUDED.updated_at
                    WHERE privchat_friendships.status IS DISTINCT FROM 1")
                    .bind(pair[0]).bind(pair[1]).bind(now).execute(&mut **tx).await?
            }
            ProvisionAssistant => return super::assistant::provision(tx,a,b).await,
            Apply {
                message,
                source,
                source_id,
            } => {
                if blocked(tx, pair).await? {
                    return Ok(Outcome::Blocked);
                }
                if friends(tx, pair).await? {
                    return Ok(Outcome::AlreadyFriends);
                }
                sqlx::query("INSERT INTO privchat_friendships
                    (user_id,friend_id,status,source,source_id,request_message,created_at,updated_at)
                    VALUES ($1,$2,0,$3,$4,$5,$6,$6)
                    ON CONFLICT(user_id,friend_id) DO UPDATE SET
                    status=CASE WHEN privchat_friendships.status=1 THEN 1 ELSE 0 END,
                    source=EXCLUDED.source,source_id=EXCLUDED.source_id,
                    request_message=EXCLUDED.request_message,updated_at=EXCLUDED.updated_at")
                    .bind(a).bind(b).bind(source).bind(source_id).bind(message).bind(now)
                    .execute(&mut **tx).await?;
                return Ok(Outcome::Applied(now));
            }
            Accept => {
                if friends(tx, pair).await? {
                    return Ok(Outcome::AlreadyFriends);
                }
                let row = sqlx::query_as::<_, (Option<String>, Option<String>)>(
                    "UPDATE privchat_friendships SET status=1,updated_at=$3
                     WHERE user_id=$1 AND friend_id=$2 AND status=0 RETURNING source,source_id",
                )
                .bind(b)
                .bind(a)
                .bind(now)
                .fetch_optional(&mut **tx)
                .await?;
                let Some((source, id)) = row else {
                    return Ok(Outcome::Expired);
                };
                sqlx::query("INSERT INTO privchat_friendships
                    (user_id,friend_id,status,source,source_id,request_message,created_at,updated_at)
                    VALUES ($1,$2,1,$3,$4,NULL,$5,$5)
                    ON CONFLICT(user_id,friend_id) DO UPDATE SET status=1,source=EXCLUDED.source,
                    source_id=EXCLUDED.source_id,updated_at=EXCLUDED.updated_at")
                    .bind(a).bind(b).bind(&source).bind(&id).bind(now).execute(&mut **tx).await?;
                return Ok(Outcome::Accepted(source, id));
            }
            Reject | Recall => {
                let (from, to, status) = if matches!(self.action, Reject) {
                    (b, a, 3i16)
                } else {
                    (a, b, 4i16)
                };
                sqlx::query(
                    "UPDATE privchat_friendships SET status=$3,updated_at=$4
                    WHERE user_id=$1 AND friend_id=$2 AND status=0",
                )
                .bind(from)
                .bind(to)
                .bind(status)
                .bind(now)
                .execute(&mut **tx)
                .await?
            }
            Remove => {
                sqlx::query(
                    "UPDATE privchat_friendships SET status=2,updated_at=$3
                WHERE (user_id,friend_id) IN (($1,$2),($2,$1))",
                )
                .bind(a)
                .bind(b)
                .bind(now)
                .execute(&mut **tx)
                .await?
            }
            Alias(value) => {
                if !friends(tx, pair).await? {
                    return Ok(Outcome::NotFriends);
                }
                sqlx::query(
                    "UPDATE privchat_friendships SET alias=$3,updated_at=now_millis()
                    WHERE user_id=$1 AND friend_id=$2",
                )
                .bind(a)
                .bind(b)
                .bind(value.as_deref().filter(|s| !s.trim().is_empty()))
                .execute(&mut **tx)
                .await?
            }
            Block(reason) => {
                sqlx::query(
                    "INSERT /* relationship block */ INTO privchat_blacklist(user_id,blocked_user_id,reason,created_at)
                VALUES ($1,$2,$3,now_millis()) ON CONFLICT(user_id,blocked_user_id)
                DO UPDATE SET reason=EXCLUDED.reason",
                )
                .bind(a)
                .bind(b)
                .bind(reason)
                .execute(&mut **tx)
                .await?
            }
            Unblock => {
                sqlx::query(
                    "DELETE /* relationship unblock */ FROM privchat_blacklist WHERE user_id=$1 AND blocked_user_id=$2",
                )
                .bind(a)
                .bind(b)
                .execute(&mut **tx)
                .await?
            }
        };
        Ok(Outcome::Changed(changed.rows_affected() > 0))
    }
}

type Reply = (Outcome, Option<Relationship>);

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(1024 * 1024 - 1)
        .reject_trailing_bytes()
}

fn validate(q: &Command, plan: bool, (outcome, image): &Reply) -> Result<()> {
    use Action::*;
    use Outcome::*;
    if matches!(q.action, ProvisionAssistant) {
        let Provisioned(id, created) = outcome else {
            ensure!(
                matches!(outcome, AssistantDenied) && image.is_none(),
                "invalid assistant rejection"
            );
            return Ok(());
        };
        ensure!(*id > 0, "invalid assistant channel");
        if let Some(change) = image {
            change.validate()?;
            ensure!(
                plan && change.pair == q.pair()
                    && change.after.blocks.is_empty()
                    && change.after.friends.len() == 2
                    && change.after.friends.iter().all(|r| r.status == Some(1)
                        && r.source.as_deref() == Some(SOURCE)
                        && r.source_id.as_deref() == Some(q.actor.to_string().as_str())),
                "invalid assistant relationship"
            );
            if let Some(binding) = &change.assistant {
                ensure!(
                    binding.owner == q.actor
                        && binding.direct.channel_id == *id
                        && binding.previous.is_none() == *created,
                    "invalid assistant binding"
                );
            } else {
                ensure!(!created, "missing assistant binding");
            }
        } else {
            ensure!(!plan || !created, "missing assistant plan");
        }
        return Ok(());
    }
    ensure!(
        matches!(
            (&q.action, outcome),
            (Apply { .. }, Applied(_) | Blocked | AlreadyFriends)
                | (Accept, Accepted(..) | Expired | AlreadyFriends)
                | (Reject | Recall | Unblock | AdminBefriend, Changed(_))
                | (Remove | Block(_), Changed(_) | Permanent)
                | (Alias(_), Changed(_) | NotFriends)
        ),
        "wrong relationship outcome"
    );
    if let Some(change) = image {
        ensure!(
            plan && change.pair == q.pair()
                && change.assistant.is_none()
                && matches!(outcome, Applied(_) | Accepted(..) | Changed(true)),
            "unexpected relationship image"
        );
        change.validate()?;
        let (before, after) = (&change.before, &change.after);
        if matches!(q.action, Block(_) | Unblock) {
            ensure!(
                before.friends == after.friends
                    && before.blocks.iter().find(|r| r.user_id == q.peer)
                        == after.blocks.iter().find(|r| r.user_id == q.peer),
                "unexpected peer edit"
            );
            let row = after.blocks.iter().find(|r| r.user_id == q.actor);
            ensure!(
                match &q.action {
                    Block(reason) => row.is_some_and(|r| r.reason == *reason),
                    Unblock => row.is_none(),
                    _ => false,
                },
                "wrong block direction or reason"
            );
        } else {
            ensure!(before.blocks == after.blocks, "unexpected block edit");
            let owner = if matches!(q.action, Reject) {
                q.peer
            } else {
                q.actor
            };
            if !matches!(q.action, Accept | Remove | AdminBefriend) {
                ensure!(
                    before.friends.iter().find(|r| r.user_id != owner)
                        == after.friends.iter().find(|r| r.user_id != owner),
                    "unexpected reverse friendship edit"
                );
            }
            let row = after.friends.iter().find(|r| r.user_id == owner);
            let incoming = before.friends.iter().find(|r| r.user_id == q.peer);
            ensure!(
                match (&q.action, outcome) {
                    (
                        Apply {
                            message,
                            source,
                            source_id,
                        },
                        Applied(time),
                    ) => row.is_some_and(|r| r.status == Some(0)
                        && r.request_message == *message
                        && r.source == *source
                        && r.source_id == *source_id
                        && r.updated_at == *time),
                    (Accept, Accepted(source, id)) =>
                        incoming.is_some_and(|r| r.status == Some(0)
                            && r.source == *source
                            && r.source_id == *id)
                            && after.friends.len() == 2
                            && after.friends.iter().all(|r| r.status == Some(1)),
                    (AdminBefriend, Changed(true)) =>
                        after.friends.len() == 2
                            && after.friends.iter().all(|r| {
                                r.status == Some(1)
                                    && match before
                                        .friends
                                        .iter()
                                        .find(|old| old.user_id == r.user_id)
                                    {
                                        Some(old) if old.status == Some(1) => old == r,
                                        Some(old) => {
                                            old.source == r.source
                                                && old.source_id == r.source_id
                                                && old.alias == r.alias
                                                && old.created_at == r.created_at
                                                && old.request_message == r.request_message
                                        }
                                        None => {
                                            r.source.is_none()
                                                && r.source_id.is_none()
                                                && r.request_message.is_none()
                                                && r.alias.is_none()
                                        }
                                    }
                            }),
                    (Remove, _) => after.friends.iter().all(|r| r.status == Some(2)),
                    (Reject | Recall, _) =>
                        before
                            .friends
                            .iter()
                            .any(|r| r.user_id == owner && r.status == Some(0))
                            && row.is_some_and(|r| r.status
                                == Some(if matches!(q.action, Reject) { 3 } else { 4 })),
                    (Alias(value), _) => row
                        .is_some_and(|r| r.alias.as_deref()
                            == value.as_deref().filter(|s| !s.trim().is_empty())),
                    _ => false,
                },
                "unexpected friendship transition"
            );
        }
    } else if plan {
        ensure!(
            !matches!(outcome, Applied(_) | Accepted(..))
                && (!matches!(outcome, Changed(true)) || matches!(q.action, Block(_))),
            "missing relationship image"
        );
    }
    Ok(())
}

pub async fn execute(pool: &PgPool, q: &Command, plan: bool) -> Result<Reply> {
    q.check()?;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    if !plan {
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            lock_pair(&mut tx, q.pair()),
        )
        .await??;
        let result = (q.commit_local(&mut tx).await?, None);
        validate(q, false, &result)?;
        tx.commit().await?;
        return Ok(result);
    }
    sqlx::query("SET LOCAL lock_timeout='200ms'")
        .execute(&mut *tx)
        .await?;
    let pending = Pending::begin(
        &mut tx,
        q.pair(),
        matches!(q.action, Action::ProvisionAssistant),
    )
    .await?;
    let outcome = q.apply(&mut tx).await?;
    let binding = match outcome {
        Outcome::Provisioned(id, _) => Some((q.actor, id)),
        _ => None,
    };
    let image = pending.prepare(&mut tx, binding).await?;
    if let Some(change) = &image {
        super::persist(change, &mut tx).await?
    }
    tx.rollback().await?;
    let result = (outcome, image);
    validate(q, true, &result)?;
    Ok(result)
}

#[cfg(feature = "directory-link")]
pub(crate) async fn standalone(tx: &mut Transaction<'_, Postgres>, data: &[u8]) -> Result<Vec<u8>> {
    let q: Command = codec().deserialize(data)?;
    let result = commit_checked(tx, &q).await?;
    encode_reply(&q, false, (result, None))
}

#[cfg(feature = "directory-link")]
pub(crate) async fn commit_checked(tx: &mut Transaction<'_, Postgres>, q: &Command) -> Result<Outcome> {
    q.check()?;
    lock_pair(tx, q.pair()).await?;
    let result: Reply = (q.commit_local(tx).await?, None);
    validate(q, false, &result)?;
    Ok(result.0)
}

#[cfg(feature = "directory-link")]
pub(crate) async fn plan(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    let q: Command = codec().deserialize(data)?;
    let result = execute(pool, &q, true).await?;
    encode_reply(&q, true, result)
}

#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    q: &Command,
    plan: bool,
) -> Result<Reply> {
    q.check()?;
    let data = link.relationship(&codec().serialize(q)?, plan).await?;
    decode_reply(q, plan, &data)
}

// The persisted relationship has an optional, omitted assistant field.
// Use a fixed tuple for positional encoding of ordinary pair transitions.
#[cfg(feature = "directory-link")]
fn encode_reply(q: &Command, plan: bool, (outcome, image): Reply) -> Result<Vec<u8>> {
    if matches!(q.action, Action::ProvisionAssistant) {
        return Ok(codec().serialize(&(
            q,
            plan,
            outcome,
            image.map(|r| (r.before, r.after, r.assistant)),
        ))?);
    }
    Ok(codec().serialize(&(q, plan, outcome, image.map(|r| (r.before, r.after))))?)
}

#[cfg(feature = "directory-link")]
fn decode_reply(q: &Command, plan: bool, data: &[u8]) -> Result<Reply> {
    if matches!(q.action, Action::ProvisionAssistant) {
        type Plan = (
            super::State,
            super::State,
            Option<privchat_internal::relationship_record::Binding>,
        );
        let (echo, planned, outcome, image): (Command, bool, Outcome, Option<Plan>) =
            codec().deserialize(data)?;
        ensure!(echo == *q && planned == plan, "mismatched assistant reply");
        let reply = (
            outcome,
            image.map(|(before, after, assistant)| Relationship {
                pair: q.pair(),
                before,
                after,
                assistant,
            }),
        );
        validate(q, plan, &reply)?;
        return Ok(reply);
    }
    let (echo, planned, outcome, image): (
        Command,
        bool,
        Outcome,
        Option<(super::State, super::State)>,
    ) = codec().deserialize(data)?;
    let result = (
        outcome,
        image.map(|(before, after)| Relationship {
            pair: q.pair(),
            before,
            after,
            assistant: None,
        }),
    );
    ensure!(
        echo == *q && planned == plan,
        "mismatched relationship reply"
    );
    validate(q, plan, &result)?;
    Ok(result)
}
