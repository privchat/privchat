use super::*;
use privchat_internal::{
    directory::Token,
    directory_link::catalog::{Request as CatalogRequest, BIZ, HEADER as CATALOG, LIMIT},
    gate_routes::{Publication, Service},
    trace_header,
};

impl ModerationService {
    pub fn with_catalog(mut self) -> Result<Self> {
        ensure!(
            self.planner.is_some() || self.channels.is_some(),
            "catalog needs authoritative device reads"
        );
        self.catalog = Some(crate::catalog_rpc::CatalogEndpoint::new(
            privchat_internal::directory_link::catalog::STICKERS,
        ));
        Ok(self)
    }

    pub fn with_catalog_privacy(mut self) -> Result<Self> {
        ensure!(
            self.planner.is_none(),
            "privacy reads require Msg projection barrier in Raft mode"
        );
        let pool = self
            .channels
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing standalone channels"))?;
        self.catalog
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("catalog disabled"))?
            .enable_privacy(pool);
        Ok(self)
    }

    pub fn with_catalog_push(mut self) -> Result<Self> {
        ensure!(
            self.planner.is_none(),
            "push reads require Msg projection barrier in Raft mode"
        );
        let pool = self
            .channels
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing standalone channels"))?;
        self.catalog
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("catalog disabled"))?
            .enable_push(pool);
        Ok(self)
    }

    pub async fn with_catalog_rtc(mut self) -> Result<Self> {
        let (pool, config) = self
            .mutations
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("catalog RTC requires call configuration"))?;
        self.catalog
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("catalog disabled"))?
            .enable_rtc(pool, config)
            .await?;
        Ok(self)
    }

    async fn catalog_read(
        &self,
        d: &Directory,
        who: &Principal,
        req: &CatalogRequest,
        frame: &[u8],
    ) -> Result<Vec<u8>> {
        let endpoint = self
            .catalog
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("catalog disabled"))?;
        ensure!(
            who.node == req.origin.gate && endpoint.publication().contains(req.method),
            "wrong catalog target"
        );
        let binding = req
            .origin
            .binding
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("anonymous catalog access"))?;
        let user = i64::try_from(binding.user)?;
        let version = i64::try_from(binding.epoch)?;
        let device = uuid::Uuid::parse_str(&binding.device)?;
        ensure!(
            user > 0 && version > 0 && device.to_string() == binding.device && !device.is_nil(),
            "invalid device binding"
        );
        d.require_gate(who, req.token).await?;
        let pool = self
            .planner
            .as_ref()
            .or(self.channels.as_ref())
            .ok_or_else(|| anyhow::anyhow!("no device pool"))?;
        // Both settings reads bind the device and value in the same SQL statement.
        use privchat_internal::gate_routes::methods::{
            ACCOUNT_PRIVACY_GET, DEVICE_PUSH_PREFERENCE_GET,
        };
        if ![ACCOUNT_PRIVACY_GET.id(), DEVICE_PUSH_PREFERENCE_GET.id()].contains(&req.method) {
            ensure!(
                crate::identity::device::session(pool, user, device).await? == Some((version, 0)),
                "inactive device"
            );
        }
        let body = endpoint.dispatch(Some(binding), req.method, frame).await?;
        d.require_gate(who, req.token).await?;
        Ok(body)
    }
}

#[derive(Default, Clone)]
pub(super) struct Links(Arc<Mutex<HashMap<SessionId, Arc<Token>>>>);
impl Links {
    pub(super) fn clear(&self, id: SessionId) {
        self.0.lock().unwrap().remove(&id);
    }
    pub(super) fn bind(&self, id: SessionId, token: Token) {
        self.0.lock().unwrap().insert(id, Arc::new(token));
    }
}
impl Handler {
    pub(super) fn catalog_publication(&self) -> Publication {
        self.moderation
            .as_ref()
            .and_then(|s| s.catalog.as_ref())
            .map(|e| e.publication().clone())
            .unwrap_or_else(|| Publication::local(Service::Logic, &[], &[]))
    }
    pub(super) async fn catalog_call(&self, id: SessionId, packet: Packet, reply: Responder) {
        let Ok(req) = CatalogRequest::decode(packet.metadata()) else {
            return;
        };
        let Ok(header) = trace_header::encode(CATALOG, req.trace) else {
            return;
        };
        let opts = msgtrans::SendOptions::new().metadata(header);
        let deadline =
            tokio::time::Instant::now() + req.budget.min(std::time::Duration::from_secs(2));
        let links = self.catalog_links.clone();
        let current = links
            .0
            .lock()
            .unwrap()
            .get(&id)
            .filter(|t| ***t == req.token)
            .cloned();
        let who = self.peers.lock().unwrap().get(&id).cloned();
        let admitted = packet.biz_type() == BIZ && (1..=LIMIT).contains(&packet.payload().len());
        let (true, Some(grant), Some(who), Some(service), Ok(permit)) = (
            admitted,
            current,
            who,
            self.moderation.clone(),
            self.catalog_tasks.clone().try_acquire_owned(),
        ) else {
            let _ = tokio::time::timeout_at(deadline, reply.respond_with_options(Vec::new(), opts))
                .await;
            return;
        };
        let directory = self.directory.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let result = tokio::time::timeout_at(
                deadline,
                service.catalog_read(&directory, &who, &req, packet.payload()),
            )
            .await;
            let live = links
                .0
                .lock()
                .unwrap()
                .get(&id)
                .is_some_and(|t| Arc::ptr_eq(t, &grant));
            let body = match result {
                Ok(Ok(body)) if live => body,
                _ => Vec::new(),
            };
            let _ = tokio::time::timeout_at(deadline, reply.respond_with_options(body, opts)).await;
        });
    }
}
