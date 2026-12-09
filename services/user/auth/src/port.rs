//! Ports of the auth module. Everything auth needs from outside goes
//! through these traits, so the host (user today, a gRPC client later) can
//! change without touching auth.

use std::future::Future;

/// Why credentials were not accepted.
#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    /// Unknown email or wrong password. One variant for both, so callers
    /// cannot probe which emails exist.
    #[error("invalid credentials")]
    InvalidCredentials,
    /// The member store could not answer. Details are for logs.
    #[error("credential store unavailable: {0}")]
    Unavailable(String),
}

/// Checks an email and password against the member store.
pub trait CredentialVerifier: Send + Sync + 'static {
    /// Returns the member id when the credentials match an active member.
    fn verify(
        &self,
        email: &str,
        password: &str,
    ) -> impl Future<Output = Result<String, VerifyError>> + Send;
}

/// An access token for a signed-in member.
#[derive(Debug)]
pub struct IssuedToken {
    pub token: String,
    /// Lifetime in seconds.
    pub expires_in: u64,
}

/// Token signing failed. Details are for logs.
#[derive(Debug, thiserror::Error)]
#[error("token: {0}")]
pub struct TokenError(pub String);

/// Issues access tokens. The edge proxy verifies them with the JWKS.
pub trait TokenIssuer: Send + Sync + 'static {
    fn issue(&self, user_id: &str) -> Result<IssuedToken, TokenError>;
}

/// A member as an external identity provider (Google, Apple) knows them.
#[derive(Debug, Clone)]
pub struct ExternalIdentity {
    /// "GOOGLE" or "APPLE".
    pub provider: &'static str,
    /// The provider's stable user id (`sub`).
    pub subject: String,
    /// Only when the provider says it is verified.
    pub email: Option<String>,
    pub name: Option<String>,
}

/// Finds or creates the member linked to an external identity.
pub trait ExternalAccounts: Send + Sync + 'static {
    /// Returns the member id.
    fn sign_in(
        &self,
        identity: ExternalIdentity,
    ) -> impl Future<Output = Result<String, VerifyError>> + Send;
}
