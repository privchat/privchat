//! Resolve immutable source identities before opening clients or registering File owners.
use crate::{config::FileStorageSourceConfig, storage::Storage, UploadError};
use privchat_internal::file_open::{Config, Opener};
use std::collections::HashMap;

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("{0}")]
    Configuration(String),
    #[error("{0}")]
    Internal(String),
    #[error(transparent)]
    Storage(#[from] UploadError),
}
type Result<T> = std::result::Result<T, CatalogError>;

pub struct Catalog {
    sources_by_id: HashMap<u32, FileStorageSourceConfig>,
    default_storage_source_id: u32,
    duplicate_source: bool,
}

impl Catalog {
    pub fn new(sources: Vec<FileStorageSourceConfig>, default_storage_source_id: u32) -> Self {
        let count = sources.len();
        let sources_by_id: HashMap<_, _> = sources.into_iter().map(|s| (s.id, s)).collect();
        Self {
            duplicate_source: sources_by_id.len() != count,
            sources_by_id,
            default_storage_source_id,
        }
    }
    pub fn validate_ids(&self) -> Result<()> {
        if self.sources_by_id.keys().any(|id| *id > i32::MAX as u32) {
            return Err(CatalogError::Configuration("存储源编号越界".into()));
        }
        if self.duplicate_source {
            return Err(CatalogError::Configuration(
                "duplicate File storage source ID".into(),
            ));
        }
        Ok(())
    }

    /// Validate the public read base before accepting a private File owner.
    fn validate_owner_source(&self, id: u32) -> Result<()> {
        let invalid = || {
            CatalogError::Configuration(format!(
                "File owner requires a local or file_node source with an HTTPS base URL (id={id})"
            ))
        };
        let source = self.sources_by_id.get(&id).ok_or_else(invalid)?;
        let base = source
            .base_url
            .as_deref()
            .and_then(|s| reqwest::Url::parse(s).ok())
            .ok_or_else(invalid)?;
        if id > i32::MAX as u32
            || !matches!(source.storage_type.as_str(), "local" | "file_node")
            || self.path_prefix_of(id).is_some()
            || base.scheme() != "https"
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(invalid());
        }
        Ok(())
    }

    // Check before starting directory registration. In this mode even an
    // unreachable File must not turn Msg into a local publisher or signer.
    fn validate_remote_storage(&self, cfg: &Config, has_direct: bool) -> Result<()> {
        let invalid = || {
            CatalogError::Configuration(
                "independent File requires distinct file_node owners, remote signers and no storage credentials".into(),
            )
        };
        let reads: std::collections::HashSet<_> = cfg.remote_read_sources.iter().copied().collect();
        if !cfg.independent_completion
            || cfg.files.is_empty()
            || has_direct
            || reads.len() != cfg.remote_read_sources.len()
        {
            return Err(invalid());
        }
        for file in &cfg.files {
            let id = file.storage_source_id.ok_or_else(invalid)?;
            if !reads.contains(&id)
                || !self
                    .sources_by_id
                    .get(&id)
                    .is_some_and(|s| s.storage_type == "file_node")
            {
                return Err(invalid());
            }
        }
        for src in self.sources_by_id.values() {
            if src.access_key_id.is_some()
                || src.secret_access_key.is_some()
                || src.direct_upload.is_some()
            {
                return Err(invalid());
            }
            match src.storage_type.as_str() {
                "local" => continue,
                "file_node" if src.storage_root.is_empty() => self.validate_owner_source(src.id)?,
                "s3" => (),
                _ => return Err(invalid()),
            }
            if !reads.contains(&src.id) {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn open(&self, mut cfg: Config, has_direct: bool) -> Result<Opener> {
        let scope = self.validate(&mut cfg, has_direct)?;
        Opener::start(cfg, scope)
            .map_err(|e| CatalogError::Internal(format!("File control configuration: {e}")))
    }

    fn validate(&self, cfg: &mut Config, has_direct: bool) -> Result<Option<[u8; 32]>> {
        self.validate_ids()?;
        let mut owners = HashMap::with_capacity(cfg.files.len());
        if cfg.independent_completion {
            for endpoint in &mut cfg.files {
                let id = *endpoint
                    .storage_source_id
                    .get_or_insert(self.default_storage_source_id);
                self.validate_owner_source(id)?;
                *owners.entry(id).or_insert(0usize) += 1;
            }
        }
        if cfg.remote_grants {
            self.validate_remote_storage(cfg, has_direct)?;
        }
        for id in &cfg.remote_read_sources {
            let owned_volume = owners.get(id) == Some(&1);
            if !self.sources_by_id.get(id).is_some_and(|src| {
                src.storage_type == "s3"
                    || (src.storage_type == "file_node"
                        && owned_volume
                        && src.path_prefix.as_deref().unwrap_or_default().is_empty())
            }) {
                return Err(CatalogError::Internal(format!(
                    "invalid remote File read source {id}"
                )));
            }
        }
        let scope = cfg
            .direct_source
            .map(|id| {
                let invalid =
                    || CatalogError::Configuration(format!("invalid independent S3 source {id}"));
                let src = self.sources_by_id.get(&id).ok_or_else(invalid)?;
                let https = |raw: &str| {
                    reqwest::Url::parse(raw).is_ok_and(|u| {
                        u.scheme() == "https"
                            && u.host().is_some()
                            && u.username().is_empty()
                            && u.password().is_none()
                            && u.query().is_none()
                            && u.fragment().is_none()
                    })
                };
                if id == self.default_storage_source_id
                    || id > i32::MAX as u32
                    || src.storage_type != "s3"
                    || src.direct_upload.is_some()
                    || src.access_key_id.is_some()
                    || src.secret_access_key.is_some()
                    || !src.base_url.as_deref().is_some_and(https)
                    || !src.endpoint.as_deref().is_some_and(https)
                    || src.bucket.as_deref().is_none_or(|s| s.trim().is_empty())
                    || has_direct
                    || self.resolve_storage_source()?.direct_upload.is_some()
                {
                    return Err(invalid());
                }
                Ok(crate::download::scope(src))
            })
            .transpose()?;

        Ok(scope)
    }
    pub fn source_count(&self) -> usize {
        self.sources_by_id.len()
    }

    pub fn resolve_storage_source(&self) -> Result<&FileStorageSourceConfig> {
        self.sources_by_id
            .get(&self.default_storage_source_id)
            .ok_or_else(|| {
                CatalogError::Internal(format!(
                    "未找到存储源 id={}，请确保 [file] 中至少配置一个 [[file.storage_sources]] 且 default_storage_source_id 存在",
                    self.default_storage_source_id
                ))
            })
    }

    /// 按 id 查存储源配置（只读）。S3 建行走 manifest 冻结的 id，不走默认值。
    pub fn source_by_id(&self, id: u32) -> Option<&FileStorageSourceConfig> {
        self.sources_by_id.get(&id)
    }

    /// Both preflight and publication must use the frozen source, even after a restart.
    pub fn frozen_s3(&self, id: Option<u32>, bucket: Option<&str>) -> Result<i32> {
        let source_id = id.ok_or_else(|| {
            CatalogError::Internal("S3 会话缺少 storage_source_id（建会话时必须冻结）".to_string())
        })?;
        let source = self.source_by_id(source_id).ok_or_else(|| {
            CatalogError::Internal(format!("manifest 冻结的存储源 id={source_id} 不存在"))
        })?;
        let manifest_bucket =
            bucket.ok_or_else(|| CatalogError::Internal("S3 会话缺少 bucket".to_string()))?;
        if source.storage_type != "s3"
            || manifest_bucket.trim().is_empty()
            || source.bucket.as_deref() != Some(manifest_bucket)
        {
            return Err(CatalogError::Internal(format!(
                "manifest 冻结的存储源 id={source_id} 的 bucket（{:?}）与 manifest bucket（{manifest_bucket}）不符，拒绝建行",
                source.bucket
            )));
        }
        i32::try_from(source.id).map_err(|_| CatalogError::Internal("存储源编号越界".into()))
    }

    pub async fn initialize(&self, storage: &Storage, delegated: Option<u32>) -> Result<()> {
        self.validate_ids()?;
        for src in self.sources_by_id.values() {
            if src.storage_type == "file_node" {
                self.validate_owner_source(src.id)?;
                if src.id == self.default_storage_source_id
                    || !src.storage_root.is_empty()
                    || src.direct_upload.is_some()
                {
                    return Err(CatalogError::Configuration(format!(
                        "file_node {} must be a non-default URL-only source",
                        src.id
                    )));
                }
            }
        }
        storage
            .initialize(
                &self.sources_by_id,
                self.default_storage_source_id,
                delegated,
            )
            .await?;
        Ok(())
    }

    /// S3 直传接线（未开启 `direct_upload` 时为 `None`）：签发 / part-url / 扫描共用。
    pub fn upload_session_root(&self) -> Result<std::path::PathBuf> {
        let src = self
            .sources_by_id
            .get(&self.default_storage_source_id)
            .ok_or_else(|| CatalogError::Internal("找不到默认存储源".to_string()))?;
        if src.storage_type != "local" {
            // 对象存储后端的临时目录仍落本机磁盘（会话是节点本地的）。
            return Ok(std::path::PathBuf::from("./storage/tmp/uploads"));
        }
        Ok(std::path::Path::new(&src.storage_root).join("tmp/uploads"))
    }

    fn path_prefix_of(&self, storage_source_id: u32) -> Option<&str> {
        self.sources_by_id
            .get(&storage_source_id)
            .and_then(|s| s.path_prefix.as_deref())
            .map(str::trim)
            .map(|p| p.trim_matches('/'))
            .filter(|p| !p.is_empty())
    }

    pub fn build_access_url(&self, file_path: &str, storage_source_id: u32) -> String {
        match self.sources_by_id.get(&storage_source_id) {
            Some(src) => crate::download::access_url(src, file_path),
            None => format!("{{unsupported:storage_source_id={storage_source_id}}}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn source(id: u32, kind: &str) -> FileStorageSourceConfig {
        serde_json::from_value(json!({
            "id": id, "storage_type":kind, "storage_root":"",
            "base_url":"https://files.example.org", "bucket":"archive"
        }))
        .unwrap()
    }

    fn remote() -> Config {
        serde_json::from_value(json!({
            "directory":{"cluster":"test","node":"msg","seeds":["127.0.0.1:9101"],
                "server_name":"logic","ca":"ca","certificate":"cert","key":"key"},
            "files":[{"node":"f1","server_name":"file","upload_url":"https://one.example.org","storage_source_id":7},
                     {"node":"f2","server_name":"file","upload_url":"https://two.example.org","storage_source_id":8}],
            "independent_completion":true,"remote_grants":true,"remote_read_sources":[7,8]
        })).unwrap()
    }

    #[tokio::test]
    async fn oversized_source_cannot_publish_or_create_storage() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("volume");
        let mut local = source(u32::MAX, "local");
        local.storage_root = target.to_string_lossy().into_owned();
        let catalog = Catalog::new(vec![local], u32::MAX);
        let storage = Storage::default();
        assert!(matches!(
            catalog.initialize(&storage, None).await,
            Err(CatalogError::Configuration(_))
        ));
        assert!(!target.exists());
        assert!(storage.source(u32::MAX).is_none());
    }

    #[test]
    fn changing_default_does_not_redirect_an_existing_session() {
        let catalog = Catalog::new(
            vec![source(7, "s3"), source(8, "s3"), source(9, "local")],
            8,
        );
        assert_eq!(catalog.resolve_storage_source().unwrap().id, 8);
        assert_eq!(catalog.frozen_s3(Some(7), Some("archive")).unwrap(), 7);
        for id in [None, Some(9), Some(10)] {
            assert!(catalog.frozen_s3(id, Some("archive")).is_err());
        }
        assert!(catalog.frozen_s3(Some(7), Some("other")).is_err());
        assert!(catalog.frozen_s3(Some(7), None).is_err());
    }

    #[test]
    fn remote_sources_require_one_owner_and_one_signer_per_volume() {
        let catalog = Catalog::new(vec![source(7, "file_node"), source(8, "file_node")], 7);
        let mut cfg = remote();
        cfg.files[0].storage_source_id = None;
        assert_eq!(catalog.validate(&mut cfg, false).unwrap(), None);
        assert_eq!(cfg.files[0].storage_source_id, Some(7));
        cfg.files[1].storage_source_id = Some(7);
        assert!(catalog.validate(&mut cfg, false).is_err());
        let mut cfg = remote();
        cfg.remote_read_sources = vec![7, 7];
        assert!(catalog.validate(&mut cfg, false).is_err());
        cfg.remote_read_sources = vec![8];
        assert!(catalog.validate(&mut cfg, false).is_err());
        assert!(catalog.validate(&mut remote(), true).is_err());
    }

    #[test]
    fn remote_issuer_rejects_local_credentials_and_ambiguous_sources() {
        let mut invalid = source(8, "file_node");
        invalid.secret_access_key = Some("unused".into());
        for extra in [invalid, source(7, "file_node"), source(8, "local")] {
            let catalog = Catalog::new(vec![source(7, "file_node"), extra], 7);
            assert!(catalog.validate(&mut remote(), false).is_err());
        }
    }
}
