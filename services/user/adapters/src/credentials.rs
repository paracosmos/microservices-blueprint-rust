//! The auth module's member port, answered by user's own use cases.
//!
//! This is the only code that couples auth to user. When auth becomes its
//! own service, this adapter moves behind a gRPC method on user and auth
//! gets a client that implements the same port (services/user/auth/README.md).

use std::sync::Arc;

use user_application::{AppError, PasswordHasher, UserRepository, UserService};
use user_auth::{ExternalIdentity, Member, Members, PasswordChangeError, VerifyError};
use user_domain::User;

pub struct LocalCredentials<R, H>(pub Arc<UserService<R, H>>);

fn member(user: User) -> Member {
    Member {
        role: user.role.map(|r| r.as_str().to_string()),
        id: user.id,
    }
}

fn unavailable(e: AppError) -> VerifyError {
    VerifyError::Unavailable(e.to_string())
}

impl<R: UserRepository, H: PasswordHasher> Members for LocalCredentials<R, H> {
    async fn verify(&self, email: &str, password: &str) -> Result<Member, VerifyError> {
        match self.0.sign_in_local(email, password).await {
            Ok(user) => Ok(member(user)),
            Err(AppError::InvalidCredentials) => Err(VerifyError::InvalidCredentials),
            Err(e) => Err(unavailable(e)),
        }
    }

    async fn sign_in_external(&self, id: ExternalIdentity) -> Result<Member, VerifyError> {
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
            Ok(user) => Ok(member(user)),
            Err(AppError::InvalidCredentials | AppError::Invalid(_)) => {
                Err(VerifyError::InvalidCredentials)
            }
            Err(e) => Err(unavailable(e)),
        }
    }

    async fn active(&self, id: &str) -> Result<Option<Member>, VerifyError> {
        match self.0.me(id).await {
            Ok(user) => Ok(Some(member(user))),
            Err(AppError::NotFound) => Ok(None),
            Err(e) => Err(unavailable(e)),
        }
    }

    async fn change_password(
        &self,
        id: &str,
        current: &str,
        new: &str,
    ) -> Result<(), PasswordChangeError> {
        self.0
            .change_password(id, current, new)
            .await
            .map_err(|e| match e {
                AppError::InvalidCredentials => PasswordChangeError::WrongPassword,
                AppError::NoPassword => PasswordChangeError::NoPassword,
                AppError::Invalid(d) => PasswordChangeError::Invalid(d.to_string()),
                AppError::NotFound => PasswordChangeError::NotFound,
                other => PasswordChangeError::Unavailable(other.to_string()),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{SeaOrmUserRepository, testing};
    use user_application::SignUpConsents;

    #[tokio::test]
    async fn verifies_active_members_only() {
        let users = Arc::new(UserService::new(
            SeaOrmUserRepository::new(testing::sqlite().await),
            Argon2Hasher,
        ));
        let kim = users
            .sign_up(
                "kim@example.com",
                "long-enough-passphrase",
                "kim",
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        let creds = LocalCredentials(users.clone());

        assert_eq!(
            creds
                .verify("kim@example.com", "long-enough-passphrase")
                .await
                .unwrap(),
            Member {
                id: kim.id.clone(),
                role: None
            }
        );
        assert_eq!(creds.active(&kim.id).await.unwrap().unwrap().id, kim.id);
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
        let first = creds.sign_in_external(lee.clone()).await.unwrap().id;
        assert_eq!(
            creds.sign_in_external(lee).await.unwrap().id,
            first,
            "same member again"
        );

        users.withdraw(&kim.id).await.unwrap();
        assert!(matches!(
            creds
                .verify("kim@example.com", "long-enough-passphrase")
                .await,
            Err(VerifyError::InvalidCredentials)
        ));
        assert_eq!(creds.active(&kim.id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn the_role_column_reaches_the_token_claims() {
        use sea_orm::ConnectionTrait;

        let db = testing::sqlite().await;
        let users = Arc::new(UserService::new(
            SeaOrmUserRepository::new(db.clone()),
            Argon2Hasher,
        ));
        let root = users
            .sign_up(
                "root@example.com",
                "long-enough-passphrase",
                "root",
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        // Admins are granted by SQL only (migrations/user/*/V2__role.sql).
        db.execute_unprepared(&format!(
            "UPDATE users SET role = 'admin' WHERE id = '{}'",
            root.id
        ))
        .await
        .unwrap();

        let creds = LocalCredentials(users);
        let member = creds
            .verify("root@example.com", "long-enough-passphrase")
            .await
            .unwrap();
        assert_eq!(member.role.as_deref(), Some("admin"));
    }
}
