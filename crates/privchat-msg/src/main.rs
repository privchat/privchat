#[cfg(test)]
mod region;
#[cfg(test)]
use anyhow::ensure;
use anyhow::Result;
use privchat::{cli::Cli, config::ServerConfig, logging};
use privchat_msg::deployment::Deployment;
#[cfg(test)]
use privchat_msg::deployment::{Mode, Startup};
#[cfg(not(test))]
use privchat_msg::voter;
#[cfg(test)]
use region::voter;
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
        .run(|startup| voter::application::launch(startup, cfg))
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
    voter::application::launch(
        Startup {
            mode: Mode::Regional(privchat_msg::deployment::Regional {
                config: toml::from_str(&std::fs::read_to_string(std::env::var(
                    "PRIVCHAT_RAFT_CONFIG",
                )?)?)?,
                projection: None,
                routed: false,
            }),
            bind: std::env::var("PRIVCHAT_MSG_BIND")?,
            gates: serde_json::from_str(&std::env::var("PRIVCHAT_GATE_KEYS")?)?,
            directory: None,
        },
        config,
    )
    .await
}
