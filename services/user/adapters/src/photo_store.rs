//! The object storage of `blueprint-storage` behind the photo port.

use blueprint_storage::Storage;
use user_application::photo::Photo;
use user_application::{InfraError, PhotoStore};

/// The store chosen at startup.
#[derive(Clone)]
pub struct StoredPhotos(pub Storage);

impl PhotoStore for StoredPhotos {
    async fn put(&self, key: &str, photo: Photo) -> Result<(), InfraError> {
        self.0
            .put(key, photo.content_type, photo.bytes)
            .await
            .map_err(|e| InfraError(e.0))
    }

    async fn delete(&self, key: &str) -> Result<(), InfraError> {
        self.0.delete(key).await.map_err(|e| InfraError(e.0))
    }

    fn public_url(&self, key: &str) -> String {
        self.0.public_url(key)
    }
}
