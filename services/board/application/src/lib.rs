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

use std::future::Future;

pub mod authors;
pub mod commands;
pub mod files;
pub mod queries;
pub mod search;

use board_domain::{Comment, DomainError};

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

#[derive(Debug, Clone)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub page: u64,
    pub size: u64,
    pub total_elements: u64,
}

/// Largest page size, and the deepest page: offsets stay bounded so a
/// request cannot make the database skip millions of rows.
pub const MAX_PAGE_SIZE: u64 = 100;
pub const MAX_PAGE: u64 = 1_000;

/// An event waiting in the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEvent {
    pub id: String,
    pub event_type: String,
    /// Envelope JSON, ready to publish.
    pub body: String,
}

/// Builds board's outbox events. Supplied by the caller so the application
/// layer does not depend on the event format.
pub trait BoardEventFactory: Send + Sync + 'static {
    fn comment_created(&self, comment: &Comment, post_author_id: &str) -> OutboxEvent;
    /// A post was created, edited or deleted; readers load its current state.
    fn post_changed(&self, post_id: &str) -> OutboxEvent;
}

/// Who may write. Asked before every post and comment, so a member who
/// withdrew cannot write with an access token that has not expired yet.
pub trait MemberAccess: Send + Sync + 'static {
    /// `Ok(false)` for a member whose access user revoked (withdrawn).
    fn is_active(&self, user_id: &str) -> impl Future<Output = Result<bool, AppError>> + Send;
}
