//! Verifying the email of a password sign-up with a link mailed to it.
//!
//! Only the signed-in member confirms: a verified email lets a provider
//! account with the same email link itself, so a link opened by someone else
//! must not verify an account they do not control (pre-hijacking defence).

use std::future::Future;

use user_domain::{Email, Locale};

use crate::{AppError, InfraError, Mailer, UserRepository};

/// Outcome of asking for a verification token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenIssue {
    Issued(String),
    /// Too soon, or a daily limit is reached.
    Wait {
        retry_after_secs: u64,
    },
}

/// Tokens that verify a member's email. Implementations keep only a hash and
/// limit how many are issued.
pub trait VerificationTokens: Send + Sync + 'static {
    fn issue(&self, member_id: &str)
    -> impl Future<Output = Result<TokenIssue, InfraError>> + Send;
    /// The member a live token was issued to.
    fn owner(&self, token: &str)
    -> impl Future<Output = Result<Option<String>, InfraError>> + Send;
    fn drop_token(&self, token: &str) -> impl Future<Output = Result<(), InfraError>> + Send;
}

/// A verification mail ready to be sent.
pub struct VerificationMail {
    to: Email,
    locale: Locale,
    link: String,
}

pub struct EmailVerificationService<R, K, M> {
    users: R,
    tokens: K,
    mailer: M,
    web_origin: String,
}

fn unavailable(e: InfraError) -> AppError {
    AppError::Unavailable(e.0)
}

impl<R: UserRepository, K: VerificationTokens, M: Mailer> EmailVerificationService<R, K, M> {
    /// `web_origin` serves `/verify-email`.
    pub fn new(users: R, tokens: K, mailer: M, web_origin: &str) -> Self {
        Self {
            users,
            tokens,
            mailer,
            web_origin: web_origin.trim_end_matches('/').to_string(),
        }
    }

    /// Issues a token for an active member whose email is not verified.
    pub async fn prepare(&self, member_id: &str) -> Result<VerificationMail, AppError> {
        let methods = self.users.sign_in_methods(member_id).await?;
        if methods.ok_or(AppError::NotFound)?.email_verified {
            return Err(AppError::EmailAlreadyVerified);
        }
        let member = self.users.find_active_by_id(member_id).await?;
        let member = member.ok_or(AppError::NotFound)?;
        let to = member.email.ok_or(AppError::NotFound)?;
        match self.tokens.issue(member_id).await.map_err(unavailable)? {
            // In the fragment, which browsers keep out of requests and the Referer header.
            TokenIssue::Issued(token) => Ok(VerificationMail {
                to,
                locale: member.locale,
                link: format!("{}/verify-email#token={token}", self.web_origin),
            }),
            TokenIssue::Wait { retry_after_secs } => {
                Err(AppError::VerificationMailLimit { retry_after_secs })
            }
        }
    }

    pub async fn send(&self, mail: &VerificationMail) -> Result<(), AppError> {
        Ok(self
            .mailer
            .send_email_verification(&mail.to, mail.locale, &mail.link)
            .await?)
    }

    /// Verifies the email of the member the token was issued to. Returns
    /// whether the token was used; a member already verified needs none. The
    /// token stays, so a failed attempt can be repeated with the same link.
    pub async fn confirm(&self, member_id: &str, token: &str) -> Result<bool, AppError> {
        let methods = self.users.sign_in_methods(member_id).await?;
        if methods
            .ok_or(AppError::InvalidEmailVerification)?
            .email_verified
        {
            return Ok(false);
        }
        let owner = self.tokens.owner(token).await.map_err(unavailable)?;
        if owner.as_deref() != Some(member_id) || !self.users.verify_email(member_id).await? {
            return Err(AppError::InvalidEmailVerification);
        }
        Ok(true)
    }

    /// Drops a used token. One left behind is harmless: it only verifies the
    /// same member again.
    pub async fn spend(&self, token: &str) -> Result<(), AppError> {
        Ok(self.tokens.drop_token(token).await?)
    }
}
