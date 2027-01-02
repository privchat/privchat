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

//! 文件上传相关模型（与 repository、service 共用，避免循环依赖）

use serde::{Deserialize, Serialize};

/// Maximum UTF-8 byte length shared by upload credentials and File admission.
pub const MAX_FILENAME_BYTES: usize = 255;

/// 文件类型（存储层分类）
///
/// 与消息类型分层：Image / Video / Voice 各自有独立的尺寸限制、存储目录、
/// 清理策略（比如语音通常远小于视频，单独限额）；其它文件（含普通音频 mp3/wav 等）
/// 一律归入 File。Voice 在存储层独立，是因为业务侧需要按类别做额度管理，
/// 不是为了决定消息类型 —— 消息类型依旧由发送入口 `ContentMessageType` 决定。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum FileType {
    Image,
    Video,
    Voice,
    File,
    Other,
}

impl FileType {
    pub fn as_str(&self) -> &str {
        match self {
            FileType::Image => "image",
            FileType::Video => "video",
            FileType::Voice => "voice",
            FileType::File => "file",
            FileType::Other => "other",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "image" => Some(FileType::Image),
            "video" => Some(FileType::Video),
            "voice" => Some(FileType::Voice),
            "file" => Some(FileType::File),
            "other" => Some(FileType::Other),
            _ => None,
        }
    }

    /// 单个文件的大小硬顶。**这是唯一的一份**。
    ///
    /// 曾经有三份互相不一致的限额：签发 token 时按一套（视频 200MB），axum body limit
    /// 一套（120MB），流式写入时又一套（视频 100MB）。把关的永远是最松的那个，于是一个
    /// 150MB 的视频能拿到 token，客户端老老实实传了几分钟，再被写入侧掐断——用户等了很久
    /// 才失败，而这本可以在第一秒就拒绝。
    ///
    /// 所以：签发 token 和写入校验必须读同一个函数，谁都不许再写自己的表。
    pub const fn max_size_bytes(&self) -> u64 {
        const MB: u64 = 1024 * 1024;
        match self {
            FileType::Image => 10 * MB,
            FileType::Video => 100 * MB,
            FileType::Voice => 10 * MB,
            FileType::File => 50 * MB,
            FileType::Other => 10 * MB,
        }
    }

    /// 所有类型里最大的那个硬顶，用于推导 HTTP body limit。
    pub const fn max_size_bytes_any() -> u64 {
        let mut max = FileType::Image.max_size_bytes();
        // const fn 里不能用迭代器，逐个比。新增类型时编译器不会提醒，所以下面有测试兜底。
        if FileType::Video.max_size_bytes() > max {
            max = FileType::Video.max_size_bytes();
        }
        if FileType::Voice.max_size_bytes() > max {
            max = FileType::Voice.max_size_bytes();
        }
        if FileType::File.max_size_bytes() > max {
            max = FileType::File.max_size_bytes();
        }
        if FileType::Other.max_size_bytes() > max {
            max = FileType::Other.max_size_bytes();
        }
        max
    }

    /// HTTP body 的上限：最大硬顶再留一点余量。
    ///
    /// body 里除了文件本体还有 multipart 的边界、字段名、以及附件加密 v1 的
    /// `encryption_version` / `cek` 两个文本字段。余量必须留够，否则 multipart 会在
    /// 业务校验跑起来之前就被 axum 拒掉，用户拿到的是一个没有业务含义的 413。
    pub const fn http_body_limit_bytes() -> usize {
        (Self::max_size_bytes_any() + 4 * 1024 * 1024) as usize
    }
}

/// 一个**物理附件对象**：桶里/磁盘上那串字节，以及解开它所需的一切。
///
/// 🔴 这是物理事实的唯一真源（表 `privchat_attachment_objects`）。用户的上传记录
/// 只按 `object_id` 引用它，自己说不出路径、大小、摘要和加密方式——两边各存一份的话
/// 它们可以独立漂移，而代码约定拦不住。
///
/// 🔴 **表里只有已通过 complete 校验的对象，所以这里没有状态字段。** "还没验过"
/// 只存在于上传会话里，随会话消失。少一个状态就少一条"忘了过滤 pending"的路径，
/// 而那条路径的后果是把没核对过的内容当成秒传结果交给下一个用户。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentObject {
    pub object_id: u64,
    /// 跨用户秒传判重键：**明文**的 SHA-256。
    ///
    /// 不是密文摘要——每个对象有自己的随机 nonce 前缀，同一份明文由不同人封装会产出
    /// 不同密文，按密文判重等于秒传只对"自己重发自己"生效。
    pub plaintext_sha256: String,
    pub plaintext_size: u64,
    /// 服务端对**实际落盘字节**算出的 SHA-256。客户端声明的同名值只作预检。
    pub sealed_sha256: String,
    pub sealed_size: u64,
    pub file_path: String,
    pub storage_source_id: u32,
    /// 密文格式版本，与 `privchat_protocol::attachment_crypto::FORMAT_VERSION` 同源。
    pub format_version: u8,
    /// 用的是哪一把全站密钥。记在对象上，将来换密钥不影响存量：`get_url` 按它取出
    /// **这一把**返回，既不必重新加密，也不必把全部密钥一起下发。
    pub encryption_key_id: u8,
}

/// 用户的一条上传记录：谁、什么时候、以什么名字引用了哪个物理对象。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileMetadata {
    /// 文件ID（数据库 BIGSERIAL 自增，u64）
    pub file_id: u64,
    pub original_filename: String,
    pub original_size: Option<u64>,
    pub file_type: FileType,
    pub mime_type: String,
    pub uploader_id: u64,
    /// 上传时客户端 IP（便于审计与安全，可选）
    pub uploader_ip: Option<String>,
    /// 上传时间（毫秒时间戳，u64）
    pub uploaded_at: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// 业务类型（如 message/avatar/group_avatar），便于按业务清理
    pub business_type: Option<String>,
    /// 业务具体ID（字符串，兼容各类业务如 message_id/uuid 等），便于随业务数据删除时清理
    pub business_id: Option<String>,
    /// 这条记录指向的物理对象。读取路径统一从这里取路径、大小、摘要与加密元数据。
    pub object: AttachmentObject,
}

impl FileMetadata {
    pub fn file_path(&self) -> &str {
        &self.object.file_path
    }
    pub fn storage_source_id(&self) -> u32 {
        self.object.storage_source_id
    }
    /// 存储字节数（密文大小）。展示给用户的应该是明文大小，见 `display_size`。
    pub fn sealed_size(&self) -> u64 {
        self.object.sealed_size
    }
    /// 用户看到的大小。
    ///
    /// 🔴 与密文大小差着每块的 tag 和文件头。拿密文大小去显示，用户会看到一个和
    /// 原始文件对不上的数字；拿它去做「下载完了没」的判断更糟。
    pub fn display_size(&self) -> u64 {
        self.object.plaintext_size
    }
}

/// Local evidence read by File. Authorization remains with Logic.
#[derive(Debug, PartialEq, Eq)]
pub enum CompletionEvidence {
    Missing,
    Corrupt,
    Pending,
    Completed(u64),
}

/// `upload_id`：128-bit 随机值的十六进制。
pub const UPLOAD_ID_HEX_LEN: usize = 32;
/// `secret`：256-bit 随机值的十六进制。
pub const SECRET_HEX_LEN: usize = 64;

/// 拆 token。只看形状，不做任何验证。
pub fn parse_chunked_token(raw: &str) -> Option<(&str, &str)> {
    let (id, secret) = raw.trim().split_once('.')?;
    let ok = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    if ok(id, UPLOAD_ID_HEX_LEN) && ok(secret, SECRET_HEX_LEN) {
        Some((id, secret))
    } else {
        None
    }
}

/// 这串凭证长得像分片 token 吗（用来在几种凭证形态之间分流）。
pub fn looks_like_chunked_token(raw: &str) -> bool {
    parse_chunked_token(raw).is_some()
}

/// In-process File → Logic handoff. No uploader, credentials or key material.
pub struct UploadAdmission {
    pub kind: FileType,
    pub max_size: i64,
    pub filename: Option<String>,
    pub business_type: String,
    pub mime_type: String,
    pub plaintext_size: i64,
    pub plaintext_sha256: Option<String>,
    pub sealed_size: i64,
    pub format_version: u8,
    pub encryption_key_id: u8,
    pub chunk_plain_size: u32,
    pub mode: UploadMode,
    pub transport: &'static str,
}

pub enum UploadMode {
    Whole,
    Chunked { force_upload: bool },
}

/// Logic binds the authenticated uploader before File opens a session.
pub struct UploadReservation {
    pub user: u64,
    pub file: u64,
    pub kind: FileType,
    pub sha256: String,
    pub business_type: String,
    pub filename: Option<String>,
    pub mime_type: String,
    pub transport: String,
}
