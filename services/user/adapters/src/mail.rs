//! Mail adapter: Resend (HTTPS API) or Gmail SMTP, or a log line when mail is
//! off.
//!
//! Turned on with `mail.enabled` (`APP__MAIL__ENABLED`); `mail.provider`
//! picks the sender. Resend reads `RESEND_API_KEY`, Gmail reads
//! `GMAIL_SMTP_EMAIL` and `GMAIL_APP_PASSWORD`, the names the Kotlin services
//! read. The Amazon SES keys only hold a place for a later adapter.

use std::time::Duration;

use lettre::message::header::ContentType;
use lettre::message::{Mailbox, Message};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde::Deserialize;
use user_application::{CommentNotice, InfraError, Mailer};
use user_domain::{Email, Locale};

const GMAIL_HOST: &str = "smtp.gmail.com";
const ACCOUNT_ENV: &str = "GMAIL_SMTP_EMAIL";
const PASSWORD_ENV: &str = "GMAIL_APP_PASSWORD";
const RESEND_URL: &str = "https://api.resend.com/emails";
const RESEND_KEY_ENV: &str = "RESEND_API_KEY";
const FROM_ENV: &str = "APP__MAIL__FROM";
/// Resend answers 403 to a request without a User-Agent.
const USER_AGENT: &str = "blueprint-user";
const TIMEOUT: Duration = Duration::from_secs(5);

/// Subject and HTML of one kind of mail in one language.
struct Template {
    subject: &'static str,
    html: &'static str,
}

macro_rules! templates {
    ($name:ident, $file:literal, $ko:literal, $en:literal) => {
        fn $name(locale: Locale) -> Template {
            match locale {
                Locale::Ko => Template {
                    subject: $ko,
                    html: include_str!(concat!("../templates/mail/ko/", $file)),
                },
                Locale::En => Template {
                    subject: $en,
                    html: include_str!(concat!("../templates/mail/en/", $file)),
                },
            }
        }
    };
}

templates!(
    recovery,
    "account-recovery.html",
    "계정 복구 코드",
    "Your account recovery code"
);
templates!(
    reset,
    "password-reset.html",
    "비밀번호 재설정 코드",
    "Your password reset code"
);
templates!(
    changed,
    "password-changed.html",
    "비밀번호가 변경되었습니다",
    "Your password was changed"
);
templates!(
    local_link,
    "local-link-code.html",
    "로그인 수단 추가 코드",
    "Your code to add a sign-in method"
);
templates!(
    local_linked,
    "local-linked.html",
    "이메일·비밀번호 로그인이 추가되었습니다",
    "Email and password sign-in was added"
);
templates!(
    verification,
    "email-verification.html",
    "이메일 주소를 인증해 주세요",
    "Verify your email address"
);
templates!(
    comment,
    "comment-notification.html",
    "댓글이 달렸어요",
    "New comment on your post"
);

#[derive(Debug, Clone, Deserialize)]
pub struct MailConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub provider: MailProvider,
    /// Sender, an address or `Name <address>`. Required with Resend; Gmail
    /// falls back to its account.
    #[serde(default)]
    pub from: String,
    /// Verification mails a day for all members together, so sign-ups cannot
    /// use up the quota that password resets need.
    #[serde(default = "default_verification_daily_limit")]
    pub verification_daily_limit: u64,
}

fn default_verification_daily_limit() -> u64 {
    50
}

impl Default for MailConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: MailProvider::default(),
            from: String::new(),
            verification_daily_limit: default_verification_daily_limit(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MailProvider {
    #[default]
    Resend,
    Gmail,
}

#[derive(Debug, thiserror::Error)]
pub enum MailSetupError {
    #[error("mail is enabled but {0} is empty")]
    Missing(&'static str),
    #[error("{0} is not a mail address: {1}")]
    BadSender(&'static str, String),
    #[error("{RESEND_KEY_ENV} has characters a header cannot carry")]
    BadKey,
    #[error("SMTP transport: {0}")]
    Transport(String),
    #[error("HTTP client: {0}")]
    Client(String),
}

/// Sends through the configured provider, or only logs when mail is off.
#[derive(Clone)]
pub enum MailSender {
    Off,
    Gmail(Box<Smtp>),
    Resend(Resend),
}

#[derive(Clone)]
pub struct Smtp {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
}

#[derive(Clone)]
pub struct Resend {
    http: reqwest::Client,
    url: String,
    from: String,
}

/// Error body of Resend; only its documented name is read.
#[derive(Deserialize)]
struct ResendError {
    name: String,
}

impl MailSender {
    /// Builds the sender from `cfg` and the provider's variables; an enabled
    /// sender without them is an error, so a bad setting stops startup.
    pub fn from_env(cfg: &MailConfig) -> Result<Self, MailSetupError> {
        Self::build(cfg, |name| std::env::var(name).ok())
    }

    fn build(
        cfg: &MailConfig,
        env: impl Fn(&'static str) -> Option<String>,
    ) -> Result<Self, MailSetupError> {
        if !cfg.enabled {
            return Ok(Self::Off);
        }
        let var = |name: &'static str| {
            env(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .ok_or(MailSetupError::Missing(name))
        };
        let from = cfg.from.trim();
        match cfg.provider {
            MailProvider::Resend => {
                let key = var(RESEND_KEY_ENV)?;
                if from.is_empty() {
                    return Err(MailSetupError::Missing(FROM_ENV));
                }
                mailbox(FROM_ENV, from)?;
                Ok(Self::Resend(Resend::new(RESEND_URL, &key, from, TIMEOUT)?))
            }
            MailProvider::Gmail => {
                let account = var(ACCOUNT_ENV)?;
                let password = var(PASSWORD_ENV)?;
                let from = if from.is_empty() {
                    mailbox(ACCOUNT_ENV, &account)?
                } else {
                    mailbox(FROM_ENV, from)?
                };
                // Port 587 with STARTTLS required, as the Kotlin services use it.
                let transport = AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(GMAIL_HOST)
                    .map_err(|e| MailSetupError::Transport(e.to_string()))?
                    .credentials(Credentials::new(account, password))
                    .timeout(Some(TIMEOUT))
                    .build();
                Ok(Self::Gmail(Box::new(Smtp { transport, from })))
            }
        }
    }

    async fn send_filled(
        &self,
        to: &Email,
        template: Template,
        values: &[(&str, &str)],
    ) -> Result<(), InfraError> {
        self.send(to, template.subject, render(template.html, values))
            .await
    }

    async fn send(&self, to: &Email, subject: &str, html: String) -> Result<(), InfraError> {
        match self {
            Self::Off => {
                // Log neither the recipient nor the body, which may hold a code.
                tracing::info!(subject, "mail is off; not sent");
                Ok(())
            }
            Self::Gmail(smtp) => smtp.send(to, subject, html).await,
            Self::Resend(resend) => resend.send(to, subject, &html).await,
        }
    }
}

fn mailbox(name: &'static str, value: &str) -> Result<Mailbox, MailSetupError> {
    value
        .parse()
        .map_err(|e: lettre::address::AddressError| MailSetupError::BadSender(name, e.to_string()))
}

impl Smtp {
    async fn send(&self, to: &Email, subject: &str, html: String) -> Result<(), InfraError> {
        let message = message(self.from.clone(), to, subject, html)?;
        self.transport
            .send(message)
            .await
            .map_err(|e| InfraError(format!("SMTP: {e}")))?;
        Ok(())
    }
}

fn message(from: Mailbox, to: &Email, subject: &str, html: String) -> Result<Message, InfraError> {
    let to = to
        .as_str()
        .parse::<Mailbox>()
        .map_err(|e| InfraError(format!("recipient: {e}")))?;
    Message::builder()
        .from(from)
        .to(to)
        .subject(subject)
        .header(ContentType::TEXT_HTML)
        .body(html)
        .map_err(|e| InfraError(format!("building mail: {e}")))
}

impl Resend {
    fn new(url: &str, key: &str, from: &str, timeout: Duration) -> Result<Self, MailSetupError> {
        let mut auth =
            HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| MailSetupError::BadKey)?;
        auth.set_sensitive(true);
        let http = reqwest::Client::builder()
            .default_headers(HeaderMap::from_iter([(AUTHORIZATION, auth)]))
            .user_agent(USER_AGENT)
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| MailSetupError::Client(e.to_string()))?;
        Ok(Self {
            http,
            url: url.to_string(),
            from: from.to_string(),
        })
    }

    /// Failures name the status and Resend's error name, never the recipient.
    async fn send(&self, to: &Email, subject: &str, html: &str) -> Result<(), InfraError> {
        let res = self
            .http
            .post(&self.url)
            .json(&serde_json::json!({
                "from": self.from,
                "to": to.as_str(),
                "subject": subject,
                "html": html,
            }))
            .send()
            .await
            .map_err(|e| InfraError(format!("Resend: {e}")))?;
        let status = res.status();
        if status.is_success() {
            return Ok(());
        }
        let name = res
            .json::<ResendError>()
            .await
            .ok()
            .map(|e| e.name)
            .filter(|n| n.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
            .unwrap_or_default();
        if let Some(quota) = exhausted_quota(&name) {
            tracing::error!(quota, "mail quota exceeded");
        }
        Err(InfraError(format!("Resend answered {status} {name}")))
    }
}

/// The sending quota a Resend error name says is used up.
fn exhausted_quota(name: &str) -> Option<&'static str> {
    match name {
        "daily_quota_exceeded" => Some("daily"),
        "monthly_quota_exceeded" => Some("monthly"),
        _ => None,
    }
}

impl Mailer for MailSender {
    async fn send_recovery_code(
        &self,
        to: &Email,
        locale: Locale,
        code: &str,
    ) -> Result<(), InfraError> {
        self.send_filled(to, recovery(locale), &[("code", code)])
            .await
    }

    async fn send_password_reset_code(
        &self,
        to: &Email,
        locale: Locale,
        code: &str,
    ) -> Result<(), InfraError> {
        self.send_filled(to, reset(locale), &[("code", code)]).await
    }

    async fn send_password_changed(&self, to: &Email, locale: Locale) -> Result<(), InfraError> {
        self.send_filled(to, changed(locale), &[]).await
    }

    async fn send_local_link_code(
        &self,
        to: &Email,
        locale: Locale,
        code: &str,
    ) -> Result<(), InfraError> {
        self.send_filled(to, local_link(locale), &[("code", code)])
            .await
    }

    async fn send_local_linked(&self, to: &Email, locale: Locale) -> Result<(), InfraError> {
        self.send_filled(to, local_linked(locale), &[]).await
    }

    async fn send_email_verification(
        &self,
        to: &Email,
        locale: Locale,
        link: &str,
    ) -> Result<(), InfraError> {
        self.send_filled(to, verification(locale), &[("link", link)])
            .await
    }

    async fn send_comment_notice(
        &self,
        to: &Email,
        locale: Locale,
        n: &CommentNotice,
    ) -> Result<(), InfraError> {
        let values = [
            ("receiverName", n.receiver_name.as_str()),
            ("commenterName", &n.commenter_name),
            ("postUrl", &n.post_url),
        ];
        self.send_filled(to, comment(locale), &values).await
    }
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
        let values = [
            ("receiverName", "<b>kim</b>"),
            ("commenterName", "lee & park"),
            ("postUrl", "https://web.example/posts/1\"x"),
        ];
        for (locale, greeting) in [
            (Locale::Ko, "<b>&lt;b&gt;kim&lt;/b&gt;</b>님"),
            (Locale::En, "Hi <b>&lt;b&gt;kim&lt;/b&gt;</b>"),
        ] {
            let html = render(comment(locale).html, &values);
            assert!(html.contains(greeting), "{html}");
            assert!(html.contains("lee &amp; park"));
            assert!(html.contains(r#"href="https://web.example/posts/1&quot;x""#));
            assert!(!html.contains("{{"), "every placeholder is filled");
            for template in [recovery(locale), reset(locale), local_link(locale)] {
                let html = render(template.html, &[("code", "AB12")]);
                assert!(html.contains(">AB12</span>") && !html.contains("{{"));
            }
            let link = "https://web.example/verify-email#token=AB-12_x";
            let html = render(verification(locale).html, &[("link", link)]);
            assert!(html.contains(&format!("href=\"{link}\"")) && !html.contains("{{"));
            for template in [changed(locale), local_linked(locale)] {
                assert!(!template.html.contains("{{"));
            }
        }
    }

    #[test]
    fn every_mail_is_written_in_its_language() {
        let hangul = |text: &str| text.chars().any(|c| ('가'..='힣').contains(&c));
        for template in [
            recovery,
            reset,
            changed,
            local_link,
            local_linked,
            verification,
            comment,
        ] {
            for locale in [Locale::Ko, Locale::En] {
                let Template { subject, html } = template(locale);
                let korean = locale == Locale::Ko;
                assert_eq!(hangul(subject), korean, "{subject}");
                assert_eq!(hangul(html), korean, "{subject}");
                assert!(html.contains(&format!("<html lang=\"{}\">", locale.as_str())));
            }
        }
    }

    fn cfg(provider: MailProvider, from: &str) -> MailConfig {
        MailConfig {
            enabled: true,
            provider,
            from: from.into(),
            ..MailConfig::default()
        }
    }

    fn setup_error(cfg: &MailConfig, vars: &[(&str, &str)]) -> String {
        match MailSender::build(cfg, |name| {
            vars.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_string())
        }) {
            Ok(_) => String::new(),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn mail_off_needs_no_settings() {
        assert!(matches!(
            MailSender::build(&MailConfig::default(), |_| None),
            Ok(MailSender::Off)
        ));
    }

    #[test]
    fn resend_is_the_default_and_an_unknown_provider_is_refused() {
        let parse = |json: &str| serde_json::from_str::<MailConfig>(json);
        assert_eq!(parse("{}").unwrap().provider, MailProvider::Resend);
        assert_eq!(
            parse(r#"{"provider":"gmail"}"#).unwrap().provider,
            MailProvider::Gmail
        );
        assert!(parse(r#"{"provider":"ses"}"#).is_err());
    }

    #[test]
    fn resend_needs_a_key_and_a_sender() {
        let key = [(RESEND_KEY_ENV, "re_test")];
        let with = |from| cfg(MailProvider::Resend, from);
        assert!(setup_error(&with("a@example.com"), &[]).contains(RESEND_KEY_ENV));
        assert!(setup_error(&with(" "), &key).contains(FROM_ENV));
        assert!(setup_error(&with("not an address"), &key).contains(FROM_ENV));
        assert_eq!(setup_error(&with("블루프린트 <a@example.com>"), &key), "");
        let bad = setup_error(&with("a@example.com"), &[(RESEND_KEY_ENV, "re_\nsecret")]);
        assert!(bad.contains(RESEND_KEY_ENV) && !bad.contains("secret"));
    }

    #[test]
    fn gmail_needs_an_account_and_sends_as_it_unless_told_otherwise() {
        let vars = [(ACCOUNT_ENV, "a@example.com"), (PASSWORD_ENV, "pw")];
        assert!(setup_error(&cfg(MailProvider::Gmail, ""), &[]).contains(ACCOUNT_ENV));
        assert!(setup_error(&cfg(MailProvider::Gmail, ""), &vars[..1]).contains(PASSWORD_ENV));
        for (from, expected) in [("", "a@example.com"), ("b@example.com", "b@example.com")] {
            let sender = MailSender::build(&cfg(MailProvider::Gmail, from), |name| {
                vars.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| v.to_string())
            });
            let Ok(MailSender::Gmail(smtp)) = sender else {
                panic!("expected Gmail");
            };
            assert_eq!(smtp.from.email.to_string(), expected);
        }
    }

    #[test]
    fn a_korean_sender_name_is_encoded_in_the_smtp_header() {
        let from = mailbox(FROM_ENV, "블루프린트 <a@example.com>").unwrap();
        let to = Email::parse("b@example.com").unwrap();
        let raw = message(from, &to, "제목", String::new())
            .unwrap()
            .formatted();
        let raw = String::from_utf8(raw).unwrap();
        let header = raw.lines().find(|l| l.starts_with("From:")).unwrap();
        assert!(header.is_ascii() && header.contains("=?utf-8?"), "{header}");
    }

    #[tokio::test]
    async fn mail_off_sends_nothing_and_succeeds() {
        let to = Email::parse("a@example.com").unwrap();
        MailSender::Off
            .send_recovery_code(&to, Locale::Ko, "AB12")
            .await
            .unwrap();
    }

    type Seen = std::sync::Arc<std::sync::Mutex<Option<(HeaderMap, serde_json::Value)>>>;

    const FROM: &str = "Blueprint <no-reply@example.com>";

    /// A local stand-in for the Resend API that answers `status` and `body`;
    /// a redirect leads to a page that answers 200.
    async fn resend_answering(status: u16, body: &'static str) -> (MailSender, Seen) {
        let seen = Seen::default();
        let log = seen.clone();
        let handler = move |headers: HeaderMap, axum::Json(sent): axum::Json<serde_json::Value>| async move {
            *log.lock().unwrap() = Some((headers, sent));
            let status = axum::http::StatusCode::from_u16(status).unwrap();
            (status, [("location", "/elsewhere")], body)
        };
        let app = axum::Router::new()
            .route("/emails", axum::routing::post(handler))
            .route("/elsewhere", axum::routing::any(|| async {}));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/emails", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let resend = Resend::new(&url, "re_secret", FROM, TIMEOUT).unwrap();
        (MailSender::Resend(resend), seen)
    }

    #[tokio::test]
    async fn resend_gets_the_documented_request() {
        let (sender, seen) = resend_answering(200, r#"{"id":"1"}"#).await;
        let to = Email::parse("kim@example.com").unwrap();
        sender
            .send_recovery_code(&to, Locale::Ko, "AB12CD34")
            .await
            .unwrap();
        let (headers, body) = seen.lock().unwrap().take().unwrap();
        assert_eq!(headers[AUTHORIZATION], "Bearer re_secret");
        assert_eq!(headers[reqwest::header::USER_AGENT], USER_AGENT);
        assert_eq!(body["from"], FROM);
        assert_eq!(body["to"], "kim@example.com");
        assert_eq!(body["subject"], "계정 복구 코드");
        assert!(body["html"].as_str().unwrap().contains("AB12CD34"));
    }

    #[tokio::test]
    async fn a_resend_failure_names_the_error_but_no_secret_or_recipient() {
        let to = Email::parse("kim@example.com").unwrap();
        for (status, body, expected) in [
            (
                422,
                r#"{"name":"validation_error","message":"kim@example.com is bad"}"#,
                "422 Unprocessable Entity validation_error",
            ),
            (
                429,
                r#"{"name":"daily_quota_exceeded","message":"x"}"#,
                "429 Too Many Requests daily_quota_exceeded",
            ),
            (500, "kim@example.com", "500 Internal Server Error"),
            (302, "", "302 Found"),
        ] {
            let (sender, _) = resend_answering(status, body).await;
            let error = sender
                .send_recovery_code(&to, Locale::Ko, "AB12CD34")
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
            for hidden in ["kim@example.com", "re_secret", "AB12CD34"] {
                assert!(!error.contains(hidden), "{error}");
            }
        }
    }

    #[tokio::test]
    async fn resend_that_does_not_answer_is_given_up() {
        // Connections wait in its backlog and are never answered.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/emails", silent.local_addr().unwrap());
        let resend = Resend::new(&url, "re_secret", FROM, Duration::from_millis(50)).unwrap();
        let to = Email::parse("kim@example.com").unwrap();
        let sent = resend.send(&to, "subject", "AB12CD34");
        let error = tokio::time::timeout(Duration::from_secs(5), sent)
            .await
            .expect("gives up on its own")
            .unwrap_err()
            .to_string();
        assert!(!error.contains("kim@example.com") && !error.contains("AB12CD34"));
    }

    #[test]
    fn only_the_sending_quotas_count_as_exhausted() {
        assert_eq!(exhausted_quota("daily_quota_exceeded"), Some("daily"));
        assert_eq!(exhausted_quota("monthly_quota_exceeded"), Some("monthly"));
        assert_eq!(exhausted_quota("rate_limit_exceeded"), None);
    }
}
