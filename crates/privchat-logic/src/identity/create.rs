//! The caller owns account ordering, QR retries and the transaction boundary.
use sqlx::{PgPool, Postgres, Transaction};

pub struct NewAccount<'a> {
    pub id: Option<i64>,
    pub username: Option<&'a str>,
    pub password_hash: Option<&'a str>,
    pub phone: Option<&'a str>,
    pub email: Option<&'a str>,
    pub display_name: Option<&'a str>,
    pub avatar_url: Option<&'a str>,
    pub user_type: i16,
    pub status: i16,
    pub privacy: &'a serde_json::Value,
    pub created: i64,
    pub updated: i64,
    pub active: Option<i64>,
    pub business: Option<&'a str>,
}

impl NewAccount<'_> {
    /// Preserve the legacy diagnostic order in one snapshot. Unique constraints
    /// still arbitrate concurrent insertions after this read.
    pub async fn conflict(&self, pool: &PgPool) -> Result<Option<String>, sqlx::Error> {
        let (id, name, email): (bool, bool, bool) = sqlx::query_as(
            "SELECT EXISTS(SELECT FROM privchat_users WHERE user_id=$1),
             EXISTS(SELECT FROM privchat_users WHERE lower(username)=lower($2)),
             EXISTS(SELECT FROM privchat_users WHERE lower(email)=lower($3))",
        )
        .bind(self.id)
        .bind(self.username)
        .bind(self.email)
        .fetch_one(pool)
        .await?;
        Ok(if let Some(value) = self.id.filter(|_| id) {
            Some(format!("User with id {value} already exists"))
        } else if name {
            Some("Username already exists".into())
        } else if email {
            Some("Email already exists".into())
        } else {
            None
        })
    }

    pub async fn insert(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        qr: &str,
    ) -> Result<i64, sqlx::Error> {
        const PREFIX: &str = "INSERT INTO privchat_users (
            username,password_hash,phone,email,display_name,avatar_url,user_type,status,
            privacy_settings,created_at,updated_at,last_active_at,business_system_id,qr_key,user_id
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,";
        let suffix = if self.id.is_some() {
            "$15) RETURNING user_id"
        } else {
            "DEFAULT) RETURNING user_id"
        };
        let sql = [PREFIX, suffix].concat();
        let mut query = sqlx::query_scalar(&sql)
            .bind(self.username)
            .bind(self.password_hash)
            .bind(self.phone)
            .bind(self.email)
            .bind(self.display_name)
            .bind(self.avatar_url)
            .bind(self.user_type)
            .bind(self.status)
            .bind(self.privacy)
            .bind(self.created)
            .bind(self.updated)
            .bind(self.active)
            .bind(self.business)
            .bind(qr);
        if let Some(id) = self.id {
            query = query.bind(id);
        }
        query.fetch_one(&mut **tx).await
    }
}
