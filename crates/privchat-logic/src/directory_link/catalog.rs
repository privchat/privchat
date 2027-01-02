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

    pub async fn with_catalog_lists(mut self) -> Result<Self> {
        ensure!(
            self.planner.is_none(),
            "lists require the Msg projection barrier in Raft mode"
        );
        let pool = self
            .channels
            .as_ref()
            .context("missing standalone channels")?;
        self.catalog
            .as_mut()
            .context("catalog disabled")?
            .enable_lists(pool)
            .await?;
        Ok(self)
    }

    pub async fn with_catalog_contacts(mut self) -> Result<Self> {
        ensure!(
            self.planner.is_none(),
            "contacts require the Msg projection barrier in Raft mode"
        );
        let pool = self
            .channels
            .as_ref()
            .context("missing standalone channels")?;
        self.catalog
            .as_mut()
            .context("catalog disabled")?
            .enable_contacts(pool)
            .await?;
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

    pub async fn with_catalog_status(mut self) -> Result<Self> {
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
            .enable_status(pool)
            .await?;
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

    pub fn with_catalog_call_register(mut self) -> Result<Self> {
        ensure!(
            self.planner.is_none()
                && self.channels.is_some()
                && self.call_provider.is_some()
                && self
                    .mutations
                    .as_ref()
                    .is_some_and(|(_, cfg)| cfg.push.enabled),
            "standalone call push provider and enabled call push required"
        );
        self.catalog
            .as_mut()
            .context("catalog disabled")?
            .enable_call_register()?;
        Ok(self)
    }

    async fn check_call_provider(
        &self,
        platform: privchat_protocol::rpc::call::CallPushPlatform,
    ) -> Result<()> {
        ensure!(
            self.call_provider
                .as_ref()
                .is_some_and(|p| p.supports(platform)),
            "unsupported call push"
        );
        let (pool, config) = self.mutations.as_ref().context("missing call config")?;
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        let caps = crate::call_store::rtc::public_capabilities(&mut tx, config).await?;
        tx.commit().await?;
        ensure!(config.push.enabled && caps.enabled, "calls disabled");
        Ok(())
    }

    pub fn with_catalog_call_unregister(mut self) -> Result<Self> {
        ensure!(
            self.planner.is_none() && self.channels.is_some(),
            "standalone channel writer required"
        );
        self.catalog
            .as_mut()
            .context("catalog disabled")?
            .enable_call_unregister()?;
        Ok(self)
    }

    pub fn with_catalog_block_write(mut self) -> Result<Self> {
        ensure!(
            self.planner.is_none() && self.channels.is_some(),
            "standalone channel writer required"
        );
        self.catalog
            .as_mut()
            .context("catalog disabled")?
            .enable_block_write()?;
        Ok(self)
    }

    pub fn with_catalog_privacy_write(mut self) -> Result<Self> {
        ensure!(
            self.planner.is_none() && self.commits.is_some(),
            "standalone writer required"
        );
        self.catalog
            .as_mut()
            .context("catalog disabled")?
            .enable_privacy_write()?;
        Ok(self)
    }

    pub fn with_catalog_registration(mut self) -> Result<Self> {
        ensure!(
            self.planner.is_none() && self.commits.is_some(),
            "standalone writer required"
        );
        self.catalog
            .as_mut()
            .context("catalog disabled")?
            .enable_registration()?;
        Ok(self)
    }

    pub fn with_catalog_push_write(mut self) -> Result<Self> {
        ensure!(
            self.planner.is_none() && self.commits.is_some(),
            "standalone writer required"
        );
        self.catalog
            .as_mut()
            .context("catalog disabled")?
            .enable_push_write()?;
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

    async fn catalog_dispatch(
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
        if privchat_internal::directory_link::catalog::requires_writer(req.method) {
            let pool = if privchat_internal::directory_link::catalog::block_write(req.method)
                || req.method == privchat_internal::gate_routes::methods::CALL_PUSH_REGISTER.id()
                || req.method == privchat_internal::gate_routes::methods::CALL_PUSH_UNREGISTER.id()
            {
                self.channels.as_ref()
            } else {
                self.commits.as_ref()
            };
            return fenced_write(
                self,
                pool.context("writer disabled")?,
                d,
                who,
                req,
                binding,
                frame,
            )
            .await;
        }
        let pool = self
            .planner
            .as_ref()
            .or(self.channels.as_ref())
            .ok_or_else(|| anyhow::anyhow!("no device pool"))?;
        // These reads bind the device and value in the same SQL statement.
        use privchat_internal::gate_routes::methods::{
            ACCOUNT_PRIVACY_GET, CONTACT_BLACKLIST_CHECK, CONTACT_BLACKLIST_LIST,
            CONTACT_FRIEND_CHECK, CONTACT_FRIEND_PENDING, DEVICE_PUSH_PREFERENCE_GET,
            DEVICE_PUSH_STATUS,
        };
        if ![
            CONTACT_FRIEND_PENDING.id(),
            CONTACT_BLACKLIST_LIST.id(),
            CONTACT_FRIEND_CHECK.id(),
            CONTACT_BLACKLIST_CHECK.id(),
            ACCOUNT_PRIVACY_GET.id(),
            DEVICE_PUSH_STATUS.id(),
            DEVICE_PUSH_PREFERENCE_GET.id(),
        ]
        .contains(&req.method)
        {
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
                service.catalog_dispatch(&directory, &who, &req, packet.payload()),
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

/// Approved settings and relationship commands share a device and writer fence. No Msg lease secret leaves the writer.
async fn fenced_write(
    service: &ModerationService,
    pool: &sqlx::PgPool,
    d: &Directory,
    who: &Principal,
    req: &CatalogRequest,
    binding: &privchat_internal::Binding,
    frame: &[u8],
) -> Result<Vec<u8>> {
    use crate::{
        identity::push::preference,
        remote_projection::bootstrap::{audit_marker, check_writer},
        single_instance_guard::WRITER_DRAIN,
        startup::HAS_RAFT_METADATA,
    };
    use privchat_internal::{
        client_rpc::{RPCMessageRequest, RPCMessageResponse},
        directory::Role,
        gate_routes::methods::{
            ACCOUNT_PRIVACY_UPDATE, CALL_PUSH_REGISTER, CALL_PUSH_UNREGISTER,
            CONTACT_BLACKLIST_ADD, CONTACT_BLACKLIST_REMOVE, DEVICE_PUSH_PREFERENCE_UPDATE,
            DEVICE_PUSH_UPDATE,
        },
    };
    use privchat_protocol::ErrorCode;
    let writer = req.writer.as_ref().context("missing bound writer")?;
    let input = match RPCMessageRequest::decode(frame) {
        Ok(input) => input,
        Err(message) => return RPCMessageResponse::error(400, message.into()).encode(),
    };
    let privacy = req.method == ACCOUNT_PRIVACY_UPDATE.id();
    use crate::relationship::command::{commit_checked, Action, Command, Outcome};
    use privchat_protocol::rpc::{BlacklistAddRequest, BlacklistRemoveRequest};
    let method = if req.method == CALL_PUSH_REGISTER.id() {
        CALL_PUSH_REGISTER
    } else if req.method == CALL_PUSH_UNREGISTER.id() {
        CALL_PUSH_UNREGISTER
    } else if req.method == DEVICE_PUSH_UPDATE.id() {
        DEVICE_PUSH_UPDATE
    } else if req.method == CONTACT_BLACKLIST_ADD.id() {
        CONTACT_BLACKLIST_ADD
    } else if req.method == CONTACT_BLACKLIST_REMOVE.id() {
        CONTACT_BLACKLIST_REMOVE
    } else if privacy {
        ACCOUNT_PRIVACY_UPDATE
    } else {
        DEVICE_PUSH_PREFERENCE_UPDATE
    };
    if req.method != method.id() || input.route != method.path() {
        return RPCMessageResponse::error(
            ErrorCode::ResourceNotFound.code() as i32,
            "unknown RPC method".into(),
        )
        .encode();
    }
    enum Change {
        CallPush(Option<privchat_protocol::rpc::call::CallPushRegisterRequest>),
        Registration(privchat_protocol::rpc::device::DevicePushUpdateRequest),
        Relationship(Command),
        Privacy(crate::privacy::PrivacySettingsUpdate),
        Push(privchat_protocol::rpc::device::DevicePushPreferenceUpdateRequest),
    }
    let parsed = if method == CALL_PUSH_REGISTER {
        serde_json::from_value(input.body)
            .map(|q| Change::CallPush(Some(q)))
            .map_err(|_| "Invalid call request".to_owned())
    } else if method == CALL_PUSH_UNREGISTER {
        (input.body == serde_json::json!({}))
            .then_some(Change::CallPush(None))
            .ok_or_else(|| "Empty call push unregister body required".to_owned())
    } else if method == DEVICE_PUSH_UPDATE {
        crate::identity::push::registration::parse_update(input.body, Some(&binding.device))
            .map(Change::Registration)
    } else if method == CONTACT_BLACKLIST_ADD || method == CONTACT_BLACKLIST_REMOVE {
        let args = if method == CONTACT_BLACKLIST_ADD {
            serde_json::from_value::<BlacklistAddRequest>(input.body)
                .map(|q| (q.blocked_user_id, Action::Block(None)))
        } else {
            serde_json::from_value::<BlacklistRemoveRequest>(input.body)
                .map(|q| (q.blocked_user_id, Action::Unblock))
        };
        args.map_err(|e| format!("请求参数格式错误: {e}"))
            .and_then(|(peer, action)| {
                Command::new(binding.user, peer, action)
                    .map(Change::Relationship)
                    .map_err(|_| "无效的黑名单用户".to_owned())
            })
    } else if privacy {
        crate::privacy::rpc::parse_update(input.body).map(Change::Privacy)
    } else {
        preference::parse_update(input.body).map(Change::Push)
    };
    let patch = match parsed {
        Ok(patch) => patch,
        Err(e) => {
            return RPCMessageResponse::error(ErrorCode::InvalidParams.code() as i32, e).encode()
        }
    };
    if let Change::CallPush(Some(request)) = &patch {
        if service.check_call_provider(request.platform).await.is_err() {
            return RPCMessageResponse::error(
                ErrorCode::ServiceUnavailable.code() as i32,
                "Call push provider unavailable".into(),
            )
            .encode();
        }
    }
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    sqlx::query("SET LOCAL lock_timeout = '200ms'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(WRITER_DRAIN)
        .execute(&mut *tx)
        .await?;
    ensure!(
        !sqlx::query_scalar::<_, bool>(HAS_RAFT_METADATA)
            .fetch_one(&mut *tx)
            .await?,
        "Raft database"
    );
    let boot: uuid::Uuid = sqlx::query_scalar(
        "SELECT boot_id FROM public.privchat_service_registrations
        WHERE cluster=$1 AND role=$2 AND node=$3 AND generation=$4",
    )
    .bind(d.cluster())
    .bind(Role::Msg as i16)
    .bind(&writer.node)
    .bind(writer.generation)
    .fetch_one(&mut *tx)
    .await?;
    let marker = audit_marker(d.cluster(), &writer.node, boot);
    check_writer(&mut tx, marker).await?;
    let permission =
        crate::remote_projection::bootstrap::privacy_marker(d.cluster(), &writer.node, boot);
    let unavailable = || {
        RPCMessageResponse::error(
            ErrorCode::ServiceUnavailable.code() as i32,
            "隐私设置正在维护，请稍后重试".into(),
        )
        .encode()
    };
    if privacy
        && (crate::privacy::rpc::privacy_writes_frozen()
            || check_writer(&mut tx, permission).await.is_err())
    {
        tx.rollback().await?;
        return unavailable();
    }
    // Hold the exact device through commit so a revoke cannot race authorization.
    sqlx::query(
        "SELECT user_id FROM public.privchat_devices
        WHERE user_id=$1 AND device_id=$2 AND session_version=$3 AND session_state=0 FOR SHARE",
    )
    .bind(i64::try_from(binding.user)?)
    .bind(uuid::Uuid::parse_str(&binding.device)?)
    .bind(i64::try_from(binding.epoch)?)
    .fetch_one(&mut *tx)
    .await?;
    let value = match patch {
        Change::CallPush(registration) => {
            use crate::call_push::{Binding, Status};
            let change = Binding {
                actor: i64::try_from(binding.user)?,
                device: uuid::Uuid::parse_str(&binding.device)?,
                version: i64::try_from(binding.epoch)?,
                registration,
            };
            match change.apply(&mut tx).await? {
                Status::Registered => serde_json::json!({"registered":true}),
                Status::Removed => serde_json::json!({"registered":false}),
                status @ (Status::Invalid | Status::Platform) => {
                    tx.rollback().await?;
                    let reason = if status == Status::Invalid {
                        "Invalid call push token"
                    } else {
                        "Call push platform does not match authenticated device"
                    };
                    return RPCMessageResponse::error(
                        ErrorCode::InvalidParams.code() as i32,
                        reason.into(),
                    )
                    .encode();
                }
                Status::Inactive | Status::Stale => anyhow::bail!("call device changed"),
            }
        }
        Change::Registration(q) => {
            crate::identity::push::registration::update_bound(&mut tx, binding, q).await?
        }
        Change::Relationship(command) => match commit_checked(&mut tx, &command).await? {
            Outcome::Changed(_) => serde_json::Value::Bool(true),
            Outcome::Permanent => {
                tx.rollback().await?;
                return RPCMessageResponse::error(
                    ErrorCode::PermissionDenied.code() as i32,
                    "私人助理与主人的好友关系不可删除或拉黑".into(),
                )
                .encode();
            }
            _ => anyhow::bail!("unexpected blacklist outcome"),
        },
        Change::Push(update) => preference::merge_bound(&mut tx, binding, update).await?,
        Change::Privacy(update) => crate::privacy::rpc::update_response(
            crate::privacy::patch(&mut tx, binding.user, update)
                .await?
                .context("missing privacy owner")?,
        ),
    };
    // Lock both grants after the business row. Expiry is evaluated after lock waits.
    let live:bool=sqlx::query_scalar("SELECT LEAST(gate_until,msg_until)>clock_timestamp() FROM (
        SELECT g.expires_at gate_until,m.expires_at msg_until FROM public.privchat_service_directory d
        JOIN public.privchat_service_slots g ON g.cluster=d.cluster
        JOIN public.privchat_service_slots m ON m.cluster=d.cluster
        JOIN public.privchat_service_registrations r ON (r.cluster,r.role,r.node,r.generation)=(g.cluster,g.role,g.node,g.generation)
        WHERE d.cluster=$1 AND d.epoch=$2
        AND g.role=$3 AND g.node=$4 AND g.generation=$5 AND g.lease_id=$6 AND r.boot_id=$7
        AND g.endpoint=$8 AND g.capabilities=$9 AND NOT g.draining AND NOT g.retired
        AND m.role=$10 AND m.node=$11 AND m.generation=$12 AND (m.ready & 1)=1 AND NOT m.draining AND NOT m.retired
        FOR SHARE OF d,g,m) AS grants")
        .bind(d.cluster()).bind(req.token.epoch).bind(Role::Gate as i16).bind(&who.node)
        .bind(req.token.generation).bind(req.token.lease).bind(req.token.boot)
        .bind(who.address.to_string()).bind(who.capabilities)
        .bind(Role::Msg as i16).bind(&writer.node).bind(writer.generation)
        .fetch_one(&mut *tx).await?;
    ensure!(live, "expired Gate or Msg lease");
    check_writer(&mut tx, marker).await?;
    if privacy && check_writer(&mut tx, permission).await.is_err() {
        tx.rollback().await?;
        return unavailable();
    }
    let response = RPCMessageResponse::success(value).encode()?;
    tx.commit().await?;
    Ok(response)
}
