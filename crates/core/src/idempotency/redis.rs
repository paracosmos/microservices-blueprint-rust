//! [`IdempotencyStore`] in Redis: one string key per idempotency key, each
//! with its ttl. Scripts keep every check-and-write atomic on any Redis
//! version. Redis must not evict keys (`maxmemory-policy noeviction`): an
//! evicted key would run a retry a second time.

use std::time::Duration;

use ::redis::Script;
use ::redis::aio::ConnectionManager;

use super::{IdempotencyStore, StoreError, StoreFuture};

const INSERT_OR_GET: &str = r"
local held = redis.call('GET', KEYS[1])
if held then return held end
redis.call('SET', KEYS[1], ARGV[1], 'PX', ARGV[2])
return false
";

const REPLACE: &str = r"
if redis.call('GET', KEYS[1]) == ARGV[1] then
  redis.call('SET', KEYS[1], ARGV[2], 'PX', ARGV[3])
  return 1
end
return 0
";

const REMOVE: &str = r"
if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('DEL', KEYS[1])
end
return 0
";

#[derive(Clone)]
pub struct RedisStore {
    conn: ConnectionManager,
}

impl RedisStore {
    pub fn new(conn: ConnectionManager) -> Self {
        Self { conn }
    }
}

fn millis(ttl: Duration) -> u64 {
    u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX).max(1)
}

fn err(e: ::redis::RedisError) -> StoreError {
    StoreError(e.to_string())
}

impl IdempotencyStore for RedisStore {
    fn insert_or_get<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        ttl: Duration,
    ) -> StoreFuture<'a, Option<String>> {
        let mut conn = self.conn.clone();
        Box::pin(async move {
            Script::new(INSERT_OR_GET)
                .key(key)
                .arg(value)
                .arg(millis(ttl))
                .invoke_async(&mut conn)
                .await
                .map_err(err)
        })
    }

    fn replace<'a>(
        &'a self,
        key: &'a str,
        expected: &'a str,
        value: &'a str,
        ttl: Duration,
    ) -> StoreFuture<'a, bool> {
        let mut conn = self.conn.clone();
        Box::pin(async move {
            let n: i64 = Script::new(REPLACE)
                .key(key)
                .arg(expected)
                .arg(value)
                .arg(millis(ttl))
                .invoke_async(&mut conn)
                .await
                .map_err(err)?;
            Ok(n == 1)
        })
    }

    fn remove<'a>(&'a self, key: &'a str, expected: &'a str) -> StoreFuture<'a, bool> {
        let mut conn = self.conn.clone();
        Box::pin(async move {
            let n: i64 = Script::new(REMOVE)
                .key(key)
                .arg(expected)
                .invoke_async(&mut conn)
                .await
                .map_err(err)?;
            Ok(n == 1)
        })
    }
}

/// Integration tests against a real Redis. They run only when
/// `TEST_REDIS_URL` is set.
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_key_is_taken_once_and_changes_only_from_the_expected_value() {
        let Ok(url) = std::env::var("TEST_REDIS_URL") else {
            return;
        };
        let conn = ConnectionManager::new(::redis::Client::open(url).unwrap())
            .await
            .unwrap();
        let store = RedisStore::new(conn);
        let key = format!("idem:test:{}", uuid::Uuid::now_v7());
        let ttl = Duration::from_secs(30);

        assert_eq!(store.insert_or_get(&key, "a", ttl).await.unwrap(), None);
        assert_eq!(
            store
                .insert_or_get(&key, "b", ttl)
                .await
                .unwrap()
                .as_deref(),
            Some("a")
        );
        assert!(!store.replace(&key, "b", "c", ttl).await.unwrap());
        assert!(store.replace(&key, "a", "c", ttl).await.unwrap());
        assert!(!store.remove(&key, "a").await.unwrap());
        assert!(store.remove(&key, "c").await.unwrap());
        assert_eq!(store.insert_or_get(&key, "d", ttl).await.unwrap(), None);
        assert!(store.remove(&key, "d").await.unwrap());
    }
}
