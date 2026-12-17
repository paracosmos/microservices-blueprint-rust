//! Administrators' API. Every route takes [`AdminUser`] and checks that the
//! administrator is still active; a change and its audit entry are written
//! in one transaction ([`crate::db`]).
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | GET | /api/v1/admin/tmplsvc/items?page&size&from&to&sort&q&status | admin |
//! | DELETE | /api/v1/admin/tmplsvc/items/{id} | admin |
//! | GET | /api/v1/admin/tmplsvc/audit?page&size&from&to&actorId&targetId&action | admin |

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use blueprint_core::audit::{AuditEntryResponse, AuditParams};
use blueprint_core::error::Problem;
use blueprint_core::http::AdminUser;
use blueprint_core::query::{PageParams, PageResponse, PeriodParams, SortParams};
use blueprint_query::{PageRequest, Period, SearchText, Sort, one_of};
use serde::{Deserialize, Serialize};
use tmplsvc_application::MemberAccess;
use tmplsvc_application::commands::{ItemCommands, ItemEventFactory, ItemStore};
use tmplsvc_application::queries::{
    AdminItemFilter, AdminItemQueries, ItemReadModel, ItemSort, ItemStatus, ItemView,
};

use crate::http::problem;

pub struct AdminState<S, F, M, Q> {
    pub commands: Arc<ItemCommands<S, F, M>>,
    pub queries: Arc<AdminItemQueries<Q, M>>,
}

impl<S, F, M, Q> Clone for AdminState<S, F, M, Q> {
    fn clone(&self) -> Self {
        Self {
            commands: self.commands.clone(),
            queries: self.queries.clone(),
        }
    }
}

pub fn router<S: ItemStore, F: ItemEventFactory, M: MemberAccess, Q: ItemReadModel>(
    state: AdminState<S, F, M, Q>,
) -> Router {
    Router::new()
        .route("/api/v1/admin/tmplsvc/items", get(list::<S, F, M, Q>))
        .route(
            "/api/v1/admin/tmplsvc/items/{id}",
            delete(remove::<S, F, M, Q>),
        )
        .route("/api/v1/admin/tmplsvc/audit", get(audit::<S, F, M, Q>))
        .with_state(state)
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AdminItemParams {
    /// Part of the name, at most 100 characters, case ignored.
    pub q: Option<String>,
    /// `active` or `deleted`; all without it.
    pub status: Option<String>,
}

impl AdminItemParams {
    /// An empty value counts as absent.
    fn filter(self, period: Period) -> Result<AdminItemFilter, Problem> {
        let text = match self.q.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(q) => Some(SearchText::parse(q)?),
        };
        let status = one_of("status", self.status.as_deref(), ItemStatus::CHOICES)?;
        Ok(AdminItemFilter {
            text,
            status,
            period,
        })
    }
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminItemResponse {
    id: String,
    owner_id: String,
    name: String,
    /// Unix milliseconds.
    created_at: i64,
    /// Unix milliseconds; null while the item is not deleted.
    deleted_at: Option<i64>,
}

impl From<ItemView> for AdminItemResponse {
    fn from(i: ItemView) -> Self {
        Self {
            id: i.id,
            owner_id: i.owner_id,
            name: i.name,
            created_at: i.created_at_ms,
            deleted_at: i.deleted_at_ms,
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/tmplsvc/items",
    operation_id = "admin_list_tmplsvc_items",
    tag = "admin",
    security(("bearer" = [])),
    description = "Deleted items included. Sorted by `createdAt` or `name`; newest first by default.",
    params(PageParams, PeriodParams, SortParams, AdminItemParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<AdminItemResponse>),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an administrator, or one whose access was revoked", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn list<S: ItemStore, F: ItemEventFactory, M: MemberAccess, Q: ItemReadModel>(
    State(s): State<AdminState<S, F, M, Q>>,
    AdminUser(admin_id): AdminUser,
    Query(page): Query<PageParams>,
    Query(period): Query<PeriodParams>,
    Query(sort): Query<SortParams>,
    Query(params): Query<AdminItemParams>,
) -> Result<Json<PageResponse<AdminItemResponse>>, Problem> {
    let sort = Sort::parse(sort.sort.as_deref(), Sort::desc(ItemSort::CreatedAt))?;
    let filter = params.filter(period.try_into()?)?;
    let page = s
        .queries
        .items(&admin_id, &filter, &page.try_into()?, sort)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(page, AdminItemResponse::from)))
}

#[utoipa::path(
    delete,
    path = "/api/v1/admin/tmplsvc/items/{id}",
    operation_id = "admin_delete_tmplsvc_item",
    tag = "admin",
    security(("bearer" = [])),
    params(("id" = String, Path, description = "item id")),
    responses(
        (status = 204, description = "Deleted, and recorded in the audit log"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an administrator, or one whose access was revoked (checked before the item is looked up)", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "missing or already deleted", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn remove<S: ItemStore, F: ItemEventFactory, M: MemberAccess, Q: ItemReadModel>(
    State(s): State<AdminState<S, F, M, Q>>,
    AdminUser(admin_id): AdminUser,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    s.commands
        .delete_as_admin(&id, &admin_id)
        .await
        .map_err(problem)?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/tmplsvc/audit",
    operation_id = "admin_list_tmplsvc_audit",
    tag = "admin",
    security(("bearer" = [])),
    description = "What administrators changed in tmplsvc, newest first.",
    params(PageParams, AuditParams, PeriodParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<AuditEntryResponse>),
        (status = 400, description = "Bad Request", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an administrator, or one whose access was revoked", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "the member check is unavailable", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn audit<S: ItemStore, F: ItemEventFactory, M: MemberAccess, Q: ItemReadModel>(
    State(s): State<AdminState<S, F, M, Q>>,
    AdminUser(admin_id): AdminUser,
    Query(page): Query<PageParams>,
    Query(params): Query<AuditParams>,
    Query(period): Query<PeriodParams>,
) -> Result<Json<PageResponse<AuditEntryResponse>>, Problem> {
    let page = PageRequest::try_from(page)?;
    let filter = params.filter(Period::try_from(period)?);
    let found = s
        .queries
        .audit(&admin_id, &filter, &page)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(found, Into::into)))
}

/// OpenAPI paths of this router.
#[derive(utoipa::OpenApi)]
#[openapi(paths(list, remove, audit))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use tmplsvc_application::queries::ItemQueries;

    use super::*;
    use crate::db::{SeaOrmItemStore, testing};
    use crate::events::EnvelopeFactory;
    use crate::http::testing::{json, send};
    use crate::http::{self, HttpState};
    use crate::members::testing::Members;
    use crate::read_db::SeaOrmItemReadModel;

    const ADMIN: Option<&str> = Some("admin");
    const ITEMS: &str = "/api/v1/admin/tmplsvc/items";
    const AUDIT: &str = "/api/v1/admin/tmplsvc/audit";

    fn app(db: &sea_orm::DatabaseConnection) -> Router {
        let commands = Arc::new(ItemCommands::new(
            SeaOrmItemStore::new(db.clone()),
            EnvelopeFactory,
            Members,
        ));
        let read = SeaOrmItemReadModel::new(db.clone());
        http::router(HttpState {
            commands: commands.clone(),
            queries: Arc::new(ItemQueries::new(read.clone())),
        })
        .merge(router(AdminState {
            commands,
            queries: Arc::new(AdminItemQueries::new(read, Members)),
        }))
    }

    async fn create(app: &Router, name: &str) -> String {
        let body = format!(r#"{{"name":"{name}"}}"#);
        let res = send(app, "POST", "/api/v1/tmplsvc/items", Some("u1"), None, Some(&body)).await;
        json(res).await["id"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn only_active_administrators_get_in() {
        let app = app(&testing::sqlite().await);
        for uri in [ITEMS, AUDIT] {
            let anonymous = send(&app, "GET", uri, None, None, None).await;
            let member = send(&app, "GET", uri, Some("u1"), None, None).await;
            let revoked = send(&app, "GET", uri, Some("withdrawn"), Some("admin"), None).await;
            let down = send(&app, "GET", uri, Some("down"), Some("admin"), None).await;
            let admin = send(&app, "GET", uri, ADMIN, Some("admin"), None).await;
            assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(member.status(), StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(revoked.status(), StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(down.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
            assert_eq!(admin.status(), StatusCode::OK, "{uri}");
        }
    }

    #[tokio::test]
    async fn a_delete_hides_the_item_and_is_audited_once() {
        let app = app(&testing::sqlite().await);
        let id = create(&app, "pen").await;
        let item = format!("{ITEMS}/{id}");

        let by_member = send(&app, "DELETE", &item, Some("u1"), None, None).await;
        let deleted = send(&app, "DELETE", &item, ADMIN, Some("admin"), None).await;
        let again = send(&app, "DELETE", &item, ADMIN, Some("admin"), None).await;

        assert_eq!(by_member.status(), StatusCode::FORBIDDEN);
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        assert_eq!(again.status(), StatusCode::NOT_FOUND);
        let public = send(&app, "GET", &format!("/api/v1/tmplsvc/items/{id}"), None, None, None).await;
        assert_eq!(public.status(), StatusCode::NOT_FOUND);
        let listed = json(send(&app, "GET", &format!("{ITEMS}?status=deleted"), ADMIN, Some("admin"), None).await).await;
        assert_eq!(listed["items"][0]["id"], id.as_str());
        assert!(listed["items"][0]["deletedAt"].is_i64());
        let audit = json(send(&app, "GET", &format!("{AUDIT}?targetId={id}"), ADMIN, Some("admin"), None).await).await;
        assert_eq!(audit["totalElements"], 1);
        assert_eq!(audit["items"][0]["action"], "item.delete");
        assert_eq!(audit["items"][0]["detail"]["ownerId"], "u1");
    }

    #[tokio::test]
    async fn the_list_filters_by_name_and_status() {
        let app = app(&testing::sqlite().await);
        create(&app, "Red Pen").await;
        create(&app, "cup").await;
        let get = |uri: String| {
            let app = app.clone();
            async move { send(&app, "GET", &uri, ADMIN, Some("admin"), None).await }
        };

        let pens = json(get(format!("{ITEMS}?q=pen")).await).await;
        let blank = json(get(format!("{ITEMS}?q=&status=")).await).await;
        let active = json(get(format!("{ITEMS}?status=active&sort=name,asc")).await).await;

        assert_eq!(pens["totalElements"], 1);
        assert_eq!(blank["totalElements"], 2, "empty means absent");
        assert_eq!(active["items"][0]["name"], "Red Pen");
        for bad in ["status=gone", "sort=owner,asc", &format!("q={}", "a".repeat(101))] {
            let res = get(format!("{ITEMS}?{bad}")).await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{bad}");
        }
    }
}
