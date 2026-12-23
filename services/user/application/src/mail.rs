//! Mail to members: the port and the comment notice use case.

use std::future::Future;

use user_domain::{Email, Locale};

use crate::{AppError, CommentCreated, InfraError, UserRepository};

/// A comment notice for a post author.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentNotice {
    pub receiver_name: String,
    pub commenter_name: String,
    pub post_url: String,
}

/// Sends mail. Implementations render the message for each kind and language.
pub trait Mailer: Send + Sync + 'static {
    /// The one-time code that restores a withdrawn account.
    fn send_recovery_code(
        &self,
        to: &Email,
        locale: Locale,
        code: &str,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// The one-time code that resets a forgotten password.
    fn send_password_reset_code(
        &self,
        to: &Email,
        locale: Locale,
        code: &str,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// The notice that the password was reset.
    fn send_password_changed(
        &self,
        to: &Email,
        locale: Locale,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// The one-time code that links an email and password sign-in.
    fn send_local_link_code(
        &self,
        to: &Email,
        locale: Locale,
        code: &str,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// The notice that an email and password sign-in was added.
    fn send_local_linked(
        &self,
        to: &Email,
        locale: Locale,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// The link that verifies the address of a new account.
    fn send_email_verification(
        &self,
        to: &Email,
        locale: Locale,
        link: &str,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    fn send_comment_notice(
        &self,
        to: &Email,
        locale: Locale,
        notice: &CommentNotice,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
}

/// Shown when the commenter is gone by the time the notice is sent.
pub(crate) fn unknown_commenter(locale: Locale) -> &'static str {
    match locale {
        Locale::Ko => "누군가",
        Locale::En => "Someone",
    }
}

pub struct MailService<R, M> {
    users: R,
    mailer: M,
    post_url_base: String,
}

impl<R: UserRepository, M: Mailer> MailService<R, M> {
    /// `post_url_base` is the web origin that serves `/posts/{id}`.
    pub fn new(users: R, mailer: M, post_url_base: &str) -> Self {
        Self {
            users,
            mailer,
            post_url_base: post_url_base.trim_end_matches('/').to_string(),
        }
    }

    /// Mails the post author about a new comment. Call it once per stored
    /// notification. Authors without an email, suspended or no longer active
    /// get none.
    pub async fn comment_notice(&self, e: &CommentCreated) -> Result<(), AppError> {
        let author = self.users.find_active_by_id(&e.post_author_id).await?;
        let Some(author) = author.filter(|a| !a.suspended) else {
            return Ok(());
        };
        let Some(to) = author.email else {
            return Ok(());
        };
        let commenter_name = self
            .users
            .find_active_by_id(&e.commenter_id)
            .await?
            .map_or_else(
                || unknown_commenter(author.locale).to_string(),
                |u| u.nickname.as_str().to_string(),
            );
        let notice = CommentNotice {
            receiver_name: author.nickname.as_str().to_string(),
            commenter_name,
            post_url: format!("{}/posts/{}", self.post_url_base, path_segment(&e.post_id)),
        };
        Ok(self
            .mailer
            .send_comment_notice(&to, author.locale, &notice)
            .await?)
    }
}

/// Percent-encodes everything but RFC 3986 unreserved characters.
pub(crate) fn path_segment(raw: &str) -> String {
    raw.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
