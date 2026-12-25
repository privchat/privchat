//! Reuse the same typed mutation for rollback-only preflight and projection.
//! Membership and message writes share ORDER and the channel partition.
use super::*;
use crate::{model::channel::MemberRole, service::channel_service::ChannelService};
use chrono::{DateTime, Utc};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Change {
    AdminDissolve,
    Application(application::Application),
    RotateQr {
        previous: String,
        next: String,
    },
    QrJoin {
        key: String,
    },
    Moderate {
        operator: i64,
        until: Option<i64>,
    },
    ExpireMute {
        expected: i64,
    },
    Policy {
        allow_search: Option<bool>,
        join_policy: Option<i16>,
        allow_member_invite: Option<bool>,
        allow_member_add_friend: Option<bool>,
        all_muted: Option<bool>,
        allow_member_post: Option<bool>,
        forbid_forward: Option<bool>,
        mute_only: bool,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        announcement: Option<String>,
        #[serde(default)]
        max_members: Option<i32>,
    },
    Join {
        role: i16,
        inviter: Option<i64>,
    },
    Approve {
        request: String,
        handler: i64,
        at: DateTime<Utc>,
    },
    Leave,
    Role {
        role: i16,
        operator: Option<i64>,
    },
    Transfer {
        previous: i64,
    },
}

#[derive(Serialize, Deserialize)]
pub struct Membership {
    pub channel: i64,
    user: i64,
    ts: i64,
    version: i64,
    pts: i64,
    owner: i64,
    prior_role: Option<i16>,
    // Freeze the visible group version before proposing. Older entries
    // without a version retain the original sequence-driven projection.
    #[serde(default)]
    group_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retired: Option<RetiredVersions>,
    change: Change,
}
// Versions observed by clients can exceed those assigned by triggers when
// replaying a different interleaving of groups on an older database.
#[derive(Serialize, Deserialize)]
pub(super) struct RetiredVersions {
    pub group: i64,
    pub member: i64,
    pub entity: i64,
}

impl RetiredVersions {
    async fn load(tx: &mut Transaction<'_, Postgres>, channel: i64) -> Result<Self> {
        let (group, member, entity) = sqlx::query_as(
            "SELECT g.sync_version,
                COALESCE((SELECT max(sync_version) FROM privchat_group_members WHERE group_id=$1),0),
                GREATEST(c.sync_version,(SELECT max(sync_version) FROM privchat_user_channels WHERE channel_id=$1))
             FROM privchat_groups g JOIN privchat_channels c ON c.channel_id=g.group_id
             WHERE g.group_id=$1",
        )
        .bind(channel)
        .fetch_one(&mut **tx)
        .await?;
        Ok(Self {
            group,
            member,
            entity,
        })
    }
}

impl Membership {
    pub(super) async fn retired_versions(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> Result<Option<RetiredVersions>> {
        if !matches!(self.change, Change::AdminDissolve) {
            return Ok(None);
        }
        // Legacy entries have no captured ceilings. Include surviving row
        // values before the cascade even for newer entries.
        let mut versions = RetiredVersions::load(tx, self.channel).await?;
        if let Some(original) = &self.retired {
            versions.group = versions.group.max(original.group);
            versions.member = versions.member.max(original.member);
            versions.entity = versions.entity.max(original.entity);
        }
        Ok(Some(versions))
    }

    pub(super) fn mute_target(&self) -> Option<(i64, i64, super::pending_mute::Target)> {
        use super::pending_mute::Target;
        let target = match self.change {
            Change::Moderate { until: Some(until), .. } => Target::Member { user: self.user, until },
            Change::Policy { all_muted: Some(true), .. } => Target::Group,
            _ => return None,
        };
        Some((self.channel, self.version, target))
    }

    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.channel > 0
                && self.user > 0
                && self.ts > 0
                && self.version >= 0
                && self.pts >= 0
                && self.owner > 0
                && self.group_version.is_none_or(|v| v > 0),
            "invalid membership key"
        );
        if let Some(v) = &self.retired {
            ensure!(
                matches!(self.change, Change::AdminDissolve)
                    && v.group >= 0
                    && v.member >= 0
                    && v.entity >= 0,
                "invalid retired group versions"
            );
        }
        match &self.change {
            Change::AdminDissolve => ensure!(
                self.user == self.owner && self.prior_role == Some(0),
                "dissolution owner mismatch"
            ),
            Change::RotateQr { previous, next } => ensure!(
                matches!(self.prior_role, Some(0 | 1))
                    && !previous.is_empty()
                    && !next.is_empty()
                    && previous != next,
                "invalid QR replacement"
            ),
            Change::Application(command) => command.validate(self.channel, self.user)?,
            Change::QrJoin { key } => ensure!(
                !key.is_empty() && self.prior_role.is_none(),
                "invalid QR join"
            ),
            Change::Moderate { operator, until } => ensure!(
                *operator > 0
                    && *operator != self.user
                    && self.user != self.owner
                    && matches!(self.prior_role, Some(1 | 2))
                    && until.is_none_or(|deadline| deadline > self.ts),
                "invalid mute target or deadline"
            ),
            Change::ExpireMute { expected } => ensure!(
                self.prior_role.is_some() && *expected > 0 && *expected <= self.ts,
                "mute has not expired"
            ),
            Change::Policy {
                allow_search,
                join_policy,
                allow_member_invite,
                allow_member_add_friend,
                all_muted,
                allow_member_post,
                forbid_forward,
                mute_only,
                description,
                announcement,
                max_members,
            } => {
                let metadata =
                    description.is_some() || announcement.is_some() || max_members.is_some();
                ensure!(
                    max_members.is_none_or(|n| n > 0)
                        && join_policy.is_none_or(|p| (0..=2).contains(&p))
                        && (!metadata || self.group_version.is_some()),
                    "invalid group settings"
                );
                let other = metadata
                    || allow_search.is_some()
                    || join_policy.is_some()
                    || allow_member_invite.is_some()
                    || allow_member_add_friend.is_some()
                    || allow_member_post.is_some()
                    || forbid_forward.is_some();
                ensure!(other || all_muted.is_some(), "empty group policy");
                if *mute_only {
                    ensure!(
                        !other && matches!(self.prior_role, Some(0 | 1)),
                        "mute requires admin"
                    );
                } else {
                    ensure!(
                        self.user == self.owner && self.prior_role == Some(0),
                        "group policy requires owner"
                    );
                }
            }
            Change::Join { role, inviter } => ensure!(
                self.prior_role.is_none()
                    && matches!(role, 1 | 2)
                    && inviter.is_none_or(|id| id > 0 && (*role == 2 || id == self.owner)),
                "invalid invitation"
            ),
            Change::Approve {
                handler,
                request,
                at,
            } => ensure!(
                *handler > 0 && !request.is_empty() && at.timestamp_millis() == self.ts,
                "invalid approval"
            ),
            Change::Leave => ensure!(
                matches!(self.prior_role, Some(1 | 2)) && self.user != self.owner,
                "invalid departure"
            ),
            Change::Role { role, operator } => ensure!(
                matches!(role, 1 | 2)
                    && matches!(self.prior_role, Some(1 | 2))
                    && self.user != self.owner
                    && operator.is_none_or(|id| id == self.owner),
                "invalid role transition"
            ),
            Change::Transfer { previous } => ensure!(
                *previous == self.owner
                    && self.user != self.owner
                    && matches!(self.prior_role, Some(1 | 2)),
                "invalid ownership transition"
            ),
        }
        Ok(())
    }

    async fn state(
        tx: &mut Transaction<'_, Postgres>,
        channel: i64,
        user: i64,
    ) -> Result<(i64, i64, i64, Option<i16>)> {
        Ok(sqlx::query_as("SELECT c.membership_version,COALESCE((SELECT current_pts FROM privchat_channel_pts WHERE channel_id=c.channel_id),0),g.owner_id,
            (SELECT role FROM privchat_group_members WHERE group_id=c.channel_id AND user_id=$2 AND left_at IS NULL)
            FROM privchat_channels c JOIN privchat_groups g ON g.group_id=c.channel_id
            WHERE c.channel_id=$1 AND c.channel_type=1 FOR UPDATE OF c,g")
            .bind(channel).bind(user).fetch_one(&mut **tx).await?)
    }

    async fn check_qr(
        tx: &mut Transaction<'_, Postgres>,
        ch: i64,
        key: &str,
        policy: i16,
    ) -> Result<()> {
        let allowed:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_groups WHERE group_id=$1 AND qr_key=$2 AND join_policy=$3 AND status=0 FOR SHARE)")
            .bind(ch).bind(key).bind(policy).fetch_one(&mut **tx).await?;
        ensure!(allowed, "QR key or group policy changed");
        Ok(())
    }

    // Policy changes and rotations do not advance membership_version or PTS.
    // Check these predecessors explicitly during planning and journal replay.
    async fn check_admission(
        tx: &mut Transaction<'_, Postgres>,
        channel: i64,
        prior_role: Option<i16>,
        change: &Change,
    ) -> Result<()> {
        match change {
            Change::Application(application::Application::Create(r)) => {
                ensure!(prior_role.is_none(), "already a group member");
                if let crate::service::JoinMethod::QRCode { qr_code_id } = &r.method {
                    Self::check_qr(tx, channel, qr_code_id, 1).await?;
                }
            }
            Change::QrJoin { key } => Self::check_qr(tx, channel, key, 2).await?,
            _ => (),
        }
        Ok(())
    }

    pub(crate) async fn plan(
        tx: &mut Transaction<'_, Postgres>,
        channel: i64,
        user: i64,
        change: Change,
    ) -> Result<Option<Self>> {
        let (version, pts, owner, prior_role) = Self::state(tx, channel, user).await?;
        let mut ts = Utc::now().timestamp_millis();
        Self::check_admission(tx, channel, prior_role, &change).await?;
        match &change {
            Change::ExpireMute { expected } => {
                let current:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_group_members WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL AND mute_until=$3)")
                    .bind(channel).bind(user).bind(expected).fetch_one(&mut **tx).await?;
                if !current || *expected > ts {
                    return Ok(None);
                }
            }
            Change::Join { inviter, .. } => {
                if prior_role.is_some() {
                    return Ok(None);
                }
                if let Some(id) = inviter {
                    let allowed:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_group_members m JOIN privchat_groups g USING(group_id) WHERE m.group_id=$1 AND m.user_id=$2 AND m.left_at IS NULL AND (g.allow_member_invite OR m.role IN (0,1)))")
                        .bind(channel).bind(id).fetch_one(&mut **tx).await?;
                    ensure!(allowed, "member invitation denied");
                }
            }
            Change::Approve {
                request,
                at,
                handler,
            } => {
                application::moderator(tx, channel, *handler).await?;
                let pending:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_group_join_requests WHERE request_id=$1 AND group_id=$2 AND user_id=$3 AND status=0 AND (expires_at IS NULL OR expires_at>=$4) FOR UPDATE)").bind(request).bind(channel).bind(user).bind(at).fetch_one(&mut **tx).await?;
                if !pending {
                    return Ok(None);
                }
                ts = at.timestamp_millis();
            }
            Change::Leave if prior_role.is_none() => return Ok(None),
            _ => (),
        }
        if prior_role.is_none()
            && matches!(
                change,
                Change::QrJoin { .. } | Change::Join { .. } | Change::Approve { .. }
            )
        {
            let room:bool=sqlx::query_scalar("SELECT status=0 AND (max_members IS NULL OR (SELECT count(*) FROM privchat_group_members WHERE group_id=$1 AND left_at IS NULL)<max_members) FROM privchat_groups WHERE group_id=$1").bind(channel).fetch_one(&mut **tx).await?;
            ensure!(room, "inactive or full group");
        }
        let group_version = match &change {
            Change::Policy { .. }
            | Change::RotateQr { .. }
            | Change::Transfer { .. }
            | Change::Join { .. }
            | Change::QrJoin { .. }
            | Change::Leave
            | Change::Approve { .. } => Some(
                sqlx::query_scalar("SELECT nextval('privchat_group_sync_version_seq')")
                    .fetch_one(&mut **tx)
                    .await?,
            ),
            _ => None,
        };
        let retired = if matches!(change, Change::AdminDissolve) {
            Some(RetiredVersions::load(tx, channel).await?)
        } else {
            None
        };
        let value = Self {
            retired,
            group_version,
            channel,
            user,
            ts,
            version,
            pts,
            owner,
            prior_role,
            change,
        };
        value.validate()?;
        Ok(Some(value))
    }

    async fn write_role(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        user: i64,
        role: i16,
        previous: i16,
    ) -> Result<()> {
        let n=sqlx::query("UPDATE privchat_group_members SET role=$3,updated_at=$4 WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL AND role=$5")
            .bind(self.channel).bind(user).bind(role).bind(self.ts).bind(previous).execute(&mut **tx).await?;
        ensure!(n.rows_affected() == 1, "role precondition changed");
        sqlx::query("UPDATE privchat_channel_participants SET role=$3 WHERE channel_id=$1 AND user_id=$2 AND left_at IS NULL").bind(self.channel).bind(user).bind(role).execute(&mut **tx).await?;
        Ok(())
    }
    pub(super) async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        self.validate()?;
        let (ch, uid) = (self.channel, self.user);
        ensure!(
            Self::state(tx, ch, uid).await?
                == (self.version, self.pts, self.owner, self.prior_role),
            "membership predecessor mismatch"
        );
        Self::check_admission(tx, ch, self.prior_role, &self.change).await?;
        if let Change::Approve {
            request,
            handler,
            at,
        } = &self.change
        {
            let result=sqlx::query("UPDATE privchat_group_join_requests SET status=1,handler_id=$2,updated_at=$3 WHERE request_id=$1 AND status=0 AND group_id=$4 AND user_id=$5")
                .bind(request).bind(handler).bind(at).bind(ch).bind(uid).execute(&mut **tx).await?;
            ensure!(result.rows_affected() == 1, "approval predecessor mismatch");
            if self.prior_role.is_some() {
                return Ok(());
            }
        }
        let sync_version = self.group_version;
        match self.change {
            Change::AdminDissolve => {
                // Pending requests have no FK to the group. Once the group
                // disappears the expiry worker cannot propose a membership
                // command for it. Close only pending rows at command time.
                let at = DateTime::<Utc>::from_timestamp_millis(self.ts)
                    .context("invalid dissolution timestamp")?;
                sqlx::query(
                    "UPDATE privchat_group_join_requests
                     SET status=3,updated_at=$2,expires_at=LEAST(expires_at,$2)
                     WHERE group_id=$1 AND status=0",
                )
                .bind(ch)
                .bind(at)
                .execute(&mut **tx)
                .await?;
                sqlx::query("UPDATE privchat_channel_membership_interval SET left_pts=$2 WHERE channel_id=$1 AND left_pts IS NULL")
                    .bind(ch).bind(self.pts).execute(&mut **tx).await?;
                // Both deletes must succeed. Participants and members cascade
                // with their parents in the same projection transaction.
                for statement in [
                    "DELETE FROM privchat_channels WHERE channel_id=$1 AND group_id=$1 AND channel_type=1",
                    "DELETE FROM privchat_groups WHERE group_id=$1",
                ] {
                    let deleted = sqlx::query(statement).bind(ch).execute(&mut **tx).await?;
                    ensure!(deleted.rows_affected() == 1, "missing dissolution target");
                }
                return Ok(());
            }
            Change::RotateQr {
                ref previous,
                ref next,
            } => {
                let actual:i64=sqlx::query_scalar("UPDATE privchat_groups SET qr_key=$1,updated_at=$2,
                    sync_version=COALESCE($5,sync_version) WHERE group_id=$3 AND qr_key=$4 RETURNING sync_version")
                    .bind(next).bind(self.ts).bind(ch).bind(previous).bind(sync_version).fetch_one(&mut **tx).await?;
                ensure!(
                    sync_version.is_none_or(|v| v == actual),
                    "group QR version mismatch"
                );
                return Ok(());
            }
            Change::Application(ref command) => return command.persist(tx, ch, uid).await,
            Change::Moderate { operator, until } => {
                let actor: i16 = sqlx::query_scalar("SELECT role FROM privchat_group_members WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL FOR SHARE")
                    .bind(ch).bind(operator).fetch_one(&mut **tx).await?;
                ensure!(
                    matches!(actor, 0 | 1) && (actor == 0) == (operator == self.owner),
                    "invalid moderator"
                );
                crate::model::channel::can_moderate_mute(
                    operator as u64,
                    uid as u64,
                    MemberRole::from_i16(actor),
                    MemberRole::from_i16(self.prior_role.context("missing target role")?),
                )
                .map_err(anyhow::Error::msg)?;
                let changed=sqlx::query("UPDATE privchat_group_members SET mute_until=$3,updated_at=$4 WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL")
                    .bind(ch).bind(uid).bind(until).bind(self.ts).execute(&mut **tx).await?;
                ensure!(changed.rows_affected() == 1, "mute target changed");
                return Ok(());
            }
            Change::ExpireMute { expected } => {
                let changed=sqlx::query("UPDATE privchat_group_members SET mute_until=NULL,updated_at=$4 WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL AND mute_until=$3")
                    .bind(ch).bind(uid).bind(expected).bind(self.ts).execute(&mut **tx).await?;
                ensure!(
                    changed.rows_affected() == 1,
                    "expired mute predecessor changed"
                );
                return Ok(());
            }
            Change::Policy {
                allow_search,
                join_policy,
                allow_member_invite,
                allow_member_add_friend,
                all_muted,
                allow_member_post,
                forbid_forward,
                ref description,
                ref announcement,
                max_members,
                ..
            } => {
                let actual:i64=sqlx::query_scalar("UPDATE privchat_groups SET
                    allow_search=COALESCE($2,allow_search), join_policy=COALESCE($3,join_policy),
                    allow_member_invite=COALESCE($4,allow_member_invite),
                    allow_member_add_friend=COALESCE($5,allow_member_add_friend),
                    all_muted=COALESCE($6,all_muted), allow_member_post=COALESCE($7,allow_member_post),
                    forbid_forward=COALESCE($8,forbid_forward), updated_at=$9,
                    description=COALESCE($10,description),
                    settings=CASE WHEN $11::text IS NULL THEN settings ELSE
                        jsonb_set(COALESCE(settings,'{}'::jsonb),'{announcement}',to_jsonb($11::text)) END,
                    max_members=COALESCE($12,max_members), sync_version=COALESCE($13,sync_version)
                    WHERE group_id=$1 AND ($13::bigint IS NULL OR status=0) AND ($12::integer IS NULL OR $12 >=
                        (SELECT count(*) FROM privchat_group_members WHERE group_id=$1 AND left_at IS NULL))
                    RETURNING sync_version")
                    .bind(ch).bind(allow_search).bind(join_policy).bind(allow_member_invite)
                    .bind(allow_member_add_friend).bind(all_muted).bind(allow_member_post)
                    .bind(forbid_forward).bind(self.ts).bind(description).bind(announcement)
                    .bind(max_members).bind(sync_version).fetch_one(&mut **tx).await?;
                ensure!(
                    sync_version.is_none_or(|expected| actual == expected),
                    "group policy version mismatch"
                );
                return Ok(());
            }

            Change::QrJoin { .. } | Change::Join { .. } | Change::Approve { .. } => {
                let role = match self.change {
                    Change::Join { role, .. } => role,
                    _ => 2,
                };
                ChannelService::upsert_one_member_in_tx(
                    tx,
                    ch as u64,
                    uid as u64,
                    MemberRole::from_i16(role),
                    self.ts,
                )
                .await?;
                sqlx::query("INSERT INTO privchat_channel_participants(channel_id,user_id,role,joined_at) VALUES ($1,$2,$3,$4) ON CONFLICT(channel_id,user_id) DO UPDATE SET role=excluded.role,joined_at=excluded.joined_at,left_at=NULL")
                    .bind(ch).bind(uid).bind(role).bind(self.ts).execute(&mut **tx).await?;
                sqlx::query("INSERT INTO privchat_channel_membership_interval(channel_id,user_id,joined_pts) SELECT $1,$2,$3 WHERE NOT EXISTS(SELECT 1 FROM privchat_channel_membership_interval WHERE channel_id=$1 AND user_id=$2 AND left_pts IS NULL)")
                    .bind(ch).bind(uid).bind(self.pts).execute(&mut **tx).await?;
                sqlx::query("INSERT INTO privchat_user_channels(user_id,channel_id,unread_count,is_pinned,is_muted,updated_at) VALUES ($1,$2,0,false,false,$3) ON CONFLICT(user_id,channel_id) DO NOTHING")
                    .bind(uid).bind(ch).bind(self.ts).execute(&mut **tx).await?;
            }
            Change::Leave => {
                ensure!(
                    ChannelService::mark_one_member_left_in_tx(tx, ch as u64, uid as u64, self.ts)
                        .await?,
                    "inactive member"
                );
                sqlx::query("UPDATE privchat_channel_participants SET left_at=$3 WHERE channel_id=$1 AND user_id=$2 AND left_at IS NULL")
                    .bind(ch).bind(uid).bind(self.ts).execute(&mut **tx).await?;
            }
            Change::Role { role, .. } => {
                return self
                    .write_role(tx, uid, role, self.prior_role.context("missing role")?)
                    .await
            }
            Change::Transfer { previous } => {
                self.write_role(tx, previous, 2, 0).await?;
                self.write_role(tx, uid, 0, self.prior_role.context("missing recipient")?)
                    .await?;
                let actual:i64=sqlx::query_scalar("UPDATE privchat_groups SET owner_id=$2,updated_at=$3,
                    sync_version=COALESCE($5,sync_version) WHERE group_id=$1 AND owner_id=$4 RETURNING sync_version")
                    .bind(ch).bind(uid).bind(self.ts).bind(previous).bind(sync_version).fetch_one(&mut **tx).await?;
                ensure!(
                    sync_version.is_none_or(|v| v == actual),
                    "owner version mismatch"
                );
                return Ok(());
            }
        }
        let actual:i64=sqlx::query_scalar("UPDATE privchat_groups SET member_count=(
                SELECT count(*)::int FROM privchat_group_members WHERE group_id=$1 AND left_at IS NULL),
                updated_at=$2,sync_version=COALESCE($3,sync_version)
                WHERE group_id=$1 RETURNING sync_version")
            .bind(ch).bind(self.ts).bind(sync_version).fetch_one(&mut **tx).await?;
        ensure!(
            sync_version.is_none_or(|v| v == actual),
            "member count version mismatch"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Acquire;
    const G: i64 = 831009001;
    const A: i64 = 831009002;
    const B: i64 = 831009003;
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
        if let Image::Membership(Membership {
            group_version: Some(v),
            ..
        }) = &frozen
        {
            let actual: i64 =
                sqlx::query_scalar("SELECT sync_version FROM privchat_groups WHERE group_id=$1")
                    .bind(G)
                    .fetch_one(&mut **tx)
                    .await?;
            assert_eq!(actual, *v);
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
        let Image::Membership(Membership {
            group_version: Some(v),
            ..
        }) = frozen
        else {
            unreachable!()
        };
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
        assert_eq!(updated.timestamp_millis(), command.ts);
        assert_eq!(expires, updated);
        tx.rollback().await?;
        Ok(())
    }
}
