//! The source group's final entry fences the old route in the same transaction
//! as its PG cursor. Until that transaction completes the partition stays frozen.
use super::*;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::RwLock;
pub(super) const MOVE: &[u8] = b"partition-move-v1:";
const DATA: &[u8] = b"partition-data-v1:";
type Route = (usize, i64);
pub(super) type Routes = Vec<RwLock<Option<Route>>>;

#[derive(serde::Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    partition: usize,
    from: usize,
    to: usize,
    epoch: i64,
}
impl Plan {
    pub(super) fn validate_source(&self, c: &Config) -> Result<()> {
        self.validate(c.groups)?;
        ensure!(self.from == c.group, "misrouted partition handoff");
        Ok(())
    }
    fn validate(&self, groups: usize) -> Result<()> {
        ensure!(
            self.partition < 4096
                && self.from < groups
                && self.to < groups
                && self.from != self.to
                && (0..i64::MAX).contains(&self.epoch),
            "invalid partition handoff"
        );
        Ok(())
    }
}

pub(super) fn partition(image: &regional::Image) -> Result<usize> {
    let ch = match image {
        regional::Image::V1(e) => e.commit["channel_id"]
            .as_u64()
            .context("missing partition key")?,
        regional::Image::SendDenied { channel, .. } | regional::Image::Mute { channel, .. } => {
            u64::try_from(*channel)?
        }
        regional::Image::GroupProfile(p) => u64::try_from(p.channel)?,
        regional::Image::Push(p) => u64::try_from(p.user())?,
        regional::Image::Refresh(r) => u64::try_from(r.user())?,
        regional::Image::LoginAudit(log) => u64::try_from(log.user())?,
        regional::Image::Device(d) => u64::try_from(d.user())?,
        regional::Image::Account(_) => 0,
        regional::Image::Relationship(r) => r.key(),
        regional::Image::CreateDirect(c) => u64::try_from(c.channel)?,
        regional::Image::CreateGroup(c) => u64::try_from(c.channel)?,
        regional::Image::Delivered(r) => r.channel_id,
        regional::Image::ReadCursor(c) => u64::try_from(c.channel)?,
        regional::Image::Membership(m) => u64::try_from(m.channel)?,
        regional::Image::Rejected => 0,
    };
    Ok(channel_partition(ch))
}
pub(super) fn epoch(ctx: &[u8]) -> Result<i64> {
    if ctx.is_empty() {
        return Ok(0);
    }
    let n = i64::from_be_bytes(
        ctx.strip_prefix(DATA)
            .context("unknown route context")?
            .try_into()?,
    );
    ensure!(n >= 0, "invalid epoch");
    Ok(n)
}

pub(super) async fn init(tx: &mut Transaction<'_, Postgres>, groups: usize) -> Result<()> {
    if groups == 1 {
        return Ok(());
    }
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.privchat_raft_routes') IS NOT NULL")
            .fetch_one(&mut **tx)
            .await?;
    // Keep the directory format marker on a separate durable object. Losing
    // the routes table must never cause a return to the bootstrap mapping.
    let initialized:bool=sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid='public.privchat_raft_cursor'::regclass AND attname='route_format' AND NOT attisdropped)").fetch_one(&mut **tx).await?;
    ensure!(!initialized || exists, "partition directory lost");
    if !initialized {
        sqlx::query("ALTER TABLE public.privchat_raft_cursor ADD COLUMN route_format smallint NOT NULL DEFAULT 1 CHECK(route_format=1)").execute(&mut **tx).await?;
    }
    if !exists {
        sqlx::query("CREATE TABLE public.privchat_raft_routes(partition_id int PRIMARY KEY CHECK(partition_id BETWEEN 0 AND 4095), owner_group int NOT NULL,epoch bigint NOT NULL CHECK(epoch>=0),previous_group int,source_index bigint)").execute(&mut **tx).await?;
        sqlx::query("INSERT INTO public.privchat_raft_routes(partition_id,owner_group,epoch) SELECT n,n%$1,0 FROM generate_series(0,4095) n").bind(groups as i32).execute(&mut **tx).await?;
    }
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM public.privchat_raft_routes WHERE owner_group>=0 AND owner_group<$1 AND ((epoch=0 AND owner_group=partition_id%$1) OR (epoch>0 AND previous_group<>owner_group AND source_index>0 AND source_index<=(SELECT persisted FROM public.privchat_raft_cursor WHERE slot=previous_group+1)))").bind(groups as i32).fetch_one(&mut **tx).await?;
    ensure!(count == 4096, "incomplete partition directory");
    Ok(())
}

pub(super) async fn apply(
    tx: &mut Transaction<'_, Postgres>,
    c: &Config,
    idx: u64,
    ctx: &[u8],
    image: &regional::Image,
) -> Result<()> {
    if let Some(data) = ctx.strip_prefix(MOVE) {
        let plan: Plan = serde_json::from_slice(data)?;
        plan.validate(c.groups)?;
        ensure!(
            plan.from == c.group && matches!(image, regional::Image::Rejected),
            "misplaced handoff"
        );
        let r=sqlx::query("UPDATE public.privchat_raft_routes SET owner_group=$1,epoch=epoch+1,previous_group=owner_group,source_index=$2 WHERE partition_id=$3 AND owner_group=$4 AND epoch=$5")
            .bind(plan.to as i32).bind(i64::try_from(idx)?).bind(plan.partition as i32).bind(c.group as i32).bind(plan.epoch).execute(&mut **tx).await?;
        ensure!(r.rows_affected() == 1, "stale handoff");
    } else if c.groups > 1 && !matches!(image, regional::Image::Rejected) {
        let route:(i32,i64)=sqlx::query_as("SELECT owner_group,epoch FROM public.privchat_raft_routes WHERE partition_id=$1 FOR SHARE")
            .bind(partition(image)? as i32).fetch_one(&mut **tx).await?;
        ensure!(
            route == (c.group as i32, epoch(ctx)?),
            "stale partition write"
        );
    }
    Ok(())
}

const ROUTE_WAIT: Duration = Duration::from_secs(2);

async fn route_guard(
    lock: &RwLock<Option<Route>>,
    limit: Duration,
) -> Result<tokio::sync::RwLockReadGuard<'_, Option<Route>>> {
    Ok(timeout(limit, lock.read())
        .await
        .map_err(|_| regional::AdmissionRejected("partition frozen"))?)
}

// Keep every receiver and the route guard until the entire series resolves.
// A single pressure refusal is not proof that no prefix has committed.
pub(super) async fn series_outcome(answers: Vec<oneshot::Receiver<Result<u64>>>) -> Result<()> {
    let results = futures::future::join_all(answers).await;
    if results.len() < 2 {
        return Err(regional::ProposalUnconfirmed.into());
    }
    if results
        .iter()
        .all(|r| matches!(r, Ok(Err(e)) if e.is::<regional::AdmissionRejected>()))
    {
        return Err(regional::AdmissionRejected("entire channel batch refused").into());
    }
    let mut last: Option<u64> = None;
    for result in results {
        let Ok(Ok(index)) = result else {
            return Err(regional::ProposalUnconfirmed.into());
        };
        if index == 0 || last.is_some_and(|n| n.checked_add(1) != Some(index)) {
            return Err(regional::ProposalUnconfirmed.into());
        }
        last = Some(index);
    }
    Ok(())
}

// Restrict the exemption to ordinary, registry-keyed sends. Anything
// touching policy, attachments, dedup keys or multiple timelines is global.
pub(super) fn message_scope(image: &regional::Image) -> Option<(u64, u64)> {
    let regional::Image::V1(e) = image else {
        return None;
    };
    if e.message.is_none()
        || !e.files.is_empty()
        || e.revoke.is_some()
        || e.rename.is_some()
        || e.dedup.is_some()
    {
        return None;
    }
    let r = e.registry.as_ref()?;
    let channel = e.commit["channel_id"].as_u64()?;
    let sender = e.commit["sender_id"].as_u64()?;
    (channel > 0
        && sender > 0
        && r["channel_id"] == channel
        && r["sender_id"] == sender
        && r["local_message_id"].as_i64()? != 0
        && image.validate().is_ok())
    .then_some((channel, sender))
}

impl Client {
    pub(super) async fn read_route(
        &self,
        partition: usize,
    ) -> Result<tokio::sync::RwLockReadGuard<'_, Option<Route>>> {
        route_guard(&self.routes[partition], ROUTE_WAIT).await
    }

    pub(super) async fn submit(
        &self,
        group: usize,
        data: Vec<u8>,
        context: Vec<u8>,
    ) -> Result<u64> {
        self.enqueue(group, data, context, false).await
    }

    async fn enqueue(
        &self,
        group: usize,
        data: Vec<u8>,
        context: Vec<u8>,
        delivery: bool,
    ) -> Result<u64> {
        self.enqueue_scoped(group, data, context, delivery, None)
            .await
    }
    async fn enqueue_scoped(
        &self,
        group: usize,
        data: Vec<u8>,
        context: Vec<u8>,
        delivery: bool,
        keys: Option<(u64, u64)>,
    ) -> Result<u64> {
        let (tx, rx) = oneshot::channel();
        let permit = self
            .budget
            .reserve(group, data.len() + context.len())
            .context(regional::AdmissionRejected("proposal budget"))?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        // Bound waiters with the existing byte and slot reservations. Only
        // background work waits here. Keep the original end-to-end deadline.
        let _delivery_slot = if delivery {
            Some(
                tokio::time::timeout_at(deadline, self.budget.receipts[group].acquire())
                    .await
                    .context(regional::AdmissionRejected("receipt backlog"))??,
            )
        } else {
            None
        };
        let slot = self
            .calls
            .try_reserve()
            .map_err(|_| regional::AdmissionRejected("proposal queue unavailable"))?;
        // Only the multi-group route for Image::Delivered sets delivery.
        // Its projection inserts a receipt and cannot affect authorization,
        // claims, PTS or ownership. Never exempt a generic/system write.
        if !delivery {
            self.budget.generation.update(keys, true);
        }
        let mut queued = permit.clone();
        queued.queued_at = Some(tokio::time::Instant::now());
        slot.send((
            group,
            if delivery {
                Call::Delivery(data, context, tx, queued)
            } else {
                Call::Write(data, context, tx, queued)
            },
        ));
        let result = self.waits[group]
            .proposal
            .measure(async {
                tokio::time::timeout_at(deadline, rx)
                    .await
                    .context(regional::ProposalUnconfirmed)?
                    .context(regional::ProposalUnconfirmed)?
            })
            .await;
        if !delivery
            && (result.is_ok()
                || result
                    .as_ref()
                    .is_err_and(|e| e.is::<regional::AdmissionRejected>()))
        {
            self.budget.generation.update(keys, false);
        }
        result
    }
    pub(super) async fn route_series(&self, entries: Vec<Vec<u8>>) -> Result<()> {
        ensure!(
            (2..=8).contains(&entries.len()),
            "invalid message batch size"
        );
        ensure!(
            entries.iter().map(Vec::len).sum::<usize>() <= FRAME_LIMIT / 2,
            "message batch too large"
        );
        let mut last = None;
        let mut claims = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        for bytes in &entries {
            let image: regional::Image = serde_json::from_slice(bytes)?;
            image.validate()?;
            let (channel, pts) = image.position().context("missing batch position")?;
            if let Some((previous, n)) = last {
                ensure!(
                    channel == previous && pts.checked_sub(1) == Some(n),
                    "nonconsecutive message batch"
                );
            }
            let regional::Image::V1(e) = image else {
                bail!("invalid batch image")
            };
            ensure!(
                e.message.is_some()
                    && e.files.is_empty()
                    && e.revoke.is_none()
                    && e.rename.is_none()
                    && e.dedup.is_none(),
                "invalid batch event"
            );
            let r = e.registry.as_ref().context("missing batch claim")?;
            let local = r["local_message_id"].as_i64().context("claim")?;
            ensure!(
                local != 0 && ids.insert(e.commit["server_msg_id"].as_i64().context("message id")?),
                "missing claim or duplicate server message id"
            );
            ensure!(
                claims.insert((
                    r["sender_id"].as_i64().context("sender")?,
                    r["device_id"].as_str().context("device")?.to_owned(),
                    local
                )),
                "duplicate batch claim"
            );
            last = Some((channel, pts));
        }
        let channel = u64::try_from(last.context("empty batch")?.0)?;
        let guard = if self.persisted.len() == 1 {
            None
        } else {
            Some(self.read_route(channel_partition(channel)).await?)
        };
        let (group, context) = match &guard {
            None => (0, vec![]),
            Some(lock) => {
                let (g, epoch) = (**lock).context("directory not ready")?;
                (g, [DATA, &epoch.to_be_bytes()].concat())
            }
        };
        let mut rows = Vec::new();
        let mut answers = Vec::new();
        let mut permits = Vec::new();
        for data in entries {
            let permit = self
                .budget
                .reserve(group, data.len() + context.len())
                .context(regional::AdmissionRejected("channel batch queue budget"))?;
            let (tx, rx) = oneshot::channel();
            rows.push((
                Entry {
                    data,
                    context: context.clone(),
                    ..Default::default()
                },
                tx,
                permit.clone(),
            ));
            answers.push(rx);
            permits.push(permit);
        }
        let slot = self
            .calls
            .try_reserve()
            .map_err(|_| regional::AdmissionRejected("channel batch queue unavailable"))?;
        self.budget.generation.start();
        let queued_at = tokio::time::Instant::now();
        for (_, _, permit) in &mut rows {
            permit.queued_at = Some(queued_at);
        }
        slot.send((group, Call::Series(rows)));
        let result = self.waits[group]
            .proposal
            .measure(async {
                timeout(Duration::from_secs(6), series_outcome(answers))
                    .await
                    .context(regional::ProposalUnconfirmed)?
            })
            .await;
        if result.is_ok()
            || result
                .as_ref()
                .is_err_and(|e| e.is::<regional::AdmissionRejected>())
        {
            self.budget.generation.resolved();
        }
        drop(permits);
        drop(guard);
        result
    }
    pub(super) async fn route(&self, bytes: Vec<u8>) -> Result<(usize, u64)> {
        ensure!(
            bytes.len() <= FRAME_LIMIT / 2,
            "event exceeds regional entry budget"
        );
        if self.persisted.len() == 1 {
            return Ok((0, self.submit(0, bytes, vec![]).await?));
        }
        let image = serde_json::from_slice(&bytes)?;
        let p = partition(&image)?;
        let delivery = matches!(image, regional::Image::Delivered(_));
        let keys = message_scope(&image);
        drop(image);
        let lock = self.read_route(p).await?;
        let (group, version) = lock.context("directory not ready")?;
        let index = self
            .enqueue_scoped(
                group,
                bytes,
                [DATA, &version.to_be_bytes()].concat(),
                delivery,
                keys,
            )
            .await?;
        drop(lock);
        Ok((group, index))
    }
    pub(super) async fn load(&self, pool: &PgPool) -> Result<()> {
        if self.persisted.len() == 1 {
            return Ok(());
        }
        let rows:Vec<(i32,i32,i64)>=sqlx::query_as("SELECT partition_id,owner_group,epoch FROM public.privchat_raft_routes ORDER BY partition_id").fetch_all(pool).await?;
        ensure!(rows.len() == self.routes.len(), "incomplete directory");
        for (p, g, v) in rows {
            *self.routes[p as usize].write().await = Some((g as usize, v));
        }
        Ok(())
    }
    pub(super) async fn monitor(&self, path: PathBuf) -> Result<()> {
        if self.persisted.len() == 1 {
            return std::future::pending().await;
        }
        let mut previous = String::new();
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let file = path.clone();
            let input =
                match tokio::task::spawn_blocking(move || super::plan_file::read(&file)).await? {
                    Ok(Some(input)) => input,
                    Ok(None) => continue,
                    Err(e) => {
                        eprintln!("partition plan read failed: {e}");
                        continue;
                    }
                };
            if previous == input {
                continue;
            }
            let parsed: Result<Plan> = (|| {
                let p: Plan = toml::from_str(&input)?;
                p.validate(self.persisted.len())?;
                Ok(p)
            })();
            let plan = match parsed {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("partition plan rejected: {e}");
                    previous = input;
                    continue;
                }
            };
            let start = std::time::Instant::now();
            let mut guard = self.routes[plan.partition].write().await;
            let locked = start.elapsed();
            if *guard != Some((plan.from, plan.epoch)) {
                eprintln!("partition plan stale or already applied: {plan:?}");
                previous = input;
                continue;
            }
            if self.barrier().await.is_err() {
                continue;
            }
            let drained = start.elapsed();
            // Never unlock on ambiguous submission. Terminate the serving
            // process and rebuild the directory after replay instead.
            let ctx = [MOVE, &serde_json::to_vec(&plan)?].concat();
            *guard = None;
            let index = match self.submit(plan.from, vec![], ctx).await {
                Ok(index) => index,
                Err(e) if e.is::<regional::AdmissionRejected>() => {
                    *guard = Some((plan.from, plan.epoch));
                    eprintln!("partition handoff deferred: {e}");
                    continue;
                }
                Err(e) => return Err(e),
            };
            let applied = start.elapsed();
            let mut pos = self.persisted[plan.from].clone();
            pos.wait_for(|n| *n >= index).await?;
            *guard = Some((plan.to, plan.epoch + 1));
            drop(guard);
            let visible = start.elapsed();
            eprintln!("partition migrated {plan:?} source_index={index} lock_us={} drain_us={} apply_us={} projection_us={} frozen_us={}",
                locked.as_micros(), (drained-locked).as_micros(), (applied-drained).as_micros(),
                (visible-applied).as_micros(), (visible-locked).as_micros());
            previous = input;
        }
    }
}

#[test]
fn refused_send_follows_the_channel_without_consuming_pts() -> Result<()> {
    let refusal = regional::Image::SendDenied {
        channel: 1,
        sender: 10,
        membership_version: 7,
    };
    refusal.validate()?;
    assert_eq!(partition(&refusal)?, 1509);
    assert_eq!(refusal.position(), None);
    Ok(())
}

#[tokio::test]
async fn frozen_partition_times_out_without_reopening_old_route() -> Result<()> {
    let lock = RwLock::new(Some((2, 7)));
    let mut owner = lock.write().await;
    *owner = None;
    let err = route_guard(&lock, Duration::from_millis(10))
        .await
        .unwrap_err();
    assert!(err.is::<regional::AdmissionRejected>());
    assert_eq!(*owner, None);
    *owner = Some((3, 8));
    drop(owner);
    assert_eq!(*route_guard(&lock, ROUTE_WAIT).await?, Some((3, 8)));
    Ok(())
}

#[tokio::test]
async fn handoff_retries_refusal_but_fences_unknown_outcome() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let plan = dir.path().join("partition.toml");
    std::fs::write(&plan, "partition=0\nfrom=0\nto=1\nepoch=7\n")?;
    let (calls, mut queue) = mpsc::channel(8);
    let (_progress, rx) = watch::channel(9);
    let client = Client {
        leaders: Default::default(),
        waits: vec![metrics::Waits::default(), metrics::Waits::default()],
        paths: vec![],
        readers: byte_budget(),
        hot_pages: vec![],
        routes: vec![RwLock::new(Some((0, 7))), RwLock::new(Some((1, 0)))],
        budget: pressure::Admission::new(2),
        calls,
        persisted: vec![rx.clone(), rx],
    };
    let drive = async {
        for attempt in 0..2 {
            for expected in 0..2 {
                let Some((group, Call::Read(reply))) = queue.recv().await else {
                    panic!("expected read barrier")
                };
                assert_eq!(group, expected);
                reply.send(ReadPosition::new(9, 9, 9)).unwrap();
            }
            let Some((0, Call::Write(_, ctx, reply, _))) = queue.recv().await else {
                panic!("expected move")
            };
            assert!(ctx.starts_with(MOVE));
            assert!(client.routes[0].try_read().is_err());
            assert_eq!(*client.routes[1].try_read().unwrap(), Some((1, 0)));
            if attempt == 0 {
                reply
                    .send(Err(regional::AdmissionRejected("test pressure").into()))
                    .unwrap();
                assert_eq!(*client.read_route(0).await.unwrap(), Some((0, 7)));
            } else {
                drop(reply);
            }
        }
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(client.monitor(plan), drive)
    })
    .await?;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("unconfirmed proposal"));
    assert_eq!(*client.routes[0].read().await, None);
    Ok(())
}

#[tokio::test]
async fn missing_shard_reads_retry_before_coordinator_receipt() -> Result<()> {
    let (calls, mut queue) = mpsc::channel(16);
    let (_progress, rx) = watch::channel(1);
    let client = Client {
        leaders: Default::default(),
        waits: (0..4).map(|_| metrics::Waits::default()).collect(),
        paths: vec![],
        readers: byte_budget(),
        hot_pages: vec![],
        routes: vec![],
        budget: pressure::Admission::new(4),
        calls,
        persisted: vec![rx; 4],
    };
    let drive = async {
        let mut held = Vec::new();
        for expected in 0..4 {
            let Some((group, Call::Read(reply))) = queue.recv().await else {
                panic!("expected read")
            };
            assert_eq!(group, expected);
            if group == 3 {
                reply.send(ReadPosition::new(13, 13, 13)).unwrap();
            } else {
                held.push(reply);
            }
        }
        let mut replacements = BTreeMap::new();
        for _ in 0..2 {
            let Some((group, Call::Read(reply))) = queue.recv().await else {
                panic!("expected read retry")
            };
            assert!(matches!(group, 1 | 2));
            assert!(replacements.insert(group, reply).is_none());
        }
        assert!(held[1].is_closed() && held[2].is_closed());
        replacements
            .remove(&2)
            .unwrap()
            .send(ReadPosition::new(12, 12, 12))
            .unwrap();
        replacements
            .remove(&1)
            .unwrap()
            .send(ReadPosition::new(11, 11, 11))
            .unwrap();
        held.remove(0).send(ReadPosition::new(10, 10, 10)).unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(client.read_indexes(), drive)
    })
    .await?;
    assert_eq!(result?, vec![10, 11, 12, 13]);
    assert!(queue.try_recv().is_err());
    let retries: Vec<_> = client
        .waits
        .iter()
        .map(|w| w.retries.load(std::sync::atomic::Ordering::Relaxed))
        .collect();
    assert_eq!(retries, [0, 1, 1, 0]);
    assert!(client.wait_projection(vec![1, 1, 1]).await.is_err());
    Ok(())
}

#[tokio::test]
async fn partial_series_never_reports_definite_rejection_or_success() {
    let reject = || Err(regional::AdmissionRejected("fixture pressure").into());
    for (first, last) in [
        (Some(Ok(10)), Some(reject())),
        (Some(reject()), Some(Ok(11))),
        (None, Some(reject())),
        (Some(reject()), None),
        (Some(Ok(0)), Some(Ok(1))),
        (Some(Ok(u64::MAX)), Some(Ok(1))),
        (Some(Ok(10)), Some(Ok(10))),
        (Some(reject()), Some(Err(anyhow::anyhow!("unknown")))),
    ] {
        let (a, x) = oneshot::channel();
        let (b, y) = oneshot::channel();
        let mut pending = Box::pin(series_outcome(vec![x, y]));
        if let Some(answer) = first {
            a.send(answer).unwrap();
        } else {
            drop(a);
        }
        assert!(futures::poll!(&mut pending).is_pending());
        if let Some(answer) = last {
            b.send(answer).unwrap();
        } else {
            drop(b);
        }
        assert!(pending
            .await
            .unwrap_err()
            .is::<regional::ProposalUnconfirmed>());
    }
}

#[cfg(test)]
pub(super) fn series_item(id: u64, pts: i64, claim: i64) -> Result<Vec<u8>> {
    let regional::Image::V1(mut e) =
        serde_json::from_slice(&difference::tests::entry(id, pts).data)?
    else {
        unreachable!()
    };
    e.commit["local_message_id"] = serde_json::json!(claim);
    e.registry = Some(
        serde_json::json!({"sender_id":1,"device_id":"unit","decision":"accepted",
            "local_message_id":claim,"server_msg_id":id,"channel_id":7,"pts":pts}),
    );
    Ok(serde_json::to_vec(&regional::Image::V1(e))?)
}

#[tokio::test]
async fn frozen_ingress_waits_for_publication_and_resamples_election() -> Result<()> {
    let (calls, mut queue) = mpsc::channel(8);
    let (_tx, pos) = watch::channel(1);
    let client = Client {
        leaders: Default::default(),
        waits: vec![metrics::Waits::default(), metrics::Waits::default()],
        paths: vec![],
        readers: byte_budget(),
        hot_pages: vec![],
        routes: (0..4096).map(|_| RwLock::new(Some((1, 7)))).collect(),
        budget: pressure::Admission::new(2),
        calls,
        persisted: vec![pos.clone(), pos],
    };
    client.leaders.update([(2, 1), (3, 2)].into_iter());
    let channel = 7;
    let lock = &client.routes[channel_partition(channel)];
    let mut owner = lock.write().await;
    *owner = None;
    assert!(client.ingress_route(channel).is_none());
    let mut waiter = client.wait_ingress_route(channel);
    assert!(futures::poll!(&mut waiter).is_pending());
    assert_eq!(client.ingress_route(8).unwrap().epoch, 7);
    // A cancelled request cannot hold the directory or delay the move.
    let mut expired = client.wait_ingress_route(channel);
    assert!(futures::poll!(&mut expired).is_pending());
    drop(expired);
    client.leaders.update([(4, 3), (3, 2)].into_iter());
    *owner = Some((0, 8));
    drop(owner);
    let route = waiter.await.unwrap();
    assert_eq!((route.group, route.epoch, route.term, route.leader), (0, 8, 4, 3));
    assert_eq!(client.ingress_route(channel), Some(route));
    client.leaders.update([(5, 0), (3, 2)].into_iter());
    assert!(client.wait_ingress_route(channel).await.is_none());
    *lock.try_write().unwrap() = None;
    client.leaders.update([(5, 1), (3, 2)].into_iter());
    assert!(client.wait_ingress_route(channel).await.is_none());
    assert!(queue.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn channel_series_rejects_gaps_and_pins_epoch_until_final_apply() -> Result<()> {
    use self::series_item as item;
    let (calls, mut queue) = mpsc::channel(8);
    let (_tx, pos) = watch::channel(1);
    let client = Client {
        leaders: Default::default(),
        waits: vec![metrics::Waits::default(), metrics::Waits::default()],
        paths: vec![],
        readers: byte_budget(),
        hot_pages: vec![],
        routes: (0..4096).map(|_| RwLock::new(Some((1, 7)))).collect(),
        budget: pressure::Admission::new(2),
        calls,
        persisted: vec![pos.clone(), pos],
    };
    let before = client.submit_generation().unwrap();
    let mut ordinary = Box::pin(client.route(item(1, 1, 7)?));
    assert!(futures::poll!(&mut ordinary).is_pending());
    let (1, Call::Write(_, _, reply, _)) = queue.try_recv()? else {
        panic!()
    };
    let during = client.submit_generation().unwrap();
    assert!(!client.reuse_generation(before));
    assert!(!client.reuse_message_generation(before, 7, 2));
    assert!(!client.reuse_message_generation(before, 8, 1));
    assert!(client.reuse_message_generation(before, 8, 2));
    reply.send(Ok(1)).unwrap();
    assert_eq!(ordinary.await?, (1, 1));
    assert!(!client.reuse_message_generation(during, 7, 1));
    assert!(client.reuse_message_generation(during, 8, 2));
    assert!(client.reuse_message_generation(client.submit_generation().unwrap(), 7, 1));
    for last in [
        item(2, 3, 8)?,
        item(2, 2, 7)?,
        item(1, 2, 8)?,
        item(2, 2, 0)?,
    ] {
        assert!(client
            .route_series(vec![item(1, 1, 7)?, last])
            .await
            .is_err());
        assert!(queue.try_recv().is_err());
    }
    let partition = channel_partition(7);
    // A definite rejection must not disable ingress view reuse forever.
    let original = client.quiet_generation().unwrap();
    let mut refused = Box::pin(client.route_series(vec![item(1, 1, 7)?, item(2, 2, 8)?]));
    assert!(futures::poll!(&mut refused).is_pending());
    let (1, Call::Series(rows)) = queue.try_recv()? else {
        panic!()
    };
    let mut rows = rows.into_iter();
    let reject = || Err(regional::AdmissionRejected("fixture pressure").into());
    rows.next().unwrap().1.send(reject()).unwrap();
    assert!(futures::poll!(&mut refused).is_pending());
    assert!(client.quiet_generation().is_none());
    assert!(client.routes[partition].try_write().is_err());
    rows.next().unwrap().1.send(reject()).unwrap();
    assert!(refused
        .await
        .unwrap_err()
        .is::<regional::AdmissionRejected>());
    assert!(client.routes[partition].try_write().is_ok());
    assert!(client.quiet_generation().is_some());
    assert!(!client.reuse_generation(original));

    for final_index in [Some(11), Some(13), None] {
        let future = client.route_series(vec![item(1, 1, 7)?, item(2, 2, 8)?]);
        tokio::pin!(future);
        assert!(timeout(Duration::from_millis(5), &mut future)
            .await
            .is_err());
        let (1, Call::Series(rows)) = queue.try_recv()? else {
            panic!()
        };
        assert_eq!(rows.len(), 2);
        let mut rows = rows.into_iter();
        let (first, tx, _) = rows.next().unwrap();
        assert_eq!(epoch(&first.context)?, 7);
        tx.send(Ok(10)).unwrap();
        assert!(timeout(Duration::from_millis(5), &mut future)
            .await
            .is_err());
        assert!(client.routes[partition].try_write().is_err());
        let (last, tx, _) = rows.next().unwrap();
        assert_eq!(epoch(&last.context)?, 7);
        if let Some(n) = final_index {
            tx.send(Ok(n)).unwrap()
        } else {
            drop(tx)
        }
        let outcome = future.await;
        if final_index == Some(11) {
            outcome?;
        } else {
            assert!(outcome.unwrap_err().is::<regional::ProposalUnconfirmed>());
        }
        assert!(client.routes[partition].try_write().is_ok());
    }
    Ok(())
}

#[tokio::test]
async fn receipt_burst_leaves_foreground_and_other_groups_available() -> Result<()> {
    let (calls, mut queue) = mpsc::channel(8);
    let (_tx, pos) = watch::channel(1);
    let client = Client {
        leaders: Default::default(),
        waits: vec![metrics::Waits::default(), metrics::Waits::default()],
        paths: vec![],
        readers: byte_budget(),
        hot_pages: vec![],
        routes: vec![],
        budget: pressure::Admission::new(2),
        calls,
        persisted: vec![pos.clone(), pos],
    };
    let mut active = vec![];
    for _ in 0..4 {
        let mut f = Box::pin(client.enqueue(0, vec![1], vec![], true));
        assert!(futures::poll!(&mut f).is_pending());
        assert!(matches!(queue.try_recv()?, (0, Call::Delivery(..))));
        active.push(f);
    }
    let mut waiting = Box::pin(client.enqueue(0, vec![2], vec![], true));
    assert!(futures::poll!(&mut waiting).is_pending());
    assert!(queue.try_recv().is_err());
    for (g, background) in [(0, false), (1, true)] {
        let mut other = Box::pin(client.enqueue(g, vec![3], vec![], background));
        assert!(futures::poll!(&mut other).is_pending());
        let (group, call) = queue.try_recv()?;
        assert_eq!(group, g);
        let tx = match call {
            Call::Write(_, _, tx, _) | Call::Delivery(_, _, tx, _) => tx,
            _ => panic!(),
        };
        tx.send(Ok(17)).unwrap();
        assert_eq!(other.await?, 17);
    }
    drop(active.pop());
    assert!(futures::poll!(&mut waiting).is_pending());
    let (0, Call::Delivery(_, _, tx, _)) = queue.try_recv()? else {
        panic!()
    };
    tx.send(Ok(18)).unwrap();
    assert_eq!(waiting.await?, 18);
    drop(active);
    assert_eq!(client.budget.receipts[0].available_permits(), 4);
    Ok(())
}

#[tokio::test]
async fn ingress_generation_invalidated_at_queue_handoff_even_if_caller_drops() -> Result<()> {
    let (calls, mut queue) = mpsc::channel(1);
    let (_tx, pos) = watch::channel(1);
    let client = Client {
        leaders: Default::default(),
        waits: vec![metrics::Waits::default(), metrics::Waits::default()],
        paths: vec![],
        readers: byte_budget(),
        hot_pages: vec![],
        routes: vec![],
        budget: pressure::Admission::new(2),
        calls,
        persisted: vec![pos.clone(), pos],
    };
    let mut generation = client.quiet_generation().unwrap();
    assert!(client.reuse_generation(generation));
    let mut receipt = Box::pin(client.enqueue(1, vec![1], vec![], true));
    assert!(futures::poll!(&mut receipt).is_pending());
    assert!(client.reuse_generation(generation));
    let (_, Call::Delivery(_, _, delivered, _)) = queue.try_recv()? else {
        panic!()
    };
    let mut pending = Box::pin(client.submit(1, vec![2], vec![]));
    assert!(futures::poll!(&mut pending).is_pending());
    assert!(client.quiet_generation().is_none());
    assert!(!client.reuse_generation(generation));
    // Completing a receipt cannot release another call's busy marker.
    delivered.send(Ok(4)).unwrap();
    assert_eq!(receipt.await?, 4);
    assert!(client.quiet_generation().is_none());
    let (_, Call::Write(_, _, tx, _)) = queue.try_recv()? else {
        panic!()
    };
    tx.send(Ok(5)).unwrap();
    assert_eq!(pending.await?, 5);
    assert!(!client.reuse_generation(generation));
    generation = client.quiet_generation().unwrap();
    let mut canceled = Box::pin(client.enqueue(1, vec![3], vec![], true));
    assert!(futures::poll!(&mut canceled).is_pending());
    drop(canceled);
    drop(queue.try_recv()?);
    assert!(client.reuse_generation(generation));
    let mut lost = Box::pin(client.submit(0, vec![2], vec![]));
    assert!(futures::poll!(&mut lost).is_pending());
    drop(lost);
    drop(queue.try_recv()?);
    assert!(client.quiet_generation().is_none());
    assert!(!client.reuse_generation(generation));
    Ok(())
}
