// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! 文件相关 RPC 接口

pub mod get_url;
pub mod claim_existing;
pub mod request_chunked_upload_token;
pub mod request_upload_token;
pub mod upload_callback;
pub mod validate_token;

pub use get_url::get_file_url;
pub use claim_existing::claim_existing;
pub use request_chunked_upload_token::request_chunked_upload_token;
pub use request_upload_token::request_upload_token;
pub use upload_callback::upload_callback;
pub use validate_token::validate_upload_token;

use super::RpcServiceContext;

/// 注册文件系统的所有路由
pub async fn register_routes(router: &crate::rpc::RpcRouter, services: RpcServiceContext) -> crate::rpc::router::RegistrationResult {
    use privchat_internal::gate_routes::methods;
    // 客户端 RPC（公开接口）
    let services1 = services.clone();
    router
        .register(methods::FILE_REQUEST_UPLOAD_TOKEN, move |params, ctx| {
            let services = services1.clone();
            Box::pin(async move { request_upload_token(services, params, ctx).await })
        })
        .await?;

    // 分片上传：独立 RPC（RESUMABLE_UPLOAD_SPEC §2），与整包互不影响。
    let services_chunked = services.clone();
    router
        .register(
            methods::FILE_REQUEST_CHUNKED_UPLOAD_TOKEN,
            move |params, ctx| {
                let services = services_chunked.clone();
                Box::pin(async move { request_chunked_upload_token(services, params, ctx).await })
            },
        )
        .await?;

    // 秒传命中后取得所有权：与探测分开的独立入口（见 claim_existing 模块说明）。
    let services_claim = services.clone();
    router
        .register(methods::FILE_CLAIM_EXISTING, move |params, ctx| {
            let services = services_claim.clone();
            Box::pin(async move { claim_existing(services, params, ctx).await })
        })
        .await?;

    // 内部 RPC（仅文件服务器调用）
    let services2 = services.clone();
    router
        .register(methods::FILE_VALIDATE_TOKEN, move |params, _ctx| {
            let services = services2.clone();
            Box::pin(async move { validate_upload_token(services, params).await })
        })
        .await?;

    let services3 = services.clone();
    router
        .register(methods::FILE_UPLOAD_CALLBACK, move |params, ctx| {
            let services = services3.clone();
            Box::pin(async move { upload_callback(services, params, ctx).await })
        })
        .await?;

    let services4 = services.clone();
    router
        .register(methods::FILE_GET_URL, move |params, ctx| {
            let services = services4.clone();
            Box::pin(async move { get_file_url(services, params, ctx).await })
        })
        .await?;

    tracing::debug!("📁 File 系统路由注册完成");
    Ok(())
}

/// 下发给客户端的附件密钥（v2）。
///
/// 🔴 只在**已鉴权**的响应里出现，绝不进 URL、不进日志——威胁模型是对象存储
/// 服务商，密钥必须只走我们自己的接口（ATTACHMENT_ENCRYPTION_SPEC §0.1）。
pub(crate) fn attachment_key_for(
    config: &crate::config::ServerConfig,
    key_id: Option<u8>,
) -> Option<privchat_protocol::rpc::file::upload::AttachmentKey> {
    let key_id = key_id?;
    config
        .attachment_keys
        .iter()
        .find(|(id, _)| *id == key_id)
        .map(|(id, key)| privchat_protocol::rpc::file::upload::AttachmentKey {
            key_id: *id,
            key: key.clone(),
        })
}

/// 本次上传该用的密钥 = 列表第一项。其余是保留给老对象解密的。
pub(crate) fn current_attachment_key(
    config: &crate::config::ServerConfig,
) -> Option<privchat_protocol::rpc::file::upload::AttachmentKey> {
    config
        .attachment_keys
        .first()
        .map(|(id, key)| privchat_protocol::rpc::file::upload::AttachmentKey {
            key_id: *id,
            key: key.clone(),
        })
}

#[cfg(test)]
mod attachment_key_tests {
    use super::{attachment_key_for, current_attachment_key};
    use crate::config::{AttachmentKeys, ServerConfig};

    fn cfg(keys: Vec<(u8, &str)>) -> ServerConfig {
        ServerConfig {
            attachment_keys: AttachmentKeys(
                keys.into_iter().map(|(i, k)| (i, k.to_string())).collect(),
            ),
            ..ServerConfig::default()
        }
    }

    /// 未配置 = v2 关闭，客户端沿用 v1。服务端绝不凭空造一把——
    /// 那会让新旧对象都解不开。
    #[test]
    fn no_configured_key_means_v2_is_off() {
        assert!(current_attachment_key(&cfg(vec![])).is_none());
        assert!(attachment_key_for(&cfg(vec![]), Some(1)).is_none());
    }

    /// 上传永远用第一把；其余是保留给存量对象解密的。
    #[test]
    fn uploads_always_use_the_first_key() {
        let c = cfg(vec![(2, "current"), (1, "retired")]);
        let k = current_attachment_key(&c).expect("有当前密钥");
        assert_eq!((k.key_id, k.key.as_str()), (2, "current"));
    }

    /// 🔴 下载只给**这一个文件**用的那把。
    ///
    /// 下发全量密钥表意味着任何拿到一个附件的人就获得了全部历史对象的解密能力——
    /// 鉴权挡住的是「这个文件」，密钥的暴露面就该止步于此。
    #[test]
    fn a_download_only_receives_the_key_for_that_object() {
        let c = cfg(vec![(2, "current"), (1, "retired")]);

        let k = attachment_key_for(&c, Some(1)).expect("按 id 取到");
        assert_eq!((k.key_id, k.key.as_str()), (1, "retired"));

        let k = attachment_key_for(&c, Some(2)).expect("按 id 取到");
        assert_eq!(k.key_id, 2);
    }

    /// 非 v2 的行（明文 / per-file CEK）不带 key_id，不该拿到任何全站密钥。
    #[test]
    fn non_v2_objects_get_no_site_key() {
        let c = cfg(vec![(1, "k")]);
        assert!(attachment_key_for(&c, None).is_none());
    }

    /// 已退役、配置里已删掉的 key_id 必须返回 None 而不是回落到当前密钥——
    /// 拿错密钥解密会失败，但那时错误已经离现场很远了。
    #[test]
    fn a_retired_key_id_is_not_silently_replaced() {
        let c = cfg(vec![(2, "current")]);
        assert!(attachment_key_for(&c, Some(1)).is_none());
    }

    /// 🔴 密钥不得出现在 Debug 输出里。ServerConfig 派生了 Debug，
    /// 一次 `{:?}` 就能把它打进日志。
    #[test]
    fn keys_never_render_in_debug_output() {
        let c = cfg(vec![(1, "super-secret-material")]);
        let rendered = format!("{:?}", c.attachment_keys);
        assert!(!rendered.contains("super-secret-material"), "{rendered}");
        assert!(rendered.contains("REDACTED"), "{rendered}");

        let whole = format!("{:?}", c);
        assert!(!whole.contains("super-secret-material"), "整个配置也不得泄露");

        let k = current_attachment_key(&c).unwrap();
        let rendered = format!("{k:?}");
        assert!(!rendered.contains("super-secret-material"), "{rendered}");
    }

    /// 密钥不得被序列化进配置 dump。
    #[test]
    fn keys_are_excluded_from_serialization() {
        let c = cfg(vec![(1, "super-secret-material")]);
        let json = serde_json::to_string(&c).expect("serialize");
        assert!(!json.contains("super-secret-material"), "密钥进了序列化输出");
    }
}

fn upload_identity(
    frozen: &privchat_file::plan::FrozenCrypto,
    size: i64,
    digest: Option<String>,
    mime_type: String,
) -> privchat_logic::file_upload::credentials::UploadIdentity {
    privchat_logic::file_upload::credentials::UploadIdentity {
        plaintext_sha256: digest,
        plaintext_size: Some(size),
        declared_size: Some(frozen.sealed_size),
        mime_type: Some(mime_type),
        format_version: Some(frozen.format_version),
        encryption_key_id: Some(frozen.encryption_key_id),
        chunk_plain_size: Some(frozen.chunk_plain_size),
    }
}

fn freeze_crypto(
    config: &crate::config::ServerConfig,
    plaintext_size: i64,
) -> Result<privchat_file::plan::FrozenCrypto, String> {
    privchat_file::plan::freeze_crypto(
        config.attachment_keys.first().map(|(id, _)| *id),
        plaintext_size,
    )
}

fn admission_error(error: privchat_file::admission::Rejection) -> crate::rpc::RpcError {
    use crate::rpc::RpcError;
    match error {
        privchat_file::admission::Rejection::TooLarge(_) => RpcError::from_code(
            privchat_protocol::error_code::ErrorCode::FileTooLarge,
            error.to_string(),
        ),
        _ => RpcError::validation(error.to_string()),
    }
}

#[test]
fn oversized_upload_keeps_protocol_error() {
    let err = admission_error(privchat_file::admission::Rejection::TooLarge(10));
    assert_eq!(err.code, privchat_protocol::ErrorCode::FileTooLarge);
}
