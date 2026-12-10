//! REST API, reached through the edge proxy.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | GET | /api/v1/posts?page&size&from&to | public |
//! | POST | /api/v1/posts | member |
//! | GET | /api/v1/posts/{id} | public |
//! | PUT | /api/v1/posts/{id} | author |
//! | DELETE | /api/v1/posts/{id} | author |
//! | GET | /api/v1/posts/{id}/comments?page&size | public |
//! | POST | /api/v1/posts/{id}/comments | member |
//! | DELETE | /api/v1/admin/posts/{id} | admin |
//!
//! `from` and `to` are dates (`YYYY-MM-DD`, UTC): `from` inclusive, `to`
//! inclusive as a whole day.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::{AdminUser, AuthUser};
use board_application::{
    AppError, BoardRepository, BoardService, CommentEventFactory, MemberDirectory, PostQuery,
};
use board_domain::{Comment, Post};
use serde::{Deserialize, Serialize};
use time::Date;
use time::macros::format_description;

pub struct HttpState<R, F, M> {
    pub board: Arc<BoardService<R, F, M>>,
}

impl<R, F, M> Clone for HttpState<R, F, M> {
    fn clone(&self) -> Self {
        Self {
            board: self.board.clone(),
        }
    }
}

pub fn router<R: BoardRepository, F: CommentEventFactory, M: MemberDirectory>(
    state: HttpState<R, F, M>,
) -> Router {
    Router::new()
        .route(
            "/api/v1/posts",
            get(list::<R, F, M>).post(create::<R, F, M>),
        )
        .route(
            "/api/v1/posts/{id}",
            get(detail::<R, F, M>)
                .put(update::<R, F, M>)
                .delete(remove::<R, F, M>),
        )
        .route(
            "/api/v1/posts/{id}/comments",
            get(comments::<R, F, M>).post(add_comment::<R, F, M>),
        )
        .route("/api/v1/admin/posts/{id}", delete(admin_remove::<R, F, M>))
        .with_state(state)
}

fn problem(e: AppError) -> Problem {
    match e {
        AppError::Invalid(d) => Problem::bad_request(d.to_string()),
        AppError::InvalidQuery(m) => Problem::bad_request(m),
        AppError::NotFound => Problem::not_found(),
        AppError::Forbidden => Problem::new(StatusCode::FORBIDDEN, None),
        AppError::Unavailable(m) => {
            tracing::warn!(error = %m, "dependency unavailable");
            Problem::new(StatusCode::SERVICE_UNAVAILABLE, None)
        }
        AppError::Infra(m) => Problem::internal(m),
    }
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PostResponse {
    id: String,
    author_id: String,
    title: String,
    content: String,
    created_at: i64,
}

impl From<Post> for PostResponse {
    fn from(p: Post) -> Self {
        Self {
            id: p.id,
            author_id: p.author_id,
            title: p.title.as_str().to_string(),
            content: p.content.as_str().to_string(),
            created_at: p.created_at_ms,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommentResponse {
    id: String,
    author_id: String,
    body: String,
    created_at: i64,
}

impl From<Comment> for CommentResponse {
    fn from(c: Comment) -> Self {
        Self {
            id: c.id,
            author_id: c.author_id,
            body: c.body.as_str().to_string(),
            created_at: c.created_at_ms,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PageResponse<T> {
    items: Vec<T>,
    page: u64,
    size: u64,
    total_elements: u64,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListParams {
    #[serde(default)]
    page: u64,
    #[serde(default)]
    size: u64,
    /// First day, `YYYY-MM-DD` (UTC), inclusive.
    from: Option<String>,
    /// Last day, `YYYY-MM-DD` (UTC), inclusive.
    to: Option<String>,
}

fn day_start_ms(raw: &str) -> Result<i64, Problem> {
    let d = Date::parse(raw, format_description!("[year]-[month]-[day]"))
        .map_err(|_| Problem::bad_request("dates use YYYY-MM-DD"))?;
    Ok((d.midnight().assume_utc().unix_timestamp_nanos() / 1_000_000) as i64)
}

#[utoipa::path(
    get,
    path = "/api/v1/posts",
    operation_id = "list_posts",
    tag = "posts",
    params(ListParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<PostResponse>),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn list<R: BoardRepository, F: CommentEventFactory, M: MemberDirectory>(
    State(s): State<HttpState<R, F, M>>,
    Query(p): Query<ListParams>,
) -> Result<Json<PageResponse<PostResponse>>, Problem> {
    const DAY_MS: i64 = 86_400_000;
    let q = PostQuery {
        page: p.page,
        size: p.size,
        from_ms: p.from.as_deref().map(day_start_ms).transpose()?,
        to_ms: p
            .to
            .as_deref()
            .map(|t| day_start_ms(t).map(|ms| ms + DAY_MS))
            .transpose()?,
    };
    let page = s.board.list_posts(q).await.map_err(problem)?;
    Ok(Json(PageResponse {
        items: page.items.into_iter().map(Into::into).collect(),
        page: page.page,
        size: page.size,
        total_elements: page.total_elements,
    }))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct PostBody {
    title: String,
    content: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/posts",
    operation_id = "create_post",
    tag = "posts",
    security(("bearer" = [])),
    request_body = PostBody,
    responses(
        (status = 201, description = "Created", body = PostResponse),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "the member is withdrawn or unknown", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn create<R: BoardRepository, F: CommentEventFactory, M: MemberDirectory>(
    State(s): State<HttpState<R, F, M>>,
    AuthUser(user_id): AuthUser,
    Json(req): Json<PostBody>,
) -> Result<(StatusCode, Json<PostResponse>), Problem> {
    let post = s
        .board
        .create_post(&user_id, &req.title, &req.content)
        .await
        .map_err(problem)?;
    Ok((StatusCode::CREATED, Json(post.into())))
}

#[utoipa::path(
    get,
    path = "/api/v1/posts/{id}",
    operation_id = "get_post",
    tag = "posts",
    params(("id" = String, Path, description = "post id")),
    responses(
        (status = 200, description = "OK", body = PostResponse),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn detail<R: BoardRepository, F: CommentEventFactory, M: MemberDirectory>(
    State(s): State<HttpState<R, F, M>>,
    Path(id): Path<String>,
) -> Result<Json<PostResponse>, Problem> {
    Ok(Json(s.board.get_post(&id).await.map_err(problem)?.into()))
}

#[utoipa::path(
    put,
    path = "/api/v1/posts/{id}",
    operation_id = "update_post",
    tag = "posts",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "post id")),
    request_body = PostBody,
    responses(
        (status = 200, description = "OK", body = PostResponse),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not the author, or the member is withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn update<R: BoardRepository, F: CommentEventFactory, M: MemberDirectory>(
    State(s): State<HttpState<R, F, M>>,
    AuthUser(user_id): AuthUser,
    Path(id): Path<String>,
    Json(req): Json<PostBody>,
) -> Result<Json<PostResponse>, Problem> {
    let post = s
        .board
        .update_post(&id, &user_id, &req.title, &req.content)
        .await
        .map_err(problem)?;
    Ok(Json(post.into()))
}

#[utoipa::path(
    delete,
    path = "/api/v1/posts/{id}",
    operation_id = "delete_post",
    tag = "posts",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "post id")),
    responses(
        (status = 204, description = "No Content"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not the author", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn remove<R: BoardRepository, F: CommentEventFactory, M: MemberDirectory>(
    State(s): State<HttpState<R, F, M>>,
    AuthUser(user_id): AuthUser,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    s.board.delete_post(&id, &user_id).await.map_err(problem)?;
    Ok(StatusCode::NO_CONTENT)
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
        (status = 403, description = "not an admin (checked before the post is looked up)", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn admin_remove<R: BoardRepository, F: CommentEventFactory, M: MemberDirectory>(
    State(s): State<HttpState<R, F, M>>,
    AdminUser(admin_id): AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    let post = s.board.delete_post_as_admin(&id).await.map_err(problem)?;
    tracing::info!(post_id = %id, author_id = %post.author_id, admin_id = %admin_id, "admin removed a post");
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PageParams {
    #[serde(default)]
    page: u64,
    #[serde(default)]
    size: u64,
}

#[utoipa::path(
    get,
    path = "/api/v1/posts/{id}/comments",
    operation_id = "list_comments",
    tag = "posts",
    params(("id" = String, Path, description = "post id"), PageParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<CommentResponse>),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn comments<R: BoardRepository, F: CommentEventFactory, M: MemberDirectory>(
    State(s): State<HttpState<R, F, M>>,
    Path(id): Path<String>,
    Query(p): Query<PageParams>,
) -> Result<Json<PageResponse<CommentResponse>>, Problem> {
    let page = s
        .board
        .comments(&id, p.page, p.size)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse {
        items: page.items.into_iter().map(Into::into).collect(),
        page: page.page,
        size: page.size,
        total_elements: page.total_elements,
    }))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct AddComment {
    body: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/posts/{id}/comments",
    operation_id = "add_comment",
    tag = "posts",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "post id")),
    request_body = AddComment,
    responses(
        (status = 201, description = "Created", body = CommentResponse),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "the member is withdrawn or unknown", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn add_comment<R: BoardRepository, F: CommentEventFactory, M: MemberDirectory>(
    State(s): State<HttpState<R, F, M>>,
    AuthUser(user_id): AuthUser,
    Path(id): Path<String>,
    Json(req): Json<AddComment>,
) -> Result<(StatusCode, Json<CommentResponse>), Problem> {
    let c = s
        .board
        .add_comment(&id, &user_id, &req.body)
        .await
        .map_err(problem)?;
    Ok((StatusCode::CREATED, Json(c.into())))
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(
    list,
    create,
    detail,
    update,
    remove,
    admin_remove,
    comments,
    add_comment
))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::db::{SeaOrmBoardRepository, testing};
    use crate::events::EnvelopeFactory;
    use crate::members::testing::Members;

    #[tokio::test]
    async fn create_requires_member_and_list_is_public() {
        let repo = SeaOrmBoardRepository::new(testing::sqlite().await);
        let app = router(HttpState {
            board: Arc::new(BoardService::new(repo, EnvelopeFactory, Members)),
        });

        let body = r#"{"title":"t","content":"c"}"#;
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/posts")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/posts")
                    .header("content-type", "application/json")
                    .header("x-user-id", "u1")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);

        // A valid token of a member who has since withdrawn.
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/v1/posts")
                    .header("content-type", "application/json")
                    .header("x-user-id", "withdrawn")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        let created = app
            .clone()
            .oneshot(
                Request::post("/api/v1/posts")
                    .header("content-type", "application/json")
                    .header("x-user-id", "u1")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(created.into_body(), usize::MAX)
            .await
            .unwrap();
        let id = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let edit = |user: Option<&str>| {
            let mut req = Request::put(format!("/api/v1/posts/{id}"))
                .header("content-type", "application/json");
            if let Some(u) = user {
                req = req.header("x-user-id", u);
            }
            req.body(Body::from(r#"{"title":"edited","content":"c2"}"#))
                .unwrap()
        };
        let res = app.clone().oneshot(edit(None)).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let res = app.clone().oneshot(edit(Some("u2"))).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let res = app.clone().oneshot(edit(Some("u1"))).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["title"], "edited");
        assert_eq!(json["authorId"], "u1");

        let res = app
            .clone()
            .oneshot(
                Request::get("/api/v1/posts?from=2000-01-01&to=2999-12-31")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let res = app
            .oneshot(
                Request::get("/api/v1/posts?from=yesterday")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn an_admin_removes_any_post() {
        let repo = SeaOrmBoardRepository::new(testing::sqlite().await);
        let board = Arc::new(BoardService::new(repo, EnvelopeFactory, Members));
        let id = board.create_post("u1", "t", "c").await.unwrap().id;
        let app = router(HttpState { board });
        let remove = |user: &str, role: Option<&str>, post: &str| {
            let mut req =
                Request::delete(format!("/api/v1/admin/posts/{post}")).header("x-user-id", user);
            if let Some(r) = role {
                req = req.header("x-user-role", r);
            }
            req.body(Body::empty()).unwrap()
        };
        let status = |req: Request<Body>| {
            let app = app.clone();
            async move { app.oneshot(req).await.unwrap().status() }
        };
        assert_eq!(
            status(remove("u1", None, &id)).await,
            StatusCode::FORBIDDEN,
            "the author is not an admin"
        );
        assert_eq!(
            status(remove("a1", Some("admin"), "missing")).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status(remove("a1", Some("admin"), &id)).await,
            StatusCode::NO_CONTENT
        );
        let detail = Request::get(format!("/api/v1/posts/{id}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(detail).await, StatusCode::NOT_FOUND);
    }
}
