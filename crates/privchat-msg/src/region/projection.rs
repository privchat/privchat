//! Compatibility assembly. Logic owns transactions, Msg verifies every prefix.
use super::*;
use super::disk::BusinessImage;
use privchat::regional::{Image, ProjectionStore};
use privchat_internal::ports::{SequenceRepair, RouteWrite};
use privchat_msg::projector::Decode;
#[cfg(test)]
use privchat_msg::projector::{run_projector, verify_initial_prefix, log_term};
#[cfg(test)]
pub(super) use privchat_msg::projector::Stats;
use privchat_msg::bootstrap::{self, Bound, Projector, Workers};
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
    fn decode(bytes: Vec<u8>) -> Result<Image> { Ok(serde_json::from_slice(&bytes)?) }
    fn boundary(image:&Image) -> bool { matches!(image, Image::Account(_)) }
    fn route(config:&Config,ctx:&[u8],image:&Image) -> Result<RouteWrite> {
        routes::projection_write(config,ctx,image)
    }
}

impl privchat_msg::image::Business for BusinessImage {
    fn classify(bytes: &[u8]) -> Result<privchat_msg::image::Metadata> {
        let image: Image = serde_json::from_slice(bytes)?;
        image.validate()?;
        Ok(privchat_msg::image::Metadata {
            partition: match image {
                Image::Rejected => None,
                _ => Some(image.partition()?),
            },
            boundary: matches!(image, Image::Account(_)),
        })
    }
}

#[cfg(test)]
type RemoteDecoder = privchat_msg::image::RemoteDecoder<storage::Reader, BusinessImage>;

pub(super) async fn repair_sequences(pool: &ProjectionStore, term: u64) -> Result<()> {
    pool.repair_sequences(term).await
}

// Fence every group in one transaction before allowing any replay.
pub(super) async fn start(
    projects: Vec<Projector>,
    source: &privchat::infra::database::ProjectionSource,
) -> Result<(ProjectionStore, Workers)> {
    bootstrap::start::<privchat::regional::ProjectionStartup, storage::Reader, _>(
        projects, source, run_local,
    ).await
}

async fn run_local(worker: Bound, db: ProjectionStore) {
    #[cfg(test)]
    if worker.config().group == 1 && std::env::var("PRIVCHAT_PROJECTOR_FIXTURE").as_deref() == Ok("1") {
        let marker = worker.config().dir.join("stop-projector");
        tokio::select! {
            _=worker.run::<BusinessImage>(db)=>{},
            _=async {
                while std::fs::remove_file(&marker).is_err() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }=>{},
        }
        return;
    }
    worker.run::<BusinessImage>(db).await;
}

#[cfg(test)]
#[path = "../../../../tests/common/mod.rs"]
mod scratch;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_notice_preserves_pts_but_never_bypasses_projection() -> Result<()> {
        use privchat_internal::ports::ProjectionWire;
        use privchat_msg::image::{common, placement};
        let event: serde_json::Value = serde_json::from_slice(&super::super::difference::tests::entry(3, 9).data)?;
        let mut profile = serde_json::json!({"GroupProfile":{
            "channel":7, "operator":1, "previous_name":"old", "previous_description":null,
            "name":"new", "description":null, "updated_at":10, "sync_version":12, "notice":event
        }});
        let raw = serde_json::to_vec(&profile)?;
        let image: Image = serde_json::from_slice(&raw)?;
        image.validate()?;
        assert_eq!(image.position(), Some((7, 9)));
        assert_eq!(serde_json::to_value(&image)?, profile);
        let (effects, meta) = common(&raw)?.unwrap();
        assert_eq!(effects.position, image.position());
        assert!(effects.requires_projection && !meta.boundary);
        let route = placement(&raw, |_| panic!("unexpected fallback"))?;
        assert_eq!(route.partition, image.partition()?);
        assert!(!route.delivery && route.scope.is_none());
        assert_eq!(RemoteDecoder::decode(raw.clone())?.into_wire()?, raw);
        profile["GroupProfile"]["channel"] = 8.into();
        assert!(common(&serde_json::to_vec(&profile)?).is_err());
        profile["GroupProfile"]["notice"] = serde_json::Value::Null;
        assert!(common(&serde_json::to_vec(&profile)?).is_err());
        Ok(())
    }

    #[test]
    fn archived_channel_records_and_live_placement_match_logic() -> Result<()> {
        use privchat_msg::image::placement;
        for line in include_str!("../../tests/fixtures/channel-records.jsonl").lines() {
            let image: Image = serde_json::from_str(line)?;
            image.validate()?;
            assert_eq!(serde_json::to_string(&image)?, line);
            let route = placement(line.as_bytes(), |_| panic!("unexpected fallback"))?;
            assert_eq!(route.partition, image.partition()?);
            let legacy = format!(" {line}");
            let old = placement(legacy.as_bytes(), routes::classify)?;
            assert_eq!(old.partition, route.partition);
        }
        let bytes = routes::series_item(4, 1, 10)?;
        let route = placement(&bytes, |_| panic!("unexpected fallback"))?;
        assert_eq!(route.scope, Some((7, 1)));
        assert!(!route.delivery);
        Ok(())
    }

    #[test]
    fn typed_timeline_bytes_match_archived_images() -> Result<()> {
        use privchat_internal::authority::ProjectedTimeline;
        use privchat_internal::timeline::{MessageDeliveryReceiptRecord, ReadCursor};
        let receipt = MessageDeliveryReceiptRecord {
            server_message_id: 4, channel_id: 7, sender_id: 1, recipient_user_id: 2,
            ack_session_id: u64::MAX, delivered_at: 5,
        };
        let cursor = ReadCursor {
            channel: 7, reader: 2, previous: 1, pts: 2, head: 3, unread: 1, version: 2, ts: 4,
        };
        assert_eq!(ProjectedTimeline::receipt(&receipt)?.into_parts(),
            (7, true, serde_json::to_vec(&Image::Delivered(receipt))?));
        assert_eq!(ProjectedTimeline::cursor(&cursor)?.into_parts(),
            (7, false, serde_json::to_vec(&Image::ReadCursor(cursor))?));
        Ok(())
    }

    #[test]
    fn remote_wire_matches_local_timeline_and_domain_routing() -> Result<()> {
        use privchat_internal::ports::ProjectionWire;
        let mut config = super::super::tests::fixture();
        config.groups = 2;
        let ctx = [privchat_msg::log_context::DATA, &7i64.to_be_bytes()].concat();
        for bytes in [
            super::super::difference::tests::entry(1, 1).data,
            serde_json::to_vec(&Image::SendDenied { channel: 7, sender: 1, membership_version: 5 })?,
            serde_json::to_vec(&Image::ReadCursor(privchat_internal::timeline::ReadCursor {
                channel: 7, reader: 1, previous: 1, pts: 2, head: 3, unread: 1, version: 2, ts: 4,
            }))?,
        ] {
            let local = BusinessImage::decode(bytes.clone())?;
            assert_eq!(privchat_msg::image::placement(&bytes, routes::classify)?.partition, local.partition()?);
            let remote = RemoteDecoder::decode(bytes.clone())?;
            let RouteWrite::Check { partition, epoch } = RemoteDecoder::route(&config, &ctx, &remote)? else {
                anyhow::bail!("missing partition check")
            };
            assert_eq!((partition, epoch), (local.partition()?, 7));
            assert_eq!(remote.into_wire()?, bytes);
        }
        assert!(RemoteDecoder::decode(b"invalid".to_vec()).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn remote_reader_stops_at_account_and_preserves_wal_bytes() -> Result<()> {
        use privchat_internal::ports::ProjectionWire;
        let root = tempfile::tempdir()?;
        let path = root.path().join("raft.wal");
        let mut disk = Disk::open(&path, "g/1", vec![1, 2, 3])?;
        let entries = [
            super::super::difference::tests::entry(1, 1),
            Entry {
                index: 2,
                term: 1,
                data: br#"{"Account":{"user":1,"previous":1,"fields":{"sync_version":2}}}"#.to_vec(),
                ..Default::default()
            },
            super::super::difference::tests::entry(3, 2),
        ];
        disk.save(
            &entries,
            Some(HardState { term: 1, vote: 1, commit: 3 }),
            &entries,
            &BTreeMap::new(),
        )?;
        let reader = privchat_msg::projector::Reader::<RemoteDecoder>::new(path);
        for (start, count) in [(0, 2), (2, 1)] {
            let batch = reader.read(None, start, 3).await?;
            assert_eq!(batch.last_term, 1);
            assert_eq!(batch.entries.len(), count);
            for ((_, record), original) in batch.entries.into_iter().zip(&entries[start as usize..]) {
                assert_eq!(record.into_wire()?, original.data);
            }
        }
        Ok(())
    }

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
    #[ignore = "requires a PostgreSQL fixture with createdb"]
    async fn retired_device_sequence_fences_old_term_and_rolls_back() -> Result<()> {
        let db = scratch::ScratchDatabase::create("retired").await.unwrap();
        privchat::migrate::apply_pending(&mut db.connect().await, |_| {}).await?;
        let app = privchat::infra::Database::new(&db.url()).await?;
        let source = app.projection_source();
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
            matches!(start(compacted, source).await,Err(e) if e.to_string().contains("compacted Raft history"))
        );
        let (store, mut workers) = start(projects(7), source).await?;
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
            matches!(start(projects(8), source).await, Err(e) if e.to_string().contains("invalid retired sequence floors"))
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
            matches!(start(projects(8), source).await, Err(e) if e.to_string().contains("missing retired sequence floors"))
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
        assert!(start(projects(8), source).await.is_err());
        // A table with no slots, or the right count but the wrong slot ID,
        // must not be repaired as a fresh cluster.
        for update in [
            "UPDATE privchat_raft_cursor SET slot=2",
            "DELETE FROM privchat_raft_cursor",
        ] {
            sqlx::query(update).execute(&pool).await?;
            assert!(
                matches!(start(projects(8), source).await,Err(e) if e.to_string().contains("incomplete PostgreSQL cursor set"))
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
