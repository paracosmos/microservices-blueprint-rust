//! Sign-in and the public key set.
//!
//! | Method | Path | Auth |
//! | --- | --- | --- |
//! | POST | /api/v1/auth/signin | public |
//! | GET | /.well-known/jwks.json | public (read by the edge proxy) |

use std::sync::Arc;

use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use blueprint_core::error::Problem;
use jsonwebtoken::jwk::JwkSet;
use serde::{Deserialize, Serialize};
use user_application::{PasswordHasher, TokenIssuer, UserRepository, UserService};

use crate::http::problem;

pub struct AuthState<R, H, T> {
    pub users: Arc<UserService<R, H>>,
    pub issuer: Arc<T>,
}

impl<R, H, T> Clone for AuthState<R, H, T> {
    fn clone(&self) -> Self {
        Self {
            users: self.users.clone(),
            issuer: self.issuer.clone(),
        }
    }
}

pub fn router<R, H, T>(state: AuthState<R, H, T>, jwks: JwkSet) -> Router
where
    R: UserRepository,
    H: PasswordHasher,
    T: TokenIssuer,
{
    let jwks = Arc::new(jwks);
    Router::new()
        .route("/api/v1/auth/signin", post(sign_in::<R, H, T>))
        .with_state(state)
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

async fn sign_in<R: UserRepository, H: PasswordHasher, T: TokenIssuer>(
    State(state): State<AuthState<R, H, T>>,
    Json(req): Json<SignInRequest>,
) -> Result<Json<TokenResponse>, Problem> {
    let user = state
        .users
        .sign_in_local(&req.email, &req.password)
        .await
        .map_err(problem)?;
    let token = state.issuer.issue(&user.id).map_err(Problem::internal)?;
    tracing::info!(user_id = %user.id, "signed in");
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
    use jsonwebtoken::DecodingKey;
    use tower::ServiceExt;

    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{SeaOrmUserRepository, testing};
    use crate::token::JwtIssuer;
    use crate::token::tests::{config, verify};

    async fn app() -> Router {
        let users = Arc::new(UserService::new(
            SeaOrmUserRepository::new(testing::sqlite().await),
            Argon2Hasher,
        ));
        users
            .sign_up("kim@example.com", "password123", "kim")
            .await
            .unwrap();
        let issuer = JwtIssuer::new(&config()).unwrap();
        let jwks = issuer.jwks().clone();
        router(
            AuthState {
                users,
                issuer: Arc::new(issuer),
            },
            jwks,
        )
    }

    fn sign_in(password: &str) -> Request<Body> {
        Request::post("/api/v1/auth/signin")
            .header("content-type", "application/json")
            .body(Body::from(format!(
                r#"{{"email":"kim@example.com","password":"{password}"}}"#
            )))
            .unwrap()
    }

    async fn json(res: axum::response::Response) -> serde_json::Value {
        serde_json::from_slice(&to_bytes(res.into_body(), 1 << 16).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn sign_in_issues_a_token_that_verifies_with_the_served_jwks() {
        let app = app().await;
        let res = app.clone().oneshot(sign_in("password123")).await.unwrap();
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
        let sub = verify(&token, &key);
        assert!(!sub.is_empty());
    }

    #[tokio::test]
    async fn wrong_password_is_401() {
        let res = app().await.oneshot(sign_in("nope-nope")).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }
}
