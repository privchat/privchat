//! Resolve a single Msg boot before registering it. Discovery and the voter
//! consume the same validated configuration, including the local ingress.
use crate::config::Config;
use anyhow::{ensure, Context, Result};
use privchat_internal::{
    directory::Role,
    directory_agent::{Agent, Settings, View},
    remote_projection::Remote,
};
use std::{collections::HashMap, future::Future, net::SocketAddr, path::Path};

pub struct Regional {
    pub config: Config,
    pub routed: bool,
    pub projection: Option<Remote>,
}

pub use privchat_internal::msg_application::Standalone;

pub enum Mode {
    Standalone(Standalone),
    Regional(Regional),
}

pub struct Startup {
    pub bind: String,
    pub gates: HashMap<String, String>,
    pub directory: Option<View>,
    pub mode: Mode,
}

#[derive(Default)]
struct Services {
    routed: bool,
    moderation: bool,
    plans: bool,
    history: bool,
    write_login: bool,
    admin: bool,
    channels: bool,
    commits: bool,
    projection: Option<Vec<SocketAddr>>,
}

impl Services {
    fn read(get: impl Fn(&str) -> Result<Option<String>>) -> Result<Self> {
        let flag = |key: &str| -> Result<bool> {
            match get(key)?.as_deref() {
                Some("1") => Ok(true),
                Some("0") | None => Ok(false),
                _ => anyhow::bail!("{key} must be 0 or 1"),
            }
        };
        let (moderation, plans) = match get("PRIVCHAT_REMOTE_MODERATION")?.as_deref() {
            Some("plan") => (true, true),
            Some("1") => (true, false),
            Some("0") | None => (false, false),
            _ => anyhow::bail!("PRIVCHAT_REMOTE_MODERATION must be 0, 1 or plan"),
        };
        let channels = flag("PRIVCHAT_REMOTE_CHANNELS")?;
        for key in [
            "PRIVCHAT_REMOTE_CALL_PUSH",
            "PRIVCHAT_REMOTE_CALL_SWEEP",
            "PRIVCHAT_REMOTE_CALL_READS",
            "PRIVCHAT_REMOTE_CALL_INVITES",
            "PRIVCHAT_REMOTE_CALL_MUTATIONS",
            "PRIVCHAT_REMOTE_CALL_PEER",
            "PRIVCHAT_REMOTE_RTC",
            "PRIVCHAT_REMOTE_CALL_EFFECTS",
        ] {
            ensure!(
                get(key)?.is_none(),
                "remove {key}; call ownership follows the configured Logic writer"
            );
        }
        Ok(Self {
            routed: flag("PRIVCHAT_DIRECTORY_ROUTED")?,
            moderation,
            plans,
            channels,
            history: flag("PRIVCHAT_REMOTE_LOGIN_HISTORY")?,
            write_login: flag("PRIVCHAT_REMOTE_LOGIN_WRITE")?,
            admin: flag("PRIVCHAT_REMOTE_ADMIN_READS")?,
            commits: flag("PRIVCHAT_REMOTE_MESSAGE_COMMIT")?,
            projection: get("PRIVCHAT_PROJECTION_SEEDS")?
                .map(|v| serde_json::from_str(&v))
                .transpose()?,
        })
    }

    fn validate(&self, raft: bool, registered: bool) -> Result<()> {
        let regional = raft && registered;
        let single = !raft && registered;
        ensure!(
            !self.routed || regional,
            "routed discovery requires registered Raft Msg"
        );
        ensure!(
            !self.moderation || regional,
            "remote moderation requires registered Raft Msg"
        );
        ensure!(
            !self.history || single,
            "standalone login history requires registered single Msg"
        );
        ensure!(
            !self.write_login || self.history,
            "remote login writes require standalone login history"
        );
        ensure!(
            !self.admin || single,
            "standalone admin reads require registered single Msg"
        );
        ensure!(
            !self.channels || single,
            "standalone channels require registered single Msg"
        );
        ensure!(
            !self.commits || self.channels,
            "remote message commits require registered standalone channels"
        );
        if let Some(seeds) = &self.projection {
            ensure!(regional, "remote projection requires registered Raft Msg");
            ensure!(
                !seeds.is_empty()
                    && seeds
                        .iter()
                        .all(|a| a.port() != 0 && !a.ip().is_unspecified()),
                "invalid projection seeds"
            );
        }
        Ok(())
    }
}

fn voter(
    path: &Path,
    bind: &str,
    identity: Option<(&str, &str)>,
    routed: bool,
) -> Result<(Config, SocketAddr)> {
    let mut config: Config = toml::from_str(&std::fs::read_to_string(path)?)?;
    config.validate(bind)?;
    if let Some((cluster, node)) = identity {
        ensure!(
            config.cluster == cluster && node == config.node_id.to_string(),
            "directory identity does not match Raft voter"
        );
    }
    let endpoint = if routed {
        config
            .peers
            .iter()
            .find(|p| p.id == config.node_id && p.routed)
            .context("missing local routed ingress")?
            .ingress
            .as_deref()
            .context("missing ingress address")?
            .parse()?
    } else {
        bind.parse()?
    };
    Ok((config, endpoint))
}

pub struct Deployment {
    bind: String,
    gates: HashMap<String, String>,
    config: Option<Config>,
    registration: Option<(Settings, SocketAddr)>,
    services: Services,
}

impl Deployment {
    pub fn load(file: Option<&Path>) -> Result<Self> {
        let bind = std::env::var("PRIVCHAT_MSG_BIND")?;
        let gates: HashMap<String, String> =
            serde_json::from_str(&std::env::var("PRIVCHAT_GATE_KEYS")?)?;
        ensure!(
            !gates.is_empty()
                && gates
                    .iter()
                    .all(|(id, key)| (1..=128).contains(&id.len()) && key.len() >= 32),
            "require named Gate credentials of at least 32 bytes"
        );
        ensure!(
            std::env::var("PRIVCHAT_CLUSTER_MODE").unwrap_or_else(|_| "single".into()) == "single",
            "native Msg uses single-writer mode, incompatible with Redis multi"
        );
        let settings = Settings::from_env()?;
        let services = Services::read(|key| {
            std::env::var_os(key)
                .map(|v| {
                    v.into_string()
                        .map_err(|_| anyhow::anyhow!("invalid {key}"))
                })
                .transpose()
        })?;
        services.validate(file.is_some(), settings.is_some())?;
        let (config, registration) = if let Some(path) = file {
            let identity = settings
                .as_ref()
                .map(|s| (s.cluster.as_str(), s.node.as_str()));
            let (config, endpoint) = voter(path, &bind, identity, services.routed)?;
            (Some(config), settings.map(|s| (s, endpoint)))
        } else {
            (
                None,
                settings
                    .map(|settings| bind.parse().map(|endpoint| (settings, endpoint)))
                    .transpose()?,
            )
        };
        Ok(Self {
            bind,
            gates,
            config,
            registration,
            services,
        })
    }

    pub async fn run<F: Future<Output = Result<()>>>(
        self,
        launch: impl FnOnce(Startup) -> F,
    ) -> Result<()> {
        let Self {
            bind,
            gates,
            config,
            registration,
            services,
        } = self;
        let agent = registration
            .as_ref()
            .map(|(settings, address)| Agent::start(settings.clone(), Role::Msg, Some(*address)))
            .transpose()?;
        // All adapter and service errors go through the same shutdown path.
        let result = async {
            let mut directory = agent.as_ref().map(Agent::view);
            let mut standalone = Standalone::default();
            let mut projection = None;
            if let (Some((settings, _)), Some(view)) = (registration, directory.as_mut()) {
                if services.history || services.admin || services.channels {
                    let mut reads = view.clone();
                    reads.enable_moderation(&settings)?;
                    if services.write_login {
                        standalone.login_writer =
                            Some((settings.cluster.clone(), settings.node.clone()));
                    }
                    if services.channels {
                        standalone.channels = Some((
                            reads.clone(),
                            settings.cluster.clone(),
                            settings.node.clone(),
                        ));
                    }
                    standalone.message_writer = services.commits.then(|| reads.clone());
                    standalone.admin = services.admin.then(|| reads.clone());
                    standalone.history = services.history.then_some(reads);
                }
                if services.plans {
                    view.enable_moderation_plans(&settings)?;
                } else if services.moderation {
                    view.enable_moderation(&settings)?;
                }
                if let Some(seeds) = services.projection {
                    projection = Some(Remote::new(view.clone(), &settings, seeds)?);
                }
            }
            let mode = match config {
                Some(config) => Mode::Regional(Regional {
                    config,
                    projection,
                    routed: services.routed,
                }),
                None => Mode::Standalone(standalone),
            };
            launch(Startup {
                bind,
                gates,
                directory,
                mode,
            })
            .await
        }
        .await;
        if let Some(agent) = agent {
            agent.shutdown().await;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_service_dependencies() {
        let read = |flags: &[(&str, &str)]| {
            Services::read(|key| {
                Ok(flags
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string()))
            })
        };
        let single = read(&[
            ("PRIVCHAT_REMOTE_CHANNELS", "1"),
            ("PRIVCHAT_REMOTE_MESSAGE_COMMIT", "1"),
            ("PRIVCHAT_REMOTE_LOGIN_HISTORY", "1"),
            ("PRIVCHAT_REMOTE_LOGIN_WRITE", "1"),
        ])
        .unwrap();
        single.validate(false, true).unwrap();
        assert!(single.validate(true, true).is_err());
        for key in [
            "PRIVCHAT_REMOTE_MESSAGE_COMMIT",
            "PRIVCHAT_REMOTE_LOGIN_WRITE",
        ] {
            assert!(read(&[(key, "1")]).unwrap().validate(false, true).is_err());
        }
        assert!(read(&[("PRIVCHAT_DIRECTORY_ROUTED", "yes")]).is_err());
        assert!(read(&[("PRIVCHAT_REMOTE_CALL_PEER", "1")]).is_err());
        for value in ["0", "1", "invalid"] {
            assert!(read(&[("PRIVCHAT_REMOTE_CHANNELS", "1"), ("PRIVCHAT_REMOTE_RTC", value)]).is_err());
            assert!(read(&[("PRIVCHAT_REMOTE_MODERATION", "plan"), ("PRIVCHAT_REMOTE_CALL_PUSH", value)]).is_err());
        }
        let regional = read(&[
            ("PRIVCHAT_DIRECTORY_ROUTED", "1"),
            ("PRIVCHAT_REMOTE_MODERATION", "plan"),
        ])
        .unwrap();
        regional.validate(true, true).unwrap();
        assert!(regional.validate(true, false).is_err());
        for seeds in ["[]", r#"["0.0.0.0:1234"]"#, r#"["127.0.0.1:0"]"#] {
            assert!(read(&[("PRIVCHAT_PROJECTION_SEEDS", seeds)])
                .unwrap()
                .validate(true, true)
                .is_err());
        }
    }

    #[tokio::test]
    async fn voter_uses_registered_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("raft.toml");
        let mut data = String::from("cluster='dev'\nnode_id=1\nregion='east'\ndir='tmp'\n");
        for id in 1..=3 {
            data.push_str(&format!("[[peers]]\nid={id}\nregion='east'\naddr='127.0.0.1:920{id}'\nmsg='127.0.0.1:930{id}'\npin='test'\nrouted=true\ningress='127.0.0.1:940{id}'\n"));
        }
        std::fs::write(&path, data)?;
        let bind = "127.0.0.1:9301";
        for wrong in [("other", "1"), ("dev", "2")] {
            assert!(voter(&path, bind, Some(wrong), true).is_err());
        }
        let identity = Some(("dev", "1"));
        assert_eq!(voter(&path, bind, identity, false)?.1.to_string(), bind);
        let (config, endpoint) = voter(&path, bind, identity, true)?;
        assert_eq!(endpoint.to_string(), "127.0.0.1:9401");
        std::fs::remove_file(path)?;
        Deployment {
            bind: bind.into(),
            gates: HashMap::new(),
            config: Some(config),
            registration: None,
            services: Services {
                routed: true,
                ..Default::default()
            },
        }
        .run(|startup| async move {
            let Mode::Regional(region) = startup.mode else {
                panic!()
            };
            assert!(region.routed);
            assert_eq!(
                region.config.peers[0].ingress.as_deref(),
                Some("127.0.0.1:9401")
            );
            Ok(())
        })
        .await
    }
}
