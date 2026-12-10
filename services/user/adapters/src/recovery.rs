//! Account recovery: codes in Redis and the signed-out REST API.
//!
//! Keys hold the SHA-256 of the email, so Redis never stores the address:
//!
//! | Key | Value | Lifetime |
//! | --- | --- | --- |
//! | `recovery:code:<hash of email>` | SHA-256 of the live code | `recovery.ttl_secs` |
//! | `recovery:attempts:<hash of email>` | checks since the first one | `recovery.ttl_secs` |
//!
//! | Method | Path | Answer |
//! | --- | --- | --- |
//! | POST | /api/v1/users/recovery/request | 202, whatever the email |
//! | POST | /api/v1/users/recovery/confirm | 204, or the same 400 for every failure |

use std::sync::{Arc, LazyLock};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use blueprint_core::error::Problem;
use redis::Script;
use redis::aio::ConnectionManager;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use user_application::{
    AppError, InfraError, Mailer, RecoveryCodes, RecoveryService, UserRepository,
};
use user_domain::Email;

use crate::http::{EndSessions, problem};

/// Crockford Base32 without I, L, O and U. 32 divides 256, so a random
/// byte picks a letter without bias.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

#[derive(Debug, Clone, Deserialize)]
pub struct RecoveryConfig {
    pub code_length: usize,
    pub ttl_secs: u64,
    pub max_attempts: u64,
}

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

fn check_script() -> &'static Script {
    static S: LazyLock<Script> = LazyLock::new(|| Script::new(CHECK));
    &S
}

#[derive(Clone)]
pub struct RedisRecoveryCodes {
    conn: ConnectionManager,
    cfg: RecoveryConfig,
}

impl RedisRecoveryCodes {
    pub fn new(conn: ConnectionManager, cfg: RecoveryConfig) -> Self {
        Self { conn, cfg }
    }
}

fn hash(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(value.as_bytes()))
}

fn keys(email: &Email) -> (String, String) {
    let id = hash(email.as_str());
    (
        format!("recovery:code:{id}"),
        format!("recovery:attempts:{id}"),
    )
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
    async fn issue(&self, email: &Email) -> Result<String, InfraError> {
        let code = new_code(self.cfg.code_length)?;
        let (code_key, _) = keys(email);
        let mut conn = self.conn.clone();
        let () = redis::cmd("SET")
            .arg(code_key)
            .arg(hash(&code))
            .arg("EX")
            .arg(self.cfg.ttl_secs)
            .query_async(&mut conn)
            .await
            .map_err(redis_error)?;
        Ok(code)
    }

    async fn check(&self, email: &Email, code: &str) -> Result<bool, InfraError> {
        let (code_key, attempts_key) = keys(email);
        let mut conn = self.conn.clone();
        let ok: i64 = check_script()
            .key(code_key)
            .key(attempts_key)
            .arg(hash(code))
            .arg(self.cfg.ttl_secs)
            .arg(self.cfg.max_attempts)
            .invoke_async(&mut conn)
            .await
            .map_err(redis_error)?;
        Ok(ok == 1)
    }

    async fn clear(&self, email: &Email) -> Result<(), InfraError> {
        let (code_key, attempts_key) = keys(email);
        let mut conn = self.conn.clone();
        let _: i64 = redis::cmd("DEL")
            .arg(code_key)
            .arg(attempts_key)
            .query_async(&mut conn)
            .await
            .map_err(redis_error)?;
        Ok(())
    }
}

pub struct RecoveryState<R, C, M> {
    pub recovery: Arc<RecoveryService<R, C, M>>,
    pub sessions: Arc<dyn EndSessions>,
}

impl<R, C, M> Clone for RecoveryState<R, C, M> {
    fn clone(&self) -> Self {
        Self {
            recovery: self.recovery.clone(),
            sessions: self.sessions.clone(),
        }
    }
}

pub fn router<R, C, M>(state: RecoveryState<R, C, M>) -> Router
where
    R: UserRepository,
    C: RecoveryCodes,
    M: Mailer,
{
    Router::new()
        .route("/api/v1/users/recovery/request", post(request::<R, C, M>))
        .route("/api/v1/users/recovery/confirm", post(confirm::<R, C, M>))
        .with_state(state)
}

#[derive(Deserialize)]
pub struct RecoveryRequest {
    pub email: String,
}

#[derive(Deserialize)]
pub struct RecoveryConfirm {
    pub email: String,
    pub code: String,
}

fn invalid() -> Problem {
    problem(AppError::InvalidRecovery)
}

/// Answers before any lookup and sends in the background, so neither the
/// answer nor its timing tells whether the account exists.
async fn request<R: UserRepository, C: RecoveryCodes, M: Mailer>(
    State(state): State<RecoveryState<R, C, M>>,
    Json(req): Json<RecoveryRequest>,
) -> Result<StatusCode, Problem> {
    let email = Email::parse(&req.email).map_err(|_| invalid())?;
    // COMPROMISE: a send still running at shutdown is dropped; the member asks again.
    tokio::spawn(async move {
        if let Err(e) = state.recovery.request(&email).await {
            tracing::error!(error = %e, "recovery code not sent");
        }
    });
    Ok(StatusCode::ACCEPTED)
}

async fn confirm<R: UserRepository, C: RecoveryCodes, M: Mailer>(
    State(state): State<RecoveryState<R, C, M>>,
    Json(req): Json<RecoveryConfirm>,
) -> Result<StatusCode, Problem> {
    let email = Email::parse(&req.email).map_err(|_| invalid())?;
    let member_id = state
        .recovery
        .verify(&email, &req.code)
        .await
        .map_err(problem)?;
    // Sessions from before the withdrawal must not come back with the account.
    if let Err(e) = state.sessions.end_all(&member_id).await {
        tracing::error!(%member_id, error = %e, "recovery refused; sessions not ended");
        return Err(Problem::new(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("sessions could not be ended, try again".into()),
        ));
    }
    state
        .recovery
        .finish(&email, &member_id)
        .await
        .map_err(problem)?;
    tracing::info!(%member_id, "member recovered the account by mail code");
    Ok(StatusCode::NO_CONTENT)
}

/// Integration tests against a real Redis; they run only when
/// `TEST_REDIS_URL` is set.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_use_the_alphabet_and_length() {
        let code = new_code(8).unwrap();
        assert_eq!(code.len(), 8);
        assert!(code.bytes().all(|b| ALPHABET.contains(&b)));
        assert_ne!(code, new_code(8).unwrap());
    }

    async fn codes(max_attempts: u64) -> Option<RedisRecoveryCodes> {
        let url = std::env::var("TEST_REDIS_URL").ok()?;
        let conn = ConnectionManager::new(redis::Client::open(url).unwrap())
            .await
            .unwrap();
        Some(RedisRecoveryCodes::new(
            conn,
            RecoveryConfig {
                code_length: 8,
                ttl_secs: 60,
                max_attempts,
            },
        ))
    }

    fn email() -> Email {
        Email::parse(&format!("r-{}@example.com", uuid::Uuid::now_v7())).unwrap()
    }

    #[tokio::test]
    async fn a_code_works_until_cleared_and_only_its_hash_is_kept() {
        let Some(codes) = codes(5).await else { return };
        let email = email();
        assert!(!codes.check(&email, "NOCODE00").await.unwrap());
        let code = codes.issue(&email).await.unwrap();
        let mut conn = codes.conn.clone();
        let stored: String = redis::cmd("GET")
            .arg(keys(&email).0)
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
    async fn past_the_limit_the_code_is_dropped_and_a_new_one_keeps_the_count() {
        let Some(codes) = codes(2).await else { return };
        let email = email();
        let code = codes.issue(&email).await.unwrap();
        assert!(!codes.check(&email, "WRONG000").await.unwrap());
        assert!(!codes.check(&email, "WRONG000").await.unwrap());
        assert!(!codes.check(&email, &code).await.unwrap(), "third check");
        let again = codes.issue(&email).await.unwrap();
        assert!(
            !codes.check(&email, &again).await.unwrap(),
            "a new code does not grant new attempts"
        );
        codes.clear(&email).await.unwrap();
    }
}
