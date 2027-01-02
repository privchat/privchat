//! Login authority is selected before handlers are constructed. A remote
//! writer has no pool, including while its directory lease is unavailable.
use super::{
    history,
    planning::{self, Reply, Request},
    standalone, CreateLoginLogRequest, LoginLog,
};
use anyhow::{bail, ensure, Result};
use privchat_internal::{directory_agent::View, directory_link::moderation::Remote};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

pub enum Mode {
    Embedded,
    History(View),
    Writer(View),
    Planner(View),
}

enum Backend {
    Local(Arc<PgPool>, Option<View>),
    Writer(View),
    Planner(View),
}

pub struct Access(Backend);

impl Mode {
    pub fn standalone(history: Option<View>, writer: bool) -> Result<Self> {
        Ok(match (history, writer) {
            (None, false) => Self::Embedded,
            (None, true) => bail!("missing standalone login history"),
            (Some(view), false) => Self::History(view),
            (Some(view), true) => Self::Writer(view),
        })
    }

    pub fn bind(self, pool: impl FnOnce() -> Arc<PgPool>) -> Result<Access> {
        let backend = match self {
            Self::Embedded => Backend::Local(pool(), None),
            Self::History(view) => {
                ensure!(view.remote_moderation(), "missing login history link");
                Backend::Local(pool(), Some(view))
            }
            Self::Writer(view) => {
                ensure!(
                    view.remote_moderation() && !view.remote_moderation_plans(),
                    "invalid login writer link"
                );
                Backend::Writer(view)
            }
            Self::Planner(view) => {
                ensure!(view.remote_moderation_plans(), "missing login planner link");
                Backend::Planner(view)
            }
        };
        Ok(Access(backend))
    }
}

impl Access {
    pub fn writes_remotely(&self) -> bool {
        matches!(self.0, Backend::Writer(_))
    }

    pub async fn history(&self, request: history::Request, trace: Uuid) -> Result<history::Answer> {
        let view = match &self.0 {
            Backend::Local(pool, None) => return request.execute(pool).await,
            Backend::Local(_, Some(v)) | Backend::Writer(v) | Backend::Planner(v) => v,
        };
        let data = Remote { view, trace }
            .login_history(&request.encode()?)
            .await?;
        request.decode_reply(&data)
    }

    pub async fn preview(&self, request: Request, trace: Uuid) -> Result<Reply> {
        let view = match &self.0 {
            Backend::Local(pool, None) => return request.execute(pool).await,
            Backend::Planner(v) => v,
            _ => bail!("standalone login backend cannot plan regional writes"),
        };
        let data = Remote { view, trace }
            .login_plan(&request.encode()?)
            .await?;
        request.decode_reply(&data)
    }

    async fn write(view: &View, request: Request, trace: Uuid) -> Result<Reply> {
        let data = Remote { view, trace }
            .login_write(&request.encode()?)
            .await?;
        request.decode_reply(&data)
    }

    pub async fn create(
        &self,
        req: CreateLoginLogRequest,
        queue: bool,
        trace: Uuid,
    ) -> Result<(LoginLog, bool)> {
        let view = match &self.0 {
            Backend::Local(pool, _) => return standalone::create(pool, req).await,
            Backend::Writer(v) => v,
            Backend::Planner(_) => bail!("login requires regional proposal"),
        };
        let request = if queue {
            Request::QueueLogin(Box::new(req))
        } else {
            Request::Create(Box::new(req))
        };
        let Reply::Login { row, created } = Self::write(view, request, trace).await? else {
            bail!("missing login write response")
        };
        Ok((*row, created))
    }

    pub async fn notify(&self, id: i64, method: &str, at: i64, trace: Uuid) -> Result<()> {
        match &self.0 {
            Backend::Local(pool, _) => standalone::notify(pool, id, method, at).await,
            Backend::Writer(v) => {
                Self::write(
                    v,
                    Request::Notify {
                        id,
                        method: method.into(),
                        at,
                    },
                    trace,
                )
                .await?;
                Ok(())
            }
            Backend::Planner(_) => bail!("login requires regional proposal"),
        }
    }

    pub async fn pending(&self, trace: Uuid) -> Result<Vec<planning::PendingNotice>> {
        let request = Request::ClaimNotices;
        let reply = match &self.0 {
            Backend::Local(pool, _) => {
                request.decode_reply(&planning::claim_notices(pool).await?)?
            }
            Backend::Planner(view) => {
                request.decode_reply(&Remote { view, trace }.login_claim().await?)?
            }
            Backend::Writer(view) => Self::write(view, request, trace).await?,
        };
        let Reply::Notices(rows) = reply else {
            bail!("missing login notices")
        };
        Ok(rows)
    }
}
