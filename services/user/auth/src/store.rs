//! Refresh tokens and sign-in throttling in Redis.
//!
//! A refresh token is 32 random bytes (base64url). Redis keeps only its
//! SHA-256, so a dump of Redis or traffic to it (the free Redis Cloud plan
//! has no TLS) reveals no usable token.
//!
//! Keys, all with the `auth:` prefix:
//!
//! | Key | Value | Lifetime |
//! | --- | --- | --- |
//! | `rt:<hash>` | `<member>\|<family>` for a live token | refresh TTL |
//! | `rt-used:<hash>` | the same, for a token already rotated | refresh TTL |
//! | `rt-grace:<hash>` | marker: the rotated token may still rotate | grace |
//! | `rt-family:<family>` | set of live token hashes | refresh TTL |
//! | `rt-member:<member>` | set of the member's families | refresh TTL |
//! | `signin-fail:<hash of email>` | attempts since the last success | throttle window |
//! | `pwchange-fail:<hash of member>` | password change attempts | throttle window |
//! | `link:<hash>` | a provider identity waiting for its member's sign-in | 10 minutes |
//! | `mfa-fail:<hash of member>` | one-time code attempts | throttle window |
//! | `mfa-challenge:<hash>` | a member between the first factor and the code | `auth.mfa.challenge_secs` |
//! | `reset-hold:<member>` | marker: no new way to sign in after a password reset | access TTL and a margin |
//! | `mfa-enroll:<member>` | a sealed TOTP secret waiting for its first code | `auth.mfa.enroll_secs` |
//!
//! A family is one sign-in session. Presenting a rotated token after the
//! grace window revokes the family (RFC 9700 section 4.14.2).
//!
//! The scripts build key names at run time, so they need a single Redis
//! node (Redis Cloud's default endpoint), not Redis Cluster.

use std::sync::LazyLock;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use redis::aio::ConnectionManager;
use redis::{RedisError, Script};
use sha2::{Digest, Sha256};

use crate::port::{
    IssuedToken, MfaChallenge, MfaStore, PendingLink, PendingLinks, RefreshError, RefreshTokens,
    Rotated, SignInMethodHold, SignInThrottle, StoreError, ThrottleKey,
};
use crate::token::{RefreshConfig, SignInConfig};

const PREFIX: &str = "auth:";

macro_rules! script {
    ($name:ident, $src:ident) => {
        fn $name() -> &'static Script {
            static S: LazyLock<Script> = LazyLock::new(|| Script::new($src));
            &S
        }
    };
}
script!(issue_script, ISSUE);
script!(rotate_script, ROTATE);
script!(revoke_script, REVOKE);
script!(attempt_script, ATTEMPT);
script!(revoke_member_script, REVOKE_MEMBER);

const ISSUE: &str = r"
local prefix, hash, value, family, ttl, member = ARGV[1], ARGV[2], ARGV[3], ARGV[4], ARGV[5], ARGV[6]
redis.call('SET', prefix .. 'rt:' .. hash, value, 'EX', ttl)
redis.call('SADD', prefix .. 'rt-family:' .. family, hash)
redis.call('EXPIRE', prefix .. 'rt-family:' .. family, ttl)
local families = prefix .. 'rt-member:' .. member
for _, old in ipairs(redis.call('SMEMBERS', families)) do
  if redis.call('EXISTS', prefix .. 'rt-family:' .. old) == 0 then
    redis.call('SREM', families, old)
  end
end
redis.call('SADD', families, family)
redis.call('EXPIRE', families, ttl)
return 1
";

const ROTATE: &str = r"
local prefix, old, new, ttl, grace = ARGV[1], ARGV[2], ARGV[3], ARGV[4], ARGV[5]
local function family_of(value)
  return string.sub(value, string.find(value, '|', 1, true) + 1)
end
local function member_of(value)
  return string.sub(value, 1, string.find(value, '|', 1, true) - 1)
end
local function successor(value)
  local family = prefix .. 'rt-family:' .. family_of(value)
  redis.call('SET', prefix .. 'rt:' .. new, value, 'EX', ttl)
  redis.call('SADD', family, new)
  redis.call('EXPIRE', family, ttl)
  local member = prefix .. 'rt-member:' .. member_of(value)
  redis.call('SADD', member, family_of(value))
  redis.call('EXPIRE', member, ttl)
  return {'ok', member_of(value)}
end

local live = redis.call('GET', prefix .. 'rt:' .. old)
if live then
  local family = prefix .. 'rt-family:' .. family_of(live)
  redis.call('DEL', prefix .. 'rt:' .. old)
  redis.call('SREM', family, old)
  redis.call('SET', prefix .. 'rt-used:' .. old, live, 'EX', ttl)
  redis.call('SET', prefix .. 'rt-grace:' .. old, '1', 'EX', grace)
  return successor(live)
end

local used = redis.call('GET', prefix .. 'rt-used:' .. old)
if not used then
  return {'invalid'}
end
local grace_left = redis.call('EXISTS', prefix .. 'rt-grace:' .. old) == 1
if grace_left and redis.call('EXISTS', prefix .. 'rt-family:' .. family_of(used)) == 1 then
  return successor(used)
end
if grace_left then
  return {'invalid'}
end
local family = prefix .. 'rt-family:' .. family_of(used)
for _, hash in ipairs(redis.call('SMEMBERS', family)) do
  redis.call('DEL', prefix .. 'rt:' .. hash)
end
redis.call('DEL', family)
redis.call('SREM', prefix .. 'rt-member:' .. member_of(used), family_of(used))
return {'reused'}
";

const REVOKE: &str = r"
local prefix, hash = ARGV[1], ARGV[2]
local value = redis.call('GET', prefix .. 'rt:' .. hash)
  or redis.call('GET', prefix .. 'rt-used:' .. hash)
if not value then
  return 0
end
local bar = string.find(value, '|', 1, true)
local family_id = string.sub(value, bar + 1)
local family = prefix .. 'rt-family:' .. family_id
for _, member in ipairs(redis.call('SMEMBERS', family)) do
  redis.call('DEL', prefix .. 'rt:' .. member)
end
redis.call('DEL', family)
redis.call('SREM', prefix .. 'rt-member:' .. string.sub(value, 1, bar - 1), family_id)
return 1
";

const REVOKE_MEMBER: &str = r"
local prefix, member = ARGV[1], ARGV[2]
local families = prefix .. 'rt-member:' .. member
for _, family in ipairs(redis.call('SMEMBERS', families)) do
  for _, hash in ipairs(redis.call('SMEMBERS', prefix .. 'rt-family:' .. family)) do
    redis.call('DEL', prefix .. 'rt:' .. hash)
  end
  redis.call('DEL', prefix .. 'rt-family:' .. family)
end
redis.call('DEL', families)
return 1
";

const ATTEMPT: &str = r"
local count = redis.call('INCR', KEYS[1])
if count == 1 then
  redis.call('EXPIRE', KEYS[1], ARGV[1])
end
if count > tonumber(ARGV[2]) then
  return math.max(redis.call('TTL', KEYS[1]), 1)
end
return 0
";

/// Refresh tokens and sign-in throttling on one Redis connection.
#[derive(Clone)]
pub struct RedisSessionStore {
    conn: ConnectionManager,
    refresh: RefreshConfig,
    sign_in: SignInConfig,
}

impl RedisSessionStore {
    pub fn new(conn: ConnectionManager, refresh: RefreshConfig, sign_in: SignInConfig) -> Self {
        Self {
            conn,
            refresh,
            sign_in,
        }
    }

    fn issued(&self, token: String) -> IssuedToken {
        IssuedToken {
            token,
            expires_in: self.refresh.ttl_secs,
        }
    }
}

/// A new opaque token and the hash Redis keeps for it.
fn new_token() -> Result<(String, String), getrandom::Error> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)?;
    let token = URL_SAFE_NO_PAD.encode(bytes);
    let hash = hash(&token);
    Ok((token, hash))
}

fn hash(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(value.as_bytes()))
}

fn unavailable(e: impl std::fmt::Display) -> RefreshError {
    RefreshError::Unavailable(e.to_string())
}

fn store_error(e: RedisError) -> StoreError {
    StoreError(e.to_string())
}

impl RefreshTokens for RedisSessionStore {
    async fn issue(&self, member_id: &str) -> Result<IssuedToken, RefreshError> {
        let (token, token_hash) = new_token().map_err(unavailable)?;
        let (family, _) = new_token().map_err(unavailable)?;
        let mut conn = self.conn.clone();
        let _: i64 = issue_script()
            .arg(PREFIX)
            .arg(&token_hash)
            .arg(format!("{member_id}|{family}"))
            .arg(&family)
            .arg(self.refresh.ttl_secs)
            .arg(member_id)
            .invoke_async(&mut conn)
            .await
            .map_err(unavailable)?;
        Ok(self.issued(token))
    }

    async fn rotate(&self, token: &str) -> Result<Rotated, RefreshError> {
        let (next, next_hash) = new_token().map_err(unavailable)?;
        let mut conn = self.conn.clone();
        let reply: Vec<String> = rotate_script()
            .arg(PREFIX)
            .arg(hash(token))
            .arg(&next_hash)
            .arg(self.refresh.ttl_secs)
            .arg(self.refresh.grace_secs.max(1))
            .invoke_async(&mut conn)
            .await
            .map_err(unavailable)?;
        match reply.as_slice() {
            [ok, member_id] if ok == "ok" => Ok(Rotated {
                member_id: member_id.clone(),
                refresh: self.issued(next),
            }),
            [reused] if reused == "reused" => Err(RefreshError::Reused),
            _ => Err(RefreshError::Invalid),
        }
    }

    async fn revoke(&self, token: &str) -> Result<(), RefreshError> {
        let mut conn = self.conn.clone();
        let _: i64 = revoke_script()
            .arg(PREFIX)
            .arg(hash(token))
            .invoke_async(&mut conn)
            .await
            .map_err(unavailable)?;
        Ok(())
    }

    async fn revoke_member(&self, member_id: &str) -> Result<(), RefreshError> {
        let mut conn = self.conn.clone();
        let _: i64 = revoke_member_script()
            .arg(PREFIX)
            .arg(member_id)
            .invoke_async(&mut conn)
            .await
            .map_err(unavailable)?;
        Ok(())
    }
}

fn failure_key(key: ThrottleKey<'_>) -> String {
    match key {
        ThrottleKey::SignIn(email) => {
            format!("{PREFIX}signin-fail:{}", hash(&email.trim().to_lowercase()))
        }
        ThrottleKey::PasswordChange(member) => format!("{PREFIX}pwchange-fail:{}", hash(member)),
        ThrottleKey::Mfa(member) => format!("{PREFIX}mfa-fail:{}", hash(member)),
    }
}

impl SignInMethodHold for RedisSessionStore {
    async fn held(&self, member_id: &str) -> Result<Option<u64>, StoreError> {
        let mut conn = self.conn.clone();
        // Milliseconds, so the last second still counts; negative when the key is absent.
        let left: i64 = redis::cmd("PTTL")
            .arg(blueprint_core::revocation::reset_hold_key(member_id))
            .query_async(&mut conn)
            .await
            .map_err(store_error)?;
        Ok(u64::try_from(left).ok().map(|ms| ms.div_ceil(1000).max(1)))
    }
}

impl SignInThrottle for RedisSessionStore {
    async fn attempt(&self, key: ThrottleKey<'_>) -> Result<Option<u64>, StoreError> {
        let mut conn = self.conn.clone();
        let wait: u64 = attempt_script()
            .key(failure_key(key))
            .arg(self.sign_in.window_secs)
            .arg(self.sign_in.max_failures)
            .invoke_async(&mut conn)
            .await
            .map_err(store_error)?;
        Ok((wait > 0).then_some(wait))
    }

    async fn reset(&self, key: ThrottleKey<'_>) -> Result<(), StoreError> {
        let mut conn = self.conn.clone();
        let _: i64 = redis::cmd("DEL")
            .arg(failure_key(key))
            .query_async(&mut conn)
            .await
            .map_err(store_error)?;
        Ok(())
    }
}

/// How long a pending link waits for its member to sign in.
pub const PENDING_LINK_SECS: u64 = 600;

impl PendingLinks for RedisSessionStore {
    async fn save(&self, link: &PendingLink) -> Result<String, StoreError> {
        let (token, token_hash) = new_token().map_err(|e| StoreError(e.to_string()))?;
        let value = serde_json::to_string(link).map_err(|e| StoreError(e.to_string()))?;
        let mut conn = self.conn.clone();
        let _: () = redis::cmd("SET")
            .arg(format!("{PREFIX}link:{token_hash}"))
            .arg(value)
            .arg("EX")
            .arg(PENDING_LINK_SECS)
            .query_async(&mut conn)
            .await
            .map_err(store_error)?;
        Ok(token)
    }

    async fn take(&self, token: &str) -> Result<Option<PendingLink>, StoreError> {
        let mut conn = self.conn.clone();
        // GETDEL: one use only, even for two requests at once.
        let value: Option<String> = redis::cmd("GETDEL")
            .arg(format!("{PREFIX}link:{}", hash(token)))
            .query_async(&mut conn)
            .await
            .map_err(store_error)?;
        Ok(value.and_then(|v| serde_json::from_str(&v).ok()))
    }
}

fn err(e: impl std::fmt::Display) -> StoreError {
    StoreError(e.to_string())
}

impl MfaStore for RedisSessionStore {
    async fn save_challenge(
        &self,
        challenge: &MfaChallenge,
        ttl_secs: u64,
    ) -> Result<String, StoreError> {
        let (token, token_hash) = new_token().map_err(err)?;
        let value = serde_json::to_string(challenge).map_err(err)?;
        let mut conn = self.conn.clone();
        let _: () = redis::cmd("SET")
            .arg(format!("{PREFIX}mfa-challenge:{token_hash}"))
            .arg(value)
            .arg("EX")
            .arg(ttl_secs.max(1))
            .query_async(&mut conn)
            .await
            .map_err(store_error)?;
        Ok(token)
    }

    async fn challenge(&self, token: &str) -> Result<Option<MfaChallenge>, StoreError> {
        let mut conn = self.conn.clone();
        let value: Option<String> = redis::cmd("GET")
            .arg(format!("{PREFIX}mfa-challenge:{}", hash(token)))
            .query_async(&mut conn)
            .await
            .map_err(store_error)?;
        Ok(value.and_then(|v| serde_json::from_str(&v).ok()))
    }

    async fn end_challenge(&self, token: &str) -> Result<bool, StoreError> {
        let mut conn = self.conn.clone();
        let removed: i64 = redis::cmd("DEL")
            .arg(format!("{PREFIX}mfa-challenge:{}", hash(token)))
            .query_async(&mut conn)
            .await
            .map_err(store_error)?;
        Ok(removed == 1)
    }

    async fn save_enrollment(
        &self,
        member_id: &str,
        sealed: &str,
        ttl_secs: u64,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn.clone();
        let _: () = redis::cmd("SET")
            .arg(format!("{PREFIX}mfa-enroll:{member_id}"))
            .arg(sealed)
            .arg("EX")
            .arg(ttl_secs.max(1))
            .query_async(&mut conn)
            .await
            .map_err(store_error)?;
        Ok(())
    }

    async fn enrollment(&self, member_id: &str) -> Result<Option<String>, StoreError> {
        let mut conn = self.conn.clone();
        redis::cmd("GET")
            .arg(format!("{PREFIX}mfa-enroll:{member_id}"))
            .query_async(&mut conn)
            .await
            .map_err(store_error)
    }

    async fn end_enrollment(&self, member_id: &str) -> Result<(), StoreError> {
        let mut conn = self.conn.clone();
        let _: i64 = redis::cmd("DEL")
            .arg(format!("{PREFIX}mfa-enroll:{member_id}"))
            .query_async(&mut conn)
            .await
            .map_err(store_error)?;
        Ok(())
    }
}

/// Integration tests against a real Redis. They run only when
/// `TEST_REDIS_URL` is set, like the Redis Streams tests.
#[cfg(test)]
mod tests {
    use super::*;

    async fn store(grace_secs: u64) -> Option<RedisSessionStore> {
        let url = std::env::var("TEST_REDIS_URL").ok()?;
        let client = redis::Client::open(url).unwrap();
        let conn = ConnectionManager::new(client).await.unwrap();
        Some(RedisSessionStore::new(
            conn,
            RefreshConfig {
                ttl_secs: 60,
                grace_secs,
            },
            SignInConfig {
                max_failures: 3,
                window_secs: 60,
            },
        ))
    }

    #[test]
    fn tokens_are_long_random_and_only_hashes_are_kept() {
        let (a, ha) = new_token().unwrap();
        let (b, _) = new_token().unwrap();
        assert_eq!(a.len(), 43);
        assert_ne!(a, b);
        assert_eq!(ha, hash(&a));
        assert_ne!(ha, a);
    }

    #[tokio::test]
    async fn a_member_is_held_for_as_long_as_the_key_lives() {
        let Some(store) = store(1).await else { return };
        let member = format!("m-{}", new_token().unwrap().0);
        assert_eq!(store.held(&member).await.unwrap(), None);
        let key = blueprint_core::revocation::reset_hold_key(&member);
        let _: () = redis::cmd("SET")
            .arg(&key)
            .arg(1)
            .arg("PX")
            .arg(900)
            .query_async(&mut store.conn.clone())
            .await
            .unwrap();
        assert_eq!(store.held(&member).await.unwrap(), Some(1));
        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
        assert_eq!(store.held(&member).await.unwrap(), None);
    }

    #[tokio::test]
    async fn rotation_spends_the_old_token() {
        let Some(store) = store(1).await else { return };
        let first = store.issue("m-1").await.unwrap();
        let second = store.rotate(&first.token).await.unwrap();
        assert_eq!(second.member_id, "m-1");
        assert_ne!(second.refresh.token, first.token);
        let third = store.rotate(&second.refresh.token).await.unwrap();
        assert_eq!(third.member_id, "m-1");
        assert!(matches!(
            store.rotate("never-issued").await,
            Err(RefreshError::Invalid)
        ));
    }

    #[tokio::test]
    async fn reuse_after_the_grace_window_revokes_the_family() {
        let Some(store) = store(1).await else { return };
        let first = store.issue("m-1").await.unwrap();
        let second = store.rotate(&first.token).await.unwrap();

        // Two requests that refresh at the same moment both succeed.
        let sibling = store.rotate(&first.token).await.unwrap();
        assert_eq!(sibling.member_id, "m-1");

        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        assert!(matches!(
            store.rotate(&first.token).await,
            Err(RefreshError::Reused)
        ));
        for live in [second.refresh.token, sibling.refresh.token] {
            assert!(matches!(
                store.rotate(&live).await,
                Err(RefreshError::Invalid)
            ));
        }
    }

    #[tokio::test]
    async fn revoke_member_ends_every_session_of_that_member_only() {
        let Some(store) = store(1).await else { return };
        let member = format!("m-pw-{}", new_token().unwrap().1);
        let first = store.issue(&member).await.unwrap();
        let rotated = store.rotate(&first.token).await.unwrap();
        let laptop = store.issue(&member).await.unwrap();
        let someone_else = store.issue("m-other").await.unwrap();

        store.revoke_member(&member).await.unwrap();
        for token in [rotated.refresh.token, laptop.token] {
            assert!(matches!(
                store.rotate(&token).await,
                Err(RefreshError::Invalid)
            ));
        }
        assert!(store.rotate(&someone_else.token).await.is_ok());
        store.revoke_member("never-signed-in").await.unwrap();
    }

    #[tokio::test]
    async fn a_family_from_before_the_member_index_is_indexed_when_it_rotates() {
        let Some(store) = store(1).await else { return };
        let member = format!("m-old-{}", new_token().unwrap().1);
        let old = store.issue(&member).await.unwrap();
        let mut conn = store.conn.clone();
        let _: i64 = redis::cmd("DEL")
            .arg(format!("{PREFIX}rt-member:{member}"))
            .query_async(&mut conn)
            .await
            .unwrap();
        let rotated = store.rotate(&old.token).await.unwrap();

        store.revoke_member(&member).await.unwrap();
        assert!(matches!(
            store.rotate(&rotated.refresh.token).await,
            Err(RefreshError::Invalid)
        ));
    }

    #[tokio::test]
    async fn revoke_ends_the_session_from_any_of_its_tokens() {
        let Some(store) = store(1).await else { return };
        let first = store.issue("m-1").await.unwrap();
        let second = store.rotate(&first.token).await.unwrap();
        let other = store.issue("m-1").await.unwrap();

        store.revoke(&first.token).await.unwrap();
        assert!(matches!(
            store.rotate(&second.refresh.token).await,
            Err(RefreshError::Invalid)
        ));
        assert!(store.rotate(&other.token).await.is_ok(), "other session");
        store.revoke("never-issued").await.unwrap();
    }

    #[tokio::test]
    async fn attempts_over_the_limit_lock_the_email_until_reset() {
        let Some(store) = store(1).await else { return };
        let email = format!("{}@example.com", uuid::Uuid::now_v7());
        for _ in 0..3 {
            assert_eq!(
                store.attempt(ThrottleKey::SignIn(&email)).await.unwrap(),
                None
            );
        }
        let wait = store
            .attempt(ThrottleKey::SignIn(&email.to_uppercase()))
            .await
            .unwrap()
            .unwrap();
        assert!((1..=60).contains(&wait));

        store.reset(ThrottleKey::SignIn(&email)).await.unwrap();
        assert_eq!(
            store.attempt(ThrottleKey::SignIn(&email)).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_revoked_session_cannot_come_back_through_the_grace_window() {
        let Some(store) = store(30).await else { return };
        let first = store.issue("m-1").await.unwrap();
        let second = store.rotate(&first.token).await.unwrap();
        store.revoke(&second.refresh.token).await.unwrap();
        assert!(matches!(
            store.rotate(&first.token).await,
            Err(RefreshError::Invalid)
        ));
    }

    #[tokio::test]
    async fn mfa_challenges_and_enrollments_expire() {
        let Some(store) = store(1).await else { return };
        let member = format!("m-mfa-{}", new_token().unwrap().1);
        let challenge = MfaChallenge {
            member_id: member.clone(),
            link_token: Some("lt".into()),
        };
        let token = store.save_challenge(&challenge, 60).await.unwrap();
        assert_eq!(
            store.challenge(&token).await.unwrap(),
            Some(challenge.clone())
        );
        assert_eq!(
            store.challenge(&token).await.unwrap(),
            Some(challenge),
            "kept"
        );
        assert!(store.end_challenge(&token).await.unwrap());
        assert!(!store.end_challenge(&token).await.unwrap(), "one winner");
        assert_eq!(store.challenge(&token).await.unwrap(), None);

        store
            .save_enrollment(&member, "sealed-1", 60)
            .await
            .unwrap();
        store
            .save_enrollment(&member, "sealed-2", 60)
            .await
            .unwrap();
        assert_eq!(
            store.enrollment(&member).await.unwrap().as_deref(),
            Some("sealed-2")
        );
        store.end_enrollment(&member).await.unwrap();
        assert_eq!(store.enrollment(&member).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_pending_link_is_taken_once() {
        let Some(store) = store(1).await else { return };
        let link = PendingLink {
            member_id: "m-1".into(),
            provider: "GOOGLE".into(),
            subject: "g-1".into(),
            email: "lee@example.com".into(),
            picture: Some("https://lh3.googleusercontent.com/a/1".into()),
        };
        let token = store.save(&link).await.unwrap();
        assert_eq!(store.take(&token).await.unwrap(), Some(link));
        assert_eq!(store.take(&token).await.unwrap(), None);
        assert_eq!(store.take("unknown").await.unwrap(), None);
    }
}
