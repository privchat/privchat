//! Compatibility assembly. Logic owns transactions, Msg verifies every prefix.
use super::*;
use super::disk::BusinessImage;
use privchat::regional::{Image, ProjectionStore};
use privchat_internal::ports::{SequenceRepair, RouteWrite};
use privchat_msg::projector::{Decode, run_projector, verify_initial_prefix, log_term};
pub(super) use privchat_msg::projector::Stats;
use tokio::task::JoinSet;
#[cfg(test)]
use privchat_internal::ports::FenceLost;
#[cfg(test)]
use privchat_msg::projector::project;
#[cfg(test)]
type Reader = privchat_msg::projector::Reader<BusinessImage>;

impl Decode for BusinessImage {
    type Journal = storage::Reader;
    type Image = Image;
    fn noop() -> Image { Image::Rejected }
    fn decode(bytes: &[u8]) -> Result<Image> { Ok(serde_json::from_slice(bytes)?) }
    fn boundary(image:&Image) -> bool { matches!(image, Image::Account(_)) }
    fn route(config:&Config,ctx:&[u8],image:&Image) -> Result<RouteWrite> {
        routes::projection_write(config,ctx,image)
    }
}

pub(super) struct Workers(JoinSet<usize>);

impl Workers {
    // The Raft loop keeps every applied-index sender alive for the
    // coordinator's lifetime. Even a clean worker return is unexpected.
    pub(super) async fn stopped(&mut self) -> anyhow::Error {
        match self.0.join_next().await {
            Some(Ok(group)) => anyhow::anyhow!("projector stopped for group={group}"),
            Some(Err(error)) => anyhow::anyhow!("projector task failed: {error}"),
            None => anyhow::anyhow!("no projection workers"),
        }
    }
}

pub(super) async fn repair_sequences(pool: &ProjectionStore, term: u64) -> Result<()> {
    pool.repair_sequences(term).await
}

type Projector = (
    Config,
    u64,
    watch::Receiver<u64>,
    watch::Sender<u64>,
    u64,
    Arc<Stats>,
);

// Fence every group in one transaction before allowing any replay.
pub(super) async fn start(
    projects: Vec<Projector>,
    url: &str,
) -> Result<(ProjectionStore, Workers)> {
    let mut startup = privchat::regional::ProjectionStartup::begin(url, projects.len(), async {
        for (config, _, applied, _, floor, _) in &projects {
            ensure!(
                *floor == 0,
                "missing PostgreSQL baseline for compacted Raft history"
            );
            let end = *applied.borrow();
            if end > 0 {
                let path = config.path();
                let group = config.group;
                tokio::task::spawn_blocking(move || verify_initial_prefix::<storage::Reader>(path, group, end))
                    .await??;
            }
        }
        Ok(())
    })
    .await?;
    // Pre-upgrade slots used each group's term. Keep that column monotonic
    // and fence all projectors against the group-zero term in slot 1.
    let mut ready = Vec::new();
    for (c, term, rx, persisted, floor, stats) in projects {
        let term = i64::try_from(term)?;
        let applied = i64::try_from(*rx.borrow())?;
        let config = &c;
        let (next, term, (pos, expected, recovery)) = startup
            .bind(c.group, c.identity(), term, applied, |pos| async move {
                let recovery = if (pos as u64) < floor {
                    ensure!(
                        pos > 0
                            && std::env::var("PRIVCHAT_RAFT_RECOVER_ARCHIVE").as_deref() == Ok("1"),
                        "PostgreSQL is behind compacted prefix"
                    );
                    let cfg = config.clone();
                    Some(
                        tokio::task::spawn_blocking(move || {
                            archive::recover(cfg, pos as u64 - 1, floor)
                        })
                        .await??,
                    )
                } else {
                    None
                };
                let expected = if pos == 0 {
                    0
                } else {
                    let stage = recovery.clone();
                    let path = config.path();
                    tokio::task::spawn_blocking(move || match stage {
                        None => log_term::<storage::Reader>(path, pos as u64, floor),
                        Some(stage) => {
                            let entry = Entry::decode(stage.raw(pos as u64)?.as_slice())?;
                            ensure!(
                                entry.index == pos as u64 && entry.term > 0,
                                "invalid archived log ID"
                            );
                            Ok(i64::try_from(entry.term)?)
                        }
                    })
                    .await??
                };
                Ok((expected, (pos, expected, recovery)))
            })
            .await?;
        startup = next;
        ready.push((c, term, rx, persisted, pos, expected, recovery, stats));
    }
    let pool = ProjectionStore::from(startup.commit().await?);
    let mut workers = JoinSet::new();
    for (c, term, rx, persisted, pos, expected, recovery, stats) in ready {
        persisted.send_replace(pos as u64);
        let db = pool.clone();
        workers.spawn(async move {
            let group = c.group;
            #[cfg(test)]
            if group == 1 && std::env::var("PRIVCHAT_PROJECTOR_FIXTURE").as_deref() == Ok("1") {
                let marker = c.dir.join("stop-projector");
                tokio::select! {
                    _=run_projector::<BusinessImage>(db,c,term,rx,persisted,expected,recovery,stats)=>{},
                    _=async {
                        while std::fs::remove_file(&marker).is_err() {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }=>{},
                }
                return group;
            }
            run_projector::<BusinessImage>(db, c, term, rx, persisted, expected, recovery, stats).await;
            group
        });
    }
    Ok((pool, Workers(workers)))
}

#[cfg(test)]
#[path = "../../../../tests/common/mod.rs"]
mod scratch;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reader_requires_contiguous_applied_prefix() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("raft.wal");
        let mut d = Disk::open(&path, "g/1", vec![1, 2, 3])?;
        let reader = Reader::new(path.clone());
        let entries: Vec<_> = (1..=3)
            .map(|index| Entry {
                term: index,
                index,
                ..Default::default()
            })
            .collect();
        d.save(
            &entries,
            Some(HardState {
                term: 3,
                vote: 1,
                commit: 3,
            }),
            &entries[..2],
            &BTreeMap::new(),
        )?;
        assert_eq!(reader.read(None, 0, 2).await?.last_term, 2);
        assert!(reader.read(None, 1, 3).await.is_err());
        d.save(&[], None, &entries[2..], &BTreeMap::new())?;
        assert_eq!(reader.read(None, 2, 3).await?.last_term, 3);
        drop(d);
        assert!(reader.read(None, 2, 3).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn projection_budget_includes_connection_startup() -> Result<()> {
        use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let opts = PgConnectOptions::new()
            .host("127.0.0.1")
            .port(listener.local_addr()?.port())
            .ssl_mode(PgSslMode::Disable)
            .username("fixture")
            .database("fixture");
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(30))
            .connect_lazy_with(opts);
        let mut c = super::super::tests::fixture();
        c.pressure.projection_timeout_seconds = 1;
        let mut reader = Reader::new(c.path());
        let store = ProjectionStore::from(pool.clone());
        let stalled = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.read_u8().await.unwrap();
            socket
        };
        let (err, mut socket) = timeout(Duration::from_secs(4), async {
            tokio::join!(
                project(&mut reader, &store, &c, 1, 0, 1, None, false),
                stalled
            )
        })
        .await?;
        let err = err.unwrap_err();
        assert!(err.is::<tokio::time::error::Elapsed>());
        assert!(err.to_string().contains("acquiring PostgreSQL"));
        let mut buf = [0; 1024];
        timeout(Duration::from_secs(1), async {
            while socket.read(&mut buf).await? != 0 {}
            std::io::Result::Ok(())
        })
        .await??;
        Ok(())
    }

    #[test]
    fn log_term_at_checkpoint_uses_snapshot_metadata() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("raft.wal");
        let mut disk = Disk::open(&path, "g/1", vec![1, 2, 3])?;
        let mut snapshot = Snapshot::default();
        snapshot.data = [b"g".as_slice(), &[0; 32]].concat();
        snapshot.mut_metadata().index = 88;
        snapshot.mut_metadata().term = 7;
        snapshot
            .mut_metadata()
            .mut_conf_state()
            .set_voters(vec![1, 2, 3]);
        disk.install(
            snapshot,
            HardState {
                term: 7,
                vote: 1,
                commit: 88,
            },
        )?;
        assert_eq!(log_term::<storage::Reader>(path.clone(), 88, 88)?, 7);
        assert!(log_term::<storage::Reader>(path, 89, 89).is_err());
        Ok(())
    }

    #[test]
    fn only_election_and_binding_entries_can_initialize_postgres() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("raft.wal");
        let mut disk = Disk::open(&path, "g/1", vec![1, 2, 3])?;
        let mut entry = Entry {
            index: 1,
            term: 1,
            ..Default::default()
        };
        let mut store = |entry: &Entry| {
            disk.save(
                std::slice::from_ref(entry),
                Some(HardState {
                    term: 1,
                    vote: 1,
                    commit: 0,
                }),
                &[],
                &BTreeMap::new(),
            )
        };
        store(&entry)?;
        verify_initial_prefix::<storage::Reader>(path.clone(), 0, 1)?;
        assert!(verify_initial_prefix::<storage::Reader>(path.clone(), 0, 2).is_err());
        entry.index = 2;
        entry.context = [shard::BIND, &shard::encode((1, 2))].concat();
        store(&entry)?;
        verify_initial_prefix::<storage::Reader>(path.clone(), 1, 2)?;
        assert!(verify_initial_prefix::<storage::Reader>(path.clone(), 0, 2).is_err());
        entry.context = Vec::new();
        entry.data = b"prior business command".to_vec();
        store(&entry)?;
        assert!(verify_initial_prefix::<storage::Reader>(path.clone(), 1, 2).is_err());
        entry.data.clear();
        entry.set_entry_type(EntryType::EntryConfChangeV2);
        store(&entry)?;
        assert!(verify_initial_prefix::<storage::Reader>(path, 1, 2).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn worker_failure_interrupts_supervision_while_other_groups_are_active() {
        let mut workers = Workers(JoinSet::new());
        workers.0.spawn(std::future::pending::<usize>());
        workers.0.spawn(async { panic!("test worker failure") });
        let err = timeout(Duration::from_secs(2), workers.stopped())
            .await
            .unwrap();
        assert!(err.to_string().contains("projector task failed"));
        assert_eq!(workers.0.len(), 1);
    }

    #[tokio::test]
    #[ignore = "requires a PostgreSQL fixture with createdb"]
    async fn retired_device_sequence_fences_old_term_and_rolls_back() -> Result<()> {
        let db = scratch::ScratchDatabase::create("retired").await.unwrap();
        privchat::migrate::apply_pending(&mut db.connect().await, |_| {}).await?;
        let projects = |term| {
            vec![(
                super::super::tests::fixture(),
                term,
                watch::channel(0).1,
                watch::channel(0).0,
                0,
                Default::default(),
            )]
        };
        let mut compacted = projects(7);
        compacted[0].4 = 1;
        assert!(
            matches!(start(compacted,&db.url()).await,Err(e) if e.to_string().contains("compacted Raft history"))
        );
        let (store, mut workers) = start(projects(7), &db.url()).await?;
        let pool = sqlx::PgPool::from(store.clone());
        // projects() deliberately dropped the applied-index sender.
        let stopped = timeout(Duration::from_secs(2), workers.stopped()).await?;
        assert!(stopped.to_string().contains("group=0"));
        let image = |id: i64| -> Result<Image> {
            Ok(serde_json::from_value(
                serde_json::json!({"Push":{"Device":{
                    "user":7,"key":"phone","previous":[id,1],"next":null
                }}}),
            )?)
        };
        let mut tx = pool.begin().await?;
        image(999)?.record_retired_ids(&mut tx, 1).await?;
        tx.rollback().await?;
        let mut tx = pool.begin().await?;
        for id in [300, 100] {
            image(id)?.record_retired_ids(&mut tx, 1).await?;
        }
        tx.commit().await?;
        assert!(repair_sequences(&store, 6).await.is_err());
        let next = "SELECT nextval('privchat_user_devices_id_seq')";
        assert!(sqlx::query_scalar::<_, i64>(next).fetch_one(&pool).await? < 300);
        repair_sequences(&store, 7).await?;
        assert_eq!(
            sqlx::query_scalar::<_, i64>(next).fetch_one(&pool).await?,
            301
        );
        repair_sequences(&store, 7).await?;
        assert_eq!(
            sqlx::query_scalar::<_, i64>(next).fetch_one(&pool).await?,
            302
        );
        let invalid = sqlx::query("UPDATE public.privchat_raft_retired SET device_id=-1")
            .execute(&pool)
            .await
            .unwrap_err();
        assert_eq!(
            invalid.as_database_error().and_then(|e| e.constraint()),
            Some("privchat_raft_retired_nonnegative")
        );
        sqlx::query(
            "ALTER TABLE public.privchat_raft_retired DROP CONSTRAINT privchat_raft_retired_nonnegative",
        )
        .execute(&pool)
        .await?;
        // An older table may have no range constraints. An invalid floor must
        // not look like an empty slot and silently allow reuse after recovery.
        sqlx::query("UPDATE public.privchat_raft_retired SET device_id=-1")
            .execute(&pool)
            .await?;
        assert!(
            matches!(start(projects(8), &db.url()).await, Err(e) if e.to_string().contains("invalid retired sequence floors"))
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT term FROM public.privchat_raft_cursor WHERE slot=1"
            )
            .fetch_one(&pool)
            .await?,
            7
        );
        // Restore a valid number of rows with an orphan slot, as can happen
        // during a partial restore before FK constraints are reinstated.
        sqlx::raw_sql(
            "ALTER TABLE public.privchat_raft_retired DROP CONSTRAINT privchat_raft_retired_slot_fkey;
             UPDATE public.privchat_raft_retired SET slot=2, device_id=300",
        )
        .execute(&pool)
        .await?;
        assert!(
            matches!(start(projects(8), &db.url()).await, Err(e) if e.to_string().contains("missing retired sequence floors"))
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT term FROM public.privchat_raft_cursor WHERE slot=1"
            )
            .fetch_one(&pool)
            .await?,
            7
        );
        sqlx::query("DELETE FROM public.privchat_raft_retired")
            .execute(&pool)
            .await?;
        assert!(start(projects(8), &db.url()).await.is_err());
        // A table with no slots, or the right count but the wrong slot ID,
        // must not be repaired as a fresh cluster.
        for update in [
            "UPDATE privchat_raft_cursor SET slot=2",
            "DELETE FROM privchat_raft_cursor",
        ] {
            sqlx::query(update).execute(&pool).await?;
            assert!(
                matches!(start(projects(8),&db.url()).await,Err(e) if e.to_string().contains("incomplete PostgreSQL cursor set"))
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM privchat_raft_cursor WHERE slot=1"
                )
                .fetch_one(&pool)
                .await?,
                0
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires migrated isolated PostgreSQL"]
    async fn lost_commit_receipt_publishes_prefix_before_blocked_suffix() -> Result<()> {
        let url = std::env::var("PRIVCHAT_TEST_DATABASE_URL")?;
        // All state is connection-local. Only the table definition is shared.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        let store = ProjectionStore::from(pool.clone());
        sqlx::raw_sql(
            "CREATE TEMP TABLE privchat_raft_cursor(slot smallint PRIMARY KEY,
             identity text NOT NULL, term bigint NOT NULL, persisted bigint NOT NULL, persisted_term bigint NOT NULL DEFAULT 0);
             CREATE TEMP TABLE privchat_devices
             (LIKE public.privchat_devices INCLUDING DEFAULTS INCLUDING INDEXES);
             SET statement_timeout='5s';
             CREATE TEMP TABLE writes(version bigint);
             CREATE FUNCTION pg_temp.observe_write() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                IF current_setting('statement_timeout')::interval <> interval '5 seconds' THEN
                    RAISE EXCEPTION 'lost tighter session timeout';
                END IF;
                INSERT INTO writes VALUES (NEW.session_version);
                RETURN NEW;
             END $$;
             CREATE TRIGGER observe AFTER INSERT OR UPDATE ON privchat_devices
             FOR EACH ROW EXECUTE FUNCTION pg_temp.observe_write();",
        )
        .execute(&pool)
        .await?;
        let directory = tempfile::tempdir()?;
        let mut c = super::super::tests::fixture();
        c.dir = directory.path().into();
        sqlx::query("INSERT INTO privchat_raft_cursor VALUES(1,$1,7,0)")
            .bind(c.identity())
            .execute(&pool)
            .await?;
        let mut disk = Disk::open(&c.path(), "g/1", vec![1, 2, 3])?;
        {
            for (index, version) in [(1_u64, 1_i64), (2, 0), (3, 3), (4, 4), (5, 6)] {
                let mut entry = Entry {
                    index,
                    term: 7,
                    ..Default::default()
                };
                if version != 0 {
                    let prior = (version > 1).then_some((version - 1, 0));
                    entry.data = serde_json::to_vec(&serde_json::json!({
                        "Device":{"user":77,"changes":[[prior,{
                            "device_id":"ee49a187-ae90-4b01-99b1-7b5c5a145db9",
                            "device_type":"linux","created_at":1,
                            "session_version":version,"session_state":0
                        }]]}
                    }))?
                    .into();
                }
                disk.save(
                    std::slice::from_ref(&entry),
                    Some(HardState {
                        term: 7,
                        vote: 1,
                        commit: index,
                    }),
                    std::slice::from_ref(&entry),
                    &BTreeMap::new(),
                )?;
            }
        }
        let mut reader = Reader::new(c.path());
        // Discard the successful transaction result, just as on lost delivery.
        let _ = project(&mut reader, &store, &c, 7, 0, 2, None, false).await?;
        // A valid writer epoch alone cannot authenticate a receipt. Neither
        // a different log term nor an interior index is the COMMIT we sent.
        for (index, log_term) in [(2_i64, 8_i64), (1, 7), (3, 7)] {
            sqlx::query("UPDATE privchat_raft_cursor SET persisted=$1, persisted_term=$2")
                .bind(index)
                .bind(log_term)
                .execute(&pool)
                .await?;
            assert!(project(&mut reader, &store, &c, 7, 0, 3, None, false)
                .await
                .unwrap_err()
                .is::<FenceLost>());
        }
        sqlx::query("UPDATE privchat_raft_cursor SET persisted=2, persisted_term=7")
            .execute(&pool)
            .await?;
        let recovered = project(&mut reader, &store, &c, 7, 0, 3, None, false).await?;
        assert_eq!(recovered, 2);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT persisted_term FROM privchat_raft_cursor")
                .fetch_one(&pool)
                .await?,
            7
        );
        let blocked = project(&mut reader, &store, &c, 7, recovered, 3, None, false)
            .await
            .unwrap_err();
        assert!(blocked
            .to_string()
            .contains("device session dependency mismatch"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT persisted FROM privchat_raft_cursor")
                .fetch_one(&pool)
                .await?,
            2
        );
        sqlx::query("UPDATE privchat_devices SET session_version=2")
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE privchat_raft_cursor SET term=8")
            .execute(&pool)
            .await?;
        assert!(project(&mut reader, &store, &c, 7, 2, 3, None, false)
            .await
            .unwrap_err()
            .is::<FenceLost>());
        for end in [2, 3] {
            let (_applied, rx) = watch::channel(end);
            let (published, cursor) = watch::channel(2);
            let stats = Arc::new(Stats::default());
            timeout(
                Duration::from_secs(9),
                run_projector::<BusinessImage>(
                    store.clone(),
                    c.clone(),
                    7,
                    rx,
                    published,
                    7,
                    None,
                    stats.clone(),
                ),
            )
            .await?;
            assert_eq!(*cursor.borrow(), 2);
            assert_eq!(stats.snapshot(), (1, 0, 1));
        }
        assert!(project(&mut reader, &store, &c, 8, 3, 3, None, false)
            .await
            .unwrap_err()
            .to_string()
            .contains("regressed"));
        assert_eq!(
            project(&mut reader, &store, &c, 8, 2, 3, None, false).await?,
            3
        );
        assert_eq!(
            project(&mut reader, &store, &c, 8, 2, 3, None, false).await?,
            3
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM writes ORDER BY version")
                .fetch_all(&pool)
                .await?,
            [1, 2, 3]
        );
        // The fifth entry lacks its prerequisite. The live worker should
        // commit index 4 alone, then resume batching when the dependency arrives.
        let (applied, rx) = watch::channel(5);
        let (published, mut cursor) = watch::channel(3);
        let stats = Arc::new(Stats::default());
        let worker = tokio::spawn(run_projector::<BusinessImage>(
            store.clone(),
            c,
            8,
            rx,
            published,
            7,
            None,
            stats.clone(),
        ));
        timeout(Duration::from_secs(10), cursor.wait_for(|n| *n == 4)).await??;
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT session_version FROM privchat_devices")
                .fetch_one(&pool)
                .await?,
            4
        );
        sqlx::query("UPDATE privchat_devices SET session_version=5")
            .execute(&pool)
            .await?;
        timeout(Duration::from_secs(10), cursor.wait_for(|n| *n == 5)).await??;
        let (failures, deadlines, streak) = stats.snapshot();
        assert!(failures >= 1);
        assert_eq!((deadlines, streak), (0, 0));
        drop(applied);
        timeout(Duration::from_secs(5), worker).await??;
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM writes ORDER BY version")
                .fetch_all(&pool)
                .await?,
            [1, 2, 3, 4, 5, 6]
        );
        Ok(())
    }
}
