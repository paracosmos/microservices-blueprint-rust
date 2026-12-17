//! tmplsvc domain layer. `Item` is a sample: replace it with the service's
//! own model and keep this crate free of frameworks and I/O.

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DomainError {
    #[error("name must be 1 to {MAX_NAME_CHARS} characters")]
    InvalidName,
}

pub const MAX_NAME_CHARS: usize = 100;

/// An item name: trimmed, 1 to [`MAX_NAME_CHARS`] characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemName(String);

impl ItemName {
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let name = raw.trim();
        if (1..=MAX_NAME_CHARS).contains(&name.chars().count()) {
            Ok(Self(name.to_string()))
        } else {
            Err(DomainError::InvalidName)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Timestamps are Unix milliseconds (UTC) in the domain, so this crate
/// needs no date library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub owner_id: String,
    pub name: ItemName,
    pub created_at_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_trimmed_and_bounded() {
        assert_eq!(ItemName::parse("  pen ").unwrap().as_str(), "pen");
        assert_eq!(ItemName::parse(" "), Err(DomainError::InvalidName));
        assert!(ItemName::parse(&"가".repeat(MAX_NAME_CHARS)).is_ok());
        assert_eq!(
            ItemName::parse(&"a".repeat(MAX_NAME_CHARS + 1)),
            Err(DomainError::InvalidName)
        );
    }
}
