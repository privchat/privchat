//! A successful ingress barrier can cover one subsequent message-order
//! check in the same RPC. No sharing across RPCs, connections or tasks.
use std::{
    cell::{Cell, RefCell},
    future::Future,
    time::{Duration, Instant},
};

pub(crate) struct View {
    receipts: Vec<super::PendingReceipt>,
    generation: Option<u64>,
    catch_up: Option<(u64, Vec<u64>)>,
    read: Option<Instant>,
    done: Instant,
    started: Instant,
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
        super::SubmitRead::CatchingUp { sender, indexes } => {
            (generation, Vec::new(), Some((sender, indexes)))
        }
    };
    Ok(
        (generation.is_some() || read.is_some() || !receipts.is_empty()).then(|| View {
            receipts,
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

fn consume(valid: impl FnOnce(u64, Option<(u64, Vec<u64>)>) -> bool) -> bool {
    VIEW.try_with(RefCell::take)
        .ok()
        .flatten()
        .is_some_and(|v| {
            v.started.elapsed() < Duration::from_millis(100)
                && v.generation.is_some_and(|n| valid(n, v.catch_up))
        })
}

/// Called only after ORDER, the channel lock and all claim locks are held.
pub(super) async fn check(
    scope: Option<(u64, u64, &str, u64)>,
) -> anyhow::Result<Option<(i64, i64)>> {
    if consume(|n, catch_up| {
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
        return Ok(None);
    }
    match (super::ACTIVE.get(), scope) {
        (Some(a), Some((channel, sender, device, local))) => {
            a.message_barrier(channel, sender, device, local).await
        }
        _ => super::barrier().await.map(|_| None),
    }
}

#[tokio::test]
async fn ingress_view_is_one_shot_task_local_and_expires() {
    assert!(!consume(|_, _| true));
    for (age, current, ok) in [(0, 8, true), (0, 9, false), (101, 8, false)] {
        let view = View {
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
    pool: &sqlx::PgPool,
) -> crate::error::Result<Option<privchat_protocol::rpc::sync::ClientSubmitResponse>> {
    use crate::error::ServerError;
    use privchat_protocol::rpc::sync::{ClientSubmitResponse, ServerDecision};
    let receipts = VIEW
        .try_with(|v| {
            v.borrow_mut()
                .as_mut()
                .map(|v| std::mem::take(&mut v.receipts))
        })
        .ok()
        .flatten()
        .unwrap_or_default();
    if receipts.is_empty() {
        return Ok(None);
    }
    let unavailable =
        || ServerError::ServiceUnavailable("Regional read barrier unavailable".into());
    let Some(r) = receipts.into_iter().find(|r| {
        r.sender == sender
            && r.device == device
            && req.local_message_id != 0
            && r.local == req.local_message_id
    }) else {
        // A fresh keyed send will recheck the whole suffix under its
        // channel and claim locks. Unkeyed operations still need SQL.
        if req.local_message_id == 0 {
            super::barrier().await.map_err(|_| unavailable())?;
        }
        return Ok(None);
    };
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
        .check_receipt(pool, sender)
        .await?;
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
