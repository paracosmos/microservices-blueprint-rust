//! What administrators see of everyone's uploaded files, and deleting any of
//! them. A deletion is recorded in the audit log, in the transaction that
//! makes it.

use std::future::Future;

use blueprint_query::{Page, PageRequest, Period, Sort, SortField};

use crate::InfraError;
use crate::commands::MemberAccess;
use crate::files::{FileAppError, StoragePort, ensure_member, storage_down, uploadable_since};

/// A file as administrators see it, deleted ones included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeratedFile {
    pub id: String,
    pub owner_id: String,
    pub file_name: String,
    pub mime_type: String,
    pub size: u64,
    pub storage_key: String,
    /// Not confirmed, or deleted while its upload address may still work.
    pub pending: bool,
    pub created_at_ms: i64,
    pub deleted_at_ms: Option<i64>,
}

impl ModeratedFile {
    /// A deleted file counts as deleted even if also pending.
    pub fn status(&self) -> FileState {
        if self.deleted_at_ms.is_some() {
            FileState::Deleted
        } else if self.pending {
            FileState::Pending
        } else {
            FileState::Active
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    Pending,
    Active,
    Deleted,
}

impl FileState {
    pub const ALL: [Self; 3] = [Self::Pending, Self::Active, Self::Deleted];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Deleted => "deleted",
        }
    }
}

/// Which files to list; a field that is `None` matches all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileFilter {
    pub status: Option<FileState>,
    pub owner_id: Option<String>,
    /// When the upload was signed.
    pub period: Period,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileSort {
    CreatedAt,
}

impl SortField for FileSort {
    const NAMES: &'static [&'static str] = &["createdAt"];

    fn parse(name: &str) -> Option<Self> {
        (name == "createdAt").then_some(Self::CreatedAt)
    }
}

/// Reads see deleted rows too.
pub trait FileModerationStore: Send + Sync + 'static {
    fn file(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<ModeratedFile>, InfraError>> + Send;
    fn files(
        &self,
        filter: &FileFilter,
        page: &PageRequest,
        sort: Sort<FileSort>,
    ) -> impl Future<Output = Result<Page<ModeratedFile>, InfraError>> + Send;
    /// [`crate::files::FileRepository::soft_delete`] with its audit entry, in
    /// one transaction.
    fn delete_file(
        &self,
        actor_id: &str,
        id: &str,
        uploadable_since_ms: i64,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
}

/// Callers must have checked the admin role; an admin who withdrew or was
/// suspended is refused here, before anything is looked up.
pub struct FileModeration<R, S, M> {
    store: R,
    storage: Option<S>,
    members: M,
}

impl<R: FileModerationStore, S: StoragePort, M: MemberAccess> FileModeration<R, S, M> {
    /// `storage` is `None` while file storage is off.
    pub fn new(store: R, storage: Option<S>, members: M) -> Self {
        Self {
            store,
            storage,
            members,
        }
    }

    /// The public address of a file that can still be shown.
    pub fn url(&self, file: &ModeratedFile) -> Option<String> {
        let storage = self.storage.as_ref()?;
        (file.status() != FileState::Deleted).then(|| storage.public_url(&file.storage_key))
    }

    pub async fn files(
        &self,
        admin_id: &str,
        filter: &FileFilter,
        page: &PageRequest,
        sort: Sort<FileSort>,
    ) -> Result<Page<ModeratedFile>, FileAppError> {
        ensure_member(&self.members, admin_id).await?;
        Ok(self.store.files(filter, page, sort).await?)
    }

    /// Removes the object, then the record, as its owner's deletion does. A
    /// deleted file that is still pending can be removed again: something may
    /// have been uploaded to its address since.
    pub async fn delete(&self, admin_id: &str, id: &str) -> Result<(), FileAppError> {
        ensure_member(&self.members, admin_id).await?;
        let file = self.store.file(id).await?;
        let file = file
            .filter(|f| f.status() != FileState::Deleted || f.pending)
            .ok_or(FileAppError::NotFound)?;
        let storage = self.storage.as_ref().ok_or(FileAppError::StorageOff)?;
        storage
            .delete(&file.storage_key)
            .await
            .map_err(storage_down)?;
        if file.status() != FileState::Deleted {
            self.store
                .delete_file(admin_id, id, uploadable_since())
                .await?;
        }
        Ok(())
    }
}
