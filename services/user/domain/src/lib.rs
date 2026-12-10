//! user domain layer: members and notifications.
//!
//! Value objects validate themselves on construction, so the rest of the
//! code never sees an invalid email or nickname. No framework, database or
//! network types are allowed here (the counterpart of the ArchUnit
//! hexagonal rules in the original project; here the compiler enforces it
//! because the crate does not depend on them).

use std::fmt;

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

impl Nickname {
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let value = raw.trim();
        let len = value.chars().count();
        if (1..=50).contains(&len) {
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
    Apple,
}

impl OAuthProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            OAuthProvider::Google => "GOOGLE",
            OAuthProvider::Apple => "APPLE",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        match raw {
            "GOOGLE" => Ok(OAuthProvider::Google),
            "APPLE" => Ok(OAuthProvider::Apple),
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

/// An active member. Withdrawn members are never loaded as `User`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: String,
    /// `None` for accounts that only sign in with OAuth and gave no email.
    pub email: Option<Email>,
    pub nickname: Nickname,
    /// Granted by an operator in the database; never through the API.
    pub role: Option<Role>,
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
        assert!(RawPassword::parse("fourteen chars").is_err());
        assert!(RawPassword::parse("fifteen chars!!").is_ok());
        assert!(RawPassword::for_verification("short").is_ok());
        assert!(RawPassword::for_verification("").is_err());
        assert!(RawPassword::for_verification(&"a".repeat(129)).is_err());
        assert_eq!(Role::parse("admin"), Ok(Role::Admin));
        assert!(Role::parse("root").is_err());
        assert_eq!(
            format!("{:?}", RawPassword::parse("fifteen chars!!").unwrap()),
            "RawPassword(***)"
        );
    }
}
