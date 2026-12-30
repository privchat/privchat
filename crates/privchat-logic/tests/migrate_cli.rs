#![cfg(feature = "directory-link")]

use std::process::Command;

#[test]
fn migration_requires_explicit_database_and_no_service_arguments() {
    for (args, expected) in [
        (vec!["migrate"], "migrate requires DATABASE_URL"),
        (vec!["migrate", "--config-file", "unused"], "usage:"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_privchat-logic"))
            .args(args)
            .env_remove("DATABASE_URL")
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
#[ignore = "requires a disposable PostgreSQL database in PRIVCHAT_TEST_DIRECTORY_URL"]
fn split_migration_is_repeatable() {
    let url = std::env::var("PRIVCHAT_TEST_DIRECTORY_URL").unwrap();
    for attempt in 0..2 {
        let output = Command::new(env!("CARGO_BIN_EXE_privchat-logic"))
            .arg("migrate")
            .env("DATABASE_URL", &url)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if attempt == 1 {
            assert!(String::from_utf8_lossy(&output.stdout).ends_with("Applied 0 migrations\n"));
        }
    }
}
