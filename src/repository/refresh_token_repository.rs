// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0.

//! `privchat_refresh_tokens` 表 DAO（spec TOKEN_UNIFICATION_SPEC v1.3 §11.2）。
//!
use crate::regional;
use anyhow::Result;
pub use privchat_logic::identity::refresh::store::RefreshTokenRecord;
use privchat_logic::identity::refresh::store::{Command, Selector};
use privchat_logic::identity::sessions::Sessions;
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// 计算 refresh JWT 的 SHA-256 hex（lowercase）作为 `token_hash`。
pub fn hash_refresh_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

#[derive(Clone)]
pub struct RefreshTokenRepository {
    pub(crate) sessions: Arc<Sessions>,
}

impl RefreshTokenRepository {
    pub fn new(sessions: Arc<Sessions>) -> Self {
        Self { sessions }
    }

    /// 插入一条 refresh token 记录（spec §11.2 phase A）。
    ///
    /// `token` 是签好的 refresh JWT 明文，本方法**只**取它的 SHA-256 hex 落库；
    /// 调用方拿到 `Ok(())` 后**必须**用同一字符串返给客户端，server 端不再持有明文。
    pub async fn insert(
        &self,
        jti: &str,
        user_id: u64,
        device_id: &str,
        token: &str,
        session_version: i64,
        expires_at_ms: i64,
        created_at_ms: i64,
    ) -> Result<()> {
        self.change(Command::Issue {
            user: user_id.try_into()?,
            jti: jti.into(),
            device: device_id.into(),
            hash: hash_refresh_token(token),
            session: session_version,
            expires: expires_at_ms,
            at: created_at_ms,
        })
        .await?;
        Ok(())
    }

    /// 仅按 `jti` 查找记录；不过滤 revoked / expired，由调用方判断。
    pub async fn find_by_jti(&self, jti: &str) -> Result<Option<RefreshTokenRecord>> {
        let _guard = regional::device_session_view().await?;
        let result = self.execute(Command::Lookup(jti.into()), false).await?;
        Ok(result.row)
    }

    /// 标记 refresh 已使用（`last_used_at = now_ms`）；非 rotation 路径下用。
    pub async fn touch_last_used(&self, jti: &str, now_ms: i64) -> Result<()> {
        self.change(Command::Touch {
            jti: jti.into(),
            at: now_ms,
        })
        .await?;
        Ok(())
    }

    /// 按 `jti` revoke。返回受影响行数（0 = miss / 已 revoke 不重复改）。
    pub async fn revoke_by_jti(&self, jti: &str, reason: &str, now_ms: i64) -> Result<u64> {
        self.change(Command::Revoke {
            target: Selector::Id(jti.into()),
            reason: reason.into(),
            at: now_ms,
        })
        .await
    }

    /// 按 `token_hash` revoke（调用方先 SHA-256 哈希明文 token）。
    pub async fn revoke_by_token_hash(
        &self,
        token_hash: &str,
        reason: &str,
        now_ms: i64,
    ) -> Result<u64> {
        self.change(Command::Revoke {
            target: Selector::Hash(token_hash.into()),
            reason: reason.into(),
            at: now_ms,
        })
        .await
    }

    /// 按 `(user_id, device_id)` revoke 该设备的全部活跃 refresh 记录。
    pub async fn revoke_by_user_device(
        &self,
        user_id: u64,
        device_id: &str,
        reason: &str,
        now_ms: i64,
    ) -> Result<u64> {
        self.change(Command::Revoke {
            target: Selector::User(user_id.try_into()?, Some(device_id.into())),
            reason: reason.into(),
            at: now_ms,
        })
        .await
    }

    /// 按 `user_id` revoke 全部活跃 refresh 记录（配合 `bumpSessions` 用）。
    pub async fn revoke_by_user(&self, user_id: u64, reason: &str, now_ms: i64) -> Result<u64> {
        self.change(Command::Revoke {
            target: Selector::User(user_id.try_into()?, None),
            reason: reason.into(),
            at: now_ms,
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_refresh_token_is_deterministic_lowercase_hex() {
        let h = hash_refresh_token("hello");
        // SHA256("hello") = 2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824
        assert_eq!(
            h,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        // 重复调用稳定
        assert_eq!(h, hash_refresh_token("hello"));
        // 长度固定 64 hex chars
        assert_eq!(h.len(), 64);
    }

    #[test]
    fn record_is_revoked_and_expired() {
        let mut r = RefreshTokenRecord {
            jti: "j".into(),
            user_id: 1,
            device_id: "d".into(),
            token_hash: "h".into(),
            session_version: 1,
            expires_at: 1000,
            revoked_at: None,
            revoke_reason: None,
            created_at: 0,
            last_used_at: None,
        };
        assert!(!r.is_revoked());
        assert!(!r.is_expired(999));
        assert!(r.is_expired(1000));
        assert!(r.is_expired(2000));

        r.revoked_at = Some(500);
        assert!(r.is_revoked());
    }
}
