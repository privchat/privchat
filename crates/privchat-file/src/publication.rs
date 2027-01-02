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

//! Publish verified uploads without replacing an existing object.
use crate::{Result, UploadError};
use opendal::Operator;

/// 发布结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishOutcome {
    /// 这次真的发布了。
    Published,
    /// 正式路径上已经有对象——可能是上次「已发布未提交」留下的，必须核验后再决定。
    AlreadyPresent,
}

// Local storage joins these keys to a trusted root. Reject ambiguous
// components before either backend can interpret them differently.
fn valid_key(key: &str) -> bool {
    !key.contains(['\\', '\0', ':']) && key.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn valid_staging(path: &str) -> bool {
    valid_key(path) && path.starts_with("tmp/uploads/")
}

/// A committed duplicate needs no new bytes. A failed cleanup can be retried
/// by the session sweeper, but never let a non-staging key reach delete.
pub(crate) async fn discard_staging(op: &Operator, staging: &str) -> Result<()> {
    if !valid_staging(staging) {
        return Err(UploadError::Validation("无效的临时对象路径".into()));
    }
    if let Err(e) = op.delete(staging).await {
        tracing::warn!(staging, error = %e, "清理重复上传的临时对象失败");
    }
    Ok(())
}

/// A retry may find an object published before the database commit.
/// Only reuse matching bytes. Leave conflicting objects and staging intact.
pub async fn publish_verified(
    op: &Operator,
    local_root: Option<&str>,
    staging: &str,
    final_path: &str,
    size: u64,
    digest: &str,
) -> Result<()> {
    if publish_object(op, local_root, staging, final_path).await? == PublishOutcome::AlreadyPresent {
        if !verify_object(op, final_path, size, digest).await? {
            return Err(UploadError::Internal("正式路径已有不同内容，拒绝覆盖".into()));
        }
        discard_staging(op, staging).await?;
    }
    Ok(())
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
    if !valid_staging(staging)
        || !valid_key(final_path)
        || final_path.starts_with("tmp/")
    {
        return Err(UploadError::Validation("无效的对象发布路径".into()));
    }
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
        .map_err(|e| UploadError::Internal(format!("发布对象的阻塞任务异常退出: {e}")))?;
    }

    // 非本地后端：no-clobber 只能由后端的条件写提供。
    if !op.info().full_capability().write_with_if_not_exists {
        return Err(UploadError::Internal(
            "该存储后端不支持条件写（if_not_exists），无法保证不覆盖已有对象，拒绝发布".to_string(),
        ));
    }
    let total = op
        .stat(staging)
        .await
        .map_err(|e| UploadError::Internal(format!("读临时对象大小失败: {e}")))?
        .content_length();
    let reader = op
        .reader(staging)
        .await
        .map_err(|e| UploadError::Internal(format!("打开临时对象失败: {e}")))?;
    // 🔴 条件不满足可能在**两个**时刻报出来：后端要么在打开 writer 时就拒（本地文件
    // 系统的 `O_EXCL` 是立刻知道的），要么等到收尾提交时才拒（S3 的 `If-None-Match`
    // 跟着最后那个请求走）。两处都必须认成「已存在」，漏掉任何一处，一次正常的并发
    // 发布就会变成 500。
    let mut writer = match op.writer_with(final_path).if_not_exists(true).await {
        Ok(w) => w,
        Err(e) if e.kind() == opendal::ErrorKind::ConditionNotMatch => {
            return Ok(PublishOutcome::AlreadyPresent);
        }
        Err(e) => return Err(UploadError::Internal(format!("打开发布 writer 失败: {e}"))),
    };
    let mut offset = 0u64;
    while offset < total {
        let end = (offset + VERIFY_CHUNK).min(total);
        let buf = reader
            .read(offset..end)
            .await
            .map_err(|e| UploadError::Internal(format!("读临时对象失败: {e}")))?;
        writer
            .write(buf)
            .await
            .map_err(|e| UploadError::Internal(format!("写正式对象失败: {e}")))?;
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
        Err(e) => Err(UploadError::Internal(format!("发布对象失败: {e}"))),
    }
}

/// 本地后端的发布（同步）。由 [`publish_object`] 在 `spawn_blocking` 里调用，
/// 不直接在反应堆线程上跑（P0-1）。
fn publish_object_local(root: &str, staging: &str, final_path: &str) -> Result<PublishOutcome> {
    let from = std::path::Path::new(root).join(staging);
    let to = std::path::Path::new(root).join(final_path);
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| UploadError::Internal(format!("创建目标目录失败: {e}")))?;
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
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => publish_across_filesystems(&from, &to),
        Err(e) => Err(UploadError::Internal(format!(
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
fn publish_across_filesystems(
    from: &std::path::Path,
    to: &std::path::Path,
) -> Result<PublishOutcome> {
    let dir = to
        .parent()
        .ok_or_else(|| UploadError::Internal(format!("正式路径 {to:?} 没有父目录")))?;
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
        return Err(UploadError::Internal(format!(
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
        Err(e) => Err(UploadError::Internal(format!(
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
    Err(UploadError::Internal(format!(
        "在 {dir:?} 里创建中转文件失败: {last:?}"
    )))
}

/// 逐级创建目录，**每新建一级都同步它的父目录**。
///
/// 🔴 `create_dir_all` 可能一口气建出好几级，而只 fsync 最后那一级的父目录，只保住了
/// 最里面那个目录项。掉电时更外层的目录项照样可能没了，整条路径连同下面的一切一起消失
/// ——而 PG 里的记录已经提交，又回到「记录在、对象不在」。持久化链上少一环等于没有。
pub fn create_dir_all_synced(path: &std::path::Path) -> std::io::Result<()> {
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

/// 把文件内容刷到盘上。
fn fsync_file(path: &std::path::Path) -> Result<()> {
    let f = std::fs::File::open(path)
        .map_err(|e| UploadError::Internal(format!("打开待同步文件 {path:?} 失败: {e}")))?;
    f.sync_all()
        .map_err(|e| UploadError::Internal(format!("同步文件 {path:?} 失败: {e}")))
}

/// 把目录项刷到盘上。
pub fn fsync_dir(dir: Option<&std::path::Path>) -> Result<()> {
    let Some(dir) = dir else { return Ok(()) };
    let d = std::fs::File::open(dir)
        .map_err(|e| UploadError::Internal(format!("打开目录 {dir:?} 失败: {e}")))?;
    d.sync_all()
        .map_err(|e| UploadError::Internal(format!("同步目录 {dir:?} 失败: {e}")))
}

/// 核验与发布时的分块大小：整个对象绝不一次性进内存。
const VERIFY_CHUNK: u64 = 1 << 20;

/// 正式路径上那个对象是不是**这次要发布的东西**。
///
/// 用于「上次已发布、PG 未提交」的恢复窗口：一致就直接继续落库，不重传也不覆盖。
/// 🔴 只比大小不够——同样长度的不同内容必须判为不一致。
pub async fn verify_object(
    op: &Operator,
    final_path: &str,
    expect_size: u64,
    expect_sha256: &str,
) -> Result<bool> {
    if !valid_key(final_path) || final_path.starts_with("tmp/") {
        return Err(UploadError::Validation("无效的对象核验路径".into()));
    }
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
        .map_err(|e| UploadError::Internal(format!("核验已发布对象失败: {e}")))?;
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    let mut offset = 0u64;
    while offset < expect_size {
        let end = (offset + VERIFY_CHUNK).min(expect_size);
        let buf = reader
            .read(offset..end)
            .await
            .map_err(|e| UploadError::Internal(format!("核验已发布对象失败: {e}")))?;
        for chunk in buf {
            sha2::Digest::update(&mut hasher, &chunk);
        }
        offset = end;
    }
    let actual = hex::encode(sha2::Digest::finalize(hasher));
    Ok(actual.eq_ignore_ascii_case(expect_sha256))
}

#[cfg(test)]
mod publish_tests {
    use super::{publish_object, verify_object, PublishOutcome};
    use opendal::Operator;

    #[tokio::test]
    async fn rejects_noncanonical_keys_before_touching_staging() {
        let dir = tempfile::tempdir().unwrap();
        let op = op_at(dir.path());
        let staging = "tmp/uploads/7/aa/body.part";
        write(&op, staging, b"pending").await;
        for key in [
            "/absolute",
            "images/../file",
            "images//file",
            "tmp/uploads/foo",
            r"C:\file",
        ] {
            assert!(publish_object(&op, None, staging, key).await.is_err());
            assert!(verify_object(&op, key, 0, "").await.is_err());
        }
        assert!(publish_object(&op, None, "images/old", "images/new")
            .await
            .is_err());
        assert_eq!(op.read(staging).await.unwrap().to_vec(), b"pending");
    }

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
    async fn retries_reuse_only_matching_published_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let op = op_at(dir.path());
        let root = dir.path().to_str();
        let staging = "tmp/uploads/7/test/body.part";
        let target = "files/content.bin";
        write(&op, target, b"hello").await;
        write(&op, staging, b"other").await;
        assert!(super::publish_verified(&op, root, staging, target, 5, &digest(b"other")).await.is_err());
        assert_eq!(op.read(target).await.unwrap().to_vec(), b"hello");
        assert_eq!(op.read(staging).await.unwrap().to_vec(), b"other");
        write(&op, staging, b"hello").await;
        super::publish_verified(&op, root, staging, target, 5, &digest(b"hello")).await.unwrap();
        assert!(!op.exists(staging).await.unwrap());
        assert_eq!(op.read(target).await.unwrap().to_vec(), b"hello");
    }

    #[tokio::test]
    async fn publishing_moves_the_staged_object_and_clears_it() {
        let dir = tempfile::tempdir().expect("tmp");
        let op = op_at(dir.path());
        let root = dir.path().to_string_lossy().to_string();
        write(&op, "tmp/uploads/7/aa/body.part", b"hello").await;

        let out = publish_object(
            &op,
            Some(&root),
            "tmp/uploads/7/aa/body.part",
            "images/1.png",
        )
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

        let out = publish_object(
            &op,
            Some(&root),
            "tmp/uploads/7/aa/body.part",
            "images/1.png",
        )
        .await
        .expect("publish");
        assert_eq!(
            out,
            PublishOutcome::AlreadyPresent,
            "必须报告已存在，而不是覆盖"
        );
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

        assert!(
            verify_object(&op, "images/1.png", bytes.len() as u64, &digest(bytes))
                .await
                .expect("verify")
        );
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
        assert_eq!(
            op.read("files/big.bin").await.expect("read").to_vec(),
            bytes
        );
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
        assert_eq!(
            leftover_tmp(dir.path().join("images").as_path()),
            0,
            "中转文件不能留下"
        );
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
        assert_eq!(
            leftover_tmp(dir.path().join("images").as_path()),
            0,
            "中转文件不能留下"
        );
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

        let out = publish_object(
            &op,
            Some(&root),
            "tmp/uploads/7/aa/body.part",
            "images/1.png",
        )
        .await;
        assert!(out.is_err(), "link 失败不能被当成某种成功：{out:?}");
        assert_eq!(
            op.read("images/1.png").await.expect("read").to_vec(),
            b"the original bytes",
            "失败路径上也不能碰已有对象"
        );
    }
}
