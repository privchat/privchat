//! Gate uses only transport metadata. The catalog body stays opaque end to end.
use super::*;
use directory_agent::{CatalogLink, Settings, View};
use gate_routes::{Publication, Service, SessionRoutes};
use tokio::sync::watch;

pub(super) const AUTH: u8 = 1;
pub(super) const AUTH_RESPONSE: u8 = 2;
pub(super) const RPC: u8 = directory_link::catalog::BIZ;
pub(super) type Channel = watch::Receiver<Option<Arc<CatalogLink>>>;
pub(super) struct Session {
    pub(super) routes: SessionRoutes,
    link: Weak<CatalogLink>,
}

pub(super) fn start(view: View, cfg: Settings) -> Channel {
    let (tx, rx) = watch::channel(None);
    tokio::spawn(async move {
        let mut backoff = 1;
        while !tx.is_closed() {
            if view.live() {
                if let Ok(link) = view.connect_catalog(&cfg).await {
                    let link = Arc::new(link);
                    if !link.publication().ids().is_empty() {
                        backoff = 1;
                        tx.send_replace(Some(link.clone()));
                        eprintln!(
                            "Gate catalog ready methods={}",
                            link.publication().ids().len()
                        );
                        while !tx.is_closed() && link.connected().await {
                            sleep(Duration::from_millis(250)).await;
                        }
                        tx.send_replace(None);
                    }
                    if let Ok(link) = Arc::try_unwrap(link) {
                        let _ = link.shutdown().await;
                    }
                }
            }
            sleep(Duration::from_millis(backoff * 250)).await;
            backoff = (backoff * 2).min(60);
        }
    });
    rx
}

pub(super) fn negotiate(
    channel: &Channel,
    metadata: &[u8],
) -> Result<Option<(Arc<Session>, Bytes)>> {
    let Some(link) = channel.borrow().clone() else {
        return Ok(None);
    };
    if !link.live() {
        return Ok(None);
    }
    let msg = Publication::local(Service::Msg, &[], &[]);
    let proposal = SessionRoutes::authorize(
        metadata,
        directory_link::catalog::GATE_METHODS,
        link.publication(),
        &msg,
    )
    .map_err(|e| anyhow::anyhow!("catalog authorization metadata {e:?}"))?;
    Ok(proposal.map(|(routes, ack)| {
        (
            Arc::new(Session {
                routes,
                link: Arc::downgrade(&link),
            }),
            ack.into(),
        )
    }))
}

impl RemoteMsgBackend {
    pub(super) async fn catalog_rpc(
        &self,
        sid: SessionId,
        snapshot: &sessions::Snapshot<Session, Link>,
        origin: &Origin,
        p: Packet,
        trace: uuid::Uuid,
        remaining: Duration,
    ) -> Result<Bytes> {
        let msg = snapshot.link();
        let session = snapshot.pinned.as_ref().context("missing catalog session")?;
        let destination = session
            .routes
            .request(p.biz_type(), p.metadata())
            .map_err(|e| anyhow::anyhow!("catalog route {e:?}"))?;
        ensure!(
            destination.service == Service::Logic,
            "unexpected catalog service"
        );
        let method = destination.rpc_id.context("missing catalog method")?;
        let logic = session.link.upgrade().context("retired catalog link")?;
        let current = || {
            msg.deadline.live()
                && msg.authorized()
                && self
                    .catalog
                    .as_ref()
                    .is_some_and(|rx| rx.borrow().as_ref().is_some_and(|l| Arc::ptr_eq(l, &logic)))
                && self.sessions.current(sid, snapshot)
        };
        ensure!(
            current(),
            "retired catalog sender"
        );
        let body = logic
            .forward_on(msg.target.as_ref().map(|(_, target)| target), method, origin, trace, remaining, p.into_payload(), current)
            .await?;
        ensure!(
            current(),
            "retired catalog response"
        );
        Ok(body)
    }
}
