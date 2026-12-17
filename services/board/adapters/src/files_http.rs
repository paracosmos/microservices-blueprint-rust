//! File API, reached through the edge proxy. A token is required.
//!
//! | Method | Path | Answer |
//! | --- | --- | --- |
//! | POST | /api/v1/files/presign | 201 how to upload |
//! | POST | /api/v1/files/presign/{id}/callback | 200 the checked file |
//! | DELETE | /api/v1/files/{id} | 204 |
//!
//! Someone else's file answers 404, like a missing one. A withdrawn member
//! gets 403 before anything is looked up. Every file route answers 503 while
//! the member check or the store does not answer, and while storage is off.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{any, delete, post};
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use blueprint_core::shutdown::Shutdown;
use board_application::commands::MemberAccess;
use board_application::files::{
    FileAppError, FileRepository, FileService, FileView, PresignCommand, StoragePort,
};
use board_domain::FileError;
use serde::{Deserialize, Serialize};

const PRESIGN: &str = "/api/v1/files/presign";
const CALLBACK: &str = "/api/v1/files/presign/{id}/callback";
const FILE: &str = "/api/v1/files/{id}";

pub struct FileState<R, S, M> {
    pub files: Arc<FileService<R, S, M>>,
}

impl<R, S, M> Clone for FileState<R, S, M> {
    fn clone(&self) -> Self {
        Self {
            files: self.files.clone(),
        }
    }
}

pub fn router<R: FileRepository, S: StoragePort, M: MemberAccess>(
    state: FileState<R, S, M>,
) -> Router {
    Router::new()
        .route(PRESIGN, post(presign::<R, S, M>))
        .route(CALLBACK, post(confirm::<R, S, M>))
        .route(FILE, delete(remove::<R, S, M>))
        .with_state(state)
}

/// The routes while file storage is off (APP__STORAGE__ENABLED=false).
pub fn disabled_router() -> Router {
    async fn off() -> Problem {
        problem(FileAppError::StorageOff)
    }
    Router::new()
        .route("/api/v1/files", any(off))
        .route("/api/v1/files/{*rest}", any(off))
}

pub(crate) fn problem(e: FileAppError) -> Problem {
    match e {
        FileAppError::Invalid(f @ FileError::Unsupported) => {
            Problem::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, Some(f.to_string()))
        }
        FileAppError::Invalid(f @ FileError::TooLarge) => {
            Problem::new(StatusCode::PAYLOAD_TOO_LARGE, Some(f.to_string()))
        }
        FileAppError::Invalid(f) => Problem::bad_request(f.to_string()),
        FileAppError::NotFound => Problem::not_found(),
        FileAppError::Forbidden => Problem::new(StatusCode::FORBIDDEN, None),
        FileAppError::Unavailable(m) => {
            tracing::warn!(error = %m, "dependency unavailable");
            Problem::new(StatusCode::SERVICE_UNAVAILABLE, None)
        }
        FileAppError::StorageOff | FileAppError::StorageDown(_) => {
            if let FileAppError::StorageDown(cause) = &e {
                tracing::warn!(error = %cause, "file storage failed");
            }
            Problem::new(StatusCode::SERVICE_UNAVAILABLE, Some(e.to_string()))
        }
        FileAppError::Infra(m) => Problem::internal(m),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PresignRequest {
    file_name: String,
    content_type: String,
    size: i64,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PresignResponse {
    file_id: String,
    upload_url: String,
    method: &'static str,
    headers: BTreeMap<String, String>,
    expires_in: u64,
    url: String,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FileResponse {
    file_id: String,
    file_name: String,
    mime_type: String,
    size: u64,
    url: String,
}

impl From<FileView> for FileResponse {
    fn from(f: FileView) -> Self {
        Self {
            file_id: f.file_id,
            file_name: f.file_name,
            mime_type: f.mime_type,
            size: f.size,
            url: f.url,
        }
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/files/presign",
    operation_id = "presign_upload",
    tag = "files",
    security(("bearer" = [])),
    description = "Reserves an upload. Send the file to uploadUrl with method and every header in headers, then call the callback.",
    request_body = PresignRequest,
    responses(
        (status = 201, description = "Created", body = PresignResponse),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "the member is withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 413, description = "Content Too Large", body = Problem, content_type = "application/problem+json"),
        (status = 415, description = "Unsupported Media Type", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check or file storage is unavailable, or file storage is off", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn presign<R: FileRepository, S: StoragePort, M: MemberAccess>(
    State(s): State<FileState<R, S, M>>,
    AuthUser(user_id): AuthUser,
    Json(req): Json<PresignRequest>,
) -> Result<(StatusCode, Json<PresignResponse>), Problem> {
    // The service refuses an empty size, after it checked the member.
    let size = u64::try_from(req.size).unwrap_or(0);
    let p = s
        .files
        .presign(
            &user_id,
            PresignCommand {
                file_name: req.file_name,
                content_type: req.content_type,
                size,
            },
        )
        .await
        .map_err(problem)?;
    Ok((
        StatusCode::CREATED,
        Json(PresignResponse {
            file_id: p.file_id,
            upload_url: p.upload.upload_url,
            method: p.upload.method,
            headers: p.upload.headers,
            expires_in: p.upload.expires_in,
            url: p.url,
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/api/v1/files/presign/{id}/callback",
    operation_id = "confirm_upload",
    tag = "files",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "file id")),
    description = "Checks the stored object (size and type) and activates the file. A rejected object is deleted and the file stays pending.",
    responses(
        (status = 200, description = "OK", body = FileResponse),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "the member is withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 413, description = "Content Too Large", body = Problem, content_type = "application/problem+json"),
        (status = 415, description = "Unsupported Media Type", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check or file storage is unavailable, or file storage is off", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn confirm<R: FileRepository, S: StoragePort, M: MemberAccess>(
    State(s): State<FileState<R, S, M>>,
    AuthUser(user_id): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<FileResponse>, Problem> {
    Ok(Json(
        s.files
            .confirm(&user_id, &id)
            .await
            .map_err(problem)?
            .into(),
    ))
}

#[utoipa::path(
    delete,
    path = "/api/v1/files/{id}",
    operation_id = "remove_file",
    tag = "files",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "file id")),
    responses(
        (status = 204, description = "No Content"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "the member is withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check or file storage is unavailable, or file storage is off", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn remove<R: FileRepository, S: StoragePort, M: MemberAccess>(
    State(s): State<FileState<R, S, M>>,
    AuthUser(user_id): AuthUser,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    s.files.delete(&user_id, &id).await.map_err(problem)?;
    Ok(StatusCode::NO_CONTENT)
}

/// While storage is on, removes unconfirmed uploads every `every`, and again
/// at once after a pass that removed something.
pub async fn run_sweep<R: FileRepository, S: StoragePort, M: MemberAccess>(
    files: Arc<FileService<R, S, M>>,
    every: Duration,
    shutdown: Shutdown,
) {
    let stop = shutdown.wait();
    tokio::pin!(stop);
    loop {
        let now_ms = (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        let removed = match files.sweep_stale_pending(now_ms).await {
            Ok(report) => {
                for failure in &report.failed {
                    tracing::error!(%failure, "could not remove an unconfirmed object");
                }
                if report.removed > 0 {
                    tracing::info!(count = report.removed, "removed unconfirmed uploads");
                }
                report.removed
            }
            Err(e) => {
                tracing::warn!(error = %e, "pending file sweep failed, will retry");
                0
            }
        };
        if removed > 0 {
            tokio::select! {
                biased;
                () = &mut stop => break,
                () = tokio::task::yield_now() => continue,
            }
        }
        tokio::select! {
            () = &mut stop => break,
            () = tokio::time::sleep(every) => {}
        }
    }
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(presign, confirm, remove))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use blueprint_core::http::USER_ID_HEADER;
    use board_application::InfraError;
    use board_application::files::{StoredHead, UploadInstructions};
    use tower::ServiceExt;

    use super::*;
    use crate::db::testing;
    use crate::files_db::SeaOrmFileRepository;
    use crate::members::testing::Members;

    #[derive(Default)]
    struct Store(Mutex<Option<StoredHead>>);

    impl StoragePort for Store {
        fn provider(&self) -> &'static str {
            "s3"
        }

        async fn sign_upload(
            &self,
            key: &str,
            content_type: &str,
            _size: u64,
        ) -> Result<UploadInstructions, InfraError> {
            Ok(UploadInstructions {
                method: "PUT",
                upload_url: format!("https://store/{key}"),
                headers: BTreeMap::from([("Content-Type".into(), content_type.into())]),
                expires_in: 300,
            })
        }

        async fn read_head(
            &self,
            _key: &str,
            _len: usize,
        ) -> Result<Option<StoredHead>, InfraError> {
            Ok(self.0.lock().unwrap().clone())
        }

        async fn delete(&self, _key: &str) -> Result<(), InfraError> {
            Ok(())
        }

        fn public_url(&self, key: &str) -> String {
            format!("https://cdn/{key}")
        }
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        user: Option<&str>,
        body: &str,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(u) = user {
            req = req.header(USER_ID_HEADER, u);
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn presign_confirm_and_delete() {
        let files = Arc::new(FileService::new(
            SeaOrmFileRepository::new(testing::sqlite().await),
            Store::default(),
            Members,
        ));
        let app = router(FileState {
            files: files.clone(),
        });
        let png = r#"{"fileName":"a.png","contentType":"image/png","size":12}"#;

        assert_eq!(
            call(&app, "POST", PRESIGN, None, png).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, body) = call(&app, "POST", PRESIGN, Some("u1"), png).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["method"], "PUT");
        assert_eq!(body["headers"]["Content-Type"], "image/png");
        assert_eq!(body["expiresIn"], 300);
        let id = body["fileId"].as_str().unwrap().to_string();
        assert_eq!(body["url"], format!("https://cdn/files/{id}.png"));

        let callback = format!("/api/v1/files/presign/{id}/callback");
        assert_eq!(
            call(&app, "POST", &callback, Some("u1"), "").await.0,
            StatusCode::NOT_FOUND
        );
        *files_store(&files).0.lock().unwrap() = Some(StoredHead {
            size: 12,
            content_type: Some("image/png".into()),
            prefix: b"\x89PNG\r\n\x1a\n0000".to_vec(),
        });
        assert_eq!(
            call(&app, "POST", &callback, Some("u2"), "").await.0,
            StatusCode::NOT_FOUND
        );
        let (status, body) = call(&app, "POST", &callback, Some("u1"), "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (body["fileName"].as_str(), body["size"].as_u64()),
            (Some("a.png"), Some(12))
        );

        let file = format!("/api/v1/files/{id}");
        assert_eq!(
            call(&app, "DELETE", &file, Some("u2"), "").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(&app, "DELETE", &file, Some("u1"), "").await.0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            call(&app, "DELETE", &file, Some("u1"), "").await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn refusals_map_to_400_413_and_415() {
        let files = Arc::new(FileService::new(
            SeaOrmFileRepository::new(testing::sqlite().await),
            Store::default(),
            Members,
        ));
        let app = router(FileState { files });
        let presign =
            |t: &str, size: i64| format!(r#"{{"fileName":"a","contentType":"{t}","size":{size}}}"#);

        assert_eq!(
            call(&app, "POST", PRESIGN, Some("u1"), &presign("text/html", 1))
                .await
                .0,
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert_eq!(
            call(&app, "POST", PRESIGN, Some("u1"), &presign("image/png", 0))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            call(&app, "POST", PRESIGN, Some("u1"), &presign("image/png", -1))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            call(
                &app,
                "POST",
                PRESIGN,
                Some("u1"),
                &presign("image/png", 10 * 1024 * 1024 + 1)
            )
            .await
            .0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[tokio::test]
    async fn a_withdrawn_member_gets_403_and_a_failed_check_503_on_every_route() {
        let files = Arc::new(FileService::new(
            SeaOrmFileRepository::new(testing::sqlite().await),
            Store::default(),
            Members,
        ));
        let app = router(FileState { files });
        let png = r#"{"fileName":"a.png","contentType":"image/png","size":12}"#;
        let negative = r#"{"fileName":"a.png","contentType":"image/png","size":-1}"#;

        for (user, want) in [
            ("withdrawn", StatusCode::FORBIDDEN),
            ("down", StatusCode::SERVICE_UNAVAILABLE),
        ] {
            for (method, uri, body) in [
                ("POST", PRESIGN, png),
                ("POST", PRESIGN, negative),
                ("POST", "/api/v1/files/presign/x/callback", ""),
                ("DELETE", "/api/v1/files/x", ""),
            ] {
                let (status, problem) = call(&app, method, uri, Some(user), body).await;
                assert_eq!(status, want, "{method} {uri}");
                assert_eq!(problem["status"], want.as_u16(), "{method} {uri}");
            }
        }
    }

    #[tokio::test]
    async fn every_file_route_is_503_while_storage_is_off() {
        let app = disabled_router();

        assert_eq!(
            call(&app, "POST", PRESIGN, Some("u1"), "{}").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/v1/files/presign/x/callback",
                Some("u1"),
                ""
            )
            .await
            .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            call(&app, "DELETE", "/api/v1/files/x", Some("u1"), "")
                .await
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            call(&app, "GET", "/api/v1/files/x", Some("u1"), "").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn the_sweep_stops_on_shutdown() {
        let files = Arc::new(FileService::new(
            SeaOrmFileRepository::new(testing::sqlite().await),
            Store::default(),
            Members,
        ));
        let (tx, shutdown) = Shutdown::manual();
        let sweep = tokio::spawn(run_sweep(files, Duration::from_secs(3600), shutdown));
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), sweep)
            .await
            .unwrap()
            .unwrap();
    }

    fn files_store(files: &FileService<SeaOrmFileRepository, Store, Members>) -> &Store {
        files.storage()
    }
}
