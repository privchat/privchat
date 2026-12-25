//! Opt-in elapsed time for a single sync/submit future. Store no message,
//! identity, token or request fields. Spawned background work is excluded.
use std::{cell::RefCell, future::Future, sync::OnceLock, time::Instant};

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Policy,
    Registry,
    SharedLock,
    ChannelLock,
    ClaimLocks,
    Quorum,
    Barrier,
    Duplicate,
    Pool,
    Authorize,
    Prepare,
    Proposal,
    Finish,
    Queued,
}
const STAGES: usize = Stage::Queued as usize + 1;
struct Clock {
    last: Instant,
    waiting: bool,
    ack: Option<u64>,
    micros: [u64; STAGES],
}
impl Clock {
    fn mark(&mut self, stage: Stage, now: Instant) {
        if matches!(stage, Stage::Quorum) && !self.waiting {
            return;
        }
        self.waiting = matches!(stage, Stage::ClaimLocks);
        let elapsed = now.saturating_duration_since(self.last);
        self.micros[stage as usize] += elapsed.as_micros() as u64;
        self.last = now;
    }
}
tokio::task_local! { static CURRENT:RefCell<Clock>; }

pub(crate) fn mark(stage: Stage) {
    let _ = CURRENT.try_with(|clock| clock.borrow_mut().mark(stage, Instant::now()));
}

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    super::enabled()
        && *ENABLED.get_or_init(|| std::env::var("PRIVCHAT_SUBMIT_TIMING").as_deref() == Ok("1"))
}

fn trace_nonce() -> Option<&'static str> {
    static NONCE: OnceLock<Option<String>> = OnceLock::new();
    NONCE
        .get_or_init(|| {
            std::env::var("PRIVCHAT_BURST_TRACE_NONCE")
                .ok()
                .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .as_deref()
}
pub(super) fn trace_enabled() -> bool {
    enabled() && trace_nonce().is_some()
}
pub(crate) fn acknowledged(id: Option<u64>) {
    let _ = CURRENT.try_with(|c| c.borrow_mut().ack = id);
}
fn trace_tag(nonce: &str, id: u64) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(
        &Sha256::new()
            .chain_update(nonce.as_bytes())
            .chain_update(id.to_be_bytes())
            .finalize()[..16],
    )
}

pub(crate) async fn measure<T>(future: impl Future<Output = T>) -> T {
    if !enabled() {
        return future.await;
    }
    let clock = Clock {
        last: Instant::now(),
        waiting: false,
        ack: None,
        micros: [0; STAGES],
    };
    let ingress = super::submit_view::ingress_times(clock.last);
    CURRENT.scope(RefCell::new(clock),async {
        let result=future.await;
        mark(Stage::Finish);
        let times=CURRENT.with(|c|c.borrow().micros);
        if let (Some(nonce),Some([read,wait,dispatch]),Some(id))=(trace_nonce(),ingress,CURRENT.with(|c|c.borrow().ack)) {
            let tag=trace_tag(nonce,id);
            let stages=times.iter().map(u64::to_string).collect::<Vec<_>>().join(" ");
            eprintln!("regional_burst_trace {tag} {read} {wait} {dispatch} {stages}");
        }
        if times.iter().sum::<u64>()>=100_000 {
            let [policy,registry,shared,channel,claims,quorum,barrier,duplicate,pool,authorize,prepare,proposal,finish,queued]=times;
            eprintln!("regional_submit_us_v3 {policy} {registry} {shared} {channel} {claims} {quorum} {barrier} {duplicate} {pool} {authorize} {prepare} {proposal} {finish} {queued}");
        }
        result
    }).await
}

#[tokio::test]
async fn spawned_work_and_other_submissions_do_not_share_the_clock() {
    let clock = || {
        RefCell::new(Clock {
            last: Instant::now(),
            waiting: false,
            ack: None,
            micros: [0; STAGES],
        })
    };
    CURRENT
        .scope(clock(), async {
            CURRENT.with(|c| {
                let mut c = c.borrow_mut();
                let start = c.last;
                c.mark(Stage::Policy, start + std::time::Duration::from_micros(42));
                c.mark(
                    Stage::Registry,
                    start + std::time::Duration::from_micros(47),
                );
                assert_eq!(c.micros[0..2], [42, 5]);
            });
            CURRENT
                .scope(clock(), async {
                    assert_eq!(CURRENT.with(|c| c.borrow().micros), [0; STAGES]);
                })
                .await;
            tokio::spawn(async {
                assert!(CURRENT.try_with(|_| ()).is_err());
            })
            .await
            .unwrap();
            assert_eq!(CURRENT.with(|c| c.borrow().micros.iter().sum::<u64>()), 47);
        })
        .await;
}

#[test]
fn quorum_marker_only_splits_the_write_barrier_once() {
    use std::time::Duration;
    let start = Instant::now();
    let mut clock = Clock {
        last: start,
        waiting: false,
        ack: None,
        micros: [0; STAGES],
    };
    for (stage, us) in [
        (Stage::Quorum, 2),
        (Stage::ClaimLocks, 5),
        (Stage::Quorum, 11),
        (Stage::Quorum, 13),
        (Stage::Barrier, 17),
        (Stage::Quorum, 25),
        (Stage::Duplicate, 32),
    ] {
        clock.mark(stage, start + Duration::from_micros(us));
    }
    assert_eq!(clock.micros[Stage::ClaimLocks as usize], 5);
    assert_eq!(clock.micros[Stage::Quorum as usize], 6);
    assert_eq!(clock.micros[Stage::Barrier as usize], 6);
    assert_eq!(clock.micros[Stage::Duplicate as usize], 15);
}
