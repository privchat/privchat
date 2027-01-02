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

//! Embedded adapter for the File S3 completion engine.
use super::upload::{
    client_ip_from_headers, coded, manifest_matches, upload_response_of, CompleteRequest,
    UploadResponse,
};
use crate::error::ServerError;
use crate::http::{ApiEnvelope, ApiResult, FileServerState};
use crate::service::{chunked_upload::ChunkedSession, FileMetadata};
use privchat_file::{
    s3_complete::{complete, Error, Publication, Receipt},
    s3_control::Locked,
};

struct Embedded<'a> {
    state: &'a FileServerState,
    extra: CompleteRequest,
    headers: &'a axum::http::HeaderMap,
}

fn receipt(meta: FileMetadata) -> Receipt<FileMetadata> {
    Receipt {
        file_id: meta.file_id,
        path: meta.file_path().to_owned(),
        value: meta,
    }
}

#[async_trait::async_trait]
impl Publication for Embedded<'_> {
    type Value = FileMetadata;
    type Failure = ServerError;
    fn source_matches(&self, session: &ChunkedSession, bucket: &str) -> bool {
        session
            .manifest()
            .storage_source_id
            .and_then(|id| self.state.file_service.source_by_id(id))
            .and_then(|s| s.bucket.as_deref())
            == Some(bucket)
    }
    fn site_key(&self, id: u8) -> Option<Vec<u8>> {
        self.state.attachment_keys.material_for(id)
    }
    async fn lookup(
        &self,
        session: &ChunkedSession,
        id: u64,
    ) -> Result<Option<Receipt<FileMetadata>>, ServerError> {
        let Some(meta) = self.state.file_service.get_file_metadata(id).await? else {
            return Ok(None);
        };
        if !manifest_matches(session, &meta) {
            return Err(ServerError::Internal(format!(
                "file_id={id} 与本次上传的身份不符，拒绝返回"
            )));
        }
        Ok(Some(receipt(meta)))
    }
    async fn record(
        &self,
        session: &ChunkedSession,
        stored_sha256: String,
    ) -> Result<Receipt<FileMetadata>, ServerError> {
        let Self {
            state,
            extra,
            headers,
        } = self;
        let fields = || crate::service::file_service::RecordFields {
            filename: session.manifest().filename.clone(),
            mime_type: session.manifest().mime_type.clone(),
            uploader_id: session.manifest().uploader_id,
            uploader_ip: client_ip_from_headers(headers),
            business_type: session.manifest().business_type.clone(),
            business_id: extra.business_id.clone(),
            // 🔴 身份取自 manifest（= token 冻结的那份），不取 complete 请求体。
            plaintext_sha256: session.manifest().plaintext_sha256.clone(),
            plaintext_size: session.manifest().plaintext_size,
            format_version: session.manifest().format_version,
            encryption_key_id: session.manifest().encryption_key_id,
            chunk_plain_size: session.manifest().chunk_plain_size,
            // 冻结的密文长度 = 建会话时签下的 total_size。
            sealed_size: session.manifest().total_size,
        };
        let metadata = state
            .file_service
            .record_s3_published(session, stored_sha256, fields())
            .await?;

        Ok(receipt(metadata))
    }
}
pub(super) async fn s3_complete(
    state: &FileServerState,
    locked: &Locked,
    extra: CompleteRequest,
    headers: &axum::http::HeaderMap,
) -> ApiResult<UploadResponse> {
    let metadata = complete(
        locked,
        &Embedded {
            state,
            extra,
            headers,
        },
        state.numbered_part_backend.as_ref(),
        state.final_object_probe.as_ref(),
    )
    .await
    .map_err(|e| match e {
        Error::Publication(e) => e,
        Error::Storage(e) => e.into(),
        Error::Internal(m) => ServerError::Internal(m),
        Error::ServiceUnavailable(m) => ServerError::ServiceUnavailable(m),
        Error::Coded(c, s, m) => coded(c, s, m),
    })?;
    Ok(ApiEnvelope::ok(upload_response_of(state, metadata.value)))
}
