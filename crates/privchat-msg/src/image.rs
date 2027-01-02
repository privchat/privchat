//! Decode the common WAL records without linking the application. The local
//! projector still receives typed domain objects. A remote projector takes
//! ownership of the bytes verified by the reader and Logic decodes them.
use crate::{
    config::{channel_partition, Config},
    projector::{Decode, Journal},
    routing::projection_write,
    storage::Effects,
};
use anyhow::{Context, Result};
use privchat_internal::ports::{ProjectionWire, RouteWrite};
use privchat_internal::{
    channel_record, group_record, identity_record, relationship_record, session_record,
};
use std::marker::PhantomData;

pub struct Placement {
    pub partition: usize,
    pub delivery: bool,
    pub scope: Option<(u64, u64)>,
}

/// Resolve validated WAL operations without the application or a database.
/// Serde also recognizes archived spellings with whitespace and escapes.
pub fn placement(bytes: &[u8]) -> Result<Placement> {
    let operation: Operation = serde_json::from_slice(bytes)?;
    let delivery = matches!(operation, Operation::Delivered(_));
    if let Operation::V1(event) = &operation {
        if let Some((channel, sender)) = event.message_scope() {
            // message_scope validates the whole event on success.
            return Ok(Placement {
                partition: channel_partition(channel),
                delivery: false,
                scope: Some((channel, sender)),
            });
        }
    }
    let (_, metadata) = inspect(operation)?;
    Ok(Placement {
        partition: metadata.partition.unwrap_or(0),
        delivery,
        scope: None,
    })
}

pub struct Metadata {
    pub partition: Option<usize>,
    pub boundary: bool,
}

#[derive(serde::Deserialize)]
enum Operation {
    V1(Box<privchat_internal::timeline::Event>),
    Delivered(privchat_internal::timeline::MessageDeliveryReceiptRecord),
    Relationship(Box<relationship_record::Relationship>),
    Device(Box<session_record::device::DeviceChange>),
    LoginAudit(Box<session_record::LoginAudit>),
    Push(Box<session_record::push::Push>),
    Account(Box<identity_record::Account>),
    PlatformSearch {
        // Msg verifies the wire type. Logic consumes the value during projection.
        #[serde(rename = "enabled")]
        _enabled: bool,
        at: i64,
    },
    Refresh(Box<identity_record::Refresh>),
    Mute {
        channel: i64,
        #[serde(rename = "user")]
        _user: i64,
        #[serde(rename = "until")]
        _until: Option<i64>,
        #[serde(rename = "ts")]
        _ts: i64,
    },
    Membership(Box<group_record::Membership>),
    GroupProfile(Box<group_record::GroupProfile>),
    GroupJoinNotice(Box<group_record::GroupJoinNotice>),
    CreateGroup(Box<channel_record::CreateGroup>),
    BotFollow(Box<channel_record::BotFollow>),
    CreateDirect(channel_record::CreateDirect),
    RepairDirect(channel_record::RepairDirect),
    Preference(channel_record::Preference),
    ReadCursor(privchat_internal::timeline::ReadCursor),
    SendDenied {
        channel: i64,
        sender: i64,
        membership_version: i64,
    },
    Rejected,
}

pub(crate) fn message_identity(bytes: &[u8]) -> Result<Option<(i64, i64, i64)>> {
    let Operation::V1(event) = serde_json::from_slice(bytes)? else {
        return Ok(None);
    };
    event.validate()?;
    if event.message.is_none() {
        return Ok(None);
    }
    let (channel, pts) = event.position().context("missing admission position")?;
    let id = event.commit["server_msg_id"].as_i64().context("missing admission message")?;
    Ok(Some((channel, id, pts)))
}

pub fn common(bytes: &[u8]) -> Result<(Effects, Metadata)> {
    inspect(serde_json::from_slice(bytes)?)
}

fn inspect(operation: Operation) -> Result<(Effects, Metadata)> {
    let mut boundary = false;
    let mut position = None;
    // Only ordinary sends and receipts may bypass projection. A bundled
    // policy notice advances the timeline but still fences dependent reads.
    let mut requires_projection = true;
    let channel = match operation {
        Operation::V1(event) => {
            event.validate()?;
            position = event.position();
            requires_projection =
                event.message.is_none() || event.revoke.is_some() || event.rename.is_some();
            Some(
                event.commit["channel_id"]
                    .as_u64()
                    .context("missing channel")?,
            )
        }
        Operation::Delivered(receipt) => {
            receipt.validate()?;
            requires_projection = false;
            Some(receipt.channel_id)
        }
        Operation::Relationship(change) => {
            change.validate()?;
            Some(change.key())
        }
        Operation::Device(device) => {
            device.validate()?;
            Some(device.user() as u64)
        }
        Operation::LoginAudit(audit) => {
            audit.validate()?;
            Some(audit.user() as u64)
        }
        Operation::Push(push) => {
            push.validate()?;
            Some(push.user() as u64)
        }
        Operation::PlatformSearch { at, .. } => {
            anyhow::ensure!(at > 0, "invalid platform setting timestamp");
            boundary = true;
            Some(0)
        }
        Operation::Account(account) => {
            account.validate()?;
            // Unique names can be released and reused by different users.
            // Preserve the shared account partition and end the projection batch.
            boundary = true;
            Some(0)
        }
        Operation::Refresh(refresh) => {
            refresh.validate()?;
            Some(refresh.user() as u64)
        }
        Operation::Mute { channel, .. } => Some(u64::try_from(channel)?),
        Operation::Membership(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Operation::GroupProfile(profile) => {
            profile.validate()?;
            position = profile.position();
            Some(profile.channel as u64)
        }
        Operation::GroupJoinNotice(joined) => {
            joined.validate()?;
            position = joined.notice.position();
            Some(joined.membership.channel as u64)
        }
        Operation::CreateGroup(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Operation::BotFollow(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Operation::CreateDirect(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Operation::RepairDirect(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Operation::Preference(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Operation::ReadCursor(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Operation::SendDenied {
            channel,
            sender,
            membership_version,
        } => {
            privchat_internal::timeline::validate_send_denied(channel, sender, membership_version)?;
            Some(channel as u64)
        }
        Operation::Rejected => None,
    };
    Ok((
        Effects {
            position,
            requires_projection,
        },
        Metadata {
            partition: channel.map(channel_partition),
            boundary,
        },
    ))
}

pub struct Record {
    bytes: Vec<u8>,
    metadata: Metadata,
}

impl ProjectionWire for Record {
    fn into_wire(self) -> Result<Vec<u8>> {
        Ok(self.bytes)
    }
}

pub struct RemoteDecoder<J>(PhantomData<J>);

impl<J: Journal + 'static> Decode for RemoteDecoder<J> {
    type Journal = J;
    type Image = Record;

    fn noop() -> Record {
        Record {
            bytes: br#""Rejected""#.to_vec(),
            metadata: Metadata {
                partition: None,
                boundary: false,
            },
        }
    }

    fn decode(bytes: Vec<u8>) -> Result<Record> {
        let (_, metadata) = common(&bytes)?;
        Ok(Record { bytes, metadata })
    }

    fn boundary(image: &Record) -> bool {
        image.metadata.boundary
    }

    fn route(config: &Config, ctx: &[u8], image: &Record) -> Result<RouteWrite> {
        projection_write(config, ctx, image.metadata.partition)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::suffix::Timeline;
    use crate::storage::Reader;
    type Decoder = RemoteDecoder<Reader>;

    #[test]
    fn bot_follow_is_bound_to_the_direct_partition() -> Result<()> {
        let raw = br#"{"BotFollow":{"user":9,"bot":12,"channel":45,"id":4,"at":10,"follow":false,"previous":[1,45],"direct":"Existing"}}"#;
        let (effects,meta)=common(raw)?;
        assert!(effects.requires_projection && effects.position.is_none());
        assert_eq!(meta.partition,Some(channel_partition(45)));
        assert_eq!(Decoder::decode(raw.to_vec())?.into_wire()?,raw);
        let mut bad: serde_json::Value=serde_json::from_slice(raw)?;
        bad["BotFollow"]["previous"][1]=46.into();
        assert!(common(&serde_json::to_vec(&bad)?).is_err());
        Ok(())
    }

    #[test]
    fn search_policy_requires_projection_and_no_pts() -> Result<()> {
        let raw = br#"{"PlatformSearch":{"enabled":false,"at":7}}"#;
        let (effects, meta) = common(raw)?;
        assert!(effects.requires_projection && effects.position.is_none());
        assert!(meta.boundary);
        assert_eq!(meta.partition, Some(channel_partition(0)));
        assert_eq!(Decoder::decode(raw.to_vec())?.into_wire()?, raw);
        assert!(common(br#"{"PlatformSearch":{"enabled":true,"at":0}}"#).is_err());
        assert!(common(br#"{"PlatformSearch":{"at":1}}"#).is_err());
        Ok(())
    }

    #[test]
    fn pair_replay_preserves_legacy_tags_and_rejects_cross_pair_rows() -> Result<()> {
        let raw = br#" { "Relationship" : {"pair":[7,9],"before":{"friends":[],"blocks":[]},"after":{"friends":[],"blocks":[{"user_id":7,"blocked_user_id":9,"created_at":2}]}}}"#;
        let route = placement(raw)?;
        let key = 7u64.wrapping_mul(0x9e3779b97f4a7c15) ^ 9;
        assert_eq!(route.partition, channel_partition(key));
        let (effects, meta) = common(raw)?;
        assert!(effects.requires_projection && effects.position.is_none());
        assert_eq!(meta.partition, Some(route.partition));
        assert_eq!(Decoder::decode(raw.to_vec())?.into_wire()?, raw);
        let mut bad: serde_json::Value = serde_json::from_slice(raw)?;
        bad["Relationship"]["after"]["blocks"][0]["blocked_user_id"] = 10.into();
        let data = serde_json::to_vec(&bad)?;
        assert!(placement(&data).is_err());
        assert!(Decoder::decode(data).is_err());
        Ok(())
    }

    #[test]
    fn cursor_and_refusal_require_projection_without_consuming_pts() -> Result<()> {
        for bytes in [
            br#"{"ReadCursor":{"channel":7,"reader":3,"previous":1,"pts":2,"head":4,"unread":2,"version":2,"ts":1}}"#.as_slice(),
            br#"{"SendDenied":{"channel":7,"sender":3,"membership_version":0}}"#,
            br#""Rejected""#,
        ] {
            let (effects, metadata) = common(bytes)?;
            assert!(effects.requires_projection && effects.position.is_none());
            assert_eq!(metadata.partition, (bytes != br#""Rejected""#).then(|| channel_partition(7)));
            assert!(serde_json::from_slice::<Timeline>(bytes).is_err());
            assert_eq!(Decoder::decode(bytes.to_vec())?.into_wire()?, bytes);
        }
        for bytes in [
            br#"{"ReadCursor":{"channel":7,"reader":3,"previous":2,"pts":2,"head":4,"unread":2,"version":2,"ts":1}}"#.as_slice(),
            br#"{"SendDenied":{"channel":7,"sender":0,"membership_version":0}}"#,
            br#"{"SendDenied":{"channel":7,"sender":3,"membership_version":-1}}"#,
        ] {
            assert!(common(bytes).is_err());
        }
        Ok(())
    }

    #[test]
    fn session_operations_validate_on_the_owner_partition() -> Result<()> {
        let records = [
            (br#"{"Device":{"user":7,"changes":[[null,{"device_id":"f080608d-21e3-413f-8cf2-81d52aae306a","device_type":"ios","created_at":3,"session_version":1,"session_state":0}]]}}"#.as_slice(), "session_version", 1),
            (br#"{"LoginAudit":{"Notified":{"user":7,"id":1,"method":"notify","at":5}}}"#.as_slice(), "at", 5),
            (br#"{"Push":{"Device":{"user":7,"key":"phone","previous":[1,2],"next":null}}}"#.as_slice(), "previous", 2),
            (br#"{"Push":{"Preference":{"user":7,"value":{},"version":1,"updated":2}}}"#.as_slice(), "version", 1),
        ];
        for (raw, field, value) in records {
            let route = placement(raw)?;
            assert_eq!(route.partition, channel_partition(7));
            assert!(!route.delivery && route.scope.is_none());
            let (effects, meta) = common(raw)?;
            assert!(effects.requires_projection && effects.position.is_none());
            assert_eq!(meta.partition, Some(route.partition));
            assert!(!meta.boundary);
            assert_eq!(Decoder::decode(raw.to_vec())?.into_wire()?, raw);
            let mut bad: serde_json::Value = serde_json::from_slice(raw)?;
            let number = match field {
                "session_version" => &mut bad["Device"]["changes"][0][1][field],
                "at" => &mut bad["LoginAudit"]["Notified"][field],
                "previous" => &mut bad["Push"]["Device"][field][1],
                _ => &mut bad["Push"]["Preference"][field],
            };
            assert_eq!(*number, value);
            *number = 0.into();
            let data = serde_json::to_vec(&bad)?;
            assert!(placement(&data).is_err());
            assert!(Decoder::decode(data).is_err());
        }
        Ok(())
    }

    #[test]
    fn identity_and_mute_keep_their_projection_boundaries() -> Result<()> {
        let account = br#"{"Account":{"user":31,"previous":1,"fields":{"sync_version":2}}}"#;
        let refresh = br#"{"Refresh":{"user":31,"at":3,"prior":null,"id":"f080608d-21e3-413f-8cf2-81d52aae306a","affected":1,"change":{"Used":{"jti":"x"}}}}"#;
        let mute = br#"{"Mute":{"channel":22,"user":31,"until":null,"ts":2}}"#;
        for (bytes, key, boundary) in [
            (account.as_slice(), 0, true),
            (refresh.as_slice(), 31, false),
            (mute.as_slice(), 22, false),
        ] {
            let route = placement(bytes)?;
            assert_eq!(route.partition, channel_partition(key));
            let (effects, meta) = common(bytes)?;
            assert!(effects.requires_projection && effects.position.is_none());
            assert_eq!(meta.partition, Some(route.partition));
            let decoded = Decoder::decode(bytes.to_vec())?;
            assert_eq!(Decoder::boundary(&decoded), boundary);
            assert_eq!(decoded.into_wire()?, bytes);
        }
        for (bytes, tag, field, value) in [
            (account.as_slice(), "Account", "previous", 2),
            (refresh.as_slice(), "Refresh", "affected", 2),
            (mute.as_slice(), "Mute", "channel", -1),
        ] {
            let mut invalid: serde_json::Value = serde_json::from_slice(bytes)?;
            invalid[tag][field] = value.into();
            let data = serde_json::to_vec(&invalid)?;
            assert!(placement(&data).is_err());
            assert!(Decoder::decode(data).is_err());
        }
        Ok(())
    }

    #[test]
    fn membership_legacy_versions_and_role_fences() -> Result<()> {
        let old = br#"{"Membership":{"channel":17,"user":22,"ts":1000,"version":5,"pts":8,"owner":11,"prior_role":2,"change":"Leave"}}"#;
        let (effects, metadata) = common(old)?;
        assert_eq!(metadata.partition, Some(channel_partition(17)));
        assert!(effects.requires_projection && effects.position.is_none());
        assert_eq!(Decoder::decode(old.to_vec())?.into_wire()?, old);
        let mut value: serde_json::Value = serde_json::from_slice(old)?;
        value["Membership"]["prior_role"] = 0.into();
        let invalid = serde_json::to_vec(&value)?;
        assert!(placement(&invalid).is_err());
        assert!(Decoder::decode(invalid).is_err());
        Ok(())
    }

    #[test]
    fn channel_commands_are_validated_without_a_domain_decoder() -> Result<()> {
        let invalid = [
            ("member_versions", serde_json::json!([3, 3])),
            ("versions", serde_json::json!([1, 3, 2])),
            ("versions", serde_json::json!([0, 0])),
            ("op", serde_json::json!(7)),
        ];
        let records = include_str!("../tests/fixtures/channel-records.jsonl");
        assert_eq!(records.lines().count(), invalid.len());
        for (line, (field, value)) in records.lines().zip(invalid) {
            let bytes = line.as_bytes();
            let route = placement(bytes)?;
            assert_eq!(route.partition, channel_partition(7));
            assert!(!route.delivery && route.scope.is_none());
            let (effects, meta) = common(bytes)?;
            assert!(effects.requires_projection && effects.position.is_none());
            assert_eq!(meta.partition, Some(route.partition));
            assert!(!meta.boundary);
            assert!(serde_json::from_slice::<Timeline>(bytes).is_err());
            assert_eq!(Decoder::decode(bytes.to_vec())?.into_wire()?, bytes);
            let mut bad: serde_json::Value = serde_json::from_slice(bytes)?;
            bad.as_object_mut().unwrap().values_mut().next().unwrap()[field] = value;
            let data = serde_json::to_vec(&bad)?;
            assert!(placement(&data).is_err());
            assert!(common(&data).is_err());
            assert!(Decoder::decode(data).is_err());
        }
        Ok(())
    }

    #[test]
    fn remote_projection_preserves_the_validated_allocation() -> Result<()> {
        let bytes = br#"{"Delivered":{ "server_message_id":11,"channel_id":7,"sender_id":1,"recipient_user_id":2,"ack_session_id":42,"delivered_at":12}}"#;
        let input = bytes.to_vec();
        let allocation = input.as_ptr();
        let record = Decoder::decode(input)?;
        assert_eq!(record.metadata.partition, Some(channel_partition(7)));
        assert!(!Decoder::boundary(&record));
        let output = record.into_wire()?;
        assert_eq!(output.as_ptr(), allocation);
        assert_eq!(output, bytes);
        assert_eq!(Decoder::noop().into_wire()?, br#""Rejected""#);
        assert!(Decoder::decode(br#"{"V1":{}}"#.to_vec()).is_err());
        assert!(Decoder::decode(br#"{"Unknown":1}"#.to_vec()).is_err());
        let mut invalid: serde_json::Value = serde_json::from_slice(bytes)?;
        invalid["Delivered"]["recipient_user_id"] = 1.into();
        assert!(Decoder::decode(serde_json::to_vec(&invalid)?).is_err());
        Ok(())
    }
}
