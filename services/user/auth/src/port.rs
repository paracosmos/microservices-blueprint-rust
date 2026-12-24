//! Ports of the auth module. Everything auth needs from outside goes
//! through these traits, so the host (user today, a gRPC client later) can
//! change without touching auth.

use crate::mfa::StoredTotp;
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
    /// The credentials are right, but the member may not sign in.
    #[error("the account is suspended")]
    Suspended,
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

/// Why an identity was not linked or unlinked.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("this provider account is linked to another member")]
    IdentityTaken,
    #[error("another account of this provider is already linked")]
    ProviderInUse,
    #[error("this sign-in method is not linked")]
    NotLinked,
    #[error("the last sign-in method cannot be removed")]
    LastMethod,
    #[error("member not found")]
    NotFound,
    #[error("credential store unavailable: {0}")]
    Unavailable(String),
}

/// Why an email and password sign-in was not linked.
#[derive(Debug, thiserror::Error)]
pub enum LocalLinkError {
    /// The password breaks the policy; the message says how.
    #[error("{0}")]
    Invalid(String),
    /// Wrong, expired or used up; one variant for every case.
    #[error("the code is wrong or expired; ask for a new one")]
    WrongCode,
    #[error("email and password sign-in is already linked")]
    AlreadyLinked,
    #[error("the account has no email")]
    NoEmail,
    /// A code was sent a moment ago, or its attempts are used up.
    #[error("a code was sent a moment ago; wait before asking again")]
    Cooldown,
    /// Not an active, unsuspended member.
    #[error("member not found")]
    NotFound,
    #[error("store unavailable: {0}")]
    Unavailable(String),
}

/// The outcome of a provider sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalSignIn {
    SignedIn(Member),
    /// An account whose email is not verified holds the provider's email.
    /// Its owner links the identity by signing in to it first; it is never
    /// linked automatically (pre-account hijacking defence).
    LinkRequired {
        member_id: String,
    },
}

/// How a member signs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInMethods {
    pub password: bool,
    /// Whether the account email is known to belong to the member.
    pub email_verified: bool,
    /// Linked providers, lower case ("github", "google").
    pub providers: Vec<String>,
}

/// A provider identity waiting to be linked once its member signs in.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingLink {
    pub member_id: String,
    /// "GOOGLE" or "GITHUB".
    pub provider: String,
    pub subject: String,
    /// The provider's verified email.
    pub email: String,
    /// The provider's photo link; links saved before it was kept have none.
    #[serde(default)]
    pub picture: Option<String>,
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
    /// The photo link the provider gave, unchecked.
    pub picture: Option<String>,
}

/// What auth needs to know about a member's second factor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MfaAccount {
    /// The label authenticator apps show; `None` if the account has no email.
    pub email: Option<String>,
    /// The sealed TOTP secret ([`crate::mfa`]); `None` while TOTP is off.
    pub totp: Option<StoredTotp>,
    /// Recovery codes not used yet.
    pub recovery_codes_left: u32,
}

/// The member store, as auth sees it.
pub trait Members: Send + Sync + 'static {
    /// The active member with this email and password.
    fn verify(
        &self,
        email: &str,
        password: &str,
    ) -> impl Future<Output = Result<Member, VerifyError>> + Send;

    /// Whether `locale` can be given to [`Members::sign_in_external`]; asked
    /// before the provider's single-use code is spent.
    fn accepts_locale(&self, locale: &str) -> bool;

    /// Finds the member linked to an external identity, links it to the
    /// verified account with the same email, or creates a member, who gets
    /// mail in `locale` (the default language when absent).
    fn sign_in_external(
        &self,
        identity: ExternalIdentity,
        locale: Option<&str>,
    ) -> impl Future<Output = Result<ExternalSignIn, VerifyError>> + Send;

    /// Links an identity the member has just proven at the provider.
    fn link_external(
        &self,
        member_id: &str,
        identity: ExternalIdentity,
    ) -> impl Future<Output = Result<(), LinkError>> + Send;

    /// How the member signs in; `None` if not an active member.
    fn sign_in_methods(
        &self,
        member_id: &str,
    ) -> impl Future<Output = Result<Option<SignInMethods>, VerifyError>> + Send;

    /// Unlinks the member's identity of `provider` ("GOOGLE", "GITHUB"),
    /// unless it is the last way to sign in.
    fn unlink_external(
        &self,
        member_id: &str,
        provider: &str,
    ) -> impl Future<Output = Result<(), LinkError>> + Send;

    /// The member, read again when a refresh token is used, so a withdrawn
    /// member or a changed role takes effect at the next refresh.
    fn active(&self, id: &str) -> impl Future<Output = Result<Option<Member>, VerifyError>> + Send;

    /// The active member's second-factor state; `None` if not an active member.
    fn mfa_account(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<MfaAccount>, VerifyError>> + Send;

    /// Turns TOTP on: stores the sealed secret, records `step` as used and
    /// replaces the recovery codes with `recovery_hashes`, all at once.
    /// Returns false if `id` is not an active member or TOTP is already on.
    fn enable_totp(
        &self,
        id: &str,
        totp: StoredTotp,
        step: u64,
        recovery_hashes: Vec<String>,
    ) -> impl Future<Output = Result<bool, VerifyError>> + Send;

    /// Turns TOTP off and deletes the recovery codes. Returns false if TOTP
    /// is already off or `id` is not an active member.
    fn disable_totp(&self, id: &str) -> impl Future<Output = Result<bool, VerifyError>> + Send;

    /// Records `step` as used, atomically, if it is later than the last used
    /// step: a code is accepted once (RFC 6238 section 5.2). False otherwise.
    fn spend_totp_step(
        &self,
        id: &str,
        step: u64,
    ) -> impl Future<Output = Result<bool, VerifyError>> + Send;

    /// Spends the unused recovery code with this hash. False if there is none.
    fn spend_recovery_code(
        &self,
        id: &str,
        hash: &str,
    ) -> impl Future<Output = Result<bool, VerifyError>> + Send;

    /// Replaces every recovery code. False if TOTP is off.
    fn replace_recovery_codes(
        &self,
        id: &str,
        hashes: Vec<String>,
    ) -> impl Future<Output = Result<bool, VerifyError>> + Send;

    /// Checks the current password and changes nothing.
    fn password_matches(
        &self,
        id: &str,
        current: &str,
    ) -> impl Future<Output = Result<(), PasswordChangeError>> + Send;

    /// Replaces the password of a member who signs in with one, after
    /// checking the current password.
    fn change_password(
        &self,
        id: &str,
        current: &str,
        new: &str,
    ) -> impl Future<Output = Result<(), PasswordChangeError>> + Send;
}

/// Linking an email and password sign-in to a member who has none, with a
/// code mailed to the account address. The steps are separate so the route
/// can ask for a step-up code between them.
pub trait LocalSignIn: Send + Sync + 'static {
    /// Mails a code to the member's address.
    fn send_code(&self, member_id: &str)
    -> impl Future<Output = Result<(), LocalLinkError>> + Send;

    /// Checks the password against the policy; no code attempt is spent.
    fn validate(&self, password: &str) -> Result<(), LocalLinkError>;

    /// Counts one check of the code.
    fn check_code(
        &self,
        member_id: &str,
        code: &str,
    ) -> impl Future<Output = Result<(), LocalLinkError>> + Send;

    /// The hash to store for `password`.
    fn hash(&self, password: &str) -> impl Future<Output = Result<String, LocalLinkError>> + Send;

    /// Spends the code, stores the hash as the member's password and mails
    /// the notice.
    fn link(
        &self,
        member_id: &str,
        code: &str,
        hash: String,
    ) -> impl Future<Output = Result<(), LocalLinkError>> + Send;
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

/// Short-lived pending links, handed to the client as an opaque token.
pub trait PendingLinks: Send + Sync + 'static {
    /// Keeps `link` for a few minutes and returns its token.
    fn save(&self, link: &PendingLink) -> impl Future<Output = Result<String, StoreError>> + Send;

    /// Returns and forgets the link; `None` when unknown or expired.
    fn take(
        &self,
        token: &str,
    ) -> impl Future<Output = Result<Option<PendingLink>, StoreError>> + Send;
}

/// What a failure counter is kept for. Each kind has its own key space,
/// so one cannot be used to fill the other's counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleKey<'a> {
    /// Sign-in with this email (trimmed, case ignored).
    SignIn(&'a str),
    /// Password change of this member id.
    PasswordChange(&'a str),
    /// One-time codes of this member id: sign-in, setup and step-up.
    Mfa(&'a str),
}

/// The hold a password reset puts on new ways to sign in. The reset writes it.
pub trait SignInMethodHold: Send + Sync + 'static {
    /// Seconds until the member may add a way to sign in again after a
    /// password reset; `None` when nothing holds it.
    fn held(&self, member_id: &str)
    -> impl Future<Output = Result<Option<u64>, StoreError>> + Send;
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

/// A first factor that passed, waiting for the member's one-time code.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MfaChallenge {
    pub member_id: String,
    /// A pending provider link, applied once the code is right.
    pub link_token: Option<String>,
}

/// Short-lived second-factor state.
pub trait MfaStore: Send + Sync + 'static {
    /// Keeps `challenge` for `ttl_secs` and returns its opaque token.
    fn save_challenge(
        &self,
        challenge: &MfaChallenge,
        ttl_secs: u64,
    ) -> impl Future<Output = Result<String, StoreError>> + Send;

    /// The challenge of `token`, left in place for another try.
    fn challenge(
        &self,
        token: &str,
    ) -> impl Future<Output = Result<Option<MfaChallenge>, StoreError>> + Send;

    /// Ends the challenge. True for the one caller that removed it.
    fn end_challenge(&self, token: &str) -> impl Future<Output = Result<bool, StoreError>> + Send;

    /// Keeps a sealed secret that waits for its first code, replacing any
    /// earlier one of the member.
    fn save_enrollment(
        &self,
        member_id: &str,
        sealed: &str,
        ttl_secs: u64,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    /// The member's waiting secret, if it has not expired.
    fn enrollment(
        &self,
        member_id: &str,
    ) -> impl Future<Output = Result<Option<String>, StoreError>> + Send;

    fn end_enrollment(
        &self,
        member_id: &str,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
}
