//! Decode the common WAL records without linking the application. The local
//! projector still receives typed domain objects. A remote projector takes
//! ownership of the bytes verified by the reader and Logic decodes them.
use crate::{
    config::{channel_partition, Config},
    projector::{Decode, Journal},
    routing::projection_write,
    storage::{suffix::Timeline, Effects},
};
use anyhow::{Context, Result};
use privchat_internal::ports::{ProjectionWire, RouteWrite};
use privchat_internal::{channel_record, group_record, identity_record};
use std::marker::PhantomData;

pub struct Placement {
    pub partition: usize,
    pub delivery: bool,
    pub scope: Option<(u64, u64)>,
}

/// Only the canonical encoding takes the independent Msg path. Legacy
/// spellings and commands not yet migrated still require a domain decoder.
pub fn placement(
    bytes: &[u8],
    domain: impl FnOnce(&[u8]) -> Result<Placement>,
) -> Result<Placement> {
    if let Some(record) = decode_timeline(bytes)? {
        let (channel, delivery, scope) = match record {
            Timeline::V1(event) => {
                let scope = event.message_scope();
                if scope.is_none() {
                    event.validate()?;
                }
                (
                    event.commit["channel_id"]
                        .as_u64()
                        .context("missing channel")?,
                    false,
                    scope,
                )
            }
            Timeline::Delivered(receipt) => {
                receipt.validate()?;
                (receipt.channel_id, true, None)
            }
        };
        return Ok(Placement {
            partition: channel_partition(channel),
            delivery,
            scope,
        });
    }
    if let Some((_, metadata)) = barrier(bytes)? {
        return Ok(Placement {
            partition: metadata.partition.unwrap_or(0),
            delivery: false,
            scope: None,
        });
    }
    domain(bytes)
}

pub struct Metadata {
    pub partition: Option<usize>,
    pub boundary: bool,
}

pub trait Business: 'static {
    fn classify(bytes: &[u8]) -> Result<Metadata>;
}

/// Only exact canonical tags take this path. An unfamiliar spelling is
/// decoded by the full application codec, never treated as a no-op.
fn decode_timeline(bytes: &[u8]) -> Result<Option<Timeline>> {
    if !bytes.starts_with(br#"{"V1":"#) && !bytes.starts_with(br#"{"Delivered":"#) {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(bytes)?))
}

pub fn timeline(bytes: &[u8]) -> Result<Option<(Effects, u64)>> {
    let Some(record) = decode_timeline(bytes)? else {
        return Ok(None);
    };
    Ok(Some(match record {
        Timeline::V1(event) => {
            event.validate()?;
            (
                Effects {
                    position: event.position(),
                    requires_projection: event.message.is_none()
                        || event.revoke.is_some()
                        || event.rename.is_some(),
                },
                event.commit["channel_id"]
                    .as_u64()
                    .context("missing channel")?,
            )
        }
        Timeline::Delivered(receipt) => {
            receipt.validate()?;
            (
                Effects {
                    position: None,
                    requires_projection: false,
                },
                receipt.channel_id,
            )
        }
    }))
}

// These commands advance the policy floor. A bundled system notice also
// advances the timeline, but must never bypass the membership projection.
#[derive(serde::Deserialize)]
enum Barrier {
    Account(Box<identity_record::Account>),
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

fn barrier(bytes: &[u8]) -> Result<Option<(Effects, Metadata)>> {
    if !bytes.starts_with(br#"{"ReadCursor":"#)
        && !bytes.starts_with(br#"{"SendDenied":"#)
        && !bytes.starts_with(br#"{"CreateGroup":"#)
        && !bytes.starts_with(br#"{"CreateDirect":"#)
        && !bytes.starts_with(br#"{"RepairDirect":"#)
        && !bytes.starts_with(br#"{"Preference":"#)
        && !bytes.starts_with(br#"{"Membership":"#)
        && !bytes.starts_with(br#"{"GroupProfile":"#)
        && !bytes.starts_with(br#"{"GroupJoinNotice":"#)
        && !bytes.starts_with(br#"{"Account":"#)
        && !bytes.starts_with(br#"{"Refresh":"#)
        && !bytes.starts_with(br#"{"Mute":"#)
        && bytes != br#""Rejected""#
    {
        return Ok(None);
    }
    let mut boundary = false;
    let mut position = None;
    let channel = match serde_json::from_slice(bytes)? {
        Barrier::Account(account) => {
            account.validate()?;
            // Unique names can be released and reused by different users.
            // Preserve the shared account partition and end the projection batch.
            boundary = true;
            Some(0)
        }
        Barrier::Refresh(refresh) => {
            refresh.validate()?;
            Some(refresh.user() as u64)
        }
        Barrier::Mute { channel, .. } => Some(u64::try_from(channel)?),
        Barrier::Membership(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Barrier::GroupProfile(profile) => {
            profile.validate()?;
            position = profile.position();
            Some(profile.channel as u64)
        }
        Barrier::GroupJoinNotice(joined) => {
            joined.validate()?;
            position = joined.notice.position();
            Some(joined.membership.channel as u64)
        }
        Barrier::CreateGroup(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Barrier::CreateDirect(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Barrier::RepairDirect(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Barrier::Preference(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Barrier::ReadCursor(change) => {
            change.validate()?;
            Some(change.channel as u64)
        }
        Barrier::SendDenied {
            channel,
            sender,
            membership_version,
        } => {
            privchat_internal::timeline::validate_send_denied(channel, sender, membership_version)?;
            Some(channel as u64)
        }
        Barrier::Rejected => None,
    };
    Ok(Some((
        Effects {
            position,
            requires_projection: true,
        },
        Metadata {
            partition: channel.map(channel_partition),
            boundary,
        },
    )))
}

pub fn common(bytes: &[u8]) -> Result<Option<(Effects, Metadata)>> {
    if let Some((effects, channel)) = timeline(bytes)? {
        return Ok(Some((
            effects,
            Metadata {
                partition: Some(channel_partition(channel)),
                boundary: false,
            },
        )));
    }
    barrier(bytes)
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

pub struct RemoteDecoder<J, B>(PhantomData<(J, B)>);

impl<J: Journal + 'static, B: Business> Decode for RemoteDecoder<J, B> {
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
        let metadata = if let Some((_, metadata)) = common(&bytes)? {
            metadata
        } else {
            B::classify(&bytes)?
        };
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
    use crate::storage::Reader;
    struct NoBusiness;
    impl Business for NoBusiness {
        fn classify(_: &[u8]) -> Result<Metadata> {
            anyhow::bail!("requires domain decoder")
        }
    }
    type Decoder = RemoteDecoder<Reader, NoBusiness>;

    #[test]
    fn cursor_and_refusal_require_projection_without_consuming_pts() -> Result<()> {
        for bytes in [
            br#"{"ReadCursor":{"channel":7,"reader":3,"previous":1,"pts":2,"head":4,"unread":2,"version":2,"ts":1}}"#.as_slice(),
            br#"{"SendDenied":{"channel":7,"sender":3,"membership_version":0}}"#,
            br#""Rejected""#,
        ] {
            let (effects, metadata) = common(bytes)?.unwrap();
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
    fn identity_and_mute_keep_their_projection_boundaries() -> Result<()> {
        let account = br#"{"Account":{"user":31,"previous":1,"fields":{"sync_version":2}}}"#;
        let refresh = br#"{"Refresh":{"user":31,"at":3,"prior":null,"id":"f080608d-21e3-413f-8cf2-81d52aae306a","affected":1,"change":{"Used":{"jti":"x"}}}}"#;
        let mute = br#"{"Mute":{"channel":22,"user":31,"until":null,"ts":2}}"#;
        for (bytes, key, boundary) in [
            (account.as_slice(), 0, true),
            (refresh.as_slice(), 31, false),
            (mute.as_slice(), 22, false),
        ] {
            let route = placement(bytes, |_| panic!("unexpected business decode"))?;
            assert_eq!(route.partition, channel_partition(key));
            let (effects, meta) = common(bytes)?.unwrap();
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
            assert!(placement(&data, |_| panic!("unexpected fallback")).is_err());
            assert!(Decoder::decode(data).is_err());
        }
        Ok(())
    }

    #[test]
    fn membership_legacy_versions_and_role_fences() -> Result<()> {
        let old = br#"{"Membership":{"channel":17,"user":22,"ts":1000,"version":5,"pts":8,"owner":11,"prior_role":2,"change":"Leave"}}"#;
        let (effects, metadata) = common(old)?.unwrap();
        assert_eq!(metadata.partition, Some(channel_partition(17)));
        assert!(effects.requires_projection && effects.position.is_none());
        assert_eq!(Decoder::decode(old.to_vec())?.into_wire()?, old);
        let mut value: serde_json::Value = serde_json::from_slice(old)?;
        value["Membership"]["prior_role"] = 0.into();
        let invalid = serde_json::to_vec(&value)?;
        assert!(placement(&invalid, |_| panic!("unexpected fallback")).is_err());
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
            let route = placement(bytes, |_| panic!("called domain decoder"))?;
            assert_eq!(route.partition, channel_partition(7));
            assert!(!route.delivery && route.scope.is_none());
            let (effects, meta) = common(bytes)?.unwrap();
            assert!(effects.requires_projection && effects.position.is_none());
            assert_eq!(meta.partition, Some(route.partition));
            assert!(!meta.boundary);
            assert!(serde_json::from_slice::<Timeline>(bytes).is_err());
            assert_eq!(Decoder::decode(bytes.to_vec())?.into_wire()?, bytes);
            let mut bad: serde_json::Value = serde_json::from_slice(bytes)?;
            bad.as_object_mut().unwrap().values_mut().next().unwrap()[field] = value;
            let data = serde_json::to_vec(&bad)?;
            assert!(placement(&data, |_| panic!("invalid tag fell through")).is_err());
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
