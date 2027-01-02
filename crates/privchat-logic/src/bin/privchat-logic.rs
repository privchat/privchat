//! Registration and optional publication verification on authenticated msgtrans.
use anyhow::{ensure, Context, Result};
use privchat_internal::{directory::Role, directory_agent::private_key};
use privchat_logic::{
    directory::{Directory, Principal},
    directory_link::{build_listener, ModerationService, PublicationService},
};
use serde::Deserialize;
use std::{collections::HashMap, fs::read_to_string, net::SocketAddr, path::PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    cluster: String,
    bind: SocketAddr,
    projection_bind: Option<SocketAddr>,
    ca: PathBuf,
    certificate: PathBuf,
    key: PathBuf,
    max_inflight: usize,
    peers: Vec<Peer>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Peer {
    fingerprint: String,
    role: Role,
    node: String,
    address: SocketAddr,
    capabilities: i64,
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|v| v == "backfill-media-refs" || v == "backfill-privacy-settings") {
        use clap::Parser;
        return privchat_logic::maintenance::Job::parse().run(None).await;
    }
    if args.len() == 1 && args[0] == "migrate" {
        use sqlx::Connection;
        let url = std::env::var("DATABASE_URL").context("migrate requires DATABASE_URL")?;
        let mut connection = sqlx::PgConnection::connect(&url).await?;
        let applied =
            privchat_logic::migrate::apply_pending(&mut connection, |line| println!("{line}"))
                .await?;
        println!("Applied {} migrations", applied.len());
        return Ok(());
    }
    ensure!(
        args.len() == 3
            && (args[0] == "--directory-only"
                || args[0] == "--publication"
                || args[0] == "--reads")
            && args[1] == "--config-file",
        "usage: privchat-logic migrate | backfill-media-refs | backfill-privacy-settings | privchat-logic (--directory-only | --publication | --reads) --config-file PATH"
    );
    let cfg: Config = serde_json::from_slice(&std::fs::read(&args[2])?)?;
    let mut allowed = HashMap::new();
    for p in cfg.peers {
        let mut pin = [0u8; 32];
        hex::decode_to_slice(p.fingerprint, &mut pin)?;
        ensure!(
            !p.node.is_empty()
                && !p.address.ip().is_unspecified()
                && p.address.port() != 0
                && p.capabilities > 0,
            "invalid directory peer"
        );
        ensure!(
            allowed
                .insert(
                    pin,
                    Principal {
                        role: p.role,
                        node: p.node,
                        address: p.address,
                        capabilities: p.capabilities
                    }
                )
                .is_none(),
            "duplicate peer fingerprint"
        );
    }
    let dir = Directory::connect(&std::env::var("DATABASE_URL")?, cfg.cluster).await?;
    dir.version().await?;
    let channels = std::env::var_os("PRIVCHAT_CHANNEL_DATABASE_URL");
    let commits = std::env::var_os("PRIVCHAT_MESSAGE_COMMIT_DATABASE_URL");
    ensure!(commits.is_none() || channels.is_some(), "message commits require standalone channels");
    ensure!(channels.is_none() || args[0] == "--reads", "standalone channels require --reads");
    let admin_reads = std::env::var_os("PRIVCHAT_ADMIN_READ_DATABASE_URL");
    ensure!(admin_reads.is_none() || args[0] == "--reads", "administrative reads require --reads");
    let history = std::env::var_os("PRIVCHAT_LOGIN_HISTORY_DATABASE_URL");
    ensure!(history.is_none() || args[0] == "--reads", "login history requires --reads");
    let login_writer = std::env::var_os("PRIVCHAT_LOGIN_WRITE_DATABASE_URL");
    ensure!(login_writer.is_none() || history.is_some(), "login writer requires dedicated history");
    let call_settings = std::env::var_os("PRIVCHAT_CALL_PUSH_CONFIG");
    ensure!(call_settings.is_none() || args[0] == "--reads", "call push requires --reads");
    let mutations = std::env::var_os("PRIVCHAT_CALL_MUTATION_DATABASE_URL");
    let effects = std::env::var_os("PRIVCHAT_CALL_EFFECT_DATABASE_URL");
    ensure!(effects.is_none() || mutations.is_some(), "call effects require call mutations");
    let settings_writer = std::env::var_os("PRIVCHAT_RTC_DATABASE_URL");
    ensure!(settings_writer.is_none() || mutations.is_some(), "RTC settings require call mutations");
    let peers = std::env::var_os("PRIVCHAT_CALL_PEER_DATABASE_URL");
    ensure!(peers.is_none() || mutations.is_some(), "call peers require call mutations");
    let rtc = std::env::var_os("PRIVCHAT_CALL_CONFIG");
    ensure!(mutations.is_some() == rtc.is_some() && (mutations.is_none() || args[0] == "--reads"),
        "call mutations require --reads, PRIVCHAT_CALL_CONFIG and PRIVCHAT_CALL_MUTATION_DATABASE_URL");
    let invites = std::env::var_os("PRIVCHAT_CALL_INVITE_DATABASE_URL");
    ensure!(invites.is_none() || mutations.is_some(), "call invitations require call mutations");
    let sweep = std::env::var_os("PRIVCHAT_CALL_SWEEP_DATABASE_URL");
    ensure!(sweep.is_none() || args[0] == "--reads", "call sweep requires --reads");
    let catalog = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_RPC");
    ensure!(catalog.as_ref().is_none_or(|v| v == "1" && args[0] == "--reads"),
        "PRIVCHAT_LOGIC_CATALOG_RPC requires 1 and --reads");
    let contacts = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_CONTACTS");
    ensure!(contacts.as_ref().is_none_or(|v| v == "1" && catalog.is_some() && channels.is_some()
        && std::env::var_os("PRIVCHAT_MODERATION_PLAN_DATABASE_URL").is_none()),
        "PRIVCHAT_LOGIC_CATALOG_CONTACTS requires 1, catalog RPC and standalone channels");
    let block_write = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_BLOCK_WRITE");
    ensure!(block_write.as_ref().is_none_or(|v| v == "1" && contacts.is_some()),
        "PRIVCHAT_LOGIC_CATALOG_BLOCK_WRITE requires direct contact checks");
    let lists = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_CONTACT_LISTS");
    ensure!(lists.as_ref().is_none_or(|v| v == "1" && catalog.is_some() && channels.is_some()
        && std::env::var_os("PRIVCHAT_MODERATION_PLAN_DATABASE_URL").is_none()),
        "PRIVCHAT_LOGIC_CATALOG_CONTACT_LISTS requires 1, catalog RPC and standalone channels");
    let catalog_privacy = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_PRIVACY");
    ensure!(catalog_privacy.as_ref().is_none_or(|v| v == "1" && catalog.is_some() && channels.is_some()
        && std::env::var_os("PRIVCHAT_MODERATION_PLAN_DATABASE_URL").is_none()),
        "PRIVCHAT_LOGIC_CATALOG_PRIVACY requires 1, catalog RPC and standalone channels");
    let catalog_status = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_PUSH_STATUS");
    ensure!(catalog_status.as_ref().is_none_or(|v| v == "1" && catalog.is_some() && channels.is_some()
        && std::env::var_os("PRIVCHAT_MODERATION_PLAN_DATABASE_URL").is_none()),
        "PRIVCHAT_LOGIC_CATALOG_PUSH_STATUS requires 1, catalog RPC and standalone channels");
    let catalog_push = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_PUSH");
    ensure!(catalog_push.as_ref().is_none_or(|v| v == "1" && catalog.is_some() && channels.is_some()
        && std::env::var_os("PRIVCHAT_MODERATION_PLAN_DATABASE_URL").is_none()),
        "PRIVCHAT_LOGIC_CATALOG_PUSH requires 1, catalog RPC and standalone channels");
    let privacy_write = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_PRIVACY_WRITE");
    ensure!(privacy_write.as_ref().is_none_or(|v| v == "1" && catalog_privacy.is_some() && commits.is_some()),
        "PRIVCHAT_LOGIC_CATALOG_PRIVACY_WRITE requires privacy reads and standalone message commits");
    let call_register = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_CALL_REGISTER");
    let call_unregister = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_CALL_UNREGISTER");
    ensure!(call_unregister.as_ref().is_none_or(|v| v == "1" && catalog_status.is_some()),
        "PRIVCHAT_LOGIC_CATALOG_CALL_UNREGISTER requires direct push status");
    ensure!(call_register.as_ref().is_none_or(|v| v == "1" && call_unregister.is_some() && rtc.is_some() && call_settings.is_some()),
        "PRIVCHAT_LOGIC_CATALOG_CALL_REGISTER requires call unregister, RTC and a local push provider");
    let registration = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_PUSH_UPDATE");
    ensure!(registration.as_ref().is_none_or(|v| v == "1" && catalog_status.is_some() && commits.is_some()),
        "PRIVCHAT_LOGIC_CATALOG_PUSH_UPDATE requires direct status and standalone message commits");
    let push_write = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_PUSH_WRITE");
    ensure!(push_write.as_ref().is_none_or(|v| v == "1" && catalog_push.is_some() && commits.is_some()),
        "PRIVCHAT_LOGIC_CATALOG_PUSH_WRITE requires push reads and standalone message commits");
    let catalog_rtc = std::env::var_os("PRIVCHAT_LOGIC_CATALOG_RTC");
    ensure!(catalog_rtc.as_ref().is_none_or(|v| v == "1" && catalog.is_some() && rtc.is_some()),
        "PRIVCHAT_LOGIC_CATALOG_RTC requires 1, catalog RPC and call configuration");
    let moderation = if args[0] == "--reads" {
        let mut service =
            ModerationService::connect(&std::env::var("PRIVCHAT_MODERATION_DATABASE_URL")?).await?;
        if std::env::var_os("PRIVCHAT_MODERATION_PLAN_DATABASE_URL").is_some() {
            service = service
                .with_planner(&std::env::var("PRIVCHAT_MODERATION_PLAN_DATABASE_URL")?)
                .await?;
        }
        if channels.is_some() {
            service = service.with_channels(&std::env::var("PRIVCHAT_CHANNEL_DATABASE_URL")?).await?;
        }
        if commits.is_some() {
            service = service.with_message_commits(&std::env::var("PRIVCHAT_MESSAGE_COMMIT_DATABASE_URL")?).await?;
        }
        if admin_reads.is_some() {
            service = service.with_admin_reads(&std::env::var("PRIVCHAT_ADMIN_READ_DATABASE_URL")?).await?;
        }
        if history.is_some() {
            service = service.with_history(&std::env::var("PRIVCHAT_LOGIN_HISTORY_DATABASE_URL")?).await?;
        }
        if login_writer.is_some() {
            service = service.with_login_writer(&std::env::var("PRIVCHAT_LOGIN_WRITE_DATABASE_URL")?).await?;
        }
        if let Some(path) = rtc {
            let config = serde_json::from_slice(&std::fs::read(path)?)?;
            service = service.with_call_mutations(&std::env::var("PRIVCHAT_CALL_MUTATION_DATABASE_URL")?, config).await?;
        }
        if effects.is_some() {
            service = service.with_call_effects(&std::env::var("PRIVCHAT_CALL_EFFECT_DATABASE_URL")?).await?;
        }
        if settings_writer.is_some() {
            service = service.with_rtc_settings(&std::env::var("PRIVCHAT_RTC_DATABASE_URL")?).await?;
        }
        if peers.is_some() {
            service = service.with_call_peers(&std::env::var("PRIVCHAT_CALL_PEER_DATABASE_URL")?).await?;
        }
        if invites.is_some() {
            service = service.with_call_invites(&std::env::var("PRIVCHAT_CALL_INVITE_DATABASE_URL")?).await?;
        }
        if sweep.is_some() {
            service = service.with_call_sweep(&std::env::var("PRIVCHAT_CALL_SWEEP_DATABASE_URL")?).await?;
        }
        if let Some(path) = call_settings {
            use privchat_logic::call_push::provider::{CallHttpPushProvider, PushConfig};
            let cfg: PushConfig = serde_json::from_slice(&std::fs::read(path)?)?;
            service = service.with_call_provider(std::sync::Arc::new(CallHttpPushProvider::from_config(&cfg)?))?;
        }
        if catalog.is_some() { service = service.with_catalog()?; }
        if catalog_status.is_some() { service = service.with_catalog_status().await?; }
        if catalog_push.is_some() { service = service.with_catalog_push()?; }
        if call_unregister.is_some() { service = service.with_catalog_call_unregister()?; }
        if call_register.is_some() { service = service.with_catalog_call_register()?; }
        if registration.is_some() { service = service.with_catalog_registration()?; }
        if push_write.is_some() { service = service.with_catalog_push_write()?; }
        if lists.is_some() { service = service.with_catalog_lists().await?; }
        if contacts.is_some() { service = service.with_catalog_contacts().await?; }
        if block_write.is_some() { service = service.with_catalog_block_write()?; }
        if catalog_privacy.is_some() { service = service.with_catalog_privacy()?; }
        if privacy_write.is_some() { service = service.with_catalog_privacy_write()?; }
        if catalog_rtc.is_some() { service = service.with_catalog_rtc().await?; }
        Some(service)
    } else {
        None
    };
    let publication = if args[0] == "--publication"
        || (args[0] == "--reads" && std::env::var_os("PRIVCHAT_PUBLICATION_DATABASE_URL").is_some())
    {
        let mut service =
            PublicationService::connect(&std::env::var("PRIVCHAT_PUBLICATION_DATABASE_URL")?)
                .await?;
        if std::env::var_os("PRIVCHAT_PUBLICATION_WRITE_DATABASE_URL").is_some() {
            service = service
                .with_writer(&std::env::var("PRIVCHAT_PUBLICATION_WRITE_DATABASE_URL")?)
                .await?;
        }
        Some(service)
    } else {
        None
    };
    let projector = if let Some(addr) = cfg.projection_bind {
        ensure!(
            args[0] == "--reads" && addr != cfg.bind,
            "projection requires --reads and a separate bind"
        );
        let service = privchat_logic::remote_projection::Service::connect(&std::env::var(
            "PRIVCHAT_PROJECTION_DATABASE_URL",
        )?)
        .await?;
        Some((addr, service))
    } else {
        None
    };
    privchat_logic::directory_link::verify_application_pools(
        &dir,
        moderation.as_ref(),
        publication.as_ref(),
        projector.as_ref().map(|(_, service)| service),
    ).await?;
    let projection = if let Some((addr, service)) = projector {
        let mut voters = allowed.clone();
        voters.retain(|_, p| p.role == Role::Msg);
        Some(
            build_listener(
                dir.clone(),
                addr,
                &read_to_string(&cfg.certificate)?,
                &private_key(&cfg.key)?,
                &read_to_string(&cfg.ca)?,
                voters,
                cfg.max_inflight.min(16),
                None,
                None,
                Some(service),
            )
            .await?,
        )
    } else {
        None
    };
    let server = build_listener(
        dir,
        cfg.bind,
        &read_to_string(cfg.certificate)?,
        &private_key(&cfg.key)?,
        &read_to_string(cfg.ca)?,
        allowed,
        cfg.max_inflight,
        publication,
        moderation,
        None,
    )
    .await?;
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let stop = async {
        #[cfg(unix)]
        tokio::select! {_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{}}
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
    };
    let project = async {
        match &projection {
            Some(p) => p.serve().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        result=server.serve()=>result?,
        result=project=>result?,
        _=stop=>{ if let Some(p)=&projection {p.shutdown().await;} server.shutdown().await; }
    }
    Ok(())
}
