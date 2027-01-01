//! Single-region presence operations on the authenticated Msg to Logic link.
use super::{PresenceRepository, PresenceStats};
use anyhow::{ensure, Result};
use bincode::Options;
use privchat_internal::directory_link::moderation::{Remote, MAX_CHANGE};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::{HashMap, HashSet};

const PAGE: usize = 1000;

pub(crate) async fn verify(pool: &PgPool) -> Result<()> {
    let allowed: bool = sqlx::query_scalar(
        "SELECT has_table_privilege('privchat_user_last_seen','SELECT')
          AND has_table_privilege('privchat_user_last_seen','INSERT')
          AND has_table_privilege('privchat_user_last_seen','UPDATE')
          AND has_table_privilege('privchat_user_last_seen','DELETE')",
    )
    .fetch_one(pool)
    .await?;
    ensure!(allowed, "missing Logic presence grants");
    Ok(())
}

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_big_endian()
        .with_fixint_encoding()
        .with_limit(MAX_CHANGE as u64)
        .reject_trailing_bytes()
}

#[derive(Serialize, Deserialize, PartialEq)]
pub(crate) enum Request {
    Seen(Vec<u64>),
    Observe(Vec<(u64, i64)>),
    Cleanup(u32, u32),
    Stats,
    Visible(u64, Vec<u64>),
    Channels(u64, u64),
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Seen(Vec<(u64, i64)>),
    Saved,
    Deleted(u64),
    Stats(PresenceStats),
    Peers(Vec<u64>),
    Channels(Vec<u64>),
}

fn valid(id: u64) -> bool {
    (1..=i64::MAX as u64).contains(&id)
}

impl Request {
    fn validate(&self) -> Result<()> {
        let ok = match self {
            Self::Seen(ids) => (1..=PAGE).contains(&ids.len()) && ids.iter().copied().all(valid),
            Self::Observe(rows) => {
                (1..=PAGE).contains(&rows.len()) && rows.iter().all(|&(id, t)| valid(id) && t > 0)
            }
            Self::Cleanup(days, limit) => *days >= 30 && (1..=10000).contains(limit),
            Self::Stats => true,
            Self::Visible(viewer, ids) => {
                valid(*viewer)
                    && (1..=100).contains(&ids.len())
                    && ids.iter().all(|&id| valid(id) && id != *viewer)
            }
            Self::Channels(user, after) => valid(*user) && *after <= i64::MAX as u64,
        };
        ensure!(ok, "invalid presence request");
        Ok(())
    }
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_CHANGE, "oversize presence request");
        let request: Self = codec().deserialize(bytes)?;
        request.validate()?;
        Ok(request)
    }
    pub(crate) fn writes(&self) -> bool {
        matches!(self, Self::Observe(_) | Self::Cleanup(..))
    }
    pub(crate) async fn read(self, pool: &PgPool) -> Result<Vec<u8>> {
        let reply = match &self {
            Self::Seen(ids) => {
                let rows = PresenceRepository::new(pool.clone())
                    .batch_get_last_seen(ids)
                    .await?;
                Reply::Seen(rows.into_iter().collect())
            }
            Self::Visible(user, ids) => Reply::Peers(
                super::visible_peers(pool, *user, ids)
                    .await?
                    .into_iter()
                    .collect(),
            ),
            Self::Stats => Reply::Stats(PresenceRepository::new(pool.clone()).get_stats().await?),
            Self::Channels(user, after) => {
                let rows: Vec<i64> = sqlx::query_scalar(
                    "SELECT channel_id FROM privchat_channels WHERE channel_type=0
                     AND (direct_user1_id=$1 OR direct_user2_id=$1) AND channel_id>$2
                     ORDER BY channel_id LIMIT $3",
                )
                .bind(*user as i64)
                .bind(*after as i64)
                .bind(PAGE as i64)
                .fetch_all(pool)
                .await?;
                Reply::Channels(rows.into_iter().map(|v| v as u64).collect())
            }
            _ => anyhow::bail!("presence write requires writer transaction"),
        };
        Ok(codec().serialize(&(self, reply))?)
    }
    pub(crate) async fn write(self, tx: &mut Transaction<'_, Postgres>) -> Result<Vec<u8>> {
        let reply = match &self {
            Self::Observe(rows) => {
                super::update_chunk(&mut **tx, rows).await?;
                Reply::Saved
            }
            Self::Cleanup(days, limit) => {
                Reply::Deleted(super::cleanup(&mut **tx, *days, *limit).await?)
            }
            _ => anyhow::bail!("unexpected presence write"),
        };
        Ok(codec().serialize(&(self, reply))?)
    }
    fn response(&self, bytes: &[u8]) -> Result<Reply> {
        ensure!(bytes.len() <= MAX_CHANGE, "oversize presence reply");
        let (echo, reply): (Self, Reply) = codec().deserialize(bytes)?;
        ensure!(echo == *self, "presence reply mismatch");
        let ok = match (self, &reply) {
            (Self::Seen(ids), Reply::Seen(rows)) => {
                let mut expected: HashSet<_> = ids.iter().copied().collect();
                rows.iter().all(|(id, _)| expected.remove(id))
            }
            (Self::Visible(_, ids), Reply::Peers(peers)) => {
                let mut expected: HashSet<_> = ids.iter().copied().collect();
                peers.iter().all(|id| expected.remove(id))
            }
            (Self::Channels(_, after), Reply::Channels(ids)) => {
                ids.len() <= PAGE
                    && ids.iter().all(|&id| valid(id) && id > *after)
                    && ids.windows(2).all(|w| w[0] < w[1])
            }
            (Self::Cleanup(_, limit), Reply::Deleted(n)) => *n <= u64::from(*limit),
            (Self::Stats, Reply::Stats(stats)) => stats.total_records == stats.unique_users,
            (Self::Observe(_), Reply::Saved) => true,
            _ => false,
        };
        ensure!(ok, "unexpected presence result");
        Ok(reply)
    }
}

pub struct Client<'a> {
    pub link: Remote<'a>,
    pub regional: bool,
}
impl Client<'_> {
    async fn call(&self, request: Request) -> Result<Reply> {
        request.validate()?;
        let bytes = codec().serialize(&request)?;
        let reply = self.link.presence(&bytes, self.regional).await?;
        request.response(&reply)
    }
    pub async fn seen(&self, ids: &[u64]) -> Result<HashMap<u64, i64>> {
        let mut result = HashMap::new();
        for chunk in ids.chunks(PAGE) {
            let Reply::Seen(rows) = self.call(Request::Seen(chunk.to_vec())).await? else {
                anyhow::bail!("missing activity")
            };
            result.extend(rows);
        }
        Ok(result)
    }
    pub async fn observe(&self, rows: &[(u64, i64)]) -> Result<()> {
        for chunk in rows.chunks(PAGE) {
            self.call(Request::Observe(chunk.to_vec())).await?;
        }
        Ok(())
    }
    pub async fn cleanup(&self, days: u32, limit: u32) -> Result<u64> {
        let Reply::Deleted(n) = self.call(Request::Cleanup(days, limit)).await? else {
            anyhow::bail!("missing cleanup count")
        };
        Ok(n)
    }
    pub async fn stats(&self) -> Result<PresenceStats> {
        let Reply::Stats(stats) = self.call(Request::Stats).await? else {
            anyhow::bail!("missing activity stats")
        };
        Ok(stats)
    }
    pub async fn visible(&self, user: u64, ids: &[u64]) -> Result<HashSet<u64>> {
        let ids: Vec<_> = ids
            .iter()
            .copied()
            .filter(|&id| id != 0 && id != user)
            .collect();
        if ids.is_empty() {
            return Ok(HashSet::new());
        }
        let Reply::Peers(peers) = self.call(Request::Visible(user, ids)).await? else {
            anyhow::bail!("missing visible peers")
        };
        Ok(peers.into_iter().collect())
    }
    pub async fn channels(&self, user: u64) -> Result<Vec<u64>> {
        let mut result = Vec::new();
        loop {
            let after = result.last().copied().unwrap_or(0);
            let Reply::Channels(page) = self.call(Request::Channels(user, after)).await? else {
                anyhow::bail!("missing channel page")
            };
            let done = page.len() < PAGE;
            result.extend(page);
            if done {
                return Ok(result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn presence_bounds_and_request_binding() -> Result<()> {
        for request in [
            Request::Observe(vec![(1, 1); PAGE + 1]),
            Request::Seen(vec![0]),
            Request::Cleanup(0, 10000),
            Request::Visible(1, vec![2; 101]),
        ] {
            assert!(Request::decode(&codec().serialize(&request)?).is_err());
        }
        let request = Request::Observe(vec![(1, 2); PAGE]);
        let mut wire = codec().serialize(&request)?;
        assert!(Request::decode(&wire)?.writes());
        wire.push(1);
        assert!(Request::decode(&wire).is_err());
        let reply = codec().serialize(&(&request, Reply::Saved))?;
        request.response(&reply)?;
        assert!(Request::Observe(vec![(2, 2); PAGE])
            .response(&reply)
            .is_err());
        let peers = Request::Visible(1, vec![2, 3]);
        for bad in [vec![2, 2], vec![4], vec![1]] {
            assert!(peers
                .response(&codec().serialize(&(&peers, Reply::Peers(bad)))?)
                .is_err());
        }
        let channels = Request::Channels(2, 5);
        for bad in [vec![5], vec![6, 6], vec![7, 6]] {
            assert!(channels
                .response(&codec().serialize(&(&channels, Reply::Channels(bad)))?)
                .is_err());
        }
        Ok(())
    }
}
