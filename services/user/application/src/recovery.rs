//! Restoring a withdrawn account with a code mailed to its address, while
//! signed out.
//!
//! Every failure answers the same [`AppError::InvalidRecovery`], so a caller
//! cannot tell an active, withdrawn or unknown email apart.

use std::future::Future;
use std::time::Duration;

use user_domain::{Email, Locale};

use crate::{AppError, InfraError, Mailer, UserRepository, cutoff};

/// Single-use codes per email, for account recovery or a password reset.
/// Implementations keep only a hash.
pub trait RecoveryCodes: Send + Sync + 'static {
    /// Replaces any earlier code of `email` with a new one and returns it,
    /// or `None` while an earlier code is too recent to replace. Attempts
    /// already counted stay and live at least as long as the new code.
    fn issue(
        &self,
        email: &Email,
    ) -> impl Future<Output = Result<Option<String>, InfraError>> + Send;
    /// Counts one attempt and whether `code` is the live one. Past the
    /// attempt limit the code is dropped and every check is false.
    fn check(
        &self,
        email: &Email,
        code: &str,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Drops the code and its attempt count if `code` is still the live one.
    /// True for the one caller that dropped it.
    fn consume(
        &self,
        email: &Email,
        code: &str,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Drops the code and its attempt count after a recovery.
    fn clear(&self, email: &Email) -> impl Future<Output = Result<(), InfraError>> + Send;
}

/// A withdrawn member who can still come back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restorable {
    pub member_id: String,
    pub locale: Locale,
}

pub struct RecoveryService<R, C, M> {
    users: R,
    codes: C,
    mailer: M,
    retention: Duration,
}

impl<R: UserRepository, C: RecoveryCodes, M: Mailer> RecoveryService<R, C, M> {
    /// `retention` is how long a withdrawn member can still come back.
    pub fn new(users: R, codes: C, mailer: M, retention: Duration) -> Self {
        Self {
            users,
            codes,
            mailer,
            retention,
        }
    }

    /// Mails a code if `email` belongs to a member withdrawn within the
    /// retention; does nothing otherwise.
    pub async fn request(&self, email: &Email) -> Result<(), AppError> {
        let Some(member) = self.restorable(email).await? else {
            return Ok(());
        };
        let Some(code) = self.codes.issue(email).await? else {
            return Ok(());
        };
        Ok(self
            .mailer
            .send_recovery_code(email, member.locale, &code)
            .await?)
    }

    /// Checks the code and returns the member to restore with
    /// [`RecoveryService::finish`].
    pub async fn verify(&self, email: &Email, code: &str) -> Result<String, AppError> {
        let code = code.trim().to_uppercase();
        if !self.codes.check(email, &code).await? {
            return Err(AppError::InvalidRecovery);
        }
        self.restorable(email)
            .await?
            .map(|m| m.member_id)
            .ok_or(AppError::InvalidRecovery)
    }

    /// Restores a member [`RecoveryService::verify`] returned.
    pub async fn finish(&self, member_id: &str) -> Result<(), AppError> {
        if self
            .users
            .restore(member_id, cutoff(self.retention))
            .await?
        {
            Ok(())
        } else {
            Err(AppError::InvalidRecovery)
        }
    }

    /// Drops the code of a restored member. A code left behind is harmless:
    /// it only checks against withdrawn members.
    pub async fn spend(&self, email: &Email) -> Result<(), AppError> {
        Ok(self.codes.clear(email).await?)
    }

    async fn restorable(&self, email: &Email) -> Result<Option<Restorable>, AppError> {
        Ok(self
            .users
            .find_withdrawn_since(email, cutoff(self.retention))
            .await?)
    }
}
