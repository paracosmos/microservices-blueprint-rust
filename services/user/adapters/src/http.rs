//! REST API, reached through the edge proxy.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | POST | /api/v1/users | public (sign-up) |
//! | GET | /api/v1/users/me | member |
//! | DELETE | /api/v1/users/me | member |
//! | GET | /api/v1/users/me/notifications | member |

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use serde::{Deserialize, Serialize};
use user_application::{
    AppError, NotificationRepository, NotificationService, PasswordHasher, UserRepository,
    UserService,
};
use user_domain::{Notification, User};

pub struct HttpState<R, H, N> {
    pub users: Arc<UserService<R, H>>,
    pub notifications: Arc<NotificationService<N, R>>,
}

impl<R, H, N> Clone for HttpState<R, H, N> {
    fn clone(&self) -> Self {
        Self {
            users: self.users.clone(),
            notifications: self.notifications.clone(),
        }
    }
}

pub fn router<R, H, N>(state: HttpState<R, H, N>) -> Router
where
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
{
    Router::new()
        .route("/api/v1/users", post(sign_up::<R, H, N>))
        .route(
            "/api/v1/users/me",
            get(me::<R, H, N>).delete(withdraw::<R, H, N>),
        )
        .route(
            "/api/v1/users/me/notifications",
            get(notifications::<R, H, N>),
        )
        .with_state(state)
}

#[derive(Debug, Deserialize)]
pub struct SignUpRequest {
    pub email: String,
    pub password: String,
    pub nickname: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserResponse {
    pub id: String,
    pub email: Option<String>,
    pub nickname: String,
}

impl From<User> for UserResponse {
    fn from(u: User) -> Self {
        Self {
            id: u.id,
            email: u.email.map(|e| e.as_str().to_string()),
            nickname: u.nickname.as_str().to_string(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationResponse {
    pub id: String,
    pub kind: String,
    pub payload: serde_json::Value,
}

impl From<Notification> for NotificationResponse {
    fn from(n: Notification) -> Self {
        Self {
            id: n.id,
            kind: n.kind,
            payload: serde_json::from_str(&n.payload_json).unwrap_or_default(),
        }
    }
}

pub fn problem(e: AppError) -> Problem {
    match e {
        AppError::Invalid(d) => Problem::bad_request(d.to_string()),
        // COMPROMISE (no email verification): 409 tells the caller that the
        // email is registered. OWASP's Authentication Cheat Sheet answers the
        // same way for new and taken emails and sends a mail instead. The edge
        // limits sign-ups per client address to slow down harvesting.
        AppError::EmailTaken => Problem::conflict("email already registered"),
        AppError::InvalidCredentials => Problem::unauthorized(),
        AppError::NotFound => Problem::not_found(),
        AppError::Infra(msg) => Problem::internal(msg),
    }
}

async fn sign_up<R: UserRepository, H: PasswordHasher, N: NotificationRepository>(
    State(state): State<HttpState<R, H, N>>,
    Json(req): Json<SignUpRequest>,
) -> Result<(StatusCode, Json<UserResponse>), Problem> {
    let user = state
        .users
        .sign_up(&req.email, &req.password, &req.nickname)
        .await
        .map_err(problem)?;
    tracing::info!(user_id = %user.id, "member signed up");
    Ok((StatusCode::CREATED, Json(user.into())))
}

async fn me<R: UserRepository, H: PasswordHasher, N: NotificationRepository>(
    State(state): State<HttpState<R, H, N>>,
    AuthUser(user_id): AuthUser,
) -> Result<Json<UserResponse>, Problem> {
    Ok(Json(
        state.users.me(&user_id).await.map_err(problem)?.into(),
    ))
}

async fn withdraw<R: UserRepository, H: PasswordHasher, N: NotificationRepository>(
    State(state): State<HttpState<R, H, N>>,
    AuthUser(user_id): AuthUser,
) -> Result<StatusCode, Problem> {
    state.users.withdraw(&user_id).await.map_err(problem)?;
    tracing::info!(%user_id, "member withdrew");
    Ok(StatusCode::NO_CONTENT)
}

async fn notifications<R: UserRepository, H: PasswordHasher, N: NotificationRepository>(
    State(state): State<HttpState<R, H, N>>,
    AuthUser(user_id): AuthUser,
) -> Result<Json<Vec<NotificationResponse>>, Problem> {
    let list = state
        .notifications
        .latest(&user_id)
        .await
        .map_err(problem)?;
    Ok(Json(list.into_iter().map(Into::into).collect()))
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{SeaOrmNotificationRepository, SeaOrmUserRepository, testing};

    async fn app() -> Router {
        let db = testing::sqlite().await;
        let users = SeaOrmUserRepository::new(db.clone());
        router(HttpState {
            users: Arc::new(UserService::new(users.clone(), Argon2Hasher)),
            notifications: Arc::new(NotificationService::new(
                SeaOrmNotificationRepository::new(db),
                users,
            )),
        })
    }

    #[tokio::test]
    async fn sign_up_then_me() {
        let app = app().await;
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/users")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"email":"kim@example.com","password":"long-enough-passphrase","nickname":"kim"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 1 << 16).await.unwrap()).unwrap();
        let id = body["id"].as_str().unwrap().to_string();

        let res = app
            .clone()
            .oneshot(
                Request::get("/api/v1/users/me")
                    .header("x-user-id", &id)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let res = app
            .oneshot(
                Request::get("/api/v1/users/me")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(res.headers()["content-type"], "application/problem+json");
    }
}
