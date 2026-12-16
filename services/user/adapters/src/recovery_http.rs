//! Account recovery REST API, used while signed out.
//!
//! | Method | Path | Answer |
//! | --- | --- | --- |
//! | POST | /api/v1/users/recovery/request | 202, whatever the email |
//! | POST | /api/v1/users/recovery/confirm | 204, or the same 400 for every failure |

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use blueprint_core::error::Problem;
use serde::Deserialize;
use tokio::sync::Semaphore;
use user_application::{AppError, Mailer, RecoveryCodes, RecoveryService, UserRepository};
use user_domain::Email;

use crate::http::{MemberSessions, one_change_at_a_time, problem};

/// Background sends at once for each group of mails; more are refused or dropped.
pub const MAX_PENDING_SENDS: usize = 16;

pub struct RecoveryState<R, C, M> {
    pub recovery: Arc<RecoveryService<R, C, M>>,
    pub sessions: Arc<dyn MemberSessions>,
    pub pending: Arc<Semaphore>,
}

impl<R, C, M> Clone for RecoveryState<R, C, M> {
    fn clone(&self) -> Self {
        Self {
            recovery: self.recovery.clone(),
            sessions: self.sessions.clone(),
            pending: self.pending.clone(),
        }
    }
}

pub fn router<R, C, M>(state: RecoveryState<R, C, M>) -> Router
where
    R: UserRepository,
    C: RecoveryCodes,
    M: Mailer,
{
    Router::new()
        .route("/api/v1/users/recovery/request", post(request::<R, C, M>))
        .route("/api/v1/users/recovery/confirm", post(confirm::<R, C, M>))
        .with_state(state)
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct RecoveryRequest {
    pub email: String,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct RecoveryConfirm {
    pub email: String,
    pub code: String,
}

fn invalid() -> Problem {
    problem(AppError::InvalidRecovery)
}

/// Answers before any lookup and works in the background, so neither the
/// answer nor its timing tells whether the account exists.
#[utoipa::path(
    post,
    path = "/api/v1/users/recovery/request",
    operation_id = "request_recovery",
    tag = "users",
    description = "Mails a recovery code to a withdrawn member within the retention period. The answer is the same whether or not the account exists.",
    request_body = RecoveryRequest,
    responses(
        (status = 202, description = "Accepted"),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn request<R: UserRepository, C: RecoveryCodes, M: Mailer>(
    State(state): State<RecoveryState<R, C, M>>,
    Json(req): Json<RecoveryRequest>,
) -> Result<StatusCode, Problem> {
    let email = Email::parse(&req.email).map_err(|_| invalid())?;
    let Ok(permit) = state.pending.clone().try_acquire_owned() else {
        tracing::warn!("too many recovery requests in flight; one dropped");
        return Ok(StatusCode::ACCEPTED);
    };
    // COMPROMISE: a send still running at shutdown is dropped; the member asks again.
    tokio::spawn(async move {
        if let Err(e) = state.recovery.request(&email).await {
            tracing::error!(error = %e, "recovery code not sent");
        }
        drop(permit);
    });
    Ok(StatusCode::ACCEPTED)
}

#[utoipa::path(
    post,
    path = "/api/v1/users/recovery/confirm",
    operation_id = "confirm_recovery",
    tag = "users",
    request_body = RecoveryConfirm,
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "wrong or expired code", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "another change to this account is in progress", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "sessions could not be ended or the account could not be locked", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn confirm<R: UserRepository, C: RecoveryCodes, M: Mailer>(
    State(state): State<RecoveryState<R, C, M>>,
    Json(req): Json<RecoveryConfirm>,
) -> Result<StatusCode, Problem> {
    let email = Email::parse(&req.email).map_err(|_| invalid())?;
    let member_id = state
        .recovery
        .verify(&email, &req.code)
        .await
        .map_err(problem)?;
    one_change_at_a_time(&state.sessions, &member_id, async {
        // Sessions from before the withdrawal must not come back with the account.
        if let Err(e) = state.sessions.end_all(&member_id).await {
            tracing::error!(%member_id, error = %e, "recovery refused; sessions not ended");
            return Err(Problem::new(
                StatusCode::SERVICE_UNAVAILABLE,
                Some("sessions could not be ended, try again".into()),
            ));
        }
        state.recovery.finish(&member_id).await.map_err(problem)?;
        // Only after the restore: a failed one must leave the member revoked.
        if let Err(e) = state.sessions.reinstate_access(&member_id).await {
            tracing::warn!(%member_id, error = %e, "account recovered; writes refused until the revocation expires");
        }
        Ok(())
    })
    .await?;
    if let Err(e) = state.recovery.spend(&email).await {
        tracing::warn!(%member_id, error = %e, "account recovered; code not dropped");
    }
    tracing::info!(%member_id, "member recovered the account by mail code");
    Ok(StatusCode::NO_CONTENT)
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(request, confirm))]
pub struct ApiDoc;
