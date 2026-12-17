//! REST API for members and readers, reached through the edge proxy.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | GET | /api/v1/tmplsvc/items?page&size&from&to&sort | public |
//! | POST | /api/v1/tmplsvc/items | member |
//! | GET | /api/v1/tmplsvc/items/{id} | public |
//!
//! `from` and `to` are dates (`YYYY-MM-DD`, UTC), both inclusive. `sort` is
//! `createdAt` or `name` with `,asc` or `,desc`; newest first without it.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::routing::get;
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AuthUser;
use blueprint_core::query::{PageParams, PageResponse, PeriodParams, SortParams};
use blueprint_query::Sort;
use serde::{Deserialize, Serialize};
use tmplsvc_application::commands::{ItemCommands, ItemEventFactory, ItemStore};
use tmplsvc_application::queries::{ItemQueries, ItemReadModel, ItemSort, ItemView};
use tmplsvc_application::{AppError, MemberAccess};
use tmplsvc_domain::Item;

pub struct HttpState<S, F, M, Q> {
    pub commands: Arc<ItemCommands<S, F, M>>,
    pub queries: Arc<ItemQueries<Q>>,
}

impl<S, F, M, Q> Clone for HttpState<S, F, M, Q> {
    fn clone(&self) -> Self {
        Self {
            commands: self.commands.clone(),
            queries: self.queries.clone(),
        }
    }
}

pub fn router<S: ItemStore, F: ItemEventFactory, M: MemberAccess, Q: ItemReadModel>(
    state: HttpState<S, F, M, Q>,
) -> Router {
    Router::new()
        .route(
            "/api/v1/tmplsvc/items",
            get(list::<S, F, M, Q>).post(create::<S, F, M, Q>),
        )
        .route("/api/v1/tmplsvc/items/{id}", get(detail::<S, F, M, Q>))
        .with_state(state)
}

/// The problem+json answer of a use-case error.
pub(crate) fn problem(e: AppError) -> Problem {
    match e {
        AppError::Invalid(d) => Problem::bad_request(d.to_string()),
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
pub struct ItemResponse {
    id: String,
    owner_id: String,
    name: String,
    /// Unix milliseconds.
    created_at: i64,
}

impl From<ItemView> for ItemResponse {
    fn from(i: ItemView) -> Self {
        Self {
            id: i.id,
            owner_id: i.owner_id,
            name: i.name,
            created_at: i.created_at_ms,
        }
    }
}

impl From<Item> for ItemResponse {
    fn from(i: Item) -> Self {
        Self {
            id: i.id,
            owner_id: i.owner_id,
            name: i.name.as_str().to_string(),
            created_at: i.created_at_ms,
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/tmplsvc/items",
    operation_id = "list_tmplsvc_items",
    tag = "tmplsvc",
    description = "Sorted by `createdAt` or `name`; newest first (`createdAt,desc`) by default.",
    params(PageParams, PeriodParams, SortParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<ItemResponse>),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn list<S: ItemStore, F: ItemEventFactory, M: MemberAccess, Q: ItemReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    Query(page): Query<PageParams>,
    Query(period): Query<PeriodParams>,
    Query(sort): Query<SortParams>,
) -> Result<Json<PageResponse<ItemResponse>>, Problem> {
    let sort = Sort::parse(sort.sort.as_deref(), Sort::desc(ItemSort::CreatedAt))?;
    let page = s
        .queries
        .items(&page.try_into()?, &period.try_into()?, sort)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(page, ItemResponse::from)))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct CreateItemRequest {
    /// 1 to 100 characters after trimming.
    name: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/tmplsvc/items",
    operation_id = "create_tmplsvc_item",
    tag = "tmplsvc",
    security(("bearer" = [])),
    request_body = CreateItemRequest,
    responses(
        (status = 201, description = "Created; Location names the item", body = ItemResponse),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "the member's access was revoked", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn create<S: ItemStore, F: ItemEventFactory, M: MemberAccess, Q: ItemReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    AuthUser(user_id): AuthUser,
    Json(req): Json<CreateItemRequest>,
) -> Result<(StatusCode, HeaderMap, Json<ItemResponse>), Problem> {
    let item = s
        .commands
        .create(&user_id, &req.name)
        .await
        .map_err(problem)?;
    let mut headers = HeaderMap::new();
    // A UUID is a valid header value.
    if let Ok(location) = HeaderValue::from_str(&format!("/api/v1/tmplsvc/items/{}", item.id)) {
        headers.insert(header::LOCATION, location);
    }
    Ok((StatusCode::CREATED, headers, Json(item.into())))
}

#[utoipa::path(
    get,
    path = "/api/v1/tmplsvc/items/{id}",
    operation_id = "get_tmplsvc_item",
    tag = "tmplsvc",
    params(("id" = String, Path, description = "item id")),
    responses(
        (status = 200, description = "OK", body = ItemResponse),
        (status = 404, description = "missing or deleted", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn detail<S: ItemStore, F: ItemEventFactory, M: MemberAccess, Q: ItemReadModel>(
    State(s): State<HttpState<S, F, M, Q>>,
    Path(id): Path<String>,
) -> Result<Json<ItemResponse>, Problem> {
    let item = s.queries.item(&id).await.map_err(problem)?;
    Ok(Json(item.into()))
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(list, create, detail))]
pub struct ApiDoc;

/// Helpers for the router tests of this crate.
#[cfg(test)]
pub(crate) mod testing {
    use axum::body::Body;
    use axum::http::Request;
    use axum::response::Response;
    use tower::ServiceExt;

    /// Sends a request as the member `user` (`None`: no token) with `role`.
    pub async fn send(
        app: &axum::Router,
        method: &str,
        uri: &str,
        user: Option<&str>,
        role: Option<&str>,
        body: Option<&str>,
    ) -> Response {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(user) = user {
            req = req.header("x-user-id", user);
        }
        if let Some(role) = role {
            req = req.header("x-user-role", role);
        }
        let body = match body {
            Some(json) => {
                req = req.header("content-type", "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        app.clone().oneshot(req.body(body).unwrap()).await.unwrap()
    }

    pub async fn json(res: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{json, send};
    use super::*;
    use crate::db::{SeaOrmItemStore, testing};
    use crate::events::EnvelopeFactory;
    use crate::members::testing::Members;
    use crate::read_db::SeaOrmItemReadModel;

    fn app(db: &sea_orm::DatabaseConnection) -> Router {
        router(HttpState {
            commands: Arc::new(ItemCommands::new(
                SeaOrmItemStore::new(db.clone()),
                EnvelopeFactory,
                Members,
            )),
            queries: Arc::new(ItemQueries::new(SeaOrmItemReadModel::new(db.clone()))),
        })
    }

    const PEN: Option<&str> = Some(r#"{"name":" pen "}"#);
    const ITEMS: &str = "/api/v1/tmplsvc/items";

    #[tokio::test]
    async fn members_create_and_anyone_reads() {
        let app = app(&testing::sqlite().await);

        let anonymous = send(&app, "POST", ITEMS, None, None, PEN).await;
        let revoked = send(&app, "POST", ITEMS, Some("withdrawn"), None, PEN).await;
        let down = send(&app, "POST", ITEMS, Some("down"), None, PEN).await;
        let blank = send(&app, "POST", ITEMS, Some("u1"), None, Some(r#"{"name":" "}"#)).await;
        let created = send(&app, "POST", ITEMS, Some("u1"), None, PEN).await;

        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(revoked.status(), StatusCode::FORBIDDEN);
        assert_eq!(down.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(blank.status(), StatusCode::BAD_REQUEST);
        assert_eq!(created.status(), StatusCode::CREATED);
        let location = created.headers()[header::LOCATION].to_str().unwrap().to_string();
        let body = json(created).await;
        assert_eq!(body["name"], "pen");
        assert_eq!(location, format!("{ITEMS}/{}", body["id"].as_str().unwrap()));

        let detail = send(&app, "GET", &location, None, None, None).await;
        assert_eq!(detail.status(), StatusCode::OK);
        let list = json(send(&app, "GET", ITEMS, None, None, None).await).await;
        assert_eq!(list["totalElements"], 1);
        assert_eq!(list["items"][0]["ownerId"], "u1");
        let missing = send(&app, "GET", &format!("{ITEMS}/nope"), None, None, None).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_bad_sort_or_page_is_a_bad_request() {
        let app = app(&testing::sqlite().await);
        for uri in [
            format!("{ITEMS}?sort=owner,asc"),
            format!("{ITEMS}?size=101"),
            format!("{ITEMS}?from=yesterday"),
        ] {
            let res = send(&app, "GET", &uri, None, None, None).await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{uri}");
        }
        let res = send(&app, "GET", &format!("{ITEMS}?sort=name,asc"), None, None, None).await;
        assert_eq!(res.status(), StatusCode::OK);
    }
}
