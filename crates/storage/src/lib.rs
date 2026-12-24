//! Object storage, picked by `storage.provider`: Supabase Storage over REST,
//! and S3 or an S3-compatible store with SigV4 URLs.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use reqwest::{StatusCode, header};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde::Deserialize;
use url::Url;

/// Supabase signed upload URLs are valid for two hours.
const SUPABASE_UPLOAD_TTL_SECS: u64 = 7200;
/// S3 upload URLs are signed for five minutes.
const S3_UPLOAD_TTL: Duration = Duration::from_secs(300);
/// Server-side requests to S3 are signed for one minute.
const S3_CALL_TTL: Duration = Duration::from_secs(60);
/// Storage calls sit on request paths (callback check, delete), so they give up well before the gateway.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// A removed object leaves the caches in front of the store within the hour.
const PUT_CACHE_CONTROL: &str = "max-age=3600";
/// A put runs inside a client's request, so it ends before clients give up at 10 seconds.
const PUT_TIMEOUT: Duration = Duration::from_secs(7);
const DEFAULT_REGION: &str = "ap-northeast-2";

/// A call to the store failed; the cause is for the log only.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct StorageError(pub String);

/// How a client uploads the bytes itself: `method` to `upload_url` with
/// `headers`, within `expires_in` seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadInstructions {
    pub method: &'static str,
    pub upload_url: String,
    pub headers: BTreeMap<String, String>,
    pub expires_in: u64,
}

/// The stored object's total size, its stored Content-Type and its first bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredHead {
    pub size: u64,
    pub content_type: Option<String>,
    pub prefix: Vec<u8>,
}

/// The store the settings name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Supabase,
    S3,
}

/// `storage` settings (APP__STORAGE__*). Off by default.
#[derive(Debug, Clone, Deserialize)]
pub struct StorageConfig {
    #[serde(default)]
    pub enabled: bool,
    /// `supabase` or `s3`, case ignored.
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default)]
    pub bucket: String,
    /// Base of the public object URLs (a CDN); empty means the store's own.
    #[serde(default)]
    pub public_base_url: String,
    #[serde(default)]
    pub supabase: SupabaseConfig,
    #[serde(default)]
    pub s3: S3Config,
}

fn default_provider() -> String {
    "supabase".into()
}

#[derive(Clone, Default, Deserialize)]
pub struct SupabaseConfig {
    #[serde(default)]
    pub url: String,
    /// The service_role key. Storage answers a secret key (sb_secret_...)
    /// with 400 on the signing call (measured 2026-12-11), so it is refused.
    #[serde(default)]
    pub secret_key: String,
}

impl SupabaseConfig {
    fn missing(&self, out: &mut Vec<String>) {
        if !is_secure(&self.url) {
            out.push("APP__STORAGE__SUPABASE__URL".into());
        }
        if self.secret_key.trim().is_empty() {
            out.push("APP__STORAGE__SUPABASE__SECRET_KEY".into());
        } else if self.secret_key.starts_with("sb_publishable_")
            || self.secret_key.starts_with("sb_secret_")
        {
            out.push(
                "the service_role key in APP__STORAGE__SUPABASE__SECRET_KEY (Storage refuses sb_ keys from a server; or use PROVIDER=s3 with Supabase S3 access keys)".into(),
            );
        }
    }
}

impl fmt::Debug for SupabaseConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SupabaseConfig")
            .field("url", &self.url)
            .field("secret_key", &mask(&self.secret_key))
            .finish()
    }
}

/// An empty endpoint means AWS. Empty keys mean the standard AWS_* variables.
#[derive(Clone, Deserialize)]
pub struct S3Config {
    #[serde(default = "default_region")]
    pub region: String,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub access_key_id: String,
    #[serde(default)]
    pub secret_access_key: String,
}

impl Default for S3Config {
    fn default() -> Self {
        Self {
            region: default_region(),
            endpoint: String::new(),
            access_key_id: String::new(),
            secret_access_key: String::new(),
        }
    }
}

fn default_region() -> String {
    DEFAULT_REGION.into()
}

impl S3Config {
    fn missing(&self, out: &mut Vec<String>) {
        if self.region.trim().is_empty() {
            out.push("APP__STORAGE__S3__REGION".into());
        }
        if self.access_key_id.trim().is_empty() != self.secret_access_key.trim().is_empty() {
            out.push(
                "APP__STORAGE__S3__ACCESS_KEY_ID and APP__STORAGE__S3__SECRET_ACCESS_KEY together"
                    .into(),
            );
        }
        if !self.endpoint.is_empty() && !is_secure(&self.endpoint) {
            out.push("an https APP__STORAGE__S3__ENDPOINT".into());
        }
    }
}

impl fmt::Debug for S3Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Config")
            .field("region", &self.region)
            .field("endpoint", &self.endpoint)
            .field("access_key_id", &mask(&self.access_key_id))
            .field("secret_access_key", &mask(&self.secret_access_key))
            .finish()
    }
}

fn mask(secret: &str) -> &'static str {
    if secret.is_empty() { "" } else { "****" }
}

#[derive(Debug, thiserror::Error)]
#[error("file storage is on (APP__STORAGE__ENABLED) but needs {0}")]
pub struct StorageConfigError(String);

impl StorageConfig {
    pub fn provider(&self) -> Result<Provider, StorageConfigError> {
        match self.provider.to_ascii_lowercase().as_str() {
            "supabase" => Ok(Provider::Supabase),
            "s3" => Ok(Provider::S3),
            _ => Err(StorageConfigError(
                "APP__STORAGE__PROVIDER to be supabase or s3".into(),
            )),
        }
    }

    /// Environment variables the chosen provider needs but are empty or unusable.
    pub fn missing(&self) -> Result<Vec<String>, StorageConfigError> {
        let mut out = Vec::new();
        if self.bucket.trim().is_empty() {
            out.push("APP__STORAGE__BUCKET".to_string());
        }
        match self.provider()? {
            Provider::Supabase => self.supabase.missing(&mut out),
            Provider::S3 => self.s3.missing(&mut out),
        }
        if !self.public_base_url.is_empty() && !is_secure(&self.public_base_url) {
            out.push("an https APP__STORAGE__PUBLIC_BASE_URL".into());
        }
        Ok(out)
    }

    /// Base of the public object URLs: the configured one, else the provider's own public address.
    pub fn public_base(&self) -> Result<String, StorageConfigError> {
        if !self.public_base_url.is_empty() {
            return Ok(self.public_base_url.trim_end_matches('/').to_string());
        }
        let bucket = encode_segment(&self.bucket);
        Ok(match self.provider()? {
            Provider::Supabase => format!(
                "{}/storage/v1/object/public/{bucket}",
                self.supabase.url.trim_end_matches('/')
            ),
            Provider::S3 if self.s3.endpoint.is_empty() => {
                format!("https://{bucket}.s3.{}.amazonaws.com", self.s3.region)
            }
            Provider::S3 => format!("{}/{bucket}", self.s3.endpoint.trim_end_matches('/')),
        })
    }

    /// The adapter the settings name; fails, before anything else starts, with the reason.
    pub fn build(&self) -> Result<Storage, StorageConfigError> {
        let missing = self.missing()?;
        if !missing.is_empty() {
            return Err(StorageConfigError(missing.join(", ")));
        }
        let public_base = Url::parse(&self.public_base()?)
            .map_err(|e| StorageConfigError(format!("a valid public base URL ({e})")))?;
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(CALL_TIMEOUT)
            .build()
            .map_err(|e| StorageConfigError(format!("an HTTP client ({e})")))?;
        Ok(match self.provider()? {
            Provider::Supabase => Storage::Supabase(SupabaseStorage {
                http,
                base: self.supabase.url.trim_end_matches('/').to_string(),
                bucket: self.bucket.clone(),
                key: self.supabase.secret_key.clone(),
                public_base,
            }),
            Provider::S3 => {
                let endpoint = if self.s3.endpoint.is_empty() {
                    format!("https://s3.{}.amazonaws.com", self.s3.region)
                } else {
                    self.s3.endpoint.clone()
                };
                let endpoint = Url::parse(&endpoint).map_err(|e| {
                    StorageConfigError(format!("a valid APP__STORAGE__S3__ENDPOINT ({e})"))
                })?;
                // A custom endpoint (MinIO, Supabase S3) takes path-style URLs.
                let style = if self.s3.endpoint.is_empty() {
                    UrlStyle::VirtualHost
                } else {
                    UrlStyle::Path
                };
                let bucket =
                    Bucket::new(endpoint, style, self.bucket.clone(), self.s3.region.clone())
                        .map_err(|e| StorageConfigError(format!("a valid bucket ({e})")))?;
                let credentials = if self.s3.access_key_id.trim().is_empty() {
                    // Temporary credentials expire and are never refreshed here.
                    if std::env::var_os("AWS_SESSION_TOKEN").is_some_and(|t| !t.is_empty()) {
                        return Err(StorageConfigError(
                            "long-lived keys: AWS_SESSION_TOKEN credentials are not refreshed"
                                .into(),
                        ));
                    }
                    Credentials::from_env().ok_or_else(|| {
                        StorageConfigError("APP__STORAGE__S3__ACCESS_KEY_ID and APP__STORAGE__S3__SECRET_ACCESS_KEY, or AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY".into())
                    })?
                } else {
                    Credentials::new(&self.s3.access_key_id, &self.s3.secret_access_key)
                };
                Storage::S3(S3Storage {
                    http,
                    bucket,
                    credentials,
                    public_base,
                })
            }
        })
    }
}

// The key travels in a header, so only https, or http to this machine.
fn is_secure(raw: &str) -> bool {
    match Url::parse(raw) {
        Ok(u) => {
            u.scheme() == "https"
                || (u.scheme() == "http"
                    && matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
        }
        Err(_) => false,
    }
}

// One path segment, percent-encoded except the RFC 3986 unreserved characters.
fn encode_segment(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn object_url(base: &Url, key: &str) -> String {
    let mut u = base.clone();
    if let Ok(mut segments) = u.path_segments_mut() {
        segments.pop_if_empty().extend(key.split('/'));
    }
    u.to_string()
}

fn infra(e: impl fmt::Display) -> StorageError {
    StorageError(e.to_string())
}

// The URL is left out: a presigned one carries the access key id and a signature.
fn net(e: reqwest::Error) -> StorageError {
    infra(e.without_url())
}

/// The total from `Content-Range`, else `Content-Length`; the type; then the
/// first `len` bytes, cut even if the store ignored the range.
async fn read_head(mut res: reqwest::Response, len: usize) -> Result<StoredHead, StorageError> {
    let headers = res.headers();
    let size = headers
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit('/').next())
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| res.content_length())
        .unwrap_or(u64::MAX);
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut prefix = Vec::with_capacity(len);
    while prefix.len() < len {
        match res.chunk().await.map_err(net)? {
            Some(chunk) => prefix.extend_from_slice(&chunk[..chunk.len().min(len - prefix.len())]),
            None => break,
        }
    }
    Ok(StoredHead {
        size,
        content_type,
        prefix,
    })
}

fn content_headers(content_type: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("Content-Type".to_string(), content_type.to_string())])
}

fn first_bytes(len: usize) -> String {
    format!("bytes=0-{}", len.saturating_sub(1))
}

/// The adapter chosen at startup.
#[derive(Clone)]
pub enum Storage {
    Supabase(SupabaseStorage),
    S3(S3Storage),
}

impl Storage {
    /// The adapter's name: SUPABASE or S3.
    pub fn provider(&self) -> &'static str {
        match self {
            Self::Supabase(_) => "SUPABASE",
            Self::S3(_) => "S3",
        }
    }

    /// Lets a client upload one new object itself.
    pub async fn sign_upload(
        &self,
        key: &str,
        content_type: &str,
        size: u64,
    ) -> Result<UploadInstructions, StorageError> {
        match self {
            Self::Supabase(s) => s.sign_upload(key, content_type).await,
            Self::S3(s) => Ok(s.sign_upload(key, content_type, size)),
        }
    }

    /// `None` when the object does not exist.
    pub async fn read_head(
        &self,
        key: &str,
        len: usize,
    ) -> Result<Option<StoredHead>, StorageError> {
        match self {
            Self::Supabase(s) => s.read_head(key, len).await,
            Self::S3(s) => s.read_head(key, len).await,
        }
    }

    /// Stores the bytes under the key, over an object already there.
    pub async fn put(
        &self,
        key: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> Result<(), StorageError> {
        match self {
            Self::Supabase(s) => s.put(key, content_type, bytes).await,
            Self::S3(s) => s.put(key, content_type, bytes).await,
        }
    }

    /// Removing a missing object is not an error.
    pub async fn delete(&self, key: &str) -> Result<(), StorageError> {
        match self {
            Self::Supabase(s) => s.delete(key).await,
            Self::S3(s) => s.delete(key).await,
        }
    }

    pub fn public_url(&self, key: &str) -> String {
        match self {
            Self::Supabase(s) => object_url(&s.public_base, key),
            Self::S3(s) => object_url(&s.public_base, key),
        }
    }
}

/// Supabase Storage REST API for one bucket.
#[derive(Clone)]
pub struct SupabaseStorage {
    http: reqwest::Client,
    base: String,
    bucket: String,
    key: String,
    public_base: Url,
}

#[derive(Deserialize)]
struct SignedUpload {
    /// Relative to /storage/v1, with the upload token in the query.
    url: String,
}

impl SupabaseStorage {
    fn object_path(&self, key: &str) -> String {
        format!(
            "{}/storage/v1/object/{}/{}",
            self.base,
            encode_segment(&self.bucket),
            key.split('/')
                .map(encode_segment)
                .collect::<Vec<_>>()
                .join("/")
        )
    }

    // Storage wants the service_role JWT both as apikey and as a bearer token.
    fn authorized(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header("apikey", &self.key).bearer_auth(&self.key)
    }

    async fn sign_upload(
        &self,
        key: &str,
        content_type: &str,
    ) -> Result<UploadInstructions, StorageError> {
        let url = format!(
            "{}/storage/v1/object/upload/sign/{}/{}",
            self.base,
            encode_segment(&self.bucket),
            key.split('/')
                .map(encode_segment)
                .collect::<Vec<_>>()
                .join("/")
        );
        let signed: SignedUpload = self
            .authorized(
                self.http
                    .post(url)
                    .json(&serde_json::json!({ "upsert": false })),
            )
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(net)?
            .json()
            .await
            .map_err(net)?;
        Ok(UploadInstructions {
            method: "PUT",
            upload_url: format!("{}/storage/v1{}", self.base, signed.url),
            headers: content_headers(content_type),
            expires_in: SUPABASE_UPLOAD_TTL_SECS,
        })
    }

    async fn read_head(&self, key: &str, len: usize) -> Result<Option<StoredHead>, StorageError> {
        let res = self
            .authorized(self.http.get(self.object_path(key)))
            .header(header::RANGE, first_bytes(len))
            .send()
            .await
            .map_err(net)?;
        // Supabase answers a missing object with 400 or 404, depending on the version.
        match res.status() {
            StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST => Ok(None),
            s if s.is_success() => read_head(res, len).await.map(Some),
            s => Err(StorageError(format!("Supabase GET answered {s}"))),
        }
    }

    async fn put(&self, key: &str, content_type: &str, bytes: Vec<u8>) -> Result<(), StorageError> {
        self.authorized(self.http.post(self.object_path(key)))
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CACHE_CONTROL, PUT_CACHE_CONTROL)
            .header("x-upsert", "true")
            .timeout(PUT_TIMEOUT)
            .body(bytes)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(net)?;
        Ok(())
    }

    // The bulk remove endpoint answers 200 for a missing object too, so a retried delete succeeds.
    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        let url = format!(
            "{}/storage/v1/object/{}",
            self.base,
            encode_segment(&self.bucket)
        );
        self.authorized(self.http.delete(url))
            .json(&serde_json::json!({ "prefixes": [key] }))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(net)?;
        Ok(())
    }
}

/// S3 or an S3-compatible store for one bucket, through presigned URLs.
#[derive(Clone)]
pub struct S3Storage {
    http: reqwest::Client,
    bucket: Bucket,
    credentials: Credentials,
    public_base: Url,
}

impl S3Storage {
    /// A PUT signed for this key, type, length and headers, which the client
    /// must send as given; it cannot replace an existing object.
    fn sign_upload(&self, key: &str, content_type: &str, size: u64) -> UploadInstructions {
        let length = size.to_string();
        let mut headers = content_headers(content_type);
        headers.insert("Content-Disposition".into(), "inline".into());
        headers.insert("If-None-Match".into(), "*".into());
        let mut action = self.bucket.put_object(Some(&self.credentials), key);
        for (name, value) in &headers {
            action
                .headers_mut()
                .insert(name.to_ascii_lowercase(), value.as_str());
        }
        action
            .headers_mut()
            .insert("content-length", length.as_str());
        UploadInstructions {
            method: "PUT",
            upload_url: action.sign(S3_UPLOAD_TTL).to_string(),
            headers,
            expires_in: S3_UPLOAD_TTL.as_secs(),
        }
    }

    async fn read_head(&self, key: &str, len: usize) -> Result<Option<StoredHead>, StorageError> {
        let url = self
            .bucket
            .get_object(Some(&self.credentials), key)
            .sign(S3_CALL_TTL);
        let res = self
            .http
            .get(url)
            .header(header::RANGE, first_bytes(len))
            .send()
            .await
            .map_err(net)?;
        match res.status() {
            StatusCode::NOT_FOUND => Ok(None),
            s if s.is_success() => read_head(res, len).await.map(Some),
            s => Err(StorageError(format!("S3 GET answered {s}"))),
        }
    }

    async fn put(&self, key: &str, content_type: &str, bytes: Vec<u8>) -> Result<(), StorageError> {
        let headers = [
            ("cache-control", PUT_CACHE_CONTROL),
            ("content-disposition", "inline"),
            ("content-type", content_type),
        ];
        let mut action = self.bucket.put_object(Some(&self.credentials), key);
        for (name, value) in headers {
            action.headers_mut().insert(name, value);
        }
        let mut request = self.http.put(action.sign(S3_CALL_TTL));
        for (name, value) in headers {
            request = request.header(name, value);
        }
        request
            .timeout(PUT_TIMEOUT)
            .body(bytes)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(net)?;
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        let url = self
            .bucket
            .delete_object(Some(&self.credentials), key)
            .sign(S3_CALL_TTL);
        let res = self.http.delete(url).send().await.map_err(net)?;
        // S3 answers 204 for a missing key too.
        if res.status().is_success() || res.status() == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(StorageError(format!("S3 DELETE answered {}", res.status())))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Bytes;
    use axum::http::{HeaderMap, Method, Uri};
    use axum::routing::any;

    use super::*;

    fn supabase(url: &str, key: &str) -> StorageConfig {
        StorageConfig {
            enabled: true,
            provider: "Supabase".into(),
            bucket: "files".into(),
            public_base_url: String::new(),
            supabase: SupabaseConfig {
                url: url.into(),
                secret_key: key.into(),
            },
            s3: S3Config::default(),
        }
    }

    fn s3(endpoint: &str) -> StorageConfig {
        StorageConfig {
            provider: "s3".into(),
            s3: S3Config {
                endpoint: endpoint.into(),
                access_key_id: "id".into(),
                secret_access_key: "secret".into(),
                ..S3Config::default()
            },
            ..supabase("", "")
        }
    }

    #[test]
    fn each_provider_names_what_it_misses() {
        let empty = StorageConfig {
            bucket: String::new(),
            ..supabase("", "")
        };
        assert_eq!(
            empty.missing().unwrap(),
            [
                "APP__STORAGE__BUCKET",
                "APP__STORAGE__SUPABASE__URL",
                "APP__STORAGE__SUPABASE__SECRET_KEY"
            ]
        );
        assert_eq!(
            supabase("http://ref.supabase.co", "k").missing().unwrap(),
            ["APP__STORAGE__SUPABASE__URL"]
        );
        assert!(
            supabase("http://localhost:54321", "k")
                .missing()
                .unwrap()
                .is_empty()
        );
        for key in ["sb_publishable_x", "sb_secret_x"] {
            assert_eq!(
                supabase("https://ref.supabase.co", key)
                    .missing()
                    .unwrap()
                    .len(),
                1,
                "{key}"
            );
        }
        let half = StorageConfig {
            s3: S3Config {
                secret_access_key: String::new(),
                ..s3("").s3
            },
            ..s3("")
        };
        assert_eq!(half.missing().unwrap().len(), 1);
        let unknown = StorageConfig {
            provider: "gcs".into(),
            ..s3("")
        };
        assert!(unknown.missing().is_err());
        let err = empty.build().err().unwrap().to_string();
        assert!(err.contains("APP__STORAGE__BUCKET"), "{err}");
    }

    #[test]
    fn public_urls_follow_the_provider_unless_a_base_is_set() {
        assert_eq!(
            supabase("https://ref.supabase.co/", "k")
                .public_base()
                .unwrap(),
            "https://ref.supabase.co/storage/v1/object/public/files"
        );
        assert_eq!(
            s3("").public_base().unwrap(),
            "https://files.s3.ap-northeast-2.amazonaws.com"
        );
        assert_eq!(
            s3("http://localhost:9000/").public_base().unwrap(),
            "http://localhost:9000/files"
        );
        let cdn = StorageConfig {
            public_base_url: "https://cdn.example/".into(),
            ..s3("")
        };
        assert_eq!(cdn.public_base().unwrap(), "https://cdn.example");
        let store = cdn.build().unwrap();
        assert_eq!(
            store.public_url("files/a b.png"),
            "https://cdn.example/files/a%20b.png"
        );
    }

    #[test]
    fn secrets_stay_out_of_debug() {
        let text = format!("{:?}", s3(""));
        assert!(!text.contains("\"secret\""), "{text}");
        assert!(format!("{:?}", supabase("", "sb_secret_x")).contains("****"));
    }

    #[tokio::test]
    async fn s3_signs_a_path_style_put_bound_to_type_and_length() {
        let store = s3("http://localhost:4566").build().unwrap();

        let up = store
            .sign_upload("files/a.png", "image/png", 4)
            .await
            .unwrap();

        assert_eq!(store.provider(), "S3");
        assert_eq!(up.method, "PUT");
        assert_eq!(up.expires_in, 300);
        assert!(
            up.upload_url
                .starts_with("http://localhost:4566/files/files/a.png?"),
            "{}",
            up.upload_url
        );
        assert!(
            up.upload_url.contains(
                "content-disposition%3Bcontent-length%3Bcontent-type%3Bhost%3Bif-none-match"
            ),
            "{}",
            up.upload_url
        );
        assert_eq!(up.headers["Content-Type"], "image/png");
        assert_eq!(up.headers["If-None-Match"], "*");
        assert_eq!(up.headers["Content-Disposition"], "inline");
    }

    #[test]
    fn only_https_or_this_machine_carries_keys() {
        assert!(is_secure("http://[::1]:9000"));
        assert!(is_secure("http://127.0.0.1"));
        assert!(!is_secure("http://minio.internal:9000"));
        assert!(!is_secure("not a url"));
        assert_eq!(
            s3("http://minio.internal:9000").missing().unwrap(),
            ["an https APP__STORAGE__S3__ENDPOINT"]
        );
        let plain_cdn = StorageConfig {
            public_base_url: "http://cdn.example".into(),
            ..s3("")
        };
        assert_eq!(plain_cdn.missing().unwrap().len(), 1);
        let blank = supabase("https://ref.supabase.co", "  ");
        assert_eq!(
            blank.missing().unwrap(),
            ["APP__STORAGE__SUPABASE__SECRET_KEY"]
        );
    }

    type Seen = Arc<Mutex<Vec<(Method, String, HeaderMap, Bytes)>>>;

    /// A fake store on a local port that records requests and answers by path.
    async fn fake_store() -> (String, Seen) {
        let seen: Seen = Arc::default();
        let log = seen.clone();
        let app = Router::new().fallback(any(
            move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                let log = log.clone();
                async move {
                    let path = uri.path().to_string();
                    log.lock()
                        .unwrap()
                        .push((method.clone(), uri.to_string(), headers, body));
                    let mut res = axum::http::Response::builder();
                    if path.contains("/upload/sign/") {
                        res = res.header("content-type", "application/json");
                        return res
                            .body(axum::body::Body::from(
                                r#"{"url":"/object/upload/sign/files/files/a.png?token=t1"}"#,
                            ))
                            .unwrap();
                    }
                    if path.contains("missing") {
                        return res.status(404).body(axum::body::Body::empty()).unwrap();
                    }
                    if path.contains("gone") {
                        return res.status(400).body(axum::body::Body::empty()).unwrap();
                    }
                    if path.contains("broken") {
                        return res.status(503).body(axum::body::Body::empty()).unwrap();
                    }
                    if method == Method::GET {
                        return res
                            .status(206)
                            .header("content-range", "bytes 0-11/99")
                            .header("content-type", "image/png")
                            .body(axum::body::Body::from("0123456789abcdef"))
                            .unwrap();
                    }
                    res.status(200).body(axum::body::Body::from("[]")).unwrap()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn supabase_signs_reads_and_removes_over_rest() {
        let (base, seen) = fake_store().await;
        let store = supabase(&base.replace("127.0.0.1", "localhost"), "eyJ.service_role")
            .build()
            .unwrap();
        let base = base.replace("127.0.0.1", "localhost");

        let up = store
            .sign_upload("files/a.png", "image/png", 4)
            .await
            .unwrap();
        assert_eq!(
            up.upload_url,
            format!("{base}/storage/v1/object/upload/sign/files/files/a.png?token=t1")
        );
        assert_eq!(up.expires_in, 7200);

        let head = store.read_head("files/a.png", 12).await.unwrap().unwrap();
        assert_eq!(
            (head.size, head.content_type.as_deref()),
            (99, Some("image/png"))
        );
        assert_eq!(head.prefix, b"0123456789ab");
        assert!(
            store
                .read_head("files/missing.png", 12)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .read_head("files/gone.png", 12)
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.read_head("files/broken.png", 12).await.is_err());

        store.delete("files/a.png").await.unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].3.as_ref(), br#"{"upsert":false}"#);
        assert_eq!(
            seen[0].1,
            "/storage/v1/object/upload/sign/files/files/a.png"
        );
        assert_eq!(seen[1].2["range"], "bytes=0-11");
        let (method, uri, headers, body) = &seen[5];
        assert_eq!(
            (method, uri.as_str()),
            (&Method::DELETE, "/storage/v1/object/files")
        );
        assert_eq!(body.as_ref(), br#"{"prefixes":["files/a.png"]}"#);
        // The service_role key goes in apikey and as a bearer token.
        assert_eq!(headers["apikey"], "eyJ.service_role");
        assert_eq!(headers["authorization"], "Bearer eyJ.service_role");
    }

    #[tokio::test]
    async fn s3_reads_and_removes_through_presigned_urls() {
        let (base, seen) = fake_store().await;
        let store = s3(&base).build().unwrap();

        let head = store.read_head("files/a.png", 12).await.unwrap().unwrap();
        assert_eq!(head.size, 99);
        assert!(
            store
                .read_head("files/missing.png", 12)
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.read_head("files/broken.png", 12).await.is_err());
        store.delete("files/a.png").await.unwrap();
        store.delete("files/missing.png").await.unwrap();
        assert!(store.delete("files/broken.png").await.is_err());

        let seen = seen.lock().unwrap();
        assert!(
            seen[0].1.starts_with("/files/files/a.png?X-Amz-Algorithm="),
            "{}",
            seen[0].1
        );
        assert_eq!(seen[3].0, Method::DELETE);
    }

    #[tokio::test]
    async fn a_put_replaces_the_object_with_its_type() {
        let (base, seen) = fake_store().await;
        let local = base.replace("127.0.0.1", "localhost");
        for store in [
            supabase(&local, "eyJ.service_role").build().unwrap(),
            s3(&base).build().unwrap(),
        ] {
            store
                .put("avatars/a", "image/webp", b"webp".to_vec())
                .await
                .unwrap();
            assert!(
                store
                    .put("avatars/broken", "image/webp", Vec::new())
                    .await
                    .is_err()
            );
        }

        let seen = seen.lock().unwrap();
        let (method, uri, headers, body) = &seen[0];
        assert_eq!(
            (method, uri.as_str()),
            (&Method::POST, "/storage/v1/object/files/avatars/a")
        );
        assert_eq!(headers["x-upsert"], "true");
        assert_eq!(headers["authorization"], "Bearer eyJ.service_role");
        assert_eq!(headers["content-type"], "image/webp");
        assert_eq!(body.as_ref(), b"webp");
        let (method, uri, headers, body) = &seen[2];
        assert_eq!(method, Method::PUT);
        assert!(uri.starts_with("/files/avatars/a?X-Amz-"), "{uri}");
        assert!(uri.contains("cache-control%3Bcontent-disposition%3Bcontent-type%3Bhost"));
        assert_eq!(headers["content-type"], "image/webp");
        assert_eq!(body.as_ref(), b"webp");
    }
}
