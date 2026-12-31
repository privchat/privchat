use super::{DeviceChange, Pending};
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

#[derive(Serialize, Deserialize, PartialEq)]
pub enum Action {
    Register {
        id: Uuid,
        kind: String,
        name: String,
        model: String,
        os: String,
        app: String,
        ip: String,
    },
    KickOthers(Uuid, String),
    Kick(Uuid, Option<Uuid>, String),
    Increment(Uuid, String),
    Logout(Uuid, i64),
    Bump,
    Revoke(String),
    Reactivate(Uuid),
    Observe(Uuid, i64, String),
    CorrectOhos(Uuid, i64),
}

#[derive(Serialize, Deserialize, PartialEq)]
pub struct Command {
    pub user: i64,
    pub now: i64,
    pub action: Action,
}

#[derive(Serialize, Deserialize)]
pub enum Outcome {
    Registered(bool, i64),
    Kicked(Vec<(Uuid, Option<String>, String, i64)>),
    Count(u64),
    Version(i64),
    InvalidVersion,
    Done,
}
pub type Reply = (Outcome, Option<DeviceChange>);

impl Command {
    fn validate(&self) -> Result<()> {
        use Action::*;
        ensure!(self.user > 0 && self.now > 0, "invalid device command");
        let id = match &self.action {
            Register { id, .. }
            | KickOthers(id, _)
            | Increment(id, _)
            | Logout(id, _)
            | Reactivate(id) => id,
            Kick(id, by, _) => {
                ensure!(by.is_none_or(|v| !v.is_nil()), "invalid operator");
                id
            }
            CorrectOhos(id, v) | Observe(id, v, _) => {
                ensure!(*v > 0, "invalid observation version");
                id
            }
            Bump | Revoke(_) => return Ok(()),
        };
        ensure!(!id.is_nil(), "invalid device");
        Ok(())
    }

    async fn apply(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Outcome> {
        use Action::*;
        let user = self.user;
        let now = self.now;
        Ok(match &self.action {
            Register{id,kind,name,model,os,app,ip}=>{
                // Re-login invalidates previous tokens even when logout was lost.
                // Only kicked and revoked sessions can be restored by login.
                let version:i64=sqlx::query_scalar("INSERT /* device registration */ INTO privchat_devices (
                    device_id,user_id,device_type,device_name,device_model,os_version,app_version,
                    session_version,session_state,last_active_at,last_ip,created_at)
                    VALUES($1,$2,$3,$4,$5,$6,$7,1,0,$8,$9,$8)
                    ON CONFLICT(user_id,device_id) DO UPDATE SET
                    device_type=CASE WHEN EXCLUDED.device_type='ohos' THEN 'ohos' ELSE privchat_devices.device_type END,
                    device_name=EXCLUDED.device_name,device_model=EXCLUDED.device_model,
                    os_version=EXCLUDED.os_version,app_version=EXCLUDED.app_version,
                    last_active_at=EXCLUDED.last_active_at,last_ip=EXCLUDED.last_ip,
                    session_version=privchat_devices.session_version+1,
                    session_state=CASE WHEN privchat_devices.session_state IN (1,3) THEN 0 ELSE privchat_devices.session_state END,
                    kicked_at=CASE WHEN privchat_devices.session_state IN (1,3) THEN NULL ELSE privchat_devices.kicked_at END,
                    kicked_by_device_id=CASE WHEN privchat_devices.session_state IN (1,3) THEN NULL ELSE privchat_devices.kicked_by_device_id END,
                    kicked_reason=CASE WHEN privchat_devices.session_state IN (1,3) THEN NULL ELSE privchat_devices.kicked_reason END
                    RETURNING session_version")
                    .bind(id).bind(user).bind(kind).bind(name).bind(model).bind(os).bind(app).bind(now).bind(ip)
                    .fetch_one(&mut **tx).await?;
                Outcome::Registered(version==1,version)
            }
            KickOthers(id,reason)=>Outcome::Kicked(sqlx::query_as("UPDATE privchat_devices SET
                session_version=session_version+1,session_state=1,kicked_at=$1,kicked_by_device_id=$2,
                kicked_reason=$3,updated_at=$1 WHERE user_id=$4 AND device_id<>$2 AND session_state=0
                RETURNING device_id,device_name,device_type,session_version")
                .bind(now).bind(id).bind(reason).bind(user).fetch_all(&mut **tx).await?),
            Kick(id,by,reason)=>Outcome::Count(sqlx::query("UPDATE privchat_devices SET
                session_version=session_version+1,session_state=1,kicked_at=$1,kicked_by_device_id=$2,
                kicked_reason=$3,updated_at=$1 WHERE user_id=$4 AND device_id=$5 AND session_state=0")
                .bind(now).bind(by).bind(reason).bind(user).bind(id).execute(&mut **tx).await?.rows_affected()),
            Increment(id,reason)=>Outcome::Version(sqlx::query_scalar("UPDATE privchat_devices SET
                session_version=session_version+1,kicked_reason=$1,updated_at=$2
                WHERE user_id=$3 AND device_id=$4 RETURNING session_version")
                .bind(reason).bind(now).bind(user).bind(id).fetch_one(&mut **tx).await?),
            Logout(id,version)=>{
                let current:i64=sqlx::query_scalar("SELECT session_version FROM privchat_devices
                    WHERE user_id=$1 AND device_id=$2 FOR UPDATE")
                    .bind(user).bind(id).fetch_one(&mut **tx).await?;
                if *version<=0 || current<*version {return Ok(Outcome::InvalidVersion)}
                if current==*version {
                    sqlx::query("UPDATE /* device logout */ privchat_devices SET session_version=session_version+1,
                        kicked_reason='user_logout' WHERE user_id=$1 AND device_id=$2")
                        .bind(user).bind(id).execute(&mut **tx).await?;
                }
                Outcome::Done
            }
            Bump=>Outcome::Count(sqlx::query("UPDATE privchat_devices SET session_version=session_version+1,
                updated_at=$1 WHERE user_id=$2 AND session_state=0")
                .bind(now).bind(user).execute(&mut **tx).await?.rows_affected()),
            Revoke(reason)=>Outcome::Count(sqlx::query("UPDATE privchat_devices SET session_version=session_version+1,
                session_state=3,kicked_at=$1,kicked_reason=$2,updated_at=$1 WHERE user_id=$3 AND session_state=0")
                .bind(now).bind(reason).bind(user).execute(&mut **tx).await?.rows_affected()),
            Reactivate(id)=>{
                sqlx::query("UPDATE privchat_devices SET session_state=0,kicked_at=NULL,kicked_by_device_id=NULL,
                    kicked_reason=NULL,updated_at=$1 WHERE user_id=$2 AND device_id=$3")
                    .bind(now).bind(user).bind(id).execute(&mut **tx).await?;
                Outcome::Done
            }
            CorrectOhos(id,version)=>{
                sqlx::query("UPDATE privchat_devices SET device_type='ohos'
                    WHERE user_id=$1 AND device_id=$2 AND session_version=$3
                    AND session_state=0 AND device_type IN ('linux','unknown')")
                    .bind(user).bind(id).bind(version).execute(&mut **tx).await?;
                Outcome::Done
            }
            Observe(id,version,ip)=>{
                sqlx::query("UPDATE /* device activity */ privchat_devices SET last_active_at=$1,last_ip=$2
                    WHERE user_id=$3 AND device_id=$4 AND session_version=$5 AND session_state=0
                    AND (last_active_at IS NULL OR last_active_at <= $1)")
                    .bind(now).bind(ip).bind(user).bind(id).bind(version).execute(&mut **tx).await?;
                Outcome::Done
            }
        })
    }
}

pub async fn execute(pool: &PgPool, q: &Command, regional: bool) -> Result<Reply> {
    q.validate()?;
    let mut tx = pool.begin().await?;
    if !regional || matches!(q.action, Action::Observe(..)) {
        let outcome = q.apply(&mut tx).await?;
        tx.commit().await?;
        return Ok((outcome, None));
    }
    let pending = Pending::begin(&mut tx, q.user).await?;
    let outcome = q.apply(&mut tx).await?;
    let change = pending.prepare(&mut tx).await?;
    tx.rollback().await?;
    if let Some(image) = &change {
        image.validate()?;
    }
    Ok((outcome, change))
}

#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(1024 * 1024)
        .reject_trailing_bytes()
}

#[cfg(feature = "directory-link")]
pub(crate) async fn standalone(tx: &mut Transaction<'_, Postgres>, data: &[u8]) -> Result<Vec<u8>> {
    let q: Command = codec().deserialize(data)?;
    q.validate()?;
    let result = q.apply(tx).await?;
    Ok(codec().serialize(&(&q, false, result, None::<DeviceChange>))?)
}

#[cfg(feature = "directory-link")]
pub(crate) async fn plan(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    let q: Command = codec().deserialize(data)?;
    let (result, image) = execute(pool, &q, true).await?;
    Ok(codec().serialize(&(&q, true, result, image))?)
}

#[cfg(feature = "directory-link")]
pub async fn remote(
    link: &privchat_internal::directory_link::moderation::Remote<'_>,
    q: &Command,
    regional: bool,
) -> Result<Reply> {
    q.validate()?;
    let data = link
        .device_command(&codec().serialize(q)?, regional)
        .await?;
    let (echo, mode, result, image): (Command, bool, Outcome, Option<DeviceChange>) =
        codec().deserialize(&data)?;
    ensure!(echo == *q && mode == regional, "device command mismatch");
    if let Some(change) = &image {
        ensure!(
            regional && change.user() == q.user,
            "invalid device command owner"
        );
        change.validate()?;
    }
    use Action::*;
    use Outcome::*;
    let changed = match (&q.action, &result) {
        (Register { .. }, Registered(new, v)) if *v > 0 && *new == (*v == 1) => true,
        (KickOthers(except, _), Kicked(rows))
            if rows.iter().all(|(id, _, _, v)| id != except && *v > 1) =>
        {
            !rows.is_empty()
        }
        (Kick(..), Count(n)) if *n <= 1 => *n == 1,
        (Increment(..), Version(v)) if *v > 1 => true,
        (Bump | Revoke(_), Count(n)) => *n > 0,
        (Logout(..), InvalidVersion) | (Observe(..), Done) => false,
        (CorrectOhos(..) | Reactivate(_) | Logout(..), Done) => image.is_some(),
        _ => anyhow::bail!("invalid device outcome"),
    };
    ensure!(
        image.is_some() == (regional && changed),
        "missing or unexpected device change"
    );
    Ok((result, image))
}
