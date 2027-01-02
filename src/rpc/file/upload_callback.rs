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

//! Bind the authenticated RPC and File session adapter to Logic's callback policy.
use crate::rpc::{RpcContext, RpcError, RpcResult, RpcServiceContext};
use crate::service::file_service::FileService;
#[cfg(test)]
use privchat_logic::file_upload::callback::{
    authorise_callback, check_callback_target_id, CallbackLookup,
};
use privchat_logic::file_upload::{
    authority::Authority,
    callback::{self, CallbackError, Sessions},
    credentials::UploadTokenService,
};
use serde_json::Value;
use tracing::warn;

fn authority(files: &FileService) -> RpcResult<Authority<'_>> {
    let trace = crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4);
    files
        .authority(trace)
        .map_err(|_| RpcError::internal("上传回调核验服务暂不可用"))
}

fn rpc_error(error: CallbackError) -> RpcError {
    match error {
        CallbackError::Rejected(reason) => RpcError::validation(reason),
        // The SDK must prepare a new session instead of permanently dropping the attachment.
        CallbackError::SessionGone(reason) => RpcError::from_code(
            privchat_protocol::ErrorCode::ServiceUnavailable,
            reason.into(),
        ),
        CallbackError::Internal(_) => RpcError::internal("上传回调核验服务暂不可用"),
    }
}

impl Sessions for FileService {
    async fn evidence(
        &self,
        user: u64,
        upload: &str,
    ) -> Result<privchat_internal::file_upload::CompletionEvidence, CallbackError> {
        if self.private_completion() {
            return Err(CallbackError::Rejected("上传凭证不适用于此服务"));
        }
        let root = self
            .upload_session_root()
            .map_err(|_| CallbackError::Internal("session root unavailable".into()))?;
        completion_evidence(Some(&root), user, upload).await
    }

    async fn cleanup(&self, user: u64, token: &str, file: u64) {
        if self.private_completion() {
            return;
        }
        match self.upload_session_root() {
            Ok(root) => {
                if privchat_file::chunked_upload::ChunkedSession::cleanup_callback(
                    root,
                    token.to_owned(),
                    user,
                    file,
                )
                .await
                .is_err()
                {
                    warn!(file_id = file, "File callback cleanup deferred");
                }
            }
            Err(_) => warn!(file_id = file, "File callback cleanup root unavailable"),
        }
    }
}

pub async fn upload_callback(
    services: RpcServiceContext,
    params: Value,
    ctx: RpcContext,
) -> RpcResult<Value> {
    let caller = crate::rpc::get_current_user_id(&ctx)?;
    let files = services.file_service.as_ref();
    callback::handle(
        &authority(files)?,
        files,
        &services.upload_token_service,
        caller,
        &params,
    )
    .await
    .map_err(rpc_error)
}

pub async fn verify_non_chunked_callback(
    files: &FileService,
    tokens: &UploadTokenService,
    caller: u64,
    raw: &str,
    file: &str,
) -> RpcResult<()> {
    callback::verify_credential(&authority(files)?, files, tokens, caller, raw, file)
        .await
        .map_err(rpc_error)
}

pub async fn verify_published_callback(
    files: &FileService,
    caller: u64,
    raw: &str,
    reported: u64,
) -> RpcResult<()> {
    callback::verify_published(&authority(files)?, caller, raw, reported)
        .await
        .map_err(rpc_error)
}

pub async fn complete_callback(
    files: &FileService,
    caller: u64,
    raw: &str,
    reported: u64,
) -> RpcResult<()> {
    callback::complete(&authority(files)?, files, caller, raw, reported)
        .await
        .map_err(rpc_error)
}

async fn completion_evidence(
    root: Option<&std::path::Path>,
    user: u64,
    upload_id: &str,
) -> Result<privchat_internal::file_upload::CompletionEvidence, CallbackError> {
    let root = root.ok_or(CallbackError::Rejected("上传凭证不适用于此服务"))?;
    privchat_file::upload_session::UploadSession::callback_evidence(root, user, upload_id)
        .await
        .map_err(|e| CallbackError::Internal(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{authorise_callback, check_callback_target_id, CallbackLookup};
    use crate::model::file_upload::FileType;
    use crate::service::file_service::FileMetadata;
    use crate::service::upload_session::UploadSession;
    use crate::service::upload_token_service::{
        UploadIdentity, UploadToken, UploadTokenPurpose, ValidatedUploadToken,
    };

    const UPLOAD_ID: &str = "b3f1a2c40000400080000000000000ff";
    const RAW_TOKEN: &str = "b3f1a2c4-0000-4000-8000-000000000001";

    /// claim 幂等记录的假实现。
    ///
    /// 🔴 它**校验查询键**：早先这个 fake 忽略 key，于是把生产代码里的
    /// `claim_key_hash(raw_token)` 换成 `upload_id`、换成常量，测试照样全绿——
    /// 只证明了「lookup 返回的 id 会被采用」，没证明「查的是这次 claim」。
    struct Claims(Option<FileMetadata>);

    #[async_trait::async_trait]
    impl CallbackLookup for Claims {
        async fn find_claimed(&self, uploader: u64, key: [u8; 32]) -> Result<Option<FileMetadata>, String> {
            assert_eq!(uploader, 42, "必须按 token 里的 uploader 查");
            assert_eq!(
                hex::encode(key),
                crate::service::file_claim_service::claim_key_hash(RAW_TOKEN),
                "幂等键必须由**客户端提交的原始 token** 派生"
            );
            Ok(self.0.clone())
        }
    }

    struct BrokenClaims;

    #[async_trait::async_trait]
    impl CallbackLookup for BrokenClaims {
        async fn find_claimed(&self, _uploader: u64, _key: [u8; 32]) -> Result<Option<FileMetadata>, String> {
            Err("connection reset".to_string())
        }
    }

    fn token_with_purpose(purpose: UploadTokenPurpose) -> ValidatedUploadToken {
        let record = UploadToken::new(
            42,
            FileType::Image,
            10 * 1024 * 1024,
            "message".to_string(),
            None,
            UploadIdentity {
                plaintext_sha256: Some("a".repeat(64)),
                plaintext_size: Some(4096),
                // 🔴 `declared_size` 是**密文**字节数，不是明文：4096 字节明文按
                // 1 MiB 块封装是 1 块 = 36 头 + 12 nonce + 4 长度 + 4096 + 16 tag。
                // 写成 4096 的话 `matches_file` 的 sealed_size 一项恒不过，回调路径
                // 会在"身份不符"上失败，而失败原因跟身份毫无关系。
                declared_size: Some(
                    privchat_protocol::attachment_crypto::sealed_len(4096, 1024 * 1024)
                        .expect("sealed_len") as i64,
                ),
                mime_type: Some("image/png".to_string()),
                format_version: Some(1),
                encryption_key_id: Some(1),
                chunk_plain_size: Some(1024 * 1024),
            },
            purpose,
            600,
        );
        let mut v = ValidatedUploadToken::from_legacy(RAW_TOKEN, &record);
        v.upload_id = UPLOAD_ID.to_string();
        v
    }

    fn meta() -> FileMetadata {
        FileMetadata {
            file_id: 900,
            original_filename: "holiday.png".to_string(),
            original_size: None,
            file_type: FileType::Image,
            mime_type: "image/png".to_string(),
            uploader_id: 42,
            uploader_ip: None,
            uploaded_at: 0,
            width: None,
            height: None,
            business_type: Some("message".to_string()),
            business_id: None,
            object: crate::model::file_upload::AttachmentObject {
                object_id: 7,
                plaintext_sha256: "a".repeat(64),
                plaintext_size: 4096,
                sealed_sha256: "b".repeat(64),
                sealed_size: 4096 + 36 + 32,
                file_path: "images/900.png".to_string(),
                storage_source_id: 0,
                format_version: 1,
                encryption_key_id: 1,
            },
        }
    }

    fn completed_session(root: &std::path::Path, file_id: u64) {
        let s = UploadSession::open(root, 42, UPLOAD_ID).expect("open");
        s.mark_completed(file_id).expect("mark");
    }

    async fn run_upload(
        root: &std::path::Path,
        reported: u64,
        found: Option<FileMetadata>,
    ) -> Result<FileMetadata, super::CallbackError> {
        let lookup = Claims(None);
        authorise_callback(
            42,
            super::completion_evidence(Some(root), 42, UPLOAD_ID),
            &token_with_purpose(UploadTokenPurpose::Upload),
            RAW_TOKEN,
            reported,
            &lookup,
            |_| async move { Ok(found) },
        )
        .await
    }

    async fn run_claim(
        caller: u64,
        claimed: Option<u64>,
        reported: u64,
        found: Option<FileMetadata>,
    ) -> Result<FileMetadata, super::CallbackError> {
        let lookup = Claims(claimed.zip(found).map(|(id, mut row)| { row.file_id = id; row }));
        authorise_callback(
            caller,
            super::completion_evidence(None, 42, UPLOAD_ID),
            &token_with_purpose(UploadTokenPurpose::ClaimExisting),
            RAW_TOKEN,
            reported,
            &lookup,
            |_| async { panic!("claim must reuse the exact row") },
        )
        .await
    }

    // ---------- 实体上传 ----------

    #[tokio::test]
    async fn an_upload_callback_matching_its_tombstone_is_accepted() {
        let r = tempfile::tempdir().expect("tmp");
        completed_session(r.path(), 900);
        assert!(run_upload(r.path(), 900, Some(meta())).await.is_ok());
    }

    #[tokio::test]
    async fn an_upload_callback_reporting_another_file_id_is_refused() {
        let r = tempfile::tempdir().expect("tmp");
        completed_session(r.path(), 900);
        assert!(run_upload(r.path(), 901, Some(meta())).await.is_err());
    }

    /// 🔴 实体上传**有**会话可依，不该因为修秒传而被放宽：会话没了就重来一遍。
    #[tokio::test]
    async fn an_upload_without_a_session_must_start_over() {
        let r = tempfile::tempdir().expect("tmp");
        let err = run_upload(r.path(), 900, Some(meta())).await.expect_err("必须失败");
        assert!(err.is_session_gone(), "实际: {err:?}");
        assert!(
            !r.path().join("42").join(UPLOAD_ID).exists(),
            "回调不得惰性建出会话目录"
        );
    }

    #[tokio::test]
    async fn an_upload_with_a_corrupted_session_must_start_over() {
        let r = tempfile::tempdir().expect("tmp");
        completed_session(r.path(), 900);
        std::fs::write(
            r.path().join("42").join(UPLOAD_ID).join("state.json"),
            b"{ not json",
        )
        .expect("corrupt");
        let err = run_upload(r.path(), 900, Some(meta())).await.expect_err("必须失败");
        assert!(err.is_session_gone(), "实际: {err:?}");
    }

    #[tokio::test]
    async fn callback_reads_without_creating_files_and_distinguishes_io_failures() {
        let r = tempfile::tempdir().unwrap();
        let dir = r.path().join("42").join(UPLOAD_ID);
        std::fs::create_dir_all(&dir).unwrap();
        let err = run_upload(r.path(), 900, Some(meta())).await.unwrap_err();
        assert!(err.is_session_gone());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::create_dir(dir.join("state.json")).unwrap();
        let err = run_upload(r.path(), 900, Some(meta())).await.unwrap_err();
        assert!(err.is_internal());
    }

    #[tokio::test]
    async fn rejects_mismatched_metadata_even_with_valid_completion() {
        let r = tempfile::tempdir().unwrap();
        completed_session(r.path(), 900);
        let mut wrong = meta();
        wrong.file_id = 901;
        assert!(run_upload(r.path(), 900, Some(wrong)).await.unwrap_err().is_rejected());
    }

    // ---------- 秒传 ----------

    /// 🔴 claim 路径**根本不创建会话**。要求会话就是把每一次秒传判成发送失败——
    /// 而回调失败在 outbox 那边是终态。
    #[tokio::test]
    async fn a_claim_callback_needs_no_session() {
        assert!(run_claim(42, Some(900), 900, Some(meta())).await.is_ok());
        assert!(run_claim(43, Some(900), 900, Some(meta())).await.unwrap_err().is_rejected());
    }

    /// 🔴 但**不能**退化成「内容相同就行」：同一份内容允许有多条独立记录，
    /// 判据必须是**这次 claim** 产生的那一条（`claim_key_hash` 唯一确定）。
    #[tokio::test]
    async fn a_claim_callback_must_name_the_row_this_claim_created() {
        // 这次 claim 产生的是 900；调用方却报同用户、同内容的另一条 901。
        let mut same_content = meta();
        same_content.file_id = 901;
        let err = run_claim(42, Some(900), 901, Some(same_content))
            .await
            .expect_err("同内容的另一条记录必须被拒");
        assert!(err.is_rejected(), "实际: {err:?}");
    }

    #[tokio::test]
    async fn a_claim_callback_without_a_claim_record_is_refused() {
        let err = run_claim(42, None, 900, Some(meta())).await.expect_err("必须失败");
        assert!(err.is_rejected(), "实际: {err:?}");
    }

    #[tokio::test]
    async fn a_failing_claim_lookup_is_internal_not_a_rejection() {
        let r = tempfile::tempdir().expect("tmp");
        let err = authorise_callback(
            42,
            super::completion_evidence(Some(r.path()), 42, UPLOAD_ID),
            &token_with_purpose(UploadTokenPurpose::ClaimExisting),
            RAW_TOKEN,
            900,
            &BrokenClaims,
            |_| async move { Ok(Some(meta())) },
        )
        .await
        .expect_err("必须失败");
        assert!(err.is_internal(), "实际: {err:?}");
    }

    // ---------- 共通 ----------

    #[tokio::test]
    async fn a_callback_whose_file_does_not_match_the_token_is_refused() {
        let r = tempfile::tempdir().expect("tmp");
        completed_session(r.path(), 900);
        for mutate in [
            // 🔴 改的必须是 `matches_file` 真会看的那几项。
            //
            // 这里原本改的是 `sealed_sha256`，而 `meta()` 里它本来就是 "b"×64——
            // 这条负例改了个寂寞，而且 `matches_file` 压根不比密文摘要（每次封装都
            // 不同，比它会让重试永远判身份不符）。它一直"通过"，靠的是 fixture 里
            // 另一处 declared_size 写错带来的巧合。身份判据是**明文**摘要。
            (|m: &mut FileMetadata| m.object.plaintext_sha256 = "c".repeat(64))
                as fn(&mut FileMetadata),
            |m: &mut FileMetadata| m.object.plaintext_size = 8192,
            |m: &mut FileMetadata| m.object.sealed_size = 8192,
            |m: &mut FileMetadata| m.file_type = FileType::File,
            |m: &mut FileMetadata| m.uploader_id = 43,
        ] {
            let mut wrong = meta();
            mutate(&mut wrong);
            assert!(run_upload(r.path(), 900, Some(wrong)).await.is_err());
        }
    }

    #[tokio::test]
    async fn a_callback_pointing_at_a_missing_row_is_refused() {
        let r = tempfile::tempdir().expect("tmp");
        completed_session(r.path(), 900);
        assert!(run_upload(r.path(), 900, None).await.is_err());
    }

    #[tokio::test]
    async fn a_database_failure_is_internal_not_a_rejection() {
        let r = tempfile::tempdir().expect("tmp");
        completed_session(r.path(), 900);
        let lookup = Claims(None);
        let err = authorise_callback(
            42,
            super::completion_evidence(Some(r.path()), 42, UPLOAD_ID),
            &token_with_purpose(UploadTokenPurpose::Upload),
            RAW_TOKEN,
            900,
            &lookup,
            |_| async move { Err("connection reset".to_string()) },
        )
        .await
        .expect_err("必须失败");
        assert!(err.is_internal(), "实际: {err:?}");
    }

    /// 三类结局互斥，防止将来被悄悄合并。
    #[tokio::test]
    async fn the_three_outcomes_stay_distinct() {
        let r = tempfile::tempdir().expect("tmp");
        completed_session(r.path(), 900);
        let lookup = Claims(None);

        // 抖动 → 可重试
        let transient = authorise_callback(
            42,
            super::completion_evidence(Some(r.path()), 42, UPLOAD_ID),
            &token_with_purpose(UploadTokenPurpose::Upload),
            RAW_TOKEN,
            900,
            &lookup,
            |_| async move { Err("boom".to_string()) },
        )
        .await
        .expect_err("must fail");
        assert!(transient.is_internal());

        // 身份不符 → 别重试（比的是明文摘要，见上面那条负例的说明）
        let mut wrong = meta();
        wrong.object.plaintext_sha256 = "c".repeat(64);
        assert!(run_upload(r.path(), 900, Some(wrong))
            .await
            .expect_err("must fail")
            .is_rejected());

        // 会话没了 → 重来一遍
        let empty = tempfile::tempdir().expect("tmp");
        assert!(run_upload(empty.path(), 900, Some(meta()))
            .await
            .expect_err("must fail")
            .is_session_gone());
    }

    #[test]
    fn the_tombstone_gate_alone() {
        assert!(check_callback_target_id(Some(900), 900).is_ok());
        assert!(check_callback_target_id(Some(900), 901).is_err());
        assert!(check_callback_target_id(None, 900).is_err());
    }
}
