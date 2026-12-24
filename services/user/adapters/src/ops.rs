//! Internal operations API for schedulers outside the cluster. The edge
//! never routes paths with an `internal` segment, so only callers on the
//! private network reach it, and each call needs the job token.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | POST | /internal/v1/users/purge-withdrawn | `Authorization: Bearer <job token>` |

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use axum::routing::post;
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::secret::Secret;
use serde::Serialize;
use sha2::{Digest, Sha256};
use user_application::{
    AppError, AvatarService, PasswordHasher, PhotoStore, UploadedPhotos, UserRepository,
    UserService,
};

pub struct OpsState<R, H, S> {
    pub users: Arc<UserService<R, H>>,
    pub avatars: Arc<AvatarService<R, S>>,
    pub retention: Duration,
    pub job_token: Secret<String>,
}

impl<R, H, S> Clone for OpsState<R, H, S> {
    fn clone(&self) -> Self {
        Self {
            users: self.users.clone(),
            avatars: self.avatars.clone(),
            retention: self.retention,
            job_token: self.job_token.clone(),
        }
    }
}

/// The routes, or none without a job token: the API is off until one is set.
pub fn router<R, H, S>(
    users: Arc<UserService<R, H>>,
    avatars: Arc<AvatarService<R, S>>,
    retention: Duration,
    job_token: Option<Secret<String>>,
) -> Router
where
    R: UserRepository + UploadedPhotos,
    H: PasswordHasher,
    S: PhotoStore,
{
    let Some(job_token) = job_token.filter(|t| !t.expose().is_empty()) else {
        return Router::new();
    };
    Router::new()
        .route(
            "/internal/v1/users/purge-withdrawn",
            post(purge_withdrawn::<R, H, S>),
        )
        .with_state(OpsState {
            users,
            avatars,
            retention,
            job_token,
        })
}

/// Deletes members withdrawn longer than `retention`, then the photos they
/// uploaded. A photo that stays behind is tried again by the next run.
pub async fn purge<R, H, S>(
    users: &UserService<R, H>,
    avatars: &AvatarService<R, S>,
    retention: Duration,
) -> Result<u64, AppError>
where
    R: UserRepository + UploadedPhotos,
    H: PasswordHasher,
    S: PhotoStore,
{
    let purged = users.purge_withdrawn(retention).await?;
    let photos = avatars.sweep().await?;
    tracing::info!(
        count = purged,
        photos = photos.removed,
        "purged withdrawn members"
    );
    if let Some(error) = photos.error {
        tracing::error!(
            count = photos.left,
            error,
            "photos of purged members not deleted; the next run tries again"
        );
    }
    Ok(purged)
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Purged {
    pub purged: u64,
}

#[utoipa::path(
    post,
    path = "/internal/v1/users/purge-withdrawn",
    operation_id = "purge_withdrawn",
    tag = "internal",
    security(("bearer" = [])),
    description = "Deletes members withdrawn longer than the retention period. Bearer is the job token (APP__ADMIN__JOB_TOKEN), not a member token; without a job token the route does not exist. Not routed by the edge.",
    responses(
        (status = 200, description = "OK", body = Purged),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn purge_withdrawn<R: UserRepository + UploadedPhotos, H: PasswordHasher, S: PhotoStore>(
    State(state): State<OpsState<R, H, S>>,
    headers: HeaderMap,
) -> Result<Json<Purged>, Problem> {
    if !authorized(&headers, &state.job_token) {
        return Err(Problem::unauthorized());
    }
    let purged = purge(&state.users, &state.avatars, state.retention)
        .await
        .map_err(crate::http::problem)?;
    Ok(Json(Purged { purged }))
}

/// Compares digests, so the time taken does not depend on how much of the
/// token matched.
fn authorized(headers: &HeaderMap, token: &Secret<String>) -> bool {
    let Some(given) = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return false;
    };
    Sha256::digest(given.as_bytes()) == Sha256::digest(token.expose().as_bytes())
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(purge_withdrawn))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{SeaOrmUserRepository, testing};
    use crate::photo_store::StoredPhotos;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;
    use user_domain::Locale;

    async fn app(token: Option<&str>) -> Router {
        let users = SeaOrmUserRepository::new(testing::sqlite().await);
        router(
            Arc::new(UserService::new(users.clone(), Argon2Hasher)),
            Arc::new(AvatarService::new(users, None::<StoredPhotos>)),
            Duration::from_secs(86_400),
            token.map(|t| Secret::new(t.to_string())),
        )
    }

    async fn call(app: Router, auth: Option<&str>) -> StatusCode {
        let mut req = Request::post("/internal/v1/users/purge-withdrawn");
        if let Some(a) = auth {
            req = req.header(AUTHORIZATION, a);
        }
        app.oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn the_purge_deletes_members_withdrawn_before_the_retention() {
        use crate::db::users;
        use sea_orm::sea_query::Expr;
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        use user_application::SignUpConsents;

        let db = testing::sqlite().await;
        let users = Arc::new(UserService::new(
            SeaOrmUserRepository::new(db.clone()),
            Argon2Hasher,
        ));
        for (email, days_ago) in [("old@example.com", 2), ("new@example.com", 0)] {
            let member = users
                .sign_up(
                    email,
                    "long-enough-passphrase",
                    "m",
                    Locale::Ko,
                    SignUpConsents::unchecked(vec![]),
                )
                .await
                .unwrap();
            users.withdraw(&member.id).await.unwrap();
            let at = blueprint_db::now() - time::Duration::days(days_ago);
            users::Entity::update_many()
                .col_expr(users::Column::DeletedAt, Expr::value(Some(at)))
                .filter(users::Column::Id.eq(member.id.clone()))
                .exec(&db)
                .await
                .unwrap();
        }
        let avatars = AvatarService::new(SeaOrmUserRepository::new(db), None::<StoredPhotos>);
        let app = router(
            users,
            Arc::new(avatars),
            Duration::from_secs(86_400),
            Some(Secret::new("s3cret".into())),
        );
        let purge = || {
            Request::post("/internal/v1/users/purge-withdrawn")
                .header(AUTHORIZATION, "Bearer s3cret")
                .body(Body::empty())
                .unwrap()
        };
        for expected in [1, 0] {
            let res = app.clone().oneshot(purge()).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
            assert_eq!(body, format!(r#"{{"purged":{expected}}}"#));
        }
    }

    #[tokio::test]
    async fn the_purge_needs_the_job_token_and_is_off_without_one() {
        assert_eq!(
            call(app(Some("s3cret")).await, Some("Bearer s3cret")).await,
            StatusCode::OK
        );
        assert_eq!(
            call(app(Some("s3cret")).await, Some("Bearer s3cre")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(app(Some("s3cret")).await, None).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(app(None).await, Some("Bearer ")).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(app(Some("")).await, Some("Bearer ")).await,
            StatusCode::NOT_FOUND
        );
    }
}
