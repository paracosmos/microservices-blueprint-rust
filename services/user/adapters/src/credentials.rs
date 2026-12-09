//! The auth module's ports for members, answered by user's own use cases.
//!
//! This is the only code that couples auth to user. When auth becomes its
//! own service, this adapter moves behind a gRPC method on user and auth
//! gets a client that implements the same port (services/user/auth/README.md).

use std::sync::Arc;

use user_application::{AppError, PasswordHasher, UserRepository, UserService};
use user_auth::{CredentialVerifier, ExternalAccounts, ExternalIdentity, VerifyError};

pub struct LocalCredentials<R, H>(pub Arc<UserService<R, H>>);

impl<R: UserRepository, H: PasswordHasher> CredentialVerifier for LocalCredentials<R, H> {
    async fn verify(&self, email: &str, password: &str) -> Result<String, VerifyError> {
        match self.0.sign_in_local(email, password).await {
            Ok(user) => Ok(user.id),
            Err(AppError::InvalidCredentials) => Err(VerifyError::InvalidCredentials),
            Err(e) => Err(VerifyError::Unavailable(e.to_string())),
        }
    }
}

impl<R: UserRepository, H: PasswordHasher> ExternalAccounts for LocalCredentials<R, H> {
    async fn sign_in(&self, id: ExternalIdentity) -> Result<String, VerifyError> {
        match self
            .0
            .sign_in_oauth(
                id.provider,
                &id.subject,
                id.email.as_deref().unwrap_or_default(),
                id.name.as_deref(),
            )
            .await
        {
            Ok(user) => Ok(user.id),
            Err(AppError::InvalidCredentials | AppError::Invalid(_)) => {
                Err(VerifyError::InvalidCredentials)
            }
            Err(e) => Err(VerifyError::Unavailable(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{SeaOrmUserRepository, testing};

    #[tokio::test]
    async fn verifies_active_members_only() {
        let users = Arc::new(UserService::new(
            SeaOrmUserRepository::new(testing::sqlite().await),
            Argon2Hasher,
        ));
        let kim = users
            .sign_up("kim@example.com", "password123", "kim")
            .await
            .unwrap();
        let creds = LocalCredentials(users.clone());

        assert_eq!(
            creds
                .verify("kim@example.com", "password123")
                .await
                .unwrap(),
            kim.id
        );
        assert!(matches!(
            creds.verify("kim@example.com", "wrong-pass").await,
            Err(VerifyError::InvalidCredentials)
        ));

        let lee = ExternalIdentity {
            provider: "GOOGLE",
            subject: "g-1".into(),
            email: Some("lee@example.com".into()),
            name: Some("Lee".into()),
        };
        let first = creds.sign_in(lee.clone()).await.unwrap();
        assert_eq!(
            creds.sign_in(lee).await.unwrap(),
            first,
            "same member again"
        );

        users.withdraw(&kim.id).await.unwrap();
        assert!(matches!(
            creds.verify("kim@example.com", "password123").await,
            Err(VerifyError::InvalidCredentials)
        ));
    }
}
