//! Compatibility adapter for the root server configuration.
use super::*;
use privchat_logic::call_push::provider::{self, Apns, Fcm, PushConfig};

pub struct CallHttpPushProvider(provider::CallHttpPushProvider);

impl CallHttpPushProvider {
    pub fn from_config(config: &crate::config::PushConfig) -> anyhow::Result<Self> {
        let a = &config.apns;
        let f = &config.fcm;
        Ok(Self(provider::CallHttpPushProvider::from_config(
            &PushConfig {
                enabled: config.enabled,
                apns: Apns {
                    enabled: a.enabled,
                    bundle_id: a.bundle_id.clone(),
                    team_id: a.team_id.clone(),
                    key_id: a.key_id.clone(),
                    private_key_path: a.private_key_path.clone(),
                    use_sandbox: a.use_sandbox,
                },
                fcm: Fcm {
                    enabled: f.enabled,
                    project_id: f.project_id.clone(),
                    service_account_path: f.service_account_path.clone(),
                    https_proxy: f.https_proxy.clone(),
                },
            },
        )?))
    }
    #[doc(hidden)]
    pub fn loopback_fixture(endpoint: &str) -> anyhow::Result<Self> {
        Ok(Self(provider::CallHttpPushProvider::loopback_fixture(
            endpoint,
        )?))
    }
}

#[async_trait]
impl CallPushProvider for CallHttpPushProvider {
    fn supports(&self, p: CallPushPlatform) -> bool {
        self.0.supports(p)
    }
    async fn send(&self, n: &CallPushNotification) -> CallPushResult {
        self.0.send(n).await
    }
}
