//! File uploads: board signs an upload, the client sends the bytes to the
//! store, and board checks the stored object before the file counts.

use std::collections::BTreeMap;
use std::future::Future;
use std::time::SystemTime;

use board_domain::{
    FileError, FileStatus, FileType, SIGNATURE_LENGTH, StoredFile, check_size, display_name,
    storage_key,
};

use crate::commands::MemberAccess;
use crate::{AppError, InfraError};

/// Pending files older than this are removed with their objects. Longer than
/// the longest signed upload URL (two hours), so no upload lands later.
pub const PENDING_TTL_MS: i64 = 3 * 60 * 60 * 1000;

/// Files created since then may still be uploaded to, so their record must
/// stay pending for the sweep.
pub(crate) fn uploadable_since() -> i64 {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(now.as_millis()).unwrap_or(i64::MAX) - PENDING_TTL_MS
}

const SWEEP_BATCH: u64 = 100;

#[derive(Debug, thiserror::Error)]
pub enum FileAppError {
    #[error(transparent)]
    Invalid(#[from] FileError),
    #[error("not found")]
    NotFound,
    #[error("forbidden")]
    Forbidden,
    /// The member check did not answer; trying again later may help.
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("file storage is off")]
    StorageOff,
    /// Holds the cause, which is for the log only.
    #[error("file storage is unavailable")]
    StorageDown(String),
    #[error("infrastructure: {0}")]
    Infra(String),
}

impl From<InfraError> for FileAppError {
    fn from(e: InfraError) -> Self {
        FileAppError::Infra(e.0)
    }
}

pub(crate) fn storage_down(e: InfraError) -> FileAppError {
    FileAppError::StorageDown(e.0)
}

pub(crate) async fn ensure_member(
    members: &impl MemberAccess,
    user_id: &str,
) -> Result<(), FileAppError> {
    match members.is_active(user_id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(FileAppError::Forbidden),
        Err(AppError::Unavailable(m)) => Err(FileAppError::Unavailable(m)),
        Err(e) => Err(FileAppError::Infra(e.to_string())),
    }
}

/// How the client uploads the bytes itself: `method` to `upload_url` with
/// `headers`, within `expires_in` seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadInstructions {
    pub method: &'static str,
    pub upload_url: String,
    pub headers: BTreeMap<String, String>,
    pub expires_in: u64,
}

/// The stored object's total size, its stored Content-Type and its first bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredHead {
    pub size: u64,
    pub content_type: Option<String>,
    pub prefix: Vec<u8>,
}

/// Object storage. The client uploads with [`StoragePort::sign_upload`].
pub trait StoragePort: Send + Sync + 'static {
    /// The adapter's name, recorded with each file (SUPABASE or S3).
    fn provider(&self) -> &'static str;
    fn sign_upload(
        &self,
        key: &str,
        content_type: &str,
        size: u64,
    ) -> impl Future<Output = Result<UploadInstructions, InfraError>> + Send;
    /// `None` when the object does not exist.
    fn read_head(
        &self,
        key: &str,
        len: usize,
    ) -> impl Future<Output = Result<Option<StoredHead>, InfraError>> + Send;
    /// Removing a missing object is not an error.
    fn delete(&self, key: &str) -> impl Future<Output = Result<(), InfraError>> + Send;
    fn public_url(&self, key: &str) -> String;
}

/// File records. Reads return non-deleted rows only.
pub trait FileRepository: Send + Sync + 'static {
    /// A new, time-ordered id.
    fn next_id(&self) -> String;
    fn insert(&self, file: &StoredFile) -> impl Future<Output = Result<(), InfraError>> + Send;
    fn find(&self, id: &str)
    -> impl Future<Output = Result<Option<StoredFile>, InfraError>> + Send;
    /// Activates the owner's pending file; false when there is none.
    fn activate(
        &self,
        id: &str,
        owner_id: &str,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Deletes the file; one created since `uploadable_since_ms` goes back to
    /// pending, for the sweep to remove what is uploaded to it later.
    fn soft_delete(
        &self,
        id: &str,
        uploadable_since_ms: i64,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Soft-deletes the file if it is still pending; true while it is pending,
    /// deleted or not.
    fn claim_pending(&self, id: &str) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Removes the row of a pending file that was soft-deleted.
    fn purge(&self, id: &str) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Pending files created before `before_ms`, deleted ones included, oldest first.
    fn stale_pending(
        &self,
        before_ms: i64,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<StoredFile>, InfraError>> + Send;
}

#[derive(Debug, Clone)]
pub struct PresignCommand {
    pub file_name: String,
    pub content_type: String,
    pub size: u64,
}

/// A pending file and how to upload it; `url` serves it once confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Presigned {
    pub file_id: String,
    pub upload: UploadInstructions,
    pub url: String,
}

/// An uploaded file as its owner sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileView {
    pub file_id: String,
    pub file_name: String,
    pub mime_type: String,
    pub size: u64,
    pub url: String,
}

/// What a sweep did: objects removed, and objects it could not remove (key: error).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub removed: usize,
    pub failed: Vec<String>,
}

/// Every request asks [`MemberAccess`] first, so a withdrawn member learns
/// nothing about files and changes none. The sweep acts for no member.
pub struct FileService<R, S, M> {
    repo: R,
    storage: S,
    members: M,
}

impl<R: FileRepository, S: StoragePort, M: MemberAccess> FileService<R, S, M> {
    pub fn new(repo: R, storage: S, members: M) -> Self {
        Self {
            repo,
            storage,
            members,
        }
    }

    pub fn storage(&self) -> &S {
        &self.storage
    }

    pub async fn presign(
        &self,
        owner_id: &str,
        cmd: PresignCommand,
    ) -> Result<Presigned, FileAppError> {
        ensure_member(&self.members, owner_id).await?;
        let t = FileType::declared(&cmd.content_type)?;
        check_size(cmd.size)?;
        let id = self.repo.next_id();
        let key = storage_key(&id, t);
        // The signed upload is not trusted to bind type or size: the callback checks the stored bytes.
        let upload = self
            .storage
            .sign_upload(&key, t.mime(), cmd.size)
            .await
            .map_err(storage_down)?;
        self.repo
            .insert(&StoredFile {
                id: id.clone(),
                owner_id: owner_id.to_string(),
                storage_key: key.clone(),
                storage: self.storage.provider().to_string(),
                file_name: display_name(&cmd.file_name),
                mime_type: t.mime().to_string(),
                size: cmd.size,
                status: FileStatus::Pending,
                created_at_ms: 0,
            })
            .await?;
        Ok(Presigned {
            file_id: id,
            upload,
            url: self.storage.public_url(&key),
        })
    }

    /// Checks the stored object and activates the file. Someone else's file
    /// reads as missing, so an id reveals nothing.
    pub async fn confirm(&self, owner_id: &str, id: &str) -> Result<FileView, FileAppError> {
        ensure_member(&self.members, owner_id).await?;
        let file = self.owned(owner_id, id).await?;
        if file.status == FileStatus::Active {
            return Ok(self.view(file));
        }
        let head = self
            .storage
            .read_head(&file.storage_key, SIGNATURE_LENGTH)
            .await
            .map_err(storage_down)?
            .ok_or(FileAppError::NotFound)?;
        if let Err(e) = verify(&file, &head) {
            // The record stays pending, so the sweep also removes a re-upload to the still valid URL.
            self.storage
                .delete(&file.storage_key)
                .await
                .map_err(storage_down)?;
            return Err(e.into());
        }
        if self.repo.activate(id, owner_id).await? {
            return Ok(self.view(file));
        }
        // Another callback activated it first, or a delete won the race.
        match self.repo.find(id).await? {
            Some(f) if f.is_owned_by(owner_id) && f.status == FileStatus::Active => {
                Ok(self.view(f))
            }
            _ => Err(FileAppError::NotFound),
        }
    }

    /// Removes the object, then the record. A failed storage delete leaves
    /// the record for a retry. A young row is pending until the sweep, which
    /// removes anything still uploaded to its signed URL.
    pub async fn delete(&self, owner_id: &str, id: &str) -> Result<(), FileAppError> {
        ensure_member(&self.members, owner_id).await?;
        let file = self.owned(owner_id, id).await?;
        self.storage
            .delete(&file.storage_key)
            .await
            .map_err(storage_down)?;
        self.repo.soft_delete(id, uploadable_since()).await?;
        Ok(())
    }

    /// Removes pending files never confirmed in time, and their objects. A row
    /// goes only after its object, so a failed delete is retried next time.
    pub async fn sweep_stale_pending(&self, now_ms: i64) -> Result<SweepReport, FileAppError> {
        let stale = self
            .repo
            .stale_pending(now_ms - PENDING_TTL_MS, SWEEP_BATCH)
            .await?;
        let mut report = SweepReport::default();
        for file in stale {
            // Claimed first and only while pending, so a late callback that activated it wins.
            if !self.repo.claim_pending(&file.id).await? {
                continue;
            }
            match self.storage.delete(&file.storage_key).await {
                Ok(()) => {
                    self.repo.purge(&file.id).await?;
                    report.removed += 1;
                }
                Err(e) => report.failed.push(format!("{}: {}", file.storage_key, e.0)),
            }
        }
        Ok(report)
    }

    async fn owned(&self, owner_id: &str, id: &str) -> Result<StoredFile, FileAppError> {
        match self.repo.find(id).await? {
            Some(f) if f.is_owned_by(owner_id) => Ok(f),
            _ => Err(FileAppError::NotFound),
        }
    }

    fn view(&self, f: StoredFile) -> FileView {
        FileView {
            url: self.storage.public_url(&f.storage_key),
            file_id: f.id,
            file_name: f.file_name,
            mime_type: f.mime_type,
            size: f.size,
        }
    }
}

// The stored size must be the signed one, and both the stored Content-Type
// (what the store serves) and the leading bytes must be the signed type.
fn verify(file: &StoredFile, head: &StoredHead) -> Result<(), FileError> {
    if head.size > board_domain::MAX_FILE_BYTES {
        return Err(FileError::TooLarge);
    }
    if head.size != file.size {
        return Err(FileError::SizeMismatch);
    }
    let served = head.content_type.as_deref().map(|c| {
        c.split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    });
    if served.as_deref() != Some(file.mime_type.as_str())
        || FileType::detect(&head.prefix)?.mime() != file.mime_type
    {
        return Err(FileError::Unsupported);
    }
    Ok(())
}

/// Use-case rules against in-memory fakes of the ports.
#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct Files {
        rows: Mutex<Vec<(StoredFile, bool)>>,
        ids: Mutex<u32>,
        lose_activation: bool,
        activated_elsewhere: bool,
        /// Just now when `None`.
        created_at_ms: Option<i64>,
    }

    impl FileRepository for Files {
        fn next_id(&self) -> String {
            let mut n = self.ids.lock().unwrap();
            *n += 1;
            format!("f{n}")
        }

        async fn insert(&self, file: &StoredFile) -> Result<(), InfraError> {
            let mut file = file.clone();
            file.created_at_ms = self.created_at_ms.unwrap_or(i64::MAX);
            self.rows.lock().unwrap().push((file, false));
            Ok(())
        }

        async fn find(&self, id: &str) -> Result<Option<StoredFile>, InfraError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|(f, deleted)| f.id == id && !deleted)
                .map(|(f, _)| f.clone()))
        }

        async fn activate(&self, id: &str, owner_id: &str) -> Result<bool, InfraError> {
            if self.lose_activation {
                return Ok(false);
            }
            let mut rows = self.rows.lock().unwrap();
            if self.activated_elsewhere {
                rows.iter_mut()
                    .for_each(|(f, _)| f.status = FileStatus::Active);
                return Ok(false);
            }
            Ok(rows
                .iter_mut()
                .find(|(f, d)| {
                    f.id == id && f.owner_id == owner_id && f.status == FileStatus::Pending && !d
                })
                .map(|(f, _)| f.status = FileStatus::Active)
                .is_some())
        }

        async fn soft_delete(&self, id: &str, since: i64) -> Result<bool, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            let Some((file, deleted)) = rows.iter_mut().find(|(f, d)| f.id == id && !d) else {
                return Ok(false);
            };
            *deleted = true;
            if file.created_at_ms >= since {
                file.status = FileStatus::Pending;
            }
            Ok(true)
        }

        async fn claim_pending(&self, id: &str) -> Result<bool, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            Ok(rows
                .iter_mut()
                .find(|(f, _)| f.id == id && f.status == FileStatus::Pending)
                .map(|(_, d)| *d = true)
                .is_some())
        }

        async fn purge(&self, id: &str) -> Result<bool, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            let before = rows.len();
            rows.retain(|(f, d)| !(f.id == id && f.status == FileStatus::Pending && *d));
            Ok(rows.len() < before)
        }

        async fn stale_pending(
            &self,
            _before_ms: i64,
            _limit: u64,
        ) -> Result<Vec<StoredFile>, InfraError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .filter(|(f, _)| f.status == FileStatus::Pending)
                .map(|(f, _)| f.clone())
                .collect())
        }
    }

    #[derive(Default)]
    struct Store {
        head: Mutex<Option<StoredHead>>,
        signed: Mutex<Vec<(String, String)>>,
        deleted: Mutex<Vec<String>>,
        fail_delete: Mutex<bool>,
    }

    impl StoragePort for Store {
        fn provider(&self) -> &'static str {
            "supabase"
        }

        async fn sign_upload(
            &self,
            key: &str,
            content_type: &str,
            _size: u64,
        ) -> Result<UploadInstructions, InfraError> {
            self.signed
                .lock()
                .unwrap()
                .push((key.into(), content_type.into()));
            Ok(UploadInstructions {
                method: "PUT",
                upload_url: format!("https://store/upload/{key}"),
                headers: BTreeMap::from([("Content-Type".into(), content_type.into())]),
                expires_in: 60,
            })
        }

        async fn read_head(
            &self,
            _key: &str,
            _len: usize,
        ) -> Result<Option<StoredHead>, InfraError> {
            Ok(self.head.lock().unwrap().clone())
        }

        async fn delete(&self, key: &str) -> Result<(), InfraError> {
            if *self.fail_delete.lock().unwrap() {
                return Err(InfraError("store down".into()));
            }
            self.deleted.lock().unwrap().push(key.into());
            Ok(())
        }

        fn public_url(&self, key: &str) -> String {
            format!("https://cdn/{key}")
        }
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n0000";

    fn cmd(name: &str, content_type: &str, size: u64) -> PresignCommand {
        PresignCommand {
            file_name: name.into(),
            content_type: content_type.into(),
            size,
        }
    }

    fn head(size: u64, content_type: &str, prefix: &[u8]) -> Option<StoredHead> {
        Some(StoredHead {
            size,
            content_type: Some(content_type.into()),
            prefix: prefix.to_vec(),
        })
    }

    /// "withdrawn" is revoked, "down" makes the lookup fail.
    struct Members;

    impl MemberAccess for Members {
        async fn is_active(&self, user_id: &str) -> Result<bool, AppError> {
            match user_id {
                "down" => Err(AppError::Unavailable("redis is down".into())),
                id => Ok(id != "withdrawn"),
            }
        }
    }

    fn service(files: Files, store: Store) -> FileService<Files, Store, Members> {
        FileService::new(files, store, Members)
    }

    /// A pending file of `owner`, put in place without asking [`Members`].
    async fn pending_file_of(svc: &FileService<Files, Store, Members>, owner: &str) {
        svc.repo
            .insert(&StoredFile {
                id: "f1".into(),
                owner_id: owner.into(),
                storage_key: "files/f1.png".into(),
                storage: "supabase".into(),
                file_name: "a.png".into(),
                mime_type: "image/png".into(),
                size: 12,
                status: FileStatus::Pending,
                created_at_ms: 0,
            })
            .await
            .unwrap();
        *svc.storage.head.lock().unwrap() = head(12, "image/png", PNG);
    }

    #[tokio::test]
    async fn withdrawn_members_cannot_touch_files() {
        let svc = service(Files::default(), Store::default());
        pending_file_of(&svc, "withdrawn").await;

        let png = cmd("a.png", "image/png", 12);
        let presigned = svc.presign("withdrawn", png).await;
        assert!(matches!(presigned, Err(FileAppError::Forbidden)));
        // The member is checked before the type and before the file is looked up.
        let html = cmd("a", "text/html", 1);
        let refused_type = svc.presign("withdrawn", html).await;
        assert!(matches!(refused_type, Err(FileAppError::Forbidden)));
        for id in ["f1", "missing"] {
            let confirmed = svc.confirm("withdrawn", id).await;
            assert!(matches!(confirmed, Err(FileAppError::Forbidden)));
            let deleted = svc.delete("withdrawn", id).await;
            assert!(matches!(deleted, Err(FileAppError::Forbidden)));
        }
        assert_untouched(&svc);
    }

    #[tokio::test]
    async fn files_are_unavailable_while_the_member_check_is_down() {
        let svc = service(Files::default(), Store::default());
        pending_file_of(&svc, "down").await;

        let presigned = svc.presign("down", cmd("a.png", "image/png", 12)).await;
        assert!(matches!(presigned, Err(FileAppError::Unavailable(_))));
        let confirmed = svc.confirm("down", "f1").await;
        assert!(matches!(confirmed, Err(FileAppError::Unavailable(_))));
        let deleted = svc.delete("down", "f1").await;
        assert!(matches!(deleted, Err(FileAppError::Unavailable(_))));
        assert_untouched(&svc);
    }

    #[tokio::test]
    async fn the_sweep_removes_a_withdrawn_members_files() {
        let svc = service(Files::default(), Store::default());
        pending_file_of(&svc, "withdrawn").await;

        assert_eq!(svc.sweep_stale_pending(0).await.unwrap().removed, 1);
    }

    /// Only the file put in place is there, still pending, and nothing was signed or deleted.
    fn assert_untouched(svc: &FileService<Files, Store, Members>) {
        let rows = svc.repo.rows.lock().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].1);
        assert_eq!(rows[0].0.status, FileStatus::Pending);
        assert!(svc.storage.signed.lock().unwrap().is_empty());
        assert!(svc.storage.deleted.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn presign_signs_a_server_made_key_and_keeps_a_display_name() {
        let svc = service(Files::default(), Store::default());

        let p = svc
            .presign("u1", cmd("../../evil.html", "Image/PNG", 4))
            .await
            .unwrap();

        assert_eq!(p.file_id, "f1");
        assert_eq!(p.upload.upload_url, "https://store/upload/files/f1.png");
        assert_eq!(p.upload.method, "PUT");
        assert_eq!(p.url, "https://cdn/files/f1.png");
        assert_eq!(svc.storage.signed.lock().unwrap()[0].1, "image/png");
        let saved = svc.repo.find("f1").await.unwrap().unwrap();
        assert_eq!(
            (saved.file_name.as_str(), saved.status, saved.size),
            ("evil.html", FileStatus::Pending, 4)
        );
        assert_eq!(saved.storage, "supabase");
    }

    #[tokio::test]
    async fn presign_refuses_other_types_empty_and_oversized_files() {
        let svc = service(Files::default(), Store::default());

        for (c, want) in [
            (cmd("a", "text/html", 1), FileError::Unsupported),
            (cmd("a", "image/png", 0), FileError::EmptySize),
            (
                cmd("a", "image/png", board_domain::MAX_FILE_BYTES + 1),
                FileError::TooLarge,
            ),
        ] {
            match svc.presign("u1", c).await {
                Err(FileAppError::Invalid(e)) => assert_eq!(e, want),
                other => panic!("{other:?}"),
            }
        }
        assert!(svc.storage.signed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn confirm_activates_a_matching_object_once() {
        let svc = service(Files::default(), Store::default());
        let id = svc
            .presign("u1", cmd("a.png", "image/png", 12))
            .await
            .unwrap()
            .file_id;
        *svc.storage.head.lock().unwrap() = head(12, "image/png; x=1", PNG);

        let v = svc.confirm("u1", &id).await.unwrap();
        assert_eq!((v.size, v.url.as_str()), (12, "https://cdn/files/f1.png"));
        assert_eq!(
            svc.repo.find(&id).await.unwrap().unwrap().status,
            FileStatus::Active
        );
        // Again: already active, answered without reading the store.
        *svc.storage.head.lock().unwrap() = None;
        assert_eq!(svc.confirm("u1", &id).await.unwrap(), v);
    }

    #[tokio::test]
    async fn confirm_hides_missing_uploads_and_other_owners() {
        let svc = service(Files::default(), Store::default());
        let id = svc
            .presign("u1", cmd("a.png", "image/png", 12))
            .await
            .unwrap()
            .file_id;

        assert!(matches!(
            svc.confirm("u1", &id).await,
            Err(FileAppError::NotFound)
        ));
        *svc.storage.head.lock().unwrap() = head(12, "image/png", PNG);
        assert!(matches!(
            svc.confirm("u2", &id).await,
            Err(FileAppError::NotFound)
        ));
        assert!(matches!(
            svc.confirm("u1", "missing").await,
            Err(FileAppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn confirm_removes_an_object_that_differs_and_keeps_the_record_pending() {
        for (h, want) in [
            (head(12, "text/html", PNG), FileError::Unsupported),
            (
                head(12, "image/png", b"<html><body>"),
                FileError::Unsupported,
            ),
            (head(13, "image/png", PNG), FileError::SizeMismatch),
            (
                head(board_domain::MAX_FILE_BYTES + 1, "image/png", PNG),
                FileError::TooLarge,
            ),
            (
                Some(StoredHead {
                    size: 12,
                    content_type: None,
                    prefix: PNG.to_vec(),
                }),
                FileError::Unsupported,
            ),
        ] {
            let svc = service(Files::default(), Store::default());
            let id = svc
                .presign("u1", cmd("a.png", "image/png", 12))
                .await
                .unwrap()
                .file_id;
            *svc.storage.head.lock().unwrap() = h;

            match svc.confirm("u1", &id).await {
                Err(FileAppError::Invalid(e)) => assert_eq!(e, want),
                other => panic!("{other:?}"),
            }
            assert_eq!(
                *svc.storage.deleted.lock().unwrap(),
                vec!["files/f1.png".to_string()]
            );
            assert_eq!(
                svc.repo.find(&id).await.unwrap().unwrap().status,
                FileStatus::Pending
            );
        }
    }

    #[tokio::test]
    async fn confirm_after_a_lost_race_is_not_found() {
        let files = Files {
            lose_activation: true,
            ..Files::default()
        };
        let svc = service(files, Store::default());
        let id = svc
            .presign("u1", cmd("a.png", "image/png", 12))
            .await
            .unwrap()
            .file_id;
        *svc.storage.head.lock().unwrap() = head(12, "image/png", PNG);

        assert!(matches!(
            svc.confirm("u1", &id).await,
            Err(FileAppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn delete_is_the_owners_alone() {
        let svc = service(Files::default(), Store::default());
        let id = svc
            .presign("u1", cmd("a.png", "image/png", 12))
            .await
            .unwrap()
            .file_id;

        assert!(matches!(
            svc.delete("u2", &id).await,
            Err(FileAppError::NotFound)
        ));
        assert!(svc.storage.deleted.lock().unwrap().is_empty());
        svc.delete("u1", &id).await.unwrap();
        assert_eq!(
            *svc.storage.deleted.lock().unwrap(),
            vec!["files/f1.png".to_string()]
        );
        assert!(matches!(
            svc.delete("u1", &id).await,
            Err(FileAppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn the_sweep_removes_pending_files_and_reports_objects_it_cannot_remove() {
        let svc = service(Files::default(), Store::default());
        svc.presign("u1", cmd("a.png", "image/png", 12))
            .await
            .unwrap();
        let done = svc
            .presign("u1", cmd("b.png", "image/png", 12))
            .await
            .unwrap()
            .file_id;
        *svc.storage.head.lock().unwrap() = head(12, "image/png", PNG);
        svc.confirm("u1", &done).await.unwrap();

        let report = svc.sweep_stale_pending(0).await.unwrap();
        assert_eq!(
            report,
            SweepReport {
                removed: 1,
                failed: vec![]
            }
        );
        assert!(svc.repo.find("f1").await.unwrap().is_none());
        assert!(svc.repo.find(&done).await.unwrap().is_some());

        assert!(
            svc.repo
                .rows
                .lock()
                .unwrap()
                .iter()
                .all(|(f, _)| f.id != "f1")
        );

        let failing = service(Files::default(), Store::default());
        failing
            .presign("u1", cmd("a.png", "image/png", 12))
            .await
            .unwrap();
        *failing.storage.fail_delete.lock().unwrap() = true;
        let report = failing.sweep_stale_pending(0).await.unwrap();
        assert_eq!(report.removed, 0);
        assert_eq!(report.failed, vec!["files/f1.png: store down".to_string()]);
        // The claimed row stays, so the next sweep retries the object.
        *failing.storage.fail_delete.lock().unwrap() = false;
        let report = failing.sweep_stale_pending(0).await.unwrap();
        assert_eq!(report.removed, 1);
        assert!(failing.repo.rows.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_deleted_pending_file_is_swept_again_for_late_uploads() {
        let svc = service(Files::default(), Store::default());
        let id = svc
            .presign("u1", cmd("a.png", "image/png", 12))
            .await
            .unwrap()
            .file_id;
        svc.delete("u1", &id).await.unwrap();

        let report = svc.sweep_stale_pending(0).await.unwrap();
        assert_eq!(report.removed, 1);
        assert_eq!(svc.storage.deleted.lock().unwrap().len(), 2);
        assert!(svc.repo.rows.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_young_confirmed_file_is_swept_after_its_deletion_and_an_old_one_is_not() {
        for (created_at_ms, swept) in [(None, 1), (Some(0), 0)] {
            let files = Files {
                created_at_ms,
                ..Files::default()
            };
            let svc = service(files, Store::default());
            let png = cmd("a.png", "image/png", 12);
            let id = svc.presign("u1", png).await.unwrap().file_id;
            *svc.storage.head.lock().unwrap() = head(12, "image/png", PNG);
            svc.confirm("u1", &id).await.unwrap();
            svc.delete("u1", &id).await.unwrap();

            let confirmed = svc.confirm("u1", &id).await;
            assert!(matches!(confirmed, Err(FileAppError::NotFound)));
            let report = svc.sweep_stale_pending(0).await.unwrap();
            assert_eq!(report.removed, swept, "{created_at_ms:?}");
        }
    }

    #[tokio::test]
    async fn a_failing_store_is_unavailable_and_keeps_the_record() {
        let svc = service(Files::default(), Store::default());
        let png = cmd("a.png", "image/png", 12);
        let id = svc.presign("u1", png).await.unwrap().file_id;
        *svc.storage.fail_delete.lock().unwrap() = true;
        let failed = svc.delete("u1", &id).await;
        assert!(matches!(failed, Err(FileAppError::StorageDown(_))));
        assert!(svc.repo.find(&id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn confirm_after_a_lost_race_to_another_callback_returns_the_file() {
        let files = Files {
            activated_elsewhere: true,
            ..Files::default()
        };
        let svc = service(files, Store::default());
        let id = svc
            .presign("u1", cmd("a.png", "image/png", 12))
            .await
            .unwrap()
            .file_id;
        *svc.storage.head.lock().unwrap() = head(12, "image/png", PNG);

        assert_eq!(svc.confirm("u1", &id).await.unwrap().file_id, id);
    }
}
