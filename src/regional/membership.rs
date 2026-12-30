pub use privchat_logic::membership::{Change, Membership};

use privchat_internal::{directory_agent::View, directory_link::moderation::Remote};

/// The caller holds ORDER through projection. A configured peer is authoritative.
pub(crate) async fn preflight(
    view: Option<&View>,
    pool: &sqlx::PgPool,
    channel: i64,
    user: i64,
    change: Change,
) -> anyhow::Result<Option<Membership>> {
    if let Some(view) = view {
        let client = Remote {
            view,
            trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
        };
        if let Some(action) = change.moderation_action() {
            return client.plan(channel, user, action).await?
                .map(|plan| Membership::from_moderation(channel, user, action, plan)).transpose();
        }
        let data = change.encode_extended()?;
        let reply = client.membership(channel, user, &data).await?;
        return Membership::from_extended(channel, user, change, &reply);
    }
    let mut tx = pool.begin().await?;
    let plan = Membership::plan(&mut tx, channel, user, change).await?;
    if let Some(command) = &plan {
        command.persist(&mut tx).await?;
    }
    tx.rollback().await?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;
    use chrono::{DateTime, Utc};
    use sqlx::Acquire;
    const G: i64 = 831009001;
    const A: i64 = 831009002;
    const B: i64 = 831009003;
    #[test]
    fn archived_group_images_keep_their_shape() -> Result<()> {
        // Literal inputs catch incompatible changes to the serde tags and field names.
        for raw in [
            r#"{"Membership":{"channel":17,"user":22,"ts":1000,"version":5,"pts":8,"owner":11,"prior_role":null,"group_version":7,"change":{"Approve":{"request":"j1","handler":11,"at":"1970-01-01T00:00:01Z"}}}}"#,
            r#"{"Membership":{"channel":17,"user":22,"ts":1000,"version":5,"pts":8,"owner":11,"prior_role":null,"group_version":null,"change":{"Application":{"Reject":{"request":"j1","handler":11,"reason":null,"at":"1970-01-01T00:00:01Z"}}}}}"#,
            r#"{"GroupProfile":{"channel":17,"operator":11,"previous_name":"g","previous_description":null,"name":"g","description":"new","updated_at":1000,"sync_version":8,"notice":null}}"#,
        ] {
            let image: Image = serde_json::from_str(raw)?;
            image.validate()?;
            assert_eq!(
                serde_json::to_value(image)?,
                serde_json::from_str::<serde_json::Value>(raw)?
            );
        }
        let old: Image = serde_json::from_str(
            r#"{"Membership":{"channel":17,"user":22,"ts":1000,"version":5,"pts":8,"owner":11,"prior_role":2,"change":"Leave"}}"#,
        )?;
        old.validate()?;
        Ok(())
    }

    async fn replay(
        tx: &mut Transaction<'_, Postgres>,
        user: i64,
        change: Change,
    ) -> Result<Image> {
        let action = Membership::plan(tx, G, user, change)
            .await?
            .context("unexpected no-op")?;
        let image = Image::Membership(action);
        let mut preflight = tx.begin().await?;
        image.persist(&mut preflight).await?;
        preflight.rollback().await?;
        let frozen: Image = serde_json::from_slice(&serde_json::to_vec(&image)?)?;
        // Other channels may consume sequence values between append and replay.
        sqlx::query("SELECT nextval('privchat_group_sync_version_seq')")
            .execute(&mut **tx)
            .await?;
        frozen.persist(tx).await?;
        if let Image::Membership(m) = &frozen {
            if let Some(ref v) = m.group_version() {
                let actual: i64 = sqlx::query_scalar(
                    "SELECT sync_version FROM privchat_groups WHERE group_id=$1",
                )
                .bind(G)
                .fetch_one(&mut **tx)
                .await?;
                assert_eq!(actual, *v);
            }
        }
        Ok(frozen)
    }
    #[tokio::test]
    #[ignore = "requires a disposable, migrated PRIVCHAT_TEST_DATABASE_URL"]
    async fn regional_membership_replay_in_postgres() -> Result<()> {
        let pool = sqlx::PgPool::connect(&std::env::var("PRIVCHAT_TEST_DATABASE_URL")?).await?;
        let mut tx = pool.begin().await?;
        for user in [A, B] {
            sqlx::query("INSERT INTO privchat_users(user_id,username,display_name,qr_key) VALUES ($1,$2,$2,$3)").bind(user).bind(format!("replay{user}")).bind(crate::rpc::qr::generate_qr_key()).execute(&mut *tx).await?;
        }
        sqlx::query(
            "INSERT INTO privchat_groups(group_id,name,owner_id,qr_key) VALUES ($1,'replay',$2,$3)",
        )
        .bind(G)
        .bind(A)
        .bind(crate::rpc::qr::generate_qr_key())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO privchat_channels(channel_id,channel_type,group_id) VALUES ($1,1,$1)",
        )
        .bind(G)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO privchat_group_members(group_id,user_id,role) VALUES ($1,$2,0)")
            .bind(G)
            .bind(A)
            .execute(&mut *tx)
            .await?;
        let policy = |mute_only, forbid_forward| Change::Policy {
            allow_search: None,
            join_policy: None,
            allow_member_invite: None,
            allow_member_add_friend: None,
            all_muted: Some(mute_only),
            allow_member_post: None,
            forbid_forward,
            mute_only,
            description: None,
            announcement: None,
            max_members: None,
        };
        replay(&mut tx, A, policy(false, Some(true))).await?;
        let join = replay(
            &mut tx,
            B,
            Change::Join {
                role: 2,
                inviter: Some(A),
            },
        )
        .await?;
        let settings = |limit| Change::Policy {
            allow_search: Some(false),
            join_policy: None,
            allow_member_invite: None,
            allow_member_add_friend: None,
            all_muted: None,
            allow_member_post: None,
            forbid_forward: None,
            mute_only: false,
            announcement: Some("testing".into()),
            description: Some("updated".into()),
            max_members: Some(limit),
        };
        assert!(Membership::plan(&mut tx, G, B, settings(20)).await.is_err());
        assert!(Membership::plan(&mut tx, G, A, settings(0)).await.is_err());
        assert!(replay(&mut tx, A, settings(1)).await.is_err());
        sqlx::query(
            "UPDATE privchat_groups SET settings=jsonb_build_object('keep',1) WHERE group_id=$1",
        )
        .bind(G)
        .execute(&mut *tx)
        .await?;
        let frozen = replay(&mut tx, A, settings(20)).await?;
        let actual:(String,String,i32,bool,i64,i32)=sqlx::query_as("SELECT description,settings->>'announcement',max_members,allow_search,sync_version,(settings->>'keep')::integer FROM privchat_groups WHERE group_id=$1")
          .bind(G).fetch_one(&mut *tx).await?;
        let Image::Membership(m) = frozen else {
            unreachable!()
        };
        let v = m.group_version().unwrap();
        assert_eq!(
            actual,
            ("updated".into(), "testing".into(), 20, false, v, 1)
        );
        assert!(Membership::plan(&mut tx, G, B, policy(true, None))
            .await
            .is_err());
        let now = Utc::now().timestamp_millis();
        assert!(crate::regional::group_post_allowed(&mut tx, G, B, now).await?);
        sqlx::query("UPDATE privchat_groups SET allow_member_post=false WHERE group_id=$1")
            .bind(G)
            .execute(&mut *tx)
            .await?;
        assert!(!crate::regional::group_post_allowed(&mut tx, G, B, now).await?);
        assert!(crate::regional::group_post_allowed(&mut tx, G, A, now).await?);
        sqlx::query("UPDATE privchat_groups SET allow_member_post=true WHERE group_id=$1")
            .bind(G)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE privchat_group_members SET permissions=jsonb_build_object('can_send_message',false) WHERE group_id=$1 AND user_id=$2")
            .bind(G).bind(B).execute(&mut *tx).await?;
        assert!(!crate::regional::group_post_allowed(&mut tx, G, B, now).await?);
        sqlx::query(
            "UPDATE privchat_group_members SET permissions='{}' WHERE group_id=$1 AND user_id=$2",
        )
        .bind(G)
        .bind(B)
        .execute(&mut *tx)
        .await?;
        let expired = now - 1000;
        sqlx::query(
            "UPDATE privchat_group_members SET mute_until=$1 WHERE group_id=$2 AND user_id=$3",
        )
        .bind(expired)
        .bind(G)
        .bind(B)
        .execute(&mut *tx)
        .await?;
        let cleanup = Change::ExpireMute { expected: expired };
        let stale = Membership::plan(&mut tx, G, B, cleanup.clone())
            .await?
            .unwrap();
        let renew = Change::Moderate {
            operator: A,
            until: Some(expired + 60000),
        };
        assert!(Membership::plan(&mut tx, G, A, renew.clone())
            .await
            .is_err());
        replay(&mut tx, B, renew).await?;
        assert!(Membership::plan(&mut tx, G, B, cleanup).await?.is_none());
        assert!(stale.persist(&mut tx).await.is_err());
        let deadline: i64 = sqlx::query_scalar(
            "SELECT mute_until FROM privchat_group_members WHERE group_id=$1 AND user_id=$2",
        )
        .bind(G)
        .bind(B)
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(deadline, expired + 60000);
        replay(
            &mut tx,
            B,
            Change::Moderate {
                operator: A,
                until: None,
            },
        )
        .await?;
        assert!(join.persist(&mut tx).await.is_err());
        assert!(Membership::plan(
            &mut tx,
            G,
            B,
            Change::Role {
                role: 1,
                operator: Some(B)
            }
        )
        .await
        .is_err());
        replay(
            &mut tx,
            B,
            Change::Role {
                role: 1,
                operator: Some(A),
            },
        )
        .await?;
        assert!(Membership::plan(&mut tx, G, B, policy(true, Some(false)))
            .await
            .is_err());
        assert!(Membership::plan(&mut tx, G, B, policy(false, Some(false)))
            .await
            .is_err());
        let admin_mute = replay(&mut tx, B, policy(true, None)).await?;
        let flags: (bool, bool) = sqlx::query_as(
            "SELECT all_muted,forbid_forward FROM privchat_groups WHERE group_id=$1",
        )
        .bind(G)
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(flags, (true, true));
        replay(&mut tx, B, Change::Transfer { previous: A }).await?;
        assert!(admin_mute.persist(&mut tx).await.is_err());
        assert_eq!(Membership::state(&mut tx, G, A).await?, (2, 0, B, Some(2)));
        assert!(Membership::plan(&mut tx, G, B, Change::Leave)
            .await
            .is_err());
        replay(&mut tx, A, Change::Transfer { previous: B }).await?;
        sqlx::query("INSERT INTO privchat_channel_pts(channel_id,current_pts,created_at,updated_at) VALUES ($1,8,1,1)").bind(G).execute(&mut *tx).await?;
        replay(&mut tx, B, Change::Leave).await?;
        let closed:i64=sqlx::query_scalar("SELECT left_pts FROM privchat_channel_membership_interval WHERE channel_id=$1 AND user_id=$2").bind(G).bind(B).fetch_one(&mut *tx).await?;
        assert_eq!(closed, 8);
        use crate::service::approval_service::{JoinMethod, JoinRequest, JoinRequestStatus};
        use application::Application;
        let key: String =
            sqlx::query_scalar("SELECT qr_key FROM privchat_groups WHERE group_id=$1")
                .bind(G)
                .fetch_one(&mut *tx)
                .await?;
        let previous = key;
        let key = crate::rpc::qr::generate_qr_key();
        let rotation = replay(
            &mut tx,
            A,
            Change::RotateQr {
                previous: previous.clone(),
                next: key.clone(),
            },
        )
        .await?;
        assert!(rotation.persist(&mut tx).await.is_err());
        assert!(Membership::check_qr(&mut tx, G, &previous, 1)
            .await
            .is_err());
        let mut planned = None;
        for policy in [0_i16, 2, 1] {
            sqlx::query("UPDATE privchat_groups SET join_policy=$1 WHERE group_id=$2")
                .bind(policy)
                .bind(G)
                .execute(&mut *tx)
                .await?;
            let result = Membership::plan(&mut tx, G, B, Change::QrJoin { key: key.clone() }).await;
            assert_eq!(result.is_ok(), policy == 2);
            if policy == 2 {
                planned = result?;
            }
        }
        assert!(planned.unwrap().persist(&mut tx).await.is_err());
        let created = Utc::now() - chrono::Duration::hours(2);
        let create = |id: &str, expires| {
            Change::Application(Application::Create(Box::new(JoinRequest {
                request_id: id.to_string(),
                group_id: G as u64,
                user_id: B as u64,
                method: JoinMethod::QRCode {
                    qr_code_id: key.clone(),
                },
                status: JoinRequestStatus::Pending,
                message: Some("application".into()),
                created_at: created,
                updated_at: created,
                expires_at: expires,
                handler_id: None,
                reject_reason: None,
            })))
        };
        replay(
            &mut tx,
            B,
            create("expired", Some(created + chrono::Duration::hours(1))),
        )
        .await?;
        assert!(Membership::plan(
            &mut tx,
            G,
            B,
            Change::Approve {
                request: "expired".into(),
                handler: A,
                at: Utc::now()
            }
        )
        .await?
        .is_none());
        let old = replay(
            &mut tx,
            B,
            Change::Application(Application::Expire {
                request: "expired".into(),
                at: Utc::now(),
            }),
        )
        .await?;
        assert!(old.persist(&mut tx).await.is_err());
        replay(&mut tx, B, create("reject", None)).await?;
        let reject = |handler| {
            Change::Application(Application::Reject {
                request: "reject".into(),
                handler,
                reason: Some("reason".into()),
                at: Utc::now(),
            })
        };
        assert!(replay(&mut tx, B, reject(B)).await.is_err());
        replay(&mut tx, B, reject(A)).await?;
        replay(&mut tx, B, create("replay-approval", None)).await?;
        assert!(Membership::plan(
            &mut tx,
            G,
            B,
            Change::Approve {
                request: "replay-approval".into(),
                handler: B,
                at: Utc::now()
            }
        )
        .await
        .is_err());
        let approve = Change::Approve {
            request: "replay-approval".into(),
            at: Utc::now(),
            handler: A,
        };
        // Replay must check the frozen decision time, even if a restored
        // request still says pending. No partial approval may escape.
        let planned = Membership::plan(&mut tx, G, B, approve.clone())
            .await?
            .unwrap();
        let mut stale = tx.begin().await?;
        sqlx::query("UPDATE privchat_group_join_requests SET expires_at=created_at WHERE request_id='replay-approval'")
            .execute(&mut *stale).await?;
        let error = planned.persist(&mut stale).await.unwrap_err();
        assert_eq!(error.to_string(), "approval predecessor mismatch");
        let status: i16 = sqlx::query_scalar(
            "SELECT status FROM privchat_group_join_requests WHERE request_id='replay-approval'",
        )
        .fetch_one(&mut *stale)
        .await?;
        assert_eq!(status, 0);
        stale.rollback().await?;
        replay(&mut tx, B, approve.clone()).await?;
        assert!(Membership::plan(&mut tx, G, B, approve).await?.is_none());
        assert_eq!(Membership::state(&mut tx, G, B).await?, (4, 8, A, Some(2)));
        let result:(i32,i16,i64)=sqlx::query_as("SELECT g.member_count,p.role,i.joined_pts FROM privchat_groups g JOIN privchat_channel_participants p ON p.channel_id=g.group_id JOIN privchat_channel_membership_interval i USING(channel_id,user_id) WHERE p.channel_id=$1 AND p.user_id=$2 AND p.left_at IS NULL AND i.left_pts IS NULL").bind(G).bind(B).fetch_one(&mut *tx).await?;
        assert_eq!(result, (2, 2, 8));
        crate::regional::read_cursor::check_replay(&mut tx, A, G).await?;

        assert!(Membership::plan(&mut tx, G, B, Change::AdminDissolve)
            .await
            .is_err());
        let stale = Membership::plan(&mut tx, G, A, Change::AdminDissolve)
            .await?
            .unwrap();
        replay(&mut tx, B, Change::Leave).await?;
        replay(&mut tx, B, create("unresolved", None)).await?;
        assert!(stale.persist(&mut tx).await.is_err());
        let dissolve = replay(&mut tx, A, Change::AdminDissolve).await?;
        let Image::Membership(command) = dissolve else {
            unreachable!()
        };
        let (status, updated, expires): (i16, DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
            "SELECT status,updated_at,expires_at FROM privchat_group_join_requests
             WHERE group_id=$1 AND request_id='unresolved'",
        )
        .bind(G)
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(status, JoinRequestStatus::Expired as i16);
        assert_eq!(updated.timestamp_millis(), command.timestamp_ms());
        assert_eq!(expires, updated);
        tx.rollback().await?;
        Ok(())
    }
}
