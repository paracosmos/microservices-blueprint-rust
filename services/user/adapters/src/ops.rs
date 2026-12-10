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
use user_application::{PasswordHasher, UserRepository, UserService};

pub struct OpsState<R, H> {
    pub users: Arc<UserService<R, H>>,
    pub retention: Duration,
    pub job_token: Secret<String>,
}

impl<R, H> Clone for OpsState<R, H> {
    fn clone(&self) -> Self {
        Self {
            users: self.users.clone(),
            retention: self.retention,
            job_token: Secret::new(self.job_token.expose().clone()),
        }
    }
}

/// The routes, or none without a job token: the API is off until one is set.
pub fn router<R: UserRepository, H: PasswordHasher>(
    users: Arc<UserService<R, H>>,
    retention: Duration,
    job_token: Option<Secret<String>>,
) -> Router {
    let Some(job_token) = job_token.filter(|t| !t.expose().is_empty()) else {
        return Router::new();
    };
    Router::new()
        .route(
            "/internal/v1/users/purge-withdrawn",
            post(purge_withdrawn::<R, H>),
        )
        .with_state(OpsState {
            users,
            retention,
            job_token,
        })
}

#[derive(Debug, Serialize)]
pub struct Purged {
    pub purged: u64,
}

async fn purge_withdrawn<R: UserRepository, H: PasswordHasher>(
    State(state): State<OpsState<R, H>>,
    headers: HeaderMap,
) -> Result<Json<Purged>, Problem> {
    if !authorized(&headers, &state.job_token) {
        return Err(Problem::unauthorized());
    }
    let purged = state
        .users
        .purge_withdrawn(state.retention)
        .await
        .map_err(|e| Problem::internal(e.to_string()))?;
    tracing::info!(count = purged, "purged withdrawn members");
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{SeaOrmUserRepository, testing};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    async fn app(token: Option<&str>) -> Router {
        let users = SeaOrmUserRepository::new(testing::sqlite().await);
        router(
            Arc::new(UserService::new(users, Argon2Hasher)),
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
