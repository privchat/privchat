//! Apply a prefix prepared outside the PostgreSQL transaction. A lost reply
//! requires a fresh cursor read and verification against Msg's local WAL.
use crate::{
    batch::{PersistImage, ProjectionStore},
    image::Image,
};
use anyhow::{ensure, Result};
use privchat_internal::ports::{
    FenceLost, ProjectionBatch, ProjectionSource, ProjectionTarget, RouteWrite,
};
use sqlx::{Postgres, Transaction};
use std::time::Duration;

/// Group log terms are independent of the coordinator's writer term.
pub struct PreparedPrefix {
    pub previous: (u64, i64),
    pub last_term: i64,
    pub entries: Vec<(RouteWrite, Image)>,
}

struct Entry(RouteWrite, Image);

impl PersistImage for Entry {
    async fn persist_image(self, tx: &mut Transaction<'_, Postgres>, slot: i16) -> Result<()> {
        self.1.persist_image(tx, slot).await
    }
}

struct Source {
    prefix: Option<PreparedPrefix>,
    position: Option<(u64, i64)>,
}

impl ProjectionSource for Source {
    type Image = Entry;
    async fn read_prefix(&mut self, durable: (u64, i64)) -> Result<Option<ProjectionBatch<Entry>>> {
        self.position = Some(durable);
        let Some(prefix) = self.prefix.take() else {
            return Ok(None);
        };
        ensure!(
            prefix.previous == durable,
            FenceLost("projection prefix changed")
        );
        let next = durable
            .0
            .checked_add(prefix.entries.len() as u64)
            .ok_or(FenceLost("projection index overflow"))?;
        self.position = Some((next, prefix.last_term));
        Ok(Some(ProjectionBatch {
            last_term: prefix.last_term,
            entries: prefix
                .entries
                .into_iter()
                .map(|(route, image)| (Vec::new(), Entry(route, image)))
                .collect(),
        }))
    }
    fn route(&self, _: &[u8], entry: &Entry) -> Result<RouteWrite> {
        Ok(entry.0)
    }
    fn attempting(&mut self, next: (u64, i64)) -> Result<()> {
        ensure!(
            self.position == Some(next),
            FenceLost("unexpected projection receipt")
        );
        Ok(())
    }
}

impl ProjectionStore {
    /// None probes the locked cursor without advancing it. Only trusted Msg
    /// code may supply the routing decisions for a verified contiguous WAL.
    pub async fn apply_prefix(
        &self,
        identity: String,
        groups: usize,
        group: usize,
        term: i64,
        deadline: Duration,
        prefix: Option<PreparedPrefix>,
    ) -> Result<(u64, i64)> {
        ensure!(
            (1..=16).contains(&groups) && group < groups && term > 0 && !identity.is_empty(),
            "invalid projection writer"
        );
        if let Some(p) = &prefix {
            ensure!(
                (1..=32).contains(&p.entries.len())
                    && p.last_term > 0
                    && p.last_term >= p.previous.1,
                "invalid projection prefix"
            );
            for (route, image) in &p.entries {
                match *route {
                    RouteWrite::None => ensure!(
                        groups == 1 || matches!(image, Image::Rejected),
                        "missing projection route"
                    ),
                    RouteWrite::Check { partition, epoch } => {
                        ensure!(
                            groups > 1
                                && !matches!(image, Image::Rejected)
                                && partition == image.partition()?
                                && epoch >= 0,
                            "invalid projection route"
                        )
                    }
                    RouteWrite::Move {
                        partition,
                        epoch,
                        to,
                    } => ensure!(
                        partition < 4096
                            && epoch >= 0
                            && to < groups
                            && to != group
                            && matches!(image, Image::Rejected),
                        "invalid projection handoff"
                    ),
                }
            }
        }
        let mut source = Source {
            prefix,
            position: None,
        };
        let index = self
            .project(identity, group, term, deadline, &mut source)
            .await?;
        let pos = source
            .position
            .ok_or(FenceLost("missing projection receipt"))?;
        ensure!(pos.0 == index, FenceLost("projection receipt mismatch"));
        Ok(pos)
    }
}
