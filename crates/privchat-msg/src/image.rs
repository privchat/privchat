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
use std::marker::PhantomData;

pub struct Metadata {
    pub partition: Option<usize>,
    pub boundary: bool,
}

pub trait Business: 'static {
    fn classify(bytes: &[u8]) -> Result<Metadata>;
}

/// Only exact canonical tags take this path. An unfamiliar spelling is
/// decoded by the full application codec, never treated as a no-op.
pub fn timeline(bytes: &[u8]) -> Result<Option<(Effects, u64)>> {
    if !bytes.starts_with(br#"{"V1":"#) && !bytes.starts_with(br#"{"Delivered":"#) {
        return Ok(None);
    }
    Ok(Some(match serde_json::from_slice(bytes)? {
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
        let metadata = if let Some((_, channel)) = timeline(&bytes)? {
            Metadata {
                partition: Some(channel_partition(channel)),
                boundary: false,
            }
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
