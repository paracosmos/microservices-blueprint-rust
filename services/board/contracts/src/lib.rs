//! The events board publishes: names and payloads, for board's own adapters
//! and for the services that consume them. Payloads carry ids only.

use serde::{Deserialize, Serialize};

/// The `source` of every board event.
pub const SOURCE: &str = "board";

/// The stream (topic) board publishes to.
pub const STREAM: &str = "board.events";

/// Payload: [`CommentCreated`].
pub const COMMENT_CREATED: &str = "board.comment.created";

/// A post was created, edited or deleted. Payload: [`PostChanged`].
pub const POST_CHANGED: &str = "board.post.changed";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentCreated {
    pub post_id: String,
    pub comment_id: String,
    pub post_author_id: String,
    pub commenter_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PostChanged {
    pub post_id: String,
}
