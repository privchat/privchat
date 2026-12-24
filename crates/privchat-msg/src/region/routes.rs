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
        let (tx, rx) = oneshot::channel();
        let permit = self
            .budget
            .reserve(group, data.len() + context.len())
            .context(regional::AdmissionRejected("proposal budget"))?;
        self.calls
            .try_send((group, Call::Write(data, context, tx, permit.clone())))
            .map_err(|_| regional::AdmissionRejected("proposal queue unavailable"))?;
        self.waits[group]
            .proposal
            .measure(async {
                timeout(Duration::from_secs(6), rx)
                    .await
                    .context(regional::ProposalUnconfirmed)?
                    .context(regional::ProposalUnconfirmed)?
            })
            .await
    }
    pub(super) async fn route(&self, bytes: Vec<u8>) -> Result<(usize, u64)> {
        ensure!(
            bytes.len() <= FRAME_LIMIT / 2,
            "event exceeds regional entry budget"
        );
        if self.persisted.len() == 1 {
            return Ok((0, self.submit(0, bytes, vec![]).await?));
        }
        let p = partition(&serde_json::from_slice(&bytes)?)?;
        let lock = self.read_route(p).await?;
        let (group, version) = lock.context("directory not ready")?;
        let index = self
            .submit(group, bytes, [DATA, &version.to_be_bytes()].concat())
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
            let Ok(meta) = tokio::fs::metadata(&path).await else {
                continue;
            };
            if meta.len() > 4096 {
                continue;
            }
            let Ok(input) = tokio::fs::read_to_string(&path).await else {
                continue;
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
                reply.send(9).unwrap();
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
                reply.send(13).unwrap();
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
        replacements.remove(&2).unwrap().send(12).unwrap();
        replacements.remove(&1).unwrap().send(11).unwrap();
        held.remove(0).send(10).unwrap();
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
