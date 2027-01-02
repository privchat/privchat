//! Independent mTLS Logic endpoint with an HTTP receiver confined to loopback.
use super::*;
use privchat_internal::{
    directory_agent::{Agent, Settings},
    directory_link::moderation::Remote,
};
use privchat_logic::{
    call_push::{provider::CallHttpPushProvider, remote, Binding, Status},
    directory_link::{listener_with_reads, mark_login_writer, ModerationService},
    single_instance_guard::SingleInstanceGuard,
};
use privchat_protocol::rpc::call::{CallPushPlatform, CallPushRegisterRequest};

use std::{fs, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

pub(super) async fn exercise(
    pool: &PgPool,
    db: &str,
    mut cfg: Settings,
    cert: &Path,
    key: &Path,
    msg_pin: &str,
    channel: i64,
    owner: i64,
    member: i64,
) -> Result<()> {
    let http = TcpListener::bind("127.0.0.1:0").await?;
    let provider =
        CallHttpPushProvider::loopback_fixture(&format!("http://{}", http.local_addr()?))?;
    let writer = match std::env::var("PRIVCHAT_TEST_CHANNEL_WRITER_URL") {
        Ok(url) => {
            let limited = PgPool::connect(&url).await?;
            let restricted: bool = sqlx::query_scalar(
                "SELECT current_user='channel_writer'
                 AND NOT has_column_privilege('privchat_calls','document','UPDATE')
                 AND NOT has_column_privilege('privchat_call_push_outbox','device_id','UPDATE')
                 AND NOT has_column_privilege('privchat_call_push_outbox','last_error','SELECT')
                 AND NOT has_table_privilege('privchat_call_push_outbox','DELETE')",
            )
            .fetch_one(&limited)
            .await?;
            assert!(
                restricted,
                "delivery fixture must use the limited business role"
            );
            limited.close().await;
            url
        }
        Err(std::env::VarError::NotPresent)
            if std::env::var_os("PRIVCHAT_TEST_BIN_DIR").is_none() =>
        {
            db.to_owned()
        }
        Err(e) => return Err(e.into()),
    };
    let sweeper = if std::env::var_os("PRIVCHAT_TEST_BIN_DIR").is_some() {
        std::env::var("PRIVCHAT_TEST_CALL_SWEEP_URL")?
    } else {
        db.to_owned()
    };
    let inviter = if std::env::var_os("PRIVCHAT_TEST_BIN_DIR").is_some() {
        std::env::var("PRIVCHAT_TEST_CALL_INVITE_URL")?
    } else {
        db.to_owned()
    };
    let mutator = if std::env::var_os("PRIVCHAT_TEST_BIN_DIR").is_some() {
        std::env::var("PRIVCHAT_TEST_CALL_MUTATION_URL")?
    } else {
        db.to_owned()
    };
    let mut config = privchat_logic::call_store::config::CallConfig::default();
    config.enabled = true;
    config.peer.enabled = true;
    config.audio_participant_limit = 13;
    let signaller = if std::env::var_os("PRIVCHAT_TEST_BIN_DIR").is_some() {
        std::env::var("PRIVCHAT_TEST_CALL_PEER_URL")?
    } else {
        db.to_owned()
    };
    let rtc_writer = if std::env::var_os("PRIVCHAT_TEST_BIN_DIR").is_some() {
        std::env::var("PRIVCHAT_TEST_RTC_URL")?
    } else {
        db.to_owned()
    };
    let effect_writer = if std::env::var_os("PRIVCHAT_TEST_BIN_DIR").is_some() {
        std::env::var("PRIVCHAT_TEST_CALL_EFFECT_URL")?
    } else {
        db.to_owned()
    };
    let service = ModerationService::connect(db)
        .await?
        .with_channels(&writer)
        .await?
        .with_call_mutations(&mutator, config)
        .await?
        .with_call_effects(&effect_writer)
        .await?
        .with_rtc_settings(&rtc_writer)
        .await?
        .with_call_peers(&signaller)
        .await?
        .with_call_invites(&inviter)
        .await?
        .with_call_sweep(&sweeper)
        .await?
        .with_call_provider(Arc::new(provider))?;
    let addr = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    cfg.seeds = vec![addr];
    cfg.cluster = Uuid::new_v4().to_string();
    let directory = Directory::open(pool.clone(), cfg.cluster.clone()).await?;
    let msg = Principal {
        capabilities: 1,
        ..peer(Role::Msg, "msg", 9311)
    };
    let mut pin = [0; 32];
    hex::decode_to_slice(msg_pin, &mut pin)?;
    let server = listener_with_reads(
        directory,
        addr,
        &fs::read_to_string(cert)?,
        &fs::read_to_string(key)?,
        &fs::read_to_string(&cfg.ca)?,
        [(pin, msg.clone())].into_iter().collect(),
        8,
        None,
        Some(service),
    )
    .await?;
    let srv = server.clone();
    let task = tokio::spawn(async move { srv.serve().await });
    let guard = SingleInstanceGuard::acquire(db).await?;
    let cluster = cfg.cluster.clone();
    let agent = Agent::start(cfg.clone(), Role::Msg, Some(msg.address))?;
    let mut view = agent.view();
    view.enable_moderation(&cfg)?;
    mark_login_writer(&guard, &cluster, "msg", view.boot_id()).await?;
    view.set_ready(true);
    tokio::time::timeout(Duration::from_secs(15), async {
        while !view.locally_ready() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    let link = Remote {
        view: &view,
        trace: Uuid::new_v4(),
    };
    Box::pin(super::check_group_writes(
        pool, Some(Remote { view: &view, trace: Uuid::new_v4() }),
        channel as u64, owner as u64, member as u64,
    )).await?;
    assert_eq!(link.group_write(&[1]).await?.as_ref(), &[0]);
    assert!(link.group_write(&vec![0; 65537]).await.is_err());
    assert_eq!(link.call_delivery(false, 0).await?, 3);
    let device = Uuid::new_v4();
    sqlx::query("INSERT INTO privchat_devices(user_id,device_id,device_type) VALUES($1,$2,'ios')")
        .bind(member)
        .bind(device)
        .execute(pool)
        .await?;
    let binding = |registration| Binding {
        actor: member,
        device,
        version: 1,
        registration,
    };
    let registration = CallPushRegisterRequest {
        platform: CallPushPlatform::ApnsVoip,
        token: "AB".repeat(32),
    };
    let expiry = chrono::Utc::now().timestamp_millis() + 60000;
    let document = serde_json::json!({
        "channel_type":1, "claims":{}, "call":{
            "call_id":channel, "channel_id":channel, "initiator_id":owner,
            "media_kind":"audio", "state":"ringing", "version":1,
            "created_at_ms":expiry-60000, "expires_at_ms":expiry,
            "participants":[{"user_id":member,"state":"invited"}]
        }
    });
    sqlx::query("INSERT INTO privchat_calls(call_id,channel_id,state,document,updated_at) VALUES($1,$1,'ringing',$2,1)")
        .bind(channel).bind(document).execute(pool).await?;
    // A device registering mid-ring must enqueue its own notification.
    assert!(remote(&link, binding(Some(registration)), false).await? == Status::Registered);
    let queued: (Uuid, String, i32) = sqlx::query_as(
        "SELECT device_id,status,attempts FROM privchat_call_push_outbox WHERE call_id=$1",
    )
    .bind(channel)
    .fetch_one(pool)
    .await?;
    assert_eq!(queued, (device, "pending".into(), 0));
    let (worked, ()) = tokio::try_join!(
        link.call_delivery(false, 3),
        receive(&http, channel, member)
    )?;
    assert_eq!(worked, 1);
    assert_eq!(link.call_delivery(false, 3).await?, 0);
    let row: (String, i32) =
        sqlx::query_as("SELECT status,attempts FROM privchat_call_push_outbox WHERE call_id=$1")
            .bind(channel)
            .fetch_one(pool)
            .await?;
    assert_eq!(row, ("sent".into(), 1));
    use privchat_logic::call_store::reads::{remote as read, Lookup};
    let user = member as u64;
    let id = channel as u64;
    assert!(
        matches!(read(&link, false, user, Some(id)).await?, Lookup::Found(c) if c.call_id == id)
    );
    assert!(
        matches!(read(&link, false, user, None).await?, Lookup::Active(c) if c.len() == 1 && c[0].call_id == id)
    );
    assert!(matches!(
        read(&link, false, owner as u64, Some(id)).await?,
        Lookup::Denied
    ));
    assert!(matches!(
        read(&link, false, user, Some(id + 1)).await?,
        Lookup::Missing
    ));
    assert!(read(&link, true, user, None).await.is_err());
    sqlx::query("UPDATE privchat_group_members SET left_at=1 WHERE group_id=$1 AND user_id=$2")
        .bind(channel)
        .bind(member)
        .execute(pool)
        .await?;
    assert!(matches!(
        read(&link, false, user, Some(id)).await?,
        Lookup::Denied
    ));
    assert!(matches!(read(&link, false, user, None).await?, Lookup::Active(c) if c.is_empty()));
    sqlx::query("UPDATE privchat_group_members SET left_at=NULL WHERE group_id=$1 AND user_id=$2")
        .bind(channel)
        .bind(member)
        .execute(pool)
        .await?;
    // A lookup can be the first observer of a timeout. An unauthorized
    // reader must not expire it, and retrying must not add another effect.
    let late = channel + 1;
    sqlx::query("INSERT INTO privchat_calls(call_id,channel_id,state,document,updated_at)
        SELECT $2,channel_id,state,jsonb_set(jsonb_set(document,'{call,call_id}',to_jsonb($2::bigint)),
            '{call,expires_at_ms}','1'),updated_at FROM privchat_calls WHERE call_id=$1")
        .bind(channel).bind(late).execute(pool).await?;
    assert!(matches!(
        read(&link, false, owner as u64, Some(late as u64)).await?,
        Lookup::Denied
    ));
    let state: String = sqlx::query_scalar("SELECT state FROM privchat_calls WHERE call_id=$1")
        .bind(late)
        .fetch_one(pool)
        .await?;
    assert_eq!(state, "ringing");
    for _ in 0..2 {
        assert!(
            matches!(read(&link,false,user,Some(late as u64)).await?,Lookup::Found(c)
            if c.state==privchat_protocol::rpc::call::CallState::Ended && c.version==2)
        );
    }
    let history: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM privchat_call_effects WHERE call_id=$1 AND kind='history'",
    )
    .bind(late)
    .fetch_one(pool)
    .await?;
    assert_eq!(history, 1);
    sqlx::query("DELETE FROM privchat_call_effects WHERE call_id=$1")
        .bind(late)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM privchat_calls WHERE call_id=$1")
        .bind(late)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO privchat_component_config(component,revision,settings) VALUES('rtc','disabled','{\"enabled\":false}')")
        .execute(pool).await?;
    assert!(read(&link, false, user, Some(id)).await.is_err());
    sqlx::query("DELETE FROM privchat_component_config WHERE component='rtc'")
        .execute(pool)
        .await?;
    assert!(link.call_sweep(true).await.is_err());
    sqlx::query("UPDATE privchat_calls SET document=jsonb_set(document,'{call,expires_at_ms}','1') WHERE call_id=$1")
        .bind(channel).execute(pool).await?;
    let mut answering = pool.begin().await?;
    sqlx::query("SELECT call_id FROM privchat_calls WHERE call_id=$1 FOR UPDATE")
        .bind(channel)
        .execute(&mut *answering)
        .await?;
    assert_eq!(link.call_sweep(false).await?, 0);
    answering.rollback().await?;
    assert_eq!(link.call_sweep(false).await?, 1);
    assert_eq!(link.call_sweep(false).await?, 0);
    let ended: (String, i64, i64) = sqlx::query_as(
        "SELECT state,(document->'call'->>'version')::bigint,
            (SELECT count(*) FROM privchat_call_effects WHERE call_id=$1 AND kind='history')
            FROM privchat_calls WHERE call_id=$1",
    )
    .bind(channel)
    .fetch_one(pool)
    .await?;
    assert_eq!(ended, ("ended".into(), 2, 1));
    assert!(matches!(read(&link, false, user, None).await?, Lookup::Active(c) if c.is_empty()));
    assert!(
        matches!(read(&link, false, user, Some(id)).await?, Lookup::Found(c) if c.version == 2)
    );
    let cancel: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM privchat_call_push_outbox WHERE call_id=$1 AND kind='cancel'",
    )
    .bind(channel)
    .fetch_one(pool)
    .await?;
    assert_eq!(cancel, 1);
    sqlx::query("DELETE FROM privchat_call_effects WHERE call_id=$1")
        .bind(channel)
        .execute(pool)
        .await?;
    assert!(remote(&link, binding(None), false).await? == Status::Removed);
    sqlx::query("DELETE FROM privchat_call_push_outbox WHERE call_id=$1")
        .bind(channel)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM privchat_calls WHERE call_id=$1")
        .bind(channel)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM privchat_devices WHERE device_id=$1")
        .bind(device)
        .execute(pool)
        .await?;
    Box::pin(check_invites(pool, &link, false, channel, owner, member)).await?;
    agent.shutdown().await;
    server.shutdown().await;
    task.await??;
    Ok(())
}

async fn receive(http: &TcpListener, channel: i64, member: i64) -> Result<()> {
    let (stream, _) = tokio::time::timeout(Duration::from_secs(5), http.accept()).await??;
    let mut reader = BufReader::new(stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        anyhow::ensure!(
            headers.len() < 8192 && reader.read_line(&mut headers).await? > 0,
            "missing HTTP headers"
        );
    }
    assert!(headers.starts_with(&format!("POST /3/device/{} HTTP/1.1\r\n", "ab".repeat(32))));
    let fields = headers.to_ascii_lowercase();
    assert!(fields.contains("\r\napns-push-type: voip\r\n"));
    let length: usize = fields
        .lines()
        .find_map(|s| s.strip_prefix("content-length: "))
        .unwrap()
        .parse()?;
    assert!(length < 8192);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    let data = &serde_json::from_slice::<serde_json::Value>(&body)?["data"];
    assert_eq!(data["type"], "call.incoming");
    assert_eq!(data["call_id"], channel.to_string());
    assert_eq!(data["recipient_user_id"], member.to_string());
    reader
        .get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await?;
    Ok(())
}

use privchat_logic::call_store::invite::{remote as send_invite, Invite, Outcome};

pub(super) fn invitation(channel: i64, owner: i64, member: i64) -> Invite {
    use privchat_protocol::rpc::call::{CallInviteRequest, CallMediaKind};
    Invite {
        actor: owner as u64,
        device: Uuid::new_v4().to_string(),
        id: channel as u64,
        req: CallInviteRequest {
            command_id: Uuid::new_v4().to_string(),
            channel_id: channel as u64,
            media_kind: CallMediaKind::Audio,
            supports_peer: true,
            invitee_ids: vec![member as u64],
        },
    }
}
pub(super) async fn check_invites(
    pool: &PgPool,
    link: &Remote<'_>,
    regional: bool,
    channel: i64,
    owner: i64,
    member: i64,
) -> Result<()> {
    // A peer-only Logic must reject a group invite, even if Msg supports peer calls.
    let channel = if regional {
        channel
    } else {
        let group = invitation(channel, owner, member);
        assert!(matches!(send_invite(link, false, &group).await?,
            Outcome::Invalid(message) if message.contains("LiveKit")));
        let direct = channel + 200;
        sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id) VALUES($1,0,$2,$3)")
            .bind(direct).bind(owner).bind(member).execute(pool).await?;
        direct
    };
    let a = invitation(channel, owner, member);
    let mut b = invitation(channel, owner, member);
    b.id += 1;
    let (x, y) = tokio::join!(
        send_invite(link, regional, &a),
        send_invite(link, regional, &b)
    );
    let (mut winner, id) = match (x?, y?) {
        (Outcome::Accepted(r), Outcome::Invalid(m)) if m.contains("busy") => (a, r.call.call_id),
        (Outcome::Invalid(m), Outcome::Accepted(r)) if m.contains("busy") => (b, r.call.call_id),
        _ => anyhow::bail!("concurrent invitations must admit exactly one caller"),
    };
    assert_eq!(winner.id, id);
    let current = rtc::remote(link, regional, &Rtc::Admin).await?.unwrap();
    assert!(matches!(
        rtc::remote(link, regional, &disable(&current.revision)).await?,
        Err(Failure::Conflict(_))
    ));
    winner.id += 2;
    assert!(
        matches!(send_invite(link,regional,&winner).await?,Outcome::Accepted(r) if r.call.call_id==id)
    );
    winner.req.invitee_ids.clear();
    assert!(
        matches!(send_invite(link,regional,&winner).await?,Outcome::Invalid(m) if m.contains("reused"))
    );
    assert_eq!(
        sqlx::query("DELETE FROM privchat_call_commands WHERE user_id=$1 AND device_id=$2")
            .bind(owner)
            .bind(&winner.device)
            .execute(pool)
            .await?
            .rows_affected(),
        1
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM privchat_call_effects WHERE call_id=$1")
            .bind(id as i64)
            .fetch_one(pool)
            .await?;
    assert_eq!(count, 1);
    let beat = command("heartbeat", owner, &winner.device, id);
    sqlx::query("INSERT INTO privchat_component_config(component,revision,settings) VALUES('rtc','disabled',$1)")
        .bind(serde_json::json!({"enabled":false,"apiKeyEnv":"","apiSecretEnv":"","livekitUrl":""}))
        .execute(pool).await?;
    assert!(mutate(link, regional, &beat).await.is_err());
    assert!(send_invite(link, regional, &winner).await.is_err());
    sqlx::query("DELETE FROM privchat_component_config WHERE component='rtc'")
        .execute(pool)
        .await?;
    Box::pin(check_mutations(
        link,
        regional,
        id,
        owner,
        &winner.device,
        member,
    ))
    .await?;
    if regional {
        Box::pin(check_media_cleanup(pool, link, id)).await?;
    }
    cleanup_ended(pool, id).await?;
    let mut second = invitation(channel, owner, member);
    second.id = id + 10;
    assert!(matches!(
        send_invite(link, regional, &second).await?,
        Outcome::Accepted(_)
    ));
    let reject = command("reject", member, "decline", second.id);
    assert!(matches!(mutate(link,regional,&reject).await?,Change::Changed(r) if r.call.version==2));
    cleanup_ended(pool, second.id).await?;
    if !regional {
        sqlx::query("DELETE FROM privchat_channels WHERE channel_id=$1 AND channel_type=0")
            .bind(channel).execute(pool).await?;
    }
    anyhow::Context::context(
        Box::pin(check_peer(
            pool,
            link,
            regional,
            channel + 100,
            owner,
            member,
        ))
        .await,
        "remote peer round trip",
    )?;
    Box::pin(check_rtc(pool, link, regional)).await
}

async fn cleanup_ended(pool: &PgPool, id: u64) -> Result<()> {
    sqlx::query(
        "DELETE FROM privchat_call_commands WHERE (response->'call'->>'call_id')::bigint=$1",
    )
    .bind(id as i64)
    .execute(pool)
    .await?;
    sqlx::query("DELETE FROM privchat_call_push_outbox WHERE call_id=$1")
        .bind(id as i64)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM privchat_call_effects WHERE call_id=$1")
        .bind(id as i64)
        .execute(pool)
        .await?;
    assert_eq!(
        sqlx::query("DELETE FROM privchat_calls WHERE call_id=$1 AND state='ended'")
            .bind(id as i64)
            .execute(pool)
            .await?
            .rows_affected(),
        1
    );
    Ok(())
}

use privchat_logic::call_store::mutation::{remote as mutate, Mutation, Outcome as Change};
pub(super) fn command(route: &str, actor: i64, device: &str, id: u64) -> Mutation {
    Mutation {
        route: route.into(),
        actor: actor as u64,
        device: device.into(),
        req: privchat_protocol::rpc::call::CallMutationRequest {
            supports_peer: true,
            command_id: Uuid::new_v4().to_string(),
            call_id: id,
        },
    }
}

async fn check_mutations(
    link: &Remote<'_>,
    regional: bool,
    id: u64,
    owner: i64,
    device: &str,
    member: i64,
) -> Result<()> {
    let mut beat = command("heartbeat", owner, device, id);
    assert!(matches!(mutate(link,regional,&beat).await?,Change::Changed(r) if r.call.version==1));
    beat.route = "end".into();
    assert!(
        matches!(mutate(link,regional,&beat).await?,Change::Invalid(m) if m.contains("reused"))
    );
    if !regional {
        let cancel = command("cancel", owner, device, id);
        assert!(
            matches!(mutate(link,false,&cancel).await?,Change::Changed(r) if r.call.version==2)
        );
        return Ok(());
    }
    let a = command("join", member, "first", id);
    let b = command("join", member, "second", id);
    let (first, second) = tokio::join!(mutate(link, true, &a), mutate(link, true, &b));
    let (winner, grant) = match (first?, second?) {
        (Change::Joined(r), Change::Denied(m)) if m.contains("another device") => (a, r),
        (Change::Denied(m), Change::Joined(r)) if m.contains("another device") => (b, r),
        _ => anyhow::bail!("concurrent join must admit one device"),
    };
    assert_eq!(grant.url, "wss://media.invalid");
    assert!(!grant.token.is_empty() && grant.call.version == 2);
    assert!(matches!(mutate(link,true,&winner).await?,Change::Joined(r) if r.token==grant.token));
    let leave = command("leave", member, &winner.device, id);
    assert!(matches!(mutate(link,true,&leave).await?,Change::Changed(r) if r.call.version==3));
    let end = command("end", owner, device, id);
    assert!(matches!(mutate(link,true,&end).await?,Change::Changed(r) if r.call.version==4));
    assert!(matches!(
        mutate(link, true, &winner).await?,
        Change::Denied(_)
    ));
    Ok(())
}

use privchat_logic::call_store::peer::{
    remote as send_peer, Fault, Operation, Request as PeerRequest,
};
use privchat_protocol::rpc::call::{
    CallPeerEventsRequest, CallPeerSignalKind, CallPeerSignalRequest,
};
pub(super) fn events(user: i64, device: &str, id: u64, after_seq: u64) -> PeerRequest {
    PeerRequest {
        actor: user as u64,
        device: device.into(),
        op: Operation::Events(CallPeerEventsRequest {
            call_id: id,
            after_seq,
        }),
    }
}
async fn check_peer(
    pool: &PgPool,
    link: &Remote<'_>,
    regional: bool,
    channel: i64,
    owner: i64,
    member: i64,
) -> Result<()> {
    sqlx::query("INSERT INTO privchat_channels(channel_id,channel_type,direct_user1_id,direct_user2_id) VALUES($1,0,$2,$3)")
 .bind(channel).bind(owner).bind(member).execute(pool).await?;
    let invitation = invitation(channel, owner, member);
    let id = invitation.id;
    assert!(matches!(
        send_invite(link, regional, &invitation).await?,
        Outcome::Accepted(_)
    ));
    let join = command("join", member, "joined", id);
    assert!(matches!(mutate(link,regional,&join).await?,Change::Joined(r) if r.peer.is_some()));
    let signal = |actor: i64, device: &str, kind, payload: String| PeerRequest {
        actor: actor as u64,
        device: device.into(),
        op: Operation::Signal(CallPeerSignalRequest {
            command_id: Uuid::new_v4().to_string(),
            call_id: id,
            revision: 1,
            kind,
            payload,
        }),
    };
    let offer = signal(
        owner,
        &invitation.device,
        CallPeerSignalKind::Offer,
        "s".repeat(65536),
    );
    let (a, b) = tokio::join!(
        send_peer(link, regional, &offer),
        send_peer(link, regional, &offer)
    );
    for result in [a?, b?] {
        assert!(matches!(result,Ok(r) if r.next_seq==1));
    }
    let wrong = events(member, "other", id, 0);
    assert!(matches!(
        send_peer(link, regional, &wrong).await?,
        Err(Fault::Denied(_))
    ));
    let read = events(member, "joined", id, 0);
    assert!(
        matches!(send_peer(link,regional,&read).await?,Ok(r) if r.events.len()==1 && r.events[0].payload.len()==65536)
    );
    let mut answer = signal(
        member,
        "joined",
        CallPeerSignalKind::Answer,
        "answer".into(),
    );
    if let Operation::Signal(r) = &mut answer.op {
        r.command_id = join.req.command_id.clone();
    }
    assert!(matches!(
        send_peer(link, regional, &answer).await?,
        Err(Fault::Invalid(_))
    ));
    let answer = signal(
        member,
        "joined",
        CallPeerSignalKind::Answer,
        "answer".into(),
    );
    assert!(matches!(send_peer(link,regional,&answer).await?,Ok(r) if r.next_seq==2));
    let ice = signal(
        owner,
        &invitation.device,
        CallPeerSignalKind::Ice,
        r#"{"candidate":"candidate","sdpMLineIndex":0}"#.into(),
    );
    assert!(matches!(send_peer(link,regional,&ice).await?,Ok(r) if r.next_seq==3));
    let delta = events(member, "joined", id, 1);
    assert!(
        matches!(send_peer(link,regional,&delta).await?,Ok(r) if r.next_seq==3 && r.events.len()==1 && r.events[0].seq==3)
    );
    // A legal full journal may exceed the directory's ordinary 1 MiB response size.
    let candidate = serde_json::json!({"candidate":"x".repeat(8100),"sdpMLineIndex":0}).to_string();
    sqlx::query("INSERT INTO privchat_call_peer_events(call_id,seq,revision,kind,payload,from_user_id,expires_at) SELECT $1,n,1,'ice',$2,$3,$4 FROM generate_series(4,512) n")
 .bind(channel).bind(&candidate).bind(owner).bind(chrono::Utc::now().timestamp_millis()+60000).execute(pool).await?;
    sqlx::query("UPDATE privchat_calls SET document=jsonb_set(document,'{peer_seq}','512') WHERE call_id=$1").bind(channel).execute(pool).await?;
    // Use a separate trace on the same serving Msg lease while pulling
    // the entire journal. Check the channel and subject echoed by Logic.
    let authorization = Remote { view: link.view, trace: Uuid::new_v4() };
    let (journal, snapshot) = tokio::join!(
        send_peer(link, regional, &read),
        privchat_logic::channel::snapshot::remote(&authorization, channel, Some(member)),
    );
    assert!(anyhow::Context::context(snapshot, "concurrent channel lookup")?.is_some());
    assert!(
        matches!(anyhow::Context::context(journal, "full peer journal")?,Ok(r) if r.next_seq==512 && r.events.len()==511)
    );
    let tail = events(member, "joined", id, 511);
    let result = send_peer(link, regional, &tail)
        .await?
        .map_err(|_| anyhow::anyhow!("tail request rejected"))?;
    assert_eq!(result.next_seq, 512);
    assert!(matches!(result.events.as_slice(), [e] if e.seq == 512 && e.payload == candidate));
    let own = events(owner, &invitation.device, id, 3);
    assert!(
        matches!(send_peer(link,regional,&own).await?,Ok(r) if r.next_seq==512 && r.events.is_empty())
    );
    let end = command("end", owner, &invitation.device, id);
    assert!(matches!(
        mutate(link, regional, &end).await?,
        Change::Changed(_)
    ));
    assert!(matches!(
        send_peer(link, regional, &read).await?,
        Err(Fault::Denied(_))
    ));
    let empty:bool=sqlx::query_scalar("SELECT NOT EXISTS(SELECT FROM privchat_call_peer_events WHERE call_id=$1) AND NOT EXISTS(SELECT FROM privchat_call_peer_commands WHERE call_id=$1) AND NOT EXISTS(SELECT FROM privchat_call_peer_rates WHERE call_id=$1)").bind(channel).fetch_one(pool).await?;
    assert!(empty);
    Box::pin(check_effects(pool, link, regional, id, owner)).await?;
    cleanup_ended(pool, id).await?;
    sqlx::query("DELETE FROM privchat_channels WHERE channel_id=$1")
        .bind(channel)
        .execute(pool)
        .await?;
    Ok(())
}

use privchat_logic::call_store::rtc::{
    self, Failure, Request as Rtc, RtcSettings, UpdateRtcSettings,
};
pub(super) fn disable(revision: &str) -> Rtc {
    Rtc::Update(UpdateRtcSettings {
        expected_revision: revision.into(),
        settings: RtcSettings {
            enabled: false,
            livekit_url: String::new(),
            api_key_env: String::new(),
            api_secret_env: String::new(),
        },
    })
}
async fn check_rtc(pool: &PgPool, link: &Remote<'_>, regional: bool) -> Result<()> {
    let caps = rtc::remote_capabilities(link, regional).await?;
    assert!(caps.enabled && caps.peer_enabled);
    assert_eq!(caps.livekit_enabled, regional);
    assert_eq!(caps.audio_participant_limit, if regional { 16 } else { 13 });
    let view = rtc::remote(link, regional, &Rtc::Public)
        .await?
        .unwrap()
        .into_json();
    assert!(view.get("settings").is_none() && view.get("runtimeAvailable").is_none());
    assert!(!view.to_string().contains("Env") && !view.to_string().contains("local-fixture"));
    assert_eq!(view["components"]["rtc"]["enabled"], true);
    let old = view["revision"].as_str().unwrap();
    let mut invalid = disable(old);
    if let Rtc::Update(ref mut request) = invalid {
        request.settings.api_key_env = "DATABASE_URL".into();
    }
    assert!(matches!(
        rtc::remote(link, regional, &invalid).await?,
        Err(Failure::Invalid(_))
    ));
    let update = disable(old);
    let (a, b) = tokio::join!(
        rtc::remote(link, regional, &update),
        rtc::remote(link, regional, &update)
    );
    let applied = match (a?, b?) {
        (Ok(v), Err(Failure::Conflict(_))) | (Err(Failure::Conflict(_)), Ok(v)) => v,
        _ => anyhow::bail!("RTC update must have a single winner"),
    };
    assert_ne!(applied.revision, old);
    assert!(matches!(
        rtc::remote(link, regional, &update).await?,
        Err(Failure::Conflict(_))
    ));
    let public = rtc::remote(link, regional, &Rtc::Public)
        .await?
        .unwrap()
        .into_json();
    assert_eq!(public["components"]["rtc"]["enabled"], false);
    assert_eq!(public["revision"], applied.revision);
    let caps = rtc::remote_capabilities(link, regional).await?;
    assert!(!caps.enabled && !caps.peer_enabled && !caps.livekit_enabled);
    let admin = rtc::remote(link, regional, &Rtc::Admin)
        .await?
        .unwrap()
        .into_json();
    assert_eq!(admin, applied.into_json());
    sqlx::query("UPDATE privchat_component_config SET settings=jsonb_set(settings,'{apiSecretEnv}',to_jsonb('DATABASE_URL'::text)) WHERE component='rtc'").execute(pool).await?;
    assert!(rtc::remote(link, regional, &Rtc::Public).await.is_err());
    assert!(rtc::remote_capabilities(link, regional).await.is_err());
    let repair = rtc::remote(link, regional, &Rtc::Admin)
        .await?
        .unwrap()
        .into_json();
    assert_eq!(repair["runtimeAvailable"], false);
    assert_eq!(repair["settings"]["apiSecretEnv"], "");
    assert!(rtc::remote(
        link,
        regional,
        &disable(repair["revision"].as_str().unwrap())
    )
    .await?
    .is_ok());
    sqlx::query("DELETE FROM privchat_component_config WHERE component='rtc'")
        .execute(pool)
        .await?;
    Ok(())
}

async fn check_effects(
    pool: &PgPool,
    link: &Remote<'_>,
    regional: bool,
    id: u64,
    owner: i64,
) -> Result<()> {
    use privchat_logic::call_store::effects::{
        remote as effect, Completion::*, Reply, Request::*, Task,
    };
    let subject = id as i64;
    // Keep a single state item due until recovery is checked.
    sqlx::query("UPDATE privchat_call_effects SET next_attempt_at=9223372036854775807 WHERE call_id=$1 AND id<>(SELECT min(id) FROM privchat_call_effects WHERE call_id=$1 AND kind='state')")
 .bind(subject).execute(pool).await?;
    let (a, b) = tokio::join!(effect(link, regional, Poll), effect(link, regional, Poll));
    let old = match (a?, b?) {
        (Reply::Work(lease, Task::State(users)), Reply::Idle)
        | (Reply::Idle, Reply::Work(lease, Task::State(users)))
            if users.contains(&(owner as u64)) =>
        {
            lease
        }
        _ => anyhow::bail!("one live effect lease required"),
    };
    assert!(
        matches!(effect(link,regional,Visible(old,owner as u64)).await?,Reply::Visible(Some(c)) if c.call_id==id && c.state==privchat_protocol::rpc::call::CallState::Ended)
    );
    assert!(matches!(
        effect(link, regional, Visible(old, owner as u64 + 99)).await?,
        Reply::Visible(None)
    ));
    assert!(effect(link, regional, Finish(old, History(1)))
        .await
        .is_err());
    sqlx::query("UPDATE privchat_call_effects SET next_attempt_at=0 WHERE call_id=$1 AND lease_id IS NOT NULL").bind(subject).execute(pool).await?;
    assert!(effect(link, regional, Finish(old, Delivered))
        .await
        .is_err());
    let Reply::Work(new, Task::State(_)) = effect(link, regional, Poll).await? else {
        anyhow::bail!("lost claim not recovered")
    };
    assert!(old != new);
    assert!(effect(link, regional, Finish(old, Delivered))
        .await
        .is_err());
    assert!(matches!(
        effect(link, regional, Finish(new, Retry)).await?,
        Reply::Finished
    ));
    assert!(matches!(effect(link, regional, Poll).await?, Reply::Idle));
    sqlx::query("UPDATE privchat_call_effects SET next_attempt_at=0 WHERE call_id=$1")
        .bind(subject)
        .execute(pool)
        .await?;
    let mut history = false;
    for _ in 0..10 {
        match effect(link, regional, Poll).await? {
            Reply::Work(lease, Task::State(_)) => {
                effect(link, regional, Finish(lease, Delivered)).await?;
            }
            Reply::Work(lease, Task::History(call, kind)) => {
                assert!(!history && kind == 1 && call.call_id == id);
                assert!(effect(link, regional, Finish(lease, Delivered))
                    .await
                    .is_err());
                effect(link, regional, Finish(lease, History(777))).await?;
                assert!(effect(link, regional, Finish(lease, History(778)))
                    .await
                    .is_err());
                history = true;
            }
            Reply::Idle => break,
            _ => anyhow::bail!("unexpected remote call task"),
        }
    }
    let done:bool=sqlx::query_scalar("SELECT history_message_id=777 AND NOT EXISTS (SELECT FROM privchat_call_effects WHERE call_id=$1 AND (NOT completed OR lease_id IS NOT NULL OR lease_boot IS NOT NULL)) FROM privchat_calls WHERE call_id=$1")
 .bind(subject).fetch_one(pool).await?;
    assert!(history && done);
    Ok(())
}

async fn check_media_cleanup(pool: &PgPool, link: &Remote<'_>, id: u64) -> Result<()> {
    use privchat_logic::call_store::effects::{remote as effect, Reply, Request};
    let http = TcpListener::bind("127.0.0.1:0").await?;
    sqlx::query("INSERT INTO privchat_component_config(component,revision,settings) VALUES('rtc','loopback',$1)")
        .bind(serde_json::json!({"enabled":true,"livekitUrl":format!("ws://{}",http.local_addr()?),
        "apiKeyEnv":"PC_FIXTURE_RTC_KEY","apiSecretEnv":"PC_FIXTURE_RTC_SECRET"})).execute(pool).await?;
    sqlx::query("UPDATE privchat_call_effects SET completed=true WHERE call_id=$1 AND kind IN ('state','history')").bind(id as i64).execute(pool).await?;
    for (method, response, done) in [
        ("RemoveParticipant", "{}", false),
        ("RemoveParticipant", r#"{"code":"not_found"}"#, true),
        ("DeleteRoom", r#"{"code":"not_found"}"#, true),
    ] {
        let receive = async {
            let (socket, _) = tokio::time::timeout(Duration::from_secs(5), http.accept()).await??;
            let mut reader = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                anyhow::ensure!(
                    headers.len() < 8192 && reader.read_line(&mut headers).await? > 0,
                    "missing cleanup headers"
                );
            }
            assert!(headers.starts_with(&format!("POST /twirp/livekit.RoomService/{method} ")));
            let fields = headers.to_ascii_lowercase();
            assert!(fields.contains("\r\nauthorization: bearer "));
            let size: usize = fields
                .lines()
                .find_map(|s| s.strip_prefix("content-length: "))
                .unwrap()
                .parse()?;
            assert!(size < 8192);
            let mut data = vec![0; size];
            reader.read_exact(&mut data).await?;
            let body: serde_json::Value = serde_json::from_slice(&data)?;
            assert!(body["room"].as_str().unwrap().ends_with(&format!("-{id}")));
            assert_eq!(body["identity"].is_string(), method == "RemoveParticipant");
            reader.get_mut().write_all(format!("HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",response.len(),response).as_bytes()).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (result, ()) = tokio::try_join!(effect(link, true, Request::Poll), receive)?;
        assert!(matches!(
            (result, done),
            (Reply::Handled, true) | (Reply::Deferred, false)
        ));
        if !done {
            assert_eq!(sqlx::query("UPDATE privchat_call_effects SET next_attempt_at=0 WHERE call_id=$1 AND kind='remove_participant' AND NOT completed AND next_attempt_at>0")
                .bind(id as i64).execute(pool).await?.rows_affected(),1);
        }
    }
    assert!(matches!(
        effect(link, true, Request::Poll).await?,
        Reply::Idle
    ));
    sqlx::query("DELETE FROM privchat_component_config WHERE component='rtc'")
        .execute(pool)
        .await?;
    Ok(())
}
