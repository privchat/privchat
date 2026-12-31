mod region;
use anyhow::{ensure, Result};
use privchat::{cli::Cli, config::ServerConfig, logging, ChatServer};
#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    ensure!(
        cli.command.is_none(),
        "use privchat for administrative commands"
    );
    let raft = std::env::var_os("PRIVCHAT_RAFT_CONFIG").is_some();
    match std::env::var("PRIVCHAT_RAFT_LOGIN_NOTICES") {
        Ok(value) if value == "0" || (value == "1" && raft) => (),
        Err(std::env::VarError::NotPresent) => (),
        _ => anyhow::bail!("PRIVCHAT_RAFT_LOGIN_NOTICES requires 0 or 1 with regional Msg"),
    }
    let level = cli.get_log_level().unwrap_or_else(|| "info".into());
    let _stdout = if raft {
        Some(logging::init_raft_logging(&level, cli.quiet))
    } else {
        logging::init_logging(&level, None, None, cli.quiet, 7)?;
        None
    };
    let _timing = (raft && std::env::var("PRIVCHAT_SUBMIT_TIMING").as_deref() == Ok("1"))
        .then(privchat_internal::timing::start);
    let cfg = ServerConfig::load(&cli)?;
    let bind = std::env::var("PRIVCHAT_MSG_BIND")?;
    let gates = serde_json::from_str(&std::env::var("PRIVCHAT_GATE_KEYS")?)?;
    ensure!(
        std::env::var("PRIVCHAT_CLUSTER_MODE").unwrap_or_else(|_| "single".into()) == "single",
        "native Msg uses single-writer mode, incompatible with Redis multi"
    );
    use privchat_internal::{
        directory::Role,
        directory_agent::{Agent, Settings},
    };
    let file = raft
        .then(|| std::env::var("PRIVCHAT_RAFT_CONFIG"))
        .transpose()?;
    let (moderation, plans) = match std::env::var("PRIVCHAT_REMOTE_MODERATION") {
        Ok(v) if v == "plan" => (true, true),
        Ok(v) if v == "1" => (true, false),
        Ok(v) if v == "0" => (false, false),
        Err(std::env::VarError::NotPresent) => (false, false),
        _ => anyhow::bail!("PRIVCHAT_REMOTE_MODERATION must be 0, 1 or plan"),
    };
    let settings = Settings::from_env()?;
    let routed_directory = match std::env::var("PRIVCHAT_DIRECTORY_ROUTED") {
        Ok(v) if v == "1" => true,
        Ok(v) if v == "0" => false,
        Err(std::env::VarError::NotPresent) => false,
        _ => anyhow::bail!("PRIVCHAT_DIRECTORY_ROUTED must be 0 or 1"),
    };
    ensure!(!routed_directory || (raft && settings.is_some()),
        "routed discovery requires registered Raft Msg");
    ensure!(
        !moderation || (raft && settings.is_some()),
        "remote moderation requires registered Raft Msg"
    );
    let history = match std::env::var("PRIVCHAT_REMOTE_LOGIN_HISTORY") {
        Ok(v) if v == "1" => true,
        Ok(v) if v == "0" => false,
        Err(std::env::VarError::NotPresent) => false,
        _ => anyhow::bail!("PRIVCHAT_REMOTE_LOGIN_HISTORY must be 0 or 1"),
    };
    ensure!(
        !history || (!raft && settings.is_some()),
        "standalone login history requires registered single Msg"
    );
    let write_login = match std::env::var("PRIVCHAT_REMOTE_LOGIN_WRITE") {
        Ok(v) if v == "1" => true,
        Ok(v) if v == "0" => false,
        Err(std::env::VarError::NotPresent) => false,
        _ => anyhow::bail!("PRIVCHAT_REMOTE_LOGIN_WRITE must be 0 or 1"),
    };
    ensure!(!write_login || history, "remote login writes require standalone login history");
    let admin_reads = match std::env::var("PRIVCHAT_REMOTE_ADMIN_READS") {
        Ok(v) if v == "1" => true,
        Ok(v) if v == "0" => false,
        Err(std::env::VarError::NotPresent) => false,
        _ => anyhow::bail!("PRIVCHAT_REMOTE_ADMIN_READS must be 0 or 1"),
    };
    ensure!(!admin_reads || (!raft && settings.is_some()),
        "standalone admin reads require registered single Msg");
    let channels = match std::env::var("PRIVCHAT_REMOTE_CHANNELS") {
        Ok(v) if v == "1" => true,
        Ok(v) if v == "0" => false,
        Err(std::env::VarError::NotPresent) => false,
        _ => anyhow::bail!("PRIVCHAT_REMOTE_CHANNELS must be 0 or 1"),
    };
    ensure!(!channels || (!raft && settings.is_some()),
        "standalone channels require registered single Msg");
    for key in ["PRIVCHAT_REMOTE_CALL_SWEEP", "PRIVCHAT_REMOTE_CALL_READS", "PRIVCHAT_REMOTE_CALL_INVITES", "PRIVCHAT_REMOTE_CALL_MUTATIONS", "PRIVCHAT_REMOTE_CALL_PEER", "PRIVCHAT_REMOTE_RTC", "PRIVCHAT_REMOTE_CALL_EFFECTS"] {
        match std::env::var(key) {
            Ok(v) if v == "1" => ensure!(
                channels || plans,
                "{key} requires a standalone channel writer or regional planner"
            ),
            Ok(v) if v == "0" => (),
            Err(std::env::VarError::NotPresent) => (),
            _ => anyhow::bail!("{key} must be 0 or 1"),
        }
    }
    let remote_commits = match std::env::var("PRIVCHAT_REMOTE_MESSAGE_COMMIT") {
        Ok(v) if v == "1" => true,
        Ok(v) if v == "0" => false,
        Err(std::env::VarError::NotPresent) => false,
        _ => anyhow::bail!("PRIVCHAT_REMOTE_MESSAGE_COMMIT must be 0 or 1"),
    };
    ensure!(!remote_commits || channels, "remote message commits require registered standalone channels");
    let mut channel_view = None;
    let mut admin_view = None;
    let mut history_view = None;
    let mut writer = None;
    let projection_seeds = std::env::var_os("PRIVCHAT_PROJECTION_SEEDS");
    ensure!(
        projection_seeds.is_none() || (raft && settings.is_some()),
        "remote projection requires registered Raft Msg"
    );
    let mut projection = None;
    let mut directory = None;
    let agent = settings
        .map(|settings| -> Result<_> {
            let mut endpoint = bind.parse()?;
            if let Some(file) = &file {
                let regional: privchat_msg::config::Config =
                    toml::from_str(&std::fs::read_to_string(file)?)?;
                ensure!(
                    regional.cluster == settings.cluster
                        && settings.node == regional.node_id.to_string(),
                    "directory identity does not match Raft voter"
                );
                if routed_directory {
                    let peer = regional.peers.iter().find(|p| p.id == regional.node_id && p.routed)
                        .ok_or_else(|| anyhow::anyhow!("missing local routed ingress"))?;
                    endpoint = peer.ingress.as_deref()
                        .ok_or_else(|| anyhow::anyhow!("missing ingress address"))?.parse()?;
                }
            }
            let agent = Agent::start(settings.clone(), Role::Msg, Some(endpoint))?;
            if history || admin_reads || channels {
                let mut reads = agent.view();
                reads.enable_moderation(&settings)?;
                if write_login {
                    writer = Some((settings.cluster.clone(), settings.node.clone()));
                }
                if channels {
                    channel_view = Some((reads.clone(), settings.cluster.clone(), settings.node.clone()));
                }
                if admin_reads {
                    admin_view = Some(reads.clone());
                }
                if history {
                    history_view = Some(reads);
                }
            }
            let mut view = agent.view();
            if plans {
                view.enable_moderation_plans(&settings)?;
            } else if moderation {
                view.enable_moderation(&settings)?;
            }
            if let Some(raw) = projection_seeds {
                let seeds = serde_json::from_str(
                    &raw.into_string()
                        .map_err(|_| anyhow::anyhow!("invalid projection seeds"))?,
                )?;
                projection = Some(privchat_internal::remote_projection::Remote::new(
                    view.clone(),
                    &settings,
                    seeds,
                )?);
            }
            directory = Some(view);
            Ok(agent)
        })
        .transpose()?;
    let result = if let Some(file) = file {
        region::run(file, cfg, bind, gates, directory, projection).await
    } else {
        ChatServer::new(cfg)
            .await?
            .with_standalone_login(history_view, writer).await?
            .with_standalone_message_writer(if remote_commits {
                Some(channel_view.as_ref().ok_or_else(|| anyhow::anyhow!("missing message writer"))?.0.clone())
            } else { None })?
            .with_standalone_channels(channel_view).await?
            .with_standalone_admin_reads(admin_view)?
            .with_msg_directory(directory)
            .run_msg(bind, gates)
            .await
            .map_err(Into::into)
    };
    if let Some(agent) = agent {
        agent.shutdown().await;
    }
    result
}

// Only the test executable has an injectable group partition. No production
// binary accepts a fault-control path or polls the fixture directory.
#[cfg(test)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "subprocess of the isolated SDK membership fixture"]
async fn partition_fixture_node() -> Result<()> {
    if std::env::var("PRIVCHAT_PARTITION_FIXTURE").as_deref() != Ok("1") {
        return Ok(());
    }
    let mut config = ServerConfig::from_toml_file("config.toml")?;
    config.merge_from_env()?;
    ensure!(
        config
            .database_url
            .starts_with("postgres://fixture@127.0.0.1:"),
        "expected local fixture database"
    );
    region::run(
        std::env::var("PRIVCHAT_RAFT_CONFIG")?,
        config,
        std::env::var("PRIVCHAT_MSG_BIND")?,
        serde_json::from_str(&std::env::var("PRIVCHAT_GATE_KEYS")?)?,
        None,
        None,
    )
    .await
}
