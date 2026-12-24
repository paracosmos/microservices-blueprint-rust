//! Web push: the ports and the subscribe, unsubscribe and send use cases.

use std::future::Future;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::future::join_all;

use user_domain::Locale;

use crate::mail::{path_segment, unknown_commenter};
use crate::{AppError, CommentCreated, InfraError, UserRepository};

/// Longest endpoint URL kept (the column width).
pub const MAX_ENDPOINT_LEN: usize = 500;
/// Most subscriptions one send reaches: the member's latest ones.
pub const MAX_TARGETS: u64 = 10;
/// Most subscriptions kept per member; older ones are deleted.
pub const MAX_SUBSCRIPTIONS: u64 = 20;
/// Length of the subscription's P-256 public key (uncompressed point).
pub const P256DH_LEN: usize = 65;
/// Length of the subscription's authentication secret.
pub const AUTH_LEN: usize = 16;

/// Push services a subscription may point at, so the server never sends to
/// an address a client picked (SSRF). An entry starting with `.` matches
/// any subdomain.
pub const PUSH_SERVICE_HOSTS: &[&str] = &[
    "fcm.googleapis.com",
    "updates.push.services.mozilla.com",
    ".notify.windows.com",
    ".push.apple.com",
];

/// A browser's push subscription (W3C Push API `PushSubscription`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushSubscription {
    pub endpoint: String,
    /// base64url P-256 public key of the browser.
    pub p256dh: String,
    /// base64url authentication secret.
    pub auth: String,
}

impl PushSubscription {
    /// Checks the endpoint against [`PUSH_SERVICE_HOSTS`] and the key sizes.
    pub fn parse(endpoint: &str, p256dh: &str, auth: &str) -> Result<Self, AppError> {
        let endpoint = endpoint.trim();
        if !is_push_service(endpoint) {
            return Err(AppError::InvalidQuery(
                "endpoint must be an https URL of a known push service".into(),
            ));
        }
        let p256dh = key(p256dh, "keys.p256dh", P256DH_LEN)?;
        let auth = key(auth, "keys.auth", AUTH_LEN)?;
        Ok(Self {
            endpoint: endpoint.to_string(),
            p256dh,
            auth,
        })
    }
}

fn key(value: &str, name: &str, len: usize) -> Result<String, AppError> {
    let value = value.trim().trim_end_matches('=');
    match URL_SAFE_NO_PAD.decode(value) {
        Ok(bytes) if bytes.len() == len => Ok(value.to_string()),
        _ => Err(AppError::InvalidQuery(format!(
            "{name} must be {len} bytes in base64url"
        ))),
    }
}

/// Whether `endpoint` is an https URL, without credentials or a port other
/// than 443, on a host in [`PUSH_SERVICE_HOSTS`].
pub fn is_push_service(endpoint: &str) -> bool {
    let Some(host) = https_host(endpoint, MAX_ENDPOINT_LEN) else {
        return false;
    };
    PUSH_SERVICE_HOSTS
        .iter()
        .any(|allowed| match allowed.strip_prefix('.') {
            Some(parent) => host
                .strip_suffix(parent)
                .is_some_and(|sub| sub.len() > 1 && sub.ends_with('.')),
            None => host == *allowed,
        })
}

/// The host name of an https address of at most `max` bytes, without
/// credentials or a port of its own.
pub(crate) fn https_host(address: &str, max: usize) -> Option<String> {
    // The parser drops tabs and newlines; refuse them so the stored string
    // is the address contacted.
    if address.len() > max || address.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let url = url::Url::parse(address).ok()?;
    let plain = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none_or(|p| p == 443);
    match url.host() {
        Some(url::Host::Domain(host)) if plain => Some(host.to_string()),
        _ => None,
    }
}

/// What the push service said about one message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Delivered,
    /// Push is off; nothing was sent.
    Skipped,
    /// The subscription expired or was removed (404 or 410, RFC 8030 section 7.3).
    Gone,
}

pub trait PushSubscriptions: Send + Sync + 'static {
    /// Saves the subscription as active for `user_id` and deletes the
    /// member's rows beyond the latest `keep`. An endpoint seen before moves
    /// to this member with the new keys.
    fn save(
        &self,
        user_id: &str,
        sub: &PushSubscription,
        keep: u64,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Deactivates the endpoint if it belongs to `user_id`.
    fn deactivate(
        &self,
        user_id: &str,
        endpoint: &str,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Deactivates the endpoint whoever holds it.
    fn deactivate_endpoint(
        &self,
        endpoint: &str,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// The member's active subscriptions, latest first.
    fn active_for(
        &self,
        user_id: &str,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<PushSubscription>, InfraError>> + Send;
}

/// Encrypts and sends one message to a push service.
pub trait PushSender: Send + Sync + 'static {
    fn send(
        &self,
        sub: &PushSubscription,
        payload: &[u8],
    ) -> impl Future<Output = Result<Delivery, InfraError>> + Send;
}

/// The text of a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushNotice {
    pub title: String,
    pub body: String,
}

/// Outcome of a send to every subscription of a member.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PushReport {
    pub delivered: usize,
    pub skipped: usize,
    pub gone: usize,
    /// One message per failed send, for the log.
    pub failed: Vec<String>,
}

pub struct PushService<S, P, R> {
    subscriptions: S,
    sender: P,
    users: R,
}

impl<S: PushSubscriptions, P: PushSender, R: UserRepository> PushService<S, P, R> {
    pub fn new(subscriptions: S, sender: P, users: R) -> Self {
        Self {
            subscriptions,
            sender,
            users,
        }
    }

    /// COMPROMISE (shared browsers): an endpoint already held by another
    /// member moves to the caller, so whoever learns an endpoint URL can take
    /// it over. Endpoints are unguessable capability URLs.
    pub async fn subscribe(&self, user_id: &str, sub: &PushSubscription) -> Result<(), AppError> {
        if self.users.find_active_by_id(user_id).await?.is_none() {
            return Err(AppError::NotFound);
        }
        Ok(self
            .subscriptions
            .save(user_id, sub, MAX_SUBSCRIPTIONS)
            .await?)
    }

    /// Idempotent: an unknown endpoint or one of another member is left alone.
    pub async fn unsubscribe(&self, user_id: &str, endpoint: &str) -> Result<(), AppError> {
        Ok(self
            .subscriptions
            .deactivate(user_id, endpoint.trim())
            .await?)
    }

    /// Sends `{"title","body","url"?}` to the latest subscriptions of an
    /// active member, side by side, and deactivates the ones the push service
    /// reports gone. `url` is a path on the web origin the notification opens.
    /// `notice` writes the text in the member's language. A withdrawn or
    /// suspended member gets nothing.
    pub async fn send_to(
        &self,
        user_id: &str,
        notice: impl FnOnce(Locale) -> PushNotice + Send,
        url: Option<&str>,
    ) -> Result<PushReport, AppError> {
        let mut report = PushReport::default();
        let member = self.users.find_active_by_id(user_id).await?;
        let Some(member) = member.filter(|m| !m.suspended) else {
            return Ok(report);
        };
        let targets = self.subscriptions.active_for(user_id, MAX_TARGETS).await?;
        let PushNotice { title, body } = notice(member.locale);
        let payload = notice_payload(&title, &body, url);
        let payload = payload.as_bytes();
        let sends = targets.iter().map(|sub| async move {
            let outcome = self.sender.send(sub, payload).await;
            let cleanup = match outcome {
                Ok(Delivery::Gone) => self
                    .subscriptions
                    .deactivate_endpoint(&sub.endpoint)
                    .await
                    .err(),
                _ => None,
            };
            (outcome, cleanup)
        });
        for (outcome, cleanup) in join_all(sends).await {
            match outcome {
                Ok(Delivery::Delivered) => report.delivered += 1,
                Ok(Delivery::Skipped) => report.skipped += 1,
                Ok(Delivery::Gone) => report.gone += 1,
                Err(e) => report.failed.push(e.to_string()),
            }
            if let Some(e) = cleanup {
                report.failed.push(format!("deactivate: {e}"));
            }
        }
        Ok(report)
    }

    /// Tells the post author about a new comment. Call it once per stored
    /// notification.
    pub async fn comment_notice(&self, e: &CommentCreated) -> Result<PushReport, AppError> {
        let commenter = self
            .users
            .find_active_by_id(&e.commenter_id)
            .await?
            .map(|u| u.nickname.as_str().to_string());
        self.send_to(
            &e.post_author_id,
            |locale| comment_text(locale, commenter.as_deref()),
            Some(&format!("/posts/{}", path_segment(&e.post_id))),
        )
        .await
    }
}

fn comment_text(locale: Locale, commenter: Option<&str>) -> PushNotice {
    let commenter = commenter.unwrap_or(unknown_commenter(locale));
    let (title, body) = match locale {
        Locale::Ko => (
            "댓글이 달렸어요",
            format!("{commenter} 님이 댓글을 남겼습니다."),
        ),
        Locale::En => ("New comment", format!("{commenter} left a comment.")),
    };
    PushNotice {
        title: title.to_string(),
        body,
    }
}

/// The JSON the service worker reads; `url` is left out when there is none.
fn notice_payload(title: &str, body: &str, url: Option<&str>) -> String {
    let mut payload = serde_json::json!({ "title": title, "body": body });
    if let Some(url) = url {
        payload["url"] = serde_json::Value::from(url);
    }
    payload.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_carries_the_url_only_when_given() {
        assert_eq!(
            notice_payload("t", "b", Some("/posts/p%2F1")),
            r#"{"body":"b","title":"t","url":"/posts/p%2F1"}"#
        );
        assert_eq!(
            notice_payload("t", "b", None),
            r#"{"body":"b","title":"t"}"#
        );
    }

    const P256DH: &str =
        "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
    const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";

    #[test]
    fn only_https_urls_of_known_push_services_are_accepted() {
        for ok in [
            "https://fcm.googleapis.com/fcm/send/abc",
            "https://updates.push.services.mozilla.com/wpush/v2/abc",
            "https://wns2-par02p.notify.windows.com/w/?token=abc",
            "https://web.push.apple.com/abc",
            "https://fcm.googleapis.com:443/fcm/send/abc",
        ] {
            assert!(is_push_service(ok), "{ok}");
        }
        for bad in [
            "http://fcm.googleapis.com/fcm/send/abc",
            "https://fcm.googleapis.com.evil.example/abc",
            "https://evilfcm.googleapis.com/abc",
            "https://notify.windows.com/abc",
            "https://evilnotify.windows.com/abc",
            "https://user@fcm.googleapis.com/abc",
            "https://fcm.googleapis.com:8443/abc",
            "https://127.0.0.1/abc",
            "https://[::1]/abc",
            "https://fcm.googleapis.com/fcm/send/a\tb",
            "https://fcm.googleapis.com./abc",
            "not a url",
        ] {
            assert!(!is_push_service(bad), "{bad}");
        }
        let long = format!(
            "https://fcm.googleapis.com/{}",
            "a".repeat(MAX_ENDPOINT_LEN)
        );
        assert!(!is_push_service(&long));
    }

    #[test]
    fn keys_must_have_the_p256_and_auth_sizes() {
        let sub = PushSubscription::parse(
            " https://fcm.googleapis.com/fcm/send/abc ",
            &format!("{P256DH}="),
            &format!("{AUTH}=="),
        )
        .unwrap();
        assert_eq!(sub.endpoint, "https://fcm.googleapis.com/fcm/send/abc");
        assert_eq!(sub.p256dh, P256DH);
        assert_eq!(sub.auth, AUTH);
        for (p, a) in [(AUTH, AUTH), (P256DH, P256DH), ("!!", AUTH), (P256DH, "")] {
            assert!(matches!(
                PushSubscription::parse("https://fcm.googleapis.com/x", p, a),
                Err(AppError::InvalidQuery(_))
            ));
        }
    }
}
