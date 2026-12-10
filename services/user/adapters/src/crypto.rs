//! Argon2id password hashing (OWASP Password Storage Cheat Sheet).

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher as _, PasswordVerifier as _};
use user_application::{InfraError, PasswordHasher};
use user_domain::RawPassword;

#[derive(Debug, Clone, Default)]
pub struct Argon2Hasher;

impl PasswordHasher for Argon2Hasher {
    async fn hash(&self, password: RawPassword) -> Result<String, InfraError> {
        // Hashing is deliberately slow; keep it off the async worker threads.
        tokio::task::spawn_blocking(move || {
            Argon2::default()
                .hash_password(password.expose().as_bytes())
                .map(|h| h.to_string())
                .map_err(|e| InfraError(e.to_string()))
        })
        .await
        .map_err(|e| InfraError(e.to_string()))?
    }

    async fn verify(&self, password: RawPassword, hash: String) -> Result<bool, InfraError> {
        tokio::task::spawn_blocking(move || {
            let parsed = PasswordHash::new(&hash).map_err(|e| InfraError(e.to_string()))?;
            Ok(Argon2::default()
                .verify_password(password.expose().as_bytes(), &parsed)
                .is_ok())
        })
        .await
        .map_err(|e| InfraError(e.to_string()))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hash_then_verify() {
        let h = Argon2Hasher;
        let hash = h
            .hash(RawPassword::parse("correct horse battery").unwrap())
            .await
            .unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(
            h.verify(
                RawPassword::parse("correct horse battery").unwrap(),
                hash.clone()
            )
            .await
            .unwrap()
        );
        assert!(
            !h.verify(RawPassword::for_verification("wrong horse!").unwrap(), hash)
                .await
                .unwrap()
        );
    }
}
