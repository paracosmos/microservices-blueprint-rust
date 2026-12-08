use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::StatusCode;
use axum::routing::any;
use blueprint_core::config::{Profile, load_for, placeholder_secrets};
use blueprint_core::secret::Secret;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use tower::ServiceExt;

use super::*;

const PRIVATE: &str = include_str!("../../auth/testdata/jwt-test-private.pem");
const PUBLIC: &str = include_str!("../../auth/testdata/jwt-test-public.pem");

#[test]
fn every_profile_loads() {
    for profile in Profile::ALL {
        load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets()))
            .unwrap_or_else(|e| panic!("{profile}: {e}"));
    }
}

fn token(sub: &str, iss: &str) -> String {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let claims = serde_json::json!({ "sub": sub, "iss": iss, "aud": "blueprint", "iat": now, "exp": now + 60 });
    encode(
        &Header::new(Algorithm::RS256),
        &claims,
        &EncodingKey::from_rsa_pem(PRIVATE.as_bytes()).unwrap(),
    )
    .unwrap()
}

/// Upstream that echoes what it received.
async fn echo_upstream() -> Url {
    let app = Router::new().fallback(any(|req: Request| async move {
        let user = req
            .headers()
            .get("x-user-id")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        let rid = req.headers().contains_key("x-request-id");
        let path = req.uri().to_string();
        let body =
            String::from_utf8(to_bytes(req.into_body(), 1 << 16).await.unwrap().to_vec()).unwrap();
        axum::Json(
            serde_json::json!({ "user": user, "requestId": rid, "path": path, "body": body }),
        )
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Url::parse(&format!("http://{addr}")).unwrap()
}

async fn gateway() -> Router {
    let up = echo_upstream().await;
    let cfg = GatewayConfig {
        upstreams: Upstreams {
            auth: None,
            user: up.clone(),
            board: up,
        },
        jwt: JwtVerifyConfig {
            issuer: "blueprint-auth".into(),
            audience: "blueprint".into(),
            public_key_pem: Secret::new(PUBLIC.into()),
        },
        cors_allowed_origins: vec![],
        max_body_bytes: 1024,
        request_timeout_secs: 5,
    };
    app(&cfg, Router::new()).unwrap()
}

async fn call(app: &Router, req: axum::http::Request<Body>) -> (StatusCode, serde_json::Value) {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1 << 16).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[tokio::test]
async fn spoofed_user_id_is_removed() {
    let app = gateway().await;
    let (status, body) = call(
        &app,
        Request::get("/api/v1/posts?page=1")
            .header("x-user-id", "admin")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["user"], "");
    assert_eq!(body["requestId"], true);
    assert_eq!(body["path"], "/api/v1/posts?page=1");
}

#[tokio::test]
async fn valid_token_sets_user_id() {
    let app = gateway().await;
    let req = Request::post("/api/v1/posts")
        .header(
            "authorization",
            format!("Bearer {}", token("u-42", "blueprint-auth")),
        )
        .header("x-user-id", "admin")
        .body(Body::from("hello"))
        .unwrap();
    let (status, body) = call(&app, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["user"], "u-42");
    assert_eq!(body["body"], "hello");
}

#[tokio::test]
async fn bad_tokens_are_rejected() {
    let app = gateway().await;
    for t in [token("u", "someone-else"), "garbage".to_string()] {
        let req = Request::get("/api/v1/users/me")
            .header("authorization", format!("Bearer {t}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(&app, req).await.0, StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn internal_and_unknown_paths_are_hidden() {
    let app = gateway().await;
    for path in ["/api/v1/users/internal/signin", "/api/v1/unknown"] {
        let (status, _) = call(&app, Request::get(path).body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn oversized_body_is_rejected() {
    let app = gateway().await;
    let req = Request::post("/api/v1/posts")
        .header("content-length", "2048")
        .body(Body::from(vec![b'x'; 2048]))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
}
