use super::{regional, Change, ChannelService, MemberRole, Result, ServerError};
use privchat_logic::membership::admin::{Action, Outcome};

fn id(v: u64) -> Result<i64> {
    i64::try_from(v)
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| ServerError::Validation("invalid membership ID".into()))
}

impl ChannelService {
    async fn change_membership(&self, group: u64, user: u64, action: Action) -> Result<()> {
        match self.apply_membership(group, user, action).await? {
            Outcome::Applied => Ok(()),
            Outcome::Duplicate => Err(ServerError::Validation("用户已是群组成员".into())),
            Outcome::Missing => Err(ServerError::NotFound("群组或活跃成员不存在".into())),
            Outcome::Denied => Err(ServerError::PermissionDenied("无权变更群成员".into())),
            Outcome::Invalid => Err(ServerError::Validation(
                "群主或目标成员不符合变更条件".into(),
            )),
        }
    }
    pub(crate) async fn expire_member_mute(
        &self,
        group: u64,
        user: u64,
        expected: i64,
    ) -> Result<()> {
        match self
            .apply_membership(group, user, Action::Expire(expected))
            .await?
        {
            Outcome::Applied | Outcome::Missing => Ok(()),
            _ => Err(ServerError::Validation("invalid mute expiry".into())),
        }
    }
    pub(crate) async fn moderate_member(
        &self,
        group: u64,
        user: u64,
        operator: u64,
        until: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<()> {
        self.change_membership(
            group,
            user,
            Action::Moderate {
                operator: id(operator)?,
                until: until.map(|t| t.timestamp_millis()),
            },
        )
        .await
    }
    pub(crate) async fn invite_member(
        &self,
        group: u64,
        user: u64,
        inviter: u64,
        admin: bool,
    ) -> Result<()> {
        self.change_membership(
            group,
            user,
            Action::Invite {
                admin,
                inviter: id(inviter)?,
            },
        )
        .await
    }
    pub(crate) async fn kick_member(&self, group: u64, user: u64, operator: u64) -> Result<()> {
        self.change_membership(group, user, Action::Kick(id(operator)?))
            .await
    }
    pub(super) async fn ordinary_membership(
        &self,
        group: u64,
        user: u64,
        join: bool,
    ) -> Result<bool> {
        let action = if join { Action::Add } else { Action::Remove };
        Ok(self.apply_membership(group, user, action).await? == Outcome::Applied)
    }
    async fn apply_membership(&self, group: u64, user: u64, action: Action) -> Result<Outcome> {
        let group_id = id(group)?;
        let target = if matches!(action, Action::Dissolve) {
            0
        } else {
            id(user)?
        };
        let change = match action {
            Action::Moderate { operator, until } => Change::Moderate { operator, until },
            Action::Expire(expected) => Change::ExpireMute { expected },
            Action::Add => Change::Join {
                role: 2,
                inviter: None,
            },
            Action::Remove | Action::Kick(_) => Change::Leave,
            Action::Invite { admin, inviter } => Change::Join {
                role: if admin { 1 } else { 2 },
                inviter: Some(inviter),
            },
            Action::Role { admin, operator } => Change::Role {
                role: if admin { 1 } else { 2 },
                operator,
            },
            Action::Transfer(previous) => Change::Transfer { previous },
            Action::Dissolve => Change::AdminDissolve,
        };
        let outcome = if regional::enabled() {
            let subject = if matches!(action, Action::Dissolve) {
                use privchat_logic::channel::catalog::{Query, Reply};
                regional::barrier().await.map_err(regional::failure)?;
                let Reply::Channels(rows, _) = self
                    .entity_reads()
                    .catalog(Query::Group(group_id), true)
                    .await
                    .map_err(regional::failure)?
                else {
                    return Err(ServerError::Database("invalid group response".into()));
                };
                rows.first()
                    .filter(|row| row.channel_id == group_id)
                    .and_then(|row| row.owner_id)
                    .filter(|id| *id > 0)
                    .ok_or_else(|| ServerError::NotFound("group owner unavailable".into()))?
                    as u64
            } else {
                user
            };
            let moderator = if let Action::Kick(actor) = action {
                Some(actor as u64)
            } else {
                None
            };
            if self
                .ordered_membership(group, subject, change, moderator)
                .await?
            {
                return Ok(Outcome::Applied);
            }
            if matches!(action, Action::Add | Action::Invite { .. }) {
                Outcome::Duplicate
            } else {
                Outcome::Missing
            }
        } else {
            let result = self
                .entity_reads()
                .standalone_member(group_id, target, action)
                .await
                .map_err(|e| ServerError::Database(format!("membership write: {e}")))?;
            if result == Outcome::Applied {
                self.membership_committed(group, user, change).await;
            }
            result
        };
        Ok(outcome)
    }
    pub async fn dissolve_group_admin(&self, group_id: u64) -> Result<()> {
        self.change_membership(group_id, 0, Action::Dissolve).await
    }
    pub async fn remove_member_admin(&self, group_id: u64, user_id: u64) -> Result<()> {
        self.change_membership(group_id, user_id, Action::Remove)
            .await
    }
    pub async fn add_member_admin(&self, group_id: u64, user_id: u64) -> Result<()> {
        self.change_membership(group_id, user_id, Action::Add).await
    }
    pub async fn set_member_role_admin(
        &self,
        group_id: u64,
        user_id: u64,
        role: MemberRole,
    ) -> Result<()> {
        self.change_role(group_id, user_id, role, None).await
    }
    pub(crate) async fn set_member_role_as_owner(
        &self,
        group_id: u64,
        user_id: u64,
        role: MemberRole,
        operator: u64,
    ) -> Result<()> {
        self.change_role(group_id, user_id, role, Some(id(operator)?))
            .await
    }
    async fn change_role(
        &self,
        group: u64,
        user: u64,
        role: MemberRole,
        operator: Option<i64>,
    ) -> Result<()> {
        if role == MemberRole::Owner {
            return Err(ServerError::Validation("请使用转让群主接口".into()));
        }
        self.change_membership(
            group,
            user,
            Action::Role {
                admin: role == MemberRole::Admin,
                operator,
            },
        )
        .await
    }
    pub async fn transfer_group_owner(
        &self,
        group_id: u64,
        expected_current_owner: u64,
        new_owner_id: u64,
    ) -> Result<()> {
        if expected_current_owner == new_owner_id {
            return Err(ServerError::Validation("不能把群主转让给自己".into()));
        }
        self.change_membership(
            group_id,
            new_owner_id,
            Action::Transfer(id(expected_current_owner)?),
        )
        .await
    }
}
