//! tmplsvc application layer: [`commands`] change items through the write
//! model, one transaction per change with its outbox event (Transactional
//! Outbox); [`queries`] read views and never change state.

pub mod commands;
pub mod queries;

use std::future::Future;

use tmplsvc_domain::DomainError;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error(transparent)]
    Invalid(#[from] DomainError),
    #[error("not found")]
    NotFound,
    #[error("forbidden")]
    Forbidden,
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

/// An event waiting in the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEvent {
    pub id: String,
    pub event_type: String,
    /// Envelope JSON, ready to publish.
    pub body: String,
}

/// Whether a signed-in member may still act. Asked before every change and
/// every administrator request, so a member whose access user revoked
/// (withdrawn, suspended) cannot act with a token that has not expired yet.
pub trait MemberAccess: Send + Sync + 'static {
    /// `Ok(false)` for a member whose access was revoked.
    fn is_active(&self, user_id: &str) -> impl Future<Output = Result<bool, AppError>> + Send;
}

/// `Forbidden` unless `user_id` is still an active member.
pub async fn ensure_active<M: MemberAccess>(members: &M, user_id: &str) -> Result<(), AppError> {
    if members.is_active(user_id).await? {
        Ok(())
    } else {
        Err(AppError::Forbidden)
    }
}

/// Test doubles shared by the use-case tests.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// Every id is an active member except "withdrawn"; "down" makes the check fail.
    pub struct Members;

    impl MemberAccess for Members {
        async fn is_active(&self, user_id: &str) -> Result<bool, AppError> {
            match user_id {
                "down" => Err(AppError::Unavailable("redis is down".into())),
                id => Ok(id != "withdrawn"),
            }
        }
    }
}
