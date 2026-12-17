//! The names and JSON on the wire; consumers read the same samples.
#![allow(clippy::unwrap_used)]

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tmplsvc_contracts::{ItemCreated, ItemDeleted};

#[test]
fn names_stay_as_published() {
    assert_eq!(tmplsvc_contracts::SOURCE, "tmplsvc");
    assert_eq!(tmplsvc_contracts::STREAM, "tmplsvc.events");
    assert_eq!(tmplsvc_contracts::ITEM_CREATED, "tmplsvc.item.created");
    assert_eq!(tmplsvc_contracts::ITEM_DELETED, "tmplsvc.item.deleted");
}

fn same_after_a_round_trip<T: Serialize + DeserializeOwned>(sample: &str) {
    let payload: T = serde_json::from_str(sample).unwrap();
    let sent = serde_json::to_value(&payload).unwrap();
    assert_eq!(sent, serde_json::from_str::<Value>(sample).unwrap());
}

#[test]
fn payloads_match_the_samples() {
    same_after_a_round_trip::<ItemCreated>(include_str!("samples/item_created.json"));
    same_after_a_round_trip::<ItemDeleted>(include_str!("samples/item_deleted.json"));
}
