//! Bounded moderation preflight and point reads during projection lag.
use super::*;
use crate::moderation::{Action, Audience, Moderation, Predecessor, Target};
pub const HEADER: &[u8] = b"PC/logic/moderation/1";
pub enum Query<'a> {
    Until(i64, i64),
    Plan(i64, i64, Action),
    Claim(i64, &'a str, u64, bool),
}
impl<'a> Query<'a> {
    pub fn encode(&self, t: Token) -> Result<Bytes> {
        let mut b = BytesMut::with_capacity(160);
        put_token(&mut b, t);
        match *self {
            Self::Plan(channel, user, action) => {
                b.put_u8(3);
                b.put_i64(channel);
                b.put_i64(user);
                match action {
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
                        _ => bail!("invalid action"),
                    };
                    ensure!(r.0.is_empty(), "trailing action data");
                    Self::Plan(a, b, action)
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
pub fn encode_plan(plan: Option<Predecessor>) -> Vec<u8> {
    let Some(p) = plan else { return vec![2] };
    let mut data = Vec::with_capacity(43);
    data.put_u8(1);
    for value in [
        p.ts,
        p.version,
        p.pts,
        p.owner,
        p.group_version.unwrap_or(0),
    ] {
        data.put_i64(value);
    }
    data.put_i16(p.role);
    data
}
fn decode_plan(reply: &[u8], action: Action) -> Result<Option<Predecessor>> {
    if reply == [2] && matches!(action, Action::Expire(_)) {
        return Ok(None);
    }
    ensure!(
        reply.len() == 43 && reply[0] == 1,
        "moderation plan unavailable"
    );
    let mut r = Reader(&reply[1..]);
    let (ts, version, pts, owner, group) = (
        r.number()?,
        r.number()?,
        r.number()?,
        r.number()?,
        r.number()?,
    );
    let role = i16::from_be_bytes(r.take(2)?.try_into()?);
    ensure!(
        ts > 0
            && version >= 0
            && pts >= 0
            && owner > 0
            && (0..=2).contains(&role)
            && group >= 0
            && (group > 0) == matches!(action, Action::Group(_)),
        "invalid predecessor"
    );
    Ok(Some(Predecessor {
        ts,
        version,
        pts,
        owner,
        role,
        group_version: (group > 0).then_some(group),
    }))
}
impl Remote<'_> {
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
            role: 1,
            group_version: matches!(action, Action::Group(_)).then_some(9),
        }));
        assert_eq!(decode_plan(&reply, action)?.unwrap().owner, 3);
        for n in 0..reply.len() {
            assert!(decode_plan(&reply[..n], action).is_err());
        }
        assert_eq!(
            decode_plan(&[2], action).is_ok(),
            matches!(action, Action::Expire(_))
        );
        assert!(decode_plan(
            &reply,
            if matches!(action, Action::Group(_)) {
                Action::Expire(4)
            } else {
                Action::Group(true)
            }
        )
        .is_err());
    }
    Ok(())
}
