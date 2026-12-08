//! Gateway: the only public entry point.
//!
//! For every request it
//!
//! 1. removes `x-user-id` and `x-request-id` sent by the client, so nobody
//!    can impersonate a member (the original project missed this on
//!    whitelisted paths),
//! 2. assigns a fresh `x-request-id`,
//! 3. verifies a `Bearer` token if present (RS256, `iss`, `aud`, `exp`) and
//!    puts the subject into `x-user-id`; an invalid token is rejected with 401,
//! 4. hides internal paths and forwards the rest to user, board or auth.
//!
//! The gateway authenticates; services authorize. A service that needs a
//! member rejects requests without `x-user-id`.
//!
//! This crate never depends on the auth crate. On fly.io `edge-fly` passes
//! auth's routes in as `local` routes; elsewhere auth is an upstream.

mod auth;
mod proxy;

use std::time::Duration;

use axum::Router;
use axum::http::{HeaderValue, Method, header};
use axum::middleware;
use axum::routing::any;
use blueprint_core::config::EmbeddedProfiles;
use blueprint_core::error::Problem;
use blueprint_core::http::HttpConfig;
use blueprint_core::telemetry::TelemetryConfig;
use serde::Deserialize;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use url::Url;

pub use auth::JwtVerifyConfig;

pub const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("config");

#[derive(Debug, Clone, Deserialize)]
pub struct Settings {
    pub http: HttpConfig,
    pub telemetry: TelemetryConfig,
    pub gateway: GatewayConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GatewayConfig {
    pub upstreams: Upstreams,
    pub jwt: JwtVerifyConfig,
    #[serde(default)]
    pub cors_allowed_origins: Vec<String>,
    pub max_body_bytes: usize,
    pub request_timeout_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Upstreams {
    /// Absent when auth runs in the same process (edge-fly).
    #[serde(default)]
    pub auth: Option<Url>,
    pub user: Url,
    pub board: Url,
}

/// Builds the gateway. `local` routes are served in-process and go through
/// the same middleware (edge-fly passes auth's routes here).
pub fn app(cfg: &GatewayConfig, local: Router) -> anyhow::Result<Router> {
    let verifier = auth::Verifier::new(&cfg.jwt)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(cfg.request_timeout_secs))
        .connect_timeout(Duration::from_secs(10))
        // Redirects are the client's business.
        .redirect(reqwest::redirect::Policy::none())
        .build()?;

    let mut router = Router::new()
        .route(
            "/api/v1/users",
            any(proxy::forward).with_state(proxy::Upstream::new(&client, &cfg.upstreams.user)),
        )
        .route(
            "/api/v1/users/{*rest}",
            any(proxy::forward).with_state(proxy::Upstream::new(&client, &cfg.upstreams.user)),
        )
        .route(
            "/api/v1/posts",
            any(proxy::forward).with_state(proxy::Upstream::new(&client, &cfg.upstreams.board)),
        )
        .route(
            "/api/v1/posts/{*rest}",
            any(proxy::forward).with_state(proxy::Upstream::new(&client, &cfg.upstreams.board)),
        );
    if let Some(auth_url) = &cfg.upstreams.auth {
        router = router.route(
            "/api/v1/auth/{*rest}",
            any(proxy::forward).with_state(proxy::Upstream::new(&client, auth_url)),
        );
    }

    Ok(router
        .merge(local)
        .fallback(|| async { Problem::not_found() })
        .layer(middleware::from_fn_with_state(verifier, auth::authenticate))
        .layer(middleware::from_fn(auth::hide_internal))
        .layer(RequestBodyLimitLayer::new(cfg.max_body_bytes))
        .layer(cors(&cfg.cors_allowed_origins)))
}

fn cors(origins: &[String]) -> CorsLayer {
    let origins: Vec<HeaderValue> = origins.iter().filter_map(|o| o.parse().ok()).collect();
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
        ])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
        .max_age(Duration::from_secs(600))
}

#[cfg(test)]
mod tests;
