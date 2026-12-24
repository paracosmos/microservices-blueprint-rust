//! REST API, reached through the edge proxy.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | POST | /api/v1/users | public (sign-up) |
//! | GET | /api/v1/users/me | member |
//! | PATCH | /api/v1/users/me | member (nickname, language) |
//! | DELETE | /api/v1/users/me | member |
//! | POST | /api/v1/users/me/restore | member (withdrawn) |
//! | GET | /api/v1/users/me/notifications | member |
//! | POST | /api/v1/users/me/notifications/read | member |
//! | GET | /api/v1/terms | public (versions in effect) |
//! | GET | /api/v1/terms/{kind}/versions | public |
//! | GET | /api/v1/users/me/consents | member |
//! | POST | /api/v1/users/me/consents | member |
//! | GET | /api/v1/users/me/consents/history | member |

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use std::time::SystemTime;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use blueprint_core::query::{PageParams, PageResponse};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use user_application::photo::PhotoError;
use user_application::{
    AppError, Avatar, ConsentError, ConsentStatus, NOTIFICATION_LIMIT, NotificationRepository,
    NotificationService, PasswordHasher, TermsRepository, TermsService, UserRepository,
    UserService,
};
use user_auth::{RefreshTokens, SignInThrottle, ThrottleKey};

use crate::revoked::RedisRevokedMembers;
use user_domain::{ConsentRecord, Locale, Notification, Terms, User};

pub(crate) type SessionsFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
pub(crate) type LockFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send + 'a>>;

/// A member's sessions and access tokens: what withdrawal, restore, recovery
/// and a password reset change. Object-safe, so the handlers take it as `dyn`.
pub trait MemberSessions: Send + Sync {
    /// Ends every refresh session of the member.
    fn end_all<'a>(&'a self, member_id: &'a str) -> SessionsFuture<'a>;
    /// Makes board refuse the member's unexpired access tokens.
    fn revoke_access<'a>(&'a self, member_id: &'a str) -> SessionsFuture<'a>;
    /// Undoes [`MemberSessions::revoke_access`].
    fn reinstate_access<'a>(&'a self, member_id: &'a str) -> SessionsFuture<'a>;
    /// Keeps the member from adding a way to sign in while an access token
    /// issued before now can still be valid.
    fn hold_new_sign_in_methods<'a>(&'a self, member_id: &'a str) -> SessionsFuture<'a>;
    /// Forgets the failed sign-ins of an email, so a lockout ends.
    fn reset_sign_in_failures<'a>(&'a self, email: &'a str) -> SessionsFuture<'a>;
    /// Takes the lock that serializes the member's withdrawal, restore,
    /// recovery and password reset; `None` while another request holds it.
    fn lock<'a>(&'a self, member_id: &'a str) -> LockFuture<'a>;
    /// Releases a lock taken with [`MemberSessions::lock`].
    fn unlock<'a>(&'a self, member_id: &'a str, token: &'a str) -> SessionsFuture<'a>;
}

/// Runs `change` while no other withdrawal, restore, recovery or password
/// reset of the member runs: 409 while another request holds the lock, 503 when it cannot be taken.
pub(crate) async fn one_change_at_a_time<T>(
    sessions: &Arc<dyn MemberSessions>,
    member_id: &str,
    change: impl Future<Output = Result<T, Problem>>,
) -> Result<T, Problem> {
    let token = match sessions.lock(member_id).await {
        Ok(Some(token)) => token,
        Ok(None) => {
            return Err(Problem::new(
                StatusCode::CONFLICT,
                Some("another change to this account is in progress, try again".into()),
            ));
        }
        Err(e) => {
            tracing::error!(%member_id, error = %e, "account change refused; lock not taken");
            return Err(Problem::new(
                StatusCode::SERVICE_UNAVAILABLE,
                Some("the account could not be locked, try again".into()),
            ));
        }
    };
    let mut held = HeldLock {
        sessions: sessions.clone(),
        member_id: member_id.to_owned(),
        token: Some(token.clone()),
    };
    let result = change.await;
    unlock(sessions.as_ref(), member_id, &token).await;
    // Disarmed only now: a request dropped during the unlock still releases the lock.
    held.token = None;
    result
}

async fn unlock(sessions: &dyn MemberSessions, member_id: &str, token: &str) {
    if let Err(e) = sessions.unlock(member_id, token).await {
        tracing::warn!(%member_id, error = %e, "account lock not released; it expires on its own");
    }
}

/// Releases the lock in the background when the request is dropped mid-change.
struct HeldLock {
    sessions: Arc<dyn MemberSessions>,
    member_id: String,
    token: Option<String>,
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        let (Some(token), Ok(runtime)) = (self.token.take(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        let sessions = self.sessions.clone();
        let member_id = std::mem::take(&mut self.member_id);
        runtime.spawn(async move { unlock(sessions.as_ref(), &member_id, &token).await });
    }
}

/// The Redis session store and revocation list behind [`MemberSessions`].
pub struct RedisMemberSessions<S> {
    pub tokens: S,
    pub revoked: RedisRevokedMembers,
}

impl<S: RefreshTokens + SignInThrottle> MemberSessions for RedisMemberSessions<S> {
    fn end_all<'a>(&'a self, member_id: &'a str) -> SessionsFuture<'a> {
        Box::pin(async move {
            self.tokens
                .revoke_member(member_id)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn revoke_access<'a>(&'a self, member_id: &'a str) -> SessionsFuture<'a> {
        Box::pin(async move {
            self.revoked
                .revoke(member_id)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn reinstate_access<'a>(&'a self, member_id: &'a str) -> SessionsFuture<'a> {
        Box::pin(async move {
            self.revoked
                .reinstate(member_id)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn hold_new_sign_in_methods<'a>(&'a self, member_id: &'a str) -> SessionsFuture<'a> {
        Box::pin(async move {
            self.revoked
                .hold_sign_in_methods(member_id)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn reset_sign_in_failures<'a>(&'a self, email: &'a str) -> SessionsFuture<'a> {
        Box::pin(async move {
            self.tokens
                .reset(ThrottleKey::SignIn(email))
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn lock<'a>(&'a self, member_id: &'a str) -> LockFuture<'a> {
        Box::pin(async move {
            self.revoked
                .lock(member_id)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn unlock<'a>(&'a self, member_id: &'a str, token: &'a str) -> SessionsFuture<'a> {
        Box::pin(async move {
            self.revoked
                .unlock(member_id, token)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// Told about each password sign-up. Object-safe, like [`MemberSessions`].
pub trait SignUpMail: Send + Sync {
    /// Starts mailing the verification link and returns at once.
    fn signed_up(&self, member_id: &str);
}

pub struct HttpState<R, H, N, T> {
    pub users: Arc<UserService<R, H>>,
    pub notifications: Arc<NotificationService<N, R>>,
    pub terms: Arc<TermsService<T, R>>,
    /// How long a withdrawn member can still restore the account.
    pub retention: std::time::Duration,
    pub sessions: Arc<dyn MemberSessions>,
    pub sign_up_mail: Arc<dyn SignUpMail>,
}

impl<R, H, N, T> Clone for HttpState<R, H, N, T> {
    fn clone(&self) -> Self {
        Self {
            users: self.users.clone(),
            notifications: self.notifications.clone(),
            terms: self.terms.clone(),
            retention: self.retention,
            sessions: self.sessions.clone(),
            sign_up_mail: self.sign_up_mail.clone(),
        }
    }
}

pub fn router<R, H, N, T>(state: HttpState<R, H, N, T>) -> Router
where
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
    T: TermsRepository,
{
    Router::new()
        .route("/api/v1/users", post(sign_up::<R, H, N, T>))
        .route(
            "/api/v1/users/me",
            get(me::<R, H, N, T>)
                .patch(update_me::<R, H, N, T>)
                .delete(withdraw::<R, H, N, T>),
        )
        .route("/api/v1/users/me/restore", post(restore::<R, H, N, T>))
        .route(
            "/api/v1/users/me/notifications",
            get(notifications::<R, H, N, T>),
        )
        .route(
            "/api/v1/users/me/notifications/read",
            post(read_notifications::<R, H, N, T>),
        )
        .route("/api/v1/terms", get(terms_in_effect::<R, H, N, T>))
        .route(
            "/api/v1/terms/{kind}/versions",
            get(terms_versions::<R, H, N, T>),
        )
        .route(
            "/api/v1/users/me/consents",
            get(consents::<R, H, N, T>).post(answer_consents::<R, H, N, T>),
        )
        .route(
            "/api/v1/users/me/consents/history",
            get(consent_history::<R, H, N, T>),
        )
        .with_state(state)
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SignUpRequest {
    pub email: String,
    pub password: String,
    pub nickname: String,
    /// Ids of the terms versions the member agreed to; every required
    /// version in effect must be listed.
    #[serde(default)]
    pub agreed_terms_ids: Vec<String>,
    /// `ko` or `en`: the language of mail and push, and the one the terms
    /// were shown in. Absent means `ko`.
    #[serde(default)]
    pub locale: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMeRequest {
    /// 1 to 50 characters after trimming.
    #[serde(default)]
    pub nickname: Option<String>,
    /// `ko` or `en`: the language of mail and push.
    #[serde(default)]
    pub locale: Option<String>,
}

/// Language of the terms texts.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct LocaleParams {
    /// `ko` or `en`. A version without a translation, or no value, gives the
    /// original in `ko`.
    pub locale: Option<String>,
}

/// The default language when absent, a 400 when unknown.
fn locale_or_default(raw: Option<&str>) -> Result<Locale, Problem> {
    raw.map_or(Ok(Locale::default()), |raw| {
        Locale::parse(raw).map_err(|e| problem(e.into()))
    })
}

pub(crate) fn rfc3339(t: SystemTime) -> String {
    OffsetDateTime::from(t).format(&Rfc3339).unwrap_or_default()
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TermsResponse {
    pub id: String,
    pub kind: &'static str,
    pub version: String,
    /// Language of `title` and `content`.
    pub locale: &'static str,
    pub title: String,
    pub content: String,
    pub content_url: Option<String>,
    pub required: bool,
    pub effective_at: String,
}

impl From<Terms> for TermsResponse {
    fn from(t: Terms) -> Self {
        Self {
            id: t.id,
            kind: t.kind.as_str(),
            version: t.version,
            locale: t.locale.as_str(),
            title: t.title,
            content: t.content,
            content_url: t.content_url,
            required: t.required,
            effective_at: rfc3339(t.effective_at),
        }
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConsentStatusResponse {
    pub terms: TermsResponse,
    pub agreed: bool,
    /// Time of the latest answer; null if the member never answered.
    pub answered_at: Option<String>,
}

impl From<ConsentStatus> for ConsentStatusResponse {
    fn from(s: ConsentStatus) -> Self {
        Self {
            agreed: s.agreed(),
            answered_at: s.latest.map(|r| rfc3339(r.occurred_at)),
            terms: s.terms.into(),
        }
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConsentsResponse {
    pub items: Vec<ConsentStatusResponse>,
    /// Required versions in effect the member has not agreed to.
    pub pending_required: Vec<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConsentAnswer {
    pub terms_id: String,
    pub agreed: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ConsentAnswers {
    pub answers: Vec<ConsentAnswer>,
    /// `ko` or `en`: the language the terms were shown in. Absent means `ko`.
    #[serde(default)]
    pub locale: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConsentRecordResponse {
    pub terms_id: String,
    pub action: &'static str,
    pub occurred_at: String,
}

impl From<ConsentRecord> for ConsentRecordResponse {
    fn from(r: ConsentRecord) -> Self {
        Self {
            terms_id: r.terms_id,
            action: r.action.as_str(),
            occurred_at: rfc3339(r.occurred_at),
        }
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UserResponse {
    pub id: String,
    pub email: Option<String>,
    pub nickname: String,
    /// `ko` or `en`: the language of mail and push.
    pub locale: &'static str,
    /// The photo to show; null when the member has none.
    pub avatar: Option<AvatarResponse>,
}

/// A profile photo.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AvatarResponse {
    pub url: String,
    /// `upload`, `google` or `github`.
    pub source: String,
}

impl From<Avatar> for AvatarResponse {
    fn from(a: Avatar) -> Self {
        Self {
            url: a.url,
            source: a.source.as_str().to_ascii_lowercase(),
        }
    }
}

impl UserResponse {
    fn new(u: User, avatar: Option<Avatar>) -> Self {
        Self {
            id: u.id,
            email: u.email.map(|e| e.as_str().to_string()),
            nickname: u.nickname.as_str().to_string(),
            locale: u.locale.as_str(),
            avatar: avatar.map(Into::into),
        }
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NotificationResponse {
    pub id: String,
    pub kind: String,
    pub payload: serde_json::Value,
    /// RFC 3339.
    pub created_at: String,
    /// When the member first read it; null while unread.
    pub read_at: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ReadNotificationsRequest {
    /// 1 to 50 ids; ids that are unknown or already read are ignored.
    pub ids: Vec<String>,
}

impl From<Notification> for NotificationResponse {
    fn from(n: Notification) -> Self {
        Self {
            id: n.id,
            kind: n.kind,
            payload: serde_json::from_str(&n.payload_json).unwrap_or_default(),
            created_at: rfc3339(n.created_at),
            read_at: n.read_at.map(rfc3339),
        }
    }
}

pub fn problem(e: AppError) -> Problem {
    match e {
        AppError::Invalid(d) => Problem::bad_request(d.to_string()),
        // COMPROMISE: 409 tells the caller that the email is registered, so
        // that sign-up also works with mail off. OWASP's Authentication Cheat
        // Sheet answers the same way for new and taken emails. The edge limits
        // sign-ups per client address.
        AppError::EmailTaken => Problem::conflict("email already registered"),
        AppError::InvalidCredentials => Problem::unauthorized(),
        AppError::NotFound => Problem::not_found(),
        e @ AppError::Suspended => Problem::new(StatusCode::FORBIDDEN, Some(e.to_string())),
        AppError::Forbidden => Problem::new(StatusCode::FORBIDDEN, None),
        AppError::NoPassword => Problem::conflict("the account has no password"),
        e @ (AppError::IdentityTaken
        | AppError::ProviderInUse
        | AppError::LastSignInMethod
        | AppError::OwnAccount
        | AppError::AdminTarget
        | AppError::TermsVersionTaken
        | AppError::TermsTimeTaken
        | AppError::TranslationTaken) => Problem::conflict(e.to_string()),
        AppError::NotLinked => Problem::not_found(),
        AppError::Consent(c @ (ConsentError::RequiredWithdrawal | ConsentError::Concurrent)) => {
            Problem::conflict(c.to_string())
        }
        AppError::Consent(c) => Problem::bad_request(c.to_string()),
        AppError::InvalidQuery(m) => Problem::bad_request(m),
        AppError::InvalidRecovery => Problem::bad_request("invalid recovery request"),
        AppError::InvalidPasswordReset => Problem::bad_request("invalid password reset request"),
        e @ (AppError::PasswordChangedMeanwhile | AppError::LocalAlreadyLinked) => {
            Problem::conflict(e.to_string())
        }
        e @ (AppError::NoEmail | AppError::InvalidLocalLinkCode) => {
            Problem::bad_request(e.to_string())
        }
        e @ AppError::CodeCooldown => {
            Problem::new(StatusCode::TOO_MANY_REQUESTS, Some(e.to_string()))
        }
        e @ AppError::EmailAlreadyVerified => Problem::conflict(e.to_string()),
        e @ AppError::InvalidEmailVerification => Problem::bad_request(e.to_string()),
        e @ AppError::VerificationMailLimit { .. } => {
            Problem::new(StatusCode::TOO_MANY_REQUESTS, Some(e.to_string()))
        }
        AppError::Photo(e @ PhotoError::Format) => {
            Problem::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, Some(e.to_string()))
        }
        AppError::Photo(e) => Problem::bad_request(e.to_string()),
        e @ AppError::PhotoStorageOff => {
            Problem::new(StatusCode::SERVICE_UNAVAILABLE, Some(e.to_string()))
        }
        AppError::Unavailable(msg) => {
            tracing::error!(error = %msg, "a store does not answer");
            Problem::new(StatusCode::SERVICE_UNAVAILABLE, None)
        }
        AppError::Infra(msg) => Problem::internal(msg),
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/users",
    operation_id = "sign_up",
    tag = "users",
    request_body = SignUpRequest,
    responses(
        (status = 201, description = "Created", body = UserResponse),
        (status = 400, description = "invalid input, or a required terms version not agreed", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "email already registered", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn sign_up<
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
    T: TermsRepository,
>(
    State(state): State<HttpState<R, H, N, T>>,
    Json(req): Json<SignUpRequest>,
) -> Result<(StatusCode, Json<UserResponse>), Problem> {
    let locale = locale_or_default(req.locale.as_deref())?;
    let consents = state
        .terms
        .sign_up_consents(&req.agreed_terms_ids, locale)
        .await
        .map_err(problem)?;
    let user = state
        .users
        .sign_up(&req.email, &req.password, &req.nickname, locale, consents)
        .await
        .map_err(problem)?;
    tracing::info!(user_id = %user.id, "member signed up");
    state.sign_up_mail.signed_up(&user.id);
    Ok((StatusCode::CREATED, Json(UserResponse::new(user, None))))
}

#[utoipa::path(
    get,
    path = "/api/v1/users/me",
    operation_id = "get_me",
    tag = "users",
    security(("bearer" = [])),
    responses(
        (status = 200, description = "OK", body = UserResponse),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn me<R: UserRepository, H: PasswordHasher, N: NotificationRepository, T: TermsRepository>(
    State(state): State<HttpState<R, H, N, T>>,
    AuthUser(user_id): AuthUser,
) -> Result<Json<UserResponse>, Problem> {
    let user = state.users.me(&user_id).await.map_err(problem)?;
    let avatar = state.users.avatar(&user_id).await.map_err(problem)?;
    Ok(Json(UserResponse::new(user, avatar)))
}

#[utoipa::path(
    patch,
    path = "/api/v1/users/me",
    operation_id = "update_me",
    tag = "users",
    security(("bearer" = [])),
    description = "Changes the caller's nickname, language or both; at least one is required. Posts and comments show the nickname once board receives the change (eventual consistency).",
    request_body = UpdateMeRequest,
    responses(
        (status = 200, description = "OK", body = UserResponse),
        (status = 400, description = "invalid nickname, unknown locale, or neither given", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn update_me<
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
    T: TermsRepository,
>(
    State(state): State<HttpState<R, H, N, T>>,
    AuthUser(user_id): AuthUser,
    Json(req): Json<UpdateMeRequest>,
) -> Result<Json<UserResponse>, Problem> {
    let user = state
        .users
        .change_profile(&user_id, req.nickname.as_deref(), req.locale.as_deref())
        .await
        .map_err(problem)?;
    tracing::info!(%user_id, "member changed the profile");
    let avatar = state.users.avatar(&user_id).await.map_err(problem)?;
    Ok(Json(UserResponse::new(user, avatar)))
}

#[utoipa::path(
    delete,
    path = "/api/v1/users/me",
    operation_id = "withdraw",
    tag = "users",
    security(("bearer" = [])),
    description = "Withdraws the caller and ends every session; the account can be restored within the retention period.",
    responses(
        (status = 204, description = "No Content"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "another change to this account is in progress", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "access could not be revoked or the account could not be locked", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn withdraw<
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
    T: TermsRepository,
>(
    State(state): State<HttpState<R, H, N, T>>,
    AuthUser(user_id): AuthUser,
) -> Result<StatusCode, Problem> {
    one_change_at_a_time(&state.sessions, &user_id, async {
        // Revoked first: if Redis is down nothing changes and the client retries.
        if let Err(e) = state.sessions.revoke_access(&user_id).await {
            tracing::error!(%user_id, error = %e, "withdrawal refused; access not revoked");
            return Err(Problem::new(
                StatusCode::SERVICE_UNAVAILABLE,
                Some("access could not be revoked, try again".into()),
            ));
        }
        if let Err(e) = state.users.withdraw(&user_id).await {
            // Read again: the commit may have succeeded, or an administrator suspended the member just before.
            if matches!(e, AppError::Infra(_))
                && state.users.me(&user_id).await.is_ok_and(|m| !m.suspended)
                && let Err(e) = state.sessions.reinstate_access(&user_id).await
            {
                tracing::warn!(%user_id, error = %e, "withdrawal failed; writes refused until the revocation expires");
            }
            return Err(problem(e));
        }
        // Refresh already refuses a withdrawn member; restore ends sessions again.
        if let Err(e) = state.sessions.end_all(&user_id).await {
            tracing::warn!(%user_id, error = %e, "member withdrew; sessions not ended");
        }
        tracing::info!(%user_id, "member withdrew");
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Undoes the caller's withdrawal within the retention; 404 otherwise.
#[utoipa::path(
    post,
    path = "/api/v1/users/me/restore",
    operation_id = "restore_account",
    tag = "users",
    security(("bearer" = [])),
    responses(
        (status = 204, description = "No Content"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "not withdrawn, or past the retention period", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "another change to this account is in progress", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "sessions could not be ended or the account could not be locked", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn restore<
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
    T: TermsRepository,
>(
    State(state): State<HttpState<R, H, N, T>>,
    AuthUser(user_id): AuthUser,
) -> Result<StatusCode, Problem> {
    one_change_at_a_time(&state.sessions, &user_id, async {
        // Sessions from before the withdrawal must not come back with the account.
        if let Err(e) = state.sessions.end_all(&user_id).await {
            tracing::error!(%user_id, error = %e, "restore refused; sessions not ended");
            return Err(Problem::new(
                StatusCode::SERVICE_UNAVAILABLE,
                Some("sessions could not be ended, try again".into()),
            ));
        }
        state
            .users
            .restore(&user_id, state.retention)
            .await
            .map_err(problem)?;
        // Only after the restore: a failed one must leave the member revoked.
        if let Err(e) = state.sessions.reinstate_access(&user_id).await {
            tracing::warn!(%user_id, error = %e, "account restored; writes refused until the revocation expires");
        }
        tracing::info!(%user_id, "member restored the account");
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[utoipa::path(
    get,
    path = "/api/v1/users/me/notifications",
    operation_id = "list_notifications",
    tag = "users",
    security(("bearer" = [])),
    responses(
        (status = 200, description = "OK", body = Vec<NotificationResponse>),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn notifications<
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
    T: TermsRepository,
>(
    State(state): State<HttpState<R, H, N, T>>,
    AuthUser(user_id): AuthUser,
) -> Result<Json<Vec<NotificationResponse>>, Problem> {
    let list = state
        .notifications
        .latest(&user_id)
        .await
        .map_err(problem)?;
    Ok(Json(list.into_iter().map(Into::into).collect()))
}

#[utoipa::path(
    post,
    path = "/api/v1/users/me/notifications/read",
    operation_id = "read_notifications",
    tag = "users",
    security(("bearer" = [])),
    request_body = ReadNotificationsRequest,
    responses(
        (status = 204, description = "Marked as read"),
        (status = 400, description = "No ids, or more than 50", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn read_notifications<
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
    T: TermsRepository,
>(
    State(state): State<HttpState<R, H, N, T>>,
    AuthUser(user_id): AuthUser,
    Json(req): Json<ReadNotificationsRequest>,
) -> Result<StatusCode, Problem> {
    if !(1..=NOTIFICATION_LIMIT).contains(&req.ids.len()) {
        return Err(Problem::bad_request(format!(
            "ids must have 1 to {NOTIFICATION_LIMIT} items"
        )));
    }
    state
        .notifications
        .mark_read(&user_id, &req.ids)
        .await
        .map_err(problem)?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    path = "/api/v1/terms",
    operation_id = "list_terms_in_effect",
    tag = "terms",
    params(LocaleParams),
    responses(
        (status = 200, description = "terms versions in effect", body = Vec<TermsResponse>),
        (status = 400, description = "unknown language", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn terms_in_effect<
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
    T: TermsRepository,
>(
    State(state): State<HttpState<R, H, N, T>>,
    Query(params): Query<LocaleParams>,
) -> Result<Json<Vec<TermsResponse>>, Problem> {
    let locale = locale_or_default(params.locale.as_deref())?;
    let list = state.terms.in_effect(locale).await.map_err(problem)?;
    Ok(Json(list.into_iter().map(Into::into).collect()))
}

#[utoipa::path(
    get,
    path = "/api/v1/terms/{kind}/versions",
    operation_id = "list_terms_versions",
    tag = "terms",
    params(
        ("kind" = String, Path, description = "terms kind, such as service or privacy"),
        LocaleParams,
    ),
    responses(
        (status = 200, description = "OK", body = Vec<TermsResponse>),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn terms_versions<
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
    T: TermsRepository,
>(
    State(state): State<HttpState<R, H, N, T>>,
    Path(kind): Path<String>,
    Query(params): Query<LocaleParams>,
) -> Result<Json<Vec<TermsResponse>>, Problem> {
    let locale = locale_or_default(params.locale.as_deref())?;
    let list = state.terms.versions(&kind, locale).await.map_err(problem)?;
    Ok(Json(list.into_iter().map(Into::into).collect()))
}

#[utoipa::path(
    get,
    path = "/api/v1/users/me/consents",
    operation_id = "get_consents",
    tag = "terms",
    security(("bearer" = [])),
    params(LocaleParams),
    responses(
        (status = 200, description = "OK", body = ConsentsResponse),
        (status = 400, description = "unknown language", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "withdrawn member", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn consents<
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
    T: TermsRepository,
>(
    State(state): State<HttpState<R, H, N, T>>,
    AuthUser(user_id): AuthUser,
    Query(params): Query<LocaleParams>,
) -> Result<Json<ConsentsResponse>, Problem> {
    let locale = locale_or_default(params.locale.as_deref())?;
    let status = state
        .terms
        .status(&user_id, locale)
        .await
        .map_err(problem)?;
    Ok(Json(ConsentsResponse {
        items: status.items.into_iter().map(Into::into).collect(),
        pending_required: status.pending_required,
    }))
}

#[utoipa::path(
    post,
    path = "/api/v1/users/me/consents",
    operation_id = "answer_consents",
    tag = "terms",
    security(("bearer" = [])),
    request_body = ConsentAnswers,
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "a required consent cannot be withdrawn, or a concurrent answer", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "withdrawn member", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn answer_consents<
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
    T: TermsRepository,
>(
    State(state): State<HttpState<R, H, N, T>>,
    AuthUser(user_id): AuthUser,
    Json(req): Json<ConsentAnswers>,
) -> Result<StatusCode, Problem> {
    let locale = locale_or_default(req.locale.as_deref())?;
    let answers: Vec<(String, bool)> = req
        .answers
        .into_iter()
        .map(|a| (a.terms_id, a.agreed))
        .collect();
    state
        .terms
        .answer(&user_id, &answers, locale)
        .await
        .map_err(problem)?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    path = "/api/v1/users/me/consents/history",
    operation_id = "list_consent_history",
    tag = "terms",
    security(("bearer" = [])),
    params(PageParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<ConsentRecordResponse>),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "withdrawn member", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn consent_history<
    R: UserRepository,
    H: PasswordHasher,
    N: NotificationRepository,
    T: TermsRepository,
>(
    State(state): State<HttpState<R, H, N, T>>,
    AuthUser(user_id): AuthUser,
    Query(page): Query<PageParams>,
) -> Result<Json<PageResponse<ConsentRecordResponse>>, Problem> {
    let page = state
        .terms
        .history(&user_id, &page.try_into()?)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(page, Into::into)))
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(
    sign_up,
    me,
    update_me,
    withdraw,
    restore,
    notifications,
    read_notifications,
    terms_in_effect,
    terms_versions,
    consents,
    answer_consents,
    consent_history
))]
pub struct ApiDoc;

#[cfg(test)]
pub(crate) mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{
        SeaOrmNotificationRepository, SeaOrmTermsRepository, SeaOrmUserRepository, terms,
        terms_consents, terms_translations, testing,
    };
    use sea_orm::{
        ActiveModelTrait, ActiveValue::Set, DatabaseConnection, EntityTrait, QueryOrder,
    };

    async fn app() -> Router {
        app_on(testing::sqlite().await)
    }

    fn app_on(db: DatabaseConnection) -> Router {
        app_with(db, Arc::new(Sessions::default()))
    }

    fn app_with(db: DatabaseConnection, sessions: Arc<dyn MemberSessions>) -> Router {
        let users = SeaOrmUserRepository::new(db.clone());
        router(HttpState {
            users: Arc::new(UserService::new(users.clone(), Argon2Hasher)),
            notifications: Arc::new(NotificationService::new(
                SeaOrmNotificationRepository::new(db.clone()),
                users.clone(),
            )),
            terms: Arc::new(TermsService::new(SeaOrmTermsRepository::new(db), users)),
            retention: std::time::Duration::from_secs(30 * 86_400),
            sessions,
            sign_up_mail: Arc::new(NoMail),
        })
    }

    struct NoMail;

    impl SignUpMail for NoMail {
        fn signed_up(&self, _: &str) {}
    }

    /// Records whose sessions were ended and who is revoked; `down` makes
    /// every call fail.
    #[derive(Default)]
    pub(crate) struct Sessions {
        pub(crate) ended: std::sync::Mutex<Vec<String>>,
        pub(crate) revoked: std::sync::Mutex<Vec<String>>,
        pub(crate) down: bool,
        /// Another request holds the account lock.
        pub(crate) held: bool,
        /// The lock store does not answer.
        pub(crate) lock_down: bool,
        pub(crate) unlocked: std::sync::Mutex<Vec<String>>,
    }

    impl Sessions {
        fn record<'a>(&'a self, f: impl FnOnce() + Send + 'a) -> SessionsFuture<'a> {
            Box::pin(async move {
                if self.down {
                    return Err("store down".into());
                }
                f();
                Ok(())
            })
        }
    }

    impl MemberSessions for Sessions {
        fn end_all<'a>(&'a self, member_id: &'a str) -> SessionsFuture<'a> {
            self.record(move || self.ended.lock().unwrap().push(member_id.into()))
        }

        fn revoke_access<'a>(&'a self, member_id: &'a str) -> SessionsFuture<'a> {
            self.record(move || self.revoked.lock().unwrap().push(member_id.into()))
        }

        fn reinstate_access<'a>(&'a self, member_id: &'a str) -> SessionsFuture<'a> {
            self.record(move || self.revoked.lock().unwrap().retain(|m| m != member_id))
        }

        fn hold_new_sign_in_methods<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            self.record(|| {})
        }

        fn reset_sign_in_failures<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            self.record(|| {})
        }

        fn lock<'a>(&'a self, _member_id: &'a str) -> LockFuture<'a> {
            Box::pin(async move {
                if self.lock_down {
                    return Err("store down".into());
                }
                Ok((!self.held).then(|| "token".to_string()))
            })
        }

        fn unlock<'a>(&'a self, member_id: &'a str, _token: &'a str) -> SessionsFuture<'a> {
            Box::pin(async move {
                self.unlocked.lock().unwrap().push(member_id.into());
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn withdrawing_revokes_access_and_restoring_reinstates_it_once() {
        let db = testing::sqlite().await;
        let sessions = Arc::new(Sessions::default());
        let app = app_with(db.clone(), sessions.clone());
        let (status, body) = call(
            &app,
            json(
                "POST",
                "/api/v1/users",
                None,
                r#"{"email":"lee@example.com","password":"long-enough-passphrase","nickname":"lee"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let id = body["id"].as_str().unwrap().to_string();

        let down = app_with(
            db.clone(),
            Arc::new(Sessions {
                down: true,
                ..Sessions::default()
            }),
        );
        let withdraw = || json("DELETE", "/api/v1/users/me", Some(&id), "");
        let (status, _) = call(&down, withdraw()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let (status, _) = call(&app, json("GET", "/api/v1/users/me", Some(&id), "")).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a refused withdrawal changes nothing"
        );

        let (status, _) = call(&app, withdraw()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(*sessions.revoked.lock().unwrap(), vec![id.clone()]);
        let (status, _) = call(&app, json("GET", "/api/v1/users/me", Some(&id), "")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let down = app_with(
            db,
            Arc::new(Sessions {
                down: true,
                ..Sessions::default()
            }),
        );
        let restore = || json("POST", "/api/v1/users/me/restore", Some(&id), "");
        let (status, _) = call(&down, restore()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        let (status, _) = call(&app, restore()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(&app, json("GET", "/api/v1/users/me", Some(&id), "")).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call(&app, restore()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body["status"].is_number());
        assert_eq!(
            *sessions.ended.lock().unwrap(),
            vec![id.clone(), id.clone(), id]
        );
        assert!(
            sessions.revoked.lock().unwrap().is_empty(),
            "restore reinstates"
        );
    }

    #[tokio::test]
    async fn the_account_lock_is_refused_when_down_and_released_after_a_failure_or_a_drop() {
        let lock_down: Arc<dyn MemberSessions> = Arc::new(Sessions {
            lock_down: true,
            ..Sessions::default()
        });
        let refused = one_change_at_a_time(&lock_down, "m1", async { Ok(()) }).await;
        assert_eq!(refused.unwrap_err().status, 503);

        let sessions = Arc::new(Sessions::default());
        let dynamic: Arc<dyn MemberSessions> = sessions.clone();
        let failed: Result<(), Problem> = one_change_at_a_time(&dynamic, "m1", async {
            Err(Problem::new(StatusCode::SERVICE_UNAVAILABLE, None))
        })
        .await;
        assert!(failed.is_err());
        assert_eq!(*sessions.unlocked.lock().unwrap(), vec!["m1".to_string()]);

        let dropped = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            one_change_at_a_time(
                &dynamic,
                "m2",
                std::future::pending::<Result<(), Problem>>(),
            ),
        )
        .await;
        assert!(dropped.is_err());
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            *sessions.unlocked.lock().unwrap(),
            vec!["m1".to_string(), "m2".to_string()]
        );
    }

    #[tokio::test]
    async fn a_held_account_lock_refuses_withdrawal_and_restore_with_409() {
        let db = testing::sqlite().await;
        let app = app_with(db.clone(), Arc::new(Sessions::default()));
        let (_, body) = call(
            &app,
            json(
                "POST",
                "/api/v1/users",
                None,
                r#"{"email":"park@example.com","password":"long-enough-passphrase","nickname":"park"}"#,
            ),
        )
        .await;
        let id = body["id"].as_str().unwrap().to_string();
        let held = Arc::new(Sessions {
            held: true,
            ..Sessions::default()
        });
        let busy = app_with(db, held.clone());

        let (status, _) = call(&busy, json("DELETE", "/api/v1/users/me", Some(&id), "")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = call(
            &busy,
            json("POST", "/api/v1/users/me/restore", Some(&id), ""),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(held.revoked.lock().unwrap().is_empty());
        assert!(held.ended.lock().unwrap().is_empty());
        let (status, _) = call(&app, json("GET", "/api/v1/users/me", Some(&id), "")).await;
        assert_eq!(status, StatusCode::OK, "nothing changed");
    }

    #[tokio::test]
    async fn a_failed_withdrawal_reinstates_access_and_a_repeated_one_keeps_it_revoked() {
        use sea_orm::ConnectionTrait;
        let db = testing::sqlite().await;
        let sessions = Arc::new(Sessions::default());
        let app = app_with(db.clone(), sessions.clone());
        let (_, body) = call(
            &app,
            json(
                "POST",
                "/api/v1/users",
                None,
                r#"{"email":"kim@example.com","password":"long-enough-passphrase","nickname":"kim"}"#,
            ),
        )
        .await;
        let id = body["id"].as_str().unwrap().to_string();
        let withdraw = || json("DELETE", "/api/v1/users/me", Some(&id), "");

        let (status, _) = call(&app, withdraw()).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(&app, withdraw()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(
            sessions.revoked.lock().unwrap().contains(&id),
            "already withdrawn stays revoked"
        );

        sessions.revoked.lock().unwrap().clear();
        for (suspended_at, revoked) in [("NULL", false), ("CURRENT_TIMESTAMP", true)] {
            db.execute_unprepared(&format!(
                "DROP TRIGGER IF EXISTS no_update; \
                 UPDATE users SET deleted_at = NULL, suspended_at = {suspended_at}; \
                 CREATE TRIGGER no_update BEFORE UPDATE ON users \
                 BEGIN SELECT RAISE(ABORT, 'database failed'); END;"
            ))
            .await
            .unwrap();
            let (status, _) = call(&app, withdraw()).await;
            assert!(status.is_server_error());
            assert_eq!(
                sessions.revoked.lock().unwrap().contains(&id),
                revoked,
                "only a member still active gets access back"
            );
        }
    }

    async fn publish(db: &DatabaseConnection, id: &str, kind: &str, required: bool) {
        let now = blueprint_db::now();
        terms::ActiveModel {
            id: Set(id.into()),
            kind: Set(kind.into()),
            version: Set("1".into()),
            title: Set(kind.into()),
            content: Set("text".into()),
            content_url: Set(None),
            required: Set(required),
            effective_at: Set(now - time::Duration::days(1)),
            created_at: Set(now),
        }
        .insert(db)
        .await
        .unwrap();
    }

    pub(crate) async fn call(app: &Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    pub(crate) fn json(method: &str, uri: &str, user: Option<&str>, body: &str) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(id) = user {
            req = req.header("x-user-id", id);
        }
        req.body(Body::from(body.to_string())).unwrap()
    }

    #[tokio::test]
    async fn sign_up_records_consent_and_members_answer_optional_terms() {
        let db = testing::sqlite().await;
        publish(&db, "tos", "TOS", true).await;
        publish(&db, "mkt", "MARKETING", false).await;
        let app = app_on(db);

        let (status, body) = call(&app, json("GET", "/api/v1/terms", None, "")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_array().unwrap().len(), 2);
        let (status, _) = call(&app, json("GET", "/api/v1/terms/NOPE/versions", None, "")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let sign_up = |terms: &str| {
            json(
                "POST",
                "/api/v1/users",
                None,
                &format!(
                    r#"{{"email":"kim@example.com","password":"long-enough-passphrase","nickname":"kim","agreedTermsIds":{terms}}}"#
                ),
            )
        };
        let (status, body) = call(&app, sign_up(r#"["mkt"]"#)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = call(&app, sign_up(r#"["tos"]"#)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["id"].as_str().unwrap().to_string();

        let (_, body) = call(
            &app,
            json("GET", "/api/v1/users/me/consents", Some(&id), ""),
        )
        .await;
        assert_eq!(body["pendingRequired"], serde_json::json!([]));

        let answer = |terms: &str, agreed: bool| {
            json(
                "POST",
                "/api/v1/users/me/consents",
                Some(&id),
                &format!(r#"{{"answers":[{{"termsId":"{terms}","agreed":{agreed}}}]}}"#),
            )
        };
        assert_eq!(
            call(&app, answer("mkt", true)).await.0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            call(&app, answer("mkt", false)).await.0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            call(&app, answer("tos", false)).await.0,
            StatusCode::CONFLICT
        );

        let (status, body) = call(
            &app,
            json(
                "GET",
                "/api/v1/users/me/consents/history?size=2",
                Some(&id),
                "",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["totalElements"], 3);
        assert_eq!(body["items"][0]["termsId"], "mkt");
        assert_eq!(body["items"][0]["action"], "withdrawn");
        assert_eq!(body["items"][1]["action"], "agreed");
        let (status, _) = call(
            &app,
            json("GET", "/api/v1/users/me/consents/history", None, ""),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn terms_are_read_and_agreed_to_in_the_asked_language() {
        let db = testing::sqlite().await;
        publish(&db, "tos", "TOS", true).await;
        publish(&db, "mkt", "MARKETING", false).await;
        terms_translations::ActiveModel {
            terms_id: Set("tos".into()),
            locale: Set("en".into()),
            title: Set("Terms of Service".into()),
            content: Set("translated".into()),
            created_at: Set(blueprint_db::now()),
        }
        .insert(&db)
        .await
        .unwrap();
        let app = app_on(db.clone());

        let sign_up = r#"{"email":"kim@example.com","password":"long-enough-passphrase","nickname":"kim","agreedTermsIds":["tos"],"locale":"en"}"#;
        let (status, body) = call(&app, json("POST", "/api/v1/users", None, sign_up)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["id"].as_str().unwrap().to_string();
        let consents = "/api/v1/users/me/consents";

        for (path, user) in [
            ("/api/v1/terms", None),
            ("/api/v1/terms/TOS/versions", None),
            (consents, Some(id.as_str())),
        ] {
            let of_kind = |body: &serde_json::Value, kind: &str| {
                let list = body
                    .as_array()
                    .or_else(|| body["items"].as_array())
                    .unwrap();
                let terms = list.iter().map(|t| t.get("terms").unwrap_or(t).clone());
                terms.into_iter().find(|t| t["kind"] == kind)
            };
            let (_, body) = call(&app, json("GET", &format!("{path}?locale=en"), user, "")).await;
            let tos = of_kind(&body, "TOS").unwrap();
            assert_eq!(tos["locale"], "en", "{path}");
            assert_eq!(tos["title"], "Terms of Service", "{path}");
            assert_eq!(tos["content"], "translated", "{path}");
            if let Some(mkt) = of_kind(&body, "MARKETING") {
                assert_eq!(
                    (&mkt["locale"], &mkt["content"]),
                    (&"ko".into(), &"text".into())
                );
            }
            for query in ["", "?locale=ko"] {
                let (_, body) = call(&app, json("GET", &format!("{path}{query}"), user, "")).await;
                let tos = of_kind(&body, "TOS").unwrap();
                assert_eq!(
                    (&tos["locale"], &tos["content"]),
                    (&"ko".into(), &"text".into())
                );
            }
            let (status, _) = call(&app, json("GET", &format!("{path}?locale=fr"), user, "")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        }

        let answer = |agreed: bool, locale: &str| {
            let body = format!(r#"{{"answers":[{{"termsId":"mkt","agreed":{agreed}}}]{locale}}}"#);
            json("POST", consents, Some(&id), &body)
        };
        let (status, _) = call(&app, answer(true, r#","locale":"fr""#)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        for (agreed, locale) in [(true, r#","locale":"en""#), (false, "")] {
            let (status, _) = call(&app, answer(agreed, locale)).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        let entries = terms_consents::Entity::find()
            .order_by_asc(terms_consents::Column::Seq)
            .all(&db)
            .await
            .unwrap();
        let read_in: Vec<_> = entries
            .iter()
            .map(|e| (e.terms_id.as_str(), e.locale.as_deref()))
            .collect();
        // Marketing has no translation, so the original was read.
        assert_eq!(
            read_in,
            [
                ("tos", Some("en")),
                ("mkt", Some("ko")),
                ("mkt", Some("ko"))
            ]
        );
    }

    #[tokio::test]
    async fn a_member_reads_only_their_own_notifications() {
        let db = testing::sqlite().await;
        let app = app_on(db.clone());
        let mut members = Vec::new();
        for name in ["kim", "lee"] {
            let body = format!(
                r#"{{"email":"{name}@example.com","password":"long-enough-passphrase","nickname":"{name}"}}"#
            );
            let (_, body) = call(&app, json("POST", "/api/v1/users", None, &body)).await;
            members.push(body["id"].as_str().unwrap().to_string());
        }
        SeaOrmNotificationRepository::new(db)
            .insert_if_absent(Notification {
                id: "n1".into(),
                user_id: members[0].clone(),
                kind: "COMMENT_ON_POST".into(),
                payload_json: r#"{"postId":"p1","commentId":"c1"}"#.into(),
                created_at: std::time::UNIX_EPOCH,
                read_at: None,
            })
            .await
            .unwrap();
        const LIST: &str = "/api/v1/users/me/notifications";
        const READ: &str = "/api/v1/users/me/notifications/read";
        let ids = |n: usize| serde_json::json!({ "ids": vec!["n1"; n] }).to_string();

        for (user, body, want, read) in [
            (None, ids(1), StatusCode::UNAUTHORIZED, false),
            (Some(&members[0]), ids(0), StatusCode::BAD_REQUEST, false),
            (Some(&members[0]), ids(51), StatusCode::BAD_REQUEST, false),
            (Some(&members[1]), ids(1), StatusCode::NO_CONTENT, false),
            (Some(&members[0]), ids(50), StatusCode::NO_CONTENT, true),
        ] {
            let user = user.map(String::as_str);
            let (status, _) = call(&app, json("POST", READ, user, &body)).await;
            assert_eq!(status, want, "as {user:?}: {body}");
            let (_, list) = call(&app, json("GET", LIST, Some(&members[0]), "")).await;
            assert_eq!(list[0]["readAt"].is_string(), read, "{list}");
            assert_eq!(list[0]["createdAt"], "1970-01-01T00:00:00Z");
            let (_, other) = call(&app, json("GET", LIST, Some(&members[1]), "")).await;
            assert_eq!(other, serde_json::json!([]));
        }
    }

    #[tokio::test]
    async fn sign_up_then_me_and_change_the_nickname() {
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
            .clone()
            .oneshot(
                Request::patch("/api/v1/users/me")
                    .header("x-user-id", &id)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"nickname":" lee "}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 1 << 16).await.unwrap()).unwrap();
        assert_eq!(body["nickname"], "lee");

        let res = app
            .clone()
            .oneshot(
                Request::patch("/api/v1/users/me")
                    .header("x-user-id", &id)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"nickname":"  "}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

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

    #[tokio::test]
    async fn the_language_is_optional_known_and_changes_without_the_nickname() {
        let app = app().await;
        let sign_up = |email: &str, extra: &str| {
            Request::post("/api/v1/users")
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"email":"{email}","password":"long-enough-passphrase","nickname":"kim"{extra}}}"#
                )))
                .unwrap()
        };
        let (status, plain) = call(&app, sign_up("kim@example.com", "")).await;
        assert_eq!(
            (status, &plain["locale"]),
            (StatusCode::CREATED, &"ko".into())
        );
        let (status, english) = call(&app, sign_up("lee@example.com", r#","locale":"en""#)).await;
        assert_eq!(
            (status, &english["locale"]),
            (StatusCode::CREATED, &"en".into())
        );
        let (status, _) = call(&app, sign_up("park@example.com", r#","locale":"fr""#)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let id = plain["id"].as_str().unwrap();
        for (body, status) in [
            (r#"{"locale":"en"}"#, StatusCode::OK),
            (r#"{"locale":"fr"}"#, StatusCode::BAD_REQUEST),
            ("{}", StatusCode::BAD_REQUEST),
        ] {
            let req = Request::patch("/api/v1/users/me")
                .header("x-user-id", id)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            assert_eq!(call(&app, req).await.0, status, "{body}");
        }
        let me = Request::get("/api/v1/users/me")
            .header("x-user-id", id)
            .body(Body::empty())
            .unwrap();
        let (_, me) = call(&app, me).await;
        assert_eq!(
            (&me["nickname"], &me["locale"]),
            (&"kim".into(), &"en".into())
        );
    }
}
