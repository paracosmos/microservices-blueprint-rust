//! Auth: login and access-token issuing. It owns no database: credentials
//! are checked by user over gRPC.
//!
//! The binary in `main.rs` runs it alone (compose, Kubernetes). On fly.io
//! the `edge-fly` binary mounts [`routes`] inside the gateway process.
//!
//! Ports and adapters:
//!
//! | Port | Adapter |
//! | --- | --- |
//! | [`UserDirectory`] (credential check) | [`GrpcUserDirectory`], tonic client to user |
//! | [`TokenIssuer`] | [`JwtIssuer`], RS256 with jsonwebtoken |

mod directory;
mod token;

use std::sync::Arc;

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use blueprint_core::config::EmbeddedProfiles;
use blueprint_core::error::Problem;
use blueprint_core::http::HttpConfig;
use blueprint_core::telemetry::TelemetryConfig;
use serde::{Deserialize, Serialize};

pub use directory::{DirectoryError, GrpcUserDirectory, Identity, UserDirectory};
pub use token::{IssuedToken, JwtConfig, JwtIssuer, TokenIssuer};

pub const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("config");

#[derive(Debug, Clone, Deserialize)]
pub struct Settings {
    pub http: HttpConfig,
    pub telemetry: TelemetryConfig,
    pub auth: AuthConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AuthConfig {
    /// gRPC address of user, for example `http://user:50051` or, on fly.io,
    /// `http://<app>.flycast:50051`.
    pub user_grpc_url: String,
    pub jwt: JwtConfig,
}

/// Builds the router with the real adapters. The gRPC channel connects
/// lazily, so auth starts even while user is still asleep (fly auto-stop).
pub fn routes_from_config(cfg: &AuthConfig) -> anyhow::Result<Router> {
    let directory = GrpcUserDirectory::connect_lazy(&cfg.user_grpc_url)?;
    let issuer = JwtIssuer::new(&cfg.jwt)?;
    Ok(routes(directory, issuer))
}

/// Auth's own routes, without health checks. `edge-fly` mounts these in the
/// gateway process; the standalone binary adds health checks.
pub fn routes<D: UserDirectory, T: TokenIssuer>(directory: D, issuer: T) -> Router {
    Router::new()
        .route("/api/v1/auth/signin", post(sign_in::<D, T>))
        .with_state(Arc::new(AuthState { directory, issuer }))
}

struct AuthState<D, T> {
    directory: D,
    issuer: T,
}

#[derive(Deserialize)]
pub struct SignInRequest {
    pub email: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenResponse {
    pub access_token: String,
    pub token_type: &'static str,
    pub expires_in: u64,
}

async fn sign_in<D: UserDirectory, T: TokenIssuer>(
    State(state): State<Arc<AuthState<D, T>>>,
    Json(req): Json<SignInRequest>,
) -> Result<Json<TokenResponse>, Problem> {
    let identity = state
        .directory
        .sign_in_local(&req.email, &req.password)
        .await
        .map_err(|e| match e {
            DirectoryError::InvalidCredentials => Problem::unauthorized(),
            DirectoryError::Unavailable(msg) => {
                tracing::warn!(error = %msg, "user service unavailable");
                Problem::new(axum::http::StatusCode::SERVICE_UNAVAILABLE, None)
            }
        })?;
    let token = state
        .issuer
        .issue(&identity.user_id)
        .map_err(Problem::internal)?;
    tracing::info!(user_id = %identity.user_id, "signed in");
    Ok(Json(TokenResponse {
        access_token: token.token,
        token_type: "Bearer",
        expires_in: token.expires_in,
    }))
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use blueprint_core::config::{Profile, load_for, placeholder_secrets};
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn every_profile_loads() {
        for profile in Profile::ALL {
            load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets()))
                .unwrap_or_else(|e| panic!("{profile}: {e}"));
        }
    }

    struct FakeDirectory;

    impl UserDirectory for FakeDirectory {
        async fn sign_in_local(
            &self,
            email: &str,
            password: &str,
        ) -> Result<Identity, DirectoryError> {
            if email == "kim@example.com" && password == "password123" {
                Ok(Identity {
                    user_id: "u-1".into(),
                })
            } else {
                Err(DirectoryError::InvalidCredentials)
            }
        }
    }

    #[tokio::test]
    async fn sign_in_issues_a_verifiable_token() {
        let (issuer, verify_key) = token::tests::issuer();
        let app = routes(FakeDirectory, issuer);

        let ok = app
            .clone()
            .oneshot(
                Request::post("/api/v1/auth/signin")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"email":"kim@example.com","password":"password123"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(ok.into_body(), 1 << 16).await.unwrap()).unwrap();
        let sub = token::tests::verify(body["accessToken"].as_str().unwrap(), &verify_key);
        assert_eq!(sub, "u-1");

        let bad = app
            .oneshot(
                Request::post("/api/v1/auth/signin")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"email":"kim@example.com","password":"nope-nope"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
    }
}
