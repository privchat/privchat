//! Legacy whole-list reads. Order ties by peer so independently served
//! fragments of a large reply have a deterministic byte representation.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

pub type RequestRow = (
    i64,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    i64,
);
pub type FriendRow = (
    i64,
    i64,
    i16,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    i64,
);
pub type DirectRow = (i64, i64, i64, i64, i64, Option<i64>);
pub type BlockRow = (i64, i64, Option<String>, i64);

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Read {
    Friends,
    Friendship(i64),
    Pending,
    Sent,
    Blocks,
    Block(i64),
    Count,
    DirectPage(u32, u32),
    DirectPeers,
}
#[derive(Debug, Serialize, Deserialize)]
pub enum Rows {
    Friends(Vec<i64>),
    Friendship(Option<FriendRow>),
    Requests(Vec<RequestRow>),
    Blocks(Vec<BlockRow>),
    Count(i64),
    DirectPage(Vec<DirectRow>, i64),
    DirectPeers(Vec<i64>),
}

pub async fn load(pool: &PgPool, user: i64, read: Read) -> Result<Rows> {
    if let Read::DirectPage(page, size) = read {
        ensure!(
            user == 0 && page > 0 && (1..=100).contains(&size),
            "invalid direct page"
        );
        let mut tx = pool
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await?;
        let total = sqlx::query_scalar(
            "SELECT count(channel_id) FROM privchat_channels WHERE channel_type=0",
        )
        .fetch_one(&mut *tx)
        .await?;
        let rows=sqlx::query_as("SELECT channel_id,direct_user1_id,direct_user2_id,created_at,updated_at,last_message_at
            FROM privchat_channels WHERE channel_type=0 ORDER BY updated_at DESC,channel_id DESC LIMIT $1 OFFSET $2")
            .bind(i64::from(size)).bind(i64::from(page-1)*i64::from(size)).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        return Ok(Rows::DirectPage(rows, total));
    }
    ensure!(user > 0, "invalid relationship reader");
    Ok(match read {
        Read::DirectPage(..)=>unreachable!(),
        Read::DirectPeers=>Rows::DirectPeers(sqlx::query_scalar("SELECT CASE WHEN direct_user1_id=$1 THEN direct_user2_id ELSE direct_user1_id END
            FROM privchat_channels WHERE channel_type=0 AND (direct_user1_id=$1 OR direct_user2_id=$1) ORDER BY channel_id")
            .bind(user).fetch_all(pool).await?),
        Read::Friends=>Rows::Friends(sqlx::query_scalar("SELECT /* relationship friends */ friend_id
             FROM privchat_friendships WHERE user_id=$1 AND status=1 ORDER BY updated_at DESC,friend_id")
             .bind(user).fetch_all(pool).await?),
        Read::Friendship(peer)=>{
            ensure!(peer>0,"invalid friend");
            Rows::Friendship(sqlx::query_as("SELECT /* relationship detail */ user_id,friend_id,status,source,source_id,alias,created_at,updated_at
                FROM privchat_friendships WHERE user_id=$1 AND friend_id=$2")
                .bind(user).bind(peer).fetch_optional(pool).await?)
        }
        Read::Pending|Read::Sent=>{
            let sql=if read==Read::Pending {
                "SELECT /* relationship pending */ user_id,friend_id,request_message,source,source_id,created_at,updated_at
                 FROM privchat_friendships WHERE friend_id=$1 AND status=0 ORDER BY updated_at DESC,user_id"
            } else {
                "SELECT /* relationship sent */ user_id,friend_id,request_message,source,source_id,created_at,updated_at
                 FROM privchat_friendships WHERE user_id=$1 AND status=0 ORDER BY updated_at DESC,friend_id"
            };
            Rows::Requests(sqlx::query_as(sql).bind(user).fetch_all(pool).await?)
        }
        Read::Blocks=>Rows::Blocks(sqlx::query_as("SELECT /* relationship blocks */ user_id,blocked_user_id,reason,created_at
             FROM privchat_blacklist WHERE user_id=$1 ORDER BY created_at DESC,blocked_user_id")
             .bind(user).fetch_all(pool).await?),
        Read::Block(peer)=>{
            ensure!(peer>0,"invalid blocked user");
            Rows::Blocks(sqlx::query_as("SELECT /* relationship block detail */ user_id,blocked_user_id,reason,created_at
               FROM privchat_blacklist WHERE user_id=$1 AND blocked_user_id=$2")
               .bind(user).bind(peer).fetch_all(pool).await?)
        }
        Read::Count=>Rows::Count(sqlx::query_scalar("SELECT /* relationship block count */ count(*) FROM privchat_blacklist WHERE user_id=$1")
            .bind(user).fetch_one(pool).await?),
    })
}

#[cfg(feature = "directory-link")]
pub(crate) mod link {
    use super::*;
    use bincode::Options;
    use sha2::{Digest, Sha256};
    const CHUNK: usize = 960 * 1024;

    fn codec() -> impl Options {
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_big_endian()
            .reject_trailing_bytes()
    }

    // No session state or database transaction survives a directory request.
    // Only multi-frame results need a content check across SQL snapshots.
    pub(crate) fn fragment(key: &[u8], data: &[u8], offset: usize) -> Result<Vec<u8>> {
        ensure!(
            offset % CHUNK == 0 && offset < data.len(),
            "invalid relationship offset"
        );
        let end = offset.saturating_add(CHUNK).min(data.len());
        let mut out = Vec::with_capacity(key.len() + 40 + end - offset);
        out.extend_from_slice(key);
        out.extend_from_slice(&(data.len() as u64).to_be_bytes());
        if data.len() > CHUNK {
            out.extend_from_slice(&Sha256::digest(data));
        }
        out.extend_from_slice(&data[offset..end]);
        Ok(out)
    }

    pub async fn serve(pool: &PgPool, key: &[u8]) -> Result<Vec<u8>> {
        let (user, read, offset): (i64, Read, u64) = codec().deserialize(key)?;
        let rows = load(pool, user, read).await?;
        fragment(key, &codec().serialize(&rows)?, offset.try_into()?)
    }

    #[derive(Default)]
    pub(crate) struct Assembly {
        pub(crate) data: Vec<u8>,
        expected: Option<(usize, [u8; 32])>,
    }
    impl Assembly {
        pub(crate) fn append(&mut self, key: &[u8], reply: &[u8]) -> Result<bool> {
            let tail = reply
                .strip_prefix(key)
                .ok_or_else(|| anyhow::anyhow!("wrong relationship query"))?;
            ensure!(tail.len() >= 8, "short relationship response");
            let size = usize::try_from(u64::from_be_bytes(tail[..8].try_into()?))?;
            let mut body = &tail[8..];
            ensure!(size > self.data.len(), "invalid relationship length");
            if size > CHUNK {
                ensure!(body.len() >= 32, "missing relationship digest");
                let digest: [u8; 32] = body[..32].try_into()?;
                ensure!(
                    *self.expected.get_or_insert((size, digest)) == (size, digest),
                    "relationship list changed"
                );
                body = &body[32..];
            } else {
                ensure!(self.expected.is_none(), "relationship list shrank");
            }
            ensure!(
                body.len() == CHUNK.min(size - self.data.len()),
                "invalid relationship fragment"
            );
            self.data.extend_from_slice(body);
            if self.data.len() != size {
                return Ok(false);
            }
            if let Some((_, digest)) = self.expected {
                ensure!(
                    Sha256::digest(&self.data)[..] == digest,
                    "corrupt relationship result"
                );
            }
            Ok(true)
        }
    }

    pub async fn remote(
        link: &privchat_internal::directory_link::moderation::Remote<'_>,
        user: i64,
        read: Read,
        regional: bool,
    ) -> Result<Rows> {
        let mut result = Assembly::default();
        loop {
            let key = codec().serialize(&(user, read, result.data.len() as u64))?;
            let reply = link.relationship_read(&key, regional).await?;
            if result.append(&key, &reply)? {
                break;
            }
        }
        let rows: Rows = codec()
            .with_limit(result.data.len() as u64)
            .deserialize(&result.data)?;
        ensure!(
            match (&read, &rows) {
                (Read::DirectPage(page, size), Rows::DirectPage(rows, total)) =>
                    user == 0
                        && *page > 0
                        && (1..=100).contains(size)
                        && *total >= 0
                        && rows.len() as i64
                            == (*total - i64::from(*page - 1) * i64::from(*size))
                                .clamp(0, i64::from(*size))
                        && rows.iter().all(|r| r.0 > 0 && r.1 > 0 && r.2 > 0)
                        && rows.windows(2).all(|w| (w[0].4, w[0].0) > (w[1].4, w[1].0)),
                (Read::DirectPeers, Rows::DirectPeers(ids)) =>
                    user > 0 && ids.iter().all(|&id| id > 0),
                (Read::Friends, Rows::Friends(ids)) => ids.iter().all(|&id| id > 0 && id != user),
                (Read::Friendship(peer), Rows::Friendship(row)) =>
                    row.as_ref().is_none_or(|r| r.0 == user && r.1 == *peer),
                (Read::Pending, Rows::Requests(rows)) => rows.iter().all(|r| r.1 == user),
                (Read::Sent, Rows::Requests(rows)) => rows.iter().all(|r| r.0 == user),
                (Read::Blocks, Rows::Blocks(rows)) => rows.iter().all(|r| r.0 == user),
                (Read::Block(peer), Rows::Blocks(rows)) =>
                    rows.len() <= 1 && rows.iter().all(|r| r.0 == user && r.1 == *peer),
                (Read::Count, Rows::Count(n)) => *n >= 0,
                _ => false,
            },
            "unexpected relationship result"
        );
        Ok(rows)
    }

    #[cfg(test)]
    #[test]
    fn relationship_fragments_reject_changed_content_and_wrong_offsets() -> Result<()> {
        let mut data = vec![5; CHUNK + 9];
        let first = fragment(b"first", &data, 0)?;
        let last = fragment(b"last", &data, CHUNK)?;
        let mut result = Assembly::default();
        assert!(result.append(b"other", &first).is_err());
        assert!(!result.append(b"first", &first)?);
        assert!(result.append(b"last", &first).is_err());
        data[0] = 6;
        assert!(result
            .append(b"last", &fragment(b"last", &data, CHUNK)?)
            .is_err());
        assert!(result.append(b"last", &last[..last.len() - 1]).is_err());
        assert!(result.append(b"last", &last)?);
        assert_eq!(result.data[0], 5);
        assert!(fragment(b"first", &data, 1).is_err());
        Ok(())
    }
}
#[cfg(feature = "directory-link")]
pub use link::{remote, serve};
