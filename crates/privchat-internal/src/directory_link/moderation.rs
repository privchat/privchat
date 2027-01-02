//! Bounded moderation preflight and point reads during projection lag.
use super::*;
use crate::moderation::{Action, Audience, Moderation, Predecessor, Target};
pub const HEADER: &[u8] = b"PC/logic/moderation/1";
/// Front-end admission and Logic share a limit per serving Msg.
pub const FOREGROUND_LIMIT: usize = 16;
pub const MAX_COMMIT: usize = 1024 * 1024;
pub const MAX_CHANGE: usize = 64 * 1024;
// Full-size SDP plus subject, command, device and correlation fields.
pub const MAX_PEER: usize = MAX_CHANGE + 1024;
fn direct_field<'a>(r: &mut Reader<'a>, limit: usize) -> Result<Option<&'a str>> {
    let len = u16::from_be_bytes(r.take(2)?.try_into()?);
    if len == u16::MAX {
        return Ok(None);
    }
    let text = std::str::from_utf8(r.take(len as usize)?)?;
    ensure!(
        !text.contains('\0') && text.chars().count() <= limit,
        "invalid direct source"
    );
    Ok(Some(text))
}
use crate::moderation::{AccountDetailQuery, EntityQuery, SendProof};
use crate::moderation::DetailQuery;
use crate::moderation::{ReadTask, ReadWork};
use crate::timeline::DeliveryCheck;
pub enum Query<'a> {
    LegacyReceipt(i64, &'a str, u64),
    WireReceipt(i64, &'a str, u64),
    SubmitReceipt(i64, &'a str, u64),
    Receipt(i64, &'a str, u64),
    Heads(i64, Vec<i64>),
    PrivacyWrite(i64, u8, u8),
    PlatformSearch(u8),
    PrivacyPlan(i64, u8, u8),
    Privacy(i64),
    Position(i64, i64),
    Notices(&'a [u8]),
    Delivery(DeliveryCheck),
    RecordDelivery(DeliveryCheck, Option<u64>),
    StandaloneNotices(&'a [u8]),
    DispatchComplete(bool, &'a [u8]),
    DispatchMaintenance(bool, u8, u16),
    DispatchClaim(bool, i64, u8, Uuid),
    DispatchRecovery(bool, &'a [u8]),
    Read(ReadWork),
    AccountSearch(i64, &'a str),
    DeviceList(i64),
    AdminDevices(&'a [u8]),
    DeviceSession(i64, Uuid),
    ConfirmSend(SendProof),
    AccountDetail(AccountDetailQuery),
    Entities(EntityQuery),
    Detail(DetailQuery),
    Cursors(i64, i64, Option<i64>, u8),
    ChannelIndex(i64, i64),
    Channel(i64, Option<i64>),
    StandaloneMember(&'a [u8]),
    Catalog(&'a [u8], bool),
    Room(&'a [u8], u8),
    Pin(&'a [u8], bool),
    GroupProfile(&'a [u8], bool),
    UserQr(&'a [u8], bool),
    GroupQr(&'a [u8], bool),
    GroupWrite(&'a [u8]),
    GroupRead([i64; 3]),
    CommitGroup(&'a [u8]),
    CreateGroup(&'a [u8]),
    Preference(i64, i64, u8),
    WritePreference(i64, i64, u8),
    DirectLookup(i64, i64),
    AdminRecipients(i64),
    DirectRead(i64, i64, i64),
    Direct(i64, i64, Option<&'a str>, Option<&'a str>),
    ReadyDirect(i64, i64, Option<&'a str>, Option<&'a str>),
    OpenDirect(i64, i64, Option<&'a str>, Option<&'a str>),
    Device(i64, i64, Uuid),
    Refusal(i64, i64),
    Until(i64, i64),
    Plan(i64, i64, Action),
    Membership(i64, i64, &'a [u8]),
    LoginHistory(&'a [u8]),
    LoginClaim,
    Difference(&'a [u8]),
    Stickers(Option<&'a str>),
    HistoryPage(&'a [u8]),
    HistorySearch(&'a [u8]),
    Presence(&'a [u8], bool),
    ProjectedMessage(&'a [u8]),
    PushDevice(&'a [u8], u8),
    PushRead(&'a [u8]),
    PushPreference(&'a [u8], u8),
    Accounts(&'a [u8]),
    Administer(&'a [u8], bool),
    CreateAccount(&'a [u8], bool),
    VerifyBuiltin(&'a [u8]),
    OwnProfile(&'a [u8], bool),
    BotFollow(&'a [u8], bool),
    Reaction(&'a [u8], u8),
    Revoke(&'a [u8], bool),
    AdminMessages(&'a [u8]),
    MessageStats,
    SystemSender(&'a [u8]),
    RelationshipRead(&'a [u8], bool),
    PairPolicy(i64, i64, bool, Option<i64>),
    DirectPolicy(i64, i64, bool, i64),
    Refresh(&'a [u8], u8),
    DeviceCommand(&'a [u8], bool),
    CallBinding(&'a [u8], bool),
    CallDelivery(bool, u8),
    MessageCommit(&'a [u8]),
    GroupJoin([i64; 3], bool),
    CallEffect(&'a [u8], bool),
    CallRtc(&'a [u8], bool),
    CallPeer(&'a [u8], bool),
    CallMutation(&'a [u8], bool),
    CallInvite(&'a [u8], bool),
    DispatchBacklog(bool),
    WriterReady(bool),
    AdvanceRead([i64; 4]),
    ExpireClientKeys(bool),
    CallSweep(bool),
    CallRead(bool, i64, Option<i64>),
    Relationship(&'a [u8], bool),
    LoginWrite(&'a [u8]),
    LoginPlan(&'a [u8]),
    ApprovalWrite(&'a [u8]),
    Approval(&'a [u8]),
    Claim(i64, &'a str, u64, bool),
}
impl<'a> Query<'a> {
    pub fn encode(&self, t: Token) -> Result<Bytes> {
        let mut b = BytesMut::with_capacity(160);
        put_token(&mut b, t);
        match *self {
            Self::LegacyReceipt(sender, device, local)
            | Self::SubmitReceipt(sender, device, local)
            | Self::Receipt(sender, device, local)
            | Self::WireReceipt(sender, device, local) => {
                b.put_u8(match self {
                    Self::LegacyReceipt(..) => 83,
                    Self::SubmitReceipt(..) => 82,
                    Self::Receipt(..) => 24,
                    _ => 25,
                });
                b.put_i64(sender);
                b.put_u64(local);
                b.put_slice(device.as_bytes());
            }
            Self::Heads(user, ref ids) => {
                validate_heads(user, ids)?;
                b.put_u8(23);
                b.put_i64(user);
                for &id in ids {
                    b.put_i64(id);
                }
            }
            Self::PlatformSearch(op) => {
                ensure!(op <= 2, "invalid search policy operation");
                b.put_u8(126);
                b.put_u8(op);
            }
            Self::PrivacyPlan(user, mask, values) | Self::PrivacyWrite(user, mask, values) => {
                b.put_u8(if matches!(self, Self::PrivacyWrite(..)) {125} else {22});
                b.put_i64(user);
                b.put_u8(mask);
                b.put_u8(values);
            }
            Self::Privacy(user) => {
                b.put_u8(21);
                b.put_i64(user);
            }
            Self::Position(channel, version) => {
                b.put_u8(20);
                b.put_i64(channel);
                b.put_i64(version);
            }
            Self::DispatchRecovery(regional, data) => {
                b.put_u8(if regional { 93 } else { 92 });
                b.extend_from_slice(data);
            }
            Self::DispatchClaim(regional, event, limit, id) => {
                b.put_u8(if regional { 91 } else { 90 });
                b.put_i64(event);
                b.put_u8(limit);
                b.extend_from_slice(id.as_bytes());
            }
            Self::DispatchMaintenance(regional, op, limit) => {
                b.put_u8(if regional { 89 } else { 88 });
                b.put_u8(op);
                b.put_u16(limit);
            }
            Self::DispatchComplete(regional, data) => {
                b.put_u8(if regional { 87 } else { 86 });
                b.extend_from_slice(data);
            }
            Self::Notices(data) | Self::StandaloneNotices(data) => {
                b.put_u8(if matches!(self, Self::Notices(_)) { 19 } else { 85 });
                b.extend_from_slice(data);
            }
            Self::Delivery(q) | Self::RecordDelivery(q, _) => {
                let write = matches!(self, Self::RecordDelivery(..));
                ensure!(!write || q.expected.is_none(), "write cannot confirm a Raft winner");
                b.put_u8(if write { 84 } else if q.expected.is_some() { 18 } else { 17 });
                b.put_i64(q.message);
                b.put_i64(q.peer);
                b.put_u64(q.session);
                b.put_i64(q.at);
                if let Self::RecordDelivery(_, channel) = self {
                    ensure!(channel.is_none_or(|n| n > 0 && n <= i64::MAX as u64), "invalid delivery channel");
                    b.put_u64(channel.unwrap_or_default());
                }
                if let Some((channel, sender)) = q.expected {
                    b.put_i64(channel);
                    b.put_i64(sender);
                }
            }
            Self::Read(q) => {
                b.put_u8(match q.task {
                    ReadTask::Preview { .. } => 15,
                    ReadTask::Notify { .. } => 16,
                    ReadTask::Badge => 108,
                });
                b.put_i64(q.reader);
                b.put_i64(q.channel);
                match q.task {
                    ReadTask::Badge => {}
                    ReadTask::Preview {
                        requested,
                        accepted,
                    } => {
                        b.put_i64(requested);
                        b.put_i64(accepted);
                    }
                    ReadTask::Notify {
                        previous,
                        pts,
                        after,
                    } => {
                        b.put_i64(previous);
                        b.put_i64(pts);
                        b.put_i64(after);
                    }
                }
            }
            Self::Detail(q) => {
                b.put_u8(14);
                for v in [q.user, q.channel, q.message, q.days, q.after] {
                    b.put_i64(v);
                }
                b.put_u8(q.limit);
            }
            Self::RelationshipRead(data, regional) => {
                b.put_u8(42);
                b.put_u8(regional as u8);
                b.put_slice(data);
            }
            Self::DirectPolicy(a, peer, regional, id) => {
                b.put_u8(41);
                b.put_i64(a);
                b.put_i64(peer);
                // Bits 1 and 2 request the channel binding and privacy decision.
                b.put_u8(regional as u8 | 6);
                b.put_i64(id);
            }
            Self::PairPolicy(a, peer, regional, channel) => {
                b.put_u8(41);
                b.put_i64(a);
                b.put_i64(peer);
                b.put_u8(regional as u8 | ((channel.is_some() as u8) << 1));
                if let Some(id) = channel { b.put_i64(id); }
            }
            Self::Difference(data) => {
                ensure!((1..=3*MAX_COMMIT).contains(&data.len()), "invalid difference size");
                b.put_u8(75);
                b.put_slice(data);
            }
            Self::Stickers(key) => {
                b.put_u8(81);
                sticker_key(&mut b, key)?;
            }
            Self::HistoryPage(data) => {
                ensure!(data.len() == 27, "invalid history page size");
                b.put_u8(74);
                b.put_slice(data);
            }
            Self::HistorySearch(data) => {
                ensure!((1..=512).contains(&data.len()), "invalid history search size");
                b.put_u8(73);
                b.put_slice(data);
            }
            Self::ProjectedMessage(data) => {
                ensure!((12..=65536).contains(&data.len()), "invalid message lookup");
                b.put_u8(146);
                b.put_slice(data);
            }
            Self::PushDevice(data, kind) => {
                ensure!((142..=145).contains(&kind) && (36..=65536).contains(&data.len()), "invalid push device request");
                b.put_u8(kind);
                b.put_slice(data);
            }
            Self::PushRead(data) => {
                ensure!(matches!(data.len(), 8 | 16), "invalid push read");
                b.put_u8(if data.len() == 16 { 140 } else { 141 });
                b.put_slice(data);
            }
            Self::PushPreference(data, kind) => {
                ensure!((137..=139).contains(&kind) && data.len() == 9, "invalid preference request");
                b.put_u8(kind);
                b.put_slice(data);
            }
            Self::Accounts(data) => {
                ensure!((4..=65536).contains(&data.len()), "invalid account query length");
                b.put_u8(136);
                b.put_slice(data);
            }
            Self::Administer(data, plan) => {
                ensure!((12..=131072).contains(&data.len()), "invalid admin length");
                b.put_u8(if plan {135} else {134});
                b.put_slice(data);
            }
            Self::CreateAccount(data, plan) => {
                ensure!((17..=131072).contains(&data.len()), "invalid creation length");
                b.put_u8(if plan {133} else {132});
                b.put_slice(data);
            }
            Self::VerifyBuiltin(data) => {
                ensure!((21..=65536).contains(&data.len()), "invalid credential size");
                b.put_u8(131);
                b.put_slice(data);
            }
            Self::OwnProfile(data, plan) => {
                ensure!((10..=65536).contains(&data.len()), "invalid profile size");
                b.put_u8(if plan {130} else {129});
                b.put_slice(data);
            }
            Self::BotFollow(data, plan) => {
                ensure!(data.len()==17 && data[16]<=1, "invalid bot request");
                b.put_u8(if plan {128} else {127});
                b.put_slice(data);
            }
            Self::Reaction(data, method) => {
                ensure!((122..=124).contains(&method) && (28..=64).contains(&data.len()), "invalid reaction request");
                b.put_u8(method);
                b.put_slice(data);
            }
            Self::Revoke(data, plan) => {
                ensure!(data.len()==41, "invalid revoke command");
                b.put_u8(if plan {121} else {120});
                b.put_slice(data);
            }
            Self::AdminMessages(data) => {
                ensure!((1..=8192).contains(&data.len()), "invalid admin message request");
                b.put_u8(119);
                b.put_slice(data);
            }
            Self::MessageStats => { b.put_u8(70); }
            Self::GroupJoin(ids, plan) => {
                b.put_u8(if plan { 69 } else { 68 });
                for id in ids {
                    ensure!(id > 0, "invalid join ID");
                    b.put_i64(id);
                }
            }
            Self::MessageCommit(data) => {
                ensure!((1..=MAX_COMMIT).contains(&data.len()), "invalid message commit");
                b.put_u8(67);
                b.put_slice(data);
            }
            Self::CallEffect(data, regional) => {
                ensure!((1..=256).contains(&data.len()), "invalid call effect");
                b.put_u8(if regional { 65 } else { 66 });
                b.put_slice(data);
            }
            Self::CallRtc(data, regional) => {
                ensure!((1..=MAX_CHANGE).contains(&data.len()), "invalid call rtc");
                b.put_u8(if regional { 63 } else { 64 });
                b.put_slice(data);
            }
            Self::CallPeer(data, regional) => {
                ensure!((1..=MAX_PEER).contains(&data.len()), "invalid call peer");
                b.put_u8(if regional { 61 } else { 62 });
                b.put_slice(data);
            }
            Self::CallMutation(data, regional) => {
                ensure!((1..=MAX_CHANGE).contains(&data.len()), "invalid call mutation");
                b.put_u8(if regional { 59 } else { 60 });
                b.put_slice(data);
            }
            Self::CallInvite(data, regional) => {
                ensure!((1..=MAX_CHANGE).contains(&data.len()), "invalid call invite");
                b.put_u8(if regional { 57 } else { 58 });
                b.put_slice(data);
            }
            Self::CallRead(regional, actor, call) => {
                ensure!(actor > 0 && call.is_none_or(|id| id > 0), "invalid call subject");
                b.put_u8(if regional { 55 } else { 56 });
                b.put_i64(actor);
                b.put_i64(call.unwrap_or(0));
            }
            Self::DispatchBacklog(regional) => b.put_u8(if regional { 97 } else { 96 }),
            Self::WriterReady(regional) => b.put_u8(if regional { 95 } else { 94 }),
            Self::AdvanceRead(ids) => {
                b.put_u8(147);
                for id in ids { b.put_i64(id); }
            }
            Self::ExpireClientKeys(regional) => b.put_u8(if regional { 72 } else { 71 }),
            Self::CallSweep(regional) => b.put_u8(if regional { 53 } else { 54 }),
            Self::CallDelivery(regional, attempts) => {
                ensure!(attempts <= 8, "invalid call delivery limit");
                b.put_u8(if regional { 51 } else { 52 });
                b.put_u8(attempts);
            }
            Self::CallBinding(data, regional) => {
                ensure!((1..=4096).contains(&data.len()), "invalid call binding");
                b.put_u8(if regional { 49 } else { 50 });
                b.put_slice(data);
            }
            Self::Refresh(data, method) => {
                ensure!((98..=100).contains(&method) && (1..=16384).contains(&data.len()), "invalid refresh request");
                b.put_u8(method);
                b.put_slice(data);
            }
            Self::DeviceCommand(data, plan) => {
                ensure!((1..=MAX_CHANGE).contains(&data.len()), "invalid device command");
                b.put_u8(if plan { 47 } else { 48 });
                b.put_slice(data);
            }
            Self::Relationship(data, plan) => {
                ensure!((1..=MAX_CHANGE).contains(&data.len()), "invalid relationship command");
                b.put_u8(if plan { 39 } else { 40 });
                b.put_slice(data);
            }
            Self::AccountSearch(viewer, query) => {
                b.put_u8(38);
                b.put_i64(viewer);
                b.put_slice(query.as_bytes());
            }
            Self::ConfirmSend(proof) => {
                b.put_u8(44);
                b.put_slice(&proof.frame());
            }
            Self::DeviceSession(user, device) => {
                b.put_u8(45);
                b.put_i64(user);
                b.extend_from_slice(device.as_bytes());
            }
            Self::AdminDevices(data) => {
                ensure!(matches!(data.len(), 12 | 20), "invalid device admin frame");
                b.put_u8(46);
                b.put_slice(data);
            }
            Self::DeviceList(user) => {
                b.put_u8(43);
                b.put_i64(user);
            }
            Self::AccountDetail(q) => {
                q.check()?;
                b.put_u8(37);
                b.put_i64(q.viewer);
                b.put_i64(q.target);
                b.put_i64(q.origin);
                b.put_u8(q.mode);
            }
            Self::Entities(q) => {
                b.put_u8(34);
                b.put_i64(q.user);
                b.put_i64(q.since);
                b.put_i64(q.scope);
                b.put_u8(q.kind);
                b.put_u8(q.limit);
            }
            Self::Cursors(user, since, scope, limit) => {
                ensure!(scope.is_none_or(|v| v > 0), "invalid cursor scope");
                b.put_u8(13);
                b.put_i64(user);
                b.put_i64(since);
                b.put_i64(scope.unwrap_or_default());
                b.put_u8(limit);
            }
            Self::ChannelIndex(user, after) => {
                b.put_u8(12);
                b.put_i64(user);
                b.put_i64(after);
            }
            Self::StandaloneMember(data) => {
                ensure!(matches!((data.first().copied(), data.len()), (Some(1..=9),25) | (Some(10|11),33)), "invalid membership request");
                b.put_u8(117);
                b.put_slice(data);
            }
            Self::Catalog(data, regional) => {
                ensure!((12..=64).contains(&data.len()), "invalid catalog request");
                b.put_u8(115 + regional as u8);
                b.put_slice(data);
            }
            Self::Room(data, method) => {
                ensure!((111..=114).contains(&method) && (1..=262144).contains(&data.len()), "invalid Room request");
                b.put_u8(method);
                b.put_slice(data);
            }
            Self::Pin(data, regional) => {
                ensure!(data.len() == 33, "invalid pin request");
                b.put_u8(if regional { 110 } else { 109 });
                b.put_slice(data);
            }
            Self::GroupProfile(data, write) => {
                ensure!((1..=16384).contains(&data.len()), "invalid group profile frame");
                b.put_u8(if write { 106 } else { 105 });
                b.put_slice(data);
            }
            Self::UserQr(data, write) => {
                ensure!((1..=16384).contains(&data.len()), "invalid user QR frame");
                b.put_u8(if write { 104 } else { 103 });
                b.put_slice(data);
            }
            Self::GroupQr(data, write) => {
                ensure!((1..=16384).contains(&data.len()), "invalid group QR frame");
                b.put_u8(if write { 102 } else { 101 });
                b.put_slice(data);
            }
            Self::GroupWrite(data) => {
                ensure!((1..=65536).contains(&data.len()), "invalid settings patch");
                b.put_u8(80);
                b.put_slice(data);
            }
            Self::GroupRead(ids) => {
                b.put_u8(79);
                for id in ids {
                    b.put_i64(id);
                }
            }
            Self::Channel(channel, sender) => {
                ensure!(sender.is_none_or(|v| v > 0), "invalid channel sender");
                b.put_u8(11);
                b.put_i64(channel);
                b.put_i64(sender.unwrap_or_default());
            }
            Self::CreateGroup(data) | Self::CommitGroup(data) => {
                ensure!(
                    (2..=MAX_CHANGE).contains(&data.len()) && data[0] == 1,
                    "invalid group plan request"
                );
                b.put_u8(if matches!(self,Self::CommitGroup(_)) {118} else {10});
                b.put_slice(data);
            }
            Self::AdminRecipients(id) => {
                b.put_u8(32);
                b.put_i64(id);
            }
            Self::Preference(channel, user, op) | Self::WritePreference(channel, user, op) => {
                b.put_u8(if matches!(self, Self::WritePreference(..)) { 35 } else { 33 });
                b.put_i64(channel);
                b.put_i64(user);
                b.put_u8(op);
            }
            Self::DirectLookup(left, right) => {
                b.put_u8(30);
                b.put_i64(left);
                b.put_i64(right);
            }
            Self::DirectRead(left, right, id) => {
                b.put_u8(9);
                b.put_i64(left);
                b.put_i64(right);
                b.put_i64(id);
            }
            Self::Direct(left, right, source, id)
            | Self::ReadyDirect(left, right, source, id)
            | Self::OpenDirect(left, right, source, id) => {
                b.put_u8(match self {
                    Self::OpenDirect(..) => 36,
                    Self::ReadyDirect(..) => 78,
                    _ => 8,
                });
                b.put_i64(left);
                b.put_i64(right);
                for field in [source, id] {
                    if let Some(s) = field {
                        ensure!(s.len() <= 1024, "oversized direct source");
                        b.put_u16(s.len() as u16);
                        b.put_slice(s.as_bytes());
                    } else {
                        b.put_u16(u16::MAX);
                    }
                }
            }
            Self::Device(sender, version, device) => {
                b.put_u8(7);
                b.put_i64(sender);
                b.put_i64(version);
                b.extend_from_slice(device.as_bytes());
            }
            Self::Presence(data, regional) => {
                ensure!((4..=MAX_CHANGE).contains(&data.len()), "invalid presence request");
                b.put_u8(if regional { 77 } else { 76 });
                b.extend_from_slice(data);
            }
            Self::LoginHistory(data) => {
                ensure!((1..=1024).contains(&data.len()), "invalid audit lookup");
                b.put_u8(27);
                b.extend_from_slice(data);
            }
            Self::SystemSender(data) => {
                ensure!((2..=19).contains(&data.len()), "invalid sender request");
                b.put_u8(31);
                b.extend_from_slice(data);
            }
            Self::LoginClaim => b.put_u8(29),
            Self::LoginWrite(data) => {
                ensure!((1..=MAX_CHANGE).contains(&data.len()), "invalid login write");
                b.put_u8(28);
                b.extend_from_slice(data);
            }
            Self::LoginPlan(data) => {
                ensure!((1..=MAX_CHANGE).contains(&data.len()), "invalid login plan");
                b.put_u8(26);
                b.extend_from_slice(data);
            }
            Self::ApprovalWrite(data) => {
                ensure!(
                    (1..=MAX_CHANGE).contains(&data.len()),
                    "invalid approval write"
                );
                b.put_u8(107);
                b.extend_from_slice(data);
            }
            Self::Approval(data) => {
                ensure!(
                    (1..=MAX_CHANGE).contains(&data.len()),
                    "invalid approval query"
                );
                b.put_u8(5);
                b.extend_from_slice(data);
            }
            Self::Membership(channel, user, change) => {
                ensure!(
                    (1..=MAX_CHANGE).contains(&change.len()),
                    "invalid change length"
                );
                b.put_u8(4);
                b.put_i64(channel);
                b.put_i64(user);
                b.extend_from_slice(change);
            }
            Self::Plan(channel, user, action) => {
                b.put_u8(3);
                b.put_i64(channel);
                b.put_i64(user);
                match action {
                    Action::Join { role, inviter }
                    | Action::Role {
                        role,
                        operator: inviter,
                    } => {
                        ensure!(inviter.is_none_or(|id| id > 0), "invalid membership actor");
                        b.put_u8(if matches!(action, Action::Join { .. }) {
                            4
                        } else {
                            6
                        });
                        b.put_i16(role);
                        b.put_i64(inviter.unwrap_or(0));
                    }
                    Action::Leave => b.put_u8(5),
                    Action::Transfer { previous } => {
                        b.put_u8(7);
                        b.put_i64(previous);
                    }
                    Action::Member { operator, until } => {
                        ensure!(until != Some(0), "zero deadline");
                        b.put_u8(1);
                        b.put_i64(operator);
                        b.put_i64(until.unwrap_or(0));
                    }
                    Action::Expire(expected) => {
                        b.put_u8(2);
                        b.put_i64(expected);
                    }
                    Action::Group(enabled) => {
                        b.put_u8(3);
                        b.put_u8(enabled as u8);
                    }
                }
            }
            Self::Until(channel, sender) | Self::Refusal(channel, sender) => {
                b.put_u8(if matches!(self, Self::Until(..)) {
                    1
                } else {
                    6
                });
                b.put_i64(channel);
                b.put_i64(sender);
            }
            Self::Claim(sender, device, id, legacy) => {
                ensure!(device.len() <= 86, "oversized device");
                b.put_u8(2);
                b.put_i64(sender);
                b.put_u64(id);
                b.put_u8(legacy as u8);
                b.put_slice(device.as_bytes());
            }
        }
        let data = b.freeze();
        Query::decode(&data)?;
        Ok(data)
    }
    pub fn decode(data: &'a [u8]) -> Result<(Token, Self)> {
        let mut r = Reader(data);
        let token = r.token()?;
        let kind = r.byte()?;
        if kind == 147 {
            let ids = [r.number()?, r.number()?, r.number()?, r.number()?];
            let [reader, channel, requested, accepted] = ids;
            ensure!(r.0.is_empty() && reader > 0 && channel > 0 && requested > 0
                && (0..=requested).contains(&accepted), "invalid read advance");
            return Ok((token, Self::AdvanceRead(ids)));
        }
        if kind == 146 {
            ensure!((12..=65536).contains(&r.0.len()), "invalid message lookup length");
            return Ok((token, Self::ProjectedMessage(r.0)));
        }
        if (142..=145).contains(&kind) {
            ensure!((36..=65536).contains(&r.0.len()), "invalid push device length");
            return Ok((token, Self::PushDevice(r.0, kind)));
        }
        if matches!(kind, 140 | 141) {
            ensure!(r.0.len() == if kind == 140 { 16 } else { 8 }, "invalid push read length");
            return Ok((token, Self::PushRead(r.0)));
        }
        if (137..=139).contains(&kind) {
            ensure!(r.0.len() == 9, "invalid preference length");
            return Ok((token, Self::PushPreference(r.0, kind)));
        }
        if kind == 136 {
            ensure!((4..=65536).contains(&r.0.len()), "invalid account query length");
            return Ok((token, Self::Accounts(r.0)));
        }
        if matches!(kind, 134|135) {
            ensure!((12..=131072).contains(&r.0.len()), "invalid admin length");
            return Ok((token, Self::Administer(r.0, kind==135)));
        }
        if matches!(kind, 132|133) {
            ensure!((17..=131072).contains(&r.0.len()), "invalid creation length");
            return Ok((token, Self::CreateAccount(r.0, kind==133)));
        }
        if kind == 131 {
            ensure!((21..=65536).contains(&r.0.len()), "invalid credential size");
            return Ok((token, Self::VerifyBuiltin(r.0)));
        }
        if matches!(kind,129|130) {
            ensure!((10..=65536).contains(&r.0.len()), "invalid profile size");
            return Ok((token, Self::OwnProfile(r.0,kind==130)));
        }
        if matches!(kind,127|128) {
            ensure!(r.0.len()==17 && r.0[16]<=1, "invalid bot request");
            return Ok((token, Self::BotFollow(r.0,kind==128)));
        }
        if kind == 126 {
            let op = r.byte()?;
            ensure!(op <= 2 && r.0.is_empty(), "invalid search policy");
            return Ok((token, Self::PlatformSearch(op)));
        }
        if matches!(kind, 76 | 77) {
            ensure!((4..=MAX_CHANGE).contains(&r.0.len()), "invalid presence size");
            return Ok((token, Self::Presence(r.0, kind == 77)));
        }
        if kind == 42 {
            let mode = r.byte()?;
            ensure!(mode <= 1 && matches!(r.0.len(), 20 | 28), "invalid relationship read");
            return Ok((token, Self::RelationshipRead(r.0, mode == 1)));
        }
        if matches!(kind, 96 | 97) {
            ensure!(r.0.is_empty(), "unexpected backlog parameters");
            return Ok((token, Self::DispatchBacklog(kind == 97)));
        }
        if matches!(kind, 94 | 95) {
            ensure!(r.0.is_empty(), "unexpected writer probe parameters");
            return Ok((token, Self::WriterReady(kind == 95)));
        }
        if matches!(kind, 71 | 72) {
            ensure!(r.0.is_empty(), "unexpected retention parameters");
            return Ok((token, Self::ExpireClientKeys(kind == 72)));
        }
        if kind == 75 {
            ensure!((1..=3*MAX_COMMIT).contains(&r.0.len()), "invalid difference size");
            return Ok((token, Self::Difference(r.0)));
        }
        if kind == 74 {
            ensure!(r.0.len() == 27, "invalid history page size");
            return Ok((token, Self::HistoryPage(r.0)));
        }
        if kind == 73 {
            ensure!((1..=512).contains(&r.0.len()), "invalid history search size");
            return Ok((token, Self::HistorySearch(r.0)));
        }
        if (122..=124).contains(&kind) {
            ensure!((28..=64).contains(&r.0.len()), "invalid reaction request");
            return Ok((token, Self::Reaction(r.0,kind)));
        }
        if matches!(kind,120|121) {
            ensure!(r.0.len()==41,"invalid revoke command");
            return Ok((token, Self::Revoke(r.0,kind==121)));
        }
        if kind == 119 {
            ensure!((1..=8192).contains(&r.0.len()), "invalid admin message request");
            return Ok((token, Self::AdminMessages(r.0)));
        }
        if kind == 70 {
            ensure!(r.0.is_empty(), "unexpected message stats parameters");
            return Ok((token, Self::MessageStats));
        }
        if matches!(kind, 68 | 69) {
            let ids = [r.number()?, r.number()?, r.number()?];
            ensure!(r.0.is_empty() && ids.iter().all(|id| *id > 0), "invalid join request");
            return Ok((token, Self::GroupJoin(ids, kind == 69)));
        }
        if kind == 67 {
            ensure!((1..=MAX_COMMIT).contains(&r.0.len()), "invalid message commit");
            return Ok((token, Self::MessageCommit(r.0)));
        }
        if matches!(kind, 65 | 66) {
            ensure!((1..=256).contains(&r.0.len()), "invalid call effect");
            return Ok((token, Self::CallEffect(r.0, kind == 65)));
        }
        if matches!(kind, 63 | 64) {
            ensure!((1..=MAX_CHANGE).contains(&r.0.len()), "invalid call rtc");
            return Ok((token, Self::CallRtc(r.0, kind == 63)));
        }
        if matches!(kind, 61 | 62) {
            ensure!((1..=MAX_PEER).contains(&r.0.len()), "invalid call peer");
            return Ok((token, Self::CallPeer(r.0, kind == 61)));
        }
        if matches!(kind, 59 | 60) {
            ensure!((1..=MAX_CHANGE).contains(&r.0.len()), "invalid call mutation");
            return Ok((token, Self::CallMutation(r.0, kind == 59)));
        }
        if matches!(kind, 57 | 58) {
            ensure!((1..=MAX_CHANGE).contains(&r.0.len()), "invalid call invite");
            return Ok((token, Self::CallInvite(r.0, kind == 57)));
        }
        if matches!(kind, 55 | 56) {
            let actor = r.number()?;
            let call = r.number()?;
            ensure!(actor > 0 && call >= 0 && r.0.is_empty(), "invalid call read");
            return Ok((token, Self::CallRead(kind == 55, actor, (call != 0).then_some(call))));
        }
        if matches!(kind, 53 | 54) {
            ensure!(r.0.is_empty(), "invalid call sweep request");
            return Ok((token, Self::CallSweep(kind == 53)));
        }
        if matches!(kind, 51 | 52) {
            let attempts = r.byte()?;
            ensure!(r.0.is_empty() && attempts <= 8, "invalid call delivery request");
            return Ok((token, Self::CallDelivery(kind == 51, attempts)));
        }
        if matches!(kind, 49 | 50) {
            ensure!((1..=4096).contains(&r.0.len()), "invalid call binding");
            return Ok((token, Self::CallBinding(r.0, kind == 49)));
        }
        if kind == 117 {
            ensure!(matches!((r.0.first().copied(), r.0.len()), (Some(1..=9),25) | (Some(10|11),33)), "invalid membership request");
            return Ok((token, Self::StandaloneMember(r.0)));
        }
        if matches!(kind, 115 | 116) {
            ensure!((12..=64).contains(&r.0.len()), "invalid catalog request");
            return Ok((token, Self::Catalog(r.0, kind == 116)));
        }
        if (111..=114).contains(&kind) {
            ensure!((1..=262144).contains(&r.0.len()), "invalid Room request");
            return Ok((token, Self::Room(r.0, kind)));
        }
        if matches!(kind, 109 | 110) {
            ensure!(r.0.len() == 33, "invalid pin request");
            return Ok((token, Self::Pin(r.0, kind == 110)));
        }
        if matches!(kind, 105 | 106) {
            ensure!((1..=16384).contains(&r.0.len()), "invalid group profile frame");
            return Ok((token, Self::GroupProfile(r.0, kind == 106)));
        }
        if matches!(kind, 103 | 104) {
            ensure!((1..=16384).contains(&r.0.len()), "invalid user QR frame");
            return Ok((token, Self::UserQr(r.0, kind == 104)));
        }
        if matches!(kind, 101 | 102) {
            ensure!((1..=16384).contains(&r.0.len()), "invalid group QR frame");
            return Ok((token, Self::GroupQr(r.0, kind == 102)));
        }
        if (98..=100).contains(&kind) {
            ensure!((1..=16384).contains(&r.0.len()), "invalid refresh request");
            return Ok((token, Self::Refresh(r.0, kind)));
        }
        if matches!(kind, 47 | 48) {
            ensure!((1..=MAX_CHANGE).contains(&r.0.len()), "invalid device command");
            return Ok((token, Self::DeviceCommand(r.0, kind == 47)));
        }
        if matches!(kind, 39 | 40) {
            ensure!((1..=MAX_CHANGE).contains(&r.0.len()), "invalid relationship command");
            return Ok((token, Self::Relationship(r.0, kind == 39)));
        }
        if matches!(kind, 92 | 93) {
            ensure!(matches!((r.0.first(), r.0.len()), (Some(1), 56) | (Some(2), 37)), "invalid recovery request");
            return Ok((token, Self::DispatchRecovery(kind == 93, r.0)));
        }
        if matches!(kind, 90 | 91) {
            let event = r.number()?;
            let limit = r.byte()?;
            let id = r.id()?;
            ensure!(event >= 0 && (1..=100).contains(&limit) && r.0.is_empty(), "invalid dispatch claim");
            return Ok((token, Self::DispatchClaim(kind == 91, event, limit, id)));
        }
        if matches!(kind, 88 | 89) {
            ensure!(r.0.len() == 3, "invalid maintenance frame");
            let op = r.0[0];
            let limit = u16::from_be_bytes([r.0[1], r.0[2]]);
            ensure!((1..=3).contains(&op) && (1..=1000).contains(&limit), "invalid maintenance request");
            return Ok((token, Self::DispatchMaintenance(kind == 89, op, limit)));
        }
        if matches!(kind, 86 | 87) {
            ensure!((63..=108000).contains(&r.0.len()), "invalid dispatch batch");
            return Ok((token, Self::DispatchComplete(kind == 87, r.0)));
        }
        if matches!(kind, 19 | 85) {
            ensure!(
                (4..=300).contains(&r.0.len()),
                "invalid notification request"
            );
            return Ok((token, if kind == 19 { Self::Notices(r.0) } else { Self::StandaloneNotices(r.0) }));
        }
        if matches!(kind, 10 | 118) {
            ensure!(
                (2..=MAX_CHANGE).contains(&r.0.len()) && r.0[0] == 1,
                "invalid group plan request"
            );
            return Ok((token, if kind==118 {Self::CommitGroup(r.0)} else {Self::CreateGroup(r.0)}));
        }
        if kind == 31 {
            ensure!((2..=19).contains(&r.0.len()), "invalid sender request");
            return Ok((token, Self::SystemSender(r.0)));
        }
        if kind == 29 {
            ensure!(r.0.is_empty(), "invalid login claim");
            return Ok((token, Self::LoginClaim));
        }
        if kind == 28 {
            ensure!((1..=MAX_CHANGE).contains(&r.0.len()), "invalid login write");
            return Ok((token, Self::LoginWrite(r.0)));
        }
        if kind == 27 {
            ensure!((1..=1024).contains(&r.0.len()), "invalid audit lookup");
            return Ok((token, Self::LoginHistory(r.0)));
        }
        if kind == 26 {
            ensure!((1..=MAX_CHANGE).contains(&r.0.len()), "invalid login plan");
            return Ok((token, Self::LoginPlan(r.0)));
        }
        if kind == 107 {
            ensure!(
                (1..=MAX_CHANGE).contains(&r.0.len()),
                "invalid approval write"
            );
            return Ok((token, Self::ApprovalWrite(r.0)));
        }
        if kind == 5 {
            ensure!(
                (1..=MAX_CHANGE).contains(&r.0.len()),
                "invalid approval query"
            );
            return Ok((token, Self::Approval(r.0)));
        }
        if kind == 46 {
            ensure!(matches!(r.0.len(), 12 | 20), "invalid device admin frame");
            return Ok((token, Self::AdminDevices(r.0)));
        }
        if kind == 81 {
            use crate::gate_routes::methods::*;
            let id = u16::from_be_bytes(r.take(2)?.try_into()?);
            let len = r.byte()? as usize;
            ensure!(r.0.len() == len && len <= 128, "invalid sticker key");
            let key = if id == STICKER_PACKAGE_LIST.id() && len == 0 {
                None
            } else {
                ensure!(id == STICKER_PACKAGE_DETAIL.id() && len > 0, "invalid sticker method");
                Some(std::str::from_utf8(r.0)?)
            };
            return Ok((token, Self::Stickers(key)));
        }
        if kind == 80 {
            ensure!((1..=65536).contains(&r.0.len()), "invalid settings patch");
            return Ok((token, Self::GroupWrite(r.0)));
        }
        let a = r.number()?;
        if kind == 79 {
            let viewer = r.number()?;
            let target = r.number()?;
            ensure!(a > 0 && viewer >= 0 && target >= 0 && (viewer > 0 || target == 0)
                && r.0.is_empty(), "invalid group read");
            return Ok((token, Self::GroupRead([a, viewer, target])));
        }
        if kind == 45 {
            ensure!(a > 0 && r.0.len() == 16, "invalid session query");
            return Ok((token, Self::DeviceSession(a, r.id()?)));
        }
        if kind == 43 {
            ensure!(a > 0 && r.0.is_empty(), "invalid device owner");
            return Ok((token, Self::DeviceList(a)));
        }
        if kind == 41 {
            let b = r.number()?;
            let mode = r.byte()?;
            if matches!(mode, 6 | 7) {
                let id = r.number()?;
                ensure!(a > 0 && b > 0 && a != b && id > 0 && r.0.is_empty(), "invalid direct policy request");
                return Ok((token, Self::DirectPolicy(a, b, mode == 7, id)));
            }
            let channel = if mode & 2 != 0 { Some(r.number()?) } else { None };
            ensure!(a > 0 && b > 0 && mode <= 3 && channel.is_none_or(|id| id > 0)
                && r.0.is_empty(), "invalid pair policy request");
            return Ok((token, Self::PairPolicy(a, b, mode & 1 != 0, channel)));
        }
        if kind == 38 {
            ensure!(a > 0 && (1..=1024).contains(&r.0.len()) && !r.0.contains(&0), "invalid account search");
            let query = std::str::from_utf8(r.0)?;
            ensure!(query.trim() == query, "untrimmed account search");
            return Ok((token, Self::AccountSearch(a, query)));
        }
        if kind == 23 {
            ensure!(
                r.0.len() <= MAX_HEADS * 8 && r.0.len() % 8 == 0,
                "invalid heads length"
            );
            let mut ids = Vec::with_capacity(r.0.len() / 8);
            while !r.0.is_empty() {
                ids.push(r.number()?);
            }
            validate_heads(a, &ids)?;
            return Ok((token, Self::Heads(a, ids)));
        }
        if kind == 22 || kind == 125 {
            let mask = r.byte()?;
            let values = r.byte()?;
            ensure!(
                a > 0 && values & !mask == 0 && r.0.is_empty(),
                "invalid privacy plan"
            );
            return Ok((token, if kind == 22 {Self::PrivacyPlan(a, mask, values)}
                else {Self::PrivacyWrite(a, mask, values)}));
        }
        if kind == 32 {
            ensure!(a > 0 && r.0.is_empty(), "invalid recipient channel");
            return Ok((token, Self::AdminRecipients(a)));
        }
        if kind == 21 {
            ensure!(a > 0 && r.0.is_empty(), "invalid privacy subject");
            return Ok((token, Self::Privacy(a)));
        }
        let b = r.number()?;
        ensure!(a > 0, "invalid moderation subject");
        Ok((
            token,
            match kind {
                44 if r.0.len() == 64 => {
                    let proof = SendProof {
                        sender: a, version: b, local: r.number()? as u64, channel: r.number()?,
                        message: r.number()?, pts: r.number()?, event: r.number()?,
                        timestamp: r.number()?, device: r.id()?,
                    };
                    proof.check()?;
                    Self::ConfirmSend(proof)
                }
                24 | 25 | 82 | 83 if b != 0 && (1..=86).contains(&r.0.len()) && !r.0.contains(&0) => {
                    let device = std::str::from_utf8(r.0)?;
                    match kind {
                        83 => Self::LegacyReceipt(a, device, b as u64),
                        82 => Self::SubmitReceipt(a, device, b as u64),
                        24 => Self::Receipt(a, device, b as u64),
                        _ => Self::WireReceipt(a, device, b as u64),
                    }
                }
                20 if b >= 0 && r.0.is_empty() => Self::Position(a, b),
                17 | 18 | 84 => {
                    let session = r.number()? as u64;
                    let at = r.number()?;
                    let expected = if kind == 18 {
                        Some((r.number()?, r.number()?))
                    } else {
                        None
                    };
                    let q = DeliveryCheck {
                        message: a,
                        peer: b,
                        session,
                        at,
                        expected,
                    };
                    q.check()?;
                    if kind == 84 {
                        let channel = u64::try_from(r.number()?)?;
                        ensure!(r.0.is_empty(), "trailing standalone delivery bytes");
                        Self::RecordDelivery(q, (channel != 0).then_some(channel))
                    } else {
                        ensure!(r.0.is_empty(), "trailing delivery bytes");
                        Self::Delivery(q)
                    }
                }
                15 | 16 | 108 => {
                    let task = match kind {
                        108 => ReadTask::Badge,
                        15 => ReadTask::Preview {
                            requested: r.number()?,
                            accepted: r.number()?,
                        },
                        _ => ReadTask::Notify {
                            previous: r.number()?,
                            pts: r.number()?,
                            after: r.number()?,
                        },
                    };
                    ensure!(r.0.is_empty(), "trailing read request");
                    let q = ReadWork {
                        reader: a,
                        channel: b,
                        task,
                    };
                    q.check()?;
                    Self::Read(q)
                }
                14 if r.0.len() == 25 => {
                    let q = DetailQuery {
                        user: a,
                        channel: b,
                        message: r.number()?,
                        days: r.number()?,
                        after: r.number()?,
                        limit: r.byte()?,
                    };
                    q.check()?;
                    Self::Detail(q)
                }
                13 if b >= 0 && r.0.len() == 9 => {
                    let scope = r.number()?;
                    let limit = r.byte()?;
                    ensure!(
                        scope >= 0 && (1..=200).contains(&limit),
                        "invalid cursor page"
                    );
                    Self::Cursors(a, b, (scope != 0).then_some(scope), limit)
                }
                12 if b >= 0 && r.0.is_empty() => Self::ChannelIndex(a, b),
                11 if b >= 0 && r.0.is_empty() => Self::Channel(a, (b != 0).then_some(b)),
                37 if r.0.len() == 9 => {
                    let q = AccountDetailQuery { viewer: a, target: b, origin: r.number()?, mode: r.byte()? };
                    q.check()?;
                    Self::AccountDetail(q)
                }
                34 if r.0.len() == 10 => {
                    let q = EntityQuery {
                        user: a, since: b, scope: r.number()?, kind: r.byte()?, limit: r.byte()?,
                    };
                    q.check()?;
                    Self::Entities(q)
                }
                35 if b > 0 && r.0.len() == 1 && (1..=6).contains(&r.0[0]) => Self::WritePreference(a, b, r.byte()?),
                33 if b > 0 && r.0.len() == 1 && (1..=6).contains(&r.0[0]) => Self::Preference(a, b, r.byte()?),
                30 if a < b && r.0.is_empty() => Self::DirectLookup(a, b),
                9 if a < b && r.0.len() == 8 => {
                    let id = r.number()?;
                    ensure!(id > 0, "invalid direct ID");
                    Self::DirectRead(a, b, id)
                }
                8 | 36 | 78 if a < b => {
                    let source = direct_field(&mut r, 64)?;
                    let id = direct_field(&mut r, 256)?;
                    ensure!(r.0.is_empty(), "trailing direct request");
                    match kind {
                        36 => Self::OpenDirect(a, b, source, id),
                        78 => Self::ReadyDirect(a, b, source, id),
                        _ => Self::Direct(a, b, source, id),
                    }
                }
                7 if b > 0 && r.0.len() == 16 => Self::Device(a, b, r.id()?),
                6 if b > 0 && r.0.is_empty() => Self::Refusal(a, b),
                1 if b > 0 && r.0.is_empty() => Self::Until(a, b),
                2 if b != 0 => {
                    let legacy = r.flag()?;
                    ensure!(
                        (1..=86).contains(&r.0.len()) && !r.0.contains(&0),
                        "invalid device"
                    );
                    Self::Claim(a, std::str::from_utf8(r.0)?, b as u64, legacy)
                }
                3 if b > 0 => {
                    let action = match r.byte()? {
                        1 => {
                            let operator = r.number()?;
                            let until = r.number()?;
                            ensure!(
                                operator > 0 && operator != b && until >= 0,
                                "invalid moderation"
                            );
                            Action::Member {
                                operator,
                                until: (until != 0).then_some(until),
                            }
                        }
                        2 => {
                            let expected = r.number()?;
                            ensure!(expected > 0, "invalid expiry");
                            Action::Expire(expected)
                        }
                        3 => Action::Group(r.flag()?),
                        tag @ (4 | 6) => {
                            let role = i16::from_be_bytes(r.take(2)?.try_into()?);
                            let actor = r.number()?;
                            ensure!(matches!(role, 1 | 2) && actor >= 0, "invalid role or actor");
                            let actor = (actor != 0).then_some(actor);
                            if tag == 4 {
                                Action::Join {
                                    role,
                                    inviter: actor,
                                }
                            } else {
                                Action::Role {
                                    role,
                                    operator: actor,
                                }
                            }
                        }
                        5 => Action::Leave,
                        7 => {
                            let previous = r.number()?;
                            ensure!(previous > 0 && previous != b, "invalid previous owner");
                            Action::Transfer { previous }
                        }
                        _ => bail!("invalid action"),
                    };
                    ensure!(r.0.is_empty(), "trailing action data");
                    Self::Plan(a, b, action)
                }
                4 if b > 0 && (1..=MAX_CHANGE).contains(&r.0.len()) => Self::Membership(a, b, r.0),
                _ => bail!("invalid moderation query"),
            },
        ))
    }
}
pub struct Remote<'a> {
    pub view: &'a crate::directory_agent::View,
    pub trace: Uuid,
}
pub use crate::moderation::encode_predecessor as encode_plan;
fn decode_plan(reply: &[u8], action: Action) -> Result<Option<Predecessor>> {
    if reply == [2] && action.allows_noop() {
        return Ok(None);
    }
    let p = crate::moderation::decode_predecessor(reply)?;
    ensure!(
        action.accepts_prior_role(p.role)
            && action.allocates_group_version() == p.group_version.is_some(),
        "invalid predecessor"
    );
    Ok(Some(p))
}
pub fn position_reply(channel: i64, version: i64, base: i64, event: i64) -> Vec<u8> {
    let mut reply = Vec::with_capacity(32);
    for value in [channel, version, base, event] {
        reply.extend_from_slice(&value.to_be_bytes());
    }
    reply
}

/// Existing, newly created, or repaired Direct. Reject unknown tags and
/// lengths before the Logic decoder indexes the fixed-width fields.
pub fn direct_plan_shape(data: &[u8]) -> bool {
    matches!((data.first(), data.len()), (Some(1), 25) | (Some(2), 57) | (Some(3), 49))
}

pub fn direct_lookup_reply(left: i64, right: i64, id: Option<i64>) -> Result<Vec<u8>> {
    ensure!(left > 0 && left < right && id.is_none_or(|n| n > 0), "invalid direct lookup");
    let mut out = Vec::with_capacity(25);
    out.push(1);
    for n in [left, right, id.unwrap_or(0)] {
        out.extend_from_slice(&n.to_be_bytes());
    }
    Ok(out)
}

fn decode_direct_lookup(reply: &[u8], left: i64, right: i64) -> Result<Option<i64>> {
    ensure!(reply.len() == 25 && reply[0] == 1, "direct lookup unavailable");
    let id = i64::from_be_bytes(reply[17..].try_into()?);
    ensure!(reply[1..9] == left.to_be_bytes() && reply[9..17] == right.to_be_bytes()
        && id >= 0, "invalid direct lookup response");
    Ok((id > 0).then_some(id))
}

fn decode_position(data: &[u8], channel: i64, version: i64) -> Result<(i64, i64)> {
    let mut r = Reader(data);
    ensure!(
        r.number()? == channel && r.number()? == version,
        "stale position"
    );
    let position = (r.number()?, r.number()?);
    ensure!(
        position.0 > 0 && position.1 > 0 && r.0.is_empty(),
        "invalid position"
    );
    Ok(position)
}

pub const MAX_HEADS: usize = 2048;
type Heads = std::collections::HashMap<i64, i64>;

fn validate_heads(user: i64, ids: &[i64]) -> Result<()> {
    ensure!(
        user > 0
            && (1..=MAX_HEADS).contains(&ids.len())
            && ids[0] > 0
            && ids.windows(2).all(|w| w[0] < w[1]),
        "invalid heads request"
    );
    Ok(())
}

pub fn heads_reply(user: i64, ids: &[i64], heads: &Heads) -> Result<Vec<u8>> {
    validate_heads(user, ids)?;
    let mut b = BytesMut::with_capacity(9 + 16 * ids.len());
    b.put_u8(1);
    b.put_i64(user);
    for id in ids {
        b.put_i64(*id);
        // Empty channels have PTS zero. Missing and invisible are indistinguishable.
        if let Some(&pts) = heads.get(id) {
            ensure!(pts >= 0, "negative channel PTS");
            b.put_i64(pts);
        } else {
            b.put_i64(-1);
        }
    }
    Ok(b.to_vec())
}

fn decode_heads(data: &[u8], user: i64, ids: &[i64]) -> Result<Heads> {
    let mut r = Reader(data);
    ensure!(r.byte()? == 1 && r.number()? == user, "wrong heads subject");
    let mut heads = Heads::new();
    for &id in ids {
        ensure!(r.number()? == id, "wrong channel");
        let pts = r.number()?;
        ensure!(pts >= -1, "invalid head");
        if pts >= 0 {
            heads.insert(id, pts);
        }
    }
    ensure!(r.0.is_empty(), "trailing heads data");
    Ok(heads)
}

impl Remote<'_> {
    pub async fn visible_heads(&self, user: i64, ids: &[i64]) -> Result<Heads> {
        let reply = self
            .view
            .moderation_call(Query::Heads(user, ids.to_vec()), self.trace)
            .await?;
        decode_heads(&reply, user, ids)
    }
}

fn sticker_key(b: &mut BytesMut, key: Option<&str>) -> Result<()> {
    use crate::gate_routes::methods::*;
    if let Some(id) = key {
        ensure!((1..=128).contains(&id.len()), "invalid sticker key");
        b.put_u16(STICKER_PACKAGE_DETAIL.id());
        b.put_u8(id.len() as u8);
        b.put_slice(id.as_bytes());
    } else {
        b.put_u16(STICKER_PACKAGE_LIST.id());
        b.put_u8(0);
    }
    Ok(())
}

pub fn sticker_reply(key: Option<&str>, body: Option<&[u8]>) -> Result<Vec<u8>> {
    ensure!(body.map_or(key.is_some(), |data| !data.is_empty()), "invalid sticker result");
    let mut prefix = BytesMut::new();
    sticker_key(&mut prefix, key)?;
    let body = body.unwrap_or_default();
    let len = 1 + prefix.len() + body.len();
    ensure!(len <= MAX_CHANGE, "oversized sticker result");
    let mut b = Vec::with_capacity(len);
    b.push(if body.is_empty() { 2 } else { 1 });
    b.extend_from_slice(&prefix);
    b.extend_from_slice(body);
    Ok(b)
}

fn decode_stickers(reply: Bytes, key: Option<&str>) -> Result<Option<Bytes>> {
    let mut prefix = BytesMut::new();
    sticker_key(&mut prefix, key)?;
    let start = 1 + prefix.len();
    ensure!(reply.len() <= MAX_CHANGE && reply.get(1..start) == Some(&prefix[..]),
        "unexpected sticker reply");
    match reply[0] {
        1 if reply.len() > start => Ok(Some(reply.slice(start..))),
        2 if key.is_some() && reply.len() == start => Ok(None),
        _ => bail!("invalid sticker status"),
    }
}

pub fn privacy_reply(user: i64, flags: u8) -> Vec<u8> {
    let mut reply = Vec::with_capacity(10);
    reply.push(1);
    reply.extend_from_slice(&user.to_be_bytes());
    reply.push(flags);
    reply
}

fn decode_privacy(reply: &[u8], user: i64) -> Result<u8> {
    ensure!(
        reply.len() == 10 && reply[0] == 1 && reply[1..9] == user.to_be_bytes(),
        "invalid privacy reply"
    );
    Ok(reply[9])
}

impl Remote<'_> {
    pub async fn platform_search(&self, update: Option<bool>) -> Result<bool> {
        let op = update.map_or(0, |enabled| 1 + u8::from(enabled));
        let grant = if update.is_some() { Some(self.view.projection_grant()?) } else { None };
        let reply = self.view.moderation_call(Query::PlatformSearch(op), self.trace).await?;
        ensure!(reply.len() == 2 && reply[0] == op && reply[1] <= 1, "invalid platform policy reply");
        let enabled = reply[1] == 1;
        if let Some(grant) = grant {
            ensure!(update == Some(enabled) && self.view.locally_ready()
                && grant == self.view.projection_grant()?, "platform writer changed");
        }
        Ok(enabled)
    }

    pub async fn privacy_write(&self, user: i64, mask: u8, values: u8) -> Result<Option<u8>> {
        let grant = self.view.projection_grant()?;
        let reply = self.view.moderation_call(Query::PrivacyWrite(user,mask,values), self.trace).await?;
        ensure!(self.view.locally_ready() && grant == self.view.projection_grant()?, "privacy writer changed");
        ensure!(reply.len()==12 && reply[1..9]==user.to_be_bytes() && reply[9..11]==[mask,values],
            "privacy write mismatch");
        match reply[0] {
            1 if reply[11] & mask == values => Ok(Some(reply[11])),
            2 if reply[11] == 0 => Ok(None),
            _ => anyhow::bail!("invalid privacy write result"),
        }
    }

    pub async fn privacy_plan(&self, user: i64, mask: u8, values: u8) -> Result<Bytes> {
        self.view
            .moderation_call(Query::PrivacyPlan(user, mask, values), self.trace)
            .await
    }

    pub async fn privacy(&self, user: i64) -> Result<u8> {
        let reply = self
            .view
            .moderation_call(Query::Privacy(user), self.trace)
            .await?;
        decode_privacy(&reply, user)
    }

    pub async fn position(&self, channel: i64, version: i64) -> Result<(i64, i64)> {
        let reply = self
            .view
            .moderation_call(Query::Position(channel, version), self.trace)
            .await?;
        decode_position(&reply, channel, version)
    }

    pub async fn dispatch_recovery(&self, regional: bool, data: &[u8]) -> Result<Bytes> {
        self.view.moderation_call(Query::DispatchRecovery(regional, data), self.trace).await
    }

    pub async fn dispatch_claim(&self, regional: bool, event: i64, limit: u8, id: Uuid) -> Result<Bytes> {
        self.view.moderation_call(Query::DispatchClaim(regional, event, limit, id), self.trace).await
    }

    pub async fn dispatch_maintenance(&self, regional: bool, op: u8, limit: u16) -> Result<Bytes> {
        self.view.moderation_call(Query::DispatchMaintenance(regional, op, limit), self.trace).await
    }

    pub async fn dispatch_complete(&self, regional: bool, data: &[u8]) -> Result<Bytes> {
        self.view.moderation_call(Query::DispatchComplete(regional, data), self.trace).await
    }

    pub async fn standalone_notices(&self, data: &[u8]) -> Result<Bytes> {
        self.view.moderation_call(Query::StandaloneNotices(data), self.trace).await
    }

    pub async fn record_delivery(&self, q: DeliveryCheck, channel: Option<u64>) -> Result<Bytes> {
        self.view.moderation_call(Query::RecordDelivery(q, channel), self.trace).await
    }

    pub async fn notices(&self, data: &[u8]) -> Result<Bytes> {
        self.view
            .moderation_call(Query::Notices(data), self.trace)
            .await
    }
    pub async fn delivery(&self, q: DeliveryCheck) -> Result<Bytes> {
        self.view
            .moderation_call(Query::Delivery(q), self.trace)
            .await
    }
    pub async fn read_work(&self, q: ReadWork) -> Result<Bytes> {
        self.view.moderation_call(Query::Read(q), self.trace).await
    }
    pub async fn detail(&self, q: DetailQuery) -> Result<Bytes> {
        self.view
            .moderation_call(Query::Detail(q), self.trace)
            .await
    }
    pub async fn relationship_read(&self, data: &[u8], regional: bool) -> Result<Bytes> {
        self.view.moderation_call(Query::RelationshipRead(data, regional), self.trace).await
    }
    pub async fn pair_policy(&self, a: i64, b: i64, regional: bool, channel: Option<i64>) -> Result<Bytes> {
        let request = match channel {
            Some(id) => Query::DirectPolicy(a, b, regional, id),
            None => Query::PairPolicy(a, b, regional, None),
        };
        self.view.moderation_call(request, self.trace).await
    }
    pub async fn group_join(&self, ids: [i64; 3], plan: bool) -> Result<Bytes> {
        self.view.moderation_call(Query::GroupJoin(ids, plan), self.trace).await
    }
    pub async fn message_commit(&self, data: &[u8]) -> Result<Bytes> {
        self.view.moderation_call(Query::MessageCommit(data), self.trace).await
    }
    pub async fn call_effect(&self, data: &[u8], regional: bool) -> Result<Bytes> {
        self.view.moderation_call(Query::CallEffect(data, regional), self.trace).await
    }
    pub async fn call_rtc(&self, data: &[u8], regional: bool) -> Result<Bytes> {
        self.view.moderation_call(Query::CallRtc(data, regional), self.trace).await
    }
    pub async fn call_peer(&self, data: &[u8], regional: bool) -> Result<Bytes> {
        self.view.moderation_call(Query::CallPeer(data, regional), self.trace).await
    }
    pub async fn call_mutation(&self, data: &[u8], regional: bool) -> Result<Bytes> {
        self.view.moderation_call(Query::CallMutation(data, regional), self.trace).await
    }
    pub async fn call_invite(&self, data: &[u8], regional: bool) -> Result<Bytes> {
        self.view.moderation_call(Query::CallInvite(data, regional), self.trace).await
    }
    pub async fn call_read(&self, regional: bool, actor: i64, call: Option<i64>) -> Result<Bytes> {
        self.view.moderation_call(Query::CallRead(regional, actor, call), self.trace).await
    }
    pub async fn dispatch_backlog(&self, regional: bool) -> Result<Bytes> {
        self.view.moderation_call(Query::DispatchBacklog(regional), self.trace).await
    }

    pub async fn writer_ready(&self, regional: bool) -> Result<()> {
        let data = self.view.moderation_call(Query::WriterReady(regional), self.trace).await?;
        check_writer_reply(&data, regional)
    }

    pub async fn advance_read(&self, ids: [i64; 4]) -> Result<Bytes> {
        self.view.moderation_call(Query::AdvanceRead(ids), self.trace).await
    }

    pub async fn expire_client_keys(&self, regional: bool) -> Result<u32> {
        let data = self.view.moderation_call(Query::ExpireClientKeys(regional), self.trace).await?;
        decode_retention(&data, regional)
    }
    pub async fn call_sweep(&self, regional: bool) -> Result<u8> {
        let data = self.view.moderation_call(Query::CallSweep(regional), self.trace).await?;
        ensure!(data.len() == 4 && data[..3] == [1, regional as u8, 53] && data[3] <= 100,
            "invalid call sweep reply");
        Ok(data[3])
    }
    /// Zero queries supported platforms. A positive limit dispatches one
    /// pending notification, with no automatic retry on an uncertain reply.
    pub async fn call_delivery(&self, regional: bool, attempts: u8) -> Result<u8> {
        let data = self.view.moderation_call(Query::CallDelivery(regional, attempts), self.trace).await?;
        ensure!(data.len()==4 && data[..3]==[1, regional as u8, attempts]
            && data[3] <= if attempts == 0 { 3 } else { 1 }, "invalid call delivery reply");
        Ok(data[3])
    }
    pub async fn call_binding(&self, data: &[u8], regional: bool) -> Result<Bytes> {
        self.view.moderation_call(Query::CallBinding(data, regional), self.trace).await
    }
    pub async fn refresh(&self, data: &[u8], method: u8) -> Result<Bytes> {
        let result = self.view.moderation_call(Query::Refresh(data, method), self.trace).await?;
        ensure!((1..=16384).contains(&result.len()), "invalid refresh reply");
        Ok(result)
    }
    pub async fn device_command(&self, data: &[u8], plan: bool) -> Result<Bytes> {
        self.view.moderation_call(Query::DeviceCommand(data, plan), self.trace).await
    }
    pub async fn relationship(&self, data: &[u8], plan: bool) -> Result<Bytes> {
        self.view.moderation_call(Query::Relationship(data, plan), self.trace).await
    }
    pub async fn difference(&self, data: &[u8]) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::Difference(data), self.trace).await?;
        ensure!((2..=3*MAX_COMMIT).contains(&reply.len()), "difference refused");
        Ok(reply)
    }
    pub async fn stickers(&self, key: Option<&str>) -> Result<Option<Bytes>> {
        let reply = self.view.moderation_call(Query::Stickers(key), self.trace).await?;
        decode_stickers(reply, key)
    }
    pub async fn history_page(&self, data: &[u8]) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::HistoryPage(data), self.trace).await?;
        ensure!((27..=MAX_COMMIT).contains(&reply.len()), "history page refused");
        Ok(reply)
    }
    pub async fn history_search(&self, data: &[u8]) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::HistorySearch(data), self.trace).await?;
        ensure!(reply.as_ref() != [0], "history search refused");
        Ok(reply)
    }
    pub async fn account_search(&self, viewer: i64, query: &str) -> Result<Bytes> {
        self.view.moderation_call(Query::AccountSearch(viewer, query), self.trace).await
    }
    pub async fn device_session(&self, user: i64, device: Uuid) -> Result<Option<(i64, i16)>> {
        let data = self.view.moderation_call(Query::DeviceSession(user, device), self.trace).await?;
        decode_device_session(&data, user, device)
    }

    pub async fn admin_devices(&self, request: &[u8]) -> Result<Bytes> {
        let data = self.view.moderation_call(Query::AdminDevices(request), self.trace).await?;
        ensure!(data.len() <= 1024 * 1024 && data.starts_with(request), "device admin lookup refused");
        Ok(data)
    }

    pub async fn device_list(&self, user: i64) -> Result<Bytes> {
        let data = self.view.moderation_call(Query::DeviceList(user), self.trace).await?;
        // Fixed-width owner plus row count. Refusals have no device frame.
        ensure!((16..=1024*1024).contains(&data.len()) && data.starts_with(&user.to_be_bytes()),
                "device lookup refused");
        Ok(data)
    }

    pub async fn account_detail(&self, query: AccountDetailQuery) -> Result<Bytes> {
        self.view.moderation_call(Query::AccountDetail(query), self.trace).await
    }
    pub async fn entities(&self, query: EntityQuery) -> Result<Bytes> {
        self.view.moderation_call(Query::Entities(query), self.trace).await
    }
    pub async fn cursors(
        &self,
        user: i64,
        since: i64,
        scope: Option<i64>,
        limit: u8,
    ) -> Result<Bytes> {
        self.view
            .moderation_call(Query::Cursors(user, since, scope, limit), self.trace)
            .await
    }
    pub async fn channel_index(&self, user: i64, after: i64) -> Result<Bytes> {
        self.view
            .moderation_call(Query::ChannelIndex(user, after), self.trace)
            .await
    }
    pub async fn standalone_member(&self, data: &[u8]) -> Result<Bytes> {
        self.view.moderation_call(Query::StandaloneMember(data), self.trace).await
    }
    pub async fn catalog(&self, data: &[u8], regional: bool) -> Result<Bytes> {
        self.view.moderation_call(Query::Catalog(data, regional), self.trace).await
    }
    pub async fn room(&self, data: &[u8], method: u8) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::Room(data, method), self.trace).await?;
        ensure!((1..=4096).contains(&reply.len()), "invalid Room response");
        Ok(reply)
    }
    pub async fn pin(&self, data: &[u8], regional: bool) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::Pin(data, regional), self.trace).await?;
        ensure!((1..=MAX_COMMIT).contains(&reply.len()), "invalid pin response");
        Ok(reply)
    }
    pub async fn group_profile(&self, data: &[u8], write: bool) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::GroupProfile(data, write), self.trace).await?;
        ensure!((1..=MAX_COMMIT).contains(&reply.len()), "invalid group profile response");
        Ok(reply)
    }
    pub async fn user_qr(&self, data: &[u8], write: bool) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::UserQr(data, write), self.trace).await?;
        ensure!((1..=16384).contains(&reply.len()), "invalid user QR response");
        Ok(reply)
    }
    pub async fn group_qr(&self, data: &[u8], write: bool) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::GroupQr(data, write), self.trace).await?;
        ensure!((1..=16384).contains(&reply.len()), "invalid group QR response");
        Ok(reply)
    }
    pub async fn group_write(&self, data: &[u8]) -> Result<Bytes> {
        self.view.moderation_call(Query::GroupWrite(data), self.trace).await
    }

    pub async fn group_read(&self, ids: [i64; 3]) -> Result<Bytes> {
        self.view.moderation_call(Query::GroupRead(ids), self.trace).await
    }
    pub async fn channel(&self, channel: i64, sender: Option<i64>) -> Result<Bytes> {
        let reply = self
            .view
            .moderation_call(Query::Channel(channel, sender), self.trace)
            .await?;
        ensure!(reply.first() == Some(&1), "channel read unavailable");
        Ok(reply)
    }
    pub async fn commit_group(&self, data:&[u8])->Result<Bytes>{
        self.view.moderation_call(Query::CommitGroup(data),self.trace).await
    }
    pub async fn create_group(&self, data: &[u8]) -> Result<Bytes> {
        let reply = self
            .view
            .moderation_call(Query::CreateGroup(data), self.trace)
            .await?;
        ensure!(reply.first() == Some(&1), "group planning unavailable");
        Ok(reply)
    }
    pub async fn open_direct(
        &self, left: i64, right: i64, source: Option<&str>, source_id: Option<&str>,
    ) -> Result<Bytes> {
        self.view.moderation_call(Query::OpenDirect(left, right, source, source_id), self.trace).await
    }
    pub async fn direct(
        &self,
        left: i64,
        right: i64,
        source: Option<&str>,
        source_id: Option<&str>,
    ) -> Result<Bytes> {
        let reply = self
            .view
            .moderation_call(Query::Direct(left, right, source, source_id), self.trace)
            .await?;
        ensure!(
            direct_plan_shape(&reply),
            "direct plan unavailable"
        );
        Ok(reply)
    }
    pub async fn projected_message(&self, data: &[u8]) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::ProjectedMessage(data), self.trace).await?;
        ensure!((16..=3*MAX_COMMIT).contains(&reply.len()), "projected message lookup refused");
        Ok(reply)
    }

    pub async fn push_device(&self, data: &[u8], kind: u8) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::PushDevice(data, kind), self.trace).await?;
        ensure!((36..=3145728).contains(&reply.len()), "push device request refused");
        Ok(reply)
    }

    pub async fn push_read(&self, data: &[u8]) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::PushRead(data), self.trace).await?;
        ensure!(reply.starts_with(data) && reply.len() == if data.len() == 8 { 9 } else { 25 },
                "invalid push read reply");
        Ok(reply)
    }

    pub async fn push_preference(&self, data: &[u8], kind: u8) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::PushPreference(data, kind), self.trace).await?;
        ensure!((10..=65536).contains(&reply.len()), "preference request refused");
        Ok(reply)
    }

    pub async fn accounts(&self, data: &[u8]) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::Accounts(data), self.trace).await?;
        ensure!((1..=3*MAX_COMMIT).contains(&reply.len()) && reply.starts_with(data), "account read refused");
        Ok(reply)
    }

    pub async fn administer(&self, data: &[u8], plan: bool) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::Administer(data,plan), self.trace).await?;
        ensure!((1..=524288).contains(&reply.len()), "account update refused");
        Ok(reply)
    }

    pub async fn create_account(&self, data: &[u8], plan: bool) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::CreateAccount(data,plan), self.trace).await?;
        ensure!((18..=262144).contains(&reply.len()) && reply[..16] == data[..16]
            && reply[16] == u8::from(plan), "creation refused or mismatched");
        Ok(reply)
    }

    pub async fn verify_builtin(&self, data: &[u8]) -> Result<i64> {
        let reply = self.view.moderation_call(Query::VerifyBuiltin(data), self.trace).await?;
        ensure!(reply.len() == 24 && reply[..16] == data[..16], "credential check refused or mismatched");
        Ok(i64::from_be_bytes(reply[16..].try_into()?))
    }

    pub async fn own_profile(&self, data: &[u8], plan: bool) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::OwnProfile(data,plan), self.trace).await?;
        ensure!(reply.len()<=192*1024 && reply.starts_with(data)
            && reply.get(data.len())==Some(&u8::from(plan)), "profile refused or mismatched");
        Ok(reply)
    }

    pub async fn bot_follow(&self, data: &[u8], plan: bool) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::BotFollow(data,plan), self.trace).await?;
        ensure!((22..=4096).contains(&reply.len()) && reply.starts_with(data)
            && reply[17]==u8::from(plan), "bot operation refused or mismatched");
        Ok(reply)
    }

    pub async fn reaction(&self, data: &[u8], method: u8) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::Reaction(data, method), self.trace).await?;
        ensure!(reply.len() <= 3 * MAX_COMMIT && reply.starts_with(data)
            && reply.get(data.len()) == Some(&method), "reaction refused or mismatched");
        Ok(reply)
    }
    pub async fn revoke(&self, data:&[u8], plan:bool) -> Result<Bytes> {
        let reply=self.view.moderation_call(Query::Revoke(data,plan),self.trace).await?;
        ensure!((46..=3*MAX_COMMIT).contains(&reply.len()) && reply.starts_with(data)
            && reply[41]==u8::from(plan),"revoke refused or mismatched");
        Ok(reply)
    }
    pub async fn admin_messages(&self, data: &[u8]) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::AdminMessages(data), self.trace).await?;
        // A rejected call returns a one-byte refusal. Successful replies echo
        // the encoded request, followed by a u64 length and JSON page.
        ensure!(reply.len() <= 3 * MAX_COMMIT && reply.len() > data.len() + 8
            && reply.starts_with(data), "admin message query refused or mismatched");
        Ok(reply)
    }
    pub async fn message_stats(&self) -> Result<Bytes> {
        self.view.moderation_call(Query::MessageStats, self.trace).await
    }
    pub async fn system_sender(&self, request: &[u8]) -> Result<Bytes> {
        self.view.moderation_call(Query::SystemSender(request), self.trace).await
    }
    pub async fn admin_recipients(&self, id: i64) -> Result<Bytes> {
        self.view.moderation_call(Query::AdminRecipients(id), self.trace).await
    }
    pub async fn write_preference(&self, channel: i64, user: i64, op: u8) -> Result<()> {
        let reply = self.view.moderation_call(Query::WritePreference(channel, user, op), self.trace).await?;
        ensure!(reply.len() == 17 && reply[..8] == channel.to_be_bytes()
            && reply[8..16] == user.to_be_bytes() && reply[16] == op, "preference write mismatch");
        Ok(())
    }
    pub async fn preference(&self, channel: i64, user: i64, op: u8) -> Result<Bytes> {
        self.view.moderation_call(Query::Preference(channel, user, op), self.trace).await
    }
    pub async fn direct_lookup(&self, left: i64, right: i64) -> Result<Option<i64>> {
        let reply = self.view.moderation_call(Query::DirectLookup(left, right), self.trace).await?;
        decode_direct_lookup(&reply, left, right)
    }
    pub async fn ready_direct(&self, left: i64, right: i64, source: Option<&str>, id: Option<&str>) -> Result<Bytes> {
        self.view.moderation_call(Query::ReadyDirect(left, right, source, id), self.trace).await
    }
    pub async fn direct_read(&self, left: i64, right: i64, id: i64) -> Result<Bytes> {
        let reply = self
            .view
            .moderation_call(Query::DirectRead(left, right, id), self.trace)
            .await?;
        ensure!(reply.first() == Some(&1), "direct read unavailable");
        Ok(reply)
    }
    pub async fn receipt_session(&self, sender: i64, version: i64, device: Uuid) -> Result<bool> {
        let reply = self
            .view
            .moderation_call(Query::Device(sender, version, device), self.trace)
            .await?;
        match reply.as_ref() {
            [1, 0] => Ok(false),
            [1, 1] => Ok(true),
            _ => bail!("device check unavailable"),
        }
    }
    pub async fn confirmed_refusal(&self, channel: i64, sender: i64) -> Result<i64> {
        let reply = self
            .view
            .moderation_call(Query::Refusal(channel, sender), self.trace)
            .await?;
        let [1, bytes @ ..] = reply.as_ref() else {
            bail!("refusal unavailable")
        };
        let version = i64::from_be_bytes(bytes.try_into()?);
        ensure!(version >= 0, "invalid membership version");
        Ok(version)
    }
    pub async fn presence(&self, data: &[u8], regional: bool) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::Presence(data, regional), self.trace).await?;
        ensure!((4..=MAX_CHANGE).contains(&reply.len()), "presence operation refused");
        Ok(reply)
    }
    pub async fn login_history(&self, data: &[u8]) -> Result<Bytes> {
        let reply = self.view.moderation_call(Query::LoginHistory(data), self.trace).await?;
        ensure!((4..=256*1024).contains(&reply.len()), "audit lookup refused");
        Ok(reply)
    }
    pub async fn login_claim(&self) -> Result<Bytes> {
        let response = self.view.moderation_call(Query::LoginClaim, self.trace).await?;
        ensure!((4..=MAX_CHANGE).contains(&response.len()), "login claim refused");
        Ok(response)
    }
    pub async fn login_write(&self, data: &[u8]) -> Result<Bytes> {
        let response = self.view.moderation_call(Query::LoginWrite(data), self.trace).await?;
        ensure!((4..=MAX_CHANGE).contains(&response.len()), "login write refused");
        Ok(response)
    }
    pub async fn login_plan(&self, data: &[u8]) -> Result<Bytes> {
        let response = self.view.moderation_call(Query::LoginPlan(data), self.trace).await?;
        ensure!((4..=MAX_CHANGE).contains(&response.len()), "login plan refused");
        Ok(response)
    }
    pub async fn approval_write(&self, data: &[u8]) -> Result<Bytes> {
        self.view
            .moderation_call(Query::ApprovalWrite(data), self.trace)
            .await
    }
    pub async fn approval(&self, data: &[u8]) -> Result<Bytes> {
        self.view
            .moderation_call(Query::Approval(data), self.trace)
            .await
    }
    pub async fn membership(&self, channel: i64, user: i64, change: &[u8]) -> Result<Bytes> {
        self.view
            .moderation_call(Query::Membership(channel, user, change), self.trace)
            .await
    }
    pub async fn plan(
        &self,
        channel: i64,
        user: i64,
        action: Action,
    ) -> Result<Option<Predecessor>> {
        let reply = self
            .view
            .moderation_call(Query::Plan(channel, user, action), self.trace)
            .await?;
        decode_plan(&reply, action)
    }
}
#[async_trait::async_trait]
impl Moderation for Remote<'_> {
    async fn load(&self, _: i64, target: Target) -> Result<Audience> {
        Ok(match target {
            Target::Member { user, until } => Audience::Member { user, until },
            Target::Group => Audience::LargeGroup,
        })
    }
    async fn ordinary_until(&self, channel: i64, sender: i64) -> Result<Option<i64>> {
        let reply = self
            .view
            .moderation_call(Query::Until(channel, sender), self.trace)
            .await?;
        match reply.as_ref() {
            [2] => Ok(None),
            [1, rest @ ..] if rest.len() == 8 => Ok(Some(i64::from_be_bytes(rest.try_into()?))),
            _ => bail!("invalid membership reply"),
        }
    }
    async fn claimed(
        &self,
        sender: i64,
        device: &str,
        local: u64,
        legacy: Option<&str>,
    ) -> Result<bool> {
        if local == 0 {
            return Ok(false);
        }
        if let Some(key) = legacy {
            ensure!(
                key == format!("client:{sender}:{device}:{local}"),
                "invalid legacy key"
            );
        }
        let reply = self
            .view
            .moderation_call(
                Query::Claim(sender, device, local, legacy.is_some()),
                self.trace,
            )
            .await?;
        match reply.as_ref() {
            [1] => Ok(true),
            [2] => Ok(false),
            _ => bail!("invalid claim reply"),
        }
    }
}
fn decode_retention(data: &[u8], regional: bool) -> Result<u32> {
    ensure!(data.len() == 6 && data[..2] == [1, if regional { 72 } else { 71 }],
        "invalid retention acknowledgement");
    let count = u32::from_be_bytes(data[2..].try_into()?);
    ensure!(count <= 10_000, "invalid retention count");
    Ok(count)
}

fn check_writer_reply(data: &[u8], regional: bool) -> Result<()> {
    ensure!(data == [1, if regional { 95 } else { 94 }], "invalid writer probe reply");
    Ok(())
}

#[test]
fn writer_probe_binds_mode_and_rejects_trailing_data() -> Result<()> {
    let t = Token { epoch: Uuid::new_v4(), boot: Uuid::new_v4(), lease: Uuid::new_v4(), generation: 1 };
    for mode in [false, true] {
        let mut backlog = Query::DispatchBacklog(mode).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&backlog)?.1, Query::DispatchBacklog(m) if m == mode));
        backlog.push(0);
        assert!(Query::decode(&backlog).is_err());
        let mut frame = Query::WriterReady(mode).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&frame)?.1, Query::WriterReady(m) if m == mode));
        frame.push(0);
        assert!(Query::decode(&frame).is_err());
        let reply = [1, if mode {95} else {94}];
        check_writer_reply(&reply, mode)?;
        assert!(check_writer_reply(&reply, !mode).is_err());
        assert!(check_writer_reply(&reply[..1], mode).is_err());
        assert!(check_writer_reply(&[1,reply[1],0], mode).is_err());
    }
    Ok(())
}

#[test]
fn retention_frames_are_bounded_and_mode_bound() -> Result<()> {
    let t = Token { epoch: Uuid::new_v4(), boot: Uuid::new_v4(), lease: Uuid::new_v4(), generation: 1 };
    for mode in [false, true] {
        let mut frame = Query::ExpireClientKeys(mode).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&frame)?.1, Query::ExpireClientKeys(m) if m == mode));
        frame.push(1);
        assert!(Query::decode(&frame).is_err());
        let mut reply = vec![1, if mode {72} else {71}];
        reply.extend(10_000u32.to_be_bytes());
        assert_eq!(decode_retention(&reply, mode)?, 10_000);
        assert!(decode_retention(&reply, !mode).is_err());
        assert!(decode_retention(&reply[..5], mode).is_err());
        reply[5] += 1;
        assert!(decode_retention(&reply, mode).is_err());
    }
    Ok(())
}
impl Client {
    pub(crate) async fn moderation_request(&self, data: Bytes, trace: Uuid, budget: Duration) -> Result<Bytes> {
        self.traced_request(HEADER, trace, data, budget).await
    }
}
#[test]
fn point_reads_require_valid_subjects_and_preserve_unsigned_claims() -> Result<()> {
    let t = Token {
        epoch: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        generation: 1,
    };
    let b = Query::Claim(1, "d", u64::MAX, true).encode(t)?;
    assert!(matches!(
        Query::decode(&b)?.1,
        Query::Claim(1, "d", u64::MAX, true)
    ));
    for n in 0..b.len() {
        assert!(Query::decode(&b[..n]).is_err());
    }
    let mut bad = b.to_vec();
    bad[73] = 2;
    assert!(Query::decode(&bad).is_err());
    assert!(Query::Claim(1, "d", 0, true).encode(t).is_err());
    assert!(Query::Claim(1, &"x".repeat(87), 1, true).encode(t).is_err());
    assert!(Query::Until(0, 2).encode(t).is_err());
    assert!(Query::Refusal(1, 0).encode(t).is_err());
    let device = Uuid::new_v4();
    let mut wire = Query::Device(1, 2, device).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&wire)?.1, Query::Device(1,2,id) if id == device));
    assert!(Query::Device(1, 2, Uuid::nil()).encode(t).is_err());
    assert!(Query::decode(&wire[..wire.len() - 1]).is_err());
    wire.push(0);
    assert!(Query::decode(&wire).is_err());
    for bad in [vec![], vec![1], vec![2, 0], vec![1; MAX_CHANGE + 1]] {
        assert!(Query::CreateGroup(&bad).encode(t).is_err());
    }
    for key in [None, Some("classic"), Some("表情")] {
        let frame = Query::Stickers(key).encode(t)?;
        assert!(matches!(Query::decode(&frame)?.1, Query::Stickers(k) if k == key));
        for n in 0..frame.len() {
            assert!(Query::decode(&frame[..n]).is_err());
        }
        let mut bad = frame.to_vec();
        bad[58] = 104;
        assert!(Query::decode(&bad).is_err());
        let reply = sticker_reply(key, Some(b"{}"))?;
        assert!(decode_stickers(reply.clone().into(), Some("wrong")).is_err());
        let mut bad = reply;
        bad[0] = 2;
        assert!(decode_stickers(bad.into(), key).is_err());
    }
    assert!(Query::Stickers(Some("")).encode(t).is_err());
    assert!(Query::Stickers(Some(&"X".repeat(129))).encode(t).is_err());
    let group = Query::CreateGroup(&[1, 2]).encode(t)?;
    assert!(matches!(
        Query::decode(&group)?.1,
        Query::CreateGroup([1, 2])
    ));
    for ids in [[1, 0, 0], [1, 2, 0], [1, 2, 3]] {
        let mut data = Query::GroupRead(ids).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&data)?.1, Query::GroupRead(got) if got == ids));
        assert!(Query::decode(&data[..data.len()-1]).is_err());
        data.push(0);
        assert!(Query::decode(&data).is_err());
    }
    for ids in [[0, 1, 2], [1, -1, 0], [1, 0, 2], [1, 1, -1]] {
        assert!(Query::GroupRead(ids).encode(t).is_err());
    }
    for sender in [None, Some(42)] {
        let mut data = Query::Channel(1, sender).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&data)?.1,Query::Channel(1,value) if value==sender));
        assert!(Query::decode(&data[..data.len() - 1]).is_err());
        data.push(0);
        assert!(Query::decode(&data).is_err());
    }
    for q in [
        Query::Cursors(1, -1, None, 1),
        Query::Cursors(1, 0, Some(0), 1),
        Query::Cursors(1, 0, None, 201),
        Query::Cursors(1, 0, None, 0),
    ] {
        assert!(q.encode(t).is_err());
    }
    let q = DetailQuery {
        user: 1,
        channel: 2,
        message: 3,
        days: 7,
        after: 0,
        limit: 100,
    };
    let mut req = Query::Detail(q).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&req)?.1,Query::Detail(got) if got==q));
    req.push(0);
    assert!(Query::decode(&req).is_err());
    for bad in [
        DetailQuery { limit: 101, ..q },
        DetailQuery {
            limit: 0,
            after: 1,
            ..q
        },
        DetailQuery { days: -1, ..q },
        DetailQuery { message: 0, ..q },
    ] {
        assert!(Query::Detail(bad).encode(t).is_err());
    }
    for task in [
        ReadTask::Badge,
        ReadTask::Preview {
            requested: 2,
            accepted: 1,
        },
        ReadTask::Notify {
            previous: 1,
            pts: 2,
            after: 0,
        },
    ] {
        let req = ReadWork {
            reader: 1,
            channel: 2,
            task,
        };
        let mut b = Query::Read(req).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&b)?.1,Query::Read(got) if got==req));
        b.push(0);
        assert!(Query::decode(&b).is_err());
    }
    for task in [
        ReadTask::Preview {
            requested: 1,
            accepted: 2,
        },
        ReadTask::Notify {
            previous: 2,
            pts: 2,
            after: 0,
        },
        ReadTask::Notify {
            previous: 0,
            pts: 1,
            after: -1,
        },
    ] {
        assert!(Query::Read(ReadWork {
            reader: 1,
            channel: 2,
            task
        })
        .encode(t)
        .is_err());
    }
    let delivery = DeliveryCheck {
        message: 3,
        peer: 2,
        session: u64::MAX,
        at: 90,
        expected: None,
    };
    for channel in [None, Some(5)] {
        let mut frame = Query::RecordDelivery(delivery, channel).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&frame)?.1, Query::RecordDelivery(q, ch) if q == delivery && ch == channel));
        assert!(Query::decode(&frame[..frame.len()-1]).is_err());
        frame.push(0);
        assert!(Query::decode(&frame).is_err());
    }
    for bad in [0, u64::MAX] {
        assert!(Query::RecordDelivery(delivery, Some(bad)).encode(t).is_err());
    }
    let winner = DeliveryCheck { expected: Some((3, 1)), ..delivery };
    assert!(Query::RecordDelivery(winner, None).encode(t).is_err());
    for mode in [false, true] {
        let id = Uuid::new_v4();
        let mut claim = Query::DispatchClaim(mode, 7, 100, id).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&claim)?.1, Query::DispatchClaim(m,7,100,i) if m == mode && i == id));
        assert!(Query::decode(&claim[..claim.len()-1]).is_err());
        claim.push(0);
        assert!(Query::decode(&claim).is_err());
        for (event, limit, uuid) in [(-1,1,id),(0,0,id),(0,101,id),(0,1,Uuid::nil())] {
            assert!(Query::DispatchClaim(mode, event, limit, uuid).encode(t).is_err());
        }
        let mut frame = Query::DispatchMaintenance(mode, 3, 1000).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&frame)?.1, Query::DispatchMaintenance(m, 3, 1000) if m == mode));
        assert!(Query::decode(&frame[..frame.len()-1]).is_err());
        frame.push(0);
        assert!(Query::decode(&frame).is_err());
        for (op, limit) in [(0,1), (4,1), (1,0), (2,1001)] {
            assert!(Query::DispatchMaintenance(mode, op, limit).encode(t).is_err());
        }
    }
    let frame = Query::StandaloneNotices(&[0; 4]).encode(t)?;
    assert!(matches!(Query::decode(&frame)?.1, Query::StandaloneNotices(_)));
    assert!(Query::StandaloneNotices(&[0; 301]).encode(t).is_err());
    for expected in [None, Some((4, 1))] {
        let req = DeliveryCheck {
            expected,
            ..delivery
        };
        let mut b = Query::Delivery(req).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&b)?.1,Query::Delivery(got) if got==req));
        assert!(Query::decode(&b[..b.len() - 1]).is_err());
        b.push(0);
        assert!(Query::decode(&b).is_err());
    }
    for bad in [
        DeliveryCheck { at: 0, ..delivery },
        DeliveryCheck {
            expected: Some((1, 2)),
            ..delivery
        },
        DeliveryCheck {
            peer: 0,
            ..delivery
        },
    ] {
        assert!(Query::Delivery(bad).encode(t).is_err());
    }
    assert!(Query::ChannelIndex(0, 0).encode(t).is_err());
    assert!(Query::ChannelIndex(1, -1).encode(t).is_err());
    assert!(Query::Channel(1, Some(0)).encode(t).is_err());
    let mut recipients = Query::AdminRecipients(17).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&recipients)?.1, Query::AdminRecipients(17)));
    recipients.push(0);
    assert!(Query::decode(&recipients).is_err());
    assert!(Query::AdminRecipients(0).encode(t).is_err());
    for plan in [false, true] {
        let wire = Query::Relationship(b"pair", plan).encode(t)?;
        assert!(matches!(Query::decode(&wire)?.1, Query::Relationship(b"pair", mode) if mode == plan));
        assert!(Query::Relationship(&[], plan).encode(t).is_err());
    }
    for regional in [true, false] {
        let key = [0; 20];
        let wire = Query::RelationshipRead(&key, regional).encode(t)?;
        assert!(matches!(Query::decode(&wire)?.1, Query::RelationshipRead(k, mode) if k == key && mode == regional));
        assert!(Query::RelationshipRead(&key[..19], regional).encode(t).is_err());
        let full = Query::DirectPolicy(1, 2, regional, 7).encode(t)?;
        assert!(matches!(Query::decode(&full)?.1, Query::DirectPolicy(1, 2, mode, 7) if mode == regional));
        assert!(Query::decode(&full[..full.len()-1]).is_err());
        assert!(Query::DirectPolicy(1, 1, regional, 7).encode(t).is_err());
        assert!(Query::DirectPolicy(1, 2, regional, 0).encode(t).is_err());
        let direct = Query::PairPolicy(1, 2, regional, Some(7)).encode(t)?;
        assert!(matches!(Query::decode(&direct)?.1, Query::PairPolicy(1, 2, mode, Some(7)) if mode == regional));
        assert!(Query::decode(&direct[..direct.len()-1]).is_err());
        assert!(Query::PairPolicy(1, 2, regional, Some(0)).encode(t).is_err());
        let wire = Query::PairPolicy(1, 2, regional, None).encode(t)?;
        assert!(matches!(Query::decode(&wire)?.1, Query::PairPolicy(1, 2, mode, None) if mode == regional));
        let mut bad = wire.to_vec();
        *bad.last_mut().unwrap() = 2;
        assert!(Query::decode(&bad).is_err());
        assert!(Query::PairPolicy(0, 2, regional, None).encode(t).is_err());
    }
    for mode in [true, false] {
        let effect = Query::CallEffect(&[1, 2],mode).encode(t)?;
        assert!(matches!(Query::decode(&effect)?.1, Query::CallEffect([1,2],m) if m == mode));
        assert!(Query::CallEffect(&[],mode).encode(t).is_err());
        assert!(Query::CallEffect(&vec![1; 256+1],mode).encode(t).is_err());
        let rtc = Query::CallRtc(&[1, 2],mode).encode(t)?;
        assert!(matches!(Query::decode(&rtc)?.1, Query::CallRtc([1,2],m) if m == mode));
        assert!(Query::CallRtc(&[],mode).encode(t).is_err());
        assert!(Query::CallRtc(&vec![1; MAX_CHANGE+1],mode).encode(t).is_err());
        let peer = Query::CallPeer(&[1, 2],mode).encode(t)?;
        assert!(matches!(Query::decode(&peer)?.1, Query::CallPeer([1,2],m) if m == mode));
        assert!(Query::CallPeer(&[],mode).encode(t).is_err());
        assert!(Query::CallPeer(&vec![1; MAX_PEER+1],mode).encode(t).is_err());
        let mutation = Query::CallMutation(&[1, 2],mode).encode(t)?;
        assert!(matches!(Query::decode(&mutation)?.1, Query::CallMutation([1,2],m) if m == mode));
        assert!(Query::CallMutation(&[],mode).encode(t).is_err());
        assert!(Query::CallMutation(&vec![1; MAX_CHANGE+1],mode).encode(t).is_err());
        let invite = Query::CallInvite(&[1, 2],mode).encode(t)?;
        assert!(matches!(Query::decode(&invite)?.1, Query::CallInvite([1,2],m) if m == mode));
        assert!(Query::CallInvite(&[],mode).encode(t).is_err());
        assert!(Query::CallInvite(&vec![1; MAX_CHANGE+1],mode).encode(t).is_err());
        for call in [None, Some(7)] {
            let mut wire = Query::CallRead(mode, 1, call).encode(t)?.to_vec();
            assert!(matches!(Query::decode(&wire)?.1, Query::CallRead(m, 1, id) if m == mode && id == call));
            assert!(Query::decode(&wire[..wire.len()-1]).is_err());
            wire.push(0);
            assert!(Query::decode(&wire).is_err());
        }
        assert!(Query::CallRead(mode, 0, None).encode(t).is_err());
        assert!(Query::CallRead(mode, 1, Some(0)).encode(t).is_err());
        let mut sweep = Query::CallSweep(mode).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&sweep)?.1, Query::CallSweep(m) if m == mode));
        assert!(Query::decode(&sweep[..sweep.len()-1]).is_err());
        sweep.push(1);
        assert!(Query::decode(&sweep).is_err());
        for attempts in [0, 1, 8] {
            let mut wire = Query::CallDelivery(mode, attempts).encode(t)?.to_vec();
            assert!(matches!(Query::decode(&wire)?.1, Query::CallDelivery(m, n) if m == mode && n == attempts));
            assert!(Query::decode(&wire[..wire.len()-1]).is_err());
            wire.push(0);
            assert!(Query::decode(&wire).is_err());
        }
        assert!(Query::CallDelivery(mode, 9).encode(t).is_err());
    }
    let search = Query::AccountSearch(1, "Alice").encode(t)?;
    assert!(matches!(Query::decode(&search)?.1, Query::AccountSearch(1, "Alice")));
    for invalid in ["", " bad", "bad\0", &"a".repeat(1025)] {
        assert!(Query::AccountSearch(1, invalid).encode(t).is_err());
    }
    let mut devices = Query::DeviceList(8).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&devices)?.1, Query::DeviceList(8)));
    devices.push(0);
    assert!(Query::decode(&devices).is_err());
    assert!(Query::DeviceList(0).encode(t).is_err());
    assert!(Query::DeviceList(-1).encode(t).is_err());
    let detail = AccountDetailQuery { viewer: 1, target: 2, origin: -1, mode: 0 };
    let mut wire = Query::AccountDetail(detail).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&wire)?.1, Query::AccountDetail(x) if x == detail));
    // Admin Direct and account detail have identical body lengths.
    let direct = Query::OpenDirect(1, 2, Some("admin"), None).encode(t)?;
    assert_eq!(direct.len(), wire.len());
    assert!(matches!(Query::decode(&direct)?.1, Query::OpenDirect(1, 2, Some("admin"), None)));
    *wire.last_mut().unwrap() = 3;
    assert!(Query::decode(&wire).is_err());
    assert!(Query::AccountDetail(AccountDetailQuery { origin: -2, ..detail }).encode(t).is_err());
    let q = EntityQuery { user: 1, since: 0, scope: 7, kind: 3, limit: 200 };
    let mut page = Query::Entities(q).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&page)?.1, Query::Entities(x) if x == q));
    page.push(0);
    assert!(Query::decode(&page).is_err());
    for bad in [
        EntityQuery { scope: 0, ..q }, EntityQuery { kind: 2, ..q },
        EntityQuery { kind: 6, ..q }, EntityQuery { kind: 5, scope: 1, ..q }, EntityQuery { limit: 201, ..q },
        EntityQuery { kind: 4, scope: -1, ..q },
        EntityQuery { since: -1, ..q }, EntityQuery { user: 0, ..q },
    ] {
        assert!(Query::Entities(bad).encode(t).is_err());
    }
    for op in 1..=6 {
        let write = Query::WritePreference(1, 2, op).encode(t)?;
        assert!(matches!(Query::decode(&write)?.1, Query::WritePreference(1, 2, n) if n == op));
        let mut wire = Query::Preference(1, 2, op).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&wire)?.1, Query::Preference(1, 2, n) if n == op));
        wire.push(0);
        assert!(Query::decode(&wire).is_err());
    }
    assert!(Query::WritePreference(1, 2, 0).encode(t).is_err());
    assert!(Query::Preference(1, 2, 7).encode(t).is_err());
    assert!(Query::Preference(1, 0, 1).encode(t).is_err());
    let mut open = Query::OpenDirect(1, 2, Some("source"), None).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&open)?.1, Query::OpenDirect(1,2,Some("source"),None)));
    open.push(0);
    assert!(Query::decode(&open).is_err());
    assert!(Query::OpenDirect(2, 1, None, None).encode(t).is_err());
    assert!(Query::OpenDirect(1, 2, Some(&"a".repeat(65)), None).encode(t).is_err());
    let mut ready = Query::ReadyDirect(1, 2, Some("invite"), None).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&ready)?.1, Query::ReadyDirect(1, 2, Some("invite"), None)));
    ready.push(0);
    assert!(Query::decode(&ready).is_err());
    assert!(Query::ReadyDirect(2, 1, None, None).encode(t).is_err());
    assert!(Query::ReadyDirect(1, 2, Some(&"x".repeat(65)), None).encode(t).is_err());
    let mut lookup = Query::DirectLookup(1, 2).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&lookup)?.1, Query::DirectLookup(1, 2)));
    lookup.push(0);
    assert!(Query::decode(&lookup).is_err());
    assert!(Query::DirectLookup(2, 1).encode(t).is_err());
    for id in [None, Some(3)] {
        let response = direct_lookup_reply(1, 2, id)?;
        assert_eq!(decode_direct_lookup(&response, 1, 2)?, id);
        assert!(decode_direct_lookup(&response, 1, 3).is_err());
        assert!(decode_direct_lookup(&response[..24], 1, 2).is_err());
    }
    let mut direct = Query::Direct(1, 2, Some("来源"), None).encode(t)?.to_vec();
    assert!(matches!(
        Query::decode(&direct)?.1,
        Query::Direct(1, 2, Some("来源"), None)
    ));
    for n in 0..direct.len() {
        assert!(Query::decode(&direct[..n]).is_err());
    }
    direct.push(0);
    assert!(Query::decode(&direct).is_err());
    assert!(Query::Direct(2, 1, None, None).encode(t).is_err());
    assert!(Query::Direct(1, 2, Some(&"a".repeat(65)), None)
        .encode(t)
        .is_err());
    assert!(Query::Direct(1, 2, None, Some("a\0")).encode(t).is_err());
    let mut refusal = Query::Refusal(1, 2).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&refusal)?.1, Query::Refusal(1, 2)));
    assert!(Query::decode(&refusal[..refusal.len() - 1]).is_err());
    refusal.push(0);
    assert!(Query::decode(&refusal).is_err());
    let mut b = Query::Until(1, 2).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&b)?.1, Query::Until(1, 2)));
    b.push(0);
    assert!(Query::decode(&b).is_err());
    Ok(())
}

#[test]
fn moderation_plan_rejects_truncation_wrong_shape_and_unexpected_noop() -> Result<()> {
    let t = Token {
        epoch: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        generation: 1,
    };
    for action in [
        Action::Group(true),
        Action::Group(false),
        Action::Member {
            operator: 3,
            until: Some(123),
        },
        Action::Member {
            operator: 3,
            until: None,
        },
        Action::Expire(10),
        Action::Join {
            role: 2,
            inviter: Some(3),
        },
        Action::Join {
            role: 2,
            inviter: None,
        },
        Action::Leave,
        Action::Role {
            role: 1,
            operator: Some(3),
        },
        Action::Role {
            role: 2,
            operator: None,
        },
        Action::Transfer { previous: 3 },
    ] {
        let mut b = Query::Plan(1, 2, action).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&b)?.1,Query::Plan(1,2,a) if a==action));
        for n in 0..b.len() {
            assert!(Query::decode(&b[..n]).is_err());
        }
        b.push(0);
        assert!(Query::decode(&b).is_err());
        let reply = encode_plan(Some(Predecessor {
            ts: 100,
            version: 2,
            pts: 3,
            owner: 3,
            role: if matches!(action, Action::Join { .. }) {
                None
            } else {
                Some(1)
            },
            group_version: action.allocates_group_version().then_some(9),
        }));
        let mut invalid = reply.clone();
        invalid[41..].copy_from_slice(
            &if matches!(action, Action::Join { .. }) {
                2i16
            } else {
                -1i16
            }
            .to_be_bytes(),
        );
        assert!(decode_plan(&invalid, action).is_err());
        assert_eq!(decode_plan(&reply, action)?.unwrap().owner, 3);
        for n in 0..reply.len() {
            assert!(decode_plan(&reply[..n], action).is_err());
        }
        assert_eq!(decode_plan(&[2], action).is_ok(), action.allows_noop());
        assert!(decode_plan(
            &reply,
            if action.allocates_group_version() {
                Action::Expire(4)
            } else {
                Action::Group(true)
            }
        )
        .is_err());
    }
    Ok(())
}

#[test]
fn position_wire_binds_the_channel_and_membership_version() -> Result<()> {
    let token = Token {
        epoch: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        generation: 1,
    };
    let wire = Query::Position(9, 0).encode(token)?;
    assert!(matches!(Query::decode(&wire)?.1, Query::Position(9, 0)));
    assert!(Query::Position(0, 1).encode(token).is_err());
    assert!(Query::Position(9, -1).encode(token).is_err());
    for n in 0..wire.len() {
        assert!(Query::decode(&wire[..n]).is_err());
    }
    let mut extra = wire.to_vec();
    extra.push(0);
    assert!(Query::decode(&extra).is_err());
    let mut reply = position_reply(9, 0, 11, 20);
    assert_eq!(decode_position(&reply, 9, 0)?, (11, 20));
    for n in 0..reply.len() {
        assert!(decode_position(&reply[..n], 9, 0).is_err());
    }
    assert!(decode_position(&reply, 10, 0).is_err());
    assert!(decode_position(&reply, 9, 1).is_err());
    assert!(decode_position(&position_reply(9, 0, 0, 20), 9, 0).is_err());
    assert!(decode_position(&position_reply(9, 0, 11, -1), 9, 0).is_err());
    reply.push(0);
    assert!(decode_position(&reply, 9, 0).is_err());
    Ok(())
}

#[test]
fn privacy_wire_binds_the_user_and_rejects_invalid_frames() -> Result<()> {
    let token = Token {
        epoch: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        generation: 1,
    };
    let write = Query::PrivacyWrite(9, 3, 2).encode(token)?;
    assert!(matches!(Query::decode(&write)?.1,Query::PrivacyWrite(9,3,2)));
    assert!(Query::PrivacyWrite(9,1,2).encode(token).is_err());
    assert!(Query::PlatformSearch(3).encode(token).is_err());
    let mut op = Query::PlatformSearch(2).encode(token)?.to_vec();
    assert!(matches!(Query::decode(&op)?.1,Query::PlatformSearch(2)));
    op.push(1);
    assert!(Query::decode(&op).is_err());
    let mut plan = Query::PrivacyPlan(9, 3, 2).encode(token)?.to_vec();
    assert!(matches!(
        Query::decode(&plan)?.1,
        Query::PrivacyPlan(9, 3, 2)
    ));
    assert!(Query::PrivacyPlan(0, 3, 2).encode(token).is_err());
    assert!(Query::PrivacyPlan(9, 1, 2).encode(token).is_err());
    for n in 0..plan.len() {
        assert!(Query::decode(&plan[..n]).is_err());
    }
    plan.push(0);
    assert!(Query::decode(&plan).is_err());
    let mut wire = Query::Privacy(9).encode(token)?.to_vec();
    assert!(matches!(Query::decode(&wire)?.1, Query::Privacy(9)));
    assert!(Query::Privacy(0).encode(token).is_err());
    assert!(Query::Privacy(-1).encode(token).is_err());
    for n in 0..wire.len() {
        assert!(Query::decode(&wire[..n]).is_err());
    }
    wire.push(0);
    assert!(Query::decode(&wire).is_err());
    let mut reply = privacy_reply(9, 0x81);
    assert_eq!(decode_privacy(&reply, 9)?, 0x81);
    assert!(decode_privacy(&reply, 8).is_err());
    for n in 0..reply.len() {
        assert!(decode_privacy(&reply[..n], 9).is_err());
    }
    reply[0] = 0;
    assert!(decode_privacy(&reply, 9).is_err());
    reply[0] = 1;
    reply.push(0);
    assert!(decode_privacy(&reply, 9).is_err());
    Ok(())
}

#[test]
fn heads_bind_user_channels_and_visibility() -> Result<()> {
    let t = Token {
        epoch: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        generation: 1,
    };
    for ids in [
        vec![],
        vec![0],
        vec![1, 1],
        vec![2, 1],
        (1..=MAX_HEADS as i64 + 1).collect(),
    ] {
        assert!(Query::Heads(7, ids).encode(t).is_err());
    }
    let ids = [2, 3, 4];
    let mut request = Query::Heads(7, ids.to_vec()).encode(t)?.to_vec();
    request.pop();
    assert!(Query::decode(&request).is_err());
    let heads = Heads::from([(2, 0), (4, 77)]);
    let mut reply = heads_reply(7, &ids, &heads)?;
    assert_eq!(decode_heads(&reply, 7, &ids)?, heads);
    assert!(decode_heads(&reply, 8, &ids).is_err());
    assert!(decode_heads(&reply, 7, &[2, 3, 5]).is_err());
    for n in 0..reply.len() {
        assert!(decode_heads(&reply[..n], 7, &ids).is_err());
    }
    reply.push(0);
    assert!(decode_heads(&reply, 7, &ids).is_err());
    Ok(())
}

use crate::timeline::{ProjectedReceipt, ReceiptDecision};

pub fn receipt_reply(
    sender: i64,
    device: &str,
    local: u64,
    row: Option<ProjectedReceipt>,
) -> Vec<u8> {
    let mut b = BytesMut::with_capacity(54 + device.len());
    b.put_u8(1);
    b.put_i64(sender);
    b.put_u64(local);
    b.put_u8(device.len() as u8);
    b.put_slice(device.as_bytes());
    match row {
        None => b.put_u8(0),
        Some(r) => {
            b.put_u8(match r.decision {
                ReceiptDecision::Accepted => 1,
                ReceiptDecision::Transformed => 2,
                ReceiptDecision::Rejected => 3,
            });
            b.put_i64(r.channel);
            b.put_u8(r.kind);
            b.put_i64(r.message);
            b.put_i64(r.pts);
            b.put_i64(r.timestamp);
            b.put_u8(r.live as u8);
        }
    }
    b.to_vec()
}

fn decode_receipt(
    data: &[u8],
    sender: i64,
    device: &str,
    local: u64,
) -> Result<Option<ProjectedReceipt>> {
    let mut r = Reader(data);
    ensure!(
        r.byte()? == 1
            && r.number()? == sender
            && r.number()? as u64 == local
            && r.byte()? as usize == device.len()
            && r.take(device.len())? == device.as_bytes(),
        "wrong receipt key"
    );
    let decision = match r.byte()? {
        0 if r.0.is_empty() => return Ok(None),
        1 => ReceiptDecision::Accepted,
        2 => ReceiptDecision::Transformed,
        3 => ReceiptDecision::Rejected,
        _ => bail!("invalid receipt decision"),
    };
    let row = ProjectedReceipt {
        channel: r.number()?,
        kind: r.byte()?,
        message: r.number()?,
        pts: r.number()?,
        timestamp: r.number()?,
        live: r.flag()?,
        decision,
    };
    ensure!(
        row.channel > 0 && row.message > 0 && row.pts > 0 && r.0.is_empty(),
        "invalid receipt"
    );
    Ok(Some(row))
}

impl Remote<'_> {
    pub async fn confirm_send(&self, proof: SendProof) -> Result<bool> {
        let reply = self.view.moderation_call(Query::ConfirmSend(proof), self.trace).await?;
        match reply.as_ref() {
            [1, 0] => Ok(false),
            [1, 1, echo @ ..] if echo == proof.frame() => Ok(true),
            _ => bail!("invalid send confirmation"),
        }
    }

    pub async fn submit_receipt(
        &self,
        sender: i64,
        device: &str,
        local: u64,
    ) -> Result<Option<ProjectedReceipt>> {
        let reply = self
            .view
            .moderation_call(Query::SubmitReceipt(sender, device, local), self.trace)
            .await?;
        let result = decode_receipt(&reply, sender, device, local)?;
        ensure!(result.is_none_or(|row| !row.live), "unexpected live submit receipt");
        Ok(result)
    }

    pub async fn projected_receipt(
        &self,
        sender: i64,
        device: &str,
        local: u64,
    ) -> Result<Option<ProjectedReceipt>> {
        let reply = self
            .view
            .moderation_call(Query::Receipt(sender, device, local), self.trace)
            .await?;
        decode_receipt(&reply, sender, device, local)
    }
}

#[test]
fn receipt_identity_and_framing() -> Result<()> {
    let t = Token {
        epoch: Uuid::new_v4(),
        boot: Uuid::new_v4(),
        lease: Uuid::new_v4(),
        generation: 1,
    };
    let proof = SendProof {
        sender: 7, version: 1, local: u64::MAX, device: Uuid::new_v4(),
        message: 9, pts: 3, event: 19, channel: 11, timestamp: 61,
    };
    let mut data = Query::ConfirmSend(proof).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&data)?.1, Query::ConfirmSend(p) if p == proof));
    assert!(Query::decode(&data[..data.len()-1]).is_err());
    data.push(0);
    assert!(Query::decode(&data).is_err());
    assert!(Query::ConfirmSend(SendProof { event: 0, ..proof }).encode(t).is_err());
    let legacy = Query::LegacyReceipt(7, "phone", u64::MAX).encode(t)?;
    assert!(matches!(Query::decode(&legacy)?.1, Query::LegacyReceipt(7, "phone", u64::MAX)));
    assert!(Query::LegacyReceipt(7, "phone", 0).encode(t).is_err());
    assert!(Query::LegacyReceipt(7, "", 1).encode(t).is_err());
    let standalone = Query::SubmitReceipt(7, "phone", u64::MAX).encode(t)?;
    assert!(matches!(Query::decode(&standalone)?.1, Query::SubmitReceipt(7, "phone", u64::MAX)));
    assert!(Query::SubmitReceipt(7, "phone", 0).encode(t).is_err());
    assert!(Query::SubmitReceipt(7, "", 1).encode(t).is_err());
    assert!(Query::SubmitReceipt(7, "a\0b", 1).encode(t).is_err());
    let q = Query::Receipt(7, "phone", u64::MAX).encode(t)?;
    assert!(matches!(
        Query::decode(&q)?.1,
        Query::Receipt(7, "phone", u64::MAX)
    ));
    assert!(Query::Receipt(7, "phone", 0).encode(t).is_err());
    assert!(Query::Receipt(7, "", 1).encode(t).is_err());
    assert!(Query::Receipt(7, &"x".repeat(87), 1).encode(t).is_err());
    let row = ProjectedReceipt {
        channel: 3,
        kind: 2,
        message: 99,
        pts: 8,
        timestamp: 16,
        decision: ReceiptDecision::Accepted,
        live: true,
    };
    for expected in [None, Some(row)] {
        let mut b = receipt_reply(7, "phone", u64::MAX, expected);
        assert_eq!(decode_receipt(&b, 7, "phone", u64::MAX)?, expected);
        assert!(decode_receipt(&b, 8, "phone", u64::MAX).is_err());
        assert!(decode_receipt(&b, 7, "other", u64::MAX).is_err());
        assert!(decode_receipt(&b, 7, "phone", 1).is_err());
        for n in 0..b.len() {
            assert!(decode_receipt(&b[..n], 7, "phone", u64::MAX).is_err());
        }
        b.push(0);
        assert!(decode_receipt(&b, 7, "phone", u64::MAX).is_err());
    }
    Ok(())
}

use crate::timeline::{LegacyReceipt, WireReceipt};

pub fn wire_reply(sender: i64, device: &str, local: u64, row: Option<WireReceipt>) -> Vec<u8> {
    let mut b = vec![25];
    match row {
        Some(WireReceipt::Legacy(r)) => {
            b.extend(receipt_reply(sender, device, local, None));
            for value in [r.channel, r.message, r.pts] {
                b.extend_from_slice(&value.to_be_bytes());
            }
            b[0] = 26;
        }
        Some(WireReceipt::Registry(r)) => b.extend(receipt_reply(sender, device, local, Some(r))),
        None => b.extend(receipt_reply(sender, device, local, None)),
    }
    b
}

fn decode_wire(data: &[u8], sender: i64, device: &str, local: u64) -> Result<Option<WireReceipt>> {
    let mut r = Reader(data);
    match r.byte()? {
        25 => return Ok(decode_receipt(r.0, sender, device, local)?.map(WireReceipt::Registry)),
        26 => (),
        _ => anyhow::bail!("invalid wire receipt"),
    }
    let key = r.take(19 + device.len())?;
    ensure!(
        decode_receipt(key, sender, device, local)?.is_none(),
        "wrong legacy key"
    );
    let row = LegacyReceipt {
        channel: r.number()?,
        message: r.number()?,
        pts: r.number()?,
    };
    ensure!(
        row.channel > 0 && row.message > 0 && row.pts >= 0 && r.0.is_empty(),
        "invalid legacy receipt"
    );
    Ok(Some(WireReceipt::Legacy(row)))
}

fn decode_legacy(data: &[u8], sender: i64, device: &str, local: u64) -> Result<Option<LegacyReceipt>> {
    match decode_wire(data, sender, device, local)? {
        Some(WireReceipt::Legacy(row)) => Ok(Some(row)),
        Some(WireReceipt::Registry(_)) => bail!("registry receipt for legacy key"),
        None => Ok(None),
    }
}

impl Remote<'_> {
    pub async fn legacy_receipt(
        &self,
        sender: i64,
        device: &str,
        local: u64,
    ) -> Result<Option<LegacyReceipt>> {
        let reply = self.view
            .moderation_call(Query::LegacyReceipt(sender, device, local), self.trace)
            .await?;
        decode_legacy(&reply, sender, device, local)
    }

    pub async fn wire_receipt(
        &self,
        sender: i64,
        device: &str,
        local: u64,
    ) -> Result<Option<WireReceipt>> {
        let reply = self
            .view
            .moderation_call(Query::WireReceipt(sender, device, local), self.trace)
            .await?;
        decode_wire(&reply, sender, device, local)
    }
}

#[test]
fn legacy_receipt_is_bound_to_wire_identity() -> Result<()> {
    let row = LegacyReceipt {
        channel: 1,
        message: 2,
        pts: 0,
    };
    let mut b = wire_reply(7, "phone", u64::MAX, Some(WireReceipt::Legacy(row)));
    assert_eq!(decode_legacy(&b, 7, "phone", u64::MAX)?, Some(row));
    assert!(decode_legacy(&wire_reply(7, "phone", 1, None), 7, "phone", 1)?.is_none());
    let registry = ProjectedReceipt {
        channel: 1, kind: 2, message: 2, pts: 1, timestamp: 1,
        decision: ReceiptDecision::Accepted, live: true,
    };
    let wrong = wire_reply(7, "phone", 1, Some(WireReceipt::Registry(registry)));
    assert!(decode_legacy(&wrong, 7, "phone", 1).is_err());
    assert_eq!(
        decode_wire(&b, 7, "phone", u64::MAX)?,
        Some(WireReceipt::Legacy(row))
    );
    for n in 0..b.len() {
        assert!(decode_wire(&b[..n], 7, "phone", u64::MAX).is_err());
    }
    assert!(decode_receipt(&b, 7, "phone", u64::MAX).is_err());
    assert!(decode_wire(&b, 8, "phone", u64::MAX).is_err());
    assert!(decode_wire(&b, 7, "other", u64::MAX).is_err());
    assert!(decode_wire(&b, 7, "phone", 1).is_err());
    b.push(0);
    assert!(decode_wire(&b, 7, "phone", u64::MAX).is_err());
    Ok(())
}

// Missing is an authenticated answer. A refusal or truncated frame must
// never look like a first login that may create a new device.
pub fn device_session_reply(user: i64, device: Uuid, row: Option<(i64, i16)>) -> Vec<u8> {
    let mut data = Vec::with_capacity(35);
    data.push(u8::from(row.is_some()));
    data.extend_from_slice(&user.to_be_bytes());
    data.extend_from_slice(device.as_bytes());
    if let Some((version, state)) = row {
        data.extend_from_slice(&version.to_be_bytes());
        data.extend_from_slice(&state.to_be_bytes());
    }
    data
}

fn decode_device_session(data: &[u8], user: i64, device: Uuid) -> Result<Option<(i64, i16)>> {
    let mut r = Reader(data);
    let present = r.byte()?;
    ensure!(r.number()? == user && r.id()? == device, "session identity mismatch");
    match (present, r.0.len()) {
        (0, 0) => Ok(None),
        (1, 10) => {
            let version = r.number()?;
            ensure!(version > 0, "invalid session version");
            Ok(Some((version, i16::from_be_bytes(r.take(2)?.try_into()?))))
        }
        _ => bail!("invalid session response"),
    }
}

#[test]
fn device_session_binds_owner_device_and_presence() -> Result<()> {
    let device = Uuid::new_v4();
    let t = Token { epoch: Uuid::new_v4(), boot: Uuid::new_v4(), lease: Uuid::new_v4(), generation: 1 };
    let mut query = Query::DeviceSession(7, device).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&query)?.1, Query::DeviceSession(7, d) if d == device));
    query.push(0);
    assert!(Query::decode(&query).is_err());
    assert!(Query::DeviceSession(0, device).encode(t).is_err());
    assert!(Query::DeviceSession(7, Uuid::nil()).encode(t).is_err());
    for row in [None, Some((9, 0)), Some((11, 4))] {
        let mut data = device_session_reply(7, device, row);
        assert_eq!(decode_device_session(&data, 7, device)?, row);
        assert!(decode_device_session(&data, 8, device).is_err());
        assert!(decode_device_session(&data, 7, Uuid::new_v4()).is_err());
        for end in 0..data.len() {
            assert!(decode_device_session(&data[..end], 7, device).is_err());
        }
        data.push(0);
        assert!(decode_device_session(&data, 7, device).is_err());
    }
    Ok(())
}

#[test]
fn message_stats_frame() -> Result<()> {
    let token = Token { epoch: Uuid::new_v4(), boot: Uuid::new_v4(), lease: Uuid::new_v4(), generation: 1 };
    let diff = Query::Difference(b"test").encode(token)?;
    assert!(matches!(Query::decode(&diff)?, (_, Query::Difference(b"test"))));
    assert!(Query::Difference(&[]).encode(token).is_err());
    let page = Query::HistoryPage(&[1; 27]).encode(token)?;
    assert!(matches!(Query::decode(&page)?, (_, Query::HistoryPage(data)) if data == [1; 27]));
    assert!(Query::decode(&page[..page.len()-1]).is_err());
    let frame = Query::HistorySearch(b"search").encode(token)?;
    assert!(matches!(Query::decode(&frame)?, (_, Query::HistorySearch(b"search"))));
    assert!(Query::decode(&frame[..frame.len()-6]).is_err());
    assert!(Query::HistorySearch(&[0; 513]).encode(token).is_err());
    for regional in [false, true] {
        let data = Query::Presence(b"test", regional).encode(token)?;
        assert!(matches!(Query::decode(&data)?.1, Query::Presence(b"test", mode) if mode == regional));
        assert!(Query::decode(&data[..data.len()-1]).is_err());
        assert!(Query::Presence(&vec![0; MAX_CHANGE+1], regional).encode(token).is_err());
    }
    let data = Query::MessageStats.encode(token)?;
    assert_eq!(data.last(), Some(&70));
    assert!(matches!(Query::decode(&data)?, (_, Query::MessageStats)));
    let mut invalid = data.to_vec();
    invalid.push(0);
    assert!(Query::decode(&invalid).is_err());
    Ok(())
}

#[test]
fn join_commands_have_distinct_fixed_width_frames() -> Result<()> {
    let token = Token { epoch: Uuid::new_v4(), boot: Uuid::new_v4(), lease: Uuid::new_v4(), generation: 1 };
    for plan in [false, true] {
        let data = Query::GroupJoin([3, 4, 5], plan).encode(token)?;
        assert_eq!(data[data.len()-25], if plan { 69 } else { 68 });
        assert_eq!(&data[data.len()-8..], &5i64.to_be_bytes());
        assert!(matches!(Query::decode(&data)?, (_, Query::GroupJoin([3,4,5], mode)) if mode==plan));
        assert!(Query::decode(&data[..data.len()-1]).is_err());
        let mut malformed = data.to_vec();
        malformed.push(0);
        assert!(Query::decode(&malformed).is_err());
        malformed.pop();
        malformed[data.len()-8..].fill(0);
        assert!(Query::decode(&malformed).is_err());
        assert!(Query::GroupJoin([-1, 4, 5], plan).encode(token).is_err());
    }
    Ok(())
}

#[test]
fn refresh_frame_bounds_and_methods() -> Result<()> {
    let token = Token { epoch: Uuid::new_v4(), boot: Uuid::new_v4(), lease: Uuid::new_v4(), generation: 1 };
    for method in 98..=100 {
        let data = vec![7; 16384];
        let mut frame = Query::Refresh(&data, method).encode(token)?.to_vec();
        assert!(matches!(Query::decode(&frame)?.1, Query::Refresh(bytes, kind) if kind == method && bytes == data));
        frame.push(0);
        assert!(Query::decode(&frame).is_err());
        assert!(Query::Refresh(&[], method).encode(token).is_err());
    }
    assert!(Query::Refresh(&[0], 97).encode(token).is_err());
    assert!(Query::Refresh(&[0], 101).encode(token).is_err());
    Ok(())
}

#[test]
fn advance_read_frames_check_scope_and_clipping() -> Result<()> {
    let t = Token { epoch: Uuid::new_v4(), boot: Uuid::new_v4(), lease: Uuid::new_v4(), generation: 1 };
    for bad in [[0,2,3,1],[1,-2,3,1],[1,2,0,0],[1,2,3,-1],[1,2,3,4]] {
        assert!(Query::AdvanceRead(bad).encode(t).is_err());
    }
    for accepted in [0, 2, 3] {
        let ids = [1,2,3,accepted];
        let mut b = Query::AdvanceRead(ids).encode(t)?.to_vec();
        assert!(matches!(Query::decode(&b)?.1, Query::AdvanceRead(v) if v == ids));
        assert!(Query::decode(&b[..b.len()-1]).is_err());
        b.push(0);
        assert!(Query::decode(&b).is_err());
    }
    Ok(())
}
