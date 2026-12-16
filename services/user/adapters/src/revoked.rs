//! Members whose unexpired access tokens board refuses: a withdrawn member
//! is listed until the last token issued before the withdrawal expires.
//!
//! The key format and lifetime are [`blueprint_core::revocation`], which
//! board reads.

use std::sync::LazyLock;

use blueprint_core::revocation;
use redis::aio::ConnectionManager;
use redis::{AsyncCommands, Script};

/// Deletes the lock only while it still holds the caller's token.
static UNLOCK: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        "if redis.call('GET', KEYS[1]) == ARGV[1] then return redis.call('DEL', KEYS[1]) end return 0",
    )
});

/// The revocation list in Redis.
#[derive(Clone)]
pub struct RedisRevokedMembers {
    conn: ConnectionManager,
    /// No access token of the member outlives the entry.
    ttl_secs: u64,
}

impl RedisRevokedMembers {
    /// `access_ttl_secs` is the access token lifetime; the entry lasts longer.
    pub fn new(conn: ConnectionManager, access_ttl_secs: u64) -> Self {
        Self {
            conn,
            ttl_secs: revocation::ttl_secs(access_ttl_secs),
        }
    }

    pub async fn revoke(&self, member_id: &str) -> Result<(), redis::RedisError> {
        let mut conn = self.conn.clone();
        conn.set_ex(revocation::key(member_id), 1, self.ttl_secs)
            .await
    }

    pub async fn reinstate(&self, member_id: &str) -> Result<(), redis::RedisError> {
        let mut conn = self.conn.clone();
        conn.del(revocation::key(member_id)).await
    }

    /// Keeps the member from adding a way to sign in until every access token
    /// issued so far has expired.
    pub async fn hold_sign_in_methods(&self, member_id: &str) -> Result<(), redis::RedisError> {
        let mut conn = self.conn.clone();
        conn.set_ex(revocation::reset_hold_key(member_id), 1, self.ttl_secs)
            .await
    }

    /// Takes the member's account lock; `None` while someone else holds it.
    pub async fn lock(&self, member_id: &str) -> Result<Option<String>, redis::RedisError> {
        let token = uuid::Uuid::now_v7().to_string();
        let mut conn = self.conn.clone();
        let taken: bool = redis::cmd("SET")
            .arg(revocation::lock_key(member_id))
            .arg(&token)
            .arg("NX")
            .arg("EX")
            .arg(revocation::LOCK_TTL_SECS)
            .query_async::<Option<String>>(&mut conn)
            .await?
            .is_some();
        Ok(taken.then_some(token))
    }

    /// Releases a lock taken with [`RedisRevokedMembers::lock`].
    pub async fn unlock(&self, member_id: &str, token: &str) -> Result<(), redis::RedisError> {
        let mut conn = self.conn.clone();
        UNLOCK
            .key(revocation::lock_key(member_id))
            .arg(token)
            .invoke_async::<i64>(&mut conn)
            .await
            .map(|_| ())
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
        let key = revocation::key(&id);

        list.revoke(&id).await.unwrap();
        let ttl: i64 = conn.ttl(&key).await.unwrap();
        assert!(ttl > 60 && ttl <= 60 + revocation::TTL_MARGIN_SECS as i64);

        list.hold_sign_in_methods(&id).await.unwrap();
        let ttl: i64 = conn.ttl(revocation::reset_hold_key(&id)).await.unwrap();
        assert!(ttl > 60 && ttl <= 60 + revocation::TTL_MARGIN_SECS as i64);

        list.reinstate(&id).await.unwrap();
        let exists: bool = conn.exists(&key).await.unwrap();
        assert!(!exists);
    }

    #[tokio::test]
    async fn the_lock_has_one_holder_and_only_its_token_releases_it() {
        let Ok(url) = std::env::var("TEST_REDIS_URL") else {
            return;
        };
        let conn = ConnectionManager::new(redis::Client::open(url).unwrap())
            .await
            .unwrap();
        let list = RedisRevokedMembers::new(conn, 60);
        let id = format!("m-{}", uuid::Uuid::now_v7());

        let token = list.lock(&id).await.unwrap().expect("free lock");
        assert!(list.lock(&id).await.unwrap().is_none(), "held");
        list.unlock(&id, "someone else").await.unwrap();
        assert!(list.lock(&id).await.unwrap().is_none(), "still held");
        list.unlock(&id, &token).await.unwrap();
        let again = list.lock(&id).await.unwrap().expect("released");
        list.unlock(&id, &again).await.unwrap();
    }
}
