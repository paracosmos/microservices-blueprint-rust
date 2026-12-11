//! Members whose unexpired access tokens board refuses: a withdrawn member
//! is listed until the last token issued before the withdrawal expires.
//!
//! Contract with board (`board_adapters::members`): the key is
//! [`KEY_PREFIX`] + member id, present means revoked.

use redis::AsyncCommands;
use redis::aio::ConnectionManager;

/// Shared with board, which only checks that the key exists.
pub const KEY_PREFIX: &str = "auth:deny:";

/// The revocation list in Redis.
#[derive(Clone)]
pub struct RedisRevokedMembers {
    conn: ConnectionManager,
    /// The access token lifetime: no token of the member outlives the entry.
    ttl_secs: u64,
}

impl RedisRevokedMembers {
    pub fn new(conn: ConnectionManager, ttl_secs: u64) -> Self {
        Self { conn, ttl_secs }
    }

    pub async fn revoke(&self, member_id: &str) -> Result<(), redis::RedisError> {
        let mut conn = self.conn.clone();
        conn.set_ex(format!("{KEY_PREFIX}{member_id}"), 1, self.ttl_secs)
            .await
    }

    pub async fn reinstate(&self, member_id: &str) -> Result<(), redis::RedisError> {
        let mut conn = self.conn.clone();
        conn.del(format!("{KEY_PREFIX}{member_id}")).await
    }
}

/// Integration tests against a real Redis. They run only when
/// `TEST_REDIS_URL` is set, like the session store tests.
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn revoke_lists_the_member_for_the_token_lifetime_and_reinstate_unlists() {
        let Ok(url) = std::env::var("TEST_REDIS_URL") else {
            return;
        };
        let mut conn = ConnectionManager::new(redis::Client::open(url).unwrap())
            .await
            .unwrap();
        let list = RedisRevokedMembers::new(conn.clone(), 60);
        let id = format!("m-{}", uuid::Uuid::now_v7());
        let key = format!("{KEY_PREFIX}{id}");

        list.revoke(&id).await.unwrap();
        let ttl: i64 = conn.ttl(&key).await.unwrap();
        assert!((1..=60).contains(&ttl));

        list.reinstate(&id).await.unwrap();
        let exists: bool = conn.exists(&key).await.unwrap();
        assert!(!exists);
    }
}
