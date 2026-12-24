//! The names and JSON on the wire; other implementations read the same samples.

use serde_json::Value;
use user_contracts::{MemberChanged, MemberStatus};

#[test]
fn names_stay_as_published() {
    assert_eq!(user_contracts::SOURCE, "user");
    assert_eq!(user_contracts::STREAM, "user.events");
    assert_eq!(user_contracts::MEMBER_CHANGED, "user.member.changed");
}

#[test]
fn payloads_match_the_samples() {
    for (sample, status) in [
        (
            include_str!("samples/member_changed.json"),
            MemberStatus::Active,
        ),
        (
            include_str!("samples/member_deleted.json"),
            MemberStatus::Deleted,
        ),
    ] {
        let payload: MemberChanged = serde_json::from_str(sample).unwrap();
        assert_eq!(payload.status, status);
        let sent = serde_json::to_value(&payload).unwrap();
        assert_eq!(sent, serde_json::from_str::<Value>(sample).unwrap());
    }
    let older = r#"{"userId":"u1","nickname":"kim","status":"active","version":1}"#;
    let older: MemberChanged = serde_json::from_str(older).unwrap();
    assert_eq!(older.avatar_url, None);
    let withdrawn = serde_json::to_value(MemberStatus::Withdrawn).unwrap();
    assert_eq!(withdrawn, "withdrawn");
}
