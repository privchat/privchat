//! PostgreSQL moderation reads, used only before Raft submission.
use anyhow::Result;
use privchat_internal::moderation::{Audience, Moderation, Target};

pub struct Reads<'a>(pub(crate) &'a sqlx::PgPool);

const MAX_FROZEN: usize = 65536;
const ORDINARY: &str = "SELECT user_id, COALESCE(mute_until,0) FROM privchat_group_members
    WHERE group_id=$1 AND role=2 AND left_at IS NULL";

#[async_trait::async_trait]
impl Moderation for Reads<'_> {
    async fn load(&self, channel: i64, target: Target) -> Result<Audience> {
        match target {
            Target::Member { user, until } => Ok(Audience::Member { user, until }),
            Target::Group => {
                // ORDER excludes changes to group membership from the completed
                // preflight until the projection wait ends. No roster enters Raft.
                let members = sqlx::query_as(&format!("{ORDINARY} ORDER BY user_id LIMIT $2"))
                    .bind(channel)
                    .bind((MAX_FROZEN + 1) as i64)
                    .fetch_all(self.0)
                    .await?;
                Ok(if members.len() > MAX_FROZEN {
                    Audience::LargeGroup
                } else {
                    Audience::Group(members)
                })
            }
        }
    }

    async fn ordinary_until(&self, channel: i64, sender: i64) -> Result<Option<i64>> {
        let sql = format!("{ORDINARY} AND user_id=$2");
        let row: Option<(i64, i64)> = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            sqlx::query_as(&sql)
                .bind(channel)
                .bind(sender)
                .fetch_optional(self.0),
        )
        .await??;
        Ok(row.map(|v| v.1))
    }
    // The exclusive moderation preflight drained older projections. A claim
    // found here must follow the normal fenced receipt path, never a new denial.
    // Look up keys only, without loading a possibly large historical message.
    async fn claimed(
        &self,
        sender: i64,
        device: &str,
        local: u64,
        legacy: Option<&str>,
    ) -> Result<bool> {
        if local == 0 {
            return Ok(false);
        }
        Ok(tokio::time::timeout(
            std::time::Duration::from_millis(500),
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM privchat_client_msg_registry
            WHERE sender_id=$1 AND device_id=$2 AND local_message_id=$3)
            OR EXISTS (SELECT FROM privchat_message_dedup WHERE dedup_key=$4)",
            )
            .bind(sender)
            .bind(device)
            .bind(local as i64)
            .bind(legacy)
            .fetch_one(self.0),
        )
        .await??)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use privchat_internal::moderation::Refusal;
    #[tokio::test]
    async fn local_mute_decisions_do_not_require_a_live_database() -> Result<()> {
        let pool =
            sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
        pool.close().await;
        let reads = Reads(&pool);
        let personal = reads
            .load(
                42,
                Target::Member {
                    user: 7,
                    until: 101,
                },
            )
            .await?;
        assert_eq!(
            personal.refusal(&reads, 42, 7, 100).await?,
            Some(Refusal::MemberMuted)
        );
        assert_eq!(personal.refusal(&reads, 42, 7, 101).await?, None);
        assert_eq!(personal.refusal(&reads, 42, 8, 100).await?, None);
        assert!(!reads.claimed(7, "phone", 0, None).await?);
        assert!(reads.claimed(7, "phone", 1, None).await.is_err());
        assert!(reads.load(42, Target::Group).await.is_err());
        assert!(Audience::LargeGroup
            .refusal(&reads, 42, 7, 100)
            .await
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn group_refusal_requires_ordinary_membership_and_preserves_personal_mute() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .unwrap();
        let group = Audience::Group(vec![(3, 0), (7, 101)]);
        assert!(group
            .refusal(&Reads(&pool), 42, 1, 100)
            .await
            .unwrap()
            .is_none());
        assert!(group
            .refusal(&Reads(&pool), 42, 2, 100)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            group.refusal(&Reads(&pool), 42, 3, 100).await.unwrap(),
            Some(Refusal::GroupMuted)
        );
        assert_eq!(
            group.refusal(&Reads(&pool), 42, 7, 100).await.unwrap(),
            Some(Refusal::MemberMuted)
        );
        assert_eq!(
            group.refusal(&Reads(&pool), 42, 7, 101).await.unwrap(),
            Some(Refusal::GroupMuted)
        );
    }

    #[tokio::test]
    #[ignore = "requires an isolated PostgreSQL fixture"]
    async fn group_refusal_roster_boundary_in_postgres() -> Result<()> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?)
            .await?;
        // Connection-local table only. Exercise the real roster limit and SQL fallback.
        sqlx::raw_sql(
            "CREATE TEMP TABLE privchat_group_members (
            group_id bigint, user_id bigint, role smallint, left_at bigint, mute_until bigint,
            PRIMARY KEY(group_id, user_id));
        INSERT INTO privchat_group_members VALUES (42,1,0,NULL,NULL), (42,2,1,NULL,NULL),
            (42,3,2,10,NULL), (43,4,2,NULL,NULL);
        INSERT INTO privchat_group_members
            SELECT 42, i, 2, NULL, CASE WHEN i=5 THEN 101 END FROM generate_series(5,65540) AS i;",
        )
        .execute(&pool)
        .await?;
        let frozen = Reads(&pool).load(42, Target::Group).await?;
        assert!(matches!(&frozen, Audience::Group(v) if v.len()==MAX_FROZEN));
        sqlx::query("INSERT INTO privchat_group_members VALUES (42,65541,2,NULL,NULL)")
            .execute(&pool)
            .await?;
        let large = Reads(&pool).load(42, Target::Group).await?;
        assert!(matches!(large, Audience::LargeGroup));
        for audience in [&frozen, &large] {
            for user in 1..=4 {
                assert!(audience
                    .refusal(&Reads(&pool), 42, user, 100)
                    .await?
                    .is_none());
            }
            assert_eq!(
                audience.refusal(&Reads(&pool), 42, 5, 100).await?,
                Some(Refusal::MemberMuted)
            );
            assert_eq!(
                audience.refusal(&Reads(&pool), 42, 65540, 100).await?,
                Some(Refusal::GroupMuted)
            );
        }
        assert_eq!(
            large.refusal(&Reads(&pool), 42, 65541, 100).await?,
            Some(Refusal::GroupMuted)
        );
        assert!(frozen
            .refusal(&Reads(&pool), 42, 65541, 100)
            .await?
            .is_none());
        let held = pool.acquire().await?;
        assert!(large.refusal(&Reads(&pool), 42, 65541, 100).await.is_err());
        drop(held);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires an isolated PostgreSQL fixture"]
    async fn projected_claim_precedes_mute_for_both_transports() -> Result<()> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?)
            .await?;
        sqlx::raw_sql("CREATE TEMP TABLE privchat_client_msg_registry(sender_id bigint, device_id text, local_message_id bigint);
        CREATE TEMP TABLE privchat_message_dedup(dedup_key text);
        INSERT INTO privchat_client_msg_registry VALUES(11,'phone',-1);
        INSERT INTO privchat_message_dedup VALUES('client:11:phone:7')").execute(&pool).await?;
        for legacy in [None, Some("unclaimed")] {
            assert!(Reads(&pool).claimed(11, "phone", u64::MAX, legacy).await?);
            assert!(!Reads(&pool).claimed(12, "phone", u64::MAX, legacy).await?);
            assert!(!Reads(&pool).claimed(11, "tablet", u64::MAX, legacy).await?);
            assert!(!Reads(&pool).claimed(11, "phone", 7, legacy).await?);
        }
        assert!(
            Reads(&pool)
                .claimed(11, "phone", 7, Some("client:11:phone:7"))
                .await?
        );
        pool.close().await;
        assert!(Reads(&pool).claimed(11, "phone", 7, None).await.is_err());
        assert!(!Reads(&pool).claimed(11, "phone", 0, None).await?);
        Ok(())
    }
}
