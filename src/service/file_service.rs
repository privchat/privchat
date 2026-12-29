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

//! 文件服务 - 处理文件上传、存储和管理
//!
//! 基于 [OpenDAL](https://opendal.apache.org/) 统一对象存储抽象：本地 FS 与 S3/OSS/COS/MinIO/Garage 等
//! 共用同一套 Operator API（write/read/delete），实现轻量、通用。
//!
//! 上传服务只负责存储，不做压缩/缩略图；类型、大小、业务等以请求上传 token 时的约定为准。

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

use opendal::Operator;

/// 签名读地址的有效期。够客户端下载完，短到枚举拿不到长期直链。
const SIGNED_URL_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

use crate::config::FileStorageSourceConfig;
use crate::error::{Result, ServerError};
use crate::repository::FileUploadRepository;

// 向后兼容：从 service 层继续导出类型（upload_token_service 等使用）
pub use crate::model::file_upload::{
    AttachmentObject, FileMetadata, FileType,
};

/// 存储源 ID：0=本地，1=S3 等
pub const STORAGE_SOURCE_LOCAL: u32 = 0;

/// 文件 URL 响应（用于 get_file_url）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileUrlResponse {
    pub file_url: String,
    pub thumbnail_url: Option<String>,
    pub expires_at: i64,
    pub file_size: u64,
    pub mime_type: String,
    pub storage_source_id: u32,
}

/// 一个文件的引用现状：由调用方把 IO 查好再传进来（纯决策，便于单测）。
///
/// 三个字段各自回答一个独立问题，**不能互相推导**：
/// - `has_any_reference`：这个文件有没有被任何消息引用过（含已撤回/已删除的）。
///   `false` = pending（上传了还没发出去）。
/// - `requester_is_member_of_a_live_reference`：请求者是不是**某条仍然有效**的引用
///   消息所在会话的成员。这是放行的正条件。
/// - `uploader_id` / `requester_id`：pending 阶段唯一的判据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileAccessFacts {
    pub requester_id: u64,
    pub uploader_id: u64,
    pub has_any_reference: bool,
    pub requester_is_member_of_a_live_reference: bool,
}

/// 附件访问授权纯决策（无 IO；MEDIA_REFERENCE_AND_FORWARD_SPEC §4.1）。
///
/// ```text
/// 放行 ⟺ 存在一条引用该文件的消息 M，且
///          M.deleted = false AND M.revoked = false
///          AND requester 是 M.channel_id 的成员
///      或  文件尚未被任何消息引用（pending）AND requester == uploader
/// ```
///
/// 🔴 授权主体是 **requester**，不是 sender。写成 sender 会变成
/// 「A 发的消息，B 下载时按 A 的权限放行」。
///
/// 🔴 uploader 身份**不能**绕过成员校验：文件一旦被消息引用，就只看会话成员关系。
/// 否则上传者可以下载自己被转发到陌生群里的那份，反过来也给了「先上传再蹭权限」的口子。
///
/// 🔴 「有引用但全都失效」≠「没有引用」。前者拒绝（撤回后不该再能下载），
/// 后者回落 uploader（还没发出去，只有自己能看）。
pub fn authorize_file_access(facts: FileAccessFacts) -> bool {
    if facts.has_any_reference {
        facts.requester_is_member_of_a_live_reference
    } else {
        facts.requester_id == facts.uploader_id
    }
}

/// 文件服务（多存储源，按 default_storage_source_id 选择；存储层统一用 OpenDAL Operator）
pub struct FileService {
    proxy_opener: std::sync::OnceLock<privchat_internal::file_open::Opener>,
    sources_by_id: HashMap<u32, FileStorageSourceConfig>,
    /// 每个存储源对应一个 OpenDAL Operator（在 init 中按配置构建）
    operators: Arc<RwLock<HashMap<u32, Operator>>>,
    default_storage_source_id: u32,
    file_upload_repo: Arc<FileUploadRepository>,
    /// S3 直传接线（第十六轮评审 P0）：init 时按默认源 `direct_upload` 显式配置构建，
    /// 签发 / `/files/part-url` / 扫描任务共用同一份，不再各持 None。
    s3_direct: Arc<std::sync::RwLock<Option<Arc<S3DirectUploadWiring>>>>,
}

/// S3 直传的一份接线（RESUMABLE §8.7）：控制面后端与对象探测同源同配置，
/// 建会话时冻结的 `storage_source_id`/`bucket` 都从这里取。
pub struct S3DirectUploadWiring {
    pub source_id: u32,
    pub bucket: String,
    /// 桶内目录前缀（已去掉首尾 `/`；空串 = 桶根）。
    pub path_prefix: String,
    pub backend: Arc<dyn crate::service::numbered_parts::NumberedPartBackend>,
    pub probe: Arc<dyn crate::service::final_object_probe::FinalObjectProbe>,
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
}

/// 把校验通过的临时对象发布到正式路径。
///
/// 🔴 **no-clobber**：正式路径已存在时**绝不覆盖**。它可能是上一次「已发布但 PG
/// 未提交」留下的对象，也可能正被某条已提交记录引用着。覆盖 = 拿新字节顶掉别人
/// 正在引用的文件。已存在时交由调用方核验（大小 + 摘要）后决定继续还是报冲突。
///
/// 本地存储用 `link` + `unlink`：`rename` 会**静默覆盖**，而 `link` 在目标已存在时
/// 返回 `EEXIST`——no-clobber 由内核保证，不是靠「先 stat 再动手」那种有竞态的写法。
///
/// 🔴 **没有任何降级到「先 stat 再 copy」的分支。** 那种写法有两处致命问题：
/// stat 与 copy 之间的窗口里别人可以发布同一个路径（TOCTOU），而 `copy` 本身是**覆盖**
/// 语义——一次失败的 link 就足以把 no-clobber 整条保证绕过去。三条出路各归各的：
///   · `EEXIST` → 目标已存在，交给调用方核验（大小 + 摘要）；
///   · `EXDEV` → 走 [`publish_across_filesystems`]：复制到**目标盘内**的中转文件、
///     fsync、再在该盘内 link（依然 no-clobber）。临时目录与存储根同盘只是当前部署
///     的偶然，上传盘单独挂出来是常规操作，这条路不能没有（spec §9.2）；
///   · 其它错误 → 报错，不猜。
///
/// 非本地后端走**条件写**（`if_not_exists`），由后端保证「目标已存在就失败」；
/// 后端不具备这个能力时报错，而不是假装发布成功。
async fn publish_object(
    op: &Operator,
    local_root: Option<&str>,
    staging: &str,
    final_path: &str,
) -> Result<PublishOutcome> {
    if let Some(root) = local_root {
        // 🔴 本地后端的发布全是同步文件系统操作（create_dir_all / fsync / hard_link，
        // 跨盘时还有一次流式 io::copy + fsync），在反应堆线程上跑会卡住整条 worker。
        // 全部移进 spawn_blocking（P0-1）；锁与 op 都不参与本地分支。
        let root = root.to_string();
        let staging = staging.to_string();
        let final_path = final_path.to_string();
        return tokio::task::spawn_blocking(move || {
            publish_object_local(&root, &staging, &final_path)
        })
        .await
        .map_err(|e| ServerError::Internal(format!("发布对象的阻塞任务异常退出: {e}")))?;
    }

    // 非本地后端：no-clobber 只能由后端的条件写提供。
    if !op.info().full_capability().write_with_if_not_exists {
        return Err(ServerError::Internal(
            "该存储后端不支持条件写（if_not_exists），无法保证不覆盖已有对象，拒绝发布"
                .to_string(),
        ));
    }
    let total = op
        .stat(staging)
        .await
        .map_err(|e| ServerError::Internal(format!("读临时对象大小失败: {e}")))?
        .content_length();
    let reader = op
        .reader(staging)
        .await
        .map_err(|e| ServerError::Internal(format!("打开临时对象失败: {e}")))?;
    // 🔴 条件不满足可能在**两个**时刻报出来：后端要么在打开 writer 时就拒（本地文件
    // 系统的 `O_EXCL` 是立刻知道的），要么等到收尾提交时才拒（S3 的 `If-None-Match`
    // 跟着最后那个请求走）。两处都必须认成「已存在」，漏掉任何一处，一次正常的并发
    // 发布就会变成 500。
    let mut writer = match op.writer_with(final_path).if_not_exists(true).await {
        Ok(w) => w,
        Err(e) if e.kind() == opendal::ErrorKind::ConditionNotMatch => {
            return Ok(PublishOutcome::AlreadyPresent);
        }
        Err(e) => return Err(ServerError::Internal(format!("打开发布 writer 失败: {e}"))),
    };
    let mut offset = 0u64;
    while offset < total {
        let end = (offset + VERIFY_CHUNK).min(total);
        let buf = reader
            .read(offset..end)
            .await
            .map_err(|e| ServerError::Internal(format!("读临时对象失败: {e}")))?;
        writer
            .write(buf)
            .await
            .map_err(|e| ServerError::Internal(format!("写正式对象失败: {e}")))?;
        offset = end;
    }
    match writer.close().await {
        Ok(_) => {
            let _ = op.delete(staging).await;
            Ok(PublishOutcome::Published)
        }
        Err(e) if e.kind() == opendal::ErrorKind::ConditionNotMatch => {
            Ok(PublishOutcome::AlreadyPresent)
        }
        Err(e) => Err(ServerError::Internal(format!("发布对象失败: {e}"))),
    }
}

/// 本地后端的发布（同步）。由 [`publish_object`] 在 `spawn_blocking` 里调用，
/// 不直接在反应堆线程上跑（P0-1）。
fn publish_object_local(root: &str, staging: &str, final_path: &str) -> Result<PublishOutcome> {
    let from = std::path::Path::new(root).join(staging);
    let to = std::path::Path::new(root).join(final_path);
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| ServerError::Internal(format!("创建目标目录失败: {e}")))?;
    }

    // 🔴 **字节先落盘，目录项后指过去。**
    //
    // `hard_link` 只改目录项，不保证内容已经在盘上。少了这一步，掉电后完全可能
    // 出现「PG 里有记录、正式路径上的文件是个空洞」——而记录一旦提交就是永久的。
    fsync_file(&from)?;

    match std::fs::hard_link(&from, &to) {
        Ok(()) => {
            // 新目录项本身也要落盘，否则掉电后记录指向一个不存在的名字。
            fsync_dir(to.parent())?;
            // 发布成功后**立即**移除临时对象：客户端可能在这之后就离线了，
            // 清理不能只靠 callback。
            // 这次 unlink 不 fsync：最坏情况是留下一个临时文件，由扫描回收——
            // 这个方向的错误是可回收的垃圾，而不是丢数据。
            let _ = std::fs::remove_file(&from);
            Ok(PublishOutcome::Published)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(PublishOutcome::AlreadyPresent)
        }
        // 🔴 跨文件系统（`EXDEV`）：**必须**有降级路径，不能报错了事。
        //
        // 会话临时目录与存储根今天同盘只是当前部署的偶然；文件长大之后把上传盘
        // 单独挂出来是常规操作，那一刻所有上传都会失败。spec §9.2 明确要求：
        // 流式复制到**目标文件系统内**的临时名 → fsync → 在该文件系统内原子发布。
        //
        // 📌 spec 原文写的是「原子 rename」，这里用 link + unlink：rename 会静默
        // 覆盖，与 no-clobber 冲突；link 同样原子，且目标存在时返回 EEXIST。
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            publish_across_filesystems(&from, &to)
        }
        Err(e) => Err(ServerError::Internal(format!(
            "发布对象失败（{from:?} → {to:?}）：{e}"
        ))),
    }
}

/// 跨文件系统发布：复制到**目标盘内**的临时名 → fsync → 在该盘内原子发布。
///
/// 🔴 临时名必须落在**目标目录**里，不能落在源盘：跨盘的 link 一样会 `EXDEV`，
/// 绕了一圈还是发布不出去。
///
/// 🔴 中转文件必须**独占创建**（`create_new`），不能只靠名字「大概不会重」。
/// 见 [`create_exclusive_temp`]。
fn publish_across_filesystems(from: &std::path::Path, to: &std::path::Path) -> Result<PublishOutcome> {
    let dir = to.parent().ok_or_else(|| {
        ServerError::Internal(format!("正式路径 {to:?} 没有父目录"))
    })?;
    let (mut dst, tmp) = create_exclusive_temp(dir)?;

    // 复制本身是流式的（`io::copy` 走固定大小缓冲），200MB 的文件不会进内存。
    let copy = (|| -> std::io::Result<()> {
        let mut src = std::fs::File::open(from)?;
        std::io::copy(&mut src, &mut dst)?;
        // 先让内容落盘，再让目录项指过去——顺序和同盘那条路径是一样的。
        dst.sync_all()
    })();
    if let Err(e) = copy {
        let _ = std::fs::remove_file(&tmp);
        return Err(ServerError::Internal(format!(
            "跨文件系统发布：复制到 {tmp:?} 失败: {e}"
        )));
    }

    let outcome = match std::fs::hard_link(&tmp, to) {
        Ok(()) => {
            fsync_dir(Some(dir))?;
            let _ = std::fs::remove_file(from);
            Ok(PublishOutcome::Published)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(PublishOutcome::AlreadyPresent)
        }
        Err(e) => Err(ServerError::Internal(format!(
            "跨文件系统发布：{tmp:?} → {to:?} 失败: {e}"
        ))),
    };
    // 中转文件无论成败都要清掉：它已经完成使命，留着就是垃圾。
    let _ = std::fs::remove_file(&tmp);
    outcome
}

/// 在 `dir` 里**独占创建**一个中转文件，返回打开的句柄和它的路径。
///
/// 🔴 唯一性必须由 `create_new`（`O_EXCL`）保证，不能靠「pid + 时间戳大概率不重」。
/// 同一个进程里两个并发发布可以在同一纳秒取到同一个名字，而 `File::create` 是
/// **截断**语义：后者会把前者复制到一半的内容清空，两边继续往同一个 fd 写，最后
/// 发布出去的是两份字节缝在一起的东西——它的摘要谁都对不上，却已经进了正式路径。
///
/// 计数器只是用来减少重试次数；正确性来自内核的 `O_EXCL`。
fn create_exclusive_temp(dir: &std::path::Path) -> Result<(std::fs::File, std::path::PathBuf)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let mut last = None;
    for _ in 0..64 {
        let name = format!(
            ".publish-{}-{}-{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            SEQ.fetch_add(1, Ordering::Relaxed),
        );
        let path = dir.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(f) => return Ok((f, path)),
            // 撞名了：换一个再来，绝不去打开已经存在的那个。
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => last = Some(e),
        }
    }
    Err(ServerError::Internal(format!(
        "在 {dir:?} 里创建中转文件失败: {last:?}"
    )))
}

/// 逐级创建目录，**每新建一级都同步它的父目录**。
///
/// 🔴 `create_dir_all` 可能一口气建出好几级，而只 fsync 最后那一级的父目录，只保住了
/// 最里面那个目录项。掉电时更外层的目录项照样可能没了，整条路径连同下面的一切一起消失
/// ——而 PG 里的记录已经提交，又回到「记录在、对象不在」。持久化链上少一环等于没有。
fn create_dir_all_synced(path: &std::path::Path) -> std::io::Result<()> {
    create_dir_all_with_sync(path, &mut |dir| std::fs::File::open(dir)?.sync_all())
}

/// [`create_dir_all_synced`] 的可注入版本：`sync` 收到每一个**需要被同步的父目录**。
///
/// 分出来是为了让测试能证明「同步真的发生了」。只断言「目录存在」的话，把同步整段
/// 删掉测试照样绿——那种测试保护不了任何东西。
fn create_dir_all_with_sync(
    path: &std::path::Path,
    sync: &mut impl FnMut(&std::path::Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    // 🔴 **不能因为「目录已经在」就直接返回。**
    //
    // 目录存在只说明有人 `mkdir` 过，**不说明那个目录项落盘了**：先建的那个进程完全
    // 可能在 fsync 之前就崩了。早返回等于把持久化的责任推给一个已经死掉的进程，
    // 于是谁都没做。同步是幂等的，多做一次远比漏掉一次便宜——尤其这段只在启动时跑。
    if let Some(parent) = parent_to_sync(path) {
        create_dir_all_with_sync(&parent, sync)?;
    }
    match std::fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // 要确认它**真是目录**：同名文件挡在那儿的话，后面所有写入都会以一种
            // 离病因很远的方式失败。
            if !path.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("{path:?} 已存在且不是目录"),
                ));
            }
        }
        Err(e) => return Err(e),
    }
    if let Some(parent) = parent_to_sync(path) {
        sync(&parent)?;
    }
    Ok(())
}

/// 该同步哪个目录才能保住 `path` 这个**目录项**。
///
/// 🔴 相对路径的最外层（比如 `storage/files` 里的 `storage`）拿到的 parent 是**空串**，
/// 早先当成「没有父目录」跳过了——于是最外面那一级的目录项从来没落过盘，掉电时整棵
/// 目录连同下面的一切一起消失。空 parent 的真实含义是**当前工作目录**，不是「没有」。
fn parent_to_sync(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let parent = match path.parent() {
        Some(p) if p.as_os_str().is_empty() => std::path::PathBuf::from("."),
        // 根目录（`/`）自己没有父目录，也不需要谁来保它。
        Some(p) => p.to_path_buf(),
        None => return None,
    };
    // `.` 的父目录还是 `.`，不打住就是无限递归。
    if parent == path {
        return None;
    }
    Some(parent)
}

/// 从头到尾读一遍算 SHA-256。**分块**，整个文件绝不进内存。
fn sha256_of_file(path: &std::path::Path) -> Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)
        .map_err(|e| ServerError::Internal(format!("打开 {path:?} 失败: {e}")))?;
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    let mut buf = vec![0u8; VERIFY_CHUNK as usize];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| ServerError::Internal(format!("读 {path:?} 失败: {e}")))?;
        if n == 0 {
            break;
        }
        sha2::Digest::update(&mut hasher, &buf[..n]);
    }
    Ok(hex::encode(sha2::Digest::finalize(hasher)))
}

/// 把文件内容刷到盘上。
fn fsync_file(path: &std::path::Path) -> Result<()> {
    let f = std::fs::File::open(path)
        .map_err(|e| ServerError::Internal(format!("打开待同步文件 {path:?} 失败: {e}")))?;
    f.sync_all()
        .map_err(|e| ServerError::Internal(format!("同步文件 {path:?} 失败: {e}")))
}

/// 把目录项刷到盘上。
fn fsync_dir(dir: Option<&std::path::Path>) -> Result<()> {
    let Some(dir) = dir else { return Ok(()) };
    let d = std::fs::File::open(dir)
        .map_err(|e| ServerError::Internal(format!("打开目录 {dir:?} 失败: {e}")))?;
    d.sync_all()
        .map_err(|e| ServerError::Internal(format!("同步目录 {dir:?} 失败: {e}")))
}

/// 核验与发布时的分块大小：整个对象绝不一次性进内存。
const VERIFY_CHUNK: u64 = 1 << 20;

/// 崩溃注入点。**只在 debug 构建里存在**，release 是空函数。
///
/// 🔴 上传的崩溃安全性全在几个窄窗口上：校验完还没发布、发布完还没落库、落库完
/// 还没立墓碑。这些窗口用「模拟」是测不出来的——同进程里 `Drop` 一定会跑，异步任务
/// 也会被规规矩矩地取消，而真实事故是进程**当场消失**。所以测试要能在指定窗口把
/// 服务端进程 `abort()` 掉，然后从磁盘和数据库的**实际残留**去验恢复。
#[cfg(debug_assertions)]
pub(crate) fn crash_point(name: &str) {
    if std::env::var("PRIVCHAT_CRASH_POINT").ok().as_deref() == Some(name) {
        eprintln!("💥 崩溃注入点命中：{name}");
        std::process::abort();
    }
}

#[cfg(not(debug_assertions))]
#[inline(always)]
pub(crate) fn crash_point(_name: &str) {}

/// 正式路径上那个对象是不是**这次要发布的东西**。
///
/// 用于「上次已发布、PG 未提交」的恢复窗口：一致就直接继续落库，不重传也不覆盖。
/// 🔴 只比大小不够——同样长度的不同内容必须判为不一致。
async fn verify_object(
    op: &Operator,
    final_path: &str,
    expect_size: u64,
    expect_sha256: &str,
) -> Result<bool> {
    let meta = match op.stat(final_path).await {
        Ok(m) => m,
        Err(_) => return Ok(false),
    };
    if meta.content_length() != expect_size {
        return Ok(false);
    }
    // 🔴 **分块读**。整个对象一次性进内存的话，一个 200MB 的附件在并发恢复时会把
    // 内存放大成几百 MB——恢复路径恰恰是在故障之后跑的，那正是最不该雪上加霜的时候。
    let reader = op
        .reader(final_path)
        .await
        .map_err(|e| ServerError::Internal(format!("核验已发布对象失败: {e}")))?;
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    let mut offset = 0u64;
    while offset < expect_size {
        let end = (offset + VERIFY_CHUNK).min(expect_size);
        let buf = reader
            .read(offset..end)
            .await
            .map_err(|e| ServerError::Internal(format!("核验已发布对象失败: {e}")))?;
        for chunk in buf {
            sha2::Digest::update(&mut hasher, &chunk);
        }
        offset = end;
    }
    let actual = hex::encode(sha2::Digest::finalize(hasher));
    Ok(actual.eq_ignore_ascii_case(expect_sha256))
}

/// 已经落盘并**校验通过**的一份字节，等着被发布 + 落库。
pub(crate) struct StagedObject {
    pub file_id: u64,
    /// 校验通过后要发布到的正式路径（由 `file_id` 决定，重试恒定）。
    pub file_path: String,
    /// 字节现在在哪（会话临时对象）。
    pub staging_path: String,
    pub source_id: u32,
    pub file_type: FileType,
    pub written: u64,
    /// 服务端自己算出来的权威摘要。
    pub stored_sha256: String,
}

/// 落库要写的那些业务字段。
pub(crate) struct RecordFields {
    pub filename: String,
    pub mime_type: String,
    pub uploader_id: u64,
    pub uploader_ip: Option<String>,
    pub business_type: String,
    pub business_id: Option<String>,
    /// 跨用户秒传判重键：**明文**的 SHA-256，由 token 冻结、complete 时解密重算核对。
    pub plaintext_sha256: String,
    pub plaintext_size: u64,
    /// 密文格式版本，与 protocol 的 `attachment_crypto::FORMAT_VERSION` 同源。
    pub format_version: u8,
    /// 本文件用的是哪一把全站密钥。
    pub encryption_key_id: u8,
    /// 冻结的分块几何。客户端不得自选：同一份明文按不同块大小封装，密文长度不同，
    /// 每块的边界也不同——校验必须按冻结的这一份来算，而不是信密文头的自述。
    pub chunk_plain_size: u32,
    /// token 冻结的**密文**字节数。落盘对象的长度必须等于它，且这一步发生在读第一个
    /// 字节之前——那是唯一能把「对象本身不完整」（终局拒绝）和「读到一半断线」
    /// （可重试）分开的地方。
    pub sealed_size: u64,
}

impl RecordFields {
    /// 这次上传声明的身份，交给 [`attachment_verify::verify_attachment`] 核对。
    fn frozen(&self) -> crate::service::attachment_verify::FrozenIdentity {
        crate::service::attachment_verify::FrozenIdentity {
            plaintext_sha256: self.plaintext_sha256.clone(),
            plaintext_size: self.plaintext_size,
            sealed_size: self.sealed_size,
            format_version: self.format_version,
            encryption_key_id: self.encryption_key_id,
            chunk_plain_size: self.chunk_plain_size,
        }
    }
}

/// 回读**已落盘的密文对象**做首传校验（整包 / proxy complete 共用）。
///
/// 🔴 校验的对象是 staging，不是正式路径：发布必须发生在校验之后，否则一份没验过的
/// 字节会先出现在别人可以引用的位置上。
///
/// 🔴 流式读，全程只驻留单个 chunk 的内存——校验的内存占用不能随文件大小走。
///
/// 🔴 权威长度取**落盘对象自己的 metadata**，不取"我们写进去了多少字节"的计数。
/// 写入计数只证明调用方喂了多少，证明不了后端最终持久化了多少——writer 收尾出问题、
/// 对象被截断时，两者会分家，而"长度已核过"正是把后续 IO 失败一律判成可重试的前提。
async fn verify_staged_object(
    op: &Operator,
    staging_path: &str,
    frozen: &crate::service::attachment_verify::FrozenIdentity,
    site_key: &[u8],
) -> Result<crate::service::attachment_verify::VerifiedAttachment> {
    let observed_size = op
        .stat(staging_path)
        .await
        .map_err(|e| {
            tracing::warn!(staging_path, error = %e, "读取待校验对象 metadata 失败（可重试）");
            ServerError::ServiceUnavailable("读取待校验附件失败".to_string())
        })?
        .content_length();
    let reader = op.reader(staging_path).await.map_err(|e| {
        tracing::warn!(staging_path, error = %e, "打开待校验对象失败（可重试）");
        ServerError::ServiceUnavailable("读取待校验附件失败".to_string())
    })?;
    let stream = reader.into_bytes_stream(..).await.map_err(|e| {
        tracing::warn!(staging_path, error = %e, "打开待校验对象流失败（可重试）");
        ServerError::ServiceUnavailable("读取待校验附件失败".to_string())
    })?;
    crate::service::attachment_verify::verify_attachment(
        tokio_util::io::StreamReader::new(Box::pin(stream)),
        observed_size,
        frozen,
        site_key,
    )
    .await
}

/// [`FileService::record_s3_published`] 的结果。
pub(crate) enum S3RecordOutcome {
    /// 已建行，返回正式记录。
    Recorded(FileMetadata),
    /// 秒传命中：同摘要已存在，本次发布在 final_key 上的对象冗余。
    /// 调用方删除它（归属已证明）后带 `allow_duplicate=true` 重调一次。
    DuplicateObject,
}

/// 发布结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishOutcome {
    /// 这次真的发布了。
    Published,
    /// 正式路径上已经有对象——可能是上次「已发布未提交」留下的，必须核验后再决定。
    AlreadyPresent,
}

impl FileService {
    pub fn new(
        sources: Vec<FileStorageSourceConfig>,
        default_storage_source_id: u32,
        pool: Arc<sqlx::PgPool>,
    ) -> Self {
        let sources_by_id = sources.into_iter().map(|s| (s.id, s)).collect();
        Self {
            sources_by_id,
            proxy_opener: std::sync::OnceLock::new(),
            operators: Arc::new(RwLock::new(HashMap::new())),
            default_storage_source_id,
            file_upload_repo: Arc::new(FileUploadRepository::new(pool)),
            s3_direct: Arc::new(std::sync::RwLock::new(None)),
        }
    }

    /// Bind embedded Logic to the configured owners of its staging volume.
    pub fn configure_proxy_owner(&self, cfg: privchat_internal::file_open::Config) -> Result<()> {
        let opener = privchat_internal::file_open::Opener::start(cfg)
            .map_err(|e| ServerError::Internal(format!("File control configuration: {e}")))?;
        self.proxy_opener.set(opener)
            .map_err(|_| ServerError::Internal("File owner already configured".into()))
    }

    pub fn proxy_owner_available(&self) -> bool {
        self.proxy_opener.get().is_none_or(|owner| owner.available())
    }

    pub fn uses_proxy_owners(&self) -> bool {
        self.proxy_opener.get().is_some()
    }

    pub fn eligible_proxy_owners(&self) -> usize {
        self.proxy_opener.get().map_or(0, |opener| opener.eligible_count())
    }

    pub(crate) async fn create_proxy_session(
        &self,
        root: &std::path::Path,
        input: privchat_file::chunked_upload::NewSession,
    ) -> Result<(privchat_file::chunked_upload::ChunkedSession, String, i64, Option<String>)> {
        use privchat_file::chunked_upload::{ChunkedSession, new_session_ids};
        let Some(owner) = self.proxy_opener.get() else {
            let (session, token, expiry) = ChunkedSession::create(root, input)?;
            return Ok((session, token, expiry, None));
        };
        let trace = crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4);
        let reservation = input.reserved_file_id;
        let (token, expiry, node, upload_url) = owner.create(new_session_ids(), input, trace).await.map_err(|e| {
            tracing::warn!(traceId=%trace.simple(), error=%e, "File session open unavailable");
            ServerError::ServiceUnavailable("File session open unavailable".into())
        })?;
        // Completion still reads the same manifest. Never issue an unusable
        // credential if the two processes were mounted on different volumes.
        let session = ChunkedSession::open(root, &token)
            .map_err(|_| ServerError::ServiceUnavailable("File staging volume mismatch".into()))?;
        if session.manifest().reserved_file_id != reservation
            || session.manifest().expires_at != expiry
            || session.manifest().file_node.as_deref() != Some(node.as_str())
        {
            return Err(ServerError::ServiceUnavailable("File reservation mismatch".into()));
        }
        Ok((session, token, expiry, upload_url))
    }

    pub fn source_count(&self) -> usize {
        self.sources_by_id.len()
    }

    fn resolve_storage_source(&self) -> Result<&FileStorageSourceConfig> {
        self.sources_by_id
            .get(&self.default_storage_source_id)
            .ok_or_else(|| {
                ServerError::Internal(format!(
                    "未找到存储源 id={}，请确保 [file] 中至少配置一个 [[file.storage_sources]] 且 default_storage_source_id 存在",
                    self.default_storage_source_id
                ))
            })
    }

    /// 按 id 查存储源配置（只读）。S3 建行走 manifest 冻结的 id，不走默认值。
    pub(crate) fn source_by_id(&self, id: u32) -> Option<&FileStorageSourceConfig> {
        self.sources_by_id.get(&id)
    }

    /// 初始化：为每个存储源构建 OpenDAL Operator（Fs 或 S3），本地 FS 预创建子目录
    pub async fn init(&self) -> Result<()> {
        if let Some(path) = std::env::var_os("PRIVCHAT_FILE_OPENER") {
            let bytes = std::fs::read(path).map_err(|e| ServerError::Internal(e.to_string()))?;
            let cfg = serde_json::from_slice(&bytes).map_err(|e| ServerError::Internal(e.to_string()))?;
            self.configure_proxy_owner(cfg)?;
        }
        let subdirs = [
            "images/",
            "videos/",
            "audios/",
            "files/",
            "others/",
            "thumbnails/",
        ];
        for src in self.sources_by_id.values() {
            let op = Self::build_operator(src).await?;
            if src.storage_type == "local" {
                for d in &subdirs {
                    op.create_dir(*d).await.map_err(|e| {
                        ServerError::Internal(format!(
                            "创建存储子目录 \"{}\"（存储源 id={}）失败: {}",
                            d.trim_end_matches('/'),
                            src.id,
                            e
                        ))
                    })?;
                }
                // 🔴 **子目录本身的目录项也要落盘。**
                //
                // 发布时 fsync 的是 `images/` 这类目标目录，可它们是在这里创建的，
                // 创建之后从没同步过存储根。掉电时丢的就是这一层目录项——正式路径
                // 整个不存在，而 PG 里的记录已经提交，又变回「记录在、对象不在」。
                fsync_dir(Some(std::path::Path::new(&src.storage_root)))?;
            }
            self.operators.write().await.insert(src.id, op);
        }
        // S3 直传门禁接线（第十六轮评审 P0）：默认存储源显式开启 `direct_upload`
        // 时启动期就构建生产后端与探测（fail-fast：配置缺字段直接拒启动，
        // 不是第一次上传才炸）。判定只看默认源：上传落默认源，直传也必须落默认源。
        if let Some(src) = self.sources_by_id.get(&self.default_storage_source_id) {
            if let Some(mode) = src.direct_upload.as_deref() {
                if mode != crate::service::s3_backend::DIRECT_UPLOAD_S3_MULTIPART_V1 {
                    return Err(ServerError::Internal(format!(
                        "存储源 id={} 的 direct_upload 值非法（{mode}），目前只支持 {}",
                        src.id,
                        crate::service::s3_backend::DIRECT_UPLOAD_S3_MULTIPART_V1
                    )));
                }
                let backend = Arc::new(crate::service::s3_backend::S3DirectBackend::from_source(src)?);
                // 🔴 第二十一轮评审（运营策略）：能力探测降级为启动期诊断告警，不再拒绝启动。
                // 上传过程中失败按单一数据面返回错误码并写日志（不回退内置上传）；
                // 运行时安全语义不变：删除仍走 If-Match 条件、complete 仍带 If-None-Match。
                // 🔴 第二十二轮评审：诊断**异步执行且带总超时**——后端网络不可达时
                // 绝不能阻塞服务启动；接线先落位，诊断在后台只写日志，不影响任何判定。
                let bucket = src.bucket.clone().unwrap_or_default();
                let wiring = S3DirectUploadWiring {
                    source_id: src.id,
                    bucket: bucket.clone(),
                    path_prefix: src
                        .path_prefix
                        .as_deref()
                        .unwrap_or("")
                        .trim()
                        .trim_matches('/')
                        .to_string(),
                    backend: backend.clone(),
                    probe: backend.clone(),
                };
                *self.s3_direct.write().unwrap() = Some(Arc::new(wiring));
                tracing::info!("📦 S3 直传门禁已开启：存储源 id={}", src.id);
                spawn_s3_capability_diagnostics(src.id, bucket, backend);
            }
        }
        Ok(())
    }

    /// S3 直传接线（未开启 `direct_upload` 时为 `None`）：签发 / part-url / 扫描共用。
    pub fn s3_direct(&self) -> Option<Arc<S3DirectUploadWiring>> {
        self.s3_direct.read().unwrap().clone()
    }

    pub(crate) fn default_source_is_s3(&self) -> bool {
        self.sources_by_id
            .get(&self.default_storage_source_id)
            .is_some_and(|source| source.storage_type == "s3")
    }

    pub(crate) async fn probe_default_object_store(&self) -> bool {
        use futures::TryStreamExt as _;

        let Ok(operator) = self.operator_for_source(self.default_storage_source_id).await else {
            return false;
        };
        // A one-entry list exercises actual bucket credentials and the configured prefix.
        // An empty bucket is healthy; a missing bucket or denied listing is not.
        match operator.lister_with("/").limit(1).await {
            Ok(mut entries) => entries.try_next().await.is_ok(),
            Err(_) => false,
        }
    }

    /// 测试钩子：替换接线里的后端/探测为 fake（生产接线的构建逻辑仍走 `init`，
    /// 测试只替换执行体，不改判定路径）。
    pub fn install_s3_direct(&self, wiring: S3DirectUploadWiring) {
        *self.s3_direct.write().unwrap() = Some(Arc::new(wiring));
    }
}

/// 🔴 启动期能力诊断（第二十一轮降级为告警；第二十二轮：异步 + 单项总超时）。
/// 在后台任务里跑两项探测，`init` 不等待它：后端网络不可达时服务照常启动，
/// 诊断结果只写日志，不影响接线与任何判定（单一数据面，判据 34）。
/// 单项探测外加总超时兜底：即使客户端层超时失效，诊断任务也不会无限挂起。
fn spawn_s3_capability_diagnostics(
    source_id: u32,
    bucket: String,
    backend: Arc<crate::service::s3_backend::S3DirectBackend>,
) {
    const BUDGET: Duration = Duration::from_secs(10);
    tokio::spawn(async move {
        match tokio::time::timeout(BUDGET, backend.probe_conditional_delete(&bucket)).await {
            Ok(Ok(true)) => {
                tracing::info!("🔒 存储源 id={} 已证明支持条件删除（If-Match）", source_id);
            }
            Ok(Ok(false)) => {
                tracing::warn!(
                    "⚠️ 存储源 id={} 的后端不支持条件删除（DELETE 的 If-Match 被忽略）：扫描器的「归属核对 + 条件删除」在该后端上退化为无条件删，删除请求会被条件拒收的防护失效。已按运营策略照常接线，上传期失败将返回错误码，建议更换支持条件删除的后端",
                    source_id
                );
            }
            Ok(Err(e)) => {
                tracing::warn!("⚠️ 存储源 id={} 条件删除能力探测未能完成（{e}），照常接线", source_id);
            }
            Err(_) => {
                tracing::warn!(
                    "⚠️ 存储源 id={} 条件删除能力探测超时（>{BUDGET:?}，后端可能不可达），照常接线",
                    source_id
                );
            }
        }
        match tokio::time::timeout(BUDGET, backend.probe_complete_no_clobber(&bucket)).await {
            Ok(Ok(true)) => {
                tracing::info!(
                    "🔒 存储源 id={} 已证明支持 CompleteMPU no-clobber（If-None-Match）",
                    source_id
                );
            }
            Ok(Ok(false)) => {
                // info 而不是 warn：第二十九轮起 `If-None-Match` 已不是不可覆盖性的闸门，
                // 只是纵深防御的一层。真正挡住覆盖的是三件事，且都不依赖后端能力：
                // final_key 由明文摘要推出（内容寻址，不同内容不会落到同一个 key）、
                // s3_complete 第 3 步在任何不可逆操作之前 HEAD final_key（命中已有对象
                // 就转 recover_from_existing_object，根本不会发 Complete）、以及 Complete
                // 之后的整文件回读 + 解密重算明文摘要（唯一的身份权威，挡「声明 A 的身份
                // 上传 B 的密文」）。
                //
                // 残留风险只剩 HEAD 与 Complete 之间那个很窄的 TOCTOU 窗口，而能走到
                // 那里的前提是同一份内容的两次并发首传——两边写的字节本来就一样。
                // 内容不符的那种会被回读校验抓住并按统一删除规则清掉。
                //
                // 旧文案说「可能覆盖已有正式对象，建议更换支持该能力的后端」：那是
                // If-None-Match 还是闸门时写的，现在既高估了风险，也给错了建议——
                // 承重的后端能力是 DELETE 的 If-Match（见上一项探测），不是这一项。
                tracing::info!(
                    "ℹ️ 存储源 id={} 的后端忽略 CompleteMPU 的 If-None-Match。该条件已非不可覆盖性的闸门（内容寻址 key + complete 前 HEAD 预检 + 整文件回读重算摘要），此处仅作能力记录",
                    source_id
                );
            }
            Ok(Err(e)) => {
                tracing::warn!("⚠️ 存储源 id={} complete no-clobber 能力探测未能完成（{e}），照常接线", source_id);
            }
            Err(_) => {
                tracing::warn!(
                    "⚠️ 存储源 id={} complete no-clobber 能力探测超时（>{BUDGET:?}，后端可能不可达），照常接线",
                    source_id
                );
            }
        }
    });
}

impl FileService {
    /// 根据配置构建 OpenDAL Operator（兼容标准 Fs / S3 配置）
    async fn build_operator(src: &FileStorageSourceConfig) -> Result<Operator> {
        if src.storage_type == "local" {
            let root = src.storage_root.trim();
            if root.is_empty() {
                return Err(ServerError::Internal(
                    "local 存储源缺少 storage_root".to_string(),
                ));
            }
            let root_path = std::path::Path::new(root);
            // 目录不存在时自动创建，创建失败则返回明确错误
            if !root_path.exists() {
                create_dir_all_synced(root_path).map_err(|e| {
                    ServerError::Internal(format!("创建文件存储目录失败 \"{}\": {}", root, e))
                })?;
            }
            let abs_root = if root_path.is_absolute() {
                root.to_string()
            } else {
                tokio::fs::canonicalize(root_path)
                    .await
                    .map_err(|e| {
                        ServerError::Internal(format!("无法解析 storage_root \"{}\": {}", root, e))
                    })?
                    .to_string_lossy()
                    .to_string()
            };
            let builder = opendal::services::Fs::default().root(&abs_root);
            let op: Operator = Operator::new(builder)
                .map_err(|e| ServerError::Internal(format!("构建 Fs Operator 失败: {}", e)))?
                .finish();
            return Ok(op);
        }
        if src.storage_type == "s3" {
            let endpoint = src
                .endpoint
                .as_deref()
                .ok_or_else(|| ServerError::Internal("S3 存储源缺少 endpoint".to_string()))?
                .trim();
            let bucket = src
                .bucket
                .as_deref()
                .ok_or_else(|| ServerError::Internal("S3 存储源缺少 bucket".to_string()))?
                .trim();
            let access_key_id = src
                .access_key_id
                .as_deref()
                .ok_or_else(|| ServerError::Internal("S3 存储源缺少 access_key_id".to_string()))?
                .trim();
            let secret_access_key = src
                .secret_access_key
                .as_deref()
                .ok_or_else(|| {
                    ServerError::Internal("S3 存储源缺少 secret_access_key".to_string())
                })?
                .trim();
            if endpoint.is_empty()
                || bucket.is_empty()
                || access_key_id.is_empty()
                || secret_access_key.is_empty()
            {
                return Err(ServerError::Internal(
                    "S3 存储源 endpoint / bucket / access_key_id / secret_access_key 均不能为空"
                        .to_string(),
                ));
            }
            let endpoint_url =
                if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
                    endpoint.to_string()
                } else {
                    format!("https://{}", endpoint)
                };
            // 🔴 寻址方式与 region 必须与 `s3_backend` 同口径。
            //
            // 这里原来写死 `region("auto")` 且从不开虚拟主机寻址，于是签出来的读地址
            // 是 path-style `{endpoint}/{bucket}/{key}`。腾讯 COS 明确禁止 path-style：
            // 实测同一个对象，虚拟主机寻址 200、path-style 403。上传面（s3_backend）
            // 一直是对的，读取面不是——表现为**东西传上去了、收件人永远只看到
            // 「[图片]」占位**，而链路上没有任何一处报错。
            let region = src
                .region
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .unwrap_or("us-east-1");
            let virtual_hosted = match src
                .addressing_style
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                None | Some("path") => false,
                Some("virtual") => true,
                Some(other) => {
                    return Err(ServerError::Internal(format!(
                        "存储源 id={} addressing_style={other} 非法，只支持 path / virtual",
                        src.id
                    )))
                }
            };
            let mut builder = opendal::services::S3::default()
                .bucket(bucket)
                .endpoint(&endpoint_url)
                .region(region)
                .access_key_id(access_key_id)
                .secret_access_key(secret_access_key);
            if virtual_hosted {
                builder = builder.enable_virtual_host_style();
            }
            if let Some(ref prefix) = src.path_prefix {
                let p = prefix.trim().trim_end_matches('/');
                if !p.is_empty() {
                    builder = builder.root(p);
                }
            }
            let op: Operator = Operator::new(builder)
                .map_err(|e| ServerError::Internal(format!("构建 S3 Operator 失败: {}", e)))?
                .finish();
            return Ok(op);
        }
        Err(ServerError::Unsupported(format!(
            "不支持的存储类型: {}",
            src.storage_type
        )))
    }

    /// P0-10 流式上传起点：确定类型/存储源/file_id/路径，打开流式 writer。
    /// 数据不再一次性进内存——调用方循环 `write_chunk` 边收边写，超限即时中止。
    /// `token_max_size` 与按类型的服务端上限取 min 作为硬顶。
    pub async fn begin_streaming_upload(
        &self,
        mime_type: &str,
        filename: &str,
        token_max_size: i64,
        // 崩溃重试时复用的 file_id（会话 `state.json` 里预留的那个）；
        // `None` = 首次，现分配。
        reserved_file_id: Option<u64>,
        // token 里签下的语义类型。🔴 优先于 multipart MIME：
        // 加密上传的 body 是不透明字节，客户端普遍标成 application/octet-stream，
        // 按它推导会把加密后的图片存成普通文件，之后按 image 预检自然对不上。
        // multipart 只负责承载字节，「这是什么」由签名 token 说了算。
        token_file_type: Option<FileType>,
        // 会话身份：临时对象落在这个会话目录下。
        session_uid: u64,
        session_upload_id: &str,
    ) -> Result<StreamingUpload> {
        let file_type = match token_file_type {
            Some(ft) => ft,
            None => self.detect_file_type(mime_type)?,
        };
        let type_limit = Self::max_size_for_type(&file_type) as u64;
        let limit = type_limit.min(token_max_size.max(0) as u64);

        let source = self.resolve_storage_source()?;
        let source_id = source.id;
        let op = self
            .operators
            .read()
            .await
            .get(&source_id)
            .cloned()
            .ok_or_else(|| {
                ServerError::Internal(format!("未找到存储源 id={} 的 Operator", source_id))
            })?;

        // 🔴 崩溃重试要复用**同一个** file_id：会话把它记在 `state.json` 里，
        // 于是「上次其实已经落库了」在提交时表现为主键冲突而不是第二条记录。
        let file_id = match reserved_file_id {
            Some(id) => id,
            None => self.file_upload_repo.next_file_id().await?,
        };
        // 🔴 正式路径要等内容摘要算出来才能定（按内容寻址），而流式上传开始时
        // 字节还没读完。这里先留空，`finish_streaming_upload` 拿到 stored_sha256
        // 后再算——反正字节本来就先写会话临时对象、校验通过才发布。
        let file_path = String::new();

        // 🔴 **字节先写会话临时对象，校验通过后才发布到正式路径。**
        //
        // 早先直接对着正式路径开 writer：崩溃重试会覆盖一个可能已被提交记录引用的
        // 对象，失败时 `abort()` 还会把它删掉。会话临时路径与正式对象在**同一个
        // operator 根**下，所以发布是一次同盘 rename，不多一次拷贝。
        let staging_path = Self::staging_path(session_uid, session_upload_id);
        let writer = op
            .writer(&staging_path)
            .await
            .map_err(|e| ServerError::Internal(format!("打开存储 writer 失败: {}", e)))?;

        Ok(StreamingUpload {
            file_id,
            file_path,
            staging_path,
            source_id,
            file_type,
            op,
            writer: Some(writer),
            hasher: <sha2::Sha256 as sha2::Digest>::new(),
            written: 0,
            limit,
        })
    }

    /// P0-10 流式上传收尾：关闭 writer、定稿 hash、落库返回元数据。
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_streaming_upload(
        &self,
        mut upload: StreamingUpload,
        filename: String,
        mime_type: String,
        uploader_id: u64,
        uploader_ip: Option<String>,
        business_type: String,
        business_id: Option<String>,
        // 🔴 以下四项全部来自 **token 冻结的身份**，不接收客户端在这次请求里的说法。
        //
        // 冻结的意义就在这：客户端在 prepare 与 upload 之间换掉任何一项，秒传判定用的
        // 就是一组参数、落库用的是另一组。
        plaintext_sha256: String,
        plaintext_size: u64,
        format_version: u8,
        encryption_key_id: u8,
        chunk_plain_size: u32,
        // token 里签下的精确**密文**字节数。
        declared_size: Option<i64>,
        // 🔴 校验要解密：没有密钥就证明不了身份，调用方必须 fail-closed 地取到它。
        site_key: &[u8],
    ) -> Result<FileMetadata> {
        let mut writer = upload
            .writer
            .take()
            .ok_or_else(|| ServerError::Internal("上传流已关闭".to_string()))?;
        writer
            .close()
            .await
            .map_err(|e| ServerError::Internal(format!("存储写入收尾失败: {}", e)))?;

        // 落盘字节的 SHA-256，由**服务端**边写边算。
        //
        // 🔴 它是**存储事实**，不是身份：记在对象行上用来核对"桶里那串字节还是不是
        // 当初发布的那串"。去重不看它——同一份明文每次封装都用新的随机 nonce，
        // 密文摘要按定义无法跨用户命中，拿它当判重键等于秒传只对"自己重发自己"生效。
        //
        // 判重键是**明文**摘要，由下面的首传校验解密重算得到（`verify_staged_object`）。
        // 客户端在 prepare 报的那个值只是预检：让调用方自己声明"我这份字节叫什么"，
        // 等于允许他用别人的名字占位。
        let stored_sha256 = hex::encode(sha2::Digest::finalize(upload.hasher));

        if let Some(declared_size) = declared_size {
            if declared_size != upload.written as i64 {
                // 删的是**临时对象**：这一刻正式路径上什么都没有，字节还没发布。
                if let Ok(op) = self.operator_for_source(upload.source_id).await {
                    let _ = op.delete(&upload.staging_path).await;
                }
                return Err(ServerError::Validation(format!(
                    "上传字节数与 prepare 阶段声明的不一致：声明 {declared_size}，实际 {}",
                    upload.written
                )));
            }
        }

        // 🔴 **首传校验：解开重算明文摘要。**
        //
        // 密文摘要（上面那个 `stored_sha256`）只能证明字节没在传输中坏掉，证明不了
        // "这串字节就是你声明的那份内容"——客户端每次封装用新的随机 nonce，密文摘要
        // 不由内容唯一决定。不解密重算的话，任何登录用户都能用「文件 A 的摘要 +
        // 文件 B 的密文」污染秒传映射。见 ATTACHMENT_ENCRYPTION_SPEC §3 第 5 步。
        //
        // 校验的是 **staging**：发布必须发生在校验之后，没验过的字节不能先出现在
        // 别人可以引用的位置上。
        let fields = RecordFields {
            filename,
            mime_type,
            uploader_id,
            uploader_ip,
            business_type,
            business_id,
            plaintext_sha256,
            plaintext_size,
            format_version,
            encryption_key_id,
            chunk_plain_size,
            // token 冻结的密文长度；没签就按冻结的明文大小 + 块几何算——两者本来
            // 一一对应，`verify_attachment` 还会再交叉核一次。
            sealed_size: match declared_size {
                Some(d) if d >= 0 => d as u64,
                _ => privchat_protocol::attachment_crypto::sealed_len(
                    plaintext_size,
                    chunk_plain_size,
                )
                .map_err(|e| {
                    ServerError::Internal(format!("冻结身份的密文长度算不出来: {e}"))
                })?,
            },
        };

        let verified = match verify_staged_object(
            &upload.op,
            &upload.staging_path,
            &fields.frozen(),
            site_key,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                // 删的是**临时对象**：正式路径从头到尾没被碰过。整包路径崩了客户端
                // 本来就要重发整个 body，留着这份半成品没有意义。
                if let Ok(op) = self.operator_for_source(upload.source_id).await {
                    let _ = op.delete(&upload.staging_path).await;
                }
                return Err(e);
            }
        };
        // 🔴 落库用**回读算出来的**密文摘要：它和真正会被发布的那串字节同源。
        debug_assert_eq!(verified.sealed_sha256, stored_sha256);
        let stored_sha256 = verified.sealed_sha256;

        // 正式路径按内容摘要算——开始上传时还不知道字节内容，只能等到这里。
        let final_path =
            self.generate_file_path(&stored_sha256, &upload.file_type, &fields.filename);

        self.publish_and_record(
            StagedObject {
                file_id: upload.file_id,
                file_path: final_path,
                staging_path: upload.staging_path.clone(),
                source_id: upload.source_id,
                file_type: upload.file_type.clone(),
                written: upload.written,
                stored_sha256,
            },
            fields,
        )
        .await
    }

    /// 分片上传收尾（RESUMABLE_UPLOAD_SPEC §3.3 第 5 步）：拼接文件已由
    /// `ChunkedSession::assemble` 流式核验过大小与摘要，这里只负责把它交给与整包
    /// **同一条**发布 / 秒传去重 / 建行路径，用 `reserved_file_id` 建行。
    ///
    /// `session_dir` 是会话目录的绝对路径；发布走的是**相对存储根**的 staging 路径，
    /// 所以这里把它换算成 `tmp/uploads/chunked/{upload_id}/body.complete.tmp`。
    pub(crate) async fn commit_chunked_upload(
        &self,
        session: &crate::service::chunked_upload::ChunkedSession,
        written: u64,
        stored_sha256: String,
        fields: RecordFields,
        // 🔴 与整包同理：拼接核过的是**密文**摘要，证明不了身份，必须解密重算。
        site_key: &[u8],
    ) -> Result<FileMetadata> {
        let m = session.manifest();
        let file_type = FileType::from_str(&m.file_type).unwrap_or(FileType::File);
        let source = self.resolve_storage_source()?;
        let source_id = source.id;
        let staging_path = format!(
            "tmp/uploads/chunked/{}/{}",
            session.upload_id(),
            session
                .assembled_path()
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("body.complete.tmp")
        );

        // 🔴 校验在发布之前，对象仍在 staging。
        //
        // `assemble` 只核过区间齐全与**密文**摘要——那两项都不回答"这串字节是不是
        // token 声明的那份内容"。proxy 路径漏掉这一步，它就是和整包等价的绕过入口。
        //
        // 失败不删 staging：分片会话是可重试的（客户端不必重传整份），拼接结果留给
        // 会话自己的 abort / 过期扫描收拾。
        let op = self.operator_for_source(source_id).await?;
        let verified = verify_staged_object(&op, &staging_path, &fields.frozen(), site_key).await?;
        debug_assert_eq!(verified.sealed_sha256, stored_sha256);
        let stored_sha256 = verified.sealed_sha256;

        let file_path = self.generate_file_path(&stored_sha256, &file_type, &fields.filename);

        session.begin_publication().await?;
        self.publish_and_record(
            StagedObject {
                file_id: m.reserved_file_id,
                file_path,
                staging_path,
                source_id,
                file_type,
                written,
                stored_sha256,
            },
            fields,
        )
        .await
    }

    /// S3 直传的建行（RESUMABLE §8.5 第 7 步）：对象已由 MPU 发布在正式路径
    /// （manifest 的 `final_key`）上，这里只做与整包**同一条**收敛 + 建行，
    /// 不再发布。收敛/主键幂等与 [`Self::publish_and_record`] 完全同源。
    ///
    /// 🔴 秒传命中（同摘要已存在）时本次刚发布的 `final_key` 对象是冗余的：
    /// 返回 [`S3RecordOutcome::DuplicateObject`] 让调用方删除它（归属由
    /// CreateMultipartUpload 的 metadata 证明，§8.5 统一删除规则），然后带
    /// `allow_duplicate=true` 重调一次用既有路径建行——最多两次，无环。
    pub(crate) async fn record_s3_published(
        &self,
        session: &crate::service::chunked_upload::ChunkedSession,
        stored_sha256: String,
        fields: RecordFields,
        allow_duplicate: bool,
    ) -> Result<S3RecordOutcome> {
        let m = session.manifest();
        let final_key = m.final_key.clone().ok_or_else(|| {
            ServerError::Internal("S3 会话缺少 final_key".to_string())
        })?;
        let file_type = FileType::from_str(&m.file_type).unwrap_or(FileType::File);
        // 🔴 存储源按 manifest 冻结值（第十五轮评审 P0）：会话可存活 24 小时，期间
        // 重启/切换 default_storage_source_id 不得改变这份上传指向的后端；并校验
        // 冻结源的 bucket 与 manifest 一致，防止配置漂移后 PG 指向错误存储源。
        let source_id = m.storage_source_id.ok_or_else(|| {
            ServerError::Internal("S3 会话缺少 storage_source_id（建会话时必须冻结）".to_string())
        })?;
        let source = self.source_by_id(source_id).ok_or_else(|| {
            ServerError::Internal(format!("manifest 冻结的存储源 id={source_id} 不存在"))
        })?;
        let manifest_bucket = m.bucket.as_deref().ok_or_else(|| {
            ServerError::Internal("S3 会话缺少 bucket".to_string())
        })?;
        if source.bucket.as_deref() != Some(manifest_bucket) {
            return Err(ServerError::Internal(format!(
                "manifest 冻结的存储源 id={source_id} 的 bucket（{:?}）与 manifest bucket（{manifest_bucket}）不符，拒绝建行",
                source.bucket
            )));
        }
        let source_id = source.id;

        let mut tx = self
            .file_upload_repo
            .pool()
            .begin()
            .await
            .map_err(|e| ServerError::Database(format!("开启上传收敛事务失败: {e}")))?;
        let placement = converge_upload(
            &mut tx,
            &UploadPlacement {
                plaintext_sha256: fields.plaintext_sha256.clone(),
                plaintext_size: fields.plaintext_size,
                sealed_sha256: stored_sha256.clone(),
                sealed_size: m.total_size,
                my_path: final_key.clone(),
                my_source_id: source_id as i32,
                format_version: fields.format_version,
                encryption_key_id: fields.encryption_key_id,
            },
        )
        .await?;
        if placement.duplicate && !allow_duplicate {
            // 对象还没建行引用，此刻删它是安全的；建行留到删除后的第二次调用。
            return Ok(S3RecordOutcome::DuplicateObject);
        }

        let metadata = FileMetadata {
            file_id: m.reserved_file_id,
            original_filename: fields.filename.clone(),
            original_size: None,
            file_type: file_type.clone(),
            mime_type: fields.mime_type.clone(),
            uploader_id: fields.uploader_id,
            uploader_ip: fields.uploader_ip.clone(),
            uploaded_at: chrono::Utc::now().timestamp_millis() as u64,
            width: None,
            height: None,
            business_type: Some(fields.business_type.clone()),
            business_id: fields.business_id.clone(),
            object: AttachmentObject {
                object_id: placement.object_id,
                plaintext_sha256: fields.plaintext_sha256.clone(),
                plaintext_size: fields.plaintext_size,
                sealed_sha256: stored_sha256,
                sealed_size: m.total_size,
                file_path: placement.file_path.clone(),
                storage_source_id: placement.storage_source_id as u32,
                // 命中去重时跟已有对象走，否则用本次声明的。
                format_version: placement.format_version,
                encryption_key_id: placement.encryption_key_id,
            },
        };
        // 幂等同 publish_and_record：预留 id 主键冲突 → 回读既有行核身份。
        let inserted = self.insert_within(&mut tx, &metadata).await?;
        let metadata = if inserted {
            metadata
        } else {
            // 🔴 在**同一个事务**里回读：冲突意味着那一行正被某个事务写着，
            // 从池外另开连接读到的是另一个快照，可能读不到（于是报出
            // "主键冲突却读不到"这种自相矛盾的错），也可能读到它提交前的样子。
            let existing = crate::repository::FileUploadRepository::get_by_file_id_within(
                &mut tx,
                metadata.file_id,
            )
            .await?
            .ok_or_else(|| {
                ServerError::Internal(format!("主键冲突却读不到 {}", metadata.file_id))
            })?;
            // 身份核对看**对象**：摘要和大小已经不在引用行上了。
            let same_identity = existing.uploader_id == metadata.uploader_id
                && existing.object.object_id == metadata.object.object_id
                && existing.file_type.as_str() == metadata.file_type.as_str();
            if !same_identity {
                return Err(ServerError::Internal(format!(
                    "file_id={} 已被另一份内容占用（uploader/摘要/大小/类型不符）",
                    metadata.file_id
                )));
            }
            tracing::info!("♻️ file_id={} 上次已落库且身份一致，回读既有记录", metadata.file_id);
            existing
        };
        tx.commit()
            .await
            .map_err(|e| ServerError::Database(format!("提交上传收敛事务失败: {e}")))?;
        // 窗口：PG 已提交、墓碑还没写（与整包/分片同一故障注入点）。
        crash_point("after_commit_before_tombstone");
        Ok(S3RecordOutcome::Recorded(metadata))
    }

    /// 已落盘并校验通过的一份字节 → 收敛、发布、落库。
    ///
    /// 🔴 整包与分片**共用这一条**。发布的 no-clobber、「已发布未提交」的恢复窗口、
    /// 主键幂等都在这里，分片路径不再另写一份——两份实现迟早会在某一次修复里分家，
    /// 而分家的那一半就是下一次数据事故。
    pub(crate) async fn publish_and_record(
        &self,
        staged: StagedObject,
        fields: RecordFields,
    ) -> Result<FileMetadata> {
        let StagedObject {
            file_id,
            file_path: my_path,
            staging_path,
            source_id: my_source_id,
            file_type,
            written,
            stored_sha256,
        } = staged;
        let RecordFields {
            filename,
            mime_type,
            uploader_id,
            uploader_ip,
            business_type,
            business_id,
            plaintext_sha256,
            plaintext_size,
            format_version,
            encryption_key_id,
            // 冻结的分块几何与密文长度只服务于校验（已在调用方发生），不进文件行。
            chunk_plain_size: _,
            sealed_size: _,
        } = fields;

        // 窗口一：字节收完并校验通过，但还没发布。
        crash_point("after_verify_before_publish");

        // 并发首传收敛（见 `converge_upload`）。
        let mut tx = self
            .file_upload_repo
            .pool()
            .begin()
            .await
            .map_err(|e| ServerError::Database(format!("开启上传收敛事务失败: {e}")))?;
        let placement = converge_upload(
            &mut tx,
            &UploadPlacement {
                plaintext_sha256: plaintext_sha256.clone(),
                plaintext_size,
                sealed_sha256: stored_sha256.clone(),
                sealed_size: written,
                my_path: my_path.clone(),
                my_source_id: my_source_id as i32,
                format_version,
                encryption_key_id,
            },
        )
        .await?;
        let (file_path, source_id, duplicate) = (
            placement.file_path.clone(),
            placement.storage_source_id,
            placement.duplicate,
        );

        // ---- 校验通过 → 发布 ----
        //
        // 📌 **这里没有持久化的状态机**，`UploadStatus` 只有 `WholeReceiving` 和
        // `Completed`。整包路径不需要更细的状态：请求是一次性的 HTTP POST，崩溃之后
        // 客户端**必然**要重发整个 body（它没有别的办法把字节再交给服务端一次）。
        // 「已发布未提交」的恢复因此省掉的是**重复发布与重复插入**，不是重传——
        // 断点续传是分片路径的事，别把那条承诺挂到这里。
        //
        // 🔴 **发布排在落库之前**：允许「对象在、记录不在」（孤儿由清理任务回收），
        // 绝不允许「记录在、对象不在」（`file_id` 永久指向空）。
        //
        // 去重命中时**根本不发布**：字节已经有人存着了，这次的临时对象直接删掉。
        if duplicate {
            if let Ok(op) = self.operator_for_source(my_source_id).await {
                let _ = op.delete(&staging_path).await;
            }
            tracing::info!("⚡ 内容已存在，复用 path={file_path}，不发布新对象");
        } else {
            match self
                .publish_staged(my_source_id, &staging_path, &my_path)
                .await?
            {
                PublishOutcome::Published => {}
                // 🔴 **恢复窗口**：上一次「已发布、PG 未提交」就崩了。同盘发布之后
                // 临时对象已经不在，正式路径上却有东西。
                //
                // 流式核验大小与摘要：一致就直接继续落库（不重复发布、不覆盖）；
                // 不一致说明这个路径上是**别的内容**，报冲突——覆盖它就是拿新字节
                // 顶掉可能正被引用的文件。
                PublishOutcome::AlreadyPresent => {
                    let same = self
                        .verify_published(
                            my_source_id,
                            &my_path,
                            written,
                            &stored_sha256,
                        )
                        .await?;
                    if !same {
                        return Err(ServerError::Internal(format!(
                            "正式路径 {} 上已有**不同内容**的对象，拒绝覆盖",
                            my_path
                        )));
                    }
                    // 一致：上次发布过了。把这次的临时对象清掉即可。
                    if let Ok(op) = self.operator_for_source(my_source_id).await {
                        let _ = op.delete(&staging_path).await;
                    }
                    tracing::info!(
                        "♻️ 正式路径已存在且内容一致（上次已发布未提交），直接继续落库"
                    );
                }
            }
        }

        // 窗口二：对象已经在正式路径上了，事务还没提交。
        crash_point("after_publish_before_commit");

        let metadata = FileMetadata {
            file_id,
            original_filename: filename,
            original_size: None,
            file_type: file_type.clone(),
            mime_type,
            uploader_id,
            uploader_ip,
            uploaded_at: chrono::Utc::now().timestamp_millis() as u64,
            width: None,
            height: None,
            business_type: Some(business_type),
            business_id,
            object: AttachmentObject {
                object_id: placement.object_id,
                plaintext_sha256: plaintext_sha256.clone(),
                plaintext_size,
                sealed_sha256: stored_sha256.clone(),
                sealed_size: written,
                file_path: file_path.clone(),
                storage_source_id: source_id as u32,
                // 命中去重时跟已有对象走，否则用本次声明的。
                format_version: placement.format_version,
                encryption_key_id: placement.encryption_key_id,
            },
        };
        // 🔴 幂等完全靠**已有的主键**。`file_id` 在收 body 之前就分配好并记进会话
        // （`state.json` 的 `reserved_file_id`），重试复用同一个 id；于是「上一次其实
        // 已经落库了」在这里表现为主键冲突 → 0 行 → 回读那一行返回。
        //
        // 📌 **不为此在正式文件表上加任何列**：上传中间态是可丢弃的临时数据，
        // 不进业务库。（本批曾加过 `upload_completion_key` 列 + 索引，属过度设计，已撤销。）
        let inserted = self.insert_within(&mut tx, &metadata).await?;
        let metadata = if inserted {
            metadata
        } else {
            // 🔴 主键冲突**只有在既有记录与本次身份一致时**才算「上次已落库」的幂等成功。
            // 不核对就直接返回，等于把另一条文件记录交给当前调用者。
            // 🔴 在**同一个事务**里回读：冲突意味着那一行正被某个事务写着，
            // 从池外另开连接读到的是另一个快照，可能读不到（于是报出
            // "主键冲突却读不到"这种自相矛盾的错），也可能读到它提交前的样子。
            let existing = crate::repository::FileUploadRepository::get_by_file_id_within(
                &mut tx,
                metadata.file_id,
            )
            .await?
            .ok_or_else(|| {
                ServerError::Internal(format!("主键冲突却读不到 {}", metadata.file_id))
            })?;
            // 身份核对看**对象**：摘要和大小已经不在引用行上了。
            let same_identity = existing.uploader_id == metadata.uploader_id
                && existing.object.object_id == metadata.object.object_id
                && existing.file_type.as_str() == metadata.file_type.as_str();
            if !same_identity {
                return Err(ServerError::Internal(format!(
                    "file_id={} 已被另一份内容占用（uploader/摘要/大小/类型不符）",
                    metadata.file_id
                )));
            }
            tracing::info!("♻️ file_id={} 上次已落库且身份一致，回读既有记录", metadata.file_id);
            existing
        };
        tx.commit()
            .await
            .map_err(|e| ServerError::Database(format!("提交上传收敛事务失败: {e}")))?;

        Ok(metadata)
    }

    /// 按存储源取 Operator。
    async fn operator_for_source(&self, source_id: u32) -> Result<Operator> {
        self.operators
            .read()
            .await
            .get(&source_id)
            .cloned()
            .ok_or_else(|| ServerError::Internal(format!("未找到存储源 id={source_id} 的 Operator")))
    }

    /// 在给定事务里插入上传记录。收敛判定与插入必须同事务，否则锁白加。
    async fn insert_within(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        meta: &FileMetadata,
    ) -> Result<bool> {
        let done = sqlx::query(
            r#"
            INSERT INTO privchat_file_uploads (
                file_id, original_filename, file_type, mime_type,
                object_id, uploader_id, uploader_ip, uploaded_at,
                width, height, business_type, business_id
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            ON CONFLICT (file_id) DO NOTHING
            "#,
        )
        .bind(meta.file_id as i64)
        .bind(&meta.original_filename)
        .bind(meta.file_type.as_str())
        .bind(&meta.mime_type)
        .bind(meta.object.object_id as i64)
        .bind(meta.uploader_id as i64)
        .bind(&meta.uploader_ip)
        .bind(meta.uploaded_at as i64)
        .bind(meta.width.map(|v| v as i32))
        .bind(meta.height.map(|v| v as i32))
        .bind(&meta.business_type)
        .bind(&meta.business_id)
        .execute(&mut **tx)
        .await
        .map_err(|e| ServerError::Database(format!("插入上传记录失败: {e}")))?;
        // 0 行 = 这个 file_id 上次已落库（崩溃重试复用了预留 id），回读而不是当新插入。
        Ok(done.rows_affected() > 0)
    }

    /// 秒传预检：这份**明文**在不在。
    ///
    /// 🔴 判重键是明文摘要，不是密文摘要——每块都有独立的随机 nonce，同一份明文由
    /// 不同人封装会产出不同密文，按密文判重等于秒传只对"自己重发自己"生效。
    pub async fn find_object_by_plaintext_sha256(
        &self,
        plaintext_sha256: &str,
    ) -> Result<Option<crate::model::file_upload::AttachmentObject>> {
        self.file_upload_repo
            .find_object_by_plaintext_sha256(plaintext_sha256)
            .await
    }

    /// 秒传取用：让当前用户多持有一条指向既有物理对象的引用，物理字节不动。
    ///
    /// 🔴 逻辑元数据来自**当前**这次 claim，不从源记录复制——复制会把第一个上传者的
    /// 文件名泄露给按摘要秒传的陌生人。
    pub async fn create_reference(
        &self,
        object_id: u64,
        uploader_id: u64,
        meta: &crate::repository::file_upload_repo::ReferenceMetadata<'_>,
        claim_key_hash: Option<&str>,
    ) -> Result<u64> {
        self.file_upload_repo
            .create_reference(object_id, uploader_id, meta, claim_key_hash)
            .await
    }

    /// 这个幂等键之前是不是已经成功取用过。
    pub async fn find_claimed(&self, uploader_id: u64, claim_key_hash: &str) -> Result<Option<u64>> {
        self.file_upload_repo
            .find_claimed(uploader_id, claim_key_hash)
            .await
    }

    /// 预分配一个 `file_id`（在接收字节之前）。
    pub async fn reserve_file_id(&self) -> Result<u64> {
        self.file_upload_repo.next_file_id().await
    }

        /// 上传会话临时目录的根（`tmp/uploads/`）。
    ///
    /// 挂在**默认本地存储源**的 root 之下：与最终对象同一个文件系统时，
    /// complete 的发布就是一次 rename（RESUMABLE_UPLOAD_SPEC §9.2）。
    /// 跨文件系统时走复制降级，那条路径在分片批次里落地。
    pub fn upload_session_root(&self) -> Result<std::path::PathBuf> {
        let src = self
            .sources_by_id
            .get(&self.default_storage_source_id)
            .ok_or_else(|| ServerError::Internal("找不到默认存储源".to_string()))?;
        if src.storage_type != "local" {
            // 对象存储后端的临时目录仍落本机磁盘（会话是节点本地的）。
            return Ok(std::path::PathBuf::from("./storage/tmp/uploads"));
        }
        Ok(std::path::Path::new(&src.storage_root).join("tmp/uploads"))
    }

    pub async fn get_file_metadata(&self, file_id: u64) -> Result<Option<FileMetadata>> {
        self.file_upload_repo.get_by_file_id(file_id).await
    }

    pub async fn update_business(
        &self,
        file_id: u64,
        business_type: &str,
        business_id: &str,
    ) -> Result<bool> {
        self.file_upload_repo
            .update_business(file_id, business_type, business_id)
            .await
    }

    pub async fn list_file_ids_by_business(
        &self,
        business_type: &str,
        business_id: &str,
    ) -> Result<Vec<u64>> {
        self.file_upload_repo
            .list_file_ids_by_business(business_type, business_id)
            .await
    }

    pub async fn verify_file_ownership(&self, file_id: u64, user_id: u64) -> Result<bool> {
        Ok(self
            .file_upload_repo
            .get_by_file_id(file_id)
            .await?
            .map(|m| m.uploader_id == user_id)
            .unwrap_or(false))
    }

    /// 直接物理删除文件——**已停用**（MEDIA_REFERENCE_AND_FORWARD_SPEC §8.2）。
    ///
    /// 共享引用模型下「我上传的文件我能删」不成立：一个文件可能同时被原消息和
    /// 若干转发副本引用，删掉物理对象会让那些副本一起变成打不开的图。
    ///
    /// 「先数引用再删」也不够——两步之间可以插入一条新引用（转发只要一个事务），
    /// 删除照样发生。要做对必须是 GC 状态机：`status=gc_pending` + 宽限期 +
    /// 到点复查引用，全程可被新引用取消。
    ///
    /// 🔴 **函数体只剩一个拒绝，删除逻辑整段删掉了。**
    ///
    /// 在这之前，文档写着"已停用、直接拒绝"，函数却老老实实地删引用行、删对象行、
    /// 删物理文件——一整套**能跑**的半成品删除，只差一个调用方。注释拦不住调用方：
    /// 下一个人看见 `delete_file` 存在、签名合适，接上就是了，而它缺的宽限期和
    /// 引用复查一个都没有。
    ///
    /// 拆引信的正确做法是让它拒绝，不是让它正确。GC 状态机落地时在这里重写。
    pub async fn delete_file(&self, _file_id: u64, _user_id: u64) -> Result<()> {
        Err(ServerError::Unsupported(
            "直接删除附件已停用：共享引用模型下需要 GC 状态机（宽限期 + 到点复查引用），\
             在它落地之前不提供任何删除入口"
                .to_string(),
        ))
    }

    fn detect_file_type(&self, mime_type: &str) -> Result<FileType> {
        // 注：这里只按 MIME 服务端兜底分类。Voice 消息的分类由 SDK 明确传入 "voice"，
        // 不靠 MIME 推导——否则任何 audio/* 的普通文件会被误分到 Voice。
        if mime_type.starts_with("image/") {
            Ok(FileType::Image)
        } else if mime_type.starts_with("video/") {
            Ok(FileType::Video)
        } else {
            Ok(FileType::File)
        }
    }

    /// 按文件类型的服务端大小硬顶（流式路径在 write_chunk 中即时校验）。
    ///
    /// 与签发 token 时用的是同一个函数（[`FileType::max_size_bytes`]）——两处一旦分家，
    /// 松的那个会放进来一批注定失败的上传。
    fn max_size_for_type(file_type: &FileType) -> usize {
        file_type.max_size_bytes() as usize
    }

    /// 会话临时对象在 operator 里的相对路径。
    ///
    /// 与 [`Self::upload_session_root`] 指的是同一个目录，只是这里用 operator 相对路径
    /// 表达——发布因此是同一文件系统内的 rename，不需要复制。
    fn staging_path(uid: u64, upload_id: &str) -> String {
        format!("tmp/uploads/{uid}/{upload_id}/body.part")
    }

    /// 把校验通过的临时对象发布到正式路径（薄委托，语义见 [`publish_object`]）。
    async fn publish_staged(
        &self,
        source_id: u32,
        staging: &str,
        final_path: &str,
    ) -> Result<PublishOutcome> {
        let op = self.operator_for_source(source_id).await?;
        publish_object(&op, self.local_root_of(source_id).as_deref(), staging, final_path).await
    }

    /// 本地存储源的根目录；非 local 返回 `None`。
    fn local_root_of(&self, source_id: u32) -> Option<String> {
        self.sources_by_id
            .get(&source_id)
            .filter(|s| s.storage_type == "local")
            .map(|s| s.storage_root.clone())
    }

    /// 核验正式路径上的对象是不是这次要发布的东西（薄委托，见 [`verify_object`]）。
    async fn verify_published(
        &self,
        source_id: u32,
        final_path: &str,
        expect_size: u64,
        expect_sha256: &str,
    ) -> Result<bool> {
        let op = self.operator_for_source(source_id).await?;
        verify_object(&op, final_path, expect_size, expect_sha256).await
    }

    /// 对象存储里的正式路径：`<类型>/<hash 前 2>/<hash 3-4>/<hash>.<ext>`。
    ///
    /// 🔴 用内容摘要而不是 file_id 命名。此前是 `images/<file_id>.<ext>`，file_id
    /// 连续递增、桶又是公共读，任何人顺着数下去就能把全部附件拉走——服务端下发的
    /// URL 签不签名都拦不住，因为攻击者根本不需要那条 URL。摘要猜不出来。
    ///
    /// 两级前缀分片是对象存储的常规做法：同一前缀下键太多会成为热点分区。
    ///
    /// ⚠️ 这里的 hash 是**密文**摘要，而每次上传用随机 CEK/nonce，所以同一份明文
    /// 由不同人发会得到不同路径、各存一份。想真正只存一份得按明文寻址，那要改成
    /// 收敛加密——代价是任何人猜中明文就能验证"系统里有没有这份文件"，对私密通信
    /// 不划算。跨用户去重不在本次范围内（2026-08-31 拍板）。
    /// 测试入口：`generate_file_path` 不读 `self` 的任何字段。
    #[cfg(test)]
    pub(crate) fn path_for_test(
        content_sha256: &str,
        file_type: &FileType,
        filename: &str,
    ) -> String {
        let extension = filename.split('.').last().unwrap_or("bin");
        let subdir = match file_type {
            FileType::Image => "images",
            FileType::Video => "videos",
            FileType::Voice => "voices",
            FileType::File => "files",
            FileType::Other => "others",
        };
        let hash = content_sha256.to_ascii_lowercase();
        if hash.len() < 4 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return format!("{}/{}.{}", subdir, hash, extension);
        }
        format!("{}/{}/{}/{}.{}", subdir, &hash[0..2], &hash[2..4], hash, extension)
    }

    pub(crate) fn generate_file_path(
        &self,
        content_sha256: &str,
        file_type: &FileType,
        filename: &str,
    ) -> String {
        let extension = filename.split('.').last().unwrap_or("bin");
        let subdir = match file_type {
            FileType::Image => "images",
            FileType::Video => "videos",
            FileType::Voice => "voices",
            FileType::File => "files",
            FileType::Other => "others",
        };
        let hash = content_sha256.to_ascii_lowercase();
        // 摘要不合法就退回按类型平铺：宁可少一层分片，也不要拼出 `images//.jpg`
        // 这种路径——那会让不同文件互相覆盖。
        if hash.len() < 4 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            tracing::warn!("内容摘要不合法，正式路径退回不分片形态");
            return format!("{}/{}.{}", subdir, hash, extension);
        }
        format!("{}/{}/{}/{}.{}", subdir, &hash[0..2], &hash[2..4], hash, extension)
    }

    pub async fn get_file_url(&self, file_id: u64, _user_id: u64) -> Result<FileUrlResponse> {
        let metadata = self
            .get_file_metadata(file_id)
            .await?
            .ok_or_else(|| ServerError::NotFound("文件不存在".to_string()))?;
        // 对象存储的地址要短期签名，不能给一个长期可用的直链。
        //
        // 🔴 调用方（`rpc/file/get_url`）已经做了授权，无权的拿不到这里的 CEK；
        // 但那只挡住了 RPC 这条路。对象路径是 `images/<file_id>.<ext>` 这种连续值，
        // 桶又是公共读，任何人都能绕开 RPC 顺序枚举、把全部附件密文拉走。
        // 泄的是密文不是明文，可元数据（大小、类型、上传时序）是明的，
        // 密文语料也能留着等将来密钥或算法出问题时再解。
        let (file_url, expires_at) = self
            .presigned_read_url(&metadata.file_path(), metadata.storage_source_id())
            .await?;

        Ok(FileUrlResponse {
            file_url,
            thumbnail_url: None,
            expires_at,
            // 🔴 给用户看的是**明文**大小。密文比它大（每块多一个 nonce 和一个 tag），
            // 拿密文大小去显示，用户会看到一个和原始文件对不上的数字；
            // 拿它判断"下载完了没"更糟。
            file_size: metadata.display_size(),
            storage_source_id: metadata.storage_source_id(),
            mime_type: metadata.mime_type,
        })
    }

    /// 读取文件内容（用于下载；统一走 OpenDAL read）
    pub async fn read_file(&self, file_id: u64) -> Result<Vec<u8>> {
        let metadata = self
            .get_file_metadata(file_id)
            .await?
            .ok_or_else(|| ServerError::NotFound("文件不存在".to_string()))?;
        let op = self
            .operators
            .read()
            .await
            .get(&metadata.storage_source_id())
            .cloned()
            .ok_or_else(|| {
                ServerError::Internal(format!("未找到存储源 id={}", metadata.storage_source_id()))
            })?;

        let buf = op
            .read(&metadata.file_path())
            .await
            .map_err(|e| ServerError::Internal(format!("存储读取失败: {}", e)))?;
        Ok(buf.to_vec())
    }

    /// 对象存储的短期签名读地址。
    ///
    /// 本地文件源没有签名概念（由我们自己的 HTTP 服务出，走同一套鉴权），
    /// 保持原来的直链。S3/COS 源签一条短期 URL：过期后直链自然失效，
    /// 顺序枚举也就拿不到东西。
    ///
    /// 🔴 **对象存储签名失败就报错，不回落到未签名直链。**
    ///
    /// 原来失败时会发一条未签名地址并打 warn。那在两种桶上都是错的：私有桶下它注定
    /// 403——客户端拿到一个"成功"的响应，然后下载失败，故障点离成因很远（8-31 生产
    /// 那次就是这个形态）；公共读桶下它绕开了访问限制，把本该短期有效的地址变成长期
    /// 直链，可枚举窗口重新打开。
    ///
    /// 两种情况下"发一个用不了或不该发的地址"都比"明确失败"更糟：前者是静默的。
    ///
    /// 本地文件源没有签名概念（由我们自己的 HTTP 服务出，走同一套鉴权），保持直链。
    async fn presigned_read_url(
        &self,
        file_path: &str,
        storage_source_id: u32,
    ) -> Result<(String, i64)> {
        let is_object_store = self
            .sources_by_id
            .get(&storage_source_id)
            .map(|s| s.storage_type != "local")
            .unwrap_or(false);
        if !is_object_store {
            return Ok((
                self.build_access_url(file_path, storage_source_id),
                Utc::now().timestamp() + SIGNED_URL_TTL.as_secs() as i64,
            ));
        }

        let op = self.operator_for_source(storage_source_id).await.map_err(|e| {
            tracing::error!("对象存储签名不可用 source_id={storage_source_id}: {e}");
            ServerError::ServiceUnavailable(
                "暂时无法生成下载地址，请稍后重试".to_string(),
            )
        })?;
        // 🔴 库里存的是**完整对象 key**（S3 直传那条路径由 `object_key()` 把
        // path_prefix 拼了进去），而 operator 的 `root` 已经是同一个前缀——原样交给
        // presign 会得到 `prefix/prefix/...`，签出来的地址指向一个不存在的 key。
        // 交给 operator 的必须是**相对 root 的路径**。
        let relative = self.storage_relative_path(file_path, storage_source_id);
        match op.presign_read(&relative, SIGNED_URL_TTL).await {
            Ok(signed) => Ok((
                signed.uri().to_string(),
                Utc::now().timestamp() + SIGNED_URL_TTL.as_secs() as i64,
            )),
            Err(e) => {
                // 地址本身不进日志（含签名串），只记来源。
                tracing::error!("签名读地址失败 source_id={storage_source_id}: {e}");
                Err(ServerError::ServiceUnavailable(
                    "暂时无法生成下载地址，请稍后重试".to_string(),
                ))
            }
        }
    }

    /// 把库里存的对象 key 换算成**相对 operator root** 的路径。
    ///
    /// 两条上传路径存进库的形状不一致：S3 直传经 `object_key()` 把 `path_prefix`
    /// 拼进了 key，代理路径存的是不带前缀的 `generate_file_path()`。读取侧只能兼容
    /// 两种，否则总有一半对象取不到。
    fn storage_relative_path(&self, file_path: &str, storage_source_id: u32) -> String {
        strip_storage_prefix(self.path_prefix_of(storage_source_id), file_path)
    }

    fn path_prefix_of(&self, storage_source_id: u32) -> Option<&str> {
        self.sources_by_id
            .get(&storage_source_id)
            .and_then(|s| s.path_prefix.as_deref())
            .map(str::trim)
            .map(|p| p.trim_matches('/'))
            .filter(|p| !p.is_empty())
    }

    /// 把库里存的 key 补成**桶内完整路径**（含 path_prefix）。
    ///
    /// 与 [`Self::storage_relative_path`] 互为反向：那个是给 operator 用的（root 已经
    /// 是前缀，要去掉），这个是给拼绝对 URL 用的（base_url 指向桶根，要带上）。
    ///
    /// 两条上传路径存进库的形状不一致——S3 直传把前缀拼进了 key，代理路径没有——所以
    /// 两边都得判一次。少了这一步，配上 path_prefix 之后老行拼出来的地址会指向搬走
    /// 之前的位置：对象还在，地址却 404，而且上传、发送、入库全程不报错。
    fn storage_absolute_path(&self, file_path: &str, storage_source_id: u32) -> String {
        apply_storage_prefix(self.path_prefix_of(storage_source_id), file_path)
    }

    pub fn build_access_url(&self, file_path: &str, storage_source_id: u32) -> String {
        let file_path = &self.storage_absolute_path(file_path, storage_source_id);
        if let Some(src) = self.sources_by_id.get(&storage_source_id) {
            if let Some(base_url) = &src.base_url {
                let base = base_url.trim_end_matches('/');
                // base_url 已包含完整路径，直接拼接 file_path
                return format!("{}/{}", base, file_path);
            }
            // 🔴 s3 源漏配 base_url 时按寻址方式推导，别回相对路径。
            //
            // 实测过一次：Weey 的 s3 源没配 base_url，这里回了 `/images/1.webp`，
            // 客户端拿到这串**当然拉不动**——消息发得出去、桶里也有对象，收件人只看到
            // 一个「[图片]」占位，而且链路上任何一处都没有报错。配置漏项不该表现成
            // 一条静默坏掉的下载链路。
            if src.storage_type == "s3" {
                if let (Some(endpoint), Some(bucket)) = (&src.endpoint, &src.bucket) {
                    let endpoint = endpoint.trim_end_matches('/');
                    let (scheme, host) = match endpoint.split_once("://") {
                        Some((s, h)) => (s, h),
                        None => ("https", endpoint),
                    };
                    // 与上传侧同一套寻址口径（配置注释：virtual = 虚拟主机寻址，
                    // 腾讯云 COS 禁 path-style）。
                    return if src.addressing_style.as_deref() == Some("virtual") {
                        format!("{scheme}://{bucket}.{host}/{file_path}")
                    } else {
                        format!("{scheme}://{host}/{bucket}/{file_path}")
                    };
                }
            }
            return format!("/{}", file_path);
        }
        format!("{{unsupported:storage_source_id={}}}", storage_source_id)
    }
}

/// P0-10 流式上传句柄：由 `begin_streaming_upload` 创建，调用方按 chunk 喂数据，
/// 全程只驻留单个 chunk 的内存。成功走 `commit_streaming_upload` 落库；
/// 失败/校验不过必须调 `abort()` 清掉已写入的半文件。
pub struct StreamingUpload {
    pub file_id: u64,
    /// 校验通过后要发布到的**正式**路径（由 `file_id` 决定，重试恒定）。
    pub file_path: String,
    /// 字节先落在这里（会话临时对象）。与正式路径同一个 operator 根。
    pub staging_path: String,
    pub source_id: u32,
    file_type: FileType,
    op: Operator,
    writer: Option<opendal::Writer>,
    /// 🔴 内容摘要必须是 **SHA-256**，不能用 `DefaultHasher`。
    ///
    /// `DefaultHasher` 是 SipHash：标准库明确写着**不保证跨 Rust 版本稳定**，
    /// 只有 64 位，也不是密码学摘要。拿它当文件内容标识，秒传会在某次工具链升级后
    /// 集体失配（同一个文件算出不同值 → 全量重传），碰撞也不是理论问题。
    hasher: sha2::Sha256,
    written: u64,
    limit: u64,
}

impl StreamingUpload {
    /// 已写入字节数（加密结构等收尾校验用）。
    pub fn written(&self) -> u64 {
        self.written
    }

    /// 写入一个 chunk：先做累计大小硬顶校验（超限即时失败，不再继续收 body），
    /// 同步推进增量 hash。
    pub async fn write_chunk(&mut self, chunk: bytes::Bytes) -> Result<()> {
        self.written = self.written.saturating_add(chunk.len() as u64);
        if self.written > self.limit {
            return Err(ServerError::Validation(format!(
                "文件大小超过限制: {} > {} bytes",
                self.written, self.limit
            )));
        }
        sha2::Digest::update(&mut self.hasher, &chunk);
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| ServerError::Internal("上传流已关闭".to_string()))?;
        writer
            .write(chunk)
            .await
            .map_err(|e| ServerError::Internal(format!("存储写入失败: {}", e)))
    }

    /// 中止上传：尽力关闭 writer 并删除已写入的半文件（不落库）。
    pub async fn abort(mut self) {
        if let Some(mut writer) = self.writer.take() {
            let _ = writer.close().await;
        }
        // 🔴 删的是**临时对象**。中止时字节还没发布，正式路径上要么什么都没有、
        // 要么是上一次成功发布的那份——后者绝不能碰。早先这里删 `file_path`，
        // 于是一次失败的重试会把一个已被提交记录引用的对象删掉。
        if let Err(e) = self.op.delete(&self.staging_path).await {
            tracing::warn!(
                "⚠️ 清理中止上传的临时对象失败 path={}: {}",
                self.staging_path,
                e
            );
        }
    }
}

#[cfg(test)]
mod authz_tests {
    use super::{authorize_file_access, FileAccessFacts};

    fn facts(
        requester_id: u64,
        uploader_id: u64,
        has_any_reference: bool,
        member_of_live: bool,
    ) -> FileAccessFacts {
        FileAccessFacts {
            requester_id,
            uploader_id,
            has_any_reference,
            requester_is_member_of_a_live_reference: member_of_live,
        }
    }

    // pending（还没被任何消息引用）：仅 uploader 可访问
    #[test]
    fn pending_uploader_allowed() {
        assert!(authorize_file_access(facts(1, 1, false, false)));
    }

    #[test]
    fn pending_non_uploader_denied() {
        assert!(!authorize_file_access(facts(2, 1, false, false)));
    }

    // 被有效消息引用：会话成员可访问
    #[test]
    fn referenced_member_allowed() {
        assert!(authorize_file_access(facts(2, 1, true, true)));
    }

    #[test]
    fn referenced_non_member_denied() {
        assert!(!authorize_file_access(facts(2, 1, true, false)));
    }

    // uploader 身份不能绕过成员校验
    #[test]
    fn referenced_uploader_but_non_member_denied() {
        assert!(!authorize_file_access(facts(1, 1, true, false)));
    }

    #[test]
    fn referenced_uploader_and_member_allowed() {
        assert!(authorize_file_access(facts(1, 1, true, true)));
    }

    /// 【spec §4.2 的回归】引用全部失效（撤回/删除）→ 拒绝。
    ///
    /// 这条正是「撤回后附件仍可下载」那个洞：撤回是软删，行还在，
    /// 旧实现裸查 channel_id 拿到会话、成员校验通过，于是照常放行。
    #[test]
    fn every_reference_revoked_denies_even_the_uploader() {
        assert!(!authorize_file_access(facts(1, 1, true, false)));
        assert!(!authorize_file_access(facts(2, 1, true, false)));
    }

    /// 【转发的核心用例】上传者与请求者毫无关系，只要请求者在某条有效引用
    /// 消息的会话里就该放行——转发副本的接收方正是这个形态。
    #[test]
    fn a_shared_file_reference_is_readable_by_another_message_owner() {
        assert!(authorize_file_access(facts(777, 1, true, true)));
    }

    /// 上传摘要必须是 **SHA-256 的十六进制**，秒传要靠它判「同一份内容」。
    ///
    /// 🔴 这里曾经用 `DefaultHasher`，写出来的是 `hash:<u64>`。那是 SipHash：
    /// 标准库明确说**不保证跨 Rust 版本稳定**，只有 64 位，也不是密码学摘要。
    /// 换个工具链重编，同一个文件算出来的值就变了——秒传会从「命中」变成全量重传，
    /// 而且这种失效不会报错，只会悄悄变慢。
    #[test]
    fn the_upload_digest_is_a_sha256_hex_string() {
        use sha2::Digest as _;

        let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
        hasher.update(b"privchat");
        let digest = hex::encode(hasher.finalize());

        assert_eq!(digest.len(), 64, "SHA-256 十六进制是 64 个字符");
        assert!(
            digest.chars().all(|c| c.is_ascii_hexdigit()),
            "必须是纯十六进制，不能带 `hash:` 之类前缀——那种值没法跨端比对",
        );
        // 已知向量：换实现或换编码方式都会在这里断掉。
        assert_eq!(
            digest,
            "d01f1b584be7a9e4acbaac536abfa9f00d9d33fb62a5ce76c54a25ee096908bd",
        );
    }
}

/// 一次上传要落到哪个物理对象上的输入。
#[derive(Debug, Clone)]
pub struct UploadPlacement {
    /// 跨用户秒传判重键：**明文**的 SHA-256。
    pub plaintext_sha256: String,
    pub plaintext_size: u64,
    /// 服务端对**实际落盘字节**算出的 SHA-256。
    pub sealed_sha256: String,
    pub sealed_size: u64,
    pub my_path: String,
    pub my_source_id: i32,
    pub format_version: u8,
    /// 本次上传用的 key id；命中已有对象时会被对方的值覆盖。
    pub encryption_key_id: u8,
}

/// 收敛结果：这条记录最终指向哪个物理对象。
#[derive(Debug, Clone)]
pub struct ResolvedPlacement {
    pub object_id: u64,
    pub file_path: String,
    pub storage_source_id: i32,
    /// 🔴 命中已有对象时必须跟着**那份对象**走：密文头里写的是它的格式与 key id，
    /// 记成本次声明的那套，下载就会拿错密钥去解，而错误离现场已经很远。
    pub format_version: u8,
    pub encryption_key_id: u8,
    /// true = 命中了别人先落的那份，自己刚写的对象可以删。
    pub duplicate: bool,
}

/// 并发首传收敛：同一份内容只保留一个物理对象。
///
/// 两个人同时上传同样的内容，两边预检都没命中，于是各写了一份对象。这里在
/// **判重锁**里再查一次：已经有人先落了就指向他那份，自己那份可以删。
///
/// 🔴 **调用点必须在首传校验之后**。这里插进去的对象直接是 `published`，
/// 会立刻被后来者的秒传命中——还没验过就发布，等于把一份未经核对的内容塞进索引。
///
/// 🔴 判重键是**明文 SHA-256**，不是密文摘要：每块封装都用新的随机 nonce，同一份
/// 明文由不同人封装会产出不同密文——按密文判重等于秒传只对「自己重发自己」生效，
/// 而秒传的收益几乎全在「别人已经传过」的场景。
pub async fn converge_upload(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    input: &UploadPlacement,
) -> Result<ResolvedPlacement> {
    // 🔴 等待上限必须在**第一把锁之前**设。
    //
    // 之前它设在"命中已有对象之后、取对象锁之前"，于是内容锁那一把仍然可以无限等——
    // 而同内容首传的竞争恰恰全发生在第一把锁上，3 秒上限对它一次都不生效。
    sqlx::query("SET LOCAL lock_timeout = '3s'")
        .execute(&mut **tx)
        .await
        .map_err(|e| ServerError::Database(format!("设置锁等待上限失败: {e}")))?;

    // 同一份内容的所有首传串行到这一把锁上。粒度是内容，不是全表。
    //
    // 🔴 超时走与 `create_reference` **同一处**映射：55P03 是瞬时竞争，可重试。
    // 包成 Database 就成了终局失败，同一类超时还会在不同上传路径上表现成不同错误。
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(&input.plaintext_sha256)
        .execute(&mut **tx)
        .await
        .map_err(|e| {
            crate::repository::FileUploadRepository::map_lock_error("获取内容锁失败", e)
        })?;

    let existing: Option<(i64, String, i32, i16, i16)> = sqlx::query_as(
        "SELECT object_id, file_path, storage_source_id, format_version, encryption_key_id \
         FROM privchat_attachment_objects WHERE plaintext_sha256 = $1",
    )
    .bind(&input.plaintext_sha256)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| ServerError::Database(format!("查询同内容对象失败: {e}")))?;

    if let Some((object_id, _, _, _, _)) = existing {
        // 🔴 内容锁串起来的是「同内容的首传之间」，它**同步不到删除**：
        // GC / 删除和 `create_reference` 锁的是 `object_id`，两把锁互不相干。
        // 于是存在这样一条时序：这里查到对象 → 删除事务拿到 object 锁、删掉最后一条
        // 引用连同对象 → 调用方去插引用，撞 FK 报错。不会留下悬空引用，但会把一次
        // 本可以成功的上传变成失败。
        //
        // 所以命中之后要拿**同一把** object 锁再复查一遍：等锁期间对象还在，才能把它
        // 交出去；已经被删掉的话就当没命中，往下登记自己这份。
        //
        // 等锁上限在函数开头就设好了（见那里的说明）。
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(object_id)
            .execute(&mut **tx)
            .await
            .map_err(|e| {
                crate::repository::FileUploadRepository::map_lock_error("获取物理对象锁失败", e)
            })?;

        let still_there: Option<(String, i32, i16, i16)> = sqlx::query_as(
            "SELECT file_path, storage_source_id, format_version, encryption_key_id \
             FROM privchat_attachment_objects WHERE object_id = $1",
        )
        .bind(object_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| ServerError::Database(format!("复查同内容对象失败: {e}")))?;

        if let Some((path, src, fmt, key_id)) = still_there {
            return Ok(ResolvedPlacement {
                object_id: object_id as u64,
                file_path: path,
                storage_source_id: src,
                format_version: fmt as u8,
                encryption_key_id: key_id as u8,
                duplicate: true,
            });
        }
        tracing::info!("等对象锁期间 object_id={object_id} 已被删除，改为登记本次上传这一份");
    }

    // 未命中：把自己这份登记成正式对象。
    //
    // 路径唯一索引兜住另一种并发：两个请求算出同一条路径（内容寻址下这就是
    // 同一份字节）。冲突时回读既有行，而不是报错——两边指向的本来就是同一个对象。
    let inserted: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO privchat_attachment_objects \
            (plaintext_sha256, plaintext_size, sealed_sha256, sealed_size, file_path, \
             storage_source_id, format_version, encryption_key_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         ON CONFLICT (storage_source_id, file_path) DO NOTHING \
         RETURNING object_id",
    )
    .bind(&input.plaintext_sha256)
    .bind(input.plaintext_size as i64)
    .bind(&input.sealed_sha256)
    .bind(input.sealed_size as i64)
    .bind(&input.my_path)
    .bind(input.my_source_id)
    .bind(i16::from(input.format_version))
    .bind(i16::from(input.encryption_key_id))
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| ServerError::Database(format!("登记物理对象失败: {e}")))?;

    if let Some((object_id,)) = inserted {
        return Ok(ResolvedPlacement {
            object_id: object_id as u64,
            file_path: input.my_path.clone(),
            storage_source_id: input.my_source_id,
            format_version: input.format_version,
            encryption_key_id: input.encryption_key_id,
            duplicate: false,
        });
    }

    let (object_id, fmt, key_id): (i64, i16, i16) = sqlx::query_as(
        "SELECT object_id, format_version, encryption_key_id \
         FROM privchat_attachment_objects \
         WHERE storage_source_id = $1 AND file_path = $2",
    )
    .bind(input.my_source_id)
    .bind(&input.my_path)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| ServerError::Database(format!("回读同路径对象失败: {e}")))?;

    Ok(ResolvedPlacement {
        object_id: object_id as u64,
        file_path: input.my_path.clone(),
        storage_source_id: input.my_source_id,
        format_version: fmt as u8,
        encryption_key_id: key_id as u8,
        // 路径相同即字节相同（内容寻址），所以自己刚写那份是多余的。
        duplicate: true,
    })
}

pub fn size_check_target(declared_digest: Option<&str>, declared_size: Option<i64>) -> Option<i64> {
    match (declared_digest, declared_size) {
        (Some(_), Some(size)) => Some(size),
        _ => None,
    }
}

#[cfg(test)]
mod publish_tests {
    use super::{publish_object, verify_object, PublishOutcome};
    use opendal::Operator;

/// 签名读地址的有效期。够客户端下载完，短到枚举拿不到长期直链。
const SIGNED_URL_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

    fn op_at(root: &std::path::Path) -> Operator {
        let builder = opendal::services::Fs::default().root(&root.to_string_lossy());
        Operator::new(builder).expect("fs operator").finish()
    }

    async fn write(op: &Operator, path: &str, bytes: &[u8]) {
        op.write(path, bytes.to_vec()).await.expect("write");
    }

    fn digest(bytes: &[u8]) -> String {
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes))
    }

    /// 发布 = 把临时对象搬到正式路径，**并立即移除临时对象**。
    /// 清理不能只靠 callback：客户端可能上传成功后就离线了。
    #[tokio::test]
    async fn publishing_moves_the_staged_object_and_clears_it() {
        let dir = tempfile::tempdir().expect("tmp");
        let op = op_at(dir.path());
        let root = dir.path().to_string_lossy().to_string();
        write(&op, "tmp/uploads/7/aa/body.part", b"hello").await;

        let out = publish_object(&op, Some(&root), "tmp/uploads/7/aa/body.part", "images/1.png")
            .await
            .expect("publish");
        assert_eq!(out, PublishOutcome::Published);
        assert!(op.stat("images/1.png").await.is_ok(), "正式路径必须有对象");
        assert!(
            op.stat("tmp/uploads/7/aa/body.part").await.is_err(),
            "发布后临时对象必须立即消失"
        );
    }

    /// 🔴 **no-clobber**：正式路径已有对象时绝不覆盖——它可能正被某条已提交记录引用。
    #[tokio::test]
    async fn publishing_never_clobbers_an_existing_object() {
        let dir = tempfile::tempdir().expect("tmp");
        let op = op_at(dir.path());
        let root = dir.path().to_string_lossy().to_string();
        write(&op, "images/1.png", b"the original bytes").await;
        write(&op, "tmp/uploads/7/aa/body.part", b"different").await;

        let out = publish_object(&op, Some(&root), "tmp/uploads/7/aa/body.part", "images/1.png")
            .await
            .expect("publish");
        assert_eq!(out, PublishOutcome::AlreadyPresent, "必须报告已存在，而不是覆盖");
        assert_eq!(
            op.read("images/1.png").await.expect("read").to_vec(),
            b"the original bytes",
            "已有对象必须原封不动"
        );
    }

    /// 恢复窗口：上次「已发布未提交」，核验一致 → 直接继续落库。
    #[tokio::test]
    async fn an_identical_published_object_verifies() {
        let dir = tempfile::tempdir().expect("tmp");
        let op = op_at(dir.path());
        let bytes = b"same bytes as last time";
        write(&op, "images/1.png", bytes).await;

        assert!(verify_object(&op, "images/1.png", bytes.len() as u64, &digest(bytes))
            .await
            .expect("verify"));
    }

    /// 🔴 同样长度的**不同内容**必须核验失败：只比大小等于没核验。
    #[tokio::test]
    async fn same_size_different_content_fails_verification() {
        let dir = tempfile::tempdir().expect("tmp");
        let op = op_at(dir.path());
        write(&op, "images/1.png", b"AAAAAAAA").await;

        assert!(!verify_object(&op, "images/1.png", 8, &digest(b"BBBBBBBB"))
            .await
            .expect("verify"));
    }

    /// 正式路径上没有对象时，核验必须是 false 而不是报错。
    #[tokio::test]
    async fn a_missing_object_does_not_verify() {
        let dir = tempfile::tempdir().expect("tmp");
        let op = op_at(dir.path());
        assert!(!verify_object(&op, "images/nope.png", 1, &digest(b"x"))
            .await
            .expect("verify"));
    }

    /// 大于分块大小的对象也要能核验：分块读的边界必须对。
    #[tokio::test]
    async fn a_multi_chunk_object_verifies_by_streaming() {
        let dir = tempfile::tempdir().expect("tmp");
        let op = op_at(dir.path());
        let bytes: Vec<u8> = (0..(super::VERIFY_CHUNK as usize * 2 + 12345))
            .map(|i| (i as u8).wrapping_mul(7))
            .collect();
        write(&op, "videos/big.bin", &bytes).await;

        assert!(
            verify_object(&op, "videos/big.bin", bytes.len() as u64, &digest(&bytes))
                .await
                .expect("verify"),
            "跨多个分块的对象必须核验通过"
        );
        // 少一个字节就该判不一致——尾巴确实参与了摘要。
        let mut short = bytes.clone();
        short.pop();
        assert!(
            !verify_object(&op, "videos/big.bin", bytes.len() as u64, &digest(&short))
                .await
                .expect("verify")
        );
    }

    // ---------------- 非本地后端（条件写）----------------
    //
    // 🔴 这条分支以前是「先 stat 再 copy」：stat 与 copy 之间别人可以发布同一个路径，
    // 而 `copy` 是覆盖语义——no-clobber 在这里整个被绕过去了，且当时**一条测试都没有**。
    // 现在由后端的条件写保证。fs 后端同样支持 `write_with_if_not_exists`，所以这几条
    // 用例走的就是 S3 会走的那段代码。

    #[tokio::test]
    async fn a_conditional_write_publishes_when_the_path_is_free() {
        let dir = tempfile::tempdir().expect("tmp");
        let op = op_at(dir.path());
        write(&op, "tmp/uploads/7/aa/body.part", b"payload bytes").await;

        let out = publish_object(&op, None, "tmp/uploads/7/aa/body.part", "files/1.bin")
            .await
            .expect("publish");
        assert_eq!(out, PublishOutcome::Published);
        assert_eq!(
            op.read("files/1.bin").await.expect("read").to_vec(),
            b"payload bytes"
        );
        assert!(
            op.stat("tmp/uploads/7/aa/body.part").await.is_err(),
            "发布后临时对象必须立即消失"
        );
    }

    /// 🔴 目标已存在：必须报告已存在，且**已有内容一个字节都不能变**。
    #[tokio::test]
    async fn a_conditional_write_never_clobbers() {
        let dir = tempfile::tempdir().expect("tmp");
        let op = op_at(dir.path());
        write(&op, "files/1.bin", b"the original bytes").await;
        write(&op, "tmp/uploads/7/aa/body.part", b"different").await;

        let out = publish_object(&op, None, "tmp/uploads/7/aa/body.part", "files/1.bin")
            .await
            .expect("publish");
        assert_eq!(
            out,
            PublishOutcome::AlreadyPresent,
            "必须报告已存在，而不是覆盖"
        );
        assert_eq!(
            op.read("files/1.bin").await.expect("read").to_vec(),
            b"the original bytes",
            "已有对象必须原封不动"
        );
    }

    /// 超过一个分块的对象也要能发布：条件写路径是流式搬运，不是整个读进内存。
    #[tokio::test]
    async fn a_conditional_write_streams_multiple_chunks() {
        let dir = tempfile::tempdir().expect("tmp");
        let op = op_at(dir.path());
        let bytes: Vec<u8> = (0..(super::VERIFY_CHUNK as usize + 777))
            .map(|i| (i as u8).wrapping_mul(13))
            .collect();
        write(&op, "tmp/uploads/7/aa/body.part", &bytes).await;

        let out = publish_object(&op, None, "tmp/uploads/7/aa/body.part", "files/big.bin")
            .await
            .expect("publish");
        assert_eq!(out, PublishOutcome::Published);
        assert_eq!(op.read("files/big.bin").await.expect("read").to_vec(), bytes);
    }

    // ---------------- 跨文件系统降级 ----------------
    //
    // 📌 **能测的和不能测的说清楚**：这几条直接驱动降级函数本身（复制 → fsync →
    // no-clobber 发布 → 清理），因为在单元测试里造不出真的 `EXDEV`——那需要挂载
    // 第二个文件系统。「`EXDEV` 会路由到这里」只有那一行 match 臂，靠阅读保证；
    // 真·跨盘部署的验证属于部署演练，不属于这一层。

    #[tokio::test]
    async fn a_cross_filesystem_publish_moves_the_bytes() {
        let dir = tempfile::tempdir().expect("tmp");
        let from = dir.path().join("body.part");
        let to = dir.path().join("images/1.png");
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(&from, b"cross device bytes").unwrap();

        let out = super::publish_across_filesystems(&from, &to).expect("publish");
        assert_eq!(out, PublishOutcome::Published);
        assert_eq!(std::fs::read(&to).unwrap(), b"cross device bytes");
        assert!(!from.exists(), "源临时对象要清掉");
        assert_eq!(leftover_tmp(dir.path().join("images").as_path()), 0, "中转文件不能留下");
    }

    /// 🔴 降级路径同样**绝不覆盖**：它是 no-clobber 最容易被绕过去的那条。
    #[tokio::test]
    async fn a_cross_filesystem_publish_never_clobbers() {
        let dir = tempfile::tempdir().expect("tmp");
        let from = dir.path().join("body.part");
        let to = dir.path().join("images/1.png");
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(&to, b"the original bytes").unwrap();
        std::fs::write(&from, b"different").unwrap();

        let out = super::publish_across_filesystems(&from, &to).expect("publish");
        assert_eq!(out, PublishOutcome::AlreadyPresent);
        assert_eq!(
            std::fs::read(&to).unwrap(),
            b"the original bytes",
            "已有对象必须原封不动"
        );
        assert_eq!(leftover_tmp(dir.path().join("images").as_path()), 0, "中转文件不能留下");
    }

    /// 连续多次跨盘发布，每一份内容都原样落到自己的目标上。
    ///
    /// 📌 **它证明不了中转名唯一**：串行执行、目标各不相同，本来就撞不上。
    /// 唯一性的门禁是 [`exclusive_temps_never_hand_out_the_same_file`]（真并发）。
    /// 这条盯的是另一件事：连着发布多次，内容不会串到别人的目标上去。
    #[test]
    fn repeated_cross_filesystem_publishes_keep_their_own_bytes() {
        let dir = tempfile::tempdir().expect("tmp");
        let to = dir.path().join("images/1.png");
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        let mut seen = std::collections::HashSet::new();
        for i in 0..50 {
            let from = dir.path().join(format!("body-{i}.part"));
            std::fs::write(&from, format!("bytes {i}")).unwrap();
            let target = dir.path().join(format!("images/{i}.png"));
            super::publish_across_filesystems(&from, &target).expect("publish");
            seen.insert(std::fs::read(&target).unwrap());
        }
        assert_eq!(seen.len(), 50, "每份内容都该原样发布，说明中转没串");
    }

    /// 🔴 **真·跨挂载点**：`hard_link` 真的返回 `EXDEV`，`publish_object` 真的
    /// 路由进降级分支。
    ///
    /// 上面几条只驱动降级函数本身，证明不了「`EXDEV` 会走到那里」——那一行 match 臂
    /// 一旦写错（比如被当成普通错误报出去），它们照样全绿。这条才是判据 18a。
    ///
    /// 造法：把 operator 根下的临时目录做成指向**另一个文件系统**的符号链接。这既是
    /// 最省事的构造，也正是真实部署的形态（上传盘单独挂出来）。
    ///
    /// 需要环境变量 `PRIVCHAT_TEST_XDEV_DIR` 指向另一个挂载点上的目录。没有时**显式
    /// 报告未覆盖**并退出；设了 `PRIVCHAT_REQUIRE_XDEV_TESTS=1`（CI 门禁）则直接失败。
    /// 无论哪种，都先断言这两个路径**确实不同盘**——否则整条用例是空转。
    #[tokio::test]
    async fn a_real_cross_mount_publish_takes_the_exdev_path() {
        let Some(xdev) = std::env::var_os("PRIVCHAT_TEST_XDEV_DIR").map(std::path::PathBuf::from)
        else {
            let msg = "跨挂载点用例未覆盖：请设 PRIVCHAT_TEST_XDEV_DIR 指向另一个文件系统上的目录\
                       （macOS: diskutil eraseVolume HFS+ x $(hdiutil attach -nomount ram://65536)；\
                       Linux: /dev/shm 或第二个挂载点）";
            if std::env::var_os("PRIVCHAT_REQUIRE_XDEV_TESTS").is_some() {
                panic!("{msg}");
            }
            eprintln!("⚠️ {msg}");
            return;
        };

        let dir = tempfile::tempdir().expect("tmp");
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("images")).unwrap();

        // 临时目录挪到另一个盘上，再从 operator 根链过去。
        // 🔴 用 guard 持有，别在末尾手动删：中间任何一条断言失败都会跳过那行清理，
        // 于是每失败一次就在那个盘上留一个目录。RAM 盘只有几十兆，攒够了之后的失败
        // 与被测代码毫无关系，却要人先去趟一遍。
        // 独占创建，跟生产的中转文件、E2E 的 fixture 同一条规矩：
        // 「pid + 纳秒大概不会重」不是唯一性，异常退出或 pid 复用都能撞上残留目录。
        let far = XdevScratch(
            tempfile::Builder::new()
                .prefix("pcx-xdev-")
                .tempdir_in(&xdev)
                .expect("另一个盘上的临时目录")
                // 生命周期交给 `XdevScratch`，这里只取路径。
                .keep(),
        );
        let far = &far.0;
        std::fs::create_dir_all(far.join("uploads/7/aa")).unwrap();
        std::os::unix::fs::symlink(far, root.join("tmp")).unwrap();
        let staged = root.join("tmp/uploads/7/aa/body.part");
        std::fs::write(&staged, b"bytes from another filesystem").unwrap();

        // 🔴 先证明这两个位置**确实跨盘**。少了这一步，`PRIVCHAT_TEST_XDEV_DIR`
        // 指到同盘目录时整条用例会「通过」，而它其实什么都没验。
        let probe = root.join("images/probe.link");
        let err = std::fs::hard_link(&staged, &probe).expect_err("同盘的话这里会成功，用例即失效");
        assert_eq!(
            err.raw_os_error(),
            Some(libc::EXDEV),
            "PRIVCHAT_TEST_XDEV_DIR 必须在另一个文件系统上，实际错误：{err}"
        );

        let op = op_at(dir.path());
        let out = publish_object(
            &op,
            Some(&root.to_string_lossy()),
            "tmp/uploads/7/aa/body.part",
            "images/1.png",
        )
        .await
        .expect("跨盘发布必须成功");

        assert_eq!(out, PublishOutcome::Published);
        assert_eq!(
            std::fs::read(root.join("images/1.png")).unwrap(),
            b"bytes from another filesystem"
        );
        assert!(!staged.exists(), "源临时对象要清掉");
        assert_eq!(leftover_tmp(&root.join("images")), 0, "中转文件不能留下");

        // 同一路径再发布一次：跨盘路径同样**绝不覆盖**。
        std::fs::write(&staged, b"different").unwrap();
        let again = publish_object(
            &op,
            Some(&root.to_string_lossy()),
            "tmp/uploads/7/aa/body.part",
            "images/1.png",
        )
        .await
        .expect("publish");
        assert_eq!(again, PublishOutcome::AlreadyPresent);
        assert_eq!(
            std::fs::read(root.join("images/1.png")).unwrap(),
            b"bytes from another filesystem",
            "已有对象必须原封不动"
        );

    }

    /// 中转文件必须是**独占创建**：并发抢名字时绝不能打开同一个文件。
    ///
    /// 这条是真并发——串行跑 50 次证明不了任何事，因为串行本来就不会撞。
    #[test]
    fn exclusive_temps_never_hand_out_the_same_file() {
        let dir = tempfile::tempdir().expect("tmp");
        let root = std::sync::Arc::new(dir.path().to_path_buf());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        let mut handles = Vec::new();
        for _ in 0..16 {
            let root = root.clone();
            let seen = seen.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..40 {
                    let (f, p) = super::create_exclusive_temp(&root).expect("temp");
                    drop(f);
                    seen.lock().unwrap().push(p);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let paths = seen.lock().unwrap();
        let unique: std::collections::HashSet<_> = paths.iter().collect();
        assert_eq!(
            unique.len(),
            paths.len(),
            "同一个中转路径被交出去两次——两个并发发布会互相截断"
        );
    }

    // ---------------- 目录创建与持久化链 ----------------

    /// 相对路径的最外层也要有人同步。
    ///
    /// 🔴 `storage/files` 里 `storage` 的 parent 是**空串**。早先按「没有父目录」跳过，
    /// 于是最外面那一级从来没落过盘。空 parent 的含义是当前目录，不是没有。
    #[test]
    fn the_outermost_level_of_a_relative_path_has_a_parent_to_sync() {
        assert_eq!(
            super::parent_to_sync(std::path::Path::new("storage")),
            Some(std::path::PathBuf::from(".")),
            "相对路径最外层的父目录是「当前目录」，不是「没有」"
        );
        assert_eq!(
            super::parent_to_sync(std::path::Path::new("storage/files")),
            Some(std::path::PathBuf::from("storage"))
        );
        assert_eq!(
            super::parent_to_sync(std::path::Path::new("/")),
            None,
            "根目录没有父目录，也不需要谁来保它"
        );
    }

    /// 多级路径要逐级建出来，每一级都在。
    #[test]
    fn creating_a_deep_path_creates_every_level() {
        let dir = tempfile::tempdir().expect("tmp");
        let deep = dir.path().join("a/b/c/d");
        super::create_dir_all_synced(&deep).expect("create");
        let mut p = dir.path().to_path_buf();
        for level in ["a", "b", "c", "d"] {
            p = p.join(level);
            assert!(p.is_dir(), "{p:?} 应当已经建出来");
        }
        // 幂等：再来一次不报错。
        super::create_dir_all_synced(&deep).expect("再来一次");
    }

    /// 记录每一次「同步了哪个目录」。
    fn recording_sync() -> (
        impl FnMut(&std::path::Path) -> std::io::Result<()>,
        std::sync::Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>,
    ) {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = log.clone();
        let f = move |dir: &std::path::Path| {
            sink.lock().unwrap().push(dir.to_path_buf());
            Ok(())
        };
        (f, log)
    }

    /// 🔴 **目录已经存在时，父目录照样要同步。**
    ///
    /// 「目录在」只说明有人 `mkdir` 过，**不说明那个目录项落盘了**——先建的那个进程
    /// 完全可能在 fsync 之前就崩了。早返回等于把持久化推给一个已经死掉的进程。
    ///
    /// 这条不看「目录存不存在」（那个断言删掉同步代码照样过），只看**同步有没有发生**。
    #[test]
    fn an_existing_directory_still_gets_its_parent_synced() {
        let dir = tempfile::tempdir().expect("tmp");
        let target = dir.path().join("already-there");
        // 模拟「别人抢先建好了，但还没来得及 fsync」。
        std::fs::create_dir(&target).unwrap();

        let (mut sync, log) = recording_sync();
        super::create_dir_all_with_sync(&target, &mut sync).expect("已存在不该是错误");

        assert!(
            log.lock().unwrap().contains(&dir.path().to_path_buf()),
            "目录已存在时也必须同步它的父目录，实际同步了：{:?}",
            log.lock().unwrap()
        );
    }

    /// 多级路径：**每一级**的父目录都要被同步，不是只有最里面那一级。
    #[test]
    fn every_level_of_a_new_path_gets_its_parent_synced() {
        let dir = tempfile::tempdir().expect("tmp");
        let deep = dir.path().join("a/b/c");

        let (mut sync, log) = recording_sync();
        super::create_dir_all_with_sync(&deep, &mut sync).expect("create");

        let synced = log.lock().unwrap().clone();
        for expect in [
            dir.path().to_path_buf(),
            dir.path().join("a"),
            dir.path().join("a/b"),
        ] {
            assert!(synced.contains(&expect), "{expect:?} 没被同步：{synced:?}");
        }
    }

    /// 真并发抢建：每个线程都必须看到自己那一级的父目录被同步过。
    ///
    /// 这条盯的正是「谁先建的谁负责」那个错误分工——16 个线程里只有一个会 `mkdir`
    /// 成功，其余全走 `AlreadyExists`，而它们**每一个**都得把父目录同步掉。
    #[test]
    fn every_racer_syncs_the_parent_even_though_only_one_creates() {
        let dir = tempfile::tempdir().expect("tmp");
        let target = std::sync::Arc::new(dir.path().join("contended"));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
        let parent = dir.path().to_path_buf();

        let mut handles = Vec::new();
        for _ in 0..16 {
            let target = target.clone();
            let barrier = barrier.clone();
            let parent = parent.clone();
            handles.push(std::thread::spawn(move || {
                let (mut sync, log) = recording_sync();
                barrier.wait();
                super::create_dir_all_with_sync(&target, &mut sync).expect("create");
                assert!(
                    log.lock().unwrap().contains(&parent),
                    "抢输的那些线程也必须同步父目录"
                );
            }));
        }
        for h in handles {
            h.join().expect("线程内断言失败");
        }
        assert!(target.is_dir());
    }

    /// 同名的**文件**挡在那儿必须报错，而不是被当成建好了。
    #[test]
    fn a_file_in_the_way_is_an_error_not_a_directory() {
        let dir = tempfile::tempdir().expect("tmp");
        let target = dir.path().join("not-a-dir");
        std::fs::write(&target, b"x").unwrap();
        let err = super::create_dir_all_synced(&target).expect_err("同名文件必须报错");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    }

    /// 另一个盘上的临时目录：drop 即删。
    struct XdevScratch(std::path::PathBuf);

    impl Drop for XdevScratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 目标目录里遗留的中转文件数。
    fn leftover_tmp(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir)
            .map(|it| {
                it.flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with(".publish-"))
                    .count()
            })
            .unwrap_or(0)
    }

    /// 🔴 本地 link 失败（这里用「临时对象不存在」构造）必须**报错**。
    ///
    /// 以前这里会掉进「先 stat 再 copy」的降级分支。降级本身才是问题：任何一次
    /// link 失败都足以把 no-clobber 换成覆盖语义，所以现在没有降级，只有失败。
    #[tokio::test]
    async fn a_failed_link_is_an_error_not_a_fallback_copy() {
        let dir = tempfile::tempdir().expect("tmp");
        let op = op_at(dir.path());
        let root = dir.path().to_string_lossy().to_string();
        write(&op, "images/1.png", b"the original bytes").await;

        let out =
            publish_object(&op, Some(&root), "tmp/uploads/7/aa/body.part", "images/1.png").await;
        assert!(out.is_err(), "link 失败不能被当成某种成功：{out:?}");
        assert_eq!(
            op.read("images/1.png").await.expect("read").to_vec(),
            b"the original bytes",
            "失败路径上也不能碰已有对象"
        );
    }
}


#[cfg(test)]
mod signed_url_tests {
    use super::SIGNED_URL_TTL;

    /// 过期时间必须短。这条 URL 一旦签出去就无法撤回，长有效期等于把
    /// 「对象可枚举」换成了「直链可转发」，问题没解决只是换了形状。
    #[test]
    fn signed_urls_expire_quickly() {
        assert!(
            SIGNED_URL_TTL <= std::time::Duration::from_secs(60 * 60),
            "签名有效期不得超过一小时"
        );
        assert!(
            SIGNED_URL_TTL >= std::time::Duration::from_secs(60),
            "太短会让大文件下到一半失效"
        );
    }
}

#[cfg(test)]
mod object_path_tests {
    use crate::service::file_service::FileService;
    use crate::model::file_upload::FileType;

    fn path(hash: &str, t: FileType, name: &str) -> String {
        // generate_file_path 不读 self 的任何字段，用未初始化的服务壳即可。
        FileService::path_for_test(hash, &t, name)
    }

    const H: &str = "0bca076d514246b741d08a99b6a2d2ba6d62ae5848dbfa389ce86291c7cc0139";

    /// 路径按内容摘要分两级前缀。file_id 连续可枚举，摘要不能。
    #[test]
    fn objects_are_addressed_by_content_digest() {
        assert_eq!(
            path(H, FileType::Image, "a.jpg"),
            format!("images/0b/ca/{H}.jpg")
        );
    }

    #[test]
    fn each_file_type_gets_its_own_prefix() {
        for (t, dir) in [
            (FileType::Image, "images"),
            (FileType::Video, "videos"),
            (FileType::Voice, "voices"),
            (FileType::File, "files"),
            (FileType::Other, "others"),
        ] {
            assert!(path(H, t, "a.bin").starts_with(&format!("{dir}/0b/ca/")));
        }
    }

    /// 摘要非法时必须退回可用形态，而不是拼出 `images//.jpg`——
    /// 那种路径会让不同文件互相覆盖。
    #[test]
    fn a_malformed_digest_never_produces_a_colliding_path() {
        for bad in ["", "xy", "not-a-hash", "0b"] {
            let p = path(bad, FileType::Image, "a.jpg");
            assert!(!p.contains("//"), "路径不得出现空段: {p}");
            assert!(p.starts_with("images/"), "{p}");
        }
    }

    /// 摘要大小写不敏感，但落盘一律小写：同一份内容不能因为大小写产生两个对象。
    #[test]
    fn digest_case_does_not_split_the_object() {
        assert_eq!(
            path(&H.to_uppercase(), FileType::Image, "a.jpg"),
            path(H, FileType::Image, "a.jpg")
        );
    }
}

#[cfg(test)]
mod storage_layout_tests {
    use crate::model::file_upload::FileType;
    use crate::service::file_service::FileService;

    const H: &str = "73bf505e1efcddffe25fd73cfc4e48bed6cfbd989e801577b7482c508298d434";

    /// 内置存储与对象存储**共用同一条 `file_path`**：本地源把它挂在 `storage_root`
    /// 下、S3 源把它挂在桶前缀下，所以哈希目录形式对两者同时生效。磁盘上落成
    /// `storage_root/images/73/bf/<hash>.png`——既不可枚举，也不会让单个目录堆
    /// 几十万个文件。
    #[test]
    fn the_path_is_relative_so_both_backends_can_mount_it() {
        let p = FileService::path_for_test(H, &FileType::Image, "a.png");
        assert!(!p.starts_with('/'), "必须是相对路径，否则挂不到存储根下: {p}");
        assert!(!p.contains(".."), "不得含上跳段: {p}");
        assert_eq!(p, format!("images/73/bf/{H}.png"));
    }
}

/// 去掉桶内前缀，得到**相对 operator root** 的路径。
///
/// OpenDAL 的 `root` 已经是前缀，交给它的必须是相对路径，否则签出 `prefix/prefix/...`。
pub(crate) fn strip_storage_prefix(prefix: Option<&str>, file_path: &str) -> String {
    match prefix {
        Some(p) => file_path
            .strip_prefix(p)
            .map(|rest| rest.trim_start_matches('/').to_string())
            .unwrap_or_else(|| file_path.to_string()),
        None => file_path.to_string(),
    }
}

/// 补上桶内前缀，得到**桶内完整路径**。用于拼绝对 URL（base_url 指向桶根）。
pub(crate) fn apply_storage_prefix(prefix: Option<&str>, file_path: &str) -> String {
    match prefix {
        Some(p) if !file_path.starts_with(&format!("{p}/")) => {
            format!("{p}/{}", file_path.trim_start_matches('/'))
        }
        _ => file_path.to_string(),
    }
}

#[cfg(test)]
mod storage_prefix_tests {
    use super::{apply_storage_prefix, strip_storage_prefix};

    /// 库里存着两种形状：S3 直传把前缀拼进了 key，代理上传没有。两条读路径都必须
    /// 同时吃下这两种，否则总有一半对象取不到。
    ///
    /// 生产实测（2026-09-09）：给 server 配上 `path_prefix = "chat"` 并把对象搬进
    /// `chat/` 之后，两种形状的行同时存在于同一张表里。
    #[test]
    fn both_stored_shapes_resolve_to_the_same_object() {
        let prefix = Some("chat");
        let bare = "images/95/a7/95a7.webp";
        let prefixed = "chat/images/95/a7/95a7.webp";

        // operator 侧：root 已是 chat，两者都要还原成相对路径
        assert_eq!(strip_storage_prefix(prefix, bare), bare);
        assert_eq!(strip_storage_prefix(prefix, prefixed), bare);

        // URL 侧：base_url 指向桶根，两者都要补成完整路径
        assert_eq!(apply_storage_prefix(prefix, bare), prefixed);
        assert_eq!(apply_storage_prefix(prefix, prefixed), prefixed);
    }

    /// 没配前缀时两个函数都必须是恒等变换——否则未启用前缀的部署会被平白改坏。
    #[test]
    fn without_a_prefix_both_directions_are_identity() {
        let p = "images/95/a7/95a7.webp";
        assert_eq!(strip_storage_prefix(None, p), p);
        assert_eq!(apply_storage_prefix(None, p), p);
    }

    /// 前缀是完整的一段，不能靠字符串前缀误伤同名开头的目录。
    #[test]
    fn a_prefix_matches_whole_segments_only() {
        // `chatty/` 不是 `chat/` 下的东西,补前缀时必须当成没带前缀处理
        assert_eq!(apply_storage_prefix(Some("chat"), "chatty/x.png"), "chat/chatty/x.png");
    }
}

#[async_trait::async_trait]
impl privchat_internal::ports::PublicationLookup for FileService {
    async fn published_object(
        &self,
        file_id: u64,
    ) -> anyhow::Result<Option<privchat_internal::ports::PublishedObject>> {
        let metadata = self.get_file_metadata(file_id).await?;
        Ok(metadata.map(|meta| privchat_internal::ports::PublishedObject {
            uploader_id: meta.uploader_id,
            plaintext_size: meta.object.plaintext_size,
            plaintext_sha256: meta.object.plaintext_sha256,
            file_path: meta.object.file_path,
            storage_source_id: meta.object.storage_source_id,
        }))
    }
}
