//! The same authorization lifetime protects one message and an ordered pair.
//! No database fallback once the coordinator has installed a remote source.
use super::*;
use privchat_internal::{
    directory_link::admissions::permit::{Action, DeviceSend, Reply, Request, Sender},
    remote_projection::DevicePermits,
};
use proposal::admission::{Decision, Send as Input};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use uuid::Uuid;

pub(super) enum Authorization {
    Local(Admission),
    Remote {
        decisions: VecDeque<Decision>,
        lease: Option<Lease>,
    },
}

pub(super) enum Payload {
    One(MessageProposal),
    Pair(Vec<Vec<u8>>),
}

impl Payload {
    async fn replicate(self) -> Result<()> {
        let authority = ACTIVE.get().context("no authority")?;
        match self {
            Self::One(p) => authority.replicate_message(p).await,
            Self::Pair(entries) => authority.replicate_series(entries).await,
        }
    }
}

struct Session {
    source: DevicePermits,
    id: Uuid,
    trace: Uuid,
}

impl Session {
    async fn call(&self, action: Action) -> Result<Reply> {
        self.source
            .remote
            .permit(
                &Request {
                    term: self.source.term.try_into()?,
                    id: self.id,
                    action,
                },
                self.trace,
            )
            .await
    }

    async fn release(&self, action: Action) {
        if !matches!(self.call(action).await, Ok(Reply::Released)) {
            tracing::error!(request=%self.id, "uncertain Logic permit release");
            (self.source.retire)()
        }
    }
}

// Drop before handoff cannot authorize replication. After handoff the
// independent task takes ownership, so Drop cannot race a pending bind.
pub(super) struct Lease(Option<Session>);
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            tokio::spawn(async move { session.release(Action::Cancel).await });
        }
    }
}

impl Authorization {
    pub(super) async fn begin(
        repo: &PgMessageRepository,
        rows: &[(&AtomicMessageCommitRequest, DeviceFence<'_>)],
        pending_head: bool,
    ) -> Result<Option<Self>> {
        let Some(source) = ACTIVE.get().and_then(|a| a.device_permits()) else {
            return Ok(Some(Self::Local(Admission::begin(repo.embedded_pool()?).await?)));
        };
        let rows = rows.iter().map(|(r, fence)| {
            let device = crate::auth::parse_device_id(fence.device)
                .map_err(|_| anyhow::anyhow!("invalid device"))?;
            Ok((*r, Sender::Device(device, fence.version)))
        }).collect::<Result<Vec<_>>>()?;
        Self::remote(repo, source, &rows, pending_head).await
    }

    pub(super) async fn service(
        repo: &PgMessageRepository,
        r: &AtomicMessageCommitRequest,
        guard: Option<SenderGuard>,
        pending_head: bool,
    ) -> crate::error::Result<Self> {
        let Some(source) = ACTIVE.get().and_then(|a| a.device_permits()) else {
            let mut tx = Admission::begin(repo.embedded_pool()?).await.map_err(failure)?;
            if let Some(guard) = guard {
                tx.lock_sender(guard, r.message.sender_id, r.message.channel_id).await?;
            }
            return Ok(Self::Local(tx));
        };
        let identity = match guard {
            None => Sender::Internal,
            Some(SenderGuard::System) => Sender::System,
            Some(SenderGuard::Assistant(owner)) => Sender::Assistant(owner.try_into().map_err(failure)?),
            Some(SenderGuard::Device(..)) => return Err(failure("device requires a session fence")),
        };
        Self::remote(repo, source, &[(r, identity)], pending_head).await
            .map_err(|e| match e.downcast::<privchat_logic::message_commit::CommitError>() {
                Ok(error) => error.into(),
                Err(other) => proposal_failure(other),
            })?.ok_or_else(channel_batch::busy)
    }

    async fn remote(
        repo: &PgMessageRepository,
        source: &DevicePermits,
        rows: &[(&AtomicMessageCommitRequest, Sender)],
        pending_head: bool,
    ) -> Result<Option<Self>> {
        ensure!(
            repo.receipt_view().is_some(),
            "missing Logic position planner"
        );
        ensure!((1..=2).contains(&rows.len()), "invalid device batch");
        let channel = rows[0].0.message.channel_id.try_into()?;
        let mut hash = Sha256::new();
        let mut sends = Vec::with_capacity(rows.len());
        for (r, identity) in rows {
            ensure!(
                r.message.channel_id == rows[0].0.message.channel_id,
                "mixed channels"
            );
            let body = r.event.encode_fb()?;
            hash.update((body.len() as u64).to_be_bytes());
            hash.update(&body);
            sends.push(DeviceSend {
                sender: r.message.sender_id.try_into()?,
                message: r.message.message_id.try_into()?,
                identity: *identity,
                kind: crate::model::channel::ChannelType::from_wire_u8(r.channel_type as u8)
                    .context("invalid channel type")?
                    .to_i16(),
                pending_head,
                files: r
                    .attachment_refs
                    .iter()
                    .map(|f| i64::try_from(f.file_id))
                    .collect::<std::result::Result<_, _>>()?,
            });
        }
        let q = Request {
            term: source.term.try_into()?,
            id: Uuid::new_v4(),
            action: Action::Prepare {
                digest: hash.finalize().into(),
                channel,
                rows: sends,
            },
        };
        q.validate()?;
        let session = Session {
            source: source.clone(),
            id: q.id,
            trace: crate::context::current_trace_id().unwrap_or_else(Uuid::new_v4),
        };
        // If the caller disappears during PREPARE, the returned Lease is
        // dropped by the task and closes the unbound transaction.
        let pair = rows.len() == 2;
        tokio::spawn(async move {
            let reply = match session.call(q.action).await {
                Ok(r) => r,
                Err(error) => {
                    tracing::error!(%error,request=%session.id,"unknown Logic preparation");
                    (session.source.retire)()
                }
            };
            let refusal = match reply {
                Reply::Prepared(accepted) => {
                    let decisions = accepted
                        .into_iter()
                        .map(|a| Decision::Accepted {
                            channel_type: a.kind,
                            membership_version: a.version,
                            recipients: a.recipients,
                        })
                        .collect();
                    return Ok(Some(Self::Remote {
                        decisions,
                        lease: Some(Lease(Some(session))),
                    }));
                }
                Reply::SenderDenied => {
                    return Err(privchat_logic::message_commit::CommitError::Authorization(
                        "sender authorization changed".into(),
                    ).into())
                }
                Reply::Unavailable => {
                    return Err(AdmissionRejected("Logic permit unavailable").into())
                }
                Reply::Reconcile => (session.source.retire)(),
                Reply::Stale(_) => Decision::StaleDevice,
                Reply::Denied(_, membership_version) => Decision::Denied { membership_version },
                Reply::InvalidFile(_, id) => Decision::InvalidAttachment(id.try_into()?),
                _ => anyhow::bail!("unexpected permit result"),
            };
            // A denied pair has already rolled back. Re-evaluate each in FIFO order.
            if pair {
                return Ok(None);
            }
            Ok(Some(Self::Remote {
                decisions: VecDeque::from([refusal]),
                lease: None,
            }))
        })
        .await?
    }

    pub(super) async fn authorize(&mut self, input: Input<'_>) -> Result<Decision> {
        match self {
            Self::Local(tx) => tx.authorize(input, crate::config::is_system_user).await,
            Self::Remote { decisions, .. } => {
                decisions.pop_front().context("missing permit decision")
            }
        }
    }
    pub(super) async fn release(self) -> Result<()> {
        match self {
            Self::Local(tx) => tx.release().await?,
            Self::Remote { lease, .. } => ensure!(lease.is_none(), "unexpected live refusal"),
        }
        Ok(())
    }
    pub(super) async fn position(&mut self, ch: i64) -> Result<(i64, i64)> {
        match self {
            Self::Local(tx) => tx.position(ch).await,
            Self::Remote { .. } => anyhow::bail!("missing Logic position planner"),
        }
    }
    pub(super) async fn submit<G: Send + 'static>(
        self,
        order: G,
        payload: Payload,
    ) -> (G, Result<()>) {
        let (decisions, mut lease) = match self {
            Self::Local(tx) => return tx.submit(order, payload.replicate()).await,
            Self::Remote {
                decisions,
                lease: Some(lease),
            } => (decisions, lease),
            _ => return (order, Err(anyhow::anyhow!("no active permit"))),
        };
        if !decisions.is_empty() {
            return (order, Err(anyhow::anyhow!("partial device batch")));
        }
        let session = lease.0.take().expect("unconsumed permit");
        let retire = session.source.retire;
        let handoff = tokio::spawn(async move {
            let bind = session.source.claim;
            let id = *session.id.as_bytes();
            let term = session.source.term;
            let claim = match &payload {
                Payload::One(p) => bind(id, term, &[p.encoded()]),
                Payload::Pair(entries) => bind(id, term, &[&entries[0], &entries[1]]),
            };
            let claim = match claim {
                Ok(q) => q,
                Err(e) => {
                    session.release(Action::Cancel).await;
                    return (order, Err(e));
                }
            };
            if !matches!(
                session.call(Action::Bind(claim.clone())).await,
                Ok(Reply::Bound)
            ) {
                tracing::error!(request=%session.id,"unconfirmed permit binding");
                retire()
            }
            if let Err(error) = payload.replicate().await {
                if error.is::<AdmissionRejected>() {
                    session.release(Action::NotSubmitted(claim)).await;
                    return (order, Err(error));
                }
                tracing::error!(request=%session.id,%error,"bound proposal requires takeover");
                retire()
            }
            session.release(Action::Applied(claim)).await;
            (order, Ok(()))
        });
        handoff.await.unwrap_or_else(|_| retire())
    }
}
