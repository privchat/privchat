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

//! 附件访问授权的**唯一**判定入口（MEDIA_REFERENCE_AND_FORWARD_SPEC §4.1）。
//!
//! 🔴 这一层存在的理由：`file/get_url` 的判定曾经有两份——RPC 里一份，
//! DB 集成测试里又照抄一份。于是「测试全绿」只证明了那份抄件自洽，
//! 真正改了 RPC 反而是测试先炸。判定只能有一份，测试必须调它。
//!
//! 判据（spec §4.1）：
//!
//! ```text
//! 放行 ⟺ 存在一条引用该文件的消息 M，且
//!          M.deleted = false AND M.revoked = false
//!          AND requester 是 M.channel_id 的成员
//!      或  文件从未被任何消息引用（pending）AND requester == uploader
//! ```

use crate::model::file_upload::FileMetadata;
use crate::repository::PgMessageRepository;
use crate::service::ChannelService;


pub use privchat_internal::file_access::{AttachmentAccessDecision, CandidateSource};

/// 解析一个文件对某个请求者的访问权。
///
/// 两条**发现候选消息**的路径，一套判据：先查引用表，空了才按 `business_id` 找。
/// 🔴 兜底路径不是回落到旧语义——它同样过 `deleted` / `revoked` 过滤，
/// 否则 §4.2 那个「撤回后附件仍可下载」的洞会从这个入口原样回来。
pub async fn resolve_attachment_access(
    message_repository: &PgMessageRepository,
    channel_service: &ChannelService,
    file_meta: &FileMetadata,
    requester_id: u64,
) -> Result<AttachmentAccessDecision, AttachmentAccessError> {
    let _ = channel_service;
    privchat_logic::file_access::decide(message_repository.pool(), file_meta, requester_id)
        .await
        .map_err(|e| AttachmentAccessError::Unavailable(e.to_string()))
}

/// 判定不出来（数据库故障等）。**不是拒绝**，也**不是放行**——
/// 调用方必须把它映射成 5xx / 内部错误，让客户端知道这是可重试的服务异常。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentAccessError {
    Unavailable(String),
}

impl std::fmt::Display for AttachmentAccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AttachmentAccessError::Unavailable(detail) => {
                write!(f, "附件授权判定不可用: {detail}")
            }
        }
    }
}
