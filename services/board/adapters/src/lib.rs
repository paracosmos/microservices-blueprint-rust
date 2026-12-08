//! board adapters: implementations of the application ports and the inbound
//! HTTP handlers. This is the only board crate that knows about SeaORM,
//! axum and the event format.

pub mod db;
pub mod events;
pub mod http;
