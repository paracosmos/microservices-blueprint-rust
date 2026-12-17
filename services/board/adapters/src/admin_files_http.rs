//! The administrators' API for uploaded files.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | GET | /api/v1/admin/files?page&size&status&ownerId&from&to&sort | admin |
//! | DELETE | /api/v1/admin/files/{id} | admin |
//!
//! An admin is checked as in [`crate::admin_http`]. The list works while
//! file storage is off; a deletion then answers 503.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AdminUser;
use blueprint_core::query::{PageParams, PageResponse, PeriodParams, SortParams};
use blueprint_query::{Sort, one_of};
use board_application::commands::MemberAccess;
use board_application::file_moderation::{
    FileFilter, FileModeration, FileModerationStore, FileSort, FileState, ModeratedFile,
};
use board_application::files::StoragePort;
use serde::{Deserialize, Serialize};
use tracing::Instrument;

use crate::admin_http::given;
use crate::files_http::problem;

pub struct AdminFileState<R, S, M> {
    pub files: Arc<FileModeration<R, S, M>>,
}

impl<R, S, M> Clone for AdminFileState<R, S, M> {
    fn clone(&self) -> Self {
        Self {
            files: self.files.clone(),
        }
    }
}

pub fn router<R: FileModerationStore, S: StoragePort, M: MemberAccess>(
    state: AdminFileState<R, S, M>,
) -> Router {
    Router::new()
        .route("/api/v1/admin/files", get(files::<R, S, M>))
        .route("/api/v1/admin/files/{id}", delete(remove::<R, S, M>))
        .with_state(state)
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub struct AdminFileParams {
    /// `pending`, `active` or `deleted`.
    pub status: Option<String>,
    pub owner_id: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminFileResponse {
    pub id: String,
    pub owner_id: String,
    pub file_name: String,
    pub mime_type: String,
    pub size: u64,
    /// `pending`, `active` or `deleted`.
    pub status: &'static str,
    /// Null for a deleted file, and while file storage is off.
    pub url: Option<String>,
    pub created_at: i64,
    pub deleted_at: Option<i64>,
}

fn response(f: ModeratedFile, url: Option<String>) -> AdminFileResponse {
    AdminFileResponse {
        status: f.status().as_str(),
        id: f.id,
        owner_id: f.owner_id,
        file_name: f.file_name,
        mime_type: f.mime_type,
        size: f.size,
        url,
        created_at: f.created_at_ms,
        deleted_at: f.deleted_at_ms,
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/files",
    operation_id = "admin_list_files",
    tag = "admin",
    security(("bearer" = [])),
    description = "Lists files, unconfirmed and deleted ones included, also while file storage is off. Sorted by `createdAt`; newest first (`createdAt,desc`) by default.",
    params(PageParams, AdminFileParams, PeriodParams, SortParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<AdminFileResponse>),
        (status = 400, description = "invalid page, filter, date or sort", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an admin, or the admin withdrew or was suspended", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn files<R: FileModerationStore, S: StoragePort, M: MemberAccess>(
    State(s): State<AdminFileState<R, S, M>>,
    AdminUser(actor): AdminUser,
    Query(page): Query<PageParams>,
    Query(params): Query<AdminFileParams>,
    Query(period): Query<PeriodParams>,
    Query(sort): Query<SortParams>,
) -> Result<Json<PageResponse<AdminFileResponse>>, Problem> {
    let filter = FileFilter {
        status: one_of(
            "status",
            params.status.as_deref(),
            &FileState::ALL.map(|s| (s.as_str(), s)),
        )?,
        owner_id: given(params.owner_id),
        period: period.try_into()?,
    };
    let sort = Sort::parse(sort.sort.as_deref(), Sort::desc(FileSort::CreatedAt))?;
    let found = s
        .files
        .files(&actor, &filter, &page.try_into()?, sort)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(found, |f| {
        let url = s.files.url(&f);
        response(f, url)
    })))
}

#[utoipa::path(
    delete,
    path = "/api/v1/admin/files/{id}",
    operation_id = "admin_delete_file",
    tag = "admin",
    security(("bearer" = [])),
    description = "Deletes the stored object, then the record. Posts that show the file keep a broken image.",
    params(("id" = String, Path, description = "file id")),
    responses(
        (status = 204, description = "No Content"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an admin, or the admin withdrew or was suspended", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check or file storage is unavailable, or file storage is off", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn remove<R: FileModerationStore, S: StoragePort, M: MemberAccess>(
    State(s): State<AdminFileState<R, S, M>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    // In a task of its own: a request dropped midway must not keep the record
    // of a file whose object is gone.
    let deletion = async move { s.files.delete(&actor, &id).await };
    tokio::spawn(deletion.in_current_span())
        .await
        .map_err(|e| Problem::internal(format!("file deletion task failed: {e}")))?
        .map_err(problem)?;
    Ok(StatusCode::NO_CONTENT)
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(files, remove))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use blueprint_query::PageRequest;
    use blueprint_query::audit::AuditFilter;
    use board_application::InfraError;
    use board_application::files::{FileRepository, StoredHead, UploadInstructions};
    use board_application::moderation::ModerationStore;
    use board_domain::{FileStatus, StoredFile};
    use sea_orm::DatabaseConnection;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;
    use crate::admin_db::SeaOrmModerationStore;
    use crate::admin_files_db::SeaOrmFileModerationStore;
    use crate::db::testing;
    use crate::files_db::SeaOrmFileRepository;
    use crate::members::testing::Members;

    /// Counts the deletions of objects; fails while it is down.
    #[derive(Clone, Default)]
    struct Store {
        deleted: Arc<Mutex<usize>>,
        down: Arc<Mutex<bool>>,
    }

    impl StoragePort for Store {
        fn provider(&self) -> &'static str {
            "S3"
        }

        async fn sign_upload(
            &self,
            _: &str,
            _: &str,
            _: u64,
        ) -> Result<UploadInstructions, InfraError> {
            Err(InfraError("not used".into()))
        }

        async fn read_head(&self, _: &str, _: usize) -> Result<Option<StoredHead>, InfraError> {
            Ok(None)
        }

        async fn delete(&self, _: &str) -> Result<(), InfraError> {
            if *self.down.lock().unwrap() {
                return Err(InfraError("store down".into()));
            }
            *self.deleted.lock().unwrap() += 1;
            Ok(())
        }

        fn public_url(&self, key: &str) -> String {
            format!("https://cdn/{key}")
        }
    }

    fn app(db: &DatabaseConnection, storage: Option<Store>) -> Router {
        router(AdminFileState {
            files: Arc::new(FileModeration::new(
                SeaOrmFileModerationStore::new(db.clone()),
                storage,
                Members,
            )),
        })
    }

    async fn send(app: &Router, method: &str, uri: &str, user: &str) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if !user.is_empty() {
            req = req.header("x-user-id", user);
        }
        if !matches!(user, "" | "u1") {
            req = req.header("x-user-role", "admin");
        }
        let req = req.body(Body::empty()).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    const LIST: &str = "/api/v1/admin/files";
    const FILE: &str = "/api/v1/admin/files/f1";

    /// A database with the confirmed file "f1" of "u1".
    async fn with_file() -> DatabaseConnection {
        let db = testing::sqlite().await;
        let repo = SeaOrmFileRepository::new(db.clone());
        let file = StoredFile {
            id: "f1".into(),
            owner_id: "u1".into(),
            storage_key: "files/f1.png".into(),
            storage: "S3".into(),
            file_name: "a.png".into(),
            mime_type: "image/png".into(),
            size: 4,
            status: FileStatus::Pending,
            created_at_ms: 0,
        };
        repo.insert(&file).await.unwrap();
        assert!(repo.activate("f1", "u1").await.unwrap());
        db
    }

    #[tokio::test]
    async fn every_route_needs_an_acting_admin() {
        let store = Store::default();
        let app = app(&with_file().await, Some(store.clone()));
        for (method, uri) in [("GET", LIST), ("DELETE", FILE)] {
            for (user, want) in [
                ("", StatusCode::UNAUTHORIZED),
                ("u1", StatusCode::FORBIDDEN),
                ("withdrawn", StatusCode::FORBIDDEN),
                ("down", StatusCode::SERVICE_UNAVAILABLE),
            ] {
                let (status, _) = send(&app, method, uri, user).await;
                assert_eq!(status, want, "{method} {uri} as {user:?}");
            }
        }
        assert_eq!(*store.deleted.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn a_young_file_is_deleted_again_without_a_second_entry() {
        let db = with_file().await;
        let store = Store::default();
        let app = app(&db, Some(store.clone()));
        let (_, seen) = send(&app, "GET", LIST, "a1").await;
        assert_eq!(seen["items"][0]["url"], "https://cdn/files/f1.png");
        assert_eq!(seen["items"][0]["status"], "active");

        *store.down.lock().unwrap() = true;
        let (status, body) = send(&app, "DELETE", FILE, "a1").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["detail"], "file storage is unavailable");
        let (_, seen) = send(&app, "GET", LIST, "a1").await;
        assert_eq!(seen["items"][0]["status"], "active", "nothing changed");

        *store.down.lock().unwrap() = false;
        for count in [1, 2] {
            let (status, _) = send(&app, "DELETE", FILE, "a1").await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(*store.deleted.lock().unwrap(), count);
        }
        let (_, seen) = send(&app, "GET", &format!("{LIST}?status=deleted"), "a1").await;
        assert!(seen["items"][0]["url"].is_null(), "{seen}");
        assert!(seen["items"][0]["deletedAt"].is_i64());
        let log = SeaOrmModerationStore::new(db);
        let (all, page) = (AuditFilter::default(), PageRequest::default());
        let log = log.audit(&all, &page).await.unwrap();
        assert_eq!(log.total_elements, 1);
        let (status, _) = send(&app, "DELETE", "/api/v1/admin/files/none", "a1").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_list_works_while_storage_is_off() {
        let app = app(&with_file().await, None);
        let (status, seen) = send(&app, "GET", LIST, "a1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(seen["items"][0]["id"], "f1");
        assert!(seen["items"][0]["url"].is_null());
        let (status, body) = send(&app, "DELETE", FILE, "a1").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["detail"], "file storage is off");
        let (status, body) = send(&app, "GET", &format!("{LIST}?status=hidden"), "a1").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["detail"],
            "status must be one of: pending, active, deleted"
        );
    }
}
