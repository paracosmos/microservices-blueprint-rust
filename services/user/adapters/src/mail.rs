//! Mail adapter: Gmail SMTP with an app password, or a log line when mail is
//! off.
//!
//! Turned on with `mail.enabled` (`APP__MAIL__ENABLED`); the account comes
//! from `GMAIL_SMTP_EMAIL` and `GMAIL_APP_PASSWORD`, the names the Kotlin
//! services read. Amazon SES keys are reserved for a later adapter.

use std::time::Duration;

use lettre::message::header::ContentType;
use lettre::message::{Mailbox, Message};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use user_application::{CommentNotice, InfraError, Mailer};
use user_domain::Email;

const GMAIL_HOST: &str = "smtp.gmail.com";
const ACCOUNT_ENV: &str = "GMAIL_SMTP_EMAIL";
const PASSWORD_ENV: &str = "GMAIL_APP_PASSWORD";
const TIMEOUT: Duration = Duration::from_secs(5);

const RECOVERY_TEMPLATE: &str = include_str!("../templates/mail/account-recovery.html");
const COMMENT_TEMPLATE: &str = include_str!("../templates/mail/comment-notification.html");

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MailConfig {
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum MailSetupError {
    #[error("mail is enabled but {0} is empty")]
    Missing(&'static str),
    #[error("{ACCOUNT_ENV} is not a mail address: {0}")]
    BadSender(String),
    #[error("SMTP transport: {0}")]
    Transport(String),
}

/// Sends through SMTP, or only logs when mail is off.
#[derive(Clone)]
pub enum SmtpMailer {
    Off,
    Gmail(Box<Smtp>),
}

#[derive(Clone)]
pub struct Smtp {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
}

impl SmtpMailer {
    /// Builds the mailer from `cfg` and the Gmail variables; an enabled
    /// mailer without them is an error, so a bad setting stops startup.
    pub fn from_env(cfg: &MailConfig) -> Result<Self, MailSetupError> {
        if !cfg.enabled {
            return Ok(Self::Off);
        }
        let var = |name: &'static str| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or(MailSetupError::Missing(name))
        };
        let account = var(ACCOUNT_ENV)?;
        let password = var(PASSWORD_ENV)?;
        let from = account
            .trim()
            .parse::<Mailbox>()
            .map_err(|e| MailSetupError::BadSender(e.to_string()))?;
        // Port 587 with STARTTLS required, as the Kotlin services use it.
        let transport = AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(GMAIL_HOST)
            .map_err(|e| MailSetupError::Transport(e.to_string()))?
            .credentials(Credentials::new(account.trim().to_string(), password))
            .timeout(Some(TIMEOUT))
            .build();
        Ok(Self::Gmail(Box::new(Smtp { transport, from })))
    }

    async fn send(&self, to: &Email, subject: &str, html: String) -> Result<(), InfraError> {
        let Self::Gmail(smtp) = self else {
            // Off: never log the body, which may hold a recovery code.
            tracing::info!(to = %recipient_hash(to), subject, "mail is off; not sent");
            return Ok(());
        };
        let to = to
            .as_str()
            .parse::<Mailbox>()
            .map_err(|e| InfraError(format!("recipient: {e}")))?;
        let message = Message::builder()
            .from(smtp.from.clone())
            .to(to)
            .subject(subject)
            .header(ContentType::TEXT_HTML)
            .body(html)
            .map_err(|e| InfraError(format!("building mail: {e}")))?;
        smtp.transport
            .send(message)
            .await
            .map_err(|e| InfraError(format!("SMTP: {e}")))?;
        Ok(())
    }
}

impl Mailer for SmtpMailer {
    async fn send_recovery_code(&self, to: &Email, code: &str) -> Result<(), InfraError> {
        let html = render(RECOVERY_TEMPLATE, &[("code", code)]);
        self.send(to, "계정 복구 코드", html).await
    }

    async fn send_comment_notice(&self, to: &Email, n: &CommentNotice) -> Result<(), InfraError> {
        let html = render(
            COMMENT_TEMPLATE,
            &[
                ("receiverName", &n.receiver_name),
                ("commenterName", &n.commenter_name),
                ("postUrl", &n.post_url),
            ],
        );
        self.send(to, "댓글이 달렸어요", html).await
    }
}

/// Logs name a recipient by a short hash, never by address.
fn recipient_hash(to: &Email) -> String {
    let digest = Sha256::digest(to.as_str().as_bytes());
    digest[..6].iter().map(|b| format!("{b:02x}")).collect()
}

/// Fills `{{name}}` placeholders with HTML-escaped values.
fn render(template: &str, values: &[(&str, &str)]) -> String {
    values
        .iter()
        .fold(template.to_string(), |html, (name, value)| {
            html.replace(&format!("{{{{{name}}}}}"), &escape(value))
        })
}

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_are_filled_and_escaped() {
        let html = render(
            COMMENT_TEMPLATE,
            &[
                ("receiverName", "<b>kim</b>"),
                ("commenterName", "lee & park"),
                ("postUrl", "https://web.example/posts/1\"x"),
            ],
        );
        assert!(html.contains("<b>&lt;b&gt;kim&lt;/b&gt;</b>님"));
        assert!(html.contains("lee &amp; park"));
        assert!(html.contains(r#"href="https://web.example/posts/1&quot;x""#));
        assert!(!html.contains("{{"), "every placeholder is filled");
        assert!(render(RECOVERY_TEMPLATE, &[("code", "AB12")]).contains(">AB12</span>"));
    }

    #[test]
    fn mail_off_needs_no_account_and_on_needs_one() {
        assert!(matches!(
            SmtpMailer::from_env(&MailConfig::default()),
            Ok(SmtpMailer::Off)
        ));
        // Assumes the test environment does not set the Gmail variables.
        if std::env::var_os(ACCOUNT_ENV).is_none() {
            assert!(matches!(
                SmtpMailer::from_env(&MailConfig { enabled: true }),
                Err(MailSetupError::Missing(ACCOUNT_ENV))
            ));
        }
    }

    #[tokio::test]
    async fn mail_off_sends_nothing_and_succeeds() {
        let to = Email::parse("a@example.com").unwrap();
        SmtpMailer::Off
            .send_recovery_code(&to, "AB12")
            .await
            .unwrap();
        assert_eq!(recipient_hash(&to).len(), 12);
    }
}
