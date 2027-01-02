//! Reuse the same typed mutation for rollback-only preflight and projection.
//! Membership and message writes share ORDER and the channel partition.
pub mod admin;
use crate::application;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};

use chrono::{DateTime, Utc};

use privchat_internal::group_record as record;
pub use record::{Change, RetiredVersions};

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub struct Membership(record::Membership);
impl std::ops::Deref for Membership {
    type Target = record::Membership;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::borrow::Borrow<record::Membership> for Membership {
    fn borrow(&self) -> &record::Membership {
        &self.0
    }
}

async fn load_retired(tx: &mut Transaction<'_, Postgres>, channel: i64) -> Result<RetiredVersions> {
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
    Ok(RetiredVersions {
        group,
        member,
        entity,
    })
}

impl Membership {
    pub async fn retired_versions(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> Result<Option<RetiredVersions>> {
        if !matches!(self.change, Change::AdminDissolve) {
            return Ok(None);
        }
        // Legacy entries have no captured ceilings. Include surviving row
        // values before the cascade even for newer entries.
        let mut versions = load_retired(tx, self.channel).await?;
        if let Some(original) = &self.retired {
            versions.group = versions.group.max(original.group);
            versions.member = versions.member.max(original.member);
            versions.entity = versions.entity.max(original.entity);
        }
        Ok(Some(versions))
    }

    pub fn mute_target(&self) -> Option<(i64, i64, Target)> {
        let target = match self.change {
            Change::Moderate {
                until: Some(until), ..
            } => Target::Member {
                user: self.user,
                until,
            },
            Change::Policy {
                all_muted: Some(true),
                ..
            } => Target::Group,
            _ => return None,
        };
        Some((self.channel, self.version, target))
    }

    pub fn timestamp_ms(&self) -> i64 {
        self.ts
    }

    pub fn group_version(&self) -> Option<i64> {
        self.group_version
    }

    pub async fn state(
        tx: &mut Transaction<'_, Postgres>,
        channel: i64,
        user: i64,
    ) -> Result<(i64, i64, i64, Option<i16>)> {
        Ok(sqlx::query_as("SELECT c.membership_version,COALESCE((SELECT current_pts FROM privchat_channel_pts WHERE channel_id=c.channel_id),0),g.owner_id,
            (SELECT role FROM privchat_group_members WHERE group_id=c.channel_id AND user_id=$2 AND left_at IS NULL)
            FROM privchat_channels c JOIN privchat_groups g ON g.group_id=c.channel_id
            WHERE c.channel_id=$1 AND c.group_id=$1 AND c.channel_type=1 FOR UPDATE OF c,g")
            .bind(channel).bind(user).fetch_one(&mut **tx).await?)
    }

    pub async fn check_qr(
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
                if let application::JoinMethod::QRCode { qr_code_id } = &r.method {
                    Self::check_qr(tx, channel, qr_code_id, 1).await?;
                }
            }
            Change::Approve { handler, .. } => {
                application::moderator(tx, channel, *handler).await?
            }
            Change::Join {
                inviter: Some(id), ..
            } if prior_role.is_none() => {
                let allowed:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_group_members m JOIN privchat_groups g USING(group_id) WHERE m.group_id=$1 AND m.user_id=$2 AND m.left_at IS NULL AND (g.allow_member_invite OR m.role IN (0,1)))")
                        .bind(channel).bind(id).fetch_one(&mut **tx).await?;
                ensure!(allowed, "member invitation denied");
            }
            Change::QrJoin { key } => Self::check_qr(tx, channel, key, 2).await?,
            _ => (),
        }
        Ok(())
    }

    pub async fn plan(
        tx: &mut Transaction<'_, Postgres>,
        channel: i64,
        user: i64,
        change: Change,
    ) -> Result<Option<Self>> {
        let (version, pts, owner, prior_role) = Self::state(tx, channel, user).await?;
        let mut ts = Utc::now().timestamp_millis();
        Self::check_admission(tx, channel, prior_role, &change).await?;
        match &change {
            Change::RotateQr { previous, .. } => {
                ensure!(matches!(prior_role, Some(0 | 1)) && (prior_role == Some(0)) == (owner == user), "invalid QR moderator");
                let current: bool = sqlx::query_scalar("SELECT status=0 AND qr_key=$2 FROM privchat_groups WHERE group_id=$1")
                    .bind(channel).bind(previous).fetch_one(&mut **tx).await?;
                ensure!(current, "inactive group or stale QR");
            }
            Change::ExpireMute { expected } => {
                let current:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_group_members WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL AND mute_until=$3)")
                    .bind(channel).bind(user).bind(expected).fetch_one(&mut **tx).await?;
                if !current || *expected > ts {
                    return Ok(None);
                }
            }
            Change::Join { .. } => {
                if prior_role.is_some() {
                    return Ok(None);
                }
            }
            Change::Approve { request, at, .. } => {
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
            && (matches!(
                change,
                Change::QrJoin { .. } | Change::Join { .. } | Change::Approve { .. }
            ) || matches!(&change, Change::Application(application::Application::Create(r))
                if matches!(&r.method, application::JoinMethod::QRCode { .. })))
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
            Some(load_retired(tx, channel).await?)
        } else {
            None
        };
        let value = Self(record::Membership {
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
        });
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
    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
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
            let result=sqlx::query("UPDATE privchat_group_join_requests SET status=1,handler_id=$2,updated_at=$3 WHERE request_id=$1 AND status=0 AND group_id=$4 AND user_id=$5 AND (expires_at IS NULL OR expires_at >= $3)")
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
            Change::Application(ref command) => {
                return application::persist(command, tx, ch, uid).await
            }
            Change::Moderate { operator, until } => {
                let actor: i16 = sqlx::query_scalar("SELECT role FROM privchat_group_members WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL FOR SHARE")
                    .bind(ch).bind(operator).fetch_one(&mut **tx).await?;
                ensure!(
                    matches!(actor, 0 | 1) && (actor == 0) == (operator == self.owner),
                    "invalid moderator"
                );
                can_moderate_mute(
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
                upsert_one_member_in_tx(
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
                    mark_one_member_left_in_tx(tx, ch as u64, uid as u64, self.ts).await?,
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

pub use privchat_internal::moderation::Target;

/// 会话成员角色（简化版，参考微信）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[repr(u8)]
pub enum MemberRole {
    /// 群主（仅群聊）
    Owner = 0,
    /// 管理员
    Admin = 1,
    /// 普通成员
    #[default]
    Member = 2,
}

impl MemberRole {
    /// 从 i16 转换
    pub fn from_i16(value: i16) -> Self {
        match value {
            0 => MemberRole::Owner,
            1 => MemberRole::Admin,
            2 => MemberRole::Member,
            _ => MemberRole::Member,
        }
    }

    /// PostgreSQL stores zero-based roles.
    pub fn to_i16(self) -> i16 {
        self as i16
    }

    /// The client protocol uses one-based roles.
    pub fn to_wire_u8(self) -> u8 {
        (self.to_i16() as u8) + 1
    }
}

/// 禁言/解禁的操作权限矩阵（MEMBER_MUTE 规则，对标 QQ/TG 群管理）：
/// 群主可操作任何非群主成员；管理员只能操作普通成员；普通成员不能操作任何人；
/// 不能操作自己；不能操作群主。Ok(()) = 允许，Err(文案) = 拒绝原因。
pub fn can_moderate_mute(
    operator_id: u64,
    target_id: u64,
    operator_role: MemberRole,
    target_role: MemberRole,
) -> std::result::Result<(), &'static str> {
    if operator_id == target_id {
        return Err("不能对自己执行禁言操作");
    }
    if matches!(target_role, MemberRole::Owner) {
        return Err("不能对群主执行禁言操作");
    }
    match operator_role {
        MemberRole::Owner => Ok(()),
        MemberRole::Admin => {
            if matches!(target_role, MemberRole::Admin) {
                Err("管理员不能对其他管理员执行禁言操作")
            } else {
                Ok(())
            }
        }
        MemberRole::Member => Err("只有群主或管理员可以执行禁言操作"),
    }
}
pub async fn upsert_one_member_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    group_id: u64,
    user_id: u64,
    role: MemberRole,
    now_ms: i64,
) -> Result<()> {
    sqlx::query(
        r#"
            INSERT INTO privchat_group_members (
                group_id, user_id, role, joined_at, nickname, left_at, updated_at
            )
            VALUES ($1, $2, $3, $4, NULL, NULL, $4)
            ON CONFLICT (group_id, user_id) DO UPDATE SET
                role = EXCLUDED.role,
                joined_at = CASE
                    WHEN privchat_group_members.left_at IS NOT NULL THEN EXCLUDED.joined_at
                    ELSE privchat_group_members.joined_at
                END,
                left_at = NULL,
                updated_at = EXCLUDED.updated_at
            "#,
    )
    .bind(group_id as i64)
    .bind(user_id as i64)
    .bind(role.to_i16())
    .bind(now_ms)
    .execute(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("插入/复活群成员失败: {}", e))?;
    Ok(())
}
pub async fn mark_one_member_left_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    group_id: u64,
    user_id: u64,
    now_ms: i64,
) -> Result<bool> {
    let result = sqlx::query(
        r#"
            UPDATE privchat_group_members
            SET left_at = $3, updated_at = $3
            WHERE group_id = $1 AND user_id = $2 AND left_at IS NULL
            "#,
    )
    .bind(group_id as i64)
    .bind(user_id as i64)
    .bind(now_ms)
    .execute(&mut **tx)
    .await
    .map_err(|e| anyhow::anyhow!("标记群成员离开失败: {}", e))?;

    // 在同一个事务里关闭成员区间（READ_STATUS_SPEC §6.5.3）。
    //
    // group_members.left_at 会在重新入群时被清空，留不住多次进出的历史；而
    // 「这条消息发出时你在不在群里」需要历史。区间按 pts 记，与消息同一把尺子。
    if result.rows_affected() > 0 {
        sqlx::query(
            r#"
                UPDATE privchat_channel_membership_interval
                SET left_pts = COALESCE(
                    (SELECT current_pts FROM privchat_channel_pts WHERE channel_id = $1), 0
                )
                WHERE channel_id = $1 AND user_id = $2 AND left_pts IS NULL
                "#,
        )
        .bind(group_id as i64)
        .bind(user_id as i64)
        .execute(&mut **tx)
        .await
        .map_err(|e| anyhow::anyhow!("关闭成员区间失败: {}", e))?;
    }
    Ok(result.rows_affected() > 0)
}

use privchat_internal::moderation::{Action, Predecessor};

impl Membership {
    /// Reconstruct using the caller's intent. The reply cannot substitute another command.
    pub fn from_moderation(
        channel: i64,
        user: i64,
        action: Action,
        p: Predecessor,
    ) -> Result<Self> {
        ensure!(
            action.allocates_group_version() == p.group_version.is_some()
                && action.accepts_prior_role(p.role),
            "invalid membership predecessor"
        );
        let command = Self(record::Membership {
            channel,
            user,
            ts: p.ts,
            version: p.version,
            pts: p.pts,
            owner: p.owner,
            prior_role: p.role,
            group_version: p.group_version,
            retired: None,
            change: Change::from_action(action),
        });
        command.validate()?;
        Ok(command)
    }

    pub async fn moderation_preflight(
        pool: &sqlx::PgPool,
        channel: i64,
        user: i64,
        action: Action,
    ) -> Result<Option<Predecessor>> {
        let mut tx = pool.begin().await?;
        let plan = Self::plan(&mut tx, channel, user, Change::from_action(action)).await?;
        if let Some(command) = &plan {
            command.persist(&mut tx).await?;
        }
        tx.rollback().await?;
        plan.map(|m| {
            Ok(Predecessor {
                ts: m.ts,
                version: m.version,
                pts: m.pts,
                owner: m.owner,
                role: m.prior_role,
                group_version: m.group_version,
            })
        })
        .transpose()
    }
}

impl Membership {
    pub async fn extended_preflight(
        pool: &sqlx::PgPool,
        channel: i64,
        user: i64,
        data: &[u8],
    ) -> Result<Vec<u8>> {
        let change = Change::decode_extended(data)?;
        let mut tx = pool.begin().await?;
        let Some(command) = Self::plan(&mut tx, channel, user, change).await? else {
            tx.rollback().await?;
            return Ok(vec![2]);
        };
        command.persist(&mut tx).await?;
        tx.rollback().await?;
        let mut reply = privchat_internal::moderation::encode_predecessor(Some(Predecessor {
            ts: command.ts,
            version: command.version,
            pts: command.pts,
            owner: command.owner,
            role: command.prior_role,
            group_version: command.group_version,
        }));
        if let Some(v) = &command.retired {
            for value in [v.group, v.member, v.entity] {
                reply.extend_from_slice(&value.to_be_bytes());
            }
        }
        Ok(reply)
    }

    pub fn from_extended(
        channel: i64,
        user: i64,
        change: Change,
        reply: &[u8],
    ) -> Result<Option<Self>> {
        ensure!(
            change.moderation_action().is_none(),
            "unexpected fixed operation"
        );
        if reply == [2] && matches!(change, Change::Approve { .. }) {
            return Ok(None);
        }
        let dissolve = matches!(change, Change::AdminDissolve);
        ensure!(
            reply.len() == if dissolve { 67 } else { 43 },
            "invalid membership reply"
        );
        let p = privchat_internal::moderation::decode_predecessor(&reply[..43])?;
        let versioned = matches!(
            change,
            Change::Approve { .. }
                | Change::Policy { .. }
                | Change::RotateQr { .. }
                | Change::QrJoin { .. }
        );
        ensure!(
            versioned == p.group_version.is_some(),
            "incorrect membership version shape"
        );
        let retired = if dissolve {
            Some(RetiredVersions {
                group: i64::from_be_bytes(reply[43..51].try_into()?),
                member: i64::from_be_bytes(reply[51..59].try_into()?),
                entity: i64::from_be_bytes(reply[59..67].try_into()?),
            })
        } else {
            None
        };
        let command = Self(record::Membership {
            channel,
            user,
            ts: p.ts,
            version: p.version,
            pts: p.pts,
            owner: p.owner,
            prior_role: p.role,
            group_version: p.group_version,
            retired,
            change,
        });
        command.validate()?;
        Ok(Some(command))
    }
}

#[cfg(test)]
mod moderation_codec {
    use super::*;

    #[test]
    fn membership_frames_reject_unversioned_or_ambiguous_commands() -> Result<()> {
        let mut data = Change::QrJoin {
            key: "abcdefghijklmnop".into(),
        }
        .encode_extended()?;
        assert!(matches!(
            Change::decode_extended(&data)?,
            Change::QrJoin { .. }
        ));
        for n in 0..data.len() {
            assert!(Change::decode_extended(&data[..n]).is_err());
        }
        data[0] = 2;
        assert!(Change::decode_extended(&data).is_err());
        data[0] = 1;
        data.push(0);
        assert!(Change::decode_extended(&data).is_err());
        assert!(Change::Leave.encode_extended().is_err());
        assert!(Change::QrJoin {
            key: "x".repeat(65536)
        }
        .encode_extended()
        .is_err());
        Ok(())
    }

    #[test]
    fn dissolution_requires_all_three_retired_version_ceilings() -> Result<()> {
        let mut reply = privchat_internal::moderation::encode_predecessor(Some(Predecessor {
            ts: 100,
            version: 3,
            pts: 5,
            owner: 2,
            role: Some(0),
            group_version: None,
        }));
        for n in [11_i64, 22, 33] {
            reply.extend_from_slice(&n.to_be_bytes());
        }
        for n in 0..reply.len() {
            assert!(Membership::from_extended(1, 2, Change::AdminDissolve, &reply[..n]).is_err());
        }
        let m = Membership::from_extended(1, 2, Change::AdminDissolve, &reply)?.unwrap();
        let v = m.retired.as_ref().unwrap();
        assert_eq!((v.group, v.member, v.entity), (11, 22, 33));
        reply[43] = 255;
        assert!(Membership::from_extended(1, 2, Change::AdminDissolve, &reply).is_err());
        assert!(Membership::from_extended(1, 2, Change::AdminDissolve, &[2]).is_err());
        Ok(())
    }
}

pub mod join_notice;
