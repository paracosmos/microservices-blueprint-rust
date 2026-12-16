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
//!
//! Writes run a command, then answer with the query-side view of what they
//! changed; reads use queries only. Both sides use one database, so the view
//! already holds the change. A post deleted between the two answers 404,
//! as any later read would.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::{AdminUser, AuthUser};
use board_application::AppError;
use board_application::commands::{BoardCommands, BoardEventFactory, MemberAccess, PostStore};
use board_application::queries::{BoardQueries, BoardReadModel, CommentView, PostQuery, PostView};
use serde::{Deserialize, Serialize};
use time::Date;
use time::macros::format_description;

pub struct HttpState<S, F, M, Q> {
    pub commands: Arc<BoardCommands<S, F, M>>,
    pub queries: Arc<BoardQueries<Q>>,
}

impl<S, F, M, Q> Clone for HttpState<S, F, M, Q> {
    fn clone(&self) -> Self {
        Self {
            commands: self.commands.clone(),
            queries: self.queries.clone(),
        }
    }
}

pub fn router<S: PostStore, F: BoardEventFactory, M: MemberAccess, Q: BoardReadModel>(
    state: HttpState<S, F, M, Q>,
) -> Router {
    Router::new()
        .route(
            "/api/v1/posts",
            get(list::<S, F, M, Q>).post(create::<S, F, M, Q>),
        )
        .route(
            "/api/v1/posts/{id}",
            get(detail::<S, F, M, Q>)
                .put(update::<S, F, M, Q>)
                .delete(remove::<S, F, M, Q>),
        )
        .route(
            "/api/v1/posts/{id}/comments",
            get(comments::<S, F, M, Q>).post(add_comment::<S, F, M, Q>),
        )
        .route(
            "/api/v1/admin/posts/{id}",
            delete(admin_remove::<S, F, M, Q>),
        )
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
        AppError::Infra(m) | AppError::InvalidEvent(m) => Problem::internal(m),
    }
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PostResponse {
    id: String,
    author_id: String,
    /// The author's current nickname; null when the author withdrew, was
    /// purged, or is not known to board yet (eventually consistent).
    author_nickname: Option<String>,
    title: String,
    content: String,
    created_at: i64,
}

impl From<PostView> for PostResponse {
    fn from(p: PostView) -> Self {
        Self {
            id: p.id,
            author_id: p.author_id,
            author_nickname: p.author_nickname,
            title: p.title,
            content: p.content,
            created_at: p.created_at_ms,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommentResponse {
    id: String,
    author_id: String,
    /// As in [`PostResponse`].
    author_nickname: Option<String>,
    body: String,
    created_at: i64,
}

impl From<CommentView> for CommentResponse {
    fn from(c: CommentView) -> Self {
        Self {
            id: c.id,
            author_id: c.author_id,
            author_nickname: c.author_nickname,
            body: c.body,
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
async fn list<S: PostStore, F: BoardEventFactory, M: MemberAccess, Q: BoardReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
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
    let page = s.queries.posts(q).await.map_err(problem)?;
    Ok(Json(PageResponse {
        items: page.items.into_iter().map(PostResponse::from).collect(),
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
        (status = 403, description = "the member is withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn create<S: PostStore, F: BoardEventFactory, M: MemberAccess, Q: BoardReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    AuthUser(user_id): AuthUser,
    Json(req): Json<PostBody>,
) -> Result<(StatusCode, Json<PostResponse>), Problem> {
    let id = s
        .commands
        .create_post(&user_id, &req.title, &req.content)
        .await
        .map_err(problem)?;
    let post = s.queries.post(&id).await.map_err(problem)?;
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
async fn detail<S: PostStore, F: BoardEventFactory, M: MemberAccess, Q: BoardReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    Path(id): Path<String>,
) -> Result<Json<PostResponse>, Problem> {
    let post = s.queries.post(&id).await.map_err(problem)?;
    Ok(Json(post.into()))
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
async fn update<S: PostStore, F: BoardEventFactory, M: MemberAccess, Q: BoardReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    AuthUser(user_id): AuthUser,
    Path(id): Path<String>,
    Json(req): Json<PostBody>,
) -> Result<Json<PostResponse>, Problem> {
    s.commands
        .update_post(&id, &user_id, &req.title, &req.content)
        .await
        .map_err(problem)?;
    let post = s.queries.post(&id).await.map_err(problem)?;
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
        (status = 403, description = "not the author, or the member is withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn remove<S: PostStore, F: BoardEventFactory, M: MemberAccess, Q: BoardReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    AuthUser(user_id): AuthUser,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    s.commands
        .delete_post(&id, &user_id)
        .await
        .map_err(problem)?;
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
        (status = 403, description = "not an admin, or the admin is withdrawn (checked before the post is looked up)", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn admin_remove<S: PostStore, F: BoardEventFactory, M: MemberAccess, Q: BoardReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    AdminUser(admin_id): AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    let author_id = s
        .commands
        .delete_post_as_admin(&id, &admin_id)
        .await
        .map_err(problem)?;
    tracing::info!(post_id = %id, author_id = %author_id, admin_id = %admin_id, "admin removed a post");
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
async fn comments<S: PostStore, F: BoardEventFactory, M: MemberAccess, Q: BoardReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    Path(id): Path<String>,
    Query(p): Query<PageParams>,
) -> Result<Json<PageResponse<CommentResponse>>, Problem> {
    let page = s
        .queries
        .comments(&id, p.page, p.size)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse {
        items: page.items.into_iter().map(CommentResponse::from).collect(),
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
        (status = 403, description = "the member is withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn add_comment<S: PostStore, F: BoardEventFactory, M: MemberAccess, Q: BoardReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    AuthUser(user_id): AuthUser,
    Path(id): Path<String>,
    Json(req): Json<AddComment>,
) -> Result<(StatusCode, Json<CommentResponse>), Problem> {
    let comment_id = s
        .commands
        .add_comment(&id, &user_id, &req.body)
        .await
        .map_err(problem)?;
    let comment = s.queries.comment(&comment_id).await.map_err(problem)?;
    Ok((StatusCode::CREATED, Json(comment.into())))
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
    use crate::authors_db::SeaOrmAuthorProfiles;
    use crate::db::{SeaOrmPostStore, testing};
    use crate::events::EnvelopeFactory;
    use crate::members::testing::Members;
    use crate::read_db::SeaOrmBoardReadModel;

    type State = HttpState<SeaOrmPostStore, EnvelopeFactory, Members, SeaOrmBoardReadModel>;

    fn state(db: &sea_orm::DatabaseConnection) -> State {
        HttpState {
            commands: Arc::new(BoardCommands::new(
                SeaOrmPostStore::new(db.clone()),
                EnvelopeFactory,
                Members,
            )),
            queries: Arc::new(BoardQueries::new(SeaOrmBoardReadModel::new(db.clone()))),
        }
    }

    async fn json(res: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn posts_and_comments_carry_the_current_author_nickname() {
        use board_application::authors::{AuthorService, AuthorSnapshot, AuthorStatus};

        // given
        let db = testing::sqlite().await;
        let s = state(&db);
        let authors = AuthorService::new(SeaOrmAuthorProfiles::new(db.clone()));
        let post = s.commands.create_post("u1", "t", "c").await.unwrap();
        s.commands.add_comment(&post, "u2", "hi").await.unwrap();
        let snapshot = |user: &str, nickname: &str, version: i64| AuthorSnapshot {
            user_id: user.into(),
            nickname: Some(nickname.into()),
            status: AuthorStatus::Active,
            version,
        };
        authors.apply(snapshot("u1", "kim", 1)).await.unwrap();
        authors.apply(snapshot("u1", "lee", 2)).await.unwrap();
        let app = router(s);
        let get = |uri: String| {
            let app = app.clone();
            async move {
                json(
                    app.oneshot(Request::get(uri).body(Body::empty()).unwrap())
                        .await
                        .unwrap(),
                )
                .await
            }
        };
        // when
        let detail = get(format!("/api/v1/posts/{post}")).await;
        let list = get("/api/v1/posts".into()).await;
        let comments = get(format!("/api/v1/posts/{post}/comments")).await;
        // then
        assert_eq!(
            detail["authorNickname"], "lee",
            "the newest name, not the first"
        );
        assert_eq!(list["items"][0]["authorNickname"], "lee");
        assert!(
            comments["items"][0]["authorNickname"].is_null(),
            "unknown author: null, never omitted"
        );
    }

    #[tokio::test]
    async fn create_requires_member_and_list_is_public() {
        let app = router(state(&testing::sqlite().await));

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
    async fn adding_a_comment_answers_with_its_view() {
        // given
        let s = state(&testing::sqlite().await);
        let post = s.commands.create_post("u1", "t", "c").await.unwrap();
        let app = router(s);
        // when
        let res = app
            .oneshot(
                Request::post(format!("/api/v1/posts/{post}/comments"))
                    .header("content-type", "application/json")
                    .header("x-user-id", "u2")
                    .body(Body::from(r#"{"body":" hi "}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        // then
        assert_eq!(res.status(), StatusCode::CREATED);
        let body = json(res).await;
        assert_eq!(body["body"], "hi");
        assert_eq!(body["authorId"], "u2");
        assert!(body["id"].is_string());
        assert!(body["authorNickname"].is_null());
    }

    #[tokio::test]
    async fn an_admin_removes_any_post() {
        let s = state(&testing::sqlite().await);
        let id = s.commands.create_post("u1", "t", "c").await.unwrap();
        let app = router(s);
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

    #[tokio::test]
    async fn deleting_a_post_answers_403_when_withdrawn_and_503_without_the_check() {
        let app = router(state(&testing::sqlite().await));

        for (user, want) in [
            ("withdrawn", StatusCode::FORBIDDEN),
            ("down", StatusCode::SERVICE_UNAVAILABLE),
        ] {
            for uri in ["/api/v1/posts/missing", "/api/v1/admin/posts/missing"] {
                let req = Request::delete(uri)
                    .header("x-user-id", user)
                    .header("x-user-role", "admin")
                    .body(Body::empty())
                    .unwrap();
                let res = app.clone().oneshot(req).await.unwrap();
                assert_eq!(res.status(), want, "{user} {uri}");
                assert_eq!(
                    res.headers()["content-type"],
                    "application/problem+json",
                    "{user} {uri}"
                );
            }
        }
    }
}
