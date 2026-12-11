//! Ports of the auth module. Everything auth needs from outside goes
//! through these traits, so the host (user today, a gRPC client later) can
//! change without touching auth.

use std::future::Future;

/// Why a member could not be found or verified.
#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    /// Unknown email or wrong password. One variant for both, so callers
    /// cannot probe which emails exist.
    #[error("invalid credentials")]
    InvalidCredentials,
    /// The member store could not answer. Details are for logs.
    #[error("credential store unavailable: {0}")]
    Unavailable(String),
    /// Another account holds the provider's email; it is not linked.
    #[error("email already registered")]
    EmailTaken,
}

/// Why a password was not changed.
#[derive(Debug, thiserror::Error)]
pub enum PasswordChangeError {
    #[error("the current password is wrong")]
    WrongPassword,
    /// The account signs in with OAuth only.
    #[error("the account has no password")]
    NoPassword,
    /// The new password breaks the policy; the message says how.
    #[error("{0}")]
    Invalid(String),
    #[error("member not found")]
    NotFound,
    #[error("credential store unavailable: {0}")]
    Unavailable(String),
}

/// A signed-in member: what goes into the access token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub id: String,
    /// "admin", or none for an ordinary member.
    pub role: Option<String>,
}

/// A member as an external identity provider (Google, GitHub) knows them.
#[derive(Debug, Clone)]
pub struct ExternalIdentity {
    /// "GOOGLE" or "GITHUB".
    pub provider: &'static str,
    /// The provider's stable user id (Google `sub`, GitHub numeric id).
    pub subject: String,
    /// The email the provider has verified.
    pub email: String,
    pub name: Option<String>,
}

/// The member store, as auth sees it.
pub trait Members: Send + Sync + 'static {
    /// The active member with this email and password.
    fn verify(
        &self,
        email: &str,
        password: &str,
    ) -> impl Future<Output = Result<Member, VerifyError>> + Send;

    /// Finds or creates the member linked to an external identity.
    fn sign_in_external(
        &self,
        identity: ExternalIdentity,
    ) -> impl Future<Output = Result<Member, VerifyError>> + Send;

    /// The member, read again when a refresh token is used, so a withdrawn
    /// member or a changed role takes effect at the next refresh.
    fn active(&self, id: &str) -> impl Future<Output = Result<Option<Member>, VerifyError>> + Send;

    /// Replaces the password of a member who signs in with one, after
    /// checking the current password.
    fn change_password(
        &self,
        id: &str,
        current: &str,
        new: &str,
    ) -> impl Future<Output = Result<(), PasswordChangeError>> + Send;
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
    fn issue(&self, member: &Member) -> Result<IssuedToken, TokenError>;
}

/// Why a refresh token was not accepted.
#[derive(Debug, thiserror::Error)]
pub enum RefreshError {
    /// Unknown, expired or revoked.
    #[error("invalid refresh token")]
    Invalid,
    /// A rotated token was presented again: its whole family is revoked
    /// (RFC 9700 section 4.14.2).
    #[error("refresh token reused")]
    Reused,
    #[error("session store unavailable: {0}")]
    Unavailable(String),
}

/// The result of using a refresh token.
#[derive(Debug)]
pub struct Rotated {
    pub member_id: String,
    pub refresh: IssuedToken,
}

/// Opaque, rotating refresh tokens kept on the server.
pub trait RefreshTokens: Send + Sync + 'static {
    /// Starts a new token family for a fresh sign-in.
    fn issue(
        &self,
        member_id: &str,
    ) -> impl Future<Output = Result<IssuedToken, RefreshError>> + Send;

    /// Spends `token` and returns its successor.
    fn rotate(&self, token: &str) -> impl Future<Output = Result<Rotated, RefreshError>> + Send;

    /// Ends the family `token` belongs to. Unknown tokens are ignored.
    fn revoke(&self, token: &str) -> impl Future<Output = Result<(), RefreshError>> + Send;

    /// Ends every family of a member, as after a password change.
    fn revoke_member(
        &self,
        member_id: &str,
    ) -> impl Future<Output = Result<(), RefreshError>> + Send;
}

/// The session store could not answer. Details are for logs.
#[derive(Debug, thiserror::Error)]
#[error("session store: {0}")]
pub struct StoreError(pub String);

/// What a failure counter is kept for. Each kind has its own key space,
/// so one cannot be used to fill the other's counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleKey<'a> {
    /// Sign-in with this email (trimmed, case ignored).
    SignIn(&'a str),
    /// Password change of this member id.
    PasswordChange(&'a str),
}

/// Counts failed attempts per account (OWASP Authentication Cheat Sheet,
/// "Login Throttling"). Per-address limits are the edge proxy's job.
pub trait SignInThrottle: Send + Sync + 'static {
    /// Counts one attempt before the password is checked, so parallel
    /// guesses cannot all pass a read-then-write check. Returns the seconds
    /// to wait once the attempts in the window exceed the limit.
    fn attempt(
        &self,
        key: ThrottleKey<'_>,
    ) -> impl Future<Output = Result<Option<u64>, StoreError>> + Send;

    /// Forgets the attempts after a success.
    fn reset(&self, key: ThrottleKey<'_>) -> impl Future<Output = Result<(), StoreError>> + Send;
}
