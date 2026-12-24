//! board domain layer: posts, comments and uploaded files.

mod file;

pub use file::*;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DomainError {
    #[error("title must be 1 to 200 characters")]
    InvalidTitle,
    #[error("content must be 1 to 20000 characters")]
    InvalidContent,
    #[error("comment must be 1 to 2000 characters")]
    InvalidComment,
    #[error("reason must be one of: spam, abuse, sexual, privacy, illegal, other")]
    InvalidReportReason,
}

fn check(raw: &str, max: usize, err: DomainError) -> Result<String, DomainError> {
    let v = raw.trim();
    let len = v.chars().count();
    if (1..=max).contains(&len) {
        Ok(v.to_string())
    } else {
        Err(err)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Title(String);

impl Title {
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        check(raw, 200, DomainError::InvalidTitle).map(Self)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Content(String);

impl Content {
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        check(raw, 20_000, DomainError::InvalidContent).map(Self)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentBody(String);

impl CommentBody {
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        check(raw, 2_000, DomainError::InvalidComment).map(Self)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a member reports a post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportReason {
    Spam,
    Abuse,
    Sexual,
    Privacy,
    Illegal,
    Other,
}

impl ReportReason {
    pub const ALL: [Self; 6] = [
        Self::Spam,
        Self::Abuse,
        Self::Sexual,
        Self::Privacy,
        Self::Illegal,
        Self::Other,
    ];

    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        Self::ALL
            .into_iter()
            .find(|r| r.as_str() == raw)
            .ok_or(DomainError::InvalidReportReason)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spam => "spam",
            Self::Abuse => "abuse",
            Self::Sexual => "sexual",
            Self::Privacy => "privacy",
            Self::Illegal => "illegal",
            Self::Other => "other",
        }
    }
}

/// Timestamps are Unix milliseconds (UTC) in the domain, so this crate
/// needs no date library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Post {
    pub id: String,
    pub author_id: String,
    pub title: Title,
    pub content: Content,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub id: String,
    pub post_id: String,
    pub author_id: String,
    pub body: CommentBody,
    pub created_at_ms: i64,
}

impl Comment {
    pub fn can_be_deleted_by(&self, user_id: &str) -> bool {
        self.author_id == user_id
    }
}

impl Post {
    pub fn can_be_deleted_by(&self, user_id: &str) -> bool {
        self.author_id == user_id
    }

    pub fn can_be_edited_by(&self, user_id: &str) -> bool {
        self.author_id == user_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_trimmed_and_bounded() {
        assert_eq!(Title::parse("  hi ").unwrap().as_str(), "hi");
        assert!(Title::parse(" ").is_err());
        assert!(Title::parse(&"a".repeat(201)).is_err());
        assert!(CommentBody::parse(&"가".repeat(2000)).is_ok());
    }

    #[test]
    fn report_reasons_are_a_closed_list() {
        for reason in ReportReason::ALL {
            assert_eq!(ReportReason::parse(reason.as_str()), Ok(reason));
        }
        for unknown in ["", "Spam", "boring"] {
            let refused = ReportReason::parse(unknown).unwrap_err().to_string();
            assert_eq!(
                refused,
                format!(
                    "reason must be one of: {}",
                    ReportReason::ALL.map(ReportReason::as_str).join(", ")
                )
            );
        }
    }
}
