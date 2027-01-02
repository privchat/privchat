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
        let count = inventory.count();
        if count != 0 {
            let mut matched = 0;
            if !inventory.bound.is_empty() {
                let evidence = crate::reconciliation::reconcile(&projects, term, inventory.bound).await?;
                matched = evidence.prefixes.iter().map(|(_, entries)| entries.len()).sum::<usize>();
            }
            // Read-only evidence cannot release locks or authorize serving.
            let error = privchat_internal::ports::FenceLost("unresolved regional admissions");
            return Err(anyhow::Error::new(error)
                .context(format!("{count} unresolved batches, {matched} applied messages")));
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
