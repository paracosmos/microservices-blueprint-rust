//! Profile photo REST API for the signed-in member.
//!
//! | Method | Path | Answer |
//! | --- | --- | --- |
//! | PUT | /api/v1/users/me/avatar | 200 with the new photo |
//! | DELETE | /api/v1/users/me/avatar | 204, also without an upload |

use std::future::Future;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::routing::put;
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use user_application::photo::{MAX_PHOTO_BYTES, Photo};
use user_application::{AvatarService, PhotoStore, UploadedPhotos, UserRepository};

use crate::http::{AvatarResponse, MemberSessions, one_change_at_a_time, problem};

pub struct AvatarState<R, S> {
    pub avatars: Arc<AvatarService<R, S>>,
    pub sessions: Arc<dyn MemberSessions>,
}

impl<R, S> Clone for AvatarState<R, S> {
    fn clone(&self) -> Self {
        Self {
            avatars: self.avatars.clone(),
            sessions: self.sessions.clone(),
        }
    }
}

pub fn router<R, S>(state: AvatarState<R, S>) -> Router
where
    R: UserRepository + UploadedPhotos,
    S: PhotoStore,
{
    Router::new()
        .route(
            "/api/v1/users/me/avatar",
            put(upload::<R, S>)
                .layer(DefaultBodyLimit::max(MAX_PHOTO_BYTES))
                .delete(remove::<R, S>),
        )
        .with_state(state)
}

/// Runs the change to its end even when the client goes away.
async fn to_the_end<T: Send + 'static>(
    change: impl Future<Output = Result<T, Problem>> + Send + 'static,
) -> Result<T, Problem> {
    tokio::spawn(change)
        .await
        .unwrap_or_else(|e| Err(Problem::internal(format!("photo change stopped: {e}"))))
}

#[utoipa::path(
    put,
    path = "/api/v1/users/me/avatar",
    operation_id = "upload_avatar",
    tag = "users",
    security(("bearer" = [])),
    description = "Replaces the caller's uploaded profile photo. The body is the image itself: WebP or JPEG, told by its bytes, square, at most 512 pixels a side and 512 KB. EXIF, XMP and comments are dropped before it is stored. The upload is shown rather than a provider's photo.",
    request_body(content(("image/webp"), ("image/jpeg"))),
    responses(
        (status = 200, description = "OK", body = AvatarResponse),
        (status = 400, description = "not square, too large a side, moving, or damaged", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "the account is suspended", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "withdrawn member", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "another change to this account is in progress", body = Problem, content_type = "application/problem+json"),
        (status = 413, description = "more than 512 KB", body = Problem, content_type = "application/problem+json"),
        (status = 415, description = "neither WebP nor JPEG", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "file storage is off or does not answer, or the account could not be locked", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn upload<R: UserRepository + UploadedPhotos, S: PhotoStore>(
    State(state): State<AvatarState<R, S>>,
    AuthUser(user_id): AuthUser,
    body: Bytes,
) -> Result<Json<AvatarResponse>, Problem> {
    let photo = Photo::parse(&body).map_err(|e| problem(e.into()))?;
    to_the_end(async move {
        let avatar = one_change_at_a_time(&state.sessions, &user_id, async {
            state.avatars.upload(&user_id, photo).await.map_err(problem)
        })
        .await?;
        tracing::info!(%user_id, "member uploaded a photo");
        Ok(Json(avatar.into()))
    })
    .await
}

#[utoipa::path(
    delete,
    path = "/api/v1/users/me/avatar",
    operation_id = "remove_avatar",
    tag = "users",
    security(("bearer" = [])),
    description = "Deletes the caller's uploaded photo, if any. The photo of a linked provider shows again.",
    responses(
        (status = 204, description = "No Content"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "the account is suspended", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "withdrawn member", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "another change to this account is in progress", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "file storage is off or does not answer, or the account could not be locked", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn remove<R: UserRepository + UploadedPhotos, S: PhotoStore>(
    State(state): State<AvatarState<R, S>>,
    AuthUser(user_id): AuthUser,
) -> Result<StatusCode, Problem> {
    to_the_end(async move {
        one_change_at_a_time(&state.sessions, &user_id, async {
            state.avatars.remove(&user_id).await.map_err(problem)
        })
        .await?;
        tracing::info!(%user_id, "member removed the uploaded photo");
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(upload, remove))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    use axum::response::Response;
    use tower::ServiceExt;
    use user_application::photo::samples;
    use user_application::{InfraError, SignUpConsents, Sweep, UserService};
    use user_domain::Locale;

    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{SeaOrmUserRepository, testing};
    use crate::http::{LockFuture, SessionsFuture};

    /// A bucket in memory.
    #[derive(Clone, Default)]
    struct Bucket {
        files: Arc<Mutex<BTreeMap<String, Photo>>>,
        /// Stores the file, but answers with an error, as after a timeout.
        broken: Arc<AtomicBool>,
        slow: Arc<AtomicBool>,
    }

    impl Bucket {
        fn keys(&self) -> Vec<String> {
            self.files.lock().unwrap().keys().cloned().collect()
        }

        fn answer(&self) -> Result<(), InfraError> {
            if self.broken.load(Ordering::SeqCst) {
                return Err(InfraError("timeout".into()));
            }
            Ok(())
        }
    }

    impl PhotoStore for Bucket {
        async fn put(&self, key: &str, photo: Photo) -> Result<(), InfraError> {
            if self.slow.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            self.files.lock().unwrap().insert(key.into(), photo);
            self.answer()
        }

        async fn delete(&self, key: &str) -> Result<(), InfraError> {
            self.answer()?;
            self.files.lock().unwrap().remove(key);
            Ok(())
        }

        fn public_url(&self, key: &str) -> String {
            format!("https://photos.example/public/{key}")
        }
    }

    /// Only the member lock matters here.
    #[derive(Default)]
    struct Locks {
        held: Mutex<Vec<String>>,
        down: AtomicBool,
    }

    impl MemberSessions for Locks {
        fn end_all<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            Box::pin(async { Ok(()) })
        }
        fn revoke_access<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            Box::pin(async { Ok(()) })
        }
        fn reinstate_access<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            Box::pin(async { Ok(()) })
        }
        fn hold_new_sign_in_methods<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            Box::pin(async { Ok(()) })
        }
        fn reset_sign_in_failures<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            Box::pin(async { Ok(()) })
        }
        fn lock<'a>(&'a self, id: &'a str) -> LockFuture<'a> {
            Box::pin(async move {
                if self.down.load(Ordering::SeqCst) {
                    return Err("down".into());
                }
                let mut held = self.held.lock().unwrap();
                if held.iter().any(|h| h == id) {
                    return Ok(None);
                }
                held.push(id.into());
                Ok(Some("t".into()))
            })
        }
        fn unlock<'a>(&'a self, id: &'a str, _: &'a str) -> SessionsFuture<'a> {
            Box::pin(async move {
                self.held.lock().unwrap().retain(|h| h != id);
                Ok(())
            })
        }
    }

    struct Rig {
        users: UserService<SeaOrmUserRepository, Argon2Hasher>,
        avatars: Arc<AvatarService<SeaOrmUserRepository, Bucket>>,
        bucket: Bucket,
        locks: Arc<Locks>,
        app: Router,
        kim: String,
    }

    async fn rig(storage: bool) -> Rig {
        let repo = SeaOrmUserRepository::new(testing::sqlite().await);
        let users = UserService::new(repo.clone(), Argon2Hasher);
        let kim = users
            .sign_up(
                "kim@example.com",
                &testing::PASSPHRASE,
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap()
            .id;
        let bucket = Bucket::default();
        let avatars = Arc::new(AvatarService::new(repo, storage.then(|| bucket.clone())));
        let locks = Arc::new(Locks::default());
        let app = super::router(AvatarState {
            avatars: avatars.clone(),
            sessions: locks.clone(),
        })
        .layer(axum::middleware::map_response(
            blueprint_core::error::rejections_as_problems,
        ));
        Rig {
            users,
            avatars,
            bucket,
            locks,
            app,
            kim,
        }
    }

    impl Rig {
        fn request(&self, method: &str, body: Vec<u8>) -> Request<Body> {
            Request::builder()
                .method(method)
                .uri("/api/v1/users/me/avatar")
                .header("x-user-id", &self.kim)
                .header(header::CONTENT_TYPE, "image/png")
                .body(Body::from(body))
                .unwrap()
        }

        async fn send(&self, method: &str, body: Vec<u8>) -> Response {
            let request = self.request(method, body);
            self.app.clone().oneshot(request).await.unwrap()
        }

        async fn put(&self, body: Vec<u8>) -> u16 {
            self.send("PUT", body).await.status().as_u16()
        }

        async fn remove(&self) -> u16 {
            self.send("DELETE", Vec::new()).await.status().as_u16()
        }

        async fn shown(&self) -> Option<String> {
            self.users.avatar(&self.kim).await.unwrap().map(|a| a.url)
        }
    }

    #[tokio::test]
    async fn an_upload_is_stored_clean_and_a_new_one_replaces_the_file() {
        let rig = rig(true).await;
        let res = rig.send("PUT", samples::webp_with_metadata(512)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["source"], "upload");
        let first = body["url"].as_str().unwrap().to_string();
        assert!(first.starts_with("https://photos.example/public/avatars/"));
        assert!(first.contains("?v="), "{first}");
        assert_eq!(rig.shown().await, Some(first.clone()));

        let keys = rig.bucket.keys();
        assert_eq!(keys.len(), 1);
        assert!(!keys[0].contains(&rig.kim), "the address tells no member");
        let stored = rig.bucket.files.lock().unwrap()[&keys[0]].clone();
        assert_eq!(stored.content_type, "image/webp");
        assert!(!stored.bytes.windows(6).any(|w| w == b"SECRET"));

        tokio::time::sleep(Duration::from_millis(2)).await;
        assert_eq!(rig.put(samples::jpeg(256, 256)).await, 200);
        assert_eq!(rig.bucket.keys(), keys);
        assert_ne!(rig.shown().await, Some(first));

        assert_eq!(rig.remove().await, 204);
        assert!(rig.bucket.keys().is_empty());
        assert_eq!(rig.shown().await, None);
        assert_eq!(rig.remove().await, 204);
    }

    #[tokio::test]
    async fn a_photo_that_does_not_fit_is_refused() {
        let rig = rig(true).await;
        for (body, status) in [
            (samples::webp(512, 300), 400),
            (samples::animated_webp(256), 400),
            (b"GIF89a".to_vec(), 415),
            (Vec::new(), 415),
            (vec![0; MAX_PHOTO_BYTES + 1], 413),
        ] {
            let res = rig.send("PUT", body).await;
            assert_eq!(res.status().as_u16(), status);
            assert_eq!(
                res.headers()[header::CONTENT_TYPE],
                "application/problem+json"
            );
        }
        assert!(rig.bucket.keys().is_empty());
    }

    #[tokio::test]
    async fn an_upload_that_failed_is_not_shown_and_leaves_no_second_file() {
        let rig = rig(true).await;
        rig.bucket.broken.store(true, Ordering::SeqCst);
        assert_eq!(rig.put(samples::webp(512, 512)).await, 503);
        assert_eq!(rig.shown().await, None);
        let keys = rig.bucket.keys();
        assert_eq!(keys.len(), 1);

        rig.bucket.broken.store(false, Ordering::SeqCst);
        assert_eq!(rig.put(samples::webp(512, 512)).await, 200);
        assert_eq!(rig.bucket.keys(), keys);

        // A photo that cannot be deleted is hidden at once and deleted by a retry.
        rig.bucket.broken.store(true, Ordering::SeqCst);
        assert_eq!(rig.remove().await, 503);
        assert_eq!(rig.shown().await, None);
        rig.bucket.broken.store(false, Ordering::SeqCst);
        assert_eq!(rig.remove().await, 204);
        assert!(rig.bucket.keys().is_empty());
    }

    #[tokio::test]
    async fn an_upload_ends_even_when_the_client_goes_away() {
        let rig = rig(true).await;
        rig.bucket.slow.store(true, Ordering::SeqCst);
        let request = rig.request("PUT", samples::webp(512, 512));
        let cut = tokio::time::timeout(Duration::from_millis(20), rig.app.clone().oneshot(request));
        assert!(cut.await.is_err());
        assert_eq!(rig.put(samples::webp(512, 512)).await, 409, "still running");
        for _ in 0..100 {
            if rig.shown().await.is_some() && rig.locks.held.lock().unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the upload did not end");
    }

    #[tokio::test]
    async fn only_an_active_member_changes_the_photo() {
        let rig = rig(true).await;
        rig.locks.down.store(true, Ordering::SeqCst);
        assert_eq!(rig.put(samples::webp(512, 512)).await, 503);
        rig.locks.down.store(false, Ordering::SeqCst);
        rig.users.withdraw(&rig.kim).await.unwrap();
        assert_eq!(rig.put(samples::webp(512, 512)).await, 404);
        assert_eq!(rig.remove().await, 404);
        assert!(rig.bucket.keys().is_empty());
    }

    #[tokio::test]
    async fn without_storage_only_uploads_are_refused() {
        let rig = rig(false).await;
        assert_eq!(rig.put(samples::webp(512, 512)).await, 503);
        assert_eq!(rig.remove().await, 204);
    }

    #[tokio::test]
    async fn a_purge_deletes_the_file_once_the_store_answers() {
        let rig = rig(true).await;
        assert_eq!(rig.put(samples::webp(512, 512)).await, 200);
        rig.users.withdraw(&rig.kim).await.unwrap();
        assert_eq!(rig.avatars.sweep().await.unwrap(), Sweep::default());

        // Withdrawal times are whole seconds.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        rig.bucket.broken.store(true, Ordering::SeqCst);
        let purged = crate::ops::purge(&rig.users, &rig.avatars, Duration::ZERO).await;
        assert_eq!(purged.unwrap(), 1, "the store does not hold up the purge");
        assert_eq!(rig.bucket.keys().len(), 1);

        rig.bucket.broken.store(false, Ordering::SeqCst);
        let swept = rig.avatars.sweep().await.unwrap();
        assert_eq!(
            swept,
            Sweep {
                removed: 1,
                ..Sweep::default()
            }
        );
        assert!(rig.bucket.keys().is_empty());
        assert_eq!(rig.avatars.sweep().await.unwrap(), Sweep::default());
    }
}
