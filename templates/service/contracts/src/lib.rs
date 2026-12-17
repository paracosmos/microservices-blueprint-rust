//! The events tmplsvc publishes: names and payloads, for tmplsvc's own
//! adapters and for the services that consume them. Payloads carry ids only.

use serde::{Deserialize, Serialize};

/// The `source` of every tmplsvc event.
pub const SOURCE: &str = "tmplsvc";

/// The stream (topic) tmplsvc publishes to.
pub const STREAM: &str = "tmplsvc.events";

/// Payload: [`ItemCreated`].
pub const ITEM_CREATED: &str = "tmplsvc.item.created";

/// An administrator deleted an item. Payload: [`ItemDeleted`].
pub const ITEM_DELETED: &str = "tmplsvc.item.deleted";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemCreated {
    pub item_id: String,
    pub owner_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemDeleted {
    pub item_id: String,
    pub owner_id: String,
}
