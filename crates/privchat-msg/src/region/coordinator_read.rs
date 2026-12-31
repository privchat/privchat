//! A silent coordinator quorum round can outlive its network response.
//! The caller owns the deadline. Never retry an explicitly refused read.
use super::*;
use std::sync::atomic::Ordering::Relaxed;

impl Client {
    pub(super) async fn coordinator_read(
        &self,
        mut first: oneshot::Receiver<ReadPosition>,
    ) -> Result<ReadPosition> {
        if let Ok(result) = timeout(Duration::from_millis(750), &mut first).await {
            return Ok(result?);
        }
        // Do not queue behind a full reactor. The existing round remains
        // valid until cancellation, explicit refusal or the parent deadline.
        let (tx, second) = oneshot::channel();
        match self.calls.try_send((0, Call::Read(tx))) {
            Err(mpsc::error::TrySendError::Full(_)) => return Ok(first.await?),
            Err(mpsc::error::TrySendError::Closed(_)) => bail!("coordinator stopped"),
            Ok(()) => {}
        }
        let waits = &self.waits[0];
        waits.retries.fetch_add(1, Relaxed);
        // Each receiver belongs to an independent ReadIndex nonce issued
        // during this call. A closed channel must not spin or restart a read.
        tokio::select! {
            biased;
            original = first => {
                let position = original?;
                waits.late_reads.fetch_add(1, Relaxed);
                Ok(position)
            }
            repeated = second => Ok(repeated?),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Client, mpsc::Receiver<(usize, Call)>) {
        let (calls, queue) = mpsc::channel(2);
        let client = Client {
            leaders: Default::default(),
            waits: vec![metrics::Waits::default()],
            paths: vec![],
            readers: byte_budget(),
            hot_pages: vec![],
            routes: vec![],
            budget: pressure::Admission::new(1),
            calls,
            persisted: vec![],
        };
        (client, queue)
    }

    async fn next(queue: &mut mpsc::Receiver<(usize, Call)>) -> Answer {
        let Some((0, Call::Read(tx))) = queue.recv().await else {
            panic!("expected coordinator ReadIndex")
        };
        tx
    }

    #[tokio::test]
    async fn coordinator_read_three_voters_drop_initial_quorum_responses() -> Result<()> {
        use crate::region::tests::{pump, voters};
        let (_root, mut nodes, mut wire) = voters(0)?;
        nodes[0].raw.campaign()?;
        pump(&mut nodes, &mut wire, false)?;
        let path = nodes[0].config.path();
        let applied = nodes[0].raw.store().applied;
        let nonce = nodes[0].forward.nonce();
        let (client, mut queue) = fixture();
        let (result, run) = tokio::join!(client.read_positions(), async {
            // Deliver the probe to both followers but discard all replies to
            // the coordinator. No ticks or unrelated writes can release it.
            nodes[0].calls(vec![Call::Read(next(&mut queue).await)], &path, applied)?;
            pump(&mut nodes, &mut wire, true)?;
            assert_eq!(nodes[0].reads.len(), 1);
            let retry = timeout(Duration::from_secs(3), next(&mut queue)).await?;
            nodes[0].calls(vec![Call::Read(retry)], &path, applied)?;
            assert_eq!(nodes[0].forward.nonce(), nonce + 2);
            assert_eq!(nodes[0].reads.len(), 2);
            pump(&mut nodes, &mut wire, false)?;
            Ok::<_, anyhow::Error>(())
        });
        run?;
        assert_eq!(result?[0].index, applied);
        assert_eq!(nodes[0].raw.store().applied, applied);
        assert!(nodes[0].reads.is_empty());
        assert_eq!(client.waits[0].retries.load(Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn coordinator_read_recovers_a_silent_round_and_accepts_a_late_original() -> Result<()> {
        let (client, mut queue) = fixture();
        let position = ReadPosition::new(95, 90, 10);
        for late in [false, true] {
            let (result, unused) = timeout(Duration::from_secs(4), async {
                tokio::join!(client.read_positions(), async {
                    let first = next(&mut queue).await;
                    let second = next(&mut queue).await;
                    assert!(!first.is_closed());
                    let (reply, unused) = if late {
                        (first, second)
                    } else {
                        (second, first)
                    };
                    reply.send(position).unwrap();
                    unused
                })
            })
            .await?;
            assert_eq!(result?, [position]);
            assert!(unused.is_closed());
            assert!(queue.try_recv().is_err());
        }
        assert_eq!(client.waits[0].retries.load(Relaxed), 2);
        assert_eq!(client.waits[0].late_reads.load(Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn coordinator_read_refusal_and_cancellation_never_authorize() -> Result<()> {
        let (client, mut queue) = fixture();
        let (refused, ()) = tokio::join!(client.read_positions(), async {
            drop(next(&mut queue).await);
        });
        assert!(refused.is_err());
        assert_eq!(client.waits[0].retries.load(Relaxed), 0);
        let mut read = Box::pin(client.read_positions());
        let (first, second) = tokio::select! {
            _ = &mut read => panic!("read succeeded without quorum"),
            pair = async { (next(&mut queue).await, next(&mut queue).await) } => pair,
        };
        drop(read);
        assert!(first.is_closed() && second.is_closed());
        assert!(queue.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn coordinator_read_full_queue_retains_only_admitted_round() -> Result<()> {
        let (client, mut queue) = fixture();
        let position = ReadPosition::new(7, 7, 2);
        let (read, ()) = tokio::join!(client.read_positions(), async {
            let first = next(&mut queue).await;
            let _full = client.calls.reserve_many(2).await.unwrap();
            tokio::time::sleep(Duration::from_millis(900)).await;
            first.send(position).unwrap();
        });
        assert_eq!(read?, [position]);
        assert!(queue.try_recv().is_err());
        assert_eq!(client.waits[0].retries.load(Relaxed), 0);
        Ok(())
    }

    #[tokio::test]
    async fn coordinator_read_silence_respects_shared_deadline() {
        let (client, mut queue) = fixture();
        let mut read = Box::pin(client.read_positions());
        let (first, second) = tokio::select! {
            _ = &mut read => panic!("read returned before retry"),
            pair = async { (next(&mut queue).await, next(&mut queue).await) } => pair,
        };
        let error = read.await.unwrap_err();
        assert!(error.to_string().contains("quorum read timed out"));
        assert!(first.is_closed() && second.is_closed());
        assert!(queue.try_recv().is_err());
        assert_eq!(client.waits[0].retries.load(Relaxed), 1);
    }
}
