//! Members' reports.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | POST | /api/v1/posts/{id}/reports | member |

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::post;
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use board_application::commands::{BoardEventFactory, MemberAccess};
use board_application::reports::{ReportStore, Reports};
use serde::Deserialize;

use crate::http::no_content;

pub struct ReportState<S, F, M> {
    pub reports: Arc<Reports<S, F, M>>,
}

impl<S, F, M> Clone for ReportState<S, F, M> {
    fn clone(&self) -> Self {
        Self {
            reports: self.reports.clone(),
        }
    }
}

pub fn router<S: ReportStore, F: BoardEventFactory, M: MemberAccess>(
    state: ReportState<S, F, M>,
) -> Router {
    Router::new()
        .route("/api/v1/posts/{id}/reports", post(report::<S, F, M>))
        .with_state(state)
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct ReportPost {
    /// `spam`, `abuse`, `sexual`, `privacy`, `illegal` or `other`.
    reason: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/posts/{id}/reports",
    operation_id = "report_post",
    tag = "posts",
    description = "Reports a post to the administrators. Reports from enough members hide it until one decides. A member's first report counts; repeating it changes nothing.",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "post id")),
    request_body = ReportPost,
    responses(
        (status = 204, description = "No Content: the member reported the post"),
        (status = 400, description = "unknown reason", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "the member's own post, or the member is withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable, or the post is busy; only a busy post carries Retry-After", body = Problem, content_type = "application/problem+json",
            headers(("Retry-After" = u64, description = "Seconds to wait before retrying a busy post"))),
    ),
)]
async fn report<S: ReportStore, F: BoardEventFactory, M: MemberAccess>(
    State(s): State<ReportState<S, F, M>>,
    AuthUser(user_id): AuthUser,
    Path(id): Path<String>,
    Json(req): Json<ReportPost>,
) -> Response {
    no_content(s.reports.report_post(&id, &user_id, &req.reason).await)
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(report))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use board_application::commands::PostStore;
    use board_domain::{Content, Title};
    use tower::ServiceExt;

    use super::*;
    use crate::db::{SeaOrmPostStore, testing};
    use crate::events::EnvelopeFactory;
    use crate::members::testing::Members;
    use crate::reports_db::SeaOrmReportStore;

    #[tokio::test]
    async fn members_report_the_posts_of_others() {
        let db = testing::sqlite().await;
        let (title, content) = (Title::parse("t").unwrap(), Content::parse("c").unwrap());
        let post = SeaOrmPostStore::new(db.clone())
            .insert_post("author", title, content, &EnvelopeFactory)
            .await
            .unwrap();
        let app = router(ReportState {
            reports: Arc::new(Reports::new(
                SeaOrmReportStore::new(db),
                EnvelopeFactory,
                Members,
                NonZeroU64::new(2).unwrap(),
            )),
        });
        let send = async |id: &str, user: &str, reason: &str| {
            let mut req = Request::post(format!("/api/v1/posts/{id}/reports"))
                .header("content-type", "application/json");
            if !user.is_empty() {
                req = req.header("x-user-id", user);
            }
            let body = Body::from(format!(r#"{{"reason":"{reason}"}}"#));
            let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
            let status = res.status();
            let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8(bytes.to_vec()).unwrap())
        };
        let long = "p".repeat(200);
        for (id, user, reason, want) in [
            (post.as_str(), "", "spam", StatusCode::UNAUTHORIZED),
            (&post, "u1", "boring", StatusCode::BAD_REQUEST),
            (&post, "author", "spam", StatusCode::FORBIDDEN),
            (&post, "withdrawn", "spam", StatusCode::FORBIDDEN),
            (&post, "down", "spam", StatusCode::SERVICE_UNAVAILABLE),
            ("missing", "u1", "spam", StatusCode::NOT_FOUND),
            (&long, "u1", "spam", StatusCode::NOT_FOUND),
            (&post, "u1", "spam", StatusCode::NO_CONTENT),
            (&post, "u1", "abuse", StatusCode::NO_CONTENT),
            (&post, "u2", "spam", StatusCode::NO_CONTENT),
            (&post, "u3", "spam", StatusCode::NOT_FOUND),
        ] {
            let (status, body) = send(id, user, reason).await;
            assert_eq!(status, want, "{id} {user:?} {reason}: {body}");
        }
    }
}
