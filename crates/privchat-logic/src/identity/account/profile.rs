//! Self-service writes only expose the public profile, never the full user row.
use super::Account;
use anyhow::{ensure, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};

const MAX: u64 = 64 * 1024;
fn codec(limit: u64) -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(limit)
        .reject_trailing_bytes()
}

#[derive(Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub user: i64,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
}
#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub struct Profile {
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub updated_at: i64,
    pub sync_version: i64,
    previous: i64,
}
impl Request {
    fn check(&self) -> Result<()> {
        ensure!(
            self.user > 0 && (self.display_name.is_some() || self.avatar_url.is_some()),
            "invalid profile request"
        );
        if let Some(name) = &self.display_name {
            normalize_display_name(name).map_err(anyhow::Error::msg)?;
        }
        ensure!(
            self.avatar_url.as_ref().is_none_or(|s| !s.contains('\0')),
            "invalid avatar"
        );
        codec(MAX).serialized_size(self)?;
        Ok(())
    }
    fn field(value: &Option<String>) -> Option<&str> {
        value.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
    fn change(&self, p: &Profile) -> Result<Account> {
        ensure!(p.updated_at > 0, "invalid profile timestamp");
        let mut fields = serde_json::Map::new();
        fields.insert("sync_version".into(), p.sync_version.into());
        fields.insert("updated_at".into(), p.updated_at.into());
        for (key, value, stored) in [
            ("display_name", &self.display_name, &p.display_name),
            ("avatar_url", &self.avatar_url, &p.avatar_url),
        ] {
            if value.is_some() {
                ensure!(
                    Self::field(value) == stored.as_deref(),
                    "profile result mismatch"
                );
                fields.insert(key.into(), serde_json::to_value(stored)?);
            }
        }
        let delta = Account(privchat_internal::identity_record::Account {
            user: self.user,
            previous: Some(p.previous),
            fields,
        });
        delta.validate()?;
        Ok(delta)
    }
    async fn apply(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Option<Profile>> {
        self.check()?;
        let previous: Option<i64> = sqlx::query_scalar(
            "SELECT sync_version FROM privchat_users WHERE user_id=$1 FOR UPDATE",
        )
        .bind(self.user)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(previous) = previous else {
            return Ok(None);
        };
        let row=sqlx::query_as::<_,Profile>(
            "UPDATE privchat_users SET
             display_name=CASE WHEN $2 THEN $3 ELSE display_name END,
             avatar_url=CASE WHEN $4 THEN $5 ELSE avatar_url END, updated_at=now_millis()
             WHERE user_id=$1 RETURNING display_name,avatar_url,updated_at,sync_version,$6::bigint AS previous")
            .bind(self.user).bind(self.display_name.is_some()).bind(Self::field(&self.display_name))
            .bind(self.avatar_url.is_some()).bind(Self::field(&self.avatar_url)).bind(previous)
            .fetch_one(&mut **tx).await?;
        self.change(&row)?;
        Ok(Some(row))
    }
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
    plan: bool,
) -> Result<Vec<u8>> {
    let q: Request = codec(MAX).deserialize(data)?;
    let result = q.apply(tx).await?;
    Ok(codec(3 * MAX).serialize(&(q, plan, result))?)
}
#[cfg(feature = "directory-link")]
pub(crate) async fn preview(pool: &sqlx::PgPool, data: &[u8]) -> Result<Vec<u8>> {
    let mut tx = pool.begin().await?;
    let bytes = serve(&mut tx, data, true).await?;
    tx.rollback().await?;
    Ok(bytes)
}
impl crate::channel::entities::Reads<'_> {
    pub async fn own_profile(
        &self,
        q: Request,
        plan: bool,
    ) -> Result<Option<(Profile, Option<Account>)>> {
        q.check()?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let grant = if plan {
                None
            } else {
                Some(remote.view.projection_grant()?)
            };
            let bytes = remote.own_profile(&codec(MAX).serialize(&q)?, plan).await?;
            let (echo, mode, result): (Request, bool, Option<Profile>) =
                codec(3 * MAX).deserialize(&bytes)?;
            ensure!(q == echo && mode == plan, "profile echo mismatch");
            if let Some(g) = grant {
                ensure!(
                    remote.view.locally_ready() && g == remote.view.projection_grant()?,
                    "profile writer changed"
                )
            }
            return result
                .map(|p| {
                    let delta = q.change(&p)?;
                    Ok((p, plan.then_some(delta)))
                })
                .transpose();
        }
        let mut tx = self.pool()?.begin().await?;
        let result = q.apply(&mut tx).await?;
        codec(3 * MAX).serialized_size(&(&q, plan, &result))?;
        if plan {
            tx.rollback().await?
        } else {
            tx.commit().await?
        }
        result
            .map(|p| {
                let delta = if plan { Some(q.change(&p)?) } else { None };
                Ok((p, delta))
            })
            .transpose()
    }
}

/// 昵称上限。按**字符**算，不是字节：按字节算的话中文只能填三分之一。
pub const DISPLAY_NAME_MAX_CHARS: usize = 32;

/// 校验并归一化昵称。`Ok(None)` = 清空昵称。
pub fn normalize_display_name(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > DISPLAY_NAME_MAX_CHARS {
        return Err(format!(
            "昵称最多 {} 个字符（当前 {}）",
            DISPLAY_NAME_MAX_CHARS,
            trimmed.chars().count()
        ));
    }
    // 控制字符会把一行昵称变成多行、或在列表里伪造空白，UI 层挡不干净。
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("昵称不能包含控制字符".to_string());
    }
    Ok(Some(trimmed.to_string()))
}
