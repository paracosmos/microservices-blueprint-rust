//! The object storage of `blueprint-storage` behind board's [`StoragePort`].

use blueprint_storage::{Storage, StorageError};
use board_application::InfraError;
use board_application::files::{StoragePort, StoredHead, UploadInstructions};

/// The store chosen at startup.
#[derive(Clone)]
pub struct FileStorage(pub Storage);

fn infra(e: StorageError) -> InfraError {
    InfraError(e.0)
}

impl StoragePort for FileStorage {
    fn provider(&self) -> &'static str {
        self.0.provider()
    }

    async fn sign_upload(
        &self,
        key: &str,
        content_type: &str,
        size: u64,
    ) -> Result<UploadInstructions, InfraError> {
        let signed = self
            .0
            .sign_upload(key, content_type, size)
            .await
            .map_err(infra)?;
        Ok(UploadInstructions {
            method: signed.method,
            upload_url: signed.upload_url,
            headers: signed.headers,
            expires_in: signed.expires_in,
        })
    }

    async fn read_head(&self, key: &str, len: usize) -> Result<Option<StoredHead>, InfraError> {
        let head = self.0.read_head(key, len).await.map_err(infra)?;
        Ok(head.map(|h| StoredHead {
            size: h.size,
            content_type: h.content_type,
            prefix: h.prefix,
        }))
    }

    async fn delete(&self, key: &str) -> Result<(), InfraError> {
        self.0.delete(key).await.map_err(infra)
    }

    fn public_url(&self, key: &str) -> String {
        self.0.public_url(key)
    }
}
