//! Password reset REST API, used while signed out.
//!
//! | Method | Path | Answer |
//! | --- | --- | --- |
//! | POST | /api/v1/users/password-reset/request | 202, whatever the email |
//! | POST | /api/v1/users/password-reset/confirm | 204, or the same 400 for every wrong email or code |

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use blueprint_core::error::Problem;
use serde::Deserialize;
use tokio::sync::Semaphore;
use tracing::Instrument;
use user_application::{
    AppError, Mailer, PasswordHasher, PasswordResetService, RecoveryCodes, ResetTarget,
    UserRepository,
};
use user_domain::{Email, RawPassword};

use crate::http::{MemberSessions, one_change_at_a_time, problem};

pub struct PasswordResetState<R, H, C, M> {
    pub reset: Arc<PasswordResetService<R, H, C, M>>,
    pub sessions: Arc<dyn MemberSessions>,
    /// Shared with account recovery: one limit for codes sent in the background.
    pub pending: Arc<Semaphore>,
}

impl<R, H, C, M> Clone for PasswordResetState<R, H, C, M> {
    fn clone(&self) -> Self {
        Self {
            reset: self.reset.clone(),
            sessions: self.sessions.clone(),
            pending: self.pending.clone(),
        }
    }
}

pub fn router<R, H, C, M>(state: PasswordResetState<R, H, C, M>) -> Router
where
    R: UserRepository,
    H: PasswordHasher,
    C: RecoveryCodes,
    M: Mailer,
{
    Router::new()
        .route(
            "/api/v1/users/password-reset/request",
            post(request::<R, H, C, M>),
        )
        .route(
            "/api/v1/users/password-reset/confirm",
            post(confirm::<R, H, C, M>),
        )
        .with_state(state)
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct PasswordResetRequest {
    pub email: String,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PasswordResetConfirm {
    pub email: String,
    pub code: String,
    /// 15 to 128 characters.
    pub new_password: String,
}

fn invalid() -> Problem {
    problem(AppError::InvalidPasswordReset)
}

fn unavailable(detail: &str) -> Problem {
    Problem::new(StatusCode::SERVICE_UNAVAILABLE, Some(detail.into()))
}

/// Answers before any lookup and works in the background, so neither the
/// answer nor its timing tells whether the account exists.
#[utoipa::path(
    post,
    path = "/api/v1/users/password-reset/request",
    operation_id = "request_password_reset",
    tag = "users",
    description = "Mails a reset code to an active member with a password. The answer is the same whether or not the account exists.",
    request_body = PasswordResetRequest,
    responses(
        (status = 202, description = "Accepted"),
        (status = 400, description = "malformed email", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn request<R: UserRepository, H: PasswordHasher, C: RecoveryCodes, M: Mailer>(
    State(state): State<PasswordResetState<R, H, C, M>>,
    Json(req): Json<PasswordResetRequest>,
) -> Result<StatusCode, Problem> {
    let email = Email::parse(&req.email).map_err(|_| invalid())?;
    let Ok(permit) = state.pending.clone().try_acquire_owned() else {
        tracing::warn!("too many code requests in flight; one password reset dropped");
        return Ok(StatusCode::ACCEPTED);
    };
    // COMPROMISE: a send still running at shutdown is dropped; the member asks again.
    tokio::spawn(async move {
        if let Err(e) = state.reset.request(&email).await {
            tracing::error!(error = %e, "password reset code not sent");
        }
        drop(permit);
    });
    Ok(StatusCode::ACCEPTED)
}

#[utoipa::path(
    post,
    path = "/api/v1/users/password-reset/confirm",
    operation_id = "confirm_password_reset",
    tag = "users",
    description = "Stores the new password, ends every session of the member and mails a notice. An account whose email was not verified also loses its linked providers.",
    request_body = PasswordResetConfirm,
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "wrong or expired code, or a password outside the length policy", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "another change to this account is in progress or just finished", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the code, the lock or the sessions could not be reached; the password did not change", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn confirm<R: UserRepository, H: PasswordHasher, C: RecoveryCodes, M: Mailer>(
    State(state): State<PasswordResetState<R, H, C, M>>,
    Json(req): Json<PasswordResetConfirm>,
) -> Result<StatusCode, Problem> {
    let email = Email::parse(&req.email).map_err(|_| invalid())?;
    // Before the code: a password outside the policy must not use up a check.
    let new = RawPassword::parse(&req.new_password).map_err(|e| problem(e.into()))?;
    let target = state
        .reset
        .verify(&email, &req.code)
        .await
        .map_err(problem)?;
    // Its own task: a request dropped midway must not skip the steps after the change.
    let change = change_password(state, email, req.code, target, new).in_current_span();
    tokio::spawn(change).await.map_err(|e| {
        tracing::error!(error = %e, "password reset task failed");
        Problem::new(StatusCode::INTERNAL_SERVER_ERROR, None)
    })??;
    Ok(StatusCode::NO_CONTENT)
}

/// Stores the new password of `target`, ends the member's sessions and mails
/// the notice.
async fn change_password<R: UserRepository, H: PasswordHasher, C: RecoveryCodes, M: Mailer>(
    state: PasswordResetState<R, H, C, M>,
    email: Email,
    code: String,
    target: ResetTarget,
    new: RawPassword,
) -> Result<(), Problem> {
    let member_id = target.member_id.as_str();
    let done = one_change_at_a_time(&state.sessions, member_id, async {
        // First, so an access token from before cannot add a way to sign in afterwards.
        if let Err(e) = state.sessions.hold_new_sign_in_methods(member_id).await {
            tracing::error!(%member_id, error = %e, "password reset refused; sign-in methods not held");
            return Err(unavailable("the account could not be secured, try again"));
        }
        let new_hash = state.reset.hash(new).await.map_err(problem)?;
        if let Err(e) = state.sessions.end_all(member_id).await {
            tracing::error!(%member_id, error = %e, "password reset refused; sessions not ended");
            return Err(unavailable("sessions could not be ended, try again"));
        }
        let done = state
            .reset
            .finish(&email, &code, &target, new_hash)
            .await
            .map_err(problem)?;
        // Again, for a sign-in with the old password since the first time.
        if let Err(e) = state.sessions.end_all(member_id).await {
            tracing::error!(%member_id, error = %e, "password reset; sessions started meanwhile not ended");
        }
        Ok(done)
    })
    .await?;
    if let Err(e) = state.sessions.reset_sign_in_failures(email.as_str()).await {
        tracing::warn!(%member_id, error = %e, "password reset; sign-in failures not reset");
    }
    tracing::info!(
        %member_id,
        identities_removed = done.identities_removed,
        "password reset by mail code"
    );
    let locale = target.locale;
    // A security notice waits for its turn instead of being dropped.
    tokio::spawn(async move {
        let _permit = state.pending.clone().acquire_owned().await;
        if let Err(e) = state.reset.notify(&email, locale).await {
            tracing::error!(error = %e, "password change notice not sent");
        }
    });
    Ok(())
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(request, confirm))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use std::sync::{LazyLock, Mutex};
    use std::time::Duration;

    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait};
    use tokio::sync::Notify;
    use tower::ServiceExt;
    use user_application::{CommentNotice, InfraError, SignUpConsents, UserService};
    use user_domain::Locale;

    use super::*;
    use crate::db::{SeaOrmUserRepository, testing, users};
    use crate::http::{LockFuture, SessionsFuture};

    const KIM: &str = "kim@example.com";
    const NEW: &str = "another-long-passphrase";

    static OLD: LazyLock<String> = LazyLock::new(|| uuid::Uuid::now_v7().to_string());

    /// Every port but the database: logs the calls, and the one named in
    /// `fail` does not answer.
    #[derive(Default)]
    struct World {
        log: Mutex<Vec<String>>,
        fail: Mutex<&'static str>,
        code: Mutex<Option<String>>,
        /// Another request holds the account lock.
        locked: Mutex<bool>,
        /// Holds the second end of the sessions until notified.
        stall: Mutex<Option<Arc<Notify>>>,
        /// SQL another request runs while the sessions are being ended.
        meanwhile: Mutex<Option<(DatabaseConnection, &'static str)>>,
    }

    impl World {
        fn call(&self, name: &str) -> Result<(), String> {
            self.log.lock().unwrap().push(name.into());
            if *self.fail.lock().unwrap() == name {
                return Err("store down".into());
            }
            Ok(())
        }

        fn infra(&self, name: &str) -> Result<(), InfraError> {
            self.call(name).map_err(InfraError)
        }

        fn take_log(&self) -> Vec<String> {
            std::mem::take(&mut *self.log.lock().unwrap())
        }

        fn fails(&self, name: &'static str) {
            *self.fail.lock().unwrap() = name;
            *self.code.lock().unwrap() = Some("C1".into());
            self.take_log();
        }
    }

    /// The world as the outbound ports of the service.
    #[derive(Clone)]
    struct Ports(Arc<World>);

    impl std::ops::Deref for Ports {
        type Target = World;

        fn deref(&self) -> &World {
            &self.0
        }
    }

    impl RecoveryCodes for Ports {
        async fn issue(&self, _: &Email) -> Result<Option<String>, InfraError> {
            self.infra("issue")?;
            *self.code.lock().unwrap() = Some("C1".into());
            Ok(Some("C1".into()))
        }

        async fn check(&self, _: &Email, code: &str) -> Result<bool, InfraError> {
            self.infra("check")?;
            Ok(self.code.lock().unwrap().as_deref() == Some(code))
        }

        async fn consume(&self, _: &Email, code: &str) -> Result<bool, InfraError> {
            self.infra("consume")?;
            Ok(self.code.lock().unwrap().take_if(|c| c == code).is_some())
        }

        async fn clear(&self, _: &Email) -> Result<(), InfraError> {
            self.infra("clear")
        }
    }

    impl Mailer for Ports {
        async fn send_recovery_code(
            &self,
            _: &Email,
            _: Locale,
            _: &str,
        ) -> Result<(), InfraError> {
            self.infra("mail recovery")
        }

        async fn send_password_reset_code(
            &self,
            to: &Email,
            _: Locale,
            _: &str,
        ) -> Result<(), InfraError> {
            self.infra(&format!("mail code {}", to.as_str()))
        }

        async fn send_password_changed(&self, _: &Email, _: Locale) -> Result<(), InfraError> {
            self.infra("mail changed")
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
            _: &Email,
            _: Locale,
            _: &str,
        ) -> Result<(), InfraError> {
            self.infra("mail verification")
        }

        async fn send_comment_notice(
            &self,
            _: &Email,
            _: Locale,
            _: &CommentNotice,
        ) -> Result<(), InfraError> {
            self.infra("mail comment")
        }
    }

    impl PasswordHasher for Ports {
        async fn hash(&self, password: RawPassword) -> Result<String, InfraError> {
            self.infra("hash")?;
            Ok(format!("hash:{}", password.expose()))
        }

        async fn verify(&self, password: RawPassword, hash: String) -> Result<bool, InfraError> {
            Ok(hash == format!("hash:{}", password.expose()))
        }
    }

    impl World {
        fn session(&self, name: &'static str) -> SessionsFuture<'_> {
            Box::pin(async move { self.call(name) })
        }
    }

    impl MemberSessions for World {
        fn end_all<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            Box::pin(async move {
                let meanwhile = self.meanwhile.lock().unwrap().take();
                if let Some((db, sql)) = meanwhile {
                    db.execute_unprepared(sql).await.unwrap();
                }
                if !self.log.lock().unwrap().contains(&"consume".into()) {
                    return self.call("end sessions");
                }
                let stall = self.stall.lock().unwrap().take();
                let ended = self.call("end sessions again");
                if let Some(stall) = stall {
                    stall.notified().await;
                }
                ended
            })
        }

        fn revoke_access<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            self.session("revoke access")
        }

        fn reinstate_access<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            self.session("reinstate access")
        }

        fn hold_new_sign_in_methods<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            self.session("hold")
        }

        fn reset_sign_in_failures<'a>(&'a self, _: &'a str) -> SessionsFuture<'a> {
            self.session("reset failures")
        }

        fn lock<'a>(&'a self, _: &'a str) -> LockFuture<'a> {
            Box::pin(async move {
                self.call("lock")?;
                Ok((!*self.locked.lock().unwrap()).then(|| "token".into()))
            })
        }

        fn unlock<'a>(&'a self, _: &'a str, _: &'a str) -> SessionsFuture<'a> {
            self.session("unlock")
        }
    }

    struct Fixture {
        app: Router,
        world: Arc<World>,
        db: DatabaseConnection,
        pending: Arc<Semaphore>,
    }

    impl Fixture {
        /// `kim@example.com` with the password [`OLD`], and
        /// `social@example.com` without one.
        async fn new() -> Self {
            let db = testing::sqlite().await;
            let world = Arc::new(World::default());
            let ports = Ports(world.clone());
            let repo = SeaOrmUserRepository::new(db.clone());
            let svc = UserService::new(repo.clone(), ports.clone());
            svc.sign_up(
                KIM,
                &OLD,
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
            svc.sign_in_oauth("GOOGLE", "g-1", "social@example.com", Some("s"), Locale::Ko)
                .await
                .unwrap();
            let pending = Arc::new(Semaphore::new(1));
            let app = router(PasswordResetState {
                reset: Arc::new(PasswordResetService::new(
                    repo,
                    ports.clone(),
                    ports.clone(),
                    ports,
                )),
                sessions: world.clone(),
                pending: pending.clone(),
            });
            world.fails("");
            Self {
                app,
                world,
                db,
                pending,
            }
        }

        async fn post(&self, path: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
            let req = Request::post(format!("/api/v1/users/password-reset/{path}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let res = self.app.clone().oneshot(req).await.unwrap();
            let status = res.status().as_u16();
            let bytes = to_bytes(res.into_body(), 1 << 16).await.unwrap();
            (status, serde_json::from_slice(&bytes).unwrap_or_default())
        }

        async fn request(&self, email: &str) -> (u16, serde_json::Value) {
            self.post("request", serde_json::json!({ "email": email }))
                .await
        }

        async fn confirm(&self, email: &str, code: &str, new: &str) -> (u16, serde_json::Value) {
            self.post(
                "confirm",
                serde_json::json!({ "email": email, "code": code, "newPassword": new }),
            )
            .await
        }

        /// Waits for the background work of earlier requests.
        async fn settle(&self) {
            for _ in 0..200 {
                tokio::time::sleep(Duration::from_millis(1)).await;
                if self.pending.available_permits() == 1 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    return;
                }
            }
            panic!("background work did not finish");
        }

        async fn kims_hash(&self) -> Option<String> {
            users::Entity::find()
                .all(&self.db)
                .await
                .unwrap()
                .into_iter()
                .find(|u| u.email.as_deref() == Some(KIM))
                .unwrap()
                .password_hash
        }
    }

    #[tokio::test]
    async fn a_request_answers_202_whatever_the_account() {
        let f = Fixture::new().await;
        for email in [KIM, "social@example.com", "nobody@example.com"] {
            assert_eq!(f.request(email).await, (202, serde_json::Value::Null));
            f.settle().await;
        }
        assert_eq!(f.world.take_log(), ["issue", "mail code kim@example.com"]);
        assert_eq!(f.request("not an email").await.0, 400);

        let all = f.pending.clone().acquire_owned().await.unwrap();
        assert_eq!(f.request(KIM).await.0, 202);
        drop(all);
        f.settle().await;
        assert!(f.world.take_log().is_empty(), "dropped over the limit");
    }

    #[tokio::test]
    async fn a_right_code_stores_the_password_and_ends_the_sessions_once() {
        let f = Fixture::new().await;
        assert_eq!(f.confirm(KIM, " c1 ", NEW).await.0, 204);
        f.settle().await;
        assert_eq!(
            f.world.take_log(),
            [
                "check",
                "lock",
                "hold",
                "hash",
                "end sessions",
                "consume",
                "end sessions again",
                "unlock",
                "reset failures",
                "mail changed"
            ]
        );
        assert_eq!(f.kims_hash().await.unwrap(), format!("hash:{NEW}"));
        assert_eq!(f.confirm(KIM, "C1", &OLD).await.0, 400, "the code is spent");
        assert_eq!(f.kims_hash().await.unwrap(), format!("hash:{NEW}"));
    }

    #[tokio::test]
    async fn every_wrong_email_or_code_answers_the_same_400() {
        let f = Fixture::new().await;
        let (status, wrong) = f.confirm(KIM, "C2", NEW).await;
        assert_eq!(status, 400);
        for (email, code) in [
            ("nobody@example.com", "C1"),
            ("social@example.com", "C1"),
            ("not an email", "C1"),
        ] {
            assert_eq!(f.confirm(email, code, NEW).await, (400, wrong.clone()));
        }

        f.world.take_log();
        for new in ["x".repeat(14), "x".repeat(129)] {
            let (status, body) = f.confirm(KIM, "C1", &new).await;
            assert_eq!(status, 400);
            assert_ne!(body, wrong);
        }
        assert!(
            f.world.take_log().is_empty(),
            "a refused password uses no attempt"
        );
        assert_eq!(f.kims_hash().await.unwrap(), format!("hash:{}", *OLD));
    }

    #[tokio::test]
    async fn a_store_that_does_not_answer_is_503_and_changes_nothing() {
        let f = Fixture::new().await;
        for down in ["check", "lock", "hold", "end sessions", "consume"] {
            f.world.fails(down);
            assert_eq!(f.confirm(KIM, "C1", NEW).await.0, 503, "{down}");
            assert_eq!(f.kims_hash().await.unwrap(), format!("hash:{}", *OLD));
            assert!(f.world.code.lock().unwrap().is_some(), "{down}: code kept");
        }
    }

    #[tokio::test]
    async fn steps_after_the_change_do_not_fail_it() {
        for down in [
            "end sessions again",
            "unlock",
            "reset failures",
            "mail changed",
        ] {
            let f = Fixture::new().await;
            f.world.fails(down);
            assert_eq!(f.confirm(KIM, "C1", NEW).await.0, 204, "{down}");
            f.settle().await;
            assert_eq!(f.kims_hash().await.unwrap(), format!("hash:{NEW}"));
        }
    }

    #[tokio::test]
    async fn a_request_dropped_after_the_change_still_gets_its_last_steps() {
        let f = Fixture::new().await;
        let stall = Arc::new(Notify::new());
        *f.world.stall.lock().unwrap() = Some(stall.clone());
        let logged = async |name: &str| {
            for _ in 0..1000 {
                if f.world.log.lock().unwrap().contains(&name.into()) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            panic!("{name} did not happen");
        };
        tokio::select! {
            _ = f.confirm(KIM, "C1", NEW) => panic!("answered before the last steps"),
            () = logged("end sessions again") => {}
        }
        stall.notify_one();
        for step in ["unlock", "reset failures", "mail changed"] {
            logged(step).await;
        }
        assert_eq!(f.kims_hash().await.unwrap(), format!("hash:{NEW}"));
    }

    #[tokio::test]
    async fn another_change_to_the_account_is_409() {
        let f = Fixture::new().await;
        *f.world.locked.lock().unwrap() = true;
        assert_eq!(f.confirm(KIM, "C1", NEW).await.0, 409);
        assert!(f.world.code.lock().unwrap().is_some(), "code kept");

        *f.world.locked.lock().unwrap() = false;
        *f.world.meanwhile.lock().unwrap() =
            Some((f.db.clone(), "UPDATE users SET password_hash = 'other'"));
        assert_eq!(f.confirm(KIM, "C1", NEW).await.0, 409);
        assert_eq!(f.kims_hash().await.as_deref(), Some("other"));
    }

    #[tokio::test]
    async fn a_database_failure_after_the_code_is_spent_is_500() {
        let f = Fixture::new().await;
        f.db.execute_unprepared(
            "CREATE TRIGGER refuse BEFORE UPDATE ON users BEGIN SELECT RAISE(ABORT, 'down'); END",
        )
        .await
        .unwrap();
        assert_eq!(f.confirm(KIM, "C1", NEW).await.0, 500);
        assert_eq!(f.kims_hash().await.unwrap(), format!("hash:{}", *OLD));
        assert_eq!(f.confirm(KIM, "C1", NEW).await.0, 400, "the code is spent");
    }
}
