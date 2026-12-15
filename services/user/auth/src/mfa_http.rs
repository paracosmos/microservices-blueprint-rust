//! Routes of the second factor, present only when `auth.mfa.enabled`.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | POST | /api/v1/auth/mfa/verify | public, needs the `mfaToken` of a sign-in |
//! | POST | /api/v1/auth/mfa/totp/setup | member |
//! | POST | /api/v1/auth/mfa/totp/activate | member |
//! | DELETE | /api/v1/auth/mfa/totp | member, with a code in `X-MFA-Code` |
//!
//! A member with TOTP on gets 403 with an `mfaToken` from every sign-in
//! (password or provider) instead of tokens, and trades it for tokens with a
//! code here. Sensitive changes (unlinking a provider, turning TOTP off) ask
//! for a fresh code in the `X-MFA-Code` header: a header and not a body,
//! because DELETE content has no defined meaning (RFC 9110 section 9.3.5).

use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use serde::{Deserialize, Serialize};

use crate::http::{Session, link_pending, member_error, too_many};
use crate::mfa::{Totp, base32, matching_step, new_secret};
use crate::port::{
    Members, MfaStore, PendingLinks, RefreshTokens, SignInThrottle, ThrottleKey, TokenIssuer,
};

/// The request header that carries a step-up code.
pub const CODE_HEADER: &str = "x-mfa-code";

const TOO_MANY: &str = "too many wrong one-time codes, try again later";

pub(crate) fn router<M, T, S>(session: Session<M, T, S>) -> Router
where
    M: Members,
    T: TokenIssuer,
    S: RefreshTokens + SignInThrottle + PendingLinks + MfaStore,
{
    if !session.mfa.enabled() {
        return Router::new();
    }
    Router::new()
        .route("/api/v1/auth/mfa/verify", post(verify::<M, T, S>))
        .route("/api/v1/auth/mfa/totp/setup", post(setup::<M, T, S>))
        .route("/api/v1/auth/mfa/totp/activate", post(activate::<M, T, S>))
        .route("/api/v1/auth/mfa/totp", delete(disable::<M, T, S>))
        .with_state(session)
}

/// The 403 body of a sign-in whose member must send a one-time code.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MfaRequired {
    #[serde(rename = "type")]
    kind: &'static str,
    title: &'static str,
    status: u16,
    detail: &'static str,
    /// Send it with the code to `POST /api/v1/auth/mfa/verify`.
    mfa_token: String,
    /// Seconds the token stays valid.
    expires_in: u64,
}

/// 403 with the token that finishes the sign-in: an RFC 9457 problem with
/// `mfaToken` and `expiresIn` as extension members.
pub(crate) fn mfa_required(token: String, expires_in: u64) -> Response {
    let body = MfaRequired {
        kind: "about:blank",
        title: "Forbidden",
        status: 403,
        detail: "a one-time code from the authenticator app is required",
        mfa_token: token,
        expires_in,
    };
    (
        StatusCode::FORBIDDEN,
        [
            (header::CONTENT_TYPE, "application/problem+json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Json(body),
    )
        .into_response()
}

enum Checked {
    Right,
    Wrong,
    Locked(u64),
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Checks `code` against the member's sealed secret: counts the attempt
/// first, then spends the matching step so the code works once.
async fn check<M, T, S: SignInThrottle + MfaStore>(
    session: &Session<M, T, S>,
    totp: &Totp,
    member_id: &str,
    sealed: &str,
    code: &str,
) -> Result<Checked, Problem> {
    let store = session.store.as_ref();
    let key = ThrottleKey::Mfa(member_id);
    if let Some(wait) = store.attempt(key).await.map_err(Problem::internal)? {
        tracing::info!(user_id = %member_id, "one-time code refused: too many attempts");
        return Ok(Checked::Locked(wait));
    }
    let Some(secret) = totp.open(member_id, sealed) else {
        return Err(Problem::internal(
            "a stored TOTP secret does not open with APP__AUTH__MFA__ENCRYPTION_KEY",
        ));
    };
    let Some(step) = matching_step(&secret, code, unix_now()) else {
        return Ok(Checked::Wrong);
    };
    if !store
        .spend_step(member_id, step)
        .await
        .map_err(Problem::internal)?
    {
        tracing::info!(user_id = %member_id, "one-time code used again");
        return Ok(Checked::Wrong);
    }
    if let Err(e) = store.reset(key).await {
        tracing::warn!(error = %e, "one-time code counter not reset");
    }
    Ok(Checked::Right)
}

fn wrong(status: StatusCode) -> Response {
    Problem::new(
        status,
        Some("the one-time code is wrong or was already used".into()),
    )
    .into_response()
}

fn code_needed() -> Response {
    Problem::new(
        StatusCode::FORBIDDEN,
        Some("this change needs a one-time code in X-MFA-Code".into()),
    )
    .into_response()
}

/// Asks a member with TOTP on for a fresh code before a sensitive change
/// (OWASP Multifactor Authentication Cheat Sheet: re-authentication). Members
/// without TOTP, and every member while MFA is off, pass.
pub(crate) async fn step_up<M: Members, T, S: SignInThrottle + MfaStore>(
    session: &Session<M, T, S>,
    member_id: &str,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let Some(totp) = session.mfa.totp() else {
        return Ok(());
    };
    let account = session
        .members
        .mfa_account(member_id)
        .await
        .map_err(|e| member_error(e).into_response())?
        .ok_or_else(|| Problem::unauthorized().into_response())?;
    let Some(sealed) = account.totp_secret else {
        return Ok(());
    };
    let Some(code) = headers.get(CODE_HEADER).and_then(|v| v.to_str().ok()) else {
        return Err(code_needed());
    };
    match check(session, totp, member_id, &sealed, code)
        .await
        .map_err(IntoResponse::into_response)?
    {
        Checked::Right => Ok(()),
        Checked::Wrong => Err(wrong(StatusCode::FORBIDDEN)),
        Checked::Locked(wait) => Err(too_many(wait, TOO_MANY)),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct VerifyRequest {
    /// From the 403 of the sign-in.
    mfa_token: String,
    /// Six digits from the authenticator app.
    code: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/mfa/verify",
    operation_id = "verify_mfa",
    tag = "auth",
    description = "Finishes a sign-in that answered 403 with an mfaToken. Present only when MFA is enabled.",
    request_body = VerifyRequest,
    responses(
        (status = 200, description = "OK", body = crate::http::TokenResponse),
        (status = 401, description = "unknown or expired mfaToken, or a wrong or used code", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "too many wrong codes; see Retry-After", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn verify<M, T, S>(
    State(session): State<Session<M, T, S>>,
    Json(req): Json<VerifyRequest>,
) -> Result<Response, Response>
where
    M: Members,
    T: TokenIssuer,
    S: RefreshTokens + SignInThrottle + PendingLinks + MfaStore,
{
    let unauthorized = || Problem::unauthorized().into_response();
    let internal = |e: crate::port::StoreError| Problem::internal(e).into_response();
    let totp = session.mfa.totp().ok_or_else(unauthorized)?;
    let challenge = session
        .store
        .challenge(&req.mfa_token)
        .await
        .map_err(internal)?
        .ok_or_else(unauthorized)?;
    let member_id = challenge.member_id.as_str();
    let sealed = session
        .members
        .mfa_account(member_id)
        .await
        .map_err(|e| member_error(e).into_response())?
        .and_then(|a| a.totp_secret)
        .ok_or_else(unauthorized)?;
    match check(&session, totp, member_id, &sealed, &req.code)
        .await
        .map_err(IntoResponse::into_response)?
    {
        Checked::Right => {}
        Checked::Wrong => return Err(wrong(StatusCode::UNAUTHORIZED)),
        Checked::Locked(wait) => return Err(too_many(wait, TOO_MANY)),
    }
    if !session
        .store
        .end_challenge(&req.mfa_token)
        .await
        .map_err(internal)?
    {
        return Err(unauthorized());
    }
    let member = session
        .members
        .active(member_id)
        .await
        .map_err(|e| member_error(e).into_response())?
        .ok_or_else(unauthorized)?;
    let linked = match &challenge.link_token {
        Some(token) => link_pending(&session, &member, token)
            .await
            .map_err(IntoResponse::into_response)?,
        None => None,
    };
    session
        .start_linked(&member, linked)
        .await
        .map_err(IntoResponse::into_response)
}

/// A new secret, shown once.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct SetupResponse {
    /// Base32, for typing into the app by hand.
    secret: String,
    /// `otpauth://totp/...`: show it as a QR code.
    otpauth_uri: String,
    /// Seconds left to confirm it with a code.
    expires_in: u64,
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/mfa/totp/setup",
    operation_id = "setup_totp",
    tag = "auth",
    security(("bearer" = [])),
    description = "Starts turning TOTP on: a new secret that waits for its first code. Present only when MFA is enabled.",
    responses(
        (status = 200, description = "OK", body = SetupResponse),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "TOTP is already on", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn setup<M: Members, T, S: MfaStore>(
    State(session): State<Session<M, T, S>>,
    AuthUser(member_id): AuthUser,
) -> Result<Response, Problem> {
    let totp = session.mfa.totp().ok_or_else(Problem::not_found)?;
    let account = session
        .members
        .mfa_account(&member_id)
        .await
        .map_err(member_error)?
        .ok_or_else(Problem::unauthorized)?;
    if account.totp_secret.is_some() {
        return Err(Problem::conflict("two-step verification is already on"));
    }
    let secret = new_secret().map_err(Problem::internal)?;
    let sealed = totp.seal(&member_id, &secret).map_err(Problem::internal)?;
    session
        .store
        .save_enrollment(&member_id, &sealed, totp.enroll_secs)
        .await
        .map_err(Problem::internal)?;
    let account_name = account.email.unwrap_or_else(|| member_id.clone());
    let mut res = Json(SetupResponse {
        secret: base32(&secret),
        otpauth_uri: totp.uri(&account_name, &secret),
        expires_in: totp.enroll_secs,
    })
    .into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct CodeRequest {
    /// Six digits from the authenticator app.
    code: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/mfa/totp/activate",
    operation_id = "activate_totp",
    tag = "auth",
    security(("bearer" = [])),
    description = "Turns TOTP on once the first code from the new secret is right. Present only when MFA is enabled.",
    request_body = CodeRequest,
    responses(
        (status = 204, description = "TOTP is on"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "wrong or used code", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "no setup waits for a code (expired or never started)", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "too many wrong codes; see Retry-After", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn activate<M: Members, T, S: SignInThrottle + MfaStore>(
    State(session): State<Session<M, T, S>>,
    AuthUser(member_id): AuthUser,
    Json(req): Json<CodeRequest>,
) -> Result<Response, Response> {
    let totp = session
        .mfa
        .totp()
        .ok_or_else(|| Problem::not_found().into_response())?;
    let sealed = session
        .store
        .enrollment(&member_id)
        .await
        .map_err(|e| Problem::internal(e).into_response())?
        .ok_or_else(|| {
            Problem::conflict("no setup waits for a code; start the setup again").into_response()
        })?;
    match check(&session, totp, &member_id, &sealed, &req.code)
        .await
        .map_err(IntoResponse::into_response)?
    {
        Checked::Right => {}
        Checked::Wrong => return Err(wrong(StatusCode::FORBIDDEN)),
        Checked::Locked(wait) => return Err(too_many(wait, TOO_MANY)),
    }
    if !session
        .members
        .set_totp_secret(&member_id, Some(sealed))
        .await
        .map_err(|e| member_error(e).into_response())?
    {
        return Err(Problem::unauthorized().into_response());
    }
    if let Err(e) = session.store.end_enrollment(&member_id).await {
        tracing::warn!(error = %e, "TOTP setup left in Redis until it expires");
    }
    tracing::info!(user_id = %member_id, "TOTP turned on");
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[utoipa::path(
    delete,
    path = "/api/v1/auth/mfa/totp",
    operation_id = "disable_totp",
    tag = "auth",
    security(("bearer" = [])),
    description = "Turns TOTP off and deletes the secret, after a fresh code in X-MFA-Code. Present only when MFA is enabled.",
    params(("X-MFA-Code" = String, Header, description = "Six digits from the authenticator app")),
    responses(
        (status = 204, description = "TOTP is off"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "missing, wrong or used code", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "TOTP is already off", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "too many wrong codes; see Retry-After", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn disable<M: Members, T, S: SignInThrottle + MfaStore>(
    State(session): State<Session<M, T, S>>,
    AuthUser(member_id): AuthUser,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let on = session
        .members
        .mfa_account(&member_id)
        .await
        .map_err(|e| member_error(e).into_response())?
        .ok_or_else(|| Problem::unauthorized().into_response())?
        .totp_secret
        .is_some();
    if !on {
        return Err(Problem::conflict("two-step verification is already off").into_response());
    }
    step_up(&session, &member_id, &headers).await?;
    if !session
        .members
        .set_totp_secret(&member_id, None)
        .await
        .map_err(|e| member_error(e).into_response())?
    {
        return Err(Problem::unauthorized().into_response());
    }
    tracing::info!(user_id = %member_id, "TOTP turned off");
    Ok(StatusCode::NO_CONTENT.into_response())
}
