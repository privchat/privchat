//! Use a single connection so temporary tables never escape this test.
use privchat_logic::media_ref_backfill::{backfill_from, verify_no_gaps};
use sqlx::postgres::PgPoolOptions;

#[tokio::test]
#[ignore = "requires PRIVCHAT_TEST_DATABASE_URL for a standalone PostgreSQL fixture"]
async fn media_references_are_repeatable_and_verified() -> anyhow::Result<()> {
    let url = std::env::var("PRIVCHAT_TEST_DATABASE_URL")?;
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::raw_sql(
        r#"
        CREATE TEMP TABLE privchat_messages (
            message_id bigint, created_at bigint, message_type smallint, metadata jsonb
        );
        CREATE TEMP TABLE privchat_message_file_refs (
            message_id bigint, message_created_at bigint, file_id bigint,
            role smallint, ordinal integer, created_at bigint,
            UNIQUE(message_id, role, ordinal)
        );
        INSERT INTO privchat_messages VALUES
            (1, 10, 2, '{"file_id":100,"thumbnail_file_id":200,"width":800,"height":600}'),
            (2, 10, 2, '{"file_id":300,"width":800,"height":600}');
    "#,
    )
    .execute(&db)
    .await?;
    assert!(verify_no_gaps(&db, 0).await.is_err());
    assert_eq!(verify_no_gaps(&db, 1).await?.mismatches.len(), 2);
    assert_eq!(backfill_from(&db, 1, 10).await?.refs_inserted, 3);
    assert_eq!(backfill_from(&db, 1, 0).await?.refs_inserted, 0);
    assert!(verify_no_gaps(&db, 1).await?.is_clean());
    sqlx::query("UPDATE pg_temp.privchat_message_file_refs SET file_id=301 WHERE file_id=300")
        .execute(&db)
        .await?;
    assert_eq!(verify_no_gaps(&db, 1).await?.mismatches.len(), 1);
    Ok(())
}
