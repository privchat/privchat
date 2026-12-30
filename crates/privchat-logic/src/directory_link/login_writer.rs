//! Committed standalone writes. Regional planning must remain rollback-only.
use crate::{
    directory::{Directory, Principal},
    identity::login::planning,
    remote_projection::bootstrap::{audit_marker, check_writer},
    single_instance_guard::{SingleInstanceGuard, WRITER_DRAIN},
    startup::HAS_RAFT_METADATA,
};
use anyhow::{ensure, Result};
use privchat_internal::directory::{Role, Token};
use sqlx::PgPool;
use uuid::Uuid;

pub async fn mark_login_writer(
    guard: &SingleInstanceGuard,
    cluster: &str,
    node: &str,
    boot: Uuid,
) -> Result<()> {
    guard.mark_writer(audit_marker(cluster, node, boot)).await
}

pub(super) async fn commit(
    pool: &PgPool,
    d: &Directory,
    who: &Principal,
    token: Token,
    data: &[u8],
) -> Result<Vec<u8>> {
    ensure!(who.role == Role::Msg, "wrong login writer role");
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    sqlx::query("SET LOCAL lock_timeout = '200ms'")
        .execute(&mut *tx)
        .await?;
    // A replacement guard waits for this transaction before starting any
    // business services, including the first regional bootstrap.
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(WRITER_DRAIN)
        .execute(&mut *tx)
        .await?;
    let marker = audit_marker(d.cluster(), &who.node, token.boot);
    check_writer(&mut tx, marker).await?;
    ensure!(
        !sqlx::query_scalar::<_, bool>(HAS_RAFT_METADATA)
            .fetch_one(&mut *tx)
            .await?,
        "standalone login writes disabled on Raft database"
    );
    let reply = planning::write(&mut tx, data).await?;
    // Lock the current lease only after the possibly contended token insert.
    // Recheck expiration after waiting for an in-flight directory update.
    let live: bool = sqlx::query_scalar(
        "SELECT expires_at > clock_timestamp() FROM (
           SELECT s.expires_at FROM public.privchat_service_directory d
           JOIN public.privchat_service_slots s USING(cluster)
           JOIN public.privchat_service_registrations r USING(cluster,role,node,generation)
           WHERE d.cluster=$1 AND d.epoch=$2 AND s.role=$3 AND s.node=$4
             AND s.generation=$5 AND s.lease_id=$6 AND r.boot_id=$7
             AND s.endpoint=$8 AND s.capabilities=$9 AND (s.ready & 1)=1
             AND NOT s.draining AND NOT s.retired
           FOR SHARE OF d,s
         ) AS current_grant",
    )
    .bind(d.cluster())
    .bind(token.epoch)
    .bind(who.role as i16)
    .bind(&who.node)
    .bind(token.generation)
    .bind(token.lease)
    .bind(token.boot)
    .bind(who.address.to_string())
    .bind(who.capabilities)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(false);
    ensure!(live, "expired login writer");
    check_writer(&mut tx, marker).await?;
    tx.commit().await?;
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::login::{planning::Request, CreateLoginLogRequest};
    use std::time::Duration;

    #[tokio::test]
    #[ignore = "requires PRIVCHAT_TEST_DIRECTORY_URL pointing at an empty disposable database"]
    async fn standalone_writer_fences() -> Result<()> {
        let url = std::env::var("PRIVCHAT_TEST_DIRECTORY_URL")?;
        let pool = PgPool::connect(&url).await?;
        let mut conn = pool.acquire().await?;
        crate::migrate::apply_pending(&mut conn, |_| {}).await?;
        drop(conn);
        let d = Directory::open(pool.clone(), "audit".into()).await?;
        let who = Principal {
            role: Role::Msg,
            node: "first".into(),
            address: "127.0.0.1:9111".parse()?,
            capabilities: 3,
        };
        let boot = Uuid::new_v4();
        let grant = d
            .register(&who, d.version().await?.epoch, boot, Uuid::new_v4(), None)
            .await?
            .token;
        d.renew(&who, grant, 1, 1).await?;
        let user = 45678910_i64;
        let device = Uuid::new_v4();
        sqlx::query("INSERT INTO privchat_users(user_id,username,display_name,qr_key) VALUES ($1,'audit','audit','audit01234567890')")
            .bind(user).execute(&pool).await?;
        sqlx::query(
            "INSERT INTO privchat_devices(device_id,user_id,device_type) VALUES($1,$2,'test')",
        )
        .bind(device)
        .bind(user)
        .execute(&pool)
        .await?;
        let request = || {
            Request::Create(Box::new(CreateLoginLogRequest {
                user_id: user,
                device_id: device,
                token_jti: Uuid::new_v4().to_string(),
                token_created_at: 11,
                device_type: "desktop".into(),
                device_name: None,
                device_model: None,
                os_version: None,
                app_id: "test".into(),
                app_version: None,
                ip_address: "::1".into(),
                user_agent: None,
                login_method: "test".into(),
                auth_source: None,
                status: 0,
                risk_score: 0,
                is_new_device: false,
                is_new_location: false,
                risk_factors: None,
                metadata: None,
            }))
        };
        let Request::Create(login) = request() else {
            unreachable!()
        };
        let req = Request::QueueLogin(login);
        assert!(req.execute(&pool).await.is_err());
        let Request::Create(login) = request() else {
            unreachable!()
        };
        let req = Request::QueueLogin(login);
        let data = req.encode()?;
        let guard = SingleInstanceGuard::acquire(&url).await?;
        assert!(commit(&pool, &d, &who, grant, &data).await.is_err());
        mark_login_writer(&guard, d.cluster(), &who.node, boot).await?;
        for table in ["cursor", "routes", "retired", "projector"] {
            sqlx::query(&format!("CREATE TABLE privchat_raft_{table}(slot int)"))
                .execute(&pool)
                .await?;
            assert!(commit(&pool, &d, &who, grant, &data).await.is_err());
            sqlx::query(&format!("DROP TABLE privchat_raft_{table}"))
                .execute(&pool)
                .await?;
        }
        let first = commit(&pool, &d, &who, grant, &data).await?;
        let planning::Reply::Login { row, created: true } = req.decode_reply(&first)? else {
            anyhow::bail!("missing first login")
        };
        let retry = commit(&pool, &d, &who, grant, &data).await?;
        assert!(matches!(
            req.decode_reply(&retry)?,
            planning::Reply::Login { created: false, .. }
        ));
        let claim = Request::ClaimNotices;
        let bytes = claim.encode()?;
        for expected in [1, 0] {
            let reply = commit(&pool, &d, &who, grant, &bytes).await?;
            let planning::Reply::Notices(rows) = claim.decode_reply(&reply)? else {
                anyhow::bail!("missing login notice batch")
            };
            assert_eq!(rows.len(), expected);
            if expected == 1 {
                assert_eq!(rows[0].log_id, row.log_id);
                assert_eq!(rows[0].user_id, user);
            }
        }
        let note = Request::Notify {
            id: row.log_id,
            method: "push".into(),
            at: 42,
        }
        .encode()?;
        commit(&pool, &d, &who, grant, &note).await?;
        commit(&pool, &d, &who, grant, &note).await?;
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM privchat_login_notices")
            .fetch_one(&pool)
            .await?;
        assert_eq!(left, 0);
        d.drain(&who, grant).await?;
        assert!(commit(&pool, &d, &who, grant, &request().encode()?)
            .await
            .is_err());
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM privchat_login_logs WHERE user_id=$1")
                .bind(user)
                .fetch_one(&pool)
                .await?;
        assert_eq!(count, 1);

        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
            .bind(WRITER_DRAIN)
            .execute(&mut *tx)
            .await?;
        drop(guard);
        let replacement = SingleInstanceGuard::acquire(&url);
        tokio::pin!(replacement);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut replacement)
                .await
                .is_err()
        );
        tx.rollback().await?;
        let _new_guard = tokio::time::timeout(Duration::from_secs(3), replacement).await??;
        Ok(())
    }
}
