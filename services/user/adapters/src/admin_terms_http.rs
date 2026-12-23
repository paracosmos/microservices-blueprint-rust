//! The administrators' API for terms versions. There is none to change or
//! delete a version or a translation: consents point at the text the member saw.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | GET | /api/v1/admin/terms | admin |
//! | POST | /api/v1/admin/terms | admin |
//! | POST | /api/v1/admin/terms/{id}/translations | admin |

use std::sync::Arc;
use std::time::SystemTime;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::http::AdminUser;
use blueprint_core::query::{PageParams, PageResponse};
use blueprint_query::{PageRequest, one_of};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use user_application::{
    PublishedTerms, TermsDraft, TermsRepository, TermsService, TermsTranslation, TranslationDraft,
    UserRepository,
};
use user_domain::{Locale, TermsKind};

use crate::http::{problem, rfc3339};

pub fn router<T: TermsRepository, R: UserRepository>(terms: Arc<TermsService<T, R>>) -> Router {
    Router::new()
        .route(
            "/api/v1/admin/terms",
            get(list_terms::<T, R>).post(publish_terms::<T, R>),
        )
        .route(
            "/api/v1/admin/terms/{id}/translations",
            post(translate_terms::<T, R>),
        )
        .with_state(terms)
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TermsKindParams {
    /// `TOS`, `PRIVACY` or `MARKETING`.
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PublishTermsRequest {
    /// `TOS`, `PRIVACY` or `MARKETING`.
    pub kind: String,
    /// 1 to 20 characters, unique in its kind.
    pub version: String,
    /// 1 to 200 characters.
    pub title: String,
    /// 1 to 50000 characters.
    pub content: String,
    /// An `https` address of at most 500 characters.
    pub content_url: Option<String>,
    /// Sign-up needs consent to every required version in effect.
    pub required: bool,
    /// RFC 3339 with an offset, cut to whole seconds, not in the past and
    /// before 2038; now when absent.
    pub effective_at: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdminTermsResponse {
    pub id: String,
    pub kind: &'static str,
    pub version: String,
    pub title: String,
    pub content: String,
    pub content_url: Option<String>,
    pub required: bool,
    pub effective_at: String,
    /// Languages it is translated into; the original is in `ko`.
    pub translations: Vec<&'static str>,
    pub created_at: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct TranslateTermsRequest {
    /// `en`.
    pub locale: String,
    /// 1 to 200 characters.
    pub title: String,
    /// 1 to 50000 characters.
    pub content: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TermsTranslationResponse {
    pub terms_id: String,
    pub locale: &'static str,
    pub title: String,
    pub content: String,
    pub created_at: String,
}

impl From<TermsTranslation> for TermsTranslationResponse {
    fn from(t: TermsTranslation) -> Self {
        Self {
            terms_id: t.terms_id,
            locale: t.locale.as_str(),
            title: t.title,
            content: t.content,
            created_at: rfc3339(t.created_at),
        }
    }
}

impl From<PublishedTerms> for AdminTermsResponse {
    fn from(p: PublishedTerms) -> Self {
        Self {
            id: p.terms.id,
            kind: p.terms.kind.as_str(),
            version: p.terms.version,
            title: p.terms.title,
            content: p.terms.content,
            content_url: p.terms.content_url,
            required: p.terms.required,
            effective_at: rfc3339(p.terms.effective_at),
            translations: p.translations.into_iter().map(Locale::as_str).collect(),
            created_at: rfc3339(p.created_at),
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/admin/terms",
    operation_id = "list_admin_terms",
    tag = "admin",
    security(("bearer" = [])),
    description = "Every terms version, those not yet in effect included, by effective time, newest first.",
    params(PageParams, TermsKindParams),
    responses(
        (status = 200, description = "OK", body = PageResponse<AdminTermsResponse>),
        (status = 400, description = "invalid page or kind", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an administrator", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn list_terms<T: TermsRepository, R: UserRepository>(
    State(terms): State<Arc<TermsService<T, R>>>,
    AdminUser(actor): AdminUser,
    Query(page): Query<PageParams>,
    Query(params): Query<TermsKindParams>,
) -> Result<Json<PageResponse<AdminTermsResponse>>, Problem> {
    let page = PageRequest::try_from(page)?;
    let kinds = [
        TermsKind::TermsOfService,
        TermsKind::Privacy,
        TermsKind::Marketing,
    ];
    let kind = one_of(
        "kind",
        params.kind.as_deref(),
        &kinds.map(|k| (k.as_str(), k)),
    )?;
    let found = terms
        .published(&actor, kind, &page)
        .await
        .map_err(problem)?;
    Ok(Json(PageResponse::from_page(found, Into::into)))
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/terms",
    operation_id = "publish_terms",
    tag = "admin",
    security(("bearer" = [])),
    description = "Publishes a version, which cannot be changed afterwards. It is public at once among the versions of its kind, and members are asked for consent once it is in effect.",
    request_body = PublishTermsRequest,
    responses(
        (status = 201, description = "Created", body = AdminTermsResponse),
        (status = 400, description = "invalid input, or an effective time in the past", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an administrator", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "the kind already has this version, or one that takes effect at that time", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn publish_terms<T: TermsRepository, R: UserRepository>(
    State(terms): State<Arc<TermsService<T, R>>>,
    AdminUser(actor): AdminUser,
    Json(req): Json<PublishTermsRequest>,
) -> Result<(StatusCode, Json<AdminTermsResponse>), Problem> {
    let effective_at = req
        .effective_at
        .map(|raw| OffsetDateTime::parse(&raw, &Rfc3339).map(SystemTime::from))
        .transpose()
        .map_err(|_| Problem::bad_request("effectiveAt must be an RFC 3339 time with an offset"))?;
    let draft = TermsDraft {
        kind: req.kind,
        version: req.version,
        title: req.title,
        content: req.content,
        content_url: req.content_url,
        required: req.required,
        effective_at,
    };
    let published = terms.publish(&actor, draft).await.map_err(problem)?;
    tracing::info!(admin_id = %actor, terms_id = %published.terms.id, "terms version published");
    Ok((StatusCode::CREATED, Json(published.into())))
}

#[utoipa::path(
    post,
    path = "/api/v1/admin/terms/{id}/translations",
    operation_id = "translate_terms",
    tag = "admin",
    security(("bearer" = [])),
    description = "Adds a translation of a version, which cannot be changed afterwards. Readers who ask for that language get it at once.",
    params(("id" = String, Path, description = "terms version")),
    request_body = TranslateTermsRequest,
    responses(
        (status = 201, description = "Created", body = TermsTranslationResponse),
        (status = 400, description = "invalid input, an unknown language, or that of the original", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "Unauthorized", body = Problem, content_type = "application/problem+json"),
        (status = 403, description = "not an administrator", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "no such version", body = Problem, content_type = "application/problem+json"),
        (status = 409, description = "the version already has a translation in this language", body = Problem, content_type = "application/problem+json"),
    ),
)]
async fn translate_terms<T: TermsRepository, R: UserRepository>(
    State(terms): State<Arc<TermsService<T, R>>>,
    AdminUser(actor): AdminUser,
    Path(id): Path<String>,
    Json(req): Json<TranslateTermsRequest>,
) -> Result<(StatusCode, Json<TermsTranslationResponse>), Problem> {
    let draft = TranslationDraft {
        locale: req.locale,
        title: req.title,
        content: req.content,
    };
    let added = terms.translate(&actor, &id, draft).await.map_err(problem)?;
    tracing::info!(admin_id = %actor, terms_id = %added.terms_id, locale = added.locale.as_str(), "terms translation added");
    Ok((StatusCode::CREATED, Json(added.into())))
}

#[derive(utoipa::OpenApi)]
#[openapi(paths(list_terms, publish_terms, translate_terms))]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use blueprint_core::http::USER_ROLE_HEADER;
    use blueprint_db::audit;
    use blueprint_query::audit::AuditFilter;
    use sea_orm::{ConnectionTrait, TransactionTrait};
    use user_application::UserService;

    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{SeaOrmTermsRepository, SeaOrmUserRepository, testing};
    use crate::http::tests::{call, json};

    fn request(method: &str, query: &str, admin: &str, body: &str) -> Request<Body> {
        let path = format!("/api/v1/admin/terms{query}");
        let mut req = json(method, &path, Some(admin), body);
        req.headers_mut()
            .insert(USER_ROLE_HEADER, "admin".parse().unwrap());
        req
    }

    fn body(version: &str, effective_at: &str) -> String {
        serde_json::json!({
            "kind": "TOS", "version": version, "title": "Terms", "content": "text",
            "required": true, "effectiveAt": effective_at,
        })
        .to_string()
    }

    #[tokio::test]
    async fn a_version_is_published_once_and_recorded() {
        for t in testing::databases().await {
            let users = SeaOrmUserRepository::new(t.db.clone());
            let root = UserService::new(users.clone(), Argon2Hasher)
                .create_admin("root@example.com", &testing::PASSPHRASE)
                .await
                .unwrap()
                .unwrap()
                .id;
            let service = Arc::new(TermsService::new(
                SeaOrmTermsRepository::new(t.db.clone()),
                users,
            ));
            let app = router(service.clone());
            let later = "2037-01-01T09:00:00.5+09:00";

            let (status, created) = call(&app, request("POST", "", &root, &body("2", later))).await;
            assert_eq!(status, StatusCode::CREATED, "{}", t.backend);
            assert_eq!(created["effectiveAt"], "2037-01-01T00:00:00Z");
            assert!(service.in_effect(Locale::Ko).await.unwrap().is_empty());
            let now = serde_json::json!({
                "kind": "TOS", "version": "1", "title": "Terms", "required": false,
                "content": "가".repeat(50_000),
            });
            let (status, _) = call(&app, request("POST", "", &root, &now.to_string())).await;
            assert_eq!(status, StatusCode::CREATED, "{}", t.backend);
            assert_eq!(service.in_effect(Locale::Ko).await.unwrap()[0].version, "1");

            for (version, at, detail) in [
                ("2", "2037-02-01T00:00:00Z", "this version already exists"),
                ("3", later, "another version takes effect at that time"),
            ] {
                let (status, answer) =
                    call(&app, request("POST", "", &root, &body(version, at))).await;
                assert_eq!(status, StatusCode::CONFLICT, "{}", t.backend);
                assert_eq!(answer["detail"], detail);
            }
            for at in [
                "2020-01-01T00:00:00Z",
                "2037-01-01T00:00:00",
                "tomorrow",
                "2038-01-01T00:00:00Z",
                "9999-12-31T23:59:59-01:00",
            ] {
                let (status, _) = call(&app, request("POST", "", &root, &body("4", at))).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{at}");
            }

            let (status, list) = call(&app, request("GET", "?kind=TOS&size=1", &root, "")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(list["totalElements"], 2);
            assert_eq!(list["items"][0], created);
            let (_, list) = call(&app, request("GET", "?kind=PRIVACY", &root, "")).await;
            assert_eq!(list["totalElements"], 0);
            let (status, answer) = call(&app, request("GET", "?kind=tos", &root, "")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                answer["detail"],
                "kind must be one of: TOS, PRIVACY, MARKETING"
            );

            let all = PageRequest::default();
            let log = audit::page(&t.db, &AuditFilter::default(), &all).await;
            let log = log.unwrap().items;
            assert_eq!(log.len(), 2, "{}", t.backend);
            let entry = log.iter().find(|e| created["id"] == e.target_id.as_str());
            let entry = entry.unwrap();
            assert_eq!(
                (entry.action.as_str(), entry.target_type.as_str()),
                ("terms.publish", "terms")
            );
            assert_eq!(entry.detail, r#"{"kind":"TOS","version":"2"}"#);

            // The role was revoked; the token still says admin.
            t.db.execute_unprepared("UPDATE users SET role = NULL")
                .await
                .unwrap();
            for (method, body) in [("GET", String::new()), ("POST", body("5", later))] {
                let (status, _) = call(&app, request(method, "", &root, &body)).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{method}");
            }
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn a_translation_is_added_once_and_recorded() {
        for t in testing::databases().await {
            let users = SeaOrmUserRepository::new(t.db.clone());
            let root = UserService::new(users.clone(), Argon2Hasher)
                .create_admin("root@example.com", &testing::PASSPHRASE)
                .await
                .unwrap()
                .unwrap()
                .id;
            let service = Arc::new(TermsService::new(
                SeaOrmTermsRepository::new(t.db.clone()),
                users,
            ));
            let app = router(service.clone());
            let later = body("1", "2037-01-01T00:00:00Z");
            let (_, version) = call(&app, request("POST", "", &root, &later)).await;
            assert_eq!(version["translations"], serde_json::json!([]));
            let id = version["id"].as_str().unwrap();
            let translate = |id: &str, locale: &str, title: &str| {
                let body = serde_json::json!({
                    "locale": locale, "title": title, "content": "x".repeat(50_000),
                });
                let path = format!("/{id}/translations");
                request("POST", &path, &root, &body.to_string())
            };

            let (status, added) = call(&app, translate(id, "en", "Terms")).await;
            assert_eq!(status, StatusCode::CREATED, "{}: {added}", t.backend);
            assert_eq!(added["termsId"], id);
            assert_eq!(added["locale"], "en");
            let (status, answer) = call(&app, translate(id, "en", "Other")).await;
            assert_eq!(status, StatusCode::CONFLICT, "{}", t.backend);
            assert_eq!(answer["detail"], "this translation already exists");
            for (id, locale, title, want) in [
                ("none", "en", "t", StatusCode::NOT_FOUND),
                (id, "ko", "t", StatusCode::BAD_REQUEST),
                (id, "fr", "t", StatusCode::BAD_REQUEST),
                (id, "en", " ", StatusCode::BAD_REQUEST),
            ] {
                let (status, _) = call(&app, translate(id, locale, title)).await;
                assert_eq!(status, want, "{id} {locale} {title:?}");
            }
            let (_, list) = call(&app, request("GET", "", &root, "")).await;
            assert_eq!(list["items"][0]["translations"], serde_json::json!(["en"]));
            let read = service.versions("TOS", Locale::En).await.unwrap();
            assert_eq!(
                (read[0].locale, read[0].title.as_str()),
                (Locale::En, "Terms")
            );
            let original = service.versions("TOS", Locale::Ko).await.unwrap();
            assert_eq!(original[0].locale, Locale::Ko);

            let all = PageRequest::default();
            let log = audit::page(&t.db, &AuditFilter::default(), &all).await;
            let log = log.unwrap().items;
            assert_eq!(log.len(), 2, "{}", t.backend);
            let entry = log.iter().find(|e| e.action == "terms.translate").unwrap();
            assert_eq!(
                (entry.target_type.as_str(), entry.target_id.as_str()),
                ("terms", id)
            );
            assert_eq!(entry.detail, r#"{"locale":"en"}"#);

            t.db.execute_unprepared("UPDATE users SET role = NULL")
                .await
                .unwrap();
            let (status, _) = call(&app, translate(id, "en", "t")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{}", t.backend);
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn an_id_in_upper_case_adds_a_readable_translation_or_none() {
        for t in testing::databases().await {
            let users = SeaOrmUserRepository::new(t.db.clone());
            let root = UserService::new(users.clone(), Argon2Hasher)
                .create_admin("root@example.com", &testing::PASSPHRASE)
                .await
                .unwrap()
                .unwrap()
                .id;
            t.db.execute_unprepared(ONE_VERSION).await.unwrap();
            let service = Arc::new(TermsService::new(
                SeaOrmTermsRepository::new(t.db.clone()),
                users,
            ));
            let app = router(service.clone());
            let body = r#"{"locale":"en","title":"t","content":"c"}"#;
            let (status, added) =
                call(&app, request("POST", "/T1/translations", &root, body)).await;
            let read = service.versions("TOS", Locale::En).await.unwrap();
            if status == StatusCode::CREATED {
                assert_eq!(added["termsId"], "t1", "{}", t.backend);
                assert_eq!(read[0].locale, Locale::En, "{}", t.backend);
            } else {
                assert_eq!(status, StatusCode::NOT_FOUND, "{}", t.backend);
                assert_eq!(read[0].locale, Locale::Ko, "{}", t.backend);
            }
            t.cleanup().await;
        }
    }

    const ONE_VERSION: &str = "INSERT INTO terms (id, kind, version, title, content, required, effective_at, created_at) \
         VALUES ('t1', 'TOS', '1', 't', 'c', TRUE, '2026-01-01 00:00:00', '2026-01-01 00:00:00')";

    #[tokio::test]
    async fn two_admins_adding_the_same_translation_get_one_and_a_409() {
        for t in testing::databases().await {
            // SQLite has one writer and the test database one connection.
            if t.backend != "sqlite" {
                translate_during_a_translation_on(&t.db).await;
            }
            t.cleanup().await;
        }
    }

    async fn translate_during_a_translation_on(db: &sea_orm::DatabaseConnection) {
        let users = SeaOrmUserRepository::new(db.clone());
        let root = UserService::new(users.clone(), Argon2Hasher)
            .create_admin("root@example.com", &testing::PASSPHRASE)
            .await
            .unwrap()
            .unwrap()
            .id;
        db.execute_unprepared(ONE_VERSION).await.unwrap();
        // Another admin's translation, not committed yet.
        let other = db.begin().await.unwrap();
        other
            .execute_unprepared(
                "INSERT INTO terms_translations (terms_id, locale, title, content, created_at) \
                 VALUES ('t1', 'en', 't', 'c', '2026-01-01 00:00:00')",
            )
            .await
            .unwrap();
        let app = router(Arc::new(TermsService::new(
            SeaOrmTermsRepository::new(db.clone()),
            users,
        )));
        let body = r#"{"locale":"en","title":"t","content":"c"}"#;
        let translate = request("POST", "/t1/translations", &root, body);
        let second = tokio::spawn(async move { call(&app, translate).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!second.is_finished(), "waits for the first");
        other.commit().await.unwrap();
        let (status, answer) = second.await.unwrap();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(answer["detail"], "this translation already exists");
    }

    #[tokio::test]
    async fn two_admins_publishing_the_same_version_get_one_and_a_409() {
        for t in testing::databases().await {
            // SQLite has one writer and the test database one connection.
            if t.backend != "sqlite" {
                publish_during_a_publish_on(&t.db).await;
            }
            t.cleanup().await;
        }
    }

    async fn publish_during_a_publish_on(db: &sea_orm::DatabaseConnection) {
        let users = SeaOrmUserRepository::new(db.clone());
        let root = UserService::new(users.clone(), Argon2Hasher)
            .create_admin("root@example.com", &testing::PASSPHRASE)
            .await
            .unwrap()
            .unwrap()
            .id;
        // Another admin's version, not committed yet.
        let other = db.begin().await.unwrap();
        other
            .execute_unprepared(
                "INSERT INTO terms (id, kind, version, title, content, required, effective_at, created_at) \
                 VALUES ('t1', 'TOS', '2', 't', 'c', TRUE, '2036-01-01 00:00:00', '2026-01-01 00:00:00')",
            )
            .await
            .unwrap();
        let app = router(Arc::new(TermsService::new(
            SeaOrmTermsRepository::new(db.clone()),
            users,
        )));
        let publish = request("POST", "", &root, &body("2", "2037-01-01T00:00:00Z"));
        let second = tokio::spawn(async move { call(&app, publish).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!second.is_finished(), "waits for the first");
        other.commit().await.unwrap();
        let (status, answer) = second.await.unwrap();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(answer["detail"], "this version already exists");
    }

    #[tokio::test]
    async fn the_routes_need_an_administrator() {
        let db = testing::sqlite().await;
        let app = router(Arc::new(TermsService::new(
            SeaOrmTermsRepository::new(db.clone()),
            SeaOrmUserRepository::new(db),
        )));
        let body = body("1", "2037-01-01T00:00:00Z");
        for method in ["GET", "POST"] {
            let path = "/api/v1/admin/terms";
            let (status, _) = call(&app, json(method, path, None, &body)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            let (status, _) = call(&app, json(method, path, Some("m1"), &body)).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        let path = "/api/v1/admin/terms/t1/translations";
        let body = r#"{"locale":"en","title":"t","content":"c"}"#;
        let (status, _) = call(&app, json("POST", path, None, body)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = call(&app, json("POST", path, Some("m1"), body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}
