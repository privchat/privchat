//! The same fanout decisions apply to local sessions and virtual Gate sessions.
use msgtrans::SessionId;
use privchat::infra::{message_router::MessageRouter, ConnectionManager};
use privchat_protocol::protocol::PushMessageRequest;
use std::sync::Arc;

#[tokio::test]
async fn missing_gate_transport_is_retryable_not_offline() {
    let cm = Arc::new(ConnectionManager::new());
    let router = MessageRouter::new(Default::default(), cm.clone());
    let empty = router
        .route_message_to_user(&42, PushMessageRequest::default())
        .await
        .unwrap();
    assert_eq!(
        (empty.success_count, empty.failed_count, empty.offline_count),
        (0, 0, 1)
    );
    for (sid, device) in [(1, "phone"), (2, "tablet")] {
        cm.authenticate(SessionId::new(sid), 42, device.into());
    }
    let failed = router
        .route_message_to_user(&42, PushMessageRequest::default())
        .await
        .unwrap();
    assert_eq!(
        (
            failed.success_count,
            failed.failed_count,
            failed.offline_count
        ),
        (0, 2, 0)
    );
    assert_eq!(failed.delivery_report.unwrap().attempted, 2);
}

#[tokio::test]
async fn late_close_cannot_unregister_new_device_binding() {
    let cm = Arc::new(ConnectionManager::new());
    let router = MessageRouter::new(Default::default(), cm.clone());
    for sid in 1..=2 {
        cm.authenticate(SessionId::new(sid), 42, "phone".into());
    }
    cm.unregister_connection(SessionId::new(1)).await.unwrap();
    let sessions = cm.get_user_connections(42).await;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, SessionId::new(2));
    let report = router
        .route_message_to_user(&42, PushMessageRequest::default())
        .await
        .unwrap();
    assert_eq!(report.delivery_report.unwrap().attempted, 1);
    cm.unregister_connection(SessionId::new(2)).await.unwrap();
    assert_eq!(
        router
            .route_message_to_user(&42, PushMessageRequest::default())
            .await
            .unwrap()
            .offline_count,
        1
    );
}
