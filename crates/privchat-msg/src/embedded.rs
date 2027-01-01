//! Embedded Logic decodes the typed record once. Msg interprets the Raft
//! context and owns route validation for both deployment modes.
use crate::{
    config::Config,
    projector::{Decode, Journal},
    routing::projection_write,
};
use anyhow::Result;
use privchat_internal::ports::{EmbeddedImage, RouteWrite};
use std::marker::PhantomData;

pub struct Decoder<J, I>(PhantomData<(J, I)>);

impl<J: Journal + 'static, I: EmbeddedImage> Decode for Decoder<J, I> {
    type Journal = J;
    type Image = I;

    fn noop() -> I {
        I::rejected()
    }
    fn decode(bytes: Vec<u8>) -> Result<I> {
        I::decode_wal(&bytes)
    }
    fn boundary(image: &I) -> bool {
        image.batch_boundary()
    }
    fn route(config: &Config, ctx: &[u8], image: &I) -> Result<RouteWrite> {
        projection_write(config, ctx, image.projection_partition(config.groups == 1)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{log_context::DATA, storage::Reader};

    struct Record(Option<u8>);
    impl EmbeddedImage for Record {
        fn rejected() -> Self {
            Self(None)
        }
        fn decode_wal(data: &[u8]) -> Result<Self> {
            let [key] = data else {
                anyhow::bail!("invalid record")
            };
            Ok(Self(Some(*key)))
        }
        fn batch_boundary(&self) -> bool {
            self.0 == Some(0)
        }
        fn projection_partition(&self, single_group: bool) -> Result<Option<usize>> {
            anyhow::ensure!(self.0 != Some(255), "invalid key");
            Ok(self
                .0
                .map(|key| if single_group { 0 } else { key as usize }))
        }
    }

    #[test]
    fn embedded_records_preserve_boundary_route_and_errors() -> Result<()> {
        type D = Decoder<Reader, Record>;
        let mut config = Config {
            cluster: "test".into(),
            region: "local".into(),
            node_id: 1,
            dir: Default::default(),
            peers: vec![],
            checkpoint_entries: 100,
            pressure: Default::default(),
            archive_dir: None,
            groups: 2,
            group: 1,
        };
        let ctx = [DATA, &7i64.to_be_bytes()].concat();
        assert!(matches!(
            D::route(&config, &ctx, &D::noop())?,
            RouteWrite::None
        ));
        assert!(D::boundary(&D::decode(vec![0])?));
        let record = D::decode(vec![5])?;
        assert!(!D::boundary(&record));
        assert!(matches!(
            D::route(&config, &ctx, &record)?,
            RouteWrite::Check {
                partition: 5,
                epoch: 7
            }
        ));
        assert!(D::route(&config, b"bad", &record).is_err());
        assert!(D::route(&config, &ctx, &D::decode(vec![255])?).is_err());
        assert!(D::decode(vec![]).is_err());
        config.groups = 1;
        config.group = 0;
        assert!(matches!(D::route(&config, &[], &record)?, RouteWrite::None));
        Ok(())
    }
}
