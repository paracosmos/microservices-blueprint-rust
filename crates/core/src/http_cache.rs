//! HTTP caching of public reads (RFC 9111, RFC 9110 conditional requests).
//!
//! [`conditional_get`] gives a `200` answer to `GET` a weak `ETag` computed
//! from its body and a `Cache-Control` that depends on the caller:
//!
//! - no [`USER_ID_HEADER`] (anonymous): [`ANONYMOUS`], kept by any cache for
//!   a short while, then served stale while it is revalidated;
//! - a member: [`MEMBER`], stored by the client only and revalidated on
//!   every use, so a member reads their own writes.
//!
//! A request whose `If-None-Match` matches gets `304 Not Modified` without
//! a body. `Vary: Authorization` tells caches in front of the edge that the
//! answer depends on the token. Use it only on routes whose body is the same
//! for every caller.

use axum::body::{Body, HttpBody, to_bytes};
use axum::extract::Request;
use axum::http::header::{CACHE_CONTROL, ETAG, IF_NONE_MATCH, VARY};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

use crate::error::Problem;
use crate::http::USER_ID_HEADER;

/// Anonymous reads: 30 seconds fresh, then up to 30 more served while revalidated.
pub const ANONYMOUS: &str = "public, max-age=30, stale-while-revalidate=30";
/// Member reads: stored by the client only and revalidated every time.
pub const MEMBER: &str = "private, no-cache";
/// Bodies larger than this, or of unknown size, pass without caching headers.
pub const MAX_BODY: u64 = 8 * 1024 * 1024;

/// Middleware: caching headers and `304` for `GET` answers (see the module).
pub async fn conditional_get(req: Request, next: Next) -> Response {
    if req.method() != Method::GET {
        return next.run(req).await;
    }
    let member = req
        .headers()
        .get(USER_ID_HEADER)
        .is_some_and(|v| !v.is_empty());
    let if_none_match: Vec<HeaderValue> = req
        .headers()
        .get_all(IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    let res = next.run(req).await;
    if res.status() != StatusCode::OK {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let Some(len) = body.size_hint().exact().filter(|n| *n <= MAX_BODY) else {
        return Response::from_parts(parts, body);
    };
    let bytes = match to_bytes(body, len as usize).await {
        Ok(bytes) => bytes,
        Err(e) => return Problem::internal(e).into_response(),
    };
    let Some(etag) = etag(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let headers = &mut parts.headers;
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(if member { MEMBER } else { ANONYMOUS }),
    );
    headers.append(VARY, HeaderValue::from_static("Authorization"));
    headers.insert(ETAG, etag.clone());
    if if_none_match.iter().any(|v| matches(v, &etag)) {
        return not_modified(headers);
    }
    Response::from_parts(parts, Body::from(bytes))
}

/// `W/"<first 16 bytes of SHA-256, base64url>"`: weak, since equal content
/// does not promise equal bytes (RFC 9110 8.8.1).
fn etag(body: &[u8]) -> Option<HeaderValue> {
    let digest = Sha256::digest(body);
    let tag = format!("W/\"{}\"", URL_SAFE_NO_PAD.encode(&digest[..16]));
    HeaderValue::try_from(tag).ok()
}

/// Weak comparison of `If-None-Match` against `etag` (RFC 9110 13.1.2).
fn matches(if_none_match: &HeaderValue, etag: &HeaderValue) -> bool {
    let Ok(list) = if_none_match.to_str() else {
        return false;
    };
    let Ok(ours) = etag.to_str() else {
        return false;
    };
    let opaque = |t: &str| t.trim().trim_start_matches("W/").to_string();
    let ours = opaque(ours);
    list.split(',')
        .map(str::trim)
        .any(|tag| tag == "*" || opaque(tag) == ours)
}

/// `304` with the validators and caching headers only (RFC 9110 15.4.5).
fn not_modified(headers: &HeaderMap) -> Response {
    let mut res = StatusCode::NOT_MODIFIED.into_response();
    for name in [ETAG, CACHE_CONTROL, VARY] {
        for value in headers.get_all(&name) {
            res.headers_mut().append(name.clone(), value.clone());
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::http::Request;
    use axum::routing::get;
    use tower::ServiceExt;

    use super::*;

    fn app() -> Router {
        Router::new()
            .route(
                "/posts",
                get(|| async { axum::Json(serde_json::json!({ "title": "cat" })) })
                    .post(|| async { "created" }),
            )
            .route("/missing", get(|| async { Problem::not_found() }))
            .route(
                "/stream",
                get(|| async {
                    let chunks = futures_util::stream::iter([Ok::<_, std::io::Error>("a")]);
                    Body::from_stream(chunks)
                }),
            )
            .route(
                "/large",
                get(|| async { vec![b'x'; MAX_BODY as usize + 1] }),
            )
            .layer(axum::middleware::from_fn(conditional_get))
    }

    async fn send(req: Request<Body>) -> Response {
        app().oneshot(req).await.unwrap()
    }

    fn get_req(uri: &str) -> axum::http::request::Builder {
        Request::get(uri)
    }

    async fn body(res: Response) -> Vec<u8> {
        to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    #[tokio::test]
    async fn anonymous_reads_are_public_with_a_weak_etag() {
        let res = send(get_req("/posts").body(Body::empty()).unwrap()).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[CACHE_CONTROL], ANONYMOUS);
        assert_eq!(res.headers()[VARY], "Authorization");
        assert!(res.headers()[ETAG].to_str().unwrap().starts_with("W/\""));
        assert_eq!(body(res).await, br#"{"title":"cat"}"#);
    }

    #[tokio::test]
    async fn member_reads_are_private_and_revalidated_with_the_same_etag() {
        let anonymous = send(get_req("/posts").body(Body::empty()).unwrap()).await;
        let member = send(
            get_req("/posts")
                .header(USER_ID_HEADER, "m1")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(member.headers()[CACHE_CONTROL], MEMBER);
        assert_eq!(member.headers()[ETAG], anonymous.headers()[ETAG]);

        let revalidated = send(
            get_req("/posts")
                .header(USER_ID_HEADER, "m1")
                .header(IF_NONE_MATCH, anonymous.headers()[ETAG].clone())
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(revalidated.headers()[CACHE_CONTROL], MEMBER);
    }

    #[tokio::test]
    async fn if_none_match_may_span_several_lines() {
        let first = send(get_req("/posts").body(Body::empty()).unwrap()).await;
        let tag = first.headers()[ETAG].clone();
        let res = send(
            get_req("/posts")
                .header(IF_NONE_MATCH, "\"other\"")
                .header(IF_NONE_MATCH, tag)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn a_matching_if_none_match_gets_304_without_a_body() {
        let first = send(get_req("/posts").body(Body::empty()).unwrap()).await;
        let tag = first.headers()[ETAG].to_str().unwrap().to_string();
        let strong = tag.trim_start_matches("W/").to_string();
        for value in [tag.clone(), format!("\"other\", {tag}"), strong, "*".into()] {
            let res = send(
                get_req("/posts")
                    .header(IF_NONE_MATCH, &value)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(res.status(), StatusCode::NOT_MODIFIED, "{value}");
            assert_eq!(res.headers()[ETAG], tag);
            assert_eq!(res.headers()[CACHE_CONTROL], ANONYMOUS);
            assert_eq!(res.headers()[VARY], "Authorization");
            assert!(body(res).await.is_empty());
        }
        let other = send(
            get_req("/posts")
                .header(IF_NONE_MATCH, "W/\"other\"")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(other.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn writes_errors_head_and_unsized_or_large_bodies_pass_untouched() {
        let post = send(Request::post("/posts").body(Body::empty()).unwrap()).await;
        let missing = send(get_req("/missing").body(Body::empty()).unwrap()).await;
        let head = send(Request::head("/posts").body(Body::empty()).unwrap()).await;
        let stream = send(get_req("/stream").body(Body::empty()).unwrap()).await;
        let large = send(get_req("/large").body(Body::empty()).unwrap()).await;
        for res in [post, missing, head] {
            assert!(!res.headers().contains_key(ETAG));
            assert!(!res.headers().contains_key(CACHE_CONTROL));
        }
        for (res, want) in [(stream, 1), (large, MAX_BODY as usize + 1)] {
            assert!(!res.headers().contains_key(ETAG));
            assert!(!res.headers().contains_key(CACHE_CONTROL));
            assert_eq!(body(res).await.len(), want, "the body arrives whole");
        }
    }
}
