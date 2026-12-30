//! The Python crash driver owns the processes and advances this test at
//! explicit recovery checkpoints. No bearer leaves the test process.
use super::*;
use anyhow::{ensure, Context, Result};
use privchat::rpc::file::request_chunked_upload_token::{
    issue_chunked_upload_token, ChunkedTokenServices,
};
use privchat::rpc::file::upload_callback::verify_published_callback;
use privchat_protocol::rpc::FileRequestChunkedUploadTokenRequest;
use std::{fs, time::Duration};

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
                let claimant = *uid + 100;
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
                ensure!(verify_published_callback(service, claimant, token, claimed.file_id)
                    .await.unwrap_err().code_value() == privchat::rpc::RpcError::validation("claim").code_value());
                use privchat::rpc::file::upload_callback::verify_non_chunked_callback;
                verify_non_chunked_callback(
                    service,
                    &rig.state.upload_token_service,
                    raw,
                    &claimed.file_id.to_string(),
                )
                .await
                .map_err(|_| anyhow::anyhow!("claim callback failed"))?;
                ensure!(verify_non_chunked_callback(
                    service,
                    &rig.state.upload_token_service,
                    raw,
                    &id.to_string()
                )
                .await
                .is_err());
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
        fs::write(format!("upload-done-{stage}"), [])?;
        uploads.truncate(2);
    }
    Ok(())
}
