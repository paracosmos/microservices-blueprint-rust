//! Email verification tokens and the mail limits in Redis. The Kotlin
//! repository uses the same keys and values.
//!
//! | Key | Value | Lifetime |
//! | --- | --- | --- |
//! | `emailverify:token:<hash of token>` | member id | 24 hours |
//! | `emailverify:sent:<member id>` | marker: a mail was just issued | 60 seconds |
//! | `emailverify:count:<member id>:<YYYYMMDD>` | mails issued that day (UTC) | 2 days |
//! | `emailverify:total:<YYYYMMDD>` | the same, for every member | 2 days |

use std::sync::LazyLock;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use redis::aio::ConnectionManager;
use redis::{AsyncCommands, Script};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, Time};
use user_application::{InfraError, TokenIssue, VerificationTokens};

const TOKEN_BYTES: usize = 32;
const TOKEN_TTL_SECS: u64 = 86_400;
const COOLDOWN_SECS: u64 = 60;
const COUNT_TTL_SECS: u64 = 172_800;
const MEMBER_DAILY_LIMIT: u64 = 5;

/// Returns 0 once the token is stored, or the seconds to wait. A refused
/// request changes nothing.
///
/// COMPROMISE: the daily total shares no hash slot with the member's keys, so
/// this needs a single Redis node, not Redis Cluster.
const ISSUE: &str = r"
local wait = math.ceil(math.max(redis.call('PTTL', KEYS[2]), 0) / 1000)
if tonumber(redis.call('GET', KEYS[3]) or '0') >= tonumber(ARGV[5])
  or tonumber(redis.call('GET', KEYS[4]) or '0') >= tonumber(ARGV[6]) then
  wait = math.max(wait, tonumber(ARGV[7]))
end
if wait > 0 then
  return wait
end
redis.call('SET', KEYS[2], '1', 'EX', ARGV[3])
for i = 3, 4 do
  redis.call('INCR', KEYS[i])
  redis.call('EXPIRE', KEYS[i], ARGV[4])
end
redis.call('SET', KEYS[1], ARGV[1], 'EX', ARGV[2])
return 0
";

fn issue_script() -> &'static Script {
    static S: LazyLock<Script> = LazyLock::new(|| Script::new(ISSUE));
    &S
}

#[derive(Clone)]
pub struct RedisVerificationTokens {
    conn: ConnectionManager,
    /// Mails a day for all members together.
    daily_limit: u64,
    prefix: String,
}

impl RedisVerificationTokens {
    pub fn new(conn: ConnectionManager, daily_limit: u64) -> Self {
        Self {
            conn,
            daily_limit,
            prefix: "emailverify".into(),
        }
    }

    fn token_key(&self, token: &str) -> String {
        let hash = URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()));
        format!("{}:token:{hash}", self.prefix)
    }

    async fn issue_at(
        &self,
        member_id: &str,
        now: OffsetDateTime,
    ) -> Result<TokenIssue, InfraError> {
        let mut bytes = [0u8; TOKEN_BYTES];
        getrandom::fill(&mut bytes).map_err(|e| InfraError(e.to_string()))?;
        let token = URL_SAFE_NO_PAD.encode(bytes);
        let day = day(now);
        let wait: u64 = issue_script()
            .key(self.token_key(&token))
            .key(format!("{}:sent:{member_id}", self.prefix))
            .key(format!("{}:count:{member_id}:{day}", self.prefix))
            .key(format!("{}:total:{day}", self.prefix))
            .arg(member_id)
            .arg(TOKEN_TTL_SECS)
            .arg(COOLDOWN_SECS)
            .arg(COUNT_TTL_SECS)
            .arg(MEMBER_DAILY_LIMIT)
            .arg(self.daily_limit)
            .arg(secs_to_midnight(now))
            .invoke_async(&mut self.conn.clone())
            .await
            .map_err(redis_error)?;
        Ok(match wait {
            0 => TokenIssue::Issued(token),
            retry_after_secs => TokenIssue::Wait { retry_after_secs },
        })
    }
}

fn redis_error(e: redis::RedisError) -> InfraError {
    InfraError(format!("verification tokens: {e}"))
}

/// The UTC day as `YYYYMMDD`.
fn day(now: OffsetDateTime) -> String {
    let d = now.date();
    format!("{:04}{:02}{:02}", d.year(), u8::from(d.month()), d.day())
}

fn secs_to_midnight(now: OffsetDateTime) -> u64 {
    let passed = (now.time() - Time::MIDNIGHT).whole_seconds();
    86_400 - passed.unsigned_abs()
}

impl VerificationTokens for RedisVerificationTokens {
    async fn issue(&self, member_id: &str) -> Result<TokenIssue, InfraError> {
        self.issue_at(member_id, OffsetDateTime::now_utc()).await
    }

    async fn owner(&self, token: &str) -> Result<Option<String>, InfraError> {
        let key = self.token_key(token);
        self.conn.clone().get(key).await.map_err(redis_error)
    }

    async fn drop_token(&self, token: &str) -> Result<(), InfraError> {
        let key = self.token_key(token);
        self.conn.clone().del(key).await.map_err(redis_error)
    }
}

/// The Redis tests run only when `TEST_REDIS_URL` is set.
#[cfg(test)]
mod tests {
    use super::*;

    /// 2027-01-15 12:00 UTC.
    const NOON: i64 = 1_800_014_400;

    fn at(secs: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(secs).unwrap()
    }

    #[test]
    fn days_and_the_wait_follow_utc() {
        assert_eq!(day(at(NOON)), "20270115");
        assert_eq!(secs_to_midnight(at(NOON)), 43_200);
        assert_eq!(secs_to_midnight(at(NOON + 43_199)), 1);
        assert_eq!(day(at(NOON + 43_200)), "20270116");
        assert_eq!(secs_to_midnight(at(NOON + 43_200)), 86_400);
    }

    /// A store under its own prefix, so tests do not share the daily total.
    async fn store(daily_limit: u64) -> Option<RedisVerificationTokens> {
        let url = std::env::var("TEST_REDIS_URL").ok()?;
        let conn = ConnectionManager::new(redis::Client::open(url).unwrap())
            .await
            .unwrap();
        Some(RedisVerificationTokens {
            prefix: format!("test-{}", uuid::Uuid::now_v7()),
            ..RedisVerificationTokens::new(conn, daily_limit)
        })
    }

    impl RedisVerificationTokens {
        async fn end_cooldown(&self, member_id: &str) {
            let key = format!("{}:sent:{member_id}", self.prefix);
            let () = self.conn.clone().del(key).await.unwrap();
        }

        async fn ttl(&self, key: &str) -> i64 {
            let key = format!("{}:{key}", self.prefix);
            self.conn.clone().ttl(key).await.unwrap()
        }
    }

    fn wait(secs: u64) -> TokenIssue {
        TokenIssue::Wait {
            retry_after_secs: secs,
        }
    }

    #[tokio::test]
    async fn a_token_names_its_member_until_dropped_and_only_its_hash_is_kept() {
        let Some(tokens) = store(50).await else {
            return;
        };
        let TokenIssue::Issued(token) = tokens.issue_at("m1", at(NOON)).await.unwrap() else {
            panic!("the first one is issued");
        };
        assert_eq!(token.len(), 43, "32 bytes in base64url");
        assert!(!tokens.token_key(&token).contains(&token));
        assert_eq!(tokens.owner(&token).await.unwrap().as_deref(), Some("m1"));
        assert_eq!(tokens.owner("another").await.unwrap(), None);

        let key = tokens.token_key(&token);
        let key = key.strip_prefix(&format!("{}:", tokens.prefix)).unwrap();
        assert!((86_390..=86_400).contains(&tokens.ttl(key).await));
        assert!((50..=60).contains(&tokens.ttl("sent:m1").await));
        for key in ["count:m1:20270115", "total:20270115"] {
            assert!((172_790..=172_800).contains(&tokens.ttl(key).await));
        }

        tokens.drop_token(&token).await.unwrap();
        assert_eq!(tokens.owner(&token).await.unwrap(), None);
    }

    #[tokio::test]
    async fn one_of_several_requests_at_once_gets_a_token() {
        let Some(tokens) = store(50).await else {
            return;
        };
        let now = at(NOON);
        let (a, b, c) = tokio::join!(
            tokens.issue_at("m1", now),
            tokens.issue_at("m1", now),
            tokens.issue_at("m1", now)
        );
        let issued = [a, b, c]
            .into_iter()
            .filter(|r| matches!(r, Ok(TokenIssue::Issued(_))))
            .count();
        assert_eq!(issued, 1);
        let TokenIssue::Wait { retry_after_secs } = tokens.issue_at("m1", now).await.unwrap()
        else {
            panic!("too soon");
        };
        assert!((1..=60).contains(&retry_after_secs));
    }

    #[tokio::test]
    async fn a_member_gets_five_a_day_without_using_up_the_total() {
        let Some(tokens) = store(6).await else {
            return;
        };
        for _ in 0..5 {
            assert!(matches!(
                tokens.issue_at("m1", at(NOON)).await.unwrap(),
                TokenIssue::Issued(_)
            ));
            tokens.end_cooldown("m1").await;
        }
        for _ in 0..3 {
            assert_eq!(tokens.issue_at("m1", at(NOON)).await.unwrap(), wait(43_200));
        }
        assert!(matches!(
            tokens.issue_at("m2", at(NOON)).await.unwrap(),
            TokenIssue::Issued(_)
        ));
        assert!(matches!(
            tokens.issue_at("m1", at(NOON + 43_200)).await.unwrap(),
            TokenIssue::Issued(_)
        ));
    }

    #[tokio::test]
    async fn everyone_waits_for_the_next_day_once_the_total_is_used_up() {
        let Some(tokens) = store(1).await else {
            return;
        };
        assert!(matches!(
            tokens.issue_at("m1", at(NOON)).await.unwrap(),
            TokenIssue::Issued(_)
        ));
        for _ in 0..2 {
            assert_eq!(tokens.issue_at("m2", at(NOON)).await.unwrap(), wait(43_200));
        }
        let raised = RedisVerificationTokens {
            daily_limit: 2,
            ..tokens
        };
        assert!(
            matches!(
                raised.issue_at("m2", at(NOON)).await.unwrap(),
                TokenIssue::Issued(_)
            ),
            "refused requests are not counted"
        );
    }

    #[tokio::test]
    async fn the_wait_covers_a_cooldown_that_outlasts_the_day() {
        let Some(tokens) = store(1).await else {
            return;
        };
        let before_midnight = at(NOON + 43_198);
        assert!(matches!(
            tokens.issue_at("m1", before_midnight).await.unwrap(),
            TokenIssue::Issued(_)
        ));
        let TokenIssue::Wait { retry_after_secs } =
            tokens.issue_at("m1", before_midnight).await.unwrap()
        else {
            panic!("over the limit and within the cooldown");
        };
        assert!((50..=60).contains(&retry_after_secs));
    }
}
