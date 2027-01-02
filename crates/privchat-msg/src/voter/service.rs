//! A committed coordinator term owns the barrier and the deferred listeners.
//! Remote serving needs no local projector implementation or database handle.
use super::super::{kernel, storage};
use super::{Client, Leadership, PeerKeys, Projector};
use anyhow::Result;
use kernel::{
    bootstrap::{self, Bound, Workers},
    embedded::Decoder,
    serving::Coordinator,
};
use privchat_internal::{
    ports::{EmbeddedProjection, RouteDirectory, SequenceRepair},
    remote_projection::{Remote, WriterSession},
};
use std::{future::Future, sync::Arc};

struct Owner {
    client: Arc<Client>,
    term: u64,
    retire: fn() -> !,
}

impl Owner {
    fn coordinator(&self) -> Coordinator<'_> {
        Coordinator {
            reads: self.client.reads(),
            routes: &self.client.routes,
            reached: self.client.hooks.reached,
            term: self.term,
            retire: self.retire,
        }
    }
}

pub struct Service<F> {
    owner: Owner,
    projects: Vec<Projector>,
    ingress: std::pin::Pin<Box<F>>,
}

impl Leadership {
    /// Even constructing the application ingress future is deferred until
    /// recovery succeeds. No Gate traffic or partition edits before then.
    pub fn bind<F: Future<Output = Result<()>>>(
        self,
        open: impl FnOnce(Vec<String>, u64, PeerKeys) -> F,
    ) -> Service<impl Future<Output = Result<()>>> {
        let Self {
            term,
            projects,
            endpoints,
            client,
            ingress_keys,
            plan,
            retire,
        } = self;
        let owner = Owner {
            client: client.clone(),
            term,
            retire,
        };
        let ingress = async move {
            tokio::select! {
                result = Box::pin(open(endpoints, term, ingress_keys)) => result,
                result = client.monitor(plan) => result,
            }
        };
        Service {
            owner,
            projects,
            // One allocation per leadership term, never per message. Do not
            // copy the entire server future into every recovery/select frame.
            ingress: Box::pin(ingress),
        }
    }
}

impl<F: Future<Output = Result<()>>> Service<F> {
    pub async fn remote(self, remote: Remote, writer: &impl WriterSession) -> Result<()> {
        if remote.plans_enabled() {
            let permits = privchat_internal::remote_projection::DevicePermits {
                remote: remote.clone(),
                term: self.owner.term,
                retire: self.owner.retire,
                claim: |id, term, entries| crate::reconciliation::bind_payloads(id, term, entries),
            };
            anyhow::ensure!(self.owner.client.permits.set(permits).is_ok(), "duplicate permit source");
        }
        self.owner
            .coordinator()
            .remote::<storage::Reader>(self.projects, remote, writer, self.ingress)
            .await
    }

    pub async fn local<S: EmbeddedProjection>(self, source: &S) -> Result<()> {
        self.local_with(|projects| start_local(projects, source))
            .await
    }

    // Keep the cursor check ahead of every possible store access, including
    // in the isolated voter fixture that rejects mismatched progress channels.
    pub(crate) async fn local_with<
        R: RouteDirectory + SequenceRepair,
        B: Future<Output = Result<(R, Workers)>>,
    >(
        self,
        start: impl FnOnce(Vec<Projector>) -> B,
    ) -> Result<()> {
        let term = self.owner.term;
        bootstrap::validate_serving(&self.projects, term, &self.owner.client.persisted)?;
        let (store, workers) = start(self.projects).await?;
        self.owner
            .coordinator()
            .serve(
                workers,
                |_| async move {
                    store.repair_sequences(term).await?;
                    Ok(store)
                },
                self.ingress,
            )
            .await
    }
}

pub(crate) async fn start_local<S: EmbeddedProjection>(
    projects: Vec<Projector>,
    source: &S,
) -> Result<(S::Store, Workers)> {
    bootstrap::start::<S::Startup, storage::Reader, _>(projects, source, run_local::<S>).await
}

async fn run_local<S: EmbeddedProjection>(worker: Bound, db: S::Store) {
    #[cfg(test)]
    if worker.config().group == 1
        && std::env::var("PRIVCHAT_PROJECTOR_FIXTURE").as_deref() == Ok("1")
    {
        let marker = worker.config().dir.join("stop-projector");
        tokio::select! {
            _=worker.run::<Decoder<storage::Reader, S::Image>>(db)=>{},
            _=async {
                while std::fs::remove_file(&marker).is_err() {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }=>{},
        }
        return;
    }
    worker.run::<Decoder<storage::Reader, S::Image>>(db).await;
}
