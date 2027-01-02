//! Single-region Raft primitives. Build with --no-default-features to exclude
//! the compatibility binary and its embedded application dependencies.
pub const FRAME_LIMIT: usize = 2 * 1024 * 1024;
pub mod admission;
pub mod reconciliation;
pub mod gate;
pub mod client;
pub mod image;
pub mod archive;
pub mod batching;
pub mod quorum;
pub mod proposals;
#[path = "region/router/directory.rs"]
pub mod directory;
#[path = "region/ingress.rs"]
pub mod ingress;
#[path = "region/router.rs"]
mod router;
pub mod bootstrap;
pub mod embedded;
pub mod serving;
pub mod config;
pub mod deployment;
pub mod forward;
pub mod log_context;
pub mod storage;
use crate as kernel;
pub mod runtime;
pub mod voter;
pub mod window;
pub mod projector;
#[path = "region/pressure.rs"]
pub mod pressure;
pub mod routing;
pub mod series;
pub mod hot_pages;
use archive::{validate_snapshot, CHECKPOINT};
#[path = "region/local_file.rs"]
pub mod local_file;
pub mod metrics;
#[path = "region/net.rs"]
pub mod net;
#[path = "region/plan_file.rs"]
pub mod plan_file;
#[path = "region/wal.rs"]
pub mod wal;
#[path = "region/wire.rs"]
pub mod wire;

#[cfg(test)]
mod tests {
    use super::{wal, wire};
    use anyhow::Result;
    use raft::prelude::{Entry, Message, MessageType};
    use std::{fs::OpenOptions, io::Write};

    #[test]
    fn decoded_append_recovers_only_the_last_complete_state() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("raft.wal");
        let mut initial = wal::State {
            identity: "test-region/1".into(),
            ..Default::default()
        };
        initial.members.set_voters(vec![1, 2, 3]);
        let append = Message {
            msg_type: MessageType::MsgAppend as i32,
            from: 2,
            to: 1,
            term: 3,
            commit: 1,
            entries: vec![Entry {
                index: 1,
                term: 3,
                data: br#""Rejected""#.to_vec(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut frame = Vec::new();
        wire::encode(&append, &mut frame)?;
        let decoded = wire::decode(&frame)?;
        {
            let (mut writer, mut index) = wal::Wal::open(&path, initial.clone(), 64, true)?;
            let mut state = initial.clone();
            state.hard.term = decoded.term;
            state.hard.commit = decoded.commit;
            state.last = decoded.commit;
            index.update(writer.append(state, &decoded.entries, true)?)?;
            assert_eq!(index.entry(1)?, append.entries[0]);
        }
        let len = path.metadata()?.len();
        OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"PCWAL")?;
        let mut foreign = initial.clone();
        foreign.identity = "test-region/2".into();
        assert!(wal::Wal::open(&path, foreign, 64, false).is_err());
        assert_eq!(path.metadata()?.len(), len + 5);
        let (_writer, recovered) = wal::Wal::open(&path, initial, 64, false)?;
        assert_eq!(path.metadata()?.len(), len);
        assert_eq!(recovered.state.hard.commit, 1);
        assert_eq!(recovered.state.applied, 0);
        assert!(recovered.pin(1).is_err());
        assert_eq!(recovered.entry(1)?, append.entries[0]);
        Ok(())
    }
}

#[cfg(test)]
mod storage_tests {
    use crate::storage::{self, Disk, Effects, Inspect};
    use anyhow::Result;
    use privchat_internal::timeline::Event;
    use raft::prelude::{Entry, HardState};
    use std::collections::BTreeMap;

    // This fixture contains only V1 timeline images. Reject all other images.
    struct Timeline;
    impl Inspect for Timeline {
        fn inspect(bytes: &[u8]) -> Result<Effects> {
            #[derive(serde::Deserialize)]
            enum Record {
                V1(Event),
            }
            let Record::V1(event) = serde_json::from_slice(bytes)?;
            event.validate()?;
            Ok(Effects {
                position: event.position(),
                requires_projection: event.message.is_none()
                    || event.revoke.is_some()
                    || event.rename.is_some(),
            })
        }
    }

    #[test]
    fn published_terms_follow_suffix_apply_restart_and_snapshot() -> Result<()> {
        use raft::{
            prelude::{Snapshot, SnapshotMetadata},
            Storage, StorageError,
        };
        use std::{sync::mpsc, time::Duration};

        // Release the lock before joining even if an accidental index read
        // blocks the worker. A regression must fail without hanging the suite.
        fn check(d: &Disk<Timeline>, expected: (u64, u64, u64)) {
            std::thread::scope(|scope| {
                let guard = d.test_view().write().unwrap();
                let (tx, rx) = mpsc::channel();
                scope.spawn(move || {
                    let last = d.last_index().unwrap();
                    let result = (d.term(d.applied).unwrap(), last, d.term(last).unwrap());
                    let _ = tx.send(result);
                });
                let result = rx.recv_timeout(Duration::from_secs(2));
                drop(guard);
                assert_eq!(result.unwrap(), expected);
            });
        }

        let temp = tempfile::tempdir()?;
        let path = temp.path().join("raft.wal");
        let open = || Disk::<Timeline>::open(&path, "group/1", vec![1, 2, 3]);
        let mut d = open()?;
        let entry = |index, term| Entry {
            index,
            term,
            ..Default::default()
        };
        let hard = |term, commit| {
            Some(HardState {
                term,
                commit,
                vote: 0,
            })
        };
        let configs = BTreeMap::new();
        check(&d, (0, 0, 0));
        let initial = [entry(1, 1), entry(2, 1), entry(3, 1)];
        d.save(&initial, hard(1, 1), &initial[..1], &configs)?;
        check(&d, (1, 3, 1));
        d.save(&[entry(3, 2)], hard(2, 1), &[], &configs)?;
        check(&d, (1, 3, 2));
        assert_eq!(d.term(2)?, 1);
        assert!(d.save(&[entry(1, 3)], hard(3, 1), &[], &configs).is_err());
        check(&d, (1, 3, 2));
        d.save(&[entry(2, 3)], hard(3, 1), &[], &configs)?;
        check(&d, (1, 2, 3));
        assert!(matches!(
            d.term(3),
            Err(raft::Error::Store(StorageError::Unavailable))
        ));
        drop(d);
        let mut d = open()?;
        check(&d, (1, 2, 3));
        d.save(&[], hard(4, 2), &[entry(2, 3)], &configs)?;
        check(&d, (3, 2, 3));
        let snapshot = Snapshot {
            data: [b"group".as_slice(), &[0; 32]].concat(),
            metadata: Some(SnapshotMetadata {
                index: 8,
                term: 5,
                conf_state: Some(d.members.clone()),
            }),
        };
        d.install(snapshot, hard(6, 8).unwrap())?;
        check(&d, (5, 8, 5));
        assert!(matches!(
            d.term(7),
            Err(raft::Error::Store(StorageError::Compacted))
        ));
        drop(d);
        check(&open()?, (5, 8, 5));
        Ok(())
    }

    #[test]
    fn previous_wal_rejects_bad_tail_before_advancing_the_index() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("raft.wal");
        let original = include_bytes!("../tests/fixtures/5afe47f-wal.bin");
        std::fs::write(&path, original)?;
        std::fs::write(temp.path().join("owner"), [])?;
        let mut disk =
            Disk::<Timeline>::open_bounded(&path, "group/1", vec![1, 2, 3], 1024, false)?;
        let pending = disk.test_view().read().unwrap().log.entry(5)?;
        let bytes = disk.pending_bytes(4)?;
        assert!(bytes > 0);
        assert_eq!(disk.projection_backlog(4)?, Some((1, bytes)));
        // A committed but unapplied index cannot grant a fresh budget.
        assert_eq!(disk.projection_backlog(5)?, None);
        let reader = storage::view(&path)?;
        let invalid = Entry {
            index: 6,
            term: 5,
            data: b"{}".to_vec(),
            ..Default::default()
        };
        let hard = HardState {
            term: 5,
            commit: 6,
            ..Default::default()
        };
        let batch = [pending.clone(), invalid.clone()];
        let configs = BTreeMap::new();
        assert!(disk
            .save_ready(true, &[invalid], Some(hard), &batch, &configs)
            .is_err());
        assert_eq!(std::fs::read(&path)?, original.as_slice());
        assert_eq!(
            reader.read().unwrap().timeline[&7].positions,
            BTreeMap::from([(10, 4)])
        );
        assert_eq!((disk.applied, disk.hard.commit), (4, 5));
        assert!(!disk.test_writer().due(std::time::Instant::now()));
        disk.save_ready(true, &[], None, &[pending], &configs)?;
        assert_eq!(disk.projection_backlog(4)?, Some((1, bytes)));
        assert_eq!(disk.projection_backlog(5)?, Some((0, 0)));
        assert_eq!(
            reader.read().unwrap().timeline[&7].positions,
            BTreeMap::from([(10, 4), (11, 5)])
        );
        Ok(())
    }
}

#[cfg(test)]
mod runtime_test;
