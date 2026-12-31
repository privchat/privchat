//! Logic owns durable effects. Only session delivery and timeline insertion
//! are delegated to Msg. Never retain a database transaction across that RPC.
use super::{
    config::CallConfig,
    mutation::{self, Media},
    reads::{self, Lookup},
    Tx,
};
use anyhow::{ensure, Result};
use bincode::Options;
use privchat_internal::directory_link::moderation::Remote;
use privchat_protocol::rpc::call::CallSnapshot;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Lease {
    id: i64,
    attempt: Uuid,
}
#[derive(Serialize, Deserialize)]
pub enum Request {
    Poll,
    Visible(Lease, u64),
    Finish(Lease, Completion),
}
#[derive(Serialize, Deserialize, Clone, Copy)]
pub enum Completion {
    Retry,
    Delivered,
    History(u64),
}
#[derive(Serialize, Deserialize)]
pub enum Task {
    State(Vec<u64>),
    History(CallSnapshot, u8),
}
#[derive(Serialize, Deserialize)]
pub enum Reply {
    Idle,
    Handled,
    Deferred,
    Work(Lease, Task),
    Visible(Option<CallSnapshot>),
    Finished,
}
fn codec(limit: u64) -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(limit)
        .reject_trailing_bytes()
}
const MAX_REPLY: u64 = 1024 * 1024;

async fn poll(tx: &mut Tx<'_>, local: &CallConfig, boot: Uuid) -> Result<Reply> {
    let Some(effect) = super::next_effect(tx).await? else {
        return Ok(Reply::Idle);
    };
    // Empty queues must stay idle even when the operator disabled calls.
    let config = mutation::runtime(tx, local).await?;
    let call: CallSnapshot = serde_json::from_value(effect.document["call"].clone())?;
    ensure!(
        call.call_id == effect.call_id as u64 && effect.call_id > 0,
        "effect identity mismatch"
    );
    let work = match effect.kind.as_str() {
        "state" => Task::State(call.participants.iter().map(|p| p.user_id).collect()),
        "history" if effect.history_message_id.is_some() => {
            effect.finish(tx, true).await?;
            return Ok(Reply::Handled);
        }
        "history" => {
            let channel = match effect.document["channel_type"].as_i64() {
                Some(0) => 1,
                Some(1) => 2,
                _ => anyhow::bail!("invalid call channel"),
            };
            Task::History(call, channel)
        }
        "delete_room" | "remove_participant" => {
            let identity = if effect.kind == "remove_participant" {
                Some(
                    effect.payload["identity"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("missing media identity"))?,
                )
            } else {
                None
            };
            let credentials = Some((
                std::env::var(&config.api_key_env).unwrap_or_default(),
                std::env::var(&config.api_secret_env).unwrap_or_default(),
            ));
            let media = Media {
                config: &config,
                credentials: &credentials,
                turn_secret: &None,
            };
            let done = credentials
                .as_ref()
                .is_some_and(|(k, s)| !k.trim().is_empty() && !s.trim().is_empty())
                && matches!(
                    tokio::time::timeout(
                        std::time::Duration::from_secs(3),
                        media.cleanup(&call, identity)
                    )
                    .await,
                    Ok(Ok(()))
                );
            effect.finish(tx, done).await?;
            return Ok(if done {
                Reply::Handled
            } else {
                Reply::Deferred
            });
        }
        _ => anyhow::bail!("unknown effect"),
    };
    let lease = Lease {
        id: effect.id,
        attempt: Uuid::new_v4(),
    };
    let rows=sqlx::query("UPDATE privchat_call_effects SET lease_id=$2,lease_boot=$3,
 next_attempt_at=(extract(epoch from clock_timestamp())*1000)::bigint+45000 WHERE id=$1 AND NOT completed")
 .bind(effect.id).bind(lease.attempt).bind(boot).execute(&mut **tx).await?;
    ensure!(rows.rows_affected() == 1, "effect claim lost");
    Ok(Reply::Work(lease, work))
}
async fn leased(tx: &mut Tx<'_>, lease: Lease, boot: Uuid) -> Result<(i64, String)> {
    Ok(sqlx::query_as(
        "SELECT call_id,kind FROM privchat_call_effects
 WHERE id=$1 AND lease_id=$2 AND lease_boot=$3 AND NOT completed
 AND next_attempt_at>(extract(epoch from clock_timestamp())*1000)::bigint FOR UPDATE",
    )
    .bind(lease.id)
    .bind(lease.attempt)
    .bind(boot)
    .fetch_one(&mut **tx)
    .await?)
}
async fn finish(tx: &mut Tx<'_>, lease: Lease, boot: Uuid, result: Completion) -> Result<Reply> {
    let (call, kind) = leased(tx, lease, boot).await?;
    match result {
        Completion::History(message) => {
            ensure!(kind == "history" && message > 0, "invalid history result");
            let rows=sqlx::query("UPDATE privchat_calls SET history_message_id=$2 WHERE call_id=$1 AND (history_message_id IS NULL OR history_message_id=$2)")
        .bind(call).bind(i64::try_from(message)?).execute(&mut **tx).await?;
            ensure!(rows.rows_affected() == 1, "history identity conflict");
        }
        Completion::Delivered => ensure!(kind == "state", "wrong completion kind"),
        Completion::Retry => (),
    }
    let rows = sqlx::query(
        "UPDATE privchat_call_effects SET lease_id=NULL,lease_boot=NULL,completed=$4,
 next_attempt_at=(extract(epoch from clock_timestamp())*1000)::bigint+5000
 WHERE id=$1 AND lease_id=$2 AND lease_boot=$3 AND NOT completed
 AND next_attempt_at>(extract(epoch from clock_timestamp())*1000)::bigint",
    )
    .bind(lease.id)
    .bind(lease.attempt)
    .bind(boot)
    .bind(!matches!(result, Completion::Retry))
    .execute(&mut **tx)
    .await?;
    ensure!(rows.rows_affected() == 1, "expired effect lease");
    Ok(Reply::Finished)
}
pub(crate) async fn serve(
    tx: &mut Tx<'_>,
    data: &[u8],
    regional: bool,
    config: &CallConfig,
    boot: Uuid,
) -> Result<Vec<u8>> {
    let (nonce, mode, request): (Uuid, bool, Request) = codec(256).deserialize(data)?;
    ensure!(mode == regional, "effect mode mismatch");
    let result = match request {
        Request::Poll => poll(tx, config, boot).await?,
        Request::Visible(lease, user) => {
            mutation::runtime(tx, config).await?;
            let (call, kind) = leased(tx, lease, boot).await?;
            ensure!(kind == "state" && user > 0, "invalid effect recipient");
            Reply::Visible(match reads::one(tx, user, u64::try_from(call)?).await? {
                Lookup::Found(snapshot) => Some(snapshot),
                Lookup::Denied => None,
                _ => anyhow::bail!("call unavailable"),
            })
        }
        Request::Finish(lease, result) => finish(tx, lease, boot, result).await?,
    };
    Ok(codec(MAX_REPLY).serialize(&(nonce, mode, result))?)
}
pub async fn remote(link: &Remote<'_>, regional: bool, request: Request) -> Result<Reply> {
    let nonce = Uuid::new_v4();
    let data = codec(256).serialize(&(nonce, regional, &request))?;
    let bytes = link.call_effect(&data, regional).await?;
    let (echo, mode, result): (Uuid, bool, Reply) = codec(MAX_REPLY).deserialize(&bytes)?;
    ensure!(
        nonce == echo && regional == mode,
        "effect response mismatch"
    );
    match (&request, &result) {
        (Request::Poll, Reply::Idle | Reply::Handled | Reply::Deferred | Reply::Work(..))
        | (Request::Finish(..), Reply::Finished)
        | (Request::Visible(..), Reply::Visible(None)) => (),
        (Request::Visible(_, user), Reply::Visible(Some(call))) => ensure!(
            call.participants.iter().any(|p| p.user_id == *user),
            "invalid recipient"
        ),
        _ => anyhow::bail!("unexpected effect response"),
    }
    Ok(result)
}
