//! Header sanitizing and JWT verification.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use blueprint_core::error::Problem;
use blueprint_core::http::USER_ID_HEADER;
use blueprint_core::secret::Secret;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde::Deserialize;

pub const REQUEST_ID_HEADER: &str = "x-request-id";

#[derive(Debug, Clone, Deserialize)]
pub struct JwtVerifyConfig {
    pub issuer: String,
    pub audience: String,
    /// SPKI PEM of auth's signing key. Not secret, but kept out of the image
    /// so keys can rotate: APP__GATEWAY__JWT__PUBLIC_KEY_PEM.
    pub public_key_pem: Secret<String>,
}

#[derive(Clone)]
pub struct Verifier {
    key: DecodingKey,
    validation: Validation,
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
}

impl Verifier {
    pub fn new(cfg: &JwtVerifyConfig) -> anyhow::Result<Self> {
        let pem = cfg.public_key_pem.expose().replace("\\n", "\n");
        // The algorithm is fixed here; the token's own `alg` is not trusted.
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&cfg.issuer]);
        validation.set_audience(&[&cfg.audience]);
        validation.leeway = 30;
        Ok(Self {
            key: DecodingKey::from_rsa_pem(pem.as_bytes())?,
            validation,
        })
    }

    fn subject(&self, token: &str) -> Option<String> {
        decode::<Claims>(token, &self.key, &self.validation)
            .ok()
            .map(|d| d.claims.sub)
    }
}

/// Strips identity headers from the client, assigns a request id, and
/// injects `x-user-id` for a valid token.
pub async fn authenticate(
    State(verifier): State<Verifier>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let headers = req.headers_mut();
    headers.remove(USER_ID_HEADER);
    headers.remove(REQUEST_ID_HEADER);
    if let Ok(id) = HeaderValue::from_str(&uuid::Uuid::now_v7().to_string()) {
        headers.insert(REQUEST_ID_HEADER, id);
    }

    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned);
    if let Some(token) = bearer {
        match verifier
            .subject(&token)
            .and_then(|sub| HeaderValue::from_str(&sub).ok())
        {
            Some(user_id) => {
                headers.insert(USER_ID_HEADER, user_id);
            }
            None => return Problem::unauthorized().into_response(),
        }
    }
    next.run(req).await
}

/// Internal endpoints are never reachable from outside.
pub async fn hide_internal(req: Request<Body>, next: Next) -> Response {
    if req
        .uri()
        .path()
        .split('/')
        .any(|seg| seg.eq_ignore_ascii_case("internal"))
    {
        return Problem::not_found().into_response();
    }
    next.run(req).await
}
