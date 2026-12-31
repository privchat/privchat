use super::{execute, store, CallConfig, Fault, Operation, Outcome, Request};
use anyhow::{ensure, Result};
use bincode::Options;
use privchat_internal::directory_link::moderation::{Remote, MAX_PEER};
use uuid::Uuid;

// A live revision has at most one offer, one answer and 510 candidates.
// A reader receives only the opposite device's events.
const MAX_REPLY: usize = 5 * 1024 * 1024;
fn codec(limit: usize) -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(limit as u64)
        .reject_trailing_bytes()
}

pub(crate) async fn serve(
    tx: &mut store::Tx<'_>,
    data: &[u8],
    regional: bool,
    local: &CallConfig,
) -> Result<Vec<u8>> {
    let (nonce, mode, input): (Uuid, bool, Request) = codec(MAX_PEER).deserialize(data)?;
    ensure!(mode == regional, "peer mode mismatch");
    let config = store::mutation::runtime(tx, local).await?;
    let result = execute(tx, &config, input).await;
    ensure!(
        !matches!(result, Err(Fault::Storage)),
        "peer journal unavailable"
    );
    Ok(codec(MAX_REPLY).serialize(&(nonce, mode, result))?)
}
pub async fn remote(link: &Remote<'_>, regional: bool, input: &Request) -> Result<Outcome> {
    if let Operation::Signal(r) = &input.op {
        if r.payload.len() > 65536 || r.command_id.len() > 128 {
            return Ok(Err(Fault::validation(
                "Invalid peer command or payload size",
            )));
        }
    }
    if input.device.len() > 256 {
        return Ok(Err(Fault::validation("Invalid peer identity")));
    }
    let nonce = Uuid::new_v4();
    let data = codec(MAX_PEER).serialize(&(nonce, regional, input))?;
    let started = std::time::Instant::now();
    let reply = link.call_peer(&data, regional).await;
    if std::env::var_os("PRIVCHAT_SUBMIT_TIMING").is_some() {
        eprintln!(
            "msg_peer_timing traceId={} rpc_us={} bytes={} received={}",
            link.trace.simple(),
            started.elapsed().as_micros(),
            reply.as_ref().map_or(0, |frame| frame.len()),
            reply.is_ok()
        );
    }
    let reply = reply?;
    ensure!(reply.len() <= MAX_REPLY, "oversize peer response");
    let (echo, mode, result): (Uuid, bool, Outcome) = codec(MAX_REPLY).deserialize(&reply)?;
    ensure!(nonce == echo && regional == mode, "peer response mismatch");
    if let Ok(response) = &result {
        match &input.op {
            Operation::Signal(r) => {
                ensure!(
                    matches!(response.events.as_slice(),[e] if e.seq>0 && e.seq==response.next_seq && e.kind==r.kind && e.revision==r.revision && e.from_user_id==input.actor && e.payload==r.payload),
                    "invalid peer acknowledgement"
                );
            }
            Operation::Events(r) => {
                ensure!(
                    response.next_seq >= r.after_seq && response.events.len() <= 512,
                    "invalid peer cursor"
                );
                let mut previous = r.after_seq;
                for e in &response.events {
                    ensure!(
                        e.from_user_id > 0
                            && e.from_user_id != input.actor
                            && e.seq > previous
                            && e.seq <= response.next_seq
                            && e.revision > 0
                            && e.revision == response.events[0].revision
                            && e.from_user_id == response.events[0].from_user_id,
                        "invalid peer journal"
                    );
                    previous = e.seq;
                }
            }
        }
    }
    Ok(result)
}
