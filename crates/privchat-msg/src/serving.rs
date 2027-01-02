//! One fenced serving term. The application supplies the writer session
//! and a lazy ingress future. Neither the WAL nor the remote path needs SQL.
use crate::{
    bootstrap::{self, Bound, Projector, Workers},
    image::RemoteDecoder,
    projector::Journal,
    quorum::Reads,
    series::Routes,
};
use anyhow::Result;
use privchat_internal::{
    ports::RouteDirectory,
    remote_projection::{Remote, RemoteStartup, WriterSession},
};
use std::future::Future;

pub struct Coordinator<'a> {
    pub reads: Reads<'a>,
    pub routes: &'a Routes,
    pub reached: fn(),
    pub term: u64,
    pub retire: fn() -> !,
}

impl Coordinator<'_> {
    pub async fn remote<J: Journal + 'static>(
        self,
        projects: Vec<Projector>,
        remote: Remote,
        writer: &impl WriterSession,
        ingress: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        let term = self.term;
        bootstrap::validate_serving(&projects, term, self.reads.persisted)?;
        remote.mark_writer(writer, term).await?;
        let inventory = remote.recover_admissions(term).await?;
        if inventory.count() != 0 {
            let evidence =
                crate::reconciliation::reconcile(&projects, term, inventory.bound.clone()).await?;
            let proof = evidence.settlement(projects.iter().map(|p| p.0.identity()), inventory)?;
            remote.settle_admissions(&proof).await?;
        }
        eprintln!("coordinator startup writer_marked");
        let (_, workers) = bootstrap::start::<RemoteStartup, J, _>(
            projects,
            &(remote.clone(), i64::try_from(term)?),
            Bound::run::<RemoteDecoder<J>>,
        )
        .await?;
        self.serve(
            workers,
            |positions| remote.recover(term, positions),
            ingress,
        )
        .await
    }

    pub async fn serve<R: RouteDirectory, F: Future<Output = Result<R>>>(
        self,
        workers: Workers,
        recover: impl FnOnce(Vec<u64>) -> F,
        ingress: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        let recovery = bootstrap::prepare_routes(self.reads, self.routes, self.reached, recover);
        workers.supervise(recovery, ingress, self.retire).await
    }
}
