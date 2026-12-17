//! tmplsvc adapters: implementations of the application ports and the
//! inbound HTTP handlers. This is the only tmplsvc crate that knows about
//! SeaORM, axum, Redis and the event format.

pub mod admin_http;
pub mod db;
pub mod events;
pub mod http;
pub mod members;
pub mod read_db;
pub mod tables;
