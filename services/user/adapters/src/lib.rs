//! user adapters: implementations of the application ports and the inbound
//! handlers that call the use cases. This is the only user crate that knows
//! about SeaORM, axum, Redis, SMTP and web push. Tokens live in the auth module
//! (`user-auth`); [`credentials`] is the one place that connects the two.

pub mod admin_db;
pub mod admin_http;
pub mod admin_terms_http;
pub mod avatar_http;
pub mod credentials;
pub mod crypto;
pub mod db;
pub mod email_verification_http;
pub mod events;
pub mod http;
pub mod mail;
pub mod ops;
pub mod password_reset_http;
pub mod photo_store;
pub mod push_http;
pub mod recovery_codes;
pub mod recovery_http;
pub mod revoked;
pub mod verification_tokens;
pub mod webpush;
