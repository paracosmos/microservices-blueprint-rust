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
//! | PUT | /api/v1/posts/{id}/like | member |
//! | DELETE | /api/v1/posts/{id}/like | member |
//! | GET | /api/v1/me/likes?postIds | member |
//!
//! The administrators' routes are in [`crate::admin_http`].
//!
//! `from` and `to` are dates (`YYYY-MM-DD`, UTC): `from` inclusive, `to`
//! inclusive as a whole day.
//!
//! `sort` is `createdAt,asc` or `createdAt,desc`: posts are newest first
//! without it, comments oldest first.
//!
//! A like answers 503 with `Retry-After` while its post row stays locked
//! ([`crate::likes_db`]); retry it after that many seconds.
//!
//! Writes run a command, then answer with the query-side view of what they
//! changed; reads use queries only. Both sides use one database, so the view
//! already holds the change. A post deleted between the two answers 404,
//! as any later read would.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, put};
use axum::{Json, Router};
use blueprint_core::error::{Problem, with_retry_after};
use blueprint_core::http::AuthUser;
use blueprint_core::http_cache;
use blueprint_core::query::{PageParams, PageResponse, PeriodParams, SortParams};
use blueprint_query::Sort;
use board_application::AppError;
use board_application::commands::{
    BoardCommands, BoardEventFactory, LikeStore, MemberAccess, PostStore,
};
use board_application::queries::{
    BoardQueries, BoardReadModel, CommentSort, CommentView, PostSort, PostView,
};
use serde::{Deserialize, Serialize};

pub struct HttpState<S, F, M, L, Q> {
    pub commands: Arc<BoardCommands<S, F, M, L>>,
    pub queries: Arc<BoardQueries<Q>>,
}

impl<S, F, M, L, Q> Clone for HttpState<S, F, M, L, Q> {
    fn clone(&self) -> Self {
        Self {
            commands: self.commands.clone(),
            queries: self.queries.clone(),
        }
    }
}

pub fn router<
    S: PostStore,
    F: BoardEventFactory,
    M: MemberAccess,
    L: LikeStore,
    Q: BoardReadModel,
>(
    state: HttpState<S, F, M, L, Q>,
) -> Router {
    Router::new()
        .route(
            "/api/v1/posts",
            get(list::<S, F, M, L, Q>).post(create::<S, F, M, L, Q>),
        )
        .route(
            "/api/v1/posts/{id}",
            get(detail::<S, F, M, L, Q>)
                .put(update::<S, F, M, L, Q>)
                .delete(remove::<S, F, M, L, Q>),
        )
        .route(
            "/api/v1/posts/{id}/comments",
            get(comments::<S, F, M, L, Q>).post(add_comment::<S, F, M, L, Q>),
        )
        .route(
            "/api/v1/posts/{postId}/comments/{commentId}",
            delete(remove_comment::<S, F, M, L, Q>),
        )
        .route(
            "/api/v1/posts/{id}/like",
            put(like::<S, F, M, L, Q>).delete(unlike::<S, F, M, L, Q>),
        )
        .route("/api/v1/me/likes", get(liked::<S, F, M, L, Q>))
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
        AppError::Busy => Problem::new(StatusCode::SERVICE_UNAVAILABLE, None),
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
    /// The author's photo; null as for the nickname, or when there is none.
    author_avatar_url: Option<String>,
    title: String,
    content: String,
    created_at: i64,
    /// Members who like the post. Guests may see a value up to about a minute old (shared cache).
    like_count: i64,
}

impl From<PostView> for PostResponse {
    fn from(p: PostView) -> Self {
        Self {
            id: p.id,
            author_id: p.author_id,
            author_nickname: p.author_nickname,
            author_avatar_url: p.author_avatar_url,
            title: p.title,
            content: p.content,
            created_at: p.created_at_ms,
            like_count: p.like_count,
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
    /// The author's photo; null as for the nickname, or when there is none.
    author_avatar_url: Option<String>,
    body: String,
    created_at: i64,
}

impl From<CommentView> for CommentResponse {
    fn from(c: CommentView) -> Self {
        Self {
            id: c.id,
            author_id: c.author_id,
            author_nickname: c.author_nickname,
            author_avatar_url: c.author_avatar_url,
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
async fn list<
    S: PostStore,
    F: BoardEventFactory,
    M: MemberAccess,
    L: LikeStore,
    Q: BoardReadModel,
>(
    State(s): State<HttpState<S, F, M, L, Q>>,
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
    pub title: String,
    pub content: String,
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
async fn create<
    S: PostStore,
    F: BoardEventFactory,
    M: MemberAccess,
    L: LikeStore,
    Q: BoardReadModel,
>(
    State(s): State<HttpState<S, F, M, L, Q>>,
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
async fn detail<
    S: PostStore,
    F: BoardEventFactory,
    M: MemberAccess,
    L: LikeStore,
    Q: BoardReadModel,
>(
    State(s): State<HttpState<S, F, M, L, Q>>,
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
async fn update<
    S: PostStore,
    F: BoardEventFactory,
    M: MemberAccess,
    L: LikeStore,
    Q: BoardReadModel,
>(
    State(s): State<HttpState<S, F, M, L, Q>>,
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
async fn remove<
    S: PostStore,
    F: BoardEventFactory,
    M: MemberAccess,
    L: LikeStore,
    Q: BoardReadModel,
>(
    State(s): State<HttpState<S, F, M, L, Q>>,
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
async fn comments<
    S: PostStore,
    F: BoardEventFactory,
    M: MemberAccess,
    L: LikeStore,
    Q: BoardReadModel,
>(
    State(s): State<HttpState<S, F, M, L, Q>>,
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
async fn add_comment<
    S: PostStore,
    F: BoardEventFactory,
    M: MemberAccess,
    L: LikeStore,
    Q: BoardReadModel,
>(
    State(s): State<HttpState<S, F, M, L, Q>>,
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
async fn remove_comment<
    S: PostStore,
    F: BoardEventFactory,
    M: MemberAccess,
    L: LikeStore,
    Q: BoardReadModel,
>(
    State(s): State<HttpState<S, F, M, L, Q>>,
    AuthUser(user_id): AuthUser,
    Path((post_id, comment_id)): Path<(String, String)>,
) -> Result<StatusCode, Problem> {
    s.commands
        .delete_comment(&post_id, &comment_id, &user_id)
        .await
        .map_err(problem)?;
    Ok(StatusCode::NO_CONTENT)
}

/// How long a client waits before retrying a write refused because its post was busy.
pub const BUSY_RETRY_AFTER: Duration = Duration::from_secs(1);

/// 204, or the problem with `Retry-After` when the post row was busy.
pub(crate) fn no_content(result: Result<(), AppError>) -> Response {
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(AppError::Busy) => with_retry_after(problem(AppError::Busy), Some(BUSY_RETRY_AFTER)),
        Err(e) => problem(e).into_response(),
    }
}

#[utoipa::path(
    put,
    path = "/api/v1/posts/{id}/like",
    operation_id = "like_post",
    tag = "posts",
    description = "Idempotent: liking a liked post changes nothing.",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "post id")),
    responses(
        (status = 204, description = "No Content: the member likes the post"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "the member is withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not Found", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable, or the post is busy; only a busy post carries Retry-After", body = Problem, content_type = "application/problem+json",
            headers(("Retry-After" = u64, description = "Seconds to wait before retrying a busy post"))),
    ),
)]
async fn like<
    S: PostStore,
    F: BoardEventFactory,
    M: MemberAccess,
    L: LikeStore,
    Q: BoardReadModel,
>(
    State(s): State<HttpState<S, F, M, L, Q>>,
    AuthUser(user_id): AuthUser,
    Path(id): Path<String>,
) -> Response {
    no_content(s.commands.like_post(&id, &user_id).await)
}

#[utoipa::path(
    delete,
    path = "/api/v1/posts/{id}/like",
    operation_id = "unlike_post",
    tag = "posts",
    description = "Idempotent: taking back a like that is not there changes nothing. Works on a post hidden since.",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "post id")),
    responses(
        (status = 204, description = "No Content: the member does not like the post"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "the member is withdrawn", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "no like to take back and no such post", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable, or the post is busy; only a busy post carries Retry-After", body = Problem, content_type = "application/problem+json",
            headers(("Retry-After" = u64, description = "Seconds to wait before retrying a busy post"))),
    ),
)]
async fn unlike<
    S: PostStore,
    F: BoardEventFactory,
    M: MemberAccess,
    L: LikeStore,
    Q: BoardReadModel,
>(
    State(s): State<HttpState<S, F, M, L, Q>>,
    AuthUser(user_id): AuthUser,
    Path(id): Path<String>,
) -> Response {
    no_content(s.commands.unlike_post(&id, &user_id).await)
}

#[derive(Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query, rename_all = "camelCase")]
pub struct LikedParams {
    /// Post ids separated by commas, at most 50.
    post_ids: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LikedResponse {
    /// The asked posts the member likes, in the order asked; missing, hidden and deleted posts are left out.
    post_ids: Vec<String>,
}

#[utoipa::path(
    get,
    path = "/api/v1/me/likes",
    operation_id = "liked_posts",
    tag = "posts",
    description = "Which of the given posts the member likes. Answered privately (Cache-Control private).",
    security(("bearer" = [])),
    params(LikedParams),
    responses(
        (status = 200, description = "OK", body = LikedResponse),
        (status = 400, description = "no post ids, or more than 50", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn liked<
    S: PostStore,
    F: BoardEventFactory,
    M: MemberAccess,
    L: LikeStore,
    Q: BoardReadModel,
>(
    State(s): State<HttpState<S, F, M, L, Q>>,
    AuthUser(user_id): AuthUser,
    Query(params): Query<LikedParams>,
) -> Result<Json<LikedResponse>, Problem> {
    let asked: Vec<String> = params
        .post_ids
        .unwrap_or_default()
        .split(',')
        .map(|id| id.trim().to_string())
        .collect();
    let post_ids = s.queries.liked(&user_id, &asked).await.map_err(problem)?;
    Ok(Json(LikedResponse { post_ids }))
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
    remove_comment,
    like,
    unlike,
    liked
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
    use crate::likes_db::SeaOrmLikeStore;
    use crate::members::testing::Members;
    use crate::read_db::SeaOrmBoardReadModel;

    type State =
        HttpState<SeaOrmPostStore, EnvelopeFactory, Members, SeaOrmLikeStore, SeaOrmBoardReadModel>;

    fn state(db: &sea_orm::DatabaseConnection) -> State {
        HttpState {
            commands: Arc::new(BoardCommands::new(
                SeaOrmPostStore::new(db.clone()),
                EnvelopeFactory,
                Members,
                SeaOrmLikeStore::new(db.clone()),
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
    async fn posts_and_comments_carry_the_current_author() {
        use board_application::authors::{AuthorService, AuthorSnapshot, AuthorStatus};

        // given
        let db = testing::sqlite().await;
        let s = state(&db);
        let authors = AuthorService::new(
            SeaOrmAuthorProfiles::new(db.clone()),
            SeaOrmLikeStore::new(db.clone()),
            crate::reports_db::SeaOrmReportStore::new(db.clone()),
        );
        let post = s.commands.create_post("u1", "t", "c").await.unwrap();
        s.commands.add_comment(&post, "u2", "hi").await.unwrap();
        s.commands.add_comment(&post, "u1", "hi").await.unwrap();
        let snapshot = |user: &str, nickname: &str, version: i64| AuthorSnapshot {
            user_id: user.into(),
            nickname: Some(nickname.into()),
            avatar_url: Some(format!("https://photos.test/{nickname}")),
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
        assert_eq!(detail["authorAvatarUrl"], "https://photos.test/lee");
        assert_eq!(
            list["items"][0]["authorAvatarUrl"],
            "https://photos.test/lee"
        );
        assert!(comments["items"][0]["authorAvatarUrl"].is_null());
        assert_eq!(
            comments["items"][1]["authorAvatarUrl"],
            "https://photos.test/lee"
        );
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
        let authors = AuthorService::new(
            SeaOrmAuthorProfiles::new(db.clone()),
            SeaOrmLikeStore::new(db.clone()),
            crate::reports_db::SeaOrmReportStore::new(db.clone()),
        );
        let post = s.commands.create_post("u1", "t", "c").await.unwrap();
        s.commands.add_comment(&post, "u1", "hi").await.unwrap();
        let named = |nickname: &str, version: i64| AuthorSnapshot {
            user_id: "u1".into(),
            nickname: Some(nickname.into()),
            avatar_url: Some(format!("https://photos.test/{nickname}")),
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

    #[tokio::test]
    async fn members_like_once_and_read_their_likes_back() {
        use axum::http::header::{CACHE_CONTROL, ETAG};

        // given
        let db = testing::sqlite().await;
        let s = state(&db);
        let post = s.commands.create_post("u1", "t", "c").await.unwrap();
        let other = s.commands.create_post("u1", "t2", "c").await.unwrap();
        let app = router(s);
        let call = |method: &str, uri: String, user: Option<&str>| {
            let app = app.clone();
            let method = method.to_string();
            let user = user.map(str::to_string);
            async move {
                let mut req = Request::builder().method(method.as_str()).uri(uri);
                if let Some(u) = user {
                    req = req.header("x-user-id", u);
                }
                app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
            }
        };
        let like = format!("/api/v1/posts/{post}/like");
        let detail = format!("/api/v1/posts/{post}");
        let etag = call("GET", detail.clone(), None).await.headers()[ETAG].clone();
        // when
        for _ in 0..2 {
            let res = call("PUT", like.clone(), Some("u2")).await;
            assert_eq!(res.status(), StatusCode::NO_CONTENT);
        }
        // then
        let res = call("GET", detail.clone(), None).await;
        assert_ne!(
            res.headers()[ETAG],
            etag,
            "a new count is a new representation"
        );
        assert_eq!(json(res).await["likeCount"], 1);
        assert_eq!(
            json(call("GET", "/api/v1/posts".into(), Some("u3")).await).await["items"][1]["likeCount"],
            1
        );
        let mine = call(
            "GET",
            format!("/api/v1/me/likes?postIds={other},{post},{post},missing"),
            Some("u2"),
        )
        .await;
        assert_eq!(mine.status(), StatusCode::OK);
        assert_eq!(mine.headers()[CACHE_CONTROL], http_cache::MEMBER);
        assert_eq!(json(mine).await["postIds"], serde_json::json!([post]));

        for (method, uri, user, want) in [
            ("PUT", like.clone(), None, StatusCode::UNAUTHORIZED),
            (
                "PUT",
                like.clone(),
                Some("withdrawn"),
                StatusCode::FORBIDDEN,
            ),
            (
                "DELETE",
                like.clone(),
                Some("down"),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                "PUT",
                "/api/v1/posts/missing/like".into(),
                Some("u2"),
                StatusCode::NOT_FOUND,
            ),
            (
                "PUT",
                format!("/api/v1/posts/{}/like", "p".repeat(37)),
                Some("u2"),
                StatusCode::NOT_FOUND,
            ),
            (
                "GET",
                "/api/v1/me/likes?postIds=a".into(),
                None,
                StatusCode::UNAUTHORIZED,
            ),
            (
                "GET",
                "/api/v1/me/likes".into(),
                Some("u2"),
                StatusCode::BAD_REQUEST,
            ),
            (
                "GET",
                "/api/v1/me/likes?postIds=,".into(),
                Some("u2"),
                StatusCode::BAD_REQUEST,
            ),
            (
                "GET",
                format!(
                    "/api/v1/me/likes?postIds={}",
                    (0..51).map(|i| i.to_string()).collect::<Vec<_>>().join(",")
                ),
                Some("u2"),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let res = call(method, uri.clone(), user).await;
            assert_eq!(res.status(), want, "{method} {uri} {user:?}");
            assert!(
                !res.headers().contains_key(axum::http::header::RETRY_AFTER),
                "only a busy post asks for a retry"
            );
        }
        for _ in 0..2 {
            let res = call("DELETE", like.clone(), Some("u2")).await;
            assert_eq!(res.status(), StatusCode::NO_CONTENT);
        }
        assert_eq!(json(call("GET", detail, None).await).await["likeCount"], 0);
    }

    #[test]
    fn a_busy_post_answers_503_with_retry_after() {
        let res = no_content(Err(AppError::Busy));
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(res.headers()[axum::http::header::RETRY_AFTER], "1");
        assert_eq!(res.headers()["content-type"], "application/problem+json");
    }
}
