//! Post search API, reached through the edge proxy. Public, like the list.
//!
//! | Method | Path | Answer |
//! | --- | --- | --- |
//! | GET | /api/v1/posts/search?q&page&size&from&to | 200 best match first |
//!
//! Results come from the search index and are eventually consistent with
//! the posts. While search is off (APP__SEARCH__ENABLED), switched off by
//! the `board-search` flag, or the engine does not answer, it answers 503;
//! the rest of the board keeps working.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::query::{PageParams, PageResponse, PeriodParams, SearchParams};
use board_application::AppError;
use board_application::search::{PostDocument, PostSource, SearchIndex, SearchService};
use serde::Serialize;

const SEARCH: &str = "/api/v1/posts/search";

/// The flag that switches search per request, on unless the flag file says otherwise.
pub const FLAG: &str = "board-search";
/// The 503 detail while [`FLAG`] is off for the request.
pub const SWITCHED_OFF: &str = "search is switched off";

pub struct SearchState<S, I> {
    pub search: Arc<SearchService<S, I>>,
}

impl<S, I> Clone for SearchState<S, I> {
    fn clone(&self) -> Self {
        Self {
            search: self.search.clone(),
        }
    }
}

pub fn router<S: PostSource, I: SearchIndex>(state: SearchState<S, I>) -> Router {
    Router::new()
        .route(SEARCH, get(search::<S, I>))
        .with_state(state)
}

/// The route while search is off (APP__SEARCH__ENABLED=false).
pub fn disabled_router() -> Router {
    async fn off() -> Problem {
        Problem::new(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("search is off".to_string()),
        )
    }
    Router::new().route(SEARCH, get(off))
}

fn problem(e: AppError) -> Problem {
    match e {
        AppError::InvalidQuery(m) => Problem::bad_request(m),
        AppError::Unavailable(m) => {
            tracing::warn!(error = %m, "search unavailable");
            Problem::new(StatusCode::SERVICE_UNAVAILABLE, None)
        }
        other => Problem::internal(other.to_string()),
    }
}

/// A post found by search, read from the database.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    id: String,
    author_id: String,
    /// The author's current nickname, as in the post list.
    author_nickname: Option<String>,
    title: String,
    content: String,
    created_at: i64,
}

impl From<PostDocument> for SearchHit {
    fn from(d: PostDocument) -> Self {
        Self {
            id: d.id,
            author_id: d.author_id,
            author_nickname: d.author_nickname,
            title: d.title,
            content: d.content,
            created_at: d.created_at_ms,
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/posts/search",
    operation_id = "search_posts",
    tag = "posts",
    params(SearchParams, PageParams, PeriodParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<SearchHit>),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "search is off, switched off by its flag, or the engine does not answer", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn search<S: PostSource, I: SearchIndex>(
    State(s): State<SearchState<S, I>>,
    Query(text): Query<SearchParams>,
    Query(page): Query<PageParams>,
    Query(period): Query<PeriodParams>,
) -> Result<Json<PageResponse<SearchHit>>, Problem> {
    let page = s
        .search
        .search(&text.try_into()?, &page.try_into()?, &period.try_into()?)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(page, SearchHit::from)))
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(search))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use blueprint_query::{PageRequest, Period, SearchText};
    use board_application::InfraError;
    use tower::ServiceExt;

    use super::*;

    struct Source;

    impl PostSource for Source {
        async fn post(&self, _: &str) -> Result<Option<PostDocument>, InfraError> {
            Ok(None)
        }
        async fn posts_after(
            &self,
            _: Option<&str>,
            _: u64,
        ) -> Result<Vec<PostDocument>, InfraError> {
            Ok(Vec::new())
        }
        async fn posts(&self, ids: &[String]) -> Result<Vec<PostDocument>, InfraError> {
            Ok(ids
                .iter()
                .map(|id| PostDocument {
                    id: id.clone(),
                    author_id: "a".into(),
                    author_nickname: Some("kim".into()),
                    title: "cat".into(),
                    content: "a cat".into(),
                    created_at_ms: 1,
                })
                .collect())
        }
    }

    /// Finds one post for "cat"; fails for "down".
    struct Engine;

    impl SearchIndex for Engine {
        async fn upsert(&self, _: &[PostDocument]) -> Result<(), InfraError> {
            Ok(())
        }
        async fn remove(&self, _: &[String]) -> Result<(), InfraError> {
            Ok(())
        }
        async fn search(
            &self,
            text: &SearchText,
            _: &PageRequest,
            period: &Period,
        ) -> Result<(Vec<String>, u64), InfraError> {
            match text.as_str() {
                "down" => Err(InfraError("timeout".into())),
                "cat" if period.start_ms().is_none_or(|from| from <= 1) => {
                    Ok((vec!["p1".into()], 1))
                }
                _ => Ok((Vec::new(), 0)),
            }
        }
        async fn begin_rebuild(&self) -> Result<String, InfraError> {
            Ok(String::new())
        }
        async fn backfill(&self, _: &[PostDocument]) -> Result<(), InfraError> {
            Ok(())
        }
        async fn finish_rebuild(&self, _: &str) -> Result<(), InfraError> {
            Ok(())
        }
        async fn abort_rebuild(&self, _: &str) -> Result<(), InfraError> {
            Ok(())
        }
    }

    async fn get(app: &Router, uri: &str) -> (StatusCode, serde_json::Value) {
        let res = app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn search_answers_hits_bad_queries_and_an_absent_engine() {
        let app = router(SearchState {
            search: Arc::new(SearchService::new(Source, Engine)),
        });
        let (status, body) = get(&app, "/api/v1/posts/search?q=cat").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["items"][0]["authorNickname"], "kim");
        assert_eq!(body["totalElements"], 1);
        assert_eq!(
            get(&app, "/api/v1/posts/search?q=").await.0,
            StatusCode::BAD_REQUEST
        );
        let late = "/api/v1/posts/search?q=cat&from=1970-01-02";
        assert_eq!(get(&app, late).await.1["totalElements"], 0);
        // A refused date is answered before the engine, which is down here.
        let (status, body) = get(&app, "/api/v1/posts/search?q=down&to=2026-13-01").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["detail"], "dates use YYYY-MM-DD");
        assert_eq!(
            get(&app, "/api/v1/posts/search?q=down").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            get(&disabled_router(), "/api/v1/posts/search?q=cat")
                .await
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
