//! auth module: sign-in, access tokens (RS256 JWT), rotating refresh
//! tokens and the JWKS.
//!
//! It runs inside the user process today but knows nothing about user's
//! domain, database or crates. It reaches members through the [`Members`]
//! port, which the host process implements, and keeps refresh tokens and
//! sign-in failure counts in Redis ([`RedisSessionStore`]).
//! To run auth as its own service, give it a `main` that implements
//! [`Members`] with a gRPC client to user (steps in this crate's README.md).

pub mod http;
pub mod local_http;
pub mod mfa;
pub mod mfa_http;
pub mod oauth;
pub mod port;
pub mod store;
pub mod token;

pub use http::router;
pub use mfa::{Mfa, MfaConfig, MfaConfigError, StoredTotp};
pub use oauth::{OAuthClients, OAuthConfig, OAuthConfigError};
pub use port::{
    ExternalIdentity, ExternalSignIn, IssuedToken, LinkError, LocalLinkError, LocalSignIn, Member,
    Members, MfaAccount, MfaChallenge, MfaStore, PasswordChangeError, PendingLink, PendingLinks,
    RefreshError, RefreshTokens, Rotated, SignInMethodHold, SignInMethods, SignInThrottle,
    StoreError, ThrottleKey, TokenError, TokenIssuer, VerifyError,
};
pub use store::RedisSessionStore;
pub use token::{AuthConfig, JwtConfig, JwtIssuer, RefreshConfig, SignInConfig};
