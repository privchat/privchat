use anyhow::{ensure, Result};
use sqlx::PgPool;
use tokio::sync::Semaphore;

// The permit follows the CPU job even when its calling connection disappears.
static VERIFY: Semaphore = Semaphore::const_new(32);

async fn check(pool: &PgPool, account: &str, password: &str) -> Result<i64> {
    ensure!(
        !account.is_empty() && account.len() + password.len() <= 65536 - 20,
        "invalid credential size"
    );
    let row: Option<(i64, Option<String>)> = sqlx::query_as(
        "SELECT user_id,password_hash FROM privchat_users WHERE user_id=COALESCE(
        (SELECT user_id FROM privchat_users WHERE lower(username)=lower($1)),
        (SELECT user_id FROM privchat_users WHERE lower(email)=lower($1)))",
    )
    .bind(account)
    .fetch_optional(pool)
    .await?;
    let Some((id, hash)) = row else { return Ok(0) };
    ensure!(id > 0, "invalid account id");
    let Some(hash) = hash else { return Ok(-1) };
    let permit = VERIFY.try_acquire()?;
    let password = password.to_owned();
    let valid = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        bcrypt::verify(password, &hash)
    })
    .await??;
    Ok(if valid { id } else { 0 })
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &PgPool, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        (21..=65536).contains(&data.len()),
        "invalid credential size"
    );
    let n = u32::from_be_bytes(data[16..20].try_into()?) as usize;
    ensure!(n > 0 && n <= data.len() - 20, "invalid account length");
    let (name, secret) = data[20..].split_at(n);
    let result = check(
        pool,
        std::str::from_utf8(name)?,
        std::str::from_utf8(secret)?,
    )
    .await?;
    let mut reply = data[..16].to_vec();
    reply.extend(result.to_be_bytes());
    Ok(reply)
}

pub enum Verification {
    Invalid,
    External,
    Valid(u64),
}

impl crate::channel::entities::Reads<'_> {
    pub async fn verify_builtin(&self, account: &str, password: &str) -> Result<Verification> {
        ensure!(
            !account.is_empty() && account.len() + password.len() <= 65536 - 20,
            "invalid credential size"
        );
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let mut data = uuid::Uuid::new_v4().as_bytes().to_vec();
            data.extend((account.len() as u32).to_be_bytes());
            data.extend(account.as_bytes());
            data.extend(password.as_bytes());
            return Verification::decode(remote.verify_builtin(&data).await?);
        }
        Verification::decode(check(self.pool()?, account, password).await?)
    }
}
impl Verification {
    fn decode(code: i64) -> Result<Self> {
        match code {
            0 => Ok(Self::Invalid),
            -1 => Ok(Self::External),
            1.. => Ok(Self::Valid(code as u64)),
            _ => anyhow::bail!("invalid credential result"),
        }
    }
}
