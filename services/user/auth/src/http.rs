//! Sign-in and the public key set.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | POST | /api/v1/auth/signin | public |
//! | GET | /.well-known/jwks.json | public (read by the edge proxy) |
//! | POST | /api/v1/auth/oauth/{google,apple} | public, only when enabled ([`crate::oauth`]) |

use std::sync::Arc;

use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use blueprint_core::error::Problem;
use jsonwebtoken::jwk::JwkSet;
use serde::{Deserialize, Serialize};

use crate::oauth::{self, OAuthClients};
use crate::port::{CredentialVerifier, ExternalAccounts, TokenIssuer, VerifyError};

struct AuthState<C, T> {
    credentials: Arc<C>,
    issuer: Arc<T>,
}

impl<C, T> Clone for AuthState<C, T> {
    fn clone(&self) -> Self {
        Self {
            credentials: self.credentials.clone(),
            issuer: self.issuer.clone(),
        }
    }
}

/// Routes of the auth module. `jwks` is the public half of `issuer`'s keys.
/// OAuth routes are added only for the providers enabled in `oauth`.
pub fn router<C, A, T>(
    credentials: C,
    accounts: A,
    issuer: T,
    jwks: JwkSet,
    oauth: OAuthClients,
) -> Router
where
    C: CredentialVerifier,
    A: ExternalAccounts,
    T: TokenIssuer,
{
    let jwks = Arc::new(jwks);
    let issuer = Arc::new(issuer);
    Router::new()
        .route("/api/v1/auth/signin", post(sign_in::<C, T>))
        .with_state(AuthState {
            credentials: Arc::new(credentials),
            issuer: issuer.clone(),
        })
        .merge(oauth::router(Arc::new(accounts), issuer, oauth))
        .route(
            "/.well-known/jwks.json",
            get(move || {
                let jwks = jwks.clone();
                async move {
                    // Short cache: a rotated key reaches the proxy within minutes.
                    (
                        [(header::CACHE_CONTROL, "public, max-age=300")],
                        Json(jwks.as_ref().clone()),
                    )
                        .into_response()
                }
            }),
        )
}

#[derive(Deserialize)]
struct SignInRequest {
    email: String,
    password: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TokenResponse {
    access_token: String,
    token_type: &'static str,
    expires_in: u64,
}

pub(crate) fn token_response<T: TokenIssuer>(
    issuer: &T,
    user_id: &str,
) -> Result<Json<TokenResponse>, Problem> {
    let token = issuer.issue(user_id).map_err(Problem::internal)?;
    tracing::info!(user_id = %user_id, "signed in");
    Ok(Json(TokenResponse {
        access_token: token.token,
        token_type: "Bearer",
        expires_in: token.expires_in,
    }))
}

async fn sign_in<C: CredentialVerifier, T: TokenIssuer>(
    State(state): State<AuthState<C, T>>,
    Json(req): Json<SignInRequest>,
) -> Result<Json<TokenResponse>, Problem> {
    let user_id = state
        .credentials
        .verify(&req.email, &req.password)
        .await
        .map_err(|e| match e {
            VerifyError::InvalidCredentials => Problem::unauthorized(),
            VerifyError::Unavailable(cause) => Problem::internal(cause),
        })?;
    token_response(state.issuer.as_ref(), &user_id)
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use jsonwebtoken::DecodingKey;
    use tower::ServiceExt;

    use super::*;
    use crate::token::JwtIssuer;
    use crate::token::tests::{config, verify};

    /// One member, kim@example.com / password123, id "u-kim".
    struct OneMember;

    impl CredentialVerifier for OneMember {
        async fn verify(&self, email: &str, password: &str) -> Result<String, VerifyError> {
            match (email, password) {
                ("kim@example.com", "password123") => Ok("u-kim".into()),
                ("down@example.com", _) => Err(VerifyError::Unavailable("db down".into())),
                _ => Err(VerifyError::InvalidCredentials),
            }
        }
    }

    pub(crate) struct NoAccounts;

    impl ExternalAccounts for NoAccounts {
        async fn sign_in(&self, _: crate::port::ExternalIdentity) -> Result<String, VerifyError> {
            Err(VerifyError::InvalidCredentials)
        }
    }

    fn app() -> Router {
        let issuer = JwtIssuer::new(&config()).unwrap();
        let jwks = issuer.jwks().clone();
        router(OneMember, NoAccounts, issuer, jwks, OAuthClients::default())
    }

    fn sign_in(email: &str, password: &str) -> Request<Body> {
        Request::post("/api/v1/auth/signin")
            .header("content-type", "application/json")
            .body(Body::from(format!(
                r#"{{"email":"{email}","password":"{password}"}}"#
            )))
            .unwrap()
    }

    async fn json(res: axum::response::Response) -> serde_json::Value {
        serde_json::from_slice(&to_bytes(res.into_body(), 1 << 16).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn sign_in_issues_a_token_that_verifies_with_the_served_jwks() {
        let app = app();
        let res = app
            .clone()
            .oneshot(sign_in("kim@example.com", "password123"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let token = json(res).await["accessToken"].as_str().unwrap().to_string();

        let res = app
            .oneshot(
                Request::get("/.well-known/jwks.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let jwks: JwkSet = serde_json::from_value(json(res).await).unwrap();
        let key = DecodingKey::from_jwk(jwks.find("test").unwrap()).unwrap();
        assert_eq!(verify(&token, &key), "u-kim");
    }

    #[tokio::test]
    async fn wrong_password_is_401() {
        let res = app()
            .oneshot(sign_in("kim@example.com", "nope-nope"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn disabled_oauth_providers_have_no_route() {
        for provider in ["google", "apple"] {
            let res = app()
                .oneshot(
                    Request::post(format!("/api/v1/auth/oauth/{provider}"))
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"code":"c"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{provider}");
        }
    }

    #[tokio::test]
    async fn store_failure_is_500_not_401() {
        let res = app()
            .oneshot(sign_in("down@example.com", "password123"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
