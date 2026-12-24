use anyhow::{ensure, Result};
use privchat::{cli::Cli, config::ServerConfig, logging, ChatServer};
#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    ensure!(
        cli.command.is_none(),
        "use privchat for administrative commands"
    );
    logging::init_logging(
        &cli.get_log_level().unwrap_or_else(|| "info".into()),
        None,
        None,
        cli.quiet,
        7,
    )?;
    let cfg = ServerConfig::load(&cli)?;
    let bind = std::env::var("PRIVCHAT_MSG_BIND")?;
    let gates = serde_json::from_str(&std::env::var("PRIVCHAT_GATE_KEYS")?)?;
    ensure!(
        std::env::var("PRIVCHAT_CLUSTER_MODE").unwrap_or_else(|_| "single".into()) == "single",
        "split deployment requires single Msg"
    );
    ChatServer::new(cfg).await?.run_msg(bind, gates).await?;
    Ok(())
}
