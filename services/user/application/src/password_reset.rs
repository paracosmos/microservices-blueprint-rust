//! Resetting a forgotten password with a code mailed to the member's address,
//! while signed out.
//!
//! Every failure of the email or the code answers the same
//! [`AppError::InvalidPasswordReset`], so a caller cannot tell which accounts
//! exist or how they sign in.

use user_domain::{Email, Locale, RawPassword};

use crate::{AppError, InfraError, Mailer, PasswordHasher, RecoveryCodes, UserRepository};

/// Outcome of storing a reset password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasswordReset {
    /// Linked providers removed because the email was not verified before.
    pub identities_removed: u64,
}

/// The member a right code belongs to, and the hash the reset replaces.
pub struct ResetTarget {
    pub member_id: String,
    pub locale: Locale,
    old_hash: String,
}

pub struct PasswordResetService<R, H, C, M> {
    users: R,
    hasher: H,
    codes: C,
    mailer: M,
}

fn unavailable(e: InfraError) -> AppError {
    AppError::Unavailable(e.0)
}

fn normalized(code: &str) -> String {
    code.trim().to_uppercase()
}

impl<R: UserRepository, H: PasswordHasher, C: RecoveryCodes, M: Mailer>
    PasswordResetService<R, H, C, M>
{
    /// `codes` must not share its keys with account recovery.
    pub fn new(users: R, hasher: H, codes: C, mailer: M) -> Self {
        Self {
            users,
            hasher,
            codes,
            mailer,
        }
    }

    /// Mails a code if `email` belongs to an active member with a password;
    /// does nothing otherwise.
    pub async fn request(&self, email: &Email) -> Result<(), AppError> {
        let Some(target) = self.target(email).await? else {
            return Ok(());
        };
        let Some(code) = self.codes.issue(email).await? else {
            return Ok(());
        };
        Ok(self
            .mailer
            .send_password_reset_code(email, target.locale, &code)
            .await?)
    }

    /// Counts one check of the code and returns the member to reset.
    pub async fn verify(&self, email: &Email, code: &str) -> Result<ResetTarget, AppError> {
        if !self
            .codes
            .check(email, &normalized(code))
            .await
            .map_err(unavailable)?
        {
            return Err(AppError::InvalidPasswordReset);
        }
        self.target(email)
            .await?
            .ok_or(AppError::InvalidPasswordReset)
    }

    pub async fn hash(&self, new: RawPassword) -> Result<String, AppError> {
        Ok(self.hasher.hash(new).await?)
    }

    /// Spends the code, then stores the new hash. The code goes first: one
    /// left behind would reset the password again.
    pub async fn finish(
        &self,
        email: &Email,
        code: &str,
        target: &ResetTarget,
        new_hash: String,
    ) -> Result<PasswordReset, AppError> {
        if !self
            .codes
            .consume(email, &normalized(code))
            .await
            .map_err(unavailable)?
        {
            return Err(AppError::InvalidPasswordReset);
        }
        self.users
            .reset_password(&target.member_id, &target.old_hash, new_hash)
            .await?
            .ok_or(AppError::PasswordChangedMeanwhile)
    }

    /// Tells the member that the password changed.
    pub async fn notify(&self, email: &Email, locale: Locale) -> Result<(), AppError> {
        Ok(self.mailer.send_password_changed(email, locale).await?)
    }

    async fn target(&self, email: &Email) -> Result<Option<ResetTarget>, AppError> {
        let found = self.users.find_active_credentials(email).await?;
        Ok(found
            .filter(|(user, _)| !user.suspended)
            .and_then(|(user, hash)| {
                hash.map(|old_hash| ResetTarget {
                    member_id: user.id,
                    locale: user.locale,
                    old_hash,
                })
            }))
    }
}
