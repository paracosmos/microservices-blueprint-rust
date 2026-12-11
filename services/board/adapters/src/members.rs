//! Member checks against the revocation list user keeps in Redis.
//!
//! Contract with user (`user_adapters::revoked`): the key is [`KEY_PREFIX`]
//! + member id, present while a withdrawn member's access tokens are valid.

use board_application::{AppError, MemberAccess};
use redis::AsyncCommands;
use redis::aio::ConnectionManager;

/// Shared with user, which writes the entries.
pub const KEY_PREFIX: &str = "auth:deny:";

/// One `EXISTS` per write.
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
            .exists(format!("{KEY_PREFIX}{user_id}"))
            .await
            .map_err(|e| AppError::Unavailable(format!("revocation list: {e}")))?;
        Ok(!revoked)
    }
}

/// Test doubles.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// Every id except "withdrawn" is an active member.
    pub struct Members;

    impl MemberAccess for Members {
        async fn is_active(&self, user_id: &str) -> Result<bool, AppError> {
            Ok(user_id != "withdrawn")
        }
    }
}

/// Integration tests against a real Redis. They run only when
/// `TEST_REDIS_URL` is set.
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_listed_member_is_inactive_and_an_unlisted_one_active() {
        let Ok(url) = std::env::var("TEST_REDIS_URL") else {
            return;
        };
        let mut conn = ConnectionManager::new(redis::Client::open(url).unwrap())
            .await
            .unwrap();
        let access = RedisMemberAccess::new(conn.clone());
        let id = format!("m-{}", uuid::Uuid::now_v7());

        assert!(access.is_active(&id).await.unwrap());
        let _: () = conn
            .set_ex(format!("{KEY_PREFIX}{id}"), 1, 60)
            .await
            .unwrap();
        assert!(!access.is_active(&id).await.unwrap());
    }
}
