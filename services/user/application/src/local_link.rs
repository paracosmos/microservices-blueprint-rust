//! Linking an email and password sign-in to a signed-in member who has none
//! (an account made with Google or GitHub). A code mailed to the account
//! address proves the mailbox again before the password is stored.

use user_domain::{Email, Locale, RawPassword};

use crate::{AppError, InfraError, Mailer, PasswordHasher, RecoveryCodes, UserRepository};

/// Outcome of storing the first password of a member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalLinked {
    Linked,
    /// The member has a password already.
    AlreadyLinked,
    /// No active, unsuspended member with this id.
    NotFound,
}

pub struct LocalLinkService<R, H, C, M> {
    users: R,
    hasher: H,
    codes: C,
    mailer: M,
}

fn normalized(code: &str) -> String {
    code.trim().to_uppercase()
}

fn unavailable(e: InfraError) -> AppError {
    AppError::Unavailable(e.0)
}

impl<R: UserRepository, H: PasswordHasher, C: RecoveryCodes, M: Mailer>
    LocalLinkService<R, H, C, M>
{
    /// `codes` must not share its keys with recovery or password reset.
    pub fn new(users: R, hasher: H, codes: C, mailer: M) -> Self {
        Self {
            users,
            hasher,
            codes,
            mailer,
        }
    }

    /// Mails a code to the member's address. The mail is sent before the
    /// answer; a failed send drops the code so the member can ask again.
    pub async fn send_code(&self, member_id: &str) -> Result<(), AppError> {
        let (email, locale) = self.target(member_id).await?;
        let Some(code) = self.codes.issue(&email).await.map_err(unavailable)? else {
            return Err(AppError::CodeCooldown);
        };
        if let Err(e) = self
            .mailer
            .send_local_link_code(&email, locale, &code)
            .await
        {
            let detail = match self.codes.clear(&email).await {
                Ok(()) => e.0,
                Err(cleared) => format!("{}; the unsent code was not dropped: {}", e.0, cleared.0),
            };
            return Err(AppError::Unavailable(detail));
        }
        Ok(())
    }

    /// The password policy, checked before a code attempt is spent.
    pub fn validate(password: &str) -> Result<RawPassword, AppError> {
        Ok(RawPassword::parse(password)?)
    }

    /// Counts one check of the code.
    pub async fn check_code(&self, member_id: &str, code: &str) -> Result<(), AppError> {
        let (email, _) = self.target(member_id).await?;
        if self
            .codes
            .check(&email, &normalized(code))
            .await
            .map_err(unavailable)?
        {
            Ok(())
        } else {
            Err(AppError::InvalidLocalLinkCode)
        }
    }

    pub async fn hash(&self, password: RawPassword) -> Result<String, AppError> {
        Ok(self.hasher.hash(password).await?)
    }

    /// Spends the code, then stores the password. Returns the address the
    /// notice goes to and its language.
    pub async fn link(
        &self,
        member_id: &str,
        code: &str,
        hash: String,
    ) -> Result<(Email, Locale), AppError> {
        let (email, locale) = self.target(member_id).await?;
        if !self
            .codes
            .consume(&email, &normalized(code))
            .await
            .map_err(unavailable)?
        {
            return Err(AppError::InvalidLocalLinkCode);
        }
        match self.users.link_password(member_id, hash).await? {
            LocalLinked::Linked => Ok((email, locale)),
            LocalLinked::AlreadyLinked => Err(AppError::LocalAlreadyLinked),
            LocalLinked::NotFound => Err(AppError::NotFound),
        }
    }

    /// Tells the member that an email and password sign-in was added.
    pub async fn notify(&self, email: &Email, locale: Locale) -> Result<(), AppError> {
        Ok(self.mailer.send_local_linked(email, locale).await?)
    }

    /// The address and language of an active, unsuspended member without a password.
    async fn target(&self, member_id: &str) -> Result<(Email, Locale), AppError> {
        let user = self
            .users
            .find_active_by_id(member_id)
            .await?
            .filter(|u| !u.suspended)
            .ok_or(AppError::NotFound)?;
        match self.users.find_active_password(member_id).await? {
            None => return Err(AppError::NotFound),
            Some(Some(_)) => return Err(AppError::LocalAlreadyLinked),
            Some(None) => {}
        }
        let email = user.email.ok_or(AppError::NoEmail)?;
        Ok((email, user.locale))
    }
}
