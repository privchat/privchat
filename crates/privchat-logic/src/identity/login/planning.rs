//! Regional requests roll back their preview for Raft projection.
//! Standalone writes share the codec and run inside a fenced Logic transaction.
use super::{CreateLoginLogRequest, LoginAudit, LoginLog};
use anyhow::{ensure, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

const LIMIT: u64 = 64 * 1024;

// The existing JSON projection and WAL must retain native JSON values.
// Only the non-self-describing binary RPC needs a length-delimited JSON field.
pub(super) mod optional_json {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::Value;
    pub fn serialize<S: Serializer>(v: &Option<Value>, s: S) -> Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            return v.serialize(s);
        }
        v.as_ref().map(Value::to_string).serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
        if d.is_human_readable() {
            return Option::deserialize(d);
        }
        Option::<String>::deserialize(d)?
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Create(Box<CreateLoginLogRequest>),
    Notify { id: i64, method: String, at: i64 },
    QueueLogin(Box<CreateLoginLogRequest>),
    ClaimNotices,
}

#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub struct PendingNotice {
    pub log_id: i64,
    pub user_id: i64,
    pub device_type: String,
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    Login {
        row: Box<LoginLog>,
        created: bool,
    },
    Notification {
        user: i64,
        id: i64,
        method: String,
        at: i64,
        submit: bool,
    },
    Notices(Vec<PendingNotice>),
}

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_big_endian()
        .with_fixint_encoding()
        .with_limit(LIMIT)
        .reject_trailing_bytes()
}

impl Request {
    fn validate(&self) -> Result<()> {
        match self {
            Self::ClaimNotices => (),
            Self::Create(req) | Self::QueueLogin(req) => ensure!(
                req.user_id > 0 && !req.token_jti.is_empty() && req.token_jti.chars().count() <= 64,
                "invalid login identity"
            ),
            Self::Notify { id, method, at } => ensure!(
                *id > 0 && !method.is_empty() && *at > 0,
                "invalid notification"
            ),
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        Ok(codec().serialize(self)?)
    }

    pub fn decode_reply(&self, bytes: &[u8]) -> Result<Reply> {
        ensure!(bytes.len() <= LIMIT as usize, "oversize login reply");
        let reply: Reply = codec().deserialize(bytes)?;
        match (self, &reply) {
            (Self::ClaimNotices, Reply::Notices(rows)) => {
                ensure!(
                    rows.len() <= 16
                        && rows
                            .iter()
                            .all(|r| r.log_id > 0 && r.user_id > 0 && r.device_type.len() <= 128),
                    "invalid login notice batch"
                );
            }
            (Self::Create(req) | Self::QueueLogin(req), Reply::Login { row, created }) => {
                ensure!(
                    row.log_id > 0
                        && req.user_id == row.user_id
                        && req.device_id == row.device_id
                        && req.token_jti == row.token_jti,
                    "login identity changed"
                );
                if *created {
                    LoginAudit::Created(row.clone()).validate()?;
                    let expected = super::materialize(
                        (**req).clone(),
                        row.log_id,
                        row.created_at,
                        row.is_new_device,
                    )?;
                    ensure!(expected == **row, "login payload changed");
                }
            }
            (
                Self::Notify { id, method, at },
                Reply::Notification {
                    user,
                    id: key,
                    method: via,
                    at: time,
                    ..
                },
            ) => {
                ensure!(
                    *user > 0 && id == key && method == via && at == time,
                    "wrong login notification"
                );
            }
            _ => anyhow::bail!("wrong login reply"),
        }
        Ok(reply)
    }

    pub async fn execute(self, pool: &PgPool) -> Result<Reply> {
        ensure!(
            !matches!(self, Self::QueueLogin(_) | Self::ClaimNotices),
            "standalone only"
        );
        self.validate()?;
        let mut tx = pool.begin().await?;
        let answer = self.apply(&mut tx).await?;
        tx.rollback().await?;
        Ok(answer)
    }

    async fn apply(self, tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<Reply> {
        let (answer, change) = match self {
            Self::ClaimNotices => {
                let rows = sqlx::query_as::<_, PendingNotice>(
                    "WITH pending AS (
                       SELECT log_id FROM public.privchat_login_notices
                       WHERE due_at <= now_millis() ORDER BY due_at, log_id LIMIT 16 FOR UPDATE SKIP LOCKED
                     ), claimed AS (
                       UPDATE public.privchat_login_notices n SET due_at=now_millis()+30000
                       FROM pending p WHERE n.log_id=p.log_id RETURNING n.log_id
                     )
                     SELECT l.log_id,l.user_id,l.device_type FROM claimed
                     JOIN public.privchat_login_logs l USING(log_id)"
                ).fetch_all(&mut **tx).await?;
                return Ok(Reply::Notices(rows));
            }
            Self::Create(req) | Self::QueueLogin(req) => {
                let (row, created) = super::plan(tx, *req).await?;
                let change = created.then(|| LoginAudit::Created(Box::new(row.clone())));
                (
                    Reply::Login {
                        row: Box::new(row),
                        created,
                    },
                    change,
                )
            }
            Self::Notify { id, method, at } => {
                let row = super::lock(tx, id).await?;
                let user = row.user_id;
                let change = LoginAudit::Notified {
                    user,
                    id,
                    method: method.clone(),
                    at,
                };
                // Persist also verifies an existing receipt is identical.
                (
                    Reply::Notification {
                        user,
                        id,
                        method,
                        at,
                        submit: !row.notification_sent,
                    },
                    Some(change),
                )
            }
        };
        if let Some(change) = change {
            change.validate()?;
            change.persist(tx).await?;
        }
        Ok(answer)
    }
}

#[cfg(feature = "directory-link")]
pub(crate) async fn write(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    data: &[u8],
) -> Result<Vec<u8>> {
    ensure!(data.len() <= LIMIT as usize, "oversize login write");
    let query: Request = codec().deserialize(data)?;
    query.validate()?;
    let enqueue = matches!(query, Request::QueueLogin(_));
    if let Request::Create(req) | Request::QueueLogin(req) = &query {
        super::standalone::lock_identity(tx, req).await?;
    }
    let reply = query.apply(tx).await?;
    match &reply {
        Reply::Login { row, created: true } if enqueue && row.is_new_device => {
            sqlx::query("INSERT INTO public.privchat_login_notices(log_id) VALUES($1)")
                .bind(row.log_id)
                .execute(&mut **tx)
                .await?;
        }
        Reply::Notification { id, .. } => {
            sqlx::query("DELETE FROM public.privchat_login_notices WHERE log_id=$1")
                .bind(id)
                .execute(&mut **tx)
                .await?;
        }
        _ => (),
    }
    Ok(codec().serialize(&reply)?)
}

// Only the transient retry deadline changes outside the Raft projection.
pub async fn claim_notices(pool: &PgPool) -> Result<Vec<u8>> {
    let mut tx = pool.begin().await?;
    let reply = codec().serialize(&Request::ClaimNotices.apply(&mut tx).await?)?;
    tx.commit().await?;
    Ok(reply)
}

pub async fn serve(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(data.len() <= LIMIT as usize, "oversize login plan");
    let query: Request = codec().deserialize(data)?;
    Ok(codec().serialize(&query.execute(pool).await?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;
    #[test]
    fn binary_plan_binds_response_and_preserves_json_projection() -> Result<()> {
        let req = CreateLoginLogRequest {
            user_id: 7,
            device_id: Uuid::new_v4(),
            token_jti: "fixture".into(),
            token_created_at: 11,
            device_type: "desktop".into(),
            device_name: None,
            device_model: None,
            os_version: None,
            app_id: "test".into(),
            app_version: None,
            ip_address: "::1".into(),
            user_agent: None,
            login_method: "test".into(),
            auth_source: None,
            status: 0,
            risk_score: 0,
            is_new_device: false,
            is_new_location: true,
            risk_factors: Some(vec!["test".into()]),
            metadata: Some(serde_json::json!({"a":[1,true]})),
        };
        let mut row = super::super::materialize(req.clone(), 5, 20, true)?;
        let value = serde_json::to_value(&row)?;
        assert_eq!(value["metadata"]["a"][0], 1);
        assert_eq!(value["risk_factors"][0], "test");
        assert_eq!(serde_json::from_value::<LoginLog>(value)?, row);
        let query = Request::Create(Box::new(req));
        let encode = |row| {
            codec().serialize(&Reply::Login {
                row: Box::new(row),
                created: true,
            })
        };
        let mut data = encode(row.clone())?;
        query.decode_reply(&data)?;
        for n in 0..data.len() {
            assert!(query.decode_reply(&data[..n]).is_err());
        }
        data.push(0);
        assert!(query.decode_reply(&data).is_err());
        row.ip_address = "192.0.2.1".into();
        assert!(query.decode_reply(&encode(row.clone())?).is_err());
        row.token_jti = "mismatch".into();
        assert!(query
            .decode_reply(&codec().serialize(&Reply::Login {
                row: Box::new(row),
                created: false
            })?)
            .is_err());
        let notify = Request::Notify {
            id: 5,
            method: "push".into(),
            at: 21,
        };
        let wrong = Reply::Notification {
            user: 7,
            id: 6,
            method: "push".into(),
            at: 21,
            submit: true,
        };
        assert!(notify.decode_reply(&codec().serialize(&wrong)?).is_err());
        assert!(query.decode_reply(&codec().serialize(&wrong)?).is_err());
        Ok(())
    }
}
