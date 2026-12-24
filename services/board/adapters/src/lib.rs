//! board adapters: implementations of the application ports and the inbound
//! HTTP handlers. This is the only board crate that knows about SeaORM,
//! axum, Redis and the event format.

pub mod admin_db;
pub mod admin_files_db;
pub mod admin_files_http;
pub mod admin_http;
pub mod authors_db;
pub mod db;
pub mod events;
pub mod files_db;
pub mod files_http;
pub mod http;
pub mod likes_db;
pub mod members;
pub mod read_db;
pub mod reports_db;
pub mod reports_http;
pub mod search_db;
pub mod search_http;
pub mod search_os;
pub mod storage;
pub mod tables;
