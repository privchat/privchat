//! One cursor backend per channel authority, including standalone updates.
use super::{work, UpsertCursorResult};
use crate::channel::{cursors, detail, entities::Reads};
use anyhow::Result;
use privchat_internal::moderation::{DetailQuery, ReadWork};

#[derive(Debug)]
pub enum Advance {
    Stored(UpsertCursorResult, u64),
    BeyondHead(i64),
    Denied,
}

impl Reads<'_> {
    pub async fn advance_read(&self, ids: [i64; 4]) -> Result<Advance> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote() {
            anyhow::ensure!(
                !link.view.remote_moderation_plans(),
                "Raft cursor requires preview"
            );
            return decode(ids, &link.advance_read(ids).await?);
        }
        let mut tx = self.pool()?.begin().await?;
        let result =
            super::advance_in(&mut tx, ids, crate::image::SYSTEM_MESSAGE_TYPE as i16).await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn cursor_page(
        &self,
        user: i64,
        since: i64,
        scope: Option<i64>,
        limit: u8,
    ) -> Result<Vec<cursors::Row>> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote() {
            return cursors::remote(link, user, since, scope, limit).await;
        }
        cursors::load(self.pool()?, user, since, scope, limit).await
    }

    pub async fn cursor_work(&self, q: ReadWork) -> Result<work::Reply> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote() {
            return work::remote(link, q).await;
        }
        work::load(self.pool()?, q).await
    }

    pub async fn receipt_detail(&self, request: DetailQuery) -> Result<detail::Answer> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote() {
            return detail::remote(link, request).await;
        }
        detail::load(self.pool()?, request).await
    }
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ids: [i64; 4],
) -> Result<Vec<u8>> {
    let result = super::advance_in(tx, ids, crate::image::SYSTEM_MESSAGE_TYPE as i16).await?;
    let (tag, value, unread) = match result {
        Advance::Stored(row, n) => (0, i64::try_from(row.previous_pts)?, i64::try_from(n)?),
        Advance::BeyondHead(head) => (1, head, 0),
        Advance::Denied => (2, 0, 0),
    };
    let mut bytes = Vec::with_capacity(51);
    bytes.extend([1, 147]);
    for id in ids {
        bytes.extend(id.to_be_bytes());
    }
    bytes.push(tag);
    bytes.extend(value.to_be_bytes());
    bytes.extend(unread.to_be_bytes());
    Ok(bytes)
}

#[cfg(any(feature = "directory-link", test))]
fn decode(ids: [i64; 4], data: &[u8]) -> Result<Advance> {
    anyhow::ensure!(
        data.len() == 51 && data[..2] == [1, 147],
        "invalid read advance frame"
    );
    for (id, bytes) in ids.into_iter().zip(data[2..34].chunks_exact(8)) {
        anyhow::ensure!(id.to_be_bytes() == bytes, "read advance subject changed");
    }
    let value = i64::from_be_bytes(data[35..43].try_into()?);
    let unread = i64::from_be_bytes(data[43..].try_into()?);
    match data[34] {
        0 if value >= 0 && (0..=i64::from(i32::MAX)).contains(&unread) => Ok(Advance::Stored(
            UpsertCursorResult {
                previous_pts: value as u64,
                last_read_pts: value.max(ids[3]) as u64,
                advanced: ids[3] > value,
            },
            unread as u64,
        )),
        1 if (0..ids[2]).contains(&value) && unread == 0 => Ok(Advance::BeyondHead(value)),
        2 if value == 0 && unread == 0 => Ok(Advance::Denied),
        _ => anyhow::bail!("invalid read advance result"),
    }
}

#[test]
fn replies_are_bound_to_the_original_request() {
    let ids = [1i64, 2, 4, 3];
    let mut bytes = vec![1, 147];
    for id in ids {
        bytes.extend(id.to_be_bytes());
    }
    bytes.extend([0; 17]);
    assert!(
        matches!(decode(ids,&bytes), Ok(Advance::Stored(row,0)) if row.advanced && row.last_read_pts==3)
    );
    assert!(decode([1, 2, 4, 2], &bytes).is_err());
    assert!(decode(ids, &bytes[..50]).is_err());
    bytes[34] = 1;
    bytes[42] = 4;
    assert!(decode(ids, &bytes).is_err());
    bytes[34] = 2;
    assert!(decode(ids, &bytes).is_err());
    bytes[42] = 0;
    bytes.push(0);
    assert!(decode(ids, &bytes).is_err());
}
