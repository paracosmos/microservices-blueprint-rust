//! Web push subscription REST API for the signed-in member.
//!
//! | Method | Path | Answer |
//! | --- | --- | --- |
//! | POST | /api/v1/users/me/push-subscriptions | 201 |
//! | DELETE | /api/v1/users/me/push-subscriptions?endpoint= | 204, also for an unknown endpoint |
//! | POST | /api/v1/users/me/push-subscriptions/test | 202 |

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use serde::Deserialize;
use tokio::sync::Semaphore;
use user_application::{
    PushSender, PushService, PushSubscription, PushSubscriptions, UserRepository,
};

use crate::http::problem;

/// Test sends handled at once in the background; more are dropped.
pub const MAX_PENDING_TESTS: usize = 8;

pub struct PushState<S, P, R> {
    pub push: Arc<PushService<S, P, R>>,
    pub pending: Arc<Semaphore>,
}

impl<S, P, R> Clone for PushState<S, P, R> {
    fn clone(&self) -> Self {
        Self {
            push: self.push.clone(),
            pending: self.pending.clone(),
        }
    }
}

pub fn router<S, P, R>(state: PushState<S, P, R>) -> Router
where
    S: PushSubscriptions,
    P: PushSender,
    R: UserRepository,
{
    Router::new()
        .route(
            "/api/v1/users/me/push-subscriptions",
            post(subscribe::<S, P, R>).delete(unsubscribe::<S, P, R>),
        )
        .route(
            "/api/v1/users/me/push-subscriptions/test",
            post(test_send::<S, P, R>),
        )
        .with_state(state)
}

/// The JSON of a browser `PushSubscription` (W3C Push API `toJSON()`).
#[derive(Deserialize, utoipa::ToSchema)]
pub struct SubscribeRequest {
    pub endpoint: String,
    pub keys: SubscriptionKeys,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SubscriptionKeys {
    pub p256dh: String,
    pub auth: String,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct EndpointQuery {
    pub endpoint: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/users/me/push-subscriptions",
    operation_id = "subscribe_push",
    tag = "push",
    security(("bearer" = [])),
    request_body = SubscribeRequest,
    responses(
        (status = 201, description = "Created"),
        (status = 400, description = "not a supported push service, or bad keys", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "withdrawn member", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn subscribe<S: PushSubscriptions, P: PushSender, R: UserRepository>(
    State(state): State<PushState<S, P, R>>,
    AuthUser(user_id): AuthUser,
    Json(req): Json<SubscribeRequest>,
) -> Result<StatusCode, Problem> {
    let sub = PushSubscription::parse(&req.endpoint, &req.keys.p256dh, &req.keys.auth)
        .map_err(problem)?;
    state
        .push
        .subscribe(&user_id, &sub)
        .await
        .map_err(problem)?;
    Ok(StatusCode::CREATED)
}

#[utoipa::path(
    delete,
    path = "/api/v1/users/me/push-subscriptions",
    operation_id = "unsubscribe_push",
    tag = "push",
    security(("bearer" = [])),
    params(EndpointQuery),
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn unsubscribe<S: PushSubscriptions, P: PushSender, R: UserRepository>(
    State(state): State<PushState<S, P, R>>,
    AuthUser(user_id): AuthUser,
    Query(q): Query<EndpointQuery>,
) -> Result<StatusCode, Problem> {
    state
        .push
        .unsubscribe(&user_id, &q.endpoint)
        .await
        .map_err(problem)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Sends a test message to the caller's subscriptions in the background.
#[utoipa::path(
    post,
    path = "/api/v1/users/me/push-subscriptions/test",
    operation_id = "send_test_push",
    tag = "push",
    security(("bearer" = [])),
    responses(
        (status = 202, description = "sent in the background"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn test_send<S: PushSubscriptions, P: PushSender, R: UserRepository>(
    State(state): State<PushState<S, P, R>>,
    AuthUser(user_id): AuthUser,
) -> StatusCode {
    let Ok(permit) = state.pending.clone().try_acquire_owned() else {
        tracing::warn!("too many push tests in flight; one dropped");
        return StatusCode::ACCEPTED;
    };
    tokio::spawn(async move {
        match state
            .push
            .send_to(&user_id, "테스트", "Web Push 도착!", None)
            .await
        {
            Ok(report) => log_report(&user_id, &report),
            Err(e) => tracing::error!(%user_id, error = %e, "test push not sent"),
        }
        drop(permit);
    });
    StatusCode::ACCEPTED
}

/// Logs a send to every subscription of `user_id`.
pub fn log_report(user_id: &str, report: &user_application::PushReport) {
    for error in &report.failed {
        tracing::warn!(%user_id, %error, "web push not delivered");
    }
    tracing::info!(
        %user_id,
        delivered = report.delivered,
        skipped = report.skipped,
        gone = report.gone,
        failed = report.failed.len(),
        "web push sent"
    );
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(subscribe, unsubscribe, test_send))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;
    use user_application::{Delivery, InfraError};

    use super::*;
    use crate::db::{SeaOrmPushSubscriptions, SeaOrmUserRepository, testing};

    struct Never;

    impl PushSender for Never {
        async fn send(&self, _: &PushSubscription, _: &[u8]) -> Result<Delivery, InfraError> {
            Ok(Delivery::Delivered)
        }
    }

    const BODY: &str = r#"{"endpoint":"https://fcm.googleapis.com/fcm/send/abc","keys":{"p256dh":"BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4","auth":"BTBZMqHH6r4Tts7J_aSIgg"}}"#;

    fn req(method: &str, uri: &str, user: Option<&str>, body: &str) -> Request<Body> {
        let mut r = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(u) = user {
            r = r.header("x-user-id", u);
        }
        r.body(Body::from(body.to_string())).unwrap()
    }

    #[tokio::test]
    async fn members_subscribe_unsubscribe_and_test() {
        let db = testing::sqlite().await;
        let users = SeaOrmUserRepository::new(db.clone());
        let member = user_application::UserService::new(users.clone(), crate::crypto::Argon2Hasher)
            .sign_up(
                "push@example.com",
                "long-enough-passphrase",
                "push",
                user_application::SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        let subs = SeaOrmPushSubscriptions::new(db);
        let app = router(PushState {
            push: Arc::new(PushService::new(subs.clone(), Never, users)),
            pending: Arc::new(Semaphore::new(MAX_PENDING_TESTS)),
        });
        let path = "/api/v1/users/me/push-subscriptions";
        let status = |r: Request<Body>| {
            let app = app.clone();
            async move { app.oneshot(r).await.unwrap().status() }
        };

        assert_eq!(
            status(req("POST", path, None, BODY)).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(req("POST", path, Some("nobody"), BODY)).await,
            StatusCode::NOT_FOUND
        );
        let bad = BODY.replace("fcm.googleapis.com", "127.0.0.1");
        assert_eq!(
            status(req("POST", path, Some(&member.id), &bad)).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(req("POST", path, Some(&member.id), BODY)).await,
            StatusCode::CREATED
        );
        assert_eq!(subs.active_for(&member.id, 10).await.unwrap().len(), 1);
        assert_eq!(
            status(req("POST", &format!("{path}/test"), Some(&member.id), "")).await,
            StatusCode::ACCEPTED
        );
        let delete = format!("{path}?endpoint=https%3A%2F%2Ffcm.googleapis.com%2Ffcm%2Fsend%2Fabc");
        assert_eq!(
            status(req("DELETE", &delete, Some(&member.id), "")).await,
            StatusCode::NO_CONTENT
        );
        assert!(subs.active_for(&member.id, 10).await.unwrap().is_empty());
        assert_eq!(
            status(req("DELETE", &delete, Some(&member.id), "")).await,
            StatusCode::NO_CONTENT
        );
    }
}
