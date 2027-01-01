mod region;
use anyhow::Result;
#[cfg(test)]
use anyhow::ensure;
use privchat::{cli::Cli, config::ServerConfig, logging, ChatServer};
use privchat_msg::deployment::{Deployment, Mode, Startup};
#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match &cli.command {
        Some(privchat::cli::Commands::GenerateConfig { path }) => {
            return privchat::config::generate_config_with_tls(path);
        }
        Some(privchat::cli::Commands::Migrate) => {
            anyhow::bail!("use privchat-logic migrate for split deployments");
        }
        Some(_) => anyhow::bail!("use privchat for administrative commands"),
        None => {}
    }
    let file = std::env::var_os("PRIVCHAT_RAFT_CONFIG").map(std::path::PathBuf::from);
    let raft = file.is_some();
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
    Deployment::load(file.as_deref())?
        .run(
            |Startup {
                 bind,
                 gates,
                 directory,
                 mode,
             }| async move {
                match mode {
                    Mode::Regional(regional) => {
                        region::run(regional, cfg, bind, gates, directory).await
                    }
                    Mode::Standalone(single) => ChatServer::new(cfg)
                        .await?
                        .with_msg_listener(privchat_msg::gate::Listener::default())
                        .with_standalone_login(single.history, single.login_writer)
                        .await?
                        .with_standalone_message_writer(single.message_writer)?
                        .with_standalone_channels(single.channels)
                        .await?
                        .with_standalone_admin_reads(single.admin)?
                        .with_msg_directory(directory)
                        .run_msg(bind, gates)
                        .await
                        .map_err(Into::into),
                }
            },
        )
        .await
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
        privchat_msg::deployment::Regional {
            config: toml::from_str(&std::fs::read_to_string(std::env::var(
                "PRIVCHAT_RAFT_CONFIG",
            )?)?)?,
            projection: None,
            routed: false,
        },
        config,
        std::env::var("PRIVCHAT_MSG_BIND")?,
        serde_json::from_str(&std::env::var("PRIVCHAT_GATE_KEYS")?)?,
        None,
    )
    .await
}
