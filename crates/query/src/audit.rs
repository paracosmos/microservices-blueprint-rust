//! The audit log of administrators' changes, as the services list it.

use std::time::SystemTime;

use crate::{Period, QueryError};

/// Longest reason of a change, in characters.
pub const MAX_REASON_CHARS: usize = 500;

/// Why an administrator makes a change: trimmed, 1 to [`MAX_REASON_CHARS`]
/// characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason(String);

impl Reason {
    pub fn parse(raw: &str) -> Result<Self, QueryError> {
        let reason = raw.trim();
        if !(1..=MAX_REASON_CHARS).contains(&reason.chars().count()) {
            return Err(QueryError(format!(
                "reason must be 1 to {MAX_REASON_CHARS} characters"
            )));
        }
        Ok(Self(reason.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One change an administrator made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub id: String,
    pub actor_id: String,
    /// `<target type>.<verb>`, for example `member.suspend`.
    pub action: String,
    pub target_type: String,
    pub target_id: String,
    /// A JSON object.
    pub detail: String,
    pub created_at: SystemTime,
}

/// Which entries to list, newest first; a field that is `None` matches all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditFilter {
    pub actor_id: Option<String>,
    pub target_id: Option<String>,
    pub action: Option<String>,
    pub period: Period,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_is_trimmed_and_bounded() {
        assert_eq!(Reason::parse("  spam ").unwrap().as_str(), "spam");
        assert!(Reason::parse(&"가".repeat(500)).is_ok());
        for bad in ["", "  ", &"x".repeat(501)] {
            assert_eq!(
                Reason::parse(bad).unwrap_err().to_string(),
                "reason must be 1 to 500 characters"
            );
        }
    }
}
