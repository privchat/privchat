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
    exercise(Mode::Resume).await
}

#[tokio::test]
#[ignore = "requires PRIVCHAT_TEST_DIRECTORY_URL and prebuilt Logic and File binaries"]
async fn logic_opens_a_proxy_upload_on_registered_file() -> Result<()> {
    exercise(Mode::Proxy).await
}

#[tokio::test]
#[ignore = "requires PRIVCHAT_TEST_DIRECTORY_URL and prebuilt Logic and File binaries"]
async fn placement_avoids_dead_workers_and_preserves_existing_uploads() -> Result<()> {
    exercise(Mode::Shared).await
}

#[tokio::test]
#[ignore = "requires migrated disposable PostgreSQL and prebuilt Logic and File"]
async fn independent_file_completes_with_private_staging() -> Result<()> {
    exercise(Mode::Mixed).await
}

#[tokio::test]
#[ignore = "requires migrated disposable PostgreSQL and prebuilt Logic and File"]
async fn two_private_volumes_keep_the_winning_object_source() -> Result<()> {
    exercise(Mode::PrivatePool).await?;
    exercise(Mode::RemotePool).await
}

#[tokio::test]
#[ignore = "requires TLS MinIO, disposable PostgreSQL and independent File and Logic binaries"]
async fn independent_s3_upload_and_recovery() -> Result<()> {
    exercise(Mode::Direct).await
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Resume,
    Proxy,
    Shared,
    Mixed,
    PrivatePool,
    RemotePool,
    Direct,
}

async fn exercise(mode: Mode) -> Result<()> {
    let proxy = mode != Mode::Resume;
    let multi = matches!(mode, Mode::Shared | Mode::Mixed | Mode::PrivatePool | Mode::RemotePool | Mode::Direct);
    let independent = matches!(mode, Mode::Mixed | Mode::PrivatePool | Mode::RemotePool | Mode::Direct);
    let direct = mode == Mode::Direct;
    let remote = mode == Mode::RemotePool || direct;
    let private_pool = mode == Mode::PrivatePool || remote;
    let db = std::env::var("PRIVCHAT_TEST_DIRECTORY_URL")?;
    let directory = sqlx::PgPool::connect(&db).await?;
    let binaries = std::env::var_os("PRIVCHAT_TEST_BIN_DIR")
        .map(PathBuf::from)
        .context("set PRIVCHAT_TEST_BIN_DIR to the built binary directory")?;
    let pool = pool().await.context("missing application database")?;
    let uid = if multi {
        9_971_013
    } else if proxy {
        9_971_012
    } else {
        9_971_011
    };
    cleanup(&pool, &[uid]).await;
    let mut rig = rig(pool.clone()).await;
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
    let sockets = [bind()?, bind()?, bind()?, bind()?, bind()?];
    let other = sockets[3].local_addr()?;
    let control_b = sockets[4].local_addr()?;
    let pin_b = leaf("file2")?;
    let control = sockets[2].local_addr()?;
    let owner_pin = leaf("owner")?;
    let capabilities = if private_pool {
        6
    } else if proxy {
        3
    } else {
        2
    };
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
 "peers":[{"role":"file","address":if proxy {control} else {file},"node":"file-1","capabilities":capabilities,"fingerprint":pin},
 {"role":"file","address":control_b,"node":"file-2","capabilities":if independent {6} else {3},"fingerprint":pin_b},
 {"role":"logic","address":logic,"node":"logic-1","capabilities":if remote {8} else {1},"fingerprint":owner_pin}]}),
    )?;
    save(
        "client.json",
        json!({"cluster":cluster,"node":"file-1","seeds":[logic],"server_name":"localhost","certificate":path("file"),"key":path("file.key"),"ca":path("ca")}),
    )?;
    let mut file_cfg = json!({"bind":file,"session_root":rig.state.file_service.upload_session_root()?,"max_inflight":4});
    let read_source = json!({"id":9,"storage_type":"s3","endpoint":"https://objects.example.org",
        "bucket":"files","path_prefix":"chat","access_key_id":"fixture","secret_access_key":"fixture-secret"});
    if proxy {
        file_cfg["control"] = json!({"bind":control,"certificate":path("file"),"key":path("file.key"),"ca":path("ca"),"logic_fingerprints":[owner_pin],"read_sources":[read_source.clone()]});
    }
    if independent {
        fs::write(path("site.key"), site_key_b64())?;
        fs::set_permissions(path("site.key"), fs::Permissions::from_mode(0o600))?;
    }
    if private_pool {
        file_cfg["publication_lookup"] = json!(true);
        file_cfg["completion"] = json!({"source":16,"storage_root":rig.root,"base_urls":{"16":"https://one.invalid/files","17":"https://two.invalid/files"},"keys":{"1":path("site.key")}});
    }
    if private_pool {
        // Signing uses local credentials. Keep capability probes on a closed loopback port.
        file_cfg["control"]["read_sources"][0]["endpoint"] = json!("https://127.0.0.1:1");
        file_cfg["control"]["read_sources"][0]["direct_upload"] = json!("s3_multipart_v1");
        file_cfg["completion"]["direct_source"] = json!(9);
        file_cfg["completion"]["base_urls"]["9"] = json!("https://s3.invalid/files");
    }
    if direct {
        let cfg = &mut file_cfg["control"]["read_sources"][0];
        cfg["endpoint"] = json!(std::env::var("PRIVCHAT_S3_LIVE_ENDPOINT")?);
        cfg["access_key_id"] = json!(std::env::var("PRIVCHAT_S3_LIVE_ACCESS_KEY")?);
        cfg["secret_access_key"] = json!(std::env::var("PRIVCHAT_S3_LIVE_SECRET_KEY")?);
        cfg["bucket"] = json!(std::env::var("PRIVCHAT_S3_LIVE_BUCKET")?);
        file_cfg["completion"]["direct_ca"] = json!(std::env::var("PRIVCHAT_S3_LIVE_CA")?);
    }
    save("file.json", file_cfg.clone())?;
    let _file = Process(
        Command::new(binaries.join("privchat-file"))
            .env_clear()
            .env("PRIVCHAT_DIRECTORY_CLIENT", path("client.json"))
            .args([
                if proxy { "--proxy" } else { "--resume-only" },
                "--config-file",
            ])
            .arg(path("file.json"))
            .spawn()?,
    );
    let second_root = path("private-volume");
    let first_sessions = rig.state.file_service.upload_session_root()?;
    let mut second_sessions = first_sessions.clone();
    let mut completion = serde_json::Value::Null;
    if independent {
        second_sessions = second_root.join("tmp/uploads");
        fs::create_dir_all(&second_sessions)?;
        completion = json!({"source":17,"storage_root":second_root,"base_urls":{"16":"https://one.invalid/files","17":"https://two.invalid/files"},"keys":{"1":path("site.key")}});
    }
    if direct {
        completion["direct_source"] = json!(9);
        completion["direct_ca"] = file_cfg["completion"]["direct_ca"].clone();
        completion["base_urls"]["9"] = json!("https://s3.invalid/files");
    }
    let start_second = || -> Result<Process> {
        save(
            "client-b.json",
            json!({"cluster":cluster,"node":"file-2","seeds":[logic],"server_name":"localhost","certificate":path("file2"),"key":path("file2.key"),"ca":path("ca")}),
        )?;
        save(
            "file-b.json",
            json!({"bind":other,"publication_lookup":true,"session_root":second_sessions,"completion":completion,"max_inflight":4,
            "control":{"bind":control_b,"certificate":path("file2"),"key":path("file2.key"),"ca":path("ca"),"logic_fingerprints":[owner_pin],"read_sources":if direct {file_cfg["control"]["read_sources"].clone()} else {json!([])}}}),
        )?;
        Ok(Process(
            Command::new(binaries.join("privchat-file"))
                .env_clear()
                .env("PRIVCHAT_DIRECTORY_CLIENT", path("client-b.json"))
                .args(["--proxy", "--config-file"])
                .arg(path("file-b.json"))
                .spawn()?,
        ))
    };
    let second = if multi { Some(start_second()?) } else { None };
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(4))
        .build()?;
    let base = format!("http://{file}/api/app/files");
    let abort = |url: &str, token: &str| {
        client
            .post(format!("{url}/abort"))
            .header("X-Upload-Token", token)
            .send()
    };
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
    let start_logic = || -> Result<Process> {
        Ok(Process(
            Command::new(binaries.join("privchat-logic"))
                .env_clear()
                .env("DATABASE_URL", &db)
                .env(
                    "PRIVCHAT_PUBLICATION_DATABASE_URL",
                    privchat::require_test_database_url().unwrap(),
                )
                .env(
                    "PRIVCHAT_PUBLICATION_WRITE_DATABASE_URL",
                    privchat::require_test_database_url().unwrap(),
                )
                .args([
                    if multi {
                        "--publication"
                    } else {
                        "--directory-only"
                    },
                    "--config-file",
                ])
                .arg(path("logic.json"))
                .spawn()?,
        ))
    };
    let logic_process = start_logic()?;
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
    assert_eq!(ready, capabilities);
    if private_pool && !remote {
        use privchat_file::chunked_upload::{new_session_ids, s3_part_geometry, S3SessionSetup};
        use privchat_internal::directory_link::publish::Reservation;
        let ids = new_session_ids();
        let id = rig.state.file_service.reserve_file_id().await?;
        let size = body.len() as u64;
        let mut q = Reservation {
            upload: hex::decode(&ids.upload_id)?.try_into().unwrap(),
            source: 9,
            input: NewSession {
                uploader_id: uid, total_size: size, plaintext_sha256: sha256_hex(&plain),
                plaintext_size: plain.len() as u64,
                format_version: privchat_protocol::attachment_crypto::FORMAT_VERSION,
                encryption_key_id: 1,
                chunk_plain_size: privchat_protocol::attachment_crypto::DEFAULT_CHUNK_PLAIN_SIZE,
                file_type: "file".into(), business_type: "message".into(), filename: "s3.bin".into(),
                mime_type: "application/octet-stream".into(), reserved_file_id: id,
                transport: privchat_internal::file_open::S3.into(), s3: None,
            },
        };
        let (part_size, total_parts) = s3_part_geometry(size);
        let mut input = q.input.clone();
        input.s3 = Some(S3SessionSetup {
            part_size, total_parts, bucket: "files".into(), final_key: format!("chat/{}", q.path(None)?),
            provider_upload_id: "fixture".into(), storage_source_id: 9,
        });
        let (session, bearer, _) = ChunkedSession::create_for_owner(
            &rig.state.file_service.upload_session_root()?, ids, input, Some("file-1".into()))?;
        let identity = q.encode()?;
        q.input.transport = "proxy_offset_v1".into();
        sqlx::query("INSERT INTO privchat_file_publication_grants(file_id,cluster,node,identity,expires_at,callback_sha256)
            VALUES ($1,$2,'file-1',$3,now()+interval '1 hour',$4)")
            .bind(id as i64).bind(&cluster).bind(q.encode()?.as_ref()).bind(session.callback_digest()?.as_slice()).execute(pool.as_ref()).await?;
        let sign = || client.post(format!("{base}/part-url")).header("X-Upload-Token", &bearer)
            .json(&json!({"parts":[{"part_number":1,"content_length":size,"checksum_sha256_hex":sha256_hex(&body)}]})).send();
        assert_eq!(sign().await?.status(), 503);
        sqlx::query("UPDATE privchat_file_publication_grants SET identity=$2 WHERE file_id=$1")
            .bind(id as i64).bind(identity.as_ref()).execute(pool.as_ref()).await?;
        let signed = sign().await?.json::<serde_json::Value>().await?;
        assert_eq!(signed["code"], 0, "{signed}");
        assert!(signed["data"]["parts"][0]["url"].as_str().unwrap().contains("X-Amz-Signature"));
        session.begin_publication().await?;
        assert_eq!(sign().await?.status(), 409);
        assert_eq!(abort(&base, &bearer).await?.status(), 409);
        sqlx::query("DELETE FROM privchat_file_publication_grants WHERE file_id=$1")
            .bind(id as i64).execute(pool.as_ref()).await?;
        for route in ["complete", "abort"] {
            let r = client.post(format!("{base}/{route}")).header("X-Upload-Token", &bearer).send().await?;
            assert_eq!(r.status(), 503, "{}", r.text().await?);
        }
        assert_eq!(client.get(format!("{base}/status")).header("X-Upload-Token", &bearer).send().await?.status(), 503);
        assert!(session.dir().exists());
    }
    if !proxy {
        let manifest = rig.session_dir(&token).join("manifest.json");
        let mut legacy: serde_json::Value = serde_json::from_slice(&fs::read(&manifest)?)?;
        legacy
            .as_object_mut()
            .unwrap()
            .remove("publication_guard")
            .unwrap();
        fs::write(manifest, serde_json::to_vec(&legacy)?)?;
        assert_eq!(abort(&base, &token).await?.status(), 503);
        assert_eq!(status().await?.status(), 200);
    }
    if proxy {
        use privchat::rpc::file::request_chunked_upload_token::{
            issue_chunked_upload_token, ChunkedTokenServices,
        };
        use privchat_protocol::rpc::FileRequestChunkedUploadTokenRequest;
        let mut config = if multi {
            json!({"files":[
                {"node":"file-1","server_name":"localhost","upload_url":"https://one.invalid/api/app/files"},
                {"node":"file-2","server_name":"localhost","upload_url":"https://two.invalid/api/app/files"}
            ]})
        } else {
            json!({"file_node":"file-1","file_server_name":"localhost"})
        };
        config["directory"] = json!({"cluster":cluster,"node":"logic-1","seeds":[logic],"server_name":"localhost","certificate":path("owner"),"key":path("owner.key"),"ca":path("ca")});
        config["independent_completion"] = json!(independent);
        if independent {
            for id in [999, 0] {
                config["files"][0]["storage_source_id"] = json!(id);
                assert!(rig
                    .state
                    .file_service
                    .configure_proxy_owner(serde_json::from_value(config.clone())?)
                    .is_err());
            }
            for index in 0..2 {
                config["files"][index]["storage_source_id"] = json!(16 + index);
            }
        }
        let make = |sources, cfg| FileService::configured(sources, 16, Some(cfg),
            || panic!("remote issuer must not construct a file repository"));
        let remote_sources = if direct {
            config["direct_source"] = json!(9);
            config["remote_grants"] = json!(true);
            config["remote_read_sources"] = json!([9,16,17]);
            let mut src: FileStorageSourceConfig = serde_json::from_value(file_cfg["control"]["read_sources"][0].clone())?;
            src.access_key_id = None;
            src.secret_access_key = None;
            src.direct_upload = None;
            src.base_url = Some("https://s3.invalid/files".into());
            let mut sources = vec![src];
            for (id, base) in [(16,"https://one.invalid/files"), (17,"https://two.invalid/files")] {
                sources.push(serde_json::from_value(json!({"id":id,"storage_type":"file_node","base_url":base}))?);
            }
            // A regular file cannot be used as a directory, even by root.
            let blocked = path("no-msg-storage");
            fs::write(&blocked, b"sentinel")?;
            sources.push(serde_json::from_value(json!({"id":0,"storage_type":"local","storage_root":blocked.join("unused"),"base_url":"https://local.invalid/files"}))?);
            let mut with_key = sources.clone();
            with_key[0].secret_access_key = Some("must-not-load".into());
            assert!(make(with_key, serde_json::from_value(config.clone())?).is_err());
            for reads in [json!([9]), json!([9,16,17,17]), json!([9,16,17,999])] {
                let mut invalid = config.clone();
                invalid["remote_read_sources"] = reads;
                assert!(make(sources.clone(), serde_json::from_value(invalid)?).is_err());
            }
            Some(sources)
        } else if remote {
            config["remote_grants"] = json!(true);
            config["remote_read_sources"] = json!([16,17]);
            Some(serde_json::from_value(json!([
                {"id":16,"storage_type":"file_node","base_url":"https://one.invalid/files"},
                {"id":17,"storage_type":"file_node","base_url":"https://two.invalid/files"}
            ]))?)
        } else { None };
        let opener = serde_json::from_value(config)?;
        // Hold the directory row until the first attempt has failed. An
        // unregistered Logic must never create a manifest locally.
        let mut hold = directory.begin().await?;
        sqlx::query("SELECT epoch FROM privchat_service_directory WHERE cluster=$1 FOR UPDATE")
            .bind(&cluster)
            .fetch_one(&mut *hold)
            .await?;
        if let Some(sources) = remote_sources {
            rig.state.file_service = Arc::new(make(sources, opener)?);
        } else {
            rig.state.file_service.configure_proxy_owner(opener)?;
        }
        if remote {
            let files = &rig.state.file_service;
            files.init().await?;
            assert!(files.upload_session_root().is_err());
            assert!(matches!(files.reserve_file_id().await, Err(privchat::error::ServerError::Unsupported(_))));
            assert!(matches!(files.get_file_metadata(1).await, Err(privchat::error::ServerError::Unsupported(_))));
            if direct { assert_eq!(fs::read(path("no-msg-storage"))?, b"sentinel"); }
        }
        let config = privchat::config::ServerConfig {
            attachment_keys: privchat::config::AttachmentKeys(vec![(1, site_key_b64())]),
            ..Default::default()
        };
        let services = ChunkedTokenServices {
            attachment_key: None,
            file_service: &rig.state.file_service,
            upload_token_service: &rig.state.upload_token_service,
            file_api_base_url: (!direct).then_some("https://fixture.invalid/api/app"),
            config: &config,
        };
        let (source, sealed) = attachment(UNIT + 130, 0xb7);
        let issue = || {
            issue_chunked_upload_token(
                &services,
                uid,
                FileRequestChunkedUploadTokenRequest {
                    plaintext_size: source.len() as i64,
                    plaintext_sha256: sha256_hex(&source),
                    file_type: "file".into(),
                    business_type: "message".into(),
                    mime_type: "application/octet-stream".into(),
                    filename: None,
                    force_upload: true,
                    supported_upload_transports: Some(vec![if direct {"s3_multipart_v1"} else {"proxy_offset_v1"}.into()]),
                },
            )
        };
        // No local fallback while the new Logic client is still unregistered.
        assert_eq!(
            issue().await.expect_err("unregistered Logic").code_value(),
            3
        );
        hold.commit().await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !rig.state.file_service.proxy_owner_available() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?;
        if let Some(second) = second {
            let wait_count = |count| {
                let service = &rig.state.file_service;
                async move {
                    tokio::time::timeout(Duration::from_secs(45), async {
                        while service.eligible_proxy_owners() != count {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    })
                    .await
                }
            };
            wait_count(if mode == Mode::Mixed { 1 } else { 2 }).await?;
            let first = issue().await.unwrap();
            let next = issue().await.unwrap();
            if direct {
                let store_ca = reqwest::Certificate::from_pem(&fs::read(std::env::var("PRIVCHAT_S3_LIVE_CA")?)?)?;
                let storage = reqwest::Client::builder().no_proxy().add_root_certificate(store_ca).build()?;
                let right = format!("http://{other}/api/app/files");
                assert_ne!(first.upload_url, next.upload_url);
                let mut published = None;
                for response in [first, next] {
                    assert_eq!(response.transport.as_deref(), Some("s3_multipart_v1"));
                    let bearer = response.upload_token.unwrap();
                    let (url, wrong, root) = match response.upload_url.as_deref() {
                        Some("https://one.invalid/api/app/files") => (&base, &right, first_sessions.clone()),
                        Some("https://two.invalid/api/app/files") => (&right, &base, second_sessions.clone()),
                        _ => anyhow::bail!("unknown owner"),
                    };
                    assert_ne!(client.get(format!("{wrong}/status")).header("X-Upload-Token",&bearer).send().await?.status(),200);
                    if url == &base {
                        assert_eq!(abort(url,&bearer).await?.status(),200);
                        continue;
                    }
                    let session = ChunkedSession::open(&root,&bearer).unwrap();
                    let signed = client.post(format!("{url}/part-url")).header("X-Upload-Token",&bearer)
                        .json(&json!({"parts":[{"part_number":1,"content_length":sealed.len(),"checksum_sha256_hex":sha256_hex(&sealed)}]}))
                        .send().await?.json::<serde_json::Value>().await?;
                    assert_eq!(signed["code"],0,"{signed}");
                    let part = &signed["data"]["parts"][0];
                    let mut put = storage.put(part["url"].as_str().unwrap());
                    for (k,v) in part["required_headers"].as_object().unwrap() {
                        put = put.header(k,v.as_str().unwrap());
                    }
                    let uploaded = put.body(sealed.clone()).send().await?;
                    assert!(uploaded.status().is_success(),"{}",uploaded.text().await?);
                    let status = || client.get(format!("{url}/status")).header("X-Upload-Token",&bearer).send();
                    assert_eq!(status().await?.json::<serde_json::Value>().await?["data"]["received_bytes"],sealed.len());
                    let finish = || client.post(format!("{url}/complete")).header("X-Upload-Token",&bearer).send();
                    let result = finish().await?.json::<serde_json::Value>().await?;
                    assert_eq!(result["code"],0,"{result}");
                    let id = session.manifest().reserved_file_id;
                    assert_eq!(file_id_of(&result),id);
                    assert_eq!(result["data"]["storage_source_id"],9);
                    fs::remove_file(session.dir().join("completed.json"))?;
                    assert_eq!(status().await?.json::<serde_json::Value>().await?["data"]["completed"],true);
                    assert_eq!(file_id_of(&finish().await?.json::<serde_json::Value>().await?),id);
                    assert_eq!(abort(url,&bearer).await?.status(),409);
                    let auditor = privchat_logic::file_upload::FileUploadRepository::new(pool.clone());
                    let meta = auditor.get_by_file_id(id).await?.unwrap();
                    assert_eq!(session.manifest().final_key.as_deref(), Some(format!("chat/{}",meta.file_path()).as_str()));
                    // Verify the same path as file/get_url with no usable local pool or mount.
                    use privchat::rpc::file::get_url::authorized_download;
                    let files = &rig.state.file_service;
                    assert!(authorized_download(files, &config, uid + 1, id).await.is_err());
                    let authorized = authorized_download(files, &config, uid, id).await
                        .map_err(|_| anyhow::anyhow!("remote authorization or File signing failed"))?;
                    assert!(authorized.attachment_key.is_some());
                    assert!(authorized.file_url.contains("X-Amz-Signature="));
                    let body = storage.get(&authorized.file_url).send().await
                        .map_err(|_| anyhow::anyhow!("remote signed GET failed"))?;
                    assert!(body.status().is_success());
                    assert_eq!(sha256_hex(&body.bytes().await?), sha256_hex(&sealed));
                    // Ask the first File for a signed read over its private control link.
                    use privchat_internal::file_read;
                    let (epoch,generation):(uuid::Uuid,i64)=sqlx::query_as(
                        "SELECT d.epoch,s.generation FROM privchat_service_slots s JOIN privchat_service_directory d USING(cluster) WHERE s.cluster=$1 AND s.role=3 AND s.node='file-1'")
                        .bind(&cluster).fetch_one(&directory).await?;
                    let tcp = TcpClientConfig::new(&control.to_string())?
                        .ca_cert_pem(&ca.pem()).server_name("localhost")
                        .client_identity_pem(&fs::read_to_string(path("owner"))?, &fs::read_to_string(path("owner.key"))?);
                    let mut conn = TransportClientBuilder::new().protocol(tcp).build().await?;
                    conn.connect().await?;
                    let issued = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
                    let read = file_read::Read {
                        epoch, generation, node:"file-1".into(), issued, source:9,
                        scope:privchat_file::download::scope(&serde_json::from_value(file_cfg["control"]["read_sources"][0].clone())?),
                        key:meta.file_path().to_owned(),
                    };
                    let wire = conn.request_with_options(read.encode()?, RequestOptions::new().metadata(
                        privchat_internal::trace_header::encode(file_read::HEADER, uuid::Uuid::new_v4())?
                    ).timeout(Duration::from_secs(4))).await?;
                    let (signed,_) = file_read::parse_reply(&wire, issued as i64)?;
                    let downloaded = storage.get(&signed).send().await?;
                    assert!(downloaded.status().is_success(), "signed GET failed: {}", downloaded.status());
                    assert_eq!(sha256_hex(&downloaded.bytes().await?),sha256_hex(&sealed));
                    published = Some((session, signed));
                }

                // Exercise the actual startup sweep. Simulate a lost local receipt
                // and a grant purged after publication, plus two unfinished MPUs.
                let (published, signed) = published.unwrap();
                let mut pending = Vec::new();
                for _ in 0..4 {
                    let r = issue().await.unwrap();
                    let token = r.upload_token.unwrap();
                    if r.upload_url.as_deref() == Some("https://two.invalid/api/app/files") {
                        pending.push(ChunkedSession::open(&second_sessions, &token).unwrap());
                    } else {
                        assert_eq!(abort(&base, &token).await?.status(), 200);
                    }
                }
                assert_eq!(pending.len(), 2);
                drop(second);
                fs::remove_file(published.dir().join("completed.json"))?;
                for session in [&published, &pending[0], &pending[1]] {
                    let manifest = session.dir().join("manifest.json");
                    let mut m: serde_json::Value = serde_json::from_slice(&fs::read(&manifest)?)?;
                    m["expires_at"] = json!(1);
                    fs::write(manifest, serde_json::to_vec(&m)?)?;
                }
                sqlx::query("DELETE FROM privchat_file_publication_grants WHERE file_id=$1")
                    .bind(published.manifest().reserved_file_id as i64).execute(pool.as_ref()).await?;
                sqlx::query("UPDATE privchat_file_publication_grants SET expires_at=now()-interval '1 minute' WHERE file_id=$1")
                    .bind(pending[0].manifest().reserved_file_id as i64).execute(pool.as_ref()).await?;
                let _restarted = start_second()?;
                tokio::time::timeout(Duration::from_secs(55), async {
                    while published.dir().exists() || pending[0].dir().exists() {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }).await.context("owner failed to retire expired sessions")?;
                let source = serde_json::from_value(file_cfg["control"]["read_sources"][0].clone())?;
                let ca = reqwest::Certificate::from_pem(&fs::read(std::env::var("PRIVCHAT_S3_LIVE_CA")?)?)?;
                let wiring = privchat_file::multipart::S3DirectUploadWiring::with_ca(&source, Some(ca))?;
                for (i, session) in pending.iter().enumerate() {
                    let (_, _, reference) = privchat_file::s3_control::s3_reference_of(session.manifest())?;
                    let parts = wiring.backend.list_parts(&reference).await;
                    if i == 0 {
                        assert!(matches!(parts, Err(privchat_file::numbered_parts::NumberedPartError::NoSuchUpload)));
                    } else {
                        assert!(session.dir().is_dir() && parts.is_ok(), "live grant must block cleanup");
                        wiring.backend.abort(&reference).await.unwrap();
                    }
                }
                let bytes = storage.get(&signed).send().await?.error_for_status()?.bytes().await?;
                assert_eq!(sha256_hex(&bytes), sha256_hex(&sealed));
                assert_eq!(rig.rows_of(&pool,uid).await,1);
                cleanup(&pool,&[uid]).await;
                return Ok(());
            }
            assert_eq!(
                first.upload_url.as_deref(),
                Some(if mode == Mode::Mixed {
                    "https://two.invalid/api/app/files"
                } else {
                    "https://one.invalid/api/app/files"
                })
            );
            assert_eq!(
                next.upload_url.as_deref(),
                Some("https://two.invalid/api/app/files")
            );
            let a = first.upload_token.unwrap();
            let b = next.upload_token.unwrap();
            if remote {
                // Probe both issuance paths with the same pool-forbidden FileService.
                super::coordinator::whole_owner(
                    &services, &client, [file.port(), other.port()], (0, &a), uid,
                ).await?;
            }
            if independent {
                let session = ChunkedSession::open(&second_sessions, &b).unwrap();
                let id = session.manifest().reserved_file_id;
                assert!(
                    ChunkedSession::open(&first_sessions, &b)
                        .is_err()
                );
                let url = format!("http://{other}/api/app/files");
                let complete = || {
                    client
                        .post(format!("{url}/complete"))
                        .header("X-Upload-Token", &b)
                        .send()
                };
                let missing = complete().await?;
                assert_eq!(missing.status(), 409, "{}", missing.text().await?);
                let put = client
                    .put(format!("{url}/chunk?offset=0"))
                    .header("X-Upload-Token", &b)
                    .header("X-Chunk-SHA256", sha256_hex(&sealed))
                    .body(sealed.clone())
                    .send()
                    .await?;
                assert_eq!(put.status(), 200, "{}", put.text().await?);
                for node in ["file-1", "file-2"] {
                    sqlx::query(
                        "UPDATE privchat_file_publication_grants SET node=$1 WHERE file_id=$2",
                    )
                    .bind(node)
                    .bind(id as i64)
                    .execute(pool.as_ref())
                    .await?;
                    if node == "file-1" {
                        assert_eq!(complete().await?.status(), 503);
                    }
                }
                let result = complete().await?.json::<serde_json::Value>().await?;
                assert_eq!(result["code"], 0, "{result}");
                assert_eq!(file_id_of(&result), id);
                assert_eq!(result["data"]["file_size"], source.len());
                assert_eq!(result["data"]["storage_source_id"], 17);
                let auditor = privchat_logic::file_upload::FileUploadRepository::new(pool.clone());
                let meta = auditor.get_by_file_id(id).await?.unwrap();
                assert_eq!(
                    fs::read(second_root.join(meta.file_path().trim_start_matches('/')))?,
                    sealed
                );
                if private_pool {
                    let put = client
                        .put(format!("{base}/chunk?offset=0"))
                        .header("X-Upload-Token", &a)
                        .header("X-Chunk-SHA256", sha256_hex(&sealed))
                        .body(sealed.clone())
                        .send()
                        .await?;
                    assert_eq!(put.status(), 200);
                    let duplicate = client
                        .post(format!("{base}/complete"))
                        .header("X-Upload-Token", &a)
                        .send()
                        .await?
                        .json::<serde_json::Value>()
                        .await?;
                    assert_eq!(duplicate["code"], 0, "{duplicate}");
                    let duplicate_id = file_id_of(&duplicate);
                    assert_ne!(duplicate_id, id);
                    assert_eq!(duplicate["data"]["file_url"], result["data"]["file_url"]);
                    assert_eq!(duplicate["data"]["storage_source_id"], 17);
                    let stored = auditor.get_by_file_id(duplicate_id)
                        .await?
                        .unwrap();
                    assert_eq!(stored.storage_source_id(), 17);
                    assert_eq!(stored.file_path(), meta.file_path());
                    let redundant = meta
                        .file_path()
                        .replace(&format!("-{id}.bin"), &format!("-{duplicate_id}.bin"));
                    assert_ne!(redundant, meta.file_path());
                    assert!(!rig.root.join(redundant).exists());
                    assert_eq!(fs::read(second_root.join(meta.file_path()))?, sealed);
                    assert_eq!(rig.rows_of(&pool, uid).await, if remote { 3 } else { 2 });
                    if remote {
                        let last_id = || sqlx::query_scalar::<_, i64>(
                            "SELECT last_value FROM privchat_file_uploads_id_seq"
                        ).fetch_one(pool.as_ref());
                        let before = last_id().await?;
                        let hit = issue_chunked_upload_token(
                            &services, uid, FileRequestChunkedUploadTokenRequest {
                                plaintext_size: source.len() as i64,
                                plaintext_sha256: sha256_hex(&source),
                                file_type: "file".into(),
                                business_type: "message".into(),
                                mime_type: "application/octet-stream".into(),
                                filename: None,
                                force_upload: false,
                                supported_upload_transports: Some(vec!["proxy_offset_v1".into()]),
                            },
                        ).await?;
                        assert!(hit.already_exists && hit.claim_token.is_some());
                        assert!(hit.upload_token.is_none() && hit.upload_url.is_none());
                        assert_eq!(last_id().await?, before, "preflight allocated another file ID");
                    }
                    cleanup(&pool, &[uid]).await;
                    return Ok(());
                }
                // Lose the cached publication socket while keeping File and
                // its volume alive. A local marker cannot replace authority.
                drop(logic_process);
                assert_eq!(complete().await?.status(), 503);
                let _new_logic = start_logic()?;
                let recovered = tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        let response = complete().await?;
                        if response.status() == 200 {
                            return response.json::<serde_json::Value>().await;
                        }
                        assert_eq!(response.status(), 503);
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                })
                .await??;
                assert_eq!(recovered, result);
                let stored = rig.state.file_service.get_file_metadata(id).await?.unwrap();
                assert_eq!(stored.storage_source_id(), 17);
                let download = rig
                    .state
                    .file_service
                    .build_access_url(stored.file_path(), stored.storage_source_id());
                assert!(download.starts_with("https://two.invalid/files/"));
                assert_eq!(result["data"]["file_url"], download);
                drop(second);
                wait_count(0).await?;
                assert_eq!(
                    issue()
                        .await
                        .expect_err("legacy owner cannot complete")
                        .code_value(),
                    3
                );
                fs::remove_file(session.dir().join("completed.json"))?;
                let _restart = start_second()?;
                wait_count(1).await?;
                assert_eq!(complete().await?.json::<serde_json::Value>().await?, result);
                assert_eq!(abort(&url, &b).await?.status(), 409);
                fs::remove_file(session.dir().join("completed.json"))?;
                let progress = || {
                    client
                        .get(format!("{url}/status"))
                        .header("X-Upload-Token", &b)
                        .send()
                };
                let repaired = progress().await?.json::<serde_json::Value>().await?;
                assert_eq!(repaired["data"]["completed"], true, "{repaired}");
                assert_eq!(session.completed_file_id()?, Some(id));
                fs::remove_file(session.dir().join("completed.json"))?;
                sqlx::query(
                    "UPDATE privchat_file_publication_grants SET expires_at=now() WHERE file_id=$1",
                )
                .bind(id as i64)
                .execute(pool.as_ref())
                .await?;
                assert_eq!(progress().await?.status(), 503);
                assert_eq!(complete().await?.status(), 503);
                assert_eq!(session.completed_file_id()?, None);
                assert_eq!(rig.rows_of(&pool, uid).await, 1);
                cleanup(&pool, &[uid]).await;
                return Ok(());
            }
            let root = rig.state.file_service.upload_session_root()?;
            let b_session = ChunkedSession::open(&root, &b).unwrap();
            assert_eq!(b_session.manifest().file_node.as_deref(), Some("file-2"));
            let base_b = format!("http://{other}/api/app/files");
            assert_eq!(abort(&base, &b).await?.status(), 503);
            let held = b_session.try_lock()?.unwrap();
            let busy = abort(&base_b, &b).await?;
            assert_eq!(busy.status(), 409);
            assert_eq!(busy.json::<serde_json::Value>().await?["code"], 20612);
            drop(held);
            let wrong = format!(
                "{}.{}",
                b.split_once('.').unwrap().0,
                a.split_once('.').unwrap().1
            );
            assert_eq!(abort(&base_b, &wrong).await?.status(), 200);
            assert!(b_session.dir().exists());
            let put = |url: &str, offset: usize, part: &[u8]| {
                client
                    .put(format!("{url}/chunk?offset={offset}"))
                    .header("X-Upload-Token", &b)
                    .header("X-Chunk-SHA256", sha256_hex(part))
                    .body(part.to_vec())
                    .send()
            };
            assert_eq!(put(&base_b, 0, &sealed[..UNIT]).await?.status(), 200);
            assert_eq!(put(&base, UNIT, &sealed[UNIT..]).await?.status(), 503);
            assert_eq!(
                rig.chunk(&b, UNIT, &sealed[UNIT..]).await.0,
                StatusCode::SERVICE_UNAVAILABLE
            );
            assert_eq!(
                client
                    .get(format!("{base_b}/status"))
                    .header("X-Upload-Token", &a)
                    .send()
                    .await?
                    .status(),
                503
            );
            drop(second);
            wait_count(1).await?;
            for _ in 0..3 {
                let replacement = issue().await.unwrap();
                assert_eq!(
                    replacement.upload_url.as_deref(),
                    Some("https://one.invalid/api/app/files")
                );
                assert_eq!(
                    rig.abort(&replacement.upload_token.unwrap()).await.0,
                    StatusCode::OK
                );
            }
            assert_eq!(put(&base, UNIT, &sealed[UNIT..]).await?.status(), 503);
            assert_eq!(b_session.status()?.2, UNIT as u64);
            let _restart = start_second()?;
            wait_count(2).await?;
            assert_eq!(put(&base_b, UNIT, &sealed[UNIT..]).await?.status(), 200);
            let (code, result) = rig.complete(&b).await;
            assert_eq!(code, StatusCode::OK, "{result}");
            assert_eq!(rig.stored_bytes(file_id_of(&result)).await, sealed);
            assert_eq!(rig.rows_of(&pool, uid).await, 1);
            let completed = abort(&base_b, &b).await?;
            assert_eq!(completed.status(), 409);
            assert_eq!(completed.json::<serde_json::Value>().await?["code"], 20614);
            fs::remove_file(b_session.dir().join("completed.json"))?;
            // Only Logic can see the publication database. The File process
            // must confirm the committed identity without clearing the fence.
            let held = b_session.try_lock()?.unwrap();
            let busy = client
                .get(format!("{base_b}/status"))
                .header("X-Upload-Token", &b)
                .send()
                .await?;
            assert_eq!(busy.status(), 503);
            assert!(b_session.completed_file_id()?.is_none());
            drop(held);
            let progress = client
                .get(format!("{base_b}/status"))
                .header("X-Upload-Token", &b)
                .send()
                .await?;
            assert_eq!(progress.status(), 200);
            assert_eq!(
                progress.json::<serde_json::Value>().await?["data"]["completed"],
                true
            );
            assert_eq!(b_session.completed_file_id()?, Some(file_id_of(&result)));
            assert!(b_session.publication_started()?);
            let pending = abort(&base_b, &b).await?;
            assert_eq!(pending.status(), 409);
            assert_eq!(pending.json::<serde_json::Value>().await?["code"], 20614);
            assert_eq!(put(&base_b, 0, &sealed[..UNIT]).await?.status(), 409);
            let (code, recovered) = rig.complete(&b).await;
            assert_eq!(code, StatusCode::OK, "{recovered}");
            assert_eq!(file_id_of(&recovered), file_id_of(&result));
            assert_eq!(rig.stored_bytes(file_id_of(&result)).await, sealed);
            assert_eq!(rig.rows_of(&pool, uid).await, 1);
            for _ in 0..2 {
                let ack = abort(&base, &a).await?;
                assert_eq!(ack.status(), 200);
                assert_eq!(
                    ack.json::<serde_json::Value>().await?["data"]["aborted"],
                    true
                );
            }
            cleanup(&pool, &[uid]).await;
            return Ok(());
        }
        // Use a real control connection to distinguish directory registration
        // from authorization to open a session. File's own leaf is CA-valid
        // but absent from the control allowlist.
        use msgtrans::{RequestOptions, TcpClientConfig, TransportClientBuilder};
        use privchat_internal::file_open::{Open, HEADER};
        let (epoch,generation):(uuid::Uuid,i64)=sqlx::query_as("SELECT d.epoch,s.generation FROM privchat_service_slots s JOIN privchat_service_directory d USING(cluster) WHERE s.cluster=$1 AND s.role=3")
            .bind(&cluster).fetch_one(&directory).await?;
        let mut command = Open {
            node: "file-1".into(),
            epoch,
            generation,
            issued: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs(),
            ids: privchat_file::chunked_upload::new_session_ids(),
            input: NewSession {
                uploader_id: uid,
                plaintext_sha256: sha256_hex(&plain),
                plaintext_size: plain.len() as u64,
                total_size: body.len() as u64,
                format_version: 1,
                encryption_key_id: 1,
                chunk_plain_size: 1 << 20,
                file_type: "file".into(),
                business_type: "message".into(),
                filename: "retry.bin".into(),
                mime_type: "application/octet-stream".into(),
                reserved_file_id: rig.state.file_service.reserve_file_id().await?,
                transport: "proxy_offset_v1".into(),
                s3: None,
            },
        };
        let replay_token = format!("{}.{}", command.ids.upload_id, command.ids.secret);
        let dir = rig
            .state
            .file_service
            .upload_session_root()?
            .join("chunked")
            .join(&command.ids.upload_id);
        for leaf_name in ["file", "owner"] {
            let tcp = TcpClientConfig::new(&control.to_string())?
                .ca_cert_pem(&ca.pem())
                .server_name("localhost")
                .client_identity_pem(
                    &fs::read_to_string(path(leaf_name))?,
                    &fs::read_to_string(path(&format!("{leaf_name}.key")))?,
                );
            let mut conn = TransportClientBuilder::new().protocol(tcp).build().await?;
            conn.connect().await?;
            use privchat_internal::file_read;
            let source = serde_json::from_value(read_source.clone())?;
            let mut read = file_read::Read {
                epoch,
                generation,
                node: "file-1".into(),
                issued: command.issued,
                source: 9,
                scope: privchat_file::download::scope(&source),
                key: "chat/images/a.png".into(),
            };
            let sign = |cmd: &file_read::Read| {
                conn.request_with_options(
                    cmd.encode().unwrap(),
                    RequestOptions::new()
                        .metadata(
                            privchat_internal::trace_header::encode(
                                file_read::HEADER,
                                uuid::Uuid::new_v4(),
                            )
                            .unwrap(),
                        )
                        .timeout(Duration::from_secs(4)),
                )
            };
            let signed = sign(&read).await?;
            if leaf_name == "file" {
                assert_eq!(signed.as_ref(), &[0]);
            } else {
                let (url, _) = file_read::parse_reply(&signed, command.issued as i64)?;
                assert!(url.starts_with("https://objects.example.org/files/chat/images/a.png?"));
                read.generation += 1;
                assert_eq!(sign(&read).await?.as_ref(), &[0]);
                read.generation -= 1;
                read.scope[0] ^= 1;
                assert_eq!(sign(&read).await?.as_ref(), &[0]);
            }
            let send = |cmd: &Open| {
                conn.request_with_options(
                    cmd.encode().unwrap(),
                    RequestOptions::new()
                        .metadata(
                            privchat_internal::trace_header::encode(HEADER, uuid::Uuid::new_v4())
                                .unwrap(),
                        )
                        .timeout(Duration::from_secs(4)),
                )
            };
            if leaf_name == "file" {
                assert_eq!(send(&command).await?.as_ref(), &[0]);
                assert!(!dir.exists());
            } else {
                command.generation += 1;
                assert_eq!(send(&command).await?.as_ref(), &[0]);
                command.generation -= 1;
                assert!(!dir.exists());
                let first = send(&command).await?;
                assert_eq!(first.len(), 24);
                assert_eq!(send(&command).await?, first);
                assert_eq!(abort(&base, &replay_token).await?.status(), 200);
                assert_eq!(send(&command).await?.as_ref(), &[0]);
                assert!(!dir.exists());
            }
            conn.shutdown().await?;
        }
        let response = issue().await.expect("remote proxy issuance");
        let remote = response.upload_token.unwrap();
        let marker = rig
            .state
            .file_service
            .upload_session_root()?
            .join("open-claims")
            .join(remote.split_once('.').unwrap().0);
        assert_eq!(fs::metadata(marker)?.len(), 32);
        let ack = client
            .put(format!("{base}/chunk?offset=0"))
            .header("X-Upload-Token", &remote)
            .header("X-Chunk-SHA256", sha256_hex(&sealed))
            .body(sealed.clone())
            .send()
            .await?;
        assert_eq!(ack.status(), 200);
        let (code, result) = rig.complete(&remote).await;
        assert_eq!(code, StatusCode::OK, "{result}");
        assert_eq!(rig.stored_bytes(file_id_of(&result)).await, sealed);
        let again = issue()
            .await
            .expect("reuse control connection")
            .upload_token
            .unwrap();
        assert_ne!(again, remote);
        assert_eq!(rig.abort(&again).await.0, StatusCode::OK);
        cleanup(&pool, &[uid]).await;
    }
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
    wait_ready(capabilities).await?;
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
