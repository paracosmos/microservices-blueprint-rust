//! List queries over HTTP: the query parameters, and the page in the
//! answer. A handler takes the parameters it needs side by side
//! (`Query<PageParams>, Query<PeriodParams>`) and turns them into the
//! checked types of `blueprint_query`; a refused one answers 400.

use blueprint_query::{Page, PageRequest, Period, QueryError, SearchText};
use serde::{Deserialize, Serialize};

use crate::error::Problem;

impl From<QueryError> for Problem {
    fn from(e: QueryError) -> Self {
        Problem::bad_request(e.to_string())
    }
}

// One struct per concern, not one with `#[serde(flatten)]`: numbers do not
// deserialize from a query string through a flattened struct.

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PageParams {
    /// Page number from 0, at most 1000.
    #[serde(default)]
    pub page: u64,
    /// Items on a page, at most 100; 0 means 20.
    #[serde(default)]
    pub size: u64,
}

impl TryFrom<PageParams> for PageRequest {
    type Error = QueryError;

    fn try_from(p: PageParams) -> Result<Self, QueryError> {
        PageRequest::new(p.page, p.size)
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PeriodParams {
    /// First day, `YYYY-MM-DD` (UTC), inclusive.
    pub from: Option<String>,
    /// Last day, `YYYY-MM-DD` (UTC), inclusive.
    pub to: Option<String>,
}

impl TryFrom<PeriodParams> for Period {
    type Error = QueryError;

    fn try_from(p: PeriodParams) -> Result<Self, QueryError> {
        Period::parse(p.from.as_deref(), p.to.as_deref())
    }
}

/// The fields and the default order depend on the list, so the handler
/// describes them and calls `Sort::parse`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SortParams {
    /// `<field>,asc` or `<field>,desc`.
    pub sort: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SearchParams {
    /// Words to find, 1 to 100 characters.
    #[serde(default)]
    pub q: String,
}

impl TryFrom<SearchParams> for SearchText {
    type Error = QueryError;

    fn try_from(p: SearchParams) -> Result<Self, QueryError> {
        SearchText::parse(&p.q)
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PageResponse<T> {
    pub items: Vec<T>,
    pub page: u64,
    pub size: u64,
    pub total_elements: u64,
}

impl<T> PageResponse<T> {
    /// The page with each item turned into its response shape.
    pub fn from_page<V>(page: Page<V>, f: impl FnMut(V) -> T) -> Self {
        let page = page.map(f);
        Self {
            items: page.items,
            page: page.page,
            size: page.size,
            total_elements: page.total_elements,
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::extract::Query;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use axum::{Json, Router};
    use tower::ServiceExt;

    use super::*;

    async fn list(
        Query(page): Query<PageParams>,
        Query(period): Query<PeriodParams>,
        Query(search): Query<SearchParams>,
    ) -> Result<Json<PageResponse<String>>, Problem> {
        let request = PageRequest::try_from(page)?;
        let period = Period::try_from(period)?;
        let text = SearchText::try_from(search)?;
        let item = format!("{} {:?}", text.as_str(), period.start_ms());
        let page = Page::new(vec![item], &request, 1);
        Ok(Json(PageResponse::from_page(page, |i| i)))
    }

    async fn call(query: &str) -> (StatusCode, serde_json::Value) {
        let app = Router::new()
            .route("/", get(list))
            .layer(axum::middleware::map_response(
                crate::error::rejections_as_problems,
            ));
        let request = Request::get(format!("/?{query}"))
            .body(Body::empty())
            .unwrap();
        let res = app.oneshot(request).await.unwrap();
        let status = res.status();
        let body = to_bytes(res.into_body(), 1 << 16).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn parameters_are_read_side_by_side() {
        let (status, body) = call("q=cat&page=2&size=5&from=1970-01-02&to=").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            serde_json::json!({
                "items": ["cat Some(86400000)"], "page": 2, "size": 5, "totalElements": 1
            })
        );
        assert_eq!(call("q=cat").await.1["size"], 20);
    }

    #[tokio::test]
    async fn refused_parameters_answer_400_with_the_reason() {
        for (query, detail) in [
            ("q=cat&size=101", "size must be between 0 and 100"),
            ("q=cat&from=yesterday", "dates use YYYY-MM-DD"),
            ("page=0", "q must be 1 to 100 characters"),
        ] {
            let (status, body) = call(query).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            assert_eq!(body["detail"], detail, "{query}");
        }
        let (status, body) = call("q=cat&page=abc").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["status"], 400, "a problem, not axum's plain text");
    }
}
