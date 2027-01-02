//! Bounded per-channel coalescing of already waiting, authenticated messages.
//! The first request starts immediately. Every log record remains an ordinary
//! V1 message with its own index, PTS, durable claim, ID and outbox row.
use super::*;
use crate::error::ServerError;
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex as SyncMutex,
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, Semaphore};

type Reply = crate::error::Result<DeviceCommit>;
// Limit how many senders must wait for the last result of a series.
// The Raft decoder continues to accept older eight-entry batches.
fn take_pair<T>(
    queue: &mut VecDeque<T>,
    expired: impl Fn(&T) -> bool,
    conflicts: impl Fn(&T, &T) -> bool,
) -> Vec<T> {
    let mut pair = Vec::with_capacity(2);
    while pair.len() < 2 {
        let Some(next) = queue.front() else { break };
        if expired(next) {
            queue.pop_front();
            continue;
        }
        if pair.first().is_some_and(|first| conflicts(first, next)) {
            // A retry must see the first claim's durable result. Do not
            // skip past it or give it a speculative second PTS.
            break;
        }
        pair.push(queue.pop_front().unwrap());
    }
    pair
}

const WAIT_LIMIT: Duration = Duration::from_secs(6);
static SLOTS: Semaphore = Semaphore::const_new(256);

struct Pending {
    request: AtomicMessageCommitRequest,
    version: i64,
    answer: oneshot::Sender<Reply>,
    since: Instant,
    _permit: tokio::sync::SemaphorePermit<'static>,
}
impl Pending {
    fn device(&self) -> &str {
        &self
            .request
            .client_registry_claim
            .as_ref()
            .expect("queued client claim")
            .device_id
    }
    fn fence(&self) -> DeviceFence<'_> {
        DeviceFence {
            device: self.device(),
            version: self.version,
        }
    }
    fn expired(&self) -> bool {
        self.since.elapsed() >= WAIT_LIMIT || self.answer.is_closed()
    }
}
#[derive(Default)]
pub(crate) struct Waiting(SyncMutex<HashMap<u64, VecDeque<Pending>>>);

// Dropping a leader or unwinding a worker must not strand waiters. Remove the
// empty queue while holding the same mutex as registration to prevent ABA.
struct Owner {
    table: Arc<Waiting>,
    channel: u64,
    live: bool,
}
impl Owner {
    fn take(&mut self) -> Vec<Pending> {
        let mut channels = self.table.0.lock().unwrap();
        let queue = channels.get_mut(&self.channel).unwrap();
        let batch = take_pair(queue, Pending::expired, |a, b| {
            let left = &a.request.message;
            let right = &b.request.message;
            left.sender_id == right.sender_id
                && left.local_message_id == right.local_message_id
                && a.device() == b.device()
        });
        if batch.is_empty() {
            channels.remove(&self.channel);
            self.live = false;
        }
        batch
    }
    async fn drain(mut self, repo: PgMessageRepository, mut batch: Vec<Pending>) {
        loop {
            batch.retain(|job| !job.expired());
            if !batch.is_empty() {
                repo.complete_channel_batch(batch).await;
            }
            batch = self.take();
            if batch.is_empty() {
                return;
            }
        }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        if self.live {
            self.table.0.lock().unwrap().remove(&self.channel);
        }
    }
}
pub(super) fn busy() -> ServerError {
    ServerError::ServiceUnavailable(
        "channel queue unavailable; retry with original client key".into(),
    )
}

enum Attempt {
    // No ordinary message was handed to Raft. A refusal may already have
    // been recorded; never execute that one twice.
    Serial(Option<(usize, ServerError)>),
    Sent(Result<Vec<AtomicMessageCommitResult>>),
}

impl PgMessageRepository {
    pub(crate) async fn propose_message(
        &self,
        r: AtomicMessageCommitRequest,
        fence: Option<DeviceFence<'_>>,
    ) -> Reply {
        // Keep queueing experimental until the cold-start P99 gate passes.
        static ENABLED: OnceLock<bool> = OnceLock::new();
        if !*ENABLED
            .get_or_init(|| std::env::var("PRIVCHAT_RAFT_CHANNEL_BATCH").as_deref() == Ok("1"))
        {
            return self.propose_one(r, fence).await;
        }
        let Some(fence) = fence else {
            return self.propose_one(r, None).await;
        };
        if r.client_registry_claim
            .as_ref()
            .is_none_or(|c| c.device_id != fence.device)
            || r.message.local_message_id.unwrap_or(0) == 0
            || r.dedup_key.is_some()
            || !r.attachment_refs.is_empty()
            || r.message.content.len() > 65536
        {
            return self.propose_one(r, Some(fence)).await;
        }
        let channel = r.message.channel_id;
        let (owner, rx) = {
            let mut channels = self.waiting.0.lock().unwrap();
            if let Some(queue) = channels.get_mut(&channel) {
                if queue.len() >= 32 {
                    return Err(busy());
                }
                let permit = SLOTS.try_acquire().map_err(|_| busy())?;
                let (answer, rx) = oneshot::channel();
                queue.push_back(Pending {
                    request: r,
                    version: fence.version,
                    answer,
                    since: Instant::now(),
                    _permit: permit,
                });
                (None, Some(rx))
            } else {
                channels.insert(channel, VecDeque::new());
                let owner = Owner {
                    table: self.waiting.clone(),
                    channel,
                    live: true,
                };
                (Some((owner, r)), None)
            }
        };
        if let Some(rx) = rx {
            mark(Stage::Registry);
            let outcome = tokio::time::timeout(WAIT_LIMIT, rx).await;
            mark(Stage::Queued);
            return outcome.map_err(|_| busy())?.map_err(|_| busy())?;
        }
        let (mut owner, r) = owner.expect("first channel writer");
        let first = self.propose_one(r, Some(fence)).await;
        let next = owner.take();
        if !next.is_empty() {
            tokio::spawn(owner.drain(self.clone(), next));
        }
        first
    }

    async fn complete_channel_batch(&self, batch: Vec<Pending>) {
        match self.try_channel_batch(&batch).await {
            Attempt::Sent(Ok(rows)) => {
                for (job, result) in batch.into_iter().zip(rows) {
                    let _ = job.answer.send(Ok(DeviceCommit::Full(result)));
                }
            }
            Attempt::Sent(Err(e)) => {
                for job in batch {
                    let error = if e.is::<ProposalUnconfirmed>() || e.is::<AdmissionRejected>() {
                        busy()
                    } else {
                        failure(&e)
                    };
                    let _ = job.answer.send(Err(error));
                }
            }
            Attempt::Serial(mut failed) => {
                for (i, job) in batch.into_iter().enumerate() {
                    if failed.as_ref().is_some_and(|(index, _)| *index == i) {
                        let _ = job.answer.send(Err(failed.take().unwrap().1));
                    } else if !job.expired() {
                        let result = self
                            .propose_one_while(job.request.clone(), Some(job.fence()), || {
                                !job.expired()
                            })
                            .await;
                        let _ = job.answer.send(result);
                    }
                }
            }
        }
    }

    async fn try_channel_batch(&self, jobs: &[Pending]) -> Attempt {
        let [first, second] = jobs else {
            return Attempt::Serial(None);
        };
        let left = &first.request.message;
        let right = &second.request.message;
        if left.channel_id != right.channel_id
            || (left.sender_id == right.sender_id
                && left.local_message_id == right.local_message_id
                && first.device() == second.device())
        {
            return Attempt::Serial(None);
        }
        let _guards = match message_order(&first.request, Some(&second.request)).await {
            Ok(g) => g,
            Err(e) => return Attempt::Sent(Err(e)),
        };
        if jobs.iter().any(Pending::expired) {
            return Attempt::Serial(None);
        }
        // Both namespaces are locked. Overlap independent reads, preserving
        // FIFO error handling and serial replay for existing claims.
        let (a, b) = tokio::join!(
            self.projected_claim(left.sender_id, first.device(), left.local_message_id.unwrap()),
            self.projected_claim(right.sender_id, second.device(), right.local_message_id.unwrap()),
        );
        for (i, receipt) in [a, b].into_iter().enumerate() {
            match receipt {
                Ok(None) => {}
                Ok(Some(_)) => return Attempt::Serial(None),
                Err(e) => return Attempt::Serial(Some((i, e))),
            }
        }
        if jobs.iter().any(Pending::expired) {
            return Attempt::Serial(None);
        }
        let mut tx = match Authorization::begin(
            self,
            &[(&first.request, first.fence()), (&second.request, second.fence())],
            false,
        ).await {
            Ok(Some(tx)) => tx,
            Ok(None) => return Attempt::Serial(None),
            Err(e) => return Attempt::Sent(Err(e)),
        };
        let mut rows = Vec::with_capacity(jobs.len());
        let mut bytes = Vec::with_capacity(jobs.len());
        let mut size = 0;
        for (i, job) in jobs.iter().enumerate() {
            let (next, image, result) = match self.prepare_authorized(
                tx,
                job.request.clone(),
                Some(job.fence()),
                i as i64,
                None,
            )
            .await
            {
                Ok(prepared) => prepared,
                Err(e) => return Attempt::Serial(Some((i, e))),
            };
            tx = next;
            let data = match image
                .validate()
                .and_then(|_| Ok(serde_json::to_vec(&image)?))
            {
                Ok(data) => data,
                Err(e) => return Attempt::Serial(Some((i, failure(e)))),
            };
            size += data.len();
            if size > 1024 * 1024 {
                return Attempt::Serial(None);
            }
            rows.push(result);
            bytes.push(data);
        }
        // Never remove a prepared prefix and reuse its successor's PTS.
        // Serial fallback skips cancelled jobs and prepares fresh offsets.
        if jobs.iter().any(Pending::expired) {
            return Attempt::Serial(None);
        }
        let (_order, result) = tx.submit(_guards, ProposalPayload::Pair(bytes)).await;
        Attempt::Sent(result.map(|_| rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires migrated isolated PostgreSQL"]
    async fn regional_series_prefix_retry_in_postgres() -> Result<()> {
        use crate::{model::message::Message, repository::message_repo::ClientRegistryClaim};
        use privchat_protocol::{ContentMessageType, MessagePayloadEnvelope, NewMessageEvent};
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?)
            .await?;
        let repo = PgMessageRepository::new(Arc::new(pool.clone()));
        for table in [
            "users",
            "channels",
            "devices",
            "blacklist",
            "friendships",
            "channel_pts",
            "messages",
            "user_channels",
            "commit_log",
            "client_msg_registry",
            "message_dispatch_outbox",
            "message_dispatch_recipient",
        ] {
            sqlx::query(&format!(
                "CREATE TEMP TABLE privchat_{table} (LIKE public.privchat_{table} INCLUDING ALL)"
            ))
            .execute(&pool)
            .await?;
        }
        sqlx::raw_sql("CREATE TEMP SEQUENCE privchat_commit_log_id_seq;
            INSERT INTO privchat_users(user_id,username,qr_key) VALUES
                (41,'series_sender','series_sender'),(42,'series_peer','series_peer');
            INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id,sync_version)
                VALUES(7,0,41,42,1)").execute(&pool).await?;
        let device = crate::auth::generate_device_id();
        sqlx::query(
            "INSERT INTO privchat_devices(device_id,user_id,device_type) VALUES($1,41,'test')",
        )
        .bind(crate::auth::parse_device_id(&device)?)
        .execute(&pool)
        .await?;
        let fence = || {
            Some(DeviceFence {
                device: &device,
                version: 1,
            })
        };
        let request = |id, local| {
            let mut message =
                Message::new(7, 41, format!("series-{local}"), ContentMessageType::Text);
            message.message_id = id;
            message.local_message_id = Some(local);
            AtomicMessageCommitRequest {
                event: CanonicalTimelineEvent::NewMessage(NewMessageEvent {
                    message_type: message.message_type,
                    payload: MessagePayloadEnvelope {
                        content: message.content.clone(),
                        ..Default::default()
                    },
                }),
                message,
                dedup_key: None,
                channel_type: 1,
                sender_username: None,
                attachment_refs: vec![],
                client_registry_claim: Some(ClientRegistryClaim {
                    device_id: device.clone(),
                    decision: "accepted".into(),
                }),
            }
        };
        let original = request(70, 80);
        let mut retry = request(71, 80);
        retry.message.channel_id += 1;
        assert!(claim_slot(&original).is_some());
        assert_eq!(claim_slot(&original), claim_slot(&retry));
        retry.client_registry_claim = None;
        assert_eq!(claim_slot(&retry), None);

        // Block the pair on the only PG connection, then cancel its first
        // caller. The surviving request cannot inherit the second offset.
        {
            let queued = |id| {
                let (answer, rx) = oneshot::channel();
                (
                    Pending {
                        request: request(id, id),
                        version: 1,
                        answer,
                        since: Instant::now(),
                        _permit: SLOTS.try_acquire().unwrap(),
                    },
                    rx,
                )
            };
            let (a, first_rx) = queued(80);
            let (b, _second_rx) = queued(81);
            let jobs = [a, b];
            let connection = pool.acquire().await?;
            let mut pair = std::pin::pin!(repo.try_channel_batch(&jobs));
            assert!(futures::poll!(&mut pair).is_pending());
            drop(first_rx);
            drop(connection);
            assert!(matches!(pair.await, Attempt::Serial(None)));
            assert!(jobs[0].expired());
            assert!(!jobs[1].expired());
        }

        // Model cancellation while preparing a queued singleton. A missing
        // guard would try to submit without an installed Raft authority.
        let polls = std::sync::atomic::AtomicUsize::new(0);
        let cancelled = repo
            .propose_one_while(request(100, 70), fence(), || {
                polls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0
            })
            .await;
        assert!(matches!(cancelled, Err(ServerError::ServiceUnavailable(_))));
        assert_eq!(polls.into_inner(), 2);

        let (tx, first, expected) = repo.prepare_message(
            crate::regional::Admission::begin(&pool).await?,
            request(101, 71),
            fence(),
            0,
            None,
        )
        .await?;
        let (tx, lost, _) =
            repo.prepare_message(tx, request(102, 72), fence(), 1, None).await?;
        tx.release().await?;
        // Model replay of the elected prefix before the coordinator admits retries.
        let mut tx = pool.begin().await?;
        first.persist(&mut tx).await?;
        tx.commit().await?;
        let fresh = || std::future::ready(Ok(()));
        assert!(repo.confirm_applied(&expected, fence().unwrap(), fresh()).await);
        assert!(!repo.confirm_applied(&expected, fence().unwrap(),
            std::future::ready(Err(anyhow::anyhow!("no quorum")))).await);
        assert!(!repo.confirm_applied(&expected, DeviceFence { device: &device, version: 2 },
            fresh()).await);
        assert!(!repo.confirm_applied(&expected, fence().unwrap(),
            std::future::pending()).await);
        let wrong_device = crate::auth::generate_device_id();
        assert!(!repo.confirm_applied(&expected, DeviceFence {
            device: &wrong_device, version: 1,
        }, fresh()).await);
        for i in 0..8 {
            let mut mismatch = expected.clone();
            match i {
                0 => mismatch.message.message_id += 1,
                1 => mismatch.message.pts = Some(2),
                2 => mismatch.message.channel_id += 1,
                3 => mismatch.message.local_message_id = Some(72),
                4 => mismatch.message.sender_id += 1,
                5 => mismatch.event_id = None,
                6 => mismatch.event_id = Some(expected.event_id.unwrap() + 1),
                _ => mismatch.message.created_at += chrono::Duration::milliseconds(1),
            }
            assert!(!repo.confirm_applied(&mismatch, fence().unwrap(), fresh()).await);
        }
        // A matching key alone is not proof of a live accepted event.
        for (change, restore) in [
            ("UPDATE pg_temp.privchat_messages SET revoked=true", "UPDATE pg_temp.privchat_messages SET revoked=false"),
            ("UPDATE pg_temp.privchat_messages SET deleted=true", "UPDATE pg_temp.privchat_messages SET deleted=false"),
            ("UPDATE pg_temp.privchat_client_msg_registry SET decision='rejected'",
             "UPDATE pg_temp.privchat_client_msg_registry SET decision='accepted'"),
            ("UPDATE pg_temp.privchat_commit_log SET channel_type=2",
             "UPDATE pg_temp.privchat_commit_log SET channel_type=1"),
        ] {
            sqlx::query(change).execute(&pool).await?;
            assert!(!repo.confirm_applied(&expected, fence().unwrap(), fresh()).await);
            sqlx::query(restore).execute(&pool).await?;
            assert!(repo.confirm_applied(&expected, fence().unwrap(), fresh()).await);
        }
        let mut conflict = request(104, 71);
        conflict.channel_type = 2;
        assert!(matches!(repo.propose_one(conflict, fence()).await, Err(ServerError::Validation(_))));
        let mut impostor = request(104, 71);
        impostor.client_registry_claim.as_mut().unwrap().device_id = wrong_device;
        assert!(matches!(repo.propose_one(impostor, fence()).await, Err(ServerError::Unauthorized(_))));
        assert!(matches!(repo.propose_one(request(104, 71), Some(DeviceFence {
            device: &device, version: 2,
        })).await, Err(ServerError::Unauthorized(_))));
        let duplicate = repo.propose_one(request(104, 71), fence()).await?;
        let DeviceCommit::Replay(row) = duplicate else {
            anyhow::bail!("expected compact device receipt");
        };
        assert_eq!((row.message, row.pts), (101, 1));
        assert!(repo
            .projected_claim(41, &device, 72)
            .await?
            .is_none());
        let (tx, retry, _) = repo.prepare_message(
            crate::regional::Admission::begin(&pool).await?,
            request(103, 72),
            fence(),
            0,
            None,
        )
        .await?;
        tx.release().await?;
        let mut tx = pool.begin().await?;
        retry.persist(&mut tx).await?;
        tx.commit().await?;
        let mut tx = pool.begin().await?;
        assert!(lost.persist(&mut tx).await.is_err());
        tx.rollback().await?;
        let duplicate = repo.propose_one(request(105, 72), fence()).await?;
        let DeviceCommit::Replay(row) = duplicate else {
            anyhow::bail!("expected compact device receipt");
        };
        assert_eq!((row.message, row.pts), (103, 2));
        let counts: (i64, i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT
            (SELECT current_pts FROM privchat_channel_pts WHERE channel_id=7),
            (SELECT count(*) FROM privchat_messages),
            (SELECT count(*) FROM privchat_commit_log),
            (SELECT count(*) FROM privchat_client_msg_registry),
            (SELECT count(*) FROM privchat_message_dispatch_outbox),
            (SELECT count(*) FROM privchat_message_dispatch_recipient)",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(counts, (2, 2, 2, 2, 2, 4));
        Ok(())
    }

    #[test]
    fn pairs_preserve_fifo_and_do_not_speculate_on_duplicate_claims() {
        let mut q = VecDeque::from([0, 1, 0, 1, 2, 0, 3, 4, 5, 0]);
        let mut take = || take_pair(&mut q, |v| *v == 0, |a, b| a == b);
        assert_eq!(take(), [1]);
        assert_eq!(take(), [1, 2]);
        assert_eq!(take(), [3, 4]);
        assert_eq!(take(), [5]);
        assert!(take().is_empty());
        assert!(q.is_empty());
    }

    #[test]
    fn cancelled_owner_cleans_up_without_removing_successor() {
        let table = Arc::new(Waiting::default());
        let register = || {
            assert!(table.0.lock().unwrap().insert(7, VecDeque::new()).is_none());
            Owner {
                table: table.clone(),
                channel: 7,
                live: true,
            }
        };
        let mut old = register();
        assert!(old.take().is_empty());
        let successor = register();
        drop(old);
        assert!(table.0.lock().unwrap().contains_key(&7));
        drop(successor);
        assert!(table.0.lock().unwrap().is_empty());
    }
}

#[cfg(all(test, unix))]
mod remote_test;
