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
        result.push(
            if e.data.is_empty() || e.get_entry_type() == EntryType::EntryConfChangeV2 {
                Image::Rejected
            } else {
                serde_json::from_slice(&e.data)?
            },
        );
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
    let from:i64=sqlx::query_scalar("SELECT persisted FROM privchat_raft_cursor WHERE slot=$3 AND identity=$1 AND term=$2 FOR UPDATE")
        .bind(c.identity()).bind(term).bind((c.group+1) as i16).fetch_one(&mut *tx).await?;
    let from = u64::try_from(from)?;
    ensure!(from <= end, "cursor ahead of local application");
    if from == end {
        return Ok(end);
    }
    let path = c.path();
    let entries = tokio::task::spawn_blocking(move || batch(path, from, end)).await??;
    let next = from + entries.len() as u64;
    for e in entries {
        e.persist(&mut tx).await?;
    }
    let n = sqlx::query(
        "UPDATE privchat_raft_cursor SET persisted=$1 WHERE slot=$4 AND term=$2 AND persisted=$3",
    )
    .bind(next as i64)
    .bind(term)
    .bind(from as i64)
    .bind((c.group + 1) as i16)
    .execute(&mut *tx)
    .await?;
    ensure!(n.rows_affected() == 1, "stale PG writer");
    tx.commit().await?;
    Ok(next)
}

type Projector = (Config, u64, watch::Receiver<u64>, watch::Sender<u64>, u64);

// Fence every group in one transaction before allowing any replay.
pub(super) async fn start(projects: Vec<Projector>, url: &str) -> Result<()> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(projects.len() as u32 + 1)
        .connect(url)
        .await?;
    let mut tx = pool.begin().await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS public.privchat_raft_cursor(slot smallint PRIMARY KEY CHECK(slot BETWEEN 1 AND 16),identity text NOT NULL,term bigint NOT NULL,persisted bigint NOT NULL CHECK(persisted>=0))").execute(&mut *tx).await?;
    let slots: i64 = sqlx::query_scalar("SELECT count(*) FROM public.privchat_raft_cursor")
        .fetch_one(&mut *tx)
        .await?;
    ensure!(
        slots == 0 || slots == projects.len() as i64,
        "incomplete PostgreSQL cursor set"
    );
    let mut ready = Vec::new();
    for (c, term, rx, persisted, floor) in projects {
        let term = i64::try_from(term)?;
        let applied = *rx.borrow() as i64;
        let pos:i64=sqlx::query_scalar("INSERT INTO privchat_raft_cursor AS c VALUES($4,$1,$2,0)
    ON CONFLICT(slot) DO UPDATE SET term=excluded.term WHERE c.identity=excluded.identity AND c.term<excluded.term AND c.persisted<=$3 RETURNING persisted")
        .bind(c.identity()).bind(term).bind(applied).bind((c.group+1) as i16).fetch_one(&mut *tx).await.context("cluster identity, term or cursor conflict")?;
        ensure!(pos as u64 >= floor, "PostgreSQL is behind compacted prefix");
        ready.push((c, term, rx, persisted, pos));
    }
    tx.commit().await?;
    for (c, term, mut rx, persisted, pos) in ready {
        persisted.send_replace(pos as u64);
        let pool = pool.clone();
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
    }
    Ok(())
}
