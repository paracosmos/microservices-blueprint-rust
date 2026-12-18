//! Mailed one-time codes in Redis: account recovery and password reset.
//!
//! Keys hold the SHA-256 of the email, so Redis never stores the address.
//! The `{...}` hash tag keeps one email's keys in one Redis Cluster slot. A
//! password reset uses the prefix `pwreset` in place of `recovery`.
//!
//! | Key | Value | Lifetime |
//! | --- | --- | --- |
//! | `recovery:{<hash of email>}:code` | SHA-256 of the live code | `recovery.ttl_secs` |
//! | `recovery:{<hash of email>}:attempts` | checks counted; at the limit no code is issued | at least as long as the code |
//! | `recovery:{<hash of email>}:sent` | marker: a code was just issued | `recovery.cooldown_secs` |

use std::sync::LazyLock;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use redis::Script;
use redis::aio::ConnectionManager;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use user_application::{InfraError, RecoveryCodes};
use user_domain::Email;

/// Crockford Base32 without I, L, O and U. 32 divides 256, so a random
/// byte picks a letter without bias.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Shortest code allowed: 6 letters are 30 bits.
const MIN_CODE_LENGTH: usize = 6;
const MAX_CODE_LENGTH: usize = 32;

#[derive(Debug, Clone, Deserialize)]
pub struct RecoveryConfig {
    pub code_length: usize,
    pub ttl_secs: u64,
    pub max_attempts: u64,
    /// A new code for the same email is refused this long after the last.
    pub cooldown_secs: u64,
}

impl RecoveryConfig {
    /// Rejects values that would make codes guessable or recovery impossible.
    pub fn validate(&self) -> Result<(), String> {
        if !(MIN_CODE_LENGTH..=MAX_CODE_LENGTH).contains(&self.code_length) {
            return Err(format!(
                "recovery.code_length must be {MIN_CODE_LENGTH} to {MAX_CODE_LENGTH}"
            ));
        }
        if self.ttl_secs == 0 || self.max_attempts == 0 {
            return Err("recovery.ttl_secs and recovery.max_attempts must be positive".into());
        }
        if self.cooldown_secs == 0 || self.cooldown_secs >= self.ttl_secs {
            return Err(
                "recovery.cooldown_secs must be 1 or more and shorter than recovery.ttl_secs"
                    .into(),
            );
        }
        Ok(())
    }
}

const ISSUE: &str = r"
if tonumber(redis.call('GET', KEYS[2]) or '0') >= tonumber(ARGV[4]) then
  return 0
end
if not redis.call('SET', KEYS[3], '1', 'NX', 'EX', ARGV[3]) then
  return 0
end
redis.call('SET', KEYS[1], ARGV[1], 'EX', ARGV[2])
if redis.call('TTL', KEYS[2]) < tonumber(ARGV[2]) then
  redis.call('EXPIRE', KEYS[2], ARGV[2])
end
return 1
";

const CHECK: &str = r"
local stored = redis.call('GET', KEYS[1])
if not stored then
  return 0
end
local attempts = redis.call('INCR', KEYS[2])
if redis.call('TTL', KEYS[2]) < 0 then
  redis.call('EXPIRE', KEYS[2], ARGV[2])
end
if attempts > tonumber(ARGV[3]) then
  redis.call('DEL', KEYS[1])
  return 0
end
if stored == ARGV[1] then
  return 1
end
return 0
";

const CONSUME: &str = r"
if redis.call('GET', KEYS[1]) == ARGV[1] then
  redis.call('DEL', KEYS[1], KEYS[2])
  return 1
end
return 0
";

fn consume_script() -> &'static Script {
    static S: LazyLock<Script> = LazyLock::new(|| Script::new(CONSUME));
    &S
}

fn issue_script() -> &'static Script {
    static S: LazyLock<Script> = LazyLock::new(|| Script::new(ISSUE));
    &S
}

fn check_script() -> &'static Script {
    static S: LazyLock<Script> = LazyLock::new(|| Script::new(CHECK));
    &S
}

/// What a code is for; a code of one purpose never passes for the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodePurpose {
    Recovery,
    PasswordReset,
    LocalLink,
}

impl CodePurpose {
    fn prefix(self) -> &'static str {
        match self {
            Self::Recovery => "recovery",
            Self::PasswordReset => "pwreset",
            Self::LocalLink => "pwlink",
        }
    }
}

#[derive(Clone)]
pub struct RedisRecoveryCodes {
    conn: ConnectionManager,
    cfg: RecoveryConfig,
    purpose: CodePurpose,
}

impl RedisRecoveryCodes {
    pub fn new(conn: ConnectionManager, cfg: RecoveryConfig, purpose: CodePurpose) -> Self {
        Self { conn, cfg, purpose }
    }

    fn keys(&self, email: &Email) -> Keys {
        let id = hash(email.as_str());
        let prefix = self.purpose.prefix();
        Keys {
            code: format!("{prefix}:{{{id}}}:code"),
            attempts: format!("{prefix}:{{{id}}}:attempts"),
            sent: format!("{prefix}:{{{id}}}:sent"),
        }
    }
}

fn hash(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(value.as_bytes()))
}

struct Keys {
    code: String,
    attempts: String,
    sent: String,
}

fn new_code(length: usize) -> Result<String, InfraError> {
    let mut bytes = vec![0u8; length];
    getrandom::fill(&mut bytes).map_err(|e| InfraError(e.to_string()))?;
    Ok(bytes
        .iter()
        .map(|b| char::from(ALPHABET[usize::from(*b) % ALPHABET.len()]))
        .collect())
}

fn redis_error(e: redis::RedisError) -> InfraError {
    InfraError(format!("recovery codes: {e}"))
}

impl RecoveryCodes for RedisRecoveryCodes {
    async fn issue(&self, email: &Email) -> Result<Option<String>, InfraError> {
        let code = new_code(self.cfg.code_length)?;
        let k = self.keys(email);
        let mut conn = self.conn.clone();
        let issued: i64 = issue_script()
            .key(k.code)
            .key(k.attempts)
            .key(k.sent)
            .arg(hash(&code))
            .arg(self.cfg.ttl_secs)
            .arg(self.cfg.cooldown_secs)
            .arg(self.cfg.max_attempts)
            .invoke_async(&mut conn)
            .await
            .map_err(redis_error)?;
        Ok((issued == 1).then_some(code))
    }

    async fn check(&self, email: &Email, code: &str) -> Result<bool, InfraError> {
        let k = self.keys(email);
        let mut conn = self.conn.clone();
        let ok: i64 = check_script()
            .key(k.code)
            .key(k.attempts)
            .arg(hash(code))
            .arg(self.cfg.ttl_secs)
            .arg(self.cfg.max_attempts)
            .invoke_async(&mut conn)
            .await
            .map_err(redis_error)?;
        Ok(ok == 1)
    }

    async fn consume(&self, email: &Email, code: &str) -> Result<bool, InfraError> {
        let k = self.keys(email);
        let mut conn = self.conn.clone();
        let spent: i64 = consume_script()
            .key(k.code)
            .key(k.attempts)
            .arg(hash(code))
            .invoke_async(&mut conn)
            .await
            .map_err(redis_error)?;
        Ok(spent == 1)
    }

    async fn clear(&self, email: &Email) -> Result<(), InfraError> {
        let k = self.keys(email);
        let mut conn = self.conn.clone();
        let _: i64 = redis::cmd("DEL")
            .arg(k.code)
            .arg(k.attempts)
            .query_async(&mut conn)
            .await
            .map_err(redis_error)?;
        Ok(())
    }
}

/// Integration tests against a real Redis; they run only when
/// `TEST_REDIS_URL` is set.
#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(ttl_secs: u64, max_attempts: u64, cooldown_secs: u64) -> RecoveryConfig {
        RecoveryConfig {
            code_length: 8,
            ttl_secs,
            max_attempts,
            cooldown_secs,
        }
    }

    #[test]
    fn codes_use_the_alphabet_and_length() {
        let code = new_code(8).unwrap();
        assert_eq!(code.len(), 8);
        assert!(code.bytes().all(|b| ALPHABET.contains(&b)));
        assert_ne!(code, new_code(8).unwrap());
    }

    #[test]
    fn settings_that_weaken_or_break_recovery_are_rejected() {
        assert!(cfg(600, 5, 60).validate().is_ok());
        for bad in [
            RecoveryConfig {
                code_length: 0,
                ..cfg(600, 5, 60)
            },
            cfg(0, 5, 0),
            cfg(600, 0, 60),
            cfg(60, 5, 60),
            cfg(600, 5, 0),
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }

    async fn codes(cfg: RecoveryConfig) -> Option<RedisRecoveryCodes> {
        let url = std::env::var("TEST_REDIS_URL").ok()?;
        let conn = ConnectionManager::new(redis::Client::open(url).unwrap())
            .await
            .unwrap();
        Some(RedisRecoveryCodes::new(conn, cfg, CodePurpose::Recovery))
    }

    fn email() -> Email {
        Email::parse(&format!("r-{}@example.com", uuid::Uuid::now_v7())).unwrap()
    }

    async fn ttl(codes: &RedisRecoveryCodes, key: &str) -> i64 {
        let mut conn = codes.conn.clone();
        redis::cmd("TTL")
            .arg(key)
            .query_async(&mut conn)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_code_works_until_cleared_and_only_its_hash_is_kept() {
        let Some(codes) = codes(cfg(60, 5, 1)).await else {
            return;
        };
        let email = email();
        assert!(!codes.check(&email, "NOCODE00").await.unwrap());
        let code = codes.issue(&email).await.unwrap().unwrap();
        let mut conn = codes.conn.clone();
        let stored: String = redis::cmd("GET")
            .arg(codes.keys(&email).code)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(stored, hash(&code));
        assert!(!codes.check(&email, "WRONG000").await.unwrap());
        assert!(codes.check(&email, &code).await.unwrap());
        codes.clear(&email).await.unwrap();
        assert!(!codes.check(&email, &code).await.unwrap());
    }

    #[tokio::test]
    async fn a_code_is_consumed_once_and_only_for_its_purpose() {
        let Some(recovery) = codes(cfg(60, 5, 1)).await else {
            return;
        };
        let reset = RedisRecoveryCodes {
            purpose: CodePurpose::PasswordReset,
            ..recovery.clone()
        };
        let email = email();
        let other = recovery.issue(&email).await.unwrap().unwrap();
        assert!(!reset.check(&email, &other).await.unwrap());
        let old = reset.issue(&email).await.unwrap().unwrap();
        assert!(
            reset.keys(&email).code.starts_with("pwreset:{"),
            "its own keys"
        );
        assert!(!reset.consume(&email, &other).await.unwrap());

        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let code = reset.issue(&email).await.unwrap().unwrap();
        assert!(
            !reset.consume(&email, &old).await.unwrap(),
            "a replaced code is not spent"
        );
        assert!(reset.check(&email, &code).await.unwrap());
        assert!(reset.consume(&email, &code).await.unwrap());
        assert!(!reset.consume(&email, &code).await.unwrap(), "once");
        assert!(!reset.check(&email, &code).await.unwrap());
        assert!(
            recovery.check(&email, &other).await.unwrap(),
            "the recovery code is untouched"
        );
        recovery.clear(&email).await.unwrap();
    }

    #[tokio::test]
    async fn a_new_code_waits_for_the_cooldown_and_keeps_the_attempts() {
        let Some(codes) = codes(cfg(60, 2, 1)).await else {
            return;
        };
        let email = email();
        let code = codes.issue(&email).await.unwrap().unwrap();
        assert_eq!(
            codes.issue(&email).await.unwrap(),
            None,
            "too soon for another code"
        );
        assert!(!codes.check(&email, "WRONG000").await.unwrap());
        assert!(!codes.check(&email, "WRONG000").await.unwrap());
        assert!(!codes.check(&email, &code).await.unwrap(), "third check");
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        assert_eq!(
            codes.issue(&email).await.unwrap(),
            None,
            "no code is mailed while the attempts are used up"
        );

        codes.clear(&email).await.unwrap();
    }

    #[tokio::test]
    async fn a_new_code_keeps_the_attempt_count_alive() {
        let Some(codes) = codes(cfg(60, 2, 1)).await else {
            return;
        };
        let email = email();
        codes.issue(&email).await.unwrap().unwrap();
        assert!(!codes.check(&email, "WRONG000").await.unwrap());
        // Age the count, as if its window were about to end.
        let mut conn = codes.conn.clone();
        let _: i64 = redis::cmd("EXPIRE")
            .arg(codes.keys(&email).attempts)
            .arg(2)
            .query_async(&mut conn)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let again = codes.issue(&email).await.unwrap().unwrap();
        assert!(
            ttl(&codes, &codes.keys(&email).attempts).await > 2,
            "the count lives as long as the new code"
        );
        assert!(!codes.check(&email, "WRONG000").await.unwrap());
        assert!(
            !codes.check(&email, &again).await.unwrap(),
            "a new code does not grant new attempts"
        );
        codes.clear(&email).await.unwrap();
    }
}
