//! The audit log of administrators' changes, as the services list it.

use std::time::SystemTime;

use crate::Period;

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
