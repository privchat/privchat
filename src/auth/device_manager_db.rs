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

use crate::auth::device_id::parse_device_id;
use crate::auth::models::{Device, DeviceItem, DeviceType};
use crate::auth::{KickedDevice, SessionState, SessionVerifyResult};
use crate::error::{Result, ServerError};
use chrono::Utc;
use privchat_logic::channel::{
    device_list::{AdminDevice, AdminQuery},
    entities::Reads,
};
use privchat_logic::identity::device::command::{Action, Outcome};
use sqlx::PgPool;
use std::sync::Arc;
use tracing::{debug, warn};
use uuid::Uuid;

/// 设备管理服务（数据库版本）
pub struct DeviceManagerDb {
    db_pool: Arc<PgPool>,
    pub(crate) session_reader: std::sync::OnceLock<privchat_internal::directory_agent::View>,
}

impl DeviceManagerDb {
    /// 创建新的设备管理器
    pub fn new(db_pool: Arc<PgPool>) -> Self {
        Self {
            db_pool,
            session_reader: Default::default(),
        }
    }

    async fn session(&self, user_id: u64, device: Uuid) -> Result<Option<(i64, i16)>> {
        let user = i64::try_from(user_id)
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| ServerError::BadRequest("invalid session owner".into()))?;
        let unavailable = || ServerError::ServiceUnavailable("device session unavailable".into());
        let _guard = crate::regional::device_session_view()
            .await
            .map_err(|_| unavailable())?;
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
        let action = Action::KickOthers(parse_device_id(current_device_id)?, reason.into());
        match self
            .device_command(user_id, action, Utc::now().timestamp_millis())
            .await?
        {
            Outcome::Kicked(rows) => Ok(rows
                .into_iter()
                .map(|(id, device_name, device_type, version)| KickedDevice {
                    device_id: id.to_string(),
                    device_name,
                    device_type,
                    old_version: version - 1,
                    new_version: version,
                })
                .collect()),
            _ => Err(ServerError::ServiceUnavailable(
                "unexpected device result".into(),
            )),
        }
    }

    /// 踢出指定设备
    pub async fn kick_device(
        &self,
        user_id: u64,
        target_device_id: &str,
        kicked_by_device_id: Option<&str>,
        reason: &str,
    ) -> Result<()> {
        let action = Action::Kick(
            parse_device_id(target_device_id)?,
            kicked_by_device_id.map(parse_device_id).transpose()?,
            reason.into(),
        );
        match self
            .device_command(user_id, action, Utc::now().timestamp_millis())
            .await?
        {
            Outcome::Count(1) => Ok(()),
            Outcome::Count(0) => Err(ServerError::NotFound("设备不存在或已被踢出".into())),
            _ => Err(ServerError::ServiceUnavailable(
                "unexpected device result".into(),
            )),
        }
    }

    /// 递增设备会话版本（用于安全事件）
    pub async fn increment_session_version(
        &self,
        user_id: u64,
        device_id: &str,
        reason: &str,
    ) -> Result<i64> {
        let action = Action::Increment(parse_device_id(device_id)?, reason.into());
        match self
            .device_command(user_id, action, Utc::now().timestamp_millis())
            .await?
        {
            Outcome::Version(v) => Ok(v),
            _ => Err(ServerError::ServiceUnavailable(
                "unexpected device result".into(),
            )),
        }
    }

    /// A delayed logout must not invalidate a newer login on the same device.
    pub async fn logout_session(&self, user_id: u64, device_id: &str, version: i64) -> Result<()> {
        let action = Action::Logout(parse_device_id(device_id)?, version);
        match self
            .device_command(user_id, action, Utc::now().timestamp_millis())
            .await?
        {
            Outcome::Done => Ok(()),
            Outcome::InvalidVersion => {
                Err(ServerError::Unauthorized("invalid session version".into()))
            }
            _ => Err(ServerError::ServiceUnavailable(
                "unexpected device result".into(),
            )),
        }
    }

    /// v1.2 新增：bump 用户全部设备的 session_version（不改 session_state）。
    ///
    /// 用途：改密改手机后强制旧 IM token 失效，但用户可立即重新登录。
    /// 与 [`revoke_all_devices`] 的差别：本接口**不**把 `session_state` 改成 Revoked，
    /// 也**不**写 `kicked_at` / `kicked_reason`。
    ///
    /// 仅 bump `session_state = 0 (Active)` 的设备；已被 Kicked / Revoked 的设备不受影响。
    pub async fn bump_user_sessions(&self, user_id: u64) -> Result<usize> {
        let action = Action::Bump;
        match self
            .device_command(user_id, action, Utc::now().timestamp_millis())
            .await?
        {
            Outcome::Count(n) => Ok(n as usize),
            _ => Err(ServerError::ServiceUnavailable(
                "unexpected device result".into(),
            )),
        }
    }

    /// 撤销所有设备（用于密码修改、账号注销等）
    pub async fn revoke_all_devices(&self, user_id: u64, reason: &str) -> Result<usize> {
        let action = Action::Revoke(reason.into());
        match self
            .device_command(user_id, action, Utc::now().timestamp_millis())
            .await?
        {
            Outcome::Count(n) => Ok(n as usize),
            _ => Err(ServerError::ServiceUnavailable(
                "unexpected device result".into(),
            )),
        }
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
        let action = Action::Reactivate(parse_device_id(device_id)?);
        match self
            .device_command(user_id, action, Utc::now().timestamp_millis())
            .await?
        {
            Outcome::Done => Ok(()),
            _ => Err(ServerError::ServiceUnavailable(
                "unexpected device result".into(),
            )),
        }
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
        let id = parse_device_id(&device.device_id)?;
        let now = Utc::now().timestamp_millis();
        let action = Action::Register {
            id,
            kind: device.device_type.as_str().into(),
            name: device.device_info.device_name.clone(),
            model: device.device_info.device_model.clone(),
            os: device.device_info.os_version.clone(),
            app: device.device_info.app_version.clone(),
            ip: device.ip_address.clone(),
        };
        let Outcome::Registered(created, version) =
            self.device_command(device.user_id, action, now).await?
        else {
            return Err(ServerError::ServiceUnavailable(
                "unexpected registration result".into(),
            ));
        };
        if crate::regional::enabled() {
            let observation = Action::Observe(id, version, device.ip_address.clone());
            if self
                .device_command(device.user_id, observation, now)
                .await
                .is_err()
            {
                warn!("device activity update failed");
            }
        }
        Ok((created, version))
    }

    /// 获取设备信息和会话版本
    pub async fn get_device_with_version(
        &self,
        user_id: u64,
        device_id: &str,
    ) -> Result<Option<(String, i64)>> {
        let device_uuid = parse_device_id(device_id)?;

        Ok(self
            .session(user_id, device_uuid)
            .await?
            .map(|(version, _)| (device_uuid.to_string(), version)))
    }

    /// 获取用户的所有设备
    pub async fn get_user_devices(&self, user_id: u64) -> Result<Vec<DeviceItem>> {
        let owner = i64::try_from(user_id)
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| ServerError::BadRequest("invalid device owner".into()))?;
        let unavailable = || ServerError::ServiceUnavailable("device list unavailable".into());
        let devices = {
            let _guard = crate::regional::device_session_view()
                .await
                .map_err(|_| unavailable())?;
            self.device_reads()
                .device_list(owner)
                .await
                .map_err(|_| unavailable())?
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
        let id = parse_device_id(device_id)?;
        let now = Utc::now().timestamp_millis();
        if let Some((version, 0)) = self.session(user_id, id).await? {
            self.device_command(user_id, Action::Observe(id, version, ip.into()), now)
                .await?;
        }
        Ok(())
    }

    // =====================================================
    // 管理 API 方法
    // =====================================================

    fn device_reads(&self) -> Reads<'_> {
        Reads {
            pool: self.pool(),
            remote: self.session_reader.get().map(|view| {
                privchat_internal::directory_link::moderation::Remote {
                    view,
                    trace: crate::context::current_trace_id().unwrap_or_else(Uuid::new_v4),
                }
            }),
        }
    }

    async fn admin_devices(&self, query: AdminQuery) -> Result<(Vec<DeviceItem>, u32)> {
        let unavailable =
            || ServerError::ServiceUnavailable("device admin lookup unavailable".into());
        let _guard = crate::regional::device_session_view()
            .await
            .map_err(|_| unavailable())?;
        let (rows, total) = self
            .device_reads()
            .admin_devices(query)
            .await
            .map_err(|_| unavailable())?;
        Ok((rows.into_iter().map(admin_item).collect(), total))
    }

    pub async fn list_devices_admin(
        &self,
        page: u32,
        page_size: u32,
        user_id_filter: Option<u64>,
    ) -> Result<(Vec<DeviceItem>, u32)> {
        if let Some(user) = user_id_filter {
            let rows = self.get_user_devices(user).await?;
            let total = rows.len() as u32;
            return Ok((rows, total));
        }
        self.admin_devices(AdminQuery::Page(page, page_size)).await
    }

    pub async fn get_device_admin(&self, device_id: &str) -> Result<DeviceItem> {
        let id = parse_device_id(device_id)?;
        self.admin_devices(AdminQuery::Detail(*id.as_bytes()))
            .await?
            .0
            .pop()
            .ok_or_else(|| ServerError::NotFound(format!("设备 {} 不存在", device_id)))
    }
}

fn admin_item(device: AdminDevice) -> DeviceItem {
    DeviceItem {
        device_id: device.device_id.to_string(),
        device_name: device.device_name.unwrap_or_default(),
        device_model: device.device_model.unwrap_or_default(),
        app_id: device.app_version.unwrap_or_default(),
        device_type: DeviceType::from_str(&device.device_type),
        last_active_at: chrono::DateTime::from_timestamp_millis(device.last_active_at.unwrap_or(0))
            .unwrap_or_else(Utc::now),
        created_at: chrono::DateTime::from_timestamp_millis(device.created_at)
            .unwrap_or_else(Utc::now),
        ip_address: device.last_ip.unwrap_or_default(),
        is_current: false,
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
