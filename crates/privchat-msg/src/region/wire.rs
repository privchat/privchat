//! Fixed field order inside authenticated msgtrans payloads. No native struct layout.
//! The multi-group byte belongs to the transport. WAL records use a separate codec.
use anyhow::{ensure, Context, Result};
use raft::prelude::*;

const MAGIC: u8 = 0xf7; // Invalid protobuf wire type, reject mixed deployments.
const MAX_ENTRIES: usize = 65536;

// Single-byte common case. Wider integers have an explicit little-endian width.
trait Sink {
    fn byte(&mut self, b: u8);
    fn raw(&mut self, v: &[u8]);
    #[inline]
    fn num(&mut self, n: u64) {
        match n {
            0..=252 => self.byte(n as u8),
            253..=65535 => {
                self.byte(253);
                self.raw(&(n as u16).to_le_bytes())
            }
            65536..=4294967295 => {
                self.byte(254);
                self.raw(&(n as u32).to_le_bytes())
            }
            _ => {
                self.byte(255);
                self.raw(&n.to_le_bytes())
            }
        }
    }
    fn blob(&mut self, v: &[u8]) {
        self.num(v.len() as u64);
        self.raw(v)
    }
}
impl Sink for usize {
    fn byte(&mut self, _: u8) {
        *self += 1
    }
    fn raw(&mut self, v: &[u8]) {
        *self += v.len()
    }
}
impl Sink for Vec<u8> {
    fn byte(&mut self, b: u8) {
        self.push(b)
    }
    fn raw(&mut self, v: &[u8]) {
        self.extend_from_slice(v)
    }
}
#[allow(deprecated)]
fn write(m: &Message, s: &mut impl Sink) {
    s.byte(MAGIC);
    s.byte(m.msg_type as u8);
    let optional = [
        m.log_term,
        m.index,
        m.commit,
        m.commit_term,
        m.request_snapshot,
        m.reject_hint,
        m.deprecated_priority,
        m.priority as u64,
    ];
    let mut flags = (m.reject as u16) << 8
        | ((!m.context.is_empty()) as u16) << 9
        | ((!m.entries.is_empty()) as u16) << 10
        | (m.snapshot.is_some() as u16) << 11;
    for (i, n) in optional.iter().enumerate() {
        flags |= ((*n != 0) as u16) << i;
    }
    s.raw(&flags.to_le_bytes());
    s.num(m.from);
    s.num(m.to);
    s.num(m.term);
    for n in optional {
        if n != 0 {
            s.num(n)
        }
    }
    if !m.context.is_empty() {
        s.blob(&m.context)
    }
    if !m.entries.is_empty() {
        s.num(m.entries.len() as u64);
        for e in &m.entries {
            s.byte(
                e.entry_type as u8 | (e.sync_log as u8) << 7 | ((!e.context.is_empty()) as u8) << 6,
            );
            s.num(e.term);
            s.num(e.index);
            s.blob(&e.data);
            if !e.context.is_empty() {
                s.blob(&e.context)
            }
        }
    }
    if let Some(snap) = &m.snapshot {
        s.blob(&snap.data);
        s.byte(snap.metadata.is_some() as u8);
        if let Some(meta) = &snap.metadata {
            s.num(meta.index);
            s.num(meta.term);
            s.byte(meta.conf_state.is_some() as u8);
            if let Some(c) = &meta.conf_state {
                s.byte(c.auto_leave as u8);
                for ids in [&c.voters, &c.learners, &c.voters_outgoing, &c.learners_next] {
                    s.num(ids.len() as u64);
                    for &id in ids {
                        s.num(id)
                    }
                }
            }
        }
    }
}
pub(super) fn len(m: &Message) -> usize {
    let mut n = 0;
    write(m, &mut n);
    n
}
pub(super) fn encode(m: &Message, out: &mut Vec<u8>) -> Result<()> {
    ensure!(m.entries.len() <= MAX_ENTRIES, "too many Raft entries");
    ensure!(
        MessageType::from_i32(m.msg_type).is_some()
            && m.entries
                .iter()
                .all(|e| EntryType::from_i32(e.entry_type).is_some()),
        "unknown Raft kind"
    );
    write(m, out);
    Ok(())
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (v, tail) = self.0.split_at_checked(n).context("short Raft frame")?;
        self.0 = tail;
        Ok(v)
    }
    fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into()?)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.fixed::<1>()?[0])
    }
    fn boolean(&mut self) -> Result<bool> {
        let b = self.byte()?;
        ensure!(b <= 1, "invalid boolean");
        Ok(b == 1)
    }
    fn num(&mut self) -> Result<u64> {
        Ok(match self.byte()? {
            253 => u16::from_le_bytes(self.fixed()?) as u64,
            254 => u32::from_le_bytes(self.fixed()?) as u64,
            255 => u64::from_le_bytes(self.fixed()?),
            v => v as u64,
        })
    }
    fn blob(&mut self) -> Result<Vec<u8>> {
        let n = self.num()?.try_into()?;
        Ok(self.take(n)?.to_vec())
    }
    fn ids(&mut self) -> Result<Vec<u64>> {
        let n = self.num()?;
        ensure!(
            n <= self.0.len() as u64 && n <= 65536,
            "invalid voter count"
        );
        (0..n).map(|_| self.num()).collect()
    }
    fn snapshot(&mut self) -> Result<Snapshot> {
        let data = self.blob()?;
        let metadata = if self.boolean()? {
            let index = self.num()?;
            let term = self.num()?;
            let conf_state = if self.boolean()? {
                Some(ConfState {
                    auto_leave: self.boolean()?,
                    voters: self.ids()?,
                    learners: self.ids()?,
                    voters_outgoing: self.ids()?,
                    learners_next: self.ids()?,
                })
            } else {
                None
            };
            Some(SnapshotMetadata {
                index,
                term,
                conf_state,
            })
        } else {
            None
        };
        Ok(Snapshot { data, metadata })
    }
}
#[allow(deprecated)]
pub(super) fn decode(data: &[u8]) -> Result<Message> {
    ensure!(data.len() <= super::FRAME_LIMIT, "oversize Raft frame");
    let mut r = Reader(data);
    ensure!(r.byte()? == MAGIC, "wrong Raft format");
    let msg_type = r.byte()? as i32;
    MessageType::from_i32(msg_type).context("unknown message type")?;
    let flags = u16::from_le_bytes(r.fixed()?);
    ensure!(flags < 4096, "unknown Raft flags");
    let mut m = Message {
        msg_type,
        from: r.num()?,
        to: r.num()?,
        term: r.num()?,
        reject: flags & 256 != 0,
        ..Default::default()
    };
    let mut opt = [0; 8];
    for (i, n) in opt.iter_mut().enumerate() {
        if flags & (1 << i) != 0 {
            *n = r.num()?
        }
    }
    [
        m.log_term,
        m.index,
        m.commit,
        m.commit_term,
        m.request_snapshot,
        m.reject_hint,
        m.deprecated_priority,
        _,
    ] = opt;
    m.priority = opt[7] as i64;
    if flags & 512 != 0 {
        m.context = r.blob()?
    }
    if flags & 1024 != 0 {
        let count = usize::try_from(r.num()?)?;
        ensure!(
            count > 0 && count <= MAX_ENTRIES && count <= r.0.len() / 4,
            "invalid entry count"
        );
        m.entries.reserve(count);
        for _ in 0..count {
            let tag = r.byte()?;
            let entry_type = (tag & 63) as i32;
            EntryType::from_i32(entry_type).context("unknown entry type")?;
            m.entries.push(Entry {
                entry_type,
                sync_log: tag & 128 != 0,
                term: r.num()?,
                index: r.num()?,
                data: r.blob()?,
                context: if tag & 64 != 0 { r.blob()? } else { vec![] },
            });
        }
    }
    if flags & 2048 != 0 {
        m.snapshot = Some(r.snapshot()?)
    }
    ensure!(r.0.is_empty(), "trailing Raft data");
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message as _;
    fn append(count: usize, size: usize) -> Message {
        Message {
            msg_type: MessageType::MsgAppend as i32,
            from: 1,
            to: 3,
            term: 7,
            index: 123456,
            log_term: 6,
            commit: 123455,
            entries: (0..count)
                .map(|i| Entry {
                    term: 7,
                    index: 123457 + i as u64,
                    data: vec![42; size],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }
    fn frame(m: &Message) -> Vec<u8> {
        let mut b = Vec::with_capacity(len(m));
        encode(m, &mut b).unwrap();
        debug_assert_eq!(b.len(), len(m));
        b
    }
    #[test]
    #[allow(deprecated)]
    fn roundtrip_and_reject_truncation() {
        let mut m = append(3, 35);
        m.priority = i64::MIN;
        m.deprecated_priority = 65535;
        m.commit_term = 252;
        m.request_snapshot = 253;
        m.reject_hint = u64::MAX;
        m.reject = true;
        m.context = vec![9, 4];
        m.entries[1].sync_log = true;
        m.entries[1].context = vec![4];
        m.entries[2].entry_type = EntryType::EntryConfChangeV2 as i32;
        m.snapshot = Some(Snapshot {
            data: vec![8, 6],
            metadata: Some(SnapshotMetadata {
                term: 8,
                index: u32::MAX as u64,
                conf_state: Some(ConfState {
                    voters: vec![1, 2, 3],
                    learners: vec![4],
                    voters_outgoing: vec![1, 3, 4],
                    learners_next: vec![2],
                    auto_leave: true,
                }),
            }),
        });
        for kind in 0..=255 {
            if MessageType::from_i32(kind).is_some() {
                m.msg_type = kind;
                assert_eq!(decode(&frame(&m)).unwrap(), m)
            }
        }
        let mut b = frame(&m);
        for end in 0..b.len() {
            assert!(decode(&b[..end]).is_err());
        }
        b.push(0);
        assert!(decode(&b).is_err());
        assert!(decode(&m.encode_to_vec()).is_err());
        assert!(
            decode(&[MAGIC, 3, 0, 4, 1, 2, 3, 255, 255, 255, 255, 255, 255, 255, 255, 255])
                .is_err()
        );
        for metadata in [None, Some(SnapshotMetadata::default())] {
            m.snapshot = Some(Snapshot {
                data: vec![],
                metadata,
            });
            assert_eq!(decode(&frame(&m)).unwrap(), m);
        }
    }
    #[test]
    fn heartbeat_bytes() {
        let m = Message {
            msg_type: MessageType::MsgHeartbeat as i32,
            from: 1,
            to: 2,
            term: 3,
            commit: 42,
            ..Default::default()
        };
        let bytes = [MAGIC, 8, 4, 0, 1, 2, 3, 42];
        assert_eq!(frame(&m), bytes);
        assert_eq!(decode(&bytes).unwrap(), m);
    }
    #[test]
    #[ignore = "run with --release --ignored --nocapture"]
    fn wire_comparison() {
        use std::{hint::black_box, time::Instant};
        for (name, m, count) in [
            (
                "heartbeat",
                Message {
                    msg_type: MessageType::MsgHeartbeat as i32,
                    from: 1,
                    to: 2,
                    term: 3,
                    commit: 123456,
                    ..Default::default()
                },
                500000,
            ),
            ("append", append(1, 512), 200000),
            ("batch", append(32, 256), 20000),
            (
                "snapshot",
                Message {
                    msg_type: MessageType::MsgSnapshot as i32,
                    from: 1,
                    to: 2,
                    term: 3,
                    snapshot: Some(Snapshot {
                        data: vec![1; 262144],
                        metadata: None,
                    }),
                    ..Default::default()
                },
                1000,
            ),
        ] {
            for raw in [false, true] {
                let t = Instant::now();
                let mut size = 0;
                for _ in 0..count {
                    let m = black_box(&m);
                    let bytes = if raw { frame(m) } else { m.encode_to_vec() };
                    size = bytes.len();
                    let result = if raw {
                        decode(black_box(&bytes)).unwrap()
                    } else {
                        Message::decode(black_box(bytes.as_slice())).unwrap()
                    };
                    black_box(result);
                }
                println!(
                    "{name} raw={raw} bytes={size} ns={}",
                    t.elapsed().as_nanos() / count
                );
            }
        }
    }
}
