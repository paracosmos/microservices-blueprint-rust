//! Member checks against the revocation list user keeps in Redis.
//!
//! The key format is [`blueprint_core::revocation`], which user writes.

use blueprint_core::revocation;
use redis::AsyncCommands;
use redis::aio::ConnectionManager;
use tmplsvc_application::{AppError, MemberAccess};

/// [`MemberAccess`] from the revocation list; `Unavailable` when Redis
/// does not answer.
#[derive(Clone)]
pub struct RedisMemberAccess {
    conn: ConnectionManager,
}

impl RedisMemberAccess {
    pub fn new(conn: ConnectionManager) -> Self {
        Self { conn }
    }
}

impl MemberAccess for RedisMemberAccess {
    #[tracing::instrument(name = "redis EXISTS revoked member", skip_all)]
    async fn is_active(&self, user_id: &str) -> Result<bool, AppError> {
        let mut conn = self.conn.clone();
        let revoked: bool = conn
            .exists(revocation::key(user_id))
            .await
            .map_err(|e| AppError::Unavailable(format!("revocation list: {e}")))?;
        Ok(!revoked)
    }
}

/// Test doubles.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// Every id is an active member except "withdrawn"; "down" makes the check fail.
    #[derive(Clone)]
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
