//! Refresh commands never contain signed bearer tokens.
use super::{Mutation, Refresh, Target};
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};

#[derive(Serialize, Deserialize, Debug, Clone, sqlx::FromRow)]
pub struct RefreshTokenRecord {
    pub jti: String,
    pub user_id: i64,
    pub device_id: String,
    pub token_hash: String,
    pub session_version: i64,
    pub expires_at: i64,
    pub revoked_at: Option<i64>,
    pub revoke_reason: Option<String>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

impl RefreshTokenRecord {
    /// 是否已 revoke（`revoked_at` 非 NULL）。
    pub fn is_revoked(&self) -> bool {
        self.revoked_at.is_some()
    }

    /// 是否过期（按 unix ms 比较）。
    pub fn is_expired(&self, now_ms: i64) -> bool {
        now_ms >= self.expires_at
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
pub enum Selector {
    Id(String),
    Hash(String),
    User(i64, Option<String>),
}

#[derive(Serialize, Deserialize, PartialEq)]
pub enum Command {
    Lookup(String),
    Issue {
        user: i64,
        jti: String,
        device: String,
        hash: String,
        session: i64,
        expires: i64,
        at: i64,
    },
    Touch {
        jti: String,
        at: i64,
    },
    Revoke {
        target: Selector,
        reason: String,
        at: i64,
    },
}

#[derive(Default, Serialize, Deserialize)]
pub struct Reply {
    pub row: Option<RefreshTokenRecord>,
    pub count: u64,
    pub image: Option<Refresh>,
}

fn digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn id(s: &str) -> bool {
    (1..=64).contains(&s.len())
}

impl Command {
    fn check(&self) -> Result<()> {
        let valid = match self {
            Self::Lookup(jti) => id(jti),
            Self::Issue {
                user,
                jti,
                device,
                hash,
                session,
                expires,
                at,
            } => {
                *user > 0
                    && id(jti)
                    && (1..=128).contains(&device.len())
                    && digest(hash)
                    && *session > 0
                    && *at > 0
                    && expires > at
            }
            Self::Touch { jti, at } => id(jti) && *at > 0,
            Self::Revoke { target, reason, at } => {
                *at > 0
                    && reason.chars().count() <= 128
                    && match target {
                        Selector::Id(jti) => id(jti),
                        Selector::Hash(hash) => digest(hash),
                        Selector::User(user, device) => {
                            *user > 0
                                && device.as_ref().is_none_or(|d| (1..=128).contains(&d.len()))
                        }
                    }
            }
        };
        ensure!(valid, "invalid refresh command");
        Ok(())
    }

    async fn write(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Reply> {
        self.check()?;
        let result = match self {
            Self::Lookup(_) => anyhow::bail!("lookup on refresh writer"),
            Self::Issue { user, jti, device, hash, session, expires, at } => {
                let uuid = super::parse_canonical(device).ok_or_else(|| anyhow::anyhow!("invalid refresh device"))?;
                sqlx::query(
                    "INSERT INTO privchat_refresh_tokens(jti,user_id,device_id,token_hash,session_version,expires_at,created_at)
                     SELECT $1,$2,$3,$4,$5,$6,$7 FROM privchat_devices
                     WHERE user_id=$2 AND device_id=$8 AND session_version=$5 AND session_state=0 FOR SHARE")
                    .bind(jti).bind(user).bind(device).bind(hash).bind(session).bind(expires)
                    .bind(at).bind(uuid).execute(&mut **tx).await?
            }
            Self::Touch { jti, at } => {
                sqlx::query("UPDATE privchat_refresh_tokens r SET last_used_at=GREATEST(r.last_used_at,$1)
                    FROM privchat_devices d WHERE r.jti=$2 AND r.revoked_at IS NULL AND r.expires_at>$1
                    AND d.user_id=r.user_id AND d.device_id::text=r.device_id
                    AND d.session_version=r.session_version AND d.session_state=0")
                    .bind(at).bind(jti).execute(&mut **tx).await?
            }
            Self::Revoke { target, reason, at } => {
                let (jti, hash, user, device) = match target {
                    Selector::Id(s) => (Some(s), None, None, None),
                    Selector::Hash(s) => (None, Some(s), None, None),
                    Selector::User(u, d) => (None, None, Some(*u), d.as_ref()),
                };
                sqlx::query("UPDATE privchat_refresh_tokens SET revoked_at=$1,revoke_reason=$2 WHERE revoked_at IS NULL AND
                    (jti=$3 OR token_hash=$4 OR (user_id=$5 AND ($6::text IS NULL OR device_id=$6)))")
                    .bind(at).bind(reason).bind(jti).bind(hash).bind(user).bind(device).execute(&mut **tx).await?
            }
        };
        let reply = Reply {
            count: result.rows_affected(),
            ..Default::default()
        };
        reply.check(self, false)?;
        Ok(reply)
    }

    async fn plan(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Reply> {
        let (user, at, count, change) = match self {
            Self::Lookup(_) => anyhow::bail!("lookup on refresh planner"),
            Self::Issue {
                user,
                jti,
                device,
                hash,
                session,
                expires,
                at,
            } => (
                *user,
                *at,
                1,
                Mutation::Issue {
                    jti: jti.clone(),
                    device: device.clone(),
                    hash: hash.clone(),
                    session: *session,
                    expires: *expires,
                },
            ),
            Self::Touch { jti, at } => (
                super::owner(tx, jti).await?,
                *at,
                1,
                Mutation::Used { jti: jti.clone() },
            ),
            Self::Revoke { target, reason, at } => {
                let selector = match target {
                    Selector::Id(s) => Target::Id(s),
                    Selector::Hash(s) => Target::Hash(s),
                    Selector::User(user, device) => Target::User(*user, device.as_deref()),
                };
                let Some((user, n, change)) = super::revocation(tx, selector, reason).await? else {
                    return Ok(Reply::default());
                };
                (user, *at, n, change)
            }
        };
        let image = super::prepare(tx, user, at, count, change).await?;
        image.validate()?;
        image.persist(tx).await?;
        Ok(Reply {
            count,
            image: Some(image),
            row: None,
        })
    }
}

impl Reply {
    fn check(&self, q: &Command, regional: bool) -> Result<()> {
        if let Command::Lookup(jti) = q {
            ensure!(
                self.image.is_none()
                    && self.count == 0
                    && self
                        .row
                        .as_ref()
                        .is_none_or(|r| r.jti == *jti && digest(&r.token_hash)),
                "invalid refresh lookup"
            );
            return Ok(());
        }
        ensure!(
            self.row.is_none() && self.image.is_some() == (regional && self.count != 0),
            "invalid refresh result"
        );
        match q {
            Command::Revoke {
                target: Selector::User(..),
                ..
            } => {}
            Command::Revoke { .. } => ensure!(self.count <= 1, "invalid revocation count"),
            _ => ensure!(self.count == 1, "refresh token unavailable"),
        }
        let Some(image) = &self.image else {
            return Ok(());
        };
        image.validate()?;
        let valid = match (q, &image.change) {
            (
                Command::Issue {
                    user,
                    jti,
                    device,
                    hash,
                    session,
                    expires,
                    at,
                },
                Mutation::Issue {
                    jti: j,
                    device: d,
                    hash: h,
                    session: s,
                    expires: e,
                },
            ) => {
                image.user == *user
                    && image.at == *at
                    && (jti, device, hash, session, expires) == (j, d, h, s, e)
            }
            (Command::Touch { jti, at }, Mutation::Used { jti: j }) => jti == j && image.at == *at,
            (
                Command::Revoke { target, reason, at },
                Mutation::Revoke {
                    jti,
                    device,
                    reason: r,
                },
            ) => {
                image.at == *at
                    && reason == r
                    && match target {
                        Selector::Id(s) => jti.as_ref() == Some(s),
                        Selector::Hash(_) => jti.as_ref().is_some_and(|j| id(j)),
                        Selector::User(u, d) => image.user == *u && jti.is_none() && device == d,
                    }
            }
            _ => false,
        };
        ensure!(
            valid && image.affected == self.count,
            "refresh image mismatch"
        );
        Ok(())
    }
}

pub async fn execute(pool: &PgPool, q: &Command, regional: bool) -> Result<Reply> {
    q.check()?;
    if let Command::Lookup(jti) = q {
        let row=sqlx::query_as::<_,RefreshTokenRecord>("SELECT jti,user_id,device_id,token_hash,session_version,expires_at,revoked_at,revoke_reason,created_at,last_used_at FROM privchat_refresh_tokens WHERE jti=$1")
            .bind(jti).fetch_optional(pool).await?;
        let reply = Reply {
            row,
            ..Default::default()
        };
        reply.check(q, false)?;
        return Ok(reply);
    }
    let mut tx = pool.begin().await?;
    if !regional {
        let reply = q.write(&mut tx).await?;
        tx.commit().await?;
        return Ok(reply);
    }
    let reply = q.plan(&mut tx).await?;
    tx.rollback().await?;
    reply.check(q, true)?;
    Ok(reply)
}

#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(16384)
        .reject_trailing_bytes()
}

#[cfg(feature = "directory-link")]
pub(crate) async fn standalone(tx: &mut Transaction<'_, Postgres>, data: &[u8]) -> Result<Vec<u8>> {
    let q: Command = codec().deserialize(data)?;
    let reply = q.write(tx).await?;
    Ok(codec().serialize(&(99u8, q, reply))?)
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, data: &[u8], method: u8) -> Result<Vec<u8>> {
    let q: Command = codec().deserialize(data)?;
    ensure!(
        method
            == if matches!(q, Command::Lookup(_)) {
                98
            } else {
                100
            },
        "invalid refresh operation"
    );
    let reply = execute(pool, &q, method == 100).await?;
    Ok(codec().serialize(&(method, q, reply))?)
}

#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    q: &Command,
    regional: bool,
) -> Result<Reply> {
    q.check()?;
    let method = if matches!(q, Command::Lookup(_)) {
        98
    } else if regional {
        100
    } else {
        99
    };
    let bytes = link.refresh(&codec().serialize(q)?, method).await?;
    let (kind, echo, reply): (u8, Command, Reply) = codec().deserialize(&bytes)?;
    ensure!(kind == method && echo == *q, "refresh command mismatch");
    reply.check(q, regional)?;
    Ok(reply)
}

#[cfg(all(test, feature = "directory-link"))]
#[test]
fn reject_wrong_refresh_reply_or_invalid_wire() -> Result<()> {
    let cmd = Command::Touch {
        jti: "abc".into(),
        at: 10,
    };
    let mut bytes = codec().serialize(&cmd)?;
    bytes.push(0);
    assert!(codec().deserialize::<Command>(&bytes).is_err());
    let mut reply = Reply::default();
    assert!(reply.check(&cmd, false).is_err());
    reply.count = 1;
    assert!(reply.check(&cmd, true).is_err());
    assert!(reply.check(&Command::Lookup("abc".into()), false).is_err());
    reply.image = Some(Refresh(privchat_internal::identity_record::Refresh {
        user: 1,
        at: 10,
        id: uuid::Uuid::new_v4(),
        prior: None,
        affected: 1,
        change: Mutation::Used { jti: "def".into() },
    }));
    assert!(reply.check(&cmd, true).is_err());
    reply.check(
        &Command::Touch {
            jti: "def".into(),
            at: 10,
        },
        true,
    )?;
    assert!(reply
        .check(
            &Command::Touch {
                jti: "def".into(),
                at: 11
            },
            true
        )
        .is_err());
    assert!(Command::Revoke {
        target: Selector::Hash("invalid".into()),
        at: 1,
        reason: String::new()
    }
    .check()
    .is_err());
    Ok(())
}

#[cfg(feature = "directory-link")]
pub(crate) async fn check_permissions(pool: &PgPool, regional: bool) -> Result<()> {
    let tokens: bool = sqlx::query_scalar(
        "SELECT has_table_privilege('privchat_refresh_tokens','SELECT')
        AND (SELECT bool_and(has_column_privilege('privchat_refresh_tokens',col,'INSERT'))
             FROM unnest(ARRAY['jti','user_id','device_id','token_hash','session_version','expires_at','created_at']) AS col)
        AND (SELECT bool_and(has_column_privilege('privchat_refresh_tokens',col,'UPDATE'))
             FROM unnest(ARRAY['last_used_at','revoked_at','revoke_reason']) AS col)"
    ).fetch_one(pool).await?;
    ensure!(tokens, "refresh token permissions missing");
    if regional {
        let heads: bool = sqlx::query_scalar(
            "SELECT has_table_privilege('privchat_refresh_heads','SELECT')
             AND has_column_privilege('privchat_refresh_heads','user_id','INSERT')
             AND has_column_privilege('privchat_refresh_heads','operation_id','INSERT')
             AND has_column_privilege('privchat_refresh_heads','operation_id','UPDATE')"
        ).fetch_one(pool).await?;
        ensure!(heads, "refresh planning permissions missing");
    }
    Ok(())
}
