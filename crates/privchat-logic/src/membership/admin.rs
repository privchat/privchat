//! Standalone membership changes share the regional planner and projection.
use super::{Change, Membership};
use anyhow::{ensure, Result};
use sqlx::{Postgres, Transaction};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Outcome {
    Applied,
    Duplicate,
    Missing,
    Denied,
    Invalid,
}

#[derive(Clone, Copy)]
pub enum Action {
    Add,
    Invite { admin: bool, inviter: i64 },
    Kick(i64),
    Moderate { operator: i64, until: Option<i64> },
    Expire(i64),
    Remove,
    Role { admin: bool, operator: Option<i64> },
    Transfer(i64),
    Dissolve,
}
impl Action {
    fn encode(self, group: i64, user: i64) -> Result<Vec<u8>> {
        let (op, actor) = match self {
            Self::Invite { admin, inviter } => {
                ensure!(inviter > 0, "invalid inviter");
                (if admin { 8 } else { 7 }, inviter)
            }
            Self::Kick(actor) => {
                ensure!(actor > 0, "invalid moderator");
                (9, actor)
            }
            Self::Moderate { operator, until } => {
                ensure!(
                    operator > 0 && until.is_none_or(|t| t > 0),
                    "invalid moderator or deadline"
                );
                (10, operator)
            }
            Self::Expire(expected) => {
                ensure!(expected > 0, "invalid expiry");
                (11, 0)
            }
            Self::Add => (1, 0),
            Self::Remove => (2, 0),
            Self::Role { admin, operator } => {
                ensure!(operator.is_none_or(|v| v > 0), "invalid operator");
                (if admin { 3 } else { 4 }, operator.unwrap_or(0))
            }
            Self::Transfer(owner) => {
                ensure!(owner > 0, "invalid owner");
                (5, owner)
            }
            Self::Dissolve => (6, 0),
        };
        ensure!(
            group > 0 && if op == 6 { user == 0 } else { user > 0 },
            "invalid membership subject"
        );
        let mut buf = Vec::with_capacity(33);
        buf.push(op);
        for field in [group, user, actor] {
            buf.extend_from_slice(&field.to_be_bytes());
        }
        match self {
            Self::Moderate { until, .. } => {
                buf.extend_from_slice(&until.unwrap_or_default().to_be_bytes())
            }
            Self::Expire(expected) => buf.extend_from_slice(&expected.to_be_bytes()),
            _ => {}
        }
        Ok(buf)
    }
}

async fn apply(tx: &mut Transaction<'_, Postgres>, data: &[u8]) -> Result<Outcome> {
    ensure!(
        matches!(
            (data.first().copied(), data.len()),
            (Some(1..=9), 25) | (Some(10 | 11), 33)
        ),
        "invalid membership frame"
    );
    let group = i64::from_be_bytes(data[1..9].try_into()?);
    let user = i64::from_be_bytes(data[9..17].try_into()?);
    let actor = i64::from_be_bytes(data[17..25].try_into()?);
    let op = data[0];
    let deadline = if op >= 10 {
        i64::from_be_bytes(data[25..].try_into()?)
    } else {
        0
    };
    ensure!(
        group > 0
            && match op {
                1 | 2 => user > 0 && actor == 0,
                3 | 4 => user > 0 && actor >= 0,
                5 | 7..=9 => user > 0 && actor > 0,
                10 => user > 0 && actor > 0 && deadline >= 0,
                11 => user > 0 && actor == 0 && deadline > 0,
                6 => user == 0 && actor == 0,
                _ => false,
            },
        "invalid membership command"
    );
    let state: Option<i64> = sqlx::query_scalar(
        "SELECT g.owner_id
        FROM privchat_channels c JOIN privchat_groups g USING(group_id)
        WHERE c.channel_id=$1 AND c.group_id=$1 AND c.channel_type=1 FOR UPDATE OF c,g",
    )
    .bind(group)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(owner) = state else {
        return Ok(Outcome::Missing);
    };
    // A lock wait may span a membership change. Read roles in a fresh
    // READ COMMITTED statement after acquiring both parent locks.
    let role: Option<i16> = sqlx::query_scalar(
        "SELECT role FROM privchat_group_members
        WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL",
    )
    .bind(group)
    .bind(user)
    .fetch_optional(&mut **tx)
    .await?;
    if matches!(op, 7..=9) {
        let allowed:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM privchat_group_members m
            JOIN privchat_groups g USING(group_id) WHERE m.group_id=$1 AND m.user_id=$2 AND m.left_at IS NULL
            AND (m.role IN (0,1) OR ($3 AND g.allow_member_invite)))")
            .bind(group).bind(actor).bind(op==7).fetch_one(&mut **tx).await?;
        if !allowed || (op == 8 && owner != actor) {
            return Ok(Outcome::Denied);
        }
    }
    let change = match op {
        1 | 7 | 8 if role.is_some() => return Ok(Outcome::Duplicate),
        7 | 8 => Change::Join {
            role: if op == 8 { 1 } else { 2 },
            inviter: Some(actor),
        },
        1 => Change::Join {
            role: 2,
            inviter: None,
        },
        3..=5 if actor != 0 && actor != owner => return Ok(Outcome::Denied),
        2..=5 | 9 if user == owner || role == Some(0) => return Ok(Outcome::Invalid),
        2..=4 | 9 if role.is_none() => return Ok(Outcome::Missing),
        2 | 9 => Change::Leave,
        3 | 4 => Change::Role {
            role: if op == 3 { 1 } else { 2 },
            operator: (actor > 0).then_some(actor),
        },
        5 if role.is_none() => return Ok(Outcome::Invalid),
        5 => Change::Transfer { previous: actor },
        6 => Change::AdminDissolve,
        10 | 11 if role.is_none() => return Ok(Outcome::Missing),
        10 => {
            let actor_role: Option<i16>=sqlx::query_scalar("SELECT role FROM privchat_group_members WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL FOR SHARE")
                .bind(group).bind(actor).fetch_optional(&mut **tx).await?;
            let Some(r @ (0 | 1)) = actor_role else {
                return Ok(Outcome::Denied);
            };
            if (r == 0) != (owner == actor)
                || user == owner
                || super::can_moderate_mute(
                    actor as u64,
                    user as u64,
                    super::MemberRole::from_i16(r),
                    super::MemberRole::from_i16(role.unwrap()),
                )
                .is_err()
            {
                return Ok(Outcome::Denied);
            }
            Change::Moderate {
                operator: actor,
                until: (deadline > 0).then_some(deadline),
            }
        }
        11 => Change::ExpireMute { expected: deadline },
        _ => unreachable!(),
    };
    let target = if op == 6 { owner } else { user };
    let Some(plan) = Membership::plan(tx, group, target, change).await? else {
        return Ok(if matches!(op, 1 | 7 | 8) {
            Outcome::Duplicate
        } else {
            Outcome::Missing
        });
    };
    plan.persist(tx).await?;
    Ok(Outcome::Applied)
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(tx: &mut Transaction<'_, Postgres>, data: &[u8]) -> Result<Vec<u8>> {
    let result = apply(tx, data).await?;
    let mut reply = data.to_vec();
    reply.push(result as u8);
    Ok(reply)
}

impl crate::channel::entities::Reads<'_> {
    pub async fn standalone_member(
        &self,
        group: i64,
        user: i64,
        action: Action,
    ) -> Result<Outcome> {
        let data = action.encode(group, user)?;
        #[cfg(feature = "directory-link")]
        if let Some(link) = self.remote() {
            let grant = link.view.projection_grant()?;
            let reply = link.standalone_member(&data).await?;
            ensure!(
                link.view.locally_ready() && link.view.projection_grant()? == grant,
                "membership lease changed"
            );
            ensure!(
                reply.len() == data.len() + 1 && reply.starts_with(&data),
                "wrong membership reply"
            );
            return Ok(match reply[data.len()] {
                0 => Outcome::Applied,
                1 => Outcome::Duplicate,
                2 => Outcome::Missing,
                3 => Outcome::Denied,
                4 => Outcome::Invalid,
                _ => anyhow::bail!("invalid membership outcome"),
            });
        }
        let mut tx = self.pool()?.begin().await?;
        let outcome = apply(&mut tx, &data).await?;
        tx.commit().await?;
        Ok(outcome)
    }
}
