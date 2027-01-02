//! Loopback native ingress and regional preference acceptance client. Never print auth data.
use anyhow::{ensure, Result};
use msgtrans::{RequestOptions, TcpClientConfig, TransportClientBuilder};
use privchat_protocol::{
    decode_message, encode_message,
    protocol::{
        AuthorizationRequest, AuthorizationResponse, DeviceType, MessageType, PingRequest,
        PongResponse, SendMessageRequest, SendMessageResponse,
    },
    rpc::{
        auth::{AuthResponse, UserRegisterRequest},
        routes,
    },
    ErrorCode, RpcRequest, RpcResponse,
};
use std::{path::Path, time::Duration};
use tokio::time::{timeout, Instant};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let port: u16 = std::env::args().nth(1).unwrap_or_default().parse()?;
    let pin = std::env::args().nth(2).expect("missing fixture pin");
    let mut client = TransportClientBuilder::new()
        .protocol(TcpClientConfig::new(&format!("127.0.0.1:{port}"))?.spki_pins([pin]))
        .build()
        .await?;
    client.connect().await?;
    let _events = client.events().await?;
    let request = |kind: MessageType, data: Vec<u8>| {
        client.request_with_options(
            data.into(),
            RequestOptions::new()
                .biz_type(kind as u8)
                .timeout(Duration::from_secs(5)),
        )
    };
    let mut auth = AuthorizationRequest::new();
    auth.device_info.device_id = uuid::Uuid::new_v4().to_string();
    auth.device_info.device_type = DeviceType::MacOS;
    auth.device_info.app_id = "com.privchat.test".into();
    auth.device_info.device_name = "native fixture".into();
    auth.client_info.client_type = "desktop".into();
    auth.client_info.os = "macos".into();
    auth.client_info.version = "1.0.0".into();
    let register = UserRegisterRequest {
        username: format!("probe{}", rand::random::<u32>()),
        password: format!("Pc9!{}", uuid::Uuid::new_v4().simple()),
        device_id: auth.device_info.device_id.clone(),
        device_info: Some(auth.device_info.clone()),
        nickname: None,
        email: None,
        phone: None,
    };
    let rpc = RpcRequest {
        route: routes::account_user::REGISTER.into(),
        body: serde_json::to_vec(&register)?,
    };
    let raw = request(MessageType::RpcRequest, encode_message(&rpc)?)
        .await
        .map_err(|_| anyhow::anyhow!("rpc transport failure"))?;
    let reply: RpcResponse = decode_message(&raw)?;
    ensure!(reply.code == 0, "registration code {}", reply.code);
    let account: AuthResponse = serde_json::from_slice(&reply.data.unwrap_or_default())?;
    auth.auth_token = account.token;
    auth.properties
        .insert("user_id".into(), account.user_id.to_string());
    let mode = std::env::args().nth(3).unwrap_or_default();
    let push = mode == "--catalog-push";
    let privacy = mode == "--catalog-privacy";
    let full = mode == "--catalog-full";
    let rtc = matches!(
        mode.as_str(),
        "--catalog-rtc" | "--catalog-disabled" | "--catalog-invalid"
    );
    if full || rtc || push || privacy || mode == "--catalog" {
        use privchat_protocol::rpc::routing::{Offer, REQUEST_IDS};
        let offer = Offer::new(
            1,
            if full {
                REQUEST_IDS
            } else if push {
                &[73, 74, 75, 76, 94, 95, 111]
            } else if privacy {
                &[19, 20, 22, 23, 24, 25, 83, 84, 94, 95]
            } else if rtc {
                &[1, 94, 95]
            } else {
                &[94, 95]
            },
        )
        .map_err(|_| anyhow::anyhow!("catalog offer"))?;
        let send = |kind: MessageType, metadata: Vec<u8>, data: Vec<u8>| {
            client.request_packet_with_options(
                data.into(),
                RequestOptions::new()
                    .biz_type(kind as u8)
                    .metadata(metadata.into())
                    .timeout(Duration::from_secs(5)),
            )
        };
        let auth_device = auth.device_info.device_id.clone();
        let auth = send(
            MessageType::AuthorizationRequest,
            offer.metadata(),
            encode_message(&auth)?,
        )
        .await?;
        if !auth.metadata().is_empty() {
            ensure!(auth.biz_type() == MessageType::AuthorizationResponse as u8,
                "wrong route confirmation direction");
        }
        let bound: AuthorizationResponse = decode_message(auth.payload())?;
        ensure!(
            bound.success && bound.user_id == Some(account.user_id),
            "catalog auth failed"
        );
        let session = offer
            .confirm(1, auth.metadata())
            .map_err(|_| anyhow::anyhow!("invalid catalog confirmation"))?;
        let list = "sticker/package/list";
        let detail = "sticker/package/detail";
        let rpc = |route: &str| {
            encode_message(&RpcRequest {
                route: route.into(),
                body: br#"{"package_id":"animals"}"#.to_vec(),
            })
        };
        if full {
            ensure!(session.is_none(), "partial confirmation of full offer");
            let raw = request(MessageType::RpcRequest, rpc(list)?).await?;
            let reply: RpcResponse = decode_message(&raw)?;
            ensure!(reply.code == 0, "unconfirmed session lost compatibility");
            client.shutdown().await?;
            return Ok(());
        }
        let session = session.ok_or_else(|| anyhow::anyhow!("missing catalog confirmation"))?;
        if push {
            let route = "device/push/status";
            let metadata=session.request_metadata(1,route).map_err(|_|anyhow::anyhow!("missing push status route"))?;
            let payload=encode_message(&RpcRequest {route:route.into(),body:br#"{"user_id":1}"#.to_vec()})?;
            let reply=send(MessageType::RpcRequest,metadata.to_vec(),payload).await?;
            let result:RpcResponse=decode_message(reply.payload())?;
            ensure!(result.code==0 && reply.metadata().is_empty(),"push status denied {}", result.code);
            let data:serde_json::Value=serde_json::from_slice(&result.data.unwrap_or_default())?;
            ensure!(data==serde_json::json!({"devices":[],"user_push_enabled":false}),"unexpected new account push status");
            let route = "call/push/unregister";
            let meta = session.request_metadata(1,route).map_err(|_|anyhow::anyhow!("missing call unregister route"))?;
            let payload = encode_message(&RpcRequest {route:route.into(),body:b"{}".to_vec()})?;
            let reply = send(MessageType::RpcRequest,meta.to_vec(),payload).await?;
            let result:RpcResponse=decode_message(reply.payload())?;
            ensure!(result.code==0 && reply.metadata().is_empty(),"call unregister denied {}", result.code);
            let data:serde_json::Value=serde_json::from_slice(&result.data.unwrap_or_default())?;
            ensure!(data==serde_json::json!({"registered":false}),"wrong call unregister response");
            let update = "device/push/update";
            let write = session.request_metadata(1,update).map_err(|_|anyhow::anyhow!("missing push update route"))?;
            for (device,armed,expected) in [
                (uuid::Uuid::new_v4().to_string(),true,ErrorCode::InvalidParams.code() as i32),
                (auth_device.clone(),true,0),(auth_device.clone(),false,0)
            ] {
                let body=serde_json::json!({"device_id":device,"user_id":1,"apns_armed":armed,"vendor":"apns","push_token":"probe-only"});
                let payload=encode_message(&RpcRequest {route:update.into(),body:serde_json::to_vec(&body)?})?;
                let reply=send(MessageType::RpcRequest,write.to_vec(),payload).await?;
                let result:RpcResponse=decode_message(reply.payload())?;
                ensure!(result.code==expected && reply.metadata().is_empty(),"push update code {}",result.code);
                if expected==0 {
                    let data:serde_json::Value=serde_json::from_slice(&result.data.unwrap_or_default())?;
                    ensure!(data==serde_json::json!({"device_id":device,"apns_armed":armed,"user_push_enabled":armed}),"wrong push update response");
                }
            }
            let route = "device/push/preference/get";
            let metadata = session.request_metadata(1, route)
                .map_err(|_| anyhow::anyhow!("missing push preference route"))?;
            let payload = |route: &str| encode_message(&RpcRequest {
                route: route.into(),
                body: br#"{"user_id":0,"global_mute":true}"#.to_vec(),
            });
            let reply = send(MessageType::RpcRequest, metadata.to_vec(), payload(route)?).await?;
            ensure!(reply.metadata().is_empty(), "internal push metadata leaked");
            let result: RpcResponse = decode_message(reply.payload())?;
            ensure!(result.code == 0, "push preference read failed {}", result.code);
            let data: serde_json::Value = serde_json::from_slice(&result.data.unwrap_or_default())?;
            ensure!(data == serde_json::json!({"show_preview":true,"global_mute":false}),
                "wrong push preference defaults");
            let wrong = send(MessageType::RpcRequest, metadata.to_vec(), payload("device/push/preference/update")?).await?;
            let refused: RpcResponse = decode_message(wrong.payload())?;
            ensure!(refused.code == ErrorCode::ResourceNotFound.code() as i32 && refused.data.is_none(),
                "push update dispatched via read route");
            let update = "device/push/preference/update";
            let write = session.request_metadata(1, update)
                .map_err(|_| anyhow::anyhow!("missing direct preference update"))?;
            let patch = |body: &[u8]| encode_message(&RpcRequest {
                route: update.into(), body: body.to_vec(),
            });
            let invalid = send(MessageType::RpcRequest, write.to_vec(), patch(b"{}")?).await?;
            let error: RpcResponse = decode_message(invalid.payload())?;
            ensure!(error.code == ErrorCode::InvalidParams.code() as i32, "empty patch accepted");
            let (first, second) = tokio::try_join!(
                send(MessageType::RpcRequest, write.to_vec(), patch(br#"{"user_id":1,"global_mute":true}"#)?),
                send(MessageType::RpcRequest, write.to_vec(), patch(br#"{"show_preview":false}"#)?)
            )?;
            for reply in [first,second] {
                let result: RpcResponse = decode_message(reply.payload())?;
                ensure!(result.code==0 && reply.metadata().is_empty(), "direct preference update failed");
            }
            let reply = send(MessageType::RpcRequest, metadata.to_vec(), payload(route)?).await?;
            let result: RpcResponse = decode_message(reply.payload())?;
            let merged:serde_json::Value=serde_json::from_slice(&result.data.unwrap_or_default())?;
            ensure!(result.code==0 && merged==serde_json::json!({"global_mute":true,"show_preview":false}),
                "concurrent preference updates did not merge");
        }
        if privacy {
            for (route,wanted) in [
                ("contact/friend/pending",serde_json::json!({"requests":[],"total":0})),
                ("contact/blacklist/list",serde_json::json!({"users":[],"success":true})),
            ] {
                let metadata=session.request_metadata(1,route).map_err(|_|anyhow::anyhow!("missing contact list"))?;
                let payload=encode_message(&RpcRequest{route:route.into(),body:br#"{"user_id":1}"#.to_vec()})?;
                let reply=send(MessageType::RpcRequest,metadata.to_vec(),payload).await?;
                let response:RpcResponse=decode_message(reply.payload())?;
                ensure!(response.code==0 && reply.metadata().is_empty(),"contact list failed {}",response.code);
                let value:serde_json::Value=serde_json::from_slice(&response.data.unwrap_or_default())?;
                ensure!(value==wanted,"unexpected contact list");
            }
            let peer=std::env::args().nth(4).ok_or_else(||anyhow::anyhow!("contact peer missing"))?.parse::<u64>()?;
            let add="contact/blacklist/add";
            let remove="contact/blacklist/remove";
            for (method,path,target,expected) in [
                (add,remove,peer,ErrorCode::ResourceNotFound.code() as i32),
                (add,add,account.user_id,ErrorCode::InvalidParams.code() as i32),
                (add,add,peer,0),(add,add,peer,0),(remove,remove,peer,0),(remove,remove,peer,0)
            ] {
                let metadata=session.request_metadata(1,method).map_err(|_|anyhow::anyhow!("missing blacklist write"))?;
                let payload=encode_message(&RpcRequest{
                    route:path.into(),body:serde_json::to_vec(&serde_json::json!({"user_id":peer,"blocked_user_id":target}))?
                })?;
                let reply=send(MessageType::RpcRequest,metadata.to_vec(),payload).await?;
                let response:RpcResponse=decode_message(reply.payload())?;
                ensure!(response.code==expected && reply.metadata().is_empty(),"blacklist write {method} code {}",response.code);
                if expected==0 {ensure!(response.data.as_deref()==Some(b"true".as_slice()),"invalid blacklist reply");}
            }
            let friend = "contact/friend/check";
            let blacklist = "contact/blacklist/check";
            for (route, path, peer, expected) in [
                (friend, friend, i64::MAX, 0),
                (blacklist, blacklist, i64::MAX, 0),
                (friend, blacklist, i64::MAX, ErrorCode::ResourceNotFound.code() as i32),
                (blacklist, blacklist, 0, ErrorCode::InvalidParams.code() as i32),
            ] {
                let metadata = session.request_metadata(1, route)
                    .map_err(|_| anyhow::anyhow!("missing contact route"))?;
                let payload = encode_message(&RpcRequest {
                    route: path.into(),
                    body: serde_json::to_vec(&serde_json::json!({"user_id":1,"friend_id":peer,"target_user_id":peer}))?,
                })?;
                let reply = send(MessageType::RpcRequest, metadata.to_vec(), payload).await?;
                ensure!(reply.metadata().is_empty(), "internal contact metadata leaked");
                let response: RpcResponse = decode_message(reply.payload())?;
                ensure!(response.code == expected, "contact route {route} failed {}", response.code);
                if expected == 0 {
                    let value: serde_json::Value = serde_json::from_slice(&response.data.unwrap_or_default())?;
                    let wanted = if route == friend {
                        serde_json::json!({"user_id":account.user_id,"friend_id":peer,"is_friend":false})
                    } else {
                        serde_json::json!({"success":true,"blocked":false})
                    };
                    ensure!(value == wanted, "wrong contact response");
                }
            }
            let route = "account/privacy/get";
            let metadata = session.request_metadata(1, route)
                .map_err(|_| anyhow::anyhow!("missing privacy route"))?;
            let payload = |route: &str| encode_message(&RpcRequest {
                route: route.into(),
                body: br#"{"user_id":0}"#.to_vec(),
            });
            let reply = send(MessageType::RpcRequest, metadata.to_vec(), payload(route)?).await?;
            ensure!(reply.metadata().is_empty(), "internal privacy metadata leaked");
            let result: RpcResponse = decode_message(reply.payload())?;
            ensure!(result.code == 0, "privacy read failed {}", result.code);
            let data: serde_json::Value = serde_json::from_slice(&result.data.unwrap_or_default())?;
            ensure!(data["user_id"].as_u64() == Some(account.user_id)
                && data["allow_add_by_card"].is_boolean() && data["updated_at"].is_i64(),
                "privacy response was not bound to the authenticated user");
            let wrong = send(MessageType::RpcRequest, metadata.to_vec(), payload("account/privacy/update")?).await?;
            let refused: RpcResponse = decode_message(wrong.payload())?;
            ensure!(refused.code == ErrorCode::ResourceNotFound.code() as i32 && refused.data.is_none(),
                "privacy update dispatched via read route");
            let update = "account/privacy/update";
            let write = session.request_metadata(1, update)
                .map_err(|_| anyhow::anyhow!("missing privacy update route"))?;
            let patch = |body: &[u8]| encode_message(&RpcRequest {
                route: update.into(), body: body.to_vec(),
            });
            let invalid = send(MessageType::RpcRequest, write.to_vec(), patch(br#"{"allow_add_by_card":1}"#)?).await?;
            let error: RpcResponse = decode_message(invalid.payload())?;
            ensure!(error.code == ErrorCode::InvalidParams.code() as i32, "invalid privacy patch accepted");
            let (first,second)=tokio::try_join!(
                send(MessageType::RpcRequest, write.to_vec(), patch(br#"{"user_id":1,"allow_add_by_card":false}"#)?),
                send(MessageType::RpcRequest, write.to_vec(), patch(br#"{"allow_add_by_group":false}"#)?)
            )?;
            for reply in [first,second] {
                let result: RpcResponse = decode_message(reply.payload())?;
                let data:serde_json::Value=serde_json::from_slice(&result.data.unwrap_or_default())?;
                ensure!(result.code==0 && data["success"]==true && data["user_id"]==account.user_id,
                    "privacy update not bound to caller");
            }
            let reply=send(MessageType::RpcRequest,metadata.to_vec(),payload(route)?).await?;
            let result: RpcResponse = decode_message(reply.payload())?;
            let data:serde_json::Value=serde_json::from_slice(&result.data.unwrap_or_default())?;
            ensure!(result.code==0 && data["allow_add_by_card"]==false && data["allow_add_by_group"]==false,
                "privacy patch lost concurrent fields");
        }
        if rtc {
            let route = "call/capabilities";
            let metadata = session
                .request_metadata(1, route)
                .map_err(|_| anyhow::anyhow!("missing RTC route"))?;
            let reply = send(MessageType::RpcRequest, metadata.to_vec(), rpc(route)?).await?;
            ensure!(reply.metadata().is_empty(), "internal RTC metadata leaked");
            let result: RpcResponse = decode_message(reply.payload())?;
            if mode == "--catalog-invalid" {
                ensure!(
                    result.code == ErrorCode::ServiceUnavailable.code() as i32
                        && result.message == "RTC capabilities unavailable"
                        && result.data.is_none(),
                    "invalid RTC configuration accepted"
                );
            } else {
                ensure!(result.code == 0, "RTC read failed {}", result.code);
                let value: serde_json::Value =
                    serde_json::from_slice(&result.data.unwrap_or_default())?;
                let fields = [
                    "enabled",
                    "peer_enabled",
                    "livekit_enabled",
                    "audio_participant_limit",
                    "video_participant_limit",
                    "ringing_timeout_seconds",
                    "heartbeat_lease_seconds",
                ];
                let enabled = mode == "--catalog-rtc";
                ensure!(
                    value
                        .as_object()
                        .is_some_and(|o| o.len() == fields.len()
                            && fields.iter().all(|k| o.contains_key(*k)))
                        && value["enabled"] == enabled
                        && value["peer_enabled"] == enabled
                        && value["livekit_enabled"] == false
                        && fields[3..]
                            .iter()
                            .all(|k| value[*k].as_u64().is_some_and(|n| n > 0)),
                    "unexpected public capabilities"
                );
            }
            let wrong = send(MessageType::RpcRequest, metadata.to_vec(), rpc(list)?).await?;
            let refused: RpcResponse = decode_message(wrong.payload())?;
            ensure!(
                refused.code == ErrorCode::ResourceNotFound.code() as i32 && refused.data.is_none(),
                "RTC route mismatch"
            );
        }
        for (route, tag) in [(list, list), (detail, detail), (detail, list)] {
            let metadata = session
                .request_metadata(1, tag)
                .map_err(|_| anyhow::anyhow!("missing route"))?;
            let reply = send(MessageType::RpcRequest, metadata.to_vec(), rpc(route)?).await?;
            ensure!(reply.metadata().is_empty(), "internal metadata leaked");
            let result: RpcResponse = decode_message(reply.payload())?;
            if tag != route {
                ensure!(
                    result.code == ErrorCode::ResourceNotFound.code() as i32
                        && result.data.is_none(),
                    "mismatch dispatched"
                );
            } else {
                ensure!(result.code == 0, "catalog read failed {}", result.code);
                let value: serde_json::Value =
                    serde_json::from_slice(&result.data.unwrap_or_default())?;
                ensure!(
                    if route == list {
                        value["packages"].is_array()
                    } else {
                        value["package"]["package_id"] == "animals"
                    },
                    "wrong catalog data"
                );
            }
        }
        ensure!(
            send(MessageType::RpcRequest, vec![], rpc(list)?)
                .await
                .is_err(),
            "unmarked RPC accepted"
        );
        timeout(Duration::from_secs(2), async {
            while client.is_connected().await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        client.shutdown().await?;
        return Ok(());
    }
    let raw = request(MessageType::AuthorizationRequest, encode_message(&auth)?)
        .await
        .map_err(|_| anyhow::anyhow!("auth transport failure"))?;
    let bound: AuthorizationResponse = decode_message(&raw)?;
    ensure!(
        bound.success && bound.user_id == Some(account.user_id),
        "auth failed {:?}",
        bound.error_code
    );
    if let Some(peer) = std::env::args().nth(3) {
        let target_user_id: u64 = peer.parse()?;
        ensure!(
            target_user_id > 0 && account.user_id != target_user_id,
            "invalid peer"
        );
        let call = |route: &'static str, body: serde_json::Value| {
            let request = &request;
            async move {
                let rpc = RpcRequest {
                    route: route.into(),
                    body: serde_json::to_vec(&body)?,
                };
                let raw = request(MessageType::RpcRequest, encode_message(&rpc)?)
                    .await
                    .map_err(|_| anyhow::anyhow!("{route} transport failure"))?;
                let reply: RpcResponse = decode_message(&raw)?;
                ensure!(reply.code == 0, "{route} code {}", reply.code);
                Ok::<serde_json::Value, anyhow::Error>(serde_json::from_slice(
                    &reply.data.unwrap_or_default(),
                )?)
            }
        };
        let direct = call(
            routes::channel::DIRECT_GET_OR_CREATE,
            serde_json::json!({"target_user_id":target_user_id}),
        )
        .await?;
        let channel = direct["channel_id"]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("missing channel"))?;
        ensure!(
            channel > 0 && direct["created"] == true,
            "expected new direct"
        );
        if std::env::args().nth(4).as_deref() == Some("expect-restore-denied") {
            let rpc = RpcRequest {
                route: routes::channel::DIRECT_GET_OR_CREATE.into(),
                body: serde_json::to_vec(&serde_json::json!({"target_user_id":target_user_id}))?,
            };
            let raw = request(MessageType::RpcRequest, encode_message(&rpc)?).await?;
            let reply: RpcResponse = decode_message(&raw)?;
            ensure!(reply.code != 0, "unexpected success after restore denial");
            println!("denied {} {}", account.user_id, channel);
            return Ok(());
        }
        let reopened = call(
            routes::channel::DIRECT_GET_OR_CREATE,
            serde_json::json!({"target_user_id":target_user_id}),
        )
        .await?;
        ensure!(
            reopened["channel_id"] == channel && reopened["created"] == false,
            "Direct retry changed identity"
        );
        if std::env::args().nth(4).as_deref() == Some("expect-denied") {
            let rpc = RpcRequest {
                route: routes::channel::PIN.into(),
                body: serde_json::to_vec(&serde_json::json!({"channel_id":channel,"pinned":true}))?,
            };
            let raw = request(MessageType::RpcRequest, encode_message(&rpc)?).await?;
            let reply: RpcResponse = decode_message(&raw)?;
            ensure!(
                reply.code != 0,
                "unexpected preference write after revocation"
            );
            for entity in ["user", "friend"] {
                let rpc = RpcRequest {
                    route: routes::entity::SYNC_ENTITIES.into(),
                    body: serde_json::to_vec(&serde_json::json!({"entity_type":entity,"limit":200}))?,
                };
                let raw = request(MessageType::RpcRequest, encode_message(&rpc)?).await?;
                let reply: RpcResponse = decode_message(&raw)?;
                ensure!(
                    reply.code != 0,
                    "{entity} sync bypassed revoked friendship read"
                );
            }
            let rpc = RpcRequest {
                route: routes::account_user::DETAIL.into(),
                body: serde_json::to_vec(&serde_json::json!({
                    "target_user_id":account.user_id,"source":"self","source_id":""
                }))?,
            };
            let raw = request(MessageType::RpcRequest, encode_message(&rpc)?).await?;
            let reply: RpcResponse = decode_message(&raw)?;
            ensure!(reply.code != 0, "detail bypassed revoked friendship read");
            let rpc = RpcRequest {
                route: routes::account_search::QUERY.into(),
                body: serde_json::to_vec(&serde_json::json!({"query":register.username}))?,
            };
            let raw = request(MessageType::RpcRequest, encode_message(&rpc)?).await?;
            let reply: RpcResponse = decode_message(&raw)?;
            ensure!(reply.code != 0, "search bypassed revoked friendship read");
            let rpc = RpcRequest {
                route: routes::blacklist::CHECK.into(),
                body: serde_json::to_vec(&serde_json::json!({"user_id":account.user_id,"target_user_id":target_user_id}))?,
            };
            let raw = request(MessageType::RpcRequest, encode_message(&rpc)?).await?;
            let reply: RpcResponse = decode_message(&raw)?;
            ensure!(reply.code != 0 && reply.code != 10100, "policy bypassed revoked Logic read");
            for route in [routes::friend::PENDING, routes::blacklist::LIST] {
                let rpc = RpcRequest {
                    route: route.into(),
                    body: serde_json::to_vec(&serde_json::json!({"user_id":account.user_id}))?,
                };
                let raw = request(MessageType::RpcRequest, encode_message(&rpc)?).await?;
                let reply: RpcResponse = decode_message(&raw)?;
                ensure!(reply.code != 0 && reply.code != 10100, "{route} bypassed revoked Logic read");
            }
            let rpc = RpcRequest {
                route: routes::blacklist::ADD.into(),
                body: serde_json::to_vec(&serde_json::json!({"user_id":account.user_id,"blocked_user_id":target_user_id}))?,
            };
            let raw = request(MessageType::RpcRequest, encode_message(&rpc)?).await?;
            let reply: RpcResponse = decode_message(&raw)?;
            ensure!(reply.code != 0 && reply.code != 10100, "invalid block denial {} after revoking Logic write",reply.code);
            println!("denied {} {}", account.user_id, channel);
            return Ok(());
        }
        for (route, body) in [
            (
                routes::channel::PIN,
                serde_json::json!({"channel_id":channel,"pinned":true}),
            ),
            (
                routes::channel::MUTE,
                serde_json::json!({"channel_id":channel,"muted":true}),
            ),
            (
                routes::channel::HIDE,
                serde_json::json!({"channel_id":channel}),
            ),
        ] {
            for _ in 0..2 {
                ensure!(call(route, body.clone()).await? == true, "{route} refused");
            }
        }
        for _ in 0..2 {
            let restored = call(
                routes::channel::DIRECT_GET_OR_CREATE,
                serde_json::json!({"target_user_id":target_user_id}),
            )
            .await?;
            ensure!(
                restored["channel_id"] == channel && restored["created"] == false,
                "hidden Direct retry changed identity"
            );
        }
        ensure!(
            call(
                routes::channel::HIDE,
                serde_json::json!({"channel_id":channel})
            )
            .await?
                == true,
            "rehide refused"
        );
        let page = call(
            routes::entity::SYNC_ENTITIES,
            serde_json::json!({"entity_type":"channel","limit":200}),
        )
        .await?;
        let id = channel.to_string();
        let item = page["items"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["entity_id"] == id))
            .ok_or_else(|| anyhow::anyhow!("hidden channel missing from sync"))?;
        ensure!(
            item["payload"]["top"] == 1
                && item["payload"]["mute"] == 1
                && item["payload"]["peer_user_id"] == target_user_id,
            "stale channel sync projection"
        );
        let version = item["version"]
            .as_u64()
            .filter(|v| *v > 0)
            .ok_or_else(|| anyhow::anyhow!("invalid entity version"))?;
        let delta = call(
            routes::entity::SYNC_ENTITIES,
            serde_json::json!({"entity_type":"channel","since_version":version,"limit":200}),
        )
        .await?;
        ensure!(
            delta["items"]
                .as_array()
                .is_some_and(|rows| rows.iter().all(|r| r["entity_id"] != id)),
            "channel repeated at same sync version"
        );
        {
            let detail = call(
                routes::account_user::DETAIL,
                serde_json::json!({"target_user_id":account.user_id,"source":"self","source_id":""}),
            ).await?;
            ensure!(
                detail["user_id"] == account.user_id
                    && detail["sync_version"].as_i64().is_some_and(|v| v > 0)
                    && detail["username"].as_str().is_some_and(|s| !s.is_empty()),
                "invalid self detail"
            );
            for (term, expected) in [(register.username.clone(), register.username.as_str()),
                    (account.user_id.to_string(), "")] {
                let search = call(routes::account_search::QUERY, serde_json::json!({"query":term})).await?;
                ensure!(search["total"] == 1 && search["users"][0]["user_id"] == account.user_id
                    && search["users"][0]["username"] == expected, "invalid Logic search visibility");
            }
            let friends = call(
                routes::entity::SYNC_ENTITIES,
                serde_json::json!({"entity_type":"friend","limit":200}),
            )
            .await?;
            ensure!(friends["items"].is_array(), "invalid friendship page");
            let users = call(
                routes::entity::SYNC_ENTITIES,
                serde_json::json!({"entity_type":"user","limit":200}),
            )
            .await?;
            let peer = target_user_id.to_string();
            ensure!(
                users["items"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|r| r["entity_id"] == peer)),
                "profile sync omitted Direct peer"
            );
            let mut since = 0;
            let mut seen = std::collections::BTreeSet::new();
            for has_more in [true, false] {
                let page = call(
                    routes::entity::SYNC_ENTITIES,
                    serde_json::json!({
                        "entity_type": "user", "scope": format!("user:{peer}"),
                        "since_version": since, "limit": 1
                    }),
                )
                .await?;
                let row = &page["items"][0];
                let profile = &row["payload"];
                let id = profile["user_id"]
                    .as_u64()
                    .ok_or_else(|| anyhow::anyhow!("missing profile"))?;
                ensure!(
                    page["items"].as_array().is_some_and(|r| r.len() == 1)
                        && page["has_more"] == has_more
                        && seen.insert(id),
                    "invalid scoped user page"
                );
                ensure!(
                    if id == account.user_id {
                        profile["username"].is_string()
                    } else {
                        id == target_user_id && profile["username"].is_null()
                    },
                    "incorrect username visibility"
                );
                let next = page["next_version"]
                    .as_u64()
                    .ok_or_else(|| anyhow::anyhow!("missing profile cursor"))?;
                ensure!(
                    next > since && row["version"] == next,
                    "profile cursor did not advance"
                );
                since = next;
            }
        }
        let pending = call(routes::friend::PENDING, serde_json::json!({})).await?;
        ensure!(pending["requests"].as_array().is_some_and(|rows| pending["total"] == rows.len()),
            "invalid pending request list");
        for route in [routes::blacklist::ADD, routes::blacklist::REMOVE] {
            ensure!(
                call(route, serde_json::json!({"user_id":account.user_id,"blocked_user_id":target_user_id})).await? == true,
                "{route} refused"
            );
            let checked = call(
                routes::blacklist::CHECK,
                serde_json::json!({"user_id":account.user_id,"target_user_id":target_user_id}),
            ).await?;
            ensure!(checked["blocked"] == (route == routes::blacklist::ADD), "stale block policy");
            let list = call(routes::blacklist::LIST, serde_json::json!({"user_id":account.user_id})).await?;
            let rows = list["users"].as_array().ok_or_else(|| anyhow::anyhow!("missing block list"))?;
            ensure!(rows.iter().all(|row| row["user_id"] == account.user_id)
                && rows.iter().filter(|row| row["blocked_user_id"] == target_user_id).count()
                    == usize::from(route == routes::blacklist::ADD), "wrong blacklist scope or stale rows");
        }
        println!("preferences {} {}", account.user_id, channel);
        return Ok(());
    }
    std::fs::write("authenticated", "")?;
    timeout(Duration::from_secs(20), async {
        while !Path::new("channel").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    let channel_id = std::fs::read_to_string("channel")?.parse()?;
    let send = SendMessageRequest {
        from_uid: account.user_id,
        channel_id,
        local_message_id: 77123456,
        client_seq: 123456,
        payload: br#"{"content":"native-freeze"}"#.to_vec(),
        ..Default::default()
    };
    let start = Instant::now();
    let raw = request(MessageType::SendMessageRequest, encode_message(&send)?)
        .await
        .map_err(|_| anyhow::anyhow!("send transport failure"))?;
    let elapsed = start.elapsed().as_millis();
    let reply: SendMessageResponse = decode_message(&raw)?;
    ensure!(
        reply.client_seq == send.client_seq
            && reply.reason_code == ErrorCode::ServiceUnavailable.code()
            && reply.server_message_id == 0
            && reply.message_seq == 0,
        "unexpected native reply code {}",
        reply.reason_code
    );
    let raw = request(
        MessageType::PingRequest,
        encode_message(&PingRequest::new())?,
    )
    .await?;
    let _: PongResponse = decode_message(&raw)?;
    println!("native refusal and same-connection pong after {elapsed} ms");
    std::fs::write("elapsed", elapsed.to_string())?;
    client.shutdown().await?;
    Ok(())
}
