//! auth module: sign-in, access tokens (RS256 JWT) and the JWKS.
//!
//! It runs inside the user process today but knows nothing about user's
//! domain, database or crates. It needs three ports, [`CredentialVerifier`],
//! [`ExternalAccounts`] and [`TokenIssuer`], and the host process supplies the implementations.
//! To run auth as its own service, give it a `main` that implements
//! [`CredentialVerifier`] with a gRPC client to user (steps in this
//! crate's README.md).

pub mod http;
pub mod oauth;
pub mod port;
pub mod token;

pub use http::router;
pub use oauth::{OAuthClients, OAuthConfig, OAuthConfigError};
pub use port::{
    CredentialVerifier, ExternalAccounts, ExternalIdentity, IssuedToken, TokenError, TokenIssuer,
    VerifyError,
};
pub use token::{AuthConfig, JwtConfig, JwtIssuer};
