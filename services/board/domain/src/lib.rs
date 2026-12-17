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
}
