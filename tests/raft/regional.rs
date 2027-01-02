//! Cross-role tests compile the production runtime with test-only WAL fault hooks.
mod region;
use anyhow::{ensure, Result};
use privchat::config::ServerConfig;
use privchat_msg::deployment::{Mode, Startup};
use region::voter;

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
