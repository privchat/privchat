//! The Python crash driver owns the processes and advances this test at
//! explicit recovery checkpoints. No bearer leaves the test process.
use super::*;
use anyhow::{ensure, Context, Result};
use privchat::rpc::file::request_chunked_upload_token::{
    issue_chunked_upload_token, ChunkedTokenServices,
};
use privchat::rpc::file::get_url::authorized_download;
use privchat::rpc::file::upload_callback::verify_published_callback;
use privchat_protocol::rpc::FileRequestChunkedUploadTokenRequest;
use std::{fs, time::Duration};

// Never propagate raw storage errors, keys, or signed URLs into the report.
fn download_stage(error: privchat::rpc::RpcError) -> &'static str {
    use privchat::rpc::RpcError;
    match error.message() {
        "ATTACHMENT_AUTHORIZATION_UNAVAILABLE" => "authorization",
        "ATTACHMENT_KEY_UNAVAILABLE" => "key",
        _ if error.code_value() == RpcError::forbidden("").code_value() => "denied",
        _ if error.code_value() == RpcError::validation("").code_value() => "missing",
        reason if reason.starts_with("获取文件 URL 失败:") => "signing",
        _ => "unknown",
    }
}

#[tokio::test]
#[ignore = "requires the Phase 3 coordinator crash fixture"]
async fn publish_across_coordinator_loss() -> Result<()> {
    // The issuer cannot fall back to PostgreSQL. A separate audit pool
    // inspects the persisted identities and never enters the RPC context.
    let disabled = pool().await.context("missing database")?;
    disabled.close().await;
    let rig = rig(disabled).await;
    let pool = pool().await.context("missing audit database")?;
    let auditor = privchat_logic::file_upload::FileUploadRepository::new(pool.clone());
    let service = &rig.state.file_service;
    service.configure_proxy_owner(serde_json::from_slice(&fs::read("issuer.json")?)?)?;
    let ports: [u16; 2] = serde_json::from_slice(&fs::read("file-ports.json")?)?;
    let config = privchat::config::ServerConfig {
        attachment_keys: privchat::config::AttachmentKeys(vec![(1, site_key_b64())]),
        ..Default::default()
    };
    let services = ChunkedTokenServices {
        attachment_key: None,
        file_service: service,
        upload_token_service: &rig.state.upload_token_service,
        file_api_base_url: Some("https://fixture.invalid/api/app"),
        config: &config,
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        while service.eligible_proxy_owners() != 2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let tls_ports: [u16; 2] = serde_json::from_slice(&fs::read("tls-ports.json")?)?;
    let hosts = ["one.invalid", "two.invalid"];
    let mut edge = reqwest::Client::builder()
        .no_proxy()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .tls_built_in_root_certs(false)
        .add_root_certificate(reqwest::Certificate::from_pem(&fs::read("directory-ca.pem")?)?)
        .timeout(Duration::from_secs(5));
    for host in hosts {
        edge = edge.resolve(host, ([127, 0, 0, 1], 0).into());
    }
    let edge = edge.build()?;
    let mut downloads = std::collections::HashSet::new();
    let mut uploads = Vec::new();
    for stage in 0..3 {
        tokio::time::timeout(Duration::from_secs(120), async {
            while !std::path::Path::new(&format!("upload-go-{stage}")).exists() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await?;
        // Open two sessions before the kill and a fresh one after SIGKILL.
        while uploads.len() < if stage == 1 { 3 } else { 2 } {
            let index = uploads.len();
            let (plain, sealed) = attachment(UNIT * 3, 71 + index as u8);
            ensure!(!service.attachment_exists(&sha256_hex(&plain)).await?);
            let uid = 9971040 + index as u64;
            let issue = || {
                issue_chunked_upload_token(
                    &services,
                    uid,
                    FileRequestChunkedUploadTokenRequest {
                        plaintext_size: plain.len() as i64,
                        plaintext_sha256: sha256_hex(&plain),
                        file_type: "file".into(),
                        business_type: "message".into(),
                        mime_type: "application/octet-stream".into(),
                        filename: None,
                        force_upload: false,
                        supported_upload_transports: Some(vec!["proxy_offset_v1".into()]),
                    },
                )
            };
            if index == 0 {
                // The fixture rejects the first grant after File opened its manifest.
                // The caller must never receive the bearer in that failure window.
                ensure!(issue().await.err().map(|e| e.code_value()) == Some(3));
            }
            let issued = issue().await.map_err(|_| anyhow::anyhow!("issue failed"))?;
            let owner = match issued.upload_url.as_deref() {
                Some("https://one.invalid/api/app/files") => 0usize,
                Some("https://two.invalid/api/app/files") => 1,
                _ => anyhow::bail!("unknown upload endpoint"),
            };
            let token = issued.upload_token.context("missing token")?;
            let id: i64 = sqlx::query_scalar(
                "SELECT file_id FROM privchat_file_publication_grants
                 WHERE node=$1 AND cluster='fixture' AND substring(identity from 1 for 16)=$2",
            )
            .bind(format!("file-{}", owner + 1))
            .bind(hex::decode(token.split_once('.').context("bad token")?.0)?)
            .fetch_one(pool.as_ref())
            .await?;
            uploads.push((owner, token, sealed, id as u64, uid, sha256_hex(&plain)));
        }
        ensure!(uploads[0].0 != uploads[1].0, "both File owners required");
        for (index, (owner, token, sealed, id, uid, digest)) in uploads.iter().enumerate() {
            let url = |i: usize| format!("http://127.0.0.1:{}/api/app/files", ports[i]);
            let base = url(*owner);
            let (start, end) = if index == 2 {
                (0, sealed.len())
            } else {
                (stage * UNIT, (stage + 1) * UNIT)
            };
            let body = &sealed[start..end];
            let wrong = client
                .put(format!("{}/chunk?offset={start}", url(1 - owner)))
                .header("X-Upload-Token", token)
                .header("X-Chunk-SHA256", sha256_hex(body))
                .body(body.to_vec())
                .send()
                .await?;
            ensure!(wrong.status() == 410, "wrong volume accepted session");
            let status = || async {
                client
                    .get(format!("{base}/status"))
                    .header("X-Upload-Token", token)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<serde_json::Value>()
                    .await
            };
            ensure!(status().await?["data"]["received_bytes"] == start);
            for attempt in 0..2 {
                let response = client
                    .put(format!("{base}/chunk?offset={start}"))
                    .header("X-Upload-Token", token)
                    .header("X-Chunk-SHA256", sha256_hex(body))
                    .body(body.to_vec())
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<serde_json::Value>()
                    .await?;
                ensure!(
                    response["data"]["outcome"]
                        == if attempt == 0 {
                            "written"
                        } else {
                            "already_present"
                        }
                );
                ensure!(response["data"]["received_bytes"] == end);
            }
            let after = status().await?;
            ensure!(after["data"]["received_bytes"] == end);
            ensure!(
                after["data"]["missing"]
                    .as_array()
                    .context("missing ranges")?
                    .is_empty()
                    == (end == sealed.len())
            );
            ensure!(verify_published_callback(service, *uid, token, *id)
                .await.unwrap_err().code_value() == privchat::rpc::RpcError::validation("pending").code_value());
            if end == sealed.len() {
                for _ in 0..2 {
                    let result = client
                        .post(format!("{base}/complete"))
                        .header("X-Upload-Token", token)
                        .send()
                        .await?
                        .error_for_status()?
                        .json::<serde_json::Value>()
                        .await?;
                    ensure!(
                        file_id_of(&result) == *id
                            && result["data"]["storage_source_id"] == 16 + owner
                    );
                }
                for _ in 0..2 {
                    verify_published_callback(service, *uid, token, *id).await
                        .map_err(|_| anyhow::anyhow!("private upload callback failed"))?;
                }
                let bad = format!("{}{}", &token[..token.len()-1],
                    if token.ends_with('0') { '1' } else { '0' });
                for (user, bearer, file) in [
                    (*uid + 1, token.as_str(), *id),
                    (*uid, bad.as_str(), *id),
                    (*uid, token.as_str(), uploads[(index + 1) % uploads.len()].3),
                ] {
                    let rejected = verify_published_callback(service, user, bearer, file).await;
                    ensure!(rejected.unwrap_err().code_value() ==
                        privchat::rpc::RpcError::validation("mismatch").code_value());
                }
                let meta = auditor
                    .get_by_file_id(*id)
                    .await?
                    .context("missing publication")?;
                ensure!(
                    fs::read(
                        PathBuf::from(format!("volume-{}", owner + 1))
                            .join(meta.file_path().trim_start_matches('/'))
                    )? == *sealed
                );
                let rows: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM privchat_file_uploads u
                     JOIN privchat_attachment_objects o USING(object_id)
                     JOIN privchat_file_publication_grants g USING(file_id)
                     WHERE u.uploader_id=$1 AND u.file_id=$2 AND o.plaintext_sha256=$3 AND g.sealed IS NOT NULL"
                )
                    .bind(*uid as i64).bind(*id as i64).bind(digest).fetch_one(pool.as_ref()).await?;
                ensure!(rows == 1);
                ensure!(service.attachment_exists(digest).await?);
                let response = authorized_download(service, &config, *uid, *id)
                    .await.map_err(|e| anyhow::anyhow!("owner download failed stage={}", download_stage(e)))?;
                let origin = ["https://one.invalid/files/", "https://two.invalid/files/"][*owner];
                ensure!(response.file_url.starts_with(origin));
                let signed = reqwest::Url::parse(&response.file_url)?;
                let query = signed.query().context("unsigned private download")?;
                let object_url = response.file_url.split_once('?').context("missing signature")?.0;
                // Preserve the signed path, query, DNS name and TLS verification.
                // Only the listener ports differ from the public origin.
                let fetch = |i: usize| format!("https://{}:{}{}", hosts[i], tls_ports[i], signed.path());
                let local = format!("{}?{query}", fetch(*owner));
                let redact = reqwest::Error::without_url;
                let head = edge.head(&local).send().await.map_err(redact)?;
                ensure!(head.status() == 200 && head.headers()["content-length"] == sealed.len().to_string());
                ensure!(head.headers()["cache-control"] == "private, no-store");
                ensure!(head.bytes().await.map_err(redact)?.is_empty());
                let full = edge.get(&local).send().await.map_err(redact)?;
                ensure!(full.status() == 200 && full.bytes().await.map_err(redact)?.as_ref() == sealed.as_slice());
                let partial = edge.get(&local).header("range","bytes=2-17")
                    .send().await.map_err(redact)?;
                ensure!(partial.headers()["content-range"] == format!("bytes 2-17/{}",sealed.len()));
                ensure!(partial.status() == 206 && partial.bytes().await.map_err(redact)?.as_ref() == &sealed[2..18]);
                ensure!(edge.get(&local).header("range","bytes=-0").send().await.map_err(redact)?.status() == 416);
                ensure!(edge.get(fetch(*owner)).send().await.map_err(redact)?.status() == 400);
                ensure!(edge.get(format!("{}?{query}",fetch(1-*owner))).send().await.map_err(redact)?.status() == 403);
                let mut tampered = local.clone();
                let last = tampered.pop().context("missing signed URL")?;
                tampered.push(if last == '0' { '1' } else { '0' });
                ensure!(edge.get(tampered).send().await.map_err(redact)?.status() == 403);
                ensure!(downloads.insert(*id));
                ensure!(response.attachment_key.is_some());
                ensure!(response.plaintext_sha256.as_deref() == Some(digest.as_str()));
                // Temporarily reference the original from an existing SDK message.
                // Do not mutate its contents, PTS, delivery state or membership.
                if stage == 2 && index == 0 {
                    // A known local hit cannot mask the loss of the configured issuer.
                    let disconnected = super::rig(pool.clone()).await;
                    let files = &disconnected.state.file_service;
                    ensure!(files.attachment_exists(digest).await?);
                    let mut offline: privchat_internal::file_open::Config =
                        serde_json::from_slice(&fs::read("issuer.json")?)?;
                    let silent = std::net::TcpListener::bind("127.0.0.1:0")?;
                    offline.directory.seeds = vec![silent.local_addr()?];
                    files.configure_proxy_owner(offline)?;
                    ensure!(matches!(
                        files.attachment_exists(digest).await,
                        Err(privchat::ServerError::ServiceUnavailable(_))
                    ));

                    let (mid, member): (i64, i64) = sqlx::query_as(
                        "SELECT m.message_id,m.sender_id FROM privchat_messages m
                         JOIN privchat_channels c USING(channel_id)
                         JOIN privchat_commit_log l ON l.server_msg_id=m.message_id AND l.channel_id=m.channel_id
                         WHERE NOT m.deleted AND NOT m.revoked AND m.sender_id<>$1
                         AND ((c.channel_type=0 AND m.sender_id IN (c.direct_user1_id,c.direct_user2_id))
                           OR (c.channel_type=1 AND EXISTS(SELECT 1 FROM privchat_group_members g
                               WHERE g.user_id=m.sender_id AND g.group_id=m.channel_id AND g.left_at IS NULL)))
                         ORDER BY m.created_at DESC LIMIT 1"
                    ).bind(*uid as i64).fetch_one(pool.as_ref()).await?;
                    let config_ref = &config;
                    let denied = |user| async move {
                        matches!(authorized_download(service, config_ref, user, *id).await,
                            Err(e) if e.code_value() == privchat::rpc::RpcError::forbidden("denied").code_value())
                    };
                    ensure!(denied(member as u64).await);
                    let inserted = sqlx::query(
                        "INSERT INTO privchat_message_file_refs(message_id,message_created_at,file_id,role,ordinal)
                         SELECT message_id,created_at,$2,0,999 FROM privchat_messages WHERE message_id=$1"
                    ).bind(mid).bind(*id as i64).execute(pool.as_ref()).await?;
                    ensure!(inserted.rows_affected() == 1);
                    let shared = authorized_download(service, &config, member as u64, *id)
                        .await.map_err(|e| anyhow::anyhow!("shared download failed stage={}", download_stage(e)))?;
                    ensure!(shared.file_url.split_once('?').map(|(path, _)| path) == Some(object_url) && shared.attachment_key.is_some());
                    ensure!(denied(*uid).await);
                    let removed = sqlx::query(
                        "DELETE FROM privchat_message_file_refs WHERE message_id=$1 AND file_id=$2 AND role=0 AND ordinal=999"
                    ).bind(mid).bind(*id as i64).execute(pool.as_ref()).await?;
                    ensure!(removed.rows_affected() == 1 && denied(member as u64).await);
                }
                let claimant = *uid + 100;
                let denied = authorized_download(service, &config, claimant, *id).await;
                ensure!(matches!(denied, Err(e) if e.code_value() == privchat::rpc::RpcError::forbidden("denied").code_value()));
                let hit = issue_chunked_upload_token(
                    &services,
                    claimant,
                    FileRequestChunkedUploadTokenRequest {
                        plaintext_size: meta.object.plaintext_size as i64,
                        plaintext_sha256: digest.clone(),
                        file_type: "file".into(),
                        business_type: "message".into(),
                        mime_type: "application/octet-stream".into(),
                        filename: Some("claimant.bin".into()),
                        force_upload: false,
                        supported_upload_transports: Some(vec!["proxy_offset_v1".into()]),
                    },
                )
                .await
                .map_err(|_| anyhow::anyhow!("remote dedup lookup failed"))?;
                ensure!(
                    hit.already_exists && hit.claim_token.is_some() && hit.upload_token.is_none()
                );
                use privchat::service::file_claim_service::claim_existing_file;
                let raw = hit.claim_token.as_deref().context("missing claim token")?;
                let claim = || {
                    claim_existing_file(
                        service,
                        &rig.state.upload_token_service,
                        claimant,
                        raw,
                        digest,
                    )
                };
                ensure!(claim_existing_file(
                    service,
                    &rig.state.upload_token_service,
                    *uid,
                    raw,
                    digest
                )
                .await
                .is_err());
                ensure!(claim_existing_file(
                    service,
                    &rig.state.upload_token_service,
                    claimant,
                    raw,
                    "bad"
                )
                .await
                .is_err());
                let (a, b) = tokio::join!(claim(), claim());
                let claimed = a?;
                ensure!(claimed.file_id == b?.file_id && claimed.file_id != *id);
                ensure!(
                    claimed.uploader_id == claimant && claimed.original_filename == "claimant.bin"
                );
                ensure!(claimed.object.object_id == meta.object.object_id);
                let received = authorized_download(service, &config, claimant, claimed.file_id)
                    .await.map_err(|e| anyhow::anyhow!("claimant download failed stage={}", download_stage(e)))?;
                ensure!(received.file_url.split_once('?').map(|(path, _)| path) == Some(object_url) && received.attachment_key.is_some());
                ensure!(received.original_filename == claimed.original_filename);
                ensure!(authorized_download(service, &config, *uid, claimed.file_id).await.is_err());
                ensure!(verify_published_callback(service, claimant, token, claimed.file_id)
                    .await.unwrap_err().code_value() == privchat::rpc::RpcError::validation("claim").code_value());
                use privchat::rpc::file::upload_callback::verify_non_chunked_callback;
                verify_non_chunked_callback(
                    service,
                    &rig.state.upload_token_service,
                    claimant,
                    raw,
                    &claimed.file_id.to_string(),
                )
                .await
                .map_err(|_| anyhow::anyhow!("claim callback failed"))?;
                ensure!(verify_non_chunked_callback(
                    service,
                    &rig.state.upload_token_service,
                    claimant,
                    raw,
                    &id.to_string()
                )
                .await
                .is_err());
                ensure!(verify_non_chunked_callback(
                    service, &rig.state.upload_token_service, *uid, raw, &claimed.file_id.to_string()
                ).await.is_err());
                // A lost response must still be recoverable with a fresh token store.
                let empty = Arc::new(UploadTokenService::new());
                let replay = claim_existing_file(service, &empty, claimant, raw, digest).await?;
                ensure!(replay.file_id == claimed.file_id);
                ensure!(claim_existing_file(service, &empty, *uid, raw, digest)
                    .await
                    .is_err());
                let references: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM privchat_file_uploads WHERE uploader_id=$1 AND object_id=$2 AND claim_key_hash IS NOT NULL"
                ).bind(claimant as i64).bind(meta.object.object_id as i64).fetch_one(pool.as_ref()).await?;
                ensure!(references == 1);
            }
        }
        if stage == 2 {
            ensure!(downloads.len() == 3);
            whole_owner(&services, &client, ports, &uploads[0]).await?;
            fs::write("signed-downloads", downloads.len().to_string())?;
        }
        fs::write(format!("upload-done-{stage}"), [])?;
        uploads.truncate(2);
    }
    Ok(())
}

async fn whole_owner(
    services: &ChunkedTokenServices<'_>,
    client: &reqwest::Client,
    ports: [u16; 2],
    chunk: &(usize, String, Vec<u8>, u64, u64, String),
) -> Result<()> {
    use privchat::rpc::file::request_upload_token::issue_whole;
    let (plain, sealed) = attachment(UNIT * 2, 92);
    let uid = 9971050;
    let req = privchat_protocol::rpc::FileRequestUploadTokenRequest {
        user_id: 0,
        filename: Some("whole.bin".into()),
        plaintext_size: plain.len() as i64,
        mime_type: "application/octet-stream".into(),
        file_type: "file".into(),
        business_type: "message".into(),
        plaintext_sha256: Some(sha256_hex(&plain)),
    };
    let issued = issue_whole(services, uid, req)
        .await
        .map_err(|_| anyhow::anyhow!("whole issuance failed"))?;
    let owner = match issued.upload_url.as_str() {
        "https://one.invalid/api/app/files/upload" => 0,
        "https://two.invalid/api/app/files/upload" => 1,
        _ => anyhow::bail!("wrong whole URL"),
    };
    let post = |i: usize, token: &str, bytes: &[u8]| {
        let mut form =
            b"--pc\r\nContent-Disposition: form-data; name=\"file\"; filename=\"body.bin\"\r\n\r\n"
                .to_vec();
        form.extend_from_slice(bytes);
        form.extend_from_slice(b"\r\n--pc--\r\n");
        client
            .post(format!(
                "http://127.0.0.1:{}/api/app/files/upload",
                ports[i]
            ))
            .header("X-Upload-Token", token)
            .header("Content-Type", "multipart/form-data; boundary=pc")
            .body(form)
            .send()
    };
    let token = &issued.token;
    ensure!(post(1 - owner, token, &sealed).await?.status() == 410);
    ensure!(post(chunk.0, &chunk.1, &sealed).await?.status() == 400);
    ensure!(
        client
            .post(format!(
                "http://127.0.0.1:{}/api/app/files/complete",
                ports[owner]
            ))
            .header("X-Upload-Token", token)
            .send()
            .await?
            .status()
            == 400
    );
    ensure!(post(owner, token, &sealed[1..]).await?.status() == 400);
    let mut corrupt = sealed.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    ensure!(post(owner, token, &corrupt).await?.status() == 422);
    let response = post(owner, token, &sealed).await?;
    ensure!(
        response.status() == 200,
        "whole POST failed: {}",
        response.status()
    );
    let data: serde_json::Value = response.json().await?;
    let id = data["data"]["file_id"]
        .as_u64()
        .context("missing whole file ID")?;
    let replay: serde_json::Value = post(owner, token, &[]).await?.json().await?;
    ensure!(replay["data"]["file_id"].as_u64() == Some(id));
    verify_published_callback(services.file_service, uid, token, id)
        .await
        .map_err(|_| anyhow::anyhow!("whole callback failed"))?;
    Ok(())
}
