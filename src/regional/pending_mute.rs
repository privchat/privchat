//! Denial only, while an applied mute is waiting for its PG cursor.
//! The original group cursor, not the lifetime of the management RPC,
//! determines when the permission change is readable in PostgreSQL.
use super::{Image, SubmitImage, OrderGuard, ACTIVE};
use anyhow::{Context, Result};
use privchat_protocol::{rpc::sync::ClientSubmitRequest, ErrorCode};
use std::sync::{
    atomic::{AtomicI64, Ordering},
    Arc, Mutex, Weak,
};

use privchat_internal::moderation::{Audience, Moderation, Refusal, Target};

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
    store: &privchat_logic::channel::access::Request<'_>,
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
    let audience = store.mute_audience(channel, target).await?;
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

impl Candidate {
    pub(crate) fn matches_channel(&self, channel: u64) -> bool {
        self.mute.channel as u64 == channel
    }

    pub(crate) async fn deny_unclaimed(
        self,
        reads: &dyn Moderation,
        device: &str,
        local: u64,
        legacy: Option<&str>,
    ) -> Result<Option<ErrorCode>> {
        if reads.claimed(self.sender, device, local, legacy).await? {
            return Ok(None);
        }
        self.deny(reads).await
    }

    async fn deny(self, reads: &dyn Moderation) -> Result<Option<ErrorCode>> {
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
                reads,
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
        Ok(Some(match code {
            Refusal::MemberMuted => ErrorCode::MemberMuted,
            Refusal::GroupMuted => ErrorCode::GroupMuted,
        }))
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
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .unwrap();
        assert!(in_flight
            .deny(&privchat_logic::message_backend::Embedded::new(pool).moderation())
            .await
            .unwrap()
            .is_none());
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
