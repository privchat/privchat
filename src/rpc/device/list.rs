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

use crate::rpc::error::{RpcError, RpcResult};
use crate::rpc::RpcServiceContext;
use serde_json::{json, Value};

fn device_type_label(raw: &str) -> &'static str {
    match raw.to_lowercase().as_str() {
        "ios" => "iOS",
        "android" => "Android",
        "windows" => "Windows",
        "macos" => "macOS",
        "web" => "Web",
        "linux" => "Linux",
        "ohos" | "harmonyos" => "HarmonyOS",
        "desktop" => "Desktop",
        "mobile" => "Mobile",
        _ => "Unknown",
    }
}

fn app_display_name(app_id: &str, device_type: &str, app_version: Option<&str>) -> String {
    let base = if app_id.contains("android") {
        "PrivChat Android"
    } else if app_id.contains("ohos") {
        "PrivChat HarmonyOS"
    } else if app_id.contains("ios") {
        "PrivChat iOS"
    } else if app_id.contains("windows") {
        "PrivChat Windows"
    } else if app_id.contains("macos") || app_id.contains("mac") {
        "PrivChat macOS"
    } else if app_id.contains("web") {
        "PrivChat Web"
    } else {
        match device_type_label(device_type) {
            "Android" => "PrivChat Android",
            "HarmonyOS" => "PrivChat HarmonyOS",
            "iOS" => "PrivChat iOS",
            "Windows" => "PrivChat Windows",
            "macOS" => "PrivChat macOS",
            "Web" => "PrivChat Web",
            _ => "PrivChat",
        }
    };
    match app_version {
        Some(v) if !v.trim().is_empty() => format!("{} {}", base, v.trim()),
        _ => base.to_string(),
    }
}

fn location_label(last_ip: Option<&str>) -> String {
    match last_ip {
        Some(ip) if !ip.trim().is_empty() => {
            // 当前未接入 IP 地理库，先返回占位，避免前端空值。
            if ip == "127.0.0.1"
                || ip == "::1"
                || ip.starts_with("192.168.")
                || ip.starts_with("10.")
            {
                "LAN / Local Network".to_string()
            } else {
                "Unknown".to_string()
            }
        }
        _ => "Unknown".to_string(),
    }
}

fn owner(session: &crate::rpc::RpcContext) -> RpcResult<i64> {
    let user_id = crate::rpc::get_current_user_id(session)?;
    i64::try_from(user_id)
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| RpcError::validation("Invalid device owner".to_string()))
}

/// device/list is always scoped to the authenticated RPC session.
pub async fn handle(ctx: &RpcServiceContext, session: &crate::rpc::RpcContext) -> RpcResult<Value> {
    let owner = owner(session)?;
    let user_id = owner as u64;
    let current_device_id = session
        .device_id
        .as_deref()
        .and_then(|id| uuid::Uuid::parse_str(id).ok());
    let unavailable = || RpcError::internal("查询设备列表失败".to_string());
    crate::regional::barrier()
        .await
        .map_err(|_| unavailable())?;
    let rows = ctx
        .channel_service
        .entity_reads()
        .device_list(owner)
        .await
        .map_err(|_| unavailable())?;

    let mut devices = Vec::with_capacity(rows.len());
    for row in rows {
        let device_id = row.device_id.to_string();
        let online = ctx
            .connection_manager
            .is_device_online(user_id, &device_id)
            .await;

        let d_type = device_type_label(&row.device_type).to_string();
        let app_name = app_display_name(&row.app_id, &row.device_type, row.app_version.as_deref());
        let location = location_label(row.last_ip.as_deref());
        let last_active_at_ms = row.last_active_at.unwrap_or(0);
        let last_active_at = chrono::DateTime::from_timestamp_millis(last_active_at_ms)
            .map(|dt| dt.timestamp_millis())
            .unwrap_or_default();
        let created_at = chrono::DateTime::from_timestamp_millis(row.created_at)
            .map(|dt| dt.timestamp_millis())
            .unwrap_or_default();

        devices.push(json!({
            // 显性字段（前端可直接展示）
            "device_id": device_id,
            "device_type": d_type,
            "device_name": row.device_model.clone().unwrap_or_else(|| row.device_name.clone().unwrap_or_else(|| "Unknown Device".to_string())),
            "app_name": app_name,
            "location": location,
            "online_status": if online { "Online" } else { "Offline" },
            "last_active_at": last_active_at,
            "is_current": current_device_id == Some(row.device_id),

            // 隐性字段（用于后续策略和管理）
            "meta": {
                "device_name_custom": row.device_name,
                "device_model": row.device_model,
                "device_type_raw": row.device_type,
                "app_id": row.app_id,
                "app_version": row.app_version,
                "os_version": row.os_version,
                "session_state": row.session_state,
                "session_version": row.session_version,
                "last_ip": row.last_ip,
                "last_active_at_ms": last_active_at_ms,
                "created_at": created_at,
                "created_at_ms": row.created_at
            }
        }));
    }

    Ok(json!({
        "devices": devices,
        "total": devices.len()
    }))
}

#[test]
fn device_list_requires_a_valid_session_owner() {
    use crate::rpc::RpcContext;
    assert!(owner(&RpcContext::new()).is_err());
    for id in ["", "0", "-1", "9223372036854775808"] {
        assert!(owner(&RpcContext::new().with_user_id(id.into())).is_err());
    }
    assert_eq!(
        owner(&RpcContext::new().with_user_id("71".into())).unwrap(),
        71
    );
}
