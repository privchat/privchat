use anyhow::Result;
use privchat_internal::{
    directory_agent::{Settings, View},
    directory_link::{catalog, Answer, Call, Client, Request},
    Binding, Origin,
};
use privchat_protocol::{decode_message, encode_message, RpcRequest, RpcResponse};
use std::{fs, time::Duration};
use uuid::Uuid;

pub async fn exercise(
    pool: &sqlx::PgPool,
    cfg: Settings,
    view: &View,
    user: i64,
    device: Uuid,
) -> Result<()> {
    let connect = || async {
        Client::connect(
            cfg.seeds[0],
            &cfg.server_name,
            &fs::read_to_string(&cfg.ca)?,
            &fs::read_to_string(&cfg.certificate)?,
            &fs::read_to_string(&cfg.key)?,
        )
        .await
    };
    let gate = connect().await?;
    let other = connect().await?;
    let token = view.projection_grant()?;
    let peer = "127.0.0.1:1234".parse()?;
    let binding = Binding {
        user: user as u64,
        generation: 32,
        device: device.to_string(),
        epoch: 1,
    };
    let mut req = catalog::Request {
        token,
        method: 94,
        trace: Uuid::new_v4(),
        budget: Duration::from_secs(2),
        origin: Origin {
            gate: cfg.node.clone(),
            generation: 4,
            session: 8,
            client: peer,
            peer,
            source: 1,
            transport: 1,
            binding: Some(binding.clone()),
        },
    };
    let frame = || {
        encode_message(&RpcRequest {
            route: "sticker/package/list".into(),
            body: vec![],
        })
        .unwrap()
        .into()
    };
    let link = view.connect_catalog(&cfg).await?;
    assert_eq!(link.publication().ids(), &[94, 95]);
    let current = std::sync::atomic::AtomicBool::new(true);
    let accepted = link
        .forward(94, &req.origin, req.trace, req.budget, frame(), || true)
        .await?;
    let result: RpcResponse = decode_message(&accepted)?;
    assert_eq!(result.code, 0);
    assert!(link
        .forward(94, &req.origin, req.trace, req.budget, frame(), || current
            .swap(false, std::sync::atomic::Ordering::SeqCst))
        .await
        .is_err());
    assert!(!current.load(std::sync::atomic::Ordering::SeqCst));
    link.shutdown().await?;
    let hello = |t| Request::new(Call::LogicRoutes(t));
    assert!(
        matches!(gate.call(&Request::new(Call::Identity),req.trace).await?,
        Answer::Identity{cluster,node,role:privchat_internal::directory::Role::Gate,version,..}
        if cluster==cfg.cluster && node==cfg.node && version.epoch==token.epoch)
    );
    let Answer::LogicRoutes(routes) = gate.call(&hello(token), req.trace).await? else {
        anyhow::bail!("no catalog")
    };
    assert_eq!(routes.ids(), &[94, 95]);
    assert!(other.catalog_rpc(&req, frame()).await.is_err());
    let response: RpcResponse = decode_message(&gate.catalog_rpc(&req, frame()).await?)?;
    assert_eq!(response.code, 0);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response.data.unwrap())?["packages"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    req.method = 95;
    let response: RpcResponse = decode_message(&gate.catalog_rpc(&req, frame()).await?)?;
    assert_ne!(response.code, 0);
    req.method = 94;
    req.origin.gate = "foreign".into();
    assert!(gate.catalog_rpc(&req, frame()).await.is_err());
    req.origin.gate = cfg.node.clone();
    req.origin.binding = None;
    assert!(gate.catalog_rpc(&req, frame()).await.is_err());
    req.origin.binding = Some(binding);
    sqlx::query("UPDATE privchat_devices SET session_version=2 WHERE device_id=$1")
        .bind(device)
        .execute(pool)
        .await?;
    assert!(gate.catalog_rpc(&req, frame()).await.is_err());
    sqlx::query("UPDATE privchat_devices SET session_version=1 WHERE device_id=$1")
        .bind(device)
        .execute(pool)
        .await?;
    assert!(gate.catalog_rpc(&req, frame()).await.is_ok());
    let mut stale = token;
    stale.lease = Uuid::new_v4();
    assert!(matches!(
        gate.call(&hello(stale), req.trace).await?,
        Answer::Denied
    ));
    assert!(gate.catalog_rpc(&req, frame()).await.is_err());
    gate.shutdown().await?;
    other.shutdown().await?;
    Ok(())
}
