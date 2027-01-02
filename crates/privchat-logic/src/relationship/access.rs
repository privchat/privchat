//! Relationship decisions and persisted presence use the same Logic authority.
//! The caller owns ordering and submits only the returned regional image.
use super::{command, policy, read, Relationship};
use crate::{
    channel::entities,
    presence::{self, link::Client},
};
use anyhow::{ensure, Result};
use privchat_internal::{directory_agent::View, directory_link::moderation::Remote};
use sqlx::PgPool;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use uuid::Uuid;

enum Backend {
    Local(PgPool, presence::PresenceRepository),
    Remote(View),
}

#[derive(Clone)]
pub struct Access(Arc<Backend>);

impl Access {
    pub fn embedded(pool: PgPool) -> Self {
        Self(Arc::new(Backend::Local(
            pool.clone(),
            presence::PresenceRepository::new(pool),
        )))
    }

    pub fn bind(view: Option<View>, regional: bool, pool: impl FnOnce() -> PgPool) -> Result<Self> {
        let Some(view) = view else {
            return Ok(Self::embedded(pool()));
        };
        ensure!(
            view.remote_moderation() && view.remote_moderation_plans() == regional,
            "invalid relationship authority"
        );
        Ok(Self(Arc::new(Backend::Remote(view))))
    }

    pub fn request(&self, trace: Uuid) -> Request<'_> {
        Request {
            backend: &self.0,
            trace,
        }
    }
}

pub struct Request<'a> {
    backend: &'a Backend,
    trace: Uuid,
}

impl<'a> Request<'a> {
    // Check one grant across every segment of paginated and batched operations.
    async fn checked<T, F>(&self, view: &'a View, call: impl FnOnce(Client<'a>) -> F) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        let grant = view.projection_grant()?;
        ensure!(view.locally_ready(), "relationship authority inactive");
        let result = call(Client {
            regional: view.remote_moderation_plans(),
            link: Remote {
                view,
                trace: self.trace,
            },
        })
        .await?;
        ensure!(
            view.locally_ready() && view.projection_grant()? == grant,
            "relationship lease changed"
        );
        Ok(result)
    }

    pub async fn read(self, user: i64, query: read::Read) -> Result<read::Rows> {
        match self.backend {
            Backend::Local(pool, _) => read::load(pool, user, query).await,
            Backend::Remote(view) => {
                self.checked(view, |c| async move {
                    read::remote(&c.link, user, query, c.regional).await
                })
                .await
            }
        }
    }

    pub async fn policy(self, a: i64, b: i64, channel: Option<i64>) -> Result<policy::Policy> {
        match self.backend {
            Backend::Local(pool, _) => policy::load(pool, a, b, channel).await,
            Backend::Remote(view) => {
                self.checked(view, |c| async move {
                    let data = c.link.pair_policy(a, b, c.regional, channel).await?;
                    policy::Policy::decode(&data, a, b, channel)
                })
                .await
            }
        }
    }

    pub async fn change(
        self,
        q: &command::Command,
        plan: bool,
    ) -> Result<(command::Outcome, Option<Relationship>)> {
        match self.backend {
            Backend::Local(pool, _) => command::execute(pool, q, plan).await,
            Backend::Remote(view) => {
                ensure!(
                    view.remote_moderation_plans() == plan,
                    "relationship authority mode changed"
                );
                self.checked(
                    view,
                    |c| async move { command::remote(&c.link, q, plan).await },
                )
                .await
            }
        }
    }

    pub async fn friends(
        self,
        user: u64,
        since: u64,
        limit: u8,
    ) -> Result<(Vec<entities::FriendRow>, bool)> {
        match self.backend {
            Backend::Local(pool, _) => {
                entities::Reads { pool, remote: None }
                    .friends(user, since, limit)
                    .await
            }
            Backend::Remote(view) => {
                self.checked(view, |c| async move {
                    entities::remote_friends(&c.link, user, since, limit).await
                })
                .await
            }
        }
    }

    pub async fn visible(self, user: u64, ids: &[u64]) -> Result<HashSet<u64>> {
        match self.backend {
            Backend::Local(pool, _) => Ok(presence::visible_peers(pool, user, ids).await?),
            Backend::Remote(view) => {
                self.checked(view, |c| async move { c.visible(user, ids).await })
                    .await
            }
        }
    }

    pub async fn channels(self, user: u64) -> Result<Vec<u64>> {
        match self.backend {
            Backend::Local(pool, _) => Ok(presence::direct_channels(pool, user).await?),
            Backend::Remote(view) => {
                self.checked(view, |c| async move { c.channels(user).await })
                    .await
            }
        }
    }

    pub async fn last_seen(self, id: u64) -> Result<Option<i64>> {
        match self.backend {
            Backend::Local(_, repo) => Ok(repo.get_last_seen(id).await?),
            Backend::Remote(_) => Ok(self.seen(&[id]).await?.remove(&id)),
        }
    }

    pub async fn update(self, id: u64, at: i64) -> Result<()> {
        match self.backend {
            Backend::Local(_, repo) => Ok(repo.update_last_seen(id, at).await?),
            Backend::Remote(_) => self.observe(&[(id, at)]).await,
        }
    }

    pub async fn seen(self, ids: &[u64]) -> Result<HashMap<u64, i64>> {
        match self.backend {
            Backend::Local(_, repo) => Ok(repo.batch_get_last_seen(ids).await?),
            Backend::Remote(view) => {
                self.checked(view, |c| async move { c.seen(ids).await })
                    .await
            }
        }
    }

    pub async fn observe(self, rows: &[(u64, i64)]) -> Result<()> {
        match self.backend {
            Backend::Local(_, repo) => Ok(repo.batch_update_last_seen(rows).await?),
            Backend::Remote(view) => {
                self.checked(view, |c| async move { c.observe(rows).await })
                    .await
            }
        }
    }

    pub async fn cleanup(self, days: u32, limit: u32) -> Result<u64> {
        match self.backend {
            Backend::Local(_, repo) => Ok(repo.cleanup_expired(days, limit).await?),
            Backend::Remote(view) => {
                self.checked(view, |c| async move { c.cleanup(days, limit).await })
                    .await
            }
        }
    }

    pub async fn stats(self) -> Result<presence::PresenceStats> {
        match self.backend {
            Backend::Local(_, repo) => Ok(repo.get_stats().await?),
            Backend::Remote(view) => self.checked(view, |c| async move { c.stats().await }).await,
        }
    }
}
