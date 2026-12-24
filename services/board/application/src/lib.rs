//! board application layer, split CQRS-style: [`commands`] change posts and
//! comments through the write model (domain rules, one transaction per
//! change); [`queries`] read display views (posts with their author's
//! nickname) and never change state. Both use board's database.
//!
//! Events use the Transactional Outbox pattern: a new comment and its
//! "comment created" event are written in one database transaction, and a
//! relay publishes the event afterwards. Publishing straight to the broker
//! after commit (what the original project does) loses the event if the
//! process dies in between.

pub mod authors;
pub mod commands;
pub mod file_moderation;
pub mod files;
pub mod moderation;
pub mod queries;
pub mod reports;
pub mod search;

use board_domain::DomainError;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error(transparent)]
    Invalid(#[from] DomainError),
    #[error("invalid query: {0}")]
    InvalidQuery(String),
    #[error("not found")]
    NotFound,
    #[error("forbidden")]
    Forbidden,
    /// An event from another service breaks its contract.
    #[error("invalid event: {0}")]
    InvalidEvent(String),
    /// A dependency (the revocation list in Redis) did not answer.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// The post row stayed locked past the wait limit; the caller may retry shortly.
    #[error("busy")]
    Busy,
    #[error("infrastructure: {0}")]
    Infra(String),
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct InfraError(pub String);

impl From<InfraError> for AppError {
    fn from(e: InfraError) -> Self {
        AppError::Infra(e.0)
    }
}

/// An event waiting in the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEvent {
    pub id: String,
    pub event_type: String,
    /// Envelope JSON, ready to publish.
    pub body: String,
}
