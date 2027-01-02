//! One snapshot for all four historical admin counters, including soft deletes.
use anyhow::{ensure, Result};
use sqlx::PgPool;

pub struct Counts([i64; 4]);

// Materialize the UTC boundary once. Inlining evaluates date_trunc per row.
pub async fn read(pool: &PgPool) -> Result<Counts> {
    let (total, today, week, month): (i64,i64,i64,i64) = sqlx::query_as(
        "WITH boundary AS MATERIALIZED (
          SELECT (extract(epoch FROM date_trunc('day', statement_timestamp(), 'UTC')) * 1000)::bigint AS start_ms
        )
        SELECT count(*), count(*) FILTER (WHERE created_at >= start_ms),
               count(*) FILTER (WHERE created_at >= start_ms - 604800000),
               count(*) FILTER (WHERE created_at >= start_ms - 2592000000)
        FROM privchat_messages CROSS JOIN boundary"
    ).fetch_one(pool).await?;
    Ok(Counts([total, today, week, month]))
}

impl Counts {
    pub fn json(self) -> serde_json::Value {
        let [total, today, this_week, this_month] = self.0;
        serde_json::json!({"total":total,"today":today,"this_week":this_week,"this_month":this_month})
    }
    pub fn encode(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(33);
        out.push(1);
        for n in self.0 {
            out.extend_from_slice(&n.to_be_bytes());
        }
        out
    }
    pub fn decode(data: &[u8]) -> Result<Self> {
        ensure!(
            data.len() == 33 && data[0] == 1,
            "invalid message counts frame"
        );
        let mut counts = [0; 4];
        for (n, bytes) in counts.iter_mut().zip(data[1..].chunks_exact(8)) {
            *n = i64::from_be_bytes(bytes.try_into()?);
        }
        let [total, today, week, month] = counts;
        ensure!(
            0 <= today && today <= week && week <= month && month <= total,
            "invalid message counts"
        );
        Ok(Self(counts))
    }
}

#[test]
fn message_stats_wire() -> Result<()> {
    let mut wire = Counts([10, 1, 2, 4]).encode();
    assert_eq!(Counts::decode(&wire)?.0, [10, 1, 2, 4]);
    assert!(Counts::decode(&wire[..32]).is_err());
    wire.push(1);
    assert!(Counts::decode(&wire).is_err());
    for row in [[10, -1, 2, 4], [10, 3, 2, 4], [10, 1, 5, 4], [3, 1, 2, 4]] {
        assert!(Counts::decode(&Counts(row).encode()).is_err());
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PRIVCHAT_TEST_DATABASE_URL"]
async fn utc_message_stats_boundaries() -> Result<()> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?)
        .await?;
    // Shadow the real partitioned table for this connection only.
    sqlx::query("CREATE TEMP TABLE privchat_messages(created_at bigint NOT NULL)")
        .execute(&pool)
        .await?;
    sqlx::query("SET TIME ZONE 'Pacific/Honolulu'")
        .execute(&pool)
        .await?;
    assert_eq!(read(&pool).await?.0, [0; 4]);
    sqlx::query(
        "INSERT INTO privchat_messages
         SELECT ((now() AT TIME ZONE 'UTC')::date - DATE '1970-01-01')::bigint * 86400000
                  - days::bigint * 86400000 - delta
         FROM unnest(ARRAY[0,7,30]) days CROSS JOIN unnest(ARRAY[0,1]) delta",
    )
    .execute(&pool)
    .await?;
    assert_eq!(read(&pool).await?.0, [6, 1, 3, 5]);
    pool.close().await;
    Ok(())
}

impl crate::channel::entities::Reads<'_> {
    pub async fn message_counts(&self) -> Result<Counts> {
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote() {
            return Counts::decode(&link.message_stats().await?);
        }
        read(self.pool()?).await
    }
}
