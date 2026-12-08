//! user adapters: implementations of the application ports and the inbound
//! handlers that call the use cases. This is the only user crate that knows
//! about SeaORM, axum, tonic and Redis.

pub mod crypto;
pub mod db;
pub mod events;
pub mod grpc;
pub mod http;
