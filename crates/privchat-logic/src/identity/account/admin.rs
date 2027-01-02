//! Administrative changes never carry credential or QR columns.
use super::{record, Account};
use anyhow::{ensure, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};
const MAX: u64 = 128 * 1024;
fn codec(n: u64) -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(n)
        .reject_trailing_bytes()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Patch {
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub avatar_url: Option<String>,
    pub status: Option<i16>,
}
#[derive(Serialize, Deserialize, PartialEq)]
pub enum Action {
    Edit(Patch),
    Touch,
}
#[derive(Serialize, Deserialize, PartialEq)]
pub struct Command {
    pub user: i64,
    pub action: Action,
}

#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub struct Updated {
    pub user_id: i64,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub avatar_url: Option<String>,
    pub user_type: i16,
    pub status: i16,
    pub privacy: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_active_at: Option<i64>,
    pub business_system_id: Option<String>,
    pub previous_status: i16,
    previous: i64,
    sync_version: i64,
}
#[derive(Serialize, Deserialize)]
pub enum Reply {
    Missing,
    Duplicate(String),
    Applied(Box<Updated>),
}

impl Command {
    fn patch(&self) -> Result<Patch> {
        ensure!(self.user > 0, "invalid account");
        let Action::Edit(p) = &self.action else {
            return Ok(Patch::default());
        };
        ensure!(
            p.status.is_none_or(|s| (0..=3).contains(&s)),
            "invalid status"
        );
        let mut p = p.clone();
        p.username = p.username.map(|s| s.trim().to_owned());
        p.email = p.email.map(|s| s.trim().to_lowercase());
        Ok(p)
    }
    async fn execute(&self, tx: &mut Transaction<'_, Postgres>) -> Result<Reply> {
        let p = self.patch()?;
        let username = p.username.as_deref().filter(|s| !s.is_empty());
        let email = p.email.as_deref().filter(|s| !s.is_empty());
        if username.is_some() || email.is_some() {
            super::super::create::lock_names(tx, username, email).await?;
        }
        let Some((previous,previous_status))=sqlx::query_as::<_,(i64,i16)>(
 "SELECT sync_version,coalesce(status,0)::smallint FROM privchat_users WHERE user_id=$1 FOR UPDATE")
 .bind(self.user).fetch_optional(&mut **tx).await? else{return Ok(Reply::Missing)};
        if username.is_some() || email.is_some() {
            let (name, taken): (bool, bool) = sqlx::query_as(
                "SELECT
 EXISTS(SELECT FROM privchat_users WHERE user_id<>$1 AND lower(username)=lower($2)),
 EXISTS(SELECT FROM privchat_users WHERE user_id<>$1 AND lower(email)=lower($3))",
            )
            .bind(self.user)
            .bind(username)
            .bind(email)
            .fetch_one(&mut **tx)
            .await?;
            if name || taken {
                return Ok(Reply::Duplicate(
                    if name {
                        "privchat_users_username_key"
                    } else {
                        "privchat_users_email_key"
                    }
                    .into(),
                ));
            }
        }
        let mut save = sqlx::Acquire::begin(&mut *tx).await?;
        let now = chrono::Utc::now().timestamp_millis();
        let mut q = sqlx::QueryBuilder::<Postgres>::new("UPDATE privchat_users SET updated_at=");
        q.push_bind(now);
        if p.username.is_some() {
            q.push(",username=").push_bind(username);
        }
        if p.email.is_some() {
            q.push(",email=").push_bind(email);
        }
        if let Some(s) = &p.display_name {
            q.push(",display_name=").push_bind(s);
        }
        if let Some(s) = &p.phone {
            q.push(",phone=").push_bind(s);
        }
        if let Some(s) = &p.avatar_url {
            q.push(",avatar_url=").push_bind(s);
        }
        if let Some(s) = p.status {
            q.push(",status=").push_bind(s);
        }
        if matches!(self.action, Action::Touch) {
            q.push(",last_active_at=").push_bind(now);
        }
        q.push(" WHERE user_id=").push_bind(self.user).push(" RETURNING user_id,username,display_name,email,phone,avatar_url,
 coalesce(user_type,0)::smallint AS user_type,coalesce(status,0)::smallint AS status,
 coalesce(privacy_settings,'{}')::text AS privacy,created_at,updated_at,last_active_at,business_system_id,sync_version,")
 .push_bind(previous).push(" AS previous,").push_bind(previous_status).push(" AS previous_status");
        match q.build_query_as::<Updated>().fetch_one(&mut *save).await {
            Ok(row) => {
                save.commit().await?;
                Ok(Reply::Applied(Box::new(row)))
            }
            Err(e) => {
                let Some(db) = e.as_database_error().filter(|d| d.is_unique_violation()) else {
                    return Err(e.into());
                };
                save.rollback().await?;
                Ok(Reply::Duplicate(
                    db.constraint().unwrap_or("unknown_unique").to_owned(),
                ))
            }
        }
    }
    fn verify(&self, r: &Reply) -> Result<Option<Account>> {
        let Reply::Applied(row) = r else {
            return Ok(None);
        };
        let p = self.patch()?;
        ensure!(
            row.user_id == self.user && row.updated_at > 0,
            "admin account mismatch"
        );
        let mut fields = record::Row::new();
        fields.insert("updated_at".into(), row.updated_at.into());
        fields.insert("sync_version".into(), row.sync_version.into());
        macro_rules! check {
            ($field:ident,$value:expr) => {{
                let expected = $value;
                ensure!(row.$field == expected, "admin field mismatch");
                fields.insert(
                    stringify!($field).into(),
                    serde_json::to_value(&row.$field)?,
                );
            }};
        }
        if p.username.is_some() {
            check!(username, p.username.filter(|v| !v.is_empty()));
        }
        if p.email.is_some() {
            check!(email, p.email.filter(|v| !v.is_empty()));
        }
        if p.phone.is_some() {
            check!(phone, p.phone);
        }
        if p.display_name.is_some() {
            check!(display_name, p.display_name);
        }
        if p.avatar_url.is_some() {
            check!(avatar_url, p.avatar_url);
        }
        if let Some(status) = p.status {
            check!(status, status);
        } else {
            ensure!(
                row.status == row.previous_status,
                "unexpected status change"
            );
        }
        if matches!(self.action, Action::Touch) {
            check!(last_active_at, Some(row.updated_at));
        }
        serde_json::from_str::<serde_json::Value>(&row.privacy)?;
        let delta = Account(record::Account {
            user: self.user,
            previous: Some(row.previous),
            fields,
        });
        delta.validate()?;
        Ok(Some(delta))
    }
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
    plan: bool,
) -> Result<Vec<u8>> {
    let cmd: Command = codec(MAX).deserialize(data)?;
    let reply = cmd.execute(tx).await?;
    cmd.verify(&reply)?;
    Ok(codec(4 * MAX).serialize(&(cmd, plan, reply))?)
}

impl crate::channel::entities::Reads<'_> {
    pub async fn administer(&self, cmd: Command, plan: bool) -> Result<(Reply, Option<Account>)> {
        cmd.patch()?;
        ensure!(
            codec(MAX).serialized_size(&cmd)? <= MAX,
            "admin request too large"
        );
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let bytes = remote
                .administer(&codec(MAX).serialize(&cmd)?, plan)
                .await?;
            let (echo, mode, reply): (Command, bool, Reply) = codec(4 * MAX).deserialize(&bytes)?;
            ensure!(echo == cmd && mode == plan, "admin response mismatch");
            let change = cmd.verify(&reply)?;
            return Ok((reply, if plan { change } else { None }));
        }
        let mut tx = self.pool()?.begin().await?;
        let reply = cmd.execute(&mut tx).await?;
        let change = cmd.verify(&reply)?;
        if plan {
            tx.rollback().await?;
        } else {
            tx.commit().await?;
        }
        Ok((reply, if plan { change } else { None }))
    }
}
