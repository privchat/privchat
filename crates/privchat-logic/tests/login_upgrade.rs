use privchat_logic::migrate::{applied_migrations, apply_pending, apply_pending_with_hook};
use sqlx::{Connection, PgConnection};

#[tokio::test]
#[ignore = "requires a fresh PostgreSQL database in PRIVCHAT_TEST_UPGRADE_URL"]
async fn interrupted_notice_upgrade_preserves_legacy_audits() -> anyhow::Result<()> {
    let url = std::env::var("PRIVCHAT_TEST_UPGRADE_URL")?;
    let mut db = PgConnection::connect(&url).await?;
    let empty: bool =
        sqlx::query_scalar("SELECT to_regclass('public.privchat_migrations') IS NULL")
            .fetch_one(&mut db)
            .await?;
    anyhow::ensure!(empty, "requires a fresh database");
    let failure = apply_pending_with_hook(
        &mut db,
        |_| {},
        |name| {
            anyhow::ensure!(name != "017_login_notice", "interrupt before ledger insert");
            Ok(())
        },
    )
    .await
    .unwrap_err();
    assert_eq!(
        failure.root_cause().to_string(),
        "interrupt before ledger insert"
    );
    drop(db);

    let mut db = PgConnection::connect(&url).await?;
    assert_eq!(applied_migrations(&mut db).await?.len(), 16);
    let rolled_back: bool = sqlx::query_scalar(
        "SELECT to_regclass('public.privchat_login_notices') IS NULL AND
         provolatile='i' FROM pg_proc WHERE oid='public.now_millis()'::regprocedure",
    )
    .fetch_one(&mut db)
    .await?;
    assert!(rolled_back);
    sqlx::raw_sql(
        "INSERT INTO privchat_users(user_id,username,qr_key) VALUES(1,'legacy','fixture');
        INSERT INTO privchat_devices(user_id,device_id,device_type)
        VALUES(1,'00000000-0000-0000-0000-000000000001','linux');
        INSERT INTO privchat_login_logs(log_id,user_id,device_id,token_jti,token_created_at,
            device_type,app_id,ip_address,login_method,is_new_device)
        VALUES(2,1,'00000000-0000-0000-0000-000000000001','legacy',1,
            'linux','fixture','127.0.0.1','token',true)",
    )
    .execute(&mut db)
    .await?;
    let audit = "SELECT to_jsonb(l)::text FROM privchat_login_logs l WHERE log_id=2";
    let before: String = sqlx::query_scalar(audit).fetch_one(&mut db).await?;
    let pending = apply_pending(&mut db, |_| {}).await?;
    assert_eq!(
        pending.first().map(String::as_str),
        Some("017_login_notice")
    );
    assert!(apply_pending(&mut db, |_| {}).await?.is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, String>(audit)
            .fetch_one(&mut db)
            .await?,
        before
    );
    let upgraded: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM privchat_login_notices) AND provolatile='s'
         FROM pg_proc WHERE oid='public.now_millis()'::regprocedure",
    )
    .fetch_one(&mut db)
    .await?;
    assert!(upgraded);
    Ok(())
}

#[test]
fn embedded_sequence_matches_logic_sql_files() -> anyhow::Result<()> {
    use privchat_logic::migrate::MIGRATIONS;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut expected = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("sql") {
            continue;
        }
        let name = path.file_stem().unwrap().to_str().unwrap().to_owned();
        if !name.starts_with("000_") {
            expected.push((name, std::fs::read_to_string(path)?));
        }
    }
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(MIGRATIONS.len(), expected.len());
    assert_eq!(MIGRATIONS.first().unwrap().0, "001_baseline");
    for ((name, sql), (embedded_name, embedded_sql)) in expected.iter().zip(MIGRATIONS) {
        assert_eq!(name.as_str(), *embedded_name);
        assert!(sql.as_str() == *embedded_sql, "embedded migration changed: {name}");
    }
    Ok(())
}
