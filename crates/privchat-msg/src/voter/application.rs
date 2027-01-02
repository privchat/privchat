//! Own both deployment paths in the Msg library. The compatibility
//! application supplies business services only after the role is known.
use super::{ingress, kernel, Hooks, Options};
use anyhow::Result;
use kernel::{
    deployment::{Mode, Regional, Startup},
    gate::Listener,
};
use privchat_internal::msg_application::{Application, Entrance, Factory, Role};
use std::fmt::Write as _;

pub async fn launch<F: Factory>(startup: Startup, config: F) -> Result<()> {
    let Startup {
        bind,
        gates,
        directory,
        mode,
    } = startup;
    let regional = match mode {
        Mode::Standalone(single) => {
            let app =
                Box::pin(config.create(Role::Standalone(single), Listener::default(), directory))
                    .await?;
            return Box::pin(app.serve(Entrance {
                bind,
                keys: gates,
                endpoints: Vec::new(),
                term: 0,
                ingress_keys: Default::default(),
            }))
            .await;
        }
        Mode::Regional(regional) => regional,
    };
    let Regional {
        config: cluster,
        routed,
        projection,
    } = regional;
    let (certificate, key) = config.tls_paths()?;
    let options = Options {
        tls: ingress::Tls { certificate, key },
        keys: &gates,
        routed_registration: directory.as_ref().filter(|_| routed),
        hooks: Hooks {
            reached: F::read_reached,
        },
        application_metrics: metrics::<F>,
        retire,
    };
    super::run(cluster, &bind, options, |leadership| {
        F::install(leadership.client.clone())?;
        let listener = Listener::regional(leadership.client.clone());
        let (cfg, bind, keys) = (config.clone(), bind.clone(), gates.clone());
        let registration = directory.clone();
        Ok(async move {
            let app = Box::pin(cfg.create(Role::Coordinator { remote_projection: projection.is_some() }, listener, registration)).await?;
            eprintln!("coordinator startup runtime_ready");
            let service = leadership.bind(|endpoints, term, ingress_keys| {
                app.serve(Entrance {
                    bind,
                    keys,
                    endpoints,
                    term,
                    ingress_keys,
                })
            });
            match projection {
                Some(remote) => service.remote(remote, app.writer()?).await,
                None => service.local(app.source()?).await,
            }
        })
    })
    .await
}

fn metrics<F: Factory>(body: &mut String, labels: &str) {
    F::publish_order_wait(|stage, key, value| {
        writeln!(
            body,
            "privchat_raft_order_wait_{stage}_{key}{{{labels}}} {value}"
        )
        .unwrap();
    });
    for (key, value) in kernel::gate::route_wait_metrics() {
        writeln!(body, "privchat_raft_route_wait_{key}{{{labels}}} {value}").unwrap();
    }
}

// Drop all serving sockets, pooled connections and background jobs on a lost
// term. A fresh process reopens the same durable journal as a follower.
fn retire() -> ! {
    eprintln!("retiring regional writer");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(std::env::current_exe().unwrap())
            .args(std::env::args_os().skip(1))
            .env_remove("PRIVCHAT_RAFT_BOOTSTRAP")
            .exec();
        eprintln!("cannot restart voter: {error}");
    }
    std::process::exit(75)
}
