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

// =====================================================
// 设备管理服务（数据库版本，支持会话管理）
// =====================================================

use crate::auth::models::{Device, DeviceItem, DeviceType};
use crate::auth::device_id::parse_device_id;
use crate::auth::{KickedDevice, SessionState, SessionVerifyResult};
use crate::error::{Result, ServerError};
use chrono::Utc;
use sqlx::PgPool;
use std::sync::Arc;
use tracing::{debug, info, warn};
use uuid::Uuid;

/// 设备管理服务（数据库版本）
pub struct DeviceManagerDb {
    db_pool: Arc<PgPool>,
    pub(crate) session_reader: std::sync::OnceLock<privchat_internal::directory_agent::View>,
}

impl DeviceManagerDb {
    /// 创建新的设备管理器
    pub fn new(db_pool: Arc<PgPool>) -> Self {
        Self { db_pool, session_reader: Default::default() }
    }

    async fn session(&self, user_id: u64, device: Uuid) -> Result<Option<(i64, i16)>> {
        let user = i64::try_from(user_id).ok().filter(|id| *id > 0)
            .ok_or_else(|| ServerError::BadRequest("invalid session owner".into()))?;
        let unavailable = || ServerError::ServiceUnavailable("device session unavailable".into());
        let _guard = crate::regional::device_session_view().await.map_err(|_| unavailable())?;
        let result = if let Some(view) = self.session_reader.get() {
            let remote = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(Uuid::new_v4),
            };
            remote.device_session(user, device).await
        } else {
            privchat_logic::identity::device::session(self.pool(), user, device).await
        };
        result.map_err(|_| unavailable())
    }

    /// 获取数据库连接池（用于管理 API）
    pub fn pool(&self) -> &PgPool {
        &self.db_pool
    }

    // =====================================================
    // 核心会话管理方法
    // =====================================================

    /// 验证设备会话（核心验证逻辑）
    ///
    /// 检查：
    /// 1. 设备是否存在
    /// 2. 会话状态是否可用
    /// 3. Token 版本是否匹配（使用 < 比较）
    pub async fn verify_device_session(
        &self,
        user_id: u64,
        device_id: &str,
        token_session_version: i64,
    ) -> Result<SessionVerifyResult> {
        let device_uuid = parse_device_id(device_id)?;

        let (version, state) = match self.session(user_id, device_uuid).await? {
            Some(row) => row,
            None => {
                debug!("设备不存在: user={}, device={}", user_id, device_id);
                return Ok(SessionVerifyResult::DeviceNotFound);
            }
        };

        // 转换会话状态：DB 中的非法 smallint 必须显式拒绝，不能 transmute 成 enum。
        let session_state = match SessionState::try_from(state) {
            Ok(state) => state,
            Err(raw_state) => {
                warn!(
                    "设备会话状态非法: user={}, device={}, raw_state={}",
                    user_id, device_id, raw_state
                );
                return Ok(SessionVerifyResult::SessionInactive {
                    state: SessionState::Revoked,
                    message: "设备会话状态异常，请重新登录".to_string(),
                });
            }
        };

        // 检查会话状态
        if !session_state.is_usable() {
            warn!(
                "设备会话状态不可用: user={}, device={}, state={:?}",
                user_id, device_id, session_state
            );
            return Ok(SessionVerifyResult::SessionInactive {
                state: session_state,
                message: session_state.to_error_message().to_string(),
            });
        }

        // 检查会话版本（注意：是 < 而不是 !=）
        if token_session_version < version {
            warn!(
                "Token 版本过期: user={}, device={}, token_v={}, current_v={}",
                user_id, device_id, token_session_version, version
            );
            return Ok(SessionVerifyResult::VersionMismatch {
                token_version: token_session_version,
                current_version: version,
            });
        }

        // ✅ 验证通过
        debug!(
            "✅ 设备会话验证通过: user={}, device={}, version={}",
            user_id, device_id, version
        );

        Ok(SessionVerifyResult::Valid {
            session_version: version,
        })
    }

    /// 踢出其他设备（核心方法）
    ///
    /// 流程：
    /// 1. 查询要踢出的设备
    /// 2. 批量更新：session_version + 1, session_state = KICKED
    /// 3. 返回被踢设备列表（由调用方断开连接）
    pub async fn kick_other_devices(
        &self,
        user_id: u64,
        current_device_id: &str,
        reason: &str,
    ) -> Result<Vec<KickedDevice>> {
        let mut edit = crate::regional::device::Edit::begin(&self.db_pool, user_id).await?;
        let current_device_uuid = parse_device_id(current_device_id)?;

        info!(
            "准备踢出其他设备: user={}, current_device={}",
            user_id, current_device_id
        );

        // 1. 查询要踢出的设备
        let devices_to_kick = sqlx::query!(
            r#"
            SELECT 
                device_id,
                device_name,
                device_type,
                session_version
            FROM privchat_devices
            WHERE user_id = $1 
              AND device_id != $2
              AND session_state = 0
            "#,
            user_id as i64,
            current_device_uuid,
        )
        .fetch_all(&mut *edit.tx)
        .await
        .map_err(|e| ServerError::Database(format!("查询设备失败: {}", e)))?;

        if devices_to_kick.is_empty() {
            info!("没有其他活跃设备需要踢出: user={}", user_id);
            return Ok(Vec::new());
        }

        info!(
            "找到 {} 个设备需要踢出: user={}",
            devices_to_kick.len(),
            user_id
        );

        // 2. 批量更新设备状态
        let now = chrono::Utc::now().timestamp_millis();
        let kicked_device_ids: Vec<Uuid> = devices_to_kick.iter().map(|d| d.device_id).collect();

        let updated = sqlx::query!(
            r#"
            UPDATE privchat_devices
            SET 
                session_version = session_version + 1,
                session_state = 1,
                kicked_at = $1,
                kicked_by_device_id = $2,
                kicked_reason = $3,
                updated_at = $1
            WHERE user_id = $4
              AND device_id = ANY($5)
              AND session_state = 0
            "#,
            now,
            current_device_uuid,
            reason,
            user_id as i64,
            &kicked_device_ids,
        )
        .execute(&mut *edit.tx)
        .await
        .map_err(|e| ServerError::Database(format!("更新设备状态失败: {}", e)))?;
        edit.finish().await?;

        info!(
            "✅ 已更新 {} 个设备状态: user={}",
            updated.rows_affected(),
            user_id
        );

        // 3. 构造返回列表
        let kicked_list: Vec<KickedDevice> = devices_to_kick
            .into_iter()
            .map(|d| KickedDevice {
                device_id: d.device_id.to_string(),
                device_name: d.device_name,
                device_type: d.device_type,
                old_version: d.session_version,
                new_version: d.session_version + 1,
            })
            .collect();

        Ok(kicked_list)
    }

    /// 踢出指定设备
    pub async fn kick_device(
        &self,
        user_id: u64,
        target_device_id: &str,
        kicked_by_device_id: Option<&str>,
        reason: &str,
    ) -> Result<()> {
        let mut edit = crate::regional::device::Edit::begin(&self.db_pool, user_id).await?;
        let target_uuid = parse_device_id(target_device_id)?;

        let kicked_by_uuid = kicked_by_device_id.map(parse_device_id).transpose()?;

        let now = chrono::Utc::now().timestamp_millis();

        let result = sqlx::query!(
            r#"
            UPDATE privchat_devices
            SET 
                session_version = session_version + 1,
                session_state = 1,
                kicked_at = $1,
                kicked_by_device_id = $2,
                kicked_reason = $3,
                updated_at = $1
            WHERE user_id = $4
              AND device_id = $5
              AND session_state = 0
            RETURNING device_id
            "#,
            now,
            kicked_by_uuid,
            reason,
            user_id as i64,
            target_uuid,
        )
        .fetch_optional(&mut *edit.tx)
        .await
        .map_err(|e| ServerError::Database(format!("踢出设备失败: {}", e)))?;
        edit.finish().await?;

        match result {
            Some(_) => {
                info!(
                    "✅ 设备已踢出: user={}, device={}, reason={}",
                    user_id, target_device_id, reason
                );
                Ok(())
            }
            None => Err(ServerError::NotFound("设备不存在或已被踢出".to_string())),
        }
    }

    /// 递增设备会话版本（用于安全事件）
    pub async fn increment_session_version(
        &self,
        user_id: u64,
        device_id: &str,
        reason: &str,
    ) -> Result<i64> {
        let mut edit = crate::regional::device::Edit::begin(&self.db_pool, user_id).await?;
        let device_uuid = parse_device_id(device_id)?;

        let now = chrono::Utc::now().timestamp_millis();

        let result = sqlx::query!(
            r#"
            UPDATE privchat_devices
            SET 
                session_version = session_version + 1,
                kicked_reason = $1,
                updated_at = $2
            WHERE user_id = $3 AND device_id = $4
            RETURNING session_version
            "#,
            reason,
            now,
            user_id as i64,
            device_uuid,
        )
        .fetch_one(&mut *edit.tx)
        .await
        .map_err(|e| ServerError::Database(format!("递增版本失败: {}", e)))?;
        edit.finish().await?;

        info!(
            "✅ 会话版本已递增: user={}, device={}, new_version={}, reason={}",
            user_id, device_id, result.session_version, reason
        );

        Ok(result.session_version)
    }

    /// A delayed logout must not invalidate a newer login on the same device.
    pub async fn logout_session(
        &self,
        user_id: u64,
        device_id: &str,
        version: i64,
    ) -> Result<()> {
        let id = parse_device_id(device_id)?;
        let mut edit = crate::regional::device::Edit::begin(&self.db_pool, user_id).await?;
        let current: i64 = sqlx::query_scalar(
            "SELECT session_version FROM privchat_devices
             WHERE user_id=$1 AND device_id=$2 FOR UPDATE",
        )
        .bind(user_id as i64)
        .bind(id)
        .fetch_one(&mut *edit.tx)
        .await
        .map_err(|e| ServerError::Database(format!("logout version lookup: {e}")))?;
        if version <= 0 || current < version {
            return Err(ServerError::Unauthorized("invalid session version".into()));
        }
        if current == version {
            sqlx::query(
                "UPDATE privchat_devices SET session_version=session_version+1,
                 kicked_reason='user_logout' WHERE user_id=$1 AND device_id=$2",
            )
            .bind(user_id as i64)
            .bind(id)
            .execute(&mut *edit.tx)
            .await
            .map_err(|e| ServerError::Database(format!("logout version update: {e}")))?;
        }
        edit.finish().await
    }

    /// v1.2 新增：bump 用户全部设备的 session_version（不改 session_state）。
    ///
    /// 用途：改密改手机后强制旧 IM token 失效，但用户可立即重新登录。
    /// 与 [`revoke_all_devices`] 的差别：本接口**不**把 `session_state` 改成 Revoked，
    /// 也**不**写 `kicked_at` / `kicked_reason`。
    ///
    /// 仅 bump `session_state = 0 (Active)` 的设备；已被 Kicked / Revoked 的设备不受影响。
    pub async fn bump_user_sessions(&self, user_id: u64) -> Result<usize> {
        let mut edit = crate::regional::device::Edit::begin(&self.db_pool, user_id).await?;
        let now = chrono::Utc::now().timestamp_millis();

        let result = sqlx::query!(
            r#"
            UPDATE privchat_devices
            SET
                session_version = session_version + 1,
                updated_at = $1
            WHERE user_id = $2 AND session_state = 0
            "#,
            now,
            user_id as i64,
        )
        .execute(&mut *edit.tx)
        .await
        .map_err(|e| ServerError::Database(format!("bump session 失败: {}", e)))?;
        edit.finish().await?;

        let count = result.rows_affected() as usize;
        info!(
            "✅ user 全设备 session_version bumped: user_id={}, devices_affected={}",
            user_id, count
        );

        Ok(count)
    }

    /// 撤销所有设备（用于密码修改、账号注销等）
    pub async fn revoke_all_devices(&self, user_id: u64, reason: &str) -> Result<usize> {
        let mut edit = crate::regional::device::Edit::begin(&self.db_pool, user_id).await?;
        let now = chrono::Utc::now().timestamp_millis();

        let result = sqlx::query!(
            r#"
            UPDATE privchat_devices
            SET 
                session_version = session_version + 1,
                session_state = 3,
                kicked_at = $1,
                kicked_reason = $2,
                updated_at = $1
            WHERE user_id = $3 AND session_state = 0
            "#,
            now,
            reason,
            user_id as i64,
        )
        .execute(&mut *edit.tx)
        .await
        .map_err(|e| ServerError::Database(format!("撤销设备失败: {}", e)))?;
        edit.finish().await?;

        let count = result.rows_affected() as usize;

        info!(
            "✅ 所有设备已撤销: user={}, count={}, reason={}",
            user_id, count, reason
        );

        Ok(count)
    }

    /// 显式恢复一台设备（后台「解除封禁」用）。
    ///
    /// **与 [`register_or_update_device`] 的分工**：重新登录导致的恢复在那边的 upsert
    /// 里就地完成，不走这里——登录是热路径，为一次状态归零多跑一条 UPDATE 不值得，
    /// 而且分两步做就有中间态。
    ///
    /// 这个接口留给「不重新登录也要放行」的场景：解除风控冻结(Frozen)、
    /// 通过二次验证(PendingVerify)。它**不判**当前状态，调用方自己决定该不该放行。
    ///
    /// 注意：目前后台还没有对应入口，所以暂时没有调用方。曾经 [`can_reactivate`]
    /// 和本函数都无人调用，导致「设计上有恢复能力、实现上一次也没执行过」——
    /// 被踢或被撤销的设备就此永久报废。要再加恢复入口时，从这里接。
    #[allow(dead_code)]
    pub async fn reactivate_device(&self, user_id: u64, device_id: &str) -> Result<()> {
        let mut edit = crate::regional::device::Edit::begin(&self.db_pool, user_id).await?;
        let device_uuid = parse_device_id(device_id)?;

        let now = chrono::Utc::now().timestamp_millis();

        sqlx::query!(
            r#"
            UPDATE privchat_devices
            SET 
                session_state = 0,
                kicked_at = NULL,
                kicked_by_device_id = NULL,
                kicked_reason = NULL,
                updated_at = $1
            WHERE user_id = $2 AND device_id = $3
            "#,
            now,
            user_id as i64,
            device_uuid,
        )
        .execute(&mut *edit.tx)
        .await
        .map_err(|e| ServerError::Database(format!("重新激活设备失败: {}", e)))?;
        edit.finish().await?;

        info!("✅ 设备已重新激活: user={}, device={}", user_id, device_id);

        Ok(())
    }

    // =====================================================
    // 基础设备管理方法
    // =====================================================

    /// 注册新设备或更新现有设备
    ///
    /// 返回 `(created, session_version)`：
    /// - `created = true`  本次新建设备记录
    /// - `created = false` 复用已有设备记录（仅更新 device_name / app_version 等元数据）
    /// - `session_version` 为当前设备最新版本号（不会在此接口被 bump）
    ///
    /// `(xmax = 0)` 是 PostgreSQL `INSERT ... ON CONFLICT` 中区分新行和更新行的常用技巧。
    pub async fn register_or_update_device(&self, device: &Device) -> Result<(bool, i64)> {
        let mut edit = crate::regional::device::Edit::begin(&self.db_pool, device.user_id).await?;
        let device_uuid = parse_device_id(&device.device_id)?;

        let now = chrono::Utc::now();

        let row = sqlx::query!(
            r#"
            INSERT INTO privchat_devices (
                device_id, user_id, device_type, device_name, device_model,
                os_version, app_version, session_version, session_state,
                last_active_at, last_ip, created_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, 1, 0, $8, $9, $8)
            ON CONFLICT (user_id, device_id)
            DO UPDATE SET
                device_type = CASE WHEN EXCLUDED.device_type = 'ohos' THEN 'ohos'
                                   ELSE privchat_devices.device_type END,
                device_name = EXCLUDED.device_name,
                device_model = EXCLUDED.device_model,
                os_version = EXCLUDED.os_version,
                app_version = EXCLUDED.app_version,
                last_active_at = EXCLUDED.last_active_at,
                last_ip = EXCLUDED.last_ip,
                -- 同一用户在同一设备上重新登录 = 之前那次会话作废。
                --
                -- 退出登录时客户端会通知服务端 bump 一次（account/auth/logout），但那个通知
                -- 是尽力而为的：网络断了、进程被杀、应用被划掉，服务端就永远收不到，
                -- 旧 access/refresh token 一直有效到自然过期。不 bump 的话，重新登录发下来的
                -- 新 token 与旧 token 带着**同一个** session_version，旧的照样验得过——
                -- 丢一次登出通知就等于那台设备上的旧凭证永久续命。
                --
                -- 这里 +1 让「重新登录」自己把上一次会话收掉，登出通知丢了也能自愈。
                -- 只在 conflict 分支执行：新建设备走 VALUES 的 1，不受影响。
                session_version = privchat_devices.session_version + 1,
                -- 重新登录 = Kicked / Revoked 的解除条件，在这里恢复。
                --
                -- 漏了这一句的后果不是「少恢复一次」，而是**设备永久报废**：device_id 来自
                -- 设备指纹，同一台机器每次登录都是同一个 id，走的都是这个 conflict 分支。
                -- 状态一旦置为非 0 就再没有任何地方会改回去，用户此后每次都是
                -- 「HTTP 登录成功、IM 连接被拒」，只能靠换设备。线上真出过：
                -- 一台设备 session_version 涨到 17（登录十几次）而 state 始终是 3。
                --
                -- 只恢复 Kicked(1) / Revoked(3)，因为**重新登录本身就是它们的解除条件**
                -- （Revoked 的定义就是「密码修改等场景，必须重新登录」）。
                -- Frozen(2) / PendingVerify(4) 的解除条件是风控放行与二次验证，
                -- 让重新登录顺手解掉，等于谁被风控冻结都只要退出重进就能绕过。
                session_state = CASE
                    WHEN privchat_devices.session_state IN (1, 3) THEN 0
                    ELSE privchat_devices.session_state
                END,
                -- 连同踢出痕迹一起清掉。只改 state 会留下「状态正常，但踢出原因还写着
                -- admin manual」的记录，后台看着像还被封着，排查时又要多绕一圈。
                kicked_at = CASE
                    WHEN privchat_devices.session_state IN (1, 3) THEN NULL
                    ELSE privchat_devices.kicked_at
                END,
                kicked_by_device_id = CASE
                    WHEN privchat_devices.session_state IN (1, 3) THEN NULL
                    ELSE privchat_devices.kicked_by_device_id
                END,
                kicked_reason = CASE
                    WHEN privchat_devices.session_state IN (1, 3) THEN NULL
                    ELSE privchat_devices.kicked_reason
                END
            RETURNING (xmax = 0) AS created, session_version
            "#,
            device_uuid,
            device.user_id as i64,
            device.device_type.as_str(),
            device.device_info.device_name,
            device.device_info.device_model,
            device.device_info.os_version,
            device.device_info.app_version,
            now.timestamp_millis(),
            device.ip_address,
        )
        .fetch_one(&mut *edit.tx)
        .await
        .map_err(|e| ServerError::Database(format!("注册设备失败: {}", e)))?;
        edit.finish().await?;
        if crate::regional::enabled() {
            // Observation only. Never replay an old IP or overwrite a newer login.
            if let Err(error) = sqlx::query("UPDATE privchat_devices SET last_active_at=$1,last_ip=$2
                WHERE user_id=$3 AND device_id=$4 AND session_version=$5 AND session_state=0
                AND (last_active_at IS NULL OR last_active_at <= $1)")
                .bind(now.timestamp_millis()).bind(&device.ip_address).bind(device.user_id as i64)
                .bind(device_uuid).bind(row.session_version).execute(&*self.db_pool).await {
                warn!("device activity update failed: {error}");
            }
        }

        let created = row.created.unwrap_or(false);
        let session_version = row.session_version;

        info!(
            "✅ 设备已{}: device_id={}, session_version={}",
            if created { "新建" } else { "更新" },
            device.device_id,
            session_version
        );

        Ok((created, session_version))
    }

    /// 获取设备信息和会话版本
    pub async fn get_device_with_version(
        &self,
        user_id: u64,
        device_id: &str,
    ) -> Result<Option<(String, i64)>> {
        let device_uuid = parse_device_id(device_id)?;

        Ok(self.session(user_id, device_uuid).await?
            .map(|(version, _)| (device_uuid.to_string(), version)))
    }

    /// 获取用户的所有设备
    pub async fn get_user_devices(&self, user_id: u64) -> Result<Vec<DeviceItem>> {
        let owner = i64::try_from(user_id).ok().filter(|id| *id > 0)
            .ok_or_else(|| ServerError::BadRequest("invalid device owner".into()))?;
        let unavailable = || ServerError::ServiceUnavailable("device list unavailable".into());
        let devices = {
            let _guard = crate::regional::device_session_view().await.map_err(|_| unavailable())?;
            let reads = privchat_logic::channel::entities::Reads {
                pool: self.pool(),
                remote: self.session_reader.get().map(|view| {
                    privchat_internal::directory_link::moderation::Remote {
                        view,
                        trace: crate::context::current_trace_id().unwrap_or_else(Uuid::new_v4),
                    }
                }),
            };
            reads.device_list(owner).await.map_err(|_| unavailable())?
        };

        let items: Vec<DeviceItem> = devices
            .into_iter()
            .map(|d| {
                let device_type: DeviceType = DeviceType::from_str(&d.device_type);
                DeviceItem {
                    device_id: d.device_id.to_string(),
                    device_name: d.device_name.unwrap_or_default(),
                    device_model: d.device_model.unwrap_or_default(),
                    app_id: d.app_version.unwrap_or_default(),
                    device_type,
                    last_active_at: chrono::DateTime::from_timestamp_millis(
                        d.last_active_at.unwrap_or(0),
                    )
                    .unwrap_or_else(|| Utc::now()),
                    created_at: chrono::DateTime::from_timestamp_millis(d.created_at)
                        .unwrap_or_else(|| Utc::now()),
                    ip_address: d.last_ip.unwrap_or_default(),
                    is_current: false,
                }
            })
            .collect();

        Ok(items)
    }

    /// 更新设备最后活跃时间
    pub async fn update_last_active(&self, user_id: u64, device_id: &str, ip: &str) -> Result<()> {
        let device_uuid = parse_device_id(device_id)?;

        let now = chrono::Utc::now().timestamp_millis();

        sqlx::query!(
            r#"
            UPDATE privchat_devices
            SET last_active_at = $1, last_ip = $2
            WHERE user_id = $3 AND device_id = $4
            "#,
            now,
            ip,
            user_id as i64,
            device_uuid,
        )
        .execute(&*self.db_pool)
        .await
        .map_err(|e| ServerError::Database(format!("更新活跃时间失败: {}", e)))?;

        debug!("更新设备活跃时间: device_id={}", device_id);

        Ok(())
    }

    // =====================================================
    // 管理 API 方法
    // =====================================================

    /// 获取设备列表（管理 API）
    pub async fn list_devices_admin(
        &self,
        page: u32,
        page_size: u32,
        user_id_filter: Option<u64>,
    ) -> Result<(Vec<DeviceItem>, u32)> {
        let offset = (page - 1) * page_size;

        let devices = if let Some(user_id) = user_id_filter {
            // 查询指定用户的设备
            self.get_user_devices(user_id).await?
        } else {
            // 查询所有设备（分页）
            let device_rows = sqlx::query!(
                r#"
            SELECT 
                device_id,
                user_id,
                device_name,
                device_model,
                device_type,
                app_version,
                session_state as "session_state: i16",
                last_active_at,
                last_ip as ip_address,
                created_at
            FROM privchat_devices
            ORDER BY last_active_at DESC
            LIMIT $1 OFFSET $2
                "#,
                page_size as i64,
                offset as i64,
            )
            .fetch_all(&*self.db_pool)
            .await
            .map_err(|e| ServerError::Database(format!("查询设备列表失败: {}", e)))?;

            device_rows
                .into_iter()
                .map(|d| {
                    let device_type = DeviceType::from_str(&d.device_type);
                    DeviceItem {
                        device_id: d.device_id.to_string(),
                        device_name: d.device_name.unwrap_or_default(),
                        device_model: d.device_model.unwrap_or_default(),
                        app_id: d.app_version.unwrap_or_default(), // 注意：数据库字段是 app_version
                        device_type,
                        last_active_at: chrono::DateTime::from_timestamp_millis(
                            d.last_active_at.unwrap_or(0),
                        )
                        .unwrap_or_else(|| Utc::now()),
                        created_at: chrono::DateTime::from_timestamp_millis(d.created_at)
                            .unwrap_or_else(|| Utc::now()),
                        ip_address: d.ip_address.unwrap_or_default(),
                        is_current: false,
                    }
                })
                .collect()
        };

        let total = if user_id_filter.is_some() {
            devices.len() as u32
        } else {
            let result = sqlx::query!(
                r#"
                SELECT COUNT(*) as count
                FROM privchat_devices
                "#
            )
            .fetch_one(&*self.db_pool)
            .await
            .map_err(|e| ServerError::Database(format!("统计设备数失败: {}", e)))?;
            result.count.unwrap_or(0) as u32
        };

        Ok((devices, total))
    }

    /// 获取设备详情（管理 API）
    pub async fn get_device_admin(&self, device_id: &str) -> Result<DeviceItem> {
        let device_uuid = parse_device_id(device_id)?;

        let device = sqlx::query!(
            r#"
            SELECT 
                device_id,
                user_id,
                device_name,
                device_model,
                device_type,
                app_version,
                session_state as "session_state: i16",
                session_version,
                last_active_at,
                last_ip as ip_address,
                created_at
            FROM privchat_devices
            WHERE device_id = $1
            LIMIT 1
            "#,
            device_uuid,
        )
        .fetch_optional(&*self.db_pool)
        .await
        .map_err(|e| ServerError::Database(format!("查询设备详情失败: {}", e)))?;

        let device =
            device.ok_or_else(|| ServerError::NotFound(format!("设备 {} 不存在", device_id)))?;

        let device_type = DeviceType::from_str(&device.device_type);

        Ok(DeviceItem {
            device_id: device.device_id.to_string(),
            device_name: device.device_name.unwrap_or_default(),
            device_model: device.device_model.unwrap_or_default(),
            app_id: device.app_version.unwrap_or_default(), // 注意：数据库字段是 app_version
            device_type,
            last_active_at: chrono::DateTime::from_timestamp_millis(
                device.last_active_at.unwrap_or(0),
            )
            .unwrap_or_else(|| Utc::now()),
            created_at: chrono::DateTime::from_timestamp_millis(device.created_at)
                .unwrap_or_else(|| Utc::now()),
            ip_address: device.ip_address.unwrap_or_default(),
            is_current: false,
        })
    }
}

impl DeviceType {
    pub fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "ios" => Self::IOS,
            "android" => Self::Android,
            "macos" => Self::MacOS,
            "windows" => Self::Windows,
            "linux" => Self::Linux,
            "ohos" | "harmonyos" => Self::HarmonyOS,
            "mobile" => Self::Mobile,
            "desktop" => Self::Desktop,
            "web" => Self::Web,
            _ => Self::Unknown,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::IOS => "ios",
            Self::Android => "android",
            Self::MacOS => "macos",
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::HarmonyOS => "ohos",
            Self::Mobile => "mobile",
            Self::Desktop => "desktop",
            Self::Web => "web",
            Self::Unknown => "unknown",
        }
    }
}

#[cfg(test)]
mod tests {
    // TODO: 添加集成测试（需要测试数据库）
}
