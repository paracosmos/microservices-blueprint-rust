//! Shared building blocks for every service.
//!
//! This crate must not depend on any service crate. Services depend on it,
//! never the other way round, and the compiler enforces that direction.

pub mod audit;
pub mod breaker;
pub mod config;
pub mod error;
pub mod flags;
pub mod http;
pub mod http_cache;
pub mod idempotency;
pub mod metrics;
pub mod query;
pub mod revocation;
pub mod secret;
pub mod shutdown;
pub mod telemetry;
