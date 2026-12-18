//! Linking an email and password sign-in (the `local` identity) to a
//! signed-in member who has none, beside Google and GitHub.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | POST | /api/v1/auth/identities/local/code | member |
//! | POST | /api/v1/auth/identities/local | member; a code in `X-MFA-Code` when TOTP is on |
//!
//! A code mailed to the account address proves the mailbox before the
//! password is stored (OWASP Authentication Cheat Sheet: re-authentication
//! for sensitive features). The member stays signed in.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use serde::Deserialize;

use crate::http::{Session, held_after_reset};
use crate::mfa_http::step_up;
use crate::port::{LocalLinkError, LocalSignIn, Members, SignInMethodHold, SignInThrottle};

pub(crate) struct LocalState<M, T, S, L> {
    session: Session<M, T, S>,
    local: Arc<L>,
}

impl<M, T, S, L> Clone for LocalState<M, T, S, L> {
    fn clone(&self) -> Self {
        Self {
            session: self.session.clone(),
            local: self.local.clone(),
        }
    }
}

pub(crate) fn router<M, T, S, L>(session: Session<M, T, S>, local: L) -> Router
where
    M: Members,
    T: Send + Sync + 'static,
    S: SignInThrottle + SignInMethodHold,
    L: LocalSignIn,
{
    Router::new()
        .route(
            "/api/v1/auth/identities/local/code",
            post(send_code::<M, T, S, L>),
        )
        .route("/api/v1/auth/identities/local", post(link::<M, T, S, L>))
        .with_state(LocalState {
            session,
            local: Arc::new(local),
        })
}

fn local_error(e: LocalLinkError) -> Response {
    match e {
        LocalLinkError::Invalid(m) => Problem::bad_request(m),
        e @ (LocalLinkError::WrongCode | LocalLinkError::NoEmail) => {
            Problem::bad_request(e.to_string())
        }
        e @ LocalLinkError::AlreadyLinked => Problem::conflict(e.to_string()),
        e @ LocalLinkError::Cooldown => {
            Problem::new(StatusCode::TOO_MANY_REQUESTS, Some(e.to_string()))
        }
        LocalLinkError::NotFound => Problem::unauthorized(),
        LocalLinkError::Unavailable(cause) => {
            tracing::error!(error = %cause, "a store does not answer");
            Problem::new(StatusCode::SERVICE_UNAVAILABLE, None)
        }
    }
    .into_response()
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/identities/local/code",
    operation_id = "send_local_link_code",
    tag = "auth",
    security(("bearer" = [])),
    description = "Mails a code to the account address, to link an email and password sign-in.",
    responses(
        (status = 202, description = "Accepted; the mail was sent"),
        (status = 400, description = "the account has no email", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "an email and password sign-in is already linked", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "a code was sent a moment ago, or its attempts are used up", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the code or the mail could not be handled; nothing was sent", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn send_code<M, T, S, L: LocalSignIn>(
    State(state): State<LocalState<M, T, S, L>>,
    AuthUser(member_id): AuthUser,
) -> Result<StatusCode, Response> {
    state
        .local
        .send_code(&member_id)
        .await
        .map_err(local_error)?;
    tracing::info!(user_id = %member_id, "local link code sent");
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct LocalLinkRequest {
    /// From the mail of `POST /api/v1/auth/identities/local/code`.
    code: String,
    /// 15 to 128 characters.
    password: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/identities/local",
    operation_id = "link_local",
    tag = "auth",
    security(("bearer" = [])),
    description = "Links an email and password sign-in with the mailed code. A member with TOTP on sends a fresh code in X-MFA-Code. Sessions are kept.",
    request_body = LocalLinkRequest,
    params(
        ("X-MFA-Code" = Option<String>, Header, description = "Six digits from the authenticator app or a recovery code; required when TOTP is on"),
    ),
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "a password outside the length policy, or a wrong or expired code", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "TOTP is on and the one-time code is missing, wrong or used", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "an email and password sign-in is already linked", body = Problem, content_type = "application/problem+json"),
        (status = 423, description = "the password was just reset; see Retry-After", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "too many wrong one-time codes; see Retry-After", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "a store does not answer; nothing was linked", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn link<M: Members, T, S: SignInThrottle + SignInMethodHold, L: LocalSignIn>(
    State(state): State<LocalState<M, T, S, L>>,
    AuthUser(member_id): AuthUser,
    headers: HeaderMap,
    Json(req): Json<LocalLinkRequest>,
) -> Result<StatusCode, Response> {
    let local = state.local.as_ref();
    // The policy first: a password outside it must not use up a code attempt.
    local.validate(&req.password).map_err(local_error)?;
    // The mail code before the step-up, so a typo does not spend a recovery code.
    local
        .check_code(&member_id, &req.code)
        .await
        .map_err(local_error)?;
    step_up(&state.session, &member_id, &headers).await?;
    let hash = local.hash(&req.password).await.map_err(local_error)?;
    // Right before the write, as with a provider link.
    if let Some(held) = held_after_reset(state.session.store.as_ref(), &member_id)
        .await
        .map_err(IntoResponse::into_response)?
    {
        return Err(held);
    }
    local
        .link(&member_id, &req.code, hash)
        .await
        .map_err(local_error)?;
    tracing::info!(user_id = %member_id, "local sign-in linked");
    Ok(StatusCode::NO_CONTENT)
}
