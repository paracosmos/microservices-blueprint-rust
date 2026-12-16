//! The names and JSON on the wire; other implementations read the same samples.
#![allow(clippy::unwrap_used)]

use board_contracts::{CommentCreated, PostChanged};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

#[test]
fn names_stay_as_published() {
    assert_eq!(board_contracts::SOURCE, "board");
    assert_eq!(board_contracts::STREAM, "board.events");
    assert_eq!(board_contracts::COMMENT_CREATED, "board.comment.created");
    assert_eq!(board_contracts::POST_CHANGED, "board.post.changed");
}

fn same_after_a_round_trip<T: Serialize + DeserializeOwned>(sample: &str) {
    let payload: T = serde_json::from_str(sample).unwrap();
    let sent = serde_json::to_value(&payload).unwrap();
    assert_eq!(sent, serde_json::from_str::<Value>(sample).unwrap());
}

#[test]
fn payloads_match_the_samples() {
    same_after_a_round_trip::<CommentCreated>(include_str!("samples/comment_created.json"));
    same_after_a_round_trip::<PostChanged>(include_str!("samples/post_changed.json"));
}
