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

//! Resolve authenticated retries before validating credentials for new claims.
use super::{
    authority::Authority,
    credentials::{UploadTokenPurpose, UploadTokenService},
};
use privchat_internal::file_upload::FileMetadata;

#[derive(Debug, thiserror::Error)]
pub enum ClaimError {
    #[error("{0}")]
    Validation(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error(transparent)]
    Placement(#[from] crate::placement::PlacementError),
}

/// Reply with the same public fields as a completed byte upload.
pub async fn handle(
    authority: &Authority<'_>,
    tokens: &UploadTokenService,
    user: u64,
    params: &serde_json::Value,
    access_url: impl FnOnce(&str, u32) -> String,
) -> Result<serde_json::Value, ClaimError> {
    let token = params
        .get("token")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ClaimError::Validation("token is required".into()))?;
    let digest = params
        .get("sha256")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ClaimError::Validation("sha256 is required".into()))?;
    let meta = claim_existing_file(authority, tokens, user, token, digest).await?;
    Ok(serde_json::json!({
        "file_id": meta.file_id,
        "file_url": access_url(&meta.file_path(),meta.storage_source_id()),
        "thumbnail_url": serde_json::Value::Null,
        "file_size": meta.display_size(),
        "original_size": meta.original_size,
        "width": meta.width,
        "height": meta.height,
        "mime_type": meta.mime_type,
        "uploaded_at": chrono::Utc::now().timestamp_millis(),
        "storage_source_id": meta.storage_source_id(),
    }))
}

/// token 的摘要，作为幂等键。
pub fn claim_key_hash(token: &str) -> String {
    hex::encode(claim_key(token))
}

pub(super) fn claim_key(token: &str) -> [u8; 32] {
    use sha2::Digest as _;
    sha2::Sha256::digest(token.as_bytes()).into()
}

/// 用一张 claim token 换到**自己的**那条文件记录。
///
/// 重复调用返回同一条：数据库提交了但响应丢了，客户端拿同一个 token 重试，
/// 拿到的是同一个 `file_id`，而不是又多一行。
///
/// 🔴 **不接收 message_repository / channel_service**。摘要即持有证明之后它们不再参与
/// 判断，留着签名里就是给"哪天把记录授权接回来"留了条路——而那条路会让跨用户秒传
/// 再次失效，并且不会有任何测试发现。
pub async fn claim_existing_file(
    file_service: &Authority<'_>,
    token_service: &UploadTokenService,
    user_id: u64,
    token_str: &str,
    request_sha256: &str,
) -> Result<FileMetadata, ClaimError> {
    // 🔴 幂等查询排在 token 校验**之前**：已经成功过的 claim，结果优先返回。
    //
    // 覆盖两种正常情况：**响应丢了**客户端拿同一张 token 重试；以及**token 已过期**
    // （24 小时到了）才来重试——先校验的话后者只会得到「无效」，那条已经属于他的
    // 记录就永远取不回来了。
    //
    // 幂等键由收到的凭证派生，查询按 `uploader_id` 限定，所以这条捷径只能取回
    // **自己**那次 claim 的结果。
    use privchat_internal::directory_link::claim::{Claim, Reference};
    let mut claim = Claim {
        user: user_id,
        key: claim_key(token_str),
        create: None,
    };
    if let Some(row) = file_service.claim(&claim).await? {
        return Ok(row);
    }

    // 🔴 走**统一入口**。只用 `validate_token` 的话它仅认 Redis 里的 UUID：
    // 一旦 `issue_mode` 切到 signed，预检命中签出的是 signed claim token，
    // 这里当场判「token 无效」——**秒传全线断掉**。
    // 迁移期漏掉一个验证点，效果和没迁一样。
    let unavailable = || ClaimError::Placement(crate::placement::PlacementError::ServiceUnavailable(
        "上传凭证服务暂不可用".into(),
    ));
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| unavailable())?;
    let token = token_service
        .validate_any(now_secs, token_str)
        .await
        .map_err(|error| match error {
            super::credentials::CredentialError::Internal(_) => unavailable(),
            _ => ClaimError::Validation("上传 token 无效或已过期".into()),
        })?;

    if token.purpose != UploadTokenPurpose::ClaimExisting {
        return Err(ClaimError::Validation(
            "该 token 用于实体上传，不能用于秒传取用".to_string(),
        ));
    }
    if token.user_id != user_id {
        return Err(ClaimError::Forbidden(
            "上传 token 不属于当前用户".to_string(),
        ));
    }

    // 逐项复核 token 里签下的身份，不信这次请求带来的参数——
    // 否则可以 prepare 一个小文件、claim 另一份内容。
    let bound = token
        .plaintext_sha256
        .as_deref()
        .ok_or_else(|| ClaimError::Validation("该 token 未绑定内容摘要".to_string()))?;
    if !bound.eq_ignore_ascii_case(request_sha256.trim()) {
        return Err(ClaimError::Validation(
            "sha256 与 token 绑定的内容不一致".to_string(),
        ));
    }

    // 脏摘要不会立刻报错，只会让秒传永远命不中，表现成「怎么每次都重传」，
    // 很难往回查——所以在入口就拒掉。
    let normalized = bound.trim().to_ascii_lowercase();
    if normalized.len() != 64 || !normalized.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ClaimError::Validation(
            "sha256 必须是 64 位十六进制（SHA-256）".to_string(),
        ));
    }

    // 🔴 **持有明文摘要即视为持有该内容**——这是有意的取舍，不是遗漏。
    //
    // 原来的实现要求申请者对**已有的某条记录**有访问权（逐条试授权，取第一条他读得到
    // 的）。那条规则让跨用户秒传根本不成立：两个互不相识的人发同一份文件，第二个人对
    // 第一个人的记录当然没有访问权，于是 claim 必然失败、退回整传。省不下带宽，也做
    // 不到「同一份文件只存一份」，与 spec 承诺的「第二个人零字节上传」直接矛盾。
    //
    // 代价说清楚：**知道明文 SHA-256 的人可以拿到该对象的一个引用**。这不是新开的
    // 口子——跨用户秒传本身就允许任何登录用户探测「某份内容在不在系统里」，
    // 而摘要要么来自他自己持有的文件（那他本来就有内容），要么靠猜（SHA-256 猜不出来）。
    // 换来的是秒传真的生效。见 ATTACHMENT_ENCRYPTION_SPEC §6。
    // Only use metadata authenticated by this token, never the original uploader’s filename.
    let mut digest = [0; 32];
    hex::decode_to_slice(&normalized, &mut digest)
        .map_err(|_| ClaimError::Validation("Invalid attachment digest".into()))?;
    claim.create = Some(Reference {
        digest,
        filename: token.filename.unwrap_or_default(),
        kind: token.file_type,
        mime: token
            .mime_type
            .unwrap_or_else(|| "application/octet-stream".into()),
        business: token.business_type,
    });
    file_service
        .claim(&claim)
        .await?
        .ok_or_else(|| ClaimError::NotFound("服务端没有这份内容，请正常上传".into()))
}
