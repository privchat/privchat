//! Run against disposable application and directory databases only.
use super::*;
use anyhow::{Context, Result};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Child, Command},
    time::Duration,
};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
#[ignore = "requires PRIVCHAT_TEST_DIRECTORY_URL and prebuilt Logic and File binaries"]
async fn file_resumes_embedded_session_without_database_credentials() -> Result<()> {
    let db = std::env::var("PRIVCHAT_TEST_DIRECTORY_URL")?;
    let directory = sqlx::PgPool::connect(&db).await?;
    let binaries = std::env::var_os("PRIVCHAT_TEST_BIN_DIR")
        .map(PathBuf::from)
        .context("set PRIVCHAT_TEST_BIN_DIR to the built binary directory")?;
    let pool = pool().await.context("missing application database")?;
    let uid = 9_971_011;
    cleanup(&pool, &[uid]).await;
    let rig = rig(pool.clone()).await;
    let (plain, body) = attachment(UNIT * 2 + 123, 0xc7);
    let token = rig.issue(uid, &plain, &body).await;
    assert_eq!(rig.chunk(&token, 0, &body[..UNIT]).await.0, StatusCode::OK);
    let tmp = tempfile::tempdir()?;
    let path = |name: &str| tmp.path().join(name);
    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(params, KeyPair::generate()?)?;
    fs::write(path("ca"), ca.pem())?;
    let leaf = |name: &str| -> Result<String> {
        let key = KeyPair::generate()?;
        let cert = CertificateParams::new(vec!["localhost".into()])?.signed_by(&key, &ca)?;
        fs::write(path(name), cert.pem())?;
        let file = path(&format!("{name}.key"));
        fs::write(&file, key.serialize_pem())?;
        fs::set_permissions(file, fs::Permissions::from_mode(0o600))?;
        Ok(sha256_hex(cert.der().as_ref()))
    };
    leaf("server")?;
    let pin = leaf("file")?;
    let cluster = uuid::Uuid::new_v4().to_string();
    let bind = || std::net::TcpListener::bind("127.0.0.1:0");
    let sockets = [bind()?, bind()?];
    let logic = sockets[0].local_addr()?;
    let file = sockets[1].local_addr()?;
    drop(sockets);
    let save = |name: &str, config: serde_json::Value| -> Result<()> {
        fs::write(path(name), serde_json::to_vec(&config)?)?;
        Ok(())
    };
    save(
        "logic.json",
        json!({"cluster":cluster,"bind":logic,"certificate":path("server"),"key":path("server.key"),"ca":path("ca"),"max_inflight":4,
 "peers":[{"role":"file","address":file,"node":"file-1","capabilities":2,"fingerprint":pin}]}),
    )?;
    save(
        "client.json",
        json!({"cluster":cluster,"node":"file-1","seeds":[logic],"server_name":"localhost","certificate":path("file"),"key":path("file.key"),"ca":path("ca")}),
    )?;
    save(
        "file.json",
        json!({"bind":file,"session_root":rig.state.file_service.upload_session_root()?,"max_inflight":4}),
    )?;
    let _file = Process(
        Command::new(binaries.join("privchat-file"))
            .env_clear()
            .env("PRIVCHAT_DIRECTORY_CLIENT", path("client.json"))
            .args(["--resume-only", "--config-file"])
            .arg(path("file.json"))
            .spawn()?,
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(4))
        .build()?;
    let base = format!("http://{file}/api/app/files");
    let status = || {
        client
            .get(format!("{base}/status"))
            .header("X-Upload-Token", &token)
            .send()
    };
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Ok(r) = status().await {
                assert_eq!(r.status(), 503);
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    })
    .await?;
    let _logic = Process(
        Command::new(binaries.join("privchat-logic"))
            .env_clear()
            .env("DATABASE_URL", &db)
            .args(["--directory-only", "--config-file"])
            .arg(path("logic.json"))
            .spawn()?,
    );
    tokio::time::timeout(Duration::from_secs(16), async {
        loop {
            if let Ok(r) = status().await {
                if r.status() == 200 {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await?;
    let ready: i64 = sqlx::query_scalar(
        "SELECT ready FROM privchat_service_slots WHERE cluster=$1 AND role=3 AND node='file-1'",
    )
    .bind(&cluster)
    .fetch_one(&directory)
    .await?;
    assert_eq!(ready, 2);
    let progress = status().await?.json::<serde_json::Value>().await?;
    assert_eq!(progress["data"], rig.status(&token).await);
    let mut wrong = token.clone();
    let last = wrong.pop().unwrap();
    wrong.push(if last == 'f' { '0' } else { 'f' });
    let denied = client
        .get(format!("{base}/status"))
        .header("X-Upload-Token", wrong)
        .send()
        .await?;
    assert_eq!(denied.status(), 410);
    assert_eq!(denied.json::<serde_json::Value>().await?["code"], 20613);
    // Detach only this test's disposable staging directory.
    let staging = rig.session_dir(&token).parent().unwrap().to_owned();
    let offline = staging.with_file_name("offline");
    fs::rename(&staging, &offline)?;
    assert_eq!(status().await?.status(), 503);
    let wait_ready = |expected: i64| {
        let directory = &directory;
        let cluster = &cluster;
        async move {
            tokio::time::timeout(Duration::from_secs(20),async {
                loop {
                    let ready:i64=sqlx::query_scalar("SELECT ready FROM privchat_service_slots WHERE cluster=$1 AND role=3 AND node='file-1' AND expires_at>clock_timestamp()").bind(cluster).fetch_one(directory).await?;
                    if ready==expected { return Ok::<_,anyhow::Error>(()); }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }).await?
        }
    };
    wait_ready(0).await?;
    fs::rename(&offline, &staging)?;
    wait_ready(2).await?;
    assert_eq!(status().await?.json::<serde_json::Value>().await?, progress);
    let upload = |digest: String| {
        client
            .put(format!("{base}/chunk?offset={UNIT}"))
            .header("X-Upload-Token", &token)
            .header("X-Chunk-SHA256", digest)
            .body(body[UNIT..].to_vec())
            .send()
    };
    let bad = upload("0".repeat(64)).await?;
    assert_eq!(bad.status(), 422);
    assert_eq!(bad.json::<serde_json::Value>().await?["code"], 20611);
    for outcome in ["written", "already_present"] {
        let response = upload(sha256_hex(&body[UNIT..]))
            .await?
            .json::<serde_json::Value>()
            .await?;
        assert_eq!(response["data"]["outcome"], outcome, "{response}");
        assert_eq!(response["data"]["complete"], true);
    }
    assert_eq!(rig.rows_of(&pool, uid).await, 0);
    let (code, response) = rig.complete(&token).await;
    assert_eq!(code, StatusCode::OK, "{response}");
    assert_eq!(rig.stored_bytes(file_id_of(&response)).await, body);
    assert_eq!(rig.rows_of(&pool, uid).await, 1);
    let late = upload(sha256_hex(&body[UNIT..])).await?;
    assert_eq!(late.status(), 409);
    assert_eq!(late.json::<serde_json::Value>().await?["code"], 20614);
    cleanup(&pool, &[uid]).await;
    Ok(())
}
