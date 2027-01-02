//! A call lookup can expire leases. Keep visibility, expiry and the public
//! snapshot in one transaction and never return device claims or credentials.
use super::{expire_with_members, load, Tx};
use crate::call_push::{members, MembershipError, StoredCall};
use privchat_protocol::rpc::call::{CallParticipantState, CallSnapshot, CallState};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub enum Lookup {
    Missing,
    Denied,
    Found(CallSnapshot),
    Active(Vec<CallSnapshot>),
}

pub fn active_for(call: &CallSnapshot, actor: u64) -> bool {
    call.state != CallState::Ended
        && call.participants.iter().any(|p| {
            p.user_id == actor
                && matches!(
                    p.state,
                    CallParticipantState::Invited | CallParticipantState::Joined
                )
        })
}

pub async fn one(tx: &mut Tx<'_>, actor: u64, id: u64) -> Result<Lookup, MembershipError> {
    let Some(value) = load(tx, id).await? else {
        return Ok(Lookup::Missing);
    };
    let mut stored: StoredCall = serde_json::from_value(value)
        .map_err(|_| sqlx::Error::Protocol("invalid call document".into()))?;
    if stored.call.call_id != id {
        return Err(sqlx::Error::Protocol("call document identity mismatch".into()).into());
    }
    let (_, allowed) = members(tx, stored.call.channel_id).await?;
    if !allowed.contains_key(&actor) || !stored.call.participants.iter().any(|p| p.user_id == actor)
    {
        return Ok(Lookup::Denied);
    }
    expire_with_members(tx, &mut stored, &allowed).await?;
    Ok(Lookup::Found(stored.call))
}

/// Lock active calls in ID order and expire them under the same runtime lock.
pub(super) async fn lookup(
    tx: &mut Tx<'_>,
    user: u64,
    call: Option<u64>,
) -> Result<Lookup, MembershipError> {
    if let Some(id) = call {
        return one(tx, user, id).await;
    }
    let ids = super::active(&mut **tx, user).await?;
    let mut visible = Vec::new();
    for id in ids {
        if let Lookup::Found(item) = one(tx, user, id as u64).await? {
            if active_for(&item, user) {
                visible.push(item);
            }
        }
    }
    Ok(Lookup::Active(visible))
}

#[cfg(feature = "directory-link")]
mod wire {
    use super::*;
    use anyhow::{ensure, Result};
    use bincode::Options;
    use privchat_internal::directory_link::moderation::Remote;

    fn codec() -> impl Options {
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_big_endian()
            .with_limit(1024 * 1024)
            .reject_trailing_bytes()
    }

    pub(crate) async fn serve(
        tx: &mut Tx<'_>,
        regional: bool,
        actor: i64,
        call: Option<i64>,
    ) -> Result<Vec<u8>> {
        let user = u64::try_from(actor)?;
        super::super::lock_runtime(tx).await?;
        if let Some((_, settings)) = super::super::rtc_settings(tx).await? {
            ensure!(
                settings["enabled"].as_bool() == Some(true),
                "calls disabled"
            );
        }
        let answer = lookup(tx, user, call.map(|id| id as u64)).await?;
        Ok(codec().serialize(&(1u8, regional, actor, call, answer))?)
    }

    pub async fn remote(
        link: &Remote<'_>,
        regional: bool,
        actor: u64,
        call: Option<u64>,
    ) -> Result<Lookup> {
        let subject = i64::try_from(actor)?;
        let requested = call.map(i64::try_from).transpose()?;
        let reply = link.call_read(regional, subject, requested).await?;
        let (version, mode, user, id, answer): (u8, bool, i64, Option<i64>, Lookup) =
            codec().deserialize(&reply)?;
        ensure!(
            (version, mode, user, id) == (1, regional, subject, requested),
            "unbound call reply"
        );
        let valid = match (&answer, call) {
            (Lookup::Missing | Lookup::Denied, Some(_)) => true,
            (Lookup::Found(c), Some(id)) => {
                c.call_id == id && c.participants.iter().any(|p| p.user_id == actor)
            }
            (Lookup::Active(calls), None) => {
                calls.iter().all(|c| c.call_id > 0 && active_for(c, actor))
                    && calls
                        .windows(2)
                        .all(|pair| pair[0].call_id < pair[1].call_id)
            }
            _ => false,
        };
        ensure!(valid, "invalid call snapshot");
        Ok(answer)
    }
}

#[cfg(feature = "directory-link")]
pub use wire::remote;
#[cfg(feature = "directory-link")]
pub(crate) use wire::serve;
