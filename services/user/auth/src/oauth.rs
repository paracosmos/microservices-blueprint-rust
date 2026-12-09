//! Sign-in with Google and Apple (OpenID Connect authorization code flow).
//!
//! The front end sends the member to the provider, receives the `code` at
//! its redirect URI, and posts it here. This module exchanges the code at
//! the provider's token endpoint and reads the ID token from that response.
//! The ID token comes straight from the provider over TLS, so its claims
//! are checked (`iss`, `aud`, `exp`) but its signature is not (OpenID
//! Connect Core 3.1.3.7, step 6).
//!
//! Each provider has its own `enabled` switch. A disabled provider needs no
//! keys and its route is not mounted. An enabled provider with a missing
//! key stops the process at startup ([`OAuthClients::from_config`]).

use std::sync::Arc;

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use blueprint_core::error::Problem;
use blueprint_core::secret::Secret;
use jsonwebtoken::{Algorithm, EncodingKey, Header, dangerous, encode};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::http::{TokenResponse, token_response};
use crate::port::{ExternalAccounts, ExternalIdentity, TokenIssuer, VerifyError};

const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_ISSUERS: &[&str] = &["https://accounts.google.com", "accounts.google.com"];
const APPLE_TOKEN_URL: &str = "https://appleid.apple.com/auth/token";
const APPLE_ISSUER: &str = "https://appleid.apple.com";

/// The `auth.oauth` block. Every provider is off unless enabled.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OAuthConfig {
    #[serde(default)]
    pub google: GoogleConfig,
    #[serde(default)]
    pub apple: AppleConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GoogleConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub client_id: String,
    /// Secret: APP__AUTH__OAUTH__GOOGLE__CLIENT_SECRET.
    pub client_secret: Option<Secret<String>>,
    /// Must match a redirect URI registered with Google.
    #[serde(default)]
    pub redirect_uri: String,
    /// Overridable for tests only.
    #[serde(default)]
    pub token_url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AppleConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub team_id: String,
    #[serde(default)]
    pub key_id: String,
    /// The Services ID used for Sign in with Apple on the web.
    #[serde(default)]
    pub client_id: String,
    /// The .p8 key (PKCS#8 PEM). Secret: APP__AUTH__OAUTH__APPLE__PRIVATE_KEY_PEM.
    pub private_key_pem: Option<Secret<String>>,
    #[serde(default)]
    pub redirect_uri: String,
    /// Overridable for tests only.
    #[serde(default)]
    pub token_url: Option<String>,
}

/// An enabled provider is missing settings, or its key does not parse.
#[derive(Debug, thiserror::Error)]
#[error("auth.oauth.{provider} is enabled but {problem}")]
pub struct OAuthConfigError {
    pub provider: &'static str,
    pub problem: String,
}

struct Google {
    client_id: String,
    client_secret: Secret<String>,
    redirect_uri: String,
    token_url: String,
}

struct Apple {
    team_id: String,
    key_id: String,
    client_id: String,
    key: EncodingKey,
    redirect_uri: String,
    token_url: String,
}

/// Validated clients for the enabled providers only.
#[derive(Clone, Default)]
pub struct OAuthClients {
    google: Option<Arc<Google>>,
    apple: Option<Arc<Apple>>,
    http: reqwest::Client,
}

fn missing(provider: &'static str, names: &[(&str, bool)]) -> Result<(), OAuthConfigError> {
    let absent: Vec<String> = names
        .iter()
        .filter(|(_, present)| !present)
        .map(|(env, _)| (*env).to_string())
        .collect();
    if absent.is_empty() {
        Ok(())
    } else {
        Err(OAuthConfigError {
            provider,
            problem: format!("these are not set: {}", absent.join(", ")),
        })
    }
}

fn set(s: &str) -> bool {
    !s.trim().is_empty()
}

fn secret_set(s: &Option<Secret<String>>) -> bool {
    s.as_ref().is_some_and(|s| set(s.expose()))
}

impl OAuthClients {
    /// Fails if an enabled provider lacks a setting. Disabled providers are
    /// not checked.
    pub fn from_config(cfg: &OAuthConfig) -> Result<Self, OAuthConfigError> {
        let mut clients = OAuthClients::default();
        let g = &cfg.google;
        if g.enabled {
            missing(
                "google",
                &[
                    ("APP__AUTH__OAUTH__GOOGLE__CLIENT_ID", set(&g.client_id)),
                    (
                        "APP__AUTH__OAUTH__GOOGLE__CLIENT_SECRET",
                        secret_set(&g.client_secret),
                    ),
                    (
                        "APP__AUTH__OAUTH__GOOGLE__REDIRECT_URI",
                        set(&g.redirect_uri),
                    ),
                ],
            )?;
            clients.google = Some(Arc::new(Google {
                client_id: g.client_id.clone(),
                client_secret: g
                    .client_secret
                    .clone()
                    .unwrap_or_else(|| Secret::new(String::new())),
                redirect_uri: g.redirect_uri.clone(),
                token_url: g
                    .token_url
                    .clone()
                    .unwrap_or_else(|| GOOGLE_TOKEN_URL.into()),
            }));
        }
        let a = &cfg.apple;
        if a.enabled {
            missing(
                "apple",
                &[
                    ("APP__AUTH__OAUTH__APPLE__TEAM_ID", set(&a.team_id)),
                    ("APP__AUTH__OAUTH__APPLE__KEY_ID", set(&a.key_id)),
                    ("APP__AUTH__OAUTH__APPLE__CLIENT_ID", set(&a.client_id)),
                    (
                        "APP__AUTH__OAUTH__APPLE__PRIVATE_KEY_PEM",
                        secret_set(&a.private_key_pem),
                    ),
                    (
                        "APP__AUTH__OAUTH__APPLE__REDIRECT_URI",
                        set(&a.redirect_uri),
                    ),
                ],
            )?;
            let pem = a
                .private_key_pem
                .as_ref()
                .map(|s| s.expose().replace("\\n", "\n"))
                .unwrap_or_default();
            let key = EncodingKey::from_ec_pem(pem.as_bytes()).map_err(|e| OAuthConfigError {
                provider: "apple",
                problem: format!("the private key does not parse as an EC (P-256) PEM: {e}"),
            })?;
            clients.apple = Some(Arc::new(Apple {
                team_id: a.team_id.clone(),
                key_id: a.key_id.clone(),
                client_id: a.client_id.clone(),
                key,
                redirect_uri: a.redirect_uri.clone(),
                token_url: a
                    .token_url
                    .clone()
                    .unwrap_or_else(|| APPLE_TOKEN_URL.into()),
            }));
        }
        Ok(clients)
    }

    /// Names of the enabled providers, for the startup log.
    pub fn enabled(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.google.is_some() {
            v.push("google");
        }
        if self.apple.is_some() {
            v.push("apple");
        }
        v
    }
}

struct OAuthState<A, T> {
    accounts: Arc<A>,
    issuer: Arc<T>,
    clients: OAuthClients,
}

impl<A, T> Clone for OAuthState<A, T> {
    fn clone(&self) -> Self {
        Self {
            accounts: self.accounts.clone(),
            issuer: self.issuer.clone(),
            clients: self.clients.clone(),
        }
    }
}

/// Routes for the enabled providers; empty when none is enabled.
///
/// | Method | Path | Auth |
/// | --- | --- | --- |
/// | POST | /api/v1/auth/oauth/google | public |
/// | POST | /api/v1/auth/oauth/apple | public |
pub(crate) fn router<A, T>(accounts: Arc<A>, issuer: Arc<T>, clients: OAuthClients) -> Router
where
    A: ExternalAccounts,
    T: TokenIssuer,
{
    let mut r = Router::new();
    if clients.google.is_some() {
        r = r.route("/api/v1/auth/oauth/google", post(google::<A, T>));
    }
    if clients.apple.is_some() {
        r = r.route("/api/v1/auth/oauth/apple", post(apple::<A, T>));
    }
    r.with_state(OAuthState {
        accounts,
        issuer,
        clients,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodeRequest {
    code: String,
    /// Apple sends the member's name to the redirect URI only on the first
    /// sign-in, never in the ID token, so the front end passes it on.
    #[serde(default)]
    name: Option<String>,
    /// PKCE verifier, when the front end started the flow with a challenge.
    #[serde(default)]
    code_verifier: Option<String>,
}

#[derive(Deserialize)]
struct ProviderTokens {
    id_token: String,
}

#[derive(Deserialize)]
struct IdClaims {
    iss: String,
    aud: String,
    sub: String,
    exp: i64,
    #[serde(default)]
    email: Option<String>,
    #[serde(default, deserialize_with = "bool_or_string")]
    email_verified: Option<bool>,
    #[serde(default)]
    name: Option<String>,
}

/// Apple has sent `email_verified` both as a boolean and as a string.
fn bool_or_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum B {
        Bool(bool),
        Str(String),
    }
    Ok(match Option::<B>::deserialize(d)? {
        Some(B::Bool(b)) => Some(b),
        Some(B::Str(s)) => Some(s == "true"),
        None => None,
    })
}

async fn exchange(
    http: &reqwest::Client,
    url: &str,
    form: &[(&str, &str)],
) -> Result<String, Problem> {
    let res = http
        .post(url)
        .form(form)
        .send()
        .await
        .map_err(|e| Problem::internal(format!("token endpoint: {e}")))?;
    if res.status().is_client_error() {
        // Expired, reused or forged code.
        tracing::info!(status = %res.status(), "provider rejected the authorization code");
        return Err(Problem::unauthorized());
    }
    if !res.status().is_success() {
        return Err(Problem::internal(format!(
            "token endpoint returned {}",
            res.status()
        )));
    }
    let tokens: ProviderTokens = res
        .json()
        .await
        .map_err(|e| Problem::internal(format!("token response: {e}")))?;
    Ok(tokens.id_token)
}

fn check_claims(id_token: &str, issuers: &[&str], client_id: &str) -> Result<IdClaims, Problem> {
    let claims: IdClaims = dangerous::insecure_decode_claims(id_token)
        .map_err(|e| Problem::internal(format!("id token: {e}")))?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    if !issuers.contains(&claims.iss.as_str()) || claims.aud != client_id || claims.exp <= now {
        tracing::warn!(iss = %claims.iss, "id token failed the iss/aud/exp check");
        return Err(Problem::unauthorized());
    }
    Ok(claims)
}

async fn finish<A: ExternalAccounts, T: TokenIssuer>(
    state: &OAuthState<A, T>,
    provider: &'static str,
    claims: IdClaims,
    name: Option<String>,
) -> Result<Json<TokenResponse>, Problem> {
    // An unverified email is not trusted to identify anyone.
    let email = claims.email.filter(|_| claims.email_verified == Some(true));
    let user_id = state
        .accounts
        .sign_in(ExternalIdentity {
            provider,
            subject: claims.sub,
            email,
            name: name.or(claims.name),
        })
        .await
        .map_err(|e| match e {
            VerifyError::InvalidCredentials => Problem::unauthorized(),
            VerifyError::Unavailable(cause) => Problem::internal(cause),
        })?;
    token_response(state.issuer.as_ref(), &user_id)
}

async fn google<A: ExternalAccounts, T: TokenIssuer>(
    State(state): State<OAuthState<A, T>>,
    Json(req): Json<CodeRequest>,
) -> Result<Json<TokenResponse>, Problem> {
    let Some(g) = state.clients.google.clone() else {
        return Err(Problem::not_found());
    };
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", req.code.as_str()),
        ("client_id", g.client_id.as_str()),
        ("client_secret", g.client_secret.expose().as_str()),
        ("redirect_uri", g.redirect_uri.as_str()),
    ];
    if let Some(v) = req.code_verifier.as_deref() {
        form.push(("code_verifier", v));
    }
    let id_token = exchange(&state.clients.http, &g.token_url, &form).await?;
    let claims = check_claims(&id_token, GOOGLE_ISSUERS, &g.client_id)?;
    finish(&state, "GOOGLE", claims, req.name).await
}

#[derive(Serialize)]
struct AppleClientSecret<'a> {
    iss: &'a str,
    iat: i64,
    exp: i64,
    aud: &'a str,
    sub: &'a str,
}

impl Apple {
    /// Apple's client secret is a short-lived ES256 JWT signed with the .p8 key.
    fn client_secret(&self) -> Result<String, Problem> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(self.key_id.clone());
        encode(
            &header,
            &AppleClientSecret {
                iss: &self.team_id,
                iat: now,
                exp: now + 300,
                aud: APPLE_ISSUER,
                sub: &self.client_id,
            },
            &self.key,
        )
        .map_err(|e| Problem::internal(format!("apple client secret: {e}")))
    }
}

async fn apple<A: ExternalAccounts, T: TokenIssuer>(
    State(state): State<OAuthState<A, T>>,
    Json(req): Json<CodeRequest>,
) -> Result<Json<TokenResponse>, Problem> {
    let Some(a) = state.clients.apple.clone() else {
        return Err(Problem::not_found());
    };
    let secret = a.client_secret()?;
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", req.code.as_str()),
        ("client_id", a.client_id.as_str()),
        ("client_secret", secret.as_str()),
        ("redirect_uri", a.redirect_uri.as_str()),
    ];
    if let Some(v) = req.code_verifier.as_deref() {
        form.push(("code_verifier", v));
    }
    let id_token = exchange(&state.clients.http, &a.token_url, &form).await?;
    let claims = check_claims(&id_token, &[APPLE_ISSUER], &a.client_id)?;
    finish(&state, "APPLE", claims, req.name).await
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use jsonwebtoken::DecodingKey;
    use tower::ServiceExt;

    use super::*;
    use crate::token::JwtIssuer;
    use crate::token::tests::{config, verify};

    // Test-only P-256 key, generated for this repository. Never use it anywhere else.
    const APPLE_TEST_KEY: &str = include_str!("../testdata/apple-test-key.pem");

    fn google_on() -> GoogleConfig {
        GoogleConfig {
            enabled: true,
            client_id: "gid".into(),
            client_secret: Some(Secret::new("gsecret".into())),
            redirect_uri: "https://app.example.com/cb".into(),
            token_url: None,
        }
    }

    fn apple_on() -> AppleConfig {
        AppleConfig {
            enabled: true,
            team_id: "TEAM".into(),
            key_id: "KEY".into(),
            client_id: "com.example.web".into(),
            private_key_pem: Some(Secret::new(APPLE_TEST_KEY.into())),
            redirect_uri: "https://app.example.com/cb".into(),
            token_url: None,
        }
    }

    #[test]
    fn everything_off_by_default_needs_no_keys() {
        let clients = OAuthClients::from_config(&OAuthConfig::default()).unwrap();
        assert!(clients.enabled().is_empty());
    }

    #[test]
    fn disabled_provider_keys_are_not_checked() {
        let cfg = OAuthConfig {
            google: GoogleConfig {
                enabled: false,
                ..GoogleConfig::default()
            },
            apple: AppleConfig {
                enabled: false,
                private_key_pem: Some(Secret::new("not a key".into())),
                ..AppleConfig::default()
            },
        };
        assert!(
            OAuthClients::from_config(&cfg)
                .unwrap()
                .enabled()
                .is_empty()
        );
    }

    #[test]
    fn enabled_google_without_keys_fails_and_names_the_variables() {
        let cfg = OAuthConfig {
            google: GoogleConfig {
                enabled: true,
                client_id: "gid".into(),
                ..GoogleConfig::default()
            },
            ..OAuthConfig::default()
        };
        let err = OAuthClients::from_config(&cfg).err().unwrap().to_string();
        assert!(err.starts_with("auth.oauth.google is enabled"), "{err}");
        assert!(
            err.contains("APP__AUTH__OAUTH__GOOGLE__CLIENT_SECRET"),
            "{err}"
        );
        assert!(
            err.contains("APP__AUTH__OAUTH__GOOGLE__REDIRECT_URI"),
            "{err}"
        );
        assert!(!err.contains("CLIENT_ID"), "{err}");
    }

    #[test]
    fn enabled_apple_without_keys_fails_and_names_the_variables() {
        let cfg = OAuthConfig {
            apple: AppleConfig {
                enabled: true,
                ..AppleConfig::default()
            },
            ..OAuthConfig::default()
        };
        let err = OAuthClients::from_config(&cfg).err().unwrap().to_string();
        for var in [
            "TEAM_ID",
            "KEY_ID",
            "CLIENT_ID",
            "PRIVATE_KEY_PEM",
            "REDIRECT_URI",
        ] {
            assert!(
                err.contains(&format!("APP__AUTH__OAUTH__APPLE__{var}")),
                "{err}"
            );
        }
    }

    #[test]
    fn enabled_apple_with_a_bad_key_fails_at_startup() {
        let mut apple = apple_on();
        apple.private_key_pem = Some(Secret::new("-----BEGIN PRIVATE KEY-----".into()));
        let cfg = OAuthConfig {
            apple,
            ..OAuthConfig::default()
        };
        let err = OAuthClients::from_config(&cfg).err().unwrap().to_string();
        assert!(err.contains("does not parse"), "{err}");
    }

    #[test]
    fn both_enabled_with_keys_is_ok() {
        let cfg = OAuthConfig {
            google: google_on(),
            apple: apple_on(),
        };
        assert_eq!(
            OAuthClients::from_config(&cfg).unwrap().enabled(),
            ["google", "apple"]
        );
    }

    #[test]
    fn apple_client_secret_is_an_es256_jwt_with_the_key_id() {
        let cfg = OAuthConfig {
            apple: apple_on(),
            ..OAuthConfig::default()
        };
        let clients = OAuthClients::from_config(&cfg).unwrap();
        let secret = clients.apple.unwrap().client_secret().unwrap();
        let header = jsonwebtoken::decode_header(&secret).unwrap();
        assert_eq!(header.alg, Algorithm::ES256);
        assert_eq!(header.kid.as_deref(), Some("KEY"));
    }

    /// Records sign-ins and returns the member id "m-1".
    #[derive(Default)]
    struct Accounts(Mutex<Vec<ExternalIdentity>>);

    impl ExternalAccounts for Arc<Accounts> {
        async fn sign_in(&self, id: ExternalIdentity) -> Result<String, VerifyError> {
            self.0.lock().unwrap().push(id);
            Ok("m-1".into())
        }
    }

    fn id_token(iss: &str, aud: &str, exp_in: i64, verified: bool) -> String {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let claims = serde_json::json!({
            "iss": iss, "aud": aud, "sub": "provider-sub", "exp": now + exp_in,
            "email": "lee@example.com", "email_verified": verified, "name": "Lee",
        });
        encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(b"unchecked").unwrap(),
        )
        .unwrap()
    }

    /// A token endpoint on localhost that answers with `status` and `id_token`.
    async fn provider(status: StatusCode, id_token: String) -> String {
        let app = Router::new().route(
            "/token",
            post(move || {
                let id_token = id_token.clone();
                async move { (status, Json(serde_json::json!({ "id_token": id_token }))) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/token")
    }

    async fn call(
        provider_name: &str,
        token_url: String,
        accounts: Arc<Accounts>,
    ) -> axum::response::Response {
        let mut cfg = OAuthConfig::default();
        if provider_name == "google" {
            cfg.google = google_on();
            cfg.google.token_url = Some(token_url);
        } else {
            cfg.apple = apple_on();
            cfg.apple.token_url = Some(token_url);
        }
        let mut clients = OAuthClients::from_config(&cfg).unwrap();
        clients.http = reqwest::Client::builder().no_proxy().build().unwrap();
        let app = router(
            Arc::new(accounts),
            Arc::new(JwtIssuer::new(&config()).unwrap()),
            clients,
        );
        app.oneshot(
            Request::post(format!("/api/v1/auth/oauth/{provider_name}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"code":"abc"}"#))
                .unwrap(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn google_code_exchange_issues_our_token() {
        let accounts = Arc::new(Accounts::default());
        let url = provider(
            StatusCode::OK,
            id_token("https://accounts.google.com", "gid", 600, true),
        )
        .await;
        let res = call("google", url, accounts.clone()).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 1 << 16).await.unwrap()).unwrap();
        let pem = include_str!("../testdata/jwt-test-public.pem");
        let key = DecodingKey::from_rsa_pem(pem.as_bytes()).unwrap();
        assert_eq!(verify(body["accessToken"].as_str().unwrap(), &key), "m-1");

        let seen = accounts.0.lock().unwrap();
        assert_eq!(seen[0].provider, "GOOGLE");
        assert_eq!(seen[0].subject, "provider-sub");
        assert_eq!(seen[0].email.as_deref(), Some("lee@example.com"));
    }

    #[tokio::test]
    async fn unverified_email_is_not_passed_on() {
        let accounts = Arc::new(Accounts::default());
        let url = provider(
            StatusCode::OK,
            id_token("https://accounts.google.com", "gid", 600, false),
        )
        .await;
        assert_eq!(
            call("google", url, accounts.clone()).await.status(),
            StatusCode::OK
        );
        assert_eq!(accounts.0.lock().unwrap()[0].email, None);
    }

    #[tokio::test]
    async fn id_token_for_another_client_or_expired_is_401() {
        for token in [
            id_token("https://accounts.google.com", "someone-else", 600, true),
            id_token("https://accounts.google.com", "gid", -10, true),
            id_token("https://evil.example.com", "gid", 600, true),
        ] {
            let accounts = Arc::new(Accounts::default());
            let url = provider(StatusCode::OK, token).await;
            assert_eq!(
                call("google", url, accounts.clone()).await.status(),
                StatusCode::UNAUTHORIZED
            );
            assert!(accounts.0.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn rejected_code_is_401() {
        let url = provider(StatusCode::BAD_REQUEST, String::new()).await;
        let res = call("google", url, Arc::new(Accounts::default())).await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn apple_code_exchange_issues_our_token() {
        let accounts = Arc::new(Accounts::default());
        let url = provider(
            StatusCode::OK,
            id_token(APPLE_ISSUER, "com.example.web", 600, true),
        )
        .await;
        let res = call("apple", url, accounts.clone()).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(accounts.0.lock().unwrap()[0].provider, "APPLE");
    }
}
