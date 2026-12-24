//! user domain layer: members and notifications.
//!
//! Value objects validate themselves on construction, so the rest of the
//! code never sees an invalid email or nickname. No framework, database or
//! network types are allowed here (the counterpart of the ArchUnit
//! hexagonal rules in the original project; here the compiler enforces it
//! because the crate does not depend on them).

use std::fmt;
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DomainError {
    #[error("invalid email")]
    InvalidEmail,
    #[error("nickname must be 1 to 50 characters")]
    InvalidNickname,
    #[error("password must be 15 to 128 characters")]
    InvalidPassword,
    #[error("unknown role {0:?}")]
    UnknownRole(String),
    #[error("unknown OAuth provider {0:?}")]
    UnknownProvider(String),
    #[error("unknown locale {0:?}")]
    UnknownLocale(String),
    #[error("unknown terms kind {0:?}")]
    UnknownTermsKind(String),
    #[error("unknown consent action {0:?}")]
    UnknownConsentAction(String),
}

/// Lower-cased, trimmed email address.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Email(String);

impl Email {
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let value = raw.trim().to_lowercase();
        let valid = value.len() <= 254
            && value.split_once('@').is_some_and(|(local, domain)| {
                !local.is_empty()
                    && domain.contains('.')
                    && !domain.starts_with('.')
                    && !domain.ends_with('.')
            })
            && !value.chars().any(char::is_whitespace);
        if valid {
            Ok(Self(value))
        } else {
            Err(DomainError::InvalidEmail)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Email {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nickname(String);

/// Invisible characters that can disguise a name shown to others: zero-width,
/// bidirectional controls, fillers, variation selectors and tags.
const HIDDEN: &[(char, char)] = &[
    ('\u{00AD}', '\u{00AD}'),
    ('\u{034F}', '\u{034F}'),
    ('\u{061C}', '\u{061C}'),
    ('\u{115F}', '\u{1160}'),
    ('\u{180E}', '\u{180E}'),
    ('\u{200B}', '\u{200F}'),
    ('\u{202A}', '\u{202E}'),
    ('\u{2060}', '\u{206F}'),
    ('\u{2800}', '\u{2800}'),
    ('\u{3164}', '\u{3164}'),
    ('\u{FE00}', '\u{FE0F}'),
    ('\u{FEFF}', '\u{FEFF}'),
    ('\u{FFA0}', '\u{FFA0}'),
    ('\u{FFF9}', '\u{FFFB}'),
    ('\u{1D173}', '\u{1D17A}'),
    ('\u{E0000}', '\u{E007F}'),
    ('\u{E0100}', '\u{E01EF}'),
];

impl Nickname {
    /// 1 to 50 characters after trimming, without control or [`HIDDEN`] characters.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let value = raw.trim();
        let len = value.chars().count();
        let visible = value
            .chars()
            .all(|c| !c.is_control() && !HIDDEN.iter().any(|(lo, hi)| (*lo..=*hi).contains(&c)));
        if visible && (1..=50).contains(&len) {
            Ok(Self(value.to_string()))
        } else {
            Err(DomainError::InvalidNickname)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A password as typed by the user. Never stored or logged.
pub struct RawPassword(String);

impl RawPassword {
    /// Shortest password accepted at sign-up. NIST SP 800-63B-4 asks for at
    /// least 15 characters when the password is the only factor.
    pub const MIN_CHARS: usize = 15;
    /// Longest password accepted anywhere, so hashing stays cheap.
    pub const MAX_CHARS: usize = 128;

    /// A new password, checked against the length policy (sign-up).
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let len = raw.chars().count();
        if (Self::MIN_CHARS..=Self::MAX_CHARS).contains(&len) {
            Ok(Self(raw.to_string()))
        } else {
            Err(DomainError::InvalidPassword)
        }
    }

    /// A password typed at sign-in. The policy is not applied here, so a
    /// change of policy never locks out existing members; only the upper
    /// bound is kept.
    pub fn for_verification(raw: &str) -> Result<Self, DomainError> {
        let len = raw.chars().count();
        if (1..=Self::MAX_CHARS).contains(&len) {
            Ok(Self(raw.to_string()))
        } else {
            Err(DomainError::InvalidPassword)
        }
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RawPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RawPassword(***)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthProvider {
    Google,
    GitHub,
}

impl OAuthProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            OAuthProvider::Google => "GOOGLE",
            OAuthProvider::GitHub => "GITHUB",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        match raw {
            "GOOGLE" => Ok(OAuthProvider::Google),
            "GITHUB" => Ok(OAuthProvider::GitHub),
            other => Err(DomainError::UnknownProvider(other.to_string())),
        }
    }
}

/// A member's role. Members without one are regular members.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Admin => "admin",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        match raw {
            "admin" => Ok(Role::Admin),
            other => Err(DomainError::UnknownRole(other.to_string())),
        }
    }
}

/// A language the service writes to members in, named by its BCP 47 tag.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Locale {
    #[default]
    Ko,
    En,
}

impl Locale {
    pub fn as_str(self) -> &'static str {
        match self {
            Locale::Ko => "ko",
            Locale::En => "en",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        match raw {
            "ko" => Ok(Locale::Ko),
            "en" => Ok(Locale::En),
            other => Err(DomainError::UnknownLocale(other.to_string())),
        }
    }
}

/// An active member. Withdrawn members are never loaded as `User`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: String,
    /// `None` for accounts that only sign in with OAuth and gave no email.
    pub email: Option<Email>,
    pub nickname: Nickname,
    /// Granted by an operator in the database; never through the API.
    pub role: Option<Role>,
    /// An administrator suspended the member, who cannot sign in until it is lifted.
    pub suspended: bool,
    /// The language of mail and push notifications.
    pub locale: Locale,
}

/// Kind of a terms document. Each kind has its own version line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TermsKind {
    TermsOfService,
    Privacy,
    Marketing,
}

impl TermsKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TermsKind::TermsOfService => "TOS",
            TermsKind::Privacy => "PRIVACY",
            TermsKind::Marketing => "MARKETING",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        match raw {
            "TOS" => Ok(TermsKind::TermsOfService),
            "PRIVACY" => Ok(TermsKind::Privacy),
            "MARKETING" => Ok(TermsKind::Marketing),
            other => Err(DomainError::UnknownTermsKind(other.to_string())),
        }
    }
}

/// One published version of a terms document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terms {
    pub id: String,
    pub kind: TermsKind,
    pub version: String,
    /// Language of `title` and `content`.
    pub locale: Locale,
    pub title: String,
    pub content: String,
    pub content_url: Option<String>,
    /// Sign-up needs consent to every required version in effect.
    pub required: bool,
    /// In effect from this time until a newer version of the kind is.
    pub effective_at: SystemTime,
}

/// What a member did with a terms version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentAction {
    Agreed,
    Withdrawn,
}

impl ConsentAction {
    pub fn as_str(self) -> &'static str {
        match self {
            ConsentAction::Agreed => "agreed",
            ConsentAction::Withdrawn => "withdrawn",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        match raw {
            "agreed" => Ok(ConsentAction::Agreed),
            "withdrawn" => Ok(ConsentAction::Withdrawn),
            other => Err(DomainError::UnknownConsentAction(other.to_string())),
        }
    }
}

/// One entry of a member's consent history. Entries are never changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsentRecord {
    pub terms_id: String,
    pub action: ConsentAction,
    pub occurred_at: SystemTime,
}

/// A notification shown to a member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    /// Equals the id of the event that caused it, which makes event
    /// handling idempotent.
    pub id: String,
    pub user_id: String,
    pub kind: String,
    pub payload_json: String,
    pub created_at: SystemTime,
    /// When the member first read it; `None` while unread.
    pub read_at: Option<SystemTime>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_is_normalized_and_validated() {
        assert_eq!(
            Email::parse("  Kim@Example.COM ").unwrap().as_str(),
            "kim@example.com"
        );
        for bad in [
            "",
            "kim",
            "@example.com",
            "kim@example",
            "kim@.com",
            "k m@example.com",
        ] {
            assert_eq!(Email::parse(bad), Err(DomainError::InvalidEmail), "{bad}");
        }
    }

    #[test]
    fn nickname_and_password_lengths() {
        assert!(Nickname::parse(" ").is_err());
        assert!(Nickname::parse(&"가".repeat(50)).is_ok());
        assert!(Nickname::parse(&"가".repeat(51)).is_err());
        assert!(Nickname::parse("ad\u{200B}min").is_err());
        assert!(Nickname::parse("\u{202E}nimda").is_err());
        assert!(Nickname::parse("\u{3164}").is_err());
        assert!(Nickname::parse("kim\u{E0041}").is_err());
        assert!(Nickname::parse("kim\u{FE0F}").is_err());
        assert!(Nickname::parse("a\tb").is_err());
        assert!(Nickname::parse("김 형준").is_ok());
        assert!(RawPassword::parse("fourteen chars").is_err());
        assert!(RawPassword::parse("fifteen chars!!").is_ok());
        assert!(RawPassword::for_verification("short").is_ok());
        assert!(RawPassword::for_verification("").is_err());
        assert!(RawPassword::for_verification(&"a".repeat(129)).is_err());
        assert_eq!(Role::parse("admin"), Ok(Role::Admin));
        assert!(Role::parse("root").is_err());
        assert_eq!(TermsKind::parse("TOS"), Ok(TermsKind::TermsOfService));
        assert!(TermsKind::parse("tos").is_err());
        assert_eq!(
            ConsentAction::parse("withdrawn"),
            Ok(ConsentAction::Withdrawn)
        );
        assert!(ConsentAction::parse("agree").is_err());
        assert_eq!(
            format!("{:?}", RawPassword::parse("fifteen chars!!").unwrap()),
            "RawPassword(***)"
        );
    }
}
