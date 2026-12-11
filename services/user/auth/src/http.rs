//! Sign-in, token refresh and sign-out, and the public key set.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | POST | /api/v1/auth/signin | public |
//! | POST | /api/v1/auth/refresh | public, needs a refresh token |
//! | POST | /api/v1/auth/signout | public, needs a refresh token |
//! | GET | /.well-known/jwks.json | public (read by the edge proxy) |
//! | POST | /api/v1/auth/oauth/{google,github} | public, only when enabled ([`crate::oauth`]) |
//! | POST | /api/v1/auth/password | member with a password |
//!
//! Token responses carry `Cache-Control: no-store` (RFC 6749 section 5.1).

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use jsonwebtoken::jwk::JwkSet;
use serde::{Deserialize, Serialize};

use crate::oauth::{self, OAuthClients};
use crate::port::{
    IssuedToken, Member, Members, PasswordChangeError, RefreshError, RefreshTokens, SignInThrottle,
    ThrottleKey, TokenIssuer, VerifyError,
};

/// What every route that hands out tokens needs.
pub(crate) struct Session<M, T, S> {
    pub(crate) members: Arc<M>,
    issuer: Arc<T>,
    store: Arc<S>,
}

impl<M, T, S> Clone for Session<M, T, S> {
    fn clone(&self) -> Self {
        Self {
            members: self.members.clone(),
            issuer: self.issuer.clone(),
            store: self.store.clone(),
        }
    }
}

impl<M, T, S> Session<M, T, S> {
    pub(crate) fn new(members: M, issuer: T, store: S) -> Self {
        Self {
            members: Arc::new(members),
            issuer: Arc::new(issuer),
            store: Arc::new(store),
        }
    }
}

impl<M, T: TokenIssuer, S: RefreshTokens> Session<M, T, S> {
    /// Tokens for a fresh sign-in: a new refresh token family.
    pub(crate) async fn start(&self, member: &Member) -> Result<Response, Problem> {
        let refresh = self
            .store
            .issue(&member.id)
            .await
            .map_err(Problem::internal)?;
        tracing::info!(user_id = %member.id, "signed in");
        self.respond(member, refresh)
    }

    fn respond(&self, member: &Member, refresh: IssuedToken) -> Result<Response, Problem> {
        let access = self.issuer.issue(member).map_err(Problem::internal)?;
        let mut res = Json(TokenResponse {
            access_token: access.token,
            token_type: "Bearer",
            expires_in: access.expires_in,
            refresh_token: refresh.token,
            refresh_expires_in: refresh.expires_in,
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
        VerifyError::Unavailable(cause) => Problem::internal(cause),
    }
}

/// Routes of the auth module. `jwks` is the public half of `issuer`'s keys.
/// OAuth routes are added only for the providers enabled in `oauth`.
pub fn router<M, T, S>(members: M, issuer: T, store: S, jwks: JwkSet, oauth: OAuthClients) -> Router
where
    M: Members,
    T: TokenIssuer,
    S: RefreshTokens + SignInThrottle,
{
    let jwks = Arc::new(jwks);
    let session = Session::new(members, issuer, store);
    Router::new()
        .route("/api/v1/auth/signin", post(sign_in::<M, T, S>))
        .route("/api/v1/auth/refresh", post(refresh::<M, T, S>))
        .route("/api/v1/auth/signout", post(sign_out::<M, T, S>))
        .route("/api/v1/auth/password", post(change_password::<M, T, S>))
        .with_state(session.clone())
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
struct SignInRequest {
    email: String,
    password: String,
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
}

fn too_many(retry_after: u64) -> Response {
    let mut res = Problem::new(
        StatusCode::TOO_MANY_REQUESTS,
        Some("too many failed sign-ins, try again later".into()),
    )
    .into_response();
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
        (status = 200, description = "OK", body = TokenResponse),
        (status = 401, description = "unknown email or wrong password", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "too many failed sign-ins; see Retry-After", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn sign_in<M: Members, T: TokenIssuer, S: RefreshTokens + SignInThrottle>(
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
        return Ok(too_many(wait));
    }
    match session.members.verify(&req.email, &req.password).await {
        Ok(member) => {
            throttle
                .reset(ThrottleKey::SignIn(&req.email))
                .await
                .map_err(Problem::internal)?;
            session.start(&member).await
        }
        Err(VerifyError::InvalidCredentials) => Err(Problem::unauthorized()),
        Err(e) => Err(member_error(e)),
    }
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
    session.respond(&member, rotated.refresh)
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
    description = "Changes the password and ends every refresh session of the member.",
    request_body = PasswordChangeRequest,
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "new password too short or too long", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "wrong current password", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "the account has no password", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "too many wrong attempts; see Retry-After", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "password changed; sessions could not be ended", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn change_password<M: Members, T, S: RefreshTokens + SignInThrottle>(
    State(session): State<Session<M, T, S>>,
    AuthUser(member_id): AuthUser,
    Json(req): Json<PasswordChangeRequest>,
) -> Result<Response, Problem> {
    let throttle = session.store.as_ref();
    let key = ThrottleKey::PasswordChange(&member_id);
    if let Some(wait) = throttle.attempt(key).await.map_err(Problem::internal)? {
        return Ok(too_many(wait));
    }
    session
        .members
        .change_password(&member_id, &req.current_password, &req.new_password)
        .await
        .map_err(|e| match e {
            // 403, not 401: the access token is fine, so a client must not
            // take this as a reason to refresh or sign out.
            PasswordChangeError::WrongPassword => {
                Problem::new(StatusCode::FORBIDDEN, Some(e.to_string()))
            }
            PasswordChangeError::NoPassword => Problem::conflict(e.to_string()),
            PasswordChangeError::Invalid(m) => Problem::bad_request(m),
            PasswordChangeError::NotFound => Problem::unauthorized(),
            PasswordChangeError::Unavailable(cause) => Problem::internal(cause),
        })?;
    // The password is stored: ending the sessions comes first, and a
    // failure here is reported so the member can sign out elsewhere.
    if let Err(e) = session.store.revoke_member(&member_id).await {
        tracing::error!(user_id = %member_id, error = %e, "password changed but sessions not ended");
        return Err(Problem::new(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("password changed; other sessions could not be ended, try again".into()),
        ));
    }
    if let Err(e) = throttle.reset(key).await {
        tracing::warn!(error = %e, "password change counter not reset");
    }
    tracing::info!(user_id = %member_id, "password changed, sessions ended");
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// OpenAPI paths of the auth module (the OAuth routes included). The JWKS
/// (`/.well-known/jwks.json`) is left out: its format is RFC 7517, not this API.
#[derive(utoipa::OpenApi)]
#[openapi(paths(
    sign_in,
    refresh,
    sign_out,
    change_password,
    crate::oauth::google,
    crate::oauth::github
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
    use crate::port::{ExternalIdentity, Rotated, StoreError};
    use crate::token::JwtIssuer;
    use crate::token::tests::{claims, config, verify};

    /// kim@example.com / long-enough-passphrase is "u-kim"; root is an admin.
    #[derive(Default)]
    pub(crate) struct OneMember {
        pub(crate) withdrawn: Mutex<HashSet<String>>,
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

        async fn sign_in_external(&self, _: ExternalIdentity) -> Result<Member, VerifyError> {
            Err(VerifyError::InvalidCredentials)
        }

        async fn active(&self, id: &str) -> Result<Option<Member>, VerifyError> {
            Ok(
                (!self.withdrawn.lock().unwrap().contains(id)).then(|| Member {
                    id: id.into(),
                    role: None,
                }),
            )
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
        let issuer = JwtIssuer::new(&config()).unwrap();
        let jwks = issuer.jwks().clone();
        router(
            members,
            issuer,
            Arc::new(MemoryStore::default()),
            jwks,
            OAuthClients::default(),
        )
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
        let res = app()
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
}
