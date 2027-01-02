//! Embedded File owns the physical clients. Publish the whole set or none of it.
use crate::{
    config::FileStorageSourceConfig, download, multipart::S3DirectUploadWiring, Result, UploadError,
};
use opendal::Operator;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::OnceCell;

#[derive(Default)]
pub struct Storage(OnceCell<Clients>);

struct Clients {
    operators: HashMap<u32, Operator>,
    direct: Option<Arc<S3DirectUploadWiring>>,
    test_direct: std::sync::OnceLock<Arc<S3DirectUploadWiring>>,
}

impl Storage {
    /// The caller has already validated URL-only sources and the delegated owner.
    pub async fn initialize(
        &self,
        sources: &HashMap<u32, FileStorageSourceConfig>,
        default_id: u32,
        delegated: Option<u32>,
    ) -> Result<()> {
        self.0
            .get_or_try_init(|| async {
                let mut operators = HashMap::with_capacity(sources.len());
                for (&id, src) in sources {
                    if id != src.id {
                        return Err(UploadError::Validation(
                            "storage source index mismatch".into(),
                        ));
                    }
                    if src.storage_type == "file_node" || Some(id) == delegated {
                        continue;
                    }
                    let op = match src.storage_type.as_str() {
                        "local" => download::local_operator(src).await?,
                        "s3" => download::s3_operator(src)?,
                        other => {
                            return Err(UploadError::Validation(format!(
                                "unsupported storage type: {other}"
                            )))
                        }
                    };
                    operators.insert(id, op);
                }
                let direct = sources
                    .get(&default_id)
                    .filter(|s| operators.contains_key(&s.id) && s.direct_upload.is_some())
                    .map(S3DirectUploadWiring::from_source)
                    .transpose()?
                    .map(Arc::new);
                Ok(Clients {
                    operators,
                    direct,
                    test_direct: Default::default(),
                })
            })
            .await?;
        Ok(())
    }

    pub fn operator(&self, id: u32) -> Option<Operator> {
        self.0.get()?.operators.get(&id).cloned()
    }

    pub fn direct(&self) -> Option<Arc<S3DirectUploadWiring>> {
        let clients = self.0.get()?;
        clients
            .test_direct
            .get()
            .or(clients.direct.as_ref())
            .cloned()
    }

    #[doc(hidden)]
    pub fn install_test_direct(&self, wiring: S3DirectUploadWiring) {
        assert!(
            self.0
                .get()
                .expect("initialize storage before injecting test backend")
                .test_direct
                .set(Arc::new(wiring))
                .is_ok(),
            "test backend already installed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_init_never_publishes_a_partial_set_and_retry_is_shared() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("volume");
        let source = |id, kind, path: &std::path::Path| -> FileStorageSourceConfig {
            serde_json::from_value(serde_json::json!({
                "id": id, "storage_type":kind, "storage_root":path
            }))
            .unwrap()
        };
        let mut sources = HashMap::from([
            (1, source(1, "local", &root)),
            (2, source(2, "file_node", &dir.path().join("remote"))),
            (3, source(3, "s3", &dir.path().join("delegated"))),
            (4, source(4, "local", std::path::Path::new(""))),
        ]);
        let storage = Storage::default();
        assert!(storage.initialize(&sources, 1, Some(3)).await.is_err());
        assert!(storage.operator(1).is_none());
        sources.remove(&4);
        let init = || storage.initialize(&sources, 1, Some(3));
        let (a, b) = tokio::join!(init(), init());
        a.unwrap();
        b.unwrap();
        assert!(root.join("images").is_dir());
        assert!(storage.operator(1).is_some());
        assert!(storage.operator(2).is_none() && storage.operator(3).is_none());
        assert!(!dir.path().join("remote").exists());
        assert!(storage.direct().is_none());
        std::fs::remove_dir_all(&root).unwrap();
        init().await.unwrap();
        assert!(!root.exists(), "repeated initialization recreated storage");
    }
}
