//! Feature flags through the OpenFeature API.
//!
//! Code asks [`Flags`] for a flag by key with a default; the provider behind
//! it decides the value per request. `flags.provider` picks the provider:
//!
//! - `none`: every flag has its code default.
//! - `file`: a flag file in the flagd schema (<https://flagd.dev/schema/v0/flags.json>),
//!   evaluated in process with flagd's engine (targeting rules included) and
//!   read again when it changes, so a change needs no restart.
//!
//! Flags switch behavior (on/off, variants) per request; ordinary settings
//! stay in the config files and `APP__*` variables.
//!
//! COMPROMISE (build cost): flagd's own Rust provider needs `protoc` at build
//! time even for its file mode, so the file is read by [`FileProvider`] here.
//! A flagd daemon or a vendor is another [`open_feature::provider::FeatureProvider`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use flagd_evaluation_engine::{FeatureFlag, FlagParser, Operator, TargetingState};
use open_feature::provider::{FeatureProvider, ProviderMetadata, ResolutionDetails};
use open_feature::{
    Client, EvaluationContext, EvaluationError, EvaluationErrorCode, EvaluationReason,
    EvaluationResult, OpenFeature, StructValue,
};
use serde::Deserialize;

use crate::error::Problem;
use crate::http::{USER_ID_HEADER, USER_ROLE_HEADER};
use crate::shutdown::Shutdown;

/// Where flag values come from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    #[default]
    None,
    File,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FlagsConfig {
    #[serde(default)]
    pub provider: ProviderKind,
    /// The flag file; required with provider `file`.
    #[serde(default)]
    pub file: Option<PathBuf>,
    /// How often the flag file is checked for changes.
    #[serde(default = "default_poll_interval_ms")]
    pub poll_interval_ms: u64,
}

fn default_poll_interval_ms() -> u64 {
    5000
}

impl Default for FlagsConfig {
    fn default() -> Self {
        Self {
            provider: ProviderKind::None,
            file: None,
            poll_interval_ms: default_poll_interval_ms(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FlagsError {
    #[error("flags.provider is file but flags.file is not set (APP__FLAGS__FILE)")]
    NoFile,
}

/// The flags of a service: an OpenFeature client. Cheap to clone.
#[derive(Clone)]
pub struct Flags {
    client: Arc<Client>,
}

impl Flags {
    /// Installs the configured provider as the process-wide OpenFeature
    /// provider and returns a client. The file provider reads its file again
    /// until `shutdown`.
    pub async fn init(cfg: &FlagsConfig, shutdown: Shutdown) -> Result<Self, FlagsError> {
        let mut api = OpenFeature::singleton_mut().await;
        if cfg.provider == ProviderKind::File {
            let path = cfg.file.clone().ok_or(FlagsError::NoFile)?;
            let interval = Duration::from_millis(cfg.poll_interval_ms.max(100));
            api.set_provider(FileProvider::watch(path, interval, shutdown).await)
                .await;
        }
        tracing::info!(provider = ?cfg.provider, file = ?cfg.file.as_deref().map(Path::display).map(|p| p.to_string()), "feature flags");
        Ok(Self::from_client(api.create_client()))
    }

    /// Flags read through `provider` alone, outside the process-wide API. For tests.
    pub async fn with_provider(provider: impl FeatureProvider) -> Self {
        let mut api = OpenFeature::default();
        api.set_provider(provider).await;
        Self::from_client(api.create_client())
    }

    fn from_client(client: Client) -> Self {
        Self {
            client: Arc::new(client),
        }
    }

    /// The boolean flag `key` for `ctx`, or `default` when the provider has
    /// no such flag, has it disabled or cannot evaluate it.
    pub async fn enabled(&self, key: &str, default: bool, ctx: &EvaluationContext) -> bool {
        match self.client.get_bool_value(key, Some(ctx), None).await {
            Ok(value) => value,
            Err(e) if e.code == EvaluationErrorCode::FlagNotFound => default,
            Err(e) => {
                tracing::warn!(flag = key, code = %e.code, error = ?e.message, "flag default used");
                default
            }
        }
    }
}

/// The evaluation context of a request: the caller's user id as the
/// targeting key and their `role`, from the headers the edge sets.
pub fn request_context(headers: &HeaderMap) -> EvaluationContext {
    let header = |name| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
    };
    let mut ctx = EvaluationContext::default();
    if let Some(id) = header(USER_ID_HEADER) {
        ctx = ctx.with_targeting_key(id);
    }
    if let Some(role) = header(USER_ROLE_HEADER) {
        ctx = ctx.with_custom_field("role", role);
    }
    ctx
}

/// Answers 503 with `off_detail` on the routes of `router` while the boolean
/// flag `key` is off for the request.
pub fn gate(
    router: Router,
    flags: Flags,
    key: &'static str,
    default: bool,
    off_detail: &'static str,
) -> Router {
    router.route_layer(axum::middleware::from_fn(
        move |req: Request, next: Next| {
            let flags = flags.clone();
            async move {
                if flags
                    .enabled(key, default, &request_context(req.headers()))
                    .await
                {
                    next.run(req).await
                } else {
                    off(off_detail)
                }
            }
        },
    ))
}

fn off(detail: &str) -> Response {
    Problem::new(StatusCode::SERVICE_UNAVAILABLE, Some(detail.to_string())).into_response()
}

/// The flags of one flag file.
#[derive(Debug, Default)]
struct FlagSet {
    flags: HashMap<String, FeatureFlag>,
}

/// Evaluates the flags of a flagd flag file, which it reads again every
/// interval: a changed file replaces the flags, an unreadable or invalid one
/// keeps the last good flags.
#[derive(Debug)]
pub struct FileProvider {
    metadata: ProviderMetadata,
    set: Arc<RwLock<FlagSet>>,
    operator: Operator,
}

impl FileProvider {
    /// Reads `path` now, then every `interval` until `shutdown`.
    pub async fn watch(path: PathBuf, interval: Duration, shutdown: Shutdown) -> Self {
        let provider = Self::empty();
        let mut seen = Seen::default();
        load(&path, &provider.set, &mut seen).await;
        let set = provider.set.clone();
        tokio::spawn(async move {
            let stop = shutdown.wait();
            tokio::pin!(stop);
            loop {
                tokio::select! {
                    () = &mut stop => break,
                    () = tokio::time::sleep(interval) => {
                        load(&path, &set, &mut seen).await;
                    }
                }
            }
        });
        provider
    }

    /// A provider of the flags in `json`, which is never read again. For tests.
    pub fn from_json(json: &str) -> Result<Self, String> {
        let provider = Self::empty();
        *provider.set.write().unwrap_or_else(PoisonError::into_inner) = parse(json)?;
        Ok(provider)
    }

    fn empty() -> Self {
        Self {
            metadata: ProviderMetadata::new("flag file"),
            set: Arc::default(),
            operator: Operator::new(),
        }
    }

    /// The value of the variant `key` selects for `ctx`.
    fn resolve(
        &self,
        key: &str,
        ctx: &EvaluationContext,
    ) -> EvaluationResult<(serde_json::Value, String, EvaluationReason)> {
        let set = self.set.read().unwrap_or_else(PoisonError::into_inner);
        // flagd answers a disabled flag as if it did not exist.
        let flag = set
            .flags
            .get(key)
            .filter(|f| f.state != "DISABLED")
            .ok_or_else(|| error(EvaluationErrorCode::FlagNotFound, key))?;
        let (variant, reason) = match flag.targeting_state() {
            TargetingState::Compiled(rule) => match self.operator.evaluate(key, rule, ctx) {
                Ok(outcome) => match outcome.variant {
                    Some(v) => (v, EvaluationReason::TargetingMatch),
                    None => (flag.default_variant.clone(), EvaluationReason::Default),
                },
                Err(e) => return Err(error(EvaluationErrorCode::ParseError, e)),
            },
            TargetingState::Invalid(e) => return Err(error(EvaluationErrorCode::ParseError, e)),
            _ => (flag.default_variant.clone(), EvaluationReason::Static),
        };
        let value = flag.variants.get(&variant).cloned().ok_or_else(|| {
            error(
                EvaluationErrorCode::ParseError,
                format!("{key} has no variant {variant}"),
            )
        })?;
        Ok((value, variant, reason))
    }

    fn typed<T>(
        &self,
        key: &str,
        ctx: &EvaluationContext,
        cast: impl FnOnce(&serde_json::Value) -> Option<T>,
    ) -> EvaluationResult<ResolutionDetails<T>> {
        let (value, variant, reason) = self.resolve(key, ctx)?;
        let value = cast(&value).ok_or_else(|| error(EvaluationErrorCode::TypeMismatch, key))?;
        Ok(ResolutionDetails {
            value,
            variant: Some(variant),
            reason: Some(reason),
            flag_metadata: None,
        })
    }
}

fn error(code: EvaluationErrorCode, message: impl ToString) -> EvaluationError {
    EvaluationError {
        code,
        message: Some(message.to_string()),
    }
}

/// Parses a flag file, refusing a flag whose default variant is not one of
/// its variants or whose targeting rule does not compile.
fn parse(json: &str) -> Result<FlagSet, String> {
    let flags = FlagParser::parse_string(json)
        .map_err(|e| e.to_string())?
        .flags;
    for (key, flag) in &flags {
        if !flag.variants.contains_key(&flag.default_variant) {
            return Err(format!("{key}: no variant {}", flag.default_variant));
        }
        if let TargetingState::Invalid(e) = flag.targeting_state() {
            return Err(format!("{key}: {e}"));
        }
    }
    Ok(FlagSet { flags })
}

/// What the last reads of the flag file found.
#[derive(Default)]
struct Seen {
    /// The content of the flags in effect.
    content: Option<String>,
    /// Why the last read was not used, logged once until it changes.
    problem: Option<String>,
}

impl Seen {
    fn fail(&mut self, path: &Path, problem: String) {
        if self.problem.as_ref() != Some(&problem) {
            tracing::warn!(path = %path.display(), error = %problem, "flag file not used, keeping the last flags (code defaults before any)");
            self.problem = Some(problem);
        }
    }
}

/// Replaces the flags in `set` when `path` holds other content than the
/// flags in effect.
async fn load(path: &Path, set: &RwLock<FlagSet>, seen: &mut Seen) {
    let content = match tokio::fs::read_to_string(path).await {
        Ok(content) => content,
        Err(e) => return seen.fail(path, e.to_string()),
    };
    if seen.content.as_ref() == Some(&content) {
        seen.problem = None;
        return;
    }
    match parse(&content) {
        Ok(parsed) => {
            tracing::info!(path = %path.display(), flags = parsed.flags.len(), "flag file loaded");
            *set.write().unwrap_or_else(PoisonError::into_inner) = parsed;
            seen.content = Some(content);
            seen.problem = None;
        }
        Err(e) => seen.fail(path, e),
    }
}

#[open_feature::async_trait]
impl FeatureProvider for FileProvider {
    fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }

    async fn resolve_bool_value(
        &self,
        key: &str,
        ctx: &EvaluationContext,
    ) -> EvaluationResult<ResolutionDetails<bool>> {
        self.typed(key, ctx, serde_json::Value::as_bool)
    }

    async fn resolve_int_value(
        &self,
        key: &str,
        ctx: &EvaluationContext,
    ) -> EvaluationResult<ResolutionDetails<i64>> {
        self.typed(key, ctx, serde_json::Value::as_i64)
    }

    async fn resolve_float_value(
        &self,
        key: &str,
        ctx: &EvaluationContext,
    ) -> EvaluationResult<ResolutionDetails<f64>> {
        self.typed(key, ctx, serde_json::Value::as_f64)
    }

    async fn resolve_string_value(
        &self,
        key: &str,
        ctx: &EvaluationContext,
    ) -> EvaluationResult<ResolutionDetails<String>> {
        self.typed(key, ctx, |v| v.as_str().map(str::to_string))
    }

    /// Object flags are not supported.
    async fn resolve_struct_value(
        &self,
        key: &str,
        _ctx: &EvaluationContext,
    ) -> EvaluationResult<ResolutionDetails<StructValue>> {
        Err(error(EvaluationErrorCode::TypeMismatch, key))
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::routing::get;
    use tower::ServiceExt;

    use super::*;

    const FLAGS: &str = r#"{
      "$schema": "https://flagd.dev/schema/v0/flags.json",
      "flags": {
        "search": {
          "state": "ENABLED",
          "variants": { "on": true, "off": false },
          "defaultVariant": "off",
          "targeting": { "if": [{ "==": [{ "var": "role" }, "admin"] }, "on", null] }
        },
        "banner": {
          "state": "ENABLED",
          "variants": { "short": "hi", "long": "hello" },
          "defaultVariant": "long"
        },
        "rollout": {
          "state": "ENABLED",
          "variants": { "on": true, "off": false },
          "defaultVariant": "off",
          "targeting": { "fractional": [["on", 50], ["off", 50]] }
        },
        "retired": {
          "state": "DISABLED",
          "variants": { "on": true, "off": false },
          "defaultVariant": "on"
        }
      }
    }"#;

    fn admin() -> EvaluationContext {
        EvaluationContext::default()
            .with_targeting_key("u1")
            .with_custom_field("role", "admin")
    }

    #[tokio::test]
    async fn targeting_static_disabled_and_missing_flags() {
        let flags = Flags::with_provider(FileProvider::from_json(FLAGS).unwrap()).await;
        let anyone = EvaluationContext::default();
        assert!(flags.enabled("search", false, &admin()).await);
        assert!(!flags.enabled("search", true, &anyone).await);
        // Disabled or missing flags, or the wrong type, fall back to the default.
        assert!(!flags.enabled("retired", false, &anyone).await);
        assert!(flags.enabled("missing", true, &anyone).await);
        assert!(flags.enabled("banner", true, &anyone).await);
        // An anonymous caller has no targeting key to split on: the default variant.
        assert!(!flags.enabled("rollout", true, &anyone).await);
        let p = FileProvider::from_json(FLAGS).unwrap();
        let banner = p.resolve_string_value("banner", &anyone).await.unwrap();
        assert_eq!(banner.value, "hello");
        assert_eq!(banner.reason, Some(EvaluationReason::Static));
    }

    #[tokio::test]
    async fn without_a_provider_every_flag_has_its_default() {
        let flags = Flags::from_client(OpenFeature::default().create_client());
        let ctx = EvaluationContext::default();
        assert!(flags.enabled("search", true, &ctx).await);
        assert!(!flags.enabled("search", false, &ctx).await);
    }

    #[test]
    fn the_request_context_carries_the_user_and_role() {
        let mut headers = HeaderMap::new();
        headers.insert(USER_ID_HEADER, "u1".parse().unwrap());
        headers.insert(USER_ROLE_HEADER, "admin".parse().unwrap());
        assert_eq!(request_context(&headers), admin());
        assert_eq!(
            request_context(&HeaderMap::new()),
            EvaluationContext::default()
        );
    }

    #[tokio::test]
    async fn the_gate_answers_503_while_the_flag_is_off() {
        let flags = Flags::with_provider(FileProvider::from_json(FLAGS).unwrap()).await;
        let app = gate(
            Router::new().route("/s", get(|| async { "ok" })),
            flags,
            "search",
            false,
            "search is switched off",
        );
        let call = |role: Option<&str>| {
            let mut req = Request::get("/s");
            if let Some(role) = role {
                req = req
                    .header(USER_ID_HEADER, "u1")
                    .header(USER_ROLE_HEADER, role);
            }
            app.clone().oneshot(req.body(Body::empty()).unwrap())
        };
        assert_eq!(call(Some("admin")).await.unwrap().status(), StatusCode::OK);
        let res = call(None).await.unwrap();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["detail"], "search is switched off");
    }

    #[tokio::test]
    async fn a_changed_file_is_read_again_and_a_broken_one_is_ignored() {
        let dir = std::env::temp_dir().join(format!("flags-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("flags.json");
        let file = |default: &str| {
            FLAGS.replace(
                r#""defaultVariant": "off""#,
                &format!(r#""defaultVariant": "{default}""#),
            )
        };
        std::fs::write(&path, file("off")).unwrap();
        let (stop, shutdown) = Shutdown::manual();
        let provider = FileProvider::watch(path.clone(), Duration::from_millis(20), shutdown).await;
        let flags = Flags::with_provider(provider).await;
        let anyone = EvaluationContext::default();
        assert!(!flags.enabled("search", true, &anyone).await);

        std::fs::write(&path, file("on")).unwrap();
        let switched = async {
            while !flags.enabled("search", false, &anyone).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(2), switched)
            .await
            .expect("the change is picked up");

        let wait_for = |want: bool| {
            let flags = flags.clone();
            let anyone = anyone.clone();
            async move {
                let reached = async {
                    while flags.enabled("search", !want, &anyone).await != want {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(2), reached)
                    .await
                    .expect("the change is picked up");
            }
        };
        // Broken, then missing, then a default variant that does not exist:
        // the last good flags stay, and the watch still picks up a good file.
        for bad in ["{ not json", "", &file("of")] {
            if bad.is_empty() {
                std::fs::remove_file(&path).unwrap();
            } else {
                std::fs::write(&path, bad).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(flags.enabled("search", false, &anyone).await);
        }
        std::fs::write(&path, file("off")).unwrap();
        wait_for(false).await;
        stop.send(true).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_flag_without_its_default_variant_is_refused() {
        let missing = FLAGS.replace(r#""defaultVariant": "long""#, r#""defaultVariant": "lng""#);
        assert!(
            FileProvider::from_json(&missing)
                .unwrap_err()
                .contains("banner")
        );
        assert!(FileProvider::from_json(FLAGS).is_ok());
    }

    #[test]
    fn the_file_provider_needs_a_file() {
        let cfg = FlagsConfig {
            provider: ProviderKind::File,
            ..FlagsConfig::default()
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_stop, shutdown) = Shutdown::manual();
        assert!(matches!(
            rt.block_on(Flags::init(&cfg, shutdown)),
            Err(FlagsError::NoFile)
        ));
    }
}
