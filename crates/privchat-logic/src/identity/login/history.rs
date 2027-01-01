//! Administrative audit reads. Lists never load token identifiers or JSON metadata.
use super::LoginLog;
use anyhow::{ensure, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LoginLogQuery {
    pub user_id: Option<i64>,
    pub device_id: Option<Uuid>,
    pub ip_address: Option<String>,
    pub status: Option<i16>,
    pub start_time: Option<i64>,
    pub end_time: Option<i64>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, sqlx::FromRow, Serialize, Deserialize)]
pub struct Summary {
    pub log_id: i64,
    pub user_id: i64,
    pub device_id: Uuid,
    pub device_type: String,
    pub device_name: Option<String>,
    pub ip_address: String,
    pub status: i16,
    pub risk_score: i16,
    pub is_new_device: bool,
    pub is_new_location: bool,
    pub created_at: i64,
}

impl LoginLogQuery {
    fn select(&self, fields: &'static str) -> QueryBuilder<'_, Postgres> {
        let mut q = QueryBuilder::new("SELECT ");
        q.push(fields).push(" FROM privchat_login_logs WHERE TRUE");
        if let Some(id) = self.user_id {
            q.push(" AND user_id=").push_bind(id);
        }
        if let Some(id) = self.device_id {
            q.push(" AND device_id=").push_bind(id);
        }
        if let Some(ip) = &self.ip_address {
            q.push(" AND ip_address=").push_bind(ip);
        }
        if let Some(status) = self.status {
            q.push(" AND status=").push_bind(status);
        }
        if let Some(start) = self.start_time {
            q.push(" AND created_at>=").push_bind(start);
        }
        if let Some(end) = self.end_time {
            q.push(" AND created_at<=").push_bind(end);
        }
        q
    }

    fn ordered(&self, fields: &'static str) -> QueryBuilder<'_, Postgres> {
        let mut q = self.select(fields);
        q.push(" ORDER BY created_at DESC, log_id DESC");
        if let Some(n) = self.limit {
            q.push(" LIMIT ").push_bind(n);
        }
        if let Some(n) = self.offset {
            q.push(" OFFSET ").push_bind(n);
        }
        q
    }

    // Compatibility for callers requiring full rows rather than the admin projection.
    pub async fn rows(&self, pool: &PgPool) -> Result<Vec<LoginLog>> {
        Ok(self
            .ordered("*")
            .build()
            .try_map(super::login_row)
            .fetch_all(pool)
            .await?)
    }

    pub async fn count(&self, pool: &PgPool) -> Result<i64> {
        Ok(self
            .select("count(*)")
            .build_query_scalar()
            .fetch_one(pool)
            .await?)
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub enum Request {
    Page(LoginLogQuery),
    Detail(i64),
}

#[derive(Serialize, Deserialize)]
pub enum Answer {
    Page { total: i64, logs: Vec<Summary> },
    Detail(Option<Box<LoginLog>>),
}

const LIMIT: u64 = 256 * 1024;
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_big_endian()
        .with_fixint_encoding()
        .with_limit(LIMIT)
        .reject_trailing_bytes()
}

impl Request {
    fn validate(&self) -> Result<()> {
        if let Self::Page(q) = self {
            ensure!(
                matches!(q.limit, Some(1..=100)) && q.offset.unwrap_or_default() >= 0,
                "invalid login history window"
            );
            ensure!(
                q.ip_address.as_ref().is_none_or(|s| s.len() <= 180),
                "invalid login IP filter"
            );
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        Ok(codec().serialize(self)?)
    }

    pub async fn execute(&self, pool: &PgPool) -> Result<Answer> {
        self.validate()?;
        match self {
            Self::Page(q) => {
                let mut tx = pool.begin().await?;
                sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                    .execute(&mut *tx)
                    .await?;
                let total = q
                    .select("count(*)")
                    .build_query_scalar()
                    .fetch_one(&mut *tx)
                    .await?;
                let logs = q.ordered("log_id,user_id,device_id,device_type,device_name,ip_address,status,risk_score,is_new_device,is_new_location,created_at")
                    .build_query_as().fetch_all(&mut *tx).await?;
                tx.commit().await?;
                Ok(Answer::Page { total, logs })
            }
            Self::Detail(id) => {
                let row = sqlx::query("SELECT * FROM privchat_login_logs WHERE log_id=$1")
                    .bind(id)
                    .try_map(super::login_row)
                    .fetch_optional(pool)
                    .await?;
                Ok(Answer::Detail(row.map(Box::new)))
            }
        }
    }

    pub fn decode_reply(&self, data: &[u8]) -> Result<Answer> {
        self.validate()?;
        ensure!(data.len() <= LIMIT as usize, "oversize audit response");
        let (key, answer): (Request, Answer) = codec().deserialize(data)?;
        ensure!(key == *self, "wrong audit query");
        match (self, &answer) {
            (Self::Detail(id), Answer::Detail(row)) => {
                ensure!(
                    row.as_ref().is_none_or(|r| r.log_id == *id),
                    "wrong audit record"
                );
            }
            (Self::Page(q), Answer::Page { total, logs }) => {
                let count = total
                    .saturating_sub(q.offset.unwrap_or_default())
                    .clamp(0, q.limit.unwrap());
                ensure!(
                    *total >= 0 && logs.len() == count as usize,
                    "incomplete login page"
                );
                ensure!(
                    logs.windows(2)
                        .all(|w| (w[0].created_at, w[0].log_id) > (w[1].created_at, w[1].log_id)),
                    "unordered login page"
                );
                ensure!(
                    logs.iter().all(|r| q.user_id.is_none_or(|v| v == r.user_id)
                        && q.device_id.is_none_or(|v| v == r.device_id)
                        && q.ip_address.as_ref().is_none_or(|v| v == &r.ip_address)
                        && q.status.is_none_or(|v| v == r.status)
                        && q.start_time.is_none_or(|v| v <= r.created_at)
                        && q.end_time.is_none_or(|v| v >= r.created_at)),
                    "wrong audit filter"
                );
            }
            _ => anyhow::bail!("wrong audit answer"),
        }
        Ok(answer)
    }
}

pub async fn serve(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(data.len() <= 1024, "oversize audit query");
    let query: Request = codec().deserialize(data)?;
    let answer = query.execute(pool).await?;
    Ok(codec().serialize(&(query, answer))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(offset: i64, limit: i64) -> Request {
        Request::Page(LoginLogQuery {
            user_id: Some(7),
            limit: Some(limit),
            offset: Some(offset),
            ..Default::default()
        })
    }

    #[test]
    fn audit_request_rejects_invalid_windows_and_foreign_details() -> Result<()> {
        for bad in [
            page(0, 0),
            page(0, 101),
            page(-1, 1),
            Request::Page(Default::default()),
        ] {
            assert!(bad.encode().is_err());
        }
        let detail = Request::Detail(9);
        let mut bytes = codec().serialize(&(detail.clone(), Answer::Detail(None)))?;
        assert!(matches!(detail.decode_reply(&bytes)?, Answer::Detail(None)));
        assert!(Request::Detail(8).decode_reply(&bytes).is_err());
        assert!(page(0, 1).decode_reply(&bytes).is_err());
        for n in 0..bytes.len() {
            assert!(detail.decode_reply(&bytes[..n]).is_err());
        }
        bytes.push(0);
        assert!(detail.decode_reply(&bytes).is_err());
        Ok(())
    }

    #[test]
    fn audit_page_checks_total_filter_and_order() -> Result<()> {
        let req = page(0, 2);
        let row = |id, user| Summary {
            log_id: id,
            user_id: user,
            device_id: Uuid::nil(),
            device_type: "desktop".into(),
            device_name: None,
            ip_address: "::1".into(),
            status: 0,
            risk_score: 0,
            is_new_device: false,
            is_new_location: false,
            created_at: 8,
        };
        let encode = |logs| codec().serialize(&(req.clone(), Answer::Page { total: 2, logs }));
        let data = encode(vec![row(2, 7), row(1, 7)])?;
        req.decode_reply(&data)?;
        assert!(page(1, 2).decode_reply(&data).is_err());
        for logs in [
            vec![row(1, 7)],
            vec![row(1, 7), row(2, 7)],
            vec![row(2, 7), row(2, 7)],
            vec![row(2, 7), row(1, 9)],
        ] {
            assert!(req.decode_reply(&encode(logs)?).is_err());
        }
        Ok(())
    }
}
