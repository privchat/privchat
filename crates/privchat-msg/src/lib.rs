//! Single-region Raft primitives. Build with --no-default-features to exclude
//! the compatibility binary and its embedded application dependencies.
pub const FRAME_LIMIT: usize = 2 * 1024 * 1024;
pub mod archive;
pub mod config;
pub mod metrics;
#[path = "region/local_file.rs"]
pub mod local_file;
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
        OpenOptions::new().append(true).open(&path)?.write_all(b"PCWAL")?;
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
