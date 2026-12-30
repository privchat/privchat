// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Embedded Logic adapter for the existing upload API.
use crate::error::Result;
use crate::model::file_upload::{AttachmentObject, FileMetadata};
use privchat_logic::file_upload::FileUploadRepository as Uploads;
pub use privchat_logic::file_upload::ReferenceMetadata;
use sqlx::PgPool;
use std::sync::Arc;

#[derive(Clone)]
pub struct FileUploadRepository(Uploads);

impl FileUploadRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self(Uploads::new(pool))
    }

    pub fn pool(&self) -> &PgPool {
        self.0.pool()
    }

    pub async fn find_object_by_plaintext_sha256(
        &self,
        plaintext_sha256: &str,
    ) -> Result<Option<AttachmentObject>> {
        Ok(self
            .0
            .find_object_by_plaintext_sha256(plaintext_sha256)
            .await?)
    }

    pub async fn find_claimed(
        &self,
        uploader_id: u64,
        claim_key_hash: &str,
    ) -> Result<Option<u64>> {
        Ok(self.0.find_claimed(uploader_id, claim_key_hash).await?)
    }

    pub async fn create_reference(
        &self,
        object_id: u64,
        uploader_id: u64,
        meta: &ReferenceMetadata<'_>,
        // 幂等键（token 的摘要）。与那一行**同事务**写入，所以「插进去了」
        // 和「记下取用过了」不可能只发生一半。
        claim_key_hash: Option<&str>,
    ) -> Result<u64> {
        Ok(self
            .0
            .create_reference(object_id, uploader_id, meta, claim_key_hash)
            .await?)
    }

    pub async fn other_rows_share_object(&self, file_id: u64, object_id: u64) -> Result<bool> {
        Ok(self.0.other_rows_share_object(file_id, object_id).await?)
    }

    pub async fn next_file_id(&self) -> Result<u64> {
        Ok(self.0.next_file_id().await?)
    }

    pub(crate) async fn record_published(
        &self,
        upload: privchat_logic::file_upload::PublishedUpload,
    ) -> Result<FileMetadata> {
        Ok(self.0.record_published(upload).await?)
    }

    pub(crate) async fn finish_publication(
        &self,
        tx: sqlx::Transaction<'_, sqlx::Postgres>,
        meta: &FileMetadata,
    ) -> Result<FileMetadata> {
        Ok(self.0.finish_publication(tx, meta).await?)
    }

    pub async fn insert(&self, meta: &FileMetadata) -> Result<()> {
        Ok(self.0.insert(meta).await?)
    }

    pub async fn get_by_file_id(&self, file_id: u64) -> Result<Option<FileMetadata>> {
        Ok(self.0.get_by_file_id(file_id).await?)
    }

    pub async fn get_by_file_id_within(
        conn: &mut sqlx::PgConnection,
        file_id: u64,
    ) -> Result<Option<FileMetadata>> {
        Ok(Uploads::get_by_file_id_within(conn, file_id).await?)
    }

    pub async fn list_file_ids_by_business(
        &self,
        business_type: &str,
        business_id: &str,
    ) -> Result<Vec<u64>> {
        Ok(self
            .0
            .list_file_ids_by_business(business_type, business_id)
            .await?)
    }

    pub async fn update_business(
        &self,
        file_id: u64,
        business_type: &str,
        business_id: &str,
    ) -> Result<bool> {
        Ok(self
            .0
            .update_business(file_id, business_type, business_id)
            .await?)
    }

    pub async fn reference_count(&self, file_id: u64) -> Result<i64> {
        Ok(self.0.reference_count(file_id).await?)
    }

    pub async fn delete(&self, file_id: u64) -> Result<bool> {
        Ok(self.0.delete(file_id).await?)
    }
}
