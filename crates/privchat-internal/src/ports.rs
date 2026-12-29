//! Recovery authority stays with Msg. Only Logic may repair database sequences.
#[async_trait::async_trait]
pub trait SequenceRepair: Send + Sync {
    /// Must reject stale coordinator terms under the writer fence.
    async fn repair_sequences(&self, coordinator_term: u64) -> anyhow::Result<()>;
}

/// Physical identity required to reconcile a crashed multipart upload.
pub struct PublishedObject {
    pub uploader_id: u64,
    pub plaintext_size: u64,
    pub plaintext_sha256: String,
    pub file_path: String,
    pub storage_source_id: u32,
}

#[async_trait::async_trait]
pub trait PublicationLookup: Send + Sync {
    /// An unavailable authority must return an error, never an absent row.
    async fn published_object(&self, file_id: u64) -> anyhow::Result<Option<PublishedObject>>;
}

#[async_trait::async_trait]
impl<T: PublicationLookup + ?Sized> PublicationLookup for std::sync::Arc<T> {
    async fn published_object(&self, file_id: u64) -> anyhow::Result<Option<PublishedObject>> {
        self.as_ref().published_object(file_id).await
    }
}

/// Msg interprets the WAL context. Logic applies this decision alongside the image.
pub enum RouteWrite {
    None,
    Check {
        partition: usize,
        epoch: i64,
    },
    Move {
        partition: usize,
        epoch: i64,
        to: usize,
    },
}

pub struct ProjectionBatch<I> {
    pub entries: Vec<(Vec<u8>, I)>,
    pub last_term: i64,
}

/// Invoked under a fenced cursor. No SQL handles cross this interface.
pub trait ProjectionSource: Send {
    type Image: Send;
    fn read_prefix(
        &mut self,
        durable: (u64, i64),
    ) -> impl std::future::Future<Output = anyhow::Result<Option<ProjectionBatch<Self::Image>>>> + Send;
    fn route(&self, ctx: &[u8], image: &Self::Image) -> anyhow::Result<RouteWrite>;
    /// Called immediately before COMMIT, even when its outcome will be unknown.
    fn attempting(&mut self, next: (u64, i64));
}
