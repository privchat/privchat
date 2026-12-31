pub use privchat_logic::call_store::config::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_turn_defaults_false_and_stun_is_optional() {
        let config: CallConfig = toml::from_str("enabled=true\n[peer]\nenabled=true\n").unwrap();
        assert!(!config.peer.allow_turn);
        config.validate().unwrap();
        let mut stun = config.clone();
        stun.peer.stun_urls = vec!["stun:stun.example.invalid:3478".into()];
        stun.validate().unwrap();
        stun.peer.stun_urls = vec!["turn:relay.example.invalid:3478".into()];
        assert!(
            stun.validate().is_err(),
            "STUN slot must never leak a TURN URL"
        );
    }

    #[test]
    fn allow_turn_requires_urls_and_valid_ttl_only_when_enabled() {
        let mut config = CallConfig {
            enabled: true,
            ..Default::default()
        };
        config.peer.enabled = true;
        config.peer.turn_urls = vec!["not-used-while-disabled".into()];
        config.peer.credential_ttl_seconds = 0;
        config.validate().unwrap();
        config.peer.allow_turn = true;
        assert!(config.validate().is_err());
        config.peer.turn_urls.clear();
        config.peer.credential_ttl_seconds = 600;
        assert!(config.validate().is_err());
        config.peer.turn_urls = vec!["turn:relay.example.invalid:3478?transport=udp".into()];
        config.validate().unwrap();
    }

    #[test]
    fn generated_config_keeps_turn_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        crate::config::generate_config_with_tls(path.to_str().unwrap()).unwrap();
        let mut config = crate::config::ServerConfig::from_toml_file(&path)
            .unwrap()
            .call;
        assert!(!config.peer.allow_turn);
        assert!(config.peer.turn_urls.is_empty());
        config.enabled = true;
        config.peer.enabled = true;
        config.validate().unwrap();
    }

    #[tokio::test]
    async fn startup_without_turn_secret_and_enabled_turn_fails_closed() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused_call_config_test")
            .unwrap();
        let mut config = CallConfig {
            enabled: true,
            ..Default::default()
        };
        config.peer.enabled = true;
        config.peer.turn_secret_env =
            format!("UNSET_CALL_TURN_TEST_{}", uuid::Uuid::new_v4().simple());
        assert!(
            super::super::call_service::CallService::from_environment(pool.clone(), config.clone())
                .unwrap()
                .capabilities()
                .peer_enabled
        );
        config.peer.allow_turn = true;
        config.peer.turn_urls = vec!["turn:relay.example.invalid:3478".into()];
        assert!(super::super::call_service::CallService::from_environment(
            pool.clone(),
            config.clone()
        )
        .is_err());
        assert!(super::super::call_service::CallService::with_peer_secret(
            pool.clone(),
            config.clone(),
            None,
            Some("short".into())
        )
        .is_err());
        assert!(super::super::call_service::CallService::with_peer_secret(
            pool,
            config,
            None,
            Some("isolated-test-secret".into())
        )
        .is_ok());
    }
}
