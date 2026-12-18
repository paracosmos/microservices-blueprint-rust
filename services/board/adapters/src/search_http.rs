//! Post search API, reached through the edge proxy. Public, like the list.
//!
//! | Method | Path | Answer |
//! | --- | --- | --- |
//! | GET | /api/v1/posts/search?q&page&size&from&to | 200 best match first |
//!
//! Results come from the search index and are eventually consistent with
//! the posts. While search is off (APP__SEARCH__ENABLED), switched off by
//! the `board-search` flag, or the engine does not answer, it answers 503;
//! the rest of the board keeps working. While the search circuit is open
//! the 503 carries `Retry-After`.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use blueprint_core::breaker::CircuitBreaker;
use blueprint_core::error::Problem;
use blueprint_core::query::{PageParams, PageResponse, PeriodParams, SearchParams};
use board_application::AppError;
use board_application::search::{PostDocument, PostSource, SearchIndex, SearchService};
use serde::Serialize;

use crate::search_os::CIRCUIT_OPEN;

const SEARCH: &str = "/api/v1/posts/search";

/// The flag that switches search per request, on unless the flag file says otherwise.
pub const FLAG: &str = "board-search";
/// The 503 detail while [`FLAG`] is off for the request.
pub const SWITCHED_OFF: &str = "search is switched off";

pub struct SearchState<S, I> {
    pub search: Arc<SearchService<S, I>>,
    /// The engine's breaker, for `Retry-After` while it is open.
    pub breaker: Option<Arc<CircuitBreaker>>,
}

impl<S, I> Clone for SearchState<S, I> {
    fn clone(&self) -> Self {
        Self {
            search: self.search.clone(),
            breaker: self.breaker.clone(),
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

/// `refused`: the breaker logged the outage once, so each refusal is only a
/// debug line.
fn problem(e: AppError, refused: bool) -> Problem {
    match e {
        AppError::InvalidQuery(m) => Problem::bad_request(m),
        AppError::Unavailable(m) => {
            if refused {
                tracing::debug!(error = %m, "search unavailable");
            } else {
                tracing::warn!(error = %m, "search unavailable");
            }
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
        (status = 503, description = "search is off, switched off by its flag, or the engine does not answer; while the search circuit is open, Retry-After gives the seconds until it is tried again", body = Problem, content_type = "application/problem+json",
            headers(("Retry-After" = u64, description = "Seconds until the search circuit lets a call through"))),
    ),
)]
async fn search<S: PostSource, I: SearchIndex>(
    State(s): State<SearchState<S, I>>,
    Query(text): Query<SearchParams>,
    Query(page): Query<PageParams>,
    Query(period): Query<PeriodParams>,
) -> Result<Json<PageResponse<SearchHit>>, Response> {
    let text = text
        .try_into()
        .map_err(|e| Problem::from(e).into_response())?;
    let page = page
        .try_into()
        .map_err(|e| Problem::from(e).into_response())?;
    let period = period
        .try_into()
        .map_err(|e| Problem::from(e).into_response())?;
    match s.search.search(&text, &page, &period).await {
        Ok(page) => Ok(Json(PageResponse::from_page(page, SearchHit::from))),
        Err(e) => {
            let refused = matches!(&e, AppError::Unavailable(m) if m.ends_with(CIRCUIT_OPEN));
            let hint = refused.then(|| {
                s.breaker
                    .as_deref()
                    .and_then(CircuitBreaker::retry_hint)
                    .unwrap_or(Duration::from_secs(1))
            });
            Err(with_retry_after(problem(e, refused), hint))
        }
    }
}

/// Adds `Retry-After`, in whole seconds rounded up, to a 503 the breaker
/// refused: a retry before then is refused too.
fn with_retry_after(problem: Problem, hint: Option<Duration>) -> Response {
    let unavailable = problem.status == StatusCode::SERVICE_UNAVAILABLE.as_u16();
    let mut res = problem.into_response();
    if let Some(left) = hint.filter(|_| unavailable) {
        let secs = left.as_millis().div_ceil(1000).max(1);
        res.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(secs as u64));
    }
    res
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

    /// Finds one post for "cat"; fails for "down"; refuses "refused" as an open circuit.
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
                "refused" => Err(InfraError(CIRCUIT_OPEN.into())),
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
            breaker: None,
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

    async fn retry_after(app: &Router, q: &str) -> Option<String> {
        let res = app
            .clone()
            .oneshot(
                Request::get(format!("/api/v1/posts/search?q={q}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        res.headers()
            .get(header::RETRY_AFTER)
            .map(|v| v.to_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn only_a_refused_search_gets_retry_after() {
        use blueprint_core::breaker::BreakerConfig;
        let breaker = CircuitBreaker::new(
            "search-test",
            BreakerConfig {
                enabled: true,
                failure_rate: 50,
                window: 1,
                min_calls: 1,
                open_ms: 30_000,
                half_open_calls: 1,
            },
        );
        let state = |breaker| SearchState {
            search: Arc::new(SearchService::new(Source, Engine)),
            breaker,
        };
        let closed = router(state(Some(breaker.clone())));
        assert_eq!(retry_after(&closed, "down").await, None);

        breaker.try_acquire().unwrap().failure();
        let open = router(state(Some(breaker)));
        let secs: u64 = retry_after(&open, "refused")
            .await
            .unwrap()
            .parse()
            .unwrap();
        assert!((29..=30).contains(&secs), "{secs}");
        assert_eq!(
            retry_after(&open, "down").await,
            None,
            "an engine error is not a refusal"
        );
        let unwired = router(state(None));
        assert_eq!(retry_after(&unwired, "refused").await.as_deref(), Some("1"));
    }

    #[tokio::test]
    async fn taken_half_open_calls_answer_retry_after_one_second() {
        use blueprint_core::breaker::BreakerConfig;
        let breaker = CircuitBreaker::new(
            "search-half-open",
            BreakerConfig {
                enabled: true,
                failure_rate: 50,
                window: 1,
                min_calls: 1,
                open_ms: 0,
                half_open_calls: 1,
            },
        );
        breaker.try_acquire().unwrap().failure();
        let _probe = breaker.try_acquire().unwrap();
        let hint = breaker.retry_hint();
        assert_eq!(hint, Some(Duration::from_secs(1)));
        let res = with_retry_after(Problem::new(StatusCode::SERVICE_UNAVAILABLE, None), hint);
        assert_eq!(res.headers()[header::RETRY_AFTER], "1");
    }
}
