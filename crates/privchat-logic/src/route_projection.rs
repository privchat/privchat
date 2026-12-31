//! PostgreSQL partition directory. The caller owns the projection transaction.
use anyhow::{ensure, Result};
use sqlx::{Postgres, Transaction};

pub async fn init(tx: &mut Transaction<'_, Postgres>, groups: usize) -> Result<()> {
    if groups == 1 {
        return Ok(());
    }
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.privchat_raft_routes') IS NOT NULL")
            .fetch_one(&mut **tx)
            .await?;
    // Keep the directory format marker on a separate durable object. Losing
    // the routes table must never cause a return to the bootstrap mapping.
    let initialized:bool=sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid='public.privchat_raft_cursor'::regclass AND attname='route_format' AND NOT attisdropped)").fetch_one(&mut **tx).await?;
    ensure!(!initialized || exists, "partition directory lost");
    if !initialized {
        sqlx::query("ALTER TABLE public.privchat_raft_cursor ADD COLUMN route_format smallint NOT NULL DEFAULT 1 CHECK(route_format=1)").execute(&mut **tx).await?;
    }
    if !exists {
        sqlx::query("CREATE TABLE public.privchat_raft_routes(partition_id int PRIMARY KEY CHECK(partition_id BETWEEN 0 AND 4095), owner_group int NOT NULL,epoch bigint NOT NULL CHECK(epoch>=0),previous_group int,source_index bigint)").execute(&mut **tx).await?;
        sqlx::query("INSERT INTO public.privchat_raft_routes(partition_id,owner_group,epoch) SELECT n,n%$1,0 FROM generate_series(0,4095) n").bind(groups as i32).execute(&mut **tx).await?;
    }
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM public.privchat_raft_routes WHERE owner_group>=0 AND owner_group<$1 AND ((epoch=0 AND owner_group=partition_id%$1) OR (epoch>0 AND previous_group<>owner_group AND source_index>0 AND source_index<=(SELECT persisted FROM public.privchat_raft_cursor WHERE slot=previous_group+1)))").bind(groups as i32).fetch_one(&mut **tx).await?;
    ensure!(count == 4096, "incomplete partition directory");
    Ok(())
}

pub async fn handoff(
    tx: &mut Transaction<'_, Postgres>,
    partition: usize,
    from: usize,
    to: usize,
    epoch: i64,
    idx: u64,
) -> Result<()> {
    let r=sqlx::query("UPDATE public.privchat_raft_routes SET owner_group=$1,epoch=epoch+1,previous_group=owner_group,source_index=$2 WHERE partition_id=$3 AND owner_group=$4 AND epoch=$5")
            .bind(to as i32).bind(i64::try_from(idx)?).bind(partition as i32).bind(from as i32).bind(epoch).execute(&mut **tx).await?;
    ensure!(r.rows_affected() == 1, "stale handoff");
    Ok(())
}
pub async fn check_owner(
    tx: &mut Transaction<'_, Postgres>,
    partition: usize,
    group: usize,
    epoch: i64,
) -> Result<()> {
    let route: (i32, i64) = sqlx::query_as(
        "SELECT owner_group,epoch FROM public.privchat_raft_routes WHERE partition_id=$1 FOR SHARE",
    )
    .bind(partition as i32)
    .fetch_one(&mut **tx)
    .await?;
    ensure!(route == (group as i32, epoch), "stale partition write");
    Ok(())
}

/// Lock a stationary batch in partition order. Every distinct (partition,
/// epoch) must match one row, including when the same partition occurs twice
/// with conflicting epochs. The locks live until the cursor transaction ends.
pub(crate) async fn check_batch(
    tx: &mut Transaction<'_, Postgres>,
    group: usize,
    mut expected: Vec<(i32, i64)>,
) -> Result<()> {
    expected.sort_unstable();
    expected.dedup();
    match expected.as_slice() {
        [] => return Ok(()),
        [(partition, epoch)] => return check_owner(tx, *partition as usize, group, *epoch).await,
        _ => (),
    }
    let ids: Vec<_> = expected.iter().map(|&(id, _)| id).collect();
    let actual: Vec<(i32, i64)> = sqlx::query_as(
        "SELECT partition_id,epoch FROM public.privchat_raft_routes
         WHERE partition_id=ANY($1) AND owner_group=$2 ORDER BY partition_id FOR SHARE",
    )
    .bind(ids)
    .bind(group as i32)
    .fetch_all(&mut **tx)
    .await?;
    ensure!(actual == expected, "stale partition write");
    Ok(())
}
