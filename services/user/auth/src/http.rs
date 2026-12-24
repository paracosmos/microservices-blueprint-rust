//! Sign-in, token refresh and sign-out, and the public key set.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | POST | /api/v1/auth/signin | public |
//! | POST | /api/v1/auth/refresh | public, needs a refresh token |
//! | POST | /api/v1/auth/signout | public, needs a refresh token |
//! | GET | /.well-known/jwks.json | public (read by the edge proxy) |
//! | POST | /api/v1/auth/oauth/{google,github} | public, only when enabled ([`crate::oauth`]) |
//! | POST | /api/v1/auth/password | member with a password; a code when TOTP is on |
//! | POST | /api/v1/auth/oauth/{google,github}/link | member, only when enabled |
//! | GET | /api/v1/auth/identities | member |
//! | POST | /api/v1/auth/identities/local{,/code} | member ([`crate::local_http`]) |
//! | DELETE | /api/v1/auth/identities/{provider} | member; a code when TOTP is on ([`crate::mfa_http`]) |
//! | POST, DELETE | /api/v1/auth/mfa/** | only when MFA is enabled ([`crate::mfa_http`]) |
//!
//! Token responses carry `Cache-Control: no-store` (RFC 6749 section 5.1).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use jsonwebtoken::jwk::JwkSet;
use serde::{Deserialize, Serialize};

use crate::local_http;
use crate::mfa::Mfa;
use crate::mfa_http::{self, mfa_required, step_up};
use crate::oauth::{self, OAuthClients};
use crate::port::{
    ExternalIdentity, IssuedToken, LinkError, LocalSignIn, Member, Members, MfaChallenge, MfaStore,
    PasswordChangeError, PendingLinks, RefreshError, RefreshTokens, SignInMethodHold,
    SignInThrottle, ThrottleKey, TokenIssuer, VerifyError,
};

/// What every route that hands out tokens needs.
pub(crate) struct Session<M, T, S> {
    pub(crate) members: Arc<M>,
    issuer: Arc<T>,
    pub(crate) store: Arc<S>,
    pub(crate) mfa: Mfa,
}

impl<M, T, S> Clone for Session<M, T, S> {
    fn clone(&self) -> Self {
        Self {
            members: self.members.clone(),
            issuer: self.issuer.clone(),
            store: self.store.clone(),
            mfa: self.mfa.clone(),
        }
    }
}

impl<M, T, S> Session<M, T, S> {
    pub(crate) fn new(members: M, issuer: T, store: S, mfa: Mfa) -> Self {
        Self {
            members: Arc::new(members),
            issuer: Arc::new(issuer),
            store: Arc::new(store),
            mfa,
        }
    }
}

impl<M: Members, T: TokenIssuer, S: RefreshTokens + PendingLinks + MfaStore> Session<M, T, S> {
    /// Ends a passed first factor (password or provider): tokens, or 403
    /// with an `mfaToken` when the member has TOTP on. A `link_token` is
    /// applied only once every factor has passed.
    pub(crate) async fn first_factor(
        &self,
        member: &Member,
        link_token: Option<String>,
    ) -> Result<Response, Problem> {
        if let Some(totp) = self.mfa.totp() {
            let on = self
                .members
                .mfa_account(&member.id)
                .await
                .map_err(member_error)?
                .is_some_and(|a| a.totp.is_some());
            if on {
                let challenge = MfaChallenge {
                    member_id: member.id.clone(),
                    link_token,
                };
                let token = self
                    .store
                    .save_challenge(&challenge, totp.challenge_secs)
                    .await
                    .map_err(Problem::internal)?;
                tracing::info!(user_id = %member.id, "first factor passed, one-time code required");
                return Ok(mfa_required(token, totp.challenge_secs));
            }
        }
        let linked = match &link_token {
            Some(token) => link_pending(self, member, token).await?,
            None => None,
        };
        self.start_linked(member, linked).await
    }
}

impl<M: Members, T: TokenIssuer, S: RefreshTokens> Session<M, T, S> {
    /// Tokens for a fresh sign-in: a new refresh token family, naming the
    /// provider this sign-in has just linked.
    pub(crate) async fn start_linked(
        &self,
        member: &Member,
        linked: Option<String>,
    ) -> Result<Response, Problem> {
        let refresh = self
            .store
            .issue(&member.id)
            .await
            .map_err(Problem::internal)?;
        tracing::info!(user_id = %member.id, "signed in");
        self.respond(member, refresh, linked).await
    }

    /// The role the access token carries. While MFA is enabled, an admin
    /// without TOTP gets none: admin rights need a second factor.
    async fn granted(&self, member: &Member) -> Result<Member, Problem> {
        if member.role.as_deref() != Some(ADMIN) || self.mfa.totp().is_none() {
            return Ok(member.clone());
        }
        let on = self
            .members
            .mfa_account(&member.id)
            .await
            .map_err(member_error)?
            .is_some_and(|a| a.totp.is_some());
        if on {
            return Ok(member.clone());
        }
        tracing::info!(user_id = %member.id, "admin role left out of the token: TOTP is off");
        Ok(Member {
            id: member.id.clone(),
            role: None,
        })
    }

    async fn respond(
        &self,
        member: &Member,
        refresh: IssuedToken,
        linked: Option<String>,
    ) -> Result<Response, Problem> {
        let member = self.granted(member).await?;
        let access = self.issuer.issue(&member).map_err(Problem::internal)?;
        let mut res = Json(TokenResponse {
            access_token: access.token,
            token_type: "Bearer",
            expires_in: access.expires_in,
            refresh_token: refresh.token,
            refresh_expires_in: refresh.expires_in,
            linked_provider: linked,
        })
        .into_response();
        let headers = res.headers_mut();
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        Ok(res)
    }
}

pub(crate) fn member_error(e: VerifyError) -> Problem {
    match e {
        VerifyError::InvalidCredentials => Problem::unauthorized(),
        VerifyError::EmailTaken => {
            Problem::conflict("an account with this email already exists; sign in to it instead")
        }
        e @ VerifyError::Suspended => Problem::new(StatusCode::FORBIDDEN, Some(e.to_string())),
        VerifyError::Unavailable(cause) => Problem::internal(cause),
    }
}

pub(crate) fn link_error(e: LinkError) -> Problem {
    match e {
        LinkError::IdentityTaken | LinkError::ProviderInUse | LinkError::LastMethod => {
            Problem::conflict(e.to_string())
        }
        LinkError::NotLinked => Problem::not_found(),
        LinkError::NotFound => Problem::unauthorized(),
        LinkError::Unavailable(cause) => Problem::internal(cause),
    }
}

/// The provider name the port uses ("GOOGLE"), from a path or a stored link.
fn provider_name(raw: &str) -> Option<&'static str> {
    match raw.to_ascii_lowercase().as_str() {
        "google" => Some("GOOGLE"),
        "github" => Some("GITHUB"),
        _ => None,
    }
}

/// Routes of the auth module. `jwks` is the public half of `issuer`'s keys.
/// OAuth routes are added only for the providers enabled in `oauth`.
/// MFA routes are added only when `mfa` is enabled.
/// `local` links an email and password sign-in ([`crate::local_http`]).
pub fn router<M, T, S, L>(
    members: M,
    issuer: T,
    store: S,
    jwks: JwkSet,
    oauth: OAuthClients,
    mfa: Mfa,
    local: L,
) -> Router
where
    M: Members,
    T: TokenIssuer,
    S: RefreshTokens + SignInThrottle + SignInMethodHold + PendingLinks + MfaStore,
    L: LocalSignIn,
{
    let jwks = Arc::new(jwks);
    let session = Session::new(members, issuer, store, mfa);
    Router::new()
        .route("/api/v1/auth/signin", post(sign_in::<M, T, S>))
        .route("/api/v1/auth/refresh", post(refresh::<M, T, S>))
        .route("/api/v1/auth/signout", post(sign_out::<M, T, S>))
        .route("/api/v1/auth/password", post(change_password::<M, T, S>))
        .route("/api/v1/auth/identities", get(identities::<M, T, S>))
        .route(
            "/api/v1/auth/identities/{provider}",
            delete(unlink::<M, T, S>),
        )
        .with_state(session.clone())
        .merge(mfa_http::router(session.clone()))
        .merge(local_http::router(session.clone(), local))
        .merge(oauth::router(session, oauth))
        .route(
            "/.well-known/jwks.json",
            get(move || {
                let jwks = jwks.clone();
                async move {
                    // Short cache: a rotated key reaches the proxy within minutes.
                    (
                        [(header::CACHE_CONTROL, "public, max-age=300")],
                        Json(jwks.as_ref().clone()),
                    )
                        .into_response()
                }
            }),
        )
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct SignInRequest {
    email: String,
    password: String,
    /// The `linkToken` of a provider sign-in answered with 409: the
    /// provider is linked to this account once the password is right.
    #[serde(default)]
    link_token: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct RefreshRequest {
    refresh_token: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TokenResponse {
    access_token: String,
    token_type: &'static str,
    expires_in: u64,
    refresh_token: String,
    refresh_expires_in: u64,
    /// The provider this sign-in linked ("google", "github"), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    linked_provider: Option<String>,
}

/// The role whose rights need TOTP while MFA is enabled.
const ADMIN: &str = "admin";

const TOO_MANY_SIGN_INS: &str = "too many failed sign-ins, try again later";

/// 423 with `Retry-After` while a password reset keeps the member from adding
/// a way to sign in: an access token from before the reset still works.
pub(crate) async fn held_after_reset<S: SignInMethodHold>(
    store: &S,
    member_id: &str,
) -> Result<Option<Response>, Problem> {
    let Some(wait) = store.held(member_id).await.map_err(Problem::internal)? else {
        return Ok(None);
    };
    tracing::info!(user_id = %member_id, "new sign-in method refused: the password was just reset");
    let mut res = Problem::new(
        StatusCode::LOCKED,
        Some("sign-in methods cannot be added right after a password reset".into()),
    )
    .into_response();
    res.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(wait));
    Ok(Some(res))
}

pub(crate) fn too_many(retry_after: u64, detail: &str) -> Response {
    let mut res =
        Problem::new(StatusCode::TOO_MANY_REQUESTS, Some(detail.to_string())).into_response();
    res.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(retry_after));
    res
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/signin",
    operation_id = "sign_in",
    tag = "auth",
    request_body = SignInRequest,
    responses(
        (status = 200, description = "OK; linkedProvider names the provider a valid linkToken linked", body = TokenResponse),
        (status = 401, description = "unknown email or wrong password", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "TOTP is on: send a code with the mfaToken to /api/v1/auth/mfa/verify", body = crate::mfa_http::MfaRequired, content_type = "application/problem+json"),
        (status = 429, description = "too many failed sign-ins; see Retry-After", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn sign_in<
    M: Members,
    T: TokenIssuer,
    S: RefreshTokens + SignInThrottle + PendingLinks + MfaStore,
>(
    State(session): State<Session<M, T, S>>,
    Json(req): Json<SignInRequest>,
) -> Result<Response, Problem> {
    let throttle = session.store.as_ref();
    if let Some(wait) = throttle
        .attempt(ThrottleKey::SignIn(&req.email))
        .await
        .map_err(Problem::internal)?
    {
        tracing::info!("sign-in refused: too many attempts for this email");
        return Ok(too_many(wait, TOO_MANY_SIGN_INS));
    }
    match session.members.verify(&req.email, &req.password).await {
        Ok(member) => {
            throttle
                .reset(ThrottleKey::SignIn(&req.email))
                .await
                .map_err(Problem::internal)?;
            session.first_factor(&member, req.link_token).await
        }
        Err(VerifyError::InvalidCredentials) => Err(Problem::unauthorized()),
        Err(e) => Err(member_error(e)),
    }
}

/// Links the identity a provider sign-in left waiting for this member.
/// A token of another member, an expired one or a lost race links nothing;
/// the sign-in itself still succeeds.
pub(crate) async fn link_pending<M: Members, T, S: PendingLinks>(
    session: &Session<M, T, S>,
    member: &Member,
    token: &str,
) -> Result<Option<String>, Problem> {
    let Some(link) = session.store.take(token).await.map_err(Problem::internal)? else {
        tracing::info!(user_id = %member.id, "link token unknown or expired");
        return Ok(None);
    };
    let Some(provider) = provider_name(&link.provider) else {
        return Ok(None);
    };
    if link.member_id != member.id {
        tracing::warn!(user_id = %member.id, "link token of another member ignored");
        return Ok(None);
    }
    let identity = ExternalIdentity {
        provider,
        subject: link.subject,
        email: link.email,
        name: None,
        picture: link.picture,
    };
    match session.members.link_external(&member.id, identity).await {
        Ok(()) => {
            tracing::info!(user_id = %member.id, provider, "provider linked at sign-in");
            Ok(Some(provider.to_ascii_lowercase()))
        }
        Err(LinkError::Unavailable(cause)) => Err(Problem::internal(cause)),
        Err(e) => {
            tracing::info!(user_id = %member.id, provider, error = %e, "provider not linked at sign-in");
            Ok(None)
        }
    }
}

/// How the member signs in.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct SignInMethodsResponse {
    /// Whether the account has a password.
    password: bool,
    /// Whether the account email is verified.
    email_verified: bool,
    /// Linked providers: "github", "google".
    providers: Vec<String>,
    /// Whether the server offers TOTP (`auth.mfa.enabled`).
    totp_available: bool,
    /// Whether the member has TOTP on.
    totp_enabled: bool,
    /// Unused recovery codes; 0 while TOTP is off.
    recovery_codes_left: u32,
    /// The account holds the admin role, but its tokens leave the role out
    /// until TOTP is on.
    admin_totp_required: bool,
}

#[utoipa::path(
    get,
    path = "/api/v1/auth/identities",
    operation_id = "sign_in_methods",
    tag = "auth",
    security(("bearer" = [])),
    description = "The member's ways to sign in: email and password (`password`), linked providers, TOTP.",
    responses(
        (status = 200, description = "OK", body = SignInMethodsResponse),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn identities<M: Members, T, S>(
    State(session): State<Session<M, T, S>>,
    AuthUser(member_id): AuthUser,
) -> Result<Json<SignInMethodsResponse>, Problem> {
    let methods = session
        .members
        .sign_in_methods(&member_id)
        .await
        .map_err(member_error)?
        .ok_or_else(Problem::unauthorized)?;
    let account = if session.mfa.enabled() {
        session
            .members
            .mfa_account(&member_id)
            .await
            .map_err(member_error)?
            .filter(|a| a.totp.is_some())
    } else {
        None
    };
    let admin_totp_required = session.mfa.enabled()
        && account.is_none()
        && session
            .members
            .active(&member_id)
            .await
            .map_err(member_error)?
            .is_some_and(|m| m.role.as_deref() == Some(ADMIN));
    Ok(Json(SignInMethodsResponse {
        admin_totp_required,
        password: methods.password,
        email_verified: methods.email_verified,
        providers: methods.providers,
        totp_available: session.mfa.enabled(),
        totp_enabled: account.is_some(),
        recovery_codes_left: account.map_or(0, |a| a.recovery_codes_left),
    }))
}

#[utoipa::path(
    delete,
    path = "/api/v1/auth/identities/{provider}",
    operation_id = "unlink_provider",
    tag = "auth",
    security(("bearer" = [])),
    description = "Unlinks a provider. The last way to sign in cannot be removed. A member with TOTP on sends a fresh code in X-MFA-Code.",
    params(
        ("provider" = String, Path, description = "google or github"),
        ("X-MFA-Code" = Option<String>, Header, description = "Six digits from the authenticator app; required when TOTP is on"),
    ),
    responses(
        (status = 204, description = "No Content"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "TOTP is on and the code is missing, wrong or used", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "unknown provider, or not linked", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "the last sign-in method", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "too many wrong codes; see Retry-After", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn unlink<M: Members, T, S: SignInThrottle + MfaStore>(
    State(session): State<Session<M, T, S>>,
    AuthUser(member_id): AuthUser,
    Path(provider): Path<String>,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let provider = provider_name(&provider).ok_or_else(|| Problem::not_found().into_response())?;
    step_up(&session, &member_id, &headers).await?;
    session
        .members
        .unlink_external(&member_id, provider)
        .await
        .map_err(|e| link_error(e).into_response())?;
    tracing::info!(user_id = %member_id, provider, "provider unlinked");
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/refresh",
    operation_id = "refresh_tokens",
    tag = "auth",
    description = "Rotates the refresh token. Reusing a rotated token after the grace period ends the whole session.",
    request_body = RefreshRequest,
    responses(
        (status = 200, description = "OK", body = TokenResponse),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn refresh<M: Members, T: TokenIssuer, S: RefreshTokens>(
    State(session): State<Session<M, T, S>>,
    Json(req): Json<RefreshRequest>,
) -> Result<Response, Problem> {
    let rotated = session
        .store
        .rotate(&req.refresh_token)
        .await
        .map_err(|e| match e {
            RefreshError::Invalid => Problem::unauthorized(),
            RefreshError::Reused => {
                tracing::warn!("rotated refresh token used again, session revoked");
                Problem::unauthorized()
            }
            RefreshError::Unavailable(cause) => Problem::internal(cause),
        })?;
    // Read the member again: withdrawal and role changes apply here.
    let Some(member) = session
        .members
        .active(&rotated.member_id)
        .await
        .map_err(member_error)?
    else {
        session
            .store
            .revoke(&rotated.refresh.token)
            .await
            .map_err(Problem::internal)?;
        return Err(Problem::unauthorized());
    };
    session.respond(&member, rotated.refresh, None).await
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/signout",
    operation_id = "sign_out",
    tag = "auth",
    request_body = RefreshRequest,
    responses(
        (status = 204, description = "No Content"),
    ),
)]
async fn sign_out<M, T, S: RefreshTokens>(
    State(session): State<Session<M, T, S>>,
    Json(req): Json<RefreshRequest>,
) -> Result<StatusCode, Problem> {
    session
        .store
        .revoke(&req.refresh_token)
        .await
        .map_err(Problem::internal)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct PasswordChangeRequest {
    current_password: String,
    new_password: String,
}

/// Ends every refresh session of the member after the change (OWASP
/// Session Management); issued access tokens live until they expire.
#[utoipa::path(
    post,
    path = "/api/v1/auth/password",
    operation_id = "change_password",
    tag = "auth",
    security(("bearer" = [])),
    description = "Changes the password and ends every refresh session of the member. A member with TOTP on sends a fresh code in X-MFA-Code.",
    request_body = PasswordChangeRequest,
    params(
        ("X-MFA-Code" = Option<String>, Header, description = "Six digits from the authenticator app or a recovery code; required when TOTP is on"),
    ),
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "new password too short or too long", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "wrong current password (type urn:blueprint:problem:wrong-password), or TOTP is on and the one-time code is missing (urn:blueprint:problem:mfa-code-required), wrong or used (urn:blueprint:problem:mfa-code-wrong)", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "the account has no password", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "too many wrong passwords or one-time codes; see Retry-After", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "password changed; sessions could not be ended", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn change_password<M: Members, T, S: RefreshTokens + SignInThrottle>(
    State(session): State<Session<M, T, S>>,
    AuthUser(member_id): AuthUser,
    headers: HeaderMap,
    Json(req): Json<PasswordChangeRequest>,
) -> Result<Response, Response> {
    let throttle = session.store.as_ref();
    let key = ThrottleKey::PasswordChange(&member_id);
    if let Some(wait) = throttle
        .attempt(key)
        .await
        .map_err(|e| Problem::internal(e).into_response())?
    {
        return Ok(too_many(wait, TOO_MANY_SIGN_INS));
    }
    // The current password before the step-up, so a typo does not spend a recovery code.
    session
        .members
        .password_matches(&member_id, &req.current_password)
        .await
        .map_err(password_error)?;
    step_up(&session, &member_id, &headers).await?;
    session
        .members
        .change_password(&member_id, &req.current_password, &req.new_password)
        .await
        .map_err(password_error)?;
    // The password is stored: ending the sessions comes first, and a
    // failure here is reported so the member can sign out elsewhere.
    if let Err(e) = session.store.revoke_member(&member_id).await {
        tracing::error!(user_id = %member_id, error = %e, "password changed but sessions not ended");
        return Err(Problem::new(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("password changed; other sessions could not be ended, try again".into()),
        )
        .into_response());
    }
    if let Err(e) = throttle.reset(key).await {
        tracing::warn!(error = %e, "password change counter not reset");
    }
    tracing::info!(user_id = %member_id, "password changed, sessions ended");
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn password_error(e: PasswordChangeError) -> Response {
    match e {
        // 403, not 401: the access token is fine, so a client must not
        // take this as a reason to refresh or sign out.
        PasswordChangeError::WrongPassword => Problem {
            kind: WRONG_PASSWORD_TYPE,
            ..Problem::new(StatusCode::FORBIDDEN, Some(e.to_string()))
        },
        PasswordChangeError::NoPassword => Problem::conflict(e.to_string()),
        PasswordChangeError::Invalid(m) => Problem::bad_request(m),
        PasswordChangeError::NotFound => Problem::unauthorized(),
        PasswordChangeError::Unavailable(cause) => Problem::internal(cause),
    }
    .into_response()
}

/// Problem `type` of a wrong current password, told apart from a step-up 403.
pub const WRONG_PASSWORD_TYPE: &str = "urn:blueprint:problem:wrong-password";

/// OpenAPI paths of the auth module (the OAuth routes included). The JWKS
/// (`/.well-known/jwks.json`) is left out: its format is RFC 7517, not this API.
#[derive(utoipa::OpenApi)]
#[openapi(paths(
    sign_in,
    refresh,
    sign_out,
    change_password,
    identities,
    unlink,
    crate::local_http::send_code,
    crate::local_http::link,
    crate::oauth::google,
    crate::oauth::github,
    crate::oauth::google_link,
    crate::oauth::github_link,
    crate::mfa_http::verify,
    crate::mfa_http::setup,
    crate::mfa_http::activate,
    crate::mfa_http::disable,
    crate::mfa_http::regenerate_recovery_codes
))]
pub struct ApiDoc;

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use jsonwebtoken::DecodingKey;
    use tower::ServiceExt;

    use super::*;
    use crate::mfa::StoredTotp;
    use crate::mfa::recovery_code_hash;
    use crate::mfa::tests::code_at;
    use crate::port::{
        ExternalSignIn, LocalLinkError, MfaAccount, PendingLink, Rotated, SignInMethods, StoreError,
    };
    use crate::token::JwtIssuer;
    use crate::token::tests::{claims, config, verify};

    /// kim@example.com / long-enough-passphrase is "u-kim"; root is an admin.
    #[derive(Default)]
    pub(crate) struct OneMember {
        pub(crate) withdrawn: Mutex<HashSet<String>>,
        /// (member, provider, subject); u-kim also has a password.
        pub(crate) links: Mutex<Vec<(String, String, String)>>,
        /// TOTP by member.
        pub(crate) totp: Mutex<HashMap<String, FakeTotp>>,
    }

    /// Local links: the code is "ABCD2345"; u-kim has a password already.
    #[derive(Default)]
    pub(crate) struct FakeLocal {
        /// Code checks counted.
        pub(crate) checks: Mutex<u32>,
        pub(crate) linked: Mutex<Vec<(String, String)>>,
        pub(crate) cooldown: Mutex<bool>,
    }

    const LOCAL_CODE: &str = "ABCD2345";

    impl LocalSignIn for Arc<FakeLocal> {
        async fn send_code(&self, member_id: &str) -> Result<(), LocalLinkError> {
            if member_id == "u-kim" {
                return Err(LocalLinkError::AlreadyLinked);
            }
            if *self.cooldown.lock().unwrap() {
                return Err(LocalLinkError::Cooldown);
            }
            *self.cooldown.lock().unwrap() = true;
            Ok(())
        }

        fn validate(&self, password: &str) -> Result<(), LocalLinkError> {
            if password.chars().count() < 15 {
                return Err(LocalLinkError::Invalid("too short".into()));
            }
            Ok(())
        }

        async fn check_code(&self, member_id: &str, code: &str) -> Result<(), LocalLinkError> {
            *self.checks.lock().unwrap() += 1;
            if member_id == "u-kim" {
                return Err(LocalLinkError::AlreadyLinked);
            }
            if code != LOCAL_CODE {
                return Err(LocalLinkError::WrongCode);
            }
            Ok(())
        }

        async fn hash(&self, password: &str) -> Result<String, LocalLinkError> {
            Ok(format!("hash:{password}"))
        }

        async fn link(
            &self,
            member_id: &str,
            code: &str,
            hash: String,
        ) -> Result<(), LocalLinkError> {
            if code != LOCAL_CODE {
                return Err(LocalLinkError::WrongCode);
            }
            let mut linked = self.linked.lock().unwrap();
            if linked.iter().any(|(m, _)| m == member_id) {
                return Err(LocalLinkError::AlreadyLinked);
            }
            linked.push((member_id.into(), hash));
            Ok(())
        }
    }

    /// A member's TOTP as the fake store keeps it.
    pub(crate) struct FakeTotp {
        pub(crate) stored: StoredTotp,
        pub(crate) last_step: u64,
        /// Recovery code hashes and whether each was used.
        pub(crate) codes: Vec<(String, bool)>,
    }

    impl FakeTotp {
        pub(crate) fn sealed(sealed: &str) -> Self {
            Self {
                stored: StoredTotp {
                    sealed: sealed.into(),
                    key_version: 1,
                },
                last_step: 0,
                codes: Vec::new(),
            }
        }
    }

    impl Members for Arc<OneMember> {
        async fn verify(&self, email: &str, password: &str) -> Result<Member, VerifyError> {
            match (email, password) {
                ("kim@example.com", "long-enough-passphrase") => self
                    .active("u-kim")
                    .await?
                    .ok_or(VerifyError::InvalidCredentials),
                ("root@example.com", "long-enough-passphrase") => Ok(Member {
                    id: "u-root".into(),
                    role: Some("admin".into()),
                }),
                ("down@example.com", _) => Err(VerifyError::Unavailable("db down".into())),
                _ => Err(VerifyError::InvalidCredentials),
            }
        }

        fn accepts_locale(&self, _: &str) -> bool {
            true
        }

        async fn sign_in_external(
            &self,
            _: ExternalIdentity,
            _: Option<&str>,
        ) -> Result<ExternalSignIn, VerifyError> {
            Err(VerifyError::InvalidCredentials)
        }

        async fn link_external(&self, id: &str, i: ExternalIdentity) -> Result<(), LinkError> {
            let mut links = self.links.lock().unwrap();
            if links
                .iter()
                .any(|(m, p, s)| p == i.provider && s == &i.subject && m != id)
            {
                return Err(LinkError::IdentityTaken);
            }
            links.push((id.into(), i.provider.into(), i.subject));
            Ok(())
        }

        async fn sign_in_methods(&self, id: &str) -> Result<Option<SignInMethods>, VerifyError> {
            let providers = self
                .links
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _, _)| m == id)
                .map(|(_, p, _)| p.to_ascii_lowercase())
                .collect();
            Ok(Some(SignInMethods {
                password: id == "u-kim",
                email_verified: id != "u-kim",
                providers,
            }))
        }

        async fn unlink_external(&self, id: &str, provider: &str) -> Result<(), LinkError> {
            let mut links = self.links.lock().unwrap();
            let Some(at) = links.iter().position(|(m, p, _)| m == id && p == provider) else {
                return Err(LinkError::NotLinked);
            };
            if id != "u-kim" && links.iter().filter(|(m, _, _)| m == id).count() == 1 {
                return Err(LinkError::LastMethod);
            }
            links.remove(at);
            Ok(())
        }

        async fn active(&self, id: &str) -> Result<Option<Member>, VerifyError> {
            Ok(
                (!self.withdrawn.lock().unwrap().contains(id)).then(|| Member {
                    id: id.into(),
                    role: (id == "u-root").then(|| ADMIN.into()),
                }),
            )
        }

        async fn mfa_account(&self, id: &str) -> Result<Option<MfaAccount>, VerifyError> {
            let totp = self.totp.lock().unwrap();
            let mine = totp.get(id);
            Ok(Some(MfaAccount {
                email: Some(format!("{id}@example.com")),
                totp: mine.map(|t| t.stored.clone()),
                recovery_codes_left: mine.map_or(0, |t| {
                    t.codes.iter().filter(|(_, used)| !used).count() as u32
                }),
            }))
        }

        async fn enable_totp(
            &self,
            id: &str,
            totp: StoredTotp,
            step: u64,
            hashes: Vec<String>,
        ) -> Result<bool, VerifyError> {
            let mut all = self.totp.lock().unwrap();
            if all.contains_key(id) {
                return Ok(false);
            }
            all.insert(
                id.into(),
                FakeTotp {
                    stored: totp,
                    last_step: step,
                    codes: hashes.into_iter().map(|h| (h, false)).collect(),
                },
            );
            Ok(true)
        }

        async fn disable_totp(&self, id: &str) -> Result<bool, VerifyError> {
            Ok(self.totp.lock().unwrap().remove(id).is_some())
        }

        async fn spend_totp_step(&self, id: &str, step: u64) -> Result<bool, VerifyError> {
            match self.totp.lock().unwrap().get_mut(id) {
                Some(t) if t.last_step < step => {
                    t.last_step = step;
                    Ok(true)
                }
                _ => Ok(false),
            }
        }

        async fn spend_recovery_code(&self, id: &str, hash: &str) -> Result<bool, VerifyError> {
            let mut all = self.totp.lock().unwrap();
            let Some(code) = all
                .get_mut(id)
                .and_then(|t| t.codes.iter_mut().find(|(h, used)| h == hash && !used))
            else {
                return Ok(false);
            };
            code.1 = true;
            Ok(true)
        }

        async fn replace_recovery_codes(
            &self,
            id: &str,
            hashes: Vec<String>,
        ) -> Result<bool, VerifyError> {
            match self.totp.lock().unwrap().get_mut(id) {
                Some(t) => {
                    t.codes = hashes.into_iter().map(|h| (h, false)).collect();
                    Ok(true)
                }
                None => Ok(false),
            }
        }

        async fn password_matches(
            &self,
            id: &str,
            current: &str,
        ) -> Result<(), PasswordChangeError> {
            match (id, current) {
                ("u-oauth", _) => Err(PasswordChangeError::NoPassword),
                ("u-kim", "long-enough-passphrase") => Ok(()),
                _ => Err(PasswordChangeError::WrongPassword),
            }
        }

        async fn change_password(
            &self,
            id: &str,
            current: &str,
            new: &str,
        ) -> Result<(), PasswordChangeError> {
            match (id, current) {
                ("u-oauth", _) => Err(PasswordChangeError::NoPassword),
                ("u-kim", "long-enough-passphrase") if new.len() >= 15 => Ok(()),
                ("u-kim", "long-enough-passphrase") => {
                    Err(PasswordChangeError::Invalid("too short".into()))
                }
                _ => Err(PasswordChangeError::WrongPassword),
            }
        }
    }

    /// In-memory store: no expiry and no grace window, enough for the routes.
    #[derive(Default)]
    pub(crate) struct MemoryStore {
        live: Mutex<HashMap<String, String>>,
        used: Mutex<HashSet<String>>,
        failures: Mutex<HashMap<String, u32>>,
        next: Mutex<u32>,
        pending: Mutex<HashMap<String, PendingLink>>,
        challenges: Mutex<HashMap<String, MfaChallenge>>,
        enrollments: Mutex<HashMap<String, String>>,
        pub(crate) held: Mutex<HashSet<String>>,
    }

    impl MfaStore for Arc<MemoryStore> {
        async fn save_challenge(&self, c: &MfaChallenge, _: u64) -> Result<String, StoreError> {
            let token = self.token();
            self.challenges
                .lock()
                .unwrap()
                .insert(token.clone(), c.clone());
            Ok(token)
        }

        async fn challenge(&self, token: &str) -> Result<Option<MfaChallenge>, StoreError> {
            Ok(self.challenges.lock().unwrap().get(token).cloned())
        }

        async fn end_challenge(&self, token: &str) -> Result<bool, StoreError> {
            Ok(self.challenges.lock().unwrap().remove(token).is_some())
        }

        async fn save_enrollment(&self, id: &str, sealed: &str, _: u64) -> Result<(), StoreError> {
            self.enrollments
                .lock()
                .unwrap()
                .insert(id.into(), sealed.into());
            Ok(())
        }

        async fn enrollment(&self, id: &str) -> Result<Option<String>, StoreError> {
            Ok(self.enrollments.lock().unwrap().get(id).cloned())
        }

        async fn end_enrollment(&self, id: &str) -> Result<(), StoreError> {
            self.enrollments.lock().unwrap().remove(id);
            Ok(())
        }
    }

    impl MemoryStore {
        fn token(&self) -> String {
            let mut n = self.next.lock().unwrap();
            *n += 1;
            format!("rt-{n}")
        }
    }

    impl RefreshTokens for Arc<MemoryStore> {
        async fn issue(&self, member_id: &str) -> Result<IssuedToken, RefreshError> {
            let token = self.token();
            self.live
                .lock()
                .unwrap()
                .insert(token.clone(), member_id.into());
            Ok(IssuedToken {
                token,
                expires_in: 60,
            })
        }

        async fn rotate(&self, token: &str) -> Result<Rotated, RefreshError> {
            let Some(member_id) = self.live.lock().unwrap().remove(token) else {
                return Err(if self.used.lock().unwrap().contains(token) {
                    RefreshError::Reused
                } else {
                    RefreshError::Invalid
                });
            };
            self.used.lock().unwrap().insert(token.into());
            let refresh = self.issue(&member_id).await?;
            Ok(Rotated { member_id, refresh })
        }

        async fn revoke(&self, token: &str) -> Result<(), RefreshError> {
            self.live.lock().unwrap().remove(token);
            Ok(())
        }

        async fn revoke_member(&self, member_id: &str) -> Result<(), RefreshError> {
            self.live.lock().unwrap().retain(|_, m| m != member_id);
            Ok(())
        }
    }

    impl PendingLinks for Arc<MemoryStore> {
        async fn save(&self, link: &PendingLink) -> Result<String, StoreError> {
            let token = self.token();
            self.pending
                .lock()
                .unwrap()
                .insert(token.clone(), link.clone());
            Ok(token)
        }

        async fn take(&self, token: &str) -> Result<Option<PendingLink>, StoreError> {
            Ok(self.pending.lock().unwrap().remove(token))
        }
    }

    impl SignInMethodHold for Arc<MemoryStore> {
        async fn held(&self, member_id: &str) -> Result<Option<u64>, StoreError> {
            Ok(self.held.lock().unwrap().contains(member_id).then_some(60))
        }
    }

    impl SignInThrottle for Arc<MemoryStore> {
        async fn attempt(&self, key: ThrottleKey<'_>) -> Result<Option<u64>, StoreError> {
            let mut failures = self.failures.lock().unwrap();
            let n = failures.entry(format!("{key:?}")).or_default();
            *n += 1;
            Ok((*n > 3).then_some(60))
        }

        async fn reset(&self, key: ThrottleKey<'_>) -> Result<(), StoreError> {
            self.failures.lock().unwrap().remove(&format!("{key:?}"));
            Ok(())
        }
    }

    fn app_with(members: Arc<OneMember>) -> Router {
        app_with_store(members, Arc::default())
    }

    fn app_with_store(members: Arc<OneMember>, store: Arc<MemoryStore>) -> Router {
        app_with_mfa(members, store, mfa())
    }

    fn mfa() -> Mfa {
        Mfa::from_config(&crate::mfa::tests::config()).unwrap()
    }

    fn app_with_mfa(members: Arc<OneMember>, store: Arc<MemoryStore>, mfa: Mfa) -> Router {
        app_with_local(members, store, mfa, Arc::default())
    }

    fn app_with_local(
        members: Arc<OneMember>,
        store: Arc<MemoryStore>,
        mfa: Mfa,
        local: Arc<FakeLocal>,
    ) -> Router {
        let issuer = JwtIssuer::new(&config()).unwrap();
        let jwks = issuer.jwks().clone();
        router(
            members,
            issuer,
            store,
            jwks,
            OAuthClients::default(),
            mfa,
            local,
        )
    }

    fn pending(store: &MemoryStore, member: &str) -> String {
        let token = format!("link-{member}");
        store.pending.lock().unwrap().insert(
            token.clone(),
            PendingLink {
                member_id: member.into(),
                provider: "GOOGLE".into(),
                subject: "g-1".into(),
                email: "kim@example.com".into(),
                picture: None,
            },
        );
        token
    }

    fn sign_in_linking(email: &str, token: &str) -> Request<Body> {
        post_json(
            "/api/v1/auth/signin",
            format!(
                r#"{{"email":"{email}","password":"long-enough-passphrase","linkToken":"{token}"}}"#
            ),
        )
    }

    #[tokio::test]
    async fn a_link_token_links_the_provider_once_the_password_is_right() {
        let members = Arc::new(OneMember::default());
        let store = Arc::new(MemoryStore::default());
        let app = app_with_store(members.clone(), store.clone());
        let token = pending(&store, "u-kim");

        let res = app
            .clone()
            .oneshot(post_json(
                "/api/v1/auth/signin",
                format!(
                    r#"{{"email":"kim@example.com","password":"wrong","linkToken":"{token}"}}"#
                ),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(
            members.links.lock().unwrap().is_empty(),
            "wrong password links nothing"
        );

        let res = app
            .clone()
            .oneshot(sign_in_linking("kim@example.com", &token))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(json(res).await["linkedProvider"], "google");
        assert_eq!(
            *members.links.lock().unwrap(),
            [("u-kim".to_string(), "GOOGLE".to_string(), "g-1".to_string())]
        );

        let res = app
            .oneshot(sign_in_linking("kim@example.com", &token))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "a spent token still signs in");
        assert!(json(res).await.get("linkedProvider").is_none());
    }

    #[tokio::test]
    async fn a_link_token_of_another_member_links_nothing() {
        let members = Arc::new(OneMember::default());
        let store = Arc::new(MemoryStore::default());
        let app = app_with_store(members.clone(), store.clone());
        let token = pending(&store, "u-someone-else");
        let res = app
            .oneshot(sign_in_linking("kim@example.com", &token))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(members.links.lock().unwrap().is_empty());
    }

    fn as_member(method: &str, path: &str, member: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(path)
            .header("x-user-id", member)
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn identities_are_listed_and_the_last_one_stays() {
        let members = Arc::new(OneMember::default());
        members.links.lock().unwrap().extend([
            (
                "u-kim".to_string(),
                "GITHUB".to_string(),
                "gh-1".to_string(),
            ),
            ("u-lee".to_string(), "GOOGLE".to_string(), "g-2".to_string()),
        ]);
        let app = app_with(members.clone());

        let res = app
            .clone()
            .oneshot(as_member("GET", "/api/v1/auth/identities", "u-kim"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            json(res).await,
            serde_json::json!({
                "password": true, "emailVerified": false, "providers": ["github"],
                "totpAvailable": true, "totpEnabled": false, "recoveryCodesLeft": 0,
                "adminTotpRequired": false,
            })
        );

        for (path, member, want) in [
            (
                "/api/v1/auth/identities/kakao",
                "u-kim",
                StatusCode::NOT_FOUND,
            ),
            (
                "/api/v1/auth/identities/google",
                "u-kim",
                StatusCode::NOT_FOUND,
            ),
            (
                "/api/v1/auth/identities/google",
                "u-lee",
                StatusCode::CONFLICT,
            ),
            (
                "/api/v1/auth/identities/github",
                "u-kim",
                StatusCode::NO_CONTENT,
            ),
        ] {
            let res = app
                .clone()
                .oneshot(as_member("DELETE", path, member))
                .await
                .unwrap();
            assert_eq!(res.status(), want, "{path} {member}");
        }
        let res = app
            .oneshot(
                Request::get("/api/v1/auth/identities")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    fn app() -> Router {
        app_with(Arc::default())
    }

    fn post_json(path: &str, body: String) -> Request<Body> {
        Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    }

    fn sign_in(email: &str, password: &str) -> Request<Body> {
        post_json(
            "/api/v1/auth/signin",
            format!(r#"{{"email":"{email}","password":"{password}"}}"#),
        )
    }

    fn with_refresh(path: &str, token: &str) -> Request<Body> {
        post_json(path, format!(r#"{{"refreshToken":"{token}"}}"#))
    }

    async fn json(res: Response) -> serde_json::Value {
        serde_json::from_slice(&to_bytes(res.into_body(), 1 << 16).await.unwrap()).unwrap()
    }

    fn public_key() -> DecodingKey {
        DecodingKey::from_rsa_pem(crate::token::tests::TEST_PUBLIC_PEM.as_bytes()).unwrap()
    }

    #[tokio::test]
    async fn sign_in_issues_a_token_that_verifies_with_the_served_jwks() {
        let app = app();
        let res = app
            .clone()
            .oneshot(sign_in("kim@example.com", "long-enough-passphrase"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(res.headers()[header::PRAGMA], "no-cache");
        let body = json(res).await;
        assert_eq!(body["tokenType"], "Bearer");
        assert_eq!(body["expiresIn"], 900);
        assert!(body["refreshToken"].is_string());
        assert_eq!(body["refreshExpiresIn"], 60);
        let token = body["accessToken"].as_str().unwrap().to_string();

        let res = app
            .oneshot(
                Request::get("/.well-known/jwks.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let jwks: JwkSet = serde_json::from_value(json(res).await).unwrap();
        let key = DecodingKey::from_jwk(jwks.find("test").unwrap()).unwrap();
        assert_eq!(verify(&token, &key), "u-kim");
    }

    fn change(member: Option<&str>, current: &str, new: &str) -> Request<Body> {
        let mut req =
            Request::post("/api/v1/auth/password").header("content-type", "application/json");
        if let Some(id) = member {
            req = req.header("x-user-id", id);
        }
        req.body(Body::from(format!(
            r#"{{"currentPassword":"{current}","newPassword":"{new}"}}"#
        )))
        .unwrap()
    }

    #[tokio::test]
    async fn password_change_checks_the_current_password_and_ends_sessions() {
        let app = app();
        let first = json(
            app.clone()
                .oneshot(sign_in("kim@example.com", "long-enough-passphrase"))
                .await
                .unwrap(),
        )
        .await;
        let refresh = first["refreshToken"].as_str().unwrap().to_string();

        let new = "another-long-passphrase";
        for (req, want) in [
            (
                change(None, "long-enough-passphrase", new),
                StatusCode::UNAUTHORIZED,
            ),
            (change(Some("u-kim"), "wrong", new), StatusCode::FORBIDDEN),
            (
                change(Some("u-kim"), "long-enough-passphrase", "short"),
                StatusCode::BAD_REQUEST,
            ),
            (change(Some("u-oauth"), "x", new), StatusCode::CONFLICT),
            (
                change(Some("u-kim"), "long-enough-passphrase", new),
                StatusCode::NO_CONTENT,
            ),
        ] {
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), want);
        }
        let res = app
            .clone()
            .oneshot(with_refresh("/api/v1/auth/refresh", &refresh))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "session ended");
    }

    #[tokio::test]
    async fn wrong_current_passwords_are_limited_like_sign_in() {
        let app = app();
        let new = "another-long-passphrase";
        // 3 attempts in the fake store; sign-in attempts do not count here.
        for _ in 0..5 {
            app.clone().oneshot(sign_in("u-x", "guess")).await.unwrap();
        }
        for _ in 0..3 {
            app.clone()
                .oneshot(change(Some("u-x"), "guess", new))
                .await
                .unwrap();
        }
        let res = app
            .oneshot(change(Some("u-x"), "guess", new))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn admin_tokens_carry_the_role() {
        let res = app_with_mfa(Arc::default(), Arc::default(), Mfa::default())
            .oneshot(sign_in("root@example.com", "long-enough-passphrase"))
            .await
            .unwrap();
        let token = json(res).await["accessToken"].as_str().unwrap().to_string();
        assert_eq!(claims(&token, &public_key()).role.as_deref(), Some("admin"));
    }

    #[tokio::test]
    async fn wrong_password_is_401() {
        let res = app()
            .oneshot(sign_in("kim@example.com", "nope-nope"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn repeated_failures_lock_the_email_even_for_the_right_password() {
        let app = app();
        for _ in 0..3 {
            let res = app
                .clone()
                .oneshot(sign_in("kim@example.com", "nope-nope"))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        }
        let res = app
            .oneshot(sign_in("kim@example.com", "long-enough-passphrase"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(res.headers()[header::RETRY_AFTER], "60");
    }

    #[tokio::test]
    async fn refresh_rotates_and_a_reused_token_is_401() {
        let app = app();
        let res = app
            .clone()
            .oneshot(sign_in("kim@example.com", "long-enough-passphrase"))
            .await
            .unwrap();
        let first = json(res).await["refreshToken"]
            .as_str()
            .unwrap()
            .to_string();

        let res = app
            .clone()
            .oneshot(with_refresh("/api/v1/auth/refresh", &first))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        let body = json(res).await;
        assert_ne!(body["refreshToken"], first.as_str());
        assert_eq!(
            verify(body["accessToken"].as_str().unwrap(), &public_key()),
            "u-kim"
        );

        let res = app
            .oneshot(with_refresh("/api/v1/auth/refresh", &first))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_withdrawn_member_cannot_refresh() {
        let members = Arc::new(OneMember::default());
        let app = app_with(members.clone());
        let res = app
            .clone()
            .oneshot(sign_in("kim@example.com", "long-enough-passphrase"))
            .await
            .unwrap();
        let token = json(res).await["refreshToken"]
            .as_str()
            .unwrap()
            .to_string();

        members.withdrawn.lock().unwrap().insert("u-kim".into());
        let res = app
            .oneshot(with_refresh("/api/v1/auth/refresh", &token))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn sign_out_revokes_the_refresh_token() {
        let app = app();
        let res = app
            .clone()
            .oneshot(sign_in("kim@example.com", "long-enough-passphrase"))
            .await
            .unwrap();
        let token = json(res).await["refreshToken"]
            .as_str()
            .unwrap()
            .to_string();

        let res = app
            .clone()
            .oneshot(with_refresh("/api/v1/auth/signout", &token))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        let res = app
            .oneshot(with_refresh("/api/v1/auth/refresh", &token))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn disabled_oauth_providers_have_no_route() {
        for provider in ["google", "github"] {
            let res = app()
                .oneshot(post_json(
                    &format!("/api/v1/auth/oauth/{provider}"),
                    r#"{"code":"c","codeVerifier":"v"}"#.into(),
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{provider}");
        }
    }

    #[tokio::test]
    async fn store_failure_is_500_not_401() {
        let res = app()
            .oneshot(sign_in("down@example.com", "long-enough-passphrase"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    fn base32_decode(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let (mut buffer, mut bits) = (0u32, 0);
        for c in s.bytes() {
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                b'2'..=b'7' => c - b'2' + 26,
                _ => panic!("not base32"),
            };
            buffer = (buffer << 5) | u32::from(v);
            bits += 5;
            if bits >= 8 {
                bits -= 8;
                out.push((buffer >> bits) as u8);
            }
        }
        out
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn with_code(method: &str, path: &str, member: &str, code: Option<&str>) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("x-user-id", member)
            .header("content-type", "application/json");
        if let Some(code) = code {
            req = req.header("x-mfa-code", code);
        }
        req.body(Body::empty()).unwrap()
    }

    fn post_as(path: &str, member: &str, body: String) -> Request<Body> {
        Request::post(path)
            .header("x-user-id", member)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    }

    /// Turns TOTP on for u-kim through the routes; returns the raw secret
    /// and the recovery codes.
    async fn turn_on(app: &Router) -> (Vec<u8>, Vec<String>) {
        let res = app
            .clone()
            .oneshot(post_as(
                "/api/v1/auth/mfa/totp/setup",
                "u-kim",
                String::new(),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        let body = json(res).await;
        let secret = base32_decode(body["secret"].as_str().unwrap());
        assert_eq!(secret.len(), 20);
        let uri = body["otpauthUri"].as_str().unwrap();
        assert!(
            uri.starts_with("otpauth://totp/Blueprint:u-kim%40example.com?secret="),
            "{uri}"
        );

        let activate = |code: String| {
            post_as(
                "/api/v1/auth/mfa/totp/activate",
                "u-kim",
                format!(r#"{{"code":"{code}"}}"#),
            )
        };
        let res = app
            .clone()
            .oneshot(activate("000000".into()))
            .await
            .unwrap();
        let wrong = if code_at(&secret, now()) == "000000" {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(res.status(), wrong);
        let res = app
            .clone()
            .oneshot(activate(code_at(&secret, now())))
            .await
            .unwrap();
        if wrong != StatusCode::OK {
            assert_eq!(res.status(), StatusCode::OK);
        }
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        let codes: Vec<String> =
            serde_json::from_value(json(res).await["recoveryCodes"].clone()).unwrap_or_default();
        (secret, codes)
    }

    #[tokio::test]
    async fn totp_does_not_turn_on_right_after_a_password_reset() {
        let members = Arc::new(OneMember::default());
        let store = Arc::new(MemoryStore::default());
        let app = app_with_store(members.clone(), store.clone());
        let post = |path: &str, body: String| {
            app.clone().oneshot(post_as(
                &format!("/api/v1/auth/mfa/totp/{path}"),
                "u-kim",
                body,
            ))
        };
        let res = post("setup", String::new()).await.unwrap();
        let secret = base32_decode(json(res).await["secret"].as_str().unwrap());

        // The setup was started before the reset.
        store.held.lock().unwrap().insert("u-kim".into());
        let code = || format!(r#"{{"code":"{}"}}"#, code_at(&secret, now()));
        for res in [
            post("activate", code()).await.unwrap(),
            post("setup", String::new()).await.unwrap(),
        ] {
            assert_eq!(res.status(), StatusCode::LOCKED);
            assert_eq!(res.headers()[header::RETRY_AFTER], "60");
        }
        assert!(members.totp.lock().unwrap().is_empty());

        store.held.lock().unwrap().clear();
        let res = post("activate", code()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    async fn mfa_token(app: &Router, req: Request<Body>) -> String {
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        let body = json(res).await;
        assert!(body.get("accessToken").is_none());
        assert_eq!(body["expiresIn"], 300);
        body["mfaToken"].as_str().unwrap().to_string()
    }

    fn verify_req(token: &str, code: &str) -> Request<Body> {
        post_json(
            "/api/v1/auth/mfa/verify",
            format!(r#"{{"mfaToken":"{token}","code":"{code}"}}"#),
        )
    }

    #[tokio::test]
    async fn totp_turns_on_and_sign_in_then_needs_a_code() {
        let members = Arc::new(OneMember::default());
        let store = Arc::new(MemoryStore::default());
        let app = app_with_store(members.clone(), store.clone());
        let (secret, codes) = turn_on(&app).await;
        assert_eq!(codes.len(), 10);
        let stored = members.totp.lock().unwrap()["u-kim"].stored.clone();
        assert_eq!(stored.sealed.len(), 64);
        assert_eq!(stored.key_version, 1);

        let res = app
            .clone()
            .oneshot(as_member("GET", "/api/v1/auth/identities", "u-kim"))
            .await
            .unwrap();
        let body = json(res).await;
        assert_eq!(body["totpEnabled"], true);
        assert_eq!(body["recoveryCodesLeft"], 10);
        let res = app
            .clone()
            .oneshot(post_as(
                "/api/v1/auth/mfa/totp/setup",
                "u-kim",
                String::new(),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT, "already on");

        let token = mfa_token(&app, sign_in("kim@example.com", "long-enough-passphrase")).await;
        let res = app
            .clone()
            .oneshot(verify_req(&token, "12345"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let res = app
            .clone()
            .oneshot(verify_req("unknown", "123456"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // The activation spent the current step: the next one signs in.
        let next = code_at(&secret, now() + 30);
        let res = app
            .clone()
            .oneshot(verify_req(&token, &next))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = json(res).await;
        assert_eq!(
            verify(body["accessToken"].as_str().unwrap(), &public_key()),
            "u-kim"
        );

        let res = app
            .clone()
            .oneshot(verify_req(&token, &next))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "token spent");
        let again = mfa_token(&app, sign_in("kim@example.com", "long-enough-passphrase")).await;
        let res = app
            .clone()
            .oneshot(verify_req(&again, &next))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "code spent");
        let res = app
            .clone()
            .oneshot(verify_req(&again, &code_at(&secret, now())))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "an earlier step");

        // A recovery code signs in once, typed loosely.
        let loose = codes[0].replace('-', " ").to_lowercase();
        let res = app
            .clone()
            .oneshot(verify_req(&again, &loose))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let third = mfa_token(&app, sign_in("kim@example.com", "long-enough-passphrase")).await;
        let res = app
            .clone()
            .oneshot(verify_req(&third, &codes[0]))
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::UNAUTHORIZED,
            "recovery code spent"
        );
        let res = app
            .oneshot(as_member("GET", "/api/v1/auth/identities", "u-kim"))
            .await
            .unwrap();
        assert_eq!(json(res).await["recoveryCodesLeft"], 9);
    }

    #[tokio::test]
    async fn a_link_token_waits_for_the_code() {
        let members = Arc::new(OneMember::default());
        let store = Arc::new(MemoryStore::default());
        let app = app_with_store(members.clone(), store.clone());
        let (secret, _) = turn_on(&app).await;
        let link = pending(&store, "u-kim");

        let token = mfa_token(&app, sign_in_linking("kim@example.com", &link)).await;
        assert!(
            members.links.lock().unwrap().is_empty(),
            "not before the code"
        );
        let res = app
            .oneshot(verify_req(&token, &code_at(&secret, now() + 30)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(json(res).await["linkedProvider"], "google");
        assert_eq!(members.links.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unlinking_and_turning_off_need_a_fresh_code() {
        let members = Arc::new(OneMember::default());
        let store = Arc::new(MemoryStore::default());
        members.links.lock().unwrap().push((
            "u-kim".to_string(),
            "GITHUB".to_string(),
            "gh-1".to_string(),
        ));
        let app = app_with_store(members.clone(), store.clone());
        let (secret, codes) = turn_on(&app).await;
        let path = "/api/v1/auth/identities/github";

        for code in [None, Some("000000"), Some("abc")] {
            let code = code.filter(|c| *c != code_at(&secret, now()));
            let res = app
                .clone()
                .oneshot(with_code("DELETE", path, "u-kim", code))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{code:?}");
        }
        let next = code_at(&secret, now() + 30);
        let res = app
            .clone()
            .oneshot(with_code("DELETE", path, "u-kim", Some(&next)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);

        // New recovery codes need a code too; the latest step is spent, so a recovery code it is.
        let renew = "/api/v1/auth/mfa/recovery-codes";
        let res = app
            .clone()
            .oneshot(with_code("POST", renew, "u-kim", None))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = app
            .clone()
            .oneshot(with_code("POST", renew, "u-kim", Some(&next)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "step already used");
        let res = app
            .clone()
            .oneshot(with_code("POST", renew, "u-kim", Some(&codes[1])))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        let renewed: Vec<String> =
            serde_json::from_value(json(res).await["recoveryCodes"].clone()).unwrap();
        assert_eq!(renewed.len(), 10);
        let res = app
            .clone()
            .oneshot(with_code("POST", renew, "u-kim", Some(&codes[2])))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "old codes are gone");

        let off = "/api/v1/auth/mfa/totp";
        let res = app
            .clone()
            .oneshot(with_code("DELETE", off, "u-kim", None))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = app
            .clone()
            .oneshot(with_code("DELETE", off, "u-kim", Some(&renewed[0])))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        assert!(members.totp.lock().unwrap().is_empty(), "secret deleted");
        let res = app
            .clone()
            .oneshot(with_code("DELETE", off, "u-kim", None))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let res = app
            .clone()
            .oneshot(with_code("POST", renew, "u-kim", None))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT, "no codes while off");

        let res = app
            .oneshot(sign_in("kim@example.com", "long-enough-passphrase"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "no code once off");
    }

    #[tokio::test]
    async fn wrong_codes_are_limited() {
        let app = app();
        let (secret, _) = turn_on(&app).await;
        let token = mfa_token(&app, sign_in("kim@example.com", "long-enough-passphrase")).await;
        let wrong = if code_at(&secret, now()) == "999999" {
            "999998"
        } else {
            "999999"
        };
        // The fake store allows 3 attempts; the activation reset the count.
        for _ in 0..3 {
            app.clone()
                .oneshot(verify_req(&token, wrong))
                .await
                .unwrap();
        }
        let res = app
            .oneshot(verify_req(&token, &code_at(&secret, now() + 30)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(res.headers()[header::RETRY_AFTER], "60");
    }

    #[tokio::test]
    async fn activation_needs_a_waiting_setup() {
        let res = app()
            .oneshot(post_as(
                "/api/v1/auth/mfa/totp/activate",
                "u-kim",
                r#"{"code":"123456"}"#.into(),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn with_mfa_off_there_are_no_routes_and_no_codes() {
        let members = Arc::new(OneMember::default());
        members
            .totp
            .lock()
            .unwrap()
            .insert("u-kim".into(), FakeTotp::sealed("sealed"));
        let app = app_with_mfa(members, Arc::default(), Mfa::default());
        for path in [
            "/api/v1/auth/mfa/verify",
            "/api/v1/auth/mfa/totp/setup",
            "/api/v1/auth/mfa/totp/activate",
            "/api/v1/auth/mfa/recovery-codes",
        ] {
            let res = app
                .clone()
                .oneshot(post_as(path, "u-kim", "{}".into()))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path}");
        }
        let res = app
            .clone()
            .oneshot(as_member("GET", "/api/v1/auth/identities", "u-kim"))
            .await
            .unwrap();
        let body = json(res).await;
        assert_eq!(body["totpAvailable"], false);
        assert_eq!(body["totpEnabled"], false);
        let res = app
            .oneshot(sign_in("kim@example.com", "long-enough-passphrase"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    fn with_code_body(path: &str, member: &str, code: Option<&str>, body: String) -> Request<Body> {
        let mut req = Request::post(path)
            .header("x-user-id", member)
            .header("content-type", "application/json");
        if let Some(code) = code {
            req = req.header("x-mfa-code", code);
        }
        req.body(Body::from(body)).unwrap()
    }

    async fn problem_type(res: Response) -> String {
        json(res).await["type"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[tokio::test]
    async fn password_change_needs_a_fresh_code_once_totp_is_on() {
        let app = app();
        let (_, codes) = turn_on(&app).await;
        let body = |current: &str| {
            format!(r#"{{"currentPassword":"{current}","newPassword":"another-long-passphrase"}}"#)
        };
        let path = "/api/v1/auth/password";

        let res = app
            .clone()
            .oneshot(with_code_body(
                path,
                "u-kim",
                None,
                body("long-enough-passphrase"),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(problem_type(res).await, crate::mfa_http::CODE_REQUIRED_TYPE);

        // A wrong password is told first and spends no recovery code.
        let res = app
            .clone()
            .oneshot(with_code_body(
                path,
                "u-kim",
                Some(&codes[0]),
                body("wrong"),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(problem_type(res).await, WRONG_PASSWORD_TYPE);

        let res = app
            .clone()
            .oneshot(with_code_body(
                path,
                "u-kim",
                Some(&codes[0]),
                body("long-enough-passphrase"),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn password_change_needs_no_code_while_mfa_is_off() {
        let members = Arc::new(OneMember::default());
        members
            .totp
            .lock()
            .unwrap()
            .insert("u-kim".into(), FakeTotp::sealed("x"));
        let app = app_with_mfa(members, Arc::default(), Mfa::default());
        let res = app
            .oneshot(change(
                Some("u-kim"),
                "long-enough-passphrase",
                "another-long-passphrase",
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
    }

    fn link_local(member: &str, code: &str, password: &str, mfa: Option<&str>) -> Request<Body> {
        with_code_body(
            "/api/v1/auth/identities/local",
            member,
            mfa,
            format!(r#"{{"code":"{code}","password":"{password}"}}"#),
        )
    }

    #[tokio::test]
    async fn a_local_sign_in_links_with_the_mailed_code() {
        let local = Arc::new(FakeLocal::default());
        let app = app_with_local(Arc::default(), Arc::default(), mfa(), local.clone());
        let code_path = "/api/v1/auth/identities/local/code";
        for (member, want) in [
            ("u-oauth", StatusCode::ACCEPTED),
            ("u-oauth", StatusCode::TOO_MANY_REQUESTS),
            ("u-kim", StatusCode::CONFLICT),
        ] {
            let res = app
                .clone()
                .oneshot(with_code_body(code_path, member, None, String::new()))
                .await
                .unwrap();
            assert_eq!(res.status(), want, "{member}");
        }
        let res = app
            .clone()
            .oneshot(Request::post(code_path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        let good = "a-long-enough-password";
        for (req, want) in [
            // The policy is checked before a code attempt is spent.
            (
                link_local("u-oauth", "WRONG", "short", None),
                StatusCode::BAD_REQUEST,
            ),
            (
                link_local("u-oauth", "WRONG", good, None),
                StatusCode::BAD_REQUEST,
            ),
            (
                link_local("u-kim", LOCAL_CODE, good, None),
                StatusCode::CONFLICT,
            ),
            (
                link_local("u-oauth", LOCAL_CODE, good, None),
                StatusCode::NO_CONTENT,
            ),
            (
                link_local("u-oauth", LOCAL_CODE, good, None),
                StatusCode::CONFLICT,
            ),
        ] {
            assert_eq!(app.clone().oneshot(req).await.unwrap().status(), want);
        }
        assert_eq!(*local.checks.lock().unwrap(), 4);
        assert_eq!(
            *local.linked.lock().unwrap(),
            [("u-oauth".to_string(), format!("hash:{good}"))]
        );
    }

    #[tokio::test]
    async fn a_local_link_waits_after_a_reset_and_asks_for_a_fresh_code() {
        let members = Arc::new(OneMember::default());
        let store = Arc::new(MemoryStore::default());
        let local = Arc::new(FakeLocal::default());
        members.totp.lock().unwrap().insert(
            "u-oauth".into(),
            FakeTotp {
                codes: vec![(
                    recovery_code_hash("AAAAAAAA-BBBBBBBB-CCCCCCCC").unwrap(),
                    false,
                )],
                ..FakeTotp::sealed("x")
            },
        );
        let app = app_with_local(members.clone(), store.clone(), mfa(), local.clone());
        let good = "a-long-enough-password";

        // A wrong mail code is told before the step-up and spends no recovery code.
        let res = app
            .clone()
            .oneshot(link_local(
                "u-oauth",
                "WRONG",
                good,
                Some("AAAAAAAA-BBBBBBBB-CCCCCCCC"),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let res = app
            .clone()
            .oneshot(link_local("u-oauth", LOCAL_CODE, good, None))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(problem_type(res).await, crate::mfa_http::CODE_REQUIRED_TYPE);
        let res = app
            .clone()
            .oneshot(link_local(
                "u-oauth",
                LOCAL_CODE,
                good,
                Some("ZZZZZZZZ-ZZZZZZZZ-ZZZZZZZZ"),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(problem_type(res).await, crate::mfa_http::CODE_WRONG_TYPE);

        store.held.lock().unwrap().insert("u-oauth".into());
        let res = app
            .clone()
            .oneshot(link_local(
                "u-oauth",
                LOCAL_CODE,
                good,
                Some("AAAAAAAA-BBBBBBBB-CCCCCCCC"),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::LOCKED);
        assert!(res.headers().contains_key(header::RETRY_AFTER));
        assert!(local.linked.lock().unwrap().is_empty());
        store.held.lock().unwrap().clear();

        // The recovery code went with the refused attempt; a new one passes.
        members
            .totp
            .lock()
            .unwrap()
            .get_mut("u-oauth")
            .unwrap()
            .codes = vec![(
            recovery_code_hash("DDDDDDDD-EEEEEEEE-FFFFFFFF").unwrap(),
            false,
        )];
        let res = app
            .clone()
            .oneshot(link_local(
                "u-oauth",
                LOCAL_CODE,
                good,
                Some("DDDDDDDD-EEEEEEEE-FFFFFFFF"),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        assert_eq!(local.linked.lock().unwrap().len(), 1);
    }

    fn role_of(body: &serde_json::Value) -> Option<String> {
        crate::token::tests::claims(body["accessToken"].as_str().unwrap(), &public_key()).role
    }

    #[tokio::test]
    async fn an_admin_without_totp_gets_no_admin_role_while_mfa_is_on() {
        let members = Arc::new(OneMember::default());
        let app = app_with(members.clone());
        let res = app
            .clone()
            .oneshot(sign_in("root@example.com", "long-enough-passphrase"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = json(res).await;
        assert_eq!(role_of(&body), None);
        let res = app
            .clone()
            .oneshot(with_refresh(
                "/api/v1/auth/refresh",
                body["refreshToken"].as_str().unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(role_of(&json(res).await), None, "refresh decides again");
        let res = app
            .clone()
            .oneshot(as_member("GET", "/api/v1/auth/identities", "u-root"))
            .await
            .unwrap();
        assert_eq!(json(res).await["adminTotpRequired"], true);

        // TOTP on: the code first, then the role.
        members.totp.lock().unwrap().insert(
            "u-root".into(),
            FakeTotp {
                codes: vec![(
                    recovery_code_hash("RRRRRRRR-RRRRRRRR-RRRRRRRR").unwrap(),
                    false,
                )],
                ..FakeTotp::sealed("x")
            },
        );
        let token = mfa_token(&app, sign_in("root@example.com", "long-enough-passphrase")).await;
        let res = app
            .clone()
            .oneshot(verify_req(&token, "RRRRRRRR-RRRRRRRR-RRRRRRRR"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(role_of(&json(res).await).as_deref(), Some(ADMIN));
        let res = app
            .oneshot(as_member("GET", "/api/v1/auth/identities", "u-root"))
            .await
            .unwrap();
        assert_eq!(json(res).await["adminTotpRequired"], false);
    }

    #[tokio::test]
    async fn an_admin_keeps_the_role_while_mfa_is_off_server_wide() {
        let app = app_with_mfa(Arc::default(), Arc::default(), Mfa::default());
        let res = app
            .clone()
            .oneshot(sign_in("root@example.com", "long-enough-passphrase"))
            .await
            .unwrap();
        assert_eq!(role_of(&json(res).await).as_deref(), Some(ADMIN));
        let res = app
            .oneshot(as_member("GET", "/api/v1/auth/identities", "u-root"))
            .await
            .unwrap();
        assert_eq!(json(res).await["adminTotpRequired"], false);
    }
}
