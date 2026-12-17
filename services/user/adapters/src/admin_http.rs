//! The administrators' API, and the check that keeps suspended members out.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | POST | /api/v1/admin/members/search | admin |
//! | GET | /api/v1/admin/members/{id} | admin |
//! | POST | /api/v1/admin/members/{id}/suspend | admin |
//! | POST | /api/v1/admin/members/{id}/unsuspend | admin |
//! | POST | /api/v1/admin/members/{id}/withdraw | admin |
//! | GET | /api/v1/admin/audit/members | admin |

use std::sync::Arc;

use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use blueprint_core::audit::{AuditEntryResponse, AuditParams};
use blueprint_core::error::Problem;
use blueprint_core::http::{AdminUser, USER_ID_HEADER};
use blueprint_core::query::{PageParams, PageResponse, PeriodParams};
use blueprint_query::{PageRequest, Period, SearchText, Sort, one_of};
use serde::{Deserialize, Serialize};
use tracing::Instrument as _;
use user_application::{
    AdminMember, AdminMembers, AppError, Decision, MemberAdminRepository, MemberChange,
    MemberFilter, MemberSort, MemberStatus, Reason,
};
use user_domain::Role;

use crate::http::{MemberSessions, one_change_at_a_time, problem, rfc3339};

pub struct AdminState<A> {
    pub members: Arc<AdminMembers<A>>,
    pub sessions: Arc<dyn MemberSessions>,
}

impl<A> Clone for AdminState<A> {
    fn clone(&self) -> Self {
        Self {
            members: self.members.clone(),
            sessions: self.sessions.clone(),
        }
    }
}

pub fn router<A: MemberAdminRepository>(state: AdminState<A>) -> Router {
    Router::new()
        .route("/api/v1/admin/members/search", post(search_members::<A>))
        .route("/api/v1/admin/members/{id}", get(member::<A>))
        .route("/api/v1/admin/members/{id}/suspend", post(suspend::<A>))
        .route("/api/v1/admin/members/{id}/unsuspend", post(unsuspend::<A>))
        .route("/api/v1/admin/members/{id}/withdraw", post(withdraw::<A>))
        .route("/api/v1/admin/audit/members", get(member_audit::<A>))
        .with_state(state)
}

/// Middleware for every route of the service: 403 for a suspended member
/// whose access token has not expired yet, 503 when that cannot be told.
pub async fn refuse_suspended<A: MemberAdminRepository>(
    State(members): State<Arc<AdminMembers<A>>>,
    req: Request,
    next: Next,
) -> Response {
    let user_id = req
        .headers()
        .get(USER_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|id| !id.is_empty());
    let Some(user_id) = user_id else {
        return next.run(req).await;
    };
    match members.is_suspended(user_id).await {
        Ok(false) => next.run(req).await,
        Ok(true) => problem(AppError::Suspended).into_response(),
        Err(e) => problem(AppError::Unavailable(e.to_string())).into_response(),
    }
}

#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
pub struct MemberSearchRequest {
    /// Page number from 0, at most 1000.
    #[serde(default)]
    pub page: u64,
    /// Items on a page, at most 100; 0 means 20.
    #[serde(default)]
    pub size: u64,
    /// Part of the email or the nickname, at most 100 characters, case ignored.
    pub q: Option<String>,
    /// `active`, `suspended` or `withdrawn`.
    pub status: Option<String>,
    /// `admin`.
    pub role: Option<String>,
    /// First day of sign-up, `YYYY-MM-DD` (UTC), inclusive.
    pub from: Option<String>,
    /// Last day of sign-up, `YYYY-MM-DD` (UTC), inclusive.
    pub to: Option<String>,
    /// `createdAt,desc` (default) or `createdAt,asc`.
    pub sort: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ReasonRequest {
    /// 1 to 500 characters, kept in the audit log for good: no names or
    /// contact details.
    pub reason: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminMemberResponse {
    pub id: String,
    pub email: Option<String>,
    pub nickname: String,
    /// `admin`, or null.
    pub role: Option<&'static str>,
    /// `active`, `suspended` or `withdrawn` (also when suspended as well).
    pub status: &'static str,
    pub email_verified: bool,
    pub created_at: String,
    pub suspended_at: Option<String>,
    pub withdrawn_at: Option<String>,
}

impl From<AdminMember> for AdminMemberResponse {
    fn from(m: AdminMember) -> Self {
        Self {
            status: m.status().as_str(),
            id: m.id,
            email: m.email,
            nickname: m.nickname,
            role: m.role.map(|r| r.as_str()),
            email_verified: m.email_verified,
            created_at: rfc3339(m.created_at),
            suspended_at: m.suspended_at.map(rfc3339),
            withdrawn_at: m.withdrawn_at.map(rfc3339),
        }
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/members/search",
    operation_id = "search_members",
    tag = "admin",
    security(("bearer" = [])),
    description = "Lists members, withdrawn ones included. POST, because the search text is personal data and access logs keep query strings.",
    request_body = MemberSearchRequest,
    responses(
        (status = 200, description = "OK", body = PageResponse<AdminMemberResponse>),
        (status = 400, description = "invalid page, text, filter, date or sort", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an administrator", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn search_members<A: MemberAdminRepository>(
    State(state): State<AdminState<A>>,
    AdminUser(actor): AdminUser,
    Json(req): Json<MemberSearchRequest>,
) -> Result<Json<PageResponse<AdminMemberResponse>>, Problem> {
    let page = PageRequest::new(req.page, req.size)?;
    let text = req.q.as_deref().filter(|q| !q.is_empty());
    let filter = MemberFilter {
        text: text.map(SearchText::parse).transpose()?,
        status: one_of(
            "status",
            req.status.as_deref(),
            &MemberStatus::ALL.map(|s| (s.as_str(), s)),
        )?,
        role: one_of(
            "role",
            req.role.as_deref(),
            &[(Role::Admin.as_str(), Role::Admin)],
        )?,
        period: Period::parse(req.from.as_deref(), req.to.as_deref())?,
    };
    let sort = Sort::parse(req.sort.as_deref(), Sort::desc(MemberSort::CreatedAt))?;
    let found = state
        .members
        .search(&actor, &filter, &page, sort)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(found, Into::into)))
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/members/{id}",
    operation_id = "get_member",
    tag = "admin",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "member id")),
    responses(
        (status = 200, description = "OK", body = AdminMemberResponse),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an administrator", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn member<A: MemberAdminRepository>(
    State(state): State<AdminState<A>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
) -> Result<Json<AdminMemberResponse>, Problem> {
    let member = state.members.get(&actor, &id).await.map_err(problem)?;
    Ok(Json(member.into()))
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/members/{id}/suspend",
    operation_id = "suspend_member",
    tag = "admin",
    security(("bearer" = [])),
    description = "Ends the member's sessions and refuses sign-in until the suspension is lifted. A member already suspended stays as is.",
    params(("id" = String, Path, description = "member id")),
    request_body = ReasonRequest,
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "invalid reason", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an administrator", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "no such member, or withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "own account, an administrator, or another change in progress", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "access could not be revoked or the account could not be locked", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn suspend<A: MemberAdminRepository>(
    State(state): State<AdminState<A>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
    Json(req): Json<ReasonRequest>,
) -> Result<StatusCode, Problem> {
    shut_out(state, actor, id, MemberChange::Suspend, &req.reason).await
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/members/{id}/withdraw",
    operation_id = "withdraw_member",
    tag = "admin",
    security(("bearer" = [])),
    description = "Withdraws the member, who can restore the account within the retention period unless it is suspended.",
    params(("id" = String, Path, description = "member id")),
    request_body = ReasonRequest,
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "invalid reason", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an administrator", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "no such member, or already withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "own account, an administrator, or another change in progress", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "access could not be revoked or the account could not be locked", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn withdraw<A: MemberAdminRepository>(
    State(state): State<AdminState<A>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
    Json(req): Json<ReasonRequest>,
) -> Result<StatusCode, Problem> {
    shut_out(state, actor, id, MemberChange::Withdraw, &req.reason).await
}

/// Runs `steps` in a task of its own: a request dropped midway must not skip
/// the steps after the change.
async fn to_the_end<F>(steps: F) -> Result<StatusCode, Problem>
where
    F: Future<Output = Result<StatusCode, Problem>> + Send + 'static,
{
    tokio::spawn(steps.in_current_span()).await.map_err(|e| {
        tracing::error!(error = %e, "member change task failed");
        Problem::new(StatusCode::INTERNAL_SERVER_ERROR, None)
    })?
}

/// Suspends or withdraws a member: access first, so a failure never leaves a
/// changed member whose tokens still work.
async fn shut_out<A: MemberAdminRepository>(
    state: AdminState<A>,
    actor: String,
    id: String,
    change: MemberChange,
    reason: &str,
) -> Result<StatusCode, Problem> {
    let reason = Reason::parse(reason).map_err(problem)?;
    to_the_end(async move {
        one_change_at_a_time(&state.sessions, &id, async {
            let (decision, _) = state
                .members
                .check(&actor, &id, change)
                .await
                .map_err(problem)?;
            if decision == Decision::AlreadyDone {
                return Ok(StatusCode::NO_CONTENT);
            }
            if let Err(e) = state.sessions.revoke_access(&id).await {
                tracing::error!(user_id = %id, error = %e, "member not changed; access not revoked");
                return Err(Problem::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("access could not be revoked, try again".into()),
                ));
            }
            if let Err(e) = state.members.change(&actor, &id, change, &reason).await {
                // Asked again: a commit can succeed and only its reply be lost.
                let active = state.members.is_active(&id).await.unwrap_or(false);
                if active && let Err(e) = state.sessions.reinstate_access(&id).await {
                    tracing::warn!(user_id = %id, error = %e, "member not changed; writes refused until the revocation expires");
                }
                return Err(problem(e));
            }
            // Refresh already refuses the member.
            if let Err(e) = state.sessions.end_all(&id).await {
                tracing::warn!(user_id = %id, error = %e, "member shut out; sessions not ended");
            }
            tracing::info!(admin_id = %actor, user_id = %id, action = change.action(), "member changed by an admin");
            Ok(StatusCode::NO_CONTENT)
        })
        .await
    })
    .await
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/members/{id}/unsuspend",
    operation_id = "unsuspend_member",
    tag = "admin",
    security(("bearer" = [])),
    description = "Lifts a suspension; the member signs in again. A member who is not suspended stays as is.",
    params(("id" = String, Path, description = "member id")),
    request_body = ReasonRequest,
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "invalid reason", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an administrator", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "no such member", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "own account, or another change in progress", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "sessions could not be ended or the account could not be locked", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn unsuspend<A: MemberAdminRepository>(
    State(state): State<AdminState<A>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
    Json(req): Json<ReasonRequest>,
) -> Result<StatusCode, Problem> {
    let change = MemberChange::Unsuspend;
    let reason = Reason::parse(&req.reason).map_err(problem)?;
    to_the_end(async move {
        one_change_at_a_time(&state.sessions, &id, async {
            let (decision, before) = state
                .members
                .check(&actor, &id, change)
                .await
                .map_err(problem)?;
            if decision == Decision::AlreadyDone {
                // An earlier call may have lifted the suspension and failed to reinstate.
                if state.members.is_active(&id).await.unwrap_or(false)
                    && let Err(e) = state.sessions.reinstate_access(&id).await
                {
                    tracing::warn!(user_id = %id, error = %e, "member not suspended; writes refused until the revocation expires");
                }
                return Ok(StatusCode::NO_CONTENT);
            }
            // Sessions the suspension failed to end must not come back.
            if let Err(e) = state.sessions.end_all(&id).await {
                tracing::error!(user_id = %id, error = %e, "suspension not lifted; sessions not ended");
                return Err(Problem::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("sessions could not be ended, try again".into()),
                ));
            }
            state
                .members
                .change(&actor, &id, change, &reason)
                .await
                .map_err(problem)?;
            if before.withdrawn_at.is_none()
                && let Err(e) = state.sessions.reinstate_access(&id).await
            {
                tracing::warn!(user_id = %id, error = %e, "suspension lifted; writes refused until the revocation expires");
            }
            tracing::info!(admin_id = %actor, user_id = %id, action = change.action(), "member changed by an admin");
            Ok(StatusCode::NO_CONTENT)
        })
        .await
    })
    .await
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/audit/members",
    operation_id = "list_member_audit",
    tag = "admin",
    security(("bearer" = [])),
    description = "What administrators changed about members and terms, newest first.",
    params(PageParams, AuditParams, PeriodParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<AuditEntryResponse>),
        (status = 400, description = "invalid page or date", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an administrator", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn member_audit<A: MemberAdminRepository>(
    State(state): State<AdminState<A>>,
    AdminUser(actor): AdminUser,
    Query(page): Query<PageParams>,
    Query(params): Query<AuditParams>,
    Query(period): Query<PeriodParams>,
) -> Result<Json<PageResponse<AuditEntryResponse>>, Problem> {
    let page = PageRequest::try_from(page)?;
    let filter = params.filter(Period::try_from(period)?);
    let found = state
        .members
        .audit(&actor, &filter, &page)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(found, Into::into)))
}

#[derive(utoipa::OpenApi)]
#[openapi(paths(search_members, member, suspend, unsuspend, withdraw, member_audit))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::middleware::from_fn_with_state;
    use blueprint_core::http::USER_ROLE_HEADER;
    use blueprint_query::Page;
    use blueprint_query::audit::{AuditEntry, AuditFilter};
    use sea_orm::{ConnectionTrait, DatabaseConnection};
    use user_application::{InfraError, SignUpConsents, UserService};

    use super::*;
    use crate::admin_db::SeaOrmMemberAdmin;
    use crate::crypto::Argon2Hasher;
    use crate::db::{SeaOrmUserRepository, testing};
    use crate::http::tests::{Sessions, call, json};

    struct Fixture {
        db: DatabaseConnection,
        root: String,
        kim: String,
    }

    impl Fixture {
        async fn new() -> Self {
            let db = testing::sqlite().await;
            let users = UserService::new(SeaOrmUserRepository::new(db.clone()), Argon2Hasher);
            let password = testing::PASSPHRASE.as_str();
            let root = users.create_admin("root@example.com", password).await;
            let consents = SignUpConsents::unchecked(Vec::new());
            let kim = users
                .sign_up("kim@example.com", password, "kim", consents)
                .await;
            Self {
                db,
                root: root.unwrap().unwrap().id,
                kim: kim.unwrap().id,
            }
        }

        fn app(&self, sessions: &Arc<Sessions>) -> Router {
            let members = Arc::new(AdminMembers::new(SeaOrmMemberAdmin::new(self.db.clone())));
            router(AdminState {
                members: members.clone(),
                sessions: sessions.clone(),
            })
            .route("/open", get(|| async { "ok" }))
            .layer(from_fn_with_state(members, refuse_suspended))
        }

        /// A request of the administrator.
        fn request(&self, method: &str, path: &str, body: &str) -> axum::http::Request<Body> {
            let mut req = json(method, path, Some(&self.root), body);
            req.headers_mut()
                .insert(USER_ROLE_HEADER, "admin".parse().unwrap());
            req
        }

        fn change(&self, id: &str, what: &str) -> axum::http::Request<Body> {
            let path = format!("/api/v1/admin/members/{id}/{what}");
            self.request("POST", &path, r#"{"reason":"spam"}"#)
        }

        async fn status_of(&self, app: &Router, id: &str) -> String {
            let path = format!("/api/v1/admin/members/{id}");
            let (status, body) = call(app, self.request("GET", &path, "")).await;
            assert_eq!(status, StatusCode::OK);
            body["status"].as_str().unwrap().to_string()
        }
    }

    #[tokio::test]
    async fn every_route_needs_an_administrator() {
        let f = Fixture::new().await;
        let app = f.app(&Arc::default());
        let member = format!("/api/v1/admin/members/{}", f.kim);
        for (method, path) in [
            ("POST", "/api/v1/admin/members/search".to_string()),
            ("GET", member.clone()),
            ("POST", format!("{member}/suspend")),
            ("POST", format!("{member}/unsuspend")),
            ("POST", format!("{member}/withdraw")),
            ("GET", "/api/v1/admin/audit/members".to_string()),
        ] {
            let body = r#"{"reason":"spam"}"#;
            let (status, _) = call(&app, json(method, &path, None, body)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            let (status, _) = call(&app, json(method, &path, Some(&f.kim), body)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            // A token from before the role was revoked.
            let mut stale = json(method, &path, Some(&f.kim), body);
            stale
                .headers_mut()
                .insert(USER_ROLE_HEADER, "admin".parse().unwrap());
            let (status, _) = call(&app, stale).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        }
        assert_eq!(f.status_of(&app, &f.kim).await, "active");
    }

    #[tokio::test]
    async fn suspending_shuts_the_member_out_until_it_is_lifted() {
        let f = Fixture::new().await;
        let sessions = Arc::new(Sessions::default());
        let app = f.app(&sessions);
        let open = || json("GET", "/open", Some(&f.kim), "");
        assert_eq!(call(&app, open()).await.0, StatusCode::OK);

        for _ in 0..2 {
            let (status, _) = call(&app, f.change(&f.kim, "suspend")).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        assert_eq!(*sessions.revoked.lock().unwrap(), vec![f.kim.clone()]);
        assert_eq!(*sessions.ended.lock().unwrap(), vec![f.kim.clone()]);
        assert_eq!(f.status_of(&app, &f.kim).await, "suspended");
        let (status, body) = call(&app, open()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["detail"], "the account is suspended");
        let (status, _) = call(&app, json("GET", "/open", None, "")).await;
        assert_eq!(status, StatusCode::OK, "requests without a member pass");

        let (status, _) = call(&app, f.change(&f.kim, "unsuspend")).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(sessions.revoked.lock().unwrap().is_empty());
        assert_eq!(call(&app, open()).await.0, StatusCode::OK);

        // As if the reinstatement had failed: trying again repairs it.
        sessions.revoked.lock().unwrap().push(f.kim.clone());
        let (status, _) = call(&app, f.change(&f.kim, "unsuspend")).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(sessions.revoked.lock().unwrap().is_empty());

        let audit = f.request("GET", "/api/v1/admin/audit/members?size=10", "");
        let (status, body) = call(&app, audit).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["totalElements"], 2, "the repeated request left none");
        assert_eq!(body["items"][0]["action"], "member.unsuspend");
        assert_eq!(body["items"][1]["detail"]["reason"], "spam");
    }

    #[tokio::test]
    async fn nothing_changes_when_the_session_store_is_down() {
        let f = Fixture::new().await;
        let up = f.app(&Arc::default());
        let down = f.app(&Arc::new(Sessions {
            down: true,
            ..Sessions::default()
        }));
        for what in ["suspend", "withdraw"] {
            let (status, _) = call(&down, f.change(&f.kim, what)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}");
        }
        assert_eq!(f.status_of(&up, &f.kim).await, "active");
        let (status, _) = call(&up, f.change(&f.kim, "suspend")).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(&down, f.change(&f.kim, "unsuspend")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(f.status_of(&up, &f.kim).await, "suspended");
    }

    #[tokio::test]
    async fn a_failed_change_gives_access_back_only_to_a_member_who_had_it() {
        let f = Fixture::new().await;
        let sessions = Arc::new(Sessions::default());
        let app = f.app(&sessions);
        let rename = async |from: &str, to: &str| {
            let sql = format!("ALTER TABLE {from} RENAME TO {to}");
            f.db.execute_unprepared(&sql).await.unwrap();
        };
        rename("admin_audit_log", "gone").await;
        let (status, _) = call(&app, f.change(&f.kim, "suspend")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(sessions.revoked.lock().unwrap().is_empty());
        rename("gone", "admin_audit_log").await;

        let (status, _) = call(&app, f.change(&f.kim, "suspend")).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        rename("admin_audit_log", "gone").await;
        let (status, _) = call(&app, f.change(&f.kim, "withdraw")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            sessions.revoked.lock().unwrap().contains(&f.kim),
            "still suspended"
        );
    }

    /// Commits a change, then loses the reply.
    struct LostReply(SeaOrmMemberAdmin);

    impl MemberAdminRepository for LostReply {
        async fn find(&self, id: &str) -> Result<Option<AdminMember>, InfraError> {
            self.0.find(id).await
        }

        async fn page(
            &self,
            filter: &MemberFilter,
            page: &PageRequest,
            sort: Sort<MemberSort>,
        ) -> Result<Page<AdminMember>, InfraError> {
            self.0.page(filter, page, sort).await
        }

        async fn change(
            &self,
            actor_id: &str,
            target_id: &str,
            change: MemberChange,
            reason: &Reason,
        ) -> Result<Decision, AppError> {
            self.0.change(actor_id, target_id, change, reason).await?;
            Err(AppError::Infra("connection reset".into()))
        }

        async fn audit(
            &self,
            filter: &AuditFilter,
            page: &PageRequest,
        ) -> Result<Page<AuditEntry>, InfraError> {
            self.0.audit(filter, page).await
        }
    }

    #[tokio::test]
    async fn a_suspension_whose_reply_was_lost_keeps_the_member_out() {
        let f = Fixture::new().await;
        let sessions = Arc::new(Sessions::default());
        let app = router(AdminState {
            members: Arc::new(AdminMembers::new(LostReply(SeaOrmMemberAdmin::new(
                f.db.clone(),
            )))),
            sessions: sessions.clone(),
        });
        let (status, _) = call(&app, f.change(&f.kim, "suspend")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(f.status_of(&app, &f.kim).await, "suspended");
        assert!(sessions.revoked.lock().unwrap().contains(&f.kim));
    }

    #[tokio::test]
    async fn refused_changes_say_why() {
        let f = Fixture::new().await;
        let app = f.app(&Arc::default());
        for (id, status, detail) in [
            (
                f.root.as_str(),
                StatusCode::CONFLICT,
                "an admin cannot change their own account here",
            ),
            ("nobody", StatusCode::NOT_FOUND, ""),
        ] {
            let (got, body) = call(&app, f.change(id, "suspend")).await;
            assert_eq!(got, status);
            assert_eq!(body["detail"].as_str().unwrap_or_default(), detail);
        }
        f.db.execute_unprepared("UPDATE users SET role = 'admin'")
            .await
            .unwrap();
        let (status, body) = call(&app, f.change(&f.kim, "withdraw")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["detail"], "revoke the admin role first");
        let path = format!("/api/v1/admin/members/{}/suspend", f.kim);
        let (status, _) = call(&app, f.request("POST", &path, r#"{"reason":" "}"#)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_search_checks_its_filters() {
        let f = Fixture::new().await;
        let app = f.app(&Arc::default());
        let search = async |body: &str| {
            call(
                &app,
                f.request("POST", "/api/v1/admin/members/search", body),
            )
            .await
        };
        let (status, body) =
            search(r#"{"q":"KIM@","status":"active","sort":"createdAt,asc"}"#).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["totalElements"], 1);
        assert_eq!(body["items"][0]["email"], "kim@example.com");
        assert_eq!(body["items"][0]["role"], serde_json::Value::Null);
        assert_eq!(search("{}").await.1["totalElements"], 2);
        for (body, detail) in [
            (
                r#"{"status":"banned"}"#,
                "status must be one of: active, suspended, withdrawn",
            ),
            (r#"{"role":"user"}"#, "role must be one of: admin"),
            (r#"{"size":101}"#, "size must be between 0 and 100"),
            (
                r#"{"sort":"email,asc"}"#,
                "sort must be <field>,asc or <field>,desc; fields: createdAt",
            ),
        ] {
            let (status, answer) = search(body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(answer["detail"], detail);
        }
    }
}
