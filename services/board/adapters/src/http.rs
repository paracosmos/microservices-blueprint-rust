//! REST API, reached through the edge proxy.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | GET | /api/v1/posts?page&size&from&to&sort | public |
//! | POST | /api/v1/posts | member |
//! | GET | /api/v1/posts/{id} | public |
//! | PUT | /api/v1/posts/{id} | author |
//! | DELETE | /api/v1/posts/{id} | author |
//! | GET | /api/v1/posts/{id}/comments?page&size&sort | public |
//! | POST | /api/v1/posts/{id}/comments | member |
//! | DELETE | /api/v1/posts/{postId}/comments/{commentId} | author |
//!
//! The administrators' routes are in [`crate::admin_http`].
//!
//! `from` and `to` are dates (`YYYY-MM-DD`, UTC): `from` inclusive, `to`
//! inclusive as a whole day.
//!
//! `sort` is `createdAt,asc` or `createdAt,desc`: posts are newest first
//! without it, comments oldest first.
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
use blueprint_core::http::AuthUser;
use blueprint_core::http_cache;
use blueprint_core::query::{PageParams, PageResponse, PeriodParams, SortParams};
use blueprint_query::Sort;
use board_application::AppError;
use board_application::commands::{BoardCommands, BoardEventFactory, MemberAccess, PostStore};
use board_application::queries::{
    BoardQueries, BoardReadModel, CommentSort, CommentView, PostSort, PostView,
};
use serde::{Deserialize, Serialize};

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
            "/api/v1/posts/{postId}/comments/{commentId}",
            delete(remove_comment::<S, F, M, Q>),
        )
        // The reads answer every caller with the same body, so the anonymous answer may be shared.
        .layer(axum::middleware::from_fn(http_cache::conditional_get))
        .with_state(state)
}

pub(crate) fn problem(e: AppError) -> Problem {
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

#[utoipa::path(
    get,
    path = "/api/v1/posts",
    operation_id = "list_posts",
    tag = "posts",
    description = "Sorted by `createdAt`; newest first (`createdAt,desc`) by default.",
    params(PageParams, PeriodParams, SortParams, ("If-None-Match" = Option<String>, Header, nullable = false, description = "ETag of a cached copy; a match answers 304")),
    responses(
        (status = 200, description = "OK", body = PageResponse<PostResponse>, headers(("Cache-Control" = String, description = "public for guests, private for members"), ("ETag" = String, description = "weak tag of the body"), ("Vary" = String))),
        (status = 304, description = "Not Modified: the cached copy is current", headers(("Cache-Control" = String), ("ETag" = String), ("Vary" = String))),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn list<S: PostStore, F: BoardEventFactory, M: MemberAccess, Q: BoardReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    Query(page): Query<PageParams>,
    Query(period): Query<PeriodParams>,
    Query(sort): Query<SortParams>,
) -> Result<Json<PageResponse<PostResponse>>, Problem> {
    let sort = Sort::parse(sort.sort.as_deref(), Sort::desc(PostSort::CreatedAt))?;
    let page = s
        .queries
        .posts(&page.try_into()?, &period.try_into()?, sort)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(page, PostResponse::from)))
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
    params(("id" = String, Path, description = "post id"), ("If-None-Match" = Option<String>, Header, nullable = false, description = "ETag of a cached copy; a match answers 304")),
    responses(
        (status = 200, description = "OK", body = PostResponse, headers(("Cache-Control" = String, description = "public for guests, private for members"), ("ETag" = String, description = "weak tag of the body"), ("Vary" = String))),
        (status = 304, description = "Not Modified: the cached copy is current", headers(("Cache-Control" = String), ("ETag" = String), ("Vary" = String))),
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
    get,
    path = "/api/v1/posts/{id}/comments",
    operation_id = "list_comments",
    tag = "posts",
    description = "Sorted by `createdAt`; oldest first (`createdAt,asc`) by default.",
    params(("id" = String, Path, description = "post id"), PageParams, SortParams, ("If-None-Match" = Option<String>, Header, nullable = false, description = "ETag of a cached copy; a match answers 304")),
    responses(
        (status = 200, description = "OK", body = PageResponse<CommentResponse>, headers(("Cache-Control" = String, description = "public for guests, private for members"), ("ETag" = String, description = "weak tag of the body"), ("Vary" = String))),
        (status = 304, description = "Not Modified: the cached copy is current", headers(("Cache-Control" = String), ("ETag" = String), ("Vary" = String))),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn comments<S: PostStore, F: BoardEventFactory, M: MemberAccess, Q: BoardReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    Path(id): Path<String>,
    Query(page): Query<PageParams>,
    Query(sort): Query<SortParams>,
) -> Result<Json<PageResponse<CommentResponse>>, Problem> {
    let sort = Sort::parse(sort.sort.as_deref(), Sort::asc(CommentSort::CreatedAt))?;
    let page = s
        .queries
        .comments(&id, &page.try_into()?, sort)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(page, CommentResponse::from)))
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

#[utoipa::path(
    delete,
    path = "/api/v1/posts/{postId}/comments/{commentId}",
    operation_id = "delete_comment",
    tag = "posts",
    security(("bearer" = [])),
    params(
        ("postId" = String, Path, description = "post id"),
        ("commentId" = String, Path, description = "comment id"),
    ),
    responses(
        (status = 204, description = "No Content"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not the author, or the member is withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "no such post, or no such comment on it", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn remove_comment<S: PostStore, F: BoardEventFactory, M: MemberAccess, Q: BoardReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    AuthUser(user_id): AuthUser,
    Path((post_id, comment_id)): Path<(String, String)>,
) -> Result<StatusCode, Problem> {
    s.commands
        .delete_comment(&post_id, &comment_id, &user_id)
        .await
        .map_err(problem)?;
    Ok(StatusCode::NO_CONTENT)
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(
    list,
    create,
    detail,
    update,
    remove,
    comments,
    add_comment,
    remove_comment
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
    async fn reads_answer_members_and_guests_alike_and_a_new_nickname_changes_the_etag() {
        use axum::http::header::{CACHE_CONTROL, ETAG};
        use blueprint_core::http::USER_ID_HEADER;
        use board_application::authors::{AuthorService, AuthorSnapshot, AuthorStatus};

        // given
        let db = testing::sqlite().await;
        let s = state(&db);
        let authors = AuthorService::new(SeaOrmAuthorProfiles::new(db.clone()));
        let post = s.commands.create_post("u1", "t", "c").await.unwrap();
        s.commands.add_comment(&post, "u1", "hi").await.unwrap();
        let named = |nickname: &str, version: i64| AuthorSnapshot {
            user_id: "u1".into(),
            nickname: Some(nickname.into()),
            status: AuthorStatus::Active,
            version,
        };
        authors.apply(named("kim", 1)).await.unwrap();
        let app = router(s);
        let read = |uri: String, member: bool| {
            let app = app.clone();
            async move {
                let mut req = Request::get(uri);
                if member {
                    req = req.header(USER_ID_HEADER, "u2");
                }
                let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
                let headers = res.headers().clone();
                let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (headers, bytes)
            }
        };
        for uri in [
            "/api/v1/posts".to_string(),
            format!("/api/v1/posts/{post}"),
            format!("/api/v1/posts/{post}/comments"),
        ] {
            // when
            let (guest, guest_body) = read(uri.clone(), false).await;
            let (member, member_body) = read(uri.clone(), true).await;
            // then
            assert_eq!(
                guest_body, member_body,
                "{uri}: the body never depends on the caller"
            );
            assert_eq!(guest[ETAG], member[ETAG], "{uri}");
            assert_eq!(guest[CACHE_CONTROL], http_cache::ANONYMOUS, "{uri}");
            assert_eq!(member[CACHE_CONTROL], http_cache::MEMBER, "{uri}");
        }
        let (before, _) = read(format!("/api/v1/posts/{post}"), false).await;
        authors.apply(named("lee", 2)).await.unwrap();
        let (after, _) = read(format!("/api/v1/posts/{post}"), false).await;
        assert_ne!(
            before[ETAG], after[ETAG],
            "a new nickname is a new representation"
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
    async fn lists_sort_both_ways_and_refuse_other_fields() {
        // given
        let s = state(&testing::sqlite().await);
        let first = s.commands.create_post("u1", "first", "c").await.unwrap();
        s.commands.create_post("u1", "second", "c").await.unwrap();
        for body in ["one", "two"] {
            s.commands.add_comment(&first, "u1", body).await.unwrap();
        }
        let app = router(s);
        let get = |uri: String| {
            let app = app.clone();
            async move {
                let req = Request::get(uri).body(Body::empty()).unwrap();
                let res = app.oneshot(req).await.unwrap();
                (res.status(), json(res).await)
            }
        };
        let posts = "/api/v1/posts".to_string();
        let comments = format!("/api/v1/posts/{first}/comments");
        for (list, key, query, want) in [
            (&posts, "title", "", "second"),
            (&posts, "title", "?sort=createdAt,desc", "second"),
            (&posts, "title", "?sort=createdAt,asc", "first"),
            (&comments, "body", "?sort=", "one"),
            (&comments, "body", "?sort=createdAt,desc", "two"),
        ] {
            // when
            let (status, body) = get(format!("{list}{query}")).await;
            // then
            assert_eq!(status, StatusCode::OK, "{list}{query}");
            assert_eq!(body["items"][0][key], want, "{list}{query}");
        }
        for list in [&posts, &comments] {
            let (status, body) = get(format!("{list}?sort=title,asc")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body["detail"],
                "sort must be <field>,asc or <field>,desc; fields: createdAt"
            );
        }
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
    async fn deleting_a_post_answers_403_when_withdrawn_and_503_without_the_check() {
        let app = router(state(&testing::sqlite().await));

        for (user, want) in [
            ("withdrawn", StatusCode::FORBIDDEN),
            ("down", StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let req = Request::delete("/api/v1/posts/missing")
                .header("x-user-id", user)
                .body(Body::empty())
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), want, "{user}");
            assert_eq!(res.headers()["content-type"], "application/problem+json");
        }
    }
}
