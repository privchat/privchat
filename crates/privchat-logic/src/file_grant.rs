//! Issue on the trusted application side, consume only from a live File lease.
use crate::file_upload::{FileUploadRepository, PublishedUpload};
use crate::placement::UploadPlacement;
use anyhow::{ensure, Context, Result};
use privchat_internal::{
    directory_link::publish::{Commit, Outcome, Reservation},
    file_upload::FileType,
};
use sqlx::PgPool;
use std::sync::Arc;

/// Open on exactly one private File volume. Never return its bearer to the
/// application before the matching publication grant commits in PostgreSQL.
pub async fn open_private(
    pool: &PgPool,
    owner: &privchat_internal::file_open::Opener,
    ids: privchat_internal::file_open::SessionIds,
    input: privchat_internal::file_open::NewSession,
    trace: uuid::Uuid,
) -> Result<privchat_internal::file_open::Opened> {
    let cluster = owner
        .completion_cluster
        .as_deref()
        .context("private completion disabled")?;
    let mut upload = [0; 16];
    hex::decode_to_slice(&ids.upload_id, &mut upload)?;
    let opened = owner.create(ids, input.clone(), trace).await?;
    let grant = Reservation {
        upload,
        source: opened.source.context("missing private File source")?,
        input,
    };
    use sha2::{Digest, Sha256};
    let callback: [u8; 32] = Sha256::digest(opened.token.as_bytes()).into();
    if owner.remote_grants() {
        owner.grant(&opened, callback, &grant, trace).await?;
    } else {
        issue(
            pool,
            cluster,
            &opened.node,
            &grant,
            opened.expiry,
            Some(callback),
        )
        .await?;
    }
    Ok(opened)
}

pub(crate) async fn issue(
    pool: &PgPool,
    cluster: &str,
    node: &str,
    q: &Reservation,
    expiry: i64,
    callback: Option<[u8; 32]>,
) -> Result<()> {
    let bytes = q.encode()?;
    let mut tx = pool.begin().await?;
    sqlx::query(
        "DELETE FROM public.privchat_file_publication_grants WHERE file_id IN
        (SELECT file_id FROM public.privchat_file_publication_grants WHERE expires_at < now()
         ORDER BY expires_at LIMIT 16 FOR UPDATE SKIP LOCKED)",
    )
    .execute(&mut *tx)
    .await?;
    let inserted = sqlx::query(
        "INSERT INTO public.privchat_file_publication_grants
        (file_id,cluster,node,identity,expires_at,callback_sha256)
        SELECT $1,$2,$3,$4,to_timestamp($5),$6 WHERE to_timestamp($5)>now()
        AND to_timestamp($5)<=now()+interval '24 hours 1 minute'
        ON CONFLICT(file_id) DO NOTHING",
    )
    .bind(q.input.reserved_file_id as i64)
    .bind(cluster)
    .bind(node)
    .bind(bytes.as_ref())
    .bind(expiry as f64)
    .bind(callback.as_ref().map(|x| x.as_slice()))
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        // Another Logic seed may have committed before a lost response.
        // A replay must never extend expiry or change any frozen field.
        let same: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1
            FROM public.privchat_file_publication_grants WHERE file_id=$1 AND cluster=$2
            AND node=$3 AND identity=$4 AND expires_at=to_timestamp($5)
            AND callback_sha256 IS NOT DISTINCT FROM $6
            AND expires_at>clock_timestamp() AND sealed IS NULL)",
        )
        .bind(q.input.reserved_file_id as i64)
        .bind(cluster)
        .bind(node)
        .bind(bytes.as_ref())
        .bind(expiry as f64)
        .bind(callback.as_ref().map(|x| x.as_slice()))
        .fetch_one(&mut *tx)
        .await?;
        ensure!(same, "conflicting or expired grant");
    }
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn resolve(
    pool: &PgPool,
    cluster: &str,
    node: &str,
    q: Reservation,
    commit: Option<Commit>,
) -> Result<Option<Outcome>> {
    let identity = q.encode()?;
    let id = q.input.reserved_file_id;
    let mut tx = pool.begin().await?;
    let (published, callback):(Option<Vec<u8>>, Option<Vec<u8>>)=sqlx::query_as("SELECT sealed,callback_sha256 FROM public.privchat_file_publication_grants
        WHERE file_id=$1 AND cluster=$2 AND node=$3 AND identity=$4 AND expires_at>clock_timestamp() FOR UPDATE")
        .bind(id as i64).bind(cluster).bind(node).bind(identity.as_ref()).fetch_one(&mut *tx).await?;
    let existing = FileUploadRepository::get_by_file_id_within(&mut tx, id).await?;
    let (stored, sealed) = if let Some(seal) = published {
        let row = existing.context("publication retired")?;
        ensure!(
            row.uploader_id == q.input.uploader_id
                && row.file_type.as_str() == q.input.file_type
                && row
                    .object
                    .plaintext_sha256
                    .eq_ignore_ascii_case(&q.input.plaintext_sha256)
                && row.object.plaintext_size == q.input.plaintext_size,
            "publication changed"
        );
        tx.rollback().await?;
        (row, seal.as_slice().try_into()?)
    } else {
        ensure!(existing.is_none(), "reserved ID already in use");
        let Some(c) = commit else {
            tx.rollback().await?;
            return Ok(None);
        };
        let path = q.path(Some(&c.sealed))?;
        let i = q.input;
        let upload = PublishedUpload {
            file_id: id,
            uploader_id: i.uploader_id,
            uploader_ip: None,
            original_filename: i.filename,
            file_type: FileType::from_str(&i.file_type).context("file type")?,
            mime_type: i.mime_type,
            business_type: i.business_type,
            business_id: c.business_id,
            placement: UploadPlacement {
                plaintext_sha256: i.plaintext_sha256,
                plaintext_size: i.plaintext_size,
                sealed_sha256: hex::encode(c.sealed),
                sealed_size: i.total_size,
                my_path: path,
                my_source_id: q.source as i32,
                format_version: i.format_version,
                encryption_key_id: i.encryption_key_id,
            },
        };
        let changed = sqlx::query(
            "UPDATE public.privchat_file_publication_grants SET sealed=$2
            WHERE file_id=$1 AND sealed IS NULL AND expires_at>clock_timestamp()",
        )
        .bind(id as i64)
        .bind(c.sealed.as_slice())
        .execute(&mut *tx)
        .await?;
        ensure!(changed.rows_affected() == 1, "expired grant");
        (
            FileUploadRepository::new(Arc::new(pool.clone()))
                .record_in(tx, upload, callback.as_deref())
                .await?,
            c.sealed,
        )
    };
    Ok(Some(Outcome {
        sealed,
        source: stored.object.storage_source_id,
        path: stored.object.file_path,
        uploaded_at: stored.uploaded_at,
    }))
}

/// Serialize with resolve() before reading object coordinates. A purged grant
/// does not imply that an object is unreferenced. Dedup can outlive its uploader.
pub(crate) async fn referenced_after_expiry(
    pool: &PgPool, cluster: &str, node: &str, q: Reservation, expires: i64,
) -> Result<bool> {
    let identity = q.encode()?;
    let path = q.path(None)?;
    let id = i64::try_from(q.input.reserved_file_id)?;
    let mut tx = pool.begin().await?;
    let expired: bool = sqlx::query_scalar("SELECT to_timestamp($1) < clock_timestamp()")
        .bind(expires as f64).fetch_one(&mut *tx).await?;
    ensure!(expired, "session still live");
    let authorized: Option<bool> = sqlx::query_scalar(
        "SELECT cluster=$2 AND node=$3 AND identity=$4 AND expires_at < clock_timestamp()
         FROM public.privchat_file_publication_grants WHERE file_id=$1 FOR UPDATE",
    ).bind(id).bind(cluster).bind(node).bind(identity.as_ref()).fetch_optional(&mut *tx).await?;
    ensure!(authorized != Some(false), "live or mismatched grant");
    if let Some(row) = FileUploadRepository::get_by_file_id_within(&mut tx, q.input.reserved_file_id).await? {
        ensure!(row.uploader_id == q.input.uploader_id
            && row.file_type.as_str() == q.input.file_type
            && row.object.plaintext_size == q.input.plaintext_size
            && row.object.plaintext_sha256.eq_ignore_ascii_case(&q.input.plaintext_sha256),
            "publication identity mismatch");
    }
    let referenced: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM public.privchat_attachment_objects
          WHERE storage_source_id=$1 AND file_path=$2)",
    ).bind(q.source as i32).bind(path).fetch_one(&mut *tx).await?;
    tx.rollback().await?;
    Ok(referenced)
}
