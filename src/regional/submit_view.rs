//! A successful ingress barrier can cover one subsequent message-order
//! check in the same RPC. No sharing across RPCs, connections or tasks.
use std::{
    cell::{Cell, RefCell},
    future::Future,
    time::{Duration, Instant},
};

pub(crate) struct View {
    receipts: Vec<super::PendingReceipt>,
    absent: Option<(u64, u64, String, u64)>,
    generation: Option<u64>,
    catch_up: Option<(u64, Vec<u64>)>,
    read: Option<Instant>,
    done: Instant,
    started: Instant,
}

impl View {
    // An existing claim may return a receipt but must never authorize a new
    // proposal, even if the device fence fails or the handler is cancelled.
    fn take_receipts(
        &mut self,
        sender: u64,
        device: &str,
        local: u64,
    ) -> Vec<super::PendingReceipt> {
        if !self.receipts.is_empty()
            && (local == 0
                || self.catch_up.as_ref().map(|c| c.0) != Some(sender)
                || self
                    .receipts
                    .iter()
                    .any(|r| r.device == device && r.local == local))
        {
            self.generation = None;
        }
        std::mem::take(&mut self.receipts)
    }
}

tokio::task_local! {static VIEW: RefCell<Option<View>>;}

tokio::task_local! {static READ: Cell<Option<Instant>>;}

pub(super) fn read_reached() {
    let _ = READ.try_with(|c| c.set(Some(Instant::now())));
}

pub(super) fn ingress_times(start: Instant) -> Option<[u64; 3]> {
    let (started, read, done) = VIEW
        .try_with(|c| c.borrow().as_ref().map(|v| (v.started, v.read, v.done)))
        .ok()??;
    let read = read?;
    Some(
        [
            read.duration_since(started),
            done.duration_since(read),
            start.duration_since(done),
        ]
        .map(|d| d.as_micros() as u64),
    )
}

pub(crate) async fn ingress(sender: Option<u64>) -> anyhow::Result<Option<View>> {
    let started = Instant::now();
    let generation = super::ACTIVE.get().and_then(|a| a.submit_generation());
    let barrier = async {
        match super::ACTIVE.get() {
            Some(authority) => authority.submit_ingress(sender).await,
            None => Ok(super::SubmitRead::Projected),
        }
    };
    let (projected, read) = if super::submit_timing::trace_enabled() {
        READ.scope(Cell::new(None), async {
            Ok::<_, anyhow::Error>((barrier.await?, READ.with(Cell::get)))
        })
        .await?
    } else {
        (barrier.await?, None)
    };
    let (generation, receipts, catch_up) = match projected {
        super::SubmitRead::Projected => (generation, Vec::new(), None),
        super::SubmitRead::Tail(receipts) => (None, receipts, None),
        super::SubmitRead::CatchingUp {
            sender,
            indexes,
            receipts,
        } => (generation, receipts, Some((sender, indexes))),
    };
    Ok(
        (generation.is_some() || read.is_some() || !receipts.is_empty()).then(|| View {
            receipts,
            absent: None,
            generation,
            catch_up,
            started,
            read,
            done: Instant::now(),
        }),
    )
}

pub(crate) async fn dispatch<T>(view: Option<View>, handler: impl Future<Output = T>) -> T {
    match view {
        Some(view) => VIEW.scope(RefCell::new(Some(view)), handler).await,
        None => handler.await,
    }
}

/// Record a successful primary miss only on a fully projected ingress view.
/// The write still has to validate its generation under both key locks.
pub(crate) fn note_absent(channel: u64, sender: u64, device: &str, local: u64) {
    if local == 0 || device.is_empty() {
        return;
    }
    let _ = VIEW.try_with(|cell| {
        if let Some(v) = cell.borrow_mut().as_mut() {
            if v.generation.is_some() && v.catch_up.is_none() && v.receipts.is_empty() {
                v.absent = Some((channel, sender, device.to_owned(), local));
            }
        }
    });
}

type Scope<'a> = (u64, u64, &'a str, u64);
#[derive(Default)]
pub(super) struct Checked {
    pub prefix: Option<(i64, i64)>,
    pub absent: bool,
}

fn consume_checked(
    scope: Option<Scope<'_>>,
    valid: impl FnOnce(u64, Option<(u64, Vec<u64>)>) -> bool,
) -> Option<Checked> {
    let v = VIEW.try_with(RefCell::take).ok()??;
    if !v.receipts.is_empty() || v.started.elapsed() >= Duration::from_millis(100) {
        return None;
    }
    let absent = v.catch_up.is_none()
        && v.absent
            .as_ref()
            .is_some_and(|(c, s, d, l)| scope == Some((*c, *s, d.as_str(), *l)));
    valid(v.generation?, v.catch_up).then_some(Checked {
        prefix: None,
        absent,
    })
}

#[cfg(test)]
fn consume(valid: impl FnOnce(u64, Option<(u64, Vec<u64>)>) -> bool) -> bool {
    consume_checked(None, valid).is_some()
}

/// Called only after ORDER, the channel lock and all claim locks are held.
pub(super) async fn check(scope: Option<Scope<'_>>) -> anyhow::Result<Checked> {
    if let Some(view) = consume_checked(scope, |n, catch_up| {
        super::ACTIVE.get().is_some_and(|a| {
            if let Some((sender, indexes)) = catch_up {
                return scope.is_some_and(|(channel, user, device, local)| {
                    sender == user
                        && !device.is_empty()
                        && local != 0
                        && a.reuse_caught_up(n, channel, sender, &indexes)
                });
            }
            match scope {
                Some((channel, sender, ..)) => a.reuse_message_generation(n, channel, sender),
                None => a.reuse_generation(n),
            }
        })
    }) {
        return Ok(view);
    }
    let prefix = match (super::ACTIVE.get(), scope) {
        (Some(a), Some((channel, sender, device, local))) => {
            a.message_barrier(channel, sender, device, local).await
        }
        _ => super::barrier().await.map(|_| None),
    }?;
    Ok(Checked {
        prefix,
        absent: false,
    })
}

#[tokio::test]
async fn ingress_view_is_one_shot_task_local_and_expires() {
    assert!(!consume(|_, _| true));
    for (age, current, ok) in [(0, 8, true), (0, 9, false), (101, 8, false)] {
        let view = View {
            absent: None,
            receipts: vec![],
            generation: Some(8),
            catch_up: None,
            done: Instant::now(),
            read: None,
            started: Instant::now() - Duration::from_millis(age),
        };
        dispatch(Some(view), async {
            assert!(!tokio::spawn(async { consume(|_, _| true) }).await.unwrap());
            assert_eq!(
                consume(|n, catch_up| catch_up.is_none() && n == current),
                ok
            );
            assert!(!consume(|_, _| true));
        })
        .await;
        assert!(!consume(|_, _| true));
    }
}

#[tokio::test]
async fn tracing_a_busy_ingress_never_grants_reuse() {
    let t = Instant::now() - Duration::from_millis(20);
    let v = View {
        absent: None,
        started: t,
        receipts: vec![],
        generation: None,
        catch_up: None,
        read: Some(t + Duration::from_micros(123)),
        done: t + Duration::from_micros(456),
    };
    dispatch(Some(v), async {
        assert_eq!(
            ingress_times(t + Duration::from_micros(556)),
            Some([123, 333, 100])
        );
        assert!(!consume(|_, _| true));
        assert_eq!(ingress_times(Instant::now()), None);
    })
    .await;
}

/// An applied claim is immutable. The current session and authorization
/// prefix must still be checked before returning it. Never reuse this
/// shortcut for a new write or a different device.
pub(crate) async fn pending_retry(
    req: &privchat_protocol::rpc::sync::ClientSubmitRequest,
    sender: u64,
    device: &str,
    version: i64,
    repo: &super::PgMessageRepository,
) -> crate::error::Result<Option<privchat_protocol::rpc::sync::ClientSubmitResponse>> {
    use crate::error::ServerError;
    use privchat_protocol::rpc::sync::{ClientSubmitResponse, ServerDecision};
    let receipts = VIEW
        .try_with(|v| {
            v.borrow_mut()
                .as_mut()
                .map(|v| v.take_receipts(sender, device, req.local_message_id))
        })
        .ok()
        .flatten()
        .unwrap_or_default();
    if receipts.is_empty() {
        return Ok(None);
    }
    let unavailable = receipt_unavailable;
    let Some(r) = find_receipt(receipts, sender, device, req.local_message_id) else {
        // A fresh keyed send must prove projection or recheck the suffix
        // under its channel and claim locks. Unkeyed operations need SQL.
        if req.local_message_id == 0 {
            super::barrier().await.map_err(|_| unavailable())?;
        }
        return Ok(None);
    };
    fence_receipt(sender, device, version, repo).await?;
    if r.channel != req.channel_id || r.kind != req.channel_type {
        return Err(ServerError::Validation(
            "client claim belongs to another timeline".into(),
        ));
    }
    Ok(Some(ClientSubmitResponse {
        decision: ServerDecision::Accepted,
        pts: Some(r.pts),
        server_msg_id: Some(r.id),
        server_timestamp: r.timestamp,
        local_message_id: r.local,
        has_gap: false,
        current_pts: r.pts,
    }))
}

fn receipt_unavailable() -> crate::error::ServerError {
    crate::error::ServerError::ServiceUnavailable("Regional read barrier unavailable".into())
}

pub(crate) async fn fence_receipt(
    sender: u64,
    device: &str,
    version: i64,
    repo: &super::PgMessageRepository,
) -> crate::error::Result<()> {
    let unavailable = receipt_unavailable;
    let _guard = tokio::time::timeout(Duration::from_secs(6), super::ORDER.read())
        .await
        .map_err(|_| unavailable())?;
    super::ACTIVE
        .get()
        .ok_or_else(unavailable)?
        .receipt_policy()
        .await
        .map_err(|_| unavailable())?;
    super::DeviceFence { device, version }
        .check_receipt(repo, sender)
        .await?;
    Ok(())
}

// Direct sends cannot reuse a partial view to authorize a new write.
// Only a matching receipt may bypass the full projection barrier.
pub(crate) async fn wire_ingress(sender: u64) -> anyhow::Result<Vec<super::PendingReceipt>> {
    let authority = super::ACTIVE.get().ok_or_else(receipt_unavailable)?;
    match authority.submit_ingress(Some(sender)).await? {
        super::SubmitRead::Projected => Ok(Vec::new()),
        super::SubmitRead::Tail(receipts) | super::SubmitRead::CatchingUp { receipts, .. }
            if !receipts.is_empty() =>
        {
            Ok(receipts)
        }
        _ => {
            super::barrier().await?;
            Ok(Vec::new())
        }
    }
}

pub(crate) fn find_receipt(
    receipts: Vec<super::PendingReceipt>,
    sender: u64,
    device: &str,
    local: u64,
) -> Option<super::PendingReceipt> {
    if local == 0 {
        return None;
    }
    receipts
        .into_iter()
        .find(|r| r.sender == sender && r.device == device && r.local == local)
}

#[tokio::test]
async fn pending_claim_cannot_grant_a_second_write() {
    for (sender, local, expected) in [
        (1, None, false),
        (1, Some(9), false),
        (1, Some(0), false),
        (2, Some(10), false),
        (1, Some(10), true),
    ] {
        let t = Instant::now();
        let view = View {
            absent: None,
            receipts: vec![super::PendingReceipt {
                sender: 1,
                device: "phone".into(),
                local: 9,
                channel: 7,
                kind: 2,
                id: 13,
                pts: 2,
                timestamp: 1234,
            }],
            generation: Some(8),
            catch_up: Some((1, vec![2, 3])),
            read: None,
            started: t,
            done: t,
        };
        dispatch(Some(view), async {
            if let Some(key) = local {
                let receipts = VIEW.with(|v| {
                    v.borrow_mut()
                        .as_mut()
                        .unwrap()
                        .take_receipts(sender, "phone", key)
                });
                assert_eq!(
                    find_receipt(receipts, sender, "phone", key).is_some(),
                    key == 9
                );
            }
            assert_eq!(
                consume(|n, proof| n == 8 && proof == Some((1, vec![2, 3]))),
                expected
            );
            assert!(!consume(|_, _| true));
        })
        .await;
    }
}

#[tokio::test]
async fn projected_miss_requires_exact_key_and_current_generation() {
    let key = (7, 1, "phone", 9);
    for (scope, valid, lag, reusable) in [
        (Some(key), true, false, true),
        (Some(key), false, false, false),
        (Some(key), true, true, false),
        (Some((8, 1, "phone", 9)), true, false, false),
        (Some((7, 2, "phone", 9)), true, false, false),
        (Some((7, 1, "other", 9)), true, false, false),
        (Some((7, 1, "phone", 10)), true, false, false),
        (None, true, false, false),
    ] {
        let now = Instant::now();
        let v = View {
            receipts: vec![],
            absent: None,
            generation: Some(8),
            catch_up: lag.then_some((1, vec![5])),
            read: None,
            started: now,
            done: now,
        };
        dispatch(Some(v), async {
            note_absent(7, 1, "phone", 9);
            let checked = consume_checked(scope, |n, _| valid && n == 8);
            assert_eq!(checked.is_some_and(|c| c.absent), reusable);
            assert!(consume_checked(scope, |_, _| true).is_none());
        })
        .await;
    }
}
