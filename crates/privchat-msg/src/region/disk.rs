//! Decode the legacy business image for both live apply and cold WAL replay.
use super::{regional, storage};
use anyhow::Result;
#[cfg(test)]
pub(super) use storage::view;

pub(super) struct BusinessImage;
#[cfg(test)]
pub(super) type Disk = storage::Disk<BusinessImage>;

impl storage::Inspect for BusinessImage {
    fn inspect(bytes: &[u8]) -> Result<storage::Effects> {
        if let Some((effects, _)) = privchat_msg::image::common(bytes)? {
            return Ok(storage::Effects {
                position: effects.position,
                requires_projection: effects.requires_projection,
            });
        }
        let image: regional::Image = serde_json::from_slice(bytes)?;
        image.validate()?;
        let ordinary = matches!(&image, regional::Image::Delivered(_))
            || matches!(&image, regional::Image::V1(ev)
                if ev.message.is_some() && ev.revoke.is_none() && ev.rename.is_none());
        Ok(storage::Effects {
            position: image.position(),
            requires_projection: !ordinary,
        })
    }
}

#[cfg(test)]
use raft::prelude::{Entry, HardState};

#[cfg(test)]
impl storage::Disk<BusinessImage> {
    fn flush(
        &mut self,
        entries: &[Entry],
        hs: Option<HardState>,
        applied: &[Entry],
    ) -> Result<()> {
        self.save(entries, hs, applied, &std::collections::BTreeMap::new())
    }
    fn persist(&mut self, entries: &[Entry], hs: Option<HardState>) -> Result<()> {
        self.flush(entries, hs, &[])
    }
    fn apply(&mut self, entries: &[Entry]) -> Result<()> {
        self.flush(&[], None, entries)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{wal, shard};
    use anyhow::{ensure, Context};
    use prost::Message as _;
    use raft::{prelude::*, GetEntriesContext, Storage};
    use std::collections::BTreeMap;
    use super::*;
    use privchat::regional::Image;
    use std::path::PathBuf;

    // Generated with the 5afe47f WAL writer. Do not regenerate this fixture
    // with the current codec: it must exercise the previous release format.
    #[test]
    fn old_voter_recovers_migrated_timeline_then_applies_committed_tail() -> Result<()> {
        let fixture = Fixture::new();
        let original = include_bytes!("../../tests/fixtures/5afe47f-wal.bin");
        std::fs::write(&fixture.0, original)?;
        std::fs::write(fixture.0.with_file_name("owner"), [])?;
        {
            let mut disk = fixture.open();
            assert_eq!(std::fs::read(&fixture.0)?, original.as_slice());
            assert_eq!((disk.owner, disk.hard.term), ((4, 1), 5));
            assert_eq!((disk.hard.commit, disk.applied, disk.read_floor), (5, 4, 1));
            let handle = view(&fixture.0)?;
            let pending = {
                let state = handle.read().unwrap();
                let channel = &state.timeline[&7];
                assert_eq!(channel.epoch, 2);
                assert_eq!(channel.positions, BTreeMap::from([(10, 4)]));
                assert!(state.log.pin(5).is_err());
                state.log.entry(5)?
            };
            disk.apply(&[pending])?;
        }
        assert!(view(&fixture.0).is_err());
        let disk = fixture.open();
        assert_eq!((disk.applied, disk.read_floor), (5, 1));
        let handle = view(&fixture.0)?;
        let state = handle.read().unwrap();
        assert_eq!(state.timeline[&7].positions, BTreeMap::from([(10, 4), (11, 5)]));
        assert!(state.log.pin(5).is_ok());
        Ok(())
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "privchat-raft-{}-{:?}-{}",
                std::process::id(),
                std::thread::current().id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path.join("raft.wal"))
        }
        fn open(&self) -> Disk {
            Disk::open(&self.0, "group/1", vec![1, 2, 3]).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
        }
    }
    fn entry(index: u64, term: u64) -> Entry {
        Entry {
            index,
            term,
            data: serde_json::to_vec(&Image::Rejected).unwrap(),
            ..Default::default()
        }
    }

    fn verify_bytes(disk: &Disk) -> Result<()> {
        let last = disk.last_index()?;
        let mut expected = 0;
        assert_eq!(disk.pending_bytes(last + 1)?, 0);
        let view = disk.test_view().read().unwrap();
        for i in (disk.floor() + 1..=last).rev() {
            assert_eq!(disk.pending_bytes(i)?, expected);
            expected += view.log.raw(i)?.len() as u64;
        }
        assert_eq!(disk.pending_bytes(0)?, expected);
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn snapshot_replacement_reports_unlinked_wals_until_readers_finish() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let f = Fixture::new();
        let mut disk = f.open();
        let mut held = vec![];
        let mut lengths = 0;
        let mut allocated = 0;
        let gauges = |d: &Disk| {
            let mut values = BTreeMap::new();
            d.publish_wal(&mut |key, value| {
                values.insert(key.to_owned(), value);
            });
            values
        };
        for generation in 1..=3 {
            let i = generation * 2 - 1;
            let mut msg = super::super::difference::tests::entry(i, i as i64);
            let Image::V1(mut event) = serde_json::from_slice(&msg.data)? else {
                unreachable!()
            };
            event.commit["content"] = serde_json::json!("x".repeat(1024 * 1024));
            msg.data = serde_json::to_vec(&Image::V1(event))?;
            let hs = HardState {
                term: 1,
                vote: 1,
                commit: i,
            };
            disk.flush(
                std::slice::from_ref(&msg),
                Some(hs.clone()),
                std::slice::from_ref(&msg),
            )?;
            let old = disk.test_view().read().unwrap().log.pin(i)?;
            let before = std::fs::metadata(&f.0)?;
            let snapshot = Snapshot {
                data: [b"group".as_slice(), &[42; 32]].concat(),
                metadata: Some(SnapshotMetadata {
                    index: i + 1,
                    term: 1,
                    conf_state: Some(disk.members.clone()),
                }),
            };
            disk.install(snapshot, hs)?;
            let retired = old.metadata()?;
            assert_eq!((retired.ino(), retired.len()), (before.ino(), before.len()));
            assert_eq!(retired.nlink(), 0);
            assert_ne!(retired.ino(), std::fs::metadata(&f.0)?.ino());
            lengths += retired.len();
            allocated += retired.blocks() * 512;
            held.push(old);
            let values = gauges(&disk);
            assert_eq!(values["journal_wal_retained_files"], generation);
            assert_eq!(values["journal_wal_retained_bytes"], lengths);
            assert_eq!(
                values["journal_wal_file_bytes"],
                std::fs::metadata(&f.0)?.len()
            );
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(gauges(&disk)["journal_wal_retained_oldest_seconds"] >= 1);
        println!(
            "retained WAL generations={} logical_bytes={lengths} allocated_bytes={allocated}",
            held.len()
        );
        drop(held);
        for key in [
            "journal_wal_retained_files",
            "journal_wal_retained_bytes",
            "journal_wal_retained_oldest_seconds",
        ] {
            assert_eq!(gauges(&disk)[key], 0);
        }
        Ok(())
    }

    #[test]
    fn slow_readers_retain_each_replaced_wal_once() -> Result<()> {
        let file = Fixture::new();
        let mut disk = file.open();
        let append = |d: &mut Disk, e: Entry| {
            let hs = HardState {
                term: 1,
                vote: 1,
                commit: e.index,
            };
            d.flush(std::slice::from_ref(&e), Some(hs), std::slice::from_ref(&e))
        };
        let checkpoint = |d: &mut Disk, i: u64| {
            let mut e = entry(i, 1);
            e.data.clear();
            e.context = [super::super::CHECKPOINT, &(i - 1).to_be_bytes(), &[42; 32]].concat();
            append(d, e)
        };
        let usage = |d: &Disk| {
            let mut gauges = BTreeMap::new();
            d.publish_wal(&mut |key, value| {
                gauges.insert(key.to_owned(), value);
            });
            (
                gauges["journal_wal_retained_files"],
                gauges["journal_wal_retained_bytes"],
            )
        };
        append(&mut disk, entry(1, 1))?;
        let first = std::fs::metadata(&file.0)?.len();
        let pin = |d: &Disk, i| d.test_view().read().unwrap().log.pin(i);
        let a = pin(&disk, 1)?;
        let b = pin(&disk, 1)?;
        assert_eq!(usage(&disk), (0, 0));
        checkpoint(&mut disk, 2)?;
        assert_eq!(usage(&disk), (1, first));
        append(&mut disk, entry(3, 1))?;
        let second = std::fs::metadata(&file.0)?.len();
        let c = pin(&disk, 3)?;
        checkpoint(&mut disk, 4)?;
        assert_eq!(usage(&disk), (2, first + second));
        // Further replacements with no extra slow readers must not accumulate.
        for i in 5..=12 {
            checkpoint(&mut disk, i)?;
            assert_eq!(usage(&disk), (2, first + second));
        }
        assert_eq!(Entry::decode(a.read()?.as_slice())?, entry(1, 1));
        assert_eq!(usage(&disk), (2, first + second));
        assert_eq!(Entry::decode(c.read()?.as_slice())?, entry(3, 1));
        assert_eq!(usage(&disk), (1, first));
        drop(b);
        assert_eq!(usage(&disk), (0, 0));
        Ok(())
    }

    #[test]
    fn apply_checks_both_paged_prefix_and_new_suffix_before_publishing() -> Result<()> {
        let file = Fixture::new();
        let mut disk = file.open();
        let entries: Vec<_> = (1..=68).map(|i| entry(i, 1)).collect();
        disk.persist(&entries[..65], None)?;
        let hs = HardState { term: 1, vote: 1, commit: 68 };
        for offset in [0, 31, 32, 64, 65, 67] {
            let mut wrong = entries.clone();
            wrong[offset].data.push(b' ');
            let error = disk.flush(&entries[65..], Some(hs.clone()), &wrong).unwrap_err();
            assert!(error.to_string().contains("applied entry mismatch"));
            assert_eq!((disk.applied, disk.last_index()?), (0, 65));
        }
        disk.flush(&entries[65..], Some(hs), &entries)?;
        drop(disk);
        let recovered = file.open();
        assert_eq!(recovered.applied, 68);
        assert_eq!(recovered.entries(1, 69, None, GetEntriesContext::empty(false))?, entries);
        Ok(())
    }

    #[test]
    fn byte_marks_track_conflicts_compaction_reopen_and_snapshot() -> Result<()> {
        let file = Fixture::new();
        let mut disk = file.open();
        let mut log: Vec<_> = (1..=512).map(|i| entry(i, 1)).collect();
        disk.persist(&log, None)?;
        verify_bytes(&disk)?;
        // Replace entries on both sides of an exact block boundary with
        // different encoded lengths, dropping the old uncommitted tail.
        log.truncate(126);
        log.extend((127..=395).map(|i| entry(i, 2)));
        log[169].data.clear();
        log[169].context = [super::super::CHECKPOINT, &135u64.to_be_bytes(), &[42; 32]].concat();
        let hs = HardState {
            term: 2,
            vote: 1,
            commit: 395,
        };
        disk.persist(&log[126..], Some(hs.clone()))?;
        verify_bytes(&disk)?;
        disk.apply(&log)?;
        assert_eq!(disk.floor(), 135);
        verify_bytes(&disk)?;
        drop(disk);
        let disk = file.open();
        verify_bytes(&disk)?;

        let target = Fixture::new();
        let mut peer = target.open();
        peer.persist(&(1..=512).map(|i| entry(i, 1)).collect::<Vec<_>>(), None)?;
        peer.install(disk.snapshot(135, 2)?, hs.clone())?;
        assert_eq!(peer.pending_bytes(0)?, 0);
        peer.flush(&log[135..], Some(hs), &log[135..])?;
        verify_bytes(&peer)
    }

    #[test]
    fn missing_owner_cannot_be_recreated_on_restart() -> Result<()> {
        let file = Fixture::new();
        drop(file.open());
        let owner = file.0.with_file_name("owner");
        std::fs::remove_file(&owner)?;
        assert!(Disk::open(&file.0, "group/1", vec![1, 2, 3]).is_err());
        assert!(!owner.try_exists()?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replaced_owner_cannot_admit_another_wal_writer() -> Result<()> {
        let file = Fixture::new();
        let disk = file.open();
        let dir = file.0.parent().unwrap();
        let owner = dir.join("owner");
        std::fs::rename(&owner, dir.join("original-owner"))?;
        std::fs::write(&owner, b"")?;
        assert!(Disk::open(&file.0, "group/1", vec![1, 2, 3]).is_err());
        drop(disk);
        drop(file.open());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_descriptor_does_not_delay_owner_handoff() {
        let file = Fixture::new();
        let disk = file.open();
        let inherited = disk.test_owner_descriptor().unwrap();
        assert!(Disk::open(&file.0, "group/1", vec![1, 2, 3]).is_err());
        drop(disk);
        let replacement = file.open();
        drop(inherited);
        assert!(Disk::open(&file.0, "group/1", vec![1, 2, 3]).is_err());
        drop(replacement);
        drop(file.open());
    }

    #[test]
    fn replayable_watermark_folds_into_append_or_flushes_on_idle() -> Result<()> {
        let f = Fixture::new();
        let mut d = f.open();
        let entries = [entry(1, 1), entry(2, 1), entry(3, 1)];
        let hs = |commit| HardState {
            term: 1,
            vote: 1,
            commit,
        };
        d.persist(&entries[..2], Some(hs(0)))?;
        let durable = std::fs::read(&f.0)?;
        let start = std::time::Instant::now();
        for (i, e) in entries[..2].iter().enumerate() {
            assert!(d.save_ready(
                false,
                &[],
                Some(hs(i as u64 + 1)),
                std::slice::from_ref(e),
                &BTreeMap::new()
            )?);
        }
        d.flush_marker(start)?;
        assert_eq!(std::fs::read(&f.0)?, durable);
        assert_eq!(d.applied, 2);
        d.persist(&entries[2..], None)?;
        assert!(!d
            .test_writer()
            .due(std::time::Instant::now() + std::time::Duration::from_secs(1)));
        let mut counters = BTreeMap::new();
        d.publish_wal(&mut |k, v| {
            counters.insert(k.to_string(), v);
        });
        assert_eq!(counters["journal_folded_apply_total"], 2);
        assert_eq!(counters["journal_wal_write_completed_total"], 2);
        drop(d);
        let mut d = f.open();
        assert_eq!((d.applied, d.hard.commit, d.last_index()?), (2, 2, 3));
        assert!(d.save_ready(false, &[], Some(hs(3)), &entries[2..], &BTreeMap::new())?);
        let later = std::time::Instant::now() + std::time::Duration::from_secs(1);
        d.flush_marker(later)?;
        d.flush_marker(later)?;
        d.publish_wal(&mut |k, v| {
            counters.insert(k.to_string(), v);
        });
        assert_eq!(counters["journal_apply_completed_total"], 1);
        assert_eq!(counters["journal_wal_write_completed_total"], 1);
        assert_eq!(counters["journal_wal_sync_completed_total"], 0);
        assert_eq!(counters["journal_pending_apply_marker"], 0);
        drop(d);
        let d = f.open();
        assert_eq!((d.applied, d.hard.commit), (3, 3));
        Ok(())
    }

    #[test]
    fn committed_before_apply_recovers_without_pts() {
        let file = Fixture::new();
        {
            let mut disk = file.open();
            assert!(Disk::open(&file.0, "group/1", vec![1, 2, 3]).is_err());
            disk.persist(
                &[entry(1, 1), entry(2, 1)],
                Some(HardState {
                    term: 1,
                    vote: 1,
                    commit: 1,
                }),
            )
            .unwrap();
            assert!(disk.apply(&[entry(2, 1)]).is_err());
        }
        assert!(Disk::open(&file.0, "other/1", vec![1, 2, 3]).is_err());
        let mut d = file.open();
        assert_eq!((d.hard.vote, d.hard.commit, d.applied), (1, 1, 0));
        let committed = d
            .entries(1, 2, None, GetEntriesContext::empty(false))
            .unwrap();
        d.apply(&committed).unwrap();
        assert!(d.persist(&[entry(1, 2)], None).is_err());
        d.persist(
            &[entry(2, 2)],
            Some(HardState {
                term: 2,
                vote: 2,
                commit: 2,
            }),
        )
        .unwrap();
        assert_eq!(d.term(2).unwrap(), 2);
        assert!(d.test_view().read().unwrap().timeline.is_empty());
        drop(d);
        let d = file.open();
        assert_eq!((d.hard.commit, d.applied), (2, 1));
        assert_eq!(d.term(1).unwrap(), 1);
        assert_eq!(d.term(2).unwrap(), 2);
    }
    #[cfg(unix)]
    #[test]
    #[ignore = "requires the disposable 32 MiB volume from scripts/raft-enospc.sh"]
    fn full_volume_rejects_append_and_recovers_previous_commit() -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::MetadataExt;

        let volume = PathBuf::from(std::env::var("PRIVCHAT_TEST_WAL_VOLUME")?).canonicalize()?;
        let parent = volume
            .parent()
            .context("volume must not be filesystem root")?;
        ensure!(
            volume.metadata()?.dev() != parent.metadata()?.dev(),
            "not a mount"
        );
        ensure!(
            fs2::total_space(&volume)? <= 32 << 20,
            "not a small test volume"
        );
        ensure!(std::fs::read_to_string(volume.join(".privchat-test"))? == "isolated-wal");
        let tmp = tempfile::tempdir_in(&volume)?;
        let path = tmp.path().join("raft.wal");
        let open = || Disk::open(&path, "group/1", vec![1, 2, 3]);
        let mut disk = open()?;
        let first = HardState {
            term: 1,
            vote: 1,
            commit: 1,
        };
        disk.persist(&[entry(1, 1)], Some(first.clone()))?;
        disk.apply(&[entry(1, 1)])?;
        let stable = path.metadata()?.len();
        let mut filler = tempfile::tempfile_in(tmp.path())?;
        let block = vec![0x55; 64 << 10];
        for _ in 0..512 {
            if fs2::available_space(&volume)? <= 256 << 10 {
                break;
            }
            filler.write_all(&block)?;
        }
        filler.sync_all()?;
        let free = fs2::available_space(&volume)?;
        ensure!(free <= 256 << 10, "volume not under pressure");
        let mut large = entry(2, 2);
        large.context = vec![1; 512 << 10].into();
        let next = HardState {
            term: 2,
            vote: 2,
            commit: 2,
        };
        let failure = disk.persist(&[large], Some(next.clone())).unwrap_err();
        assert_eq!(
            failure
                .downcast_ref::<std::io::Error>()
                .and_then(|e| e.raw_os_error()),
            Some(libc::ENOSPC),
            "{failure:#}"
        );
        assert_eq!(disk.hard, first);
        assert_eq!(disk.applied, 1);
        assert_eq!(disk.last_index()?, 1);
        let retry = disk
            .persist(&[entry(2, 2)], Some(next.clone()))
            .unwrap_err();
        assert!(retry.to_string().contains("poisoned"));
        let partial = path.metadata()?.len() - stable;
        drop(disk);
        drop(filler);
        let mut recovered = open()?;
        assert_eq!(path.metadata()?.len(), stable);
        assert_eq!(recovered.hard, first);
        assert_eq!(recovered.last_index()?, 1);
        assert_eq!(recovered.applied, 1);
        verify_bytes(&recovered)?;
        recovered.persist(&[entry(2, 2)], Some(next.clone()))?;
        recovered.apply(&[entry(2, 2)])?;
        drop(recovered);
        let reopened = open()?;
        assert_eq!(reopened.hard, next);
        assert_eq!(reopened.last_index()?, 2);
        assert_eq!(reopened.applied, 2);
        verify_bytes(&reopened)?;
        eprintln!("ENOSPC free={free} partial={partial} recovered=1 resumed=2");
        Ok(())
    }

    #[test]
    fn failed_append_never_publishes_and_requires_reopen() -> Result<()> {
        for fault in ["partial", "sync", "swap"] {
            if fault == "swap" && !cfg!(unix) {
                continue;
            }
            let f = Fixture::new();
            let mut disk = f.open();
            let hard = HardState {
                term: 1,
                vote: 1,
                commit: 1,
            };
            disk.persist(&[entry(1, 1)], Some(hard.clone()))?;
            let next = HardState {
                term: 2,
                vote: 2,
                commit: 2,
            };
            wal::APPEND_FAULT.with(|point| point.set(fault));
            let err = disk
                .persist(&[entry(2, 2)], Some(next.clone()))
                .unwrap_err();
            let expected = match fault {
                "partial" => "short WAL write",
                "sync" => "WAL sync failure",
                _ => "WAL replaced",
            };
            assert!(err.to_string().contains(expected), "{err}");
            assert_eq!(disk.hard, hard);
            assert_eq!(disk.last_index()?, 1);
            let retry = disk
                .persist(&[entry(2, 2)], Some(next.clone()))
                .unwrap_err();
            assert!(retry.to_string().contains("poisoned"));
            drop(disk);
            // Failed sync is ambiguous: here the complete bytes survived.
            // Recovery re-syncs them, while a short batch must disappear.
            let mut recovered = f.open();
            let durable = if fault == "partial" { hard } else { next };
            assert_eq!(recovered.hard, durable);
            assert_eq!(recovered.last_index()?, durable.commit);
            recovered.persist(&[entry(durable.commit + 1, durable.term)], None)?;
            drop(recovered);
            assert_eq!(f.open().last_index()?, durable.commit + 1);
        }
        Ok(())
    }

    #[test]
    fn changed_end_aborts_recovery_before_truncation() -> Result<()> {
        let f = Fixture::new();
        drop(f.open());
        let mut data = std::fs::read(&f.0)?;
        data.extend_from_slice(b"tail");
        std::fs::write(&f.0, &data)?;
        wal::EXTEND_DURING_SCAN.with(|flag| flag.set(true));
        assert!(Disk::open(&f.0, "group/1", vec![1, 2, 3]).is_err());
        data.extend_from_slice(b"changed");
        assert_eq!(std::fs::read(&f.0)?, data);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlink_wal_refused_before_recovery_truncation() -> Result<()> {
        let f = Fixture::new();
        drop(f.open());
        let other = f.0.with_extension("other");
        std::fs::rename(&f.0, &other)?;
        let mut data = std::fs::read(&other)?;
        data.extend_from_slice(b"tail");
        std::fs::write(&other, &data)?;
        std::os::unix::fs::symlink(&other, &f.0)?;
        assert!(Disk::open(&f.0, "group/1", vec![1, 2, 3]).is_err());
        assert_eq!(std::fs::read(other)?, data);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replaced_wal_poisoned_until_reopened() -> Result<()> {
        let f = Fixture::new();
        let mut disk = f.open();
        let original = f.0.with_extension("saved");
        std::fs::rename(&f.0, &original)?;
        std::fs::copy(&original, &f.0)?;
        assert!(disk.persist(&[entry(1, 1)], None).is_err());
        std::fs::rename(&original, &f.0)?;
        assert!(disk.persist(&[entry(1, 1)], None).is_err());
        drop(disk);
        assert_eq!(f.open().last_index()?, 0);
        Ok(())
    }

    #[test]
    fn index_limit_refuses_append_and_reopen_without_mutating_wal() -> Result<()> {
        let f = Fixture::new();
        let open = |slots| Disk::open_bounded(&f.0, "group/1", vec![1, 2, 3], slots, !f.0.exists());
        let mut disk = open(2)?;
        disk.persist(&[entry(1, 1), entry(2, 1)], None)?;
        let stable = std::fs::read(&f.0)?;
        assert!(disk.persist(&[entry(3, 1)], None).is_err());
        assert_eq!(disk.last_index()?, 2);
        drop(disk);
        assert!(open(1).is_err());
        assert_eq!(std::fs::read(&f.0)?, stable);
        let mut disk = open(3)?;
        disk.persist(&[entry(3, 1)], None)?;
        drop(disk);
        assert!(open(2).is_err());
        assert_eq!(open(3)?.last_index()?, 3);
        Ok(())
    }

    #[test]
    fn buffered_checkpoint_and_reopen_preserve_large_suffix_and_append_offset() -> Result<()> {
        let f = Fixture::new();
        let mut disk = f.open();
        let mut batch = vec![entry(1, 1), entry(2, 1), entry(3, 1)];
        batch[1].data.clear();
        batch[1].context = [super::super::CHECKPOINT, &1u64.to_be_bytes(), &[42; 32]].concat();
        // An uncommitted entry larger than both streaming buffers.
        batch[2].data = vec![0xa5; 300_000];
        disk.persist(
            &batch,
            Some(HardState {
                term: 1,
                vote: 1,
                commit: 2,
            }),
        )?;
        disk.apply(&batch[..2])?;
        let mut gauges = BTreeMap::new();
        disk.publish_wal(&mut |name, value| {
            gauges.insert(name.to_owned(), value);
        });
        assert_eq!(gauges["journal_wal_write_completed_total"], 1);
        assert_eq!(gauges["journal_wal_sync_completed_total"], 1);
        assert_eq!(gauges["journal_wal_replace_completed_total"], 1);
        assert_eq!(
            gauges["journal_wal_replaced_bytes_total"],
            std::fs::metadata(&f.0)?.len()
        );
        drop(disk);
        let mut disk = f.open();
        assert_eq!(disk.floor(), 1);
        assert_eq!(disk.test_view().read().unwrap().log.entry(3)?, batch[2]);
        disk.persist(&[entry(4, 1)], None)?;
        drop(disk);
        let disk = f.open();
        let view = disk.test_view().read().unwrap();
        assert_eq!(view.log.entry(3)?, batch[2]);
        assert_eq!(view.log.entry(4)?, entry(4, 1));
        Ok(())
    }

    #[test]
    fn native_wal_abrupt_tail_and_foreign_directory() -> Result<()> {
        let f = Fixture::new();
        let mut d = f.open();
        let old = std::fs::read(&f.0)?;
        let entries = [entry(1, 1), entry(2, 1)];
        d.flush(
            &entries,
            Some(HardState {
                term: 1,
                vote: 1,
                commit: 2,
            }),
            &entries,
        )?;
        drop(d);
        let all = std::fs::read(&f.0)?;
        for length in old.len()..all.len() {
            std::fs::write(&f.0, &all[..length])?;
            let recovered = f.open();
            assert_eq!(
                (
                    recovered.last_index()?,
                    recovered.hard.commit,
                    recovered.applied
                ),
                (0, 0, 0)
            );
            assert_eq!(std::fs::read(&f.0)?, old);
        }
        for offset in [0, old.len() + 10, old.len() + 20, all.len() - 1] {
            let mut damaged = all.clone();
            damaged[offset] ^= 1;
            std::fs::write(&f.0, &damaged)?;
            assert!(Disk::open(&f.0, "group/1", vec![1, 2, 3]).is_err());
            assert_eq!(std::fs::read(&f.0)?, damaged);
        }
        std::fs::remove_file(&f.0)?;
        assert!(Disk::open(&f.0, "group/1", vec![1, 2, 3]).is_err());
        let other = Fixture::new();
        let legacy = other.0.with_extension("sqlite");
        std::fs::write(&legacy, b"preserve")?;
        assert!(Disk::open(&other.0, "group/1", vec![1, 2, 3]).is_err());
        assert!(!other.0.exists());
        assert_eq!(std::fs::read(legacy)?, b"preserve");
        Ok(())
    }
    #[test]
    fn replay_rejects_checksummed_same_term_vote_change() -> Result<()> {
        for vote in [0, 2] {
            let file = Fixture::new();
            let mut d = file.open();
            d.persist(
                &[],
                Some(HardState {
                    term: 3,
                    vote: 1,
                    commit: 0,
                }),
            )?;
            let mut state = d.test_view().read().unwrap().log.state.clone();
            state.hard.vote = vote;
            d.test_writer().append(state, &[], true)?;
            drop(d);
            let before = std::fs::read(&file.0)?;
            let err = Disk::open(&file.0, "group/1", vec![1, 2, 3])
                .err()
                .expect("illegal vote transition");
            assert!(format!("{err:#}").contains("vote changed within term"));
            assert_eq!(std::fs::read(&file.0)?, before);
        }
        Ok(())
    }

    const CHILD_PHASE: &str = "PRIVCHAT_TEST_CHECKPOINT_CHILD";
    const STAGES: [&str; 3] = ["synced", "renamed", "published"];

    fn replacement_child() -> Result<Option<Disk>> {
        let Ok(stage) = std::env::var(CHILD_PHASE) else {
            return Ok(None);
        };
        let stage = STAGES
            .into_iter()
            .find(|s| *s == stage)
            .context("unknown stage")?;
        let path = std::env::current_dir()?.join("raft.wal");
        let disk = Disk::open_bounded(&path, "group/1", vec![1, 2, 3], 64, false)?;
        wal::EXIT_ON_REPLACE.with(|point| point.set(stage));
        Ok(Some(disk))
    }

    fn run_until_exit(file: &Fixture, stage: &str) -> Result<Disk> {
        let before = std::fs::read(&file.0)?;
        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                std::thread::current().name().context("test name")?,
                "--nocapture",
            ])
            .env(CHILD_PHASE, stage)
            .current_dir(file.0.parent().unwrap())
            .output()?;
        assert_eq!(child.status.code(), Some(83), "{stage}: {child:?}");
        assert_eq!(
            std::fs::read(&file.0)? == before,
            stage == "synced",
            "{stage}"
        );
        Ok(file.open())
    }

    #[test]
    fn process_exit_during_snapshot_installation() -> Result<()> {
        let snapshot = Snapshot {
            data: [b"group".as_slice(), &shard::encode((7, 2)), &[41; 32]].concat(),
            metadata: Some(SnapshotMetadata {
                index: 3,
                term: 2,
                conf_state: Some(ConfState {
                    voters: vec![1, 2, 4],
                    ..Default::default()
                }),
            }),
        };
        let hs = HardState {
            term: 3,
            vote: 2,
            commit: 1,
        };
        if let Some(mut disk) = replacement_child()? {
            disk.install(snapshot, hs)?;
            anyhow::bail!("snapshot exit not reached");
        }
        for stage in STAGES {
            let file = Fixture::new();
            let log = [entry(1, 1), entry(2, 1), entry(3, 1), entry(4, 1)];
            let mut disk = file.open();
            disk.flush(&log, Some(hs.clone()), &log[..1])?;
            drop(disk);
            let mut recovered = run_until_exit(&file, stage)?;
            if stage == "synced" {
                assert_eq!(recovered.hard, hs);
                assert_eq!(recovered.members.voters, [1, 2, 3]);
                assert_eq!(recovered.owner, (0, 0));
                assert_eq!(recovered.test_view().read().unwrap().log.entry(4)?, log[3]);
                recovered.install(snapshot.clone(), hs.clone())?;
            }
            assert_eq!(recovered.snapshot(3, 4)?, snapshot);
            assert_eq!(recovered.owner, (7, 2));
            assert_eq!(recovered.members.voters, [1, 2, 4]);
            assert_eq!(
                (
                    recovered.floor(),
                    recovered.applied,
                    recovered.last_index()?
                ),
                (3, 3, 3)
            );
            assert_eq!(
                recovered.hard,
                HardState {
                    commit: 3,
                    ..hs.clone()
                }
            );
            assert!(recovered.test_view().read().unwrap().log.entry(4).is_err());
            let tail = [entry(4, 3)];
            recovered.flush(
                &tail,
                Some(HardState {
                    commit: 4,
                    ..hs.clone()
                }),
                &tail,
            )?;
            drop(recovered);
            let reopened = file.open();
            assert_eq!(reopened.owner, (7, 2));
            assert_eq!(reopened.snapshot(3, 4)?, snapshot);
            assert_eq!(reopened.test_view().read().unwrap().log.entry(4)?, tail[0]);
            verify_bytes(&reopened)?;
        }
        Ok(())
    }

    #[test]
    fn process_exit_during_checkpoint_publication() -> Result<()> {
        let mut marker = entry(3, 2);
        marker.data.clear();
        marker.context = [super::super::CHECKPOINT, &1u64.to_be_bytes(), &[42; 32]].concat();
        let entries = [entry(1, 1), entry(2, 2), marker, entry(4, 2)];
        let hs = HardState {
            term: 2,
            vote: 1,
            commit: 4,
        };
        if let Some(mut disk) = replacement_child()? {
            assert_eq!(disk.applied, 2);
            assert_eq!(disk.hard, hs);
            disk.apply(&entries[2..])?;
            anyhow::bail!("checkpoint exit not reached");
        }

        for stage in STAGES {
            let file = Fixture::new();
            let mut disk = file.open();
            disk.flush(&entries, Some(hs.clone()), &entries[..2])?;
            drop(disk);
            let old = stage == "synced";
            let mut recovered = run_until_exit(&file, stage)?;
            assert_eq!(recovered.hard, hs);
            assert_eq!(recovered.last_index()?, 4);
            assert_eq!(recovered.members.voters, [1, 2, 3]);
            assert_eq!(
                (recovered.floor(), recovered.applied),
                if old { (0, 2) } else { (1, 4) }
            );
            for e in &entries[recovered.floor() as usize..] {
                assert_eq!(recovered.test_view().read().unwrap().log.entry(e.index)?, *e);
            }
            // The original committed suffix is replayable before rename.
            if old {
                recovered.apply(&entries[2..])?;
            }
            assert_eq!(recovered.snapshot(1, 2)?.get_metadata().term, 1);
            let next = entry(5, 2);
            recovered.flush(
                std::slice::from_ref(&next),
                Some(HardState {
                    commit: 5,
                    ..hs.clone()
                }),
                std::slice::from_ref(&next),
            )?;
            drop(recovered);
            let reopened = file.open();
            assert_eq!(
                (reopened.floor(), reopened.applied, reopened.hard.commit),
                (1, 5, 5)
            );
            assert_eq!(reopened.test_view().read().unwrap().log.entry(5)?, next);
            verify_bytes(&reopened)?;
        }
        Ok(())
    }

    #[test]
    fn delayed_checkpoint_retains_concurrent_suffix_and_installs() {
        let file = Fixture::new();
        let mut d = file.open();
        let mut marker = entry(3, 2);
        marker.data.clear();
        marker.context = [super::super::CHECKPOINT, &1u64.to_be_bytes(), &[42; 32]].concat();
        let entries = [entry(1, 1), entry(2, 2), marker];
        let hs = HardState {
            term: 2,
            vote: 1,
            commit: 3,
        };
        d.flush(&entries, Some(hs.clone()), &entries).unwrap();
        drop(d);
        let d = file.open();
        assert_eq!(
            (
                d.first_index().unwrap(),
                d.term(1).unwrap(),
                d.last_index().unwrap()
            ),
            (2, 1, 3)
        );
        assert!(d.snapshot(1, 9).is_err());
        let s = d.snapshot(1, 2).unwrap();
        let target = Fixture::new();
        let mut peer = target.open();
        peer.persist(
            &[],
            Some(HardState {
                commit: 0,
                ..hs.clone()
            }),
        )
        .unwrap();
        let before = std::fs::read(&target.0).unwrap();
        for vote in [0, 2] {
            assert!(peer
                .install(s.clone(), HardState { vote, ..hs.clone() })
                .is_err());
            assert_eq!(std::fs::read(&target.0).unwrap(), before);
        }
        drop(peer);
        let mut peer = target.open();
        assert_eq!(peer.hard.vote, 1);
        peer.install(s.clone(), hs.clone()).unwrap();
        assert_eq!(peer.term(peer.applied).unwrap(), 1);
        assert!(peer.install(s, hs.clone()).is_err());
        peer.flush(&entries[1..], Some(hs), &entries[1..]).unwrap();
        assert_eq!((peer.floor(), peer.applied), (1, 3));
        assert_eq!(peer.term(peer.applied).unwrap(), 2);
    }
}
