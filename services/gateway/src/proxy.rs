//! Reverse proxy to the services, streaming bodies both ways.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use blueprint_core::error::Problem;
use url::Url;

#[derive(Clone)]
pub struct Upstream {
    client: reqwest::Client,
    base: Url,
}

impl Upstream {
    pub fn new(client: &reqwest::Client, base: &Url) -> Self {
        Self {
            client: client.clone(),
            base: base.clone(),
        }
    }
}

/// Connection-level headers that must not be forwarded (RFC 9110 7.6.1).
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn copy_headers(from: &HeaderMap, to: &mut HeaderMap) {
    for (name, value) in from {
        if HOP_BY_HOP.contains(&name.as_str())
            || name == header::HOST
            || name == header::CONTENT_LENGTH
        {
            continue;
        }
        to.append(name.clone(), value.clone());
    }
}

pub async fn forward(State(up): State<Upstream>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let mut url = up.base.clone();
    url.set_path(parts.uri.path());
    url.set_query(parts.uri.query());

    let mut headers = HeaderMap::new();
    copy_headers(&parts.headers, &mut headers);
    if let Some(host) = parts.headers.get(header::HOST) {
        headers.insert(HeaderName::from_static("x-forwarded-host"), host.clone());
    }
    // fly.io puts the client address in Fly-Client-IP.
    if let Some(ip) = parts.headers.get("fly-client-ip") {
        headers.insert(HeaderName::from_static("x-forwarded-for"), ip.clone());
    }
    headers.insert(
        HeaderName::from_static("x-forwarded-proto"),
        HeaderValue::from_static("https"),
    );
    blueprint_core::telemetry::propagation::inject(&mut headers);

    let upstream = up
        .client
        .request(parts.method, url)
        .headers(headers)
        .body(reqwest::Body::wrap_stream(body.into_data_stream()))
        .send()
        .await;

    match upstream {
        Ok(res) => {
            let mut out = Response::builder().status(res.status());
            if let Some(h) = out.headers_mut() {
                copy_headers(res.headers(), h);
            }
            out.body(Body::from_stream(res.bytes_stream()))
                .unwrap_or_else(|e| Problem::internal(e).into_response())
        }
        Err(e) if e.is_timeout() => {
            tracing::warn!(error = %e, "upstream timeout");
            Problem::new(axum::http::StatusCode::GATEWAY_TIMEOUT, None).into_response()
        }
        Err(e) => {
            tracing::warn!(error = %e, "upstream unavailable");
            Problem::new(axum::http::StatusCode::BAD_GATEWAY, None).into_response()
        }
    }
}
