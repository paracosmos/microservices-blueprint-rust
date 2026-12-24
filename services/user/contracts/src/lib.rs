//! The events user publishes: names and payloads, for user's own adapters and
//! for the services that consume them.

use serde::{Deserialize, Serialize};

/// The `source` of every user event.
pub const SOURCE: &str = "user";

/// The stream (topic) user publishes to.
pub const STREAM: &str = "user.events";

/// A member's public snapshot changed. Payload: [`MemberChanged`].
pub const MEMBER_CHANGED: &str = "user.member.changed";

/// A member's whole public snapshot for services that keep a copy. Keep one
/// only if its `version` is higher than the one held. The nickname and the photo
/// are the only personal fields; `deleted` carries neither.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberChanged {
    pub user_id: String,
    /// `None` only when `status` is `deleted`.
    pub nickname: Option<String>,
    /// Address of the photo shown for an active member; older events lack it.
    #[serde(default)]
    pub avatar_url: Option<String>,
    pub status: MemberStatus,
    pub version: i64,
}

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
