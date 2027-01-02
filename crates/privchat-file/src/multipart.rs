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

//! File-owned S3 multipart issuance and failure compensation.
use crate::chunked_upload::{self, SessionIds};
use crate::chunked_upload::{
    hold_s3_anchor, new_session_ids, remove_s3_anchor, s3_part_geometry, ChunkedSession,
    NewSession, S3Anchor, S3SessionSetup, TRANSPORT_S3_MULTIPART_V1,
};
use std::{path::Path, sync::Arc};

/// S3 直传的一份接线（RESUMABLE §8.7）：控制面后端与对象探测同源同配置，
/// 建会话时冻结的 `storage_source_id`/`bucket` 都从这里取。
pub struct S3DirectUploadWiring {
    pub source_id: u32,
    pub bucket: String,
    /// 桶内目录前缀（已去掉首尾 `/`；空串 = 桶根）。
    pub path_prefix: String,
    pub backend: Arc<dyn crate::numbered_parts::NumberedPartBackend>,
    pub probe: Arc<dyn crate::final_object_probe::FinalObjectProbe>,
}

impl S3DirectUploadWiring {
    /// final 对象 key = `path_prefix/file_path`（与 OpenDAL `root` 口径同源：
    /// 回读/建行后通过 OpenDAL 访问同一对象时坐标一致）。
    pub fn object_key(&self, file_path: &str) -> String {
        if self.path_prefix.is_empty() {
            file_path.to_string()
        } else {
            format!("{}/{}", self.path_prefix, file_path)
        }
    }

    pub async fn issue(
        &self,
        session_root: &Path,
        file_path: &str,
        input: NewSession,
    ) -> Result<(String, String, i64), String> {
        self.issue_session(session_root, file_path, input, new_session_ids(), None)
            .await
    }

    pub async fn recover_owned_anchors(
        &self,
        root: &Path,
        node: &str,
        active: &(dyn Fn() -> bool + Sync),
    ) {
        if node.trim().is_empty() {
            return;
        }
        chunked_upload::sweep_s3_anchors(
            root,
            Some(&self.backend),
            Some(&self.probe),
            Some((node, self.source_id, &self.bucket)),
            active,
        )
        .await;
    }

    /// Only after validating the Open command and its owner. Replay duplicate
    /// commands from the manifest, never by creating another MPU.
    pub async fn issue_owned(
        &self,
        root: &Path,
        path: &str,
        input: NewSession,
        ids: SessionIds,
        node: &str,
        digest: [u8; 32],
    ) -> Result<(String, String, i64), String> {
        use std::{fs::File, io::Write};
        if node.trim().is_empty()
            || !chunked_upload::valid_upload_id(&ids.upload_id)
            || ids.secret.len() != 64
            || !ids.secret.bytes().all(|b| b.is_ascii_hexdigit())
            || input.transport != TRANSPORT_S3_MULTIPART_V1
            || input.s3.is_some()
            || !matches!(std::fs::symlink_metadata(chunked_upload::chunked_root(root).join(&ids.upload_id)), Err(e) if e.kind()==std::io::ErrorKind::NotFound)
            || !matches!(
                chunked_upload::read_s3_anchor(root, &ids.upload_id),
                Ok(None)
            )
        {
            return Err("invalid or existing S3 reservation".into());
        }
        let claims = root.join("open-claims");
        let mut claim = File::create_new(claims.join(&ids.upload_id))
            .map_err(|e| format!("claim S3 Open: {e}"))?;
        claim
            .write_all(&digest)
            .and_then(|_| claim.sync_all())
            .and_then(|_| File::open(&claims)?.sync_all())
            .map_err(|e| format!("persist S3 Open: {e}"))?;
        self.issue_session(root, path, input, ids, Some(node.to_owned()))
            .await
    }

    async fn issue_session(
        &self,
        session_root: &Path,
        file_path: &str,
        mut input: NewSession,
        ids: SessionIds,
        file_node: Option<String>,
    ) -> Result<(String, String, i64), String> {
        if input.transport != TRANSPORT_S3_MULTIPART_V1 || input.s3.is_some() {
            return Err("S3 签发要求未绑定的直传会话".into());
        }
        let (part_size, total_parts) = s3_part_geometry(input.total_size);
        let final_key = self.object_key(file_path);
        let upload_id = ids.upload_id.clone();
        let reference = self
            .backend
            .create(&ids.upload_id, &self.bucket, &final_key, input.total_size)
            .await
            .map_err(|e| format!("创建 S3 分片上传失败，请稍后重试: {e:?}"))?;
        // 🔴 MPU 已建：恢复锚点立即落盘（第十七轮评审 P1）。之后无论 manifest 成败、
        // 进程是否崩溃，扫描器都能凭锚点找回并处置这个 MPU。
        let anchor = S3Anchor {
            file_node: file_node.clone(),
            storage_source_id: Some(self.source_id),
            bucket: self.bucket.clone(),
            final_key: final_key.clone(),
            provider_upload_id: reference.provider_upload_id.clone(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0) as i64,
        };
        let _issuance = match hold_s3_anchor(session_root, &upload_id, &anchor) {
            Ok(guard) => guard,
            Err(e) => {
                // 锚都落不了盘：立即 abort；abort 也失败则错误必须带上可恢复引用。
                return Err(match self.backend.abort(&reference).await {
                    Ok(()) => {
                        format!("创建 S3 分片上传会话失败（本地锚点写入失败: {e}），已清理，请重试")
                    }
                    Err(ae) => {
                        tracing::error!(
                            "S3 签发：锚点写入失败且 abort 失败，桶内遗留 MPU：bucket={} key={} uploadId={}：{e} / {ae:?}",
                            self.bucket,
                            final_key,
                            reference.provider_upload_id
                        );
                        format!(
                            "创建 S3 分片上传会话失败且清理失败，请联系管理员（恢复信息: bucket={} key={} uploadId={}）",
                            self.bucket, final_key, reference.provider_upload_id
                        )
                    }
                });
            }
        };
        input.s3 = Some(S3SessionSetup {
            part_size,
            total_parts,
            bucket: self.bucket.clone(),
            final_key,
            provider_upload_id: reference.provider_upload_id.clone(),
            storage_source_id: self.source_id,
        });
        let created = ChunkedSession::create_for_owner(session_root, ids, input, file_node);
        match created {
            Ok((session, token, expiry)) => {
                // manifest 可读 ⇒ 锚点使命结束；删失败只告警，锚点 GC 会收（看到
                // manifest 健在即删）。
                if let Err(e) = remove_s3_anchor(session_root, &upload_id) {
                    tracing::warn!("S3 签发成功但删除恢复锚点失败（扫描器会收掉）: {e}");
                }
                Ok((session.upload_id().to_owned(), token, expiry))
            }
            Err(e) => {
                // 🔴 §2.2：S3 调用成功但 manifest 写失败 → 先 AbortMultipartUpload。
                // 🔴 第十七轮评审 P1：abort 失败不再吞——保留锚点让扫描器重试，
                // 并把可恢复引用写进错误与日志。
                match self.backend.abort(&reference).await {
                    Ok(()) => {
                        let _ = remove_s3_anchor(session_root, &upload_id);
                        return Err(format!("创建 S3 分片上传会话失败，已清理，请重试: {e}"));
                    }
                    Err(ae) => {
                        tracing::error!(
                            "S3 签发：manifest 写入失败且 abort 失败，扫描器将凭锚点重试：bucket={} key={} uploadId={}：{e} / {ae:?}",
                            self.bucket,
                            reference.final_key,
                            reference.provider_upload_id
                        );
                        return Err(format!(
                            "创建 S3 分片上传会话失败且清理失败，服务端将自动重试清理（恢复信息: bucket={} key={} uploadId={}）",
                            self.bucket, reference.final_key, reference.provider_upload_id
                        ));
                    }
                }
            }
        }
    }
}
