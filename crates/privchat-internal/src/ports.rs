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
#[derive(Clone, Copy)]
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

/// Consume one projection image in the existing WAL JSON format.
/// A WAL reader can transfer its buffer directly to the msgtrans request.
pub trait ProjectionWire: Send {
    fn into_wire(self) -> anyhow::Result<Vec<u8>>;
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
    fn attempting(&mut self, next: (u64, i64)) -> anyhow::Result<()>;
}

#[derive(Debug)]
pub struct FenceLost(pub &'static str);
impl std::fmt::Display for FenceLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for FenceLost {}

/// Transactional sink for an ordered prefix. The cursor and effects must
/// commit together. Return the exact index observed or committed.
pub trait ProjectionTarget<I: Send>: Send + Sync {
    fn project<S: ProjectionSource<Image = I>>(
        &self,
        identity: String,
        group: usize,
        term: i64,
        deadline: std::time::Duration,
        source: &mut S,
    ) -> impl std::future::Future<Output = anyhow::Result<u64>> + Send;
}

/// Explicit partition IDs let Msg reject out-of-order, duplicate or missing rows.
#[derive(Clone, Copy, Debug)]
pub struct PartitionRoute {
    pub partition: usize,
    pub owner: usize,
    pub epoch: i64,
}

pub trait RouteDirectory {
    fn directory(
        &self,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<PartitionRoute>>> + Send;
}

/// One transaction across every group. Dropping a partially bound session
/// must abort it. The verifier returns a log term plus an opaque Msg proof.
pub trait ProjectionBootstrap: Sized + Send {
    type Source: ?Sized + Sync;
    type Store: Send;
    fn open(
        source: &Self::Source,
        groups: usize,
        verify_empty: impl std::future::Future<Output = anyhow::Result<()>> + Send,
    ) -> impl std::future::Future<Output = anyhow::Result<Self>> + Send;
    fn fence<T: Send, F>(
        self,
        group: usize,
        identity: String,
        term: i64,
        applied: i64,
        verify: impl FnOnce(i64) -> F + Send,
    ) -> impl std::future::Future<Output = anyhow::Result<(Self, i64, T)>> + Send
    where
        F: std::future::Future<Output = anyhow::Result<(i64, T)>> + Send;
    fn finish(self) -> impl std::future::Future<Output = anyhow::Result<Self::Store>> + Send;
}

/// An embedded Logic record stays typed from WAL decode through transaction
/// apply. The Msg caller validates the route context independently.
pub trait EmbeddedImage: Send + 'static {
    fn rejected() -> Self;
    fn decode_wal(data: &[u8]) -> anyhow::Result<Self>
    where
        Self: Sized;
    fn batch_boundary(&self) -> bool;
    fn projection_partition(&self, single_group: bool) -> anyhow::Result<Option<usize>>;
}

/// Logic owns the database and the fenced transactional store. Msg owns
/// the journal, the complete group list and the worker lifetime.
pub trait EmbeddedProjection: Sync + 'static {
    type Image: EmbeddedImage;
    type Store: ProjectionTarget<Self::Image> + RouteDirectory + SequenceRepair + Clone + 'static;
    type Startup: ProjectionBootstrap<Source = Self, Store = Self::Store>;
}
