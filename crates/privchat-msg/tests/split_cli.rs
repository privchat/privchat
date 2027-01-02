#![cfg(feature = "embedded-server")]

use std::{fs, process::Command};

#[test]
fn split_init_runs_without_a_server_or_database() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_privchat-msg"));
    cmd.current_dir(dir.path())
        .env("PRIVCHAT_RAFT_CONFIG", "missing.toml")
        .env("DATABASE_URL", "not-a-database")
        .args(["generate-config", "config.toml"]);
    assert!(cmd.status()?.success());
    let config = dir.path().join("config.toml");
    let first = fs::read_to_string(&config)?;
    assert!(!first.contains("CHANGE_ME"));
    let cfg: toml::Value = toml::from_str(&first)?;
    let key = dir.path().join(cfg["gateway"]["tls"]["key"].as_str().unwrap());
    let original = fs::read(&key)?;
    assert!(!original.is_empty());
    assert!(cmd.status()?.success());
    assert_ne!(first, fs::read_to_string(config)?);
    assert_eq!(original, fs::read(key)?);
    let rejected = Command::new(env!("CARGO_BIN_EXE_privchat-msg"))
        .current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .arg("migrate")
        .output()?;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("privchat-logic migrate"));
    Ok(())
}
