//! Loopback native sender for scripts/native_load.py. Never print auth data.
use anyhow::{ensure, Context, Result};
use msgtrans::{
    ClientEvent, RequestOptions, RespondOutcome, TcpClientConfig, TransportClientBuilder,
};
use privchat_protocol::{
    decode_message, encode_message,
    protocol::{
        AuthorizationRequest, AuthorizationResponse, DeviceType, MessageType, PushMessageResponse,
        SendMessageRequest, SendMessageResponse,
    },
    rpc::{
        auth::{AuthResponse, UserRegisterRequest},
        routes,
    },
    RpcRequest, RpcResponse,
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
    // Msg also initiates requests. Drain the bounded client event queue and
    // acknowledge transport delivery exactly as the SDK does. This sender does
    // not materialize a local timeline or claim a user read receipt.
    let mut events = client.events().await?;
    let ack = encode_message(&PushMessageResponse {
        succeed: true,
        message: None,
    })?;
    let inbound = tokio::spawn(async move {
        let mut pushes = 0_u64;
        while let Some(event) = events.next().await {
            match event {
                ClientEvent::Request(req)
                    if req.biz_type() == MessageType::PushMessageRequest as u8 =>
                {
                    let outcome = req
                        .respond(ack.clone())
                        .await
                        .context("push ACK transport failure")?;
                    ensure!(matches!(outcome, RespondOutcome::Written), "late push ACK");
                    pushes += 1;
                }
                ClientEvent::Disconnected { .. } => break,
                _ => {}
            }
        }
        Ok::<_, anyhow::Error>(pushes)
    });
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
    let raw = request(MessageType::AuthorizationRequest, encode_message(&auth)?)
        .await
        .map_err(|_| anyhow::anyhow!("auth transport failure"))?;
    let bound: AuthorizationResponse = decode_message(&raw)?;
    ensure!(
        bound.success && bound.user_id == Some(account.user_id),
        "auth failed {:?}",
        bound.error_code
    );
    let count: u32 = std::env::args().nth(3).unwrap_or_default().parse()?;
    ensure!((1..=10000).contains(&count), "invalid count");
    let rpc = RpcRequest {
        route: routes::group::CREATE.into(),
        body: serde_json::to_vec(&serde_json::json!({"name":"native-load"}))?,
    };
    let raw = request(MessageType::RpcRequest, encode_message(&rpc)?).await?;
    let reply: RpcResponse = decode_message(&raw)?;
    ensure!(reply.code == 0, "create group code {}", reply.code);
    let group: privchat_protocol::rpc::group::group::GroupCreateResponse =
        serde_json::from_slice(&reply.data.unwrap_or_default())?;
    ensure!(group.creator_id == account.user_id, "wrong creator");
    std::fs::write("ready", group.group_id.to_string())?;
    timeout(Duration::from_secs(45), async {
        while !Path::new("../go").exists() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await?;
    let mut rows = Vec::with_capacity(count as usize);
    for seq in 1..=count {
        let send = SendMessageRequest {
            from_uid: account.user_id,
            channel_id: group.group_id,
            local_message_id: 77000000 + u64::from(seq),
            client_seq: seq,
            message_type: privchat_protocol::ContentMessageType::Text.as_u32(),
            payload: br#"{"content":"native-load"}"#.to_vec(),
            ..Default::default()
        };
        let data = encode_message(&send)?;
        let start = Instant::now();
        let raw = request(MessageType::SendMessageRequest, data)
            .await
            .with_context(|| format!("native send at seq={seq}"))?;
        let elapsed = start.elapsed().as_micros();
        let reply: SendMessageResponse = decode_message(&raw)?;
        ensure!(
            reply.client_seq == seq
                && reply.reason_code == 0
                && reply.server_message_id > 0
                && reply.message_seq > 0,
            "send failed at {} code {}",
            seq,
            reply.reason_code
        );
        rows.push((reply.message_seq, reply.server_message_id, elapsed));
    }
    std::fs::write("acks.json", serde_json::to_vec(&rows)?)?;
    client.shutdown().await?;
    let pushes = timeout(Duration::from_secs(5), inbound)
        .await
        .context("event drain timeout")?
        .context("event drain stopped")??;
    eprintln!("native push ACKs={pushes}");
    Ok(())
}
