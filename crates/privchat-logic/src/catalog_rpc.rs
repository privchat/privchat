//! Sticker catalog RPC implementation shared by embedded and standalone Logic.
use crate::sticker::StickerService;
use privchat_internal::{
    client_rpc::{RPCMessageRequest, RPCMessageResponse},
    directory_link::moderation::Remote,
    gate_routes::{
        methods::{STICKER_PACKAGE_DETAIL, STICKER_PACKAGE_LIST},
        Method, Publication, Service,
    },
};
use privchat_protocol::ErrorCode;
use serde_json::Value;

const BOUND: [Method; 2] = [STICKER_PACKAGE_LIST, STICKER_PACKAGE_DETAIL];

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
}
impl CatalogEndpoint {
    pub fn new(allow: &[Method]) -> Self {
        Self {
            catalog: StickerService::new(),
            published: Publication::local(Service::Logic, &BOUND, allow),
        }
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
        let Some(_) = binding.filter(|b| b.user != 0 && b.generation != 0 && !b.device.is_empty())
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
        let result = match BOUND.iter().find(|m| m.id() == id) {
            Some(&method) if self.published.check_rpc(id, &request.route).is_ok() => {
                self.catalog.catalog_rpc(None, method, request.body).await
            }
            _ => Err(unavailable_method()),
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
