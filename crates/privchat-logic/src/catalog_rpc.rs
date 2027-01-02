//! Negotiated RPCs served after Gate and device authentication.
use crate::{call_store::config::CallConfig, sticker::StickerService};
use privchat_internal::{
    client_rpc::{RPCMessageRequest, RPCMessageResponse},
    directory_link::{
        catalog::{PUBLIC_READS, STICKERS},
        moderation::Remote,
    },
    gate_routes::{
        methods::{
            ACCOUNT_PRIVACY_GET, CALL_CAPABILITIES, CONTACT_BLACKLIST_CHECK,
            CONTACT_BLACKLIST_LIST, CONTACT_FRIEND_CHECK, CONTACT_FRIEND_PENDING,
            DEVICE_PUSH_PREFERENCE_GET, DEVICE_PUSH_STATUS, STICKER_PACKAGE_DETAIL,
            STICKER_PACKAGE_LIST,
        },
        slot_by_id, Method, Publication, Service, HANDLER_METHODS,
    },
};
use privchat_protocol::ErrorCode;
use serde_json::Value;

impl StickerService {
    pub async fn catalog_rpc(
        &self,
        remote: Option<&Remote<'_>>,
        method: Method,
        params: Value,
    ) -> Result<Value, (ErrorCode, String)> {
        let key =
            match method {
                STICKER_PACKAGE_LIST => None,
                STICKER_PACKAGE_DETAIL => Some(params["package_id"].as_str().ok_or_else(|| {
                    (ErrorCode::InvalidParams, "缺少 package_id 参数".to_string())
                })?),
                _ => return Err(unavailable_method()),
            };
        let unavailable = || {
            (
                ErrorCode::ServiceUnavailable,
                "Sticker catalog unavailable".to_string(),
            )
        };
        self.read(remote, key)
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(|| match key {
                Some(id) => (
                    ErrorCode::ResourceNotFound,
                    format!("表情包库 {} 不存在", id),
                ),
                None => unavailable(),
            })
    }
}

fn unavailable_method() -> (ErrorCode, String) {
    (
        ErrorCode::ResourceNotFound,
        "RPC method unavailable".to_string(),
    )
}

/// Construct per listener generation. No caller-supplied publication at dispatch.
pub struct CatalogEndpoint {
    catalog: StickerService,
    published: Publication,
    lists: Option<sqlx::PgPool>,
    block_write: bool,
    contacts: Option<sqlx::PgPool>,
    privacy_write: bool,
    call_register: bool,
    call_unregister: bool,
    registration: bool,
    push_write: bool,
    status: Option<sqlx::PgPool>,
    push: Option<sqlx::PgPool>,
    privacy: Option<sqlx::PgPool>,
    rtc: Option<(sqlx::PgPool, CallConfig)>,
}
impl CatalogEndpoint {
    pub fn new(allow: &[Method]) -> Self {
        Self {
            catalog: StickerService::new(),
            published: Publication::local(Service::Logic, STICKERS, allow),
            lists: None,
            block_write: false,
            contacts: None,
            privacy_write: false,
            call_register: false,
            call_unregister: false,
            registration: false,
            push_write: false,
            status: None,
            push: None,
            privacy: None,
            rtc: None,
        }
    }
    pub(crate) async fn enable_rtc(
        &mut self,
        pool: &sqlx::PgPool,
        config: &CallConfig,
    ) -> anyhow::Result<()> {
        sqlx::query("SELECT component,revision,settings FROM privchat_component_config LIMIT 0")
            .execute(pool)
            .await?;
        self.rtc = Some((pool.clone(), config.clone()));
        self.publish();
        Ok(())
    }

    pub(crate) async fn enable_lists(&mut self, pool: &sqlx::PgPool) -> anyhow::Result<()> {
        crate::relationship::lists::verify(pool).await?;
        self.lists = Some(pool.clone());
        self.publish();
        Ok(())
    }

    pub(crate) fn enable_block_write(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(self.contacts.is_some(), "direct contact checks required");
        self.block_write = true;
        self.publish();
        Ok(())
    }

    pub(crate) async fn enable_contacts(&mut self, pool: &sqlx::PgPool) -> anyhow::Result<()> {
        crate::relationship::check::verify(pool).await?;
        self.contacts = Some(pool.clone());
        self.publish();
        Ok(())
    }

    pub(crate) fn enable_privacy(&mut self, pool: &sqlx::PgPool) {
        self.privacy = Some(pool.clone());
        self.publish();
    }

    pub(crate) async fn enable_status(&mut self, pool: &sqlx::PgPool) -> anyhow::Result<()> {
        crate::identity::push::status::verify(pool).await?;
        self.status = Some(pool.clone());
        self.publish();
        Ok(())
    }

    pub(crate) fn enable_push(&mut self, pool: &sqlx::PgPool) {
        self.push = Some(pool.clone());
        self.publish();
    }

    pub(crate) fn enable_privacy_write(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(self.privacy.is_some(), "direct privacy reads required");
        self.privacy_write = true;
        self.publish();
        Ok(())
    }

    pub(crate) fn enable_call_register(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(self.call_unregister, "direct call removal required");
        self.call_register = true;
        self.publish();
        Ok(())
    }

    pub(crate) fn enable_call_unregister(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(self.status.is_some(), "direct push status required");
        self.call_unregister = true;
        self.publish();
        Ok(())
    }

    pub(crate) fn enable_registration(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(self.status.is_some(), "direct push status required");
        self.registration = true;
        self.publish();
        Ok(())
    }

    pub(crate) fn enable_push_write(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(self.push.is_some(), "direct push reads required");
        self.push_write = true;
        self.publish();
        Ok(())
    }

    fn publish(&mut self) {
        let mut bound = if self.rtc.is_some() {
            PUBLIC_READS
        } else {
            STICKERS
        }
        .to_vec();
        if self.lists.is_some() {
            bound.extend([CONTACT_FRIEND_PENDING, CONTACT_BLACKLIST_LIST]);
        }
        if self.block_write {
            use privchat_internal::gate_routes::methods::{
                CONTACT_BLACKLIST_ADD, CONTACT_BLACKLIST_REMOVE,
            };
            bound.extend([CONTACT_BLACKLIST_ADD, CONTACT_BLACKLIST_REMOVE]);
        }
        if self.contacts.is_some() {
            bound.extend([CONTACT_FRIEND_CHECK, CONTACT_BLACKLIST_CHECK]);
        }
        if self.status.is_some() {
            bound.push(DEVICE_PUSH_STATUS);
        }
        if self.push.is_some() {
            bound.push(DEVICE_PUSH_PREFERENCE_GET);
        }
        if self.call_register {
            bound.push(privchat_internal::gate_routes::methods::CALL_PUSH_REGISTER);
        }
        if self.call_unregister {
            bound.push(privchat_internal::gate_routes::methods::CALL_PUSH_UNREGISTER);
        }
        if self.registration {
            bound.push(privchat_internal::gate_routes::methods::DEVICE_PUSH_UPDATE);
        }
        if self.push_write {
            bound.push(privchat_internal::gate_routes::methods::DEVICE_PUSH_PREFERENCE_UPDATE);
        }
        if self.privacy.is_some() {
            bound.push(ACCOUNT_PRIVACY_GET);
        }
        if self.privacy_write {
            bound.push(privchat_internal::gate_routes::methods::ACCOUNT_PRIVACY_UPDATE);
        }
        self.published = Publication::local(Service::Logic, &bound, &bound);
    }

    async fn capabilities(&self) -> anyhow::Result<Value> {
        let (pool, config) = self
            .rtc
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("RTC disabled"))?;
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        let response = crate::call_store::rtc::public_capabilities(&mut tx, config).await?;
        tx.commit().await?;
        Ok(serde_json::to_value(response)?)
    }

    pub fn publication(&self) -> &Publication {
        &self.published
    }

    /// The transport must validate the lease and live binding before calling.
    /// Never derive this binding from the RPC body or from client metadata.
    pub async fn dispatch(
        &self,
        binding: Option<&privchat_internal::Binding>,
        id: u16,
        frame: &[u8],
    ) -> anyhow::Result<Vec<u8>> {
        let Some(binding) =
            binding.filter(|b| b.user != 0 && b.generation != 0 && !b.device.is_empty())
        else {
            return RPCMessageResponse::error(
                ErrorCode::AuthRequired.code() as i32,
                "User not authenticated".into(),
            )
            .encode();
        };
        let request = match RPCMessageRequest::decode(frame) {
            Ok(request) => request,
            Err(message) => return RPCMessageResponse::error(400, message.into()).encode(),
        };
        let method = slot_by_id(id)
            .filter(|_| self.published.check_rpc(id, &request.route).is_ok())
            .map(|i| HANDLER_METHODS[i]);
        let result = match method {
            Some(m @ (CONTACT_FRIEND_PENDING | CONTACT_BLACKLIST_LIST)) => {
                let pool = self
                    .lists
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("lists disabled"))?;
                return crate::relationship::lists::bound(
                    pool,
                    binding,
                    m == CONTACT_FRIEND_PENDING,
                    request.body,
                )
                .await;
            }
            Some(m @ (CONTACT_FRIEND_CHECK | CONTACT_BLACKLIST_CHECK)) => {
                use crate::relationship::check::Check;
                let check = if m == CONTACT_FRIEND_CHECK {
                    Check::Friend
                } else {
                    Check::Blocked
                };
                let pool = self
                    .contacts
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("contact route disabled"))?;
                match check.target(request.body) {
                    Ok(peer) => Ok(check.bound(pool, binding, peer).await?),
                    Err(message) => Err((ErrorCode::InvalidParams, message)),
                }
            }
            Some(DEVICE_PUSH_STATUS) => {
                let pool = self
                    .status
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("push status disabled"))?;
                return crate::identity::push::status::bound(pool, binding, request.body).await;
            }
            Some(DEVICE_PUSH_PREFERENCE_GET) => {
                let pool = self
                    .push
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("push route disabled"))?;
                Ok(crate::identity::push::preference::bound_get(pool, binding).await?)
            }
            Some(ACCOUNT_PRIVACY_GET) => {
                let pool = self
                    .privacy
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("privacy route disabled"))?;
                let value = crate::privacy::rpc::bound_get(pool, binding).await?;
                crate::privacy::rpc::validate_get(request.body)
                    .map(|_| value)
                    .map_err(|msg| (ErrorCode::InvalidParams, msg))
            }
            Some(CALL_CAPABILITIES) => self.capabilities().await.map_err(|_| {
                (
                    ErrorCode::ServiceUnavailable,
                    "RTC capabilities unavailable".to_owned(),
                )
            }),
            Some(method) => self.catalog.catalog_rpc(None, method, request.body).await,
            None => Err(unavailable_method()),
        };
        match result {
            Ok(data) => RPCMessageResponse::success(data),
            Err((code, message)) => RPCMessageResponse::error(code.code() as i32, message),
        }
        .encode()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use privchat_internal::{gate_routes::methods::SYNC_SUBMIT, Binding};
    use privchat_protocol::{decode_message, encode_message, RpcRequest, RpcResponse};
    #[tokio::test]
    async fn local_dispatch_matches_compatibility_wire_and_rejects_wrong_routes() {
        let endpoint =
            CatalogEndpoint::new(&[STICKER_PACKAGE_DETAIL, STICKER_PACKAGE_LIST, SYNC_SUBMIT]);
        assert_eq!(
            CatalogEndpoint::new(PUBLIC_READS).publication().ids(),
            &[94, 95]
        );
        let user = Binding {
            user: 1,
            generation: 2,
            epoch: 3,
            device: "device".into(),
        };
        let frame = |method: Method, body: Vec<u8>| {
            encode_message(&RpcRequest {
                route: method.path().into(),
                body,
            })
            .unwrap()
        };
        let catalog = StickerService::new();
        for (method, key) in [
            (STICKER_PACKAGE_LIST, None),
            (STICKER_PACKAGE_DETAIL, Some("animals")),
        ] {
            let bytes = frame(
                method,
                serde_json::to_vec(&serde_json::json!({"package_id":key})).unwrap(),
            );
            let expected = encode_message(&RpcResponse {
                code: 0,
                message: "OK".into(),
                data: Some(serde_json::to_vec(&catalog.response(key).unwrap()).unwrap()),
            })
            .unwrap();
            assert_eq!(
                endpoint
                    .dispatch(Some(&user), method.id(), &bytes)
                    .await
                    .unwrap(),
                expected
            );
        }
        let list = STICKER_PACKAGE_LIST;
        let detail = STICKER_PACKAGE_DETAIL;
        let closed = CatalogEndpoint::new(&[]);
        let missing = ErrorCode::ResourceNotFound.code() as i32;
        for (target, who, id, bytes, code) in [
            (
                &closed,
                Some(&user),
                list.id(),
                frame(list, vec![]),
                missing,
            ),
            (
                &endpoint,
                None,
                list.id(),
                frame(list, vec![]),
                ErrorCode::AuthRequired.code() as i32,
            ),
            (
                &endpoint,
                Some(&user),
                list.id(),
                frame(detail, vec![]),
                missing,
            ),
            (
                &endpoint,
                Some(&user),
                SYNC_SUBMIT.id(),
                frame(SYNC_SUBMIT, vec![]),
                missing,
            ),
            (&endpoint, Some(&user), list.id(), vec![], 400),
            (
                &endpoint,
                Some(&user),
                list.id(),
                frame(list, vec![255]),
                400,
            ),
            (
                &endpoint,
                Some(&user),
                detail.id(),
                frame(detail, vec![]),
                ErrorCode::InvalidParams.code() as i32,
            ),
            (
                &endpoint,
                Some(&user),
                detail.id(),
                frame(detail, br#"{"package_id":"bad"}"#.to_vec()),
                missing,
            ),
        ] {
            let reply: RpcResponse =
                decode_message(&target.dispatch(who, id, &bytes).await.unwrap()).unwrap();
            assert_eq!(reply.code, code);
            assert!(reply.data.is_none());
        }
    }
}
