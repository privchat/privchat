//! A transient Busy reply does not invalidate an authenticated directory session.
use super::*;
use crate::directory_link::DEADLINE;
use tokio::time::{timeout_at, Instant as Clock};

pub(super) async fn call(client: &Client, request: &Request, trace: Uuid) -> Result<Answer> {
    let op = match request.call {
        Call::Renew { .. } => "renew",
        Call::Discover { .. } => "discover",
        _ => anyhow::bail!("invalid directory retry operation"),
    };
    // Capture the exact request and trace once. The caller retains the
    // original send time for lease and cache expiry, including any backoff.
    bounded(op, Clock::now() + DEADLINE, || client.call(request, trace)).await
}

async fn bounded<F: std::future::Future<Output = Result<Answer>>>(
    op: &'static str,
    deadline: Clock,
    mut send: impl FnMut() -> F,
) -> Result<Answer> {
    for attempt in 0..2 {
        if Clock::now() >= deadline {
            break;
        }
        match timeout_at(deadline, send()).await {
            Ok(Ok(Answer::Busy)) if attempt == 0 => {
                eprintln!("directory_control {op} busy");
                let retry = Clock::now() + Duration::from_millis(50 + jitter(100));
                if retry >= deadline {
                    return Ok(Answer::Busy);
                }
                tokio::time::sleep_until(retry).await;
            }
            Ok(result) => {
                match &result {
                    Err(_) => eprintln!("directory_control {op} transport"),
                    Ok(Answer::Busy) => eprintln!("directory_control {op} exhausted"),
                    Ok(Answer::Denied) => eprintln!("directory_control {op} denied"),
                    Ok(_) if attempt == 1 => eprintln!("directory_control {op} recovered"),
                    _ => {}
                }
                return result;
            }
            Err(_) => break,
        }
    }
    eprintln!("directory_control {op} deadline");
    anyhow::bail!("directory control deadline exceeded")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn busy_recovers_once_or_returns_second_refusal() {
        for persistent in [false, true] {
            let mut attempts = 0;
            let answer = bounded("renew", Clock::now() + DEADLINE, || {
                attempts += 1;
                std::future::ready(Ok(if persistent || attempts == 1 {
                    Answer::Busy
                } else {
                    Answer::Withdrawn(1)
                }))
            })
            .await
            .unwrap();
            assert_eq!(attempts, 2);
            assert_eq!(matches!(answer, Answer::Busy), persistent);
        }
    }

    #[tokio::test]
    async fn denial_transport_and_short_budget_are_never_retried() {
        for result in [
            Ok(Answer::Denied),
            Err(anyhow::anyhow!("offline")),
            Ok(Answer::Busy),
        ] {
            let budget = if matches!(result, Ok(Answer::Busy)) {
                Duration::from_millis(40)
            } else {
                DEADLINE
            };
            let mut once = Some(result);
            let _ = bounded("discover", Clock::now() + budget, || {
                std::future::ready(once.take().expect("unexpected retry"))
            })
            .await;
            assert!(once.is_none());
        }
    }

    #[tokio::test]
    async fn stalled_retry_obeys_first_deadline() {
        let mut attempts = 0;
        let result = timeout(
            Duration::from_secs(2),
            bounded("renew", Clock::now() + Duration::from_millis(500), || {
                attempts += 1;
                let first = attempts == 1;
                async move {
                    if first {
                        Ok(Answer::Busy)
                    } else {
                        std::future::pending().await
                    }
                }
            }),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        assert_eq!(attempts, 2);
    }
}
