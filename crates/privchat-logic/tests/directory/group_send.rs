//! Verify the real proposal query against independently locked policy rows.
use anyhow::Result;
use privchat_logic::proposal::{active_sender, group_post_allowed, send_allowed};
use sqlx::PgPool;

pub async fn exercise(pool: &PgPool, group: i64, owner: i64, member: i64) -> Result<()> {
    let recipients = [owner, member];
    let mut tx = pool.begin().await?;
    assert!(send_allowed(&mut tx, group, member, 1, &recipients).await?);
    for (sql, id) in [
        ("SELECT 1 FROM privchat_users WHERE user_id=$1 FOR UPDATE NOWAIT", member),
        ("SELECT 1 FROM privchat_groups WHERE group_id=$1 FOR UPDATE NOWAIT", group),
        ("SELECT 1 FROM privchat_group_members WHERE user_id=$1 AND group_id=$2 FOR UPDATE NOWAIT", member),
    ] {
        let mut q = sqlx::query(sql).bind(id);
        if sql.contains("$2") {
            q = q.bind(group);
        }
        let err = q.fetch_one(pool).await.unwrap_err();
        assert_eq!(err.as_database_error().and_then(|e| e.code()).as_deref(), Some("55P03"));
    }
    tx.rollback().await?;
    for (sql, id) in [
        ("UPDATE privchat_users SET status=1 WHERE user_id=$1",member),
        ("UPDATE privchat_groups SET all_muted=true WHERE group_id=$1",group),
        ("UPDATE privchat_groups SET allow_member_post=false WHERE group_id=$1",group),
        ("UPDATE privchat_group_members SET mute_until=9223372036854775807 WHERE user_id=$1 AND group_id=$2",member),
        ("UPDATE privchat_group_members SET permissions='{\"can_send_message\":false}' WHERE user_id=$1 AND group_id=$2",member),
        ("DELETE FROM privchat_group_members WHERE user_id=$1 AND group_id=$2",member),
    ] {
        let mut tx = pool.begin().await?;
        let mut q = sqlx::query(sql).bind(id);
        if sql.contains("$2") {
            q = q.bind(group);
        }
        assert_eq!(q.execute(&mut *tx).await?.rows_affected(), 1);
        for sender in recipients {
            let allowed = active_sender(&mut tx,sender).await?
                && group_post_allowed(&mut tx,group,sender,chrono::Utc::now().timestamp_millis()).await?;
            assert_eq!(allowed,sender==owner);
            assert_eq!(send_allowed(&mut tx,group,sender,1,&recipients).await?,allowed);
        }
        tx.rollback().await?;
    }
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE privchat_groups SET status=NULL WHERE group_id=$1")
        .bind(group)
        .execute(&mut *tx)
        .await?;
    assert!(
        group_post_allowed(&mut tx, group, owner, chrono::Utc::now().timestamp_millis())
            .await
            .is_err()
    );
    assert!(send_allowed(&mut tx, group, owner, 1, &recipients)
        .await
        .is_err());
    tx.rollback().await?;
    if std::env::var_os("PRIVCHAT_TEST_POLICY_TIMING").is_some() {
        // Hold the same locks on a warm connection. Alternate order to avoid
        // attributing statement preparation or pool checkout to one path.
        let mut tx = pool.begin().await?;
        for combined in [false, true, true, false, false, true, true, false] {
            let start = std::time::Instant::now();
            for _ in 0..250 {
                if combined {
                    assert!(send_allowed(&mut tx, group, member, 1, &recipients).await?);
                } else {
                    assert!(active_sender(&mut tx, member).await?);
                    assert!(
                        group_post_allowed(
                            &mut tx,
                            group,
                            member,
                            chrono::Utc::now().timestamp_millis()
                        )
                        .await?
                    );
                }
            }
            eprintln!(
                "policy_us combined={combined} n=250 elapsed={}",
                start.elapsed().as_micros()
            );
        }
        tx.rollback().await?;
    }
    Ok(())
}
