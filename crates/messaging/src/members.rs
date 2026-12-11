//! `user.member.changed`: a member's whole public snapshot for services that
//! keep a copy. Keep a snapshot only if its `version` is higher than the one
//! held. The nickname is the only personal field; `deleted` carries none.

use serde::{Deserialize, Serialize};

/// Where the member is in its life cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemberStatus {
    Active,
    /// Withdrawn and still restorable.
    Withdrawn,
    /// Purged: the personal data is gone.
    Deleted,
}

impl MemberStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Withdrawn => "withdrawn",
            Self::Deleted => "deleted",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "withdrawn" => Some(Self::Withdrawn),
            "deleted" => Some(Self::Deleted),
            _ => None,
        }
    }
}

/// Payload of [`crate::types::MEMBER_CHANGED`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberChanged {
    pub user_id: String,
    /// `None` only when `status` is `deleted`.
    pub nickname: Option<String>,
    pub status: MemberStatus,
    pub version: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format_is_camel_case_with_a_lowercase_status() {
        let p = MemberChanged {
            user_id: "u1".into(),
            nickname: None,
            status: MemberStatus::Deleted,
            version: 3,
        };
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"userId": "u1", "nickname": null, "status": "deleted", "version": 3})
        );
        assert_eq!(
            MemberStatus::parse("withdrawn"),
            Some(MemberStatus::Withdrawn)
        );
        assert_eq!(MemberStatus::parse("gone"), None);
    }
}
