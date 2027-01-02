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

//! Authorization for whole uploads and existing-file claims.
//! Evidence is lazy so claims never touch the upload volume.
use super::{
    authority::Authority,
    credentials::{CredentialError, UploadTokenService},
};
use privchat_internal::file_upload::{CompletionEvidence, FileMetadata};
use serde_json::{json, Value};

/// Only File can inspect a session or reclaim its staging directory.
/// A claim never calls either method, even for a missing or corrupt credential.
pub trait Sessions: Sync {
    fn evidence(
        &self,
        user: u64,
        upload: &str,
    ) -> impl std::future::Future<Output = Result<CompletionEvidence, CallbackError>> + Send;
    fn cleanup(
        &self,
        user: u64,
        token: &str,
        file: u64,
    ) -> impl std::future::Future<Output = ()> + Send;
}

pub async fn handle(
    authority: &Authority<'_>,
    sessions: &impl Sessions,
    tokens: &UploadTokenService,
    caller: u64,
    params: &Value,
) -> Result<Value, CallbackError> {
    let raw = params
        .get("token")
        .and_then(Value::as_str)
        .ok_or(CallbackError::Rejected("缺少 token 参数"))?;
    let file = params
        .get("file_id")
        .and_then(Value::as_str)
        .ok_or(CallbackError::Rejected("缺少 file_id 参数"))?;
    if privchat_internal::file_upload::looks_like_chunked_token(raw) {
        complete(authority, sessions, caller, raw, parse_id(file)?).await?;
    } else {
        verify_credential(authority, sessions, tokens, caller, raw, file).await?;
    }
    Ok(json!({"success":true,"message":"文件上传成功"}))
}

fn parse_id(file: &str) -> Result<u64, CallbackError> {
    file.parse()
        .map_err(|_| CallbackError::Rejected("file_id 不是合法数字"))
}

pub async fn verify_credential(
    authority: &Authority<'_>,
    sessions: &impl Sessions,
    tokens: &UploadTokenService,
    caller: u64,
    raw: &str,
    file: &str,
) -> Result<(), CallbackError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| CallbackError::Internal("invalid server clock".into()))?
        .as_secs();
    let info = tokens
        .validate_any(now, raw)
        .await
        .map_err(|err| match err {
            CredentialError::Internal(_) => {
                CallbackError::Internal("credential store unavailable".into())
            }
            _ => CallbackError::Rejected("上传 token 无效"),
        })?;
    authorise_callback(
        caller,
        async { sessions.evidence(info.user_id, &info.upload_id).await },
        &info,
        raw,
        parse_id(file)?,
        authority,
        |id| async move {
            match authority {
                Authority::Embedded(repo) => repo
                    .get_by_file_id(id)
                    .await
                    .map_err(|_| "metadata unavailable".to_owned()),
                Authority::Linked(..) => Err("remote uploads require publication proof".into()),
            }
        },
    )
    .await?;
    Ok(())
}

pub async fn verify_published(
    authority: &Authority<'_>,
    caller: u64,
    raw: &str,
    reported: u64,
) -> Result<(), CallbackError> {
    let invalid = || CallbackError::Rejected("上传凭证与已发布文件不符");
    let (user, file, digest) = publication_key(caller, reported, raw).ok_or_else(invalid)?;
    if !authority
        .matches_callback(user, file, digest)
        .await
        .map_err(|_| CallbackError::Internal("publication lookup unavailable".into()))?
    {
        return Err(invalid());
    }
    Ok(())
}

pub async fn complete(
    authority: &Authority<'_>,
    sessions: &impl Sessions,
    caller: u64,
    raw: &str,
    reported: u64,
) -> Result<(), CallbackError> {
    verify_published(authority, caller, raw, reported).await?;
    sessions.cleanup(caller, raw, reported).await;
    Ok(())
}

/// 回调失败的三类。**分类的依据是「客户端接下来该做什么」，不是错误发生在哪一层。**
///
/// 🔴 只分两类不够，而且两次都错在同一个地方：
///   · 一开始全压成静态字符串 → 数据库抖动被标成参数错误，客户端**不再重试**；
///   · 补成 Rejected/Internal 后 → 会话丢失被塞进这两类，一边让客户端永久放弃、
///     一边让它对着一个**永远不会自愈**的状态反复重试。
///
/// 会话丢失是既定协议里的第三种结局：**重来一遍**（重新 prepare 拿 token 再传），
/// 它既不是客户端参数错，也不是重试能解决的抖动。
#[derive(Debug)]
pub enum CallbackError {
    /// 参数/身份不对 → `RpcError::validation`（`InvalidParams`）。**重试无用，别重试。**
    Rejected(&'static str),
    /// 临时会话没了或已损坏 → `RpcError::not_found`（`ResourceNotFound`）。
    /// **重试同一个调用永远不会好**，客户端应清掉本地会话、重新 prepare 从头传。
    SessionGone(&'static str),
    /// 基础设施抖动：数据库、网络、磁盘 I/O → `RpcError::internal`。**可以重试。**
    Internal(String),
}

impl CallbackError {
    pub fn is_rejected(&self) -> bool {
        matches!(self, Self::Rejected(_))
    }

    pub fn is_session_gone(&self) -> bool {
        matches!(self, Self::SessionGone(_))
    }

    pub fn is_internal(&self) -> bool {
        matches!(self, Self::Internal(_))
    }
}

/// 回调的**完整编排**：核对这次报的 `file_id` 确实是本次操作的结果。
///
/// 🔴 **两种 purpose 各有自己的精确身份来源，不能互相替代，也不能合并。**
///
/// 一开始我要求「必须有会话墓碑」，那会打断每一次秒传（claim 路径不建会话）。
/// 修的时候我又矫枉过正：干脆不看 purpose、一律凭「内容身份」放行——但**同一份
/// 内容允许有多条独立的逻辑记录**，内容相同证明不了「这条就是这次操作产出的那条」。
/// 而且实体上传因此也被放宽了，它本来是有会话可依的。
///
/// 现在各归各：
/// - `ClaimExisting`：按 `claim_key_hash(raw_token)` 找回**这次 claim** 唯一的
///   `file_id`（`uq_privchat_file_uploads_claim_key` 保证唯一）。不需要会话——
///   claim 本来就不创建会话。
/// - `Upload`：会话墓碑说了算，它记的就是这次上传落库的 `file_id`。
///   会话缺失或损坏 → `SessionGone`，让客户端重新 prepare，而不是凭内容蒙混过去。
///
/// 两条之后再叠一层 `matches_file`（属主/类型/摘要/大小）作纵深防御。
pub async fn authorise_callback<F, Fut>(
    caller: u64,
    evidence: impl std::future::Future<Output = Result<CompletionEvidence, CallbackError>>,
    token: &super::credentials::ValidatedUploadToken,
    raw_token: &str,
    reported: u64,
    lookup: &dyn CallbackLookup,
    fetch_meta: F,
) -> Result<FileMetadata, CallbackError>
where
    F: FnOnce(u64) -> Fut,
    Fut: std::future::Future<Output = Result<Option<FileMetadata>, String>>,
{
    use super::credentials::UploadTokenPurpose;

    if reported == 0 {
        return Err(CallbackError::Rejected("file_id 无效"));
    }
    if caller == 0 || caller != token.user_id {
        return Err(CallbackError::Rejected("上传凭证与登录用户不符"));
    }
    let meta = match token.purpose {
        UploadTokenPurpose::ClaimExisting => {
            // 这次 claim 的精确结果：幂等键由**收到的那份凭证**派生。
            let key = super::claim::claim_key(raw_token);
            lookup
                .find_claimed(token.user_id, key)
                .await
                .map_err(CallbackError::Internal)?
                .ok_or(CallbackError::Rejected("这次秒传没有产生记录"))?
        }
        UploadTokenPurpose::Upload => {
            let expected = match evidence.await? {
                CompletionEvidence::Missing => {
                    return Err(CallbackError::SessionGone("该次上传的会话已不存在"))
                }
                CompletionEvidence::Corrupt => {
                    return Err(CallbackError::SessionGone("会话状态已损坏"))
                }
                CompletionEvidence::Pending => {
                    return Err(CallbackError::Rejected("该次上传尚未完成，无法回调"))
                }
                CompletionEvidence::Completed(id) => id,
            };
            check_callback_target_id(Some(expected), reported).map_err(CallbackError::Rejected)?;

            fetch_meta(reported)
                .await
                .map_err(|e| CallbackError::Internal(format!("读取文件记录失败: {e}")))?
                .ok_or(CallbackError::Rejected("file_id 不存在"))?
        }
    };
    check_callback_target_id(Some(meta.file_id), reported).map_err(CallbackError::Rejected)?;
    if !token.matches_file(&meta) {
        return Err(CallbackError::Rejected("file_id 与本次上传的身份不符"));
    }
    Ok(meta)
}

/// claim 幂等记录的查询口。抽成 trait 只为让编排能被测试驱动。
#[async_trait::async_trait]
pub trait CallbackLookup: Sync {
    async fn find_claimed(
        &self,
        uploader_id: u64,
        key: [u8; 32],
    ) -> Result<Option<FileMetadata>, String>;
}

/// 墓碑这一道闸：报的 `file_id` 必须就是这次上传完成的那个。
pub fn check_callback_target_id(tombstone: Option<u64>, reported: u64) -> Result<(), &'static str> {
    match tombstone {
        Some(expected) if expected == reported => Ok(()),
        Some(_) => Err("file_id 与该次上传不符"),
        None => Err("该次上传尚未完成，无法回调"),
    }
}

#[cfg(feature = "directory-link")]
#[async_trait::async_trait]
impl CallbackLookup for super::authority::Authority<'_> {
    async fn find_claimed(&self, user: u64, key: [u8; 32]) -> Result<Option<FileMetadata>, String> {
        self.claim(&privchat_internal::directory_link::claim::Claim {
            user,
            key,
            create: None,
        })
        .await
        .map_err(|_| "claim lookup unavailable".into())
    }
}

/// Validate the shape before querying the exact durable publication.
pub fn publication_key(caller: u64, reported: u64, raw: &str) -> Option<(i64, i64, [u8; 32])> {
    use sha2::{Digest, Sha256};
    if caller == 0
        || reported == 0
        || !privchat_internal::file_upload::looks_like_chunked_token(raw)
    {
        return None;
    }
    Some((
        caller.try_into().ok()?,
        reported.try_into().ok()?,
        Sha256::digest(raw.trim().as_bytes()).into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn publication_requires_valid_ids_and_exact_token_shape() {
        let token = format!("{}.{}", "a".repeat(32), "b".repeat(64));
        let key = publication_key(42, 900, &token).unwrap();
        assert_eq!(
            key,
            publication_key(42, 900, &format!(" {token} ")).unwrap()
        );
        assert_ne!(
            key.2,
            publication_key(42, 900, &token.to_uppercase()).unwrap().2
        );
        for (user, id) in [(0, 1), (1, 0), (u64::MAX, 1), (1, u64::MAX)] {
            assert!(publication_key(user, id, &token).is_none());
        }
        assert!(publication_key(42, 900, &token[1..]).is_none());
        assert!(publication_key(42, 900, &token.replace('a', "x")).is_none());
    }
}
