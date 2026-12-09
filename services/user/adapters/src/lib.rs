//! user adapters: implementations of the application ports and the inbound
//! handlers that call the use cases. This is the only user crate that knows
//! about SeaORM, axum, tonic, Redis and JWT.

pub mod auth;
pub mod crypto;
pub mod db;
pub mod events;
pub mod grpc;
pub mod http;
pub mod token;
