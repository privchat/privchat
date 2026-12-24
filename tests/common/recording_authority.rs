use anyhow::Result;
use privchat::regional::{Authority, Image};
use sqlx::PgPool;
use std::sync::Mutex;
pub struct Recorder {
    pub pool: PgPool,
    pub log: Mutex<Vec<Vec<u8>>>,
}
pub async fn project(pool: &PgPool, bytes: &[u8]) -> Result<()> {
    let image: Image = serde_json::from_slice(bytes)?;
    let mut tx = pool.begin().await?;
    image.persist(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}
#[async_trait::async_trait]
impl Authority for Recorder {
    async fn replicate(&self, data: Vec<u8>) -> Result<()> {
        project(&self.pool, &data).await?;
        self.log.lock().unwrap().push(data);
        Ok(())
    }
    async fn barrier(&self) -> Result<()> {
        Ok(())
    }
}
