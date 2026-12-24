//! Profile photos: the one a member uploads, and the links the sign-in
//! providers give.

use std::future::Future;
use std::time::{SystemTime, UNIX_EPOCH};

use user_domain::OAuthProvider;

use crate::photo::Photo;
use crate::{AppError, InfraError, UserRepository, not_suspended, push::https_host};

/// Longest photo address kept; the column holds as many.
const MAX_PHOTO_URL_LEN: usize = 2048;
const GOOGLE_PHOTO_HOSTS: [&str; 4] = [
    "lh3.googleusercontent.com",
    "lh4.googleusercontent.com",
    "lh5.googleusercontent.com",
    "lh6.googleusercontent.com",
];
const GITHUB_PHOTO_HOSTS: [&str; 1] = ["avatars.githubusercontent.com"];
/// Folder of the uploaded photos in the bucket.
const KEY_PREFIX: &str = "avatars/";
/// Uploads looked at per step of a sweep.
const SWEEP_BATCH: u64 = 100;
/// A sweep stops once this many files in a row could not be deleted.
const SWEEP_FAILURES: u64 = 10;

/// Where a photo comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhotoSource {
    Upload,
    Provider(OAuthProvider),
}

impl PhotoSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Upload => "UPLOAD",
            Self::Provider(p) => p.as_str(),
        }
    }
}

/// The photo a member shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Avatar {
    pub url: String,
    pub source: PhotoSource,
}

/// An uploaded photo whose member is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanedUpload {
    pub user_id: String,
    pub url: String,
}

/// The records of uploaded photos, one a member. A record is written before
/// its file, so every file can be found from a record.
pub trait UploadedPhotos: Send + Sync + 'static {
    /// The address of the member's upload, finished or not.
    fn upload_url(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Option<String>, InfraError>> + Send;
    /// Records an upload whose file is not stored yet; it is not shown.
    fn begin_upload(
        &self,
        user_id: &str,
        url: &str,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Shows the upload under its new address.
    fn finish_upload(
        &self,
        user_id: &str,
        url: &str,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Stops showing the upload; its record stays until the file is gone.
    fn hide_upload(&self, user_id: &str) -> impl Future<Output = Result<(), InfraError>> + Send;
    fn forget_upload(&self, user_id: &str) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Up to `limit` uploads of purged members, by member id after `after`.
    fn orphaned_uploads(
        &self,
        after: Option<&str>,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<OrphanedUpload>, InfraError>> + Send;
    /// Deletes the provider links of purged members, which a release that
    /// does not know them leaves behind.
    fn forget_orphaned_links(&self) -> impl Future<Output = Result<(), InfraError>> + Send;
}

/// The object storage of uploaded photos.
pub trait PhotoStore: Send + Sync + 'static {
    /// Stores the photo, over one already there.
    fn put(&self, key: &str, photo: Photo) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Removing a missing file is not an error.
    fn delete(&self, key: &str) -> impl Future<Output = Result<(), InfraError>> + Send;
    fn public_url(&self, key: &str) -> String;
}

/// What a sweep did with the photos of purged members.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sweep {
    pub removed: u64,
    /// Files that could not be deleted; the next sweep tries again.
    pub left: u64,
    /// Why the last of them stayed; for the log only.
    pub error: Option<String>,
}

pub struct AvatarService<R, S> {
    users: R,
    /// `None` while file storage is off.
    store: Option<S>,
}

impl<R: UserRepository + UploadedPhotos, S: PhotoStore> AvatarService<R, S> {
    pub fn new(users: R, store: Option<S>) -> Self {
        Self { users, store }
    }

    /// Stores the member's photo in place of an earlier upload. The caller
    /// holds the member's lock and does not drop the call midway.
    pub async fn upload(&self, user_id: &str, photo: Photo) -> Result<Avatar, AppError> {
        self.active(user_id).await?;
        let store = self.store.as_ref().ok_or(AppError::PhotoStorageOff)?;
        // One key a member: a new photo replaces the file, and a failed upload is taken up again.
        let earlier = self.users.upload_url(user_id).await?;
        let key = match earlier.as_deref().and_then(photo_key) {
            Some(key) => key,
            None => {
                let key = format!("{KEY_PREFIX}{}", uuid::Uuid::new_v4());
                self.users
                    .begin_upload(user_id, &store.public_url(&key))
                    .await?;
                key
            }
        };
        store.put(&key, photo).await.map_err(unavailable)?;
        // The version makes caches in front of the store fetch the new file.
        let version = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let url = format!("{}?v={version}", store.public_url(&key));
        self.users.finish_upload(user_id, &url).await?;
        Ok(Avatar {
            url,
            source: PhotoSource::Upload,
        })
    }

    /// Deletes the member's upload, if any; a provider's photo shows again.
    /// The same contract as [`AvatarService::upload`].
    pub async fn remove(&self, user_id: &str) -> Result<(), AppError> {
        self.active(user_id).await?;
        let Some(url) = self.users.upload_url(user_id).await? else {
            return Ok(());
        };
        let store = self.store.as_ref().ok_or(AppError::PhotoStorageOff)?;
        self.users.hide_upload(user_id).await?;
        delete_file(store, &url).await.map_err(unavailable)?;
        self.users.forget_upload(user_id).await?;
        Ok(())
    }

    /// Deletes the files of purged members, then their records. A file that
    /// cannot be deleted keeps its record for the next run.
    pub async fn sweep(&self) -> Result<Sweep, AppError> {
        self.users.forget_orphaned_links().await?;
        let mut done = Sweep::default();
        let mut failed_in_a_row = 0;
        let mut after: Option<String> = None;
        loop {
            let page = self
                .users
                .orphaned_uploads(after.as_deref(), SWEEP_BATCH)
                .await?;
            let Some(last) = page.last() else {
                return Ok(done);
            };
            after = Some(last.user_id.clone());
            for upload in page {
                let deleted = match &self.store {
                    Some(store) => delete_file(store, &upload.url).await,
                    None => Err(InfraError("photo storage is off".into())),
                };
                if let Err(e) = deleted {
                    done.left += 1;
                    done.error = Some(e.0);
                    failed_in_a_row += 1;
                    if failed_in_a_row == SWEEP_FAILURES {
                        return Ok(done);
                    }
                    continue;
                }
                self.users.forget_upload(&upload.user_id).await?;
                done.removed += 1;
                failed_in_a_row = 0;
            }
        }
    }

    async fn active(&self, user_id: &str) -> Result<(), AppError> {
        let user = self.users.find_active_by_id(user_id).await?;
        not_suspended(user.ok_or(AppError::NotFound)?).map(|_| ())
    }
}

fn unavailable(e: InfraError) -> AppError {
    AppError::Unavailable(format!("photo storage: {e}"))
}

async fn delete_file<S: PhotoStore>(store: &S, url: &str) -> Result<(), InfraError> {
    let key = photo_key(url).ok_or_else(|| InfraError("a photo address without a key".into()))?;
    store.delete(&key).await
}

/// The key in the address of an uploaded photo.
fn photo_key(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let (_, id) = url.path().rsplit_once(&format!("/{KEY_PREFIX}"))?;
    uuid::Uuid::parse_str(id).ok()?;
    Some(format!("{KEY_PREFIX}{id}"))
}

/// The photo link a provider gave, if it is one of the provider's own.
pub(crate) fn provider_photo(provider: OAuthProvider, url: &str) -> Option<&str> {
    let hosts: &[&str] = match provider {
        OAuthProvider::Google => &GOOGLE_PHOTO_HOSTS,
        OAuthProvider::GitHub => &GITHUB_PHOTO_HOSTS,
    };
    https_host(url, MAX_PHOTO_URL_LEN)
        .is_some_and(|host| hosts.contains(&host.as_str()))
        .then_some(url)
}
