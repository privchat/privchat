//! Embedded File maintenance. Independent workers use the lease-bound owner sweep.
use crate::{
    chunked_upload, final_object_probe::FinalObjectProbe, numbered_parts::NumberedPartBackend,
};
use privchat_internal::ports::PublicationLookup;
use std::{path::Path, sync::Arc, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Independent,
    Embedded,
    MultipartOnly,
}

impl Scope {
    pub fn select(private_completion: bool, direct_s3: bool) -> Self {
        match (private_completion, direct_s3) {
            (false, _) => Self::Embedded,
            (true, true) => Self::MultipartOnly,
            (true, false) => Self::Independent,
        }
    }

    pub async fn run(
        self,
        root: &Path,
        backend: Option<&Arc<dyn NumberedPartBackend>>,
        probe: Option<&Arc<dyn FinalObjectProbe>>,
        publications: &dyn PublicationLookup,
    ) -> ! {
        if self == Self::Independent {
            std::future::pending::<()>().await;
        }
        loop {
            if self == Self::Embedded {
                let root = root.to_owned();
                match tokio::task::spawn_blocking(move || chunked_upload::sweep_expired(&root))
                    .await
                {
                    Ok(0) => (),
                    Ok(removed) => tracing::info!(removed, "expired embedded proxy sessions"),
                    Err(e) => tracing::warn!(error=%e,"embedded proxy sweep interrupted"),
                }
            }
            let removed =
                chunked_upload::sweep_expired_s3(root, backend, probe, publications).await;
            if removed > 0 {
                tracing::info!(removed, "expired multipart sessions");
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Scope;
    #[test]
    fn private_file_never_enables_an_embedded_proxy_scan() {
        assert_eq!(Scope::select(true, false), Scope::Independent);
        assert_eq!(Scope::select(true, true), Scope::MultipartOnly);
        assert_eq!(Scope::select(false, false), Scope::Embedded);
        assert_eq!(Scope::select(false, true), Scope::Embedded);
    }
}
