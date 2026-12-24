//! The auth module's member port, answered by user's own use cases.
//!
//! This is the only code that couples auth to user. When auth becomes its
//! own service, this adapter moves behind a gRPC method on user and auth
//! gets a client that implements the same port (services/user/auth/README.md).

use std::sync::Arc;

use user_application::{
    AppError, LocalLinkService, Mailer, OAuthSignIn, PasswordHasher, RecoveryCodes, UserRepository,
    UserService,
};
use user_auth::{
    ExternalIdentity, ExternalSignIn, LinkError, LocalLinkError, LocalSignIn, Member, Members,
    MfaAccount, PasswordChangeError, SignInMethods, StoredTotp, VerifyError,
};
use user_domain::{Locale, User};

pub struct LocalCredentials<R, H>(pub Arc<UserService<R, H>>);

/// `Ok(false)` for a member who is not active.
fn found(result: Result<bool, AppError>) -> Result<bool, VerifyError> {
    match result {
        Ok(done) => Ok(done),
        Err(AppError::NotFound) => Ok(false),
        Err(e) => Err(unavailable(e)),
    }
}

/// A TOTP step as the BIGINT column holds it; steps fit until the year 2^63 * 30 s.
fn step_number(step: u64) -> i64 {
    i64::try_from(step).unwrap_or(i64::MAX)
}

fn member(user: User) -> Member {
    Member {
        role: user.role.map(|r| r.as_str().to_string()),
        id: user.id,
    }
}

fn link_error(e: AppError) -> LinkError {
    match e {
        AppError::IdentityTaken => LinkError::IdentityTaken,
        AppError::ProviderInUse => LinkError::ProviderInUse,
        AppError::NotLinked | AppError::Invalid(_) => LinkError::NotLinked,
        AppError::LastSignInMethod => LinkError::LastMethod,
        AppError::NotFound | AppError::Suspended | AppError::InvalidCredentials => {
            LinkError::NotFound
        }
        other => LinkError::Unavailable(other.to_string()),
    }
}

fn unavailable(e: AppError) -> VerifyError {
    VerifyError::Unavailable(e.to_string())
}

impl<R: UserRepository, H: PasswordHasher> LocalCredentials<R, H> {
    /// A photo that cannot be kept never fails the sign-in.
    async fn follow_photo(&self, member_id: &str, id: &ExternalIdentity) {
        if let Err(e) = self
            .0
            .follow_provider_photo(member_id, id.provider, &id.subject, id.picture.as_deref())
            .await
        {
            tracing::warn!(user_id = %member_id, error = %e, "provider photo not kept");
        }
    }
}

impl<R: UserRepository, H: PasswordHasher> Members for LocalCredentials<R, H> {
    async fn verify(&self, email: &str, password: &str) -> Result<Member, VerifyError> {
        match self.0.sign_in_local(email, password).await {
            Ok(user) => Ok(member(user)),
            Err(AppError::InvalidCredentials) => Err(VerifyError::InvalidCredentials),
            Err(AppError::Suspended) => Err(VerifyError::Suspended),
            Err(e) => Err(unavailable(e)),
        }
    }

    fn accepts_locale(&self, locale: &str) -> bool {
        Locale::parse(locale).is_ok()
    }

    async fn sign_in_external(
        &self,
        id: ExternalIdentity,
        locale: Option<&str>,
    ) -> Result<ExternalSignIn, VerifyError> {
        let locale = locale
            .map(Locale::parse)
            .transpose()
            .map_err(|e| unavailable(e.into()))?
            .unwrap_or_default();
        match self
            .0
            .sign_in_oauth(
                id.provider,
                &id.subject,
                &id.email,
                id.name.as_deref(),
                locale,
            )
            .await
        {
            Ok(OAuthSignIn::SignedIn(user)) => {
                self.follow_photo(&user.id, &id).await;
                Ok(ExternalSignIn::SignedIn(member(user)))
            }
            Ok(OAuthSignIn::LinkRequired(user)) => {
                Ok(ExternalSignIn::LinkRequired { member_id: user.id })
            }
            Err(AppError::InvalidCredentials | AppError::Invalid(_)) => {
                Err(VerifyError::InvalidCredentials)
            }
            Err(AppError::EmailTaken) => Err(VerifyError::EmailTaken),
            Err(AppError::Suspended) => Err(VerifyError::Suspended),
            Err(e) => Err(unavailable(e)),
        }
    }

    async fn link_external(&self, member_id: &str, id: ExternalIdentity) -> Result<(), LinkError> {
        self.0
            .link_oauth(member_id, id.provider, &id.subject, &id.email)
            .await
            .map_err(link_error)?;
        self.follow_photo(member_id, &id).await;
        Ok(())
    }

    async fn sign_in_methods(&self, member_id: &str) -> Result<Option<SignInMethods>, VerifyError> {
        match self.0.sign_in_methods(member_id).await {
            Ok(m) => Ok(Some(SignInMethods {
                password: m.password,
                email_verified: m.email_verified,
                providers: m
                    .providers
                    .iter()
                    .map(|p| p.as_str().to_ascii_lowercase())
                    .collect(),
            })),
            Err(AppError::NotFound) => Ok(None),
            Err(e) => Err(unavailable(e)),
        }
    }

    async fn unlink_external(&self, member_id: &str, provider: &str) -> Result<(), LinkError> {
        self.0
            .unlink_oauth(member_id, provider)
            .await
            .map_err(link_error)
    }

    async fn active(&self, id: &str) -> Result<Option<Member>, VerifyError> {
        match self.0.me(id).await {
            Ok(user) => Ok((!user.suspended).then(|| member(user))),
            Err(AppError::NotFound) => Ok(None),
            Err(e) => Err(unavailable(e)),
        }
    }

    async fn mfa_account(&self, id: &str) -> Result<Option<MfaAccount>, VerifyError> {
        match self.0.totp(id).await {
            Ok((user, state)) => Ok(Some(MfaAccount {
                email: user.email.map(|e| e.as_str().to_string()),
                totp: state.totp.map(|t| StoredTotp {
                    sealed: t.sealed,
                    key_version: t.key_version,
                }),
                recovery_codes_left: state.recovery_codes_left,
            })),
            Err(AppError::NotFound) => Ok(None),
            Err(e) => Err(unavailable(e)),
        }
    }

    async fn enable_totp(
        &self,
        id: &str,
        totp: StoredTotp,
        step: u64,
        recovery_hashes: Vec<String>,
    ) -> Result<bool, VerifyError> {
        let stored = user_application::StoredTotp {
            sealed: totp.sealed,
            key_version: totp.key_version,
        };
        found(
            self.0
                .enable_totp(id, stored, step_number(step), recovery_hashes)
                .await,
        )
    }

    async fn disable_totp(&self, id: &str) -> Result<bool, VerifyError> {
        found(self.0.disable_totp(id).await)
    }

    async fn spend_totp_step(&self, id: &str, step: u64) -> Result<bool, VerifyError> {
        found(self.0.spend_totp_step(id, step_number(step)).await)
    }

    async fn spend_recovery_code(&self, id: &str, hash: &str) -> Result<bool, VerifyError> {
        found(self.0.spend_recovery_code(id, hash).await)
    }

    async fn replace_recovery_codes(
        &self,
        id: &str,
        hashes: Vec<String>,
    ) -> Result<bool, VerifyError> {
        found(self.0.replace_recovery_codes(id, hashes).await)
    }

    async fn password_matches(&self, id: &str, current: &str) -> Result<(), PasswordChangeError> {
        self.0
            .check_password(id, current)
            .await
            .map_err(password_error)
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
            .map_err(password_error)
    }
}

fn password_error(e: AppError) -> PasswordChangeError {
    match e {
        AppError::InvalidCredentials => PasswordChangeError::WrongPassword,
        AppError::NoPassword => PasswordChangeError::NoPassword,
        AppError::Invalid(d) => PasswordChangeError::Invalid(d.to_string()),
        AppError::NotFound => PasswordChangeError::NotFound,
        other => PasswordChangeError::Unavailable(other.to_string()),
    }
}

/// The auth module's local link port, answered by user's own use case.
pub struct LocalLinks<R, H, C, M>(pub Arc<LocalLinkService<R, H, C, M>>);

fn local_error(e: AppError) -> LocalLinkError {
    match e {
        AppError::Invalid(d) => LocalLinkError::Invalid(d.to_string()),
        AppError::InvalidLocalLinkCode => LocalLinkError::WrongCode,
        AppError::LocalAlreadyLinked => LocalLinkError::AlreadyLinked,
        AppError::NoEmail => LocalLinkError::NoEmail,
        AppError::CodeCooldown => LocalLinkError::Cooldown,
        AppError::NotFound => LocalLinkError::NotFound,
        other => LocalLinkError::Unavailable(other.to_string()),
    }
}

impl<R, H, C, M> LocalSignIn for LocalLinks<R, H, C, M>
where
    R: UserRepository,
    H: PasswordHasher,
    C: RecoveryCodes,
    M: Mailer,
{
    async fn send_code(&self, member_id: &str) -> Result<(), LocalLinkError> {
        self.0.send_code(member_id).await.map_err(local_error)
    }

    fn validate(&self, password: &str) -> Result<(), LocalLinkError> {
        LocalLinkService::<R, H, C, M>::validate(password)
            .map(|_| ())
            .map_err(local_error)
    }

    async fn check_code(&self, member_id: &str, code: &str) -> Result<(), LocalLinkError> {
        self.0
            .check_code(member_id, code)
            .await
            .map_err(local_error)
    }

    async fn hash(&self, password: &str) -> Result<String, LocalLinkError> {
        let password = LocalLinkService::<R, H, C, M>::validate(password).map_err(local_error)?;
        self.0.hash(password).await.map_err(local_error)
    }

    async fn link(&self, member_id: &str, code: &str, hash: String) -> Result<(), LocalLinkError> {
        let (email, locale) = self
            .0
            .link(member_id, code, hash)
            .await
            .map_err(local_error)?;
        // A security notice; the link stands whether or not it is delivered.
        let service = self.0.clone();
        tokio::spawn(async move {
            if let Err(e) = service.notify(&email, locale).await {
                tracing::error!(error = %e, "local link notice not sent");
            }
        });
        Ok(())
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
                Locale::Ko,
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
            email: "lee@example.com".into(),
            name: Some("Lee".into()),
            picture: Some("https://lh3.googleusercontent.com/a/lee".into()),
        };
        let ExternalSignIn::SignedIn(first) = creds
            .sign_in_external(lee.clone(), Some("en"))
            .await
            .unwrap()
        else {
            panic!("a new email signs up");
        };
        assert_eq!(
            creds.sign_in_external(lee, None).await.unwrap(),
            ExternalSignIn::SignedIn(first.clone()),
            "same member again"
        );
        assert_eq!(
            users.me(&first.id).await.unwrap().locale,
            Locale::En,
            "the language of the first sign-in stays"
        );
        assert!(creds.accepts_locale("ko") && !creds.accepts_locale("fr"));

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
    async fn totp_is_stored_for_active_members_only() {
        let users = Arc::new(UserService::new(
            SeaOrmUserRepository::new(testing::sqlite().await),
            Argon2Hasher,
        ));
        let kim = users
            .sign_up(
                "kim@example.com",
                "long-enough-passphrase",
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        let creds = LocalCredentials(users.clone());
        let stored = StoredTotp {
            sealed: "A".repeat(64),
            key_version: 3,
        };

        let off = MfaAccount {
            email: Some("kim@example.com".into()),
            totp: None,
            recovery_codes_left: 0,
        };
        assert_eq!(creds.mfa_account(&kim.id).await.unwrap(), Some(off.clone()));
        let hashes = vec!["a".repeat(64), "b".repeat(64)];
        assert!(
            creds
                .enable_totp(&kim.id, stored.clone(), 59_000_000, hashes.clone())
                .await
                .unwrap()
        );
        assert_eq!(
            creds.mfa_account(&kim.id).await.unwrap(),
            Some(MfaAccount {
                totp: Some(stored.clone()),
                recovery_codes_left: 2,
                ..off.clone()
            })
        );
        assert!(!creds.spend_totp_step(&kim.id, 59_000_000).await.unwrap());
        assert!(creds.spend_totp_step(&kim.id, 59_000_001).await.unwrap());
        assert!(
            creds
                .spend_recovery_code(&kim.id, &hashes[1])
                .await
                .unwrap()
        );
        assert!(creds.replace_recovery_codes(&kim.id, hashes).await.unwrap());
        assert!(creds.disable_totp(&kim.id).await.unwrap());
        assert_eq!(creds.mfa_account(&kim.id).await.unwrap(), Some(off));

        users.withdraw(&kim.id).await.unwrap();
        assert_eq!(creds.mfa_account(&kim.id).await.unwrap(), None);
        assert!(
            !creds
                .enable_totp(&kim.id, stored, 1, Vec::new())
                .await
                .unwrap()
        );
        assert!(!creds.disable_totp("nobody").await.unwrap());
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
                Locale::Ko,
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

    #[tokio::test]
    async fn a_suspended_member_is_told_only_after_the_right_password() {
        use sea_orm::ConnectionTrait;
        let db = testing::sqlite().await;
        let repo = SeaOrmUserRepository::new(db.clone());
        let users = Arc::new(UserService::new(repo, Argon2Hasher));
        let password = testing::PASSPHRASE.as_str();
        let consents = SignUpConsents::unchecked(Vec::new());
        let kim = users.sign_up("kim@example.com", password, "kim", Locale::Ko, consents);
        let kim = kim.await.unwrap();
        db.execute_unprepared("UPDATE users SET suspended_at = created_at")
            .await
            .unwrap();

        let creds = LocalCredentials(users);
        assert!(matches!(
            creds
                .verify("kim@example.com", &testing::wrong_password())
                .await,
            Err(VerifyError::InvalidCredentials)
        ));
        assert!(matches!(
            creds.verify("kim@example.com", password).await,
            Err(VerifyError::Suspended)
        ));
        // Refresh and the second step of a sign-in ask this.
        assert_eq!(creds.active(&kim.id).await.unwrap(), None);
        let identity = ExternalIdentity {
            provider: "GOOGLE",
            subject: "g-1".into(),
            email: "kim@example.com".into(),
            name: None,
            picture: None,
        };
        assert!(matches!(
            creds.link_external(&kim.id, identity).await,
            Err(LinkError::NotFound)
        ));
    }
}
