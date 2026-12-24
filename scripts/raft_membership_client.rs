//! Compile as a temporary example alongside the real SDK accounts fixture.
#![allow(dead_code)]
mod account_manager;
mod types;
use account_manager::{MultiAccountManager, GROUP_SYNC_CHANNEL_TYPE};
use privchat_protocol::rpc::ServerDecision;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let m = MultiAccountManager::new().await?;
    m.verify_all_connected().await?;
    let (a, b, c) = (
        m.user_id("alice")?,
        m.user_id("bob")?,
        m.user_id("charlie")?,
    );
    use privchat_protocol::rpc::{
        channel::GetOrCreateDirectChannelResponse, routes::channel::DIRECT_GET_OR_CREATE,
    };
    let left = serde_json::json!({"target_user_id":c,"source":"regional_pair"});
    let right = serde_json::json!({"target_user_id":a,"source":"regional_pair"});
    let (one, two): (
        GetOrCreateDirectChannelResponse,
        GetOrCreateDirectChannelResponse,
    ) = tokio::try_join!(
        m.rpc_typed("alice", DIRECT_GET_OR_CREATE, &left),
        m.rpc_typed("charlie", DIRECT_GET_OR_CREATE, &right)
    )?;
    assert_eq!(one.channel_id, two.channel_id);
    assert_ne!(one.created, two.created);
    std::fs::write(
        "direct-pair",
        format!("{}|{}|{}", one.channel_id, a.min(c), a.max(c)),
    )?;
    // Exercise remote proposal forwarding. The fixture has two groups and
    // has not moved any partition. The harness checks placement separately.
    let mut selected = None;
    for i in 0..32 {
        let missing = 8000000000123456u64;
        let created = m
            .create_group(
                "alice",
                &format!("regional-membership-{i}"),
                vec![b, a, b, missing],
            )
            .await?;
        assert_eq!(created.member_count, 2);
        assert_eq!(created.failed_member_ids, vec![missing]);
        let group = created.group_id;
        let x = (group ^ (group >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        let x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        if (x ^ (x >> 31)) & 1 == 1 {
            selected = Some(group);
            break;
        }
    }
    let group = selected.expect("no group mapped to the independent shard");
    use privchat_protocol::rpc::{group::group::GroupUpdateResponse, routes::group::UPDATE};
    let patch =
        serde_json::json!({"group_id":group,"profile":{"description":"regional description"}});
    assert!(m
        .rpc_typed::<_, GroupUpdateResponse>("bob", UPDATE, &patch)
        .await
        .is_err());
    let edited: GroupUpdateResponse = m.rpc_typed("alice", UPDATE, &patch).await?;
    assert_eq!(edited.description.as_deref(), Some("regional description"));
    let retry: GroupUpdateResponse = m.rpc_typed("alice", UPDATE, &patch).await?;
    assert_eq!(edited.sync_version, retry.sync_version);
    let rename = serde_json::json!({"group_id":group,"profile":{"name":"regional renamed"}});
    let renamed: GroupUpdateResponse = m.rpc_typed("alice", UPDATE, &rename).await?;
    assert!(renamed.sync_version > edited.sync_version);
    assert_eq!(renamed.description, edited.description);
    assert!(m.group_member_add("alice", group, c).await?);
    let promotion = m.group_role_set("alice", group, a, c, "admin").await?;
    assert_eq!(
        (
            promotion.group_id,
            promotion.user_id,
            promotion.role.as_str()
        ),
        (group, c, "admin")
    );
    m.group_mute_all("charlie", group, c, true).await?;
    let denied = m
        .send_text(
            "bob",
            group,
            GROUP_SYNC_CHANNEL_TYPE,
            "forbidden-during-mute",
        )
        .await;
    assert!(denied.is_err() || matches!(denied.unwrap().decision, ServerDecision::Rejected { .. }));
    m.group_mute_all("alice", group, a, false).await?;
    assert!(m.group_member_mute("charlie", group, b, 120).await? > 0);
    let denied = m
        .send_text(
            "bob",
            group,
            GROUP_SYNC_CHANNEL_TYPE,
            "forbidden-personal-mute",
        )
        .await;
    assert!(denied.is_err() || matches!(denied.unwrap().decision, ServerDecision::Rejected { .. }));
    assert!(m.group_member_unmute("alice", group, b).await?);
    let resumed = m
        .send_text(
            "bob",
            group,
            GROUP_SYNC_CHANNEL_TYPE,
            "after-personal-unmute",
        )
        .await?;
    assert!(resumed.server_msg_id.is_some() && resumed.pts.is_some());
    let first = m
        .send_text(
            "charlie",
            group,
            GROUP_SYNC_CHANNEL_TYPE,
            "before-departure",
        )
        .await?;
    assert!(!matches!(first.decision, ServerDecision::Rejected { .. }));
    let partial = resumed.pts.unwrap();
    assert_eq!(
        m.mark_read("alice", group, partial).await?.last_read_pts,
        partial
    );
    assert_eq!(
        m.mark_read("alice", group, partial).await?.last_read_pts,
        partial
    );
    std::fs::write("partial-read", format!("{group}|{a}|{partial}"))?;
    let before = first.pts.expect("missing departure PTS") - 1;
    let page = m
        .get_difference("charlie", group, GROUP_SYNC_CHANNEL_TYPE, before, Some(1))
        .await?;
    assert_eq!(page.commits[0].content["content"], "before-departure");
    assert!(m.group_member_leave("charlie", group).await?);
    use privchat_protocol::rpc::sync::{
        BatchGetChannelPtsRequest, BatchGetChannelPtsResponse, ChannelIdentifier,
    };
    use privchat_protocol::rpc::sync::{GetChannelPtsRequest, GetChannelPtsResponse};
    let batch = BatchGetChannelPtsRequest {
        channels: vec![
            ChannelIdentifier {
                channel_id: group,
                channel_type: GROUP_SYNC_CHANNEL_TYPE,
            },
            ChannelIdentifier {
                channel_id: one.channel_id,
                channel_type: 0,
            },
            ChannelIdentifier {
                channel_id: 8000000000123456,
                channel_type: GROUP_SYNC_CHANNEL_TYPE,
            },
            ChannelIdentifier {
                channel_id: one.channel_id,
                channel_type: 0,
            },
        ],
    };
    let batch_route = privchat_protocol::rpc::routes::sync::BATCH_GET_CHANNEL_PTS;
    let filtered: BatchGetChannelPtsResponse = m.rpc_typed("charlie", batch_route, &batch).await?;
    assert_eq!(
        filtered
            .channel_pts_map
            .iter()
            .map(|ch| ch.channel_id)
            .collect::<Vec<_>>(),
        [one.channel_id, one.channel_id]
    );
    let head_error = m
        .rpc_typed::<_, GetChannelPtsResponse>(
            "charlie",
            privchat_protocol::rpc::routes::sync::GET_CHANNEL_PTS,
            &GetChannelPtsRequest {
                channel_id: group,
                channel_type: GROUP_SYNC_CHANNEL_TYPE,
            },
        )
        .await
        .unwrap_err();
    assert!(
        head_error.to_string().contains("10201") || head_error.to_string().contains("频道不存在"),
        "unexpected departure head error {head_error}"
    );
    let denied = m
        .get_difference("charlie", group, GROUP_SYNC_CHANNEL_TYPE, before, Some(1))
        .await
        .unwrap_err();
    assert!(
        denied.to_string().contains("10201") || denied.to_string().contains("频道不存在"),
        "unexpected departure error {denied}"
    );
    if let Ok(reply) = m
        .send_text(
            "charlie",
            group,
            GROUP_SYNC_CHANNEL_TYPE,
            "forbidden-after-departure",
        )
        .await
    {
        assert!(matches!(reply.decision, ServerDecision::Rejected { .. }));
    }
    use privchat_protocol::rpc::routes::{group_approval, group_qrcode};
    use serde_json::{json, Value};
    for limit in [0, 1, 1_000_000] {
        let invalid = json!({"max_members":limit,"announcement":"must roll back"});
        assert!(m
            .group_settings_update("alice", group, a, serde_json::from_value(invalid)?)
            .await
            .is_err());
    }
    let settings = json!({"join_need_approval":true, "max_members":37,
                          "announcement":"regional announcement","description":"settings description"});
    assert!(m
        .group_settings_update("bob", group, b, serde_json::from_value(settings.clone())?)
        .await
        .is_err());
    m.group_settings_update("alice", group, a, serde_json::from_value(settings)?)
        .await?;
    let before = m.group_settings_get("alice", group).await?.settings;
    assert_eq!(before.max_members, 37);
    assert_eq!(
        before.announcement.as_deref(),
        Some("regional announcement")
    );
    assert_eq!(before.description.as_deref(), Some("settings description"));
    assert!(before.join_need_approval);
    assert!(m.group_settings_get("charlie", group).await.is_err());
    let code = m.group_qrcode_get("alice", group).await?;
    let previous = json!({"qr_key":code.qr_key});
    let rotated: Value = m
        .rpc_typed(
            "alice",
            group_qrcode::REFRESH,
            &json!({"group_id":group,"operator_id":a}),
        )
        .await?;
    assert_eq!(rotated["old_qr_key"], previous["qr_key"]);
    assert_ne!(rotated["new_qr_key"], previous["qr_key"]);
    assert!(m
        .rpc_typed::<_, Value>("charlie", group_qrcode::JOIN, &previous)
        .await
        .is_err());
    let qr = json!({"qr_key":rotated["new_qr_key"],"message":"join request"});
    let (first, duplicate): (Value, Value) = tokio::try_join!(
        m.rpc_typed("charlie", group_qrcode::JOIN, &qr),
        m.rpc_typed("charlie", group_qrcode::JOIN, &qr)
    )?;
    assert_eq!(first["status"], "pending");
    assert_eq!(duplicate["status"], "pending");
    assert!(first["request_id"].is_string());
    assert_eq!(first["request_id"], duplicate["request_id"]);
    let reject = json!({"request_id":first["request_id"],"operator_id":a,"action":"reject","reject_reason":"retry"});
    let _: Value = m
        .rpc_typed("alice", group_approval::HANDLE, &reject)
        .await?;
    let next: Value = m.rpc_typed("charlie", group_qrcode::JOIN, &qr).await?;
    assert_eq!(next["status"], "pending");
    assert_ne!(first["request_id"], next["request_id"]);
    m.search_then_apply_friend("alice", "bob").await?;
    m.accept_friend_request("bob", a).await?;
    assert!(m.check_friend("alice", b).await?.is_friend);
    m.search_then_apply_friend("bob", "charlie").await?;
    std::fs::write("friend-pair", format!("{}|{}", a.min(b), a.max(b)))?;
    // Persist a pending application across a real coordinator failure.
    for key in ["alice", "bob", "charlie"] {
        m.sdk(key)?.disconnect().await?;
    }
    std::fs::write(
        "pending-application.tmp",
        next["request_id"].as_str().unwrap(),
    )?;
    std::fs::rename("pending-application.tmp", "pending-application")?;
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while !std::path::Path::new("pending-resume").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await?;
    for key in ["alice", "bob", "charlie"] {
        let sdk = m.sdk(key)?;
        let cfg = m.account_config(key)?;
        sdk.connect().await?;
        sdk.authenticate(cfg.user_id, cfg.token, cfg.device_id)
            .await?;
        sdk.run_bootstrap_sync().await?;
    }
    assert_eq!(
        m.group_qrcode_get("alice", group).await?.qr_key,
        qr["qr_key"]
    );
    assert!(m
        .rpc_typed::<_, Value>("charlie", group_qrcode::JOIN, &previous)
        .await
        .is_err());
    let after = m.group_settings_get("bob", group).await?.settings;
    assert_eq!(after.max_members, before.max_members);
    assert_eq!(after.announcement, before.announcement);
    assert_eq!(after.description, before.description);
    assert_eq!(after.join_policy, before.join_policy);
    let checked: GroupUpdateResponse = m.rpc_typed("alice", UPDATE, &rename).await?;
    assert_eq!(checked.name, "regional renamed");
    assert_eq!(checked.description, before.description);
    assert!(m.check_friend("bob", a).await?.is_friend);
    m.reject_friend_request("charlie", b).await?;
    m.search_then_apply_friend("charlie", "bob").await?;
    m.recall_friend_request("charlie", b).await?;
    m.remove_friend("alice", b).await?;
    assert!(!m.check_friend("bob", a).await?.is_friend);
    let existing: GetOrCreateDirectChannelResponse =
        m.rpc_typed("charlie", DIRECT_GET_OR_CREATE, &right).await?;
    assert_eq!(existing.channel_id, one.channel_id);
    assert!(!existing.created);
    let pending: Value = m
        .rpc_typed("alice", group_approval::LIST, &json!({"group_id":group}))
        .await?;
    assert_eq!(pending["total"], 1);
    assert_eq!(pending["requests"][0]["request_id"], next["request_id"]);
    let retry: Value = m.rpc_typed("charlie", group_qrcode::JOIN, &qr).await?;
    assert_eq!(retry["request_id"], next["request_id"]);
    let approve = json!({"request_id":next["request_id"],"operator_id":a,"action":"approve"});
    let _: Value = m
        .rpc_typed("alice", group_approval::HANDLE, &approve)
        .await?;
    use privchat_protocol::rpc::sync::{ClientSubmitRequest, ClientSubmitResponse};
    let head: GetChannelPtsResponse = m
        .rpc_typed(
            "charlie",
            privchat_protocol::rpc::routes::sync::GET_CHANNEL_PTS,
            &GetChannelPtsRequest {
                channel_id: group,
                channel_type: GROUP_SYNC_CHANNEL_TYPE,
            },
        )
        .await?;
    let request = ClientSubmitRequest {
        local_message_id: 77900123456789,
        channel_id: group,
        channel_type: GROUP_SYNC_CHANNEL_TYPE,
        last_pts: head.current_pts,
        command_type: "text".to_string(),
        payload: serde_json::json!({"content":"after-rejoin","metadata":null}),
        client_timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis() as i64,
        device_id: None,
    };
    let submit = privchat_protocol::rpc::routes::sync::SUBMIT;
    let marker = std::path::Path::new("drop-apply-receipt");
    if marker.exists() {
        let err = m
            .rpc_typed::<_, ClientSubmitResponse>("charlie", submit, &request)
            .await
            .unwrap_err();
        assert!(
            matches!(err.downcast_ref::<privchat_sdk::Error>(),Some(privchat_sdk::Error::Server{code,..}) if *code==privchat_protocol::ErrorCode::ServiceUnavailable as u32),
            "{err:?}"
        );
        assert!(!marker.exists());
    }
    let second: ClientSubmitResponse = m.rpc_typed("charlie", submit, &request).await?;
    let duplicate: ClientSubmitResponse = m.rpc_typed("charlie", submit, &request).await?;
    assert!(second.server_msg_id.is_some());
    let restored: BatchGetChannelPtsResponse = m.rpc_typed("charlie", batch_route, &batch).await?;
    assert_eq!(
        restored
            .channel_pts_map
            .iter()
            .map(|ch| ch.channel_id)
            .collect::<Vec<_>>(),
        [group, one.channel_id, one.channel_id]
    );
    assert_eq!(Some(restored.channel_pts_map[0].current_pts), second.pts);
    assert_eq!(
        (second.server_msg_id, second.pts),
        (duplicate.server_msg_id, duplicate.pts)
    );
    assert!(!matches!(second.decision, ServerDecision::Rejected { .. }));
    let page = m
        .get_difference(
            "charlie",
            group,
            GROUP_SYNC_CHANNEL_TYPE,
            second.pts.unwrap() - 1,
            Some(1),
        )
        .await?;
    assert_eq!(page.commits[0].content["content"], "after-rejoin");
    let full = second.pts.unwrap();
    assert_eq!(m.mark_read("alice", group, full).await?.last_read_pts, full);
    assert_eq!(
        m.mark_read("alice", group, partial).await?.last_read_pts,
        full
    );
    std::fs::write("full-read", full.to_string())?;
    // Leave one unresolved application when the admin dissolves the group.
    assert!(m.group_member_leave("bob", group).await?);
    let outstanding: Value = m.rpc_typed("bob", group_qrcode::JOIN, &qr).await?;
    assert_eq!(outstanding["status"], "pending");
    std::fs::write(
        "outstanding-application",
        outstanding["request_id"].as_str().unwrap(),
    )?;
    std::fs::write("fence-user", c.to_string())?;
    tokio::time::timeout(std::time::Duration::from_secs(40), async {
        while !std::path::Path::new("quorum-restored").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await?;
    // A rejected send is meaningless if the session was already unusable.
    // Give the SDK a bounded window to recover from the simulated partition.
    tokio::time::timeout(std::time::Duration::from_secs(25), async {
        for key in ["alice", "charlie"] {
            while m.group_settings_get(key, group).await.is_err() {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
    })
    .await?;
    std::fs::write("sessions-active", "")?;
    tokio::time::timeout(std::time::Duration::from_secs(40), async {
        while !std::path::Path::new("fence-ready").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await?;
    assert!(m
        .rpc_typed::<_, ClientSubmitResponse>("charlie", submit, &request)
        .await
        .is_err());
    let denied = m
        .send_text(
            "charlie",
            group,
            GROUP_SYNC_CHANNEL_TYPE,
            "forbidden-after-session-change",
        )
        .await;
    assert!(denied.is_err() || matches!(denied.unwrap().decision, ServerDecision::Rejected { .. }));
    m.group_settings_get("alice", group).await?;
    m.cleanup().await?;
    println!("verified membership {group} {c}");
    Ok(())
}
