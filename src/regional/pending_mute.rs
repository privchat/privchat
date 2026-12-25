//! Denial only, while an applied mute is waiting for its PG cursor.
//! The original group cursor, not the lifetime of the management RPC,
//! determines when the permission change is readable in PostgreSQL.
use super::{Image, OrderGuard, ACTIVE};
use anyhow::{Context, Result};
use privchat_protocol::{rpc::sync::ClientSubmitRequest, ErrorCode};
use std::sync::{
    atomic::{AtomicI64, Ordering},
    Arc, Mutex, Weak,
};

pub(super) enum Target {
    Member { user: i64, until: i64 },
    Group,
}

enum Audience {
    Member { user: i64, until: i64 },
    // Ordinary active members only. Preserve the precedence of personal mutes.
    Group(Vec<(i64, i64)>),
    LargeGroup(sqlx::PgPool),
}

const MAX_FROZEN: usize = 65536;
const ORDINARY: &str = "SELECT user_id, COALESCE(mute_until,0) FROM privchat_group_members
    WHERE group_id=$1 AND role=2 AND left_at IS NULL";

impl Audience {
    async fn load(pool: &sqlx::PgPool, channel: i64, target: Target) -> Result<Self> {
        match target {
            Target::Member { user, until } => Ok(Self::Member { user, until }),
            Target::Group => {
                // ORDER excludes changes to group membership from the completed
                // preflight until the projection wait ends. No roster enters Raft.
                let members = sqlx::query_as(&format!("{ORDINARY} ORDER BY user_id LIMIT $2"))
                    .bind(channel)
                    .bind((MAX_FROZEN + 1) as i64)
                    .fetch_all(pool)
                    .await?;
                Ok(if members.len() > MAX_FROZEN {
                    Self::LargeGroup(pool.clone())
                } else {
                    Self::Group(members)
                })
            }
        }
    }

    async fn refusal(&self, channel: i64, sender: i64, now: i64) -> Result<Option<ErrorCode>> {
        let until = match self {
            Self::Member { user, until } => {
                return Ok((*user == sender && *until > now).then_some(ErrorCode::MemberMuted));
            }
            Self::Group(members) => members
                .binary_search_by_key(&sender, |row| row.0)
                .ok()
                .map(|index| members[index].1),
            Self::LargeGroup(pool) => {
                let sql = format!("{ORDINARY} AND user_id=$2");
                let row: Option<(i64, i64)> = tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    sqlx::query_as(&sql)
                        .bind(channel)
                        .bind(sender)
                        .fetch_optional(pool),
                )
                .await??;
                row.map(|v| v.1)
            }
        };
        Ok(until.map(|end| {
            if end > now {
                ErrorCode::MemberMuted
            } else {
                ErrorCode::GroupMuted
            }
        }))
    }
}

struct Mute {
    order: Weak<OrderGuard>,
    progress: tokio::sync::watch::Receiver<u64>,
    index: u64,
    channel: i64,
    audience: Audience,
    version: i64,
}

pub(crate) struct Candidate {
    mute: Arc<Mute>,
    sender: i64,
}

// Positive IDs match a single member, -1 selects a group, 0 is the idle path.
static USER: AtomicI64 = AtomicI64::new(0);
static LIVE: Mutex<Weak<Mute>> = Mutex::new(Weak::new());

impl Mute {
    fn pending(&self) -> bool {
        self.progress.has_changed().is_ok() && *self.progress.borrow() < self.index
    }

    fn publish(self: Arc<Self>, filter: i64) {
        if !self.pending() {
            return;
        }
        {
            let mut live = LIVE.lock().unwrap();
            *live = Arc::downgrade(&self);
            USER.store(filter, Ordering::Release);
        }
        // Do not keep ORDER or the projector sender alive during a long outage.
        // A new exclusive command must pass the projection barrier, so only
        // one unprojected membership command is eligible at any point.
        tokio::spawn(async move {
            let mut progress = self.progress.clone();
            let _ = progress.wait_for(|n| *n >= self.index).await;
            let mut live = LIVE.lock().unwrap();
            if live.ptr_eq(&Arc::downgrade(&self)) {
                USER.store(0, Ordering::Release);
                *live = Weak::new();
            }
        });
    }
}

pub(crate) async fn submit(
    image: &Image,
    order: Option<&Arc<OrderGuard>>,
    pool: &sqlx::PgPool,
) -> Result<()> {
    let Image::Membership(change) = image else {
        anyhow::bail!("expected membership command");
    };
    let Some((channel, version, target)) = change.mute_target() else {
        return image.submit_projected().await;
    };
    image.validate()?;
    let sender = match target {
        Target::Member { user, .. } => user,
        Target::Group => -1,
    };
    let order = Arc::downgrade(order.context("missing moderation guard")?);
    let audience = Audience::load(pool, channel, target).await?;
    ACTIVE
        .get()
        .context("no authority")?
        .replicate_moderation(
            serde_json::to_vec(image)?,
            Box::new(move |progress, index| {
                Arc::new(Mute {
                    order,
                    channel,
                    audience,
                    version,
                    progress,
                    index,
                })
                .publish(sender);
            }),
        )
        .await
}

pub(crate) fn for_sender(user: u64) -> Option<Candidate> {
    let sender = i64::try_from(user).ok()?;
    let filter = USER.load(Ordering::Acquire);
    if sender <= 0 || (filter != -1 && filter != sender) {
        return None;
    }
    let mute = LIVE.lock().unwrap().upgrade()?;
    mute.pending().then_some(Candidate { mute, sender })
}

pub(crate) fn matching(user: u64, body: &[u8]) -> Option<(Candidate, u64)> {
    let candidate = for_sender(user)?;
    let request: ClientSubmitRequest = serde_json::from_slice(body).ok()?;
    (candidate.matches_channel(request.channel_id)
        && request.channel_type == 2
        && request.local_message_id != 0
        && !request.command_type.eq_ignore_ascii_case("forward"))
    .then_some((candidate, request.local_message_id))
}

// The exclusive moderation preflight drained older projections. A claim
// found here must follow the normal fenced receipt path, never a new denial.
// Look up keys only, without loading a possibly large historical message.
async fn claimed(
    pool: &sqlx::PgPool,
    sender: i64,
    device: &str,
    local: u64,
    legacy: Option<&str>,
) -> Result<bool> {
    if local == 0 {
        return Ok(false);
    }
    Ok(tokio::time::timeout(
        std::time::Duration::from_millis(500),
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM privchat_client_msg_registry
            WHERE sender_id=$1 AND device_id=$2 AND local_message_id=$3)
            OR EXISTS (SELECT FROM privchat_message_dedup WHERE dedup_key=$4)",
        )
        .bind(sender)
        .bind(device)
        .bind(local as i64)
        .bind(legacy)
        .fetch_one(pool),
    )
    .await??)
}

impl Candidate {
    pub(crate) fn matches_channel(&self, channel: u64) -> bool {
        self.mute.channel as u64 == channel
    }

    pub(crate) async fn deny_unclaimed(
        self,
        pool: &sqlx::PgPool,
        device: &str,
        local: u64,
        legacy: Option<&str>,
    ) -> Result<Option<ErrorCode>> {
        if claimed(pool, self.sender, device, local, legacy).await? {
            return Ok(None);
        }
        self.deny().await
    }

    async fn deny(self) -> Result<Option<ErrorCode>> {
        // During the RPC share its exclusive guard. After a timeout acquire
        // the ordinary send guard, then recheck the original group's cursor.
        // Never wait behind a newer policy writer with an old decision.
        let original = self.mute.order.upgrade();
        let _shared = if original.is_none() {
            Some(super::ORDER.try_read().context("policy writer active")?)
        } else {
            None
        };
        if !self.mute.pending() {
            return Ok(None);
        }
        let Some(code) = self
            .mute
            .audience
            .refusal(
                self.mute.channel,
                self.sender,
                chrono::Utc::now().timestamp_millis(),
            )
            .await?
        else {
            return Ok(None);
        };
        if !self.mute.pending() {
            return Ok(None);
        }
        Image::SendDenied {
            channel: self.mute.channel,
            sender: self.sender,
            membership_version: self.mute.version,
        }
        .submit()
        .await?;
        Ok(Some(code))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn refusal_follows_original_cursor_after_rpc_cancellation() {
        static TEST_ORDER: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());
        let order = Arc::new(OrderGuard {
            lock: Some(TEST_ORDER.write().await),
            timing: None,
        });
        let user = 85731;
        let (tx, progress) = tokio::sync::watch::channel(9);
        let mute = Arc::new(Mute {
            order: Arc::downgrade(&order),
            progress,
            index: 11,
            channel: 42,
            audience: Audience::Member {
                user,
                until: i64::MAX,
            },
            version: 19,
        });
        let body = |channel, kind, local| {
            serde_json::to_vec(&serde_json::json!({
                "channel_id":channel, "channel_type":kind, "local_message_id":local,
                "last_pts":1, "command_type":"text", "payload":{}, "client_timestamp":10
            }))
            .unwrap()
        };
        let uid = user as u64;
        assert!(matching(uid, &body(42, 2, 1)).is_none());
        let (ready, registered) = tokio::sync::oneshot::channel();
        let writer = tokio::spawn(async move {
            mute.publish(user);
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(order);
        });
        registered.await.unwrap();
        assert!(matching(uid + 1, &body(42, 2, 1)).is_none());
        assert!(matching(uid, &body(43, 2, 1)).is_none());
        assert!(matching(uid, &body(42, 1, 1)).is_none());
        assert!(matching(uid, &body(42, 2, 0)).is_none());
        assert!(matching(uid, b"invalid").is_none());
        let (in_flight, local) = matching(uid, &body(42, 2, 1)).unwrap();
        writer.abort();
        assert!(writer.await.unwrap_err().is_cancelled());
        assert!(TEST_ORDER.try_write().is_ok());
        tx.send_replace(10);
        assert!(matching(uid, &body(42, 2, 1)).is_some());
        let (next_tx, progress) = tokio::sync::watch::channel(0);
        tx.send_replace(11);
        assert!(matching(uid, &body(42, 2, 1)).is_none());
        assert_eq!(local, 1);
        assert!(in_flight.deny().await.unwrap().is_none());
        Arc::new(Mute {
            order: Weak::new(),
            progress,
            index: 2,
            channel: 42,
            audience: Audience::Group(vec![(user, 0)]),
            version: 20,
        })
        .publish(-1);
        tokio::task::yield_now().await;
        assert!(matching(uid, &body(42, 2, 1)).is_some());
        drop(next_tx);
        assert!(matching(uid, &body(42, 2, 1)).is_none());
        tokio::task::yield_now().await;
        assert_eq!(USER.load(Ordering::Acquire), 0);
    }
}

#[tokio::test]
async fn group_refusal_requires_ordinary_membership_and_preserves_personal_mute() {
    let group = Audience::Group(vec![(3, 0), (7, 101)]);
    assert!(group.refusal(42, 1, 100).await.unwrap().is_none());
    assert!(group.refusal(42, 2, 100).await.unwrap().is_none());
    assert_eq!(
        group.refusal(42, 3, 100).await.unwrap(),
        Some(ErrorCode::GroupMuted)
    );
    assert_eq!(
        group.refusal(42, 7, 100).await.unwrap(),
        Some(ErrorCode::MemberMuted)
    );
    assert_eq!(
        group.refusal(42, 7, 101).await.unwrap(),
        Some(ErrorCode::GroupMuted)
    );
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL fixture"]
async fn group_refusal_roster_boundary_in_postgres() -> Result<()> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?)
        .await?;
    // Connection-local table only. Exercise the real roster limit and SQL fallback.
    sqlx::raw_sql(
        "CREATE TEMP TABLE privchat_group_members (
            group_id bigint, user_id bigint, role smallint, left_at bigint, mute_until bigint,
            PRIMARY KEY(group_id, user_id));
        INSERT INTO privchat_group_members VALUES (42,1,0,NULL,NULL), (42,2,1,NULL,NULL),
            (42,3,2,10,NULL), (43,4,2,NULL,NULL);
        INSERT INTO privchat_group_members
            SELECT 42, i, 2, NULL, CASE WHEN i=5 THEN 101 END FROM generate_series(5,65540) AS i;",
    )
    .execute(&pool)
    .await?;
    let frozen = Audience::load(&pool, 42, Target::Group).await?;
    assert!(matches!(&frozen, Audience::Group(v) if v.len()==MAX_FROZEN));
    sqlx::query("INSERT INTO privchat_group_members VALUES (42,65541,2,NULL,NULL)")
        .execute(&pool)
        .await?;
    let large = Audience::load(&pool, 42, Target::Group).await?;
    assert!(matches!(large, Audience::LargeGroup(_)));
    for audience in [&frozen, &large] {
        for user in 1..=4 {
            assert!(audience.refusal(42, user, 100).await?.is_none());
        }
        assert_eq!(
            audience.refusal(42, 5, 100).await?,
            Some(ErrorCode::MemberMuted)
        );
        assert_eq!(
            audience.refusal(42, 65540, 100).await?,
            Some(ErrorCode::GroupMuted)
        );
    }
    assert_eq!(
        large.refusal(42, 65541, 100).await?,
        Some(ErrorCode::GroupMuted)
    );
    assert!(frozen.refusal(42, 65541, 100).await?.is_none());
    let held = pool.acquire().await?;
    assert!(large.refusal(42, 65541, 100).await.is_err());
    drop(held);
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL fixture"]
async fn projected_claim_precedes_mute_for_both_transports() -> Result<()> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?)
        .await?;
    sqlx::raw_sql("CREATE TEMP TABLE privchat_client_msg_registry(sender_id bigint, device_id text, local_message_id bigint);
        CREATE TEMP TABLE privchat_message_dedup(dedup_key text);
        INSERT INTO privchat_client_msg_registry VALUES(11,'phone',-1);
        INSERT INTO privchat_message_dedup VALUES('client:11:phone:7')").execute(&pool).await?;
    for legacy in [None, Some("unclaimed")] {
        assert!(claimed(&pool, 11, "phone", u64::MAX, legacy).await?);
        assert!(!claimed(&pool, 12, "phone", u64::MAX, legacy).await?);
        assert!(!claimed(&pool, 11, "tablet", u64::MAX, legacy).await?);
        assert!(!claimed(&pool, 11, "phone", 7, legacy).await?);
    }
    assert!(claimed(&pool, 11, "phone", 7, Some("client:11:phone:7")).await?);
    pool.close().await;
    assert!(claimed(&pool, 11, "phone", 7, None).await.is_err());
    assert!(!claimed(&pool, 11, "phone", 0, None).await?);
    Ok(())
}
