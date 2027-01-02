//! Keep both directions of a Direct on one pair and one authority grant.
use super::{access::Request, entities::Reads, DirectPlan, DirectRow};
use anyhow::{ensure, Result};

pub struct Direct<'a> {
    store: Request<'a>,
    left: i64,
    right: i64,
    source: Option<&'a str>,
    source_id: Option<&'a str>,
}

impl<'a> Direct<'a> {
    pub fn new(
        store: Request<'a>,
        a: u64,
        b: u64,
        source: Option<&'a str>,
        source_id: Option<&'a str>,
    ) -> Result<Self> {
        let left = i64::try_from(a.min(b))?;
        let right = i64::try_from(a.max(b))?;
        ensure!(left > 0 && left < right, "invalid Direct pair");
        Ok(Self {
            store,
            left,
            right,
            source,
            source_id,
        })
    }

    pub async fn open(&self) -> Result<(DirectRow, bool)> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.store.remote()? {
            ensure!(!self.store.regional(), "regional Direct requires Raft");
            let row =
                DirectRow::open_remote(link, self.left, self.right, self.source, self.source_id)
                    .await?;
            self.store.remote()?;
            return Ok(row);
        }
        DirectRow::open(
            self.store.pool()?,
            self.left,
            self.right,
            self.source,
            self.source_id,
        )
        .await
    }

    #[cfg(feature = "directory-link")]
    fn planner(
        &self,
    ) -> Result<Option<&privchat_internal::directory_link::moderation::Remote<'_>>> {
        let link = self.store.remote()?;
        ensure!(
            link.is_none() || self.store.regional(),
            "standalone Direct cannot plan"
        );
        Ok(link)
    }

    pub async fn ready(&self) -> Result<Option<DirectRow>> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.planner()? {
            let row =
                DirectRow::ready_remote(link, self.left, self.right, self.source, self.source_id)
                    .await?;
            self.store.remote()?;
            return Ok(row);
        }
        DirectRow::ready(self.store.pool()?, self.left, self.right).await
    }

    pub async fn plan(&self) -> Result<DirectPlan> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.planner()? {
            let plan = DirectPlan::remote(link, self.left, self.right, self.source, self.source_id)
                .await?;
            self.store.remote()?;
            return Ok(plan);
        }
        DirectPlan::preview(
            self.store.pool()?,
            self.left,
            self.right,
            self.source,
            self.source_id,
        )
        .await
    }

    pub async fn projected(&self, id: i64) -> Result<DirectRow> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.planner()? {
            let row = DirectRow::remote(link, self.left, self.right, id).await?;
            self.store.remote()?;
            return Ok(row);
        }
        DirectRow::read(self.store.pool()?, self.left, self.right, id).await
    }
}

impl Reads<'_> {
    pub async fn lookup_direct(&self, left: i64, right: i64) -> Result<Option<i64>> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote() {
            return link.direct_lookup(left, right).await;
        }
        super::lookup_direct(self.pool()?, left, right).await
    }
}
