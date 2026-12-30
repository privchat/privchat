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

//! PostgreSQL attachment placement within the caller's publication transaction.

#[derive(Debug, thiserror::Error)]
pub enum PlacementError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Database(String),
    #[error("{0}")]
    ServiceUnavailable(String),
}

pub fn map_lock_error(context: &str, e: sqlx::Error) -> PlacementError {
    if let Some(db) = e.as_database_error() {
        if db.code().as_deref() == Some("55P03") {
            return PlacementError::ServiceUnavailable(format!("{context}: 锁等待超时，请重试"));
        }
    }
    PlacementError::Database(format!("{context}: {e}"))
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
) -> Result<ResolvedPlacement, PlacementError> {
    let plaintext_size = i64::try_from(input.plaintext_size)
        .map_err(|_| PlacementError::Database("明文长度越界".into()))?;
    let sealed_size = i64::try_from(input.sealed_size)
        .map_err(|_| PlacementError::Database("密文长度越界".into()))?;
    // 🔴 等待上限必须在**第一把锁之前**设。
    //
    // 之前它设在"命中已有对象之后、取对象锁之前"，于是内容锁那一把仍然可以无限等——
    // 而同内容首传的竞争恰恰全发生在第一把锁上，3 秒上限对它一次都不生效。
    sqlx::query("SET LOCAL lock_timeout = '3s'")
        .execute(&mut **tx)
        .await
        .map_err(|e| PlacementError::Database(format!("设置锁等待上限失败: {e}")))?;

    // 同一份内容的所有首传串行到这一把锁上。粒度是内容，不是全表。
    //
    // 🔴 超时走与 `create_reference` **同一处**映射：55P03 是瞬时竞争，可重试。
    // 包成 Database 就成了终局失败，同一类超时还会在不同上传路径上表现成不同错误。
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(&input.plaintext_sha256)
        .execute(&mut **tx)
        .await
        .map_err(|e| map_lock_error("获取内容锁失败", e))?;

    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT object_id \
         FROM privchat_attachment_objects WHERE plaintext_sha256 = $1",
    )
    .bind(&input.plaintext_sha256)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| PlacementError::Database(format!("查询同内容对象失败: {e}")))?;

    if let Some(object_id) = existing {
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
            .map_err(|e| map_lock_error("获取物理对象锁失败", e))?;

        let still_there: Option<(String, i32, i16, i16, bool)> = sqlx::query_as(
            "SELECT file_path, storage_source_id, format_version, encryption_key_id,
                    plaintext_sha256=$2 AND plaintext_size=$3
                    AND (storage_source_id<>$4 OR file_path<>$5 OR
                         (sealed_sha256=$6 AND sealed_size=$7 AND format_version=$8 AND encryption_key_id=$9))
             FROM privchat_attachment_objects WHERE object_id = $1",
        )
        .bind(object_id)
        .bind(&input.plaintext_sha256)
        .bind(plaintext_size)
        .bind(input.my_source_id)
        .bind(&input.my_path)
        .bind(&input.sealed_sha256)
        .bind(sealed_size)
        .bind(i16::from(input.format_version))
        .bind(i16::from(input.encryption_key_id))
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| PlacementError::Database(format!("复查同内容对象失败: {e}")))?;

        if let Some((path, src, fmt, key_id, matches)) = still_there {
            if !matches {
                return Err(PlacementError::Database("对象身份冲突".into()));
            }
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
    .bind(plaintext_size)
    .bind(&input.sealed_sha256)
    .bind(sealed_size)
    .bind(&input.my_path)
    .bind(input.my_source_id)
    .bind(i16::from(input.format_version))
    .bind(i16::from(input.encryption_key_id))
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| PlacementError::Database(format!("登记物理对象失败: {e}")))?;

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

    // A path collision is only an idempotent replay if both identities match.
    // Keep the row alive until the caller has recorded its logical reference.
    let object_id: i64 = sqlx::query_scalar(
        "SELECT object_id FROM privchat_attachment_objects
         WHERE storage_source_id=$1 AND file_path=$2
           AND plaintext_sha256=$3 AND plaintext_size=$4
           AND sealed_sha256=$5 AND sealed_size=$6
           AND format_version=$7 AND encryption_key_id=$8 FOR SHARE",
    )
    .bind(input.my_source_id)
    .bind(&input.my_path)
    .bind(&input.plaintext_sha256)
    .bind(plaintext_size)
    .bind(&input.sealed_sha256)
    .bind(sealed_size)
    .bind(i16::from(input.format_version))
    .bind(i16::from(input.encryption_key_id))
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| map_lock_error("回读同路径对象失败", e))?
    .ok_or_else(|| PlacementError::Database("同路径对象缺失或身份冲突".into()))?;

    Ok(ResolvedPlacement {
        object_id: object_id as u64,
        file_path: input.my_path.clone(),
        storage_source_id: input.my_source_id,
        format_version: input.format_version,
        encryption_key_id: input.encryption_key_id,
        duplicate: true,
    })
}
