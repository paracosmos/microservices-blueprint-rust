//! The administrators' API for posts, comments and the audit log.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | GET | /api/v1/admin/posts?page&size&status&reported&authorId&q&from&to&sort | admin |
//! | GET | /api/v1/admin/posts/{id} | admin |
//! | PUT | /api/v1/admin/posts/{id} | admin |
//! | POST | /api/v1/admin/posts/{id}/hide | admin |
//! | POST | /api/v1/admin/posts/{id}/unhide | admin |
//! | POST | /api/v1/admin/posts/{id}/reports/dismiss | admin |
//! | DELETE | /api/v1/admin/posts/{id} | admin |
//! | GET | /api/v1/admin/comments?page&size&status&postId&authorId&q&from&to&sort | admin |
//! | DELETE | /api/v1/admin/comments/{id} | admin |
//! | GET | /api/v1/admin/audit/content | admin |
//!
//! An admin who withdrew or was suspended gets 403 before anything is looked
//! up, and 503 while that cannot be told.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use blueprint_core::audit::{AuditEntryResponse, AuditParams, ReasonRequest};
use blueprint_core::error::Problem;
use blueprint_core::http::AdminUser;
use blueprint_core::query::{PageParams, PageResponse, PeriodParams, SortParams};
use blueprint_query::audit::Reason;
use blueprint_query::{SearchText, Sort, one_of};
use board_application::commands::{BoardEventFactory, MemberAccess};
use board_application::moderation::{
    CommentFilter, CommentStatus, ModeratedComment, ModeratedPost, Moderation, ModerationStore,
    PostChange, PostFilter, PostStatus,
};
use board_application::queries::{CommentSort, PostSort};
use board_domain::{Content, Title};
use serde::{Deserialize, Serialize};

use crate::http::{PostBody, problem};

pub struct AdminState<S, F, M> {
    pub moderation: Arc<Moderation<S, F, M>>,
}

impl<S, F, M> Clone for AdminState<S, F, M> {
    fn clone(&self) -> Self {
        Self {
            moderation: self.moderation.clone(),
        }
    }
}

pub fn router<S: ModerationStore, F: BoardEventFactory, M: MemberAccess>(
    state: AdminState<S, F, M>,
) -> Router {
    Router::new()
        .route("/api/v1/admin/posts", get(posts::<S, F, M>))
        .route(
            "/api/v1/admin/posts/{id}",
            get(detail::<S, F, M>)
                .put(update::<S, F, M>)
                .delete(remove::<S, F, M>),
        )
        .route("/api/v1/admin/posts/{id}/hide", post(hide::<S, F, M>))
        .route("/api/v1/admin/posts/{id}/unhide", post(unhide::<S, F, M>))
        .route(
            "/api/v1/admin/posts/{id}/reports/dismiss",
            post(dismiss_reports::<S, F, M>),
        )
        .route("/api/v1/admin/comments", get(comments::<S, F, M>))
        .route(
            "/api/v1/admin/comments/{id}",
            delete(remove_comment::<S, F, M>),
        )
        .route("/api/v1/admin/audit/content", get(content_audit::<S, F, M>))
        .with_state(state)
}

/// An empty query parameter counts as absent.
pub(crate) fn given(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub struct AdminPostParams {
    /// `visible`, `hidden` or `deleted` (also when hidden as well).
    pub status: Option<String>,
    /// `true`: only posts with open reports, deleted ones left out.
    pub reported: Option<String>,
    pub author_id: Option<String>,
    /// Part of the title, at most 100 characters, case ignored.
    pub q: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminPostSummaryResponse {
    pub id: String,
    pub author_id: String,
    /// As in `PostResponse`.
    pub author_nickname: Option<String>,
    pub title: String,
    pub created_at: i64,
    pub hidden_at: Option<i64>,
    pub deleted_at: Option<i64>,
    /// Members' reports no administrator has dealt with.
    pub open_reports: u64,
}

impl From<ModeratedPost> for AdminPostSummaryResponse {
    fn from(p: ModeratedPost) -> Self {
        Self {
            id: p.id,
            author_id: p.author_id,
            author_nickname: p.author_nickname,
            title: p.title,
            created_at: p.created_at_ms,
            hidden_at: p.hidden_at_ms,
            deleted_at: p.deleted_at_ms,
            open_reports: p.open_reports,
        }
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ReportReasonResponse {
    /// As in `ReportPost`.
    pub reason: String,
    pub count: u64,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminPostResponse {
    #[serde(flatten)]
    pub post: AdminPostSummaryResponse,
    pub content: String,
    /// The open reports by reason, most first.
    pub report_reasons: Vec<ReportReasonResponse>,
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/posts",
    operation_id = "admin_list_posts",
    tag = "admin",
    security(("bearer" = [])),
    description = "Lists posts, hidden and deleted ones included. Sorted by `createdAt`; newest first (`createdAt,desc`) by default.",
    params(PageParams, AdminPostParams, PeriodParams, SortParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<AdminPostSummaryResponse>),
        (status = 400, description = "invalid page, text, filter, date or sort", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an admin, or the admin withdrew or was suspended", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn posts<S: ModerationStore, F: BoardEventFactory, M: MemberAccess>(
    State(s): State<AdminState<S, F, M>>,
    AdminUser(actor): AdminUser,
    Query(page): Query<PageParams>,
    Query(params): Query<AdminPostParams>,
    Query(period): Query<PeriodParams>,
    Query(sort): Query<SortParams>,
) -> Result<Json<PageResponse<AdminPostSummaryResponse>>, Problem> {
    let filter = PostFilter {
        status: one_of(
            "status",
            params.status.as_deref(),
            &PostStatus::ALL.map(|s| (s.as_str(), s)),
        )?,
        reported: one_of("reported", params.reported.as_deref(), &[("true", true)])?
            .unwrap_or_default(),
        author_id: given(params.author_id),
        title: given(params.q)
            .as_deref()
            .map(SearchText::parse)
            .transpose()?,
        period: period.try_into()?,
    };
    let sort = Sort::parse(sort.sort.as_deref(), Sort::desc(PostSort::CreatedAt))?;
    let found = s
        .moderation
        .posts(&actor, &filter, &page.try_into()?, sort)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(found, Into::into)))
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/posts/{id}",
    operation_id = "admin_get_post",
    tag = "admin",
    security(("bearer" = [])),
    description = "Any post with its content, also a hidden or deleted one.",
    params(("id" = String, Path, description = "post id")),
    responses(
        (status = 200, description = "OK", body = AdminPostResponse),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an admin, or the admin withdrew or was suspended", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn detail<S: ModerationStore, F: BoardEventFactory, M: MemberAccess>(
    State(s): State<AdminState<S, F, M>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
) -> Result<Json<AdminPostResponse>, Problem> {
    let found = s.moderation.post(&actor, &id).await.map_err(problem)?;
    let reasons = found.report_reasons.into_iter();
    Ok(Json(AdminPostResponse {
        post: found.post.into(),
        content: found.content,
        report_reasons: reasons
            .map(|(reason, count)| ReportReasonResponse { reason, count })
            .collect(),
    }))
}

#[utoipa::path(
    put,
    path = "/api/v1/admin/posts/{id}",
    operation_id = "admin_update_post",
    tag = "admin",
    security(("bearer" = [])),
    description = "Replaces title and content of anyone's post, also a hidden one, which stays hidden. The author stays the same.",
    params(("id" = String, Path, description = "post id")),
    request_body = PostBody,
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "invalid title or content", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an admin, or the admin withdrew or was suspended", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "no such post, or deleted", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn update<S: ModerationStore, F: BoardEventFactory, M: MemberAccess>(
    State(s): State<AdminState<S, F, M>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
    Json(req): Json<PostBody>,
) -> Result<StatusCode, Problem> {
    let edit = PostChange::Edit {
        title: Title::parse(&req.title).map_err(|e| problem(e.into()))?,
        content: Content::parse(&req.content).map_err(|e| problem(e.into()))?,
    };
    change(s, &actor, &id, edit).await
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/posts/{id}/hide",
    operation_id = "hide_post",
    tag = "admin",
    security(("bearer" = [])),
    description = "Everyone else, the author included, gets 404 until the post is shown again. A hidden post stays hidden. Its open reports are settled.",
    params(("id" = String, Path, description = "post id")),
    request_body = ReasonRequest,
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "invalid reason", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an admin, or the admin withdrew or was suspended", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "no such post, or deleted", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn hide<S: ModerationStore, F: BoardEventFactory, M: MemberAccess>(
    State(s): State<AdminState<S, F, M>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
    Json(req): Json<ReasonRequest>,
) -> Result<StatusCode, Problem> {
    let reason = Reason::parse(&req.reason)?;
    change(s, &actor, &id, PostChange::Hide(reason)).await
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/posts/{id}/unhide",
    operation_id = "unhide_post",
    tag = "admin",
    security(("bearer" = [])),
    description = "Shows a hidden post again and settles its open reports. A visible post stays as is.",
    params(("id" = String, Path, description = "post id")),
    request_body = ReasonRequest,
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "invalid reason", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an admin, or the admin withdrew or was suspended", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "no such post, or deleted", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn unhide<S: ModerationStore, F: BoardEventFactory, M: MemberAccess>(
    State(s): State<AdminState<S, F, M>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
    Json(req): Json<ReasonRequest>,
) -> Result<StatusCode, Problem> {
    let reason = Reason::parse(&req.reason)?;
    change(s, &actor, &id, PostChange::Unhide(reason)).await
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/posts/{id}/reports/dismiss",
    operation_id = "dismiss_reports",
    tag = "admin",
    security(("bearer" = [])),
    description = "Settles the open reports of a post and shows it again if they hid it. Without open reports nothing changes: a post an administrator hid, or whose reporters were purged, is shown with unhide.",
    params(("id" = String, Path, description = "post id")),
    request_body = ReasonRequest,
    responses(
        (status = 204, description = "No Content"),
        (status = 400, description = "invalid reason", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an admin, or the admin withdrew or was suspended", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "no such post, or deleted", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn dismiss_reports<S: ModerationStore, F: BoardEventFactory, M: MemberAccess>(
    State(s): State<AdminState<S, F, M>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
    Json(req): Json<ReasonRequest>,
) -> Result<StatusCode, Problem> {
    let reason = Reason::parse(&req.reason)?;
    change(s, &actor, &id, PostChange::DismissReports(reason)).await
}

#[utoipa::path(
    delete,
    path = "/api/v1/admin/posts/{id}",
    operation_id = "admin_delete_post",
    tag = "admin",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "post id")),
    responses(
        (status = 204, description = "No Content"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an admin, or the admin withdrew or was suspended", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn remove<S: ModerationStore, F: BoardEventFactory, M: MemberAccess>(
    State(s): State<AdminState<S, F, M>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    change(s, &actor, &id, PostChange::Delete).await
}

async fn change<S: ModerationStore, F: BoardEventFactory, M: MemberAccess>(
    state: AdminState<S, F, M>,
    actor: &str,
    id: &str,
    change: PostChange,
) -> Result<StatusCode, Problem> {
    state
        .moderation
        .change_post(actor, id, &change)
        .await
        .map_err(problem)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub struct AdminCommentParams {
    /// `visible` or `deleted`: the comment's own state, whatever happened to its post.
    pub status: Option<String>,
    pub post_id: Option<String>,
    pub author_id: Option<String>,
    /// Part of the comment, at most 100 characters, case ignored.
    pub q: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminCommentResponse {
    pub id: String,
    pub post_id: String,
    pub author_id: String,
    /// As in `PostResponse`.
    pub author_nickname: Option<String>,
    pub body: String,
    pub created_at: i64,
    pub deleted_at: Option<i64>,
}

impl From<ModeratedComment> for AdminCommentResponse {
    fn from(c: ModeratedComment) -> Self {
        Self {
            id: c.id,
            post_id: c.post_id,
            author_id: c.author_id,
            author_nickname: c.author_nickname,
            body: c.body,
            created_at: c.created_at_ms,
            deleted_at: c.deleted_at_ms,
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/comments",
    operation_id = "admin_list_comments",
    tag = "admin",
    security(("bearer" = [])),
    description = "Lists comments, deleted ones and those of hidden or deleted posts included. Sorted by `createdAt`; newest first (`createdAt,desc`) by default.",
    params(PageParams, AdminCommentParams, PeriodParams, SortParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<AdminCommentResponse>),
        (status = 400, description = "invalid page, text, filter, date or sort", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an admin, or the admin withdrew or was suspended", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn comments<S: ModerationStore, F: BoardEventFactory, M: MemberAccess>(
    State(s): State<AdminState<S, F, M>>,
    AdminUser(actor): AdminUser,
    Query(page): Query<PageParams>,
    Query(params): Query<AdminCommentParams>,
    Query(period): Query<PeriodParams>,
    Query(sort): Query<SortParams>,
) -> Result<Json<PageResponse<AdminCommentResponse>>, Problem> {
    let filter = CommentFilter {
        status: one_of(
            "status",
            params.status.as_deref(),
            &CommentStatus::ALL.map(|s| (s.as_str(), s)),
        )?,
        post_id: given(params.post_id),
        author_id: given(params.author_id),
        body: given(params.q)
            .as_deref()
            .map(SearchText::parse)
            .transpose()?,
        period: period.try_into()?,
    };
    let sort = Sort::parse(sort.sort.as_deref(), Sort::desc(CommentSort::CreatedAt))?;
    let found = s
        .moderation
        .comments(&actor, &filter, &page.try_into()?, sort)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(found, Into::into)))
}

#[utoipa::path(
    delete,
    path = "/api/v1/admin/comments/{id}",
    operation_id = "admin_delete_comment",
    tag = "admin",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "comment id")),
    responses(
        (status = 204, description = "No Content"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an admin, or the admin withdrew or was suspended", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn remove_comment<S: ModerationStore, F: BoardEventFactory, M: MemberAccess>(
    State(s): State<AdminState<S, F, M>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    s.moderation
        .delete_comment(&actor, &id)
        .await
        .map_err(problem)?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/audit/content",
    operation_id = "list_content_audit",
    tag = "admin",
    security(("bearer" = [])),
    description = "What administrators changed about posts, comments and files, newest first.",
    params(PageParams, AuditParams, PeriodParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<AuditEntryResponse>),
        (status = 400, description = "invalid page or date", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an admin, or the admin withdrew or was suspended", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn content_audit<S: ModerationStore, F: BoardEventFactory, M: MemberAccess>(
    State(s): State<AdminState<S, F, M>>,
    AdminUser(actor): AdminUser,
    Query(page): Query<PageParams>,
    Query(params): Query<AuditParams>,
    Query(period): Query<PeriodParams>,
) -> Result<Json<PageResponse<AuditEntryResponse>>, Problem> {
    let found = s
        .moderation
        .audit(
            &actor,
            &params.filter(period.try_into()?),
            &page.try_into()?,
        )
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(found, Into::into)))
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(
    posts,
    detail,
    update,
    hide,
    unhide,
    dismiss_reports,
    remove,
    comments,
    remove_comment,
    content_audit
))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use axum::body::{Body, to_bytes};
    use axum::http::{Method, Request};
    use board_application::commands::BoardCommands;
    use board_application::queries::BoardQueries;
    use board_application::reports::Reports;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;
    use crate::admin_db::SeaOrmModerationStore;
    use crate::db::{SeaOrmPostStore, testing};
    use crate::events::EnvelopeFactory;
    use crate::http::{self, HttpState};
    use crate::members::testing::Members;
    use crate::read_db::SeaOrmBoardReadModel;
    use crate::reports_db::SeaOrmReportStore;
    use crate::reports_http::{self, ReportState};

    /// The public and the administrators' routes over one database, with a
    /// post by "u1".
    async fn app() -> (Router, String) {
        let db = testing::sqlite().await;
        let commands = BoardCommands::new(
            SeaOrmPostStore::new(db.clone()),
            EnvelopeFactory,
            Members,
            crate::likes_db::SeaOrmLikeStore::new(db.clone()),
        );
        let post = commands.create_post("u1", "Title", "body").await.unwrap();
        let public = http::router(HttpState {
            commands: Arc::new(commands),
            queries: Arc::new(BoardQueries::new(SeaOrmBoardReadModel::new(db.clone()))),
        });
        let admin = router(AdminState {
            moderation: Arc::new(Moderation::new(
                SeaOrmModerationStore::new(db.clone()),
                EnvelopeFactory,
                Members,
            )),
        });
        let reports = reports_http::router(ReportState {
            reports: Arc::new(Reports::new(
                SeaOrmReportStore::new(db),
                EnvelopeFactory,
                Members,
                NonZeroU64::new(3).unwrap(),
            )),
        });
        (public.merge(admin).merge(reports), post)
    }

    /// Sends a request as `user`, with the role "admin" unless it is "u1" or
    /// "u2"; "" sends none.
    async fn send(
        app: &Router,
        method: Method,
        uri: &str,
        user: &str,
        body: &str,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if !user.is_empty() {
            req = req.header("x-user-id", user);
        }
        if !matches!(user, "" | "u1" | "u2") {
            req = req.header("x-user-role", "admin");
        }
        let req = req.body(Body::from(body.to_string())).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    const REASON: &str = r#"{"reason":" spam "}"#;
    const EDIT: &str = r#"{"title":" New ","content":"text"}"#;

    #[tokio::test]
    async fn every_route_needs_an_acting_admin() {
        let (app, post) = app().await;
        let one = format!("/api/v1/admin/posts/{post}");
        for (method, uri) in [
            (Method::GET, "/api/v1/admin/posts".to_string()),
            (Method::GET, one.clone()),
            (Method::PUT, one.clone()),
            (Method::POST, format!("{one}/hide")),
            (Method::POST, format!("{one}/unhide")),
            (Method::POST, format!("{one}/reports/dismiss")),
            (Method::DELETE, one.clone()),
            (Method::GET, "/api/v1/admin/comments".to_string()),
            (Method::DELETE, "/api/v1/admin/comments/c1".to_string()),
            (Method::GET, "/api/v1/admin/audit/content".to_string()),
        ] {
            for (user, want) in [
                ("", StatusCode::UNAUTHORIZED),
                ("u1", StatusCode::FORBIDDEN),
                ("withdrawn", StatusCode::FORBIDDEN),
                ("down", StatusCode::SERVICE_UNAVAILABLE),
            ] {
                let body = if method == Method::PUT { EDIT } else { REASON };
                let (status, _) = send(&app, method.clone(), &uri, user, body).await;
                assert_eq!(status, want, "{method} {uri} as {user:?}");
            }
        }
        let (status, _) = send(&app, Method::GET, &format!("/api/v1/posts/{post}"), "", "").await;
        assert_eq!(status, StatusCode::OK, "nothing changed");
    }

    #[tokio::test]
    async fn a_hidden_post_is_gone_for_everyone_but_admins() {
        let (app, post) = app().await;
        let (public, admin) = (
            format!("/api/v1/posts/{post}"),
            format!("/api/v1/admin/posts/{post}"),
        );
        let comments = format!("{public}/comments");
        let (status, _) = send(&app, Method::POST, &comments, "u2", r#"{"body":"hi"}"#).await;
        assert_eq!(status, StatusCode::CREATED);

        for _ in 0..2 {
            let (status, _) =
                send(&app, Method::POST, &format!("{admin}/hide"), "a1", REASON).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        for (method, uri, body) in [
            (Method::GET, &public, ""),
            (Method::GET, &comments, ""),
            (Method::POST, &comments, r#"{"body":"late"}"#),
            (Method::PUT, &public, r#"{"title":"t","content":"c"}"#),
            (Method::DELETE, &public, ""),
        ] {
            let (status, _) = send(&app, method.clone(), uri, "u1", body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        }
        let (_, list) = send(&app, Method::GET, "/api/v1/posts", "", "").await;
        assert_eq!(list["totalElements"], 0);
        let (status, seen) = send(&app, Method::GET, &admin, "a1", "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (&seen["content"], &seen["title"]),
            (&"body".into(), &"Title".into())
        );
        assert!(
            seen["hiddenAt"].is_i64() && seen["deletedAt"].is_null(),
            "{seen}"
        );
        assert_eq!(seen["openReports"], 0);
        assert_eq!(seen["reportReasons"], serde_json::json!([]));

        let (status, _) = send(&app, Method::POST, &format!("{admin}/unhide"), "a1", REASON).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, back) = send(&app, Method::GET, &comments, "", "").await;
        assert_eq!(back["totalElements"], 1);

        let (_, log) = send(&app, Method::GET, "/api/v1/admin/audit/content", "a1", "").await;
        let actions: Vec<_> = log["items"].as_array().unwrap().iter().collect();
        assert_eq!(actions.len(), 2, "hiding a hidden post leaves no entry");
        assert_eq!(actions[0]["action"], "post.unhide");
        assert_eq!(actions[1]["detail"]["reason"], "spam");
        assert_eq!(actions[1]["targetId"], post.as_str());
    }

    #[tokio::test]
    async fn dismissing_settles_reports_but_never_shows_what_an_admin_hid() {
        let (app, post) = app().await;
        let admin = format!("/api/v1/admin/posts/{post}");
        let dismiss = format!("{admin}/reports/dismiss");
        let reported = "/api/v1/admin/posts?reported=true";
        let report = format!("/api/v1/posts/{post}/reports");
        let (_, none) = send(&app, Method::GET, reported, "a1", "").await;
        assert_eq!(none["totalElements"], 0);

        let (status, _) = send(&app, Method::POST, &report, "u2", r#"{"reason":"spam"}"#).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, found) = send(&app, Method::GET, reported, "a1", "").await;
        assert_eq!(found["items"][0]["openReports"], 1);
        let (_, seen) = send(&app, Method::GET, &admin, "a1", "").await;
        let reasons = serde_json::json!([{ "reason": "spam", "count": 1 }]);
        assert_eq!(seen["reportReasons"], reasons);

        let hide = format!("{admin}/hide");
        for uri in [&dismiss, &hide, &dismiss] {
            let (status, _) = send(&app, Method::POST, uri, "a1", REASON).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
        }
        let (_, seen) = send(&app, Method::GET, &admin, "a1", "").await;
        assert!(seen["hiddenAt"].is_i64(), "{seen}");
        let (_, log) = send(&app, Method::GET, "/api/v1/admin/audit/content", "a1", "").await;
        let entries = log["items"].as_array().unwrap().iter();
        let actions: Vec<_> = entries.map(|e| e["action"].as_str().unwrap()).collect();
        assert_eq!(actions, ["post.hide", "post.dismiss_reports"]);
    }

    #[tokio::test]
    async fn an_admin_edits_anyones_post() {
        let (app, post) = app().await;
        let admin = format!("/api/v1/admin/posts/{post}");
        let long = format!(r#"{{"title":"{}","content":"c"}}"#, "t".repeat(201));
        for (uri, body, want) in [
            (
                &admin,
                r#"{"title":" ","content":"c"}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                &admin,
                r#"{"title":"t","content":""}"#,
                StatusCode::BAD_REQUEST,
            ),
            (&admin, long.as_str(), StatusCode::BAD_REQUEST),
            (
                &"/api/v1/admin/posts/missing".to_string(),
                EDIT,
                StatusCode::NOT_FOUND,
            ),
            (&admin, EDIT, StatusCode::NO_CONTENT),
        ] {
            let (status, _) = send(&app, Method::PUT, uri, "a1", body).await;
            assert_eq!(status, want, "{uri} {body}");
        }
        let (_, seen) = send(&app, Method::GET, &format!("/api/v1/posts/{post}"), "", "").await;
        assert_eq!(seen["title"], "New");
        assert_eq!(seen["content"], "text");
        assert_eq!(seen["authorId"], "u1");
        let (_, log) = send(&app, Method::GET, "/api/v1/admin/audit/content", "a1", "").await;
        assert_eq!(log["totalElements"], 1);
        assert_eq!(log["items"][0]["action"], "post.edit");
        assert_eq!(log["items"][0]["actorId"], "a1");
        let blank = r#"{"title":" ","content":"c"}"#;
        for (user, want) in [
            ("u1", StatusCode::FORBIDDEN),
            ("withdrawn", StatusCode::BAD_REQUEST),
            ("down", StatusCode::BAD_REQUEST),
        ] {
            let (status, _) = send(&app, Method::PUT, &admin, user, blank).await;
            assert_eq!(status, want, "the role, then the text, as {user}");
        }

        send(&app, Method::DELETE, &admin, "a1", "").await;
        let (status, _) = send(&app, Method::PUT, &admin, "a1", EDIT).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "a deleted post stays as is");
    }

    #[tokio::test]
    async fn an_admin_removes_a_hidden_post_once() {
        let (app, post) = app().await;
        let admin = format!("/api/v1/admin/posts/{post}");
        send(&app, Method::POST, &format!("{admin}/hide"), "a1", REASON).await;
        let (status, _) = send(&app, Method::DELETE, &admin, "a1", "").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        for (method, uri) in [
            (Method::DELETE, admin.clone()),
            (Method::POST, format!("{admin}/hide")),
            (Method::POST, format!("{admin}/unhide")),
            (Method::POST, format!("{admin}/reports/dismiss")),
            (Method::DELETE, "/api/v1/admin/posts/missing".to_string()),
            (Method::GET, "/api/v1/admin/posts/missing".to_string()),
        ] {
            let (status, _) = send(&app, method.clone(), &uri, "a1", REASON).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        }
        let (status, seen) = send(&app, Method::GET, &admin, "a1", "").await;
        assert_eq!(status, StatusCode::OK, "a deleted post stays readable");
        assert!(seen["deletedAt"].is_i64());
        let uri = "/api/v1/admin/audit/content?action=post.delete";
        let (_, log) = send(&app, Method::GET, uri, "a1", "").await;
        assert_eq!(log["totalElements"], 1);
        assert_eq!(log["items"][0]["detail"]["authorId"], "u1");
    }

    #[tokio::test]
    async fn comments_are_deleted_by_their_author_or_an_admin() {
        let (app, post) = app().await;
        let comments = format!("/api/v1/posts/{post}/comments");
        let mut ids = Vec::new();
        for body in [r#"{"body":"one"}"#, r#"{"body":"two"}"#] {
            let (_, made) = send(&app, Method::POST, &comments, "u2", body).await;
            ids.push(made["id"].as_str().unwrap().to_string());
        }
        let own = format!("{comments}/{}", ids[0]);
        for (user, want) in [
            ("", StatusCode::UNAUTHORIZED),
            ("u1", StatusCode::FORBIDDEN),
            ("withdrawn", StatusCode::FORBIDDEN),
            ("u2", StatusCode::NO_CONTENT),
            ("u2", StatusCode::NOT_FOUND),
        ] {
            let (status, _) = send(&app, Method::DELETE, &own, user, "").await;
            assert_eq!(status, want, "as {user:?}");
        }
        let any = format!("/api/v1/admin/comments/{}", ids[1]);
        for want in [StatusCode::NO_CONTENT, StatusCode::NOT_FOUND] {
            assert_eq!(send(&app, Method::DELETE, &any, "a1", "").await.0, want);
        }
        let (_, left) = send(&app, Method::GET, &comments, "", "").await;
        assert_eq!(left["totalElements"], 0);
        let uri = format!("/api/v1/admin/comments?status=deleted&postId={post}&q=TWO");
        let (_, seen) = send(&app, Method::GET, &uri, "a1", "").await;
        assert_eq!(seen["totalElements"], 1);
        assert_eq!(seen["items"][0]["body"], "two");
        assert!(seen["items"][0]["deletedAt"].is_i64());
        let uri = "/api/v1/admin/comments?status=hidden";
        let (status, body) = send(&app, Method::GET, uri, "a1", "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["detail"], "status must be one of: visible, deleted");
    }

    #[tokio::test]
    async fn bad_filters_and_reasons_are_refused() {
        let (app, post) = app().await;
        for (query, detail) in [
            ("reported=false", "reported must be one of: true"),
            (
                "status=gone",
                "status must be one of: visible, hidden, deleted",
            ),
            (
                "sort=title,asc",
                "sort must be <field>,asc or <field>,desc; fields: createdAt",
            ),
        ] {
            let uri = format!("/api/v1/admin/posts?{query}");
            let (status, body) = send(&app, Method::GET, &uri, "a1", "").await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            assert_eq!(body["detail"], detail);
        }
        let uri = "/api/v1/admin/posts?status=&reported=&authorId=&q=&sort=";
        let (_, all) = send(&app, Method::GET, uri, "a1", "").await;
        assert_eq!(all["totalElements"], 1, "empty filters count as absent");
        let uri = format!("/api/v1/admin/posts/{post}/hide");
        let (status, body) = send(&app, Method::POST, &uri, "a1", r#"{"reason":" "}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["detail"], "reason must be 1 to 500 characters");
    }
}
