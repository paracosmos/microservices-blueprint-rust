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
