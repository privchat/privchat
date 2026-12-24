use super::*;
use privchat::regional::Image;
use sqlx::PgPool;

fn batch(path: PathBuf, from: u64, end: u64) -> Result<Vec<Image>> {
    let db =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt =
        db.prepare("SELECT data FROM log WHERE idx>? AND idx<=? ORDER BY idx LIMIT 32")?;
    let mut rows = stmt.query(rusqlite::params![from, end])?;
    let mut result = vec![];
    let mut bytes = 0;
    while let Some(row) = rows.next()? {
        let data: Vec<u8> = row.get(0)?;
        let e = Entry::decode(data.as_slice())?;
        ensure!(e.index == from + result.len() as u64 + 1, "projection gap");
        result.push(if e.data.is_empty() {
            Image::Rejected
        } else {
            serde_json::from_slice(&e.data)?
        });
        bytes += data.len();
        if bytes >= FRAME_LIMIT {
            break;
        }
    }
    ensure!(!result.is_empty(), "missing committed suffix");
    Ok(result)
}

async fn project(pool: &PgPool, c: &Config, term: i64, end: u64) -> Result<u64> {
    let mut tx = pool.begin().await?;
    let from:i64=sqlx::query_scalar("SELECT persisted FROM privchat_raft_cursor WHERE slot=1 AND identity=$1 AND term=$2 FOR UPDATE")
        .bind(c.identity()).bind(term).fetch_one(&mut *tx).await?;
    let from = u64::try_from(from)?;
    ensure!(from <= end, "cursor ahead of local application");
    if from == end {
        return Ok(end);
    }
    let path = c.dir.join("raft.sqlite");
    let entries = tokio::task::spawn_blocking(move || batch(path, from, end)).await??;
    let next = from + entries.len() as u64;
    for e in entries {
        e.persist(&mut tx).await?;
    }
    let n = sqlx::query(
        "UPDATE privchat_raft_cursor SET persisted=$1 WHERE slot=1 AND term=$2 AND persisted=$3",
    )
    .bind(next as i64)
    .bind(term)
    .bind(from as i64)
    .execute(&mut *tx)
    .await?;
    ensure!(n.rows_affected() == 1, "stale PG writer");
    tx.commit().await?;
    Ok(next)
}

pub(super) async fn start(
    c: &Config,
    url: &str,
    term: u64,
    mut rx: watch::Receiver<u64>,
    persisted: watch::Sender<u64>,
) -> Result<()> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(url)
        .await?;
    let term = i64::try_from(term)?;
    let mut tx = pool.begin().await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS public.privchat_raft_cursor(slot smallint PRIMARY KEY CHECK(slot=1),identity text NOT NULL,term bigint NOT NULL,persisted bigint NOT NULL CHECK(persisted>=0))").execute(&mut *tx).await?;
    let applied = *rx.borrow() as i64;
    let pos:i64=sqlx::query_scalar("INSERT INTO privchat_raft_cursor AS c VALUES(1,$1,$2,0)
    ON CONFLICT(slot) DO UPDATE SET term=excluded.term WHERE c.identity=excluded.identity AND c.term<excluded.term AND c.persisted<=$3 RETURNING persisted")
        .bind(c.identity()).bind(term).bind(applied).fetch_one(&mut *tx).await.context("cluster identity, term or cursor conflict")?;
    tx.commit().await?;
    persisted.send_replace(pos as u64);
    let c = c.clone();
    tokio::spawn(async move {
        loop {
            let end = *rx.borrow_and_update();
            if end <= *persisted.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
                continue;
            }
            match project(&pool, &c, term, end).await {
                Ok(next) => {
                    persisted.send_replace(next);
                }
                Err(e) => {
                    eprintln!("raft projection failed: {e:#}");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    });
    Ok(())
}
