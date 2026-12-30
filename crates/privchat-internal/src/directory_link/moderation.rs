//! Only the two point reads made during projection lag cross this link.
use super::*;
use crate::moderation::{Audience, Moderation, Target};
pub const HEADER: &[u8] = b"PC/logic/moderation/1";
pub enum Query<'a> {
    Until(i64, i64),
    Claim(i64, &'a str, u64, bool),
}
impl<'a> Query<'a> {
    pub fn encode(&self, t: Token) -> Result<Bytes> {
        let mut b = BytesMut::with_capacity(160);
        put_token(&mut b, t);
        match *self {
            Self::Until(channel, sender) => {
                b.put_u8(1);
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
        let a = r.number()?;
        let b = r.number()?;
        ensure!(a > 0, "invalid moderation subject");
        Ok((
            token,
            match kind {
                1 if b > 0 && r.0.is_empty() => Self::Until(a, b),
                2 if b != 0 => {
                    let legacy = r.flag()?;
                    ensure!(
                        (1..=86).contains(&r.0.len()) && !r.0.contains(&0),
                        "invalid device"
                    );
                    Self::Claim(a, std::str::from_utf8(r.0)?, b as u64, legacy)
                }
                _ => bail!("invalid moderation query"),
            },
        ))
    }
}
pub struct Remote<'a> {
    pub view: &'a crate::directory_agent::View,
    pub trace: Uuid,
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
impl Client {
    pub(crate) async fn moderation_request(&self, data: Bytes, trace: Uuid) -> Result<Bytes> {
        let opts = RequestOptions::new()
            .metadata(crate::trace_header::encode(HEADER, trace)?)
            .timeout(Duration::from_millis(500));
        Ok(self.0.request_with_options(data, opts).await?)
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
    let mut b = Query::Until(1, 2).encode(t)?.to_vec();
    assert!(matches!(Query::decode(&b)?.1, Query::Until(1, 2)));
    b.push(0);
    assert!(Query::decode(&b).is_err());
    Ok(())
}
