//! Email verification REST API, for the signed-in member.
//!
//! | Method | Path | Answer |
//! | --- | --- | --- |
//! | POST | /api/v1/users/me/email-verification | 202, a new link is mailed |
//! | POST | /api/v1/users/me/email-verification/confirm | 204, or the same 400 for every unusable token |

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use serde::Deserialize;
use tokio::sync::Semaphore;
use user_application::{
    AppError, EmailVerificationService, Mailer, UserRepository, VerificationTokens,
};

use crate::http::{SignUpMail, problem};

pub struct EmailVerificationState<R, K, M> {
    pub verification: Arc<EmailVerificationService<R, K, M>>,
    /// Not the one of account recovery and password reset: sign-ups and
    /// resends must not crowd out their codes.
    pub pending: Arc<Semaphore>,
}

impl<R, K, M> Clone for EmailVerificationState<R, K, M> {
    fn clone(&self) -> Self {
        Self {
            verification: self.verification.clone(),
            pending: self.pending.clone(),
        }
    }
}

pub fn router<R, K, M>(state: EmailVerificationState<R, K, M>) -> Router
where
    R: UserRepository,
    K: VerificationTokens,
    M: Mailer,
{
    Router::new()
        .route(
            "/api/v1/users/me/email-verification",
            post(resend::<R, K, M>),
        )
        .route(
            "/api/v1/users/me/email-verification/confirm",
            post(confirm::<R, K, M>),
        )
        .with_state(state)
}

impl<R: UserRepository, K: VerificationTokens, M: Mailer> SignUpMail
    for EmailVerificationState<R, K, M>
{
    fn signed_up(&self, member_id: &str) {
        let Ok(permit) = self.pending.clone().try_acquire_owned() else {
            tracing::warn!(%member_id, "too many mails in flight; verification mail dropped");
            return;
        };
        let verification = self.verification.clone();
        let member_id = member_id.to_string();
        // COMPROMISE: a send still running at shutdown is dropped; the member asks again.
        tokio::spawn(async move {
            let sent = async {
                let mail = verification.prepare(&member_id).await?;
                verification.send(&mail).await
            };
            match sent.await {
                Ok(()) => {}
                Err(e @ AppError::VerificationMailLimit { .. }) => {
                    tracing::warn!(%member_id, error = %e, "sign-up verification mail not sent");
                }
                Err(e) => {
                    tracing::error!(%member_id, error = %e, "sign-up verification mail not sent");
                }
            }
            drop(permit);
        });
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/users/me/email-verification",
    operation_id = "resend_email_verification",
    tag = "users",
    security(("bearer" = [])),
    description = "Mails the caller a new verification link. Sign-up mails the first one, so asking right after it answers 429.",
    responses(
        (status = 202, description = "Accepted"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "withdrawn member", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "the email is already verified", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "too soon after the last mail, or a daily limit is reached; see Retry-After", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the limits could not be checked, or too many mails are being sent", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn resend<R: UserRepository, K: VerificationTokens, M: Mailer>(
    State(state): State<EmailVerificationState<R, K, M>>,
    AuthUser(member_id): AuthUser,
) -> Result<Response, Problem> {
    // Before the limits: a mail that cannot go out must not count.
    let Ok(permit) = state.pending.try_acquire_owned() else {
        return Err(Problem::new(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("too many mails are being sent, try again".into()),
        ));
    };
    let mail = match state.verification.prepare(&member_id).await {
        Ok(mail) => mail,
        Err(e @ AppError::VerificationMailLimit { retry_after_secs }) => {
            let mut res = problem(e).into_response();
            res.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(retry_after_secs));
            return Ok(res);
        }
        Err(e) => return Err(problem(e)),
    };
    tokio::spawn(async move {
        if let Err(e) = state.verification.send(&mail).await {
            tracing::error!(%member_id, error = %e, "verification mail not sent");
        }
        drop(permit);
    });
    Ok(StatusCode::ACCEPTED.into_response())
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct EmailVerificationConfirm {
    /// The token in the mailed link.
    pub token: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/users/me/email-verification/confirm",
    operation_id = "confirm_email_verification",
    tag = "users",
    security(("bearer" = [])),
    description = "Marks the caller's email verified. The token works only for the member it was mailed to; a member already verified gets 204 with any token.",
    request_body = EmailVerificationConfirm,
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "unknown or expired token, another member's token, or a withdrawn member", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the token could not be read", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn confirm<R: UserRepository, K: VerificationTokens, M: Mailer>(
    State(state): State<EmailVerificationState<R, K, M>>,
    AuthUser(member_id): AuthUser,
    Json(req): Json<EmailVerificationConfirm>,
) -> Result<StatusCode, Problem> {
    let used = state
        .verification
        .confirm(&member_id, &req.token)
        .await
        .map_err(problem)?;
    if used {
        tracing::info!(%member_id, "email verified");
        if let Err(e) = state.verification.spend(&req.token).await {
            tracing::warn!(%member_id, error = %e, "email verified; token not dropped");
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(resend, confirm))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use sea_orm::{ConnectionTrait, DatabaseConnection};
    use tower::ServiceExt;
    use user_application::{
        CommentNotice, InfraError, NotificationService, TermsService, TokenIssue, UserService,
    };
    use user_domain::{Email, Locale};

    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{
        SeaOrmNotificationRepository, SeaOrmTermsRepository, SeaOrmUserRepository, testing,
    };
    use crate::http::{HttpState, LockFuture, MemberSessions, SessionsFuture};

    /// The token store and the mailer. A member gets one token until `asked`
    /// is cleared; the call named in `fail` does not answer.
    #[derive(Default)]
    struct World {
        tokens: Mutex<HashMap<String, String>>,
        asked: Mutex<Vec<String>>,
        mails: Mutex<Vec<(String, String)>>,
        fail: Mutex<&'static str>,
    }

    impl World {
        fn call(&self, name: &str) -> Result<(), InfraError> {
            if *self.fail.lock().unwrap() == name {
                return Err(InfraError("store down".into()));
            }
            Ok(())
        }

        fn fails(&self, name: &'static str) {
            *self.fail.lock().unwrap() = name;
        }
    }

    #[derive(Clone)]
    struct Ports(Arc<World>);

    impl VerificationTokens for Ports {
        async fn issue(&self, member_id: &str) -> Result<TokenIssue, InfraError> {
            self.0.call("issue")?;
            let mut asked = self.0.asked.lock().unwrap();
            if asked.iter().any(|m| m == member_id) {
                return Ok(TokenIssue::Wait {
                    retry_after_secs: 42,
                });
            }
            asked.push(member_id.into());
            let mut tokens = self.0.tokens.lock().unwrap();
            let token = format!("t{}", asked.len());
            tokens.insert(token.clone(), member_id.into());
            Ok(TokenIssue::Issued(token))
        }

        async fn owner(&self, token: &str) -> Result<Option<String>, InfraError> {
            self.0.call("owner")?;
            Ok(self.0.tokens.lock().unwrap().get(token).cloned())
        }

        async fn drop_token(&self, token: &str) -> Result<(), InfraError> {
            self.0.call("drop")?;
            self.0.tokens.lock().unwrap().remove(token);
            Ok(())
        }
    }

    impl Mailer for Ports {
        async fn send_recovery_code(
            &self,
            _: &Email,
            _: Locale,
            _: &str,
        ) -> Result<(), InfraError> {
            unreachable!()
        }

        async fn send_password_reset_code(
            &self,
            _: &Email,
            _: Locale,
            _: &str,
        ) -> Result<(), InfraError> {
            unreachable!()
        }

        async fn send_password_changed(&self, _: &Email, _: Locale) -> Result<(), InfraError> {
            unreachable!()
        }

        async fn send_local_link_code(
            &self,
            _: &Email,
            _: Locale,
            _: &str,
        ) -> Result<(), InfraError> {
            unreachable!()
        }

        async fn send_local_linked(&self, _: &Email, _: Locale) -> Result<(), InfraError> {
            unreachable!()
        }

        async fn send_email_verification(
            &self,
            to: &Email,
            _: Locale,
            link: &str,
        ) -> Result<(), InfraError> {
            self.0.call("mail")?;
            let mail = (to.as_str().to_string(), link.to_string());
            self.0.mails.lock().unwrap().push(mail);
            Ok(())
        }

        async fn send_comment_notice(
            &self,
            _: &Email,
            _: Locale,
            _: &CommentNotice,
        ) -> Result<(), InfraError> {
            unreachable!()
        }
    }

    /// Sign-up changes no session.
    struct NoSessions;

    impl MemberSessions for NoSessions {
        fn end_all<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            unreachable!()
        }

        fn revoke_access<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            unreachable!()
        }

        fn reinstate_access<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            unreachable!()
        }

        fn hold_new_sign_in_methods<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            unreachable!()
        }

        fn reset_sign_in_failures<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            unreachable!()
        }

        fn lock<'a>(&'a self, _: &'a str) -> LockFuture<'a> {
            unreachable!()
        }

        fn unlock<'a>(&'a self, _: &'a str, _: &'a str) -> SessionsFuture<'a> {
            unreachable!()
        }
    }

    const RESEND: &str = "/api/v1/users/me/email-verification";
    const CONFIRM: &str = "/api/v1/users/me/email-verification/confirm";

    struct Answer {
        status: u16,
        retry_after: Option<String>,
        body: serde_json::Value,
    }

    struct Fixture {
        app: Router,
        world: Arc<World>,
        users: Arc<UserService<SeaOrmUserRepository, Argon2Hasher>>,
        db: DatabaseConnection,
        pending: Arc<Semaphore>,
    }

    impl Fixture {
        async fn new() -> Self {
            let db = testing::sqlite().await;
            let world = Arc::new(World::default());
            let repo = SeaOrmUserRepository::new(db.clone());
            let users = Arc::new(UserService::new(repo.clone(), Argon2Hasher));
            let pending = Arc::new(Semaphore::new(1));
            let state = EmailVerificationState {
                verification: Arc::new(EmailVerificationService::new(
                    repo.clone(),
                    Ports(world.clone()),
                    Ports(world.clone()),
                    "https://web.example/",
                )),
                pending: pending.clone(),
            };
            let app = crate::http::router(HttpState {
                users: users.clone(),
                notifications: Arc::new(NotificationService::new(
                    SeaOrmNotificationRepository::new(db.clone()),
                    repo.clone(),
                )),
                terms: Arc::new(TermsService::new(
                    SeaOrmTermsRepository::new(db.clone()),
                    repo,
                )),
                retention: Duration::from_secs(86_400),
                sessions: Arc::new(NoSessions),
                sign_up_mail: Arc::new(state.clone()),
            })
            .merge(router(state));
            Self {
                app,
                world,
                users,
                db,
                pending,
            }
        }

        async fn post(&self, path: &str, member: Option<&str>, body: serde_json::Value) -> Answer {
            let mut req = Request::post(path).header("content-type", "application/json");
            if let Some(id) = member {
                req = req.header("x-user-id", id);
            }
            let req = req.body(Body::from(body.to_string())).unwrap();
            let res = self.app.clone().oneshot(req).await.unwrap();
            let status = res.status().as_u16();
            let retry_after = res
                .headers()
                .get(header::RETRY_AFTER)
                .map(|v| v.to_str().unwrap().to_string());
            let bytes = to_bytes(res.into_body(), 1 << 16).await.unwrap();
            Answer {
                status,
                retry_after,
                body: serde_json::from_slice(&bytes).unwrap_or_default(),
            }
        }

        /// Signs up `{name}@example.com` and returns the member id.
        async fn sign_up(&self, name: &str) -> String {
            let body = serde_json::json!({
                "email": format!("{name}@example.com"),
                "password": uuid::Uuid::now_v7(),
                "nickname": name,
            });
            let res = self.post("/api/v1/users", None, body).await;
            assert_eq!(res.status, 201);
            res.body["id"].as_str().unwrap().to_string()
        }

        async fn resend(&self, member: &str) -> (u16, Option<String>) {
            let res = self.post(RESEND, Some(member), serde_json::json!({})).await;
            (res.status, res.retry_after)
        }

        async fn confirm(&self, member: &str, token: &str) -> (u16, serde_json::Value) {
            let body = serde_json::json!({ "token": token });
            let res = self.post(CONFIRM, Some(member), body).await;
            (res.status, res.body)
        }

        async fn verified(&self, member: &str) -> bool {
            let methods = self.users.sign_in_methods(member).await.unwrap();
            methods.email_verified
        }

        /// Waits until the background send gives its permit back.
        async fn settle(&self) {
            let permit = tokio::time::timeout(Duration::from_secs(5), self.pending.acquire())
                .await
                .expect("background work finishes");
            drop(permit.unwrap());
        }

        /// The mails since the last call.
        async fn mails(&self) -> Vec<(String, String)> {
            self.settle().await;
            std::mem::take(&mut *self.world.mails.lock().unwrap())
        }
    }

    #[tokio::test]
    async fn a_password_sign_up_mails_one_link_that_its_member_confirms() {
        let f = Fixture::new().await;
        let kim = f.sign_up("kim").await;
        let link = "https://web.example/verify-email#token=t1".to_string();
        assert_eq!(f.mails().await, [("kim@example.com".to_string(), link)]);
        assert_eq!(f.resend(&kim).await, (429, Some("42".into())));
        assert!(!f.verified(&kim).await);

        assert_eq!(f.confirm(&kim, "t1").await.0, 204);
        assert!(f.verified(&kim).await);
        assert!(f.world.tokens.lock().unwrap().is_empty(), "spent");
        assert_eq!(f.confirm(&kim, "any").await.0, 204, "already verified");
    }

    #[tokio::test]
    async fn a_provider_sign_up_needs_no_mail() {
        let f = Fixture::new().await;
        let lee = f
            .users
            .sign_in_oauth("GOOGLE", "g-1", "lee@example.com", Some("lee"), Locale::Ko)
            .await
            .unwrap()
            .signed_in()
            .unwrap();
        assert_eq!(f.resend(&lee.id).await, (409, None));
        assert!(f.mails().await.is_empty());
        assert!(f.world.asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn sign_up_succeeds_whatever_happens_to_the_mail() {
        let f = Fixture::new().await;
        for (name, down) in [("a", "issue"), ("b", "mail")] {
            f.world.fails(down);
            f.sign_up(name).await;
            f.settle().await;
        }
        f.world.fails("");

        let busy = f.pending.clone().acquire_owned().await.unwrap();
        let c = f.sign_up("c").await;
        assert_eq!(f.resend(&c).await.0, 503, "refused, not dropped");
        drop(busy);
        assert!(f.mails().await.is_empty());
        assert_eq!(f.resend(&c).await.0, 202, "neither one counted");
        assert_eq!(f.mails().await.len(), 1);
    }

    #[tokio::test]
    async fn a_resend_refuses_the_account_before_it_counts() {
        let f = Fixture::new().await;
        let kim = f.sign_up("kim").await;
        f.settle().await;
        let lee = f.sign_up("lee").await;
        f.settle().await;
        assert_eq!(f.confirm(&kim, "t1").await.0, 204);
        f.users.withdraw(&lee).await.unwrap();
        // Both are within the limit of the sign-up mail, which would be 429.
        assert_eq!(f.resend(&kim).await, (409, None));
        assert_eq!(f.resend(&lee).await, (404, None));
        let signed_out = f.post(RESEND, None, serde_json::json!({})).await;
        assert_eq!(signed_out.status, 401);
    }

    #[tokio::test]
    async fn a_resend_mails_again_unless_the_limits_cannot_be_checked() {
        let f = Fixture::new().await;
        let kim = f.sign_up("kim").await;
        f.mails().await;
        f.world.asked.lock().unwrap().clear();
        f.world.fails("issue");
        assert_eq!(f.resend(&kim).await.0, 503);
        f.world.fails("");
        assert_eq!(f.resend(&kim).await, (202, None));
        assert_eq!(f.mails().await.len(), 1);
    }

    #[tokio::test]
    async fn every_unusable_token_answers_the_same_400_and_verifies_no_one() {
        let f = Fixture::new().await;
        let kim = f.sign_up("kim").await;
        f.settle().await;
        let eve = f.sign_up("eve").await;
        f.settle().await;
        let unknown = f.confirm(&kim, "nope").await;
        assert_eq!(unknown.0, 400);
        assert_eq!(unknown.1["detail"], "invalid email verification");
        assert_eq!(f.confirm(&kim, "t2").await, unknown);
        assert_eq!(f.confirm(&eve, "t1").await, unknown);
        let token = serde_json::json!({ "token": "t1" });
        assert_eq!(f.post(CONFIRM, None, token).await.status, 401);
        assert!(!f.verified(&kim).await && !f.verified(&eve).await);

        assert_eq!(f.confirm(&kim, "t1").await.0, 204, "still usable");
        f.users.withdraw(&eve).await.unwrap();
        assert_eq!(f.confirm(&eve, "t2").await, unknown);
    }

    #[tokio::test]
    async fn a_failed_confirm_can_be_repeated_with_the_same_link() {
        let f = Fixture::new().await;
        let kim = f.sign_up("kim").await;
        f.settle().await;
        f.world.fails("owner");
        assert_eq!(f.confirm(&kim, "t1").await.0, 503);
        f.world.fails("drop");
        f.db.execute_unprepared(
            "CREATE TRIGGER refuse BEFORE UPDATE ON users BEGIN SELECT RAISE(ABORT, 'down'); END",
        )
        .await
        .unwrap();
        assert_eq!(f.confirm(&kim, "t1").await.0, 500);
        f.db.execute_unprepared("DROP TRIGGER refuse")
            .await
            .unwrap();
        assert_eq!(f.confirm(&kim, "t1").await.0, 204, "dropping may fail");
        assert!(f.verified(&kim).await);
    }
}
