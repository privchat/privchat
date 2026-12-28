//! Operator-published, full snapshots. No credentials or Raft addresses.
use anyhow::{ensure, Result};
use privchat_internal::Advertisement;
use std::{io::Read, path::PathBuf, time::Duration};
use tokio::sync::watch;

async fn load(path: PathBuf) -> Result<Advertisement> {
    tokio::task::spawn_blocking(move || {
        ensure!(
            std::fs::symlink_metadata(&path)?.is_file(),
            "expected regular topology file"
        );
        let mut data = Vec::new();
        std::fs::File::open(path)?
            .take(16385)
            .read_to_end(&mut data)?;
        ensure!(data.len() <= 16384, "oversized topology");
        let snapshot: Advertisement = serde_json::from_slice(&data)?;
        snapshot.validate()?;
        Ok(snapshot)
    })
    .await?
}

pub(super) async fn start(endpoints: Vec<String>) -> Result<watch::Receiver<Advertisement>> {
    let Some(path) = std::env::var_os("PRIVCHAT_MSG_ADVERTISE_FILE").map(PathBuf::from) else {
        return Ok(watch::channel(Advertisement {
            revision: 0,
            endpoints,
        })
        .1);
    };
    ensure!(
        std::env::var_os("PRIVCHAT_MSG_ADVERTISE").is_none(),
        "conflicting Msg advertisement sources"
    );
    let (tx, rx) = watch::channel(load(path.clone()).await?);
    tokio::spawn(async move {
        let mut failed = false;
        loop {
            tokio::select! {
                _ = tx.closed() => return,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            let next = load(path.clone()).await;
            let result = next.and_then(|next| {
                {
                    let last = tx.borrow();
                    if next == *last {
                        return Ok(());
                    }
                    ensure!(
                        next.revision > last.revision,
                        "stale or conflicting Msg topology"
                    );
                }
                tx.send_replace(next);
                Ok(())
            });
            if let Err(error) = &result {
                if !failed {
                    eprintln!("keeping previous Msg topology: {error}");
                }
            }
            failed = result.is_err();
        }
    });
    Ok(rx)
}
