use anyhow::Result;
use privchat_internal::{
    directory_agent::{Settings, View},
    directory_link::{catalog, Answer, Call, Client, Request},
    Binding, Origin,
};
use privchat_protocol::{decode_message, encode_message, RpcRequest, RpcResponse};
use std::{fs, time::Duration};
use uuid::Uuid;

pub async fn exercise(
    pool: &sqlx::PgPool,
    cfg: Settings,
    view: &View,
    user: i64,
    device: Uuid,
) -> Result<()> {
    let connect = || async {
        Client::connect(
            cfg.seeds[0],
            &cfg.server_name,
            &fs::read_to_string(&cfg.ca)?,
            &fs::read_to_string(&cfg.certificate)?,
            &fs::read_to_string(&cfg.key)?,
        )
        .await
    };
    let gate = connect().await?;
    let other = connect().await?;
    let token = view.projection_grant()?;
    let peer = "127.0.0.1:1234".parse()?;
    let binding = Binding {
        user: user as u64,
        generation: 32,
        device: device.to_string(),
        epoch: 1,
    };
    let mut req = catalog::Request {
        writer: None,
        token,
        method: 94,
        trace: Uuid::new_v4(),
        budget: Duration::from_secs(2),
        origin: Origin {
            gate: cfg.node.clone(),
            generation: 4,
            session: 8,
            client: peer,
            peer,
            source: 1,
            transport: 1,
            binding: Some(binding.clone()),
        },
    };
    let frame = || {
        encode_message(&RpcRequest {
            route: "sticker/package/list".into(),
            body: vec![],
        })
        .unwrap()
        .into()
    };
    let link = view.connect_catalog(&cfg).await?;
    assert_eq!(link.publication().ids(), &[94, 95]);
    let current = std::sync::atomic::AtomicBool::new(true);
    let accepted = link
        .forward(94, &req.origin, req.trace, req.budget, frame(), || true)
        .await?;
    let result: RpcResponse = decode_message(&accepted)?;
    assert_eq!(result.code, 0);
    assert!(link
        .forward(94, &req.origin, req.trace, req.budget, frame(), || current
            .swap(false, std::sync::atomic::Ordering::SeqCst))
        .await
        .is_err());
    assert!(!current.load(std::sync::atomic::Ordering::SeqCst));
    link.shutdown().await?;
    let hello = |t| Request::new(Call::LogicRoutes(t));
    assert!(
        matches!(gate.call(&Request::new(Call::Identity),req.trace).await?,
        Answer::Identity{cluster,node,role:privchat_internal::directory::Role::Gate,version,..}
        if cluster==cfg.cluster && node==cfg.node && version.epoch==token.epoch)
    );
    let Answer::LogicRoutes(routes) = gate.call(&hello(token), req.trace).await? else {
        anyhow::bail!("no catalog")
    };
    assert_eq!(routes.ids(), &[94, 95]);
    assert!(other.catalog_rpc(&req, frame()).await.is_err());
    let response: RpcResponse = decode_message(&gate.catalog_rpc(&req, frame()).await?)?;
    assert_eq!(response.code, 0);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response.data.unwrap())?["packages"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    req.method = 95;
    let response: RpcResponse = decode_message(&gate.catalog_rpc(&req, frame()).await?)?;
    assert_ne!(response.code, 0);
    req.method = 94;
    req.origin.gate = "foreign".into();
    assert!(gate.catalog_rpc(&req, frame()).await.is_err());
    req.origin.gate = cfg.node.clone();
    req.origin.binding = None;
    assert!(gate.catalog_rpc(&req, frame()).await.is_err());
    req.origin.binding = Some(binding);
    sqlx::query("UPDATE privchat_devices SET session_version=2 WHERE device_id=$1")
        .bind(device)
        .execute(pool)
        .await?;
    assert!(gate.catalog_rpc(&req, frame()).await.is_err());
    sqlx::query("UPDATE privchat_devices SET session_version=1 WHERE device_id=$1")
        .bind(device)
        .execute(pool)
        .await?;
    assert!(gate.catalog_rpc(&req, frame()).await.is_ok());
    let mut stale = token;
    stale.lease = Uuid::new_v4();
    assert!(matches!(
        gate.call(&hello(stale), req.trace).await?,
        Answer::Denied
    ));
    assert!(gate.catalog_rpc(&req, frame()).await.is_err());
    gate.shutdown().await?;
    other.shutdown().await?;
    Ok(())
}

pub async fn preferences(
    pool: &sqlx::PgPool,
    cfg: Settings,
    view: &View,
    writer: &View,
    guard: &privchat_logic::single_instance_guard::SingleInstanceGuard,
) -> Result<()> {
    let link = view.connect_catalog(&cfg).await?;
    assert_eq!(
        link.publication().ids(),
        &[19, 20, 22, 23, 24, 25, 73, 74, 75, 76, 83, 84, 94, 95, 110, 111]
    );
    let user = 77835621i64;
    let device = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO privchat_users(user_id,username,qr_key,privacy_settings)
        VALUES ($1,'private_probe','private_probe',$2)",
    )
    .bind(user)
    .bind(serde_json::json!({"allow_add_by_card":false,"future":42}))
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO privchat_devices(device_id,user_id,device_type,session_version) VALUES($1,$2,'ios',3)")
        .bind(device).bind(user).execute(pool).await?;
    let peer = "127.0.0.1:1234".parse()?;
    let mut origin = Origin {
        gate: cfg.node.clone(),
        generation: 4,
        session: 8,
        client: peer,
        peer,
        source: 1,
        transport: 1,
        binding: Some(Binding {
            user: user as u64,
            generation: 5,
            device: device.to_string(),
            epoch: 3,
        }),
    };
    let frame = |route: &str| {
        encode_message(&RpcRequest {
            route: route.into(),
            body: br#"{"user_id":1}"#.to_vec(),
        })
        .unwrap()
        .into()
    };
    let push = "device/push/preference/get";
    let read = "account/privacy/get";
    let budget = Duration::from_secs(2);
    let status = |id: Option<String>| {
        encode_message(&RpcRequest {
            route: "device/push/status".into(),
            body: serde_json::to_vec(&serde_json::json!({"user_id":1,"device_id":id})).unwrap(),
        })
        .unwrap()
        .into()
    };
    let inactive = Uuid::new_v4().to_string();
    let foreign = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO privchat_user_devices(user_id,device_id,platform,vendor,apns_armed,connected,push_token)
        VALUES($1,$2,'ios','apns',true,true,'secret1'),($1,$3,'ohos','huawei',false,false,'secret2'),($4,$5,'ios','apns',true,false,'secret3')")
        .bind(user).bind(device.to_string()).bind(&inactive).bind(user+1).bind(&foreign).execute(pool).await?;
    for (target, expected) in [
        (None, 0),
        (Some(inactive.clone()), 0),
        (
            Some(foreign),
            privchat_protocol::ErrorCode::ResourceNotFound.code() as i32,
        ),
        (
            Some("bad".to_string()),
            privchat_protocol::ErrorCode::InvalidParams.code() as i32,
        ),
    ] {
        let raw = link
            .forward(
                74,
                &origin,
                Uuid::new_v4(),
                budget,
                status(target.clone()),
                || true,
            )
            .await?;
        let response: RpcResponse = decode_message(&raw)?;
        assert_eq!(response.code, expected);
        if expected == 0 {
            let v: serde_json::Value = serde_json::from_slice(&response.data.unwrap())?;
            let wanted = if target.is_some() {
                serde_json::json!({"device_id":inactive,"platform":"ohos","vendor":"hms","apns_armed":false,"connected":false})
            } else {
                serde_json::json!({"device_id":device,"platform":"ios","vendor":"apns","apns_armed":true,"connected":true})
            };
            assert_eq!(
                v,
                serde_json::json!({"devices":[wanted],"user_push_enabled":false})
            );
        }
    }
    sqlx::query("UPDATE privchat_user_devices SET apns_armed=true WHERE user_id=$1")
        .bind(user)
        .execute(pool)
        .await?;
    let raw = link
        .forward(74, &origin, Uuid::new_v4(), budget, status(None), || true)
        .await?;
    let reply: RpcResponse = decode_message(&raw)?;
    let enabled: serde_json::Value = serde_json::from_slice(&reply.data.unwrap())?;
    assert_eq!(enabled["user_push_enabled"], true);
    assert_eq!(enabled["devices"].as_array().unwrap().len(), 2);
    sqlx::query("DELETE FROM privchat_user_devices WHERE user_id IN ($1,$2)")
        .bind(user)
        .bind(user + 1)
        .execute(pool)
        .await?;
    let other = user + 1;
    let contact = |id| {
        encode_message(&RpcRequest {
            route: if id == 19 {
                "contact/friend/pending"
            } else if id == 24 {
                "contact/blacklist/list"
            } else if id == 20 {
                "contact/friend/check"
            } else {
                "contact/blacklist/check"
            }
            .into(),
            body: serde_json::to_vec(
                &serde_json::json!({"user_id":1,"friend_id":other,"target_user_id":other}),
            )
            .unwrap(),
        })
        .unwrap()
        .into()
    };
    sqlx::query(
        "INSERT INTO privchat_users(user_id,username,qr_key) VALUES ($1,'peer_probe','peer_probe')",
    )
    .bind(other)
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO privchat_friendships(user_id,friend_id,status) VALUES ($1,$2,1)")
        .bind(other)
        .bind(user)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO privchat_blacklist(user_id,blocked_user_id) VALUES ($1,$2)")
        .bind(other)
        .bind(user)
        .execute(pool)
        .await?;
    for (id, expected) in [
        (
            20,
            serde_json::json!({"user_id":user,"friend_id":other,"is_friend":true}),
        ),
        (25, serde_json::json!({"success":true,"blocked":false})),
        (25, serde_json::json!({"success":true,"blocked":true})),
        (
            20,
            serde_json::json!({"user_id":user,"friend_id":other,"is_friend":false}),
        ),
    ] {
        if expected["blocked"] == true {
            sqlx::query("INSERT INTO privchat_blacklist(user_id,blocked_user_id) VALUES ($1,$2)")
                .bind(user)
                .bind(other)
                .execute(pool)
                .await?;
            sqlx::query(
                "UPDATE privchat_friendships SET status=2 WHERE user_id=$1 AND friend_id=$2",
            )
            .bind(other)
            .bind(user)
            .execute(pool)
            .await?;
        }
        let raw = link
            .forward(id, &origin, Uuid::new_v4(), budget, contact(id), || true)
            .await?;
        let reply: RpcResponse = decode_message(&raw)?;
        assert_eq!(reply.code, 0);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&reply.data.unwrap())?,
            expected
        );
    }
    let second = other + 1;
    sqlx::query("INSERT INTO privchat_users(user_id,username,qr_key,sync_version) VALUES ($1,'second_probe','second_probe',1)")
        .bind(second).execute(pool).await?;
    sqlx::query("UPDATE privchat_friendships SET status=0,updated_at=1,request_message='hello' WHERE user_id=$1 AND friend_id=$2")
        .bind(other).bind(user).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_friendships(user_id,friend_id,status,updated_at) VALUES ($1,$2,0,2),($2,$1,0,3)")
        .bind(second).bind(user).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_blacklist(user_id,blocked_user_id,reason,created_at) VALUES ($1,$2,'test',1)")
        .bind(user).bind(second).execute(pool).await?;
    for id in [19, 24] {
        let raw = link
            .forward(id, &origin, Uuid::new_v4(), budget, contact(id), || true)
            .await?;
        let reply: RpcResponse = decode_message(&raw)?;
        assert_eq!(reply.code, 0);
        let v: serde_json::Value = serde_json::from_slice(&reply.data.unwrap())?;
        if id == 19 {
            assert_eq!(v["total"], 2);
            assert_eq!(v["requests"][0]["user"]["username"], "second_probe");
            assert_eq!(v["requests"][1]["from_user_id"], other);
            assert_eq!(v["requests"][1]["message"], "hello");
        } else {
            assert_eq!(v["users"].as_array().unwrap().len(), 2);
            assert_eq!(v["users"][0]["blocked_user_id"], other);
            assert_eq!(v["users"][1]["reason"], "test");
            assert_eq!(v["users"][1]["user_id"], user);
        }
    }
    sqlx::query("DELETE FROM privchat_friendships WHERE user_id=$1 OR friend_id=$1")
        .bind(second)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM privchat_blacklist WHERE blocked_user_id=$1")
        .bind(second)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM privchat_users WHERE user_id=$1")
        .bind(second)
        .execute(pool)
        .await?;
    sqlx::query(
        "DELETE FROM privchat_blacklist WHERE (user_id,blocked_user_id) IN (($1,$2),($2,$1))",
    )
    .bind(other)
    .bind(user)
    .execute(pool)
    .await?;
    sqlx::query("DELETE FROM privchat_friendships WHERE user_id=$1 AND friend_id=$2")
        .bind(other)
        .bind(user)
        .execute(pool)
        .await?;
    let data = link
        .forward(83, &origin, Uuid::new_v4(), budget, frame(read), || true)
        .await?;
    let reply: RpcResponse = decode_message(&data)?;
    assert_eq!(reply.code, 0);
    let value: serde_json::Value = serde_json::from_slice(&reply.data.unwrap())?;
    assert_eq!(value["user_id"], user);
    assert_eq!(value["allow_add_by_card"], false);
    for preview in [true, false] {
        if !preview {
            sqlx::query("INSERT INTO privchat_user_settings(user_id,setting_key,value_json,version,updated_at) VALUES($1,'notifications.push',$2,1,1)")
                .bind(user).bind(serde_json::json!({"showPreview":false,"globalMute":true})).execute(pool).await?;
        }
        let raw = link
            .forward(75, &origin, Uuid::new_v4(), budget, frame(push), || true)
            .await?;
        let response: RpcResponse = decode_message(&raw)?;
        assert_eq!(response.code, 0);
        let body: serde_json::Value = serde_json::from_slice(&response.data.unwrap())?;
        assert_eq!(
            body,
            serde_json::json!({"show_preview":preview,"global_mute":!preview})
        );
    }
    assert!(link
        .forward(76, &origin, Uuid::new_v4(), budget, frame(push), || true)
        .await
        .is_err());
    assert!(value["updated_at"].is_i64());
    let wrong = link
        .forward(
            83,
            &origin,
            Uuid::new_v4(),
            budget,
            frame("account/privacy/update"),
            || true,
        )
        .await?;
    let refused: RpcResponse = decode_message(&wrong)?;
    assert!(refused.code != 0 && refused.data.is_none());
    assert!(link
        .forward(84, &origin, Uuid::new_v4(), budget, frame(read), || true)
        .await
        .is_err());
    let mut target = view.targets().into_iter().next().unwrap();
    let privacy_patch = |flag: bool| {
        encode_message(&RpcRequest {
            route: "account/privacy/update".into(),
            body: serde_json::to_vec(&serde_json::json!({"user_id":1,"allow_add_by_card":flag}))
                .unwrap(),
        })
        .unwrap()
        .into()
    };
    let stored = || {
        sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT privacy_settings FROM privchat_users WHERE user_id=$1",
        )
        .bind(user)
        .fetch_one(pool)
    };
    let reply = link
        .forward_on(
            Some(&target),
            84,
            &origin,
            Uuid::new_v4(),
            budget,
            privacy_patch(true),
            || true,
        )
        .await?;
    let frozen: RpcResponse = decode_message(&reply)?;
    assert_eq!(
        frozen.code,
        privchat_protocol::ErrorCode::ServiceUnavailable.code() as i32
    );
    assert_eq!(stored().await?["allow_add_by_card"], false);
    privchat_logic::directory_link::mark_standalone_writer(
        guard,
        &cfg.cluster,
        &target.node,
        writer.boot_id(),
    )
    .await?;
    use privchat_protocol::ErrorCode;
    let valid = serde_json::json!({"platform":"apns_voip","token":"AB".repeat(32)});
    let mut forged = valid.clone();
    forged["device_id"] = serde_json::json!(device);
    let invalid = ErrorCode::InvalidParams.code() as i32;
    let unavailable = ErrorCode::ServiceUnavailable.code() as i32;
    for (body, code, disable_rtc) in [
        (forged, invalid, false),
        (
            serde_json::json!({"platform":"fcm","token":"fixture"}),
            unavailable,
            false,
        ),
        (
            serde_json::json!({"platform":"apns_voip","token":"bad"}),
            invalid,
            false,
        ),
        (valid.clone(), unavailable, true),
        (valid.clone(), 0, false),
        (valid, 0, false),
    ] {
        if disable_rtc {
            sqlx::query("INSERT INTO privchat_component_config(component,revision,settings) VALUES('rtc','register-disabled',$1)")
                .bind(serde_json::json!({"enabled":false,"livekitUrl":"","apiKeyEnv":"","apiSecretEnv":""}))
                .execute(pool).await?;
        }
        let frame = encode_message(&RpcRequest {
            route: "call/push/register".into(),
            body: serde_json::to_vec(&body)?,
        })?;
        let raw = link
            .forward_on(
                Some(&target),
                110,
                &origin,
                Uuid::new_v4(),
                budget,
                frame.into(),
                || true,
            )
            .await?;
        let response: RpcResponse = decode_message(&raw)?;
        if disable_rtc {
            sqlx::query("DELETE FROM privchat_component_config WHERE component='rtc' AND revision='register-disabled'")
                .execute(pool).await?;
        }
        assert_eq!(response.code, code);
        if code == 0 {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&response.data.unwrap())?,
                serde_json::json!({"registered":true})
            );
        }
        let stored:Option<bool>=sqlx::query_scalar("SELECT token=repeat('ab',32) AND session_version=3 AND platform='apns_voip' FROM privchat_call_push_devices WHERE user_id=$1 AND device_id=$2")
            .bind(user).bind(device).fetch_optional(pool).await?;
        assert_eq!(stored, (code == 0).then_some(true));
    }
    sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id) VALUES(77835621,0,$1,$2)")
        .bind(user.min(other)).bind(user.max(other)).execute(pool).await?;
    sqlx::query("INSERT INTO privchat_calls(call_id,channel_id,state,document,updated_at) VALUES(77835621,77835621,'ended','{}',0)")
        .execute(pool).await?;
    sqlx::query("INSERT INTO privchat_call_push_outbox(call_id,user_id,device_id,kind,call_version,expires_at) VALUES(77835621,$1,$2,'cancel',1,9223372036854775807)")
        .bind(user).bind(device).execute(pool).await?;
    for (body, rejected) in [
        (serde_json::json!({"device_id":device}), true),
        (serde_json::json!({}), false),
        (serde_json::json!({}), false),
    ] {
        let frame = encode_message(&RpcRequest {
            route: "call/push/unregister".into(),
            body: serde_json::to_vec(&body)?,
        })?;
        let raw = link
            .forward_on(
                Some(&target),
                111,
                &origin,
                Uuid::new_v4(),
                budget,
                frame.into(),
                || true,
            )
            .await?;
        let response: RpcResponse = decode_message(&raw)?;
        assert_eq!(response.code != 0, rejected);
        if !rejected {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&response.data.unwrap())?,
                serde_json::json!({"registered":false})
            );
        }
        let present:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM privchat_call_push_devices WHERE user_id=$1 AND device_id=$2)")
            .bind(user).bind(device).fetch_one(pool).await?;
        assert_eq!(present, rejected);
        let status:String=sqlx::query_scalar("SELECT status FROM privchat_call_push_outbox WHERE call_id=77835621 AND user_id=$1 AND device_id=$2")
            .bind(user).bind(device).fetch_one(pool).await?;
        assert_eq!(status, if rejected { "pending" } else { "cancelled" });
    }
    for statement in [
        "DELETE FROM privchat_call_push_outbox WHERE call_id=77835621",
        "DELETE FROM privchat_calls WHERE call_id=77835621",
        "DELETE FROM privchat_channels WHERE channel_id=77835621",
    ] {
        sqlx::query(statement).execute(pool).await?;
    }
    let registration = |armed: bool| {
        let mut body =
            serde_json::json!({"user_id":1,"device_id":device,"apns_armed":armed,"vendor":"apns"});
        if armed {
            body["push_token"] = serde_json::json!("fixture-push");
            body["locale"] = serde_json::json!("zh");
            body["push_sound"] = serde_json::json!(false);
        }
        encode_message(&RpcRequest {
            route: "device/push/update".into(),
            body: serde_json::to_vec(&body).unwrap(),
        })
        .unwrap()
        .into()
    };
    let state = || {
        sqlx::query_as::<_,(i64,bool,bool,bool)>("SELECT push_revision,apns_armed,push_token='fixture-push',locale='zh' AND NOT push_sound FROM privchat_user_devices WHERE user_id=$1 AND device_id=$2")
        .bind(user).bind(device.to_string()).fetch_one(pool)
    };
    for (armed, revision) in [(true, 1), (false, 2)] {
        let raw = link
            .forward_on(
                Some(&target),
                73,
                &origin,
                Uuid::new_v4(),
                budget,
                registration(armed),
                || true,
            )
            .await?;
        let response: RpcResponse = decode_message(&raw)?;
        assert_eq!(response.code, 0);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&response.data.unwrap())?,
            serde_json::json!({"device_id":device,"apns_armed":armed,"user_push_enabled":armed})
        );
        assert_eq!(state().await?, (revision, armed, true, true));
    }
    let block = |add: bool| {
        encode_message(&RpcRequest {
            route: if add {
                "contact/blacklist/add"
            } else {
                "contact/blacklist/remove"
            }
            .into(),
            body: serde_json::to_vec(&serde_json::json!({"user_id":1,"blocked_user_id":other}))
                .unwrap(),
        })
        .unwrap()
        .into()
    };
    let blocked = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM privchat_blacklist WHERE user_id=$1 AND blocked_user_id=$2)",
        )
        .bind(user)
        .bind(other)
        .fetch_one(pool)
    };
    for id in [22, 22, 23, 23] {
        let raw = link
            .forward_on(
                Some(&target),
                id,
                &origin,
                Uuid::new_v4(),
                budget,
                block(id == 22),
                || true,
            )
            .await?;
        let response: RpcResponse = decode_message(&raw)?;
        assert_eq!(response.code, 0);
        assert_eq!(response.data.unwrap(), b"true");
        assert_eq!(blocked().await?, id == 22);
    }
    let reply = link
        .forward_on(
            Some(&target),
            84,
            &origin,
            Uuid::new_v4(),
            budget,
            privacy_patch(true),
            || true,
        )
        .await?;
    let changed: RpcResponse = decode_message(&reply)?;
    assert_eq!(changed.code, 0);
    let data: serde_json::Value = serde_json::from_slice(&changed.data.unwrap())?;
    assert_eq!(data["user_id"], user);
    assert_eq!(data["success"], true);
    assert_eq!(
        stored().await?,
        serde_json::json!({"allow_add_by_card":true,"future":42})
    );
    let update = || {
        encode_message(&RpcRequest {
            route: "device/push/preference/update".into(),
            body: br#"{"user_id":1,"show_preview":true}"#.to_vec(),
        })
        .unwrap()
        .into()
    };
    let version = || {
        sqlx::query_scalar::<_,i64>("SELECT version FROM privchat_user_settings WHERE user_id=$1 AND setting_key='notifications.push'").bind(user).fetch_one(pool)
    };
    target.generation += 1;
    assert!(link
        .forward_on(
            Some(&target),
            22,
            &origin,
            Uuid::new_v4(),
            budget,
            block(true),
            || true
        )
        .await
        .is_err());
    assert!(!blocked().await?);
    assert!(link
        .forward_on(
            Some(&target),
            73,
            &origin,
            Uuid::new_v4(),
            budget,
            registration(true),
            || true
        )
        .await
        .is_err());
    assert_eq!(state().await?, (2, false, true, true));

    assert!(link
        .forward_on(
            Some(&target),
            76,
            &origin,
            Uuid::new_v4(),
            budget,
            update(),
            || true
        )
        .await
        .is_err());
    assert_eq!(version().await?, 1);
    target.generation -= 1;
    let result = link
        .forward_on(
            Some(&target),
            76,
            &origin,
            Uuid::new_v4(),
            budget,
            update(),
            || true,
        )
        .await?;
    let reply: RpcResponse = decode_message(&result)?;
    assert_eq!(reply.code, 0);
    assert_eq!(version().await?, 2);
    // Retain both the old target and the PostgreSQL writer guard. A live
    // advisory lock alone must not allow a write after Msg withdraws readiness.
    writer.set_ready(false);
    tokio::time::timeout(Duration::from_secs(15), async {
        while !view.targets().is_empty() || writer.locally_ready() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await?;
    assert!(link
        .forward_on(
            Some(&target),
            76,
            &origin,
            Uuid::new_v4(),
            budget,
            update(),
            || true
        )
        .await
        .is_err());
    assert_eq!(version().await?, 2);
    assert!(link
        .forward_on(
            Some(&target),
            84,
            &origin,
            Uuid::new_v4(),
            budget,
            privacy_patch(false),
            || true
        )
        .await
        .is_err());
    assert_eq!(stored().await?["allow_add_by_card"], true);
    assert!(link
        .forward_on(
            Some(&target),
            22,
            &origin,
            Uuid::new_v4(),
            budget,
            block(true),
            || true
        )
        .await
        .is_err());
    assert!(!blocked().await?);
    assert!(link
        .forward_on(
            Some(&target),
            73,
            &origin,
            Uuid::new_v4(),
            budget,
            registration(true),
            || true
        )
        .await
        .is_err());
    assert_eq!(state().await?, (2, false, true, true));
    writer.set_ready(true);
    tokio::time::timeout(Duration::from_secs(15), async {
        while view.targets().is_empty() || !writer.locally_ready() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await?;
    origin.binding.as_mut().unwrap().epoch = 2;
    assert!(link
        .forward(74, &origin, Uuid::new_v4(), budget, status(None), || true)
        .await
        .is_err());
    for id in [19, 20, 24, 25] {
        assert!(link
            .forward(id, &origin, Uuid::new_v4(), budget, contact(id), || true)
            .await
            .is_err());
    }
    assert!(link
        .forward(75, &origin, Uuid::new_v4(), budget, frame(push), || true)
        .await
        .is_err());
    assert!(link
        .forward(83, &origin, Uuid::new_v4(), budget, frame(read), || true)
        .await
        .is_err());
    origin.binding.as_mut().unwrap().epoch = 3;
    sqlx::query("UPDATE privchat_devices SET session_state=1 WHERE device_id=$1")
        .bind(device)
        .execute(pool)
        .await?;
    assert!(link
        .forward(74, &origin, Uuid::new_v4(), budget, status(None), || true)
        .await
        .is_err());
    for id in [19, 20, 24, 25] {
        assert!(link
            .forward(id, &origin, Uuid::new_v4(), budget, contact(id), || true)
            .await
            .is_err());
    }
    assert!(link
        .forward(83, &origin, Uuid::new_v4(), budget, frame(read), || true)
        .await
        .is_err());
    assert!(link
        .forward(75, &origin, Uuid::new_v4(), budget, frame(push), || true)
        .await
        .is_err());
    assert!(link
        .forward_on(
            Some(&target),
            76,
            &origin,
            Uuid::new_v4(),
            budget,
            update(),
            || true
        )
        .await
        .is_err());
    assert_eq!(version().await?, 2);
    assert!(link
        .forward_on(
            Some(&target),
            22,
            &origin,
            Uuid::new_v4(),
            budget,
            block(true),
            || true
        )
        .await
        .is_err());
    assert!(!blocked().await?);
    assert!(link
        .forward_on(
            Some(&target),
            73,
            &origin,
            Uuid::new_v4(),
            budget,
            registration(true),
            || true
        )
        .await
        .is_err());
    assert_eq!(state().await?, (2, false, true, true));
    sqlx::query("DELETE FROM privchat_users WHERE user_id=$1")
        .bind(other)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM privchat_user_devices WHERE user_id=$1")
        .bind(user)
        .execute(pool)
        .await?;
    link.shutdown().await?;
    sqlx::query("DELETE FROM privchat_user_settings WHERE user_id=$1")
        .bind(user)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM privchat_devices WHERE device_id=$1")
        .bind(device)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM privchat_users WHERE user_id=$1")
        .bind(user)
        .execute(pool)
        .await?;
    Ok(())
}
