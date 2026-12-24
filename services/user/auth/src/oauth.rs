//! Sign-in with Google and GitHub (OAuth 2.0 authorization code flow with PKCE).
//!
//! The front end sends the member to the provider with a `state` and a PKCE
//! challenge, checks the `state` when the provider redirects back, and posts
//! the `code` and the PKCE verifier here. This module exchanges the code at
//! the provider's token endpoint and identifies the member:
//!
//! - Google (OpenID Connect): from the ID token in that response. It comes
//!   straight from the provider over TLS, so its claims are checked (`iss`,
//!   `aud`, `exp`) but its signature is not (OpenID Connect Core 3.1.3.7,
//!   step 6).
//! - GitHub (no OpenID Connect for OAuth apps): from its REST API with the
//!   access token, `GET /user` for the stable numeric id and
//!   `GET /user/emails` for the primary verified email (scope `user:email`).
//!
//! Each provider has its own `enabled` switch. A disabled provider needs no
//! keys and its route is not mounted. An enabled provider with a missing
//! key stops the process at startup ([`OAuthClients::from_config`]).
//!
//! Accounts and providers (OWASP Authentication Cheat Sheet; Sudhodanan and
//! Paverd, "Pre-hijacked accounts", USENIX Security 2022):
//!
//! - A linked identity signs in to its member.
//! - Otherwise, an active account with the same email takes the identity
//!   when both emails are verified: the provider's, and the account's (it
//!   was made by, or linked with the same email to, a provider).
//! - An account whose email was never verified (a password sign-up) is not
//!   linked automatically: whoever registered the address first would share
//!   the provider account. The answer is 409 with a `linkToken`; the
//!   identity waits ten minutes and is linked when the client signs in to
//!   that account with the token (`POST /api/v1/auth/signin`).
//! - A signed-in member links more providers with
//!   `POST /api/v1/auth/oauth/{provider}/link` and removes them with
//!   `DELETE /api/v1/auth/identities/{provider}`, never the last way to sign in.
//!
//! PKCE is required (RFC 9700 section 2.1.1): a request without
//! `codeVerifier` is rejected before the provider is called.
//!
//! `redirect_uri` holds the redirect URIs this client may use, separated by
//! commas (for example the web callback and a native app's). A request may
//! name one in `redirectUri`; it must match an entry exactly (RFC 9700
//! section 4.1.3), and without it the first entry is used. The provider
//! checks the same value against the URI that started the flow.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use blueprint_core::secret::Secret;
use jsonwebtoken::dangerous;
use serde::Deserialize;
use time::OffsetDateTime;

use crate::http::{Session, held_after_reset, link_error, member_error};
use crate::port::{
    ExternalIdentity, ExternalSignIn, Members, MfaStore, PendingLink, PendingLinks, RefreshTokens,
    SignInMethodHold, TokenIssuer,
};

const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_ISSUERS: &[&str] = &["https://accounts.google.com", "accounts.google.com"];
const GITHUB_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const GITHUB_API_URL: &str = "https://api.github.com";
/// The REST API version these calls are written against.
const GITHUB_API_VERSION: &str = "2026-03-10";
/// GitHub refuses API calls without a User-Agent.
const USER_AGENT: &str = "microservices-blueprint";

/// The `auth.oauth` block. Every provider is off unless enabled.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OAuthConfig {
    #[serde(default)]
    pub google: GoogleConfig,
    #[serde(default)]
    pub github: GitHubConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GoogleConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub client_id: String,
    /// Secret: APP__AUTH__OAUTH__GOOGLE__CLIENT_SECRET.
    pub client_secret: Option<Secret<String>>,
    /// Comma-separated; each must be registered with Google. The first is the default.
    #[serde(default)]
    pub redirect_uri: String,
    /// Overridable for tests only.
    #[serde(default)]
    pub token_url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GitHubConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The OAuth app's client ID.
    #[serde(default)]
    pub client_id: String,
    /// Secret: APP__AUTH__OAUTH__GITHUB__CLIENT_SECRET.
    pub client_secret: Option<Secret<String>>,
    /// Comma-separated; each must be allowed by the OAuth app. The first is the default.
    #[serde(default)]
    pub redirect_uri: String,
    /// Overridable for tests only.
    #[serde(default)]
    pub token_url: Option<String>,
    /// Overridable for tests only.
    #[serde(default)]
    pub api_url: Option<String>,
}

/// An enabled provider is missing settings.
#[derive(Debug, thiserror::Error)]
#[error("auth.oauth.{provider} is enabled but {problem}")]
pub struct OAuthConfigError {
    pub provider: &'static str,
    pub problem: String,
}

/// An OAuth client registered with a provider.
struct Client {
    client_id: String,
    client_secret: Secret<String>,
    /// Allowed redirect URIs; never empty, the first is the default.
    redirect_uris: Vec<String>,
    token_url: String,
}

impl Client {
    /// The redirect URI for this exchange: the one the request names, when
    /// it is allowed, or the default.
    fn redirect_uri<'a>(&'a self, requested: Option<&'a str>) -> Result<&'a str, Problem> {
        match requested {
            None => Ok(&self.redirect_uris[0]),
            Some(uri) if self.redirect_uris.iter().any(|allowed| allowed == uri) => Ok(uri),
            Some(_) => Err(Problem::bad_request(
                "redirectUri is not an allowed redirect URI",
            )),
        }
    }
}

/// Splits a comma-separated list, dropping blanks.
fn split_uris(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_owned)
        .collect()
}

struct GitHub {
    client: Client,
    api_url: String,
}

/// Upper bound for one call to a provider, so a stalled one cannot hold requests.
const PROVIDER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Validated clients for the enabled providers only.
#[derive(Clone, Default)]
pub struct OAuthClients {
    google: Option<Arc<Client>>,
    github: Option<Arc<GitHub>>,
    http: reqwest::Client,
}

fn set(s: &str) -> bool {
    !s.trim().is_empty()
}

fn secret_set(s: &Option<Secret<String>>) -> bool {
    s.as_ref().is_some_and(|s| set(s.expose()))
}

/// Checks the three settings every provider needs and builds its client.
fn client(
    provider: &'static str,
    client_id: &str,
    client_secret: &Option<Secret<String>>,
    redirect_uri: &str,
    token_url: String,
) -> Result<Client, OAuthConfigError> {
    let env = provider.to_ascii_uppercase();
    let absent: Vec<String> = [
        ("CLIENT_ID", set(client_id)),
        ("CLIENT_SECRET", secret_set(client_secret)),
        ("REDIRECT_URI", !split_uris(redirect_uri).is_empty()),
    ]
    .iter()
    .filter(|(_, present)| !present)
    .map(|(key, _)| format!("APP__AUTH__OAUTH__{env}__{key}"))
    .collect();
    if !absent.is_empty() {
        return Err(OAuthConfigError {
            provider,
            problem: format!("these are not set: {}", absent.join(", ")),
        });
    }
    Ok(Client {
        client_id: client_id.to_owned(),
        client_secret: client_secret
            .clone()
            .unwrap_or_else(|| Secret::new(String::new())),
        redirect_uris: split_uris(redirect_uri),
        token_url,
    })
}

impl OAuthClients {
    /// Fails if an enabled provider lacks a setting. Disabled providers are
    /// not checked.
    pub fn from_config(cfg: &OAuthConfig) -> Result<Self, OAuthConfigError> {
        let mut clients = OAuthClients {
            http: reqwest::Client::builder()
                .timeout(PROVIDER_TIMEOUT)
                .build()
                .map_err(|e| OAuthConfigError {
                    provider: "http",
                    problem: format!("the HTTP client does not build: {e}"),
                })?,
            ..OAuthClients::default()
        };
        let g = &cfg.google;
        if g.enabled {
            let token_url = g
                .token_url
                .clone()
                .unwrap_or_else(|| GOOGLE_TOKEN_URL.into());
            clients.google = Some(Arc::new(client(
                "google",
                &g.client_id,
                &g.client_secret,
                &g.redirect_uri,
                token_url,
            )?));
        }
        let h = &cfg.github;
        if h.enabled {
            let token_url = h
                .token_url
                .clone()
                .unwrap_or_else(|| GITHUB_TOKEN_URL.into());
            clients.github = Some(Arc::new(GitHub {
                client: client(
                    "github",
                    &h.client_id,
                    &h.client_secret,
                    &h.redirect_uri,
                    token_url,
                )?,
                api_url: h.api_url.clone().unwrap_or_else(|| GITHUB_API_URL.into()),
            }));
        }
        Ok(clients)
    }

    /// Names of the enabled providers, for the startup log.
    pub fn enabled(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.google.is_some() {
            v.push("google");
        }
        if self.github.is_some() {
            v.push("github");
        }
        v
    }
}

struct OAuthState<M, T, S> {
    session: Session<M, T, S>,
    clients: OAuthClients,
}

impl<M, T, S> Clone for OAuthState<M, T, S> {
    fn clone(&self) -> Self {
        Self {
            session: self.session.clone(),
            clients: self.clients.clone(),
        }
    }
}

/// Routes for the enabled providers; empty when none is enabled.
///
/// | Method | Path | Auth |
/// | --- | --- | --- |
/// | POST | /api/v1/auth/oauth/google | public |
/// | POST | /api/v1/auth/oauth/github | public |
/// | POST | /api/v1/auth/oauth/google/link | member |
/// | POST | /api/v1/auth/oauth/github/link | member |
pub(crate) fn router<M, T, S>(session: Session<M, T, S>, clients: OAuthClients) -> Router
where
    M: Members,
    T: TokenIssuer,
    S: RefreshTokens + SignInMethodHold + PendingLinks + MfaStore,
{
    let mut r = Router::new();
    if clients.google.is_some() {
        r = r
            .route("/api/v1/auth/oauth/google", post(google::<M, T, S>))
            .route(
                "/api/v1/auth/oauth/google/link",
                post(google_link::<M, T, S>),
            );
    }
    if clients.github.is_some() {
        r = r
            .route("/api/v1/auth/oauth/github", post(github::<M, T, S>))
            .route(
                "/api/v1/auth/oauth/github/link",
                post(github_link::<M, T, S>),
            );
    }
    r.with_state(OAuthState { session, clients })
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct OAuthCodeRequest {
    code: String,
    /// PKCE verifier for the challenge the front end sent to the provider.
    code_verifier: String,
    /// The redirect URI that started the flow; one of the configured ones.
    /// Absent means the first configured one.
    #[serde(default)]
    redirect_uri: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct SignInCodeRequest {
    code: String,
    /// PKCE verifier for the challenge the front end sent to the provider.
    code_verifier: String,
    /// The redirect URI that started the flow; one of the configured ones.
    /// Absent means the first configured one.
    #[serde(default)]
    redirect_uri: Option<String>,
    /// `ko` or `en`: the language of mail and push for a member created by
    /// this sign-in. Absent means `ko`; an existing member keeps theirs.
    #[serde(default)]
    locale: Option<String>,
}

impl SignInCodeRequest {
    /// The code to exchange, and the language.
    fn into_parts(self) -> (OAuthCodeRequest, Option<String>) {
        let code = OAuthCodeRequest {
            code: self.code,
            code_verifier: self.code_verifier,
            redirect_uri: self.redirect_uri,
        };
        (code, self.locale)
    }
}

/// A token endpoint's answer: the token, or an OAuth error (GitHub may send
/// one with status 200).
#[derive(Deserialize)]
struct ProviderTokens {
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct IdClaims {
    iss: String,
    aud: String,
    sub: String,
    exp: i64,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: Option<bool>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    picture: Option<String>,
}

/// Exchanges the code; 401 when the provider refuses it.
async fn exchange(
    http: &reqwest::Client,
    client: &Client,
    req: &OAuthCodeRequest,
) -> Result<ProviderTokens, Problem> {
    check_verifier(&req.code_verifier)?;
    let redirect_uri = client.redirect_uri(req.redirect_uri.as_deref())?;
    let form = [
        ("grant_type", "authorization_code"),
        ("code", req.code.as_str()),
        ("client_id", client.client_id.as_str()),
        ("client_secret", client.client_secret.expose().as_str()),
        ("redirect_uri", redirect_uri),
        ("code_verifier", req.code_verifier.as_str()),
    ];
    let res = http
        .post(&client.token_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&form)
        .send()
        .await
        .map_err(|e| Problem::internal(format!("token endpoint: {e}")))?;
    if res.status().is_client_error() {
        // Expired, reused or forged code, or a redirect_uri or code_verifier
        // that does not match the authorization request. The `error` code of
        // the answer (RFC 6749 section 5.2) tells which; `error_description`
        // is free text and stays out of the log.
        let status = res.status();
        let error = res
            .json::<ProviderTokens>()
            .await
            .ok()
            .and_then(|t| t.error)
            .unwrap_or_default();
        tracing::info!(%status, %error, %redirect_uri, "provider rejected the authorization code");
        return Err(Problem::unauthorized());
    }
    if !res.status().is_success() {
        return Err(Problem::internal(format!(
            "token endpoint returned {}",
            res.status()
        )));
    }
    let tokens: ProviderTokens = res
        .json()
        .await
        .map_err(|e| Problem::internal(format!("token response: {e}")))?;
    if let Some(error) = &tokens.error {
        tracing::info!(%error, "provider rejected the authorization code");
        return Err(Problem::unauthorized());
    }
    Ok(tokens)
}

/// RFC 7636 section 4.1: 43 to 128 unreserved characters.
fn check_verifier(verifier: &str) -> Result<(), Problem> {
    let ok = (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(Problem::bad_request(
            "codeVerifier must be a PKCE code verifier",
        ))
    }
}

fn check_claims(id_token: &str, issuers: &[&str], client_id: &str) -> Result<IdClaims, Problem> {
    let claims: IdClaims = dangerous::insecure_decode_claims(id_token)
        .map_err(|e| Problem::internal(format!("id token: {e}")))?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    if !issuers.contains(&claims.iss.as_str()) || claims.aud != client_id || claims.exp <= now {
        tracing::warn!(iss = %claims.iss, "id token failed the iss/aud/exp check");
        return Err(Problem::unauthorized());
    }
    Ok(claims)
}

/// 400 for a language no member can have.
fn check_locale<M: Members>(members: &M, locale: Option<&str>) -> Result<(), Problem> {
    match locale {
        Some(locale) if !members.accepts_locale(locale) => {
            Err(Problem::bad_request(format!("unknown locale {locale:?}")))
        }
        _ => Ok(()),
    }
}

async fn finish<M: Members, T: TokenIssuer, S: RefreshTokens + PendingLinks + MfaStore>(
    state: &OAuthState<M, T, S>,
    identity: ExternalIdentity,
    locale: Option<&str>,
) -> Result<Response, Problem> {
    let outcome = state
        .session
        .members
        .sign_in_external(identity.clone(), locale)
        .await
        .map_err(member_error)?;
    match outcome {
        ExternalSignIn::SignedIn(member) => state.session.first_factor(&member, None).await,
        ExternalSignIn::LinkRequired { member_id } => {
            let link = PendingLink {
                member_id,
                provider: identity.provider.to_string(),
                subject: identity.subject,
                email: identity.email,
                picture: identity.picture,
            };
            let token = state
                .session
                .store
                .save(&link)
                .await
                .map_err(Problem::internal)?;
            tracing::info!(
                provider = identity.provider,
                "sign-in needed to link a provider"
            );
            Ok(link_required(identity.provider, &token))
        }
    }
}

/// 409 with the token that links the identity at the next sign-in: an RFC
/// 9457 problem with `provider` and `linkToken` as extension members.
fn link_required(provider: &str, token: &str) -> Response {
    let body = LinkRequired {
        kind: "about:blank",
        title: "Conflict",
        status: 409,
        detail: "an account with this email already exists; sign in to it to link this provider",
        provider: provider.to_ascii_lowercase(),
        link_token: token.to_string(),
    };
    (
        StatusCode::CONFLICT,
        [
            (header::CONTENT_TYPE, "application/problem+json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Json(body),
    )
        .into_response()
}

/// The 409 body when a sign-in must come first.
#[derive(serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct LinkRequired {
    #[serde(rename = "type")]
    kind: &'static str,
    title: &'static str,
    status: u16,
    detail: &'static str,
    /// "google" or "github".
    provider: String,
    /// Send it with the password sign-in within ten minutes to link the provider.
    link_token: String,
}

async fn link<M: Members, T, S: SignInMethodHold>(
    state: &OAuthState<M, T, S>,
    member_id: &str,
    identity: ExternalIdentity,
) -> Result<Response, Problem> {
    // After the provider's answer, so a reset that began meanwhile still counts.
    if let Some(held) = held_after_reset(state.session.store.as_ref(), member_id).await? {
        return Ok(held);
    }
    let provider = identity.provider;
    state
        .session
        .members
        .link_external(member_id, identity)
        .await
        .map_err(link_error)?;
    tracing::info!(user_id = %member_id, provider, "provider linked");
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/oauth/google",
    operation_id = "sign_in_google",
    tag = "auth",
    description = "Signs in with a Google authorization code (PKCE). Present only when Google sign-in is enabled.",
    request_body = SignInCodeRequest,
    responses(
        (status = 200, description = "OK", body = crate::http::TokenResponse),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Code refused, or no verified email", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "An account holds the email: a withdrawn one (no linkToken), or one to sign in to with the linkToken to link Google", body = LinkRequired, content_type = "application/problem+json"),
    ),
)]
async fn google<M: Members, T: TokenIssuer, S: RefreshTokens + PendingLinks + MfaStore>(
    State(state): State<OAuthState<M, T, S>>,
    Json(req): Json<SignInCodeRequest>,
) -> Result<Response, Problem> {
    let (code, locale) = req.into_parts();
    check_locale(state.session.members.as_ref(), locale.as_deref())?;
    let identity = google_identity(&state.clients, &code).await?;
    finish(&state, identity, locale.as_deref()).await
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/oauth/google/link",
    operation_id = "link_google",
    tag = "auth",
    security(("bearer" = [])),
    description = "Links a Google account to the signed-in member. Present only when Google sign-in is enabled.",
    request_body = OAuthCodeRequest,
    responses(
        (status = 204, description = "Linked, or already linked to this member"),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Not signed in, code refused, or no verified email", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "Linked to another member, or another Google account is linked", body = Problem, content_type = "application/problem+json"),
        (status = 423, description = "the password was just reset; see Retry-After", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn google_link<M: Members, T, S: SignInMethodHold>(
    State(state): State<OAuthState<M, T, S>>,
    AuthUser(member_id): AuthUser,
    Json(req): Json<OAuthCodeRequest>,
) -> Result<Response, Problem> {
    let identity = google_identity(&state.clients, &req).await?;
    link(&state, &member_id, identity).await
}

async fn google_identity(
    clients: &OAuthClients,
    req: &OAuthCodeRequest,
) -> Result<ExternalIdentity, Problem> {
    let Some(g) = clients.google.clone() else {
        return Err(Problem::not_found());
    };
    let tokens = exchange(&clients.http, &g, req).await?;
    let id_token = tokens
        .id_token
        .ok_or_else(|| Problem::internal("token response has no id_token"))?;
    let claims = check_claims(&id_token, GOOGLE_ISSUERS, &g.client_id)?;
    // An unverified email is not trusted to identify anyone; a member needs one.
    let Some(email) = claims.email.filter(|_| claims.email_verified == Some(true)) else {
        tracing::info!("google shared no verified email");
        return Err(Problem::unauthorized());
    };
    Ok(ExternalIdentity {
        provider: "GOOGLE",
        subject: claims.sub,
        email,
        name: claims.name,
        picture: claims.picture,
    })
}

#[derive(Deserialize)]
struct GitHubUser {
    id: u64,
    login: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    avatar_url: Option<String>,
}

#[derive(Deserialize)]
struct GitHubEmail {
    email: String,
    primary: bool,
    verified: bool,
}

impl GitHub {
    /// `GET <api>/<path>` with the member's access token; 401 when GitHub
    /// refuses the token.
    async fn get<D: serde::de::DeserializeOwned>(
        &self,
        http: &reqwest::Client,
        path: &str,
        token: &str,
    ) -> Result<D, Problem> {
        let res = http
            .get(format!("{}{path}", self.api_url))
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
            .send()
            .await
            .map_err(|e| Problem::internal(format!("github {path}: {e}")))?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED {
            tracing::info!(path, "github refused the access token");
            return Err(Problem::unauthorized());
        }
        if !res.status().is_success() {
            return Err(Problem::internal(format!(
                "github {path} returned {}",
                res.status()
            )));
        }
        res.json()
            .await
            .map_err(|e| Problem::internal(format!("github {path}: {e}")))
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/oauth/github",
    operation_id = "sign_in_github",
    tag = "auth",
    description = "Signs in with a GitHub authorization code (PKCE, scope user:email). Present only when GitHub sign-in is enabled.",
    request_body = SignInCodeRequest,
    responses(
        (status = 200, description = "OK", body = crate::http::TokenResponse),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Code refused, or no verified primary email", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "An account holds the email: a withdrawn one (no linkToken), or one to sign in to with the linkToken to link GitHub", body = LinkRequired, content_type = "application/problem+json"),
    ),
)]
async fn github<M: Members, T: TokenIssuer, S: RefreshTokens + PendingLinks + MfaStore>(
    State(state): State<OAuthState<M, T, S>>,
    Json(req): Json<SignInCodeRequest>,
) -> Result<Response, Problem> {
    let (code, locale) = req.into_parts();
    check_locale(state.session.members.as_ref(), locale.as_deref())?;
    let identity = github_identity(&state.clients, &code).await?;
    finish(&state, identity, locale.as_deref()).await
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/oauth/github/link",
    operation_id = "link_github",
    tag = "auth",
    security(("bearer" = [])),
    description = "Links a GitHub account to the signed-in member. Present only when GitHub sign-in is enabled.",
    request_body = OAuthCodeRequest,
    responses(
        (status = 204, description = "Linked, or already linked to this member"),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Not signed in, code refused, or no verified primary email", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "Linked to another member, or another GitHub account is linked", body = Problem, content_type = "application/problem+json"),
        (status = 423, description = "the password was just reset; see Retry-After", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn github_link<M: Members, T, S: SignInMethodHold>(
    State(state): State<OAuthState<M, T, S>>,
    AuthUser(member_id): AuthUser,
    Json(req): Json<OAuthCodeRequest>,
) -> Result<Response, Problem> {
    let identity = github_identity(&state.clients, &req).await?;
    link(&state, &member_id, identity).await
}

async fn github_identity(
    clients: &OAuthClients,
    req: &OAuthCodeRequest,
) -> Result<ExternalIdentity, Problem> {
    let Some(h) = clients.github.clone() else {
        return Err(Problem::not_found());
    };
    let http = &clients.http;
    let tokens = exchange(http, &h.client, req).await?;
    let Some(token) = tokens.access_token.filter(|t| set(t)) else {
        tracing::info!("github answered without an access token");
        return Err(Problem::unauthorized());
    };
    let user: GitHubUser = h.get(http, "/user", &token).await?;
    let emails: Vec<GitHubEmail> = h.get(http, "/user/emails", &token).await?;
    // Only the primary address, and only once GitHub has verified it.
    let Some(email) = emails
        .into_iter()
        .find(|e| e.primary && e.verified)
        .map(|e| e.email)
    else {
        tracing::info!("github shared no verified primary email");
        return Err(Problem::unauthorized());
    };
    Ok(ExternalIdentity {
        provider: "GITHUB",
        // The numeric id: a login can be renamed and then taken by someone else.
        subject: user.id.to_string(),
        email,
        name: user.name.filter(|n| set(n)).or(Some(user.login)),
        picture: user.avatar_url,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::body::{Body, to_bytes};
    use axum::http::{HeaderMap, Request, StatusCode};
    use axum::routing::get;
    use jsonwebtoken::{DecodingKey, EncodingKey, Header, encode};
    use tower::ServiceExt;

    use super::*;
    use crate::http::tests::MemoryStore;
    use crate::port::{LinkError, Member, SignInMethods, VerifyError};
    use crate::token::JwtIssuer;
    use crate::token::tests::{config, member, verify};

    fn google_on() -> GoogleConfig {
        GoogleConfig {
            enabled: true,
            client_id: "gid".into(),
            client_secret: Some(Secret::new("gsecret".into())),
            redirect_uri: "https://app.example.com/cb".into(),
            token_url: None,
        }
    }

    fn github_on() -> GitHubConfig {
        GitHubConfig {
            enabled: true,
            client_id: "hid".into(),
            client_secret: Some(Secret::new("hsecret".into())),
            redirect_uri: "https://app.example.com/cb".into(),
            token_url: None,
            api_url: None,
        }
    }

    #[test]
    fn everything_off_by_default_needs_no_keys() {
        let clients = OAuthClients::from_config(&OAuthConfig::default()).unwrap();
        assert!(clients.enabled().is_empty());
    }

    #[test]
    fn enabled_providers_without_keys_fail_and_name_the_variables() {
        let cfg = OAuthConfig {
            google: GoogleConfig {
                enabled: true,
                client_id: "gid".into(),
                ..GoogleConfig::default()
            },
            ..OAuthConfig::default()
        };
        let err = OAuthClients::from_config(&cfg).err().unwrap().to_string();
        assert!(err.starts_with("auth.oauth.google is enabled"), "{err}");
        assert!(
            err.contains("APP__AUTH__OAUTH__GOOGLE__CLIENT_SECRET"),
            "{err}"
        );
        assert!(
            err.contains("APP__AUTH__OAUTH__GOOGLE__REDIRECT_URI"),
            "{err}"
        );
        assert!(!err.contains("CLIENT_ID"), "{err}");

        let cfg = OAuthConfig {
            github: GitHubConfig {
                enabled: true,
                ..GitHubConfig::default()
            },
            ..OAuthConfig::default()
        };
        let err = OAuthClients::from_config(&cfg).err().unwrap().to_string();
        for var in ["CLIENT_ID", "CLIENT_SECRET", "REDIRECT_URI"] {
            assert!(
                err.contains(&format!("APP__AUTH__OAUTH__GITHUB__{var}")),
                "{err}"
            );
        }
    }

    #[test]
    fn both_enabled_with_keys_is_ok() {
        let cfg = OAuthConfig {
            google: google_on(),
            github: github_on(),
        };
        assert_eq!(
            OAuthClients::from_config(&cfg).unwrap().enabled(),
            ["google", "github"]
        );
    }

    #[test]
    fn redirect_uri_is_the_default_or_an_allowed_one() {
        let client = client(
            "google",
            "gid",
            &Some(Secret::new("s".into())),
            " https://app.example.com/cb , app.example:/oauth ,",
            String::new(),
        )
        .unwrap();
        assert_eq!(
            client.redirect_uri(None).unwrap(),
            "https://app.example.com/cb"
        );
        assert_eq!(
            client.redirect_uri(Some("app.example:/oauth")).unwrap(),
            "app.example:/oauth"
        );
        // Exact match only: no prefix, no trailing slash, no other host.
        for other in [
            "https://app.example.com/cb/",
            "https://app.example.com",
            "https://evil.example/cb",
        ] {
            assert!(client.redirect_uri(Some(other)).is_err(), "{other}");
        }
    }

    #[test]
    fn a_blank_redirect_list_counts_as_unset() {
        let mut g = google_on();
        g.redirect_uri = " , ".into();
        let cfg = OAuthConfig {
            google: g,
            ..OAuthConfig::default()
        };
        let err = OAuthClients::from_config(&cfg).err().unwrap().to_string();
        assert!(
            err.contains("APP__AUTH__OAUTH__GOOGLE__REDIRECT_URI"),
            "{err}"
        );
    }

    /// Records sign-ins and returns the member id "m-1"; `taken` refuses the
    /// email, `unverified` holds it in an account that needs a sign-in first.
    #[derive(Default)]
    struct Accounts {
        seen: Mutex<Vec<ExternalIdentity>>,
        locales: Mutex<Vec<Option<String>>>,
        linked: Mutex<Vec<(String, ExternalIdentity)>>,
        taken: bool,
        unverified: bool,
        /// The member has TOTP on.
        totp: bool,
    }

    impl Members for Arc<Accounts> {
        async fn verify(&self, _: &str, _: &str) -> Result<Member, VerifyError> {
            Err(VerifyError::InvalidCredentials)
        }

        fn accepts_locale(&self, locale: &str) -> bool {
            matches!(locale, "ko" | "en")
        }

        async fn sign_in_external(
            &self,
            id: ExternalIdentity,
            locale: Option<&str>,
        ) -> Result<ExternalSignIn, VerifyError> {
            if self.taken {
                return Err(VerifyError::EmailTaken);
            }
            self.seen.lock().unwrap().push(id);
            self.locales.lock().unwrap().push(locale.map(Into::into));
            if self.unverified {
                return Ok(ExternalSignIn::LinkRequired {
                    member_id: "m-local".into(),
                });
            }
            Ok(ExternalSignIn::SignedIn(member("m-1")))
        }

        async fn link_external(
            &self,
            member_id: &str,
            id: ExternalIdentity,
        ) -> Result<(), LinkError> {
            self.linked.lock().unwrap().push((member_id.into(), id));
            Ok(())
        }

        async fn sign_in_methods(&self, _: &str) -> Result<Option<SignInMethods>, VerifyError> {
            Ok(None)
        }

        async fn unlink_external(&self, _: &str, _: &str) -> Result<(), LinkError> {
            Err(LinkError::NotLinked)
        }

        async fn active(&self, _: &str) -> Result<Option<Member>, VerifyError> {
            Ok(None)
        }

        async fn mfa_account(
            &self,
            _: &str,
        ) -> Result<Option<crate::port::MfaAccount>, VerifyError> {
            Ok(Some(crate::port::MfaAccount {
                email: None,
                totp: self.totp.then(|| crate::mfa::StoredTotp {
                    sealed: "sealed".to_string(),
                    key_version: 1,
                }),
                recovery_codes_left: 0,
            }))
        }

        async fn enable_totp(
            &self,
            _: &str,
            _: crate::mfa::StoredTotp,
            _: u64,
            _: Vec<String>,
        ) -> Result<bool, VerifyError> {
            Ok(false)
        }

        async fn disable_totp(&self, _: &str) -> Result<bool, VerifyError> {
            Ok(false)
        }

        async fn spend_totp_step(&self, _: &str, _: u64) -> Result<bool, VerifyError> {
            Ok(false)
        }

        async fn spend_recovery_code(&self, _: &str, _: &str) -> Result<bool, VerifyError> {
            Ok(false)
        }

        async fn replace_recovery_codes(
            &self,
            _: &str,
            _: Vec<String>,
        ) -> Result<bool, VerifyError> {
            Ok(false)
        }

        async fn password_matches(
            &self,
            _: &str,
            _: &str,
        ) -> Result<(), crate::port::PasswordChangeError> {
            unreachable!()
        }

        async fn change_password(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), crate::port::PasswordChangeError> {
            Err(crate::port::PasswordChangeError::NoPassword)
        }
    }

    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";

    fn id_token(iss: &str, aud: &str, exp_in: i64, verified: bool) -> String {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let claims = serde_json::json!({
            "iss": iss, "aud": aud, "sub": "provider-sub", "exp": now + exp_in,
            "email": "lee@example.com", "email_verified": verified, "name": "Lee",
        });
        encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(b"unchecked").unwrap(),
        )
        .unwrap()
    }

    /// Serves `app` on localhost and returns its address.
    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    /// A token endpoint that answers with `status` and `body`.
    async fn token_endpoint(status: StatusCode, body: serde_json::Value) -> String {
        let app = Router::new().route(
            "/token",
            post(move || {
                let body = body.clone();
                async move { (status, Json(body)) }
            }),
        );
        format!("{}/token", serve(app).await)
    }

    fn clients(cfg: &OAuthConfig) -> OAuthClients {
        let mut clients = OAuthClients::from_config(cfg).unwrap();
        clients.http = reqwest::Client::builder().no_proxy().build().unwrap();
        clients
    }

    async fn call(
        provider_name: &str,
        clients: OAuthClients,
        accounts: Arc<Accounts>,
        verifier: &str,
    ) -> axum::response::Response {
        call_as(provider_name, clients, accounts, verifier, None, None).await
    }

    /// Posts a code to the sign-in route, or to the link route as `member`.
    /// The member `u-reset` has just reset the password.
    async fn call_as(
        provider_name: &str,
        clients: OAuthClients,
        accounts: Arc<Accounts>,
        verifier: &str,
        member: Option<&str>,
        locale: Option<&str>,
    ) -> axum::response::Response {
        let store = Arc::new(MemoryStore::default());
        store.held.lock().unwrap().insert("u-reset".into());
        let session = Session::new(
            accounts,
            JwtIssuer::new(&config()).unwrap(),
            store,
            crate::mfa::Mfa::from_config(&crate::mfa::tests::config()).unwrap(),
        );
        let path = match member {
            Some(_) => format!("/api/v1/auth/oauth/{provider_name}/link"),
            None => format!("/api/v1/auth/oauth/{provider_name}"),
        };
        let mut body = serde_json::json!({ "code": "abc", "codeVerifier": verifier });
        if let Some(locale) = locale {
            body["locale"] = locale.into();
        }
        let mut req = Request::post(path).header("content-type", "application/json");
        if let Some(id) = member {
            req = req.header("x-user-id", id);
        }
        router(session, clients)
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    async fn call_google(token_url: String, accounts: Arc<Accounts>) -> axum::response::Response {
        let cfg = OAuthConfig {
            google: GoogleConfig {
                token_url: Some(token_url),
                ..google_on()
            },
            ..OAuthConfig::default()
        };
        call("google", clients(&cfg), accounts, VERIFIER).await
    }

    fn google_tokens(id_token: String) -> serde_json::Value {
        serde_json::json!({ "id_token": id_token })
    }

    #[tokio::test]
    async fn google_code_exchange_issues_our_token() {
        let accounts = Arc::new(Accounts::default());
        let url = token_endpoint(
            StatusCode::OK,
            google_tokens(id_token("https://accounts.google.com", "gid", 600, true)),
        )
        .await;
        let res = call_google(url, accounts.clone()).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 1 << 16).await.unwrap()).unwrap();
        let pem = include_str!("../testdata/jwt-test-public.pem");
        let key = DecodingKey::from_rsa_pem(pem.as_bytes()).unwrap();
        assert_eq!(verify(body["accessToken"].as_str().unwrap(), &key), "m-1");
        assert!(body["refreshToken"].is_string());

        let seen = accounts.seen.lock().unwrap();
        assert_eq!(seen[0].provider, "GOOGLE");
        assert_eq!(seen[0].subject, "provider-sub");
        assert_eq!(seen[0].email, "lee@example.com");
    }

    #[tokio::test]
    async fn a_sign_in_passes_the_language_on() {
        for (locale, passed) in [(Some("en"), Some("en".to_string())), (None, None)] {
            let accounts = Arc::new(Accounts::default());
            let url = token_endpoint(
                StatusCode::OK,
                google_tokens(id_token("https://accounts.google.com", "gid", 600, true)),
            )
            .await;
            let google = clients(&with_token_url(&url));
            let github = github_stub(
                github_token(),
                serde_json::json!({ "id": 1, "login": "octocat", "name": null }),
                serde_json::json!([
                    { "email": "octo@example.com", "primary": true, "verified": true },
                ]),
            )
            .await;
            for (provider, clients) in [("google", google), ("github", github)] {
                let res =
                    call_as(provider, clients, accounts.clone(), VERIFIER, None, locale).await;
                assert_eq!(res.status(), StatusCode::OK, "{provider} {locale:?}");
            }
            assert_eq!(*accounts.locales.lock().unwrap(), [passed.clone(), passed]);
        }
    }

    #[tokio::test]
    async fn an_unknown_language_is_refused_before_the_code_is_spent() {
        // Nothing listens there: an exchange would answer 500.
        let cfg = with_token_url("http://127.0.0.1:1/token");
        for provider in ["google", "github"] {
            let accounts = Arc::new(Accounts::default());
            let res = call_as(
                provider,
                clients(&cfg),
                accounts.clone(),
                VERIFIER,
                None,
                Some("fr"),
            )
            .await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{provider}");
            assert!(accounts.seen.lock().unwrap().is_empty());
        }
    }

    /// Both providers on, with their token endpoint at `url`.
    fn with_token_url(url: &str) -> OAuthConfig {
        OAuthConfig {
            google: GoogleConfig {
                token_url: Some(url.into()),
                ..google_on()
            },
            github: GitHubConfig {
                token_url: Some(url.into()),
                ..github_on()
            },
        }
    }

    #[tokio::test]
    async fn a_member_with_totp_gets_an_mfa_token_not_tokens() {
        let accounts = Arc::new(Accounts {
            totp: true,
            ..Accounts::default()
        });
        let url = token_endpoint(
            StatusCode::OK,
            google_tokens(id_token("https://accounts.google.com", "gid", 600, true)),
        )
        .await;
        let res = call_google(url, accounts).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 1 << 16).await.unwrap()).unwrap();
        assert!(body["mfaToken"].is_string());
        assert!(body.get("accessToken").is_none());
    }

    #[tokio::test]
    async fn an_unverified_google_email_is_401() {
        let accounts = Arc::new(Accounts::default());
        let url = token_endpoint(
            StatusCode::OK,
            google_tokens(id_token("https://accounts.google.com", "gid", 600, false)),
        )
        .await;
        assert_eq!(
            call_google(url, accounts.clone()).await.status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(accounts.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_email_held_by_another_account_is_409() {
        let accounts = Arc::new(Accounts {
            taken: true,
            ..Accounts::default()
        });
        let url = token_endpoint(
            StatusCode::OK,
            google_tokens(id_token("https://accounts.google.com", "gid", 600, true)),
        )
        .await;
        assert_eq!(
            call_google(url, accounts).await.status(),
            StatusCode::CONFLICT
        );
    }

    #[tokio::test]
    async fn an_unverified_account_gets_a_link_token_not_tokens() {
        let accounts = Arc::new(Accounts {
            unverified: true,
            ..Accounts::default()
        });
        let url = token_endpoint(
            StatusCode::OK,
            google_tokens(id_token("https://accounts.google.com", "gid", 600, true)),
        )
        .await;
        let res = call_google(url, accounts).await;
        assert_eq!(res.status(), StatusCode::CONFLICT);
        assert_eq!(res.headers()["content-type"], "application/problem+json");
        assert_eq!(res.headers()["cache-control"], "no-store");
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 1 << 16).await.unwrap()).unwrap();
        assert_eq!(body["status"], 409);
        assert_eq!(body["provider"], "google");
        assert!(body["linkToken"].as_str().is_some_and(|t| !t.is_empty()));
        assert!(body.get("accessToken").is_none());
    }

    #[tokio::test]
    async fn a_signed_in_member_links_a_provider() {
        let accounts = Arc::new(Accounts::default());
        let url = token_endpoint(
            StatusCode::OK,
            google_tokens(id_token("https://accounts.google.com", "gid", 600, true)),
        )
        .await;
        let cfg = OAuthConfig {
            google: GoogleConfig {
                token_url: Some(url),
                ..google_on()
            },
            ..OAuthConfig::default()
        };
        let res = call_as(
            "google",
            clients(&cfg),
            accounts.clone(),
            VERIFIER,
            None,
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK, "sign-in route still works");
        let res = call_as(
            "google",
            clients(&cfg),
            accounts.clone(),
            VERIFIER,
            Some("u-reset"),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::LOCKED);
        assert_eq!(res.headers()[header::RETRY_AFTER], "60");
        assert!(accounts.linked.lock().unwrap().is_empty());
        let res = call_as(
            "google",
            clients(&cfg),
            accounts.clone(),
            VERIFIER,
            Some("u-kim"),
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        let linked = accounts.linked.lock().unwrap();
        assert_eq!(linked[0].0, "u-kim");
        assert_eq!(linked[0].1.subject, "provider-sub");
    }

    #[tokio::test]
    async fn linking_needs_a_signed_in_member() {
        let accounts = Arc::new(Accounts::default());
        let cfg = OAuthConfig {
            github: github_on(),
            ..OAuthConfig::default()
        };
        let session = Session::new(
            accounts.clone(),
            JwtIssuer::new(&config()).unwrap(),
            Arc::new(MemoryStore::default()),
            crate::mfa::Mfa::from_config(&crate::mfa::tests::config()).unwrap(),
        );
        let res = router(session, clients(&cfg))
            .oneshot(
                Request::post("/api/v1/auth/oauth/github/link")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"code":"abc","codeVerifier":"{VERIFIER}"}}"#
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(accounts.linked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn id_token_for_another_client_or_expired_is_401() {
        for token in [
            id_token("https://accounts.google.com", "someone-else", 600, true),
            id_token("https://accounts.google.com", "gid", -10, true),
            id_token("https://evil.example.com", "gid", 600, true),
        ] {
            let accounts = Arc::new(Accounts::default());
            let url = token_endpoint(StatusCode::OK, google_tokens(token)).await;
            assert_eq!(
                call_google(url, accounts.clone()).await.status(),
                StatusCode::UNAUTHORIZED
            );
            assert!(accounts.seen.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_missing_or_malformed_pkce_verifier_never_reaches_the_provider() {
        let url = token_endpoint(
            StatusCode::OK,
            google_tokens(id_token("https://accounts.google.com", "gid", 600, true)),
        )
        .await;
        let cfg = OAuthConfig {
            google: GoogleConfig {
                token_url: Some(url),
                ..google_on()
            },
            github: github_on(),
        };
        let clients = clients(&cfg);
        for provider in ["google", "github"] {
            for verifier in ["", "short", &"x".repeat(129), &format!("{VERIFIER}!")] {
                let accounts = Arc::new(Accounts::default());
                let res = call(provider, clients.clone(), accounts.clone(), verifier).await;
                assert_eq!(
                    res.status(),
                    StatusCode::BAD_REQUEST,
                    "{provider} {verifier}"
                );
                assert!(accounts.seen.lock().unwrap().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn rejected_code_is_401() {
        let url = token_endpoint(StatusCode::BAD_REQUEST, serde_json::json!({})).await;
        let res = call_google(url, Arc::new(Accounts::default())).await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    /// A GitHub stand-in: the token endpoint answers `tokens`; the API checks
    /// the bearer token and answers `user` and `emails`.
    async fn github_stub(
        tokens: serde_json::Value,
        user: serde_json::Value,
        emails: serde_json::Value,
    ) -> OAuthClients {
        fn authorized(headers: &HeaderMap) -> bool {
            headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer gho_test")
                && headers.contains_key("user-agent")
        }
        let app = Router::new()
            .route(
                "/token",
                post(move || {
                    let tokens = tokens.clone();
                    async move { Json(tokens) }
                }),
            )
            .route(
                "/user",
                get(move |headers: HeaderMap| {
                    let user = user.clone();
                    async move {
                        if authorized(&headers) {
                            (StatusCode::OK, Json(user))
                        } else {
                            (StatusCode::UNAUTHORIZED, Json(serde_json::json!({})))
                        }
                    }
                }),
            )
            .route(
                "/user/emails",
                get(move |headers: HeaderMap| {
                    let emails = emails.clone();
                    async move {
                        if authorized(&headers) {
                            (StatusCode::OK, Json(emails))
                        } else {
                            (StatusCode::UNAUTHORIZED, Json(serde_json::json!({})))
                        }
                    }
                }),
            );
        let base = serve(app).await;
        let cfg = OAuthConfig {
            github: GitHubConfig {
                token_url: Some(format!("{base}/token")),
                api_url: Some(base),
                ..github_on()
            },
            ..OAuthConfig::default()
        };
        clients(&cfg)
    }

    fn github_token() -> serde_json::Value {
        serde_json::json!({ "access_token": "gho_test", "token_type": "bearer", "scope": "user:email" })
    }

    #[tokio::test]
    async fn github_signs_in_by_numeric_id_with_the_primary_verified_email() {
        let accounts = Arc::new(Accounts::default());
        let clients = github_stub(
            github_token(),
            serde_json::json!({ "id": 583231, "login": "octocat", "name": null, "avatar_url": "https://avatars.githubusercontent.com/u/583231?v=4" }),
            serde_json::json!([
                { "email": "old@example.com", "primary": false, "verified": true },
                { "email": "octo@example.com", "primary": true, "verified": true },
            ]),
        )
        .await;
        let res = call("github", clients, accounts.clone(), VERIFIER).await;
        assert_eq!(res.status(), StatusCode::OK);
        let seen = accounts.seen.lock().unwrap();
        assert_eq!(seen[0].provider, "GITHUB");
        assert_eq!(seen[0].subject, "583231");
        assert_eq!(seen[0].email, "octo@example.com");
        assert_eq!(
            seen[0].picture.as_deref(),
            Some("https://avatars.githubusercontent.com/u/583231?v=4")
        );
        assert_eq!(
            seen[0].name.as_deref(),
            Some("octocat"),
            "the login when no name"
        );
    }

    #[tokio::test]
    async fn github_without_a_verified_primary_email_is_401() {
        let accounts = Arc::new(Accounts::default());
        let clients = github_stub(
            github_token(),
            serde_json::json!({ "id": 1, "login": "kim", "name": "Kim" }),
            serde_json::json!([
                { "email": "kim@example.com", "primary": true, "verified": false },
                { "email": "other@example.com", "primary": false, "verified": true },
            ]),
        )
        .await;
        assert_eq!(
            call("github", clients, accounts.clone(), VERIFIER)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(accounts.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn github_refusing_the_code_or_the_token_is_401() {
        let refused_code = github_stub(
            serde_json::json!({ "error": "bad_verification_code" }),
            serde_json::json!({}),
            serde_json::json!([]),
        )
        .await;
        let refused_token = github_stub(
            serde_json::json!({ "access_token": "gho_other" }),
            serde_json::json!({ "id": 1, "login": "kim" }),
            serde_json::json!([]),
        )
        .await;
        let no_token = github_stub(
            serde_json::json!({ "access_token": " " }),
            serde_json::json!({}),
            serde_json::json!([]),
        )
        .await;
        for clients in [refused_code, refused_token, no_token] {
            let accounts = Arc::new(Accounts::default());
            let res = call("github", clients, accounts.clone(), VERIFIER).await;
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
            assert!(accounts.seen.lock().unwrap().is_empty());
        }
    }
}
